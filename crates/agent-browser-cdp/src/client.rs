use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};

use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::sync::{broadcast, oneshot, Mutex, Notify};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use super::types::{CdpCommand, CdpEvent, CdpMessage};

mod privacy;
use privacy::PrivacyGate;
pub use privacy::{DurableRestriction, PrivateWindow};

/// Once-only Native restriction wiring. Registration is pure and restrictive;
/// it cannot supply task authority, release a journal hold or reset a gate.
static NATIVE_RESTRICTION: OnceLock<fn() -> Arc<dyn DurableRestriction>> = OnceLock::new();

pub fn install_native_restriction_factory(
    factory: fn() -> Arc<dyn DurableRestriction>,
) -> Result<(), &'static str> {
    NATIVE_RESTRICTION
        .set(factory)
        .map_err(|_| "private_epoch_factory_already_bound")
}

type PendingMap = Arc<StdMutex<HashMap<u64, oneshot::Sender<CdpMessage>>>>;

fn lock_pending(
    pending: &PendingMap,
) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<CdpMessage>>> {
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Default)]
struct SessionNavigation {
    loading: HashSet<String>,
    children: HashSet<String>,
}

#[derive(Default)]
struct NavigationTracker {
    sessions: StdMutex<HashMap<String, SessionNavigation>>,
    settled: Notify,
}

impl NavigationTracker {
    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, SessionNavigation>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_settled(&self, session_id: &str) -> bool {
        self.lock_sessions()
            .get(session_id)
            .is_none_or(|session| session.loading.is_empty())
    }

    async fn wait_until_settled(&self, session_id: &str) {
        loop {
            // notify_waiters reaches futures created before the state check,
            // including when the reader settles the session before our await.
            let settled = self.settled.notified();
            if self.is_settled(session_id) {
                return;
            }
            settled.await;
        }
    }

    fn observe(&self, event: &CdpEvent) {
        let session_id = match event.method.as_str() {
            "Target.detachedFromTarget" => event.params["sessionId"].as_str(),
            _ => event.session_id.as_deref(),
        };
        let Some(session_id) = session_id.filter(|id| !id.is_empty()) else {
            return;
        };
        let frame_id = event.params["frameId"].as_str();
        let wake = match event.method.as_str() {
            "Page.frameStartedLoading" => {
                if let Some(frame_id) = frame_id {
                    let mut sessions = self.lock_sessions();
                    let session = sessions.entry(session_id.to_owned()).or_default();
                    if !session.children.contains(frame_id) {
                        session.loading.insert(frame_id.to_owned());
                    }
                }
                false
            }
            "Page.frameStoppedLoading" => self.remove_loading_frame(session_id, frame_id),
            "Page.frameAttached" if event.params["parentFrameId"].is_string() => {
                self.mark_child(session_id, frame_id)
            }
            "Page.frameNavigated" if event.params["frame"]["parentId"].is_string() => {
                self.mark_child(session_id, event.params["frame"]["id"].as_str())
            }
            "Page.loadEventFired" => self
                .lock_sessions()
                .get_mut(session_id)
                .is_some_and(|session| !std::mem::take(&mut session.loading).is_empty()),
            "Target.detachedFromTarget" | "Inspector.detached" => self
                .lock_sessions()
                .remove(session_id)
                .is_some_and(|session| !session.loading.is_empty()),
            _ => false,
        };
        if wake {
            self.settled.notify_waiters();
        }
    }

    fn remove_loading_frame(&self, session_id: &str, frame_id: Option<&str>) -> bool {
        let Some(frame_id) = frame_id else {
            return false;
        };
        self.lock_sessions()
            .get_mut(session_id)
            .is_some_and(|session| session.loading.remove(frame_id) && session.loading.is_empty())
    }

    fn mark_child(&self, session_id: &str, frame_id: Option<&str>) -> bool {
        let Some(frame_id) = frame_id else {
            return false;
        };
        let mut sessions = self.lock_sessions();
        let session = sessions.entry(session_id.to_owned()).or_default();
        session.children.insert(frame_id.to_owned());
        session.loading.remove(frame_id) && session.loading.is_empty()
    }
}

struct PendingCommandRegistration {
    id: u64,
    pending: PendingMap,
    active: bool,
}

impl PendingCommandRegistration {
    fn insert(id: u64, sender: oneshot::Sender<CdpMessage>, pending: PendingMap) -> Self {
        lock_pending(&pending).insert(id, sender);
        Self {
            id,
            pending,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for PendingCommandRegistration {
    fn drop(&mut self) {
        if self.active {
            lock_pending(&self.pending).remove(&self.id);
        }
    }
}

const DEFAULT_COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Stable command-lifecycle failures for callers that need more than the
/// compatibility string returned by `send_command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CdpCommandError {
    PrivateWindow {
        code: &'static str,
    },
    Serialization {
        method: String,
        message: String,
    },
    Transport {
        method: String,
        message: String,
    },
    ResponseChannelClosed {
        method: String,
    },
    Timeout {
        method: String,
        timeout: std::time::Duration,
    },
    NavigationPending {
        method: String,
        timeout: std::time::Duration,
    },
    Protocol {
        method: String,
        message: String,
    },
}

impl std::fmt::Display for CdpCommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrivateWindow { code } => formatter.write_str(code),
            Self::Serialization { message, .. } => {
                write!(formatter, "Failed to serialize CDP command: {message}")
            }
            Self::Transport { message, .. } => {
                write!(formatter, "Failed to send CDP command: {message}")
            }
            Self::ResponseChannelClosed { .. } => {
                write!(formatter, "CDP response channel closed")
            }
            Self::Timeout { method, .. } => {
                write!(formatter, "CDP command timed out: {method}")
            }
            Self::NavigationPending { .. } => formatter.write_str("navigation_pending"),
            Self::Protocol { method, message } => {
                write!(formatter, "CDP error ({method}): {message}")
            }
        }
    }
}

impl std::error::Error for CdpCommandError {}

/// Interval between WebSocket ping frames sent to keep the connection alive
/// through intermediate proxies (reverse proxies, load balancers, service meshes).
const WS_KEEPALIVE_INTERVAL_SECS: u64 = 30;

/// Raw incoming CDP message (text) broadcast to all subscribers.
/// Used by the inspect proxy to forward responses and events to DevTools.
#[derive(Debug, Clone)]
pub struct RawCdpMessage {
    pub text: String,
    pub session_id: Option<String>,
}

pub struct CdpClient {
    ws_tx: Arc<
        Mutex<
            futures_util::stream::SplitSink<
                tokio_tungstenite::WebSocketStream<
                    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
                >,
                Message,
            >,
        >,
    >,
    next_id: AtomicU64,
    pending: PendingMap,
    navigation: Arc<NavigationTracker>,
    event_tx: broadcast::Sender<CdpEvent>,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    privacy: Arc<PrivacyGate>,
    _reader_handle: tokio::task::JoinHandle<()>,
    _keepalive_handle: tokio::task::JoinHandle<()>,
}

impl CdpClient {
    pub async fn connect(url: &str) -> Result<Self, String> {
        Self::connect_with_headers(url, None).await
    }

