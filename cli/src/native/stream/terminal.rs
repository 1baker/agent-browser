//! The authenticated terminal receiver has its own page source and no input dispatch.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::StatusCode,
    protocol::WebSocketConfig,
    Message,
};

use super::super::browser_session_host::RetainedStreamTarget;
use super::super::browser_session_runtime::RetainedStreamPage;
use super::websocket::{send_projection, Publication};
use super::{ack_screencast_frame, start_screencast, stop_screencast, timestamp_ms};

pub(crate) const TERMINAL_PATH: &str = "/terminal-view";
pub(crate) const TERMINAL_TICKET_HEADER: &str = "x-agent-browser-terminal-ticket";
const TICKET_TTL: Duration = Duration::from_secs(10);
const MAX_TICKETS: usize = 64;
const CDP_TIMEOUT: Duration = Duration::from_secs(3);

struct Ticket {
    id: String,
    expires: Instant,
    target: RetainedStreamTarget,
}

#[derive(Clone)]
enum Frame {
    Starting,
    Live,
    Jpeg(Arc<str>),
    Closed,
}

struct Feed {
    target: RetainedStreamTarget,
    page: Arc<RetainedStreamPage>,
    frames: watch::Sender<Frame>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub(super) struct TerminalStream {
    tickets: std::sync::Mutex<Vec<Ticket>>,
    feed: Mutex<Option<Feed>>,
}

impl TerminalStream {
    pub(super) fn issue(&self, target: RetainedStreamTarget) -> Result<String, &'static str> {
        let mut tickets = self
            .tickets
            .lock()
            .map_err(|_| "retained_stream_ticket_unavailable")?;
        let now = Instant::now();
        tickets.retain(|ticket| ticket.expires > now);
        if tickets.len() >= MAX_TICKETS {
            return Err("retained_stream_ticket_capacity");
        }
        let id = uuid::Uuid::new_v4().simple().to_string();
        tickets.push(Ticket {
            id: id.clone(),
            expires: now + TICKET_TTL,
            target,
        });
        Ok(id)
    }

    fn consume(&self, id: &str) -> Option<RetainedStreamTarget> {
        let mut tickets = self.tickets.lock().ok()?;
        let now = Instant::now();
        tickets.retain(|ticket| ticket.expires > now);
        let index = tickets.iter().position(|ticket| ticket.id == id)?;
        Some(tickets.swap_remove(index).target)
    }

    pub(super) async fn running(&self) -> bool {
        self.feed
            .lock()
            .await
            .as_ref()
            .is_some_and(|feed| matches!(*feed.frames.borrow(), Frame::Live | Frame::Jpeg(_)))
    }

    pub(super) async fn shutdown(&self) {
        if let Some(feed) = self.feed.lock().await.take() {
            let _ = feed.task.await;
        }
    }

