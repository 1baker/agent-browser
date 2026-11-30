use serde_json::Value;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::signal;
use tokio::sync::{mpsc, watch, Mutex, Notify, RwLock};

use super::action_runtime::DaemonState;
use super::control_plane::{ControlPlaneHandle, ControlPlaneWorker};
use super::state;
use super::stream::StreamServer;
use crate::connection::write_daemon_process_identity;
use crate::process_identity::capture_process_identity;
use agent_browser_cdp::client::CdpClient;

#[cfg(target_os = "linux")]
mod passive_start;

pub(crate) const DEV_TRANSITION_ENV: &str = "AGENT_BROWSER_DEV_TRANSITION_ID";

const DAEMON_AUTH_TOKEN_ENV: &str = "AGENT_BROWSER_DAEMON_AUTH_TOKEN";
const DAEMON_AUTH_FIELD: &str = "_agentBrowserAuthToken";
const CONNECTION_READ_AHEAD_CAPACITY: usize = 8;

/// Build the runtime host on the same bounded stack used for Service State
/// serialization. Commands may own large parsed snapshots until dispatch
/// finishes, so both decoding and value destruction need this stack budget.
pub(crate) fn build_runtime(worker_threads: usize) -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .thread_stack_size(super::service_store::SERVICE_STATE_JSON_STACK_BYTES)
        .enable_all()
        .build()
        .map_err(|error| format!("could not start daemon runtime: {error}"))
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct UnixSocketIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn unix_socket_identity(path: &Path) -> Option<UnixSocketIdentity> {
    use std::os::unix::fs::MetadataExt;

    let metadata = fs::metadata(path).ok()?;
    Some(UnixSocketIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(unix)]
fn unix_socket_path_is_owned(path: &Path, identity: UnixSocketIdentity) -> bool {
    unix_socket_identity(path) == Some(identity)
}

/// Remove authentication metadata only for the endpoint and token this host
/// still owns. A replacement token or unreadable file remains evidence.
fn cleanup_owned_auth_token(
    socket_dir: &Path,
    endpoint_key: &str,
    expected_token: &str,
    owns_endpoint: bool,
) {
    if !owns_endpoint || expected_token.is_empty() {
        return;
    }
    let token_path = socket_dir.join(format!("{endpoint_key}.token"));
    if fs::read_to_string(&token_path).is_ok_and(|token| token.trim() == expected_token) {
        let _ = fs::remove_file(token_path);
    }
}

fn secure_daemon_dir(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

fn secure_daemon_file(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

fn file_sha256(path: &Path) -> Result<String, std::io::Error> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

pub async fn run_daemon(session: &str) {
    if let Err(error) = run_daemon_startup(session, None).await {
        eprintln!("{error}");
        process::exit(1);
    }
}

pub(crate) async fn run_supervised_daemon(session: &str, token: &str) -> Result<(), String> {
    run_daemon_startup(session, Some(token)).await
}

async fn run_daemon_startup(session: &str, supervised_token: Option<&str>) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    if let Some((startup, start)) = passive_start::Startup::from_environment()? {
        let token = supervised_token.ok_or("passive startup requires the supervised host")?;
        // An implicit connection socket directory may still follow the old
        // ingress selector. Bind and publish auth only in the explicit DEV path.
        let socket_dir = env::var("AGENT_BROWSER_SOCKET_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or("passive startup requires an explicit absolute DEV socket directory")?;
        let socket_path = socket_dir.join(format!(
            "{}.sock",
            crate::runtime_host::endpoint_key(session)
        ));
        let endpoints = startup.prepare(&start, session, &socket_path, || {
            crate::connection::write_daemon_auth_token(session, token)
        })?;
        run_daemon_inner(session, Some((startup, start, endpoints))).await;
        return Ok(());
    }

    if let Some(token) = supervised_token {
        crate::connection::write_daemon_auth_token(session, token)?;
    }
    run_daemon_inner(
        session,
        #[cfg(target_os = "linux")]
        None,
    )
    .await;
    Ok(())
}

async fn run_daemon_inner(
    session: &str,
    #[cfg(target_os = "linux")] passive: Option<(
        passive_start::Startup,
        passive_start::SelectedStart,
        passive_start::ReservedEndpoints,
    )>,
) {
    let startup_started = Instant::now();
    #[cfg(target_os = "linux")]
    let is_passive = passive.is_some();
    #[cfg(not(target_os = "linux"))]
    let is_passive = false;
    if !is_passive {
        super::service_failure_journal::initialize_failure_journal();
    }
    let socket_dir = get_daemon_socket_dir();
    let endpoint_key = crate::runtime_host::endpoint_key(session).to_string();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }
    secure_daemon_dir(&socket_dir);

    let daemon_auth_token = match env::var(DAEMON_AUTH_TOKEN_ENV) {
        Ok(token) if !token.is_empty() => Arc::new(token),
        _ => {
            let _ = writeln!(
                std::io::stderr(),
                "Missing {} for daemon session authentication",
                DAEMON_AUTH_TOKEN_ENV
            );
            process::exit(1);
        }
    };

    // When debug mode is on, redirect stderr to a log file so daemon
    // output can be inspected (the daemon normally has stderr piped to its
    // parent which drops the read end after startup).
    #[cfg(unix)]
    if env::var("AGENT_BROWSER_DEBUG").is_ok() {
        let log_path = socket_dir.join(format!("{}.log", endpoint_key));
        if let Ok(file) = fs::File::create(&log_path) {
            use std::os::unix::io::IntoRawFd;
            let fd = file.into_raw_fd();
            unsafe {
                libc::dup2(fd, 2);
                libc::close(fd);
            }
            let _ = writeln!(
                std::io::stderr(),
                "[daemon] Debug logging started for session: {}",
                session
            );
            log_startup_milestone(startup_started, "debug-log-ready");
        }
    } else {
        // Redirect stderr to /dev/null to prevent daemon crash when the
        // parent CLI drops the piped stderr handle after startup.  Cloud
        // providers (AgentCore, Browserbase, etc.) may write to stderr
        // during connection setup; a broken pipe would kill the daemon.
        #[cfg(unix)]
        {
            use std::os::unix::io::IntoRawFd;
            if let Ok(devnull) = fs::File::create("/dev/null") {
                let fd = devnull.into_raw_fd();
                unsafe {
                    libc::dup2(fd, 2);
                    libc::close(fd);
                }
            }
        }
    }

    let socket_path = socket_dir.join(format!("{}.sock", endpoint_key));
    let pid_path = socket_dir.join(format!("{}.pid", endpoint_key));
    let _ = fs::write(&pid_path, process::id().to_string());
    secure_daemon_file(&pid_path);
    log_startup_milestone(startup_started, "pid-written");

    let daemon_executable = env::current_exe().ok();
    let daemon_identity = daemon_executable
        .as_deref()
        .and_then(|path| capture_process_identity(process::id(), Some(path), None));
    let Some(daemon_identity) = daemon_identity else {
        let _ = writeln!(
            std::io::stderr(),
            "Failed to capture daemon process identity"
        );
        process::exit(1);
    };
    if let Err(error) = write_daemon_process_identity(session, &daemon_identity) {
        let _ = writeln!(std::io::stderr(), "{error}");
        process::exit(1);
    }
    log_startup_milestone(startup_started, "process-identity-written");

    let version_path = socket_dir.join(format!("{}.version", endpoint_key));
    let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));
    secure_daemon_file(&version_path);
    log_startup_milestone(startup_started, "version-written");

    let executable_sha_path = socket_dir.join(format!("{}.sha256", endpoint_key));
    let _ = fs::write(&executable_sha_path, "pending");
    secure_daemon_file(&executable_sha_path);
    log_startup_milestone(startup_started, "executable-sha-pending");

    // On Unix the daemon listens on a Unix domain socket; on Windows it uses
    // TCP, so there is no .sock file — only a .port file written by the server.
    #[cfg(unix)]
    if !is_passive && socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }

    #[cfg(unix)]
    let socket_listener = if is_passive {
        // The successor already owns the bound descriptor. It must not
        // create an accept queue while the operator still holds the drain.
        write_executable_sha_in_background(executable_sha_path.clone(), startup_started);
        None
    } else {
        match tokio::net::UnixListener::bind(&socket_path) {
            Ok(listener) => {
                secure_daemon_file(&socket_path);
                log_startup_milestone(startup_started, "socket-bound");
                write_executable_sha_in_background(executable_sha_path.clone(), startup_started);
                Some(listener)
            }
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to bind socket: {}", e);
                process::exit(1);
            }
        }
    };
    #[cfg(unix)]
    let socket_identity = unix_socket_identity(&socket_path);

    #[cfg(windows)]
    {
        let _ = fs::remove_file(socket_dir.join(format!("{}.port", endpoint_key)));
    }

    let runtime_host_manifest_path = if crate::runtime_host::admission_enabled() {
        let executable_generation = env::current_exe()
            .map_err(std::io::Error::other)
            .and_then(|path| file_sha256(&path));
        match executable_generation.and_then(|generation| {
            crate::runtime_host::write_manifest(&socket_dir, generation)
                .map_err(std::io::Error::other)
        }) {
            Ok((path, manifest)) => Some((path, manifest)),
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "Failed to publish runtime host: {error}");
                #[cfg(unix)]
                let _ = fs::remove_file(&socket_path);
                process::exit(1);
            }
        }
    } else {
        None
    };

    #[cfg(target_os = "linux")]
    let (released, socket_listener, prebound_streams, _reserved_control) =
        if let Some((startup, start, mut endpoints)) = passive {
            let (_, manifest) = runtime_host_manifest_path
                .as_ref()
                .expect("managed passive host");
            let released = passive_start::require(
                startup
                    .wait_for_release(&socket_dir, start, &daemon_identity, manifest, &endpoints)
                    .await,
            );
            if released {
                let (control, streams) = passive_start::require(
                    endpoints
                        .activate()
                        .map_err(|error| format!("passive startup listen: {error}")),
                );
                super::service_failure_journal::initialize_failure_journal();
                (true, Some(control), Some(streams), Some(endpoints))
            } else {
                (false, None, None, Some(endpoints))
            }
        } else {
            (true, socket_listener, None, None)
        };
    #[cfg(not(target_os = "linux"))]
    let released = true;

    let stream_path = socket_dir.join(format!("{}.stream", session));
    let active = async {
        let _ = fs::remove_file(&stream_path);
        let _ = fs::remove_file(socket_dir.join(format!("{}.engine", session)));
        let _ = fs::remove_file(socket_dir.join(format!("{}.provider", session)));
        let _ = fs::remove_file(socket_dir.join(format!("{}.extensions", session)));

        if let Ok(days_str) = env::var("AGENT_BROWSER_STATE_EXPIRE_DAYS") {
            if let Ok(days) = days_str.parse::<u64>() {
                if days > 0 {
                    let _ = state::state_clean(days);
                }
            }
        }

        let mut stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>> = None;
        let mut stream_server_instance: Option<Arc<StreamServer>> = None;
        let preferred_port = env::var("AGENT_BROWSER_STREAM_PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let strict_stream_port = env::var("AGENT_BROWSER_STREAM_PORT_STRICT")
            .ok()
            .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"));
        match StreamServer::start_without_client(
            preferred_port,
            session.to_string(),
            !strict_stream_port,
        )
        .await
        {
            Ok((stream_server, client_slot)) => {
                stream_client = Some(client_slot.clone());
                if let Err(e) = fs::write(&stream_path, stream_server.port().to_string()) {
                    let _ = writeln!(std::io::stderr(), "Failed to write .stream file: {}", e);
                } else {
                    secure_daemon_file(&stream_path);
                }
                stream_server_instance = Some(Arc::new(stream_server));
                log_startup_milestone(startup_started, "stream-server-ready");
            }
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Stream server failed to start: {}", e);
                log_startup_milestone(startup_started, "stream-server-failed");
                if strict_stream_port {
                    process::exit(1);
                }
            }
        }

        // Do not move stable ingress merely because the replacement control socket
        // exists. Publish it only after the host's stream surface is also ready.
        if let Some((_, manifest)) = runtime_host_manifest_path.as_ref().filter(|_| !is_passive) {
            let ingress_path =
                crate::runtime_host_ingress::RuntimeHostIngressRepository::default_path();
            if ingress_path.is_file() {
                let repository =
                    crate::runtime_host_ingress::RuntimeHostIngressRepository::new(ingress_path);
                if let Err(error) = repository.adopt_current_process_replacement(
                    socket_dir.clone(),
                    manifest.executable_generation.clone(),
                    manifest.host_id.clone(),
                    manifest.socket_identity.clone(),
                ) {
                    let _ = writeln!(
                        std::io::stderr(),
                        "Runtime host ingress reconciliation deferred: {error}"
                    );
                }
            }
        }

        // Auto-shutdown the daemon after this many ms of inactivity (no commands received).
        // Disabled when unset or 0.
        let idle_timeout_ms = env::var("AGENT_BROWSER_IDLE_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0);
        let service_reconcile_interval_ms = env::var("AGENT_BROWSER_SERVICE_RECONCILE_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0);
        let service_job_timeout_ms = env::var("AGENT_BROWSER_SERVICE_JOB_TIMEOUT_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0);
        let service_monitor_interval_ms = env::var("AGENT_BROWSER_SERVICE_MONITOR_INTERVAL_MS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ms| ms > 0);

        run_socket_server(
            #[cfg(unix)]
            socket_listener.expect("active Unix control listener"),
            &socket_path,
            session,
            daemon_auth_token.clone(),
            stream_client,
            stream_server_instance,
            idle_timeout_ms,
            service_reconcile_interval_ms,
            service_job_timeout_ms,
            service_monitor_interval_ms,
        )
        .await
    };
    let result = if released {
        #[cfg(target_os = "linux")]
        if let Some(streams) = prebound_streams {
            StreamServer::with_prebound_startup_streams(streams, active).await
        } else {
            active.await
        }
        #[cfg(not(target_os = "linux"))]
        active.await
    } else {
        Ok(())
    };

    // A retiring executable-handoff daemon must not delete artifacts written
    // by its replacement after the shared session path has been rebound.
    #[cfg(unix)]
    let owns_session_artifacts =
        socket_identity.is_some_and(|identity| unix_socket_path_is_owned(&socket_path, identity));
    #[cfg(windows)]
    let owns_session_artifacts = true;

    cleanup_owned_auth_token(
        &socket_dir,
        &endpoint_key,
        daemon_auth_token.as_str(),
        owns_session_artifacts,
    );

    #[cfg(unix)]
    if owns_session_artifacts {
        let _ = fs::remove_file(&socket_path);
    }
    #[cfg(windows)]
    {
        let _ = fs::remove_file(socket_dir.join(format!("{}.port", endpoint_key)));
    }
    if owns_session_artifacts {
        let _ = fs::remove_file(&pid_path);
        let _ = fs::remove_file(socket_dir.join(format!("{}.identity.json", endpoint_key)));
        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_file(&executable_sha_path);
        if released {
            let _ = fs::remove_file(&stream_path);
            let _ = fs::remove_file(socket_dir.join(format!("{}.engine", session)));
            let _ = fs::remove_file(socket_dir.join(format!("{}.provider", session)));
            let _ = fs::remove_file(socket_dir.join(format!("{}.extensions", session)));
        }
        if let Some((path, _)) = runtime_host_manifest_path.as_ref() {
            crate::runtime_host::remove_manifest_if_owned(path);
        }
    }

    if let Err(e) = result {
        let _ = writeln!(std::io::stderr(), "Daemon error: {}", e);
        process::exit(1);
    }
}

fn log_startup_milestone(startup_started: Instant, label: &str) {
    if env::var("AGENT_BROWSER_DEBUG").is_ok() {
        let _ = writeln!(
            std::io::stderr(),
            "[daemon] startup {} at {}ms",
            label,
            startup_started.elapsed().as_millis()
        );
    }
}

fn write_executable_sha_in_background(executable_sha_path: PathBuf, startup_started: Instant) {
    tokio::task::spawn_blocking(move || {
        if let Ok(current_exe) = env::current_exe() {
            if let Ok(sha256) = file_sha256(&current_exe) {
                let _ = fs::write(&executable_sha_path, sha256);
                secure_daemon_file(&executable_sha_path);
                log_startup_milestone(startup_started, "executable-sha-written");
            }
        }
    });
}

#[derive(Clone)]
struct RuntimeLane {
    broker_generation: Arc<()>,
    effect_policy_generation: String,
    control_plane: ControlPlaneHandle,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    stream_file: Option<PathBuf>,
    config: crate::runtime_host::RuntimeLaneConfig,
    configuration_committed: bool,
}

/// Source-owned witness to an existing lane, never a lane constructor or a
/// caller-supplied policy. Generation identity survives only this exact lane.
#[derive(Clone)]
pub(crate) struct RetainedBrokerLane {
    lanes: Arc<crate::runtime_host::RuntimeLaneRegistry<RuntimeLane>>,
    name: String,
    generation: Arc<()>,
    effect_policy_generation: String,
    config: crate::runtime_host::RuntimeLaneConfig,
}

impl RetainedBrokerLane {
    pub(crate) fn same_generation(&self, other: &Self) -> bool {
        self.name == other.name && Arc::ptr_eq(&self.generation, &other.generation)
    }
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn effect_policy_generation(&self) -> Result<&str, String> {
        self.current_config()?;
        Ok(&self.effect_policy_generation)
    }
    pub(crate) fn current_config(&self) -> Result<&crate::runtime_host::RuntimeLaneConfig, String> {
        let current = self
            .lanes
            .get(&self.name)
            .ok_or("broker_retained_lane_ended")?;
        if !Arc::ptr_eq(&current.broker_generation, &self.generation)
            || current.config != self.config
        {
            return Err("broker_retained_lane_changed".into());
        }
        Ok(&self.config)
    }
}

/// A private lane witness over a real disposable registry/control worker.
/// This helper supplies no admission or browser-command implementation.
#[cfg(test)]
pub(crate) fn retained_broker_lane_for_fixture(
    socket_dir: PathBuf,
    name: &str,
) -> RetainedBrokerLane {
    RuntimeHostRouter::new(
        socket_dir,
        name,
        None,
        None,
        None,
        RuntimeHostWorkerOptions {
            service_reconcile_interval_ms: None,
            service_job_timeout_ms: None,
            service_monitor_interval_ms: None,
        },
    )
    .expect("disposable lane")
    .retained_broker_lane(name)
    .expect("retained fixture lane")
}

/// Disposable real router and authenticated socket handler. This replaces no
/// admission, worker, ownership, policy or response-delivery implementation.
#[cfg(all(test, target_os = "linux"))]
#[derive(Clone)]
pub(crate) struct RetainedBrokerSocketFixture {
    router: RuntimeHostRouter,
    name: String,
}

#[cfg(all(test, target_os = "linux"))]
impl RetainedBrokerSocketFixture {
    pub(crate) fn new(
        socket_dir: PathBuf,
        name: &str,
        shared: super::browser_session_host::SharedBrowserSessionHost,
    ) -> Self {
        let mut router = RuntimeHostRouter::new(
            socket_dir,
            name,
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: None,
                service_monitor_interval_ms: None,
            },
        )
        .expect("disposable socket router");
        router.browser_sessions = shared;
        Self {
            router,
            name: name.into(),
        }
    }
    pub(crate) fn lane(&self) -> RetainedBrokerLane {
        self.router
            .retained_broker_lane(&self.name)
            .expect("existing socket lane")
    }
    pub(crate) async fn serve(&self, stream: tokio::net::UnixStream) {
        handle_connection(
            stream,
            self.router.clone(),
            &self.name,
            None,
            None,
            Arc::new(Notify::new()),
            Arc::new("public-synthetic-cache-auth".into()),
        )
        .await;
    }
}

#[derive(Clone)]
struct RuntimeHostRouter {
    lanes: Arc<crate::runtime_host::RuntimeLaneRegistry<RuntimeLane>>,
    browser_sessions:
        Arc<std::sync::Mutex<Option<super::browser_session_host::DefaultBrowserSessionHost>>>,
    guarded_broker: Arc<super::guarded_broker::Controller>,
    creation_lock: Arc<Mutex<()>>,
    socket_dir: PathBuf,
    service_reconcile_interval_ms: Option<u64>,
    service_job_timeout_ms: Option<u64>,
    service_monitor_interval_ms: Option<u64>,
    browser_session_reap_interval_ms: u64,
}

#[derive(Clone, Copy)]
struct RuntimeHostWorkerOptions {
    service_reconcile_interval_ms: Option<u64>,
    service_job_timeout_ms: Option<u64>,
    service_monitor_interval_ms: Option<u64>,
}

impl RuntimeHostRouter {
    /// Inspect only existing Source-owned state. Never call lane(), load a
    /// missing host, acquire a cached client, or dispatch a browser command.
    fn inspect_effect_policy(&self, lane: &str, command: &Value) -> Result<Value, String> {
        use super::manager_effect_policy as policy;
        let request = policy::Request::parse(command["request"].clone())?;
        if request.session_name != lane {
            return Err("manager_effect_policy_lane_mismatch".into());
        }
        let registered = self
            .lanes
            .get(lane)
            .ok_or("manager_effect_policy_lane_unavailable")?;
        if !registered.configuration_committed {
            return Err("manager_effect_policy_lane_uncommitted".into());
        }
        if registered.config.runtime_profile.as_deref() != Some(request.profile_id.as_str())
            || registered.config.session_name.as_deref() != Some(request.session_name.as_str())
        {
            return Err("manager_effect_policy_lane_scope_changed".into());
        }
        // Bind the same snapshot whose commitment/profile/name were checked.
        // A replacement must fail current_config(), never supply a new default.
        let witness = RetainedBrokerLane {
            lanes: self.lanes.clone(),
            name: lane.into(),
            generation: registered.broker_generation,
            effect_policy_generation: registered.effect_policy_generation,
            config: registered.config,
        };
        let generation = witness.effect_policy_generation()?.to_string();
        if request
            .expected_lane_generation
            .as_ref()
            .is_some_and(|expected| expected != &generation)
        {
            return Err("manager_effect_policy_lane_changed".into());
        }
        let lane_view = policy::inspect_lane(witness.current_config()?, &request)?;
        let (runtime, browser, tab, native_stamp) =
            super::browser_session_host::existing_effect_policy_context(
                &self.browser_sessions,
                &request,
            )?;
        let formal_stamp = policy::formal_scope_stamp(&request)?;
        let worker = runtime.inspect_effect_policy(browser, tab, request.clone())?;

        let (current_runtime, browser, tab, current_stamp) =
            super::browser_session_host::existing_effect_policy_context(
                &self.browser_sessions,
                &request,
            )?;
        if current_stamp != native_stamp {
            return Err("manager_effect_policy_scope_changed".into());
        }
        let mut expected = request.clone();
        expected.expected_worker_generation = Some(worker.generation.clone());
        if current_runtime.inspect_effect_policy(browser, tab, expected)? != worker
            || policy::inspect_lane(witness.current_config()?, &request)? != lane_view
            || policy::formal_scope_stamp(&request)? != formal_stamp
            || super::browser_session_host::existing_effect_policy_context(
                &self.browser_sessions,
                &request,
            )?
            .3 != native_stamp
        {
            return Err("manager_effect_policy_changed".into());
        }
        witness.current_config()?;
        let result = policy::Evidence {
            schema_version: policy::RESPONSE_SCHEMA,
            request_sha256: policy::fingerprint(&request)?,
            scope: request,
            host_pid: std::process::id(),
            observed_at_ms: chrono::Utc::now().timestamp_millis(),
            lane_generation: generation,
            policy_allows_scope: lane_view.policy_allows_scope && worker.policy.policy_allows_scope,
            lane: lane_view,
            worker,
            metadata_only: true,
            admission_granted: false,
            browser_currentness_qualified: false,
            aggregate_allowance_granted: false,
        };
        let result =
            serde_json::to_value(result).map_err(|_| "manager_effect_policy_encoding_failed")?;
        if serde_json::to_vec(&result)
            .map_err(|_| "manager_effect_policy_encoding_failed")?
            .len()
            > policy::MAX_BYTES - 1024
        {
            return Err("manager_effect_policy_response_too_large".into());
        }
        Ok(result)
    }

    fn retained_broker_lane(&self, name: &str) -> Option<RetainedBrokerLane> {
        let current = self.lanes.get(name)?;
        Some(RetainedBrokerLane {
            lanes: self.lanes.clone(),
            name: name.into(),
            generation: current.broker_generation,
            effect_policy_generation: current.effect_policy_generation,
            config: current.config,
        })
    }
    fn new(
        socket_dir: PathBuf,
        initial_session: &str,
        stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
        stream_server: Option<Arc<StreamServer>>,
        stream_file: Option<PathBuf>,
        options: RuntimeHostWorkerOptions,
    ) -> Result<Self, String> {
        let initial_config = crate::session_supervisor::runtime_host_supervised_lane_configs()
            .ok()
            .and_then(|configs| {
                configs
                    .into_iter()
                    .find(|(session, _)| session == initial_session)
                    .map(|(_, config)| config)
            });
        let lanes = Arc::new(crate::runtime_host::RuntimeLaneRegistry::new(
            crate::runtime_host::DEFAULT_MAX_RUNTIME_LANES,
        ));
        let browser_sessions = Arc::new(std::sync::Mutex::new(None));
        let initial_state = match initial_config.as_ref() {
            Some(config) => DaemonState::new_for_runtime_lane_with_stream(
                initial_session,
                stream_client.clone(),
                stream_server.clone(),
                config,
            )?,
            None => DaemonState::new_for_session_with_stream(
                initial_session,
                stream_client.clone(),
                stream_server.clone(),
            ),
        };
        let control_plane = ControlPlaneWorker::start_with_options(
            initial_state.with_managed_session_host(browser_sessions.clone()),
            // The committed lane config retains zero as explicitly disabled;
            // the worker represents a disabled timer with None.
            options.service_reconcile_interval_ms.filter(|ms| *ms > 0),
            options.service_job_timeout_ms,
            options.service_monitor_interval_ms.filter(|ms| *ms > 0),
        );
        lanes.insert(
            initial_session.to_string(),
            RuntimeLane {
                broker_generation: Arc::new(()),
                effect_policy_generation: uuid::Uuid::new_v4().to_string(),
                control_plane,
                stream_client,
                stream_server,
                stream_file,
                config: initial_config.clone().unwrap_or_default(),
                configuration_committed: initial_config.is_some(),
            },
        )?;
        Ok(Self {
            lanes,
            browser_sessions,
            guarded_broker: Arc::new(super::guarded_broker::Controller::new()),
            creation_lock: Arc::new(Mutex::new(())),
            socket_dir,
            service_reconcile_interval_ms: options.service_reconcile_interval_ms,
            service_job_timeout_ms: options.service_job_timeout_ms,
            service_monitor_interval_ms: options.service_monitor_interval_ms,
            browser_session_reap_interval_ms: browser_session_reap_interval_ms(
                options.service_reconcile_interval_ms,
            ),
        })
    }

    async fn preload_supervised_lanes(&self, initial_session: &str) -> Result<(), String> {
        if !crate::runtime_host::admission_enabled() {
            return Ok(());
        }
        for (session, config) in crate::session_supervisor::runtime_host_supervised_lane_configs()?
        {
            if session != initial_session {
                self.lane(&session, Some(config)).await?;
            }
        }
        Ok(())
    }

    async fn lane(
        &self,
        session: &str,
        config: Option<crate::runtime_host::RuntimeLaneConfig>,
    ) -> Result<RuntimeLane, String> {
        if let Some(lane) = self.lanes.get(session) {
            if lane.configuration_committed || config.is_none() {
                return Ok(lane);
            }
        }
        if !crate::runtime_host::admission_enabled() {
            return Err(format!("runtime_host_lane_not_admitted: {session}"));
        }

        let _creation_guard = self.creation_lock.lock().await;
        if let Some(lane) = self.lanes.get(session) {
            if !lane.configuration_committed {
                if let Some(config) = config.as_ref() {
                    let old = self
                        .lanes
                        .remove(session)
                        .ok_or_else(|| "runtime_host_bootstrap_lane_disappeared".to_string())?;
                    old.control_plane.shutdown().await;
                    let control_plane = ControlPlaneWorker::start_with_options(
                        DaemonState::new_for_runtime_lane_with_stream(
                            session,
                            old.stream_client.clone(),
                            old.stream_server.clone(),
                            config,
                        )?
                        .with_managed_session_host(self.browser_sessions.clone()),
                        config.service_reconcile_interval_ms.filter(|ms| *ms > 0),
                        config.service_job_timeout_ms,
                        config.service_monitor_interval_ms.filter(|ms| *ms > 0),
                    );
                    return self.lanes.insert(
                        session.to_string(),
                        RuntimeLane {
                            broker_generation: Arc::new(()),
                            effect_policy_generation: uuid::Uuid::new_v4().to_string(),
                            control_plane,
                            stream_client: old.stream_client,
                            stream_server: old.stream_server,
                            stream_file: old.stream_file,
                            config: config.clone(),
                            configuration_committed: true,
                        },
                    );
                }
            }
            return Ok(lane);
        }

        let configuration_committed = config.is_some();
        let config = config.unwrap_or_else(|| crate::runtime_host::RuntimeLaneConfig {
            service_reconcile_interval_ms: self.service_reconcile_interval_ms,
            service_job_timeout_ms: self.service_job_timeout_ms,
            service_monitor_interval_ms: self.service_monitor_interval_ms,
            ..Default::default()
        });
        let stream_port = config.stream_port.unwrap_or(0);
        let (stream_server, stream_client, stream_file) = match StreamServer::start_without_client(
            stream_port,
            session.to_string(),
            true,
        )
        .await
        {
            Ok((server, client)) => {
                let server = Arc::new(server);
                let path = self.socket_dir.join(format!("{session}.stream"));
                fs::write(&path, server.port().to_string()).map_err(|error| {
                    format!("runtime_host_stream_metadata_write_failed: {error}")
                })?;
                secure_daemon_file(&path);
                (Some(server), Some(client), Some(path))
            }
            Err(error) => {
                return Err(format!("runtime_host_stream_start_failed: {error}"));
            }
        };
        let lane = RuntimeLane {
            broker_generation: Arc::new(()),
            effect_policy_generation: uuid::Uuid::new_v4().to_string(),
            control_plane: ControlPlaneWorker::start_with_options(
                DaemonState::new_for_runtime_lane_with_stream(
                    session,
                    stream_client.clone(),
                    stream_server.clone(),
                    &config,
                )?
                .with_managed_session_host(self.browser_sessions.clone()),
                config.service_reconcile_interval_ms.filter(|ms| *ms > 0),
                config.service_job_timeout_ms,
                config.service_monitor_interval_ms.filter(|ms| *ms > 0),
            ),
            stream_client,
            stream_server,
            stream_file,
            config,
            configuration_committed,
        };
        self.lanes.insert(session.to_string(), lane)
    }

    /// Register the real original-name control-plane lane for explicit owner
    /// admission. This grants no profile/task authority and starts no browser.
    /// A committed different configuration is never replaced or weakened.
    async fn prepare_retained_owner_lane(
        &self,
        session: &str,
        command: &Value,
        config: Option<crate::runtime_host::RuntimeLaneConfig>,
    ) -> Result<(), String> {
        let request = super::retained_owner_admission::Request::parse(command["request"].clone())?;
        self.prepare_bound_owner_lane(session, &request.session_name, &request.profile_id, config)
            .await
    }

    /// Shared guarded constructor. A caller chooses explicitly whether to stop
    /// here or continue to admission; this method supplies no authority itself.
    async fn prepare_bound_owner_lane(
        &self,
        session: &str,
        owner_name: &str,
        profile_id: &str,
        config: Option<crate::runtime_host::RuntimeLaneConfig>,
    ) -> Result<(), String> {
        let config = config.ok_or("retained_admission_lane_configuration_required")?;
        if session != owner_name
            || config.runtime_profile.as_deref() != Some(profile_id)
            || config.session_name.as_deref() != Some(owner_name)
            || config.profile.is_some()
            || config.service_reconcile_interval_ms != Some(0)
            || config.service_monitor_interval_ms != Some(0)
        {
            return Err("retained_admission_lane_binding_mismatch".into());
        }
        if let Some(existing) = self.lanes.get(session) {
            if !existing.configuration_committed || existing.config != config {
                return Err("retained_admission_existing_lane_configuration_conflict".into());
            }
        }
        self.lane(session, Some(config.clone())).await?;
        let current = self
            .retained_broker_lane(session)
            .ok_or("retained_admission_lane_disappeared")?;
        if current.current_config()? != &config {
            return Err("retained_admission_existing_lane_configuration_conflict".into());
        }
        Ok(())
    }

    /// Explicit construction stop. It never dispatches an admission, invokes a
    /// retained worker or participates in profile-connection cleanup.
    async fn prepare_owner_state(
        &self,
        session: &str,
        command: &Value,
        config: Option<crate::runtime_host::RuntimeLaneConfig>,
    ) -> Value {
        use super::{manager_effect_policy as policy, retained_owner_prepare as prepare};
        let mut stage = "request";
        let mut lane_attempted = false;
        let mut lane_committed = false;
        let mut shared_host_attempted = false;
        let result: Result<Value, String> = async {
            let request = prepare::Request::parse(command["request"].clone())?;
            if request.scope.session_name != session {
                return Err("retained_owner_prepare_lane_mismatch".into());
            }
            stage = "owner_preflight";
            let scope = request.scope.clone();
            let before = tokio::task::spawn_blocking(move || prepare::existing_owner_stamp(&scope))
                .await
                .map_err(|_| "retained_owner_prepare_preflight_failed")??;
            if let Some(expected) = request.scope.expected_lane_generation.as_deref() {
                let current = self
                    .retained_broker_lane(session)
                    .ok_or("retained_owner_prepare_lane_changed")?;
                if current.effect_policy_generation()? != expected {
                    return Err("retained_owner_prepare_lane_changed".into());
                }
            }
            stage = "lane_registration";
            let present_before = self.lanes.get(session).is_some();
            lane_attempted = true;
            self.prepare_bound_owner_lane(
                session,
                &request.scope.session_name,
                &request.scope.profile_id,
                config,
            )
            .await?;
            let lane = self
                .retained_broker_lane(session)
                .ok_or("retained_owner_prepare_lane_changed")?;
            lane_committed = true;
            let lane_generation = lane.effect_policy_generation()?.to_owned();
            if request
                .scope
                .expected_lane_generation
                .as_ref()
                .is_some_and(|expected| expected != &lane_generation)
            {
                return Err("retained_owner_prepare_lane_changed".into());
            }
            let config_sha256 = policy::fingerprint(lane.current_config()?)?;
            stage = "shared_host";
            shared_host_attempted = request.construct_shared_host;
            let shared = self.browser_sessions.clone();
            let scope = request.scope.clone();
            let construct = request.construct_shared_host;
            let witness = tokio::task::spawn_blocking(move || {
                super::browser_session_host::prepare_shared_host_witness(&shared, &scope, construct)
            })
            .await
            .map_err(|_| "retained_owner_prepare_host_stage_failed")??;
            stage = "binding_recheck";
            let scope = request.scope.clone();
            let after = tokio::task::spawn_blocking(move || prepare::existing_owner_stamp(&scope))
                .await
                .map_err(|_| "retained_owner_prepare_preflight_failed")??;
            if before != after
                || witness
                    .as_ref()
                    .is_some_and(|w| w.native_scope_sha256 != before.native_scope_sha256)
            {
                return Err("retained_owner_prepare_scope_changed".into());
            }
            let observed = super::browser_session_host::prepare_shared_host_witness(
                &self.browser_sessions,
                &request.scope,
                false,
            )?;
            if match (&witness, &observed) {
                (Some(first), Some(second)) => !first.same_instance(second),
                (None, None) => false,
                _ => true,
            } || lane.effect_policy_generation()? != lane_generation
                || policy::fingerprint(lane.current_config()?)? != config_sha256
            {
                return Err("retained_owner_prepare_generation_changed".into());
            }
            let runtime_host_start =
                match crate::process_identity::observe_process(std::process::id()) {
                    crate::process_identity::ProcessObservation::Observed(identity) => {
                        identity.start_token
                    }
                    _ => None,
                }
                .ok_or("retained_owner_prepare_host_identity_unavailable")?;
            stage = "prepared";
            Ok(serde_json::json!({
                "requestSha256":policy::fingerprint(&request)?,"scope":request.scope,
                "runtimeHostPid":std::process::id(),"runtimeHostStartToken":runtime_host_start,
                "laneGeneration":lane_generation,"configurationSha256":config_sha256,
                "lanePresentBefore":present_before,"sharedHost":witness,
                "observedAtMs":chrono::Utc::now().timestamp_millis()
            }))
        }
        .await;
        let mut data = serde_json::json!({
            "schemaVersion":prepare::RESULT_SCHEMA,"stage":stage,
            "laneRegistrationAttempted":lane_attempted,"laneCommitObserved":lane_committed,
            "sharedHostConstructionAttempted":shared_host_attempted,
            "partialStatePossible":result.is_err() && (lane_attempted || shared_host_attempted),
            "rollbackPerformed":false,"metadataOnly":false,
            "admissionGranted":false,"retainedWorkerQualified":false,"policyQualified":false,
            "browserCurrentnessQualified":false,"aggregateAllowanceGranted":false,
            "onceConsumed":false,"browserAttachmentPerformed":false,
            "retainedCachePrepared":false,"urlObserved":false
        });
        match result {
            Ok(evidence) => {
                data["evidence"] = evidence;
                serde_json::json!({"id":command["id"],"success":true,"data":data})
            }
            Err(error) => {
                // Preserve a closed cause and definite stage, not a private
                // policy path or arbitrary lower-level error text.
                let code = error.split(':').next().unwrap_or("");
                let code = if !code.is_empty()
                    && code.len() <= 128
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                {
                    code
                } else {
                    "retained_owner_prepare_stage_failed"
                };
                serde_json::json!({"id":command["id"],"success":false,"error":code,"data":data})
            }
        }
    }

    async fn close_lane(&self, session: &str) {
        if let Some(lane) = self.lanes.remove(session) {
            lane.control_plane.shutdown().await;
            if let Some(server) = lane.stream_server {
                server.shutdown().await;
            }
            if let Some(path) = lane.stream_file {
                let _ = fs::remove_file(path);
            }
        }
    }

    async fn shutdown(&self) {
        for lane in self.lanes.take_all() {
            lane.control_plane.shutdown().await;
            if let Some(server) = lane.stream_server {
                server.shutdown().await;
            }
            if let Some(path) = lane.stream_file {
                let _ = fs::remove_file(path);
            }
        }
        let browser_sessions = self.browser_sessions.clone();
        let _ = tokio::task::spawn_blocking(move || {
            if let Ok(mut host) = browser_sessions.lock() {
                host.take();
            }
        })
        .await;
    }

    async fn handle_browser_session_command(&self, command: Value) -> Value {
        let browser_sessions = self.browser_sessions.clone();
        match tokio::task::spawn_blocking(move || {
            let mut host = browser_sessions
                .lock()
                .map_err(|_| "browser_session_host_lock_poisoned".to_string())?;
            if host.is_none() {
                *host = Some(super::browser_session_host::load_default_browser_session_host()?);
            }
            host.as_mut()
                .ok_or_else(|| "browser_session_host_missing".to_string())
                .map(|host| host.handle_command(&command))
        })
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => serde_json::json!({ "success": false, "error": error }),
            Err(error) => serde_json::json!({
                "success": false,
                "error": format!("browser_session_host_join_failed:{error}"),
            }),
        }
    }
    async fn try_handle_browser_session_handoff(&self, command: Value) -> Option<Value> {
        let id = command.get("id").cloned().unwrap_or(Value::Null);
        if super::browser_session_host::existing_native_task_handoff(&command) {
            let mut focus = command.clone();
            focus["action"] = serde_json::json!("view_focus");
            let result = async {
                // Use the existing operator display queue and recheck its proof
                // after waiting, before taking shared browser ownership.
                let _selection =
                    super::desktop_control_coordinator::begin_service_operator_selection(&focus)
                        .await?;
                let name = command["sessionName"]
                    .as_str()
                    .ok_or("browser_session_field_missing:sessionName")?
                    .to_owned();
                let response = super::browser_session_host::execute_shared_remote_view_open(
                    self.browser_sessions.clone(),
                    name,
                    command,
                )
                .await?
                .ok_or("browser_session_managed_open_not_selected")?;
                super::remote_view::open::managed_remote_view_open_result(response)
            }
            .await;
            return Some(match result {
                Ok(data) => serde_json::json!({"id":id,"success":true,"data":data}),
                Err(error) => serde_json::json!({"id":id,"success":false,"error":error}),
            });
        }
        match super::browser_session_host::resolve_shared_handoff_command(
            self.browser_sessions.clone(),
            command,
        )
        .await
        {
            Ok(Some(data)) => Some(serde_json::json!({ "id":id, "success":true, "data":data })),
            Ok(None) => None,
            Err(error) => Some(serde_json::json!({ "id":id, "success":false, "error":error })),
        }
    }

    async fn try_handle_managed_browser_command(
        &self,
        session_name: &str,
        command: Value,
    ) -> Option<Value> {
        match super::browser_session_host::execute_shared_managed_command(
            self.browser_sessions.clone(),
            session_name.to_string(),
            command,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => Some(serde_json::json!({ "success":false, "error":error })),
        }
    }

    async fn try_handle_browser_session_focus(&self, command: Value) -> Option<Value> {
        let _selection = if command["operatorFocus"] == true
            && command["browserId"]
                .as_str()
                .is_some_and(|id| id.starts_with("browser:"))
        {
            match super::desktop_control_coordinator::begin_service_operator_selection(&command)
                .await
            {
                Ok(guard) => Some(guard),
                Err(error) => {
                    return Some(
                        serde_json::json!({"id":command["id"],"success":false,"error":error}),
                    )
                }
            }
        } else {
            None
        };
        let browser_sessions = self.browser_sessions.clone();
        match tokio::task::spawn_blocking(move || -> Result<Option<Value>, String> {
            let mut host = browser_sessions
                .lock()
                .map_err(|_| "browser_session_host_lock_poisoned".to_string())?;
            if host.is_none() {
                let store =
                    super::browser_session_store::BrowserSessionSqliteStore::default_sqlite()?;
                let state = store.load_session_state()?;
                if browser_session_focus_command(&command, &state).is_none() {
                    return Ok(None);
                }
            } else if host
                .as_ref()
                .is_none_or(|host| browser_session_focus_command(&command, host.state()).is_none())
            {
                return Ok(None);
            }
            // Keep the original view_focus action while checking its signed
            // operator binding. Rewriting it first would bypass that admission.
            if command.get("operatorFocus").and_then(Value::as_bool) == Some(true) {
                use super::service_store::{LockedServiceStateRepository, ServiceStateRepository};
                let admission = LockedServiceStateRepository::default_json()
                    .and_then(|repository| repository.load_snapshot())
                    .and_then(|snapshot| super::stream::verify_operator_focus(&snapshot, &command));
                if let Err(error) = admission {
                    return Ok(Some(serde_json::json!({
                        "id": command["id"].as_str().unwrap_or(""),
                        "success": false,
                        "error": error,
                    })));
                }
            }
            if host.is_none() {
                *host = Some(super::browser_session_host::load_default_browser_session_host()?);
            }
            if command.get("operatorFocus").and_then(Value::as_bool) == Some(true) {
                return host
                    .as_mut()
                    .ok_or("browser_session_host_missing")?
                    .execute_operator_focus(&command)
                    .map(Some);
            }
            let command = browser_session_focus_command(
                &command,
                host.as_ref()
                    .ok_or_else(|| "browser_session_host_missing".to_string())?
                    .state(),
            )
            .ok_or_else(|| "browser_session_focus_route_lost".to_string())?;
            Ok(host.as_mut().map(|host| host.handle_command(&command)))
        })
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => Some(serde_json::json!({ "success": false, "error": error })),
            Err(error) => Some(serde_json::json!({
                "success": false,
                "error": format!("browser_session_host_join_failed:{error}"),
            })),
        }
    }

    async fn reap_browser_sessions(&self) -> Result<(), String> {
        let browser_sessions = self.browser_sessions.clone();
        tokio::task::spawn_blocking(move || {
            let reaped =
                super::browser_session_host::reap_shared_browser_sessions(browser_sessions);
            // Provider provisioning runs after the shared host lock is released.
            // Even a failed reap must not suppress independent spare maintenance.
            let replenished =
                super::browser_session_remote_view::replenish_configured_remote_view_pool();
            reaped.and(replenished)
        })
        .await
        .map_err(|error| format!("browser_session_reap_join_failed:{error}"))?
    }
}