    pub async fn connect_with_headers(
        url: &str,
        headers: Option<Vec<(String, String)>>,
    ) -> Result<Self, String> {
        if let Some(factory) = NATIVE_RESTRICTION.get() {
            return Self::connect_with_restriction(url, headers, factory()).await;
        }
        Self::connect_with_privacy(url, headers, PrivacyGate::new()).await
    }

    /// Native supplies the source-owned resource restriction before any socket,
    /// reader, event or target observation. This grants no action authority.
    pub async fn connect_with_restriction(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        restriction: Arc<dyn DurableRestriction>,
    ) -> Result<Self, String> {
        let _construction = restriction.command().map_err(str::to_owned)?;
        Self::connect_with_privacy(
            url,
            headers,
            PrivacyGate::with_restriction(Some(restriction)),
        )
        .await
    }

    async fn connect_with_privacy(
        url: &str,
        headers: Option<Vec<(String, String)>>,
        privacy: Arc<PrivacyGate>,
    ) -> Result<Self, String> {
        let mut request = url
            .into_client_request()
            .map_err(|e| format!("Invalid WebSocket URL: {}", e))?;

        if let Some(hdrs) = headers {
            let req_headers = request.headers_mut();
            for (key, value) in hdrs {
                if let (Ok(name), Ok(val)) = (
                    key.parse::<tokio_tungstenite::tungstenite::http::header::HeaderName>(),
                    value.parse::<tokio_tungstenite::tungstenite::http::header::HeaderValue>(),
                ) {
                    req_headers.insert(name, val);
                }
            }
        }

        let ws_config = WebSocketConfig {
            max_message_size: None,
            max_frame_size: None,
            ..Default::default()
        };

        let (ws_stream, _) =
            tokio_tungstenite::connect_async_with_config(request, Some(ws_config), false)
                .await
                .map_err(|e| format!("CDP WebSocket connect failed: {}", e))?;

        enable_tcp_keepalive(ws_stream.get_ref());

        let (ws_tx, mut ws_rx) = ws_stream.split();
        let ws_tx = Arc::new(Mutex::new(ws_tx));

        let pending: PendingMap = Arc::new(StdMutex::new(HashMap::new()));
        let (event_tx, _) = broadcast::channel(4096);
        let (raw_tx, _) = broadcast::channel(4096);
        let reader_privacy = privacy.clone();

        let navigation = Arc::new(NavigationTracker::default());
        let reader_navigation = navigation.clone();
        let pending_clone = pending.clone();
        let event_tx_clone = event_tx.clone();
        let raw_tx_clone = raw_tx.clone();

        // Notify used to stop the keepalive task when the reader loop exits.
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);