    async fn subscribe(
        &self,
        target: RetainedStreamTarget,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(Arc<RetainedStreamPage>, watch::Receiver<Frame>), String> {
        let mut current = self.feed.lock().await;
        if let Some(feed) = current.as_ref() {
            if !matches!(*feed.frames.borrow(), Frame::Closed) && feed.frames.receiver_count() > 0 {
                if feed.target.same_page(&target) && target.currentness() == Some(true) {
                    return Ok((Arc::clone(&feed.page), feed.frames.subscribe()));
                }
                return Err("retained_stream_target_changed".into());
            }
        }
        if let Some(previous) = current.take() {
            let _ = previous.task.await;
        }
        if *shutdown.borrow() {
            return Err("retained_stream_closed".into());
        }
        let binding = target.clone();
        let page = Arc::new(
            tokio::task::spawn_blocking(move || binding.attached_page())
                .await
                .map_err(|_| "retained_stream_worker_unavailable")??,
        );
        if *shutdown.borrow() || target.currentness() != Some(true) {
            return Err("retained_stream_target_changed".into());
        }
        let (frames, receiver) = watch::channel(Frame::Starting);
        let capture_page = Arc::clone(&page);
        let capture_target = target.clone();
        let capture_frames = frames.clone();
        let task = tokio::spawn(async move {
            produce(capture_page, capture_target, &capture_frames, shutdown).await;
            capture_frames.send_replace(Frame::Closed);
        });
        *current = Some(Feed {
            target,
            page: Arc::clone(&page),
            frames,
            task,
        });
        Ok((page, receiver))
    }

    pub(super) async fn serve(&self, stream: TcpStream, mut shutdown: watch::Receiver<bool>) {
        let mut target = None;
        #[allow(
            clippy::result_large_err,
            reason = "Tungstenite defines the handshake rejection type"
        )]
        let authorize =
            |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                if request.uri().path_and_query().map(|path| path.as_str()) == Some(TERMINAL_PATH)
                    && request.headers().get("origin").is_none()
                {
                    target = request
                        .headers()
                        .get(TERMINAL_TICKET_HEADER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(|id| self.consume(id));
                }
                if target.is_some() {
                    Ok(response)
                } else {
                    let mut refused = ErrorResponse::new(None);
                    *refused.status_mut() = StatusCode::FORBIDDEN;
                    Err(refused)
                }
            };
        let handshake = tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            authorize,
            Some(WebSocketConfig {
                max_message_size: Some(4096),
                max_frame_size: Some(4096),
                ..Default::default()
            }),
        );
        let Ok(Ok(socket)) = tokio::time::timeout(TICKET_TTL, handshake).await else {
            return;
        };
        let Some(target) = target else { return };
        let Ok((page, mut frames)) = self.subscribe(target.clone(), shutdown.clone()).await else {
            return;
        };
        let (mut writer, mut reader) = socket.split();
        let mut sent_status = false;
        loop {
            let frame = frames.borrow_and_update().clone();
            if matches!(frame, Frame::Closed) {
                break;
            }
            let mut messages = Vec::with_capacity(2);
            if !sent_status && !matches!(frame, Frame::Starting) {
                messages.push(
                    json!({"type": "status", "connected": true, "screencasting": true}).to_string(),
                );
            }
            if let Frame::Jpeg(frame) = frame {
                messages.push(frame.to_string());
            }
            for message in messages {
                match send_projection(&mut writer, Message::Text(message), &|| true, &|| {
                    // Both leases cover the actual socket write poll.
                    Ok((
                        target.projection_owner()?,
                        page.client.public_projection_guard()?,
                    ))
                })
                .await
                {
                    Publication::Continue => sent_status = true,
                    Publication::HeldBeforeWrite => break,
                    _ => return,
                }
            }
            tokio::select! {
                _ = async { let _ = shutdown.wait_for(|closed| *closed).await; } => break,
                changed = frames.changed() => { if changed.is_err() { break; } }
                message = reader.next() => {
                    match message {
                        Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                            let _ = tokio::time::timeout(super::PROJECTION_WRITE_TIMEOUT, writer.send(
                                Message::Close(Some(tokio_tungstenite::tungstenite::protocol::CloseFrame {
                                    code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy,
                                    reason: "read-only stream".into(),
                                }))
                            )).await;
                            break;
                        }
                        Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                        _ => break,
                    }
                }
            }
        }
    }
}

async fn produce(
    page: Arc<RetainedStreamPage>,
    target: RetainedStreamTarget,
    frames: &watch::Sender<Frame>,
    mut shutdown: watch::Receiver<bool>,
) {
    let client = &page.client;
    let sid = &page.session_id;
    {
        let Ok(_projection) = client.public_projection_guard() else {
            return;
        };
        if target.currentness() != Some(true) || frames.is_closed() || *shutdown.borrow() {
            return;
        }
    }
    let mut events = client.subscribe();
    let started = tokio::time::timeout(
        CDP_TIMEOUT,
        start_screencast(client, sid, "jpeg", 80, 1280, 720),
    )
    .await;
    if !matches!(started, Ok(Ok(()))) {
        // A timed-out start may still have reached the browser.
        if started.is_err() {
            let _ = tokio::time::timeout(CDP_TIMEOUT, stop_screencast(client, sid)).await;
        }
        return;
    }
    frames.send_replace(Frame::Live);
    let mut currentness = tokio::time::interval(Duration::from_millis(250));
    let heartbeat_period = Duration::from_secs(5);
    let mut health = tokio::time::interval_at(
        tokio::time::Instant::now() + heartbeat_period,
        heartbeat_period,
    );
    currentness.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    health.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = async { let _ = shutdown.wait_for(|closed| *closed).await; } => break,
            _ = frames.closed() => break,
            _ = currentness.tick() => {
                if target.currentness() == Some(false) {
                    break;
                }
            }
            _ = health.tick() => {
                if !matches!(
                    tokio::time::timeout(CDP_TIMEOUT, client.send_command_no_params("Browser.getVersion", None)).await,
                    Ok(Ok(_))
                ) {
                    break;
                }
            }
            event = events.recv() => {
                let event = match event {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                if event.method == "Target.detachedFromTarget" && event.params["sessionId"] == sid.as_str() {
                    break;
                }
                if event.method != "Page.screencastFrame" || event.session_id.as_deref() != Some(sid.as_str()) {
                    continue;
                }
                let Some(ack) = event.params["sessionId"].as_i64() else { continue };
                if !matches!(tokio::time::timeout(CDP_TIMEOUT, ack_screencast_frame(client, sid, ack)).await, Ok(Ok(()))) {
                    break;
                }
                let Ok(_projection) = client.public_projection_guard() else { continue };
                if let Some(data) = event.params["data"].as_str() {
                    frames.send_replace(Frame::Jpeg(Arc::from(json!({
                        "type": "frame",
                        "data": data,
                        "metadata": event.params["metadata"],
                        "timestamp": timestamp_ms(),
                    }).to_string())));
                }
            }
        }
    }
    let _ = tokio::time::timeout(CDP_TIMEOUT, stop_screencast(client, sid)).await;
}
