use crate::stream_view::LookupFailure;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::signal;
use tokio::sync::{mpsc, watch, Mutex, Notify, RwLock};

use super::action_runtime::DaemonState;
use super::control_plane::{ControlPlaneHandle, ControlPlaneWorker};
use super::state;
use super::stream::{OrdinaryListenerLifetime, StreamServer};
use crate::connection::write_daemon_process_identity;
use crate::process_identity::capture_process_identity;
use crate::runtime_host_ingress::{RuntimeHostBackend, RuntimeHostIngressRegistry};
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
                        .await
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
            #[cfg(unix)]
            None,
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

#[cfg(target_os = "linux")]
struct OrdinarySocketDirectory<'a> {
    path: &'a Path,
    held: fs::File,
}

#[cfg(target_os = "linux")]
impl<'a> OrdinarySocketDirectory<'a> {
    fn create(path: &'a Path) -> Result<Self, String> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

        let parent = path
            .parent()
            .ok_or("ordinary_startup_socket_directory_unqualified")?;
        if !path.is_absolute()
            || !parent
                .canonicalize()
                .is_ok_and(|canonical| canonical.as_os_str() == parent.as_os_str())
        {
            return Err("ordinary_startup_socket_directory_unqualified".into());
        }
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|error| format!("ordinary_startup_socket_directory: {error}"))?;
        let held = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|error| format!("ordinary_startup_socket_directory: {error}"))?;
        let directory = Self { path, held };
        directory.verify()?;
        if fs::read_dir(directory.root())
            .map_err(|error| format!("ordinary_startup_socket_directory: {error}"))?
            .next()
            .is_some()
        {
            return Err("ordinary_startup_socket_directory_not_empty".into());
        }
        Ok(directory)
    }

    fn root(&self) -> PathBuf {
        use std::os::fd::AsRawFd;
        PathBuf::from(format!("/proc/self/fd/{}", self.held.as_raw_fd()))
    }

    fn verify(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let held = self
            .held
            .metadata()
            .map_err(|error| format!("ordinary_startup_socket_directory: {error}"))?;
        let matches = |named: fs::Metadata| {
            named.is_dir()
                && (named.dev(), named.ino()) == (held.dev(), held.ino())
                && named.uid() == unsafe { libc::geteuid() }
                && named.mode() & 0o7777 == 0o700
        };
        if !fs::symlink_metadata(self.path).is_ok_and(matches)
            || !self
                .path
                .canonicalize()
                .is_ok_and(|path| path.as_os_str() == self.path.as_os_str())
        {
            return Err("ordinary_startup_socket_directory_unqualified".into());
        }
        Ok(())
    }

    fn write(
        &self,
        leaf: &str,
        bytes: &[u8],
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        use std::os::unix::fs::OpenOptionsExt;
        if tokio::time::Instant::now() >= deadline {
            return Err("ordinary_startup_deadline_expired".into());
        }
        if Path::new(leaf).file_name().and_then(|name| name.to_str()) != Some(leaf) {
            return Err("ordinary_startup_artifact_name_invalid".into());
        }
        self.verify()?;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(self.root().join(leaf))
            .and_then(|mut file| {
                file.write_all(bytes)?;
                file.sync_all()
            })
            .map_err(|error| format!("ordinary_startup_artifact {leaf}: {error}"))?;
        self.verify()
    }
}

