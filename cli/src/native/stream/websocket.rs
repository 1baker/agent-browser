use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{broadcast, watch, Mutex, Notify, RwLock};
use tokio::task::JoinSet;
use tokio_tungstenite::tungstenite::Message;

use agent_browser_cdp::client::CdpClient;

use super::http::handle_guarded_http_request;
use super::{
    dashboard_auth, is_allowed_origin, timestamp_ms, OrdinaryStreamAdmission, OwnedStreamListener,
    Projection, ProjectionCache, PROJECTION_WRITE_TIMEOUT,
};

type OrdinaryClient = (OrdinaryStreamAdmission, Arc<str>);

#[allow(clippy::too_many_arguments)]
pub(super) async fn accept_loop(
    listener: OwnedStreamListener,
    frame_tx: broadcast::Sender<Projection<String>>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: ProjectionCache<Vec<Value>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: ProjectionCache<String>,
    recording: Arc<Mutex<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
    session_name: String,
    ordinary_admission: Option<OrdinaryStreamAdmission>,
    terminal: Arc<super::terminal::TerminalStream>,
) {
    let session_name: Arc<str> = Arc::from(session_name);
    let ordinary_shutdown = ordinary_admission.as_ref().map(|_| watch::channel(false));
    let mut ordinary_connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = ordinary_connections.join_next(), if !ordinary_connections.is_empty() => {}
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accept_result = listener.socket.accept() => {
                let Ok((stream, addr)) = accept_result else {
                    break;
                };
                // Refuse at accept time. A pending client cannot wait in a
                // spawned task and observe a later release.
                let ordinary = match &ordinary_admission {
                    Some(admit) if !admit(&session_name) => continue,
                    Some(admit) => Some((Arc::clone(admit), Arc::clone(&session_name))),
                    None => None,
                };
                let frame_tx = frame_tx.clone();
                let client_count = client_count.clone();
                let client_slot = client_slot.clone();
                let client_notify = client_notify.clone();
                let screencasting = screencasting.clone();
                let cdp_session_id = cdp_session_id.clone();
                let vw = viewport_width.clone();
                let vh = viewport_height.clone();
                let lt = last_tabs.clone();
                let le = last_engine.clone();
                let lf = last_frame.clone();
                let rec = recording.clone();
                let connection_shutdown = ordinary_shutdown
                    .as_ref()
                    .map_or_else(|| shutdown_rx.clone(), |(_, closed)| closed.clone());
                let scoped = ordinary.is_some();
                let connection = handle_connection(
                    stream,
                    addr,
                    frame_tx,
                    client_count,
                    client_slot,
                    client_notify,
                    screencasting,
                    cdp_session_id,
                    vw,
                    vh,
                    lt,
                    le,
                    lf,
                    rec,
                    connection_shutdown,
                    session_name.clone(),
                    ordinary,
                    Arc::clone(&terminal),
                );
                if scoped {
                    ordinary_connections.spawn(connection);
                } else {
                    tokio::spawn(connection);
                }
            }
        }
    }
    drop(listener);
    if let Some((close, _)) = ordinary_shutdown {
        let _ = close.send(true);
        while ordinary_connections.join_next().await.is_some() {}
    }
}

fn is_websocket_upgrade(request: &str) -> bool {
    request.lines().any(|line| {
        if let Some((name, value)) = line.split_once(':') {
            name.trim().eq_ignore_ascii_case("upgrade")
                && value.trim().eq_ignore_ascii_case("websocket")
        } else {
            false
        }
    })
}

fn request_path(request: &str) -> Option<&str> {
    let mut parts = request.lines().next()?.split_whitespace();
    let method = parts.next()?;
    let path = parts.next()?;
    if method.eq_ignore_ascii_case("GET") {
        Some(path)
    } else {
        None
    }
}

fn stream_proxy_port(request: &str) -> Option<u16> {
    let path = request_path(request)?;
    let raw = path
        .strip_prefix("/api/stream/")?
        .split(['?', '#'])
        .next()?;
    let port = raw.parse::<u16>().ok()?;
    if port > 0 {
        Some(port)
    } else {
        None
    }
}