        let reader_handle = tokio::spawn(async move {
            while let Some(msg) = ws_rx.next().await {
                // Accept both Text and Binary frames — remote CDP proxies
                // (e.g. Browserless) may send responses as Binary frames.
                let msg = match msg {
                    Ok(Message::Text(text)) => text,
                    Ok(Message::Binary(data)) => match String::from_utf8(data) {
                        Ok(text) => text,
                        Err(_) => continue,
                    },
                    Ok(Message::Close(frame)) => {
                        reader_privacy.publish(|| {
                            if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                                let reason = frame
                                    .as_ref()
                                    .map(|f| format!("code={}, reason={}", f.code, f.reason))
                                    .unwrap_or_else(|| "no frame".to_string());
                                let _ = writeln!(
                                    std::io::stderr(),
                                    "[cdp] WebSocket Close: {}",
                                    reason
                                );
                            }
                        });
                        break;
                    }
                    Ok(Message::Pong(_)) => continue,
                    Ok(_) => continue,
                    Err(e) => {
                        reader_privacy.publish(|| {
                            if std::env::var("AGENT_BROWSER_DEBUG").is_ok() {
                                let _ = writeln!(std::io::stderr(), "[cdp] WebSocket Error: {}", e);
                            }
                        });
                        break;
                    }
                };

                // Broadcast raw message for inspect proxy subscribers before typed parse,
                // so messages with negative IDs (used by the inspect proxy) are still delivered.
                reader_privacy.publish(|| {
                    if raw_tx_clone.receiver_count() > 0 {
                        let session_id = serde_json::from_str::<serde_json::Value>(&msg)
                            .ok()
                            .and_then(|v| v.get("sessionId")?.as_str().map(String::from));
                        let _ = raw_tx_clone.send(RawCdpMessage {
                            text: msg.clone(),
                            session_id,
                        });
                    }
                });

                let parsed: CdpMessage = match serde_json::from_str(&msg) {
                    Ok(m) => m,
                    // Expected for inspect proxy messages with negative IDs
                    // (CdpMessage.id is u64); handled via raw broadcast above.
                    Err(_) => continue,
                };

                if let Some(id) = parsed.id {
                    // Response to a command
                    let mut pending = lock_pending(&pending_clone);
                    if let Some(tx) = pending.remove(&id) {
                        let _ = tx.send(parsed);
                    }
                } else if let Some(ref method) = parsed.method {
                    // Event
                    let event = CdpEvent {
                        method: method.clone(),
                        params: parsed.params.clone().unwrap_or(Value::Null),
                        session_id: parsed.session_id.clone(),
                    };
                    // Keep internal loading state current even when the event
                    // cannot be published. The tracker retains only IDs.
                    reader_navigation.observe(&event);
                    reader_privacy.publish(|| {
                        let _ = event_tx_clone.send(event);
                    });
                }
            }

            // Reader loop exited (connection closed or error). Drop all pending
            // command senders so callers get an immediate channel-closed error
            // instead of waiting for the 30-second timeout.
            lock_pending(&pending_clone).clear();

            // Stop the keepalive task — the connection is gone.
            let _ = cancel_tx.send(true);
        });

        // Spawn a keepalive task that sends WebSocket Ping frames at a regular
        // interval. This prevents intermediate proxies (Envoy, nginx, OpenResty,
        // cloud load balancers) from closing idle WebSocket connections. If the
        // send fails, the connection is dead and we stop pinging.
        let keepalive_tx = ws_tx.clone();
        let keepalive_handle = tokio::spawn(async move {
            let interval = std::time::Duration::from_secs(WS_KEEPALIVE_INTERVAL_SECS);
            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = cancel_rx.changed() => break,
                }
                let mut tx = keepalive_tx.lock().await;
                if tx.send(Message::Ping(Vec::new())).await.is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            ws_tx,
            next_id: AtomicU64::new(1),
            pending,
            navigation,
            event_tx,
            raw_tx,
            privacy,
            _reader_handle: reader_handle,
            _keepalive_handle: keepalive_handle,
        })
    }

    /// Replacement for the existing manager reconnect route; never browser authority.
    pub async fn reconnect_replacement(&self, url: &str) -> Result<Self, String> {
        let reservation = self.privacy.reserve_reconnect().map_err(str::to_owned)?;
        let replacement = Self::connect_with_privacy(
            url,
            None,
            PrivacyGate::pending_replacement(self.privacy.restriction()),
        )
        .await?;
        reservation
            .commit(&replacement.privacy)
            .map_err(str::to_owned)?;
        Ok(replacement)
    }

    pub async fn send_command(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.send_command_with_timeout(method, params, session_id, DEFAULT_COMMAND_TIMEOUT)
            .await
            .map_err(|error| error.to_string())
    }

    /// Reserve the already owned client's private transport window.
    /// Native identity, task authority and private-field safety remain the
    /// caller's responsibility; this mechanical permit cannot replace them.
    pub fn begin_private_window(
        &self,
        session: &str,
        deadline: std::time::Instant,
    ) -> Result<PrivateWindow, String> {
        self.privacy.begin(session, deadline).map_err(str::to_owned)
    }

    /// Private response path for the Native owner's already admitted window.
    /// Callers must keep returned data within that private owner process.
    pub async fn send_private_command(
        &self,
        window: &PrivateWindow,
        method: &str,
        params: Option<Value>,
        timeout: std::time::Duration,
    ) -> Result<Value, CdpCommandError> {
        let mut activity = self
            .privacy
            .private(window)
            .map_err(|code| CdpCommandError::PrivateWindow { code })?;
        let refused = || CdpCommandError::PrivateWindow {
            code: "cdp_private_command_unknown",
        };
        let result = async {
            let remaining = self.privacy.check(window).map_err(|_| refused())?;
            if timeout.is_zero() {
                return Err(refused());
            }
            let deadline = std::time::Instant::now()
                .checked_add(timeout.min(remaining))
                .ok_or_else(refused)?
                .min(window.deadline());
            let deadline = tokio::time::Instant::from_std(deadline);
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let command = CdpCommand {
                id,
                method: method.to_owned(),
                params,
                session_id: Some(window.session().to_owned()),
            };
            let frame = serde_json::to_string(&command).map_err(|_| refused())?;
            let (sender, receiver) = oneshot::channel();
            let mut registration =
                PendingCommandRegistration::insert(id, sender, self.pending.clone());
            let send = async {
                let mut socket = self.ws_tx.lock().await;
                self.privacy.check(window).map_err(|_| refused())?;
                if tokio::time::Instant::now() >= deadline {
                    return Err(refused());
                }
                socket
                    .send(Message::Text(frame))
                    .await
                    .map_err(|_| refused())
            };
            tokio::time::timeout_at(deadline, send)
                .await
                .map_err(|_| refused())??;
            let response = tokio::time::timeout_at(deadline, receiver)
                .await
                .map_err(|_| refused())?
                .map_err(|_| refused())?;
            // Tokio polls a ready inner future before its timer. A queued
            // reply must not turn an expired shorter command into success.
            if tokio::time::Instant::now() >= deadline {
                return Err(refused());
            }
            registration.disarm();
            activity.settle();
            self.privacy.check(window).map_err(|_| refused())?;
            if response.error.is_some() {
                return Err(refused());
            }
            Ok(response.result.unwrap_or(Value::Null))
        }
        .await;
        if result.is_err() {
            self.privacy.hold();
        }
        result
    }

    /// Sends one CDP command with a caller-selected transport deadline.
    ///
    /// The pending response registration is removed on response, timeout,
    /// transport failure, channel closure, or external future cancellation.
    pub async fn send_command_with_timeout(
        &self,
        method: &str,
        params: Option<Value>,
        session_id: Option<&str>,
        timeout: std::time::Duration,
    ) -> Result<Value, CdpCommandError> {
        let mut activity = self
            .privacy
            .ordinary(false)
            .map_err(|code| CdpCommandError::PrivateWindow { code })?;
        let session_id = session_id.filter(|id| !id.is_empty());
        let started = session_id
            .filter(|_| method.starts_with("Input.dispatch") || method == "Input.insertText")
            .map(|_| Instant::now());
        let remaining =
            || started.map_or(timeout, |started| timeout.saturating_sub(started.elapsed()));
        if let Some(session_id) = session_id.filter(|_| started.is_some()) {
            if !self.navigation.is_settled(session_id)
                && (tokio::time::timeout(
                    remaining(),
                    self.navigation.wait_until_settled(session_id),
                )
                .await
                .is_err()
                    || remaining().is_zero())
            {
                activity.settle();
                return Err(CdpCommandError::NavigationPending {
                    method: method.to_owned(),
                    timeout,
                });
            }
        }

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let method_name = method.to_string();

        let cmd = CdpCommand {
            id,
            method: method_name.clone(),
            params,
            session_id: session_id.map(str::to_owned),
        };

        let json = serde_json::to_string(&cmd).map_err(|error| {
            activity.settle();
            CdpCommandError::Serialization {
                method: method_name.clone(),
                message: error.to_string(),
            }
        })?;

        let (tx, rx) = oneshot::channel();

        let mut registration = PendingCommandRegistration::insert(id, tx, self.pending.clone());

        let send = async {
            let mut ws_tx = self.ws_tx.lock().await;
            ws_tx.send(Message::Text(json)).await
        };
        let send_result = if started.is_some() {
            tokio::time::timeout(remaining(), send)
                .await
                .map_err(|_| CdpCommandError::Timeout {
                    method: method_name.clone(),
                    timeout,
                })?
        } else {
            send.await
        };
        send_result.map_err(|error| CdpCommandError::Transport {
            method: method_name.clone(),
            message: error.to_string(),
        })?;

        let response = match tokio::time::timeout(remaining(), rx).await {
            Ok(Ok(resp)) => {
                registration.disarm();
                activity.settle();
                resp
            }
            Ok(Err(_)) => {
                return Err(CdpCommandError::ResponseChannelClosed {
                    method: method_name,
                })
            }
            Err(_) => {
                return Err(CdpCommandError::Timeout {
                    method: method_name,
                    timeout,
                });
            }
        };

        if let Some(error) = response.error {
            return Err(CdpCommandError::Protocol {
                method: method_name,
                message: error.to_string(),
            });
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.event_tx.subscribe()
    }

    /// A private epoch permanently fences this client's public event/raw
    /// projection. Consumers must report lost continuity, never fake a cursor.
    pub fn public_observations_available(&self) -> bool {
        self.privacy.public_observations_available()
    }

    /// Return the original Native projection scope for a local relay binding.
    pub fn relay_scope(&self) -> Option<(&str, (u64, u64))> {
        self.privacy.relay_scope()
    }

    /// Keep this guard through cached/queued publication, not just a boolean
    /// precheck. It excludes new private entry until the consumer finishes.
    pub fn public_projection_guard(&self) -> Result<Box<dyn Send>, String> {
        self.privacy
            .projection()
            .map(|guard| Box::new(guard) as Box<dyn Send>)
            .map_err(str::to_owned)
    }

    #[cfg(test)]
    async fn pending_command_count(&self) -> usize {
        lock_pending(&self.pending).len()
    }

    /// Subscribe to all raw incoming CDP messages (responses + events).
    /// Used by the inspect proxy to forward traffic to the DevTools frontend.
    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }

    /// Create a lightweight handle for the inspect WebSocket proxy.
    /// Contains only what's needed to forward messages bidirectionally.
    pub fn inspect_handle(&self) -> InspectProxyHandle {
        InspectProxyHandle {
            ws_tx: self.ws_tx.clone(),
            raw_tx: self.raw_tx.clone(),
            privacy: self.privacy.clone(),
        }
    }

    pub async fn send_command_typed<P: serde::Serialize, R: serde::de::DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        session_id: Option<&str>,
    ) -> Result<R, String> {
        let params_value = serde_json::to_value(params)
            .map_err(|e| format!("Failed to serialize params: {}", e))?;
        let result = self
            .send_command(method, Some(params_value), session_id)
            .await?;
        serde_json::from_value(result)
            .map_err(|e| format!("Failed to deserialize CDP response for {}: {}", method, e))
    }

    pub async fn send_command_no_params(
        &self,
        method: &str,
        session_id: Option<&str>,
    ) -> Result<Value, String> {
        self.send_command(method, None, session_id).await
    }

    /// Send raw JSON through the WebSocket without tracking a response.
    /// Used by the inspect proxy to forward DevTools frontend messages.
    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        send_raw_guarded(&self.ws_tx, &self.privacy, json).await
    }
}

