use crate::native::remote_view::open::chromiumq::recovery::WorkerGate;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::process_identity::{RecordedProcessIdentity, VerifiedProcessTermination};

#[cfg(unix)]
use std::os::unix::net::UnixStream;

const DAEMON_AUTH_TOKEN_ENV: &str = "AGENT_BROWSER_DAEMON_AUTH_TOKEN";
const DAEMON_AUTH_FIELD: &str = "_agentBrowserAuthToken";
pub(crate) const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(60);
const DAEMON_START_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Read-only recovery entry when a stale runtime has no browser to transfer.
/// The preserve transaction, not local browser absence, decides later effects.
pub(crate) const RUNTIME_HANDOFF_RECOVERY_COMMAND: &str =
    "agent-browser install workstation --dry-run --runtime-replacement-policy preserve --json";

pub(crate) fn runtime_handoff_recovery_command() -> Option<&'static str> {
    cfg!(target_os = "linux").then_some(RUNTIME_HANDOFF_RECOVERY_COMMAND)
}

#[derive(Serialize)]
#[allow(dead_code)]
pub struct Request {
    pub id: String,
    pub action: String,
    #[serde(flatten)]
    pub extra: Value,
}

#[derive(Deserialize, Serialize, Default)]
pub struct Response {
    pub success: bool,
    pub data: Option<Value>,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// Daemon correlation and recourse must survive socket decoding for MCP clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Value>,
    #[serde(
        default,
        rename = "terminalOutcome",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_outcome: Option<Value>,
}

#[allow(dead_code)]
pub enum Connection {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

impl Read for Connection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.read(buf),
            Connection::Tcp(s) => s.read(buf),
        }
    }
}

impl Write for Connection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.write(buf),
            Connection::Tcp(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.flush(),
            Connection::Tcp(s) => s.flush(),
        }
    }
}

impl Connection {
    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_read_timeout(dur),
            Connection::Tcp(s) => s.set_read_timeout(dur),
        }
    }

    pub fn set_write_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Connection::Unix(s) => s.set_write_timeout(dur),
            Connection::Tcp(s) => s.set_write_timeout(dur),
        }
    }
}

/// Get the base directory for socket/pid files.
/// Priority: explicit socket override > selected runtime host ingress >
/// XDG_RUNTIME_DIR > ~/.agent-browser > tmpdir.
pub fn get_socket_dir() -> PathBuf {
    // 1. Explicit override (ignore empty string)
    if let Ok(dir) = env::var("AGENT_BROWSER_SOCKET_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }

    // 2. Transactionally selected runtime host. Candidate observation uses
    // the explicit override above and therefore cannot route through itself.
    if crate::runtime_host::admission_enabled() {
        if let Some(dir) = crate::runtime_host_ingress::selected_socket_dir() {
            return dir;
        }
    }

    // 3. XDG_RUNTIME_DIR (Linux standard, ignore empty string)
    if let Ok(runtime_dir) = env::var("XDG_RUNTIME_DIR") {
        if !runtime_dir.is_empty() {
            return PathBuf::from(runtime_dir).join("agent-browser");
        }
    }

    // 4. Home directory fallback (like Docker Desktop's ~/.docker/run/)
    if let Some(home) = dirs::home_dir() {
        return home.join(".agent-browser");
    }

    // 5. Last resort: temp dir
    env::temp_dir().join("agent-browser")
}

#[cfg(unix)]
pub(crate) fn get_socket_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.sock",
        crate::runtime_host::endpoint_key(session)
    ))
}

pub(crate) fn get_pid_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.pid",
        crate::runtime_host::endpoint_key(session)
    ))
}

fn get_version_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.version",
        crate::runtime_host::endpoint_key(session)
    ))
}

pub(crate) fn get_executable_sha_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.sha256",
        crate::runtime_host::endpoint_key(session)
    ))
}

fn get_auth_token_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.token",
        crate::runtime_host::endpoint_key(session)
    ))
}

fn get_daemon_identity_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.identity.json",
        crate::runtime_host::endpoint_key(session)
    ))
}

fn set_private_file_permissions(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn set_private_dir_permissions(path: &std::path::Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn ensure_socket_dir_exists() -> Result<PathBuf, String> {
    let socket_dir = get_socket_dir();
    if !socket_dir.exists() {
        fs::create_dir_all(&socket_dir)
            .map_err(|e| format!("Failed to create socket directory: {}", e))?;
    }
    set_private_dir_permissions(&socket_dir)
        .map_err(|e| format!("Failed to secure socket directory: {}", e))?;
    Ok(socket_dir)
}

pub(crate) fn generate_daemon_auth_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes)
        .map_err(|e| format!("Failed to generate auth token: {}", e))?;
    Ok(hex::encode(bytes))
}

pub(crate) fn write_daemon_auth_token(session: &str, token: &str) -> Result<(), String> {
    // Direct supervisor startup bypasses ensure_daemon, including after reboot
    // has removed the volatile socket directory. Secure it before writing auth.
    ensure_socket_dir_exists()?;
    let path = get_auth_token_path(session);
    fs::write(&path, token).map_err(|e| format!("Failed to write daemon auth token: {}", e))?;
    set_private_file_permissions(&path)
        .map_err(|e| format!("Failed to secure daemon auth token: {}", e))
}

pub fn write_daemon_process_identity(
    session: &str,
    identity: &RecordedProcessIdentity,
) -> Result<(), String> {
    let path = get_daemon_identity_path(session);
    let bytes = serde_json::to_vec(identity)
        .map_err(|error| format!("Failed to encode daemon process identity: {error}"))?;
    fs::write(&path, bytes)
        .map_err(|error| format!("Failed to write daemon process identity: {error}"))?;
    set_private_file_permissions(&path)
        .map_err(|error| format!("Failed to secure daemon process identity: {error}"))
}

pub(crate) enum DaemonIdentityReadError {
    Missing(String),
    Unavailable(String),
}

pub(crate) fn read_daemon_process_identity(
    session: &str,
) -> Result<RecordedProcessIdentity, DaemonIdentityReadError> {
    read_daemon_process_identity_at(&get_daemon_identity_path(session))
}

pub(crate) fn read_daemon_process_identity_at(
    path: &Path,
) -> Result<RecordedProcessIdentity, DaemonIdentityReadError> {
    let bytes = fs::read(path).map_err(|error| {
        let message = format!("daemon process identity is unavailable: {error}");
        if error.kind() == std::io::ErrorKind::NotFound
            && fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            DaemonIdentityReadError::Missing(message)
        } else {
            DaemonIdentityReadError::Unavailable(message)
        }
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        DaemonIdentityReadError::Unavailable(format!("daemon process identity is invalid: {error}"))
    })
}

pub fn load_daemon_process_identity(session: &str) -> Result<RecordedProcessIdentity, String> {
    read_daemon_process_identity(session).map_err(|error| match error {
        DaemonIdentityReadError::Missing(message)
        | DaemonIdentityReadError::Unavailable(message) => message,
    })
}

fn load_daemon_auth_token(session: &str) -> Result<String, String> {
    let path = get_auth_token_path(session);
    fs::read_to_string(&path)
        .map(|s| s.trim().to_string())
        .map_err(|e| format!("Failed to read daemon auth token: {}", e))
}

pub(crate) fn attach_daemon_auth_token(cmd: &Value, session: &str) -> Result<Value, String> {
    let token = load_daemon_auth_token(session)?;
    let mut authenticated = crate::runtime_host::attach_lane(cmd.clone(), session);
    if let Some(config) = cached_runtime_lane_config(session) {
        authenticated = crate::runtime_host::attach_lane_config(authenticated, &config);
    }
    with_daemon_auth_token(authenticated, token)
}

fn with_daemon_auth_token(mut authenticated: Value, token: String) -> Result<Value, String> {
    let obj = authenticated
        .as_object_mut()
        .ok_or("Command payload must be a JSON object")?;
    obj.insert(DAEMON_AUTH_FIELD.to_string(), Value::String(token));
    Ok(authenticated)
}

fn cleanup_endpoint_control_files(session: &str) {
    let pid_path = get_pid_path(session);
    let _ = fs::remove_file(&pid_path);
    let version_path = get_version_path(session);
    let _ = fs::remove_file(&version_path);
    let executable_sha_path = get_executable_sha_path(session);
    let _ = fs::remove_file(&executable_sha_path);
    let token_path = get_auth_token_path(session);
    let _ = fs::remove_file(&token_path);
    let identity_path = get_daemon_identity_path(session);
    let _ = fs::remove_file(&identity_path);
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let _ = fs::remove_file(&socket_path);
    }

    #[cfg(windows)]
    {
        let port_path = get_port_path(session);
        let _ = fs::remove_file(&port_path);
    }
}

/// Clean up stale metadata owned by a logical session.
///
/// Under runtime-host admission, named sessions are lanes. Their lifecycle
/// must never delete the shared host's identity, authentication, executable,
/// or socket records.
pub fn cleanup_stale_files(session: &str) {
    let stream_path = get_socket_dir().join(format!("{}.stream", session));
    let _ = fs::remove_file(&stream_path);

    if crate::runtime_host::admission_enabled()
        && session != crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY
    {
        return;
    }
    cleanup_endpoint_control_files(session);
}

fn prepare_unreachable_endpoint_for_launch(session: &str) -> Result<(), String> {
    if !crate::runtime_host::admission_enabled() {
        cleanup_stale_files(session);
        return Ok(());
    }

    let identity_path = get_daemon_identity_path(session);
    if identity_path.is_file() {
        let identity = load_daemon_process_identity(session)?;
        if VerifiedProcessTermination::open(&identity)?.is_some() {
            return Err(format!(
                "Runtime host process {} is still live but its endpoint is unreachable; preserving shared host metadata and refusing a duplicate host",
                identity.pid
            ));
        }
        cleanup_endpoint_control_files(crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY);
        cleanup_stale_files(session);
        return Ok(());
    }

    let endpoint = crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY;
    let socket_dir = get_socket_dir();
    let incomplete_control_metadata = ["pid", "version", "sha256", "token"]
        .iter()
        .any(|suffix| socket_dir.join(format!("{endpoint}.{suffix}")).exists());
    #[cfg(unix)]
    let incomplete_control_metadata =
        incomplete_control_metadata || socket_dir.join(format!("{endpoint}.sock")).exists();
    #[cfg(windows)]
    let incomplete_control_metadata =
        incomplete_control_metadata || socket_dir.join(format!("{endpoint}.port")).exists();
    if incomplete_control_metadata {
        return Err(
            "Runtime host endpoint metadata is incomplete; preserving evidence and refusing a duplicate host"
                .to_string(),
        );
    }

    cleanup_stale_files(session);
    Ok(())
}

#[cfg(windows)]
fn get_port_path(session: &str) -> PathBuf {
    get_socket_dir().join(format!(
        "{}.port",
        crate::runtime_host::endpoint_key(session)
    ))
}

#[cfg(windows)]
pub fn get_port_for_session(session: &str) -> u16 {
    let mut hash: i32 = 0;
    for c in session.chars() {
        hash = ((hash << 5).wrapping_sub(hash)).wrapping_add(c as i32);
    }
    // Correct logic: first take absolute modulo, then cast to u16
    // Using unsigned_abs() to safely handle i32::MIN
    49152 + ((hash.unsigned_abs() as u32 % 16383) as u16)
}

/// Read the actual daemon port from the `.port` file written by the daemon.
/// Falls back to the hash-derived port if the file does not exist or is
/// unreadable (e.g. daemon has not started yet).
#[cfg(windows)]
pub fn resolve_port(session: &str) -> u16 {
    let port_path = get_port_path(session);
    fs::read_to_string(&port_path)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or_else(|| get_port_for_session(session))
}

pub fn daemon_ready(session: &str) -> bool {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path).is_ok()
    }
    #[cfg(windows)]
    {
        let port = resolve_port(session);
        TcpStream::connect_timeout(
            &format!("127.0.0.1:{}", port).parse().unwrap(),
            Duration::from_millis(50),
        )
        .is_ok()
    }
}

/// Probe a named route through the transactionally selected runtime-host
/// ingress even while normal lane admission is temporarily drained.
///
/// Upgrade census runs with host admission disabled so no new work enters the
/// old generation. That must not make a reachable selected single host look
/// like an unreachable legacy per-session daemon.
pub(crate) fn daemon_ready_through_selected_ingress(session: &str) -> bool {
    let Some(socket_dir) = crate::runtime_host_ingress::selected_socket_dir() else {
        return daemon_ready(session);
    };

    #[cfg(unix)]
    {
        UnixStream::connect(socket_dir.join(format!(
            "{}.sock",
            crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY
        )))
        .is_ok()
    }
    #[cfg(windows)]
    {
        let port_path = socket_dir.join(format!(
            "{}.port",
            crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY
        ));
        fs::read_to_string(port_path)
            .ok()
            .and_then(|port| port.trim().parse::<u16>().ok())
            .and_then(|port| format!("127.0.0.1:{port}").parse().ok())
            .is_some_and(|address| {
                TcpStream::connect_timeout(&address, Duration::from_millis(50)).is_ok()
            })
    }
}