fn browser_session_focus_command(
    command: &Value,
    state: &agent_browser_service_model::BrowserSessionState,
) -> Option<Value> {
    if command.get("action").and_then(Value::as_str) != Some("view_focus") {
        return None;
    }
    let browser_id = command.get("browserId").and_then(Value::as_str)?;
    if !state.browsers.contains_key(browser_id) {
        return None;
    }
    let mut routed = command.clone();
    routed["action"] = Value::String("browser_session_focus".to_string());
    Some(routed)
}

fn browser_session_reap_interval_ms(service_reconcile_interval_ms: Option<u64>) -> u64 {
    const DEFAULT_REAP_INTERVAL_MS: u64 = 30_000;
    service_reconcile_interval_ms
        .unwrap_or(DEFAULT_REAP_INTERVAL_MS)
        .max(1)
}

fn spawn_browser_session_reaper(router: RuntimeHostRouter) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(
            router.browser_session_reap_interval_ms,
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {},
                _ = super::browser_session_remote_view::pool_maintenance_requested() => {},
            }
            if let Err(error) = router.reap_browser_sessions().await {
                let _ = writeln!(std::io::stderr(), "Browser session reaper error: {error}");
            }
        }
    })
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn run_socket_server(
    listener: tokio::net::UnixListener,
    socket_path: &Path,
    session: &str,
    daemon_auth_token: Arc<String>,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_timeout_ms: Option<u64>,
    service_reconcile_interval_ms: Option<u64>,
    service_job_timeout_ms: Option<u64>,
    service_monitor_interval_ms: Option<u64>,
) -> Result<(), String> {
    let stream_file: Option<PathBuf> = if stream_server.is_some() {
        let dir = socket_path.parent().unwrap_or(std::path::Path::new("."));
        Some(dir.join(format!("{}.stream", session)))
    } else {
        None
    };

    let router = RuntimeHostRouter::new(
        socket_path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf(),
        session,
        stream_client,
        stream_server,
        stream_file.clone(),
        RuntimeHostWorkerOptions {
            service_reconcile_interval_ms,
            service_job_timeout_ms,
            service_monitor_interval_ms,
        },
    )?;
    router.preload_supervised_lanes(session).await?;
    let browser_session_reaper = spawn_browser_session_reaper(router.clone());

    let (reset_tx, mut reset_rx) = mpsc::channel::<()>(64);
    let reset_tx = idle_timeout_ms.map(|_| Arc::new(reset_tx));

    // Notifier used by handle_connection to signal the daemon loop to exit
    // after a "close" command, instead of calling process::exit() which skips
    // destructors and can leave Chrome processes orphaned (issue #1113).
    let close_notify = Arc::new(Notify::new());

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        let router = router.clone();
                        let reset_tx = reset_tx.clone();
                        let sf = stream_file.clone();
                        let cn = close_notify.clone();
                        let auth = daemon_auth_token.clone();
                        let fallback_session = session.to_string();
                        tokio::spawn(async move {
                            #[cfg(target_os = "linux")]
                            {
                                use super::guarded_broker::private_receiver::massive_handoff;
                                match massive_handoff::is_massive(&stream).await {
                                    Ok(true) => {
                                        massive_handoff::refuse_unbound(stream).await;
                                        return;
                                    }
                                    Ok(false) => {}
                                    Err(_) => return,
                                }
                            }
                            handle_connection(stream, router, &fallback_session, reset_tx, sf, cn, auth).await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() => {
                router.shutdown().await;
                break;
            }
            _ = reset_rx.recv(), if idle_timeout_ms.is_some() => {
                idle_sleep_pin = idle_timeout_ms
                    .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                continue;
            }
            _ = close_notify.notified() => {
                // "close" command was handled; browser already closed by
                // handle_close(). Break to run cleanup and exit gracefully
                // so destructors fire.
                router.shutdown().await;
                break;
            }
            _ = shutdown_signal() => {
                router.shutdown().await;
                break;
            }
        }
    }

    browser_session_reaper.abort();
    let _ = browser_session_reaper.await;

    Ok(())
}