impl Drop for CdpClient {
    fn drop(&mut self) {
        // JoinHandle::drop detaches a task. Abort both background tasks so a
        // short-lived client also releases its WebSocket and keepalive state.
        self._reader_handle.abort();
        self._keepalive_handle.abort();
    }
}

type WsTx = Arc<
    Mutex<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            Message,
        >,
    >,
>;

async fn send_raw_guarded(
    socket: &WsTx,
    privacy: &Arc<PrivacyGate>,
    json: String,
) -> Result<(), String> {
    let mut activity = privacy.ordinary(true).map_err(str::to_owned)?;
    let mut socket = socket.lock().await;
    socket
        .send(Message::Text(json))
        .await
        .map_err(|error| format!("Failed to send raw CDP message: {error}"))?;
    activity.settle();
    Ok(())
}

/// Lightweight handle for the inspect WebSocket proxy, holding only
/// the cloneable parts of CdpClient needed for bidirectional message forwarding.
pub struct InspectProxyHandle {
    ws_tx: WsTx,
    raw_tx: broadcast::Sender<RawCdpMessage>,
    privacy: Arc<PrivacyGate>,
}

impl InspectProxyHandle {
    pub fn public_projection_guard(&self) -> Result<Box<dyn Send>, String> {
        self.privacy
            .projection()
            .map(|guard| Box::new(guard) as Box<dyn Send>)
            .map_err(str::to_owned)
    }

    pub async fn send_raw(&self, json: String) -> Result<(), String> {
        send_raw_guarded(&self.ws_tx, &self.privacy, json).await
    }

    pub fn subscribe_raw(&self) -> broadcast::Receiver<RawCdpMessage> {
        self.raw_tx.subscribe()
    }
}