pub(crate) fn daemon_startup_ready(session: &str) -> bool {
    daemon_ready(session)
        && (!crate::runtime_host::admission_enabled()
            || get_socket_dir().join(format!("{session}.stream")).is_file())
}

/// Result of ensure_daemon indicating whether a new daemon was started
pub struct DaemonResult {
    /// True if we connected to an existing daemon, false if we started a new one
    pub already_running: bool,
}

fn reachable_daemon_result(session: &str) -> DaemonResult {
    let lane_exists = get_socket_dir().join(format!("{session}.stream")).is_file();
    DaemonResult {
        already_running: !crate::runtime_host::admission_enabled() || lane_exists,
    }
}

/// Options forwarded to the daemon process as environment variables.
/// Note: `confirm_interactive` is intentionally absent -- it is a CLI-side
/// UX concern (prompting the user on stdin) and not a daemon configuration.
/// The daemon only needs `confirm_actions` to gate action categories.
pub struct DaemonOptions<'a> {
    pub no_launch: bool,
    pub headed: bool,
    pub debug: bool,
    pub leave_open: bool,
    pub executable_path: Option<&'a str>,
    pub executable_path_source: Option<&'a str>,
    pub extensions: &'a [String],
    pub args: Option<&'a str>,
    pub user_agent: Option<&'a str>,
    pub runtime_profile: Option<&'a str>,
    pub proxy: Option<&'a str>,
    pub proxy_bypass: Option<&'a str>,
    pub proxy_username: Option<&'a str>,
    pub proxy_password: Option<&'a str>,
    pub ignore_https_errors: bool,
    pub allow_file_access: bool,
    pub profile: Option<&'a str>,
    pub state: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub device: Option<&'a str>,
    pub session_name: Option<&'a str>,
    pub download_path: Option<&'a str>,
    pub allowed_domains: Option<&'a [String]>,
    pub action_policy: Option<&'a str>,
    pub confirm_actions: Option<&'a str>,
    pub engine: Option<&'a str>,
    pub use_real_keychain: bool,
    pub keychain_password: Option<&'a str>,
    pub auto_connect: bool,
    pub idle_timeout: Option<&'a str>,
    pub service_reconcile_interval_ms: Option<u64>,
    pub service_job_timeout_ms: Option<u64>,
    pub service_monitor_interval_ms: Option<u64>,
    pub service_recovery_retry_budget: u64,
    pub service_recovery_base_backoff_ms: u64,
    pub service_recovery_max_backoff_ms: u64,
    pub service_recovery_retry_budget_source: &'a str,
    pub service_recovery_base_backoff_ms_source: &'a str,
    pub service_recovery_max_backoff_ms_source: &'a str,
    pub default_timeout: Option<u64>,
    pub cdp: Option<&'a str>,
    pub runtime_attach_managed: bool,
    pub no_auto_dialog: bool,
    /// Permit only `handoff prepare` to reach an authenticated daemon whose
    /// executable metadata differs from the current client.
    pub allow_stale_daemon_handoff: bool,
}

impl<'a> DaemonOptions<'a> {
    /// Shared CLI/MCP configuration projection. Callers supply observed attachment
    /// and parsed credentials separately so transport setup does not invent them.
    pub(crate) fn from_flags(flags: &'a crate::flags::Flags) -> Self {
        Self {
            no_launch: false,
            headed: flags.headed,
            debug: flags.debug,
            leave_open: flags.leave_open,
            executable_path: flags.executable_path.as_deref(),
            executable_path_source: flags.executable_path_source.as_deref(),
            extensions: &flags.extensions,
            args: flags.args.as_deref(),
            user_agent: flags.user_agent.as_deref(),
            runtime_profile: flags.runtime_profile.as_deref(),
            proxy: flags.proxy.as_deref(),
            proxy_bypass: flags.proxy_bypass.as_deref(),
            proxy_username: None,
            proxy_password: None,
            ignore_https_errors: flags.ignore_https_errors,
            allow_file_access: flags.allow_file_access,
            profile: flags.profile.as_deref(),
            state: flags.state.as_deref(),
            provider: flags.provider.as_deref(),
            device: flags.device.as_deref(),
            session_name: flags.session_name.as_deref(),
            download_path: flags.download_path.as_deref(),
            allowed_domains: flags.allowed_domains.as_deref(),
            action_policy: flags.action_policy.as_deref(),
            confirm_actions: flags.confirm_actions.as_deref(),
            engine: flags.engine.as_deref(),
            use_real_keychain: false,
            keychain_password: None,
            auto_connect: flags.auto_connect,
            idle_timeout: flags.idle_timeout.as_deref(),
            service_reconcile_interval_ms: flags.service_reconcile_interval_ms,
            service_job_timeout_ms: flags.service_job_timeout_ms,
            service_monitor_interval_ms: flags.service_monitor_interval_ms,
            service_recovery_retry_budget: flags.service_recovery_retry_budget,
            service_recovery_base_backoff_ms: flags.service_recovery_base_backoff_ms,
            service_recovery_max_backoff_ms: flags.service_recovery_max_backoff_ms,
            service_recovery_retry_budget_source: flags
                .service_recovery_retry_budget_source
                .as_str(),
            service_recovery_base_backoff_ms_source: flags
                .service_recovery_base_backoff_ms_source
                .as_str(),
            service_recovery_max_backoff_ms_source: flags
                .service_recovery_max_backoff_ms_source
                .as_str(),
            default_timeout: flags.default_timeout,
            cdp: flags.cdp.as_deref(),
            runtime_attach_managed: false,
            no_auto_dialog: flags.no_auto_dialog,
            allow_stale_daemon_handoff: false,
        }
    }
}

fn runtime_lane_configs() -> &'static Mutex<BTreeMap<String, crate::runtime_host::RuntimeLaneConfig>>
{
    static CONFIGS: OnceLock<Mutex<BTreeMap<String, crate::runtime_host::RuntimeLaneConfig>>> =
        OnceLock::new();
    CONFIGS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn cache_runtime_lane_config(session: &str, opts: &DaemonOptions<'_>) {
    if !crate::runtime_host::admission_enabled() {
        return;
    }
    let stream_port = env::var("AGENT_BROWSER_STREAM_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port > 0);
    let config = crate::runtime_host::RuntimeLaneConfig {
        runtime_profile: opts.runtime_profile.map(str::to_string),
        profile: opts.profile.map(str::to_string),
        session_name: opts.session_name.map(str::to_string),
        allowed_domains: opts.allowed_domains.map(|domains| domains.join(",")),
        action_policy: opts.action_policy.map(str::to_string),
        confirm_actions: opts.confirm_actions.map(str::to_string),
        no_auto_dialog: opts.no_auto_dialog,
        engine: opts.engine.map(str::to_string),
        default_timeout_ms: opts.default_timeout,
        stream_port,
        service_reconcile_interval_ms: opts.service_reconcile_interval_ms,
        service_job_timeout_ms: opts.service_job_timeout_ms,
        service_monitor_interval_ms: opts.service_monitor_interval_ms,
        recovery_retry_budget: opts.service_recovery_retry_budget,
        recovery_base_backoff_ms: opts.service_recovery_base_backoff_ms,
        recovery_max_backoff_ms: opts.service_recovery_max_backoff_ms,
        recovery_retry_budget_source: opts.service_recovery_retry_budget_source.to_string(),
        recovery_base_backoff_ms_source: opts.service_recovery_base_backoff_ms_source.to_string(),
        recovery_max_backoff_ms_source: opts.service_recovery_max_backoff_ms_source.to_string(),
    };
    if let Ok(mut configs) = runtime_lane_configs().lock() {
        configs.insert(session.to_string(), config);
    }
}

fn cached_runtime_lane_config(session: &str) -> Option<crate::runtime_host::RuntimeLaneConfig> {
    runtime_lane_configs().lock().ok()?.get(session).cloned()
}

pub(crate) fn register_runtime_lane_config(
    session: &str,
    config: crate::runtime_host::RuntimeLaneConfig,
) {
    if let Ok(mut configs) = runtime_lane_configs().lock() {
        configs.insert(session.to_string(), config);
    }
}

fn apply_runtime_host_env(cmd: &mut Command, session: &str, opts: &DaemonOptions) {
    cmd.env(crate::runtime_host::RUNTIME_HOST_PROCESS_ENV, "1")
        .env(crate::runtime_host::RUNTIME_HOST_ENV, "1")
        .env("AGENT_BROWSER_SOCKET_DIR", get_socket_dir())
        .env("AGENT_BROWSER_SESSION", session);

    if opts.headed {
        cmd.env("AGENT_BROWSER_HEADED", "1");
    }
    if opts.debug {
        cmd.env("AGENT_BROWSER_DEBUG", "1");
    }
    if opts.leave_open {
        cmd.env("AGENT_BROWSER_LEAVE_OPEN", "1");
    }
    if let Some(path) = opts.executable_path {
        cmd.env("AGENT_BROWSER_EXECUTABLE_PATH", path);
    }
    if let Some(source) = opts.executable_path_source {
        cmd.env("AGENT_BROWSER_EXECUTABLE_PATH_SOURCE", source);
    }
    if !opts.extensions.is_empty() {
        cmd.env("AGENT_BROWSER_EXTENSIONS", opts.extensions.join(","));
    }
    if let Some(a) = opts.args {
        cmd.env("AGENT_BROWSER_ARGS", a);
    }
    if let Some(ua) = opts.user_agent {
        cmd.env("AGENT_BROWSER_USER_AGENT", ua);
    }
    if let Some(runtime_profile) = opts.runtime_profile {
        cmd.env("AGENT_BROWSER_RUNTIME_PROFILE", runtime_profile);
    }
    if let Some(p) = opts.proxy {
        cmd.env("AGENT_BROWSER_PROXY", p);
    }
    if let Some(pb) = opts.proxy_bypass {
        cmd.env("AGENT_BROWSER_PROXY_BYPASS", pb);
    }
    if let Some(pu) = opts.proxy_username {
        cmd.env("AGENT_BROWSER_PROXY_USERNAME", pu);
    }
    if let Some(pp) = opts.proxy_password {
        cmd.env("AGENT_BROWSER_PROXY_PASSWORD", pp);
    }
    if opts.ignore_https_errors {
        cmd.env("AGENT_BROWSER_IGNORE_HTTPS_ERRORS", "1");
    }
    if opts.allow_file_access {
        cmd.env("AGENT_BROWSER_ALLOW_FILE_ACCESS", "1");
    }
    if let Some(prof) = opts.profile {
        cmd.env("AGENT_BROWSER_PROFILE", prof);
    }
    if let Some(st) = opts.state {
        cmd.env("AGENT_BROWSER_STATE", st);
    }
    if let Some(p) = opts.provider {
        cmd.env("AGENT_BROWSER_PROVIDER", p);
    }
    if let Some(d) = opts.device {
        cmd.env("AGENT_BROWSER_IOS_DEVICE", d);
    }
    if let Some(sn) = opts.session_name {
        cmd.env("AGENT_BROWSER_SESSION_NAME", sn);
    }
    if let Some(dp) = opts.download_path {
        cmd.env("AGENT_BROWSER_DOWNLOAD_PATH", dp);
    }
    if let Some(ad) = opts.allowed_domains {
        cmd.env("AGENT_BROWSER_ALLOWED_DOMAINS", ad.join(","));
    }
    if let Some(ap) = opts.action_policy {
        cmd.env("AGENT_BROWSER_ACTION_POLICY", ap);
    }
    if let Some(ca) = opts.confirm_actions {
        cmd.env("AGENT_BROWSER_CONFIRM_ACTIONS", ca);
    }
    if let Some(engine) = opts.engine {
        cmd.env("AGENT_BROWSER_ENGINE", engine);
    }
    if opts.use_real_keychain {
        cmd.env("AGENT_BROWSER_USE_REAL_KEYCHAIN", "1");
    }
    if let Some(password) = opts.keychain_password {
        cmd.env("AGENT_BROWSER_KEYCHAIN_PASSWORD", password);
    }
    if opts.auto_connect {
        cmd.env("AGENT_BROWSER_AUTO_CONNECT", "1");
    }
    if let Some(idle) = opts.idle_timeout {
        cmd.env("AGENT_BROWSER_IDLE_TIMEOUT_MS", idle);
    }
    if let Some(ms) = opts.service_reconcile_interval_ms {
        cmd.env(
            "AGENT_BROWSER_SERVICE_RECONCILE_INTERVAL_MS",
            ms.to_string(),
        );
    }
    if let Some(ms) = opts.service_job_timeout_ms {
        cmd.env("AGENT_BROWSER_SERVICE_JOB_TIMEOUT_MS", ms.to_string());
    }
    if let Some(ms) = opts.service_monitor_interval_ms {
        cmd.env("AGENT_BROWSER_SERVICE_MONITOR_INTERVAL_MS", ms.to_string());
    }
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_RETRY_BUDGET",
        opts.service_recovery_retry_budget.to_string(),
    );
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_BASE_BACKOFF_MS",
        opts.service_recovery_base_backoff_ms.to_string(),
    );
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_MAX_BACKOFF_MS",
        opts.service_recovery_max_backoff_ms.to_string(),
    );
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_RETRY_BUDGET_SOURCE",
        opts.service_recovery_retry_budget_source,
    );
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_BASE_BACKOFF_MS_SOURCE",
        opts.service_recovery_base_backoff_ms_source,
    );
    cmd.env(
        "AGENT_BROWSER_SERVICE_RECOVERY_MAX_BACKOFF_MS_SOURCE",
        opts.service_recovery_max_backoff_ms_source,
    );
    if let Some(timeout) = opts.default_timeout {
        cmd.env("AGENT_BROWSER_DEFAULT_TIMEOUT", timeout.to_string());
    }
    if let Some(cdp) = opts.cdp {
        cmd.env("AGENT_BROWSER_CDP", cdp);
    }
    if opts.runtime_attach_managed {
        cmd.env("AGENT_BROWSER_RUNTIME_ATTACH_MANAGED", "1");
    }
    if opts.no_auto_dialog {
        cmd.env("AGENT_BROWSER_NO_AUTO_DIALOG", "1");
    }

    for key in [
        "AGENT_BROWSER_REMOTE_VIEW_PROVIDER",
        "AGENT_BROWSER_REMOTE_VIEW_URL",
        "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
        "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
        "AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID",
        "AGENT_BROWSER_GUACAMOLE_CONNECTION_ID",
        "AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME",
        "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
        "AGENT_BROWSER_REMOTE_HEADED_DISPLAY",
    ] {
        if let Ok(value) = env::var(key) {
            if !value.is_empty() {
                cmd.env(key, value);
            }
        }
    }
}