/// Peek at the TCP stream to dispatch between WebSocket upgrade and plain HTTP.
#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: tokio::net::TcpStream,
    _addr: SocketAddr,
    frame_tx: broadcast::Sender<Projection<String>>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: ProjectionCache<Vec<Value>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: ProjectionCache<String>,
    recording: Arc<Mutex<bool>>,
    shutdown_rx: watch::Receiver<bool>,
    session_name: Arc<str>,
    ordinary: Option<OrdinaryClient>,
    terminal: Arc<super::terminal::TerminalStream>,
) {
    if ordinary.is_none() {
        let mut buf = [0u8; 4096];
        let n = match stream.peek(&mut buf).await {
            Ok(n) => n,
            Err(_) => return,
        };
        let request = String::from_utf8_lossy(&buf[..n]);

        if !is_websocket_upgrade(&request) {
            handle_guarded_http_request(
                stream,
                &buf[..n],
                &last_tabs,
                &last_engine,
                &session_name,
                &client_slot,
            )
            .await;
            return;
        }
        if request_path(&request) == Some(super::TERMINAL_PATH) {
            terminal.serve(stream, shutdown_rx).await;
            return;
        }
        if let Some(proxy_port) = stream_proxy_port(&request) {
            handle_ws_stream_proxy(stream, proxy_port, shutdown_rx).await;
            return;
        }
    }
    // Ordinary streams can only handshake directly with their own lane.
    // They never enter the shared HTTP router or use the peer-stream proxy.
    handle_ws_client(
        stream,
        frame_tx.subscribe(),
        client_count,
        client_slot,
        client_notify,
        screencasting,
        cdp_session_id,
        viewport_width,
        viewport_height,
        last_tabs,
        last_engine,
        last_frame,
        recording,
        shutdown_rx,
        ordinary,
    )
    .await;
}

async fn accept_origin_checked_ws<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: S,
    ordinary: Option<&OrdinaryClient>,
) -> Option<tokio_tungstenite::WebSocketStream<S>> {
    #[allow(clippy::result_large_err)]
    let callback =
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if super::baker_ingress::is_reserved(req.uri().path())
                || ordinary.is_some_and(|(admit, lane)| {
                    !admit(lane)
                        || req.uri().path_and_query().map(|path| path.as_str()) != Some("/")
                })
            {
                let mut refused =
                    tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(None);
                *refused.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                return Err(refused);
            }
            let origin = req
                .headers()
                .get("origin")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let authenticated = {
                let headers: Vec<(String, String)> = req
                    .headers()
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|value| (name.as_str().to_string(), value.to_string()))
                    })
                    .collect();
                matches!(dashboard_auth::authenticate_headers(&headers), Ok(Some(_)))
            };
            if !authenticated && !is_allowed_origin(origin.as_deref()) {
                let mut reject =
                    tokio_tungstenite::tungstenite::handshake::server::ErrorResponse::new(Some(
                        "Origin not allowed".to_string(),
                    ));
                *reject.status_mut() = tokio_tungstenite::tungstenite::http::StatusCode::FORBIDDEN;
                return Err(reject);
            }
            Ok(resp)
        };

    tokio_tungstenite::accept_hdr_async(stream, callback)
        .await
        .ok()
}

async fn handle_ws_stream_proxy(
    stream: tokio::net::TcpStream,
    port: u16,
    mut shutdown: watch::Receiver<bool>,
) {
    let relay = route_stream_relay(stream, port);
    // Cancel the entire connection, including handshakes and pending writes.
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stopped| *stopped) => {}
        _ = relay => {}
    }
}

async fn route_stream_relay(stream: tokio::net::TcpStream, port: u16) {
    #[cfg(target_os = "linux")]
    match super::unix_producer::connect(&crate::connection::get_socket_dir(), port).await {
        Ok(Some((producer, binding))) => {
            relay_with_projection(stream, || binding.projection(), async {
                tokio_tungstenite::client_async("ws://localhost/", producer).await
            })
            .await;
            return;
        }
        Err(_) => return,
        Ok(None) => {}
    }
    relay_with_projection(
        stream,
        || crate::native::guarded_broker::private_receiver::stream_projection_guard(None),
        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/")),
    )
    .await;
}