/// Enable TCP SO_KEEPALIVE on the underlying socket of a WebSocket connection.
/// This is best-effort: failures are silently ignored since the WebSocket-level
/// Ping keepalive provides the primary connection liveness mechanism.
fn enable_tcp_keepalive(stream: &tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>) {
    let tcp_stream = match stream {
        tokio_tungstenite::MaybeTlsStream::Plain(s) => s,
        tokio_tungstenite::MaybeTlsStream::Rustls(s) => s.get_ref().0,
        _ => return,
    };

    // SockRef borrows the fd without taking ownership.
    let sock = socket2::SockRef::from(tcp_stream);
    let keepalive = socket2::TcpKeepalive::new().with_time(std::time::Duration::from_secs(30));

    // with_interval sets TCP_KEEPINTVL — the time between probes after the
    // first keepalive probe goes unanswered. Available on most platforms
    // (Linux, macOS, Windows, FreeBSD, etc.) but not OpenBSD or Haiku.
    #[cfg(not(any(target_os = "openbsd", target_os = "haiku")))]
    let keepalive = keepalive.with_interval(std::time::Duration::from_secs(10));

    let _ = sock.set_tcp_keepalive(&keepalive);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use futures_util::{SinkExt, StreamExt};
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::{CdpClient, CdpCommandError};

    #[tokio::test]
    async fn reconnect_refuses_private_before_transport_or_url_parsing() {
        let (client, server, _) = replying_peer().await;
        let window = client
            .begin_private_window(
                "PUBLIC-original-page",
                std::time::Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            client
                .reconnect_replacement("PUBLIC-invalid-websocket-url")
                .await
                .err()
                .as_deref(),
            Some("cdp_private_reconnect_unavailable")
        );
        drop(window);
        server.abort();
    }

    #[tokio::test]
    async fn reconnect_clean_success_retires_old_client_before_new_commands() {
        let (old, old_server, mut old_received) = replying_peer().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let message = ws.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(message.to_text().unwrap()).unwrap();
            ws.send(Message::Text(
                json!({"id":command["id"],"result":{"PUBLIC":"replacement"}}).to_string(),
            ))
            .await
            .unwrap();
        });
        let new = old
            .reconnect_replacement(&format!("ws://{address}"))
            .await
            .unwrap();
        assert!(!old.public_observations_available());
        assert!(old
            .send_command("PUBLIC.noDispatch", None, None)
            .await
            .is_err());
        assert!(old_received.try_recv().is_err());
        assert_eq!(
            new.send_command("Runtime.evaluate", None, Some("PUBLIC-page"))
                .await
                .unwrap(),
            json!({"PUBLIC":"replacement"})
        );
        server.await.unwrap();
        old_server.abort();
    }

    #[tokio::test]
    async fn reconnect_failed_clean_connect_releases_only_reservation() {
        let (old, server, _) = replying_peer().await;
        assert!(old
            .reconnect_replacement("PUBLIC-invalid-url")
            .await
            .is_err());
        assert!(old.public_observations_available());
        let window = old
            .begin_private_window(
                "PUBLIC-page",
                std::time::Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        window.complete().unwrap();
        assert_eq!(
            old.reconnect_replacement("PUBLIC-invalid-url")
                .await
                .err()
                .as_deref(),
            Some("cdp_private_reconnect_unavailable")
        );
        server.abort();
    }

    // Hold the public fake handshake at a deterministic barrier, not a sleep.
    async fn blocked_reconnect_peer() -> (
        String,
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, accepted) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            seen.send(()).unwrap();
            if released.await.is_ok() {
                let _ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                std::future::pending::<()>().await;
            }
        });
        (format!("ws://{address}"), server, accepted, release)
    }

    #[tokio::test]
    async fn reconnect_cancellation_excludes_private_begin_then_restores_clean_gate() {
        let (old, old_server, _) = replying_peer().await;
        let old = Arc::new(old);
        let (url, server, accepted, _release) = blocked_reconnect_peer().await;
        let held = old.clone();
        let task = tokio::spawn(async move { held.reconnect_replacement(&url).await });
        accepted.await.unwrap();
        assert!(old
            .begin_private_window(
                "PUBLIC-page",
                std::time::Instant::now() + Duration::from_secs(5)
            )
            .is_err());
        assert_eq!(
            old.reconnect_replacement("PUBLIC-invalid-url")
                .await
                .err()
                .as_deref(),
            Some("cdp_private_reconnect_unavailable")
        );
        task.abort();
        assert!(matches!(task.await, Err(error) if error.is_cancelled()));
        assert!(old.public_observations_available());
        let window = old
            .begin_private_window(
                "PUBLIC-page",
                std::time::Instant::now() + Duration::from_secs(5),
            )
            .unwrap();
        window.complete().unwrap();
        server.abort();
        old_server.abort();
    }

    #[tokio::test]
    async fn reconnect_late_hold_cannot_publish_a_fresh_unfenced_client() {
        let (old, old_server, _) = replying_peer().await;
        let old = Arc::new(old);
        let (url, server, accepted, release) = blocked_reconnect_peer().await;
        let held = old.clone();
        let task = tokio::spawn(async move { held.reconnect_replacement(&url).await });
        accepted.await.unwrap();
        old.privacy.hold();
        release.send(()).unwrap();
        assert_eq!(
            task.await.unwrap().err().as_deref(),
            Some("cdp_private_reconnect_unavailable")
        );
        assert!(old
            .send_command("PUBLIC.noDispatch", None, None)
            .await
            .is_err());
        assert!(!old.public_observations_available());
        assert!(old
            .begin_private_window(
                "PUBLIC-page",
                std::time::Instant::now() + Duration::from_secs(5)
            )
            .is_err());
        server.abort();
        old_server.abort();
    }

    async fn replying_peer() -> (
        CdpClient,
        tokio::task::JoinHandle<()>,
        tokio::sync::mpsc::UnboundedReceiver<serde_json::Value>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sent, received) = tokio::sync::mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = websocket.next().await {
                let command: serde_json::Value = serde_json::from_str(&text).unwrap();
                sent.send(command.clone()).unwrap();
                websocket
                    .send(Message::Text(
                        json!({"id":command["id"],"result":{"ack":true}}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        (client, server, received)
    }

    #[tokio::test]
    async fn empty_private_session_refuses_without_poisoning_valid_entry() {
        let (client, server, mut received) = replying_peer().await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        assert_eq!(
            client.begin_private_window("", deadline).err().as_deref(),
            Some("cdp_private_window_invalid")
        );
        let window = client.begin_private_window("page", deadline).unwrap();
        assert_eq!(
            client
                .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        assert_eq!(received.recv().await.unwrap()["sessionId"], "page");
        window.complete().unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn second_private_begin_refuses_without_replacing_the_live_permit() {
        let (client, server, mut received) = replying_peer().await;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let window = client
            .begin_private_window("original-page", deadline)
            .unwrap();
        assert_eq!(
            client
                .begin_private_window("other-page", deadline)
                .err()
                .as_deref(),
            Some("cdp_private_window_unavailable")
        );
        assert_eq!(
            client
                .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        assert_eq!(received.recv().await.unwrap()["sessionId"], "original-page");
        window.complete().unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn ordinary_inflight_refuses_private_entry_until_the_reply_settles() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, on_wire) = tokio::sync::oneshot::channel();
        let (release, reply) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = websocket.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            seen.send(()).unwrap();
            reply.await.unwrap();
            websocket
                .send(Message::Text(
                    json!({"id":command["id"],"result":{"ack":true}}).to_string(),
                ))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let client = std::sync::Arc::new(
            CdpClient::connect(&format!("ws://{address}"))
                .await
                .unwrap(),
        );
        let ordinary_client = client.clone();
        let command = tokio::spawn(async move {
            ordinary_client
                .send_command("Runtime.evaluate", None, Some("page"))
                .await
        });
        on_wire.await.unwrap();
        assert_eq!(
            client
                .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
                .err()
                .as_deref(),
            Some("cdp_private_window_unavailable")
        );
        release.send(()).unwrap();
        assert_eq!(command.await.unwrap().unwrap(), json!({"ack":true}));
        client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap()
            .complete()
            .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn ordinary_timeout_refuses_private_entry_but_preserves_ordinary_calls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket.next().await.unwrap().unwrap(); // Original reply deliberately lost.
            let second = websocket.next().await.unwrap().unwrap();
            let second: serde_json::Value =
                serde_json::from_str(second.to_text().unwrap()).unwrap();
            websocket
                .send(Message::Text(
                    json!({"id":second["id"],"result":{"ack":true}}).to_string(),
                ))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        assert!(matches!(
            client
                .send_command_with_timeout(
                    "Runtime.evaluate",
                    None,
                    Some("page"),
                    Duration::from_millis(25)
                )
                .await,
            Err(CdpCommandError::Timeout { .. })
        ));
        assert_eq!(client.pending_command_count().await, 0);
        assert_eq!(
            client
                .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
                .err()
                .as_deref(),
            Some("cdp_private_window_unavailable")
        );
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("page"))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        server.abort();
    }

    #[tokio::test]
    async fn zero_private_timeout_never_dispatches_and_retains_hold() {
        let (client, server, mut received) = replying_peer().await;
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("page"))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        assert_eq!(received.recv().await.unwrap()["method"], "Runtime.evaluate");
        let window = client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let error = client
            .send_private_command(&window, "Input.insertText", None, Duration::ZERO)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cdp_private_command_unknown");
        assert!(window.complete().is_err());
        assert!(client
            .send_command("Runtime.evaluate", None, Some("page"))
            .await
            .is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn completion_after_expiry_refuses_and_never_reopens_commands() {
        let (client, server, mut received) = replying_peer().await;
        client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap()
            .complete()
            .unwrap();
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("page"))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        received.recv().await.unwrap();
        let window = client
            .begin_private_window(
                "page",
                std::time::Instant::now() + Duration::from_millis(25),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(window.complete().is_err());
        assert!(client
            .send_command("Runtime.evaluate", None, Some("page"))
            .await
            .is_err());
        assert_eq!(
            client
                .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
                .err()
                .as_deref(),
            Some("cdp_private_window_unavailable")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn private_window_refuses_an_ordinary_peer_before_wire_dispatch() {
        let (client, server, mut received) = replying_peer().await;
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("original-page"))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        assert_eq!(received.recv().await.unwrap()["method"], "Runtime.evaluate");
        let _window = client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .expect("the owned idle client can reserve a private window");
        assert!(client
            .send_command("Page.captureScreenshot", None, Some("original-page"))
            .await
            .is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn private_window_suppresses_raw_and_typed_event_projection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for marker in ["PUBLIC_CONTROL", "PUBLIC_FIXTURE_PRIVATE_MARKER"] {
                let command = websocket.next().await.unwrap().unwrap();
                let command: serde_json::Value =
                    serde_json::from_str(command.to_text().unwrap()).unwrap();
                websocket.send(Message::Text(json!({"method":"Runtime.exceptionThrown", "sessionId":"original-page", "params":{"description":marker}}).to_string())).await.unwrap();
                websocket
                    .send(Message::Text(
                        json!({"id":command["id"], "result":{"ack":true}}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut raw = client.subscribe_raw();
        let mut events = client.subscribe();
        client
            .send_command("Runtime.evaluate", None, Some("original-page"))
            .await
            .unwrap();
        assert!(raw.recv().await.unwrap().text.contains("PUBLIC_CONTROL"));
        assert!(raw.recv().await.unwrap().text.contains("\"ack\":true"));
        assert_eq!(
            events.recv().await.unwrap().params["description"],
            "PUBLIC_CONTROL"
        );
        let window = client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(
            client
                .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        // The private reply follows its event on the socket. A live reader has
        // processed both, while these already-proven public receivers stay empty.
        assert!(matches!(
            raw.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn private_window_refuses_both_raw_send_routes() {
        let (client, server, mut received) = replying_peer().await;
        client
            .send_command("Runtime.evaluate", None, Some("original-page"))
            .await
            .unwrap();
        assert_eq!(received.recv().await.unwrap()["method"], "Runtime.evaluate");
        let inspect = client.inspect_handle();
        let _window = client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        let frame = json!({"id":-1,"method":"Page.captureScreenshot"}).to_string();
        assert!(client.send_raw(frame.clone()).await.is_err());
        assert!(inspect.send_raw(frame).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn untracked_raw_traffic_cannot_be_called_quiet_for_private_entry() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket.next().await.unwrap().unwrap();
            seen.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        client
            .send_raw(
                json!({"id":-1,"method":"Runtime.evaluate","params":{"expression":"true"}})
                    .to_string(),
            )
            .await
            .unwrap();
        received.await.unwrap();
        assert!(client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1)
            )
            .is_err());
        server.abort();
    }

    #[tokio::test]
    async fn private_response_reaches_only_its_owner() {
        let (client, server, mut received) = replying_peer().await;
        let mut raw = client.subscribe_raw();
        client
            .send_command("Runtime.evaluate", None, Some("original-page"))
            .await
            .unwrap();
        received.recv().await.unwrap();
        assert!(raw.recv().await.unwrap().text.contains("\"ack\":true"));
        let window = client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        assert_eq!(
            client
                .send_private_command(
                    &window,
                    "Runtime.evaluate",
                    Some(json!({"expression":"PUBLIC_FIXTURE_PRIVATE_MARKER"})),
                    Duration::from_secs(1)
                )
                .await
                .unwrap(),
            json!({"ack":true})
        );
        assert_eq!(received.recv().await.unwrap()["sessionId"], "original-page");
        assert!(matches!(
            raw.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn known_completion_restores_commands_but_not_late_event_projection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            for index in 0..2 {
                let command = websocket.next().await.unwrap().unwrap();
                let command: serde_json::Value =
                    serde_json::from_str(command.to_text().unwrap()).unwrap();
                if index == 1 {
                    websocket.send(Message::Text(json!({"method":"Runtime.consoleAPICalled","params":{"value":"PUBLIC_FIXTURE_PRIVATE_TAIL"}}).to_string())).await.unwrap();
                }
                websocket
                    .send(Message::Text(
                        json!({"id":command["id"],"result":{"ordinary":true}}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut raw = client.subscribe_raw();
        client
            .send_command("Runtime.evaluate", None, Some("original-page"))
            .await
            .unwrap();
        assert!(raw.recv().await.unwrap().text.contains("\"ordinary\":true"));
        let window = client
            .begin_private_window(
                "original-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        window.complete().unwrap();
        assert!(!client.public_observations_available());
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("original-page"))
                .await
                .unwrap(),
            json!({"ordinary":true})
        );
        assert!(matches!(
            raw.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn expired_entry_and_dropped_window_never_authorize_dispatch() {
        let (client, server, mut received) = replying_peer().await;
        client
            .send_command("Runtime.evaluate", None, Some("page"))
            .await
            .unwrap();
        assert_eq!(received.recv().await.unwrap()["method"], "Runtime.evaluate");
        assert!(client
            .begin_private_window("page", std::time::Instant::now())
            .is_err());
        let window = client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(1))
            .unwrap();
        drop(window);
        assert!(matches!(
            client
                .send_command_with_timeout(
                    "Runtime.evaluate",
                    None,
                    Some("page"),
                    Duration::from_secs(1)
                )
                .await,
            Err(CdpCommandError::PrivateWindow { .. })
        ));
        assert!(client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(1))
            .is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), received.recv())
                .await
                .is_err()
        );
        server.abort();
    }

    #[tokio::test]
    async fn original_private_deadline_holds_a_lost_reply_without_replay() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket.next().await.unwrap().unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(250), websocket.next())
                    .await
                    .is_err()
            );
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let start = std::time::Instant::now();
        let window = client
            .begin_private_window("page", start + Duration::from_millis(100))
            .unwrap();
        let error = client
            .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(error.to_string(), "cdp_private_command_unknown");
        assert!(window.complete().is_err());
        assert!(matches!(
            client
                .send_command_with_timeout(
                    "Runtime.evaluate",
                    None,
                    Some("page"),
                    Duration::from_secs(1)
                )
                .await,
            Err(CdpCommandError::PrivateWindow { .. })
        ));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn private_protocol_errors_never_project_exception_text() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let ordinary = websocket.next().await.unwrap().unwrap();
            let ordinary: serde_json::Value =
                serde_json::from_str(ordinary.to_text().unwrap()).unwrap();
            websocket
                .send(Message::Text(
                    json!({"id":ordinary["id"],"result":{"ack":true}}).to_string(),
                ))
                .await
                .unwrap();
            let command = websocket.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            websocket.send(Message::Text(json!({"id":command["id"],"error":{"message":"PUBLIC_FIXTURE_PRIVATE_EXCEPTION"}}).to_string())).await.unwrap();
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut raw = client.subscribe_raw();
        client
            .send_command("Runtime.evaluate", None, Some("page"))
            .await
            .unwrap();
        assert!(raw.recv().await.unwrap().text.contains("\"ack\":true"));
        let window = client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(1))
            .unwrap();
        let error = client
            .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cdp_private_command_unknown");
        assert!(!format!("{error:?}").contains("PUBLIC_FIXTURE_PRIVATE_EXCEPTION"));
        assert!(matches!(
            raw.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));
        assert!(window.complete().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn foreign_window_refuses_without_poisoning_the_unrelated_client() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let _first = tokio_tungstenite::accept_async(first).await.unwrap();
            let (second, _) = listener.accept().await.unwrap();
            let mut second = tokio_tungstenite::accept_async(second).await.unwrap();
            let command = second.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            assert_eq!(command["method"], "Runtime.evaluate");
            second
                .send(Message::Text(
                    json!({"id":command["id"],"result":{"unrelated":true}}).to_string(),
                ))
                .await
                .unwrap();
        });
        let owner = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let unrelated = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let window = owner
            .begin_private_window(
                "owner-page",
                std::time::Instant::now() + Duration::from_secs(1),
            )
            .unwrap();
        let error = unrelated
            .send_private_command(
                &window,
                "Page.captureScreenshot",
                None,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "cdp_private_window_foreign_client");
        assert_eq!(
            unrelated
                .send_command("Runtime.evaluate", None, Some("other-page"))
                .await
                .unwrap(),
            json!({"unrelated":true})
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cancelled_private_future_holds_even_with_the_window_still_alive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (seen, received) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket.next().await.unwrap().unwrap();
            seen.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        let client = Arc::new(
            CdpClient::connect(&format!("ws://{address}"))
                .await
                .unwrap(),
        );
        let window = Arc::new(
            client
                .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
                .unwrap(),
        );
        let actor = client.clone();
        let permit = window.clone();
        let command = tokio::spawn(async move {
            actor
                .send_private_command(&permit, "Runtime.evaluate", None, Duration::from_secs(5))
                .await
        });
        received.await.unwrap();
        command.abort();
        let _ = command.await;
        assert_eq!(client.pending_command_count().await, 0);
        assert!(client
            .send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1))
            .await
            .is_err());
        assert!(matches!(
            client
                .send_command_with_timeout(
                    "Runtime.evaluate",
                    None,
                    Some("page"),
                    Duration::from_secs(1)
                )
                .await,
            Err(CdpCommandError::PrivateWindow { .. })
        ));
        server.abort();
    }

    #[tokio::test]
    async fn ready_reply_after_short_command_deadline_is_unknown_not_success() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (received, on_wire) = tokio::sync::oneshot::channel();
        let (release, emit) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = websocket.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            received.send(()).unwrap();
            emit.await.unwrap();
            websocket
                .send(Message::Text(
                    json!({"id":command["id"],"result":{"ack":true}}).to_string(),
                ))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let window = client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let outcome = {
            let command = client.send_private_command(
                &window,
                "Runtime.evaluate",
                None,
                Duration::from_millis(50),
            );
            tokio::pin!(command);
            tokio::select! {
                outcome = &mut command => panic!("reply must remain withheld: {outcome:?}"),
                result = on_wire => result.unwrap(),
            }
            assert_eq!(client.pending_command_count().await, 1);
            release.send(()).unwrap();
            // The reader removes the entry and delivers the reply under the
            // same lock. Do not poll the command future until both facts hold.
            tokio::time::timeout(Duration::from_secs(2), async {
                while client.pending_command_count().await != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("reader did not queue the registered reply");
            tokio::time::sleep(Duration::from_millis(100)).await;
            command.await
        };
        assert!(outcome.is_err());
        assert!(window.complete().is_err());
        server.abort();
    }

    #[tokio::test]
    async fn input_waits_out_inflight_navigation_then_fails_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (start, ready) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            ready.await.unwrap();
            websocket
                .send(Message::Text(
                    json!({
                        "method": "Page.frameStartedLoading",
                        "params": {"frameId": "F1"},
                        "sessionId": "S1"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();

            let mut input_frames = 0;
            while let Some(message) = websocket.next().await {
                if let Message::Text(text) = message.unwrap() {
                    let command: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let method = command["method"].as_str().unwrap();
                    if method.starts_with("Input.") {
                        input_frames += 1;
                    } else {
                        assert_eq!(method, "Runtime.evaluate");
                        websocket
                            .send(Message::Text(
                                json!({"id": command["id"], "result": {}}).to_string(),
                            ))
                            .await
                            .unwrap();
                        return input_frames;
                    }
                }
            }
            panic!("peer disconnected before the observation boundary");
        });

        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let mut events = client.subscribe();
        start.send(()).unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.method, "Page.frameStartedLoading");

        let budget = Duration::from_millis(300);
        let started = tokio::time::Instant::now();
        let error = client
            .send_command_with_timeout(
                "Input.dispatchMouseEvent",
                Some(json!({"type": "mouseWheel", "x": 1, "y": 1, "deltaX": 0, "deltaY": 10})),
                Some("S1"),
                budget,
            )
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        client
            .send_command_with_timeout("Runtime.evaluate", None, Some("S1"), Duration::from_secs(2))
            .await
            .unwrap();
        let input_frames = server.await.unwrap();

        assert_eq!(
            (error.to_string().as_str(), input_frames),
            ("navigation_pending", 0)
        );
        assert_eq!(
            error,
            CdpCommandError::NavigationPending {
                method: "Input.dispatchMouseEvent".to_owned(),
                timeout: budget,
            }
        );
        assert!(elapsed < budget + Duration::from_millis(100), "{elapsed:?}");
    }

    type NavigationPeer = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

    async fn navigation_peer() -> (
        CdpClient,
        NavigationPeer,
        tokio::sync::broadcast::Receiver<super::CdpEvent>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        let (client, peer) = tokio::join!(CdpClient::connect(&url), async {
            let (stream, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(stream).await.unwrap()
        });
        let client = client.unwrap();
        let events = client.subscribe();
        (client, peer, events)
    }

    async fn emit_navigation_event(
        peer: &mut NavigationPeer,
        events: &mut tokio::sync::broadcast::Receiver<super::CdpEvent>,
        event: serde_json::Value,
    ) {
        peer.send(Message::Text(event.to_string())).await.unwrap();
        let observed = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observed.method, event["method"].as_str().unwrap());
    }

    async fn expect_navigation_command(
        peer: &mut NavigationPeer,
        method: &str,
        respond: bool,
    ) -> serde_json::Value {
        let frame = tokio::time::timeout(Duration::from_secs(2), peer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let command: serde_json::Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(command["method"], method);
        if respond {
            peer.send(Message::Text(
                json!({"id": command["id"], "result": {"received": true}}).to_string(),
            ))
            .await
            .unwrap();
        }
        command
    }

    #[tokio::test]
    async fn navigation_releases_waiting_input_on_stop_load_or_detach() {
        for release in [
            json!({"method": "Page.frameStoppedLoading", "params": {"frameId": "F1"}, "sessionId": "S1"}),
            json!({"method": "Page.loadEventFired", "sessionId": "S1"}),
            json!({"method": "Target.detachedFromTarget", "params": {"sessionId": "S1"}, "sessionId": "parent"}),
            json!({"method": "Inspector.detached", "sessionId": "S1"}),
        ] {
            let (client, mut peer, mut events) = navigation_peer().await;
            emit_navigation_event(
                &mut peer,
                &mut events,
                json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F1"}, "sessionId": "S1"}),
            )
            .await;

            let budget = Duration::from_secs(2);
            let input =
                client.send_command_with_timeout("Input.insertText", None, Some("S1"), budget);
            tokio::pin!(input);
            assert!(futures_util::poll!(&mut input).is_pending());

            // The ungated command marks the wire boundary while input is waiting.
            let (barrier, _) = tokio::join!(
                client.send_command_with_timeout("Page.navigate", None, Some("S1"), budget),
                expect_navigation_command(&mut peer, "Page.navigate", true),
            );
            assert_eq!(barrier.unwrap()["received"], true);
            emit_navigation_event(&mut peer, &mut events, release).await;

            let (result, command) = tokio::join!(
                input,
                expect_navigation_command(&mut peer, "Input.insertText", true),
            );
            assert_eq!(result.unwrap()["received"], true);
            assert_eq!(command["sessionId"], "S1");
        }
    }

    #[tokio::test]
    async fn navigation_ignores_child_frames_and_isolates_sessions() {
        let (client, mut peer, mut events) = navigation_peer().await;
        for event in [
            json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F1"}, "sessionId": "S2"}),
            json!({"method": "Page.frameAttached", "params": {"frameId": "F2", "parentFrameId": "F1"}, "sessionId": "S1"}),
            json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F2"}, "sessionId": "S1"}),
            json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F3"}, "sessionId": "S1"}),
            json!({"method": "Page.frameNavigated", "params": {"frame": {"id": "F3", "parentId": "F1"}}, "sessionId": "S1"}),
        ] {
            emit_navigation_event(&mut peer, &mut events, event).await;
        }
        for session in [Some("S1"), None, Some("")] {
            let (result, command) = tokio::join!(
                client.send_command_with_timeout(
                    "Input.dispatchKeyEvent",
                    None,
                    session,
                    Duration::from_secs(1),
                ),
                expect_navigation_command(&mut peer, "Input.dispatchKeyEvent", true),
            );
            assert_eq!(result.unwrap()["received"], true);
            assert_eq!(
                command["sessionId"].as_str(),
                session.filter(|id| !id.is_empty())
            );
        }
    }

    #[tokio::test]
    async fn navigation_settles_during_private_publication_fence() {
        let (client, mut peer, mut events) = navigation_peer().await;
        emit_navigation_event(
            &mut peer,
            &mut events,
            json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F1"}, "sessionId": "S1"}),
        )
        .await;

        let window = client
            .begin_private_window("S1", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let (result, _) = tokio::join!(
            client.send_private_command(&window, "Runtime.evaluate", None, Duration::from_secs(1)),
            async {
                peer.send(Message::Text(
                    json!({
                        "method": "Page.frameStoppedLoading",
                        "params": {"frameId": "F1"},
                        "sessionId": "S1"
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
                expect_navigation_command(&mut peer, "Runtime.evaluate", true).await
            }
        );
        assert_eq!(result.unwrap()["received"], true);
        window.complete().unwrap();
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ));

        let (result, frame) = tokio::join!(
            client.send_command_with_timeout(
                "Input.insertText",
                None,
                Some("S1"),
                Duration::from_millis(300),
            ),
            async {
                tokio::time::timeout(
                    Duration::from_millis(600),
                    expect_navigation_command(&mut peer, "Input.insertText", true),
                )
                .await
            }
        );
        assert_eq!(result.unwrap()["received"], true);
        assert_eq!(frame.unwrap()["sessionId"], "S1");
        let (barrier, _) = tokio::join!(
            client.send_command_with_timeout(
                "Runtime.evaluate",
                None,
                Some("S1"),
                Duration::from_secs(1)
            ),
            expect_navigation_command(&mut peer, "Runtime.evaluate", true),
        );
        assert_eq!(barrier.unwrap()["received"], true);
    }

    #[tokio::test]
    async fn navigation_wait_and_response_share_the_command_budget() {
        let (client, mut peer, mut events) = navigation_peer().await;
        emit_navigation_event(
            &mut peer,
            &mut events,
            json!({"method": "Page.frameStartedLoading", "params": {"frameId": "F1"}, "sessionId": "S1"}),
        )
        .await;
        let budget = Duration::from_millis(300);
        let started = tokio::time::Instant::now();
        let (result, _) = tokio::join!(
            client.send_command_with_timeout("Input.insertText", None, Some("S1"), budget),
            async {
                tokio::time::sleep(Duration::from_millis(175)).await;
                emit_navigation_event(
                    &mut peer,
                    &mut events,
                    json!({"method": "Page.loadEventFired", "sessionId": "S1"}),
                )
                .await;
                expect_navigation_command(&mut peer, "Input.insertText", false).await
            }
        );
        assert!(matches!(
            result,
            Err(CdpCommandError::Timeout { timeout, .. }) if timeout == budget
        ));
        assert!(started.elapsed() < budget + Duration::from_millis(100));
    }

    #[tokio::test]
    async fn short_deadline_times_out_without_blocking_the_next_command() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();

            let first = websocket.next().await.unwrap().unwrap();
            let first: serde_json::Value = serde_json::from_str(first.to_text().unwrap()).unwrap();
            assert_eq!(first["method"], "Runtime.evaluate");

            let second = websocket.next().await.unwrap().unwrap();
            let second: serde_json::Value =
                serde_json::from_str(second.to_text().unwrap()).unwrap();
            websocket
                .send(Message::Text(
                    json!({
                        "id": second["id"],
                        "result": { "ready": true }
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
        });

        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        let error = client
            .send_command_with_timeout(
                "Runtime.evaluate",
                Some(json!({ "expression": "new Promise(() => {})" })),
                Some("session-1"),
                Duration::from_millis(25),
            )
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            CdpCommandError::Timeout {
                ref method,
                timeout
            } if method == "Runtime.evaluate" && timeout == Duration::from_millis(25)
        ));

        let result = client
            .send_command_with_timeout(
                "Runtime.evaluate",
                Some(json!({ "expression": "true" })),
                Some("session-1"),
                Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(result, json!({ "ready": true }));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn externally_cancelled_command_removes_its_pending_registration() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (received_tx, received_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = websocket.next().await.unwrap().unwrap();
            let command: serde_json::Value =
                serde_json::from_str(command.to_text().unwrap()).unwrap();
            received_tx.send(command["id"].as_u64().unwrap()).unwrap();
            futures_util::future::pending::<()>().await;
        });

        let client = Arc::new(
            CdpClient::connect(&format!("ws://{address}"))
                .await
                .unwrap(),
        );
        let command_client = client.clone();
        let command = tokio::spawn(async move {
            command_client
                .send_command_with_timeout(
                    "Runtime.evaluate",
                    Some(json!({ "expression": "new Promise(() => {})" })),
                    Some("session-1"),
                    Duration::from_secs(60),
                )
                .await
        });

        received_rx.await.unwrap();
        assert_eq!(client.pending_command_count().await, 1);
        command.abort();
        let _ = command.await;

        tokio::task::yield_now().await;
        assert_eq!(client.pending_command_count().await, 0);

        server.abort();
    }

    #[tokio::test]
    async fn dropping_client_closes_background_websocket_tasks() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            websocket.next().await
        });

        let client = CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap();
        drop(client);

        let closed = tokio::time::timeout(Duration::from_millis(250), server).await;
        assert!(
            closed.is_ok(),
            "dropping a CDP client must stop its reader and keepalive tasks"
        );
    }
}

#[cfg(test)]
mod main_port_tests {
    use super::{CdpClient, DurableRestriction};
    use std::sync::Arc;

    struct HeldEpoch;

    impl DurableRestriction for HeldEpoch {
        fn command(&self) -> Result<Box<dyn Send>, &'static str> {
            Err("private_epoch_held")
        }

        fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
            Err("private_epoch_held")
        }
    }

    #[tokio::test]
    async fn guarded_client_refuses_a_held_epoch_before_opening_transport() {
        let result =
            CdpClient::connect_with_restriction("NOT-A-URL", None, Arc::new(HeldEpoch)).await;
        assert_eq!(result.err().as_deref(), Some("private_epoch_held"));
    }
}