#[cfg(windows)]
async fn run_socket_server(
    socket_path: &PathBuf,
    session: &str,
    daemon_auth_token: Arc<String>,
    stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
    stream_server: Option<Arc<StreamServer>>,
    idle_timeout_ms: Option<u64>,
    service_reconcile_interval_ms: Option<u64>,
    service_job_timeout_ms: Option<u64>,
    service_monitor_interval_ms: Option<u64>,
) -> Result<(), String> {
    use tokio::net::TcpListener;

    let endpoint_key = crate::runtime_host::endpoint_key(session);
    let preferred_port = get_port_for_session(endpoint_key);
    // Try the hash-derived port first; if it is blocked (e.g. Windows Hyper-V
    // excluded port range), fall back to an OS-assigned ephemeral port.
    let listener = match TcpListener::bind(format!("127.0.0.1:{}", preferred_port)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind TCP: {}", e))?,
    };
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {}", e))?
        .port();

    let socket_dir = socket_path.parent().unwrap_or(std::path::Path::new("."));
    let port_path = socket_dir.join(format!("{}.port", endpoint_key));
    let _ = fs::write(&port_path, actual_port.to_string());
    secure_daemon_file(&port_path);

    let stream_file: Option<PathBuf> = if stream_server.is_some() {
        Some(socket_dir.join(format!("{}.stream", session)))
    } else {
        None
    };

    let router = RuntimeHostRouter::new(
        socket_dir.to_path_buf(),
        session,
        stream_client,
        stream_server,
        stream_file.clone(),
        RuntimeHostWorkerOptions {
            service_reconcile_interval_ms,
            service_job_timeout_ms,
            service_monitor_interval_ms,
        },
    )?;
    router.preload_supervised_lanes(session).await?;
    let browser_session_reaper = spawn_browser_session_reaper(router.clone());

    let (reset_tx, mut reset_rx) = mpsc::channel::<()>(64);
    let reset_tx = idle_timeout_ms.map(|_| Arc::new(reset_tx));

    let close_notify = Arc::new(Notify::new());

    let idle_sleep = idle_timeout_ms.map(|ms| tokio::time::sleep(Duration::from_millis(ms)));
    let mut idle_sleep_pin = idle_sleep.map(Box::pin);

    loop {
        tokio::select! {
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, _)) => {
                        let router = router.clone();
                        let reset_tx = reset_tx.clone();
                        let sf = stream_file.clone();
                        let cn = close_notify.clone();
                        let auth = daemon_auth_token.clone();
                        let fallback_session = session.to_string();
                        tokio::spawn(async move {
                            handle_connection(stream, router, &fallback_session, reset_tx, sf, cn, auth).await;
                        });
                    }
                    Err(e) => {
                        let _ = writeln!(std::io::stderr(), "Accept error: {}", e);
                    }
                }
            }
            _ = async {
                match idle_sleep_pin {
                    Some(ref mut s) => s.as_mut().await,
                    None => std::future::pending::<()>().await,
                }
            }, if idle_timeout_ms.is_some() => {
                router.shutdown().await;
                let _ = fs::remove_file(&port_path);
                break;
            }
            _ = reset_rx.recv(), if idle_timeout_ms.is_some() => {
                idle_sleep_pin = idle_timeout_ms
                    .map(|ms| Box::pin(tokio::time::sleep(Duration::from_millis(ms))));
                continue;
            }
            _ = close_notify.notified() => {
                router.shutdown().await;
                let _ = fs::remove_file(&port_path);
                break;
            }
            _ = shutdown_signal() => {
                router.shutdown().await;
                let _ = fs::remove_file(&port_path);
                break;
            }
        }
    }

    browser_session_reaper.abort();
    let _ = browser_session_reaper.await;

    Ok(())
}