async fn poll_relay_io<F: std::future::Future>(
    projection: &impl Fn() -> Result<Box<dyn Send>, String>,
    future: F,
) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    std::future::poll_fn(|cx| {
        let Ok(_lease) = projection() else {
            return std::task::Poll::Ready(None);
        };
        future.as_mut().poll(cx).map(Some)
    })
    .await
}

async fn relay_with_projection<P>(
    stream: tokio::net::TcpStream,
    projection: impl Fn() -> Result<Box<dyn Send>, String>,
    upstream: impl std::future::Future<
        Output = Result<
            (
                tokio_tungstenite::WebSocketStream<P>,
                tokio_tungstenite::tungstenite::handshake::client::Response,
            ),
            tokio_tungstenite::tungstenite::Error,
        >,
    >,
) where
    P: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let Ok(Some(Some(inbound))) = tokio::time::timeout(
        PROJECTION_WRITE_TIMEOUT,
        poll_relay_io(&projection, accept_origin_checked_ws(stream, None)),
    )
    .await
    else {
        return;
    };
    let Ok(Some(Ok((outbound, _)))) = tokio::time::timeout(
        PROJECTION_WRITE_TIMEOUT,
        poll_relay_io(&projection, upstream),
    )
    .await
    else {
        return;
    };

    relay_connected(inbound, outbound, projection).await;
}

async fn relay_connected<V, P>(
    viewer: tokio_tungstenite::WebSocketStream<V>,
    producer: tokio_tungstenite::WebSocketStream<P>,
    projection: impl Fn() -> Result<Box<dyn Send>, String>,
) where
    V: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    P: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut inbound_tx, mut inbound_rx) = viewer.split();
    let (mut outbound_tx, mut outbound_rx) = producer.split();
    let mut recheck = tokio::time::interval(std::time::Duration::from_millis(50));
    recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        // A WebSocket read can flush an automatic protocol response. The
        // privacy lease covers each I/O poll, including the upgrade above.
        tokio::select! {
            from_browser = poll_relay_io(&projection, inbound_rx.next()) => {
                let Some(Some(Ok(message))) = from_browser else { break };
                if send_projection(&mut outbound_tx, message, &|| true, &projection).await
                    != Publication::Continue
                {
                    break;
                }
            }
            from_stream = poll_relay_io(&projection, outbound_rx.next()) => {
                let Some(Some(Ok(message))) = from_stream else { break };
                if send_projection(&mut inbound_tx, message, &|| true, &projection).await
                    != Publication::Continue
                {
                    break;
                }
            }
            _ = recheck.tick() => {
                if projection().is_err() {
                    break;
                }
            }
        }
    }
}