/// Check if the running daemon's version matches this CLI binary.
/// Returns false when the version file is missing — an unversioned daemon
/// is most likely a stale leftover from before version tracking was added
/// (or from the Node.js era), and silently reusing it is the exact bug
/// this check exists to prevent. The one-time cost of an unnecessary
/// restart on the first upgrade is preferable to silent failures.
fn daemon_version_matches(session: &str) -> bool {
    let version_path = get_version_path(session);
    match fs::read_to_string(&version_path) {
        Ok(v) => v.trim() == env!("CARGO_PKG_VERSION"),
        Err(_) => false,
    }
}

fn file_sha256(path: &Path) -> Result<String, String> {
    // Keep executable proof within connection deadlines even for large debug
    // binaries, without allocating a buffer the size of the executable.
    let read_error = |error| format!("Failed to read {}: {error}", path.display());
    let mut file = fs::File::open(path).map_err(read_error)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = [0; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => return Ok(hex::encode(digest.finish().as_ref())),
            Ok(count) => digest.update(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(read_error(error)),
        }
    }
}

fn current_executable_sha256() -> Result<String, String> {
    let path =
        env::current_exe().map_err(|e| format!("Failed to resolve current executable: {}", e))?;
    file_sha256(&path)
}

#[cfg(target_os = "linux")]
fn daemon_process_uses_executable(
    pid_path: &Path,
    current_executable: &Path,
    proc_root: &Path,
) -> Option<bool> {
    use std::os::unix::fs::MetadataExt;

    let pid = fs::read_to_string(pid_path).ok()?;
    let pid = pid.trim().parse::<u32>().ok()?;
    if pid == 0 {
        return None;
    }
    let current_metadata = fs::metadata(current_executable).ok()?;
    let daemon_metadata = fs::metadata(proc_root.join(pid.to_string()).join("exe")).ok()?;
    Some(
        current_metadata.dev() == daemon_metadata.dev()
            && current_metadata.ino() == daemon_metadata.ino(),
    )
}

#[cfg(target_os = "linux")]
fn running_daemon_uses_current_executable(session: &str) -> Option<bool> {
    let current_executable = env::current_exe().ok()?;
    daemon_process_uses_executable(
        &get_pid_path(session),
        &current_executable,
        Path::new("/proc"),
    )
}

#[cfg(not(target_os = "linux"))]
fn running_daemon_uses_current_executable(_session: &str) -> Option<bool> {
    None
}

fn allow_legacy_daemon_sha_reuse() -> bool {
    matches!(
        env::var("AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE")
            .unwrap_or_default()
            .as_str(),
        "1" | "true" | "TRUE" | "yes" | "YES"
    )
}

fn runtime_host_pid(session: &str) -> Option<u32> {
    fs::read_to_string(get_pid_path(session))
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid != 0)
}

fn daemon_executable_sha_matches(session: &str, expected_sha256: &str) -> bool {
    let shared = crate::runtime_host::admission_enabled();
    if shared {
        if let Some(generation) = crate::runtime_host::read_manifest_generation(
            &get_socket_dir(),
            runtime_host_pid(session),
        ) {
            return generation == expected_sha256;
        }
    }
    let sha_path = get_executable_sha_path(session);
    match fs::read_to_string(&sha_path) {
        Ok(value) => {
            let value = value.trim();
            value == expected_sha256
                || (!shared && daemon_executable_sha_pending_within_grace(&sha_path, value))
        }
        Err(_) => !shared && allow_legacy_daemon_sha_reuse(),
    }
}

fn daemon_executable_sha_pending_within_grace(path: &Path, value: &str) -> bool {
    if value != "pending" {
        return false;
    }
    fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|elapsed| elapsed < Duration::from_secs(60))
}

fn daemon_auth_token_available(session: &str) -> bool {
    load_daemon_auth_token(session)
        .map(|token| !token.is_empty())
        .unwrap_or(false)
}

struct DaemonStartupLock {
    path: PathBuf,
    token: String,
}

impl Drop for DaemonStartupLock {
    fn drop(&mut self) {
        if fs::read_to_string(&self.path)
            .ok()
            .is_some_and(|value| value.trim() == self.token)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn acquire_runtime_host_startup_lock(session: &str) -> Result<Option<DaemonStartupLock>, String> {
    if !crate::runtime_host::admission_enabled() {
        return Ok(None);
    }
    let socket_dir = ensure_socket_dir_exists()?;
    let path = socket_dir.join(format!(
        "{}.startup.lock",
        crate::runtime_host::endpoint_key(session)
    ));
    let started = Instant::now();
    let token = format!(
        "{}:{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(token.as_bytes()) {
                    let _ = fs::remove_file(&path);
                    return Err(format!(
                        "Failed to write runtime-host startup lock: {error}"
                    ));
                }
                if let Err(error) = set_private_file_permissions(&path) {
                    let _ = fs::remove_file(&path);
                    return Err(format!(
                        "Failed to secure runtime-host startup lock: {error}"
                    ));
                }
                return Ok(Some(DaemonStartupLock { path, token }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .ok()
                    .and_then(|modified| modified.elapsed().ok())
                    .is_some_and(|elapsed| elapsed > Duration::from_secs(30));
                if stale {
                    let _ = fs::remove_file(&path);
                    continue;
                }
                if started.elapsed() >= DAEMON_START_TIMEOUT {
                    return Err("Timed out waiting for runtime-host startup admission".to_string());
                }
                thread::sleep(DAEMON_START_POLL_INTERVAL);
            }
            Err(error) => {
                return Err(format!(
                    "Failed to acquire runtime-host startup lock: {error}"
                ));
            }
        }
    }
}

fn require_runtime_host_admission_for_launch() -> Result<(), String> {
    if crate::runtime_host::admission_enabled() {
        return Ok(());
    }
    Err(
        "runtime_host_admission_required: new legacy per-session daemon creation is retired; run `agent-browser install workstation --apply --json` to select the single runtime host"
            .to_string(),
    )
}

fn unsafe_claim_any_allows_daemon_reuse(auth_token_available: bool) -> bool {
    auth_token_available
        && matches!(
            crate::native::service_lease_mode::profile_lease_mode_from_env(),
            Ok(crate::native::service_lease_mode::ProfileLeaseMode::UnsafeClaimAny)
        )
}

/// Give a retained host a bounded opportunity to finish publishing its endpoint.
/// A supervisor restart may expose metadata before the socket and token are ready.
fn wait_for_runtime_host_publication(session: &str, timeout: Duration) {
    if !crate::runtime_host::admission_enabled() {
        return;
    }
    let endpoint = crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY;
    let socket_dir = get_socket_dir();
    if !["pid", "version", "sha256", "token", "identity.json"]
        .iter()
        .any(|suffix| socket_dir.join(format!("{endpoint}.{suffix}")).exists())
    {
        return;
    }
    let started = Instant::now();
    while started.elapsed() < timeout {
        if daemon_ready(session) && daemon_auth_token_available(session) {
            break;
        }
        thread::sleep(DAEMON_START_POLL_INTERVAL);
    }
}

pub(crate) const NO_LAUNCH_SESSION_ABSENT: &str = "no_launch_session_absent";

pub(crate) const REGISTERED_ADOPTION_HOST_FIELD: &str = "_adoptExistingHost";

pub(crate) const REGISTERED_ADOPTION_STARTUP_ENV: &str =
    "AGENT_BROWSER_REGISTERED_ADOPTION_STARTUP";

/// Select a reachable shared host, or start a host only after verifying the
/// orphan and the prior process. The shared host checks its own lane registry.
pub(crate) fn prepare_daemon_for_adoption(
    session: &str,
    options: &DaemonOptions,
) -> Result<Option<String>, String> {
    if !crate::validation::is_valid_session_name(session) {
        return Err(crate::validation::session_name_error(session));
    }
    require_runtime_host_admission_for_launch()?;
    let _lock = acquire_runtime_host_startup_lock(session)?;
    if daemon_ready(session) {
        cache_runtime_lane_config(session, options);
        return Ok(None);
    }
    let _takeover_lock = if cfg!(target_os = "linux") && crate::runtime_host::admission_enabled() {
        Some(crate::runtime_host_supervisor_takeover::acquire_client_autospawn_lock()?)
    } else {
        None
    };
    let prior_daemon_exited = match read_daemon_process_identity(session) {
        Ok(identity) => {
            if crate::process_identity::recorded_process_is_running(&identity)? {
                return Err("runtime_adopt_daemon_present".into());
            }
            true
        }
        Err(DaemonIdentityReadError::Missing(_)) if !get_pid_path(session).exists() => false,
        Err(_) => return Err("runtime_adopt_daemon_identity_unavailable".into()),
    };
    crate::native::action_runtime::runtime::preflight_registered_orphan(
        session,
        prior_daemon_exited,
    )?;
    let nonce = format!(
        "{}:{}",
        if prior_daemon_exited {
            "exited"
        } else {
            "absent"
        },
        uuid::Uuid::new_v4()
    );
    cache_runtime_lane_config(session, options);
    if start_daemon_with_adoption(session, options, Some(&nonce))?.already_running {
        return Err("runtime_adopt_daemon_present".into());
    }
    Ok(Some(nonce))
}

/// A reachable shared endpoint stays in place until its operator stops it.
fn stale_runtime_host_error(session: &str, cli_generation: Option<String>) -> String {
    let pid = runtime_host_pid(session);
    let generation = crate::runtime_host::read_manifest_generation(&get_socket_dir(), pid)
        .unwrap_or_else(|| "unknown".to_owned());
    let cli = cli_generation
        .or_else(|| current_executable_sha256().ok())
        .unwrap_or_else(|| "unknown".to_owned());
    let pid = pid.map_or_else(|| "unknown".to_owned(), |pid| pid.to_string());
    format!(
        "runtime_host_generation_mismatch: running host generation {generation} (PID {pid}), CLI generation {cli}; stop the old host (ops), then retry"
    )
}

pub fn ensure_daemon(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    ensure_daemon_with_start(session, opts, start_daemon)
}

pub(crate) fn ensure_daemon_with_start(
    session: &str,
    opts: &DaemonOptions,
    start: impl FnOnce(&str, &DaemonOptions) -> Result<DaemonResult, String>,
) -> Result<DaemonResult, String> {
    if opts.no_launch {
        if !daemon_ready(session) {
            return Err(NO_LAUNCH_SESSION_ABSENT.into());
        }
        return Ok(DaemonResult {
            already_running: true,
        });
    }
    cache_runtime_lane_config(session, opts);
    wait_for_runtime_host_publication(session, Duration::from_secs(5));
    let _startup_lock = acquire_runtime_host_startup_lock(session)?;
    // Socket connectivity is the sole liveness check — no PID check — so
    // callers in a different PID namespace (e.g. unshare) can still reuse
    // an existing daemon they can reach over the socket.
    if daemon_ready(session) {
        // Double-check it's actually responsive by waiting and checking again
        // This handles the race condition where daemon is shutting down
        // (daemon has a 100ms shutdown delay, so we wait longer)
        thread::sleep(Duration::from_millis(150));
        if daemon_ready(session) {
            // Check compatibility before routing ordinary commands. A reachable
            // older host stays available for explicit operator recovery.
            let shared = crate::runtime_host::admission_enabled();
            let same_executable = running_daemon_uses_current_executable(session) == Some(true);
            let cli_generation = if same_executable {
                None
            } else {
                current_executable_sha256().ok()
            };
            let sha_matches = same_executable
                || cli_generation
                    .as_deref()
                    .map_or(!shared, |sha| daemon_executable_sha_matches(session, sha));
            let version_matches = daemon_version_matches(session);
            let auth_token_available = daemon_auth_token_available(session);
            if unsafe_claim_any_allows_daemon_reuse(auth_token_available) {
                return Ok(reachable_daemon_result(session));
            }
            if opts.allow_stale_daemon_handoff && auth_token_available {
                return Ok(reachable_daemon_result(session));
            }
            if opts.allow_stale_daemon_handoff && !auth_token_available {
                return Err(format!(
                    "Cannot prepare executable handoff for session '{}': daemon authentication metadata is unavailable",
                    session
                ));
            }
            if !auth_token_available {
                return Err(format!(
                    "Cannot refresh daemon session '{}': daemon authentication metadata is unavailable, so active browser ownership cannot be handed off safely",
                    session
                ));
            }
            if !version_matches || !sha_matches {
                if shared {
                    return Err(stale_runtime_host_error(session, cli_generation));
                }
                let browserless_recovery = runtime_handoff_recovery_command()
                    .map(|command| format!("run `{command}` and follow the returned transaction plan before retrying"))
                    .unwrap_or_else(|| "automatic runtime replacement is unavailable on this platform; retain the runtime for operator-directed replacement".to_string());
                return Err(format!(
                    "Cannot refresh stale daemon session '{session}' implicitly. Run `agent-browser --session {session} handoff prepare`. If prepared=true, attach its candidate session and finalize the old owner only after candidate commit. If prepared=false and browserPresent=false, no browser transfer candidate exists: {browserless_recovery}. Retain profile data and unresolved effect custody."
                ));
            } else {
                return Ok(reachable_daemon_result(session));
            }
        }
    }

    let _takeover_lock = if cfg!(target_os = "linux") && crate::runtime_host::admission_enabled() {
        Some(crate::runtime_host_supervisor_takeover::acquire_client_autospawn_lock()?)
    } else {
        None
    };
    start(session, opts)
}

fn start_daemon(session: &str, opts: &DaemonOptions) -> Result<DaemonResult, String> {
    start_daemon_with_adoption(session, opts, None)
}

fn start_daemon_with_adoption(
    session: &str,
    opts: &DaemonOptions,
    adopt_nonce: Option<&str>,
) -> Result<DaemonResult, String> {
    require_runtime_host_admission_for_launch()?;

    // Remove only identity-proven stale host metadata. A temporarily
    // unreachable live host must never be replaced by a duplicate process.
    prepare_unreachable_endpoint_for_launch(session)?;

    // Ensure socket directory exists
    let socket_dir = ensure_socket_dir_exists()?;

    // Pre-flight check: Validate socket path length (Unix limit is 104 bytes including null terminator)
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        let path_len = socket_path.as_os_str().len();
        if path_len > 103 {
            return Err(format!(
                "Session name '{}' is too long. Socket path would be {} bytes (max 103).\n\
                 Use a shorter session name or set AGENT_BROWSER_SOCKET_DIR to a shorter path.",
                session, path_len
            ));
        }
    }