/// A first ordinary host starts only in an empty, unit-specific socket
/// namespace. Startup failures leave their owned partial artifacts for the
/// provisioning operation to reconcile instead of replacing prior evidence.
#[cfg(target_os = "linux")]
pub(crate) async fn run_ordinary_daemon(
    lane: crate::session_supervisor::SessionSupervisorManifest,
    socket_dir: PathBuf,
    generation_id: String,
    unit: crate::session_supervisor::ordinary_provision::OrdinaryUnitPin,
    owner: crate::session_supervisor::ordinary_provision::OrdinaryProcessPin,
    deadline: tokio::time::Instant,
) -> Result<(), String> {
    use crate::runtime_host::{RuntimeHostManifest, RUNTIME_HOST_ENDPOINT_KEY};
    use crate::session_supervisor::ordinary_provision::OrdinaryPublication;
    use std::os::unix::fs::PermissionsExt;

    let token = Arc::new(crate::connection::generate_daemon_auth_token()?);
    if tokio::time::Instant::now() >= deadline {
        return Err("ordinary_startup_deadline_expired".into());
    }
    let directory = OrdinarySocketDirectory::create(&socket_dir)?;
    let write = |leaf: &str, bytes: &[u8]| directory.write(leaf, bytes, deadline);

    let socket_leaf = format!("{RUNTIME_HOST_ENDPOINT_KEY}.sock");
    let socket_path = socket_dir.join(&socket_leaf);
    let bound_path = directory.root().join(&socket_leaf);
    directory.verify()?;
    let listener = tokio::net::UnixListener::bind(&bound_path)
        .map_err(|error| format!("ordinary_startup_control_bind: {error}"))?;
    fs::set_permissions(&bound_path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("ordinary_startup_control_permissions: {error}"))?;
    let socket =
        unix_socket_identity(&bound_path).ok_or("ordinary_startup_control_identity_unavailable")?;
    if !unix_socket_path_is_owned(&socket_path, socket) {
        return Err("ordinary_startup_control_identity_changed".into());
    }

    let identity = owner.identity();
    let manifest = RuntimeHostManifest {
        schema_version: "agent-browser.runtime-host.v1".into(),
        host_id: format!("runtime-host:{}", identity.pid),
        pid: identity.pid,
        executable_generation: owner.executable_sha256().to_string(),
        socket_identity: format!("unix:{}:{}", socket.device, socket.inode),
        authentication_record: format!("{RUNTIME_HOST_ENDPOINT_KEY}.token"),
        max_lanes: 1,
    };
    let backend = RuntimeHostBackend {
        topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
        generation_id,
        socket_dir: socket_dir.clone(),
        binary_sha256: manifest.executable_generation.clone(),
        host_id: manifest.host_id.clone(),
        pid: manifest.pid,
        socket_identity: manifest.socket_identity.clone(),
    };
    let session = &lane.session;
    write(&manifest.authentication_record, token.as_bytes())?;
    write(
        &format!("{RUNTIME_HOST_ENDPOINT_KEY}.pid"),
        identity.pid.to_string().as_bytes(),
    )?;
    write(
        &format!("{RUNTIME_HOST_ENDPOINT_KEY}.identity.json"),
        &serde_json::to_vec(&identity).map_err(|error| error.to_string())?,
    )?;
    write(
        &format!("{RUNTIME_HOST_ENDPOINT_KEY}.version"),
        env!("CARGO_PKG_VERSION").as_bytes(),
    )?;
    write(
        &format!("{RUNTIME_HOST_ENDPOINT_KEY}.sha256"),
        manifest.executable_generation.as_bytes(),
    )?;
    write(
        &format!("{session}.stream"),
        lane.stream_port.to_string().as_bytes(),
    )?;
    write(
        "runtime-host.json",
        &serde_json::to_vec(&manifest).map_err(|error| error.to_string())?,
    )?;

    let bootstrap = OrdinaryRouterBootstrap {
        lane: crate::session_supervisor::runtime_lane_config_from_manifest(&lane),
        fence: Arc::new(OrdinaryDispatchFence::pending(
            session.clone(),
            backend.clone(),
            owner.boot().to_string(),
        )),
    };
    let stream_fence = Arc::clone(&bootstrap.fence);
    let (stream_server, stream_client) =
        StreamServer::start_ordinary(lane.stream_port, session.clone(), move |lane| {
            stream_fence.admits_stream(lane)
        })?;
    let stream_server = Arc::new(stream_server);
    let provision = match OrdinaryPublication::bind(
        backend,
        unit,
        owner,
        lane.stream_port,
        Arc::clone(&stream_server),
    ) {
        Ok(provision) => Arc::new(provision),
        Err(error) => {
            stream_server.shutdown().await;
            return Err(error.into());
        }
    };
    if let Err(error) = bootstrap.fence.bind_listener(&stream_server) {
        stream_server.shutdown().await;
        return Err(error.into());
    }
    let result = run_socket_server(
        listener,
        &socket_path,
        session,
        token,
        Some(stream_client),
        Some(Arc::clone(&stream_server)),
        None,
        None,
        None,
        None,
        Some(OrdinaryListenerStartup::new(bootstrap, provision, deadline)),
    )
    .await;
    stream_server.shutdown().await;
    result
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

/// Readiness supplied by the trusted owner-side process and socket observer.
#[derive(Clone, PartialEq, Eq)]
struct OrdinaryHostObservation {
    boot: String,
    backend: RuntimeHostBackend,
}

#[derive(Clone, Copy)]
enum OrdinaryObservationStage {
    Reservation,
    Listener,
}

const ORDINARY_LISTENER_CLOSED: &str = "ordinary_host_stream_listener_closed";
const ORDINARY_RETIRED_AFTER_COMMIT: &str = "ordinary_host_publication_retired_after_commit";

/// Process-local gate for an explicitly provisioned ordinary host.
struct OrdinaryDispatchFence {
    session: String,
    backend: RuntimeHostBackend,
    boot: String,
    listener_lifetime: OnceLock<Arc<OrdinaryListenerLifetime>>,
    publication_attempt: OnceLock<()>,
    commit: Arc<Mutex<()>>,
    published: OnceLock<()>,
    retired: OnceLock<()>,
}

impl OrdinaryDispatchFence {
    fn pending(session: String, backend: RuntimeHostBackend, boot: String) -> Self {
        Self {
            session,
            backend,
            boot,
            listener_lifetime: OnceLock::new(),
            publication_attempt: OnceLock::new(),
            commit: Arc::new(Mutex::new(())),
            published: OnceLock::new(),
            retired: OnceLock::new(),
        }
    }

    #[cfg(any(target_os = "linux", test))]
    fn bind_listener(&self, stream: &StreamServer) -> Result<(), &'static str> {
        let lifetime = stream
            .ordinary_lifetime()
            .ok_or("ordinary_host_stream_lifetime_missing")?;
        self.listener_lifetime
            .set(lifetime)
            .map_err(|_| "ordinary_host_stream_lifetime_already_bound")
    }

    fn while_listener_exists<T>(&self, operation: impl FnOnce() -> T) -> Option<T> {
        match self.listener_lifetime.get() {
            Some(listener) => listener.while_listening(operation),
            // Pure control-loop fixtures can omit a real listener.
            None if cfg!(test) => Some(operation()),
            None => None,
        }
    }

    async fn retire(&self) {
        let _commit = self.commit.lock().await;
        if let Some(listener) = self.listener_lifetime.get() {
            listener.retire();
        }
        self.retired.get_or_init(|| ());
    }

    #[cfg(target_os = "linux")]
    fn begin_commit(&self) -> Result<tokio::sync::OwnedMutexGuard<()>, String> {
        let commit = Arc::clone(&self.commit).blocking_lock_owned();
        if self.retired.get().is_some() {
            return Err("ordinary_host_publication_retired".into());
        }
        Ok(commit)
    }

    /// Wait for the owned serving loop to answer, then attempt first ingress once.
    ///
    /// The trusted observer returns a sample only after verifying unit owner,
    /// PID/start, executable and both endpoints. A pending observation carries
    /// no readiness proof. The publisher must respect the same absolute
    /// deadline and preserve its outcome if its caller stops waiting.
    async fn publish_when_ready<Observe, Observation, Publish, Publication>(
        &self,
        deadline: tokio::time::Instant,
        now: impl Fn() -> tokio::time::Instant,
        mut observe: Observe,
        publish: Publish,
    ) -> Result<(), String>
    where
        Observe: FnMut(OrdinaryObservationStage) -> Observation,
        Observation: std::future::Future<Output = Result<Option<OrdinaryHostObservation>, String>>,
        Publish: FnOnce(tokio::time::Instant) -> Publication,
        Publication: std::future::Future<Output = Result<RuntimeHostIngressRegistry, String>>,
    {
        use tokio::time::{sleep_until, timeout_at};

        self.publication_attempt
            .set(())
            .map_err(|_| "ordinary_host_publication_already_attempted".to_string())?;
        let ready = loop {
            if self.retired.get().is_some() {
                return Err("ordinary_host_publication_retired".into());
            }
            if now() >= deadline {
                return Err("ordinary_host_readiness_timeout".to_string());
            }
            let sample = timeout_at(deadline, observe(OrdinaryObservationStage::Reservation))
                .await
                .map_err(|_| "ordinary_host_readiness_timeout".to_string())??;
            if let Some(sample) = sample {
                if sample.backend != self.backend || sample.boot != self.boot {
                    return Err("ordinary_host_readiness_identity_mismatch".to_string());
                }
                break sample;
            }
            sleep_until(deadline.min(now() + Duration::from_millis(25))).await;
        };
        if now() >= deadline {
            return Err("ordinary_host_readiness_timeout".to_string());
        }
        if self.retired.get().is_some() {
            return Err("ordinary_host_publication_retired".into());
        }
        // The publisher enforces the mutation deadline. Keep ownership of its
        // result even when a blocking commit returns after that deadline.
        let registry = publish(deadline).await?;
        if self.retired.get().is_some() {
            return Err(ORDINARY_RETIRED_AFTER_COMMIT.into());
        }
        if now() >= deadline {
            return Err("ordinary_host_publication_uncertain".to_string());
        }
        let final_sample = timeout_at(deadline, observe(OrdinaryObservationStage::Listener)).await;
        if self.retired.get().is_some() {
            return Err(ORDINARY_RETIRED_AFTER_COMMIT.into());
        }
        let final_sample = final_sample
            .map_err(|_| "ordinary_host_publication_uncertain".to_string())?
            .map_err(|_| "ordinary_host_publication_uncertain".to_string())?;
        if final_sample.as_ref() != Some(&ready) || now() >= deadline {
            return Err("ordinary_host_publication_uncertain".to_string());
        }
        self.verify_publication(&registry, deadline, now)
    }

    /// Connect the scoped Linux owner ports to the one-shot dispatch fence.
    #[cfg(target_os = "linux")]
    async fn publish_bound_ordinary(
        self: &Arc<Self>,
        provision: Arc<crate::session_supervisor::ordinary_provision::OrdinaryPublication>,
        deadline: tokio::time::Instant,
    ) -> Result<(), String> {
        if provision.backend() != &self.backend || provision.boot() != self.boot {
            return Err("ordinary_host_readiness_identity_mismatch".to_string());
        }
        let observer = &provision;
        self.publish_when_ready(
            deadline,
            tokio::time::Instant::now,
            |stage| async move {
                let ready = match stage {
                    OrdinaryObservationStage::Reservation => {
                        observer.observe_reservation(deadline).await?
                    }
                    OrdinaryObservationStage::Listener => {
                        observer.observe_listener(deadline).await?
                    }
                };
                if !ready {
                    return Ok(None);
                }
                Ok(Some(OrdinaryHostObservation {
                    boot: observer.boot().to_string(),
                    backend: observer.backend().clone(),
                }))
            },
            |_| async {
                let fence = Arc::clone(self);
                let registry = Arc::clone(&provision)
                    .publish(deadline, move || fence.begin_commit())
                    .await?;
                self.activate_after_commit(deadline, || provision.activate_stream(deadline))
                    .await?;
                Ok(registry)
            },
        )
        .await
    }

    #[cfg(target_os = "linux")]
    async fn activate_after_commit(
        &self,
        deadline: tokio::time::Instant,
        activate: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let _activation = self.commit.lock().await;
        if self.retired.get().is_some() {
            return Err(ORDINARY_RETIRED_AFTER_COMMIT.into());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("ordinary_host_publication_uncertain".into());
        }
        activate()
    }

    /// Called by the trusted provisioning path after its independent owner and
    /// listener checks. A registry comparison alone cannot qualify the host.
    fn verify_publication(
        &self,
        registry: &RuntimeHostIngressRegistry,
        deadline: tokio::time::Instant,
        now: impl FnOnce() -> tokio::time::Instant,
    ) -> Result<(), String> {
        registry.verify_ordinary_first_publication(&self.backend, &self.boot)?;
        self.while_listener_exists(|| {
            if self.retired.get().is_some() {
                return Err(ORDINARY_RETIRED_AFTER_COMMIT.into());
            }
            if now() >= deadline {
                return Err("ordinary_host_publication_release_deadline_expired".into());
            }
            self.published.get_or_init(|| ());
            Ok(())
        })
        .ok_or(ORDINARY_LISTENER_CLOSED)?
    }

    #[cfg(any(target_os = "linux", test))]
    fn admits_stream(&self, lane: &str) -> bool {
        lane == self.session
            && self.published.get().is_some()
            && self.retired.get().is_none()
            && self.while_listener_exists(|| ()).is_some()
    }

    fn check_command(
        &self,
        socket_dir: &Path,
        fallback_session: &str,
        command: &Value,
    ) -> Result<(), &'static str> {
        if self.retired.get().is_some() {
            return Err("ordinary_host_lane_closed");
        }
        if self.published.get().is_none() {
            return Err("ordinary_host_publication_pending");
        }
        if self.while_listener_exists(|| ()).is_none() {
            return Err(ORDINARY_LISTENER_CLOSED);
        }
        let requested_lane = match command.get(crate::runtime_host::RUNTIME_HOST_LANE_FIELD) {
            None => fallback_session,
            Some(Value::String(lane)) => lane,
            Some(_) => return Err("ordinary_host_lane_mismatch"),
        };
        if socket_dir != self.backend.socket_dir
            || requested_lane != self.session
            || command
                .get(crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD)
                .is_some()
        {
            return Err("ordinary_host_lane_mismatch");
        }
        if super::actions::no_launch_requested(command) && !terminal_stream_status(command) {
            super::actions::validate_no_launch_command(command)?;
        }
        if !super::actions::ordinary_host_allows_action(command) {
            return Err("ordinary_host_shared_session_out_of_scope");
        }
        Ok(())
    }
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
        host: super::browser_session_host::DefaultBrowserSessionHost,
    ) -> Self {
        let router = RuntimeHostRouter::new(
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
        *router.browser_sessions.lock().unwrap() = Some(host);
        Self {
            router,
            name: name.into(),
        }
    }
    pub(crate) fn shared_host(&self) -> super::browser_session_host::SharedBrowserSessionHost {
        self.router.browser_sessions.clone()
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
    ordinary_dispatch_fence: Option<Arc<OrdinaryDispatchFence>>,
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

struct OrdinaryRouterBootstrap {
    lane: crate::runtime_host::RuntimeLaneConfig,
    fence: Arc<OrdinaryDispatchFence>,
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
        Self::with_bootstrap(
            socket_dir,
            initial_session,
            stream_client,
            stream_server,
            stream_file,
            options,
            None,
        )
    }

    fn with_bootstrap(
        socket_dir: PathBuf,
        initial_session: &str,
        stream_client: Option<Arc<RwLock<Option<Arc<CdpClient>>>>>,
        stream_server: Option<Arc<StreamServer>>,
        stream_file: Option<PathBuf>,
        options: RuntimeHostWorkerOptions,
        ordinary: Option<OrdinaryRouterBootstrap>,
    ) -> Result<Self, String> {
        let (initial_config, ordinary_dispatch_fence, max_lanes) = match ordinary {
            Some(ordinary) => {
                if socket_dir != ordinary.fence.backend.socket_dir
                    || initial_session != ordinary.fence.session
                {
                    return Err("ordinary_host_router_scope_mismatch".into());
                }
                (Some(ordinary.lane), Some(ordinary.fence), 1)
            }
            None => {
                let config = crate::session_supervisor::runtime_host_supervised_lane_configs()
                    .ok()
                    .and_then(|configs| {
                        configs
                            .into_iter()
                            .find(|(session, _)| session == initial_session)
                            .map(|(_, config)| config)
                    });
                (config, None, crate::runtime_host::DEFAULT_MAX_RUNTIME_LANES)
            }
        };
        let lanes = Arc::new(crate::runtime_host::RuntimeLaneRegistry::new(max_lanes));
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
        let initial_state = if ordinary_dispatch_fence.is_none() {
            initial_state.with_managed_session_host(browser_sessions.clone())
        } else {
            initial_state
        };
        let control_plane = ControlPlaneWorker::start_with_options(
            initial_state,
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
            ordinary_dispatch_fence,
            service_reconcile_interval_ms: options.service_reconcile_interval_ms,
            service_job_timeout_ms: options.service_job_timeout_ms,
            service_monitor_interval_ms: options.service_monitor_interval_ms,
            browser_session_reap_interval_ms: browser_session_reap_interval_ms(
                options.service_reconcile_interval_ms,
            ),
        })
    }

    async fn preload_supervised_lanes(&self, initial_session: &str) -> Result<(), String> {
        if self.ordinary_dispatch_fence.is_some() || !crate::runtime_host::admission_enabled() {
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
        if let Some(fence) = &self.ordinary_dispatch_fence {
            if fence.retired.get().is_some() {
                return Err("ordinary_host_lane_closed".into());
            }
            if session != fence.session || config.is_some() {
                return Err("ordinary_host_lane_mismatch".into());
            }
            return self
                .lanes
                .get(session)
                .ok_or_else(|| "ordinary_host_lane_closed".into());
        }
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
        let lane = self
            .build_runtime_lane(session, config, configuration_committed, None)
            .await?;
        self.lanes.insert(session.to_string(), lane)
    }

    async fn build_runtime_lane(
        &self,
        session: &str,
        config: crate::runtime_host::RuntimeLaneConfig,
        configuration_committed: bool,
        adoption_nonce: Option<String>,
    ) -> Result<RuntimeLane, String> {
        let stream_port = config.stream_port.unwrap_or(0);
        let (server, stream_client) =
            StreamServer::start_without_client(stream_port, session.to_string(), true)
                .await
                .map_err(|error| format!("runtime_host_stream_start_failed: {error}"))?;
        let stream_server = Arc::new(server);
        let mut state = DaemonState::new_for_runtime_lane_with_stream(
            session,
            Some(stream_client.clone()),
            Some(stream_server.clone()),
            &config,
        )?
        .with_managed_session_host(self.browser_sessions.clone());
        state.registered_adoption_nonce = adoption_nonce;
        let path = self.socket_dir.join(format!("{session}.stream"));
        fs::write(&path, stream_server.port().to_string())
            .map_err(|error| format!("runtime_host_stream_metadata_write_failed: {error}"))?;
        secure_daemon_file(&path);
        Ok(RuntimeLane {
            broker_generation: Arc::new(()),
            effect_policy_generation: uuid::Uuid::new_v4().to_string(),
            control_plane: ControlPlaneWorker::start_with_options(
                state,
                config.service_reconcile_interval_ms.filter(|ms| *ms > 0),
                config.service_job_timeout_ms,
                config.service_monitor_interval_ms.filter(|ms| *ms > 0),
            ),
            stream_client: Some(stream_client),
            stream_server: Some(stream_server),
            stream_file: Some(path),
            config,
            configuration_committed,
        })
    }

    async fn adopt_registered_lane(
        &self,
        session: &str,
        mut command: Value,
        config: Option<crate::runtime_host::RuntimeLaneConfig>,
        connection_id: &str,
    ) -> Result<Value, String> {
        if self.ordinary_dispatch_fence.is_some() || !crate::runtime_host::admission_enabled() {
            return Err("runtime_adopt_shared_host_required".into());
        }
        let _creation_guard = self.creation_lock.lock().await;
        if self.lanes.get(session).is_some() {
            return Err("runtime_adopt_daemon_present".into());
        }
        self.lanes.require_capacity()?;
        let drain = crate::runtime_adoption::runtime_admission_drain_path()?;
        crate::runtime_adoption::require_runtime_admission(&drain, "runtime_adopt", &command)?;
        let name = session.to_owned();
        tokio::task::spawn_blocking(move || {
            super::action_runtime::runtime::preflight_registered_orphan(&name, false)
        })
        .await
        .map_err(|_| "runtime_adopt_preflight_worker_failed")??;
        let mut config = config.unwrap_or_default();
        config.service_reconcile_interval_ms = Some(0);
        config.service_monitor_interval_ms = Some(0);

        // The reachable process is the shared host, not a prior owner.
        // Only the registered-orphan checks can authorize this adoption.
        let nonce = format!("absent:{}", uuid::Uuid::new_v4());
        command["_adoptStartupNonce"] = serde_json::json!(nonce);
        let lane = self
            .build_runtime_lane(session, config, true, Some(nonce))
            .await?;
        let response = lane
            .control_plane
            .submit_from_connection(command, connection_id)
            .await;
        // Publish only after the worker commits the registered owner.
        if response["success"] == true {
            self.lanes.insert(session.to_string(), lane)?;
        } else {
            self.shutdown_lane(&lane).await;
            if let Some(path) = lane.stream_file {
                let _ = fs::remove_file(path);
            }
        }
        Ok(response)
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
        if let Some(fence) = &self.ordinary_dispatch_fence {
            if session != fence.session {
                return;
            }
            fence.retire().await;
        }
        if let Some(lane) = self.lanes.remove(session) {
            self.shutdown_lane(&lane).await;
            if self.ordinary_dispatch_fence.is_none() {
                if let Some(path) = lane.stream_file {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }

    async fn shutdown(&self) {
        if let Some(fence) = &self.ordinary_dispatch_fence {
            fence.retire().await;
        }
        for lane in self.lanes.take_all() {
            self.shutdown_lane(&lane).await;
            if self.ordinary_dispatch_fence.is_none() {
                if let Some(path) = lane.stream_file {
                    let _ = fs::remove_file(path);
                }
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

    async fn shutdown_lane(&self, lane: &RuntimeLane) {
        if self.ordinary_dispatch_fence.is_some() {
            if let Some(server) = &lane.stream_server {
                server.shutdown().await;
            }
        }
        lane.control_plane.shutdown().await;
        if self.ordinary_dispatch_fence.is_none() {
            if let Some(server) = &lane.stream_server {
                server.shutdown().await;
            }
        }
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
    async fn terminal_stream_endpoint(&self, lane: &str) -> Result<Value, LookupFailure> {
        let registered = self.lanes.get(lane).ok_or(LookupFailure::LaneAbsent)?;
        // Stream enable and disable update the worker's state after lane creation.
        let server = registered
            .control_plane
            .current_stream()
            .await
            .map_err(|_| LookupFailure::LookupUnavailable)?
            .ok_or(LookupFailure::StreamAbsent)?;
        if server.is_shutting_down() {
            return Err(LookupFailure::StreamShuttingDown);
        }
        let mut endpoint = serde_json::json!({"enabled": true, "port": server.port()});
        if self.ordinary_dispatch_fence.is_none() {
            let host = self.browser_sessions.clone();
            let profile = registered.config.runtime_profile;
            let lane = lane.to_owned();
            let target = tokio::task::spawn_blocking(move || {
                super::browser_session_host::RetainedStreamTarget::lookup(
                    &host,
                    &lane,
                    profile.as_deref(),
                )
            })
            .await
            .map_err(|_| LookupFailure::LookupUnavailable)??;
            if let Some(target) = target {
                let ticket = server.issue_terminal_ticket(target).map_err(|_| {
                    if server.is_shutting_down() {
                        LookupFailure::StreamShuttingDown
                    } else {
                        LookupFailure::TicketInvalid
                    }
                })?;
                endpoint["terminalTicket"] = Value::String(ticket);
            }
        }
        Ok(endpoint)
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

    /// Managed chromiumQ tab listing loads the retained owner before ordinary
    /// dispatch can create a lane. Publish a passive lane here so terminal
    /// lookup can stay existing-only.
    #[cfg(unix)]
    async fn warm_chromiumq_stream_lane(
        &self,
        session: &str,
        response: &Value,
        config: Option<&crate::runtime_host::RuntimeLaneConfig>,
    ) -> Result<(), String> {
        use super::remote_view::open::chromiumq::{PROFILE, SESSION};

        if session != SESSION
            || response["success"] != true
            || response["browserSession"]["sessionName"] != SESSION
            || response["browserSession"]["profileId"] != PROFILE
            || !crate::runtime_host::admission_enabled()
        {
            return Ok(());
        }
        let _creation_guard = self.creation_lock.lock().await;
        if self.lanes.get(session).is_some() {
            return Ok(());
        }
        self.lanes.require_capacity()?;
        // Keep the ordinary bootstrap upgrade when the listing supplied no
        // lane configuration of its own.
        let configuration_committed = config.is_some();
        let config = crate::runtime_host::RuntimeLaneConfig {
            runtime_profile: Some(PROFILE.into()),
            profile: None,
            session_name: Some(session.into()),
            stream_port: None,
            service_reconcile_interval_ms: Some(0),
            service_monitor_interval_ms: Some(0),
            ..config.cloned().unwrap_or_default()
        };
        let lane = self
            .build_runtime_lane(session, config, configuration_committed, None)
            .await?;
        self.lanes.insert(session.into(), lane)?;
        Ok(())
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

fn spawn_browser_session_reaper(router: RuntimeHostRouter) -> Option<tokio::task::JoinHandle<()>> {
    if router.ordinary_dispatch_fence.is_some() {
        return None;
    }
    Some(tokio::spawn(async move {
        #[cfg(target_os = "linux")]
        {
            let owner = router.browser_sessions.clone();
            let startup = tokio::task::spawn_blocking(move || {
                super::browser_session_host::reap_shared_disposables(owner, true)
            })
            .await;
            match startup {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => eprintln!("Browser session startup sweep: {error}"),
                Err(error) => eprintln!("Browser session startup sweep task: {error}"),
            }
        }
        #[cfg(target_os = "linux")]
        let mut ram_interval = tokio::time::interval(Duration::from_secs(60));
        #[cfg(target_os = "linux")]
        {
            ram_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            ram_interval.tick().await;
        }
        #[cfg(not(target_os = "linux"))]
        let mut ram_interval = std::future::pending::<()>();
        let mut interval = tokio::time::interval(Duration::from_millis(
            router.browser_session_reap_interval_ms,
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {},
                _ = super::browser_session_remote_view::pool_maintenance_requested() => {},
                _ = async {
                    #[cfg(target_os = "linux")]
                    ram_interval.tick().await;
                    #[cfg(not(target_os = "linux"))]
                    (&mut ram_interval).await;
                } => {
                    #[cfg(target_os = "linux")]
                    {
                        let owner = router.browser_sessions.clone();
                        let checked = tokio::task::spawn_blocking(move || {
                            super::desktop_inventory::check_ram_pressure(owner)
                        }).await;
                        match checked {
                            Ok(Ok(())) => {}
                            Ok(Err(error)) => eprintln!("Browser RAM guard: {error}"),
                            Err(error) => eprintln!("Browser RAM guard task: {error}"),
                        }
                    }
                    continue;
                }
            }
            if let Err(error) = router.reap_browser_sessions().await {
                let _ = writeln!(std::io::stderr(), "Browser session reaper error: {error}");
            }
        }
    }))
}

#[cfg(unix)]
struct OrdinaryListenerStartup {
    bootstrap: OrdinaryRouterBootstrap,
    publication: std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>,
}

#[cfg(target_os = "linux")]
impl OrdinaryListenerStartup {
    fn new(
        bootstrap: OrdinaryRouterBootstrap,
        provision: Arc<crate::session_supervisor::ordinary_provision::OrdinaryPublication>,
        deadline: tokio::time::Instant,
    ) -> Self {
        let fence = Arc::clone(&bootstrap.fence);
        let publication =
            Box::pin(async move { fence.publish_bound_ordinary(provision, deadline).await });
        Self {
            bootstrap,
            publication,
        }
    }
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
    ordinary: Option<OrdinaryListenerStartup>,
) -> Result<(), String> {
    let stream_file: Option<PathBuf> = if stream_server.is_some() {
        let dir = socket_path.parent().unwrap_or(std::path::Path::new("."));
        Some(dir.join(format!("{}.stream", session)))
    } else {
        None
    };

    let (bootstrap, mut publication) = match ordinary {
        Some(ordinary) => (Some(ordinary.bootstrap), Some(ordinary.publication)),
        None => (None, None),
    };
    let router = RuntimeHostRouter::with_bootstrap(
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
        bootstrap,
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

    let result = loop {
        tokio::select! {
            outcome = async {
                match publication.as_mut() {
                    Some(publish) => publish.await,
                    None => std::future::pending().await,
                }
            } => {
                publication = None;
                if let Err(error) = outcome {
                    break Err(error);
                }
            }
            _ = async {
                match router.ordinary_dispatch_fence.as_ref()
                    .and_then(|fence| fence.listener_lifetime.get()) {
                    Some(listener) => listener.wait_closed().await,
                    None => std::future::pending().await,
                }
            } => break Err(ORDINARY_LISTENER_CLOSED.into()),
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
                break Ok(());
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
                break Ok(());
            }
            _ = shutdown_signal() => {
                break Ok(());
            }
        }
    };

    router.shutdown().await;
    let result = if let Some(publish) = publication {
        // Stop serving while reconciling the owned publication attempt.
        // A publication that finishes during shutdown must not look like a
        // clean exit of a host that never committed ingress.
        drop(listener);
        publish.await.and(Err(ORDINARY_RETIRED_AFTER_COMMIT.into()))
    } else {
        result
    };

    if let Some(reaper) = browser_session_reaper {
        reaper.abort();
        let _ = reaper.await;
    }

    result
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

    if let Some(reaper) = browser_session_reaper {
        reaper.abort();
        let _ = reaper.await;
    }

    Ok(())
}

fn terminal_stream_status(command: &Value) -> bool {
    command["action"] == "stream_status" && command["existing_only"] == true
}

fn terminal_stream_refusal(id: &Value, reason: LookupFailure) -> Value {
    let reason = reason.code();
    eprintln!("stream view: {reason}");
    serde_json::json!({"id": id, "success": false, "error": reason})
}

fn chromiumq_worker_refusal(
    id: &Value,
    gate: super::remote_view::open::chromiumq::recovery::WorkerGate,
) -> Value {
    let error = gate.code();
    eprintln!("{error}");
    serde_json::json!({"id":id, "success":false, "error":error})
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

                use super::remote_view::open::chromiumq::recovery::{
                    WorkerGate, WORKER_REFRESH_ACTION,
                };
                let worker_refresh = cmd["action"] == WORKER_REFRESH_ACTION;
                let authenticated = cmd
                    .get(DAEMON_AUTH_FIELD)
                    .and_then(|v| v.as_str())
                    .is_some_and(|token| token == daemon_auth_token.as_str());
                if !authenticated {
                    let err = if worker_refresh {
                        chromiumq_worker_refusal(&cmd["id"], WorkerGate::Auth)
                    } else if terminal_stream_status(&cmd) {
                        terminal_stream_refusal(&cmd["id"], LookupFailure::Auth)
                    } else {
                        serde_json::json!({"success":false, "error":"Unauthorized daemon command"})
                    };
                    let mut resp = serde_json::to_string(&err).unwrap_or_default();
                    resp.push('\n');
                    let _ = writer.write_all(resp.as_bytes()).await;
                    continue;
                }
                if let Some(obj) = cmd.as_object_mut() {
                    obj.remove(DAEMON_AUTH_FIELD);
                }

                if let Some(fence) = &router.ordinary_dispatch_fence {
                    if let Err(error) =
                        fence.check_command(&router.socket_dir, fallback_session, &cmd)
                    {
                        let response = if worker_refresh {
                            chromiumq_worker_refusal(&cmd["id"], WorkerGate::Fence)
                        } else if terminal_stream_status(&cmd) {
                            terminal_stream_refusal(&cmd["id"], LookupFailure::GuardUnavailable)
                        } else {
                            serde_json::json!({"id":cmd["id"], "success":false, "error":error})
                        };
                        let mut response = response.to_string();
                        response.push('\n');
                        if writer.write_all(response.as_bytes()).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }

                let shared_adopt = cmd["action"] == "runtime_adopt"
                    && cmd[crate::connection::REGISTERED_ADOPTION_HOST_FIELD] == true;
                let explicit_lane = cmd
                    .get(crate::runtime_host::RUNTIME_HOST_LANE_FIELD)
                    .is_some();
                let lane_session = match crate::runtime_host::take_lane(&mut cmd, fallback_session)
                {
                    Ok(session) => session,
                    Err(error) => {
                        let response = if worker_refresh {
                            chromiumq_worker_refusal(&cmd["id"], WorkerGate::Route)
                        } else if terminal_stream_status(&cmd) {
                            terminal_stream_refusal(&cmd["id"], LookupFailure::ResponseInvalid)
                        } else {
                            serde_json::json!({"success":false, "error":error})
                        };
                        let mut response = response.to_string();
                        response.push('\n');
                        let _ = writer.write_all(response.as_bytes()).await;
                        continue;
                    }
                };
                if worker_refresh {
                    let result = if !explicit_lane {
                        Err(WorkerGate::Route)
                    } else if router.ordinary_dispatch_fence.is_some() {
                        Err(WorkerGate::Fence)
                    } else if super::actions::no_launch_requested(&cmd) {
                        Err(WorkerGate::NoLaunch)
                    } else if cmd
                        .get(crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD)
                        .is_some()
                    {
                        Err(WorkerGate::LaneConfig)
                    } else {
                        super::browser_session_host::refresh_shared_chromiumq_worker(
                            router.browser_sessions.clone(),
                            lane_session,
                            &cmd,
                        )
                        .await
                    };
                    let response = match result {
                        Ok(data) => {
                            serde_json::json!({"id":cmd["id"], "success":true, "data":data})
                        }
                        Err(gate) => chromiumq_worker_refusal(&cmd["id"], gate),
                    };
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                // The terminal viewer observes only an existing stream. Bypass
                // lane construction, configuration changes and page dispatch.
                if terminal_stream_status(&cmd) {
                    let result = if cmd
                        .get(crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD)
                        .is_some()
                    {
                        Err(LookupFailure::ResponseInvalid)
                    } else {
                        router.terminal_stream_endpoint(&lane_session).await
                    };
                    let response = match result {
                        Ok(endpoint) => serde_json::json!({
                            "id": cmd["id"], "success": true, "data": endpoint,
                        }),
                        Err(reason) => terminal_stream_refusal(&cmd["id"], reason),
                    };
                    let mut response = serialize_daemon_response(response).await;
                    response.push('\n');
                    if writer.write_all(response.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
                // Guarded dispatch cannot construct a lane or recover a browser.
                // A registered chromiumQ session can already have a managed
                // worker even when it has no generic runtime lane.
                if super::actions::no_launch_requested(&cmd) {
                    let refusal = super::actions::validate_no_launch_command(&cmd);
                    let response = match (refusal, router.lanes.get(&lane_session)) {
                        (Ok(()), Some(lane)) => {
                            if !super::actions::no_launch_listing_only(&cmd) {
                                super::service_request_provenance::attribute_native_session(
                                    &mut cmd,
                                    &lane_session,
                                );
                                crate::runtime_host::reconcile_lane_profile_defaults(
                                    &mut cmd,
                                    &lane.config,
                                );
                                // Same-subject child reconnect needs normal socket-close cleanup.
                                disconnect_guard.ordinary_seen = true;
                            }
                            lane.control_plane
                                .submit_from_connection(cmd, &connection_instance_id)
                                .await
                        }
                        (Ok(()), None)
                            if explicit_lane
                                && router.ordinary_dispatch_fence.is_none()
                                && super::actions::no_launch_listing_only(&cmd) =>
                        {
                            let id = cmd["id"].clone();
                            super::browser_session_host::execute_shared_existing_no_launch(
                                router.browser_sessions.clone(),
                                lane_session,
                                None,
                                Some(super::remote_view::open::chromiumq::PROFILE),
                                cmd,
                            )
                            .await
                            .unwrap_or_else(|error| {
                                serde_json::json!({"id": id, "success": false, "error": error})
                            })
                        }
                        (result, _) => serde_json::json!({
                            "id": cmd["id"],
                            "success": false,
                            "error": result.err().unwrap_or(crate::connection::NO_LAUNCH_SESSION_ABSENT),
                        }),
                    };
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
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
                if shared_adopt {
                    if let Some(ref tx) = idle_reset_tx {
                        let _ = tx.try_send(());
                    }
                    let id = cmd["id"].clone();
                    let result = if explicit_lane {
                        router
                            .adopt_registered_lane(
                                &lane_session,
                                cmd,
                                lane_config,
                                &connection_instance_id,
                            )
                            .await
                    } else {
                        Err("runtime_adopt_explicit_session_required".into())
                    };
                    let response = result.unwrap_or_else(
                        |error| serde_json::json!({"id":id,"success":false,"error":error}),
                    );
                    let mut serialized = serialize_daemon_response(response).await;
                    serialized.push('\n');
                    if writer.write_all(serialized.as_bytes()).await.is_err() {
                        break;
                    }
                    continue;
                }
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
                if router.ordinary_dispatch_fence.is_none() {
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
                            Err(error) => {
                                serde_json::json!({"id":id,"success":false,"error":error})
                            }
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
                    if super::browser_session_host::is_native_exact_tab_close(&cmd)
                        || action.as_deref().is_some_and(|action| {
                            super::browser_session_host::ordinary_managed_action(action)
                        })
                    {
                        if let Some(response) = router
                            .try_handle_managed_browser_command(&lane_session, cmd.clone())
                            .await
                        {
                            #[cfg(unix)]
                            if action.as_deref() == Some("tab_list")
                                && router
                                    .warm_chromiumq_stream_lane(
                                        &lane_session,
                                        &response,
                                        lane_config.as_ref(),
                                    )
                                    .await
                                    .is_err()
                            {
                                eprintln!("stream warm-up: lookup_unavailable");
                            }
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
                }
                let lane_result = if action.as_deref() == Some("viewport_release") {
                    router
                        .lanes
                        .get(&lane_session)
                        .ok_or_else(|| "viewport_release_session_unavailable".to_string())
                } else {
                    router.lane(&lane_session, lane_config).await
                };
                let lane = match lane_result {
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

                let exits_daemon = action
                    .as_deref()
                    .is_some_and(super::control_plane::ordinary_command_ends_lane);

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
                if exits_daemon && router.ordinary_dispatch_fence.is_some() {
                    let _ = writer.write_all(resp.as_bytes()).await;
                    // Only the reply for the worker's terminal transition owns teardown.
                    if lane.stream_server.as_ref().is_some_and(|server| {
                        server.owns_ordinary_close_reply(&connection_instance_id)
                    }) {
                        close_notify.notify_one();
                    }
                    break;
                }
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

    #[tokio::test]
    async fn ordinary_publication_waits_for_owned_readiness_and_commits_once() {
        use crate::runtime_host_ingress::RuntimeHostTopology;
        use std::cell::Cell;
        use tokio::time::Instant as Deadline;

        let boot = "linux:synthetic-boot".to_string();
        let backend = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: "generation".to_string(),
            binary_sha256: "2".repeat(64),
            host_id: "owner-host".to_string(),
            pid: 119,
            socket_dir: std::env::temp_dir().join("owned-socket"),
            socket_identity: "socket".to_string(),
        };
        let observation = OrdinaryHostObservation {
            boot: boot.clone(),
            backend: backend.clone(),
        };
        let mut published = RuntimeHostIngressRegistry::new(backend.clone()).unwrap();
        published.boot_epoch = Some(boot.clone());
        let fence =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot.clone());
        let probes = Cell::new(0);
        let writes = Cell::new(0);
        let command = serde_json::json!({"action":"worker_status"});
        let wait = Duration::from_secs(2);

        assert!(!fence.admits_stream("ordinary"));
        assert_eq!(
            fence.check_command(&backend.socket_dir, "ordinary", &command),
            Err("ordinary_host_publication_pending")
        );
        fence
            .publish_when_ready(
                Deadline::now() + wait,
                Deadline::now,
                |_| {
                    probes.set(probes.get() + 1);
                    let sample = (probes.get() >= 2).then(|| observation.clone());
                    std::future::ready(Ok(sample))
                },
                |_| {
                    assert_eq!(probes.get(), 2);
                    writes.set(writes.get() + 1);
                    std::future::ready(Ok(published.clone()))
                },
            )
            .await
            .unwrap();
        assert_eq!(probes.get(), 3);
        assert_eq!(writes.get(), 1);
        assert!(fence.admits_stream("ordinary"));
        assert!(!fence.admits_stream("foreign"));
        assert_eq!(
            fence.check_command(&backend.socket_dir, "ordinary", &command),
            Ok(())
        );
        assert!(fence
            .publish_when_ready(
                Deadline::now() + wait,
                Deadline::now,
                |_| std::future::ready(Ok(Some(observation.clone()))),
                |_| {
                    writes.set(writes.get() + 1);
                    std::future::ready(Ok(published.clone()))
                },
            )
            .await
            .is_err());
        assert_eq!(writes.get(), 1);

        let wrong_scope =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot.clone());
        let mut wrong = observation.clone();
        wrong.backend.socket_dir = std::env::temp_dir().join("foreign-socket");
        assert_eq!(
            wrong_scope
                .publish_when_ready(
                    Deadline::now() + wait,
                    Deadline::now,
                    |_| std::future::ready(Ok(Some(wrong.clone()))),
                    |_| {
                        writes.set(writes.get() + 1);
                        std::future::ready(Ok(published.clone()))
                    },
                )
                .await
                .unwrap_err(),
            "ordinary_host_readiness_identity_mismatch"
        );
        assert_eq!(
            wrong_scope.check_command(&backend.socket_dir, "ordinary", &command),
            Err("ordinary_host_publication_pending")
        );

        let unserved =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot.clone());
        assert_eq!(
            unserved
                .publish_when_ready(
                    Deadline::now() + Duration::from_millis(20),
                    Deadline::now,
                    |_| std::future::pending(),
                    |_| {
                        writes.set(writes.get() + 1);
                        std::future::ready(Ok(published.clone()))
                    },
                )
                .await
                .unwrap_err(),
            "ordinary_host_readiness_timeout"
        );
        assert_eq!(
            unserved.check_command(&backend.socket_dir, "ordinary", &command),
            Err("ordinary_host_publication_pending")
        );
        assert_eq!(writes.get(), 1);

        let retiring =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot.clone());
        let retire_before_commit = retiring
            .publish_when_ready(
                Deadline::now() + wait,
                Deadline::now,
                |_| async {
                    retiring.retire().await;
                    Ok(Some(observation.clone()))
                },
                |_| {
                    writes.set(writes.get() + 1);
                    std::future::ready(Ok(published.clone()))
                },
            )
            .await;
        assert_eq!(
            writes.get(),
            1,
            "retirement must prevent a publication call"
        );
        assert_eq!(
            retire_before_commit.unwrap_err(),
            "ordinary_host_publication_retired"
        );
        assert!(!retiring.admits_stream("ordinary"));

        let late =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot.clone());
        let clock = Cell::new(Deadline::now());
        let late_deadline = clock.get() + wait;
        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (complete, complete_rx) = tokio::sync::oneshot::channel();
        let commit_observed = Cell::new(false);
        let commit_finished = &commit_observed;
        let publication = late.publish_when_ready(
            late_deadline,
            || clock.get(),
            |_| std::future::ready(Ok(Some(observation.clone()))),
            |_| async move {
                entered
                    .send(())
                    .expect("fixture should observe publisher entry");
                let registry = complete_rx
                    .await
                    .expect("fixture should finish the publication");
                commit_finished.set(true);
                Ok(registry)
            },
        );
        let worker = async {
            entered_rx
                .await
                .expect("publication must be entered before advancing the clock");
            clock.set(late_deadline);
            complete
                .send(published.clone())
                .expect("publication must still own the result");
        };
        let (late_return, ()) = tokio::join!(publication, worker);
        assert!(commit_observed.get(), "the publication result was detached");
        assert_eq!(
            late_return.unwrap_err(),
            "ordinary_host_publication_uncertain"
        );
        assert!(!late.admits_stream("ordinary"));
        assert_eq!(
            late.check_command(&backend.socket_dir, "ordinary", &command),
            Err("ordinary_host_publication_pending")
        );

        let replaced =
            OrdinaryDispatchFence::pending("ordinary".to_string(), backend.clone(), boot);
        let samples = Cell::new(0);
        let mut replacement = observation.clone();
        replacement.backend.pid += 1;
        assert_eq!(
            replaced
                .publish_when_ready(
                    Deadline::now() + wait,
                    Deadline::now,
                    |_| {
                        samples.set(samples.get() + 1);
                        let sample = if samples.get() == 1 {
                            observation.clone()
                        } else {
                            replacement.clone()
                        };
                        std::future::ready(Ok(Some(sample)))
                    },
                    |_| {
                        writes.set(writes.get() + 1);
                        std::future::ready(Ok(published.clone()))
                    },
                )
                .await
                .unwrap_err(),
            "ordinary_host_publication_uncertain"
        );
        assert_eq!(writes.get(), 2);
        assert_eq!(
            replaced.check_command(&backend.socket_dir, "ordinary", &command),
            Err("ordinary_host_publication_pending")
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_publication_commit_and_retirement_exclude_each_other() {
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".into(),
            RuntimeHostBackend {
                topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
                generation_id: "fixture-generation".into(),
                binary_sha256: "1".repeat(64),
                host_id: "fixture-host".into(),
                pid: 117,
                socket_dir: std::env::temp_dir().join("owned-socket"),
                socket_identity: "fixture-socket".into(),
            },
            "fixture-boot".into(),
        ));
        let commit_fence = Arc::clone(&fence);
        let commit = tokio::task::spawn_blocking(move || commit_fence.begin_commit())
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), fence.retire())
                .await
                .is_err()
        );
        assert!(fence.retired.get().is_none());

        drop(commit);
        fence.retire().await;
        let refusal = tokio::task::spawn_blocking(move || fence.begin_commit())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(refusal, "ordinary_host_publication_retired");
    }

    #[tokio::test]
    async fn ordinary_publication_refuses_a_listener_lost_during_final_readback() {
        let boot = "fixture-boot".to_string();
        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: std::env::temp_dir().join("owned-socket"),
            socket_identity: "fixture-socket".into(),
        };
        let (stream, _) = StreamServer::start_ordinary(0, "ordinary".into(), |_| false).unwrap();
        let fence =
            OrdinaryDispatchFence::pending("ordinary".into(), backend.clone(), boot.clone());
        fence.bind_listener(&stream).unwrap();
        let observation = OrdinaryHostObservation {
            boot,
            backend: backend.clone(),
        };
        let mut registry = RuntimeHostIngressRegistry::new(backend).unwrap();
        registry.boot_epoch = Some(observation.boot.clone());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let result = fence
            .publish_when_ready(
                deadline,
                tokio::time::Instant::now,
                |stage| {
                    let stream = &stream;
                    let observation = &observation;
                    async move {
                        if matches!(stage, OrdinaryObservationStage::Listener) {
                            stream.shutdown().await;
                        }
                        Ok(Some(observation.clone()))
                    }
                },
                |_| async {
                    stream.activate_ordinary()?;
                    Ok(registry)
                },
            )
            .await;
        assert_eq!(result, Err("ordinary_host_stream_listener_closed".into()));
        assert!(!fence.admits_stream("ordinary"));

        let (stream, _) = StreamServer::start_ordinary(0, "ordinary".into(), |_| false).unwrap();
        let fence = OrdinaryDispatchFence::pending(
            "ordinary".into(),
            observation.backend.clone(),
            observation.boot.clone(),
        );
        fence.bind_listener(&stream).unwrap();
        stream.activate_ordinary().unwrap();
        let mut registry = RuntimeHostIngressRegistry::new(observation.backend.clone()).unwrap();
        registry.boot_epoch = Some(observation.boot);
        fence
            .verify_publication(&registry, deadline, tokio::time::Instant::now)
            .unwrap();
        assert!(fence.admits_stream("ordinary"));
        stream.shutdown().await;
        assert!(!fence.admits_stream("ordinary"));
        assert_eq!(
            fence.check_command(&observation.backend.socket_dir, "ordinary", &Value::Null),
            Err(ORDINARY_LISTENER_CLOSED)
        );
    }

    #[tokio::test]
    async fn ordinary_publication_checks_deadline_at_listener_guarded_release() {
        use std::cell::Cell;

        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: std::env::temp_dir().join("owned-socket"),
            socket_identity: "fixture-socket".into(),
        };
        let boot = "fixture-boot".to_string();
        let fence =
            OrdinaryDispatchFence::pending("ordinary".into(), backend.clone(), boot.clone());
        let (stream, _) = StreamServer::start_ordinary(0, "ordinary".into(), |_| false).unwrap();
        fence.bind_listener(&stream).unwrap();
        let mut registry = RuntimeHostIngressRegistry::new(backend.clone()).unwrap();
        registry.boot_epoch = Some(boot.clone());
        let observation = OrdinaryHostObservation { boot, backend };
        let start = tokio::time::Instant::now();
        let deadline = start + Duration::from_secs(2);
        let final_clock_reads = Cell::new(None::<usize>);
        let result = fence
            .publish_when_ready(
                deadline,
                || match final_clock_reads.get() {
                    None => start,
                    Some(reads) => {
                        final_clock_reads.set(Some(reads + 1));
                        if reads == 0 {
                            start
                        } else {
                            deadline
                        }
                    }
                },
                |stage| {
                    if matches!(stage, OrdinaryObservationStage::Listener) {
                        final_clock_reads.set(Some(0));
                    }
                    std::future::ready(Ok(Some(observation.clone())))
                },
                |_| async {
                    stream.activate_ordinary()?;
                    Ok(registry)
                },
            )
            .await;
        stream.shutdown().await;
        assert_eq!(
            result,
            Err("ordinary_host_publication_release_deadline_expired".into())
        );
        assert_eq!(final_clock_reads.get(), Some(2));
        assert!(fence.published.get().is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ordinary_publication_retirement_preserves_a_verified_commit() {
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("ab-retired-ingress-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let path = root.join("ingress.json");
        let repository = crate::runtime_host_ingress::RuntimeHostIngressRepository::new(&path);
        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: root.join("sockets"),
            socket_identity: "fixture-socket".into(),
        };
        let boot = crate::process_identity::current_boot_epoch().unwrap();
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".into(),
            backend.clone(),
            boot.clone(),
        ));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let commit_fence = Arc::clone(&fence);
        let committed = tokio::task::spawn_blocking(move || {
            repository.publish_ordinary_first(
                backend,
                &boot,
                deadline.into_std(),
                || Ok(()),
                || commit_fence.begin_commit(),
            )
        })
        .await
        .unwrap()
        .unwrap();
        let persisted = fs::read(&path).unwrap();

        fence.retire().await;
        let result = fence
            .activate_after_commit(deadline, || panic!("a retired host must not listen"))
            .await;
        assert_eq!(
            result.unwrap_err(),
            "ordinary_host_publication_retired_after_commit"
        );
        assert!(!fence.admits_stream("ordinary"));
        assert_eq!(
            fence.check_command(&fence.backend.socket_dir, "ordinary", &Value::Null),
            Err("ordinary_host_lane_closed")
        );
        assert_eq!(fs::read(&path).unwrap(), persisted);
        assert_eq!(
            serde_json::from_slice::<RuntimeHostIngressRegistry>(&persisted).unwrap(),
            committed
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ordinary_startup_directory_refuses_occupied_and_replaced_paths() {
        let base =
            std::env::temp_dir().join(format!("ab-ordinary-directory-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let path = base.join("sockets");
        let directory = OrdinarySocketDirectory::create(&path).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        directory.write("fixture", b"original", deadline).unwrap();
        assert!(OrdinarySocketDirectory::create(&path).is_err());
        assert!(directory
            .write("fixture", b"replacement", deadline)
            .is_err());
        assert_eq!(fs::read(path.join("fixture")).unwrap(), b"original");
        let moved = base.join("displaced");
        fs::rename(&path, &moved).unwrap();
        let replacement = OrdinarySocketDirectory::create(&path).unwrap();
        assert!(directory.write("late", b"late", deadline).is_err());
        assert!(!path.join("late").exists());
        assert!(!moved.join("late").exists());
        replacement.write("new", b"fresh", deadline).unwrap();
        assert_eq!(fs::read(path.join("new")).unwrap(), b"fresh");
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_listener_serves_readiness_then_stops_on_publication_failure() {
        ordinary_listener_publication_failure(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_listener_shutdown_preserves_the_publication_result() {
        ordinary_listener_publication_failure(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_close_replies_before_owned_listener_teardown() {
        use tokio::net::{UnixListener, UnixStream};

        let guard = crate::test_utils::EnvGuard::new(&["HOME", "AGENT_BROWSER_HOME"]);
        let home = std::env::temp_dir().join(format!("ab-ordinary-close-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        let socket = home.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: home.clone(),
            socket_identity: "fixture-socket".into(),
        };
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".into(),
            backend.clone(),
            crate::process_identity::current_boot_epoch().unwrap(),
        ));
        let admit = fence.clone();
        let (stream, client) = StreamServer::start_ordinary(0, "ordinary".into(), move |lane| {
            admit.admits_stream(lane)
        })
        .unwrap();
        fence.bind_listener(&stream).unwrap();
        let lifetime = stream.ordinary_lifetime().unwrap();
        let stream = Arc::new(stream);
        stream.activate_ordinary().unwrap();
        fence
            .verify_publication(
                &RuntimeHostIngressRegistry::new(backend).unwrap(),
                tokio::time::Instant::now() + Duration::from_secs(2),
                tokio::time::Instant::now,
            )
            .unwrap();

        let startup = OrdinaryListenerStartup {
            bootstrap: OrdinaryRouterBootstrap {
                lane: crate::runtime_host::RuntimeLaneConfig::default(),
                fence,
            },
            publication: Box::pin(async { Ok(()) }),
        };
        let serving = tokio::spawn({
            let socket = socket.clone();
            async move {
                run_socket_server(
                    listener,
                    &socket,
                    "ordinary",
                    Arc::new("fixture-auth".into()),
                    Some(client),
                    Some(stream),
                    None,
                    None,
                    None,
                    None,
                    Some(startup),
                )
                .await
            }
        });

        let (reader, mut writer) = UnixStream::connect(&socket).await.unwrap().into_split();
        writer
            .write_all(
                concat!(
                    r#"{"id":"close","action":"close","_agentBrowserAuthToken":"fixture-auth"}"#,
                    "\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut reply = String::new();
        tokio::time::timeout(
            Duration::from_secs(3),
            BufReader::new(reader).read_line(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), serving)
            .await
            .unwrap()
            .unwrap();
        fs::remove_dir_all(home).unwrap();
        assert_eq!(result, Ok(()), "close reply: {reply}");
        let response: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(response["id"], "close");
        assert_eq!(response["success"], true, "{response}");
        assert!(lifetime.while_listening(|| ()).is_none());
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ordinary_rejected_close_cannot_signal_teardown_before_winning_reply() {
        use std::future::Future;
        use std::task::Poll;
        use tokio::sync::oneshot;
        use tokio::time::{timeout, Duration, Instant};

        let guard = crate::test_utils::EnvGuard::new(&["HOME", "AGENT_BROWSER_HOME"]);
        let home = std::env::temp_dir().join(format!("ab-close-owner-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: home.clone(),
            socket_identity: "fixture-socket".into(),
        };
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".into(),
            backend.clone(),
            crate::process_identity::current_boot_epoch().unwrap(),
        ));
        let (entered_tx, entered_rx) = oneshot::channel();
        let entered = std::sync::Mutex::new(Some(entered_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release = std::sync::Mutex::new(release_rx);
        let (stream, client) = StreamServer::start_ordinary(0, "ordinary".into(), move |_| {
            if let Some(tx) = entered.lock().unwrap().take() {
                tx.send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
            }
            true
        })
        .unwrap();
        fence.bind_listener(&stream).unwrap();
        stream.activate_ordinary().unwrap();
        fence
            .verify_publication(
                &RuntimeHostIngressRegistry::new(backend).unwrap(),
                Instant::now() + Duration::from_secs(2),
                Instant::now,
            )
            .unwrap();
        let router = RuntimeHostRouter::with_bootstrap(
            home.clone(),
            "ordinary",
            Some(client),
            Some(Arc::new(stream)),
            None,
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: None,
                service_monitor_interval_ms: None,
            },
            Some(OrdinaryRouterBootstrap {
                lane: crate::runtime_host::RuntimeLaneConfig::default(),
                fence,
            }),
        )
        .unwrap();

        let notify = Arc::new(Notify::new());
        let (mut winner, winner_server) = tokio::io::duplex(128);
        let (mut loser, loser_server) = tokio::io::duplex(8192);
        let spawn_close = |server| {
            tokio::spawn(handle_connection(
                server,
                router.clone(),
                "ordinary",
                None,
                None,
                notify.clone(),
                Arc::new("fixture-auth".into()),
            ))
        };
        let winner_task = spawn_close(winner_server);
        let loser_task = spawn_close(loser_server);
        winner.write_all(b"{\"id\":\"win\",\"action\":\"close\",\"_agentBrowserAuthToken\":\"fixture-auth\"}\n").await.unwrap();
        timeout(Duration::from_secs(20), entered_rx)
            .await
            .unwrap()
            .unwrap();
        loser.write_all(b"{\"id\":\"lose\",\"action\":\"close\",\"_agentBrowserAuthToken\":\"fixture-auth\"}\n").await.unwrap();
        let worker = router.lanes.get("ordinary").unwrap().control_plane.clone();
        timeout(Duration::from_secs(20), async {
            while worker.status_response("check").pointer("/data/queue_depth")
                != Some(&serde_json::json!(1))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        release_tx.send(()).unwrap();

        let mut rejected = String::new();
        timeout(
            Duration::from_secs(20),
            BufReader::new(loser).read_line(&mut rejected),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(20), loser_task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !winner_task.is_finished(),
            "winning reply must still be blocked"
        );
        let notified_early = std::future::poll_fn(|cx| {
            Poll::Ready(std::pin::pin!(notify.notified()).poll(cx).is_ready())
        })
        .await;
        let mut accepted = String::new();
        timeout(
            Duration::from_secs(20),
            BufReader::new(winner).read_line(&mut accepted),
        )
        .await
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(20), winner_task)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(20), notify.notified())
            .await
            .unwrap();
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&rejected).unwrap()["error"],
            "ordinary_host_lane_closed"
        );
        assert_eq!(
            serde_json::from_str::<Value>(&accepted).unwrap()["success"],
            true
        );
        assert!(
            !notified_early,
            "rejected close signalled teardown ahead of the winning reply"
        );
    }

    #[cfg(unix)]
    async fn ordinary_listener_publication_failure(shutdown_during_publication: bool) {
        use tokio::net::{UnixListener, UnixStream};
        use tokio::sync::oneshot;

        let guard = crate::test_utils::EnvGuard::new(&["HOME", "AGENT_BROWSER_HOME"]);
        let home =
            std::env::temp_dir().join(format!("ab-ordinary-listener-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_HOME",
            home.join("agent-home").to_str().unwrap(),
        );
        let socket = home.join("socket");
        let listener = UnixListener::bind(&socket).unwrap();
        let backend = RuntimeHostBackend {
            topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
            generation_id: "fixture-generation".into(),
            binary_sha256: "1".repeat(64),
            host_id: "fixture-host".into(),
            pid: 117,
            socket_dir: home.clone(),
            socket_identity: "fixture-socket".into(),
        };
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".into(),
            backend,
            "fixture-boot".into(),
        ));
        let (fail, wait_to_fail) = oneshot::channel();
        let startup = OrdinaryListenerStartup {
            bootstrap: OrdinaryRouterBootstrap {
                lane: crate::runtime_host::RuntimeLaneConfig::default(),
                fence: Arc::clone(&fence),
            },
            publication: Box::pin(async {
                wait_to_fail
                    .await
                    .map_err(|_| "fixture cancelled".to_string())?;
                Err("fixture publication failed".into())
            }),
        };
        let serving = tokio::spawn({
            let socket = socket.clone();
            async move {
                run_socket_server(
                    listener,
                    &socket,
                    "ordinary",
                    Arc::new("fixture-auth".into()),
                    None,
                    None,
                    shutdown_during_publication.then_some(250),
                    None,
                    None,
                    None,
                    Some(startup),
                )
                .await
            }
        });
        let connection = UnixStream::connect(&socket).await.unwrap();
        let (reader, mut writer) = connection.into_split();
        let mut reader = BufReader::new(reader);
        for (frame, expected) in [
            ("{}\n", "Unauthorized daemon command"),
            (
                concat!(
                    r#"{"id":"check","action":"worker_status","_agentBrowserAuthToken":"fixture-auth"}"#,
                    "\n"
                ),
                "ordinary_host_publication_pending",
            ),
        ] {
            writer.write_all(frame.as_bytes()).await.unwrap();
            let mut response = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&response).unwrap()["error"],
                expected
            );
        }
        drop(reader);
        drop(writer);
        if shutdown_during_publication {
            tokio::time::timeout(Duration::from_secs(2), async {
                while fence.retired.get().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("idle shutdown should retire the ordinary lane");
        }
        let acknowledged = fail.send(()).is_ok();
        let result = tokio::time::timeout(Duration::from_secs(2), serving)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Err("fixture publication failed".into()),
            "serving discarded the publication result (publisher awaiting: {acknowledged})"
        );
        assert!(acknowledged);
        assert!(UnixStream::connect(&socket).await.is_err());
        fs::remove_dir_all(home).unwrap();
    }

    #[tokio::test]
    async fn ordinary_dispatch_waits_for_exact_publication_without_admitting_a_lane() {
        use crate::runtime_host_ingress::RuntimeHostTopology;

        let guard = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            "AGENT_BROWSER_TEST_ALLOW_LIVE_HOME",
        ]);
        let home = std::env::temp_dir().join(format!("ab-first-ingress-{}", uuid::Uuid::new_v4()));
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

        // Point the shared repository at a poisoned, disposable home. Any
        // attempt to decode its bytes must fail instead of reading user state.
        guard.set("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1");
        let shared_path = super::super::service_store::default_service_state_path().unwrap();
        assert!(shared_path.starts_with(&home));
        fs::create_dir_all(shared_path.parent().unwrap()).unwrap();
        let shared_bytes = b"synthetic invalid service state";
        fs::write(&shared_path, shared_bytes).unwrap();

        let boot = crate::process_identity::current_boot_epoch().unwrap();
        let backend = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: "owner-generation".to_string(),
            binary_sha256: "1".repeat(64),
            host_id: "owner-host".to_string(),
            pid: 117,
            socket_dir: home.join("owned-socket"),
            socket_identity: "fixture-socket".to_string(),
        };
        let fence = Arc::new(OrdinaryDispatchFence::pending(
            "ordinary".to_string(),
            backend.clone(),
            boot,
        ));
        fs::create_dir(&backend.socket_dir).unwrap();
        let sidecar = backend.socket_dir.join("ordinary.stream");
        fs::write(&sidecar, b"owned evidence").unwrap();
        let admit = fence.clone();
        let (stream, stream_client) =
            StreamServer::start_ordinary(0, "ordinary".into(), move |lane| {
                admit.admits_stream(lane)
            })
            .unwrap();
        fence.bind_listener(&stream).unwrap();
        stream.activate_ordinary().unwrap();
        let router = RuntimeHostRouter::with_bootstrap(
            backend.socket_dir.clone(),
            "ordinary",
            Some(stream_client),
            Some(Arc::new(stream)),
            Some(sidecar.clone()),
            RuntimeHostWorkerOptions {
                service_reconcile_interval_ms: None,
                service_job_timeout_ms: None,
                service_monitor_interval_ms: None,
            },
            Some(OrdinaryRouterBootstrap {
                lane: crate::runtime_host::RuntimeLaneConfig {
                    stream_port: Some(7345),
                    ..Default::default()
                },
                fence: fence.clone(),
            }),
        )
        .unwrap();
        assert_eq!(
            router.lanes.get("ordinary").unwrap().config.stream_port,
            Some(7345)
        );
        assert!(
            router
                .lanes
                .get("ordinary")
                .unwrap()
                .configuration_committed
        );
        // A legacy preload would try to decode this unrelated manifest.
        fs::create_dir_all(home.join("supervisor/manifests")).unwrap();
        fs::write(
            home.join("supervisor/manifests/foreign.json"),
            b"not a lane",
        )
        .unwrap();
        router.preload_supervised_lanes("ordinary").await.unwrap();
        assert!(router.lanes.get("foreign").is_none());
        assert!(spawn_browser_session_reaper(router.clone()).is_none());
        let (client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "ordinary",
            None,
            None,
            Arc::new(Notify::new()),
            Arc::new("fixture-auth".into()),
        ));
        let (reader, mut writer) = tokio::io::split(client);
        let mut reader = BufReader::new(reader);
        async fn exchange(
            reader: &mut (impl AsyncBufReadExt + Unpin),
            writer: &mut (impl AsyncWriteExt + Unpin),
            body: &str,
        ) -> Value {
            writer.write_all(body.as_bytes()).await.unwrap();
            writer.write_all(b"\n").await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }

        let ordinary =
            r#"{"id":"check","action":"worker_status","_agentBrowserAuthToken":"fixture-auth"}"#;
        let foreign = r#"{"id":"check","action":"worker_status","_agentBrowserAuthToken":"fixture-auth","_agentBrowserRuntimeLane":"other"}"#;
        let reconfigure = r#"{"id":"check","action":"worker_status","_agentBrowserAuthToken":"fixture-auth","_agentBrowserRuntimeLaneConfig":{}}"#;
        assert_eq!(
            exchange(&mut reader, &mut writer, "{}").await["error"],
            "Unauthorized daemon command"
        );
        assert_eq!(
            exchange(&mut reader, &mut writer, ordinary).await["error"],
            "ordinary_host_publication_pending"
        );
        assert_eq!(
            exchange(&mut reader, &mut writer, foreign).await["error"],
            "ordinary_host_publication_pending"
        );
        assert!(router.lanes.get("other").is_none());

        let mut wrong_namespace = backend.clone();
        wrong_namespace.socket_dir = home.join("other-socket");
        let wrong = RuntimeHostIngressRegistry::new(wrong_namespace).unwrap();
        let release = tokio::time::Instant::now() + Duration::from_secs(2);
        assert!(fence
            .verify_publication(&wrong, release, tokio::time::Instant::now)
            .is_err());
        assert_eq!(
            exchange(&mut reader, &mut writer, ordinary).await["error"],
            "ordinary_host_publication_pending"
        );

        let published = RuntimeHostIngressRegistry::new(backend).unwrap();
        fence
            .verify_publication(&published, release, tokio::time::Instant::now)
            .unwrap();
        assert_eq!(
            exchange(&mut reader, &mut writer, ordinary).await["success"],
            true
        );
        assert_eq!(
            exchange(&mut reader, &mut writer, foreign).await["error"],
            "ordinary_host_lane_mismatch"
        );
        assert_eq!(
            exchange(&mut reader, &mut writer, reconfigure).await["error"],
            "ordinary_host_lane_mismatch"
        );
        assert!(router.lanes.get("other").is_none());

        for (action, operator_close) in [
            ("browser_session_status", false),
            ("service_remote_view_handoff_resolve", false),
            ("tab_close", true),
        ] {
            let request = serde_json::json!({
                "id": action,
                "action": action,
                "operatorClose": operator_close,
                "_agentBrowserAuthToken": "fixture-auth",
            });
            let response = exchange(&mut reader, &mut writer, &request.to_string()).await;
            assert_eq!(response["id"], action);
            assert_eq!(response["success"], false);
            assert_eq!(
                response["error"],
                "ordinary_host_shared_session_out_of_scope"
            );
        }
        let batch = serde_json::json!({
            "id": "nested",
            "action": "dependent_batch",
            "_agentBrowserAuthToken": "fixture-auth",
            "commands": [{
                "id": "resolve",
                "action": "service_remote_view_handoff_resolve",
                "handoffId": "synthetic-handoff",
            }],
        });
        let response = exchange(&mut reader, &mut writer, &batch.to_string()).await;
        assert_eq!(response["success"], true, "{response}");
        let step = &response["data"]["results"][0];
        assert_eq!(
            step["action"], "service_remote_view_handoff_resolve",
            "{response}"
        );
        assert_eq!(step["success"], false, "{response}");
        assert_eq!(
            step["error"], "ordinary_host_shared_session_out_of_scope",
            "{response}"
        );
        assert_eq!(fs::read(&shared_path).unwrap(), shared_bytes);
        assert!(router.browser_sessions.lock().unwrap().is_none());

        router.close_lane("ordinary").await;
        assert_eq!(fs::read(&sidecar).unwrap(), b"owned evidence");
        assert_eq!(
            exchange(&mut reader, &mut writer, ordinary).await["error"],
            "ordinary_host_lane_closed"
        );
        assert!(router.lanes.get("ordinary").is_none());
        assert!(router.lane("ordinary", None).await.is_err());
        writer.shutdown().await.unwrap();
        task.await.unwrap();
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[allow(
        clippy::await_holding_lock,
        reason = "serialize fixture environment changes"
    )]
    async fn managed_lane_close_preserves_pending_relay_retirement() {
        use crate::native::guarded_broker::private_receiver::{
            fence_for_profile, projection_fixture,
        };
        use std::os::{fd::AsRawFd, unix::fs::DirBuilderExt};

        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let path = std::env::temp_dir().join(format!("ab-relay-lane-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        let root = Fixture(path);
        let env = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_TASK_AUTHORITY_DIR",
        ]);
        env.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        env.set("AGENT_BROWSER_SOCKET_DIR", root.0.to_str().unwrap());
        env.set("AGENT_BROWSER_TASK_AUTHORITY_DIR", root.0.to_str().unwrap());
        let profile = root.0.join("profile");
        fs::create_dir(&profile).unwrap();

        tokio::time::timeout(Duration::from_secs(12), async {
            let session = "relay-close-fixture";
            let (server, slot) = StreamServer::start_without_client(0, session.into(), false)
                .await
                .unwrap();
            server.stop_fixture_cdp_loop().await;
            let port = server.port();
            let (client, peer) =
                projection_fixture::client(fence_for_profile(Some(&profile)).unwrap()).await;
            *slot.write().await = Some(client.clone());
            server.publish_relay_producer(&client).await;
            let publication = root.0.join(format!("stream-producers/{port}.json"));
            let old = fs::read(&publication).unwrap();

            let server = Arc::new(server);
            let dropped_server = Arc::downgrade(&server);
            let router = RuntimeHostRouter::new(
                root.0.clone(),
                session,
                Some(slot),
                Some(server),
                None,
                RuntimeHostWorkerOptions {
                    service_reconcile_interval_ms: None,
                    service_job_timeout_ms: None,
                    service_monitor_interval_ms: None,
                },
            )
            .unwrap();
            let lock = fs::File::open(publication.with_extension("lock")).unwrap();
            assert_eq!(
                unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) },
                0
            );
            router.close_lane(session).await;
            assert!(router.lanes.get(session).is_none());
            assert!(dropped_server.upgrade().is_none());
            assert_eq!(fs::read(&publication).unwrap(), old);

            let successor_name = "relay-successor-fixture";
            let config = crate::runtime_host::RuntimeLaneConfig {
                stream_port: Some(port),
                ..Default::default()
            };
            let Err(error) = router.lane(successor_name, Some(config.clone())).await else {
                panic!("managed successor admitted before cleanup");
            };
            assert!(error.contains("stream_relay_retirement_pending"));
            assert!(router.lanes.get(successor_name).is_none());
            drop(lock);

            let successor = router.lane(successor_name, Some(config)).await.unwrap();
            let server = successor.stream_server.as_ref().unwrap();
            assert_eq!(server.port(), port);
            server.stop_fixture_cdp_loop().await;
            *successor.stream_client.as_ref().unwrap().write().await = Some(client.clone());
            server.publish_relay_producer(&client).await;
            assert_ne!(fs::read(&publication).unwrap(), old);
            router.close_lane(successor_name).await;
            assert!(!publication.exists());
            peer.abort();
            let _ = peer.await;
        })
        .await
        .unwrap();
    }

    fn run_retained_owner_fixture(fixture: impl std::future::Future<Output = ()>) {
        // The fixture's JSON and SQLite state share a root on the async test
        // thread and on the production path's blocking workers.
        tokio::runtime::Builder::new_current_thread()
            .on_thread_start(super::super::service_store::share_test_service_state_home())
            .enable_all()
            .build()
            .unwrap()
            .block_on(Box::pin(fixture));
    }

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

    #[test]
    fn retained_owner_prepare_disabled_timers_keep_constructed_control_worker_alive() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_disabled_timers_keep_constructed_control_worker_alive(),
        );
    }

    async fn verify_retained_owner_prepare_disabled_timers_keep_constructed_control_worker_alive() {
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

    #[test]
    fn retained_owner_prepare_authenticated_stop_uses_same_stored_lifetime() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_authenticated_stop_uses_same_stored_lifetime(),
        );
    }

    async fn verify_retained_owner_prepare_authenticated_stop_uses_same_stored_lifetime() {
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

    #[test]
    fn retained_owner_prepare_lane_only_and_cold_inspection_do_not_construct_host() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_lane_only_and_cold_inspection_do_not_construct_host(),
        );
    }

    async fn verify_retained_owner_prepare_lane_only_and_cold_inspection_do_not_construct_host() {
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

    #[test]
    fn retained_owner_prepare_refuses_scope_config_and_generation_changes() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_refuses_scope_config_and_generation_changes(),
        );
    }

    async fn verify_retained_owner_prepare_refuses_scope_config_and_generation_changes() {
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

    #[test]
    fn retained_owner_prepare_partial_host_failure_preserves_committed_lane() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_partial_host_failure_preserves_committed_lane(),
        );
    }

    async fn verify_retained_owner_prepare_partial_host_failure_preserves_committed_lane() {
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

    #[test]
    fn retained_owner_prepare_failed_policy_load_does_not_publish_stream() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_failed_policy_load_does_not_publish_stream(),
        );
    }

    async fn verify_retained_owner_prepare_failed_policy_load_does_not_publish_stream() {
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
        // The lane validates its policy before publishing the reserved stream.
        assert!(!home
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

    #[test]
    fn retained_owner_prepare_concurrent_same_config_keeps_one_generation() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_concurrent_same_config_keeps_one_generation(),
        );
    }

    async fn verify_retained_owner_prepare_concurrent_same_config_keeps_one_generation() {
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

    #[test]
    fn retained_owner_prepare_refuses_uncommitted_bootstrap_and_launch_profile() {
        run_retained_owner_fixture(
            verify_retained_owner_prepare_refuses_uncommitted_bootstrap_and_launch_profile(),
        );
    }

    async fn verify_retained_owner_prepare_refuses_uncommitted_bootstrap_and_launch_profile() {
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

    #[test]
    fn manager_effect_policy_authenticated_production_route_uses_existing_worker_without_writes() {
        run_retained_owner_fixture(verify_manager_effect_policy_authenticated_production_route_uses_existing_worker_without_writes());
    }

    async fn verify_manager_effect_policy_authenticated_production_route_uses_existing_worker_without_writes(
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

    #[test]
    fn manager_effect_policy_disconnect_never_recovers_an_unrelated_pending_transaction() {
        run_retained_owner_fixture(
            verify_manager_effect_policy_disconnect_never_recovers_an_unrelated_pending_transaction(
            ),
        );
    }

    async fn verify_manager_effect_policy_disconnect_never_recovers_an_unrelated_pending_transaction(
    ) {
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
    async fn stream_view_status_requires_an_existing_lane() {
        let env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_RUNTIME_HOST"]);
        env.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        let home = std::env::temp_dir().join(format!("ab-s0-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let router = owner_prepare_router(&home, "fixture");
        let (client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "fixture",
            None,
            None,
            Arc::new(Notify::new()),
            Arc::new("fixture-auth".into()),
        ));
        let mut client = BufReader::new(client);
        let reserved = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let mut responses = Vec::new();
        for (session, existing, config, token) in [
            ("absent", true, None, "fixture-auth"),
            ("configured", true, Some(port), "fixture-auth"),
            ("fixture", true, None, "fixture-auth"),
            ("present", true, None, "wrong-test-token"),
            ("present", false, None, "fixture-auth"),
            ("present", true, None, "fixture-auth"),
        ] {
            let mut command = crate::runtime_host::attach_lane(
                serde_json::json!({
                    "id": "s0", "action": "stream_status",
                    "existing_only": existing, "noLaunch": existing, "_agentBrowserAuthToken": token,
                }),
                session,
            );
            if let Some(stream_port) = config {
                command = crate::runtime_host::attach_lane_config(
                    command,
                    &crate::runtime_host::RuntimeLaneConfig {
                        stream_port: Some(stream_port),
                        ..Default::default()
                    },
                );
            }
            client
                .get_mut()
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            responses.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        let lane = router.lanes.get("present").unwrap();
        lane.stream_server.as_ref().unwrap().shutdown().await;
        assert_eq!(
            router
                .terminal_stream_endpoint("present")
                .await
                .unwrap_err()
                .code(),
            "stream_shutting_down"
        );
        lane.control_plane.shutdown().await;
        assert_eq!(
            router
                .terminal_stream_endpoint("present")
                .await
                .unwrap_err()
                .code(),
            "lookup_unavailable"
        );
        let missing_lanes = ["absent", "configured"].map(|name| {
            (
                router.lanes.get(name).is_none(),
                !home.join(format!("{name}.stream")).exists(),
            )
        });
        let listener_free = std::net::TcpListener::bind(("127.0.0.1", port)).is_ok();
        drop(client);
        task.await.unwrap();
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
        assert_eq!(responses[0]["error"], "lane_absent");
        assert_eq!(responses[1]["error"], "response_invalid");
        assert_eq!(missing_lanes, [(true, true); 2]);
        assert!(listener_free);
        assert_eq!(responses[2]["error"], "stream_absent");
        assert_eq!(responses[3]["error"], "auth");
        assert_eq!(responses[4]["success"], true);
        assert_eq!(responses[5]["success"], true);
        assert!(responses[4]["data"]["port"].as_u64().is_some());
        assert_eq!(responses[4]["data"]["port"], responses[5]["data"]["port"]);
    }

    #[tokio::test]
    async fn chromiumq_refresh_refusal_reports_route_gate() {
        let home = std::env::temp_dir().join(format!("ab-refresh-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        let router = owner_prepare_router(&home, "fixture");
        let host = super::super::browser_session_host::effect_policy_fixture_host(
            Default::default(),
            Default::default(),
        );
        *router.browser_sessions.lock().unwrap() = Some(host);
        let (client, server) = tokio::io::duplex(8192);
        let task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "fixture",
            None,
            None,
            Arc::new(Notify::new()),
            Arc::new("fixture-auth".into()),
        ));
        let mut client = BufReader::new(client);
        let root = serde_json::json!({
            "id":"refresh", "action":"__chromiumq_attachment_refresh",
            "_agentBrowserAuthToken":"fixture-auth",
        });
        let mut malformed = root.clone();
        malformed[crate::runtime_host::RUNTIME_HOST_LANE_FIELD] = serde_json::json!("invalid/lane");
        let mut binding = root.clone();
        binding[crate::runtime_host::RUNTIME_HOST_LANE_FIELD] = serde_json::json!("fixture");
        binding["binding"] = serde_json::json!({
            "browser":{"id":"fixture-browser", "profileId":"fixture", "pid":1,
                "cdpEndpoint":"ws://127.0.0.1:1/devtools/browser/fixture",
                "activeSessionIds":["fixture-session"]},
            "process":{"pid":1,"startToken":"fixture-token"},
            "session_id":"fixture-session", "handoff_id":"fixture-handoff",
            "target_id":"fixture-target", "session_name":"fixture",
        });
        let mut no_launch = binding.clone();
        no_launch["noLaunch"] = serde_json::json!(true);
        let mut lane_config = binding.clone();
        lane_config[crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD] = serde_json::json!({});
        let mut auth = root.clone();
        auth["_agentBrowserAuthToken"] = serde_json::json!("incorrect-fixture-auth");
        let mut responses = Vec::new();
        for command in [root, malformed, binding, no_launch, lane_config, auth] {
            client
                .get_mut()
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            responses.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        drop(client);
        task.await.unwrap();
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
        for (response, gate) in responses.iter().zip([
            "route",
            "route",
            "binding",
            "no_launch",
            "lane_config",
            "auth",
        ]) {
            assert_eq!(response["id"], "refresh");
            assert_eq!(response["success"], false);
            assert_eq!(
                response["error"],
                format!("chromiumq_attachment_worker_unverified:{gate}")
            );
        }
    }

    #[tokio::test]
    async fn no_launch_dispatch_does_not_create_a_missing_runtime_lane() {
        let fixture = crate::test_utils::EnvGuard::new(&[
            "HOME",
            "AGENT_BROWSER_HOME",
            "AGENT_BROWSER_RUNTIME_HOST",
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        ]);
        let home = std::env::temp_dir().join(format!("ab-no-launch-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&home).unwrap();
        fixture.set("HOME", home.to_str().unwrap());
        fixture.set("AGENT_BROWSER_SOCKET_DIR", home.to_str().unwrap());
        fixture.set("AGENT_BROWSER_HOME", home.join("state").to_str().unwrap());
        fixture.set(
            "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
            home.join("supervisor").to_str().unwrap(),
        );
        fixture.set("AGENT_BROWSER_RUNTIME_HOST", "1");
        let router = owner_prepare_router(&home, "fixture");
        let (client, server) = tokio::io::duplex(8192);
        let server_task = tokio::spawn(handle_connection(
            server,
            router.clone(),
            "fixture",
            None,
            None,
            Arc::new(Notify::new()),
            Arc::new("fixture-auth".into()),
        ));
        let mut client = BufReader::new(client);
        let command = crate::runtime_host::attach_lane(
            serde_json::json!({
                "id": "no-launch-absent", "action": "tab_list", "noLaunch": true,
                "_agentBrowserAuthToken": "fixture-auth",
            }),
            "absent",
        );
        client
            .get_mut()
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(5), client.read_line(&mut line))
            .await
            .unwrap()
            .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["error"], "no_launch_session_absent", "{response}");
        assert!(router.lanes.get("absent").is_none());
        assert!(!home.join("absent.stream").exists());
        drop(client);
        server_task.await.unwrap();
        router.shutdown().await;
        fs::remove_dir_all(home).unwrap();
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
                service_job_timeout_ms: None,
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

        let (entered, entered_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = tokio::sync::oneshot::channel();
        crate::test_utils::COMMAND_GATE.with(|slot| {
            assert!(slot
                .replace(Some(crate::test_utils::CommandGate {
                    entered,
                    release: release_rx,
                }))
                .is_none());
        });
        let command = serde_json::json!({
            "id": "pending-command",
            "action": "dependent_batch",
            "bail": true,
            "commands": [
                {"id": "step-1", "action": "__test_wait_for_release"}
            ],
            "_agentBrowserAuthToken": "fixture-auth"
        });
        let mut encoded = serde_json::to_vec(&command).unwrap();
        encoded.push(b'\n');
        client.write_all(&encoded).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), entered_rx)
            .await
            .expect("the command must enter dispatch before the client closes")
            .unwrap();
        drop(client);

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("client EOF must release its connection before the command finishes")
            .unwrap();

        let repository = LockedServiceStateRepository::default_json().unwrap();
        let running = repository.load_snapshot().unwrap();
        assert_eq!(
            running.jobs["pending-command"].state,
            super::super::service_model::JobState::Running
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), router.shutdown())
            .await
            .expect("the released command must finish during shutdown");
        let snapshot = repository.load_snapshot().unwrap();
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