#[allow(clippy::result_large_err, clippy::too_many_arguments)]
pub(super) async fn handle_ws_client<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: S,
    mut frame_rx: broadcast::Receiver<Projection<String>>,
    client_count: Arc<Mutex<usize>>,
    client_slot: Arc<RwLock<Option<Arc<CdpClient>>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    cdp_session_id: Arc<RwLock<Option<String>>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: ProjectionCache<Vec<Value>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: ProjectionCache<String>,
    recording: Arc<Mutex<bool>>,
    mut shutdown_rx: watch::Receiver<bool>,
    ordinary: Option<OrdinaryClient>,
) {
    let mut closed = shutdown_rx.clone();
    let handshake = accept_origin_checked_ws(stream, ordinary.as_ref());
    let ws_stream = if ordinary.is_some() {
        tokio::select! {
            biased;
            _ = closed.wait_for(|shutdown| *shutdown) => return,
            stream = handshake => stream,
        }
    } else {
        handshake.await
    };
    let Some(ws_stream) = ws_stream else {
        return;
    };
    let permitted = || ordinary.as_ref().is_none_or(|(admit, lane)| admit(lane));
    if !permitted() {
        return;
    }

    {
        let mut count = client_count.lock().await;
        *count += 1;
    }

    // Ordinary shutdown cancels only the socket work, leaving this task
    // responsible for decrementing its accounting before it can be joined.
    let serving = async {
        let (mut ws_tx, mut ws_rx) = ws_stream.split();
        let mut reported_hold = false;

        let current = client_slot.read().await.clone();
        let status = Projection::new(
            current.as_ref(),
            json!({
                "type": "status",
                "connected": current.is_some(),
                "screencasting": *screencasting.lock().await,
                "viewportWidth": *viewport_width.lock().await,
                "viewportHeight": *viewport_height.lock().await,
                "engine": last_engine.read().await.clone(),
                "recording": *recording.lock().await,
            })
            .to_string(),
        );
        let tabs = last_tabs.read().await.clone().and_then(|cached| {
            (!cached.value.is_empty()).then(|| Projection {
                source: cached.source,
                value: json!({
                    "type": "tabs",
                    "tabs": cached.value,
                    "timestamp": timestamp_ms(),
                })
                .to_string(),
            })
        });
        let frame = last_frame.read().await.clone();
        for data in [Some(status), tabs, frame].into_iter().flatten() {
            if !publish(&mut ws_tx, &client_slot, &permitted, data)
                .await
                .continue_connection(&mut reported_hold)
            {
                return;
            }
        }

        client_notify.notify_one();

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        let _ = tokio::time::timeout(PROJECTION_WRITE_TIMEOUT, ws_tx.send(Message::Close(None))).await;
                        break;
                    }
                }
                frame = frame_rx.recv() => {
                    match frame {
                        Ok(data) => {
                            if !publish(&mut ws_tx, &client_slot, &permitted, data).await.continue_connection(&mut reported_hold) {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            continue;
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                msg = ws_rx.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            let guard = client_slot.read().await;
                            if let Some(ref client) = *guard {
                                let sid = cdp_session_id.read().await;
                                if !permitted() {
                                    break;
                                }
                                handle_client_message(&text, client.as_ref(), sid.as_deref()).await;
                            }
                        }
                        Some(Ok(Message::Close(_))) | None => break,
                        _ => {}
                    }
                }
            }
        }
    };
    if ordinary.is_some() {
        tokio::select! {
            biased;
            _ = closed.wait_for(|shutdown| *shutdown) => {}
            _ = serving => {}
        }
    } else {
        serving.await;
    }

    {
        let mut count = client_count.lock().await;
        *count = count.saturating_sub(1);
    }

    client_notify.notify_one();
}