    // Pre-flight check: Verify socket directory is writable
    {
        let test_file = socket_dir.join(".write_test");
        match fs::write(&test_file, b"") {
            Ok(_) => {
                let _ = fs::remove_file(&test_file);
            }
            Err(e) => {
                return Err(format!(
                    "Socket directory '{}' is not writable: {}",
                    socket_dir.display(),
                    e
                ));
            }
        }
    }

    let exe_path = env::current_exe().map_err(|e| e.to_string())?;
    let exe_path = exe_path.canonicalize().unwrap_or(exe_path);
    let daemon_auth_token = generate_daemon_auth_token()?;
    write_daemon_auth_token(session, &daemon_auth_token)?;

    #[allow(unused_assignments)]
    let mut daemon_child: Option<std::process::Child> = None;

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        apply_runtime_host_env(&mut cmd, session, opts);
        cmd.env(DAEMON_AUTH_TOKEN_ENV, &daemon_auth_token);
        cmd.env_remove(REGISTERED_ADOPTION_STARTUP_ENV);
        if let Some(nonce) = adopt_nonce {
            cmd.env(REGISTERED_ADOPTION_STARTUP_ENV, nonce);
        }

        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        daemon_child = Some(
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        let mut cmd = Command::new(&exe_path);
        cmd.env_remove(REGISTERED_ADOPTION_STARTUP_ENV);
        debug_assert!(adopt_nonce.is_none());
        apply_runtime_host_env(&mut cmd, session, opts);
        cmd.env(DAEMON_AUTH_TOKEN_ENV, &daemon_auth_token);

        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;

        daemon_child = Some(
            cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| format!("Failed to start daemon: {}", e))?,
        );
    }

    let startup_started = Instant::now();
    while startup_started.elapsed() < DAEMON_START_TIMEOUT {
        if daemon_startup_ready(session) {
            return Ok(DaemonResult {
                already_running: false,
            });
        }

        // Detect early daemon exit and surface the real error from stderr
        if let Some(ref mut child) = daemon_child {
            if let Ok(Some(_)) = child.try_wait() {
                let mut stderr_output = String::new();
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = stderr.read_to_string(&mut stderr_output);
                }
                let stderr_trimmed = stderr_output.trim();

                // If the daemon failed because another instance won the bind
                // race ("Address already in use"), check whether that winner is
                // now accepting connections and piggyback on it.
                if stderr_trimmed.contains("Address already in use")
                    || stderr_trimmed.contains("Failed to bind")
                {
                    thread::sleep(Duration::from_millis(200));
                    if daemon_startup_ready(session) {
                        return Ok(reachable_daemon_result(session));
                    }
                }

                if !stderr_trimmed.is_empty() {
                    let msg = if stderr_trimmed.len() > 500 {
                        let mut end = 500;
                        while !stderr_trimmed.is_char_boundary(end) {
                            end -= 1;
                        }
                        &stderr_trimmed[..end]
                    } else {
                        stderr_trimmed
                    };
                    return Err(format!("Daemon process exited during startup:\n{}", msg));
                }
                return Err(
                    "Daemon process exited during startup with no error output. \
                     Re-run with --debug for more details."
                        .to_string(),
                );
            }
        }

        thread::sleep(DAEMON_START_POLL_INTERVAL);
    }

    #[cfg(unix)]
    let endpoint_info = {
        let socket_dir = get_socket_dir();
        let endpoint_key = crate::runtime_host::endpoint_key(session);
        let socket_path = socket_dir.join(format!("{}.sock", endpoint_key));
        let pid_path = socket_dir.join(format!("{}.pid", endpoint_key));
        let log_path = socket_dir.join(format!("{}.log", endpoint_key));
        let pid_detail = fs::read_to_string(&pid_path)
            .ok()
            .map(|value| format!(", pid: {}", value.trim()))
            .unwrap_or_default();
        let log_detail = if log_path.exists() {
            format!(", log: {}", log_path.display())
        } else {
            String::new()
        };
        format!(
            "socket: {}, waited: {}ms{}{}",
            socket_path.display(),
            startup_started.elapsed().as_millis(),
            pid_detail,
            log_detail
        )
    };
    #[cfg(windows)]
    let endpoint_info = format!(
        "port: 127.0.0.1:{}, waited: {}ms",
        resolve_port(session),
        startup_started.elapsed().as_millis()
    );

    Err(format!("Daemon failed to start ({})", endpoint_info))
}

fn connect(session: &str) -> Result<Connection, String> {
    #[cfg(unix)]
    {
        let socket_path = get_socket_path(session);
        UnixStream::connect(&socket_path)
            .map(Connection::Unix)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
    #[cfg(windows)]
    {
        let port = resolve_port(session);
        TcpStream::connect(format!("127.0.0.1:{}", port))
            .map(Connection::Tcp)
            .map_err(|e| format!("Failed to connect: {}", e))
    }
}

/// The peer must understand the request guard before it receives a command.
pub(crate) fn send_existing_no_launch(mut cmd: Value, session: &str) -> Result<Response, String> {
    cmd["noLaunch"] = Value::Bool(true);
    crate::native::actions::validate_no_launch_command(&cmd)?;
    send_to_current_existing_daemon(cmd, session)
}

pub(crate) fn send_to_current_existing_daemon(
    cmd: Value,
    session: &str,
) -> Result<Response, String> {
    send_to_current_existing_daemon_classified(cmd, session).map_err(|(_, error)| error)
}

pub(crate) fn send_to_current_existing_daemon_classified(
    cmd: Value,
    session: &str,
) -> Result<Response, (WorkerGate, String)> {
    let stream =
        connect(session).map_err(|_| (WorkerGate::Socket, NO_LAUNCH_SESSION_ABSENT.into()))?;
    let exact_build = running_daemon_uses_current_executable(session) == Some(true)
        || fs::read_to_string(get_executable_sha_path(session)).is_ok_and(|published| {
            current_executable_sha256().is_ok_and(|current| published.trim() == current)
        });
    if !daemon_version_matches(session) || !exact_build {
        return Err((WorkerGate::Build, "no_launch_daemon_build_unproven".into()));
    }
    let token = load_daemon_auth_token(session).map_err(|error| (WorkerGate::Auth, error))?;
    let authenticated =
        with_daemon_auth_token(crate::runtime_host::attach_lane(cmd, session), token)
            .map_err(|error| (WorkerGate::Auth, error))?;
    send_authenticated_command_classified(stream, &authenticated)
}

pub fn send_command(cmd: Value, session: &str) -> Result<Response, String> {
    // A lost reply does not prove the browser received no press.
    if cmd["action"] == "hold" {
        return send_command_once(&cmd, session);
    }
    // Retry logic for transient errors (EAGAIN/EWOULDBLOCK/connection issues)
    const MAX_RETRIES: u32 = 5;
    const RETRY_DELAY_MS: u64 = 200;

    let mut last_error = String::new();

    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(RETRY_DELAY_MS * (attempt as u64)));
        }

        match send_command_once(&cmd, session) {
            Ok(response) => return Ok(response),
            Err(e) => {
                if is_command_response_read_timeout(&e) {
                    return Err(e);
                }
                if is_transient_error(&e) {
                    last_error = e;
                    continue;
                }
                // Non-transient error, fail immediately
                return Err(e);
            }
        }
    }

    Err(format!(
        "{} (after {} retries - daemon may be busy or unresponsive)",
        last_error, MAX_RETRIES
    ))
}

/// Check if an error is transient and worth retrying.
/// Transient errors include:
/// - EAGAIN/EWOULDBLOCK (os error 35 on macOS, 11 on Linux)
/// - EOF errors (daemon closed connection before responding)
/// - Connection reset/broken pipe (daemon crashed or restarting)
/// - Connection refused/socket not found (daemon still starting)
fn is_transient_error(error: &str) -> bool {
    error.contains("os error 35") // EAGAIN on macOS
        || error.contains("os error 11") // EAGAIN on Linux
        || error.contains("WouldBlock")
        || error.contains("Resource temporarily unavailable")
        || error.contains("EOF")
        || error.contains("line 1 column 0") // Empty JSON response
        || error.contains("Connection reset")
        || error.contains("Broken pipe")
        || error.contains("os error 54") // Connection reset by peer (macOS)
        || error.contains("os error 104") // Connection reset by peer (Linux)
        || error.contains("os error 2") // No such file or directory (socket gone)
        || error.contains("os error 61") // Connection refused (macOS)
        || error.contains("os error 111") // Connection refused (Linux)
        || error.contains("os error 10061") // Connection refused (Windows)
        || error.contains("os error 10054") // Connection reset by peer (Windows)
}

fn is_command_response_read_timeout(error: &str) -> bool {
    error.starts_with("Failed to read:")
        && (error.contains("os error 11")
            || error.contains("os error 35")
            || error.contains("WouldBlock")
            || error.contains("Resource temporarily unavailable"))
}

