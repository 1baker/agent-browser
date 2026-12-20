pub(crate) mod app_intelligence;
pub(crate) mod app_intelligence_schema;
pub(crate) mod app_intelligence_supervisor;
mod baker_ingress;
mod cdp_loop;
pub(crate) mod chat;
mod dashboard;
#[cfg(target_os = "linux")]
pub(crate) use dashboard::DASHBOARD_SERVICE_BACKEND_SESSION;
mod dashboard_auth;
mod remote_view_presentation;
pub(crate) use dashboard_auth::{
    verify_operator_focus, verify_operator_focus_scope, verify_operator_tab_close,
    OperatorFocusScope,
};
mod discovery;
mod foreign_cdp_control;
mod guacamole_primary_binding;
mod guacamole_primary_protocol;
mod guacamole_primary_provider;
mod guacamole_primary_registry;
mod guacamole_primary_transport;
mod http;
mod terminal;
#[cfg(target_os = "linux")]
mod unix_producer;
mod websocket;
pub(crate) use terminal::{TERMINAL_PATH, TERMINAL_TICKET_HEADER};

pub use cdp_loop::{ack_screencast_frame, start_screencast, stop_screencast};
pub(crate) use dashboard::ensure_dashboard_service_backend;
#[cfg(test)]
pub(crate) use dashboard::{
    dashboard_service_status_with_transports, service_status_dashboard_cli_fallback_fixture,
    service_status_handler_fixture, service_status_http_body_fixture,
};
#[cfg(all(test, unix))]
pub(crate) use dashboard::{
    native_handoff_http_fixture_credentials, run_native_handoff_http_fixture,
};
pub(crate) use dashboard::{run_dashboard_server, DashboardStartupFailure};
pub(crate) use http::{
    runtime_manifest_json, runtime_manifest_json_for_executable,
    service_profile_lookup_response_for_state,
};
#[cfg(test)]
pub(crate) use http::{
    service_request_adapter_fixture, service_status_http_fixture, service_status_http_with_relay,
    SERVICE_REQUEST_HTTP_RELAY_CANONICAL_POINTERS,
};

use serde_json::{json, Value};
use std::sync::Arc;

use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::{broadcast, oneshot, watch, Mutex, Notify, RwLock};

use agent_browser_cdp::client::CdpClient;

/// Frame metadata from CDP Page.screencastFrame events.
#[derive(Debug, Clone)]
pub struct FrameMetadata {
    pub offset_top: f64,
    pub page_scale_factor: f64,
    pub device_width: u32,
    pub device_height: u32,
    pub scroll_offset_x: f64,
    pub scroll_offset_y: f64,
    pub timestamp: u64,
}

impl Default for FrameMetadata {
    fn default() -> Self {
        Self {
            offset_top: 0.0,
            page_scale_factor: 1.0,
            device_width: 1280,
            device_height: 720,
            scroll_offset_x: 0.0,
            scroll_offset_y: 0.0,
            timestamp: 0,
        }
    }
}

#[cfg(target_os = "linux")]
tokio::task_local! {
    // Startup and synchronous lane preloads run in the host's startup future.
    // Request handlers spawned from the accept loops never inherit this scope.
    static PREBOUND_STARTUP_STREAMS:
        std::cell::RefCell<std::collections::BTreeMap<String, TcpListener>>;
}

pub struct StreamServer {
    port: u16,
    ordinary: Option<OrdinaryStreamReservation>,
    ordinary_admission: Option<OrdinaryStreamAdmission>,
    session_name: String,
    frame_tx: broadcast::Sender<Projection<String>>,
    client_count: Arc<Mutex<usize>>,
    client_slot: StreamClientSlot,
    /// The active CDP page session ID (from Target.attachToTarget).
    cdp_session_id: Arc<RwLock<Option<String>>>,
    client_notify: Arc<Notify>,
    screencasting: Arc<Mutex<bool>>,
    viewport_width: Arc<Mutex<u32>>,
    viewport_height: Arc<Mutex<u32>>,
    last_tabs: ProjectionCache<Vec<Value>>,
    last_engine: Arc<RwLock<String>>,
    last_frame: ProjectionCache<String>,
    recording: Arc<Mutex<bool>>,
    shutdown_tx: watch::Sender<bool>,
    terminal: Arc<terminal::TerminalStream>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    cdp_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(target_os = "linux")]
    relay_owner: Arc<()>,
}

#[cfg(target_os = "linux")]
type RelaySlot = Mutex<Option<RelayProducer>>;

#[cfg(target_os = "linux")]
static RELAY_PORTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<u16, Arc<RelaySlot>>>,
> = std::sync::LazyLock::new(Default::default);

#[cfg(target_os = "linux")]
struct RelayPort {
    port: u16,
    slot: Arc<RelaySlot>,
}

#[cfg(target_os = "linux")]
impl RelayPort {
    fn get(port: u16) -> Self {
        let mut ports = RELAY_PORTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = ports.entry(port).or_default().clone();
        Self { port, slot }
    }
}

#[cfg(target_os = "linux")]
impl RelayPort {
    async fn bind(preferred_port: u16, allow_port_fallback: bool) -> Result<TcpListener, String> {
        if preferred_port != 0 {
            let port = Self::get(preferred_port);
            let mut slot = port.slot.lock().await;
            if slot.as_ref().is_some_and(RelayProducer::is_serving) {
                if !allow_port_fallback {
                    return Err("stream_relay_previous_owner_active".into());
                }
            } else {
                RelayProducer::retire(&mut slot)
                    .await
                    .map_err(|_| "stream_relay_retirement_pending")?;
                match Self::reserve_socket(preferred_port).and_then(|socket| socket.listen(1024)) {
                    Ok(listener) => return Ok(listener),
                    Err(error) if !allow_port_fallback => {
                        return Err(format!("Failed to bind stream server: {error}"));
                    }
                    Err(_) => {}
                }
            }
        }

        // The kernel chooses the port at bind. Reserve it without opening an accept queue.
        let socket = Self::reserve_socket(0)
            .map_err(|error| format!("Failed to bind stream server: {error}"))?;
        let actual = socket
            .local_addr()
            .map_err(|error| format!("Failed to get stream address: {error}"))?;
        let port = Self::get(actual.port());
        let mut slot = port.slot.lock().await;
        if slot.as_ref().is_some_and(RelayProducer::is_serving) {
            return Err("stream_relay_previous_owner_active".into());
        }
        RelayProducer::retire(&mut slot)
            .await
            .map_err(|_| "stream_relay_retirement_pending")?;
        socket
            .listen(1024)
            .map_err(|error| format!("Failed to bind stream server: {error}"))
    }

    fn reserve_socket(port: u16) -> std::io::Result<TcpSocket> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind((std::net::Ipv4Addr::LOCALHOST, port).into())?;
        Ok(socket)
    }
}

#[cfg(target_os = "linux")]
impl Drop for RelayPort {
    fn drop(&mut self) {
        let mut ports = RELAY_PORTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The registry and this handle are the last references to the empty slot.
        if Arc::strong_count(&self.slot) == 2
            && self.slot.try_lock().is_ok_and(|slot| slot.is_none())
        {
            ports.remove(&self.port);
        }
    }
}

#[cfg(target_os = "linux")]
struct RelayProducer {
    owner: std::sync::Weak<()>,
    client: std::sync::Weak<CdpClient>,
    stop: watch::Sender<bool>,
    task: Option<tokio::task::JoinHandle<()>>,
    endpoint: unix_producer::PublishedEndpoint,
}

