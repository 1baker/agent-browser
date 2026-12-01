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
    addr: SocketAddr,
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
        if let Some(proxy_port) = stream_proxy_port(&request) {
            handle_ws_stream_proxy(stream, proxy_port).await;
            return;
        }
    }
    // Ordinary streams can only handshake directly with their own lane.
    // They never enter the shared HTTP router or use the peer-stream proxy.
    handle_ws_client(
        stream,
        addr,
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

async fn accept_origin_checked_ws(
    stream: tokio::net::TcpStream,
    ordinary: Option<&OrdinaryClient>,
) -> Option<tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>> {
    #[allow(clippy::result_large_err)]
    let callback =
        |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
         resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if ordinary.is_some_and(|(admit, lane)| {
                !admit(lane) || req.uri().path_and_query().map(|path| path.as_str()) != Some("/")
            }) {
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

const RELAY_HOLD_POLL: std::time::Duration = std::time::Duration::from_millis(50);

async fn handle_ws_stream_proxy(stream: tokio::net::TcpStream, port: u16) {
    relay_with_global_hold(stream, port, || {
        crate::native::guarded_broker::private_receiver::stream_projection_guard(None)
    })
    .await;
}

async fn relay_with_global_hold(
    stream: tokio::net::TcpStream,
    port: u16,
    projection: impl Fn() -> Result<Box<dyn Send>, String>,
) {
    while_relay_clear(&projection, async {
        let Some(inbound) = accept_origin_checked_ws(stream, None).await else {
            return;
        };
        if projection().is_err() {
            return;
        }
        let Ok(Ok((outbound, _))) = tokio::time::timeout(
            PROJECTION_WRITE_TIMEOUT,
            tokio_tungstenite::connect_async(format!("ws://127.0.0.1:{port}/")),
        )
        .await
        else {
            return;
        };

        let (mut inbound_tx, mut inbound_rx) = inbound.split();
        let (mut outbound_tx, mut outbound_rx) = outbound.split();
        loop {
            tokio::select! {
                from_browser = inbound_rx.next() => {
                    let Some(Ok(message)) = from_browser else { break; };
                    if !relay_send(&mut outbound_tx, message, &projection).await {
                        break;
                    }
                }
                from_stream = outbound_rx.next() => {
                    let Some(Ok(message)) = from_stream else { break; };
                    if !relay_send(&mut inbound_tx, message, &projection).await {
                        break;
                    }
                }
            }
        }
    })
    .await;
}

async fn while_relay_clear(
    projection: &impl Fn() -> Result<Box<dyn Send>, String>,
    forward: impl std::future::Future<Output = ()>,
) {
    if projection().is_err() {
        return;
    }
    let watch_hold = async {
        let mut timer = tokio::time::interval(RELAY_HOLD_POLL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            if projection().is_err() {
                break;
            }
        }
    };
    // Drop both sockets and any queued write when a global hold is observed.
    tokio::select! {
        biased;
        _ = watch_hold => {}
        _ = forward => {}
    }
}

async fn relay_send<S: futures_util::Sink<Message> + Unpin>(
    socket: &mut S,
    message: Message,
    projection: &impl Fn() -> Result<Box<dyn Send>, String>,
) -> bool {
    use std::{future::Future, task::Poll};

    let mut write = std::pin::pin!(socket.send(message));
    let guarded_write = std::future::poll_fn(|cx| {
        // Keep the real durable lease during each socket operation, without
        // making a stalled viewer prevent a private epoch from starting.
        let Ok(_lease) = projection() else {
            return Poll::Ready(false);
        };
        write.as_mut().poll(cx).map(|result| result.is_ok())
    });
    matches!(
        tokio::time::timeout(PROJECTION_WRITE_TIMEOUT, guarded_write).await,
        Ok(true)
    )
}

#[allow(clippy::result_large_err, clippy::too_many_arguments)]
async fn handle_ws_client(
    stream: tokio::net::TcpStream,
    _addr: SocketAddr,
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
            if !publish(&mut ws_tx, &client_slot, &permitted, data).await {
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
                            if !publish(&mut ws_tx, &client_slot, &permitted, data).await {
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

// Bound the socket write while retaining both the original lease and the slot
// read lock. A viewer cannot stall a replacement indefinitely.
async fn publish<S: futures_util::Sink<Message> + Unpin>(
    socket: &mut S,
    client_slot: &super::StreamClientSlot,
    permitted: &impl Fn() -> bool,
    data: Projection<String>,
) -> bool {
    if !permitted() {
        return false;
    }
    let slot = client_slot.read().await;
    let Ok(_projection) = data.lease(slot.as_ref()) else {
        return true;
    };
    permitted()
        && matches!(
            tokio::time::timeout(
                PROJECTION_WRITE_TIMEOUT,
                socket.send(Message::Text(data.value))
            )
            .await,
            Ok(Ok(()))
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::guarded_broker::private_receiver::projection_fixture::{
        client, Restriction,
    };
    use std::sync::atomic::AtomicBool;

    #[tokio::test]
    async fn relay_refuses_new_forwards_under_hold_and_recovers_on_a_new_connection() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tokio::{net::TcpListener, time::timeout};

        let hold = Arc::new(AtomicBool::new(false));
        let upstream = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let upstream_port = upstream.local_addr().unwrap().port();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let relay = tokio::spawn({
            let hold = hold.clone();
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    relay_with_global_hold(stream, upstream_port, || {
                        if hold.load(Ordering::Acquire) {
                            Err("private_epoch_held".into())
                        } else {
                            Ok(Box::new(()))
                        }
                    })
                    .await;
                }
            }
        });
        let url = format!("ws://{address}/");
        let serve = async {
            let (socket, _) = upstream.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            socket
                .send(Message::Text("synthetic upstream".into()))
                .await
                .unwrap();
        };
        let read = async {
            let (mut viewer, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            let message = viewer.next().await.unwrap().unwrap();
            assert_eq!(message.to_text().unwrap(), "synthetic upstream");
        };
        timeout(Duration::from_secs(2), async { tokio::join!(serve, read) })
            .await
            .unwrap();

        hold.store(true, Ordering::Release);
        assert!(timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url)
        )
        .await
        .unwrap()
        .is_err());
        assert!(timeout(Duration::from_millis(100), upstream.accept())
            .await
            .is_err());

        hold.store(false, Ordering::Release);
        timeout(Duration::from_secs(2), async {
            tokio::join!(
                async {
                    let (socket, _) = upstream.accept().await.unwrap();
                    let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                    socket
                        .send(Message::Text("new connection".into()))
                        .await
                        .unwrap();
                },
                async {
                    let (mut viewer, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
                    assert_eq!(
                        viewer.next().await.unwrap().unwrap().to_text().unwrap(),
                        "new connection"
                    );
                }
            )
        })
        .await
        .unwrap();
        relay.abort();
    }

    #[tokio::test]
    async fn global_hold_cuts_existing_relay_with_a_pending_write() {
        use std::{sync::atomic::Ordering, time::Duration};
        use tokio::{sync::oneshot, time::timeout};

        let hold = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(Notify::new());
        let delivered = Arc::new(AtomicBool::new(false));
        let (resume, release) = oneshot::channel();
        let relay = tokio::spawn({
            let hold = hold.clone();
            let entered = entered.clone();
            let delivered = delivered.clone();
            async move {
                let projection = || -> Result<Box<dyn Send>, String> {
                    if hold.load(Ordering::Acquire) {
                        Err("private_epoch_held".into())
                    } else {
                        Ok(Box::new(()))
                    }
                };
                while_relay_clear(&projection, async {
                    let sink = futures_util::sink::unfold(release, |release, _message| async {
                        entered.notify_one();
                        let _ = release.await;
                        delivered.store(true, Ordering::Release);
                        Ok::<_, std::io::Error>(oneshot::channel::<()>().1)
                    });
                    let mut sink = Box::pin(sink);
                    let _ = relay_send(
                        &mut sink,
                        Message::Text("queued synthetic frame".into()),
                        &projection,
                    )
                    .await;
                })
                .await;
            }
        });
        timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        hold.store(true, Ordering::Release);
        timeout(Duration::from_secs(1), relay)
            .await
            .unwrap()
            .unwrap();
        assert!(
            resume.send(()).is_err(),
            "the pending sink must already be dropped"
        );
        assert!(!delivered.load(Ordering::Acquire));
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
        assert!(!sender.await.unwrap());
        peer.abort();
    }
}