/// One bounded metadata exchange with the already-running runtime host. Never
/// ensure, register caller configuration, reconnect or retry an endpoint.
pub(crate) fn inspect_manager_effect_policy(
    cmd: &Value,
    session: &str,
) -> Result<Response, String> {
    if !crate::runtime_host::admission_enabled()
        || cmd["action"] != "retained_manager_effect_policy"
    {
        return Err("manager_effect_policy_existing_runtime_host_required".into());
    }
    existing_owner_exchange(cmd, session, false)
}

/// An explicit, bounded construction request to the existing host. Preserve
/// the Source-built lane config; unlike inspection this command is effectful.
pub(crate) fn prepare_retained_owner(cmd: &Value, session: &str) -> Result<Response, String> {
    if !crate::runtime_host::admission_enabled() || cmd["action"] != "retained_owner_prepare" {
        return Err("retained_owner_prepare_existing_runtime_host_required".into());
    }
    existing_owner_exchange(cmd, session, true)
        .map_err(|error| error.replacen("manager_effect_policy", "retained_owner_prepare", 1))
}

fn existing_owner_exchange(
    cmd: &Value,
    session: &str,
    preserve_config: bool,
) -> Result<Response, String> {
    let mut stream = connect(session).map_err(|_| "manager_effect_policy_endpoint_unavailable")?;
    stream
        .set_read_timeout(Some(Duration::from_secs(12)))
        .map_err(|_| "manager_effect_policy_transport_unavailable")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|_| "manager_effect_policy_transport_unavailable")?;
    let mut authenticated = attach_daemon_auth_token(cmd, session)
        .map_err(|_| "manager_effect_policy_authentication_unavailable")?;
    // Inspection uses only the existing server configuration, even when this
    // process has a cached configuration for another ordinary command.
    if !preserve_config {
        if let Some(object) = authenticated.as_object_mut() {
            object.remove(crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD);
        }
    }
    let mut bytes =
        serde_json::to_vec(&authenticated).map_err(|_| "manager_effect_policy_encoding_failed")?;
    if bytes.len() > crate::native::manager_effect_policy::MAX_BYTES {
        return Err("manager_effect_policy_request_too_large".into());
    }
    bytes.push(b'\n');
    stream
        .write_all(&bytes)
        .map_err(|_| "manager_effect_policy_transport_unavailable")?;
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut line = Vec::new();
    while line.len() <= crate::native::manager_effect_policy::MAX_BYTES {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .ok_or("manager_effect_policy_transport_unavailable")?;
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|_| "manager_effect_policy_transport_unavailable")?;
        let mut chunk = [0_u8; 4096];
        let count = stream
            .read(&mut chunk)
            .map_err(|_| "manager_effect_policy_transport_unavailable")?;
        if count == 0 {
            break;
        }
        line.extend_from_slice(&chunk[..count]);
        if line.contains(&b'\n') {
            break;
        }
    }
    if line.len() > crate::native::manager_effect_policy::MAX_BYTES || line.last() != Some(&b'\n') {
        return Err("manager_effect_policy_response_invalid".into());
    }
    let response: Response =
        serde_json::from_slice(&line).map_err(|_| "manager_effect_policy_response_invalid")?;
    if response.id.as_deref() != cmd["id"].as_str() {
        return Err("manager_effect_policy_response_mismatch".into());
    }
    Ok(response)
}

#[cfg(unix)]
pub(crate) fn stream_view_status(
    session: &str,
) -> Result<Response, crate::stream_view::LookupFailure> {
    use crate::stream_view::LookupFailure;

    // An older daemon can ignore existing_only and create a lane. Prove that
    // the target supports the guard before sending the ordinary action name.
    let exact_build = running_daemon_uses_current_executable(session) == Some(true)
        || fs::read_to_string(get_executable_sha_path(session)).is_ok_and(|published| {
            current_executable_sha256().is_ok_and(|current| published.trim() == current)
        });
    if !exact_build {
        return Err(LookupFailure::GuardUnavailable);
    }
    let stream = connect(session).map_err(|_| LookupFailure::Transport)?;
    let command = serde_json::json!({
        "id": crate::commands::gen_id(), "action": "stream_status",
        "existing_only": true, "noLaunch": true,
    });
    let token = load_daemon_auth_token(session).map_err(|_| LookupFailure::Auth)?;
    let command = with_daemon_auth_token(crate::runtime_host::attach_lane(command, session), token)
        .map_err(|_| LookupFailure::Auth)?;
    let response =
        send_authenticated_command_classified(stream, &command).map_err(|(gate, _)| {
            if gate == WorkerGate::Ack {
                LookupFailure::ResponseInvalid
            } else {
                LookupFailure::Transport
            }
        })?;
    if response.id.as_deref() != command["id"].as_str() {
        return Err(LookupFailure::ResponseInvalid);
    }
    Ok(response)
}

pub(crate) fn send_command_once(cmd: &Value, session: &str) -> Result<Response, String> {
    let stream = connect(session)?;
    let authenticated = attach_daemon_auth_token(cmd, session)?;
    send_authenticated_command(stream, &authenticated)
}

fn send_authenticated_command(
    stream: Connection,
    authenticated: &Value,
) -> Result<Response, String> {
    send_authenticated_command_classified(stream, authenticated).map_err(|(_, error)| error)
}

fn send_authenticated_command_classified(
    mut stream: Connection,
    authenticated: &Value,
) -> Result<Response, (WorkerGate, String)> {
    stream.set_read_timeout(Some(Duration::from_secs(300))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(5))).ok();

    let mut line =
        serde_json::to_string(authenticated).map_err(|err| (WorkerGate::Send, err.to_string()))?;
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .map_err(|err| (WorkerGate::Send, format!("Failed to send: {err}")))?;

    let mut reader = BufReader::new(stream);
    let mut response = String::new();
    reader
        .read_line(&mut response)
        .map_err(|err| (WorkerGate::Send, format!("Failed to read: {err}")))?;
    serde_json::from_str(&response)
        .map_err(|err| (WorkerGate::Ack, format!("Invalid response: {err}")))
}

/// A stale or inaccessible default endpoint never authorizes a different route.
#[cfg(target_os = "linux")]
pub(crate) fn implicit_preflight_needs_worker(socket_dir: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(socket_dir.join("default.sock")) {
        Ok(_) => Ok(false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(err) => Err(format!("Cannot inspect default preflight endpoint: {err}")),
    }
}

/// Use only the existing managed service worker. No daemon is started and no
/// request bytes are sent until the connected peer matches the registered PID,
/// effective owner, and current executable.
#[cfg(target_os = "linux")]
pub(crate) fn send_managed_preflight(cmd: &Value, socket_dir: &Path) -> Result<Response, String> {
    use crate::native::stream::DASHBOARD_SERVICE_BACKEND_SESSION as WORKER;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let uid = unsafe { libc::geteuid() };
    let root = fs::symlink_metadata(socket_dir)
        .map_err(|err| format!("Managed preflight socket directory unavailable: {err}"))?;
    if !root.is_dir() || root.uid() != uid || root.mode() & 0o077 != 0 {
        return Err("Managed preflight socket directory is not private and owned".into());
    }

    let endpoint = socket_dir.join(format!("{WORKER}.sock"));
    let worker_prefix = format!("{WORKER}-");
    for entry in fs::read_dir(socket_dir)
        .map_err(|err| format!("Cannot list managed preflight endpoints: {err}"))?
    {
        let name = entry
            .map_err(|err| format!("Cannot inspect managed preflight endpoint: {err}"))?
            .file_name();
        if name
            .as_encoded_bytes()
            .starts_with(worker_prefix.as_bytes())
            && name.as_encoded_bytes().ends_with(b".sock")
        {
            return Err("Conflicting managed preflight endpoints".into());
        }
    }

    let socket = fs::symlink_metadata(&endpoint)
        .map_err(|err| format!("Managed preflight worker is unavailable: {err}"))?;
    if !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o077 != 0
        || socket.nlink() != 1
    {
        return Err("Managed preflight endpoint is not a private owned socket".into());
    }

    let pid = read_managed_preflight_metadata(&socket_dir.join(format!("{WORKER}.pid")), uid)?
        .trim()
        .parse::<libc::pid_t>()
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or("Invalid managed preflight worker PID")?;
    let token = read_managed_preflight_metadata(&socket_dir.join(format!("{WORKER}.token")), uid)?;
    let token = token.trim();
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Invalid managed preflight worker token format".into());
    }

    // A shared-runtime selection supersedes the per-session fallback.
    if crate::runtime_host::admission_enabled() || get_socket_dir() != socket_dir {
        return Err("Preflight socket route changed during qualification".into());
    }
    // Recheck the default before opening the fallback connection.
    if !implicit_preflight_needs_worker(socket_dir)? {
        return Err("Default preflight endpoint appeared during qualification".into());
    }
    let stream = connect_managed_preflight(&endpoint)
        .map_err(|err| format!("Cannot connect to managed preflight worker: {err}"))?;
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
    // SO_PEERCRED initializes a ucred for the connected Unix socket.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut peer).cast(),
            &mut size,
        )
    };
    if status != 0
        || size as usize != std::mem::size_of_val(&peer)
        || peer.uid != uid
        || peer.pid != pid
    {
        return Err("Managed preflight connected peer does not match the registered worker".into());
    }
    let installed = fs::metadata("/proc/self/exe")
        .map_err(|err| format!("Cannot inspect preflight caller executable: {err}"))?;
    let backend = fs::metadata(format!("/proc/{pid}/exe"))
        .map_err(|err| format!("Cannot inspect managed preflight worker executable: {err}"))?;
    if (installed.dev(), installed.ino()) != (backend.dev(), backend.ino()) {
        return Err("Managed preflight worker does not use the current executable".into());
    }

    let authenticated = with_daemon_auth_token(cmd.clone(), token.to_string())?;
    send_authenticated_command(Connection::Unix(stream), &authenticated)
}

/// Finalize an already committed handoff through the exact connected source.
#[cfg(target_os = "linux")]
pub(crate) fn finalize_existing_runtime_peer(
    socket_dir: &Path,
    source: &crate::runtime_adoption::RuntimeHostIdentityEvidence,
    session: &str,
) -> Result<(), String> {
    let stream = connect_exact_runtime_peer(socket_dir, source)?;
    let uid = unsafe { libc::geteuid() };
    let token = read_managed_preflight_metadata(&socket_dir.join("runtime-host.token"), uid)
        .map_err(|_| "forward_finalize_peer_auth_unavailable")?;
    let token = token.trim();
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("forward_finalize_peer_auth_invalid".into());
    }
    crate::workstation_install::verify_forward_runtime_process(source)?;
    let request_id = uuid::Uuid::new_v4().to_string();
    let request = serde_json::json!({
        "id": request_id,
        "action": "runtime_handoff_finalize",
        "noLaunch": false,
        (crate::runtime_host::RUNTIME_HOST_LANE_FIELD): session,
    });
    let request = with_daemon_auth_token(request, token.to_owned())?;
    let response = send_authenticated_command(Connection::Unix(stream), &request)
        .map_err(|_| "forward_finalize_effect_uncertain")?;
    if response.id.as_deref() != Some(request_id.as_str()) {
        return Err("forward_finalize_effect_unproven".into());
    }
    if !response.success {
        return Err(match response.error {
            Some(error) => format!("forward_finalize_effect_unproven: {error}"),
            None => "forward_finalize_effect_unproven".into(),
        });
    }
    if !response.data.is_some_and(|data| {
        data["finalized"] == true
            && data["browserPreserved"] == true
            && data["sessionName"].as_str() == Some(session)
    }) {
        return Err("forward_finalize_effect_unproven".into());
    }
    Ok(())
}

/// Connect without allowing a fallback startup and qualify the kernel peer.
#[cfg(target_os = "linux")]
pub(crate) fn connect_exact_runtime_peer(
    socket_dir: &Path,
    expected: &crate::runtime_adoption::RuntimeHostIdentityEvidence,
) -> Result<UnixStream, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let uid = unsafe { libc::geteuid() };
    let endpoint = socket_dir.join("runtime-host.sock");
    let socket =
        fs::symlink_metadata(&endpoint).map_err(|_| "forward_finalize_peer_unavailable")?;
    if !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o077 != 0
        || format!("unix:{}:{}", socket.dev(), socket.ino()) != expected.socket_identity
    {
        return Err("forward_finalize_peer_socket_invalid".into());
    }
    let stream =
        connect_managed_preflight(&endpoint).map_err(|_| "forward_finalize_peer_unavailable")?;
    let mut peer = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of_val(&peer) as libc::socklen_t;
    // The kernel writes socket peer credentials into the supplied buffer.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            std::ptr::from_mut(&mut peer).cast(),
            &mut length,
        )
    };
    if status != 0
        || length as usize != std::mem::size_of_val(&peer)
        || peer.uid != uid
        || u32::try_from(peer.pid).ok() != Some(expected.pid)
    {
        return Err("forward_finalize_connected_peer_mismatch".into());
    }
    let current =
        fs::symlink_metadata(&endpoint).map_err(|_| "forward_finalize_peer_unavailable")?;
    if current.dev() != socket.dev() || current.ino() != socket.ino() {
        return Err("forward_finalize_peer_socket_changed".into());
    }
    crate::workstation_install::verify_forward_runtime_process(expected)?;
    Ok(stream)
}