async fn handle_connection<S>(
    stream: S,
    router: RuntimeHostRouter,
    fallback_session: &str,
    idle_reset_tx: Option<Arc<mpsc::Sender<()>>>,
    stream_file_cleanup: Option<PathBuf>,
    close_notify: Arc<Notify>,
    daemon_auth_token: Arc<String>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let (line_tx, mut line_rx) = mpsc::channel(CONNECTION_READ_AHEAD_CAPACITY);
    let (disconnect_tx, mut disconnect_rx) = watch::channel(false);
    // Read independently from command execution so EOF can revoke this exact
    // transport's profile ownership while its queued work reaches a terminal
    // state in the control-plane worker.
    let reader_task = tokio::spawn(async move {
        let mut buf_reader = BufReader::new(reader);
        loop {
            let mut line = String::new();
            match buf_reader.read_line(&mut line).await {
                Ok(0) | Err(_) => break,
                Ok(_) if line_tx.send(line).await.is_err() => return,
                Ok(_) => {}
            }
        }
        let _ = disconnect_tx.send(true);
    });
    let connection_instance_id = super::service_connection_lifetime::new_connection_id();
    let mut disconnect_guard = ProfileConnectionDisconnectGuard {
        connection_id: &connection_instance_id,
        ordinary_seen: false,
    };

    'connection: loop {
        match line_rx.recv().await {
            None => break,
            Some(line) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                if looks_like_http(trimmed) {
                    break;
                }

                let mut cmd: Value = match serde_json::from_str(trimmed) {
                    Ok(v) => v,
                    Err(e) => {
                        let err = serde_json::json!({
                            "success": false,
                            "error": format!("Invalid JSON: {}", e),
                        });
                        let mut resp = serde_json::to_string(&err).unwrap_or_default();
                        resp.push('\n');
                        let _ = writer.write_all(resp.as_bytes()).await;
                        continue;
                    }
                };

                let authenticated = cmd
                    .get(DAEMON_AUTH_FIELD)
                    .and_then(|v| v.as_str())
                    .is_some_and(|token| token == daemon_auth_token.as_str());
                if !authenticated {
                    let err = serde_json::json!({
                        "success": false,
                        "error": "Unauthorized daemon command",
                    });
                    let mut resp = serde_json::to_string(&err).unwrap_or_default();
                    resp.push('\n');
                    let _ = writer.write_all(resp.as_bytes()).await;
                    continue;
                }
                if let Some(obj) = cmd.as_object_mut() {
                    obj.remove(DAEMON_AUTH_FIELD);
                }

                let lane_session = match crate::runtime_host::take_lane(&mut cmd, fallback_session)
                {
                    Ok(session) => session,
                    Err(error) => {
                        let mut response = serde_json::to_string(&serde_json::json!({
                            "success": false,
                            "error": error,
                        }))
                        .unwrap_or_default();
                        response.push('\n');
                        let _ = writer.write_all(response.as_bytes()).await;
                        continue;
                    }
                };
                let lane_config = match crate::runtime_host::take_lane_config(&mut cmd) {
                    Ok(config) => config,
                    Err(error) => {
                        let mut response = serde_json::to_string(&serde_json::json!({
                            "success": false,
                            "error": error,
                        }))
                        .unwrap_or_default();
                        response.push('\n');
                        let _ = writer.write_all(response.as_bytes()).await;
                        continue;
                    }
                };
                let action = cmd
                    .get("action")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned);
                if action.as_deref() == Some("retained_manager_effect_policy") {
                    let current = router.clone();
                    let selected_lane = lane_session.clone();
                    let source_command = cmd.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        current.inspect_effect_policy(&selected_lane, &source_command)
                    })
                    .await
                    .map_err(|_| "manager_effect_policy_worker_unavailable".to_string())
                    .and_then(|value| value);
                    let response = match result {
                        Ok(data) => serde_json::json!({"id":cmd["id"],"success":true,"data":data}),
                        Err(error) => {
                            serde_json::json!({"id":cmd["id"],"success":false,"error":error})
                        }
                    };
                    let mut response = serialize_daemon_response(response).await;
                    response.push('\n');
                    if writer.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                if action.as_deref() == Some("retained_owner_prepare") {
                    let response = router
                        .prepare_owner_state(&lane_session, &cmd, lane_config)
                        .await;
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                // A connection that also used any ordinary route retains the
                // original profile-child disconnect cleanup, even after metadata.
                disconnect_guard.ordinary_seen = true;
                if action.as_deref() == Some("browser_session_admit_service") {
                    let source_request = cmd["request"].clone();
                    let existing = tokio::task::spawn_blocking(move || {
                        let request =
                            super::retained_owner_admission::Request::parse(source_request)?;
                        super::retained_owner_admission::require_existing_owner(&request)
                    })
                    .await
                    .map_err(|_| "retained_admission_preflight_worker_failed".to_string())
                    .and_then(|value| value);
                    let configured = match existing {
                        Ok(()) => {
                            router
                                .prepare_retained_owner_lane(
                                    &lane_session,
                                    &cmd,
                                    lane_config.clone(),
                                )
                                .await
                        }
                        Err(error) => Err(error),
                    };
                    if let Err(error) = configured {
                        let mut response = serialize_daemon_response(
                            serde_json::json!({"id":cmd["id"],"success":false,"error":error}),
                        )
                        .await;
                        response.push('\n');
                        if writer.write_all(response.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }
                if super::guarded_broker::owner_cache::selected(&cmd) {
                    super::service_request_provenance::attribute_native_session(
                        &mut cmd,
                        &lane_session,
                    );
                    let preparation = super::guarded_broker::owner_cache::handle_for_connection(
                        router.browser_sessions.clone(),
                        router.retained_broker_lane(&lane_session),
                        lane_config,
                        cmd,
                    );
                    tokio::pin!(preparation);
                    let reply = tokio::select! {
                        biased;
                        _ = async {
                            if !*disconnect_rx.borrow() { let _ = disconnect_rx.changed().await; }
                        } => break 'connection,
                        reply = &mut preparation => reply,
                    };
                    let mut serialized = serialize_daemon_response(reply.response.clone()).await;
                    serialized.push('\n');
                    let written = tokio::select! {
                        biased;
                        _ = async {
                            if !*disconnect_rx.borrow() { let _ = disconnect_rx.changed().await; }
                        } => false,
                        result = writer.write_all(serialized.as_bytes()) => result.is_ok(),
                    };
                    if !written || reply.delivered().is_err() {
                        break 'connection;
                    }
                    continue;
                }
                if let Some(response) = router
                    .guarded_broker
                    .handle(
                        router.browser_sessions.clone(),
                        &lane_session,
                        router.retained_broker_lane(&lane_session),
                        &cmd,
                    )
                    .await
                {
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                // Managed routing needs the same native caller attribution as
                // the fallback lane before it evaluates an installer claim.
                if action
                    .as_deref()
                    .is_some_and(|action| action.starts_with("browser_session_"))
                    || !super::actions::action_skips_browser_launch(
                        cmd["action"].as_str().unwrap_or(""),
                    )
                    || matches!(
                        cmd["action"].as_str(),
                        Some("close" | "tab_close" | "tab_handle_release" | "tab_handle_refresh")
                    )
                {
                    super::service_request_provenance::attribute_native_session(
                        &mut cmd,
                        &lane_session,
                    );
                }
                if action.as_deref() == Some("service_remote_view_handoff_resolve")
                    || super::browser_session_host::existing_native_task_handoff(&cmd)
                {
                    if let Some(ref tx) = idle_reset_tx {
                        let _ = tx.try_send(());
                    }
                    if let Some(response) =
                        router.try_handle_browser_session_handoff(cmd.clone()).await
                    {
                        let mut serialized = serialize_daemon_response(response).await;
                        serialized.push('\n');
                        if writer.write_all(serialized.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }
                if action.as_deref() == Some("view_focus") {
                    if let Some(response) =
                        router.try_handle_browser_session_focus(cmd.clone()).await
                    {
                        if let Some(ref tx) = idle_reset_tx {
                            let _ = tx.try_send(());
                        }
                        let mut serialized = serialize_daemon_response(response).await;
                        serialized.push('\n');
                        if writer.write_all(serialized.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }
                if action.as_deref() == Some("tab_close") && cmd["operatorClose"] == true {
                    let id = cmd["id"].clone();
                    let response = match super::browser_session_host::close_shared_operator_tab(
                        router.browser_sessions.clone(),
                        cmd,
                    )
                    .await
                    {
                        Ok(data) => serde_json::json!({"id":id,"success":true,"data":data}),
                        Err(error) => serde_json::json!({"id":id,"success":false,"error":error}),
                    };
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                if action
                    .as_deref()
                    .is_some_and(|action| action.starts_with("browser_session_"))
                {
                    if let Some(ref tx) = idle_reset_tx {
                        let _ = tx.try_send(());
                    }
                    let response = router.handle_browser_session_command(cmd).await;
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                if action.as_deref().is_some_and(|action| {
                    super::browser_session_host::ordinary_managed_action(action)
                }) {
                    if let Some(response) = router
                        .try_handle_managed_browser_command(&lane_session, cmd.clone())
                        .await
                    {
                        if let Some(ref tx) = idle_reset_tx {
                            let _ = tx.try_send(());
                        }
                        let mut serialized = serialize_daemon_response(response).await;
                        serialized.push('\n');
                        if writer.write_all(serialized.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }
                let lane = match router.lane(&lane_session, lane_config).await {
                    Ok(lane) => lane,
                    Err(error) => {
                        let mut response = serde_json::to_string(&serde_json::json!({
                            "success": false,
                            "error": error,
                        }))
                        .unwrap_or_default();
                        response.push('\n');
                        let _ = writer.write_all(response.as_bytes()).await;
                        continue;
                    }
                };
                let control_plane = lane.control_plane.clone();
                crate::runtime_host::reconcile_lane_profile_defaults(&mut cmd, &lane.config);

                if let Some(ref tx) = idle_reset_tx {
                    let _ = tx.try_send(());
                }

                let exits_daemon = matches!(
                    action.as_deref(),
                    Some("close" | "runtime_handoff_finalize" | "runtime_handoff_rollback")
                );

                let response_future = async {
                    if action.as_deref() == Some("worker_status") {
                        let id = cmd.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        control_plane.status_response(id)
                    } else if action.as_deref() == Some("service_job_cancel") {
                        let id = cmd.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let job_id = cmd.get("jobId").and_then(|v| v.as_str()).unwrap_or("");
                        let reason = cmd.get("reason").and_then(|v| v.as_str());
                        control_plane.cancel_job_response(id, job_id, reason)
                    } else if action.as_deref() == Some("service_status") {
                        let id = cmd.get("id").and_then(|v| v.as_str()).unwrap_or("");
                        let service_state = cmd
                            .get("serviceState")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null);
                        let launch_config =
                            super::service_status_projection::launch_configuration_from_status_command(
                                &cmd,
                            );
                        let full_tab_history = cmd
                            .get("fullTabHistory")
                            .and_then(|value| value.as_bool())
                            .unwrap_or(false);
                        let service_state_projection =
                            super::service_status_projection::service_state_projection_from_status_command(
                                &cmd,
                            );
                        control_plane
                            .service_status_response(
                                id,
                                service_state,
                                launch_config,
                                full_tab_history,
                                service_state_projection,
                            )
                            .await
                    } else {
                        control_plane
                            .submit_from_connection(cmd, &connection_instance_id)
                            .await
                    }
                };
                tokio::pin!(response_future);
                let response = if exits_daemon {
                    response_future.await
                } else {
                    tokio::select! {
                        biased;
                        response = &mut response_future => response,
                        _ = async {
                            if !*disconnect_rx.borrow() {
                                let _ = disconnect_rx.changed().await;
                            }
                        } => break 'connection,
                    }
                };

                let mut resp = serialize_daemon_response(response).await;
                resp.push('\n');
                if writer.write_all(resp.as_bytes()).await.is_err() {
                    break;
                }

                if exits_daemon {
                    if !crate::runtime_host::admission_enabled() {
                        if let Some(ref path) = stream_file_cleanup {
                            let _ = fs::remove_file(path);
                        }
                    }
                    router.close_lane(&lane_session).await;
                    if !crate::runtime_host::admission_enabled() {
                        // Legacy daemons exit with their lane; shared hosts accept future lanes.
                        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                        close_notify.notify_one();
                    }
                    break;
                }
            }
        }
    }
    reader_task.abort();
}

async fn serialize_daemon_response(response: Value) -> String {
    tokio::task::spawn_blocking(move || serde_json::to_string(&response))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| {
            r#"{"success":false,"error":"Daemon response serialization failed"}"#.to_string()
        })
}

struct ProfileConnectionDisconnectGuard<'a> {
    connection_id: &'a str,
    ordinary_seen: bool,
}

impl Drop for ProfileConnectionDisconnectGuard<'_> {
    fn drop(&mut self) {
        // Policy-only, unauthenticated and empty transports never register
        // children. Even a no-op
        // repository mutation can recover unrelated pending transactions, so
        // this read-only transport must not enter that persistence path.
        if !self.ordinary_seen {
            return;
        }
        if let Err(error) =
            super::control_plane::persist_profile_connection_disconnected(self.connection_id)
        {
            let _ = writeln!(
                std::io::stderr(),
                "Could not mark service connection {} disconnected: {error}",
                self.connection_id
            );
        }
    }
}

fn looks_like_http(line: &str) -> bool {
    let prefixes = [
        "GET ", "POST ", "PUT ", "DELETE ", "PATCH ", "HEAD ", "OPTIONS ", "CONNECT ", "TRACE ",
    ];
    prefixes.iter().any(|p| line.starts_with(p))
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut sigint = match signal::unix::signal(signal::unix::SignalKind::interrupt()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGINT handler: {}", e);
                process::exit(1);
            }
        };
        let mut sigterm = match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "Failed to install SIGTERM handler: {}",
                    e
                );
                process::exit(1);
            }
        };
        let mut sighup = match signal::unix::signal(signal::unix::SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "Failed to install SIGHUP handler: {}", e);
                process::exit(1);
            }
        };

        tokio::select! {
            _ = sigint.recv() => {}
            _ = sigterm.recv() => {}
            _ = sighup.recv() => {}
        }
    }

    #[cfg(windows)]
    {
        if let Err(e) = signal::ctrl_c().await {
            let _ = writeln!(std::io::stderr(), "Failed to install Ctrl+C handler: {}", e);
            process::exit(1);
        }
    }
}