#[cfg(target_os = "linux")]
impl RelayProducer {
    fn is_serving(&self) -> bool {
        self.owner.strong_count() != 0
            && !*self.stop.borrow()
            && self.task.as_ref().is_some_and(|task| !task.is_finished())
    }

    async fn retire(slot: &mut Option<Self>) -> Result<(), &'static str> {
        if let Some(producer) = slot.as_mut() {
            let _ = producer.stop.send(true);
            if let Some(task) = producer.task.as_mut() {
                let _ = task.await;
                producer.task = None;
            }
            // Keep ownership in the slot even when the registry is contended.
            producer.endpoint.retire().await?;
            *slot = None;
        }
        Ok(())
    }
}

type StreamClientSlot = Arc<RwLock<Option<Arc<CdpClient>>>>;
type ProjectionCache<T> = Arc<RwLock<Option<Projection<T>>>>;
type ProjectionSource = (Option<Arc<CdpClient>>, Box<dyn Send>);

const PROJECTION_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Buffered output carries the client that produced it. A replacement client
/// cannot release output from a retired client, even if the replacement is clear.
#[derive(Clone)]
struct Projection<T> {
    source: Option<std::sync::Weak<CdpClient>>,
    value: T,
}

impl<T> Projection<T> {
    fn new(source: Option<&Arc<CdpClient>>, value: T) -> Self {
        Self {
            source: source.map(Arc::downgrade),
            value,
        }
    }

    fn belongs_to(&self, current: Option<&Arc<CdpClient>>) -> bool {
        match (self.source.as_ref(), current) {
            (Some(source), Some(current)) => std::ptr::eq(source.as_ptr(), Arc::as_ptr(current)),
            (None, None) => true,
            _ => false,
        }
    }

    fn lease(&self, current: Option<&Arc<CdpClient>>) -> Result<Box<dyn Send>, String> {
        if !self.belongs_to(current) {
            return Err("stream_projection_stale".into());
        }
        super::guarded_broker::private_receiver::stream_projection_guard(current.map(Arc::as_ref))
    }
}

type OrdinaryStreamAdmission = Arc<dyn Fn(&str) -> bool + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OrdinaryListenerState {
    Reserved,
    Listening,
    Dispatching,
    Retired,
    Closed,
}

pub(crate) struct OrdinaryListenerLifetime {
    state: watch::Sender<OrdinaryListenerState>,
    close_reply_owner: std::sync::OnceLock<String>,
}

struct OrdinaryDispatch<'a>(&'a OrdinaryListenerLifetime);

impl Drop for OrdinaryDispatch<'_> {
    fn drop(&mut self) {
        self.0.state.send_if_modified(|state| {
            if *state != OrdinaryListenerState::Dispatching {
                return false;
            }
            *state = OrdinaryListenerState::Listening;
            true
        });
    }
}

impl OrdinaryListenerLifetime {
    fn start_listening(&self) -> bool {
        self.state.send_if_modified(|state| {
            if *state != OrdinaryListenerState::Reserved {
                return false;
            }
            *state = OrdinaryListenerState::Listening;
            true
        })
    }

    fn begin_dispatch(&self) -> Option<OrdinaryDispatch<'_>> {
        self.state
            .send_if_modified(|state| {
                if *state != OrdinaryListenerState::Listening {
                    return false;
                }
                *state = OrdinaryListenerState::Dispatching;
                true
            })
            .then(|| OrdinaryDispatch(self))
    }

    pub(crate) fn retire(&self) {
        self.state.send_if_modified(|state| {
            if matches!(
                *state,
                OrdinaryListenerState::Retired | OrdinaryListenerState::Closed
            ) {
                return false;
            }
            *state = OrdinaryListenerState::Retired;
            true
        });
    }

    fn retire_for_close(&self, connection: &str) {
        let owner = connection.to_owned();
        self.state.send_if_modified(|state| {
            if *state != OrdinaryListenerState::Listening
                || self.close_reply_owner.set(owner).is_err()
            {
                return false;
            }
            *state = OrdinaryListenerState::Retired;
            true
        });
    }

    fn close(&self) {
        self.state.send_if_modified(|state| {
            let changed = *state != OrdinaryListenerState::Closed;
            *state = OrdinaryListenerState::Closed;
            changed
        });
    }

    pub(crate) fn while_listening<T>(&self, operation: impl FnOnce() -> T) -> Option<T> {
        let state = self.state.borrow();
        matches!(
            *state,
            OrdinaryListenerState::Listening | OrdinaryListenerState::Dispatching
        )
        .then(operation)
    }

    pub(crate) async fn wait_closed(&self) {
        let _ = self
            .state
            .subscribe()
            .wait_for(|state| *state == OrdinaryListenerState::Closed)
            .await;
    }
}

struct OwnedStreamListener {
    socket: TcpListener,
    ordinary: Option<Arc<OrdinaryListenerLifetime>>,
}

impl Drop for OwnedStreamListener {
    fn drop(&mut self) {
        if let Some(lifetime) = &self.ordinary {
            lifetime.close();
        }
    }
}

enum StreamListener {
    Listening(TcpListener),
    Reserved(oneshot::Receiver<OwnedStreamListener>),
}

type ReservedSocket = (TcpSocket, oneshot::Sender<OwnedStreamListener>);

struct OrdinaryStreamReservation {
    pending: std::sync::Mutex<Option<ReservedSocket>>,
    lifetime: Arc<OrdinaryListenerLifetime>,
}

impl StreamServer {
    pub async fn start(
        preferred_port: u16,
        client: Arc<CdpClient>,
        session_id: String,
    ) -> Result<Self, String> {
        let client_slot = Arc::new(RwLock::new(Some(client)));
        let (server, _) = Self::start_inner(preferred_port, client_slot, session_id, true).await?;
        Ok(server)
    }

    /// Start the stream server without a CDP client.
    /// Returns the server and a shared slot to set the client when the browser launches.
    /// Input messages are ignored until the client is set.
    /// When `allow_port_fallback` is true, binding to an occupied port falls back to an
    /// OS-assigned port (used by daemon startup). When false, the error propagates
    /// (used by the runtime `stream_enable` command).
    pub async fn start_without_client(
        preferred_port: u16,
        session_id: String,
        allow_port_fallback: bool,
    ) -> Result<(Self, StreamClientSlot), String> {
        let client_slot = Arc::new(RwLock::new(None::<Arc<CdpClient>>));
        Self::start_inner(preferred_port, client_slot, session_id, allow_port_fallback).await
    }