/// Linux can block a Unix stream connect when the listener backlog is
/// full. Refuse a pending connection before writing any request bytes.
#[cfg(target_os = "linux")]
fn connect_managed_preflight(path: &Path) -> std::io::Result<UnixStream> {
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    // Zero is a valid initial representation of the C address and provides
    // the terminating NUL needed for a pathname socket.
    let mut address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) || bytes.len() >= address.sun_path.len() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid Unix socket path",
        ));
    }
    address.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (target, &byte) in address.sun_path.iter_mut().zip(bytes) {
        *target = byte as libc::c_char;
    }
    let length = std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1;

    // A nonnegative result is a new descriptor. OwnedFd closes it if
    // connect or the later blocking-mode restoration fails.
    let raw = unsafe {
        libc::socket(
            libc::AF_UNIX,
            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            0,
        )
    };
    if raw < 0 {
        return Err(Error::last_os_error());
    }
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    // The address lives through the syscall and length includes its NUL.
    let result = unsafe {
        libc::connect(
            socket.as_raw_fd(),
            std::ptr::from_ref(&address).cast(),
            length as libc::socklen_t,
        )
    };
    if result != 0 {
        return Err(Error::last_os_error());
    }
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(false)?;
    Ok(stream)
}

#[cfg(target_os = "linux")]
fn read_managed_preflight_metadata(path: &Path, uid: u32) -> Result<String, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    const MAX_BYTES: u64 = 128;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|err| format!("Managed preflight worker metadata unavailable: {err}"))?;
    let metadata = file
        .metadata()
        .map_err(|err| format!("Cannot inspect managed preflight worker metadata: {err}"))?;
    if !metadata.is_file()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
        || metadata.len() > MAX_BYTES
    {
        return Err("Managed preflight worker metadata is not private, owned and bounded".into());
    }
    let mut value = String::new();
    file.take(MAX_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(|err| format!("Cannot read managed preflight worker metadata: {err}"))?;
    if value.len() as u64 > MAX_BYTES {
        return Err("Managed preflight worker metadata exceeded its read bound".into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn chromiumq_refresh_refusal_reports_malformed_wire_ack_gate() {
        let (client, peer) = UnixStream::pair().unwrap();
        let server = thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            let mut request = String::new();
            peer.read_line(&mut request).unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["id"], "fixture-refresh");
            peer.get_mut().write_all(b"not-json\n").unwrap();
        });
        let Err((gate, _)) = send_authenticated_command_classified(
            Connection::Unix(client),
            &serde_json::json!({"id":"fixture-refresh"}),
        ) else {
            panic!("malformed wire response was accepted");
        };
        server.join().unwrap();
        assert_eq!(gate, WorkerGate::Ack);
    }

    use crate::test_utils::EnvGuard;

    #[cfg(target_os = "linux")]
    #[test]
    fn forward_finalize_refuses_missing_and_wrong_connected_peer_without_writing() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        let directory = env::temp_dir().join(format!("ab-forward-peer-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let endpoint = directory.join("runtime-host.sock");
        let mut source = crate::runtime_adoption::RuntimeHostIdentityEvidence {
            endpoint_key: "runtime-host".into(),
            generation_id: "fixture-source".into(),
            binary_sha256: "a".repeat(64),
            pid: std::process::id() + 1,
            process_start_token: "linux:fixture:source".into(),
            executable_path: None,
            socket_identity: "fixture-socket".into(),
            observation_only: false,
        };
        let finalize = |source: &crate::runtime_adoption::RuntimeHostIdentityEvidence| {
            finalize_existing_runtime_peer(&directory, source, "fixture-lane")
        };
        assert_eq!(
            finalize(&source).unwrap_err(),
            "forward_finalize_peer_unavailable"
        );
        assert!(fs::read_dir(&directory).unwrap().next().is_none());

        let listener = UnixListener::bind(&endpoint).unwrap();
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::symlink_metadata(&endpoint).unwrap();
        source.socket_identity = format!("unix:{}:{}", metadata.dev(), metadata.ino());
        assert_eq!(
            finalize(&source).unwrap_err(),
            "forward_finalize_connected_peer_mismatch"
        );
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut request = Vec::new();
        peer.read_to_end(&mut request).unwrap();
        assert!(request.is_empty());
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        fs::remove_dir_all(&directory).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn forward_finalize_preserves_the_exact_peer_refusal() {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        let directory = env::temp_dir().join(format!("ab-terminal-peer-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let endpoint = directory.join("runtime-host.sock");
        let listener = UnixListener::bind(&endpoint).unwrap();
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();
        let token_path = directory.join("runtime-host.token");
        fs::write(&token_path, "a".repeat(64)).unwrap();
        fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::symlink_metadata(&endpoint).unwrap();
        let pid = std::process::id();
        let identity = crate::process_identity::capture_process_identity(pid, None, None).unwrap();
        let mut executable = fs::File::open(format!("/proc/{pid}/exe")).unwrap();
        let mut digest = Sha256::new();
        std::io::copy(&mut executable, &mut digest).unwrap();
        let source = crate::runtime_adoption::RuntimeHostIdentityEvidence {
            endpoint_key: "runtime-host".into(),
            generation_id: "fixture-source".into(),
            binary_sha256: format!("{:x}", digest.finalize()),
            pid,
            process_start_token: identity.start_token,
            executable_path: identity.executable_path,
            socket_identity: format!("unix:{}:{}", metadata.dev(), metadata.ino()),
            observation_only: false,
        };
        let worker = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["action"], "runtime_handoff_finalize");
            assert_eq!(request["noLaunch"], false);
            assert_eq!(
                request[crate::runtime_host::RUNTIME_HOST_LANE_FIELD],
                "fixture-lane"
            );
            let reply = serde_json::json!({
                "id": request["id"],
                "success": false,
                "error": "runtime_lifecycle_relinquish_authority_unproven",
            });
            writeln!(stream, "{reply}").unwrap();
        });
        assert_eq!(
            finalize_existing_runtime_peer(&directory, &source, "fixture-lane").unwrap_err(),
            "forward_finalize_effect_unproven: runtime_lifecycle_relinquish_authority_unproven"
        );
        worker.join().unwrap();
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn no_launch_missing_endpoint_never_calls_spawner() {
        let fixture = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("ab-nl-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fixture.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        fixture.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let flags = crate::flags::parse_flags(&[]);
        let mut options = DaemonOptions::from_flags(&flags);
        let starts = std::cell::Cell::new(0);
        let fake_start = |_: &str, _: &DaemonOptions| {
            starts.set(starts.get() + 1);
            Err("fixture spawner selected".into())
        };

        options.no_launch = true;
        let guarded = ensure_daemon_with_start("dots-cli", &options, fake_start);
        assert_eq!(guarded.err().as_deref(), Some(NO_LAUNCH_SESSION_ABSENT));
        assert_eq!(starts.get(), 0);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        options.no_launch = false;
        let ordinary = ensure_daemon_with_start("dots-cli", &options, fake_start);
        assert_eq!(ordinary.err().as_deref(), Some("fixture spawner selected"));
        assert_eq!(starts.get(), 1);
        runtime_lane_configs().lock().unwrap().remove("dots-cli");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn manager_effect_policy_connector_is_existing_only_bounded_and_correlated() {
        use std::os::unix::net::UnixListener;
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("policy-wire-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let session = "fixture-policy-lane";
        let command = serde_json::json!({"id":"fixture-correlation","action":"retained_manager_effect_policy"});
        assert!(inspect_manager_effect_policy(&command, session).is_err());
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            0,
            "no bootstrap or token creation"
        );
        register_runtime_lane_config(
            session,
            crate::runtime_host::RuntimeLaneConfig {
                action_policy: Some("caller-config-must-not-be-exported".into()),
                ..crate::runtime_host::RuntimeLaneConfig::default()
            },
        );
        write_daemon_auth_token(session, "public-fixture-token").unwrap();
        for response in [
            b"{\"id\":\"fixture-correlation\",\"success\":true,\"data\":{}}\n".to_vec(),
            b"{\"id\":\"wrong\",\"success\":true,\"data\":{}}\n".to_vec(),
            b"{\"id\":\"fixture-correlation\",\"success\":true}".to_vec(),
            vec![b'x'; crate::native::manager_effect_policy::MAX_BYTES + 1],
        ] {
            let listener = UnixListener::bind(get_socket_path(session)).unwrap();
            let expected_success = response
                .starts_with(b"{\"id\":\"fixture-correlation\",\"success\":true,\"data\":{}");
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&mut stream).read_line(&mut line).unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request[DAEMON_AUTH_FIELD], "public-fixture-token");
                assert_eq!(
                    request[crate::runtime_host::RUNTIME_HOST_LANE_FIELD],
                    session
                );
                assert!(request
                    .get(crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD)
                    .is_none());
                stream.write_all(&response).unwrap();
            });
            assert_eq!(
                inspect_manager_effect_policy(&command, session).is_ok(),
                expected_success
            );
            server.join().unwrap();
            fs::remove_file(get_socket_path(session)).unwrap();
        }
        runtime_lane_configs().lock().unwrap().remove(session);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn retained_owner_prepare_connector_preserves_config_and_partial_failure() {
        use std::os::unix::net::UnixListener;
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("prepare-wire-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let session = "public-prepare-owner";
        let command = serde_json::json!({"id":"prepare-wire","action":"retained_owner_prepare"});
        assert!(prepare_retained_owner(&command, session).is_err());
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            0,
            "cold does not ensure or create tokens"
        );
        let config = crate::runtime_host::RuntimeLaneConfig {
            runtime_profile: Some("public-profile".into()),
            session_name: Some(session.into()),
            action_policy: Some("/public/selected-policy".into()),
            confirm_actions: Some("interaction".into()),
            allowed_domains: Some("example.test".into()),
            service_reconcile_interval_ms: Some(0),
            service_monitor_interval_ms: Some(0),
            ..Default::default()
        };
        register_runtime_lane_config(session, config.clone());
        write_daemon_auth_token(session, "public-test-token").unwrap();
        let listener = UnixListener::bind(get_socket_path(session)).unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream).read_line(&mut line).unwrap();
            let wire: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(wire[crate::runtime_host::RUNTIME_HOST_LANE_FIELD], session);
            assert_eq!(
                wire[crate::runtime_host::RUNTIME_HOST_LANE_CONFIG_FIELD],
                serde_json::to_value(config).unwrap()
            );
            stream.write_all(b"{\"id\":\"prepare-wire\",\"success\":false,\"error\":\"fixture_partial\",\"data\":{\"stage\":\"shared_host\",\"partialStatePossible\":true}}\n").unwrap();
        });
        let response = prepare_retained_owner(&command, session).unwrap();
        assert!(!response.success);
        assert_eq!(response.data.unwrap()["partialStatePossible"], true);
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn browserless_handoff_stale_transport_keeps_refusal_and_exposes_recovery() {
        let root = std::env::temp_dir().join(format!("ab-stale-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
            crate::native::service_lease_mode::PROFILE_LEASE_MODE_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");
        guard.remove(crate::native::service_lease_mode::PROFILE_LEASE_MODE_ENV);
        let session = "stale-workflow";
        let _listener = std::os::unix::net::UnixListener::bind(get_socket_path(session)).unwrap();
        fs::write(get_version_path(session), "0.0.0-old").unwrap();
        // Pin the same executable inode so this version-mismatch fixture does
        // not hash the large debug test executable on every readiness check.
        fs::write(get_pid_path(session), std::process::id().to_string()).unwrap();
        write_daemon_auth_token(session, "fixture-token").unwrap();
        let flags = crate::flags::parse_flags(&[]);
        let mut options = DaemonOptions::from_flags(&flags);

        // Ordinary workflow startup still refuses an incompatible executable;
        // it now explains the no-candidate branch even for an older daemon.
        let error = ensure_daemon(session, &options).err().unwrap();
        assert!(error.contains("Cannot refresh stale daemon session"));
        assert!(error.contains("prepared=false and browserPresent=false"));
        assert!(error.contains(RUNTIME_HANDOFF_RECOVERY_COMMAND));
        assert!(get_socket_path(session).exists());
        assert_eq!(
            fs::read_to_string(get_version_path(session)).unwrap(),
            "0.0.0-old"
        );

        // Explicit preparation remains the only stale-executable exception.
        options.allow_stale_daemon_handoff = true;
        assert!(ensure_daemon(session, &options).is_ok());
        assert!(get_socket_path(session).exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stream_view_status_preserves_lookup_failure_boundaries() {
        use crate::stream_view::LookupFailure;

        let root = std::env::temp_dir().join(format!("ab-stream-view-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let session = "fixture-view";
        assert_eq!(
            stream_view_status(session).err(),
            Some(LookupFailure::GuardUnavailable)
        );

        fs::write(get_pid_path(session), std::process::id().to_string()).unwrap();
        assert_eq!(
            stream_view_status(session).err(),
            Some(LookupFailure::Transport)
        );

        let _listener = std::os::unix::net::UnixListener::bind(get_socket_path(session)).unwrap();
        assert_eq!(stream_view_status(session).err(), Some(LookupFailure::Auth));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reachable_stale_shared_host_names_generations_and_preserves_host() {
        let root = std::env::temp_dir().join(format!("ab-stale-shared-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let session = "chromiumq-entry";
        let socket = get_socket_path(session);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let pid = std::process::id();
        fs::write(get_pid_path(session), pid.to_string()).unwrap();
        fs::write(get_version_path(session), "0.0.0-fixture").unwrap();
        let digest = current_executable_sha256().unwrap();
        let old_generation = "a".repeat(64);
        crate::runtime_host::write_manifest(&root, old_generation.clone()).unwrap();
        fs::write(get_executable_sha_path(session), "pending").unwrap();
        assert!(!daemon_executable_sha_matches(session, &digest));
        assert!(daemon_executable_sha_matches(session, &old_generation));
        write_daemon_auth_token(session, "fixture-token").unwrap();

        let flags = crate::flags::parse_flags(&[]);
        let options = DaemonOptions::from_flags(&flags);
        let error = ensure_daemon_with_start(session, &options, |_, _| {
            panic!("a reachable incompatible shared host must never be replaced automatically")
        })
        .err()
        .unwrap();
        assert!(error.contains(&old_generation), "{error}");
        assert!(error.contains(&pid.to_string()), "{error}");
        assert!(error.contains(&digest), "{error}");
        assert!(
            error.contains("stop the old host (ops), then retry"),
            "{error}"
        );
        assert!(daemon_ready(session));
        assert_eq!(
            fs::read_to_string(get_pid_path(session)).unwrap(),
            pid.to_string()
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_get_socket_dir_explicit_override() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "/custom/socket/path");
        _guard.remove("XDG_RUNTIME_DIR");

        assert_eq!(get_socket_dir(), PathBuf::from("/custom/socket/path"));
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_socket_dir() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.remove("XDG_RUNTIME_DIR");

        assert!(get_socket_dir()
            .to_string_lossy()
            .ends_with(".agent-browser"));
    }

    #[test]
    fn test_get_socket_dir_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.remove("AGENT_BROWSER_SOCKET_DIR");
        _guard.set("XDG_RUNTIME_DIR", "/run/user/1000");

        assert_eq!(
            get_socket_dir(),
            PathBuf::from("/run/user/1000/agent-browser")
        );
    }

    #[test]
    fn test_get_socket_dir_ignores_empty_xdg_runtime() {
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);

        _guard.set("AGENT_BROWSER_SOCKET_DIR", "");
        _guard.set("XDG_RUNTIME_DIR", "");

        assert!(get_socket_dir()
            .to_string_lossy()
            .ends_with(".agent-browser"));
    }

    #[test]
    fn test_get_socket_dir_home_fallback() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.remove("AGENT_BROWSER_SOCKET_DIR");
        guard.remove("XDG_RUNTIME_DIR");
        guard.remove(crate::runtime_host::RUNTIME_HOST_ENV);

        let home = dirs::home_dir().expect("home directory for socket fallback");
        assert_eq!(get_socket_dir(), home.join(".agent-browser"));
    }

    #[test]
    fn p117_named_sessions_resolve_to_one_runtime_host_socket_after_admission() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            "/tmp/agent-browser-p117-runtime-sockets",
        );
        guard.remove("XDG_RUNTIME_DIR");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");

        let sockets = [
            get_socket_path("fixture-session-a"),
            get_socket_path("fixture-session-b"),
            get_socket_path("fixture-session-c"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(sockets.len(), 1);
        assert!(sockets
            .iter()
            .next()
            .is_some_and(|path| path.ends_with("runtime-host.sock")));
    }

    #[test]
    fn p117_selected_runtime_host_ingress_routes_normal_clients_after_commit() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-p117-selected-ingress-{}",
            uuid::Uuid::new_v4()
        ));
        let selected_socket_dir = root.join("candidate-host");
        let state_path = root.join("runtime-host-ingress.json");
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.remove("AGENT_BROWSER_SOCKET_DIR");
        guard.set("XDG_RUNTIME_DIR", "/run/user/1000");
        guard.set(
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            state_path.to_str().unwrap(),
        );
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let repository =
            crate::runtime_host_ingress::RuntimeHostIngressRepository::new(&state_path);
        repository
            .initialize(crate::runtime_host_ingress::RuntimeHostBackend {
                topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
                generation_id: "candidate-generation".to_string(),
                socket_dir: selected_socket_dir.clone(),
                binary_sha256: "a".repeat(64),
                host_id: "candidate-host".to_string(),
                pid: 41001,
                socket_identity: "unix:1:2".to_string(),
            })
            .unwrap();

        assert_eq!(get_socket_dir(), selected_socket_dir);
        assert_eq!(
            get_socket_path("named-lane"),
            root.join("candidate-host/runtime-host.sock")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn selected_ingress_probe_remains_live_while_lane_admission_is_drained() {
        let fixture_id = uuid::Uuid::new_v4().simple().to_string();
        let root = std::env::temp_dir().join(format!("ab-ip-{}", &fixture_id[..8]));
        let selected_socket_dir = root.join("selected-host");
        let state_path = root.join("runtime-host-ingress.json");
        fs::create_dir_all(&selected_socket_dir).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.remove("AGENT_BROWSER_SOCKET_DIR");
        guard.set("XDG_RUNTIME_DIR", root.join("legacy").to_str().unwrap());
        guard.set(
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            state_path.to_str().unwrap(),
        );
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");
        let repository =
            crate::runtime_host_ingress::RuntimeHostIngressRepository::new(&state_path);
        repository
            .initialize(crate::runtime_host_ingress::RuntimeHostBackend {
                topology: crate::runtime_host_ingress::RuntimeHostTopology::SingleHost,
                generation_id: "selected-generation".to_string(),
                socket_dir: selected_socket_dir.clone(),
                binary_sha256: "a".repeat(64),
                host_id: "selected-host".to_string(),
                pid: 41002,
                socket_identity: "unix:1:3".to_string(),
            })
            .unwrap();
        let _listener =
            std::os::unix::net::UnixListener::bind(selected_socket_dir.join("runtime-host.sock"))
                .unwrap();

        assert!(!daemon_ready("named-lane"));
        assert!(daemon_ready_through_selected_ingress("named-lane"));

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn p117_legacy_endpoint_adapter_remains_distinct_before_host_admission() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            "/tmp/agent-browser-p117-legacy-runtime-sockets",
        );
        guard.remove("XDG_RUNTIME_DIR");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");

        let sockets = [
            get_socket_path("fixture-session-a"),
            get_socket_path("fixture-session-b"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(sockets.len(), 2);
    }

    #[test]
    fn p117_new_legacy_daemon_launch_is_rejected_without_host_admission() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = std::env::temp_dir().join(format!(
            "agent-browser-p117-legacy-launch-rejection-{}",
            uuid::Uuid::new_v4()
        ));
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.remove("AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");

        let error = require_runtime_host_admission_for_launch().unwrap_err();

        assert!(error.starts_with("runtime_host_admission_required:"));
        assert!(!root.exists());
    }

    #[test]
    fn unsafe_claim_any_reuses_only_an_authenticated_reachable_daemon() {
        let guard = EnvGuard::new(&[crate::native::service_lease_mode::PROFILE_LEASE_MODE_ENV]);

        guard.remove(crate::native::service_lease_mode::PROFILE_LEASE_MODE_ENV);
        assert!(!unsafe_claim_any_allows_daemon_reuse(true));

        guard.set(
            crate::native::service_lease_mode::PROFILE_LEASE_MODE_ENV,
            crate::native::service_lease_mode::PROFILE_LEASE_UNSAFE_CLAIM_ANY,
        );
        assert!(unsafe_claim_any_allows_daemon_reuse(true));
        assert!(!unsafe_claim_any_allows_daemon_reuse(false));
    }

    #[test]
    fn p117_reachable_host_distinguishes_existing_and_new_logical_lanes() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-lane-readiness-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        std::fs::write(root.join("alpha.stream"), "39001").unwrap();

        assert!(reachable_daemon_result("alpha").already_running);
        assert!(!reachable_daemon_result("beta").already_running);

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn p117_cold_host_startup_waits_for_the_initial_lane() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-startup-readiness-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&root).unwrap();
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let _listener = std::os::unix::net::UnixListener::bind(root.join("runtime-host.sock"))
            .expect("fixture runtime host socket should bind");

        assert!(daemon_ready("alpha"));
        assert!(!daemon_startup_ready("alpha"));
        std::fs::write(root.join("alpha.stream"), "39001").unwrap();
        assert!(daemon_startup_ready("alpha"));

        let _ = std::fs::remove_dir_all(root);
    }

    // === Transient Error Detection Tests ===

    #[test]
    fn test_is_transient_error_eagain_macos() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 35)"
        ));
    }

    #[test]
    fn test_is_transient_error_eagain_linux() {
        assert!(is_transient_error(
            "Failed to read: Resource temporarily unavailable (os error 11)"
        ));
    }

    #[test]
    fn test_command_response_read_timeout_is_not_replayed() {
        assert!(is_command_response_read_timeout(
            "Failed to read: Resource temporarily unavailable (os error 11)"
        ));
        assert!(!is_command_response_read_timeout(
            "Failed to connect: Connection refused (os error 111)"
        ));
    }

    #[test]
    fn test_is_transient_error_would_block() {
        assert!(is_transient_error("operation WouldBlock"));
    }

    #[test]
    fn test_is_transient_error_resource_unavailable() {
        assert!(is_transient_error("Resource temporarily unavailable"));
    }

    #[test]
    fn test_is_transient_error_eof() {
        assert!(is_transient_error(
            "Invalid response: EOF while parsing a value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_empty_json() {
        assert!(is_transient_error(
            "Invalid response: expected value at line 1 column 0"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset() {
        assert!(is_transient_error("Connection reset by peer"));
    }

    #[test]
    fn test_is_transient_error_broken_pipe() {
        assert!(is_transient_error("Broken pipe"));
    }

    #[test]
    fn test_is_transient_error_connection_reset_macos() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 54)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset_linux() {
        assert!(is_transient_error(
            "Failed to send: Connection reset by peer (os error 104)"
        ));
    }

    #[test]
    fn test_is_transient_error_socket_not_found() {
        assert!(is_transient_error(
            "Failed to connect: No such file or directory (os error 2)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_macos() {
        assert!(is_transient_error(
            "Failed to connect: Connection refused (os error 61)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_linux() {
        assert!(is_transient_error(
            "Failed to connect: Connection refused (os error 111)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_refused_windows() {
        assert!(is_transient_error(
            "Failed to connect: No connection could be made because the target machine actively refused it. (os error 10061)"
        ));
    }

    #[test]
    fn test_is_transient_error_connection_reset_windows() {
        assert!(is_transient_error(
            "Failed to send: An existing connection was forcibly closed by the remote host. (os error 10054)"
        ));
    }

    #[test]
    fn test_is_transient_error_non_transient() {
        // These should NOT be considered transient
        assert!(!is_transient_error("Unknown command: foo"));
        assert!(!is_transient_error("Invalid JSON syntax"));
        assert!(!is_transient_error("Permission denied"));
        assert!(!is_transient_error("Daemon not found"));
    }

    #[test]
    #[cfg(windows)]
    fn test_get_port_for_session() {
        assert_eq!(get_port_for_session("default"), 50838);
        assert_eq!(get_port_for_session("my-session"), 63105);
        assert_eq!(get_port_for_session("work"), 51184);
        assert_eq!(get_port_for_session(""), 49152);
    }

    // === Daemon Version Mismatch Detection Tests ===

    #[test]
    fn test_daemon_version_matches_same_version() {
        let dir = std::env::temp_dir().join("ab-test-version-match");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, env!("CARGO_PKG_VERSION"));

        assert!(daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_different_version() {
        let dir = std::env::temp_dir().join("ab-test-version-mismatch");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.0.0-old");

        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_file(&version_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_version_matches_no_file() {
        let dir = std::env::temp_dir().join("ab-test-version-nofile");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        // No version file: treated as mismatch so stale pre-version-tracking
        // daemons (including Node.js era) are always restarted.
        assert!(!daemon_version_matches("test-session"));

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_executable_sha_matches_same_sha() {
        let dir = std::env::temp_dir().join("ab-test-sha-match");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE",
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let sha_path = dir.join("test-session.sha256");
        let _ = fs::write(&sha_path, "abc123");

        assert!(daemon_executable_sha_matches("test-session", "abc123"));

        let _ = fs::remove_file(&sha_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_executable_sha_rejects_different_sha() {
        let dir = std::env::temp_dir().join("ab-test-sha-mismatch");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE",
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let sha_path = dir.join("test-session.sha256");
        let _ = fs::write(&sha_path, "old-sha");

        assert!(!daemon_executable_sha_matches("test-session", "new-sha"));

        let _ = fs::remove_file(&sha_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_executable_sha_missing_is_stale_by_default() {
        let dir = std::env::temp_dir().join("ab-test-sha-missing");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE",
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        assert!(!daemon_executable_sha_matches("test-session", "new-sha"));

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_executable_sha_missing_can_allow_legacy_reuse() {
        let dir = std::env::temp_dir().join("ab-test-sha-missing-legacy");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE",
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        _guard.set("AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE", "1");

        assert!(daemon_executable_sha_matches("test-session", "new-sha"));

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_daemon_executable_sha_pending_is_startup_grace_only() {
        let dir = std::env::temp_dir().join("ab-test-sha-pending");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            "AGENT_BROWSER_ALLOW_LEGACY_DAEMON_SHA_REUSE",
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let sha_path = dir.join("test-session.sha256");
        let _ = fs::write(&sha_path, "pending");
        assert!(daemon_executable_sha_matches("test-session", "new-sha"));

        let _ = fs::write(&sha_path, "old-sha");
        assert!(!daemon_executable_sha_matches("test-session", "new-sha"));

        let _ = fs::remove_file(&sha_path);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_cleanup_stale_files_removes_version_executable_sha_and_process_identity() {
        let dir = std::env::temp_dir().join("ab-test-cleanup-version");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        _guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");

        let version_path = dir.join("test-session.version");
        let _ = fs::write(&version_path, "0.1.0");
        let sha_path = dir.join("test-session.sha256");
        let _ = fs::write(&sha_path, "old-sha");
        let identity_path = dir.join("test-session.identity.json");
        let _ = fs::write(&identity_path, "{}");
        assert!(version_path.exists());
        assert!(sha_path.exists());
        assert!(identity_path.exists());

        cleanup_stale_files("test-session");
        assert!(!version_path.exists());
        assert!(!sha_path.exists());
        assert!(!identity_path.exists());

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn p117_runtime_lane_cleanup_preserves_shared_host_control_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "ab-test-runtime-lane-cleanup-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");

        for suffix in ["pid", "version", "sha256", "token", "identity.json", "sock"] {
            fs::write(dir.join(format!("runtime-host.{suffix}")), "owned").unwrap();
        }
        fs::write(dir.join("logical-lane.stream"), "41001").unwrap();

        cleanup_stale_files("logical-lane");

        for suffix in ["pid", "version", "sha256", "token", "identity.json", "sock"] {
            assert!(dir.join(format!("runtime-host.{suffix}")).exists());
        }
        assert!(!dir.join("logical-lane.stream").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn p117_unreachable_live_runtime_host_refuses_duplicate_launch() {
        let dir = std::env::temp_dir().join(format!(
            "ab-test-runtime-host-live-fence-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");

        let executable = std::env::current_exe().unwrap();
        let identity = crate::process_identity::capture_process_identity(
            std::process::id(),
            Some(&executable),
            None,
        )
        .unwrap();
        write_daemon_process_identity("logical-lane", &identity).unwrap();
        fs::write(dir.join("runtime-host.pid"), identity.pid.to_string()).unwrap();
        fs::write(dir.join("runtime-host.sock"), "owned").unwrap();

        let error = prepare_unreachable_endpoint_for_launch("logical-lane").unwrap_err();
        assert!(error.contains("refusing a duplicate host"));
        assert!(dir.join("runtime-host.pid").exists());
        assert!(dir.join("runtime-host.identity.json").exists());
        assert!(dir.join("runtime-host.sock").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn unreachable_exited_runtime_host_clears_only_exact_stale_metadata() {
        let dir = std::env::temp_dir().join(format!(
            "agent-browser-stale-runtime-host-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        guard.remove("XDG_RUNTIME_DIR");
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");

        let identity = RecordedProcessIdentity {
            pid: u32::MAX,
            start_token: "linux:missing-runtime-host".to_string(),
            executable_path: Some("/opt/agent-browser".to_string()),
            browser_family: None,
        };
        write_daemon_process_identity("logical-lane", &identity).unwrap();
        fs::write(dir.join("runtime-host.pid"), identity.pid.to_string()).unwrap();
        fs::write(dir.join("runtime-host.sock"), "stale").unwrap();

        prepare_unreachable_endpoint_for_launch("logical-lane").unwrap();

        assert!(!get_daemon_identity_path("logical-lane").exists());
        assert!(!dir.join("runtime-host.pid").exists());
        assert!(!dir.join("runtime-host.sock").exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn test_apply_runtime_host_env_forwards_lane_and_keychain_settings() {
        let remote_env_guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "AGENT_BROWSER_REMOTE_VIEW_PROVIDER",
            "AGENT_BROWSER_REMOTE_VIEW_URL",
            "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
            "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
            "AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME",
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
            "AGENT_BROWSER_REMOTE_HEADED_DISPLAY",
        ]);
        remote_env_guard.set(
            "AGENT_BROWSER_SOCKET_DIR",
            "/run/user/1000/agent-browser/runtime-hosts/selected",
        );
        remote_env_guard.set("AGENT_BROWSER_REMOTE_VIEW_PROVIDER", "rdp_gateway");
        remote_env_guard.set("AGENT_BROWSER_REMOTE_VIEW_URL", "/guacamole/#/client/test");
        remote_env_guard.set(
            "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
            "/guacamole/#/client/test-frame",
        );
        remote_env_guard.set(
            "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
            "/guacamole/#/client/test-external",
        );
        remote_env_guard.set("AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID", "route-test");
        remote_env_guard.set("AGENT_BROWSER_GUACAMOLE_CONNECTION_ID", "test");
        remote_env_guard.set("AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME", "Test Browser");
        remote_env_guard.set(
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
            "manual_attached_desktop",
        );
        remote_env_guard.set("AGENT_BROWSER_REMOTE_HEADED_DISPLAY", ":10");
        let mut cmd = Command::new("env");
        let opts = DaemonOptions {
            no_launch: false,
            headed: false,
            debug: false,
            leave_open: false,
            executable_path: Some("/opt/chromium-stealthcdp/chrome"),
            executable_path_source: Some("manifest"),
            extensions: &[],
            args: None,
            user_agent: None,
            runtime_profile: None,
            proxy: None,
            proxy_bypass: None,
            proxy_username: None,
            proxy_password: None,
            ignore_https_errors: false,
            allow_file_access: false,
            profile: None,
            state: None,
            provider: None,
            device: None,
            session_name: None,
            download_path: None,
            allowed_domains: None,
            action_policy: None,
            confirm_actions: None,
            engine: None,
            use_real_keychain: true,
            keychain_password: Some("secret"),
            auto_connect: false,
            idle_timeout: None,
            service_reconcile_interval_ms: Some(1234),
            service_job_timeout_ms: Some(5678),
            service_monitor_interval_ms: Some(9012),
            service_recovery_retry_budget: 9,
            service_recovery_base_backoff_ms: 250,
            service_recovery_max_backoff_ms: 10_000,
            service_recovery_retry_budget_source: "cli",
            service_recovery_base_backoff_ms_source: "cli",
            service_recovery_max_backoff_ms_source: "cli",
            default_timeout: None,
            cdp: None,
            runtime_attach_managed: false,
            no_auto_dialog: false,
            allow_stale_daemon_handoff: false,
        };

        apply_runtime_host_env(&mut cmd, "default", &opts);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|s| s.to_string_lossy().into_owned()),
                )
            })
            .collect();

        assert!(envs
            .iter()
            .any(|(k, v)| { k == "AGENT_BROWSER_USE_REAL_KEYCHAIN" && v.as_deref() == Some("1") }));
        assert!(envs.iter().any(|(k, v)| {
            k == crate::runtime_host::RUNTIME_HOST_PROCESS_ENV && v.as_deref() == Some("1")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SOCKET_DIR"
                && v.as_deref() == Some("/run/user/1000/agent-browser/runtime-hosts/selected")
        }));
        assert!(!envs.iter().any(|(k, _)| k == "AGENT_BROWSER_DAEMON"));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_EXECUTABLE_PATH"
                && v.as_deref() == Some("/opt/chromium-stealthcdp/chrome")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_EXECUTABLE_PATH_SOURCE" && v.as_deref() == Some("manifest")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_KEYCHAIN_PASSWORD" && v.as_deref() == Some("secret")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECONCILE_INTERVAL_MS" && v.as_deref() == Some("1234")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_JOB_TIMEOUT_MS" && v.as_deref() == Some("5678")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_MONITOR_INTERVAL_MS" && v.as_deref() == Some("9012")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_RETRY_BUDGET" && v.as_deref() == Some("9")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_BASE_BACKOFF_MS" && v.as_deref() == Some("250")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_MAX_BACKOFF_MS" && v.as_deref() == Some("10000")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_RETRY_BUDGET_SOURCE" && v.as_deref() == Some("cli")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_BASE_BACKOFF_MS_SOURCE"
                && v.as_deref() == Some("cli")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_SERVICE_RECOVERY_MAX_BACKOFF_MS_SOURCE"
                && v.as_deref() == Some("cli")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_VIEW_PROVIDER" && v.as_deref() == Some("rdp_gateway")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_VIEW_URL" && v.as_deref() == Some("/guacamole/#/client/test")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL"
                && v.as_deref() == Some("/guacamole/#/client/test-frame")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL"
                && v.as_deref() == Some("/guacamole/#/client/test-external")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID" && v.as_deref() == Some("route-test")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_GUACAMOLE_CONNECTION_ID" && v.as_deref() == Some("test")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME" && v.as_deref() == Some("Test Browser")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER"
                && v.as_deref() == Some("manual_attached_desktop")
        }));
        assert!(envs.iter().any(|(k, v)| {
            k == "AGENT_BROWSER_REMOTE_HEADED_DISPLAY" && v.as_deref() == Some(":10")
        }));
    }

    #[test]
    fn test_cleanup_stale_files_removes_auth_token() {
        let dir = std::env::temp_dir().join("ab-test-cleanup-token");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            "XDG_RUNTIME_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        _guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");

        let token_path = dir.join("test-session.token");
        let _ = fs::write(&token_path, "secret");
        assert!(token_path.exists());

        cleanup_stale_files("test-session");
        assert!(!token_path.exists());

        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn test_attach_daemon_auth_token_injects_reserved_field() {
        let dir = std::env::temp_dir().join("ab-test-auth-token");
        let _ = fs::create_dir_all(&dir);
        let _guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR", "XDG_RUNTIME_DIR"]);
        _guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());

        let token_path = dir.join("test-session.token");
        let _ = fs::write(&token_path, "secret-token");

        let cmd = serde_json::json!({ "id": "1", "action": "ping" });
        let authenticated = attach_daemon_auth_token(&cmd, "test-session").unwrap();

        assert_eq!(authenticated["id"], "1");
        assert_eq!(authenticated["action"], "ping");
        assert_eq!(authenticated[DAEMON_AUTH_FIELD], "secret-token");

        let _ = fs::remove_file(&token_path);
        let _ = fs::remove_dir(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn daemon_executable_identity_fast_path_detects_replaced_binary() {
        let dir = std::env::temp_dir().join(format!(
            "ab-test-daemon-executable-identity-{}",
            std::process::id()
        ));
        let proc_root = dir.join("proc");
        let pid_path = dir.join("session.pid");
        let current_executable = dir.join("agent-browser-current");
        let replacement_executable = dir.join("agent-browser-replacement");
        let daemon_executable = proc_root.join("42/exe");
        let _ = fs::create_dir_all(daemon_executable.parent().unwrap());
        fs::write(&pid_path, "42").unwrap();
        fs::write(&current_executable, "same bytes").unwrap();
        fs::write(&replacement_executable, "same bytes").unwrap();
        std::os::unix::fs::symlink(&current_executable, &daemon_executable).unwrap();

        assert_eq!(
            daemon_process_uses_executable(&pid_path, &current_executable, &proc_root),
            Some(true)
        );

        fs::remove_file(&daemon_executable).unwrap();
        std::os::unix::fs::symlink(&replacement_executable, &daemon_executable).unwrap();
        assert_eq!(
            daemon_process_uses_executable(&pid_path, &current_executable, &proc_root),
            Some(false)
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