async fn handle_client_message(msg: &str, client: &CdpClient, session_id: Option<&str>) {
    let parsed: Value = match serde_json::from_str(msg) {
        Ok(v) => v,
        Err(_) => return,
    };

    let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match msg_type {
        "input_mouse" => {
            let _ = client
                .send_command(
                    "Input.dispatchMouseEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("mouseMoved"),
                        "x": parsed.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "y": parsed.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "button": parsed.get("button").and_then(|v| v.as_str()).unwrap_or("none"),
                        "clickCount": parsed.get("clickCount").and_then(|v| v.as_i64()).unwrap_or(0),
                        "deltaX": parsed.get("deltaX").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "deltaY": parsed.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "input_keyboard" => {
            let _ = client
                .send_command(
                    "Input.dispatchKeyEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("keyDown"),
                        "key": parsed.get("key"),
                        "code": parsed.get("code"),
                        "text": parsed.get("text"),
                        "windowsVirtualKeyCode": parsed.get("windowsVirtualKeyCode").and_then(|v| v.as_i64()).unwrap_or(0),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "input_touch" => {
            let _ = client
                .send_command(
                    "Input.dispatchTouchEvent",
                    Some(json!({
                        "type": parsed.get("eventType").and_then(|v| v.as_str()).unwrap_or("touchStart"),
                        "touchPoints": parsed.get("touchPoints").unwrap_or(&json!([])),
                        "modifiers": parsed.get("modifiers").and_then(|v| v.as_i64()).unwrap_or(0),
                    })),
                    session_id,
                )
                .await;
        }
        "status" => {}
        _ => {}
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Publication {
    Continue,
    HeldBeforeWrite,
    HeldInFlight,
    Closed,
}

impl Publication {
    fn continue_connection(self, reported_hold: &mut bool) -> bool {
        if matches!(self, Self::HeldBeforeWrite | Self::HeldInFlight) && !*reported_hold {
            use crate::native::service_failure_journal::{
                append_service_failure_best_effort, ServiceFailureCategory, ServiceFailureRecord,
            };
            // Record only the fixed reason, outside the protected data stream.
            // In particular, never flush a close/status frame through a sink
            // that may still contain bytes from the interrupted write.
            append_service_failure_best_effort(
                &ServiceFailureRecord::new(
                    ServiceFailureCategory::CdpStream,
                    "stream",
                    "publish",
                    "private_epoch_held",
                    "Browser stream output is held. Ask the browser owner to reconcile the private activity.",
                ).with_action("stream_projection"),
            );
            *reported_hold = true;
        }
        matches!(self, Self::Continue | Self::HeldBeforeWrite)
    }
}

async fn publish<S: futures_util::Sink<Message> + Unpin>(
    socket: &mut S,
    client_slot: &super::StreamClientSlot,
    permitted: &impl Fn() -> bool,
    data: Projection<String>,
) -> Publication {
    if !permitted() {
        return Publication::Closed;
    }
    let slot = client_slot.read().await;
    if !data.belongs_to(slot.as_ref()) {
        return Publication::Continue;
    }

    // Keep the generation stable until the bounded write is complete. On
    // every actual write poll, reacquire the original client's privacy lease.
    // A parked sink does not prevent entry into a private epoch.
    send_projection(socket, Message::Text(data.value), permitted, &|| {
        crate::native::guarded_broker::private_receiver::stream_projection_guard(slot.as_deref())
    })
    .await
}

pub(super) async fn send_projection<S: futures_util::Sink<Message> + Unpin, Lease>(
    socket: &mut S,
    message: Message,
    permitted: &impl Fn() -> bool,
    projection: &impl Fn() -> Result<Lease, String>,
) -> Publication {
    use std::{future::Future, task::Poll};

    let mut started = false;
    let mut send = std::pin::pin!(socket.send(message));
    let guarded = std::future::poll_fn(|cx| {
        if !permitted() {
            return Poll::Ready(Publication::Closed);
        }
        let Ok(_lease) = projection() else {
            return Poll::Ready(if started {
                Publication::HeldInFlight
            } else {
                Publication::HeldBeforeWrite
            });
        };
        started = true;
        send.as_mut().poll(cx).map(|result| {
            if result.is_ok() {
                Publication::Continue
            } else {
                Publication::Closed
            }
        })
    });
    tokio::time::timeout(PROJECTION_WRITE_TIMEOUT, guarded)
        .await
        .unwrap_or(Publication::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::guarded_broker::private_receiver::projection_fixture::{
        client, Restriction,
    };
    use std::sync::atomic::AtomicBool;

    #[tokio::test]
    async fn dedicated_baker_stream_never_upgrades_on_ordinary_websocket() {
        use tokio_tungstenite::tungstenite::Error;

        let (server, client) = tokio::io::duplex(4096);
        let (server, client) = tokio::join!(
            accept_origin_checked_ws(server, None),
            tokio_tungstenite::client_async(
                "ws://localhost/api/baker/chromiumq/sessions/0123456789abcdef0123456789abcdef/stream",
                client,
            ),
        );
        assert!(server.is_none());
        let Err(Error::Http(response)) = client else {
            panic!("expected a pre-upgrade refusal");
        };
        assert_eq!(response.status(), 403);
    }

    #[tokio::test]
    async fn unqualified_relay_refuses_under_hold_and_delivers_when_clear() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tokio::{net::TcpListener, time::timeout};

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = upstream.local_addr().unwrap().port();
        let held = Arc::new(AtomicBool::new(true));
        let relay = tokio::spawn({
            let held = Arc::clone(&held);
            async move {
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    relay_with_projection(
                        stream,
                        || {
                            if held.load(Ordering::Acquire) {
                                Err("private_epoch_held".into())
                            } else {
                                Ok(Box::new(()))
                            }
                        },
                        tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/")),
                    )
                    .await;
                }
            }
        });
        let url = format!("ws://{address}/");
        let result = timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url),
        )
        .await
        .unwrap();
        assert!(result.is_err(), "held relay accepted a viewer");
        assert!(
            timeout(Duration::from_millis(100), upstream.accept())
                .await
                .is_err(),
            "held relay connected to the producer"
        );

        held.store(false, Ordering::Release);
        timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    let (socket, _) = upstream.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    socket
                        .send(Message::Text("public fixture".into()))
                        .await
                        .unwrap();
                },
                async {
                    let (mut viewer, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
                    assert_eq!(
                        viewer.next().await.unwrap().unwrap().to_text().unwrap(),
                        "public fixture"
                    );
                },
            );
        })
        .await
        .unwrap();
        relay.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize fixture environment changes"
    )]
    async fn shared_relay_closes_on_owner_shutdown() {
        use std::{os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};
        use tokio::{net::TcpListener, time::timeout};

        struct AuthorityFixture(PathBuf);
        impl Drop for AuthorityFixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!("relay-shutdown-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let fixture = AuthorityFixture(root);
        let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_TASK_AUTHORITY_DIR"]);
        env.set(
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
            fixture.0.to_str().unwrap(),
        );

        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let (server, _) = super::super::StreamServer::start_without_client(
            0,
            "relay-shutdown-fixture".into(),
            false,
        )
        .await
        .unwrap();
        let url = format!(
            "ws://127.0.0.1:{}/api/stream/{}",
            server.port(),
            upstream.local_addr().unwrap().port(),
        );
        timeout(Duration::from_secs(4), async {
            let (viewer, producer) = tokio::join!(tokio_tungstenite::connect_async(url), async {
                let (socket, _) = upstream.accept().await.unwrap();
                tokio_tungstenite::accept_async(socket).await.unwrap()
            },);
            let (mut viewer, _) = viewer.unwrap();
            let mut producer = producer;
            producer
                .send(Message::Text("before shutdown".into()))
                .await
                .unwrap();
            assert_eq!(
                viewer.next().await.unwrap().unwrap().into_text().unwrap(),
                "before shutdown"
            );

            server.shutdown().await;
            let _ = producer.send(Message::Text("after shutdown".into())).await;
            assert!(
                !matches!(viewer.next().await, Some(Ok(_))),
                "retired relay delivered a message"
            );
            assert!(
                !matches!(producer.next().await, Some(Ok(_))),
                "retired relay retained the producer"
            );
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn connected_unix_relay_closes_both_legs_on_revocation() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tokio::{net::UnixStream, time::timeout};
        use tokio_tungstenite::tungstenite::protocol::Role;

        let (relay_viewer, viewer) = tokio::io::duplex(4096);
        let (relay_producer, producer) = UnixStream::pair().unwrap();
        let viewer_side =
            tokio_tungstenite::WebSocketStream::from_raw_socket(relay_viewer, Role::Server, None)
                .await;
        let producer_side =
            tokio_tungstenite::WebSocketStream::from_raw_socket(relay_producer, Role::Client, None)
                .await;
        let mut viewer =
            tokio_tungstenite::WebSocketStream::from_raw_socket(viewer, Role::Client, None).await;
        let mut producer =
            tokio_tungstenite::WebSocketStream::from_raw_socket(producer, Role::Server, None).await;
        let current = Arc::new(AtomicBool::new(true));
        let relay = tokio::spawn(relay_connected(viewer_side, producer_side, {
            let current = Arc::clone(&current);
            move || {
                if current.load(Ordering::Acquire) {
                    Ok(Box::new(()))
                } else {
                    Err("fixture_producer_revoked".into())
                }
            }
        }));

        timeout(Duration::from_secs(2), async {
            producer
                .send(Message::Text("current".into()))
                .await
                .unwrap();
            assert_eq!(
                viewer.next().await.unwrap().unwrap().to_text().unwrap(),
                "current"
            );

            current.store(false, Ordering::Release);
            let _ = producer.send(Message::Text("revoked".into())).await;
            assert!(!matches!(viewer.next().await, Some(Ok(_))));
            relay.await.unwrap();
            assert!(!matches!(producer.next().await, Some(Ok(_))));
        })
        .await
        .unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn relay_preserves_spent_profile_while_an_independent_profile_serves() {
        use crate::native::guarded_broker::private_receiver::projection_fixture::RelayJournal;
        use std::time::Duration;
        use tokio::{net::UnixStream, time::timeout};
        use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

        let journal = RelayJournal::new();
        let spent = journal.spent_record();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("ws://{}/api/stream/4171", listener.local_addr().unwrap());

        // The public route stays fixed while fresh producer sockets are
        // supplied to the bridge. Profile selection is synthetic here.
        for (profile, payload, expected) in [
            ('a', "held original", None),
            (
                'e',
                "public unrelated frame",
                Some("public unrelated frame"),
            ),
            ('a', "held replacement", None),
        ] {
            timeout(Duration::from_secs(3), async {
                let (relay_producer, producer) = UnixStream::pair().unwrap();
                let mut producer =
                    WebSocketStream::from_raw_socket(producer, Role::Server, None).await;
                producer.send(Message::Text(payload.into())).await.unwrap();

                let ((), ()) = tokio::join!(
                    async {
                        let (socket, _) = listener.accept().await.unwrap();
                        let viewer = accept_origin_checked_ws(socket, None).await.unwrap();
                        let producer =
                            WebSocketStream::from_raw_socket(relay_producer, Role::Client, None)
                                .await;
                        relay_connected(viewer, producer, || journal.guard(profile)).await;
                    },
                    async {
                        let (mut viewer, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
                        let observed = viewer.next().await;
                        match expected {
                            Some(text) => {
                                assert_eq!(observed.unwrap().unwrap().to_text().unwrap(), text)
                            }
                            None => assert!(
                                !matches!(observed, Some(Ok(_))),
                                "held profile delivered a frame"
                            ),
                        }
                    },
                );
            })
            .await
            .unwrap();
            assert_eq!(journal.spent_record(), spent);
            assert_eq!(
                journal.guard('a').err().as_deref(),
                Some("private_epoch_held")
            );
        }
    }

    #[tokio::test]
    async fn pending_direct_write_rechecks_privacy_without_a_watcher() {
        use std::sync::atomic::Ordering;
        use tokio::sync::oneshot;

        for make_held in [true, false] {
            let held = AtomicBool::new(false);
            let delivered = AtomicBool::new(false);
            let entered = Notify::new();
            let (resume, release) = oneshot::channel();
            let sink = futures_util::sink::unfold(release, |release, _message| async {
                entered.notify_one();
                let _ = release.await;
                delivered.store(true, Ordering::Release);
                Ok::<_, std::io::Error>(oneshot::channel::<()>().1)
            });
            let mut sink = Box::pin(sink);
            let projection = || -> Result<Box<dyn Send>, String> {
                if held.load(Ordering::Acquire) {
                    Err("private_epoch_held".into())
                } else {
                    Ok(Box::new(()))
                }
            };
            let result = {
                let publish = send_projection(
                    &mut sink,
                    Message::Text("synthetic-frame".into()),
                    &|| true,
                    &projection,
                );
                tokio::pin!(publish);
                tokio::select! {
                    outcome = &mut publish => panic!("write did not wait: {outcome:?}"),
                    () = entered.notified() => {}
                }
                held.store(make_held, Ordering::Release);
                resume.send(()).unwrap();
                publish.await
            };
            assert_eq!(
                result,
                if make_held {
                    Publication::HeldInFlight
                } else {
                    Publication::Continue
                }
            );
            assert_eq!(delivered.load(Ordering::Acquire), !make_held);
        }
    }

    #[tokio::test]
    async fn stalled_viewer_cannot_indefinitely_block_client_replacement() {
        let (source, peer) = client(Arc::new(Restriction(AtomicBool::new(false)))).await;
        let slot = Arc::new(RwLock::new(Some(source.clone())));
        let entered = Arc::new(Notify::new());
        let sender = tokio::spawn({
            let slot = slot.clone();
            let entered = entered.clone();
            async move {
                let sink = futures_util::sink::unfold(entered, |entered, _message| async move {
                    entered.notify_one();
                    std::future::pending::<Result<Arc<Notify>, std::io::Error>>().await
                });
                let mut sink = Box::pin(sink);
                let data = Projection::new(Some(&source), "synthetic backlog".into());
                publish(&mut sink, &slot, &|| true, data).await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        assert!(slot.try_write().is_err());
        let mut replacement = tokio::time::timeout(
            PROJECTION_WRITE_TIMEOUT + std::time::Duration::from_secs(1),
            slot.write(),
        )
        .await
        .unwrap();
        *replacement = None;
        assert_eq!(sender.await.unwrap(), Publication::Closed);
        peer.abort();
    }
}