    /// Reserve the exact port without creating a kernel accept queue.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn start_ordinary(
        port: u16,
        session: String,
        admit: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Result<(Self, StreamClientSlot), String> {
        let socket = TcpSocket::new_v4()
            .map_err(|error| format!("ordinary_stream_socket_unavailable: {error}"))?;
        socket
            .bind((std::net::Ipv4Addr::LOCALHOST, port).into())
            .map_err(|error| format!("ordinary_stream_bind_refused: {error}"))?;
        let port = socket
            .local_addr()
            .map_err(|error| format!("ordinary_stream_reservation_unavailable: {error}"))?
            .port();
        let (activate, ready) = oneshot::channel();
        let reservation = OrdinaryStreamReservation {
            pending: std::sync::Mutex::new(Some((socket, activate))),
            lifetime: Arc::new(OrdinaryListenerLifetime {
                state: watch::channel(OrdinaryListenerState::Reserved).0,
                close_reply_owner: std::sync::OnceLock::new(),
            }),
        };
        let slot = Arc::new(RwLock::new(None));
        Ok(Self::start_tasks(
            StreamListener::Reserved(ready),
            port,
            slot,
            session,
            Some((reservation, Arc::new(admit))),
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn ordinary_reservation_inode(&self, uid: u32) -> Result<u64, &'static str> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let reservation = self
            .ordinary
            .as_ref()
            .ok_or("ordinary_stream_reservation_missing")?;
        let pending = reservation
            .pending
            .lock()
            .map_err(|_| "ordinary_stream_reservation_uncertain")?;
        let (socket, _) = pending
            .as_ref()
            .ok_or("ordinary_stream_reservation_missing")?;
        if socket.local_addr().ok() != Some((std::net::Ipv4Addr::LOCALHOST, self.port).into()) {
            return Err("ordinary_stream_reservation_address_changed");
        }

        let fd = socket.as_raw_fd();
        let mut listening: libc::c_int = 0;
        let mut length = std::mem::size_of_val(&listening) as libc::socklen_t;
        let observed = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ACCEPTCONN,
                (&mut listening as *mut libc::c_int).cast(),
                &mut length,
            )
        };
        if observed != 0 || listening != 0 || length as usize != std::mem::size_of_val(&listening) {
            return Err("ordinary_stream_reservation_state_unqualified");
        }
        let object = std::fs::metadata(format!("/proc/self/fd/{fd}"))
            .map_err(|_| "ordinary_stream_reservation_identity_unavailable")?;
        if !object.file_type().is_socket() || object.uid() != uid || object.ino() == 0 {
            return Err("ordinary_stream_reservation_identity_changed");
        }
        Ok(object.ino())
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn activate_ordinary(&self) -> Result<(), String> {
        let reservation = self
            .ordinary
            .as_ref()
            .ok_or("ordinary_stream_reservation_missing")?;
        let (socket, activate) = reservation
            .pending
            .lock()
            .map_err(|_| "ordinary_stream_activation_uncertain")?
            .take()
            .ok_or("ordinary_stream_reservation_missing")?;
        let listener = OwnedStreamListener {
            socket: socket
                .listen(128)
                .map_err(|error| format!("ordinary_stream_listen_refused: {error}"))?,
            ordinary: Some(Arc::clone(&reservation.lifetime)),
        };
        if !reservation.lifetime.start_listening() {
            return Err("ordinary_stream_listener_closed".into());
        }
        activate
            .send(listener)
            .map_err(|_| "ordinary_stream_activation_uncertain".into())
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn ordinary_lifetime(&self) -> Option<Arc<OrdinaryListenerLifetime>> {
        self.ordinary
            .as_ref()
            .map(|reservation| Arc::clone(&reservation.lifetime))
    }

    /// Notify the background CDP listener that the client has changed (browser launched/closed).
    pub fn notify_client_changed(&self) {
        self.client_notify.notify_one();
    }

    /// Update the active CDP page session ID used for screencast commands.
    pub async fn set_cdp_session_id(&self, session_id: Option<String>) {
        let mut guard = self.cdp_session_id.write().await;
        if *guard != session_id {
            let mut last_frame = self.last_frame.write().await;
            *last_frame = None;
        }
        *guard = session_id;
    }

    pub(crate) fn issue_terminal_ticket(
        &self,
        target: super::browser_session_host::RetainedStreamTarget,
    ) -> Result<String, &'static str> {
        if self.is_shutting_down() || self.is_pinned_ordinary() {
            return Err("retained_stream_listener_unavailable");
        }
        self.terminal.issue(target)
    }

    pub(super) async fn retained_screencasting(&self) -> bool {
        self.terminal.running().await
    }

    /// Check whether the server currently has active screencast running.
    pub async fn is_screencasting(&self) -> bool {
        *self.screencasting.lock().await
    }

    /// Update the stored viewport dimensions and restart the active screencast (if any)
    /// so frames are captured at the new size.
    pub async fn set_viewport(&self, width: u32, height: u32) {
        let mut vw = self.viewport_width.lock().await;
        let mut vh = self.viewport_height.lock().await;
        if *vw == width && *vh == height {
            return;
        }
        *vw = width;
        *vh = height;
        drop(vw);
        drop(vh);
        self.client_notify.notify_one();
    }

    /// Get the current viewport dimensions.
    pub async fn viewport(&self) -> (u32, u32) {
        let w = *self.viewport_width.lock().await;
        let h = *self.viewport_height.lock().await;
        (w, h)
    }

    /// Override the cached screencast state for explicit CLI start/stop commands.
    pub async fn set_screencasting(&self, active: bool) {
        let mut guard = self.screencasting.lock().await;
        *guard = active;
    }

    /// Update and broadcast the recording state.
    pub async fn set_recording(&self, active: bool, engine: &str) {
        *self.recording.lock().await = active;
        let connected = self.client_slot.read().await.is_some();
        let sc = *self.screencasting.lock().await;
        let (vw, vh) = self.viewport().await;
        self.broadcast_status(connected, sc, vw, vh, engine).await;
    }

    /// Retire the old endpoint before the CDP slot can change generations.
    #[cfg(target_os = "linux")]
    pub(crate) async fn retire_relay_producer(
        &self,
        next: Option<&Arc<CdpClient>>,
    ) -> Result<(), &'static str> {
        let port = RelayPort::get(self.port);
        let mut producer = port.slot.lock().await;
        let Some(running) = producer.as_ref() else {
            return Ok(());
        };
        if running.owner.as_ptr() != Arc::as_ptr(&self.relay_owner)
            || (running.is_serving()
                && next.is_some_and(|client| running.client.as_ptr() == Arc::as_ptr(client)))
        {
            return Ok(());
        }
        RelayProducer::retire(&mut producer).await
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn publish_relay_producer(&self, client: &Arc<CdpClient>) {
        if self.ordinary.is_some() || *self.shutdown_tx.borrow() {
            return;
        }
        let port = RelayPort::get(self.port);
        let mut producer = port.slot.lock().await;
        if producer.as_ref().is_some_and(RelayProducer::is_serving) {
            return;
        }
        if let Err(reason) = RelayProducer::retire(&mut producer).await {
            eprintln!("[stream] relay retirement incomplete: {reason}");
            return;
        }
        if *self.shutdown_tx.borrow() {
            return;
        }
        let Some((profile, namespace)) = client.relay_scope() else {
            return;
        };
        let current = self.client_slot.read().await;
        if !current
            .as_ref()
            .is_some_and(|selected| Arc::ptr_eq(selected, client))
        {
            return;
        }
        let Ok((listener, endpoint)) = unix_producer::PublishedEndpoint::bind(
            &crate::connection::get_socket_dir(),
            self.port,
            profile.to_owned(),
            namespace,
        ) else {
            return;
        };
        drop(current);
        let (stop, mut stopped) = watch::channel(false);
        let stream_shutdown = stopped.clone();
        let mut server_shutdown = self.shutdown_tx.subscribe();
        let connection_stop = stop.clone();
        let owner = Arc::downgrade(client);
        let check_owner = owner.clone();
        let slot = self.client_slot.clone();
        let admit: OrdinaryStreamAdmission = Arc::new(move |_| {
            slot.try_read().ok().is_some_and(|current| {
                current
                    .as_ref()
                    .is_some_and(|client| check_owner.as_ptr() == Arc::as_ptr(client))
            })
        });

        let serve = {
            let frame_tx = self.frame_tx.clone();
            let count = self.client_count.clone();
            let client_slot = self.client_slot.clone();
            let notify = self.client_notify.clone();
            let screencasting = self.screencasting.clone();
            let cdp_session_id = self.cdp_session_id.clone();
            let width = self.viewport_width.clone();
            let height = self.viewport_height.clone();
            let tabs = self.last_tabs.clone();
            let engine = self.last_engine.clone();
            let frame = self.last_frame.clone();
            let recording = self.recording.clone();
            let session: Arc<str> = Arc::from(self.session_name.as_str());
            move |socket| {
                websocket::handle_ws_client(
                    socket,
                    frame_tx.subscribe(),
                    count.clone(),
                    client_slot.clone(),
                    notify.clone(),
                    screencasting.clone(),
                    cdp_session_id.clone(),
                    width.clone(),
                    height.clone(),
                    tabs.clone(),
                    engine.clone(),
                    frame.clone(),
                    recording.clone(),
                    stream_shutdown.clone(),
                    Some((admit.clone(), session.clone())),
                )
            }
        };
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.wait_for(|closed| *closed) => break,
                    _ = server_shutdown.wait_for(|closed| *closed) => {
                        connection_stop.send_replace(true);
                        break;
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                    result = listener.accept() => {
                        let Ok((socket, _)) = result else { break };
                        if socket.peer_cred().is_ok_and(|peer| peer.uid() == unsafe { libc::geteuid() }) {
                            connections.spawn(serve(socket));
                        }
                    }
                }
            }
            drop(listener);
            if !*stopped.borrow() {
                connections.abort_all();
            }
            while connections.join_next().await.is_some() {}
        });
        *producer = Some(RelayProducer {
            owner: Arc::downgrade(&self.relay_owner),
            client: owner,
            stop,
            task: Some(task),
            endpoint,
        });
    }

    /// Shut down the accept loop and background CDP listener, releasing the bound port.
    pub async fn shutdown(&self) {
        if let Err(reason) = self.shutdown_with_result().await {
            eprintln!("[stream] relay retirement incomplete: {reason}");
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) async fn stop_fixture_cdp_loop(&self) {
        // The fixture client does not answer CDP screencast requests.
        let task = self.cdp_task.lock().await.take().unwrap();
        task.abort();
        let _ = task.await;
    }

    pub(super) fn is_shutting_down(&self) -> bool {
        *self.shutdown_tx.borrow()
    }

    pub(super) async fn shutdown_with_result(&self) -> Result<(), &'static str> {
        self.shutdown_tx.send_replace(true);
        self.terminal.shutdown().await;
        #[cfg(target_os = "linux")]
        let retirement = self.retire_relay_producer(None).await;
        #[cfg(not(target_os = "linux"))]
        let retirement = Ok(());
        if let Some(reservation) = &self.ordinary {
            reservation.lifetime.close();
            let mut pending = reservation
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            pending.take();
        }

        let mut accept_task = self.accept_task.lock().await;
        if let Some(task) = accept_task.as_mut() {
            let _ = task.await;
            accept_task.take();
        }
        drop(accept_task);

        let mut cdp_task = self.cdp_task.lock().await;
        if let Some(task) = cdp_task.as_mut() {
            let _ = task.await;
            cdp_task.take();
        }
        retirement
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn with_prebound_startup_streams<F: std::future::Future>(
        listeners: std::collections::BTreeMap<String, TcpListener>,
        startup: F,
    ) -> F::Output {
        PREBOUND_STARTUP_STREAMS
            .scope(std::cell::RefCell::new(listeners), startup)
            .await
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(super) async fn hold_retirement_for_fixture(
        port: u16,
        fixture: impl std::future::Future<Output = ()>,
    ) {
        let port = RelayPort::get(port);
        let _retirement = port.slot.lock().await;
        fixture.await;
    }

    #[cfg(target_os = "linux")]
    pub(super) async fn listen_reserved_after_retirement(
        socket: socket2::Socket,
    ) -> std::io::Result<TcpListener> {
        let address = socket
            .local_addr()?
            .as_socket_ipv4()
            .filter(|address| *address.ip() == std::net::Ipv4Addr::LOCALHOST && address.port() != 0)
            .ok_or_else(|| std::io::Error::other("runtime_host_passive_stream_binding_changed"))?;
        let port = RelayPort::get(address.port());
        let mut slot = port.slot.lock().await;
        if slot.as_ref().is_some_and(RelayProducer::is_serving) {
            return Err(std::io::Error::other("stream_relay_previous_owner_active"));
        }
        RelayProducer::retire(&mut slot)
            .await
            .map_err(|_| std::io::Error::other("stream_relay_retirement_pending"))?;
        socket.listen(1024)?;
        TcpListener::from_std(socket.into())
    }

    async fn start_inner(
        preferred_port: u16,
        client_slot: StreamClientSlot,
        session_id: String,
        allow_port_fallback: bool,
    ) -> Result<(Self, StreamClientSlot), String> {
        #[cfg(target_os = "linux")]
        let listener = match PREBOUND_STARTUP_STREAMS
            .try_with(|listeners| {
                listeners
                    .borrow_mut()
                    .remove(&session_id)
                    .filter(|listener| {
                        listener
                            .local_addr()
                            .is_ok_and(|addr| addr.port() == preferred_port)
                    })
                    .ok_or("runtime_host_passive_stream_binding_changed")
            })
            .ok()
            .transpose()?
        {
            Some(listener) => listener,
            None => RelayPort::bind(preferred_port, allow_port_fallback).await?,
        };
        #[cfg(not(target_os = "linux"))]
        let listener =
            match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, preferred_port)).await {
                Ok(listener) => listener,
                Err(_) if allow_port_fallback && preferred_port != 0 => {
                    TcpListener::bind("127.0.0.1:0")
                        .await
                        .map_err(|e| format!("Failed to bind stream server: {}", e))?
                }
                Err(e) => return Err(format!("Failed to bind stream server: {}", e)),
            };

        let actual_addr = listener
            .local_addr()
            .map_err(|e| format!("Failed to get stream address: {}", e))?;
        Ok(Self::start_tasks(
            StreamListener::Listening(listener),
            actual_addr.port(),
            client_slot,
            session_id,
            None,
        ))
    }

    fn start_tasks(
        listener: StreamListener,
        port: u16,
        client_slot: StreamClientSlot,
        session_id: String,
        ordinary: Option<(OrdinaryStreamReservation, OrdinaryStreamAdmission)>,
    ) -> (Self, StreamClientSlot) {
        let (ordinary, ordinary_admission) = ordinary.unzip();
        let stream_admission = ordinary_admission.clone();
        let (frame_tx, _) = broadcast::channel::<Projection<String>>(64);
        let client_count = Arc::new(Mutex::new(0usize));
        let client_notify = Arc::new(Notify::new());
        let screencasting = Arc::new(Mutex::new(false));
        let cdp_session_id = Arc::new(RwLock::new(None::<String>));
        let viewport_width = Arc::new(Mutex::new(1280u32));
        let viewport_height = Arc::new(Mutex::new(720u32));
        let last_tabs = Arc::new(RwLock::new(None));
        let last_engine = Arc::new(RwLock::new("chrome".to_string()));
        let last_frame = Arc::new(RwLock::new(None));
        let recording = Arc::new(Mutex::new(false));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let frame_tx_clone = frame_tx.clone();
        let client_count_clone = client_count.clone();
        let client_slot_clone = client_slot.clone();
        let notify_clone = client_notify.clone();
        let screencasting_clone = screencasting.clone();
        let cdp_session_clone = cdp_session_id.clone();

        let vw_clone = viewport_width.clone();
        let vh_clone = viewport_height.clone();
        let last_tabs_clone = last_tabs.clone();
        let last_engine_clone = last_engine.clone();
        let last_frame_clone = last_frame.clone();
        let recording_clone = recording.clone();
        let accept_shutdown_rx = shutdown_rx.clone();
        let session_name_clone = session_id.clone();
        let terminal = Arc::new(terminal::TerminalStream::default());
        let terminal_receiver = Arc::clone(&terminal);
        let accept_task = tokio::spawn(async move {
            let listener = match listener {
                StreamListener::Listening(socket) => OwnedStreamListener {
                    socket,
                    ordinary: None,
                },
                StreamListener::Reserved(ready) => match ready.await {
                    Ok(listener) => listener,
                    Err(_) => return,
                },
            };
            websocket::accept_loop(
                listener,
                frame_tx_clone,
                client_count_clone,
                client_slot_clone,
                notify_clone,
                screencasting_clone,
                cdp_session_clone,
                vw_clone,
                vh_clone,
                last_tabs_clone,
                last_engine_clone,
                last_frame_clone,
                recording_clone,
                accept_shutdown_rx,
                session_name_clone,
                ordinary_admission,
                terminal_receiver,
            )
            .await;
        });

        let frame_tx_bg = frame_tx.clone();
        let client_slot_bg = client_slot.clone();
        let client_notify_bg = client_notify.clone();
        let screencasting_bg = screencasting.clone();
        let client_count_bg = client_count.clone();
        let cdp_session_bg = cdp_session_id.clone();
        let vw_bg = viewport_width.clone();
        let vh_bg = viewport_height.clone();
        let last_frame_bg = last_frame.clone();
        let last_tabs_bg = last_tabs.clone();
        let last_engine_bg = last_engine.clone();
        let recording_bg = recording.clone();
        let cdp_session_name = session_id.clone();
        let cdp_task = tokio::spawn(async move {
            cdp_loop::cdp_event_loop(
                frame_tx_bg,
                client_slot_bg,
                client_notify_bg,
                screencasting_bg,
                client_count_bg,
                cdp_session_bg,
                vw_bg,
                vh_bg,
                last_frame_bg,
                last_tabs_bg,
                last_engine_bg,
                recording_bg,
                cdp_session_name,
                port,
                shutdown_rx,
            )
            .await;
        });

        (
            Self {
                port,
                ordinary,
                ordinary_admission: stream_admission,
                session_name: session_id,
                frame_tx,
                client_count,
                client_slot: client_slot.clone(),
                cdp_session_id,
                client_notify,
                screencasting,
                viewport_width,
                viewport_height,
                last_tabs,
                last_engine,
                last_frame,
                recording,
                shutdown_tx,
                terminal,
                accept_task: Mutex::new(Some(accept_task)),
                cdp_task: Mutex::new(Some(cdp_task)),
                #[cfg(target_os = "linux")]
                relay_owner: Arc::new(()),
            },
            client_slot,
        )
    }

    pub(crate) fn permits_dispatch(&self, session: &str) -> bool {
        self.ordinary_admission.as_ref().is_none_or(|admit| {
            admit(session)
                && self.ordinary.as_ref().is_some_and(|reservation| {
                    reservation.lifetime.while_listening(|| ()).is_some()
                })
        })
    }

    /// Claim handler entry under the listener lock, then release it before running the command.
    pub(crate) async fn enter_dispatch<F: std::future::Future>(
        &self,
        execution: F,
    ) -> Option<F::Output> {
        let Some(reservation) = &self.ordinary else {
            return Some(execution.await);
        };
        let _entry = reservation.lifetime.begin_dispatch()?;
        Some(execution.await)
    }

    pub(crate) fn retire_for_ordinary_close(&self, connection: &str) {
        if let Some(reservation) = &self.ordinary {
            reservation.lifetime.retire_for_close(connection);
        }
    }

    pub(crate) fn owns_ordinary_close_reply(&self, connection: &str) -> bool {
        self.ordinary.as_ref().is_some_and(|reservation| {
            reservation
                .lifetime
                .close_reply_owner
                .get()
                .is_some_and(|owner| owner == connection)
        })
    }

    #[cfg(test)]
    pub(crate) fn retire_ordinary_dispatch(&self) {
        if let Some(reservation) = &self.ordinary {
            reservation.lifetime.retire();
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub(crate) fn is_pinned_ordinary(&self) -> bool {
        self.ordinary.is_some()
    }

    fn projection_source(&self) -> Result<ProjectionSource, String> {
        let slot = self
            .client_slot
            .try_read()
            .map_err(|_| "private_epoch_held")?;
        let source = slot.clone();
        let lease =
            super::guarded_broker::private_receiver::stream_projection_guard(source.as_deref())?;
        Ok((source, lease))
    }

    /// Broadcast a raw frame string (legacy).
    pub fn broadcast_frame(&self, frame_json: &str) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let s = Projection::new(source.as_ref(), frame_json.to_string());
        if let Ok(mut lf) = self.last_frame.try_write() {
            *lf = Some(s.clone());
        }
        let _ = self.frame_tx.send(s);
    }

    /// Broadcast a screencast frame with structured metadata.
    pub fn broadcast_screencast_frame(&self, base64_data: &str, metadata: &FrameMetadata) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let msg = json!({
            "type": "frame",
            "data": base64_data,
            "metadata": {
                "offsetTop": metadata.offset_top,
                "pageScaleFactor": metadata.page_scale_factor,
                "deviceWidth": metadata.device_width,
                "deviceHeight": metadata.device_height,
                "scrollOffsetX": metadata.scroll_offset_x,
                "scrollOffsetY": metadata.scroll_offset_y,
                "timestamp": metadata.timestamp,
            }
        });
        let s = Projection::new(source.as_ref(), msg.to_string());
        if let Ok(mut lf) = self.last_frame.try_write() {
            *lf = Some(s.clone());
        }
        let _ = self.frame_tx.send(s);
    }

    /// Broadcast a status message to all connected clients.
    pub async fn broadcast_status(
        &self,
        connected: bool,
        screencasting: bool,
        viewport_width: u32,
        viewport_height: u32,
        engine: &str,
    ) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        {
            let mut guard = self.last_engine.write().await;
            *guard = engine.to_string();
        }
        let rec = *self.recording.lock().await;
        let msg = json!({
            "type": "status",
            "connected": connected,
            "screencasting": screencasting,
            "viewportWidth": viewport_width,
            "viewportHeight": viewport_height,
            "engine": engine,
            "recording": rec,
        });
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast an error message to all connected clients.
    pub fn broadcast_error(&self, message: &str) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let msg = json!({
            "type": "error",
            "message": message,
        });
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast a command event when a command begins executing.
    pub fn broadcast_command(&self, action: &str, id: &str, params: &Value) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let msg = json!({
            "type": "command",
            "action": action,
            "id": id,
            "params": params,
            "timestamp": timestamp_ms(),
        });
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast a result event after a command finishes executing.
    pub fn broadcast_result(
        &self,
        id: &str,
        action: &str,
        success: bool,
        data: &Value,
        duration_ms: u64,
    ) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let msg = json!({
            "type": "result",
            "id": id,
            "action": action,
            "success": success,
            "data": data,
            "duration_ms": duration_ms,
            "timestamp": timestamp_ms(),
        });
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast a console event from the browser.
    pub fn broadcast_console(&self, level: &str, text: &str, args: &[Value]) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let mut msg = json!({
            "type": "console",
            "level": level,
            "text": text,
            "timestamp": timestamp_ms(),
        });
        if !args.is_empty() {
            msg.as_object_mut()
                .unwrap()
                .insert("args".to_string(), Value::Array(args.to_vec()));
        }
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast a page error (uncaught exception) from the browser.
    pub fn broadcast_page_error(&self, text: &str, line: Option<i64>, column: Option<i64>) {
        let Ok((source, _projection)) = self.projection_source() else {
            return;
        };
        let msg = json!({
            "type": "page_error",
            "text": text,
            "line": line,
            "column": column,
            "timestamp": timestamp_ms(),
        });
        let _ = self
            .frame_tx
            .send(Projection::new(source.as_ref(), msg.to_string()));
    }

    /// Broadcast the current tab list so the dashboard can render a tab bar.
    /// Also caches the list so newly connected WebSocket clients receive it immediately.
    pub async fn broadcast_tabs(&self, source: Option<&Arc<CdpClient>>, tabs: &[Value]) {
        let projected = Projection::new(source, tabs.to_vec());
        let slot = self.client_slot.read().await;
        let Ok(_projection) = projected.lease(slot.as_ref()) else {
            return;
        };
        *self.last_tabs.write().await = Some(projected);
        let msg = json!({
            "type": "tabs",
            "tabs": tabs,
            "timestamp": timestamp_ms(),
        });
        let _ = self.frame_tx.send(Projection::new(source, msg.to_string()));
    }
}