fn get_daemon_socket_dir() -> PathBuf {
    if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }

    if let Ok(xdg) = env::var("XDG_RUNTIME_DIR") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("agent-browser");
        }
    }

    if let Some(home) = dirs::home_dir() {
        return home.join(".agent-browser");
    }

    std::env::temp_dir().join("agent-browser")
}

#[cfg(windows)]
fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in session.chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    49152 + ((hash.unsigned_abs() as u32 % 16383) as u16)
}

#[cfg(test)]
mod tests {
    use super::super::service_store::{LockedServiceStateRepository, ServiceStateRepository};
    #[allow(unused_imports)]
    use super::*;

    fn owner_prepare_fixture() -> (
        crate::test_utils::EnvGuard<'static>,
        PathBuf,
        super::super::retained_owner_prepare::Request,
    ) {
        use super::super::service_store::{JsonServiceStateStore, ServiceStateStore};
        use super::super::{
            manager_effect_policy as policy, retained_owner_admission as admission,
        };
        let keys = [
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS",
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
            "AGENT_BROWSER_RUNTIME_PROFILE",
            "AGENT_BROWSER_PROFILE",
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
            "AGENT_BROWSER_REMOTE_VIEW_POOL",
            "AGENT_BROWSER_REMOTE_VIEW_APPLICATION",
            "AGENT_BROWSER_REMOTE_VIEW_DESKTOP_COUNT",
            "AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE",
            "AGENT_BROWSER_SESSION_DISPLAY",
            "AGENT_BROWSER_DURABLE_HANDOFF_TTL_MS",
            "AGENT_BROWSER_DISPOSABLE_HANDOFF_TTL_MS",
            "AGENT_BROWSER_DISPOSABLE_INACTIVITY_MS",
        ];
        let guard = crate::test_utils::EnvGuard::new(&keys);
        for key in keys {
            guard.remove(key);
        }
        let home = std::env::temp_dir().join(format!("owner-prepare-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        for key in [
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ] {
            guard.set(key, home.to_str().unwrap());
        }
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        guard.set("AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS", "712345");
        let (owner, native, catalog) = admission::tests::fixture();
        let selected = admission::select(&native, &catalog, &owner).unwrap();
        let mut formal = super::super::service_model::ServiceState::default();
        admission::publish(
            &mut formal,
            &selected,
            &owner,
            "https://example.test/original",
            1_000_000,
        )
        .unwrap();
        let path = super::super::service_store::default_service_state_path().unwrap();
        JsonServiceStateStore::new(&path).save(&formal).unwrap();
        let store =
            super::super::browser_session_store::BrowserSessionSqliteStore::default_sqlite()
                .unwrap();
        store.save_session_state(&native).unwrap();
        store.save_profile_catalog(&catalog).unwrap();
        let scope = policy::Request::parse(serde_json::json!({
            "schemaVersion":policy::REQUEST_SCHEMA,"sessionName":owner.session_name,
            "sessionId":owner.session_id,"browserId":owner.browser_id,"profileId":owner.profile_id,
            "tabId":owner.tab_id,"targetId":owner.target_id,"serviceName":owner.service_name,
            "agentName":owner.agent_name,"taskName":owner.task_name,
            "actions":["evaluate"],"origins":["https://example.test"]
        }))
        .unwrap();
        (
            guard,
            home,
            super::super::retained_owner_prepare::Request {
                schema_version: super::super::retained_owner_prepare::REQUEST_SCHEMA.into(),
                scope,
                construct_shared_host: true,
            },
        )
    }

    fn owner_prepare_router(home: &Path, initial: &str) -> RuntimeHostRouter {
        RuntimeHostRouter::new(
            home.to_owned(),
            initial,
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: Some(0),
                service_job_timeout_ms: None,
                service_monitor_interval_ms: Some(0),
            },
        )
        .unwrap()
    }