pub(crate) fn timestamp_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn is_allowed_origin(origin: Option<&str>) -> bool {
    match origin {
        None => true,
        Some(o) => {
            if o.starts_with("file://") {
                return true;
            }
            if let Ok(url) = url::Url::parse(o) {
                let host = url.host_str().unwrap_or("");
                host == "localhost" || host == "127.0.0.1" || host == "::1" || host == "[::1]"
            } else {
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn reserved_passive_stream_waits_for_the_port_retirement_slot() {
        let socket =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        socket.set_nonblocking(true).unwrap();
        socket
            .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
            .unwrap();
        let address = socket.local_addr().unwrap().as_socket().unwrap();
        let port = RelayPort::get(address.port());
        let retirement = port.slot.lock().await;
        let mut activation = Box::pin(StreamServer::listen_reserved_after_retirement(socket));

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), &mut activation)
                .await
                .is_err()
        );
        assert!(tokio::net::TcpStream::connect(address).await.is_err());

        drop(retirement);
        let listener = activation.await.unwrap();
        assert_eq!(listener.local_addr().unwrap(), address);
        assert!(tokio::net::TcpStream::connect(address).await.is_ok());
    }

    use super::*;

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize fixture environment changes"
    )]
    async fn native_unix_publisher_keeps_holds_across_reconnect_and_port_reuse() {
        use crate::native::action_runtime::runtime::DaemonState;
        use crate::native::guarded_broker::private_receiver::{
            fence_for_profile, projection_fixture,
        };
        use crate::native::stream_runtime::{
            handle_stream_disable, handle_stream_enable, handle_stream_status,
        };
        use futures_util::StreamExt;
        use std::{
            os::{fd::AsRawFd, unix::fs::DirBuilderExt},
            path::PathBuf,
        };
        use tokio::time::{timeout, Duration};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!("relay-public-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        let fixture = Fixture(root);
        let env = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
        ]);
        for (name, leaf) in [
            ("AGENT_BROWSER_SOCKET_DIR", "sockets"),
            ("AGENT_BROWSER_TASK_AUTHORITY_DIR", "authority"),
        ] {
            let dir = fixture.0.join(leaf);
            std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            env.set(name, dir.to_str().unwrap());
        }
        let held = fixture.0.join("held");
        let clear = fixture.0.join("clear");
        for path in [&held, &clear] {
            std::fs::create_dir(path).unwrap();
        }
        let (original, original_cdp) =
            projection_fixture::client(fence_for_profile(Some(&held)).unwrap()).await;
        let (current, current_cdp) =
            projection_fixture::client(fence_for_profile(Some(&clear)).unwrap()).await;
        let (replacement, replacement_cdp) =
            projection_fixture::client(fence_for_profile(Some(&clear)).unwrap()).await;
        let spent_path = projection_fixture::spend_relay_epoch(&held);
        let spent = std::fs::read(&spent_path).unwrap();
        // A path alias can change after the Native fence has bound the client.
        // The publisher must still use the original held key.
        std::fs::rename(&held, fixture.0.join("retired-held")).unwrap();
        std::os::unix::fs::symlink(&clear, &held).unwrap();

        timeout(Duration::from_secs(20), async {
            let (viewer, _) =
                StreamServer::start_without_client(0, "relay-viewer-fixture".into(), false)
                    .await
                    .unwrap();
            let (producer, slot) =
                StreamServer::start_without_client(0, "relay-producer-fixture".into(), false)
                    .await
                    .unwrap();
            let producer = Arc::new(producer);
            // The fixture CDP peer does not answer screencast requests.
            let cdp_loop = producer.cdp_task.lock().await.take().unwrap();
            cdp_loop.abort();
            let _ = cdp_loop.await;
            let port = producer.port();
            let url = format!("ws://127.0.0.1:{}/api/stream/{port}", viewer.port());
            let publication = fixture
                .0
                .join(format!("sockets/stream-producers/{port}.json"));
            *slot.write().await = Some(original.clone());
            producer.publish_relay_producer(&original).await;
            assert!(publication.is_file());
            assert!(tokio_tungstenite::connect_async(&url).await.is_err());
            assert_eq!(std::fs::read(&spent_path).unwrap(), spent);

            producer
                .retire_relay_producer(Some(&current))
                .await
                .unwrap();
            *slot.write().await = Some(current.clone());
            producer.publish_relay_producer(&current).await;
            let old = std::fs::read(&publication).unwrap();
            let (mut first, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            assert!(first.next().await.unwrap().unwrap().is_text());

            let hold_registry = || {
                let lock = std::fs::File::open(publication.with_extension("lock")).unwrap();
                assert_eq!(
                    unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
                    0
                );
                lock
            };
            let registry_lock = hold_registry();
            assert!(producer
                .retire_relay_producer(Some(&replacement))
                .await
                .is_err());
            assert_eq!(std::fs::read(&publication).unwrap(), old);
            assert!(!matches!(first.next().await, Some(Ok(_))));

            *slot.write().await = Some(replacement.clone());
            drop(registry_lock);
            producer.publish_relay_producer(&replacement).await;
            assert_ne!(std::fs::read(&publication).unwrap(), old);
            let (mut next, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
            assert!(next.next().await.unwrap().unwrap().is_text());
            let mut state = DaemonState::new_for_session_with_stream(
                "relay-producer-fixture",
                Some(slot.clone()),
                Some(producer.clone()),
            );
            let pending = "stream_relay_retirement_pending";
            let registry_lock = hold_registry();
            let enable = json!({ "port": port });
            let mut contender = DaemonState::new_for_session_with_stream(
                "relay-contender",
                None,
                None,
            );
            let (disabled, enabled) = tokio::join!(
                handle_stream_disable(&mut state),
                handle_stream_enable(&enable, &mut contender),
            );
            assert_eq!(disabled.unwrap_err(), pending);
            assert_eq!(enabled.unwrap_err(), pending);
            assert_eq!(handle_stream_status(&contender).await.unwrap()["enabled"], false);
            assert_eq!(handle_stream_status(&state).await.unwrap_err(), pending);
            assert_eq!(
                handle_stream_enable(&enable, &mut state).await.unwrap_err(),
                pending
            );
            assert!(!matches!(next.next().await, Some(Ok(_))));
            drop(registry_lock);

            assert_eq!(
                handle_stream_disable(&mut state).await.unwrap()["disabled"],
                true
            );
            assert_eq!(
                handle_stream_enable(&enable, &mut state).await.unwrap()["port"],
                port
            );
            let new = state.stream_server.take().unwrap();
            let cdp_loop = new.cdp_task.lock().await.take().unwrap();
            cdp_loop.abort();
            let _ = cdp_loop.await;
            *state.stream_client.as_ref().unwrap().write().await = Some(replacement.clone());
            new.publish_relay_producer(&replacement).await;
            let successor = std::fs::read(&publication).unwrap();
            producer.shutdown().await;
            assert_eq!(std::fs::read(&publication).unwrap(), successor);

            // A lane may drop its last server reference even after a failed shutdown.
            let registry_lock = hold_registry();
            assert!(new.shutdown_with_result().await.is_err());
            drop(new);
            drop(state);
            assert_eq!(std::fs::read(&publication).unwrap(), successor);
            let next_attempt = StreamServer::start_without_client(port, "relay-contended".into(), false);
            tokio::pin!(next_attempt);
            tokio::select! {
                biased;
                _ = &mut next_attempt => panic!("successor completed before the retirement deadline"),
                _ = tokio::time::sleep(Duration::from_millis(30)) => {}
            }
            assert!(
                tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(),
                "a TCP listener was exposed during pending retirement"
            );
            assert!(matches!(next_attempt.await, Err(ref err) if err == pending));
            drop(registry_lock);

            let (restarted, slot) =
                StreamServer::start_without_client(port, "relay-restart-fixture".into(), false)
                    .await
                    .unwrap();
            // The fixture CDP peer does not answer screencast requests.
            let cdp_loop = restarted.cdp_task.lock().await.take().unwrap();
            cdp_loop.abort();
            let _ = cdp_loop.await;
            assert_eq!(restarted.port(), port);
            *slot.write().await = Some(original.clone());
            restarted.publish_relay_producer(&original).await;
            assert!(publication.is_file());
            assert!(tokio_tungstenite::connect_async(&url).await.is_err());
            assert_eq!(std::fs::read(&spent_path).unwrap(), spent);
            restarted.shutdown().await;
            viewer.shutdown().await;
        })
        .await
        .unwrap();
        for cdp in [original_cdp, current_cdp, replacement_cdp] {
            cdp.abort();
            let _ = cdp.await;
        }
    }

    #[tokio::test]
    async fn ordinary_stream_requires_admission_and_private_projection_clearance() {
        use agent_browser_cdp::client::DurableRestriction;
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::time::{timeout, Duration};

        struct FixtureRestriction {
            held: AtomicBool,
            projection_checked: Notify,
        }

        impl DurableRestriction for FixtureRestriction {
            fn command(&self) -> Result<Box<dyn Send>, &'static str> {
                Ok(Box::new(()))
            }

            fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
                self.projection_checked.notify_one();
                if self.held.load(Ordering::Acquire) {
                    Err("private_epoch_held")
                } else {
                    Ok(Box::new(()))
                }
            }
        }

        let fake_cdp = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = fake_cdp.local_addr().unwrap();
        let fake_peer = tokio::spawn(async move {
            let (socket, _) = fake_cdp.accept().await.unwrap();
            let _socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            std::future::pending::<()>().await;
        });
        let restriction = Arc::new(FixtureRestriction {
            held: AtomicBool::new(true),
            projection_checked: Notify::new(),
        });
        let client = CdpClient::connect_with_restriction(
            &format!("ws://{address}"),
            None,
            restriction.clone(),
        )
        .await
        .unwrap();

        let allowed = Arc::new(AtomicBool::new(false));
        let (server, _) = StreamServer::start_ordinary(0, "ordinary-fixture".into(), {
            let allowed = allowed.clone();
            move |lane| lane == "ordinary-fixture" && allowed.load(Ordering::Acquire)
        })
        .unwrap();
        // This fixture tests socket admission and projection only.
        let cdp_task = server.cdp_task.lock().await.take().unwrap();
        cdp_task.abort();
        assert!(cdp_task.await.unwrap_err().is_cancelled());
        *server.client_slot.write().await = Some(Arc::new(client));
        server.activate_ordinary().unwrap();

        let url = format!("ws://127.0.0.1:{}/", server.port());
        assert!(timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url)
        )
        .await
        .unwrap()
        .is_err());
        allowed.store(true, Ordering::Release);
        let (mut socket, _) = timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url),
        )
        .await
        .unwrap()
        .unwrap();

        timeout(
            Duration::from_secs(2),
            restriction.projection_checked.notified(),
        )
        .await
        .unwrap();
        server.broadcast_frame("fictional producer frame");
        assert!(server.last_frame.read().await.is_none());
        timeout(
            Duration::from_secs(2),
            restriction.projection_checked.notified(),
        )
        .await
        .unwrap();
        // Model a frame queued before the private hold. The socket still has
        // to recheck privacy even when its ordinary lane is admitted.
        assert!(server
            .frame_tx
            .send(Projection::new(
                server.client_slot.read().await.as_ref(),
                "fictional queued frame".into(),
            ))
            .is_ok());
        timeout(
            Duration::from_secs(2),
            restriction.projection_checked.notified(),
        )
        .await
        .unwrap();
        assert!(timeout(Duration::from_millis(100), socket.next())
            .await
            .is_err());

        let original = server.client_slot.write().await.take();
        assert!(server
            .frame_tx
            .send(Projection::new(
                original.as_ref(),
                "fictional old generation".into(),
            ))
            .is_ok());
        assert!(
            timeout(Duration::from_millis(150), socket.next())
                .await
                .is_err(),
            "replacement must not authorize a previous client's queued data"
        );
        *server.client_slot.write().await = original;

        restriction.held.store(false, Ordering::Release);
        server.broadcast_frame("fictional public frame");
        let message = timeout(Duration::from_secs(2), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.to_text().unwrap(), "fictional public frame");
        allowed.store(false, Ordering::Release);
        assert!(timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url)
        )
        .await
        .unwrap()
        .is_err());
        server.shutdown().await;
        fake_peer.abort();
    }

    #[tokio::test]
    async fn shared_http_tabs_recheck_the_original_projection_before_writing() {
        use crate::native::guarded_broker::private_receiver::projection_fixture::{
            client, Restriction,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::{timeout, Duration};

        async fn request(server: &StreamServer) -> String {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", server.port()))
                .await
                .unwrap();
            stream
                .write_all(b"GET /api/tabs HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            timeout(Duration::from_secs(3), stream.read_to_string(&mut response))
                .await
                .unwrap()
                .unwrap();
            response
        }

        let restriction = Arc::new(Restriction(AtomicBool::new(false)));
        let (source, peer) = client(restriction.clone()).await;
        let (server, slot) = StreamServer::start_without_client(0, "http-fixture".into(), true)
            .await
            .unwrap();
        let cdp_task = server.cdp_task.lock().await.take().unwrap();
        cdp_task.abort();
        assert!(cdp_task.await.unwrap_err().is_cancelled());
        *slot.write().await = Some(source.clone());
        server
            .broadcast_tabs(Some(&source), &[json!({"title":"synthetic-tab"})])
            .await;
        assert!(request(&server).await.contains("synthetic-tab"));
        restriction.0.store(true, Ordering::Release);
        let held = request(&server).await;
        assert!(held.contains("423 Locked"), "{held}");
        assert!(!held.contains("synthetic-tab"));
        let (replacement, replacement_peer) =
            client(Arc::new(Restriction(AtomicBool::new(false)))).await;
        *slot.write().await = Some(replacement);
        let stale = request(&server).await;
        assert!(stale.contains("200 OK"), "{stale}");
        assert!(!stale.contains("synthetic-tab"));
        server.shutdown().await;
        peer.abort();
        replacement_peer.abort();
    }

    async fn stream_fixture_options(server: &StreamServer) -> Vec<u8> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        use tokio::time::{timeout, Duration};

        let mut client = TcpStream::connect(("127.0.0.1", server.port()))
            .await
            .unwrap();
        let _ = client
            .write_all(b"OPTIONS / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await;
        let mut response = Vec::new();
        let result = timeout(Duration::from_secs(2), client.read_to_end(&mut response))
            .await
            .expect("fixture connection was never closed");
        if let Err(error) = result {
            assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
        }
        response
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_retirement_does_not_wait_for_synchronous_handler_work() {
        use tokio::sync::oneshot;
        use tokio::time::{timeout, Duration};

        let (server, _) = StreamServer::start_ordinary(0, "ordinary-fixture".into(), |_| true)
            .expect("fixture listener binds");
        server.activate_ordinary().unwrap();
        let server = Arc::new(server);
        let (entered_tx, entered_rx) = oneshot::channel();
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel();
        let execution = tokio::spawn({
            let server = server.clone();
            async move {
                server
                    .enter_dispatch(async move {
                        entered_tx.send(()).unwrap();
                        unblock_rx.recv().unwrap();
                        "entered"
                    })
                    .await
            }
        });
        timeout(Duration::from_secs(2), entered_rx)
            .await
            .unwrap()
            .unwrap();

        let (retired_tx, retired_rx) = oneshot::channel();
        let retirement = std::thread::spawn({
            let server = server.clone();
            move || {
                server.retire_ordinary_dispatch();
                let _ = retired_tx.send(());
            }
        });
        let retired_while_blocked = timeout(Duration::from_secs(2), retired_rx).await.is_ok();
        unblock_tx.send(()).unwrap();
        retirement.join().unwrap();
        assert_eq!(execution.await.unwrap(), Some("entered"));
        assert!(!server.permits_dispatch("ordinary-fixture"));
        server.shutdown().await;
        assert!(
            retired_while_blocked,
            "retirement waited for synchronous handler work"
        );
    }

    #[tokio::test]
    async fn ordinary_stream_drops_pending_connections_before_http_dispatch() {
        use futures_util::StreamExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::net::TcpStream;
        use tokio::time::{timeout, Duration};

        let released = Arc::new(AtomicBool::new(false));
        let retired = Arc::new(AtomicBool::new(false));
        let admit = {
            let released = Arc::clone(&released);
            let retired = Arc::clone(&retired);
            move |lane: &str| {
                lane == "ordinary-fixture"
                    && released.load(Ordering::Acquire)
                    && !retired.load(Ordering::Acquire)
            }
        };
        let (server, _) = StreamServer::start_ordinary(0, "ordinary-fixture".into(), admit.clone())
            .expect("fixture listener binds");

        // The kernel must refuse a connection while the port is only reserved.
        // Waiting for userspace to accept and close it leaves a backlog race.
        let early = timeout(
            Duration::from_secs(2),
            TcpStream::connect(("127.0.0.1", server.port())),
        )
        .await
        .expect("fixture connect did not complete");
        assert_eq!(
            early
                .expect_err("prepublication TCP handshake succeeded")
                .kind(),
            std::io::ErrorKind::ConnectionRefused
        );
        server.activate_ordinary().unwrap();
        released.store(true, Ordering::Release);

        let url = format!("ws://127.0.0.1:{}/", server.port());
        let (mut active, _) = timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url),
        )
        .await
        .unwrap()
        .expect("released lane serves its direct stream");
        let message = timeout(Duration::from_secs(2), active.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let status: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
        assert_eq!(status["type"], "status");
        assert_eq!(status["connected"], false);

        // A shared proxy route must refuse without contacting the named port.
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_port = proxy.local_addr().unwrap().port();
        let wrong_route = format!("{url}api/stream/{proxy_port}");
        assert!(timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(wrong_route)
        )
        .await
        .unwrap()
        .is_err());
        assert!(timeout(Duration::from_millis(50), proxy.accept())
            .await
            .is_err());

        let (foreign, _) =
            StreamServer::start_ordinary(0, "foreign-fixture".into(), admit).unwrap();
        foreign.activate_ordinary().unwrap();
        assert!(stream_fixture_options(&foreign).await.is_empty());
        foreign.shutdown().await;

        retired.store(true, Ordering::Release);
        assert!(timeout(
            Duration::from_secs(2),
            tokio_tungstenite::connect_async(&url)
        )
        .await
        .unwrap()
        .is_err());
        assert_eq!(*server.client_count.lock().await, 1);
        server.shutdown().await;
        assert_eq!(*server.client_count.lock().await, 0);
        let closed = timeout(Duration::from_secs(2), active.next())
            .await
            .expect("no teardown on the existing stream");
        assert!(!matches!(closed, Some(Ok(message)) if !message.is_close()));
        assert!(TcpStream::connect(("127.0.0.1", server.port()))
            .await
            .is_err());

        let (legacy, _) = StreamServer::start_without_client(0, "legacy-fixture".into(), false)
            .await
            .unwrap();
        let response = stream_fixture_options(&legacy).await;
        assert!(response.starts_with(b"HTTP/1.1 204 No Content"));
        legacy.shutdown().await;
    }

    #[tokio::test]
    async fn set_cdp_session_id_clears_cached_frame_on_target_change() {
        let (server, _) = StreamServer::start_without_client(0, "stream-test".to_string(), false)
            .await
            .expect("stream server should bind");

        server
            .set_cdp_session_id(Some("session-a".to_string()))
            .await;
        server.broadcast_frame(r#"{"type":"frame","data":"old"}"#);
        assert!(
            server.last_frame.read().await.is_some(),
            "test setup should cache a frame"
        );

        server
            .set_cdp_session_id(Some("session-b".to_string()))
            .await;
        assert!(
            server.last_frame.read().await.is_none(),
            "target changes must not replay a stale frame to new stream viewers"
        );

        server.shutdown().await;
    }

    #[tokio::test]
    async fn set_cdp_session_id_preserves_cached_frame_for_same_target() {
        let (server, _) = StreamServer::start_without_client(0, "stream-test".to_string(), false)
            .await
            .expect("stream server should bind");

        server
            .set_cdp_session_id(Some("session-a".to_string()))
            .await;
        server.broadcast_frame(r#"{"type":"frame","data":"current"}"#);
        server
            .set_cdp_session_id(Some("session-a".to_string()))
            .await;
        assert!(
            server.last_frame.read().await.is_some(),
            "same-target refreshes should keep the last frame cache"
        );

        server.shutdown().await;
    }
    #[test]
    fn test_allowed_origin_none() {
        assert!(is_allowed_origin(None));
    }

    #[test]
    fn test_allowed_origin_file() {
        assert!(is_allowed_origin(Some("file:///path/to/file")));
    }

    #[test]
    fn test_allowed_origin_localhost() {
        assert!(is_allowed_origin(Some("http://localhost:3000")));
        assert!(is_allowed_origin(Some("http://127.0.0.1:8080")));
    }

    #[test]
    fn test_disallowed_origin() {
        assert!(!is_allowed_origin(Some("http://evil.com")));
    }

    #[test]
    fn test_frame_metadata_default() {
        let meta = FrameMetadata::default();
        assert_eq!(meta.device_width, 1280);
        assert_eq!(meta.device_height, 720);
        assert_eq!(meta.page_scale_factor, 1.0);
    }
}