    fn owner_prepare_config(
        scope: &super::super::manager_effect_policy::Request,
    ) -> crate::runtime_host::RuntimeLaneConfig {
        crate::runtime_host::RuntimeLaneConfig {
            runtime_profile: Some(scope.profile_id.clone()),
            session_name: Some(scope.session_name.clone()),
            service_reconcile_interval_ms: Some(0),
            service_monitor_interval_ms: Some(0),
            ..Default::default()
        }
    }

    async fn owner_prepare_exchange(
        router: RuntimeHostRouter,
        request: &super::super::retained_owner_prepare::Request,
        config: crate::runtime_host::RuntimeLaneConfig,
    ) -> Value {
        let (mut client, server) = tokio::io::duplex(65_536);
        let task = tokio::spawn(async move {
            handle_connection(
                server,
                router,
                "bootstrap",
                None,
                None,
                Arc::new(Notify::new()),
                Arc::new("public-prepare-token".into()),
            )
            .await;
        });
        let wire = crate::runtime_host::attach_lane_config(
            crate::runtime_host::attach_lane(
                serde_json::json!({"id":"prepare-fixture",
                "action":"retained_owner_prepare","request":request,
                "_agentBrowserAuthToken":"public-prepare-token"}),
                &request.scope.session_name,
            ),
            &config,
        );
        client
            .write_all(format!("{wire}\n").as_bytes())
            .await
            .unwrap();
        let mut reader = BufReader::new(client);
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        drop(reader);
        task.await.unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn retained_owner_prepare_disabled_timers_keep_constructed_control_worker_alive() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        request.construct_shared_host = false;
        let router = owner_prepare_router(&home, "bootstrap");
        let config = owner_prepare_config(&request.scope);
        let receipts = super::super::retained_owner_admission::default_receipt_root().unwrap();
        let snapshot = || {
            receipts.exists().then(|| {
                fs::read_dir(&receipts)
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (entry.file_name(), fs::read(entry.path()).unwrap())
                    })
                    .collect::<std::collections::BTreeMap<_, _>>()
            })
        };
        let before = snapshot();
        let result = owner_prepare_exchange(router.clone(), &request, config.clone()).await;
        assert_eq!(result["success"], true, "{result}");
        let lane = router.lanes.get(&request.scope.session_name).unwrap();
        assert_eq!(lane.config, config);
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            lane.control_plane.submit_from_connection(
                serde_json::json!({"id":"prepared-worker-metadata","action":"state_list"}),
                "public-prepare-worker-check",
            ),
        )
        .await
        .expect("prepared control worker must process local metadata");
        assert_eq!(response["success"], true, "{response}");
        let status = lane.control_plane.status_response("prepared-worker-state");
        assert_eq!(status["data"]["worker_state"], "Ready");
        assert!(status["data"]["service_monitor_interval_ms"].is_null());
        assert!(router.browser_sessions.lock().unwrap().is_none());
        // Earlier public cases may already have immutable once records.
        assert_eq!(snapshot(), before);
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_authenticated_stop_uses_same_stored_lifetime() {
        let (guard, home, request) = owner_prepare_fixture();
        let router = owner_prepare_router(&home, "bootstrap");
        let config = owner_prepare_config(&request.scope);
        let root = super::super::retained_owner_admission::default_receipt_root().unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("old-resource.once"), b"consumed original").unwrap();
        let formal = super::super::service_store::default_service_state_path().unwrap();
        let before = fs::read(&formal).unwrap();
        let response = owner_prepare_exchange(router.clone(), &request, config.clone()).await;
        assert_eq!(response["success"], true, "{response}");
        let data = &response["data"];
        assert_eq!(data["stage"], "prepared");
        for flag in [
            "admissionGranted",
            "onceConsumed",
            "retainedWorkerQualified",
            "policyQualified",
            "browserAttachmentPerformed",
            "retainedCachePrepared",
            "urlObserved",
            "aggregateAllowanceGranted",
        ] {
            assert_eq!(data[flag], false, "{flag}");
        }
        let first = &data["evidence"]["sharedHost"];
        assert_eq!(first["sessionIdleTimeoutMs"], 712345);
        assert_eq!(first["constructedNow"], true);
        assert!(uuid::Uuid::parse_str(first["instanceGeneration"].as_str().unwrap()).is_ok());
        assert_eq!(fs::read(&formal).unwrap(), before);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            fs::read(root.join("old-resource.once")).unwrap(),
            b"consumed original"
        );
        // A later process setting cannot replace the value stored by this host.
        guard.set("AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS", "800000");
        let repeated = owner_prepare_exchange(router.clone(), &request, config).await;
        assert_eq!(repeated["success"], true, "{repeated}");
        let second = &repeated["data"]["evidence"]["sharedHost"];
        assert_eq!(second["sessionIdleTimeoutMs"], 712345);
        assert_eq!(second["instanceGeneration"], first["instanceGeneration"]);
        assert_eq!(second["constructedNow"], false);
        assert_eq!(
            repeated["data"]["evidence"]["laneGeneration"],
            data["evidence"]["laneGeneration"]
        );
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_lane_only_and_cold_inspection_do_not_construct_host() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        let router = owner_prepare_router(&home, "bootstrap");
        let config = owner_prepare_config(&request.scope);
        let inspect = serde_json::json!({"request":request.scope});
        assert_eq!(
            router
                .inspect_effect_policy(&request.scope.session_name, &inspect)
                .unwrap_err(),
            "manager_effect_policy_lane_unavailable"
        );
        request.construct_shared_host = false;
        let result = owner_prepare_exchange(router.clone(), &request, config).await;
        assert_eq!(result["success"], true, "{result}");
        assert!(result["data"]["evidence"]["sharedHost"].is_null());
        assert!(router.browser_sessions.lock().unwrap().is_none());
        assert_eq!(
            router
                .inspect_effect_policy(&request.scope.session_name, &inspect)
                .unwrap_err(),
            "manager_effect_policy_host_unavailable"
        );
        assert!(router.browser_sessions.lock().unwrap().is_none());
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_refuses_scope_config_and_generation_changes() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        request.construct_shared_host = false;
        let router = owner_prepare_router(&home, "bootstrap");
        let config = owner_prepare_config(&request.scope);
        for field in [
            "serviceName",
            "agentName",
            "taskName",
            "sessionName",
            "sessionId",
            "browserId",
            "profileId",
            "tabId",
            "targetId",
        ] {
            let mut value = serde_json::to_value(&request).unwrap();
            value["scope"][field] = serde_json::json!("foreign");
            let wrong = super::super::retained_owner_prepare::Request::parse(value).unwrap();
            let result = owner_prepare_exchange(router.clone(), &wrong, config.clone()).await;
            assert_eq!(result["success"], false, "{field}: {result}");
            assert_eq!(result["data"]["laneRegistrationAttempted"], false);
            assert!(router
                .retained_broker_lane(&request.scope.session_name)
                .is_none());
        }
        let valid = owner_prepare_exchange(router.clone(), &request, config.clone()).await;
        assert_eq!(valid["success"], true, "{valid}");
        let generation = valid["data"]["evidence"]["laneGeneration"].clone();
        let mut changed = config.clone();
        changed.confirm_actions = Some("all".into());
        let conflict = owner_prepare_exchange(router.clone(), &request, changed).await;
        assert_eq!(
            conflict["error"],
            "retained_admission_existing_lane_configuration_conflict"
        );
        request.scope.expected_lane_generation = Some(uuid::Uuid::new_v4().to_string());
        let stale = owner_prepare_exchange(router.clone(), &request, config).await;
        assert_eq!(stale["error"], "retained_owner_prepare_lane_changed");
        assert_eq!(stale["data"]["laneRegistrationAttempted"], false);
        assert_eq!(
            router
                .retained_broker_lane(&request.scope.session_name)
                .unwrap()
                .effect_policy_generation()
                .unwrap(),
            generation.as_str().unwrap()
        );
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_partial_host_failure_preserves_committed_lane() {
        let (guard, home, request) = owner_prepare_fixture();
        let router = owner_prepare_router(&home, "bootstrap");
        guard.set("AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS", "not-a-number");
        let response = owner_prepare_exchange(
            router.clone(),
            &request,
            owner_prepare_config(&request.scope),
        )
        .await;
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "browser_session_config_invalid");
        assert_eq!(response["data"]["stage"], "shared_host");
        assert_eq!(response["data"]["laneCommitObserved"], true);
        assert_eq!(response["data"]["partialStatePossible"], true);
        assert_eq!(response["data"]["rollbackPerformed"], false);
        assert!(router
            .retained_broker_lane(&request.scope.session_name)
            .is_some());
        assert!(home
            .join(format!("{}.stream", request.scope.session_name))
            .exists());
        assert!(router.browser_sessions.lock().unwrap().is_none());
        assert!(!response.to_string().contains(home.to_str().unwrap()));
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_partial_policy_load_preserves_stream_evidence() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        request.construct_shared_host = false;
        let router = owner_prepare_router(&home, "bootstrap");
        let mut config = owner_prepare_config(&request.scope);
        config.action_policy = Some(home.join("missing-private-policy").to_string_lossy().into());
        let response = owner_prepare_exchange(router.clone(), &request, config).await;
        assert_eq!(response["success"], false);
        assert_eq!(response["data"]["stage"], "lane_registration");
        assert_eq!(response["data"]["laneCommitObserved"], false);
        assert_eq!(response["data"]["partialStatePossible"], true);
        assert_eq!(response["data"]["rollbackPerformed"], false);
        assert!(home
            .join(format!("{}.stream", request.scope.session_name))
            .exists());
        assert!(router
            .retained_broker_lane(&request.scope.session_name)
            .is_none());
        assert!(router.browser_sessions.lock().unwrap().is_none());
        assert!(!response.to_string().contains(home.to_str().unwrap()));
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_concurrent_same_config_keeps_one_generation() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        request.construct_shared_host = false;
        let router = owner_prepare_router(&home, "bootstrap");
        let config = owner_prepare_config(&request.scope);
        let (first, second) = tokio::join!(
            owner_prepare_exchange(router.clone(), &request, config.clone()),
            owner_prepare_exchange(router.clone(), &request, config)
        );
        assert_eq!(first["success"], true, "{first}");
        assert_eq!(second["success"], true, "{second}");
        assert_eq!(
            first["data"]["evidence"]["laneGeneration"],
            second["data"]["evidence"]["laneGeneration"]
        );
        assert_eq!(
            first["data"]["evidence"]["configurationSha256"],
            second["data"]["evidence"]["configurationSha256"]
        );
        assert!(router.browser_sessions.lock().unwrap().is_none());
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_prepare_refuses_uncommitted_bootstrap_and_launch_profile() {
        let (_guard, home, mut request) = owner_prepare_fixture();
        request.construct_shared_host = false;
        let router = owner_prepare_router(&home, &request.scope.session_name);
        let config = owner_prepare_config(&request.scope);
        let response = owner_prepare_exchange(router.clone(), &request, config).await;
        assert_eq!(
            response["error"],
            "retained_admission_existing_lane_configuration_conflict"
        );
        assert!(router.browser_sessions.lock().unwrap().is_none());
        router.shutdown().await;
        let router = owner_prepare_router(&home, "bootstrap");
        for kind in [
            "launch-profile",
            "runtime-profile",
            "session",
            "reconcile",
            "monitor",
        ] {
            let mut config = owner_prepare_config(&request.scope);
            match kind {
                "launch-profile" => config.profile = Some("/public/launch-profile".into()),
                "runtime-profile" => config.runtime_profile = Some("foreign".into()),
                "session" => config.session_name = Some("foreign".into()),
                "reconcile" => config.service_reconcile_interval_ms = Some(1),
                "monitor" => config.service_monitor_interval_ms = None,
                _ => unreachable!(),
            }
            let response = owner_prepare_exchange(router.clone(), &request, config).await;
            assert_eq!(
                response["error"], "retained_admission_lane_binding_mismatch",
                "{kind}"
            );
            assert!(router
                .retained_broker_lane(&request.scope.session_name)
                .is_none());
        }
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn manager_effect_policy_authenticated_production_route_uses_existing_worker_without_writes(
    ) {
        use super::super::manager_effect_policy as policy;
        use super::super::service_store::{JsonServiceStateStore, ServiceStateStore};
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
        ]);
        let home =
            std::env::temp_dir().join(format!("manager-effect-policy-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        for key in [
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ] {
            guard.set(key, home.to_str().unwrap());
        }
        for key in [
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
        ] {
            guard.remove(key);
        }
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        let (admission, native, catalog) = super::super::retained_owner_admission::tests::fixture();
        let request = policy::Request::parse(serde_json::json!({
            "schemaVersion":policy::REQUEST_SCHEMA,"sessionName":admission.session_name,
            "sessionId":admission.session_id,"browserId":admission.browser_id,
            "profileId":admission.profile_id,"tabId":admission.tab_id,"targetId":admission.target_id,
            "serviceName":admission.service_name,"agentName":admission.agent_name,"taskName":admission.task_name,
            "actions":["evaluate","task_authority_issue","confirm","tab_handle_refresh"],"origins":["https://example.test"]
        })).unwrap();
        let selected =
            super::super::retained_owner_admission::select(&native, &catalog, &admission).unwrap();
        let mut formal = super::super::service_model::ServiceState::default();
        super::super::retained_owner_admission::publish(
            &mut formal,
            &selected,
            &admission,
            "https://example.test/original",
            1000000,
        )
        .unwrap();
        let state_path = super::super::service_store::default_service_state_path().unwrap();
        let store = JsonServiceStateStore::new(&state_path);
        store.save(&formal).unwrap();
        let before = fs::read(&state_path).unwrap();
        let policy_path = home.join("actual-worker-policy.json");
        fs::write(&policy_path, r#"{"default":"allow","deny":["evaluate"]}"#).unwrap();
        let router = RuntimeHostRouter::new(
            home.clone(),
            &request.session_name,
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: Some(0),
                service_job_timeout_ms: None,
                service_monitor_interval_ms: Some(0),
            },
        )
        .unwrap();
        let command = serde_json::json!({"id":"policy-fixture","action":"retained_manager_effect_policy","request":request});
        assert_eq!(
            router
                .inspect_effect_policy("missing-lane", &command)
                .unwrap_err(),
            "manager_effect_policy_lane_mismatch"
        );
        assert_eq!(
            router
                .inspect_effect_policy(&request.session_name, &command)
                .unwrap_err(),
            "manager_effect_policy_lane_uncommitted"
        );
        let mut lane = router.lanes.remove(&request.session_name).unwrap();
        lane.configuration_committed = true;
        lane.config.runtime_profile = Some(request.profile_id.clone());
        lane.config.session_name = Some(request.session_name.clone());
        router
            .lanes
            .insert(request.session_name.clone(), lane)
            .unwrap();
        assert_eq!(
            router
                .inspect_effect_policy(&request.session_name, &command)
                .unwrap_err(),
            "manager_effect_policy_host_unavailable"
        );
        assert!(router.browser_sessions.lock().unwrap().is_none());
        let host =
            super::super::browser_session_host::effect_policy_fixture_host(native.clone(), catalog);
        let runtime = host.retained_runtime_for_fixture();
        let mut worker = DaemonState::new();
        worker.browser_session_manager_owned = true;
        worker.policy =
            Some(super::super::policy::ActionPolicy::load(policy_path.to_str().unwrap()).unwrap());
        runtime
            .install_effect_policy_fixture(request.browser_id.clone(), worker)
            .unwrap();
        *router.browser_sessions.lock().unwrap() = Some(host);

        // Use the authenticated production dispatcher, not a direct pure-policy fixture.
        let (mut client, server) = tokio::io::duplex(65536);
        let server_router = router.clone();
        let task = tokio::spawn(async move {
            handle_connection(
                server,
                server_router,
                "unused-fallback",
                None,
                None,
                Arc::new(Notify::new()),
                Arc::new("public-fixture-token".into()),
            )
            .await;
        });
        let mut wire = crate::runtime_host::attach_lane(command.clone(), &request.session_name);
        wire["_agentBrowserAuthToken"] = serde_json::json!("public-fixture-token");
        // A forged permissive caller configuration must be ignored by inspection.
        wire = crate::runtime_host::attach_lane_config(
            wire,
            &crate::runtime_host::RuntimeLaneConfig::default(),
        );
        client
            .write_all(format!("{wire}\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        tokio::io::BufReader::new(&mut client)
            .read_line(&mut response)
            .await
            .unwrap();
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["success"], true, "{response}");
        assert_eq!(response["data"]["lane"]["policyAllowsScope"], true);
        assert_eq!(
            response["data"]["worker"]["policy"]["actions"][0]["decision"],
            "deny"
        );
        assert_eq!(response["data"]["policyAllowsScope"], false);
        for key in [
            "admissionGranted",
            "browserCurrentnessQualified",
            "aggregateAllowanceGranted",
        ] {
            assert_eq!(response["data"][key], false);
        }
        assert!(!response.to_string().contains(policy_path.to_str().unwrap()));
        assert_eq!(
            fs::read(&state_path).unwrap(),
            before,
            "formal expiry/activity/records unchanged"
        );
        assert_eq!(router.lanes.snapshot(), vec![request.session_name.clone()]);
        assert!(!home.join("retained-owner-admissions").exists());
        drop(client);
        task.await.unwrap();

        let mut changed = request.clone();
        changed.expected_lane_generation = Some(uuid::Uuid::new_v4().to_string());
        assert_eq!(
            router
                .inspect_effect_policy(
                    &request.session_name,
                    &serde_json::json!({"request":changed})
                )
                .unwrap_err(),
            "manager_effect_policy_lane_changed"
        );
        changed = request.clone();
        changed.expected_worker_generation = Some(uuid::Uuid::new_v4().to_string());
        assert_eq!(
            router
                .inspect_effect_policy(
                    &request.session_name,
                    &serde_json::json!({"request":changed})
                )
                .unwrap_err(),
            "manager_effect_policy_worker_changed"
        );
        changed = request.clone();
        changed.task_name = "different-subject".into();
        assert!(router
            .inspect_effect_policy(
                &request.session_name,
                &serde_json::json!({"request":changed})
            )
            .is_err());
        changed = request.clone();
        changed.target_id = "different-target".into();
        assert!(router
            .inspect_effect_policy(
                &request.session_name,
                &serde_json::json!({"request":changed})
            )
            .is_err());
        fs::remove_file(policy_path).unwrap();
        assert_eq!(
            router
                .inspect_effect_policy(&request.session_name, &command)
                .unwrap_err(),
            "manager_effect_policy_policy_unavailable"
        );
        assert_eq!(fs::read(&state_path).unwrap(), before);
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn manager_effect_policy_disconnect_never_recovers_an_unrelated_pending_transaction() {
        use super::super::manager_effect_policy as policy;
        use super::super::service_store::{JsonServiceStateStore, ServiceStateStore};
        use sha2::{Digest, Sha256};
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
        ]);
        let home =
            std::env::temp_dir().join(format!("policy-no-recovery-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        for key in [
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ] {
            guard.set(key, home.to_str().unwrap());
        }
        for key in ["AGENT_BROWSER_ACTION_POLICY", "AGENT_BROWSER_POLICY"] {
            guard.remove(key);
        }
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        let (admission, native, catalog) = super::super::retained_owner_admission::tests::fixture();
        let request = policy::Request::parse(serde_json::json!({
            "schemaVersion":policy::REQUEST_SCHEMA,"sessionName":admission.session_name,
            "sessionId":admission.session_id,"browserId":admission.browser_id,"profileId":admission.profile_id,
            "tabId":admission.tab_id,"targetId":admission.target_id,"serviceName":admission.service_name,
            "agentName":admission.agent_name,"taskName":admission.task_name,
            "actions":["evaluate"],"origins":["https://example.test"]
        })).unwrap();
        let router = RuntimeHostRouter::new(
            home.clone(),
            &request.session_name,
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: Some(0),
                service_job_timeout_ms: None,
                service_monitor_interval_ms: Some(0),
            },
        )
        .unwrap();
        let mut lane = router.lanes.remove(&request.session_name).unwrap();
        lane.configuration_committed = true;
        lane.config.runtime_profile = Some(request.profile_id.clone());
        lane.config.session_name = Some(request.session_name.clone());
        router
            .lanes
            .insert(request.session_name.clone(), lane)
            .unwrap();
        *router.browser_sessions.lock().unwrap() = Some(
            super::super::browser_session_host::effect_policy_fixture_host(
                native.clone(),
                catalog.clone(),
            ),
        );
        let state_path = super::super::service_store::default_service_state_path().unwrap();
        JsonServiceStateStore::new(&state_path)
            .save(&super::super::service_model::ServiceState::default())
            .unwrap();
        let pending_path = state_path.with_file_name(format!(
            "{}.transaction.json",
            state_path.file_name().unwrap().to_str().unwrap()
        ));
        let pending = serde_json::to_vec(
            &JsonServiceStateStore::new(&state_path)
                .prepare_save(&super::super::service_model::ServiceState::default())
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        fs::write(&pending_path, &pending).unwrap();
        let snapshot = || {
            fs::read_dir(state_path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_file())
                .map(|entry| {
                    (
                        entry.file_name(),
                        format!("{:x}", Sha256::digest(fs::read(entry.path()).unwrap())),
                    )
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        for token in [None, Some("wrong-token"), Some("public-fixture-token")] {
            let (mut client, server) = tokio::io::duplex(65536);
            let server_router = router.clone();
            let task = tokio::spawn(async move {
                handle_connection(
                    server,
                    server_router,
                    "unused",
                    None,
                    None,
                    Arc::new(Notify::new()),
                    Arc::new("public-fixture-token".into()),
                )
                .await;
            });
            if let Some(token) = token {
                let wire = crate::runtime_host::attach_lane(
                    serde_json::json!({
                        "id":"policy-no-recovery", "action":"retained_manager_effect_policy", "request":request,
                        "_agentBrowserAuthToken":token
                    }),
                    &request.session_name,
                );
                client
                    .write_all(format!("{wire}\n").as_bytes())
                    .await
                    .unwrap();
                let mut response = String::new();
                tokio::io::BufReader::new(&mut client)
                    .read_line(&mut response)
                    .await
                    .unwrap();
                let response: Value = serde_json::from_str(&response).unwrap();
                assert_eq!(
                    response["error"],
                    if token == "public-fixture-token" {
                        "manager_effect_policy_formal_state_unsettled"
                    } else {
                        "Unauthorized daemon command"
                    }
                );
            }
            drop(client);
            task.await.unwrap();
            assert_eq!(
                snapshot(),
                before,
                "metadata/auth-failed/empty disconnect must not recover pending records"
            );
        }
        fs::remove_file(pending_path).unwrap();
        // An ordinary/mixed connection still disconnects its actual child.
        let selected =
            super::super::retained_owner_admission::select(&native, &catalog, &admission).unwrap();
        let mut formal = super::super::service_model::ServiceState::default();
        super::super::retained_owner_admission::publish(
            &mut formal,
            &selected,
            &admission,
            "https://example.test/original",
            1000000,
        )
        .unwrap();
        let access = formal
            .tabs
            .get_mut(&admission.tab_id)
            .unwrap()
            .profile_access
            .as_mut()
            .unwrap();
        access.connection_instance_id = Some("public-mixed-connection".into());
        access.connection_state =
            super::super::service_profile_access_policy::ProfileConnectionState::Active;
        JsonServiceStateStore::new(&state_path)
            .save(&formal)
            .unwrap();
        drop(ProfileConnectionDisconnectGuard {
            connection_id: "public-mixed-connection",
            ordinary_seen: true,
        });
        let after = JsonServiceStateStore::new(&state_path)
            .load_without_recovery()
            .unwrap();
        assert_eq!(
            after.tabs[&admission.tab_id]
                .profile_access
                .as_ref()
                .unwrap()
                .connection_state,
            super::super::service_profile_access_policy::ProfileConnectionState::Disconnected
        );
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn auth_token_cleanup_preserves_replacement_and_unknown_metadata() {
        let root = std::env::temp_dir().join(format!("ab-auth-cleanup-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let token_path = root.join("runtime-host.token");
        fs::write(&token_path, "replacement-token").unwrap();
        cleanup_owned_auth_token(&root, "runtime-host", "retiring-token", true);
        assert_eq!(
            fs::read_to_string(&token_path).unwrap(),
            "replacement-token"
        );

        fs::write(&token_path, "retiring-token").unwrap();
        cleanup_owned_auth_token(&root, "runtime-host", "retiring-token", false);
        assert!(token_path.is_file());
        cleanup_owned_auth_token(&root, "runtime-host", "", true);
        assert!(token_path.is_file());
        cleanup_owned_auth_token(&root, "runtime-host", "retiring-token", true);
        assert!(!token_path.exists());

        fs::write(&token_path, [0xff]).unwrap();
        cleanup_owned_auth_token(&root, "runtime-host", "retiring-token", true);
        assert_eq!(fs::read(&token_path).unwrap(), [0xff]);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn retained_owner_admission_registers_real_passive_lane_without_replacing_other_configuration(
    ) {
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ]);
        let home =
            std::env::temp_dir().join(format!("retained-admission-route-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        guard.set("AGENT_BROWSER_SOCKET_DIR", home.to_str().unwrap());
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        guard.set(
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            home.join("supervisor").to_str().unwrap(),
        );
        let router = RuntimeHostRouter::new(
            home.clone(),
            "incumbent",
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: Some(0),
                service_job_timeout_ms: None,
                service_monitor_interval_ms: Some(0),
            },
        )
        .unwrap();
        let (request, _, _) = super::super::retained_owner_admission::tests::fixture();
        let command = serde_json::json!({"request":request});
        let config = crate::runtime_host::RuntimeLaneConfig {
            runtime_profile: Some(request.profile_id.clone()),
            session_name: Some(request.session_name.clone()),
            service_reconcile_interval_ms: Some(0),
            service_monitor_interval_ms: Some(0),
            ..crate::runtime_host::RuntimeLaneConfig::default()
        };
        assert!(router
            .prepare_retained_owner_lane("foreign", &command, Some(config.clone()))
            .await
            .is_err());
        assert!(router.retained_broker_lane(&request.session_name).is_none());
        router
            .prepare_retained_owner_lane(&request.session_name, &command, Some(config.clone()))
            .await
            .unwrap();
        let lane = router.retained_broker_lane(&request.session_name).unwrap();
        assert_eq!(lane.current_config().unwrap(), &config);
        assert!(
            router.browser_sessions.lock().unwrap().is_none(),
            "routing must not create a native browser host or authority"
        );
        let mut changed = config.clone();
        changed.action_policy = Some("different-policy".into());
        assert!(router
            .prepare_retained_owner_lane(&request.session_name, &command, Some(changed))
            .await
            .is_err());
        assert_eq!(lane.current_config().unwrap(), &config);
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn existing_native_task_selection_does_not_create_a_legacy_lane_or_job() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ]);
        let home =
            std::env::temp_dir().join(format!("ab-native-selection-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        guard.set("AGENT_BROWSER_SOCKET_DIR", home.to_str().unwrap());
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        guard.set(
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            home.join("supervisor").to_str().unwrap(),
        );
        let router = RuntimeHostRouter::new(
            home.clone(),
            "dashboard",
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: None,
                service_monitor_interval_ms: None,
            },
        )
        .unwrap();
        // Warm immutable executable identity outside the request, as installed
        // processes do. The diagnostic executable can be much larger.
        let _ = super::super::service_failure_journal::ServiceFailureRecord::new(
            super::super::service_failure_journal::ServiceFailureCategory::ServiceAction,
            "p248_fixture",
            "setup",
            "identity_preparation",
            "synthetic fixture identity",
        );
        let (mut client, server) = tokio::io::duplex(8192);
        let server_router = router.clone();
        let task = tokio::spawn(async move {
            handle_connection(
                server,
                server_router,
                "dashboard",
                None,
                None,
                Arc::new(Notify::new()),
                Arc::new("fixture-auth".into()),
            )
            .await;
        });
        let command = serde_json::json!({"id":"existing-task-selection", "action":"remote_view_open",
            "browserId":"browser:owned", "sessionName":"selected-owner", "targetId":"owned-tab",
            "runtimeProfile":"profile-owned", "operatorFocus":true,
            "serviceName":"agent-browser-dashboard", "agentName":"operator", "taskName":"Select native browser task",
            "operatorFocusProofToken":"invalid-proof", "_agentBrowserAuthToken":"fixture-auth"});
        let command = crate::runtime_host::attach_lane(command, "selected-owner");
        client
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        let mut reader = BufReader::new(client);
        let read =
            tokio::time::timeout(Duration::from_secs(10), reader.read_line(&mut response)).await;
        drop(reader);
        task.await.unwrap();
        let created_lane = router.lanes.get("selected-owner").is_some();
        let created_stream = home.join("selected-owner.stream").exists();
        let jobs = LockedServiceStateRepository::default_json()
            .unwrap()
            .load_snapshot()
            .unwrap()
            .jobs;
        router.shutdown().await;
        fs::remove_dir_all(&home).unwrap();
        read.expect("existing task request must return").unwrap();
        assert!(
            !created_lane && !created_stream,
            "selecting an owned tab must not prepare a legacy launch/HTTP lane"
        );
        assert!(
            !jobs.contains_key("existing-task-selection"),
            "an operator selection must not enqueue an unrelated launch job"
        );
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["success"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .starts_with("operator_focus_"),
            "the direct owner must still refuse an invalid signed focus: {response}"
        );
    }

    #[tokio::test]
    async fn closing_last_runtime_lane_does_not_stop_shared_host() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ]);
        let home = std::env::temp_dir().join(format!("ab-last-lane-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        guard.set(
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            home.join("supervisor").to_str().unwrap(),
        );
        let router = RuntimeHostRouter::new(
            home.clone(),
            "cold",
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: None,
                service_monitor_interval_ms: None,
            },
        )
        .unwrap();
        let notify = Arc::new(Notify::new());
        let (client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "cold",
            None,
            None,
            notify.clone(),
            Arc::new("fixture-auth".into()),
        ));
        let (reader, mut writer) = tokio::io::split(client);
        writer.write_all(b"{\"id\":\"close-last\",\"action\":\"close\",\"_agentBrowserAuthToken\":\"fixture-auth\"}\n").await.unwrap();
        let mut response = String::new();
        BufReader::new(reader)
            .read_line(&mut response)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&response).unwrap()["success"],
            true
        );
        task.await.unwrap();
        assert!(router.lanes.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(10), notify.notified())
                .await
                .is_err(),
            "closing the last lane must not stop the shared host"
        );
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn disconnected_client_releases_connection_while_command_is_running() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ]);
        let home =
            std::env::temp_dir().join(format!("ab-disconnected-command-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        guard.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        guard.set(
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            home.join("supervisor").to_str().unwrap(),
        );
        let router = RuntimeHostRouter::new(
            home.clone(),
            "disconnect-test",
            None,
            None,
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: Some(1_000),
                service_monitor_interval_ms: None,
            },
        )
        .unwrap();
        let notify = Arc::new(Notify::new());
        let (mut client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "disconnect-test",
            None,
            None,
            notify,
            Arc::new("fixture-auth".into()),
        ));

        let command = serde_json::json!({
            "id": "pending-command",
            "action": "dependent_batch",
            "bail": true,
            "commands": [
                {"id": "step-1", "action": "__test_sleep", "ms": 250},
                {"id": "step-2", "action": "__test_sleep", "ms": 250}
            ],
            "_agentBrowserAuthToken": "fixture-auth"
        });
        let mut encoded = serde_json::to_vec(&command).unwrap();
        encoded.push(b'\n');
        client.write_all(&encoded).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(client);

        tokio::time::timeout(Duration::from_millis(150), task)
            .await
            .expect("client EOF must release its connection before the command finishes")
            .unwrap();

        router.shutdown().await;
        let snapshot = LockedServiceStateRepository::default_json()
            .unwrap()
            .load_snapshot()
            .unwrap();
        let job = snapshot
            .jobs
            .get("pending-command")
            .expect("disconnected command must still reach a terminal job state");
        assert_eq!(job.state, super::super::service_model::JobState::Succeeded);
        assert_eq!(
            job.result.as_ref().unwrap()["success"],
            serde_json::Value::Bool(true)
        );
        assert_eq!(
            job.terminal_outcome.as_ref().unwrap().state,
            super::super::service_terminal_outcome::ServiceTerminalState::Succeeded
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn executable_hashing_streams_file_contents() {
        let path = std::env::temp_dir().join(format!(
            "agent-browser-daemon-hash-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should follow Unix epoch")
                .as_nanos()
        ));
        fs::write(&path, b"abc").expect("hash fixture should be written");

        let digest = file_sha256(&path).expect("hash fixture should be readable");

        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::remove_file(path).expect("hash fixture should be removed");
    }

    #[cfg(unix)]
    #[test]
    fn retiring_daemon_does_not_own_replacement_socket_path() {
        use std::os::unix::net::UnixListener;

        let fixture_dir = PathBuf::from("/tmp").join(format!(
            "ab-daemon-socket-{}-{}",
            process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock should follow Unix epoch")
                .as_nanos()
        ));
        fs::create_dir_all(&fixture_dir).expect("fixture directory should be created");
        let socket_path = fixture_dir.join("handoff.sock");

        let retiring_listener =
            UnixListener::bind(&socket_path).expect("retiring daemon socket should bind");
        let retiring_identity =
            unix_socket_identity(&socket_path).expect("retiring socket should have an identity");
        assert!(unix_socket_path_is_owned(&socket_path, retiring_identity));
        let token_path = fixture_dir.join("handoff.token");
        fs::write(&token_path, "retiring-token").unwrap();
        cleanup_owned_auth_token(
            &fixture_dir,
            "handoff",
            "retiring-token",
            unix_socket_path_is_owned(&socket_path, retiring_identity),
        );
        assert!(!token_path.exists());

        fs::remove_file(&socket_path).expect("retiring socket path should be unlinked");
        let replacement_listener =
            UnixListener::bind(&socket_path).expect("replacement daemon socket should bind");
        assert!(
            !unix_socket_path_is_owned(&socket_path, retiring_identity),
            "retiring daemon must not own the replacement socket path"
        );
        fs::write(&token_path, "retiring-token").unwrap();
        cleanup_owned_auth_token(
            &fixture_dir,
            "handoff",
            "retiring-token",
            unix_socket_path_is_owned(&socket_path, retiring_identity),
        );
        assert!(
            token_path.is_file(),
            "replacement endpoint metadata must remain"
        );

        drop(retiring_listener);
        drop(replacement_listener);
        fs::remove_file(&socket_path).expect("replacement socket path should be removed");
        fs::remove_file(&token_path).unwrap();
        fs::remove_dir(&fixture_dir).expect("fixture directory should be removed");
    }

    #[cfg(windows)]
    #[test]
    fn test_port_matches_client_algorithm() {
        assert_eq!(get_port_for_session("default"), 50838);
        assert_eq!(get_port_for_session("my-session"), 63105);
        assert_eq!(get_port_for_session("work"), 51184);
        assert_eq!(get_port_for_session(""), 49152);
    }

    /// Guard against re-introducing `waitpid(-1)` in daemon code.
    ///
    /// Issue #1035: a SIGCHLD handler that called `waitpid(-1, WNOHANG)` was
    /// added in v0.22.3 to reap zombie Chrome processes. This races with
    /// Rust's `Child::try_wait()` / `Child::wait()` because `waitpid(-1)`
    /// reaps *any* child, stealing the exit status before Rust can collect
    /// it. The result is ECHILD errors in `BrowserManager::has_process_exited()`
    /// and `ChromeProcess::kill()`, which can leave the daemon in a broken
    /// state or cause hangs on certain Linux configurations.
    ///
    /// The fix uses the existing 500ms drain interval to call
    /// `has_process_exited()` (which delegates to `Child::try_wait()`)
    /// for targeted, race-free zombie detection.
    #[test]
    fn test_no_waitpid_minus_one_in_daemon() {
        let source = include_str!("daemon.rs");
        // Only check production code (everything before `#[cfg(test)]`)
        let production_code = source.split("#[cfg(test)]").next().unwrap_or(source);
        assert!(
            !production_code.contains("waitpid(-1"),
            "daemon.rs production code must not call waitpid(-1, ...). \
             Use Child::try_wait() via has_process_exited() instead. \
             See issue #1035."
        );
    }

    /// Verify that `Child::try_wait()` correctly detects a crashed child
    /// without needing a global SIGCHLD handler or `waitpid(-1)`.
    /// This is what `has_process_exited()` uses in the fixed code.
    #[cfg(unix)]
    #[test]
    fn test_child_try_wait_detects_exit_without_sigchld_handler() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "exit 42"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        std::thread::sleep(std::time::Duration::from_millis(200));

        match child.try_wait() {
            Ok(Some(status)) => {
                assert!(
                    !status.success(),
                    "child exited with code 42, should not be success"
                );
            }
            Ok(None) => panic!("try_wait() returned None but child should have exited"),
            Err(e) => panic!("try_wait() should succeed without waitpid(-1): {}", e),
        }
    }

    /// Regression test for #1101: idle timeout must fire even while the
    /// drain interval ticks every 500 ms.  The bug was that `sleep_future`
    /// was created **inside** the loop, so each drain tick dropped the
    /// in-progress sleep and replaced it with a fresh one – the timer
    /// could never reach its deadline.
    #[tokio::test]
    async fn test_idle_timeout_fires_despite_drain_interval() {
        use tokio::sync::mpsc;

        let idle_timeout_ms: u64 = 1000;
        let mut drain_interval = tokio::time::interval(Duration::from_millis(500));
        drain_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let (_reset_tx, mut reset_rx) = mpsc::channel::<()>(64);

        let start = tokio::time::Instant::now();

        let exited = tokio::time::timeout(Duration::from_secs(5), async {
            let mut idle_sleep_pin = Some(Box::pin(tokio::time::sleep(Duration::from_millis(
                idle_timeout_ms,
            ))));

            loop {
                tokio::select! {
                    _ = drain_interval.tick() => {}
                    _ = async {
                        match idle_sleep_pin {
                            Some(ref mut s) => s.as_mut().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        break;
                    }
                    _ = reset_rx.recv() => {
                        idle_sleep_pin = Some(Box::pin(
                            tokio::time::sleep(Duration::from_millis(idle_timeout_ms)),
                        ));
                        continue;
                    }
                }
            }
        })
        .await;

        let elapsed = start.elapsed();

        assert!(
            exited.is_ok(),
            "idle timeout never fired – loop ran for >5 s (bug #1101)"
        );
        assert!(
            elapsed < Duration::from_millis(idle_timeout_ms + 500),
            "idle timeout took too long: {:?} (expected ~{} ms)",
            elapsed,
            idle_timeout_ms,
        );
    }

    /// Verify that `ChromeProcess::has_exited()` (which uses `Child::try_wait()`)
    /// correctly detects a killed child, the same way the drain interval does
    /// in the fixed daemon code. This ensures crash detection works without
    /// a SIGCHLD handler.
    #[cfg(unix)]
    #[test]
    fn test_has_exited_detects_killed_process() {
        use std::process::{Command, Stdio};

        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to spawn child");

        // Process should be running
        match child.try_wait() {
            Ok(None) => {} // expected
            other => panic!("expected Ok(None) for running process, got {:?}", other),
        }

        // Kill it (simulates Chrome crash)
        child.kill().expect("failed to kill child");
        std::thread::sleep(std::time::Duration::from_millis(100));

        // try_wait should detect the exit
        match child.try_wait() {
            Ok(Some(_)) => {} // expected: detected the crash
            other => panic!(
                "expected Ok(Some(_)) after kill, got {:?}. \
                 Crash detection via try_wait() must work for the drain \
                 interval fix (issue #1035) to function correctly.",
                other
            ),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_serializes_two_clients_and_500_large_reads_without_starving_runtime() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;

        let running = Arc::new(AtomicBool::new(true));
        let heartbeat_count = Arc::new(AtomicUsize::new(0));
        let heartbeat_running = running.clone();
        let heartbeat_observations = heartbeat_count.clone();
        let heartbeat = tokio::spawn(async move {
            while heartbeat_running.load(Ordering::Relaxed) {
                heartbeat_observations.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
            }
        });

        let client = |client_id: usize| async move {
            for ordinal in 0..250 {
                let response = serde_json::json!({
                    "success": true,
                    "clientId": client_id,
                    "ordinal": ordinal,
                    "data": "x".repeat(32 * 1024),
                });
                let serialized = serialize_daemon_response(response).await;
                assert!(serialized.starts_with("{\"clientId\":"));
                assert!(serialized.len() > 32 * 1024);
            }
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(client(1), client(2));
        })
        .await
        .expect("two constrained-runtime clients must finish all 500 serializations");
        running.store(false, Ordering::Relaxed);
        heartbeat.await.unwrap();

        assert!(
            heartbeat_count.load(Ordering::Relaxed) > 100,
            "the two-worker runtime must continue scheduling unrelated work"
        );
    }
    #[test]
    fn browser_session_reaper_uses_service_reconcile_interval() {
        assert_eq!(browser_session_reap_interval_ms(None), 30_000);
        assert_eq!(browser_session_reap_interval_ms(Some(1_250)), 1_250);
        assert_eq!(browser_session_reap_interval_ms(Some(0)), 1);
    }

    #[test]
    fn view_focus_routes_only_manager_owned_browser_ids() {
        let mut state = agent_browser_service_model::BrowserSessionState::default();
        state.browsers.insert(
            "browser-work".to_string(),
            agent_browser_service_model::ManagedBrowserInstance {
                id: "browser-work".to_string(),
                profile_id: "work".to_string(),
                pid: 4242,
                cdp_endpoint: "ws://127.0.0.1:9422/devtools/browser/test".to_string(),
                desktop: None,
                active_session_ids: Vec::new(),
            },
        );
        let owned = serde_json::json!({
            "action": "view_focus",
            "browserId": "browser-work",
            "targetId": "target-1"
        });
        let foreign = serde_json::json!({
            "action": "view_focus",
            "browserId": "legacy-browser"
        });

        let routed = browser_session_focus_command(&owned, &state).unwrap();
        assert_eq!(routed["action"], "browser_session_focus");
        assert_eq!(routed["targetId"], "target-1");
        assert!(browser_session_focus_command(&foreign, &state).is_none());
    }
}

#[cfg(all(test, target_os = "linux"))]
include!("p237_dispatch_fixture.rs");
