//! Linux user-service supervision for named daemon sessions.

#[cfg(target_os = "linux")]
pub(crate) mod ordinary_provision;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::io::Read;
#[cfg(target_os = "linux")]
use std::io::{Seek, SeekFrom};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
#[cfg(not(target_os = "linux"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::connection::{
    daemon_ready, generate_daemon_auth_token, get_socket_dir, register_runtime_lane_config,
    send_command,
};
use crate::validation::is_valid_session_name;

const SUPERVISOR_SCHEMA_VERSION: &str = "agent-browser.session-supervisor.v1";
const SUPERVISOR_UNIT_NAME: &str = "agent-browser-runtime-host.service";
const SYSTEMCTL_TIMEOUT: Duration = Duration::from_secs(5);
const SYSTEMCTL_POLL_INTERVAL: Duration = Duration::from_millis(25);
#[cfg(not(target_os = "linux"))]
static SYSTEMCTL_OUTPUT_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSupervisorManifest {
    pub schema_version: String,
    pub session: String,
    pub executable_path: String,
    pub executable_sha256: String,
    pub stream_port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_config_path: Option<String>,
    pub provenance: SessionSupervisorProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionSupervisorProvenance {
    pub package_version: String,
    pub installed_at: String,
    pub installed_by: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionSupervisorPaths {
    pub manifest_dir: PathBuf,
    pub unit_dir: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SystemdUnitObservation {
    load_state: String,
    unit_file_state: String,
    active_state: String,
    sub_state: String,
    result: String,
    restart_count: u64,
    main_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionSupervisorStatus {
    schema_version: &'static str,
    session: String,
    unit: String,
    state: &'static str,
    ready: bool,
    manifest_path: String,
    manifest: Option<SessionSupervisorManifest>,
    load_state: Option<String>,
    active_state: Option<String>,
    sub_state: Option<String>,
    result: Option<String>,
    restart_count: Option<u64>,
    main_pid: Option<u32>,
    stream_port: Option<u16>,
    published_stream_port: Option<u16>,
    stream_reachable: bool,
    executable_matches: bool,
    issues: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct InstallRequest {
    session: String,
    stream_port: u16,
    runtime_profile: Option<String>,
    service_config_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RuntimeHostSupervisorObservation {
    pub(crate) unit: String,
    pub(crate) manifests: Vec<SessionSupervisorManifest>,
    pub(crate) load_state: String,
    pub(crate) unit_file_state: String,
    pub(crate) active_state: String,
    pub(crate) sub_state: String,
    pub(crate) result: String,
    pub(crate) restart_count: u64,
    pub(crate) main_pid: Option<u32>,
    pub(crate) executable_matches: bool,
    pub(crate) reachable_stream_ports: Vec<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RecoverHostRequest {
    DryRun,
    Apply {
        expected_plan_digest: String,
        term_only: bool,
    },
    Resume {
        transaction_id: String,
        expected_revision: u64,
    },
}

pub(crate) fn validate_manifest(manifest: &SessionSupervisorManifest) -> Result<(), String> {
    if manifest.schema_version != SUPERVISOR_SCHEMA_VERSION {
        return Err(format!(
            "invalid_manifest: expected schema version {SUPERVISOR_SCHEMA_VERSION}"
        ));
    }
    if !is_valid_session_name(&manifest.session) {
        return Err("invalid_manifest: invalid session name".to_string());
    }
    if manifest.stream_port < 1024 {
        return Err("invalid_manifest: stream port must be between 1024 and 65535".to_string());
    }
    validate_absolute_text_path(&manifest.executable_path, "executable path")?;
    if manifest.executable_sha256.len() != 64
        || !manifest
            .executable_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("invalid_manifest: executable SHA-256 is invalid".to_string());
    }
    if let Some(runtime_profile) = manifest.runtime_profile.as_deref() {
        if !is_valid_session_name(runtime_profile) {
            return Err("invalid_manifest: runtime profile is invalid".to_string());
        }
    }
    if let Some(config_path) = manifest.service_config_path.as_deref() {
        validate_absolute_text_path(config_path, "service config path")?;
    }
    if manifest.provenance.package_version.trim().is_empty()
        || manifest.provenance.installed_at.trim().is_empty()
        || manifest.provenance.installed_by.trim().is_empty()
    {
        return Err("invalid_manifest: provenance is incomplete".to_string());
    }
    Ok(())
}

const DEFAULT_MEMORY_HIGH: &str = "25%";
const RESOURCE_ENVIRONMENT: [(&str, u64); 3] = [
    ("AGENT_BROWSER_HOST_MEMORY_RESERVE_BYTES", u64::MAX),
    ("AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS", 60_000),
    ("AGENT_BROWSER_TERMINAL_HISTORY_LIMIT", u64::MAX),
];

#[derive(Debug, PartialEq, Eq)]
struct UnitResources {
    memory_high: String,
    environment: Vec<(&'static str, String)>,
}

pub(crate) fn render_unit(executable_path: &str) -> Result<String, String> {
    render_unit_from_env(executable_path, |name| env::var(name))
}

fn render_unit_from_env(
    executable_path: &str,
    read_env: impl Fn(&str) -> Result<String, env::VarError>,
) -> Result<String, String> {
    validate_absolute_text_path(executable_path, "executable path")?;
    // Soft throttling is configurable; no default hard cap kills active work.
    let memory_high = match read_env("AGENT_BROWSER_RUNTIME_MEMORY_HIGH_BYTES") {
        Ok(value) => parse_memory_high_bytes(&value)?.to_string(),
        Err(env::VarError::NotPresent) => DEFAULT_MEMORY_HIGH.to_owned(),
        Err(_) => return Err("runtime_memory_high_invalid".into()),
    };
    let mut environment = Vec::new();
    for (name, maximum) in RESOURCE_ENVIRONMENT {
        match read_env(name) {
            Ok(value) => {
                let number = parse_resource_environment(name, maximum, &value)?;
                environment.push((name, number.to_string()));
            }
            Err(env::VarError::NotPresent) => {}
            Err(_) => return Err(format!("runtime_resource_config_invalid:{name}")),
        }
    }
    Ok(render_unit_with_resources(
        executable_path,
        &UnitResources {
            memory_high,
            environment,
        },
    ))
}

fn parse_memory_high_bytes(value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| "runtime_memory_high_invalid".into())
}

fn parse_resource_environment(name: &str, maximum: u64, value: &str) -> Result<u64, String> {
    value
        .parse::<u64>()
        .ok()
        .filter(|number| *number <= maximum)
        .ok_or_else(|| format!("runtime_resource_config_invalid:{name}"))
}

/// Keep private temporary storage alive independently of the host process.
/// Retained browsers keep the bind mount after host retirement; systemd must
/// not unlink its backing directory as it does for PrivateTmp.
/// Keep retained child processes alive across host retirement as well; their
/// lifetime is governed by explicit ownership-scoped cleanup instead of the
/// service cgroup's stop operation.
fn render_unit_with_resources(executable_path: &str, resources: &UnitResources) -> String {
    let executable = systemd_quote(executable_path);
    let memory_high = &resources.memory_high;
    let mut resource_environment = String::new();
    for (name, value) in &resources.environment {
        resource_environment.push_str(&format!("Environment={name}={value}\n"));
    }
    format!(
        "[Unit]\nDescription=Agent Browser user runtime host\nStartLimitIntervalSec=60\nStartLimitBurst=5\n\n[Service]\nType=simple\nExecStart={executable} session supervisor run-host\nRestart=on-failure\nRestartSec=2\nUnsetEnvironment={}\nKillMode=process\nMemoryHigh={memory_high}\nMemoryMax=infinity\n{resource_environment}NoNewPrivileges=true\nPrivateTmp=false\nStateDirectory=agent-browser/runtime-tmp/%N/tmp agent-browser/runtime-tmp/%N/var-tmp\nStateDirectoryMode=0700\nBindPaths=%S/agent-browser/runtime-tmp/%N/tmp:/tmp %S/agent-browser/runtime-tmp/%N/var-tmp:/var/tmp\n\n[Install]\nWantedBy=default.target\n",
        crate::native::daemon::DEV_TRANSITION_ENV
    )
}

#[cfg(any(target_os = "linux", test))]
fn parse_installed_unit_resources(unit: &str) -> Result<UnitResources, String> {
    let mut memory_high = None;
    let mut environment = Vec::new();
    for line in unit.lines().map(str::trim) {
        if line.starts_with(['#', ';']) {
            continue;
        }
        // The installer emits complete directives on individual lines.
        if line.ends_with('\\') {
            return Err("unsupported unit line continuation".into());
        }
        let Some((directive, value)) = line.split_once('=') else {
            continue;
        };
        match directive.trim_end() {
            "MemoryHigh" => {
                if memory_high.is_some() {
                    return Err("duplicate MemoryHigh".into());
                }
                let value = value.trim();
                if value != DEFAULT_MEMORY_HIGH {
                    parse_memory_high_bytes(value)?;
                }
                memory_high = Some(value.to_owned());
            }
            "Environment" => {
                let assignment = value.trim();
                let Some((name, value)) = assignment.split_once('=') else {
                    return Err("unsupported Environment directive".into());
                };
                if let Some((name, maximum)) = RESOURCE_ENVIRONMENT
                    .into_iter()
                    .find(|(allowed, _)| *allowed == name)
                {
                    parse_resource_environment(name, maximum, value)?;
                    environment.push((name, value.to_owned()));
                } else if assignment.split_ascii_whitespace().any(|word| {
                    word.trim_start_matches(['"', '\''])
                        .split_once('=')
                        .is_some_and(|(name, _)| {
                            RESOURCE_ENVIRONMENT
                                .iter()
                                .any(|(allowed, _)| *allowed == name)
                        })
                }) {
                    return Err("unsupported allowlisted Environment assignment".into());
                }
            }
            _ => {}
        }
    }
    Ok(UnitResources {
        memory_high: memory_high.ok_or("missing MemoryHigh")?,
        environment,
    })
}

#[cfg(target_os = "linux")]
fn read_installed_unit_resources(path: &Path) -> Result<Option<UnitResources>, String> {
    match fs::read_to_string(path) {
        Ok(unit) => parse_installed_unit_resources(&unit).map(Some),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("could not read installed unit: {error}")),
    }
}

fn render_legacy_forwarder_unit(executable_path: &str) -> Result<String, String> {
    validate_absolute_text_path(executable_path, "executable path")?;
    let executable = systemd_quote(executable_path);
    Ok(format!(
        "[Unit]\nDescription=Agent Browser runtime lane compatibility adapter %i\nRequires={SUPERVISOR_UNIT_NAME}\nAfter={SUPERVISOR_UNIT_NAME}\n\n[Service]\nType=oneshot\nExecStart={executable} session supervisor run-lane %i\nRemainAfterExit=yes\nNoNewPrivileges=true\nPrivateTmp=true\n\n[Install]\nWantedBy=default.target\n"
    ))
}

pub(crate) fn manifest_path(paths: &SessionSupervisorPaths, session: &str) -> PathBuf {
    paths.manifest_dir.join(format!("{session}.json"))
}

pub(crate) fn unit_path(paths: &SessionSupervisorPaths) -> PathBuf {
    paths.unit_dir.join(SUPERVISOR_UNIT_NAME)
}

fn selected_runtime_drop_in_path(paths: &SessionSupervisorPaths) -> PathBuf {
    paths
        .unit_dir
        .join(format!("{SUPERVISOR_UNIT_NAME}.d"))
        .join("selected-runtime.conf")
}

fn render_selected_runtime_drop_in(socket_dir: &Path) -> Result<String, String> {
    let socket_dir = socket_dir
        .to_str()
        .ok_or_else(|| "selected runtime socket directory is not UTF-8".to_string())?;
    validate_absolute_text_path(socket_dir, "selected runtime socket directory")?;
    Ok(format!(
        "[Service]\nEnvironment=AGENT_BROWSER_SOCKET_DIR={}\n",
        systemd_quote(socket_dir)
    ))
}

fn write_selected_runtime_drop_in(
    paths: &SessionSupervisorPaths,
    socket_dir: &Path,
) -> Result<(), String> {
    let contents = render_selected_runtime_drop_in(socket_dir)?;
    let drop_in = selected_runtime_drop_in_path(paths);
    if let Some(parent) = drop_in.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("could not create supervisor drop-in directory: {error}"))?;
    }
    replace_file(&drop_in, contents.as_bytes(), false)
}

fn legacy_unit_path(paths: &SessionSupervisorPaths) -> PathBuf {
    paths.unit_dir.join("agent-browser-session@.service")
}

fn validate_absolute_text_path(value: &str, label: &str) -> Result<(), String> {
    if value.contains(['\n', '\r', '\0']) || !Path::new(value).is_absolute() {
        return Err(format!(
            "invalid_manifest: {label} must be an absolute path"
        ));
    }
    Ok(())
}

fn systemd_quote(value: &str) -> String {
    let escaped = value
        .replace('%', "%%")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

#[derive(Debug)]
enum SupervisorCommandError {
    General(String),
    LanePreflight(Vec<LanePreflight>),
}

impl From<String> for SupervisorCommandError {
    fn from(error: String) -> Self {
        Self::General(error)
    }
}

impl SupervisorCommandError {
    fn diagnostic(&self) -> Value {
        match self {
            Self::General(error) => json!({
                "success": false,
                "type": "session_supervisor_error",
                "error": error,
            }),
            Self::LanePreflight(lanes) => {
                let occupied = lanes
                    .iter()
                    .any(|lane| matches!(lane.state, LanePreflightState::Occupied { .. }));
                let (kind, message) = if occupied {
                    (
                        "lane_port_occupied",
                        "A configured lane port is already occupied.",
                    )
                } else {
                    (
                        "lane_preflight_failed",
                        "A configured lane did not pass preflight.",
                    )
                };
                json!({
                    "success": false,
                    "type": kind,
                    "error": message,
                    "lanes": lanes,
                })
            }
        }
    }
}

pub(crate) fn run_session_supervisor(args: &[String], json_mode: bool) -> i32 {
    let result = match supervisor_operation(args) {
        Some((_, "run-host")) if cfg!(target_os = "linux") => default_paths()
            .map_err(SupervisorCommandError::from)
            .and_then(|paths| run_supervised_host(&paths)),
        _ => run_session_supervisor_inner(args).map_err(SupervisorCommandError::from),
    };
    match result {
        Ok(report) => {
            if json_mode {
                println!(
                    "{}",
                    serde_json::to_string(&json!({ "success": true, "data": report }))
                        .unwrap_or_else(|_| "{\"success\":false}".to_string())
                );
            } else {
                print_text_report(&report);
            }
            0
        }
        Err(error) => {
            if json_mode {
                println!("{}", error.diagnostic());
            } else {
                match error {
                    SupervisorCommandError::General(message) => eprintln!("{message}"),
                    SupervisorCommandError::LanePreflight(lanes) => {
                        for lane in lanes {
                            eprintln!("{}", lane.text_line());
                        }
                    }
                }
            }
            1
        }
    }
}

fn supervisor_operation(args: &[String]) -> Option<(usize, &str)> {
    let base = args
        .windows(2)
        .position(|window| window[0] == "session" && window[1] == "supervisor")?;
    Some((base, args.get(base + 2)?.as_str()))
}

fn run_session_supervisor_inner(args: &[String]) -> Result<Value, String> {
    if !cfg!(target_os = "linux") {
        return Err("unsupported: named session supervision currently requires Linux".to_string());
    }
    let (base, operation) = supervisor_operation(args).ok_or_else(supervisor_usage)?;
    #[cfg(target_os = "linux")]
    if operation == "run-ordinary-host" {
        if base != 0 {
            return Err("ordinary_startup_unit_arguments_invalid".into());
        }
        return ordinary_provision::run_ordinary_entry(&args[3..]);
    }
    let paths = default_paths()?;
    if operation == "recover-host" {
        return match parse_recover_host_request(args, base)? {
            RecoverHostRequest::DryRun => {
                crate::runtime_host_supervisor_takeover::plan_supervisor_takeover()
                    .and_then(|plan| serde_json::to_value(plan).map_err(|error| error.to_string()))
            }
            RecoverHostRequest::Apply {
                expected_plan_digest,
                term_only,
            } => crate::runtime_host_supervisor_takeover::apply_supervisor_takeover(
                &expected_plan_digest,
                term_only,
            )
            .and_then(|outcome| serde_json::to_value(outcome).map_err(|error| error.to_string())),
            RecoverHostRequest::Resume {
                transaction_id,
                expected_revision,
            } => crate::runtime_host_supervisor_takeover::resume_supervisor_takeover(
                &transaction_id,
                expected_revision,
            )
            .and_then(|outcome| serde_json::to_value(outcome).map_err(|error| error.to_string())),
        };
    }
    let session = args
        .get(base + 3)
        .map(String::as_str)
        .ok_or_else(supervisor_usage)?;
    if !is_valid_session_name(session) {
        return Err(crate::validation::session_name_error(session));
    }
    match operation {
        "install" | "prepare" => {
            let request = parse_install_request(args, base, session)?;
            install_supervisor(&paths, &request, operation == "prepare")
        }
        "status" => status_report(&paths, session).map(|report| json!(report)),
        "remove" => remove_supervisor(&paths, session),
        "run-lane" => run_supervised_lane(&paths, session),
        _ => Err(supervisor_usage()),
    }
}

fn supervisor_usage() -> String {
    "Usage: agent-browser session supervisor <install|prepare|status|remove> <session> [--stream-port <port>] [--runtime-profile <id>] [--config <path>]\n       agent-browser session supervisor recover-host <--dry-run|--apply> [--expected-plan-digest <sha256>] [--term-only]\n       agent-browser session supervisor recover-host --resume --transaction-id <id> --expected-revision <revision>".to_string()
}

fn parse_install_request(
    args: &[String],
    base: usize,
    session: &str,
) -> Result<InstallRequest, String> {
    let mut stream_port = None;
    let mut runtime_profile = None;
    let mut service_config_path = None;
    let mut index = base + 4;
    while index < args.len() {
        let option = args[index].as_str();
        let destination = match option {
            "--stream-port" => &mut stream_port,
            "--runtime-profile" => &mut runtime_profile,
            "--config" => &mut service_config_path,
            "--json" => {
                index += 1;
                continue;
            }
            unknown => return Err(format!("unknown session supervisor option: {unknown}")),
        };
        if destination.is_some() {
            return Err(format!("session supervisor option repeated: {option}"));
        }
        index += 1;
        *destination = Some(
            args.get(index)
                .filter(|value| !value.starts_with("--"))
                .cloned()
                .ok_or_else(|| format!("{option} requires a value"))?,
        );
        index += 1;
    }
    let stream_port = stream_port
        .ok_or_else(|| "session supervisor install requires --stream-port <port>".to_string())?
        .parse::<u16>()
        .map_err(|_| "invalid stream port".to_string())?;
    let request = InstallRequest {
        session: session.to_string(),
        stream_port,
        runtime_profile,
        service_config_path,
    };
    validate_install_request(&request)?;
    Ok(request)
}

fn parse_recover_host_request(args: &[String], base: usize) -> Result<RecoverHostRequest, String> {
    let mut dry_run = false;
    let mut apply = false;
    let mut resume = false;
    let mut term_only = false;
    let mut expected_plan_digest = None;
    let mut transaction_id = None;
    let mut expected_revision = None;
    let mut index = base + 3;
    while index < args.len() {
        match args[index].as_str() {
            "--dry-run" => dry_run = true,
            "--apply" => apply = true,
            "--resume" => resume = true,
            "--term-only" => term_only = true,
            "--expected-plan-digest" => {
                index += 1;
                expected_plan_digest = Some(
                    args.get(index)
                        .filter(|value| !value.starts_with("--"))
                        .cloned()
                        .ok_or_else(|| {
                            "--expected-plan-digest requires a SHA-256 value".to_string()
                        })?,
                );
            }
            "--transaction-id" => {
                index += 1;
                transaction_id = Some(
                    args.get(index)
                        .filter(|value| !value.starts_with("--"))
                        .cloned()
                        .ok_or_else(|| "--transaction-id requires a value".to_string())?,
                );
            }
            "--expected-revision" => {
                index += 1;
                expected_revision = Some(
                    args.get(index)
                        .filter(|value| !value.starts_with("--"))
                        .ok_or_else(|| "--expected-revision requires a value".to_string())?
                        .parse::<u64>()
                        .map_err(|_| "--expected-revision must be an integer".to_string())?,
                );
            }
            "--json" => {}
            unknown => return Err(format!("unknown session supervisor option: {unknown}")),
        }
        index += 1;
    }
    if usize::from(dry_run) + usize::from(apply) + usize::from(resume) != 1 {
        return Err(
            "recover-host requires exactly one of --dry-run, --apply, or --resume".to_string(),
        );
    }
    if term_only && !apply {
        return Err("--term-only is valid only with --apply".into());
    }
    if resume {
        if expected_plan_digest.is_some() {
            return Err("--expected-plan-digest is not valid with --resume".to_string());
        }
        return Ok(RecoverHostRequest::Resume {
            transaction_id: transaction_id
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| "recover-host --resume requires --transaction-id".to_string())?,
            expected_revision: expected_revision
                .ok_or_else(|| "recover-host --resume requires --expected-revision".to_string())?,
        });
    }
    if transaction_id.is_some() || expected_revision.is_some() {
        return Err(
            "--transaction-id and --expected-revision are valid only with --resume".to_string(),
        );
    }
    if dry_run {
        if expected_plan_digest.is_some() {
            return Err("--expected-plan-digest is valid only with --apply".to_string());
        }
        return Ok(RecoverHostRequest::DryRun);
    }
    let expected_plan_digest = expected_plan_digest.ok_or_else(|| {
        "recover-host --apply requires --expected-plan-digest <sha256>".to_string()
    })?;
    if expected_plan_digest.len() != 64
        || !expected_plan_digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("recover-host expected plan digest is not a SHA-256 value".to_string());
    }
    Ok(RecoverHostRequest::Apply {
        expected_plan_digest: expected_plan_digest.to_ascii_lowercase(),
        term_only,
    })
}

fn validate_install_request(request: &InstallRequest) -> Result<(), String> {
    if !is_valid_session_name(&request.session) {
        return Err(crate::validation::session_name_error(&request.session));
    }
    if request.stream_port < 1024 {
        return Err("stream port must be between 1024 and 65535".to_string());
    }
    if let Some(profile) = request.runtime_profile.as_deref() {
        if !is_valid_session_name(profile) {
            return Err("runtime profile must use a safe identifier".to_string());
        }
    }
    if let Some(config) = request.service_config_path.as_deref() {
        validate_absolute_text_path(config, "service config path")?;
    }
    Ok(())
}

pub(crate) fn default_paths() -> Result<SessionSupervisorPaths, String> {
    if let Some(root) = env::var_os("AGENT_BROWSER_SESSION_SUPERVISOR_ROOT") {
        let root = PathBuf::from(root);
        return Ok(SessionSupervisorPaths {
            manifest_dir: root.join("manifests"),
            unit_dir: root.join("units"),
        });
    }
    let home = dirs::home_dir().ok_or("Could not determine home directory")?;
    Ok(SessionSupervisorPaths {
        manifest_dir: home
            .join(".config")
            .join("agent-browser")
            .join("session-supervisors"),
        unit_dir: home.join(".config").join("systemd").join("user"),
    })
}

pub(crate) fn runtime_host_supervisor_observation(
) -> Result<RuntimeHostSupervisorObservation, String> {
    observe_runtime_host_supervisor(true)
}

#[cfg(target_os = "linux")]
pub(crate) fn runtime_host_supervisor_configuration(
) -> Result<RuntimeHostSupervisorObservation, String> {
    observe_runtime_host_supervisor(false)
}

fn observe_runtime_host_supervisor(
    probe_ports: bool,
) -> Result<RuntimeHostSupervisorObservation, String> {
    let paths = default_paths()?;
    let manifests = supervised_manifests(&paths)?;
    let first = manifests.first().ok_or_else(|| {
        "runtime_host_supervisor_empty: no lane manifests are installed".to_string()
    })?;
    let systemd = observe_systemd_unit(&first.session)?;
    let executable_matches = manifests
        .iter()
        .all(|manifest| verify_manifest_executable(manifest).is_ok());
    let mut reachable_stream_ports = manifests
        .iter()
        .filter(|manifest| probe_ports && loopback_port_reachable(manifest.stream_port))
        .map(|manifest| manifest.stream_port)
        .collect::<Vec<_>>();
    reachable_stream_ports.sort_unstable();
    Ok(RuntimeHostSupervisorObservation {
        unit: SUPERVISOR_UNIT_NAME.to_string(),
        manifests,
        load_state: systemd.load_state,
        unit_file_state: systemd.unit_file_state,
        active_state: systemd.active_state,
        sub_state: systemd.sub_state,
        result: systemd.result,
        restart_count: systemd.restart_count,
        main_pid: systemd.main_pid,
        executable_matches,
        reachable_stream_ports,
    })
}

pub(crate) fn start_runtime_host_supervisor_once() -> Result<(), String> {
    let observation = runtime_host_supervisor_observation()?;
    if observation.active_state == "active" && observation.main_pid.is_some() {
        return Ok(());
    }
    if observation.result == "start-limit-hit" {
        run_systemctl(&["--user", "reset-failed", SUPERVISOR_UNIT_NAME])?;
    }
    run_systemctl(&["--user", "start", SUPERVISOR_UNIT_NAME])
}

#[cfg(target_os = "linux")]
pub(crate) fn qualify_forward_recovery_lane(session: &str, stream_port: u16) -> Result<(), String> {
    let paths = default_paths()?;
    validate_install_request(&InstallRequest {
        session: session.into(),
        stream_port,
        runtime_profile: None,
        service_config_path: None,
    })?;
    if !supervised_manifests(&paths)?.is_empty()
        || (legacy_supervisor_is_installed(&paths)
            && observe_systemd_unit_named(&legacy_unit_name(session))?.active_state == "active")
    {
        return Err("forward_recovery_supervisor_lane_conflict".into());
    }
    let unit = observe_systemd_unit(session)?;
    if unit.main_pid.is_some() || !matches!(unit.active_state.as_str(), "inactive" | "failed") {
        return Err("forward_recovery_supervisor_active".into());
    }
    if loopback_port_reachable(stream_port) {
        return Err("forward_recovery_stream_port_busy".into());
    }
    Ok(())
}

fn install_supervisor(
    paths: &SessionSupervisorPaths,
    request: &InstallRequest,
    prepare_only: bool,
) -> Result<Value, String> {
    validate_install_request(request)?;
    let existing_manifests = supervised_manifests(paths)?;
    if let Some(conflict) = existing_manifests.iter().find(|manifest| {
        manifest.session != request.session && manifest.stream_port == request.stream_port
    }) {
        return Err(format!(
            "port_conflict: stream port {} is already assigned to supervised lane {}",
            request.stream_port, conflict.session
        ));
    }
    let mut legacy_sessions = existing_manifests
        .iter()
        .map(|manifest| manifest.session.clone())
        .collect::<Vec<_>>();
    legacy_sessions.push(request.session.clone());
    legacy_sessions.sort();
    legacy_sessions.dedup();
    for session in legacy_sessions {
        if legacy_supervisor_is_active(paths, &session)? {
            return Err(format!(
                "legacy_supervisor_transfer_required: {session} is still owned by an active per-session unit; use the runtime convergence transaction before enabling the shared host"
            ));
        }
    }
    let invoking_executable = env::current_exe()
        .map_err(|error| format!("could not resolve current executable: {error}"))?
        .canonicalize()
        .map_err(|error| format!("could not canonicalize current executable: {error}"))?;
    let accepted_selected_executable = accepted_workstation_selected_executable();
    let executable = accepted_selected_executable
        .clone()
        .unwrap_or(invoking_executable);
    let executable_path = executable.display().to_string();
    let executable_sha256 = sha256_file(&executable)?;
    if let Some(stale) = existing_manifests.iter().find(|manifest| {
        manifest.executable_path != executable_path
            || manifest.executable_sha256 != executable_sha256
    }) {
        if prepare_only || accepted_selected_executable.is_none() {
            return Err(format!(
                "runtime_host_convergence_required: supervised lane {} records another executable generation",
                stale.session
            ));
        }
    }
    let manifest = SessionSupervisorManifest {
        schema_version: SUPERVISOR_SCHEMA_VERSION.to_string(),
        session: request.session.clone(),
        executable_path,
        executable_sha256,
        stream_port: request.stream_port,
        runtime_profile: request.runtime_profile.clone(),
        service_config_path: request.service_config_path.clone(),
        provenance: SessionSupervisorProvenance {
            package_version: env!("CARGO_PKG_VERSION").to_string(),
            installed_at: current_timestamp(),
            installed_by: "agent-browser session supervisor install".to_string(),
        },
    };
    validate_manifest(&manifest)?;
    if prepare_only {
        if existing_manifests.iter().any(|lane| {
            lane.session == manifest.session
                && (lane.stream_port != manifest.stream_port
                    || lane.runtime_profile != manifest.runtime_profile
                    || lane.service_config_path != manifest.service_config_path)
        }) {
            return Err("runtime_host_prepare_lane_conflict".into());
        }
        let observation = observe_systemd_unit(&request.session)?;
        if observation.main_pid.is_some()
            || !matches!(observation.active_state.as_str(), "inactive" | "failed")
        {
            return Err("runtime_host_prepare_requires_stopped_supervisor".into());
        }
        let ingress = crate::runtime_host_ingress::RuntimeHostIngressRepository::new(
            crate::runtime_host_ingress::RuntimeHostIngressRepository::default_path(),
        )
        .load()?;
        let selected = ingress.selected_backend();
        let executable = Path::new(&manifest.executable_path);
        let generation = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name);
        if selected.topology != crate::runtime_host_ingress::RuntimeHostTopology::SingleHost
            || generation != Some(std::ffi::OsStr::new(&selected.generation_id))
            || ingress.boot_epoch_status() != crate::process_identity::BootEpochStatus::Current
            || ingress.active_transaction_id.is_some()
            || ingress.candidate_backend().is_some()
            || selected.binary_sha256 != manifest.executable_sha256
        {
            return Err("runtime_host_prepare_requires_current_selected_generation".into());
        }
        let settings =
            crate::workstation_install::runtime_executable_remote_view_settings(executable)?;
        if settings.is_none() {
            return Err("chromiumq_remote_view_not_configured".into());
        }
        // Pin the endpoint takeover expects even when the user manager starts
        // in a new boot, before the selected ingress process can be observed.
        write_selected_runtime_drop_in(paths, &selected.socket_dir)?;
    }
    write_manifest_and_unit(paths, &manifest)?;
    run_systemctl(&["--user", "daemon-reload"])?;
    let unit = unit_name(&request.session);
    if prepare_only {
        run_systemctl(&["--user", "enable", &unit])?;
    } else {
        run_systemctl(&["--user", "enable", "--now", &unit])?;
        admit_supervised_lane(&manifest)?;
    }
    Ok(json!({
        "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
        "state": if prepare_only { "prepared" } else { "installed" },
        "session": request.session,
        "unit": unit,
        "manifestPath": manifest_path(paths, &request.session),
        "streamPort": request.stream_port,
        "browserLaunched": false,
    }))
}

/// Rebinds durable lane manifests after the workstation candidate is accepted.
/// The selected transaction already owns every runtime lane, so the previous
/// user unit is stopped and left enabled for the next boot without starting a
/// second host beside the accepted candidate process.
pub(crate) fn rebind_supervisors_after_accepted_upgrade(
    executable: &Path,
) -> Result<Value, String> {
    rebind_supervisors(executable, false)
}

pub(crate) fn rebind_inactive_supervisors_after_accepted_upgrade(
    executable: &Path,
) -> Result<Value, String> {
    rebind_supervisors(executable, true)
}

fn rebind_supervisors(executable: &Path, require_inactive: bool) -> Result<Value, String> {
    let paths = default_paths()?;
    let manifests = supervised_manifests(&paths)?;
    if manifests.is_empty() {
        if require_inactive {
            return Err("runtime_host_takeover_recovery_no_supervised_lanes".into());
        }
        return Ok(json!({
            "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
            "state": "not_configured",
            "reboundCount": 0,
            "browserLaunched": false,
        }));
    }
    let executable = executable
        .canonicalize()
        .map_err(|error| format!("could not canonicalize selected executable: {error}"))?;
    let executable_path = executable.display().to_string();
    let executable_sha256 = sha256_file(&executable)?;
    let ingress = crate::runtime_host_ingress::RuntimeHostIngressRepository::new(
        crate::runtime_host_ingress::RuntimeHostIngressRepository::default_path(),
    )
    .load()?;
    let selected = ingress.selected_backend();
    if selected.binary_sha256 != executable_sha256 {
        return Err(
            "selected runtime ingress executable differs from accepted candidate".to_string(),
        );
    }
    let expected_drop_in = render_selected_runtime_drop_in(&selected.socket_dir)?;
    let already_rebound = manifests.iter().all(|manifest| {
        manifest.executable_path == executable_path
            && manifest.executable_sha256 == executable_sha256
    }) && fs::read_to_string(selected_runtime_drop_in_path(&paths))
        .is_ok_and(|current| current == expected_drop_in)
        && observe_systemd_unit(&manifests[0].session).is_ok_and(|unit| {
            unit.active_state == "active"
                && unit.sub_state == "running"
                && unit.main_pid == Some(selected.pid)
        });
    if already_rebound {
        return Ok(json!({
            "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
            "state": "already_rebound",
            "reboundCount": manifests.len(),
            "executablePath": executable_path,
            "socketDir": selected.socket_dir,
            "browserLaunched": false,
            "unitStarted": true,
        }));
    }
    let rebound = manifests
        .into_iter()
        .map(|mut manifest| {
            manifest.executable_path = executable_path.clone();
            manifest.executable_sha256 = executable_sha256.clone();
            manifest.provenance = SessionSupervisorProvenance {
                package_version: env!("CARGO_PKG_VERSION").to_string(),
                installed_at: current_timestamp(),
                installed_by: "accepted workstation upgrade".to_string(),
            };
            validate_manifest(&manifest)?;
            Ok(manifest)
        })
        .collect::<Result<Vec<_>, String>>()?;

    let unit = unit_name(&rebound[0].session);
    if require_inactive {
        let observation = observe_systemd_unit(&rebound[0].session)?;
        if observation.main_pid.is_some()
            || !matches!(observation.active_state.as_str(), "inactive" | "failed")
        {
            return Err("runtime_host_takeover_recovery_supervisor_changed".into());
        }
    } else {
        run_systemctl(&["--user", "stop", &unit])?;
    }
    for manifest in &rebound {
        write_manifest_and_unit(&paths, manifest)?;
    }
    write_selected_runtime_drop_in(&paths, &selected.socket_dir)?;
    reload_user_units()?;
    run_systemctl(&["--user", "enable", &unit])?;
    Ok(json!({
        "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
        "state": "rebound",
        "reboundCount": rebound.len(),
        "executablePath": executable_path,
        "socketDir": selected.socket_dir,
        "browserLaunched": false,
        "unitStarted": false,
    }))
}

/// Update the next-start configuration while the authenticated host keeps running.
#[cfg(target_os = "linux")]
pub(crate) fn rebind_running_candidate_manifests(
    paths: &SessionSupervisorPaths,
    expected: &[SessionSupervisorManifest],
    executable: &Path,
    executable_sha256: &str,
    socket_dir: &Path,
    recheck: impl Fn() -> Result<(), String>,
) -> Result<Vec<SessionSupervisorManifest>, String> {
    let executable_path = executable
        .to_str()
        .ok_or("reconcile_forward_invalid_executable")?;
    let provenance = SessionSupervisorProvenance {
        package_version: env!("CARGO_PKG_VERSION").to_owned(),
        installed_at: current_timestamp(),
        installed_by: "agent-browser reconcile-forward".to_owned(),
    };
    let mut rebound = expected.to_vec();
    for manifest in &mut rebound {
        manifest.executable_path = executable_path.to_owned();
        manifest.executable_sha256 = executable_sha256.to_owned();
        manifest.provenance = provenance.clone();
        validate_manifest(manifest)?;
    }
    let unit = match read_installed_unit_resources(&unit_path(paths))
        .map_err(|detail| format!("reconcile_forward_unit_resources_unproven:{detail}"))?
    {
        Some(resources) => render_unit_with_resources(executable_path, &resources),
        None => render_unit(executable_path)?,
    };
    let mut current = expected.to_vec();
    let verify = |expected: &[SessionSupervisorManifest]| -> Result<(), String> {
        recheck()?;
        if supervised_manifests(paths)? != expected {
            return Err("reconcile_forward_lane_executable_changed".into());
        }
        Ok(())
    };
    for (index, after) in rebound.iter().enumerate() {
        verify(&current)?;
        write_manifest_and_unit_with_rendered_unit(paths, after, Some(unit.as_bytes()))?;
        current[index] = after.clone();
    }
    verify(&rebound)?;
    write_selected_runtime_drop_in(paths, socket_dir)?;
    Ok(rebound)
}

/// A completed workstation transaction may rebind stale lane manifests to the
/// exact selected executable. A clean candidate rollback may use the preserved
/// selected generation only while its authenticated ingress receipt is still
/// current. Every other pre-acceptance state fails closed.
fn accepted_workstation_selected_executable() -> Option<PathBuf> {
    let Ok(status) = crate::workstation_install::workstation_upgrade_status_json() else {
        return None;
    };
    let root = env::var_os("AGENT_BROWSER_WORKSTATION_ROOT")
        .map(PathBuf::from)
        .or_else(dirs::home_dir);
    let root = root?;
    let selected = status.get("selectedGenerationId").and_then(Value::as_str)?;
    let selected_executable = root
        .join(".local/lib/agent-browser/generations")
        .join(selected)
        .join("bin/agent-browser");
    let Ok(selected_executable) = selected_executable.canonicalize() else {
        return None;
    };
    workstation_status_authorizes_supervisor_rebind(&status).then_some(selected_executable)
}

fn workstation_status_authorizes_supervisor_rebind(status: &Value) -> bool {
    if status.get("admissionDraining").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let accepted = status.get("ready").and_then(Value::as_bool) == Some(true)
        && status
            .pointer("/readiness/runtimeConvergenceReady")
            .and_then(Value::as_bool)
            == Some(true);
    if accepted {
        return true;
    }

    let Some(selected) = status.get("selectedGenerationId").and_then(Value::as_str) else {
        return false;
    };
    status
        .pointer("/latestTransaction/state")
        .and_then(Value::as_str)
        == Some("failed_preserved_old_generation")
        && status
            .pointer("/latestTransaction/terminalResult")
            .and_then(Value::as_str)
            == Some("old_generation_preserved")
        && status
            .pointer("/latestTransaction/oldGenerationId")
            .and_then(Value::as_str)
            == Some(selected)
        && status
            .pointer("/readiness/payloadReady")
            .and_then(Value::as_bool)
            == Some(true)
        && status
            .pointer("/readiness/selectedGenerationReady")
            .and_then(Value::as_bool)
            == Some(true)
        && status
            .pointer("/dashboardIngress/dashboardIngressReady")
            .and_then(Value::as_bool)
            == Some(true)
        && status
            .pointer("/dashboardIngress/operatorJourneyReady")
            .and_then(Value::as_bool)
            == Some(true)
        && status
            .pointer("/dashboardIngress/selectedBackend/generationId")
            .and_then(Value::as_str)
            == Some(selected)
        && status
            .pointer("/dashboardIngress/presentationReceipt/state")
            .and_then(Value::as_str)
            == Some("ready")
        && status
            .pointer("/dashboardIngress/presentationReceipt/coordinatorGeneration")
            .and_then(Value::as_str)
            == Some(selected)
}

fn legacy_supervisor_is_installed(paths: &SessionSupervisorPaths) -> bool {
    let template = legacy_unit_path(paths);
    template.is_file()
        && !fs::read_to_string(&template)
            .ok()
            .is_some_and(|unit| unit.contains("session supervisor run-lane %i"))
}

fn legacy_unit_name(session: &str) -> String {
    format!("agent-browser-session@{session}.service")
}

fn legacy_supervisor_is_active(
    paths: &SessionSupervisorPaths,
    session: &str,
) -> Result<bool, String> {
    if !legacy_supervisor_is_installed(paths) {
        return Ok(false);
    }
    let output = run_systemctl_output(&["--user", "is-active", &legacy_unit_name(session)])?;
    Ok(output.status.success() && String::from_utf8_lossy(&output.stdout).trim() == "active")
}

fn write_manifest_and_unit(
    paths: &SessionSupervisorPaths,
    manifest: &SessionSupervisorManifest,
) -> Result<(), String> {
    write_manifest_and_unit_with_rendered_unit(paths, manifest, None)
}

fn write_manifest_and_unit_with_rendered_unit(
    paths: &SessionSupervisorPaths,
    manifest: &SessionSupervisorManifest,
    rendered_unit: Option<&[u8]>,
) -> Result<(), String> {
    validate_manifest(manifest)?;
    fs::create_dir_all(&paths.manifest_dir)
        .map_err(|error| format!("could not create supervisor manifest directory: {error}"))?;
    fs::create_dir_all(&paths.unit_dir)
        .map_err(|error| format!("could not create systemd user directory: {error}"))?;
    set_directory_private(&paths.manifest_dir)?;
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|error| format!("could not encode supervisor manifest: {error}"))?;
    replace_file(
        &manifest_path(paths, &manifest.session),
        &[manifest_bytes.as_slice(), b"\n"].concat(),
        true,
    )?;
    let unit;
    let unit_bytes = match rendered_unit {
        Some(unit_bytes) => unit_bytes,
        None => {
            unit = render_unit(&manifest.executable_path)?;
            unit.as_bytes()
        }
    };
    replace_file(&unit_path(paths), unit_bytes, false)?;
    replace_file(
        &legacy_unit_path(paths),
        render_legacy_forwarder_unit(&manifest.executable_path)?.as_bytes(),
        false,
    )
}

fn remove_supervisor(paths: &SessionSupervisorPaths, session: &str) -> Result<Value, String> {
    let path = manifest_path(paths, session);
    let manifest = load_manifest(&path)?;
    if manifest.session != session {
        return Err("invalid_manifest: session does not match requested removal".to_string());
    }
    let unit = unit_name(session);
    env::set_var(crate::runtime_host::RUNTIME_HOST_ENV, "1");
    if daemon_ready(session) {
        let _ = send_command(
            json!({
                "id": format!("supervisor-remove-{session}"),
                "action": "close",
            }),
            session,
        );
    }
    let legacy_unit = format!("agent-browser-session@{session}.service");
    let _ = run_systemctl(&["--user", "disable", "--now", &legacy_unit]);
    fs::remove_file(&path)
        .map_err(|error| format!("could not remove supervisor manifest: {error}"))?;
    let remaining = supervised_manifests(paths)?;
    if remaining.is_empty() {
        run_systemctl(&["--user", "disable", "--now", &unit])?;
    }
    run_systemctl(&["--user", "daemon-reload"])?;
    Ok(json!({
        "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
        "state": "removed",
        "session": session,
        "unit": unit,
        "preserved": ["runtime_profiles", "browser_storage", "service_state", "unrelated_units"],
    }))
}

#[derive(Debug, Serialize)]
struct LanePreflight {
    session: String,
    port: u16,
    #[serde(flatten)]
    state: LanePreflightState,
}

impl LanePreflight {
    fn text_line(&self) -> String {
        let state = match &self.state {
            LanePreflightState::Available => "available".to_string(),
            LanePreflightState::Occupied { owner, .. } => format!("occupied (owner {owner})"),
            LanePreflightState::Error { error } => {
                format!("error ({})", error.replace(['\r', '\n'], " "))
            }
        };
        format!("Lane {} (port {}): {state}", self.session, self.port)
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum LanePreflightState {
    Available,
    Occupied {
        owner: &'static str,
        pid: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pid_reason: Option<&'static str>,
        exe_sha256: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        exe_sha256_reason: Option<&'static str>,
    },
    Error {
        error: String,
    },
}

fn preflight_supervised_lanes(
    manifests: &[SessionSupervisorManifest],
    verify_executable: impl Fn(&SessionSupervisorManifest) -> Result<(), String>,
) -> Result<(), SupervisorCommandError> {
    let lanes: Vec<_> = manifests
        .iter()
        .map(|manifest| {
            let executable = verify_executable(manifest);
            let state = match TcpListener::bind(("127.0.0.1", manifest.stream_port)) {
                Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                    occupied_lane_owner(manifest)
                }
                Err(error) => LanePreflightState::Error {
                    error: error.to_string(),
                },
                Ok(_) => match executable {
                    Ok(()) => LanePreflightState::Available,
                    Err(error) => LanePreflightState::Error { error },
                },
            };
            LanePreflight {
                session: manifest.session.clone(),
                port: manifest.stream_port,
                state,
            }
        })
        .collect();
    if lanes
        .iter()
        .any(|lane| !matches!(lane.state, LanePreflightState::Available))
    {
        return Err(SupervisorCommandError::LanePreflight(lanes));
    }
    Ok(())
}

/// Attribute a busy port only when existing process and listener evidence
/// agree. A failed bind alone proves occupancy and supplies no PID or digest.
fn occupied_lane_owner(manifest: &SessionSupervisorManifest) -> LanePreflightState {
    let verified = crate::connection::load_daemon_process_identity(&manifest.session)
        .ok()
        .and_then(|identity| {
            let pid = identity.pid;
            let proves_owner = || {
                crate::process_identity::recorded_process_is_running(&identity) == Ok(true)
                    && crate::runtime_host_supervisor_takeover::verify_tcp_listener_owner(
                        pid,
                        manifest.stream_port,
                    )
                    .is_ok()
            };
            if !proves_owner() {
                return None;
            }
            let digest = sha256_file(Path::new(&format!("/proc/{pid}/exe"))).ok();
            proves_owner().then_some((pid, digest))
        });
    match verified {
        Some((pid, exe_sha256)) => LanePreflightState::Occupied {
            owner: "verified",
            pid: Some(pid),
            pid_reason: None,
            exe_sha256_reason: exe_sha256
                .is_none()
                .then_some("listener_executable_unavailable"),
            exe_sha256,
        },
        None => LanePreflightState::Occupied {
            owner: "unverified",
            pid: None,
            pid_reason: Some("listener_owner_unproven"),
            exe_sha256: None,
            exe_sha256_reason: Some("listener_owner_unproven"),
        },
    }
}

fn run_supervised_host(paths: &SessionSupervisorPaths) -> Result<Value, SupervisorCommandError> {
    let manifests = supervised_manifests(paths)?;
    let manifest = manifests.first().ok_or_else(|| {
        "runtime_host_supervisor_empty: no lane manifests are installed".to_string()
    })?;
    let passive_start = env::var_os(crate::native::daemon::DEV_TRANSITION_ENV).is_some();
    if passive_start {
        for candidate in &manifests {
            verify_manifest_executable(candidate)?;
        }
    } else {
        preflight_supervised_lanes(&manifests, verify_manifest_executable)?;
        let executable = env::current_exe()
            .map_err(|error| format!("could not resolve current executable: {error}"))?;
        crate::workstation_install::load_supervised_runtime_remote_view(&executable)?;
    }
    env::set_var(crate::runtime_host::RUNTIME_HOST_ENV, "1");
    let token = generate_daemon_auth_token()?;
    for (name, value) in supervised_daemon_environment(manifest, &token) {
        env::set_var(name, value);
    }
    let runtime = crate::native::daemon::build_runtime(
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1),
    )?;
    runtime.block_on(crate::native::daemon::run_supervised_daemon(
        &manifest.session,
        &token,
    ))?;
    Ok(json!({
        "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
        "state": "stopped",
        "unit": SUPERVISOR_UNIT_NAME,
    }))
}

fn run_supervised_lane(paths: &SessionSupervisorPaths, session: &str) -> Result<Value, String> {
    let manifest = load_manifest(&manifest_path(paths, session))?;
    verify_manifest_executable(&manifest)?;
    admit_supervised_lane(&manifest)?;
    Ok(json!({
        "schemaVersion": SUPERVISOR_SCHEMA_VERSION,
        "state": "admitted",
        "session": session,
        "unit": SUPERVISOR_UNIT_NAME,
    }))
}

pub(crate) fn supervised_manifests(
    paths: &SessionSupervisorPaths,
) -> Result<Vec<SessionSupervisorManifest>, String> {
    if !paths.manifest_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut manifests = fs::read_dir(&paths.manifest_dir)
        .map_err(|error| format!("could not read supervisor manifests: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|value| value.to_str()) == Some("json"))
        .map(|entry| load_manifest(&entry.path()))
        .collect::<Result<Vec<_>, _>>()?;
    manifests.sort_by(|left, right| left.session.cmp(&right.session));
    let mut ports = std::collections::BTreeSet::new();
    for manifest in &manifests {
        if !ports.insert(manifest.stream_port) {
            return Err(format!(
                "port_conflict: supervised stream port {} is assigned more than once",
                manifest.stream_port
            ));
        }
    }
    Ok(manifests)
}

pub(crate) fn runtime_lane_config_from_manifest(
    manifest: &SessionSupervisorManifest,
) -> crate::runtime_host::RuntimeLaneConfig {
    crate::runtime_host::RuntimeLaneConfig {
        runtime_profile: manifest.runtime_profile.clone(),
        stream_port: Some(manifest.stream_port),
        ..Default::default()
    }
}

pub(crate) fn runtime_host_supervised_lane_configs(
) -> Result<Vec<(String, crate::runtime_host::RuntimeLaneConfig)>, String> {
    let paths = default_paths()?;
    Ok(supervised_manifests(&paths)?
        .into_iter()
        .map(|manifest| {
            let config = runtime_lane_config_from_manifest(&manifest);
            (manifest.session, config)
        })
        .collect())
}

fn admit_supervised_lane(manifest: &SessionSupervisorManifest) -> Result<(), String> {
    env::set_var(crate::runtime_host::RUNTIME_HOST_ENV, "1");
    register_runtime_lane_config(
        &manifest.session,
        runtime_lane_config_from_manifest(manifest),
    );
    let started = Instant::now();
    while !daemon_ready(&manifest.session) {
        if started.elapsed() >= SYSTEMCTL_TIMEOUT {
            return Err(
                "runtime_host_start_timeout: supervised host did not become ready".to_string(),
            );
        }
        thread::sleep(SYSTEMCTL_POLL_INTERVAL);
    }
    let response = send_command(
        json!({
            "id": format!("supervisor-admit-{}", manifest.session),
            "action": "worker_status",
        }),
        &manifest.session,
    )?;
    if response.success {
        Ok(())
    } else {
        Err(response
            .error
            .unwrap_or_else(|| "runtime_host_lane_admission_failed".to_string()))
    }
}

fn supervised_daemon_environment(
    manifest: &SessionSupervisorManifest,
    token: &str,
) -> Vec<(&'static str, String)> {
    let mut values = vec![
        ("AGENT_BROWSER_DAEMON_AUTH_TOKEN", token.to_string()),
        (crate::runtime_host::RUNTIME_HOST_ENV, "1".to_string()),
        ("AGENT_BROWSER_SESSION", manifest.session.clone()),
        (
            "AGENT_BROWSER_STREAM_PORT",
            manifest.stream_port.to_string(),
        ),
        ("AGENT_BROWSER_STREAM_PORT_STRICT", "1".to_string()),
    ];
    if let Some(profile) = manifest.runtime_profile.as_ref() {
        values.push(("AGENT_BROWSER_RUNTIME_PROFILE", profile.clone()));
    }
    if let Some(config) = manifest.service_config_path.as_ref() {
        values.push(("AGENT_BROWSER_CONFIG", config.clone()));
    }
    values
}

fn status_report(
    paths: &SessionSupervisorPaths,
    session: &str,
) -> Result<SessionSupervisorStatus, String> {
    status_report_at(paths, session, &get_socket_dir())
}

fn status_report_at(
    paths: &SessionSupervisorPaths,
    session: &str,
    socket_dir: &Path,
) -> Result<SessionSupervisorStatus, String> {
    let path = manifest_path(paths, session);
    let manifest_result = load_manifest(&path);
    let systemd = observe_systemd_unit(session);
    let published_stream_port = fs::read_to_string(socket_dir.join(format!("{session}.stream")))
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok());
    let stream_port = manifest_result
        .as_ref()
        .ok()
        .map(|manifest| manifest.stream_port);
    let stream_reachable = stream_port.is_some_and(loopback_port_reachable);
    let executable_matches = manifest_result
        .as_ref()
        .is_ok_and(|manifest| verify_manifest_executable(manifest).is_ok());
    Ok(classify_status(
        session,
        &path,
        manifest_result,
        systemd,
        published_stream_port,
        stream_reachable,
        executable_matches,
    ))
}

pub(crate) fn session_supervisor_health_json() -> Value {
    let paths = match default_paths() {
        Ok(paths) => paths,
        Err(error) => {
            return json!({
                "schemaVersion": "agent-browser.session-supervisor-health.v1",
                "ready": false,
                "count": 0,
                "degradedCount": 0,
                "sessions": [],
                "issues": [issue("supervisor_inventory_unavailable", &error)],
            });
        }
    };
    session_supervisor_health_for_paths(&paths)
}

fn session_supervisor_health_for_paths(paths: &SessionSupervisorPaths) -> Value {
    session_supervisor_health_with(paths, |session| status_report(paths, session))
}

#[cfg(target_os = "linux")]
pub(crate) fn session_supervisor_health_at(
    paths: &SessionSupervisorPaths,
    socket_dir: &Path,
) -> Value {
    session_supervisor_health_with(paths, |session| {
        status_report_at(paths, session, socket_dir)
    })
}

fn session_supervisor_health_with(
    paths: &SessionSupervisorPaths,
    observe: impl Fn(&str) -> Result<SessionSupervisorStatus, String>,
) -> Value {
    if !paths.manifest_dir.is_dir() {
        return json!({
            "schemaVersion": "agent-browser.session-supervisor-health.v1",
            "ready": true,
            "count": 0,
            "degradedCount": 0,
            "sessions": [],
            "issues": [],
        });
    }
    let mut names = fs::read_dir(&paths.manifest_dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            (path.extension().and_then(|value| value.to_str()) == Some("json"))
                .then(|| path.file_stem()?.to_str().map(str::to_string))
                .flatten()
        })
        .filter(|session| is_valid_session_name(session))
        .collect::<Vec<_>>();
    names.sort();
    names.dedup();
    let sessions = names
        .iter()
        .map(|session| observe(session).map(|status| json!(status)))
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|error| {
            vec![json!({
                "state": "unavailable",
                "ready": false,
                "issues": [issue("supervisor_inventory_unavailable", &error)],
            })]
        });
    let degraded_count = sessions
        .iter()
        .filter(|status| status.get("ready").and_then(Value::as_bool) != Some(true))
        .count();
    let issues = sessions
        .iter()
        .flat_map(|status| {
            status
                .get("issues")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .collect::<Vec<_>>();
    json!({
        "schemaVersion": "agent-browser.session-supervisor-health.v1",
        "ready": degraded_count == 0,
        "count": sessions.len(),
        "degradedCount": degraded_count,
        "sessions": sessions,
        "issues": issues,
    })
}

fn classify_status(
    session: &str,
    path: &Path,
    manifest_result: Result<SessionSupervisorManifest, String>,
    systemd: Result<SystemdUnitObservation, String>,
    published_stream_port: Option<u16>,
    stream_reachable: bool,
    executable_matches: bool,
) -> SessionSupervisorStatus {
    let manifest = manifest_result.as_ref().ok().cloned();
    let stream_port = manifest.as_ref().map(|value| value.stream_port);
    let mut issues = Vec::new();
    let (state, ready) = if let Err(error) = manifest_result.as_ref() {
        issues.push(issue("invalid_manifest", error));
        ("invalid_manifest", false)
    } else if !executable_matches {
        issues.push(issue(
            "executable_drift",
            "The supervisor manifest executable no longer matches the running command.",
        ));
        ("executable_drift", false)
    } else if stream_reachable && published_stream_port != stream_port {
        issues.push(issue(
            "port_conflict",
            "The fixed loopback port is reachable without matching session stream metadata.",
        ));
        ("port_conflict", false)
    } else if systemd
        .as_ref()
        .is_ok_and(|unit| unit.result == "start-limit-hit")
    {
        issues.push(issue(
            "restart_exhausted",
            "The user service exhausted its bounded restart rate.",
        ));
        ("restart_exhausted", false)
    } else if systemd
        .as_ref()
        .is_ok_and(|unit| unit.active_state == "active")
        && stream_reachable
        && published_stream_port == stream_port
    {
        ("ready", true)
    } else if systemd
        .as_ref()
        .is_ok_and(|unit| unit.active_state == "activating")
    {
        issues.push(issue_with_severity(
            "supervisor_starting",
            "error",
            "The shared runtime host supervisor is activating but not ready.",
        ));
        ("starting", false)
    } else {
        if let Err(error) = systemd.as_ref() {
            issues.push(issue("supervisor_unavailable", error));
        } else {
            // A matching published stream can remain reachable through the
            // shared runtime host after this optional supervisor lane stops.
            // Only the unit's own active state or PID makes a stopped result
            // blocking; mismatched reachable ports were rejected above.
            let has_live_expectation = systemd.as_ref().is_ok_and(|unit| {
                unit.active_state == "active" || unit.main_pid.is_some_and(|pid| pid > 0)
            });
            issues.push(issue_with_severity(
                "supervisor_stopped",
                if has_live_expectation {
                    "error"
                } else {
                    "warning"
                },
                "The shared runtime host supervisor is not active and ready.",
            ));
        }
        ("stopped", false)
    };
    let unit = systemd.as_ref().ok();
    SessionSupervisorStatus {
        schema_version: SUPERVISOR_SCHEMA_VERSION,
        session: session.to_string(),
        unit: unit_name(session),
        state,
        ready,
        manifest_path: path.display().to_string(),
        manifest,
        load_state: unit.map(|value| value.load_state.clone()),
        active_state: unit.map(|value| value.active_state.clone()),
        sub_state: unit.map(|value| value.sub_state.clone()),
        result: unit.map(|value| value.result.clone()),
        restart_count: unit.map(|value| value.restart_count),
        main_pid: unit.and_then(|value| value.main_pid),
        stream_port,
        published_stream_port,
        stream_reachable,
        executable_matches,
        issues,
    }
}

fn issue(code: &str, message: &str) -> Value {
    issue_with_severity(code, "error", message)
}

fn issue_with_severity(code: &str, severity: &str, message: &str) -> Value {
    json!({
        "code": code,
        "severity": severity,
        "message": message,
        "recommendedAction": "agent-browser session supervisor status",
    })
}

fn observe_systemd_unit(session: &str) -> Result<SystemdUnitObservation, String> {
    observe_systemd_unit_named(&unit_name(session))
}

fn observe_systemd_unit_named(unit: &str) -> Result<SystemdUnitObservation, String> {
    let output = run_systemctl_output(&[
        "--user",
        "show",
        unit,
        "--property=LoadState",
        "--property=UnitFileState",
        "--property=ActiveState",
        "--property=SubState",
        "--property=Result",
        "--property=NRestarts",
        "--property=MainPID",
    ])?;
    if !output.status.success() {
        return Err(format!(
            "systemctl status unavailable: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let values = parse_systemd_properties(&String::from_utf8_lossy(&output.stdout));
    Ok(SystemdUnitObservation {
        load_state: values.get("LoadState").cloned().unwrap_or_default(),
        unit_file_state: values.get("UnitFileState").cloned().unwrap_or_default(),
        active_state: values.get("ActiveState").cloned().unwrap_or_default(),
        sub_state: values.get("SubState").cloned().unwrap_or_default(),
        result: values.get("Result").cloned().unwrap_or_default(),
        restart_count: values
            .get("NRestarts")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        main_pid: values
            .get("MainPID")
            .and_then(|value| value.parse().ok())
            .filter(|pid| *pid > 0),
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn runtime_host_process_mode_main_pid() -> Result<u32, String> {
    let unavailable = "protected_browser_pin_runtime_unit_unavailable";
    let output = run_systemctl_output(&[
        "--user",
        "show",
        SUPERVISOR_UNIT_NAME,
        "--property=KillMode",
        "--property=MainPID",
    ])
    .map_err(|_| unavailable)?;
    if !output.status.success() {
        return Err(unavailable.into());
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| unavailable)?;
    let property = |name: &str| {
        let mut matches = text.lines().filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key == name).then_some(value)
        });
        let value = matches.next()?;
        matches.next().is_none().then_some(value)
    };
    match property("KillMode") {
        Some("process") => {}
        Some(mode) if !mode.is_empty() => {
            return Err("protected_browser_pin_runtime_kill_mode_unsafe".into());
        }
        _ => return Err("protected_browser_pin_runtime_kill_mode_unavailable".into()),
    }
    property("MainPID")
        .filter(|pid| pid.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|pid| pid.parse().ok())
        .ok_or_else(|| "protected_browser_pin_runtime_main_pid_unavailable".into())
}

fn parse_systemd_properties(text: &str) -> std::collections::BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

pub(crate) fn reload_user_units() -> Result<(), String> {
    run_systemctl(&["--user", "daemon-reload"])
}

fn run_systemctl(args: &[&str]) -> Result<(), String> {
    let output = run_systemctl_output(args)?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "systemctl failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}

fn run_systemctl_output(args: &[&str]) -> Result<Output, String> {
    let command = env::var("AGENT_BROWSER_SESSION_SUPERVISOR_SYSTEMCTL")
        .unwrap_or_else(|_| "systemctl".to_string());
    let mut command = Command::new(command);
    command.args(args);
    run_command_with_timeout(command, SYSTEMCTL_TIMEOUT)
}

#[cfg(target_os = "linux")]
fn run_command_with_timeout(mut command: Command, timeout: Duration) -> Result<Output, String> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let capture = || {
        // An anonymous descriptor avoids filesystem writes during read-only
        // systemd qualification and lets the child emit output without a pipe limit.
        let fd =
            unsafe { libc::memfd_create(c"agent-browser-systemctl".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "could not prepare systemctl capture: {}",
                std::io::Error::last_os_error()
            ));
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(fs::File::from(fd))
    };
    let mut stdout = capture()?;
    let mut stderr = capture()?;
    let duplicate = |file: &fs::File| {
        file.try_clone()
            .map(Stdio::from)
            .map_err(|error| format!("could not duplicate systemctl capture: {error}"))
    };
    let mut child = command
        .stdout(duplicate(&stdout)?)
        .stderr(duplicate(&stderr)?)
        .spawn()
        .map_err(|error| format!("could not execute systemctl: {error}"))?;
    let started = Instant::now();
    let status = loop {
        let error = match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() < timeout => {
                thread::sleep(SYSTEMCTL_POLL_INTERVAL);
                continue;
            }
            Ok(None) => format!("systemctl timed out after {} ms", timeout.as_millis()),
            Err(error) => format!("could not wait for systemctl: {error}"),
        };
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    };
    let read_capture = |file: &mut fs::File| {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|error| format!("could not read systemctl capture: {error}"))?;
        Ok::<_, String>(bytes)
    };
    Ok(Output {
        status,
        stdout: read_capture(&mut stdout)?,
        stderr: read_capture(&mut stderr)?,
    })
}

#[cfg(not(target_os = "linux"))]
fn run_command_with_timeout(mut command: Command, timeout: Duration) -> Result<Output, String> {
    let output_id = SYSTEMCTL_OUTPUT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let output_prefix = env::temp_dir().join(format!(
        "agent-browser-session-supervisor-command-{}-{output_id}",
        std::process::id()
    ));
    let stdout_path = output_prefix.with_extension("stdout");
    let stderr_path = output_prefix.with_extension("stderr");
    let stdout_file = fs::File::create(&stdout_path)
        .map_err(|error| format!("could not prepare systemctl stdout: {error}"))?;
    let stderr_file = match fs::File::create(&stderr_path) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(&stdout_path);
            return Err(format!("could not prepare systemctl stderr: {error}"));
        }
    };
    command
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let _ = fs::remove_file(&stdout_path);
            let _ = fs::remove_file(&stderr_path);
            return Err(format!("could not execute systemctl: {error}"));
        }
    };
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = fs::read(&stdout_path).unwrap_or_default();
                let stderr = fs::read(&stderr_path).unwrap_or_default();
                let _ = fs::remove_file(&stdout_path);
                let _ = fs::remove_file(&stderr_path);
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&stdout_path);
                let _ = fs::remove_file(&stderr_path);
                return Err(format!(
                    "systemctl timed out after {} ms",
                    timeout.as_millis()
                ));
            }
            Ok(None) => thread::sleep(SYSTEMCTL_POLL_INTERVAL),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = fs::remove_file(&stdout_path);
                let _ = fs::remove_file(&stderr_path);
                return Err(format!("could not wait for systemctl: {error}"));
            }
        }
    }
}

pub(crate) fn load_manifest(path: &Path) -> Result<SessionSupervisorManifest, String> {
    let bytes = fs::read(path).map_err(|error| format!("manifest unavailable: {error}"))?;
    let manifest: SessionSupervisorManifest =
        serde_json::from_slice(&bytes).map_err(|error| format!("invalid_manifest: {error}"))?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

fn verify_manifest_executable(manifest: &SessionSupervisorManifest) -> Result<(), String> {
    let current = env::current_exe().map_err(|error| format!("executable_drift: {error}"))?;
    verify_manifest_for_executable(manifest, &current)
}

pub(crate) fn verify_manifest_for_executable(
    manifest: &SessionSupervisorManifest,
    executable: &Path,
) -> Result<(), String> {
    let current = executable
        .canonicalize()
        .map_err(|error| format!("executable_drift: {error}"))?;
    let intended = Path::new(&manifest.executable_path)
        .canonicalize()
        .map_err(|error| format!("executable_drift: {error}"))?;
    if current != intended || sha256_file(&current)? != manifest.executable_sha256 {
        return Err("executable_drift: current executable differs from manifest".to_string());
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path)
        .map_err(|error| format!("could not open executable for hashing: {error}"))?;
    sha256_reader(file)
}

fn sha256_reader(mut file: impl Read) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("could not hash executable: {error}"))?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn replace_file(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let staged = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&staged, bytes)
        .map_err(|error| format!("could not stage {}: {error}", path.display()))?;
    if private {
        set_file_private(&staged)?;
    }
    fs::rename(&staged, path)
        .map_err(|error| format!("could not replace {}: {error}", path.display()))
}

fn set_directory_private(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not secure {}: {error}", path.display()))?;
    }
    Ok(())
}

fn set_file_private(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("could not secure {}: {error}", path.display()))?;
    }
    Ok(())
}

fn unit_name(_session: &str) -> String {
    SUPERVISOR_UNIT_NAME.to_string()
}

fn loopback_port_reachable(port: u16) -> bool {
    TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(200),
    )
    .is_ok()
}

fn current_timestamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .to_string()
        })
}

fn print_text_report(report: &Value) {
    if let Some(state) = report.get("state").and_then(Value::as_str) {
        println!("Session supervisor: {state}");
    } else {
        println!(
            "{}",
            serde_json::to_string_pretty(report).unwrap_or_else(|_| report.to_string())
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn manifest() -> SessionSupervisorManifest {
        SessionSupervisorManifest {
            schema_version: SUPERVISOR_SCHEMA_VERSION.to_string(),
            session: "messages-v4".to_string(),
            executable_path: "/home/test/.local/bin/agent-browser".to_string(),
            executable_sha256: "a".repeat(64),
            stream_port: 39716,
            runtime_profile: Some("messages-v4".to_string()),
            service_config_path: Some("/home/test/.agent-browser/config.json".to_string()),
            provenance: SessionSupervisorProvenance {
                package_version: env!("CARGO_PKG_VERSION").to_string(),
                installed_at: "2026-08-11T12:00:00Z".to_string(),
                installed_by: "agent-browser session supervisor install".to_string(),
            },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn occupied_lane_port_refuses_typed() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("ab-port-{}", uuid::Uuid::new_v4()));
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");
        fs::create_dir(&root).unwrap();
        let busy = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let free = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let invalid = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut available_lane = manifest();
        available_lane.session = "available".into();
        available_lane.stream_port = free.local_addr().unwrap().port();
        let mut error_lane = manifest();
        error_lane.session = "drifted".into();
        error_lane.stream_port = invalid.local_addr().unwrap().port();
        let mut occupied_lane = manifest();
        occupied_lane.session = "occupied".into();
        occupied_lane.stream_port = busy.local_addr().unwrap().port();
        drop((free, invalid));

        let available_port = available_lane.stream_port;
        let occupied_port = occupied_lane.stream_port;
        let error_port = error_lane.stream_port;
        let refusal =
            preflight_supervised_lanes(&[available_lane, occupied_lane, error_lane], |lane| {
                if lane.session == "drifted" {
                    Err("executable_drift: fixture\ncheck manifest".into())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
        let SupervisorCommandError::LanePreflight(preflight) = &refusal else {
            panic!("expected a lane preflight refusal");
        };
        assert_eq!(
            preflight.iter().map(LanePreflight::text_line).collect::<Vec<_>>(),
            [
                format!("Lane available (port {available_port}): available"),
                format!("Lane occupied (port {occupied_port}): occupied (owner unverified)"),
                format!("Lane drifted (port {error_port}): error (executable_drift: fixture check manifest)"),
            ]
        );
        let diagnostic = refusal.diagnostic();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(diagnostic["type"], "lane_port_occupied");
        let lanes = diagnostic["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 3);
        assert_eq!(lanes[0]["session"], "available");
        assert_eq!(lanes[0]["status"], "available");
        assert_eq!(lanes[1]["session"], "occupied");
        assert_eq!(lanes[1]["status"], "occupied");
        assert_eq!(lanes[1]["port"], busy.local_addr().unwrap().port());
        assert_eq!(lanes[1]["owner"], "unverified");
        assert_eq!(lanes[1].get("pid"), Some(&Value::Null));
        assert_eq!(lanes[1].get("exe_sha256"), Some(&Value::Null));
        assert_eq!(lanes[1]["pid_reason"], "listener_owner_unproven");
        assert_eq!(lanes[1]["exe_sha256_reason"], "listener_owner_unproven");
        assert_eq!(lanes[2]["session"], "drifted");
        assert_eq!(lanes[2]["status"], "error");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn occupied_lane_port_rejects_owner_with_stale_process_identity() {
        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("ab-port-{}", uuid::Uuid::new_v4()));
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");
        fs::create_dir(&root).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut lane = manifest();
        lane.stream_port = listener.local_addr().unwrap().port();
        let mut identity =
            crate::process_identity::capture_process_identity(std::process::id(), None, None)
                .unwrap();
        identity.start_token.push_str("-stale");
        crate::connection::write_daemon_process_identity(&lane.session, &identity).unwrap();

        let diagnostic = preflight_supervised_lanes(&[lane], |_| Ok(()))
            .unwrap_err()
            .diagnostic();
        fs::remove_dir_all(root).unwrap();
        assert_eq!(diagnostic["type"], "lane_port_occupied");
        let occupied = &diagnostic["lanes"][0];
        assert_eq!(occupied["owner"], "unverified");
        assert_eq!(occupied.get("pid"), Some(&Value::Null));
        assert_eq!(occupied.get("exe_sha256"), Some(&Value::Null));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn occupied_lane_port_sends_zero_signals_to_protected_chrome_fixture() {
        use std::io::{BufRead, BufReader};
        use std::os::fd::OwnedFd;

        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_SOCKET_DIR",
            crate::runtime_host::RUNTIME_HOST_ENV,
        ]);
        let root = env::temp_dir().join(format!("ab-port-{}", uuid::Uuid::new_v4()));
        guard.set("AGENT_BROWSER_SOCKET_DIR", root.to_str().unwrap());
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "0");
        fs::create_dir(&root).unwrap();
        // A signal-recording shell stands in for Chrome. Its inherited
        // listener makes the process the actual owner of this fixture's port.
        let chrome = root.join("chrome");
        fs::copy("/bin/sh", &chrome).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut lane = manifest();
        lane.stream_port = listener.local_addr().unwrap().port();
        let socket: OwnedFd = listener.into();
        let mut canary = Command::new(&chrome)
            .args([
                "-c",
                "trap 'echo signal' HUP INT QUIT TERM USR1 USR2; echo ready; read ignored || :",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(socket))
            .spawn()
            .unwrap();
        let mut output = BufReader::new(canary.stdout.take().unwrap());
        let mut ready = String::new();
        output.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        let identity = crate::process_identity::capture_process_identity(
            canary.id(),
            Some(&chrome),
            Some("chrome"),
        )
        .unwrap();
        crate::connection::write_daemon_process_identity(&lane.session, &identity).unwrap();

        let diagnostic = preflight_supervised_lanes(&[lane], |_| Ok(()))
            .unwrap_err()
            .diagnostic();
        let remains_alive = canary.try_wait().unwrap().is_none();
        drop(canary.stdin.take());
        let outcome = canary.wait().unwrap();
        let mut signals = String::new();
        output.read_to_string(&mut signals).unwrap();
        let expected_sha = sha256_file(&chrome).unwrap();
        fs::remove_dir_all(root).unwrap();

        assert!(remains_alive);
        assert!(outcome.success());
        assert!(signals.is_empty(), "{signals:?}");
        assert_eq!(diagnostic["type"], "lane_port_occupied");
        let occupied = &diagnostic["lanes"][0];
        assert_eq!(occupied["owner"], "verified");
        assert_eq!(occupied["pid"], identity.pid);
        assert_eq!(occupied["exe_sha256"], expected_sha);
    }

    #[test]
    fn accepted_converged_workstation_authorizes_selected_manifest_rebinding() {
        let ready = json!({
            "ready": true,
            "admissionDraining": false,
            "readiness": {"runtimeConvergenceReady": true}
        });
        assert!(workstation_status_authorizes_supervisor_rebind(&ready));

        let mut draining = ready.clone();
        draining["admissionDraining"] = json!(true);
        assert!(!workstation_status_authorizes_supervisor_rebind(&draining));

        let preserved = json!({
            "ready": false,
            "selectedGenerationId": "generation-old",
            "admissionDraining": false,
            "readiness": {
                "payloadReady": true,
                "selectedGenerationReady": true,
                "runtimeConvergenceReady": false
            },
            "latestTransaction": {
                "state": "failed_preserved_old_generation",
                "terminalResult": "old_generation_preserved",
                "oldGenerationId": "generation-old"
            },
            "dashboardIngress": {
                "dashboardIngressReady": true,
                "operatorJourneyReady": true,
                "selectedBackend": {"generationId": "generation-old"},
                "presentationReceipt": {
                    "state": "ready",
                    "coordinatorGeneration": "generation-old"
                }
            }
        });
        assert!(workstation_status_authorizes_supervisor_rebind(&preserved));

        let mut mismatched_receipt = preserved.clone();
        mismatched_receipt["dashboardIngress"]["presentationReceipt"]["coordinatorGeneration"] =
            json!("generation-candidate");
        assert!(!workstation_status_authorizes_supervisor_rebind(
            &mismatched_receipt
        ));
    }

    #[test]
    fn manifest_validation_is_fail_closed() {
        assert!(validate_manifest(&manifest()).is_ok());
        for invalid in [
            {
                let mut value = manifest();
                value.schema_version = "wrong".to_string();
                value
            },
            {
                let mut value = manifest();
                value.session = "../escape".to_string();
                value
            },
            {
                let mut value = manifest();
                value.stream_port = 80;
                value
            },
            {
                let mut value = manifest();
                value.executable_path = "relative/agent-browser".to_string();
                value
            },
            {
                let mut value = manifest();
                value.executable_sha256 = "not-a-sha".to_string();
                value
            },
        ] {
            assert!(validate_manifest(&invalid).is_err(), "accepted {invalid:?}");
        }
    }

    #[test]
    fn selected_runtime_drop_in_pins_the_exact_socket_directory() {
        let paths = SessionSupervisorPaths {
            manifest_dir: PathBuf::from("/tmp/manifests"),
            unit_dir: PathBuf::from("/tmp/units"),
        };
        assert_eq!(
            selected_runtime_drop_in_path(&paths),
            PathBuf::from("/tmp/units/agent-browser-runtime-host.service.d/selected-runtime.conf")
        );
        assert_eq!(
            render_selected_runtime_drop_in(Path::new(
                "/run/user/1000/agent-browser/runtime-hosts/selected"
            ))
            .unwrap(),
            "[Service]\nEnvironment=AGENT_BROWSER_SOCKET_DIR=\"/run/user/1000/agent-browser/runtime-hosts/selected\"\n"
        );
    }

    #[test]
    fn runtime_host_unit_can_start_under_default_target() {
        let unit = render_unit("/opt/fixture/bin/agent-browser").unwrap();
        assert!(unit.contains("[Install]\nWantedBy=default.target\n"));
        assert!(!unit.contains("After=default.target"), "{unit}");
        assert!(unit.contains("Restart=on-failure\n"));
        assert!(unit.contains("UnsetEnvironment=AGENT_BROWSER_DEV_TRANSITION_ID\n"));
    }

    #[test]
    fn runtime_unit_has_soft_memory_budget_without_killing_active_work() {
        let unit = render_unit("/home/test/bin/agent-browser").unwrap();
        assert!(unit.contains("MemoryHigh=25%\n"));
        assert!(unit.contains("MemoryMax=infinity\n"));
        assert!(unit.contains("KillMode=process\n"));
    }

    #[test]
    fn quiescent_stopped_supervisor_is_advisory_but_live_expectation_is_blocking() {
        let path = Path::new("/tmp/messages-v4.json");
        let quiescent = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(SystemdUnitObservation {
                load_state: "loaded".to_string(),
                unit_file_state: "enabled".to_string(),
                active_state: "inactive".to_string(),
                sub_state: "dead".to_string(),
                result: "success".to_string(),
                restart_count: 0,
                main_pid: None,
            }),
            None,
            false,
            true,
        );
        assert_eq!(quiescent.state, "stopped");
        assert_eq!(quiescent.issues[0]["code"], "supervisor_stopped");
        assert_eq!(quiescent.issues[0]["severity"], "warning");

        let shared_stream = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(SystemdUnitObservation {
                load_state: "loaded".to_string(),
                unit_file_state: "enabled".to_string(),
                active_state: "inactive".to_string(),
                sub_state: "dead".to_string(),
                result: "success".to_string(),
                restart_count: 0,
                main_pid: None,
            }),
            Some(39716),
            true,
            true,
        );
        assert_eq!(shared_stream.state, "stopped");
        assert_eq!(
            shared_stream.published_stream_port,
            shared_stream.stream_port
        );
        assert_eq!(shared_stream.issues[0]["severity"], "warning");

        let live_expected = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(SystemdUnitObservation {
                load_state: "loaded".to_string(),
                unit_file_state: "enabled".to_string(),
                active_state: "active".to_string(),
                sub_state: "running".to_string(),
                result: "success".to_string(),
                restart_count: 0,
                main_pid: Some(4242),
            }),
            Some(39716),
            false,
            true,
        );
        assert_eq!(live_expected.state, "stopped");
        assert_eq!(live_expected.issues[0]["severity"], "error");
    }

    #[test]
    fn unit_is_one_runtime_host_service_without_shell_interpolation() {
        let unit = render_unit("/home/test/Agent Browser/bin/agent-browser").expect("unit");
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("KillMode=process"));
        assert!(unit.contains("PrivateTmp=false"));
        assert!(unit.contains("StateDirectoryMode=0700"));
        assert!(unit.contains(
            "StateDirectory=agent-browser/runtime-tmp/%N/tmp agent-browser/runtime-tmp/%N/var-tmp"
        ));
        assert!(unit.contains("BindPaths=%S/agent-browser/runtime-tmp/%N/tmp:/tmp %S/agent-browser/runtime-tmp/%N/var-tmp:/var/tmp"));
        assert!(unit.contains("StartLimitBurst=5"));
        assert!(unit.contains("StartLimitIntervalSec=60"));
        assert!(unit.contains(
            "ExecStart=\"/home/test/Agent Browser/bin/agent-browser\" session supervisor run-host"
        ));
        assert!(!unit.contains("/bin/sh"));
        assert!(!unit.contains("sh -c"));
        assert!(!unit.contains("AGENT_BROWSER_HEADED"));
        let forwarder = render_legacy_forwarder_unit("/home/test/Agent Browser/bin/agent-browser")
            .expect("forwarder");
        assert!(forwarder.contains("Requires=agent-browser-runtime-host.service"));
        assert!(forwarder.contains("session supervisor run-lane %i"));
        assert!(forwarder.contains("[Install]\nWantedBy=default.target"));
        assert!(!forwarder.contains("session supervisor run %i"));
    }

    #[test]
    fn paths_are_exactly_scoped_to_the_requested_session() {
        let paths = SessionSupervisorPaths {
            manifest_dir: PathBuf::from("/tmp/manifests"),
            unit_dir: PathBuf::from("/tmp/units"),
        };
        assert_eq!(
            manifest_path(&paths, "messages-v4"),
            PathBuf::from("/tmp/manifests/messages-v4.json")
        );
        assert_eq!(
            unit_path(&paths),
            PathBuf::from("/tmp/units/agent-browser-runtime-host.service")
        );
        assert_eq!(
            legacy_unit_path(&paths),
            PathBuf::from("/tmp/units/agent-browser-session@.service")
        );
    }

    #[test]
    fn rendered_unit_resources_round_trip_in_order() {
        for resources in [
            UnitResources {
                memory_high: DEFAULT_MEMORY_HIGH.into(),
                environment: vec![],
            },
            UnitResources {
                memory_high: "12345".into(),
                environment: vec![
                    ("AGENT_BROWSER_TERMINAL_HISTORY_LIMIT", "0".into()),
                    ("AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS", "60000".into()),
                    (
                        "AGENT_BROWSER_HOST_MEMORY_RESERVE_BYTES",
                        u64::MAX.to_string(),
                    ),
                ],
            },
        ] {
            let unit = render_unit_with_resources("/fixture/agent-browser", &resources);
            assert_eq!(parse_installed_unit_resources(&unit), Ok(resources));
        }
    }

    #[test]
    fn installed_unit_ignores_similarly_named_environment_variables() {
        let unit = "[Service]\nMemoryHigh=25%\nEnvironment=EXTRA_AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS=10\n";
        let resources = parse_installed_unit_resources(unit).unwrap();
        assert!(resources.environment.is_empty());
    }

    #[test]
    fn unit_renderer_matches_base_bytes_for_fixture_environment() {
        let unit = render_unit_from_env("/fixture/agent-browser", |name| match name {
            "AGENT_BROWSER_RUNTIME_MEMORY_HIGH_BYTES" => Ok("+012345".into()),
            "AGENT_BROWSER_HOST_MEMORY_RESERVE_BYTES" => Ok("0".into()),
            "AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS" => Ok("05000".into()),
            _ => Err(env::VarError::NotPresent),
        })
        .unwrap();
        let base = r#"[Unit]
Description=Agent Browser user runtime host
StartLimitIntervalSec=60
StartLimitBurst=5

[Service]
Type=simple
ExecStart="/fixture/agent-browser" session supervisor run-host
Restart=on-failure
RestartSec=2
UnsetEnvironment=AGENT_BROWSER_DEV_TRANSITION_ID
KillMode=process
MemoryHigh=12345
MemoryMax=infinity
Environment=AGENT_BROWSER_HOST_MEMORY_RESERVE_BYTES=0
Environment=AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS=5000
NoNewPrivileges=true
PrivateTmp=false
StateDirectory=agent-browser/runtime-tmp/%N/tmp agent-browser/runtime-tmp/%N/var-tmp
StateDirectoryMode=0700
BindPaths=%S/agent-browser/runtime-tmp/%N/tmp:/tmp %S/agent-browser/runtime-tmp/%N/var-tmp:/var/tmp

[Install]
WantedBy=default.target
"#;
        assert_eq!(unit.as_bytes(), base.as_bytes());
    }

    #[test]
    fn manifest_and_unit_writes_are_private_and_atomic() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-supervisor-write-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = SessionSupervisorPaths {
            manifest_dir: root.join("manifests"),
            unit_dir: root.join("units"),
        };
        write_manifest_and_unit(&paths, &manifest()).expect("write supervisor files");
        let decoded = load_manifest(&manifest_path(&paths, "messages-v4")).expect("manifest");
        assert_eq!(decoded, manifest());
        assert!(fs::read_to_string(unit_path(&paths))
            .expect("unit")
            .contains("session supervisor run-host"));
        assert!(fs::read_to_string(legacy_unit_path(&paths))
            .expect("legacy forwarder")
            .contains("session supervisor run-lane %i"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(manifest_path(&paths, "messages-v4"))
                    .expect("metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&paths.manifest_dir)
                    .expect("directory metadata")
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn host_inventory_preloads_distinct_fixed_port_lanes() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-supervisor-host-inventory-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = SessionSupervisorPaths {
            manifest_dir: root.join("manifests"),
            unit_dir: root.join("units"),
        };
        let alpha = manifest();
        let mut beta = manifest();
        beta.session = "messages-v5".to_string();
        beta.stream_port = 39_717;
        beta.runtime_profile = Some("messages-v5".to_string());
        write_manifest_and_unit(&paths, &alpha).unwrap();
        write_manifest_and_unit(&paths, &beta).unwrap();

        let manifests = supervised_manifests(&paths).unwrap();
        assert_eq!(
            manifests
                .iter()
                .map(|manifest| (manifest.session.as_str(), manifest.stream_port))
                .collect::<Vec<_>>(),
            vec![("messages-v4", 39_716), ("messages-v5", 39_717)]
        );
        let config = runtime_lane_config_from_manifest(&manifests[1]);
        assert_eq!(config.runtime_profile.as_deref(), Some("messages-v5"));
        assert_eq!(config.stream_port, Some(39_717));

        beta.stream_port = 39_716;
        write_manifest_and_unit(&paths, &beta).unwrap();
        assert!(supervised_manifests(&paths)
            .unwrap_err()
            .contains("assigned more than once"));

        let _ = fs::remove_dir_all(root);
    }

    fn active_unit() -> SystemdUnitObservation {
        SystemdUnitObservation {
            load_state: "loaded".to_string(),
            unit_file_state: "enabled".to_string(),
            active_state: "active".to_string(),
            sub_state: "running".to_string(),
            result: "success".to_string(),
            restart_count: 2,
            main_pid: Some(4242),
        }
    }

    #[test]
    fn status_classifies_ready_drift_conflict_and_restart_exhaustion() {
        let path = Path::new("/tmp/messages-v4.json");
        let ready = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(active_unit()),
            Some(39716),
            true,
            true,
        );
        assert_eq!(ready.state, "ready");
        assert!(ready.ready);

        let drift = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(active_unit()),
            Some(39716),
            true,
            false,
        );
        assert_eq!(drift.state, "executable_drift");

        let conflict = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(active_unit()),
            None,
            true,
            true,
        );
        assert_eq!(conflict.state, "port_conflict");

        let mut exhausted = active_unit();
        exhausted.active_state = "failed".to_string();
        exhausted.result = "start-limit-hit".to_string();
        let exhausted = classify_status(
            "messages-v4",
            path,
            Ok(manifest()),
            Ok(exhausted),
            None,
            false,
            true,
        );
        assert_eq!(exhausted.state, "restart_exhausted");
    }

    #[test]
    fn supervised_daemon_environment_cannot_auto_launch_a_browser() {
        let environment = supervised_daemon_environment(&manifest(), "secret")
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(environment["AGENT_BROWSER_SESSION"], "messages-v4");
        assert_eq!(environment["AGENT_BROWSER_STREAM_PORT"], "39716");
        assert_eq!(environment["AGENT_BROWSER_STREAM_PORT_STRICT"], "1");
        assert_eq!(environment["AGENT_BROWSER_RUNTIME_PROFILE"], "messages-v4");
        let names = environment.keys().copied().collect::<BTreeSet<_>>();
        for forbidden in [
            "AGENT_BROWSER_HEADED",
            "AGENT_BROWSER_URL",
            "AGENT_BROWSER_AUTO_CONNECT",
            "AGENT_BROWSER_BROWSER_HOST",
        ] {
            assert!(!names.contains(forbidden));
        }
    }

    #[test]
    fn parser_requires_fixed_port_and_preserves_optional_identity() {
        let args = [
            "session",
            "supervisor",
            "install",
            "messages-v4",
            "--stream-port",
            "39716",
            "--runtime-profile",
            "messages-v4",
            "--config",
            "/tmp/service.json",
        ]
        .map(str::to_string);
        let request = parse_install_request(&args, 0, "messages-v4").expect("request");
        assert_eq!(request.stream_port, 39716);
        assert_eq!(request.runtime_profile.as_deref(), Some("messages-v4"));
        assert_eq!(
            request.service_config_path.as_deref(),
            Some("/tmp/service.json")
        );

        let missing = ["session", "supervisor", "install", "messages-v4"].map(str::to_string);
        assert!(parse_install_request(&missing, 0, "messages-v4").is_err());

        let unknown = [
            "session",
            "supervisor",
            "install",
            "messages-v4",
            "--stream-port",
            "39716",
            "--headed",
        ]
        .map(str::to_string);
        assert!(parse_install_request(&unknown, 0, "messages-v4").is_err());
    }

    #[test]
    fn recover_host_is_shared_host_scoped_and_apply_requires_a_plan_digest() {
        let dry_run = ["session", "supervisor", "recover-host", "--dry-run"].map(str::to_string);
        assert_eq!(
            parse_recover_host_request(&dry_run, 0).expect("dry-run request"),
            RecoverHostRequest::DryRun
        );

        let apply = [
            "session",
            "supervisor",
            "recover-host",
            "--apply",
            "--term-only",
            "--expected-plan-digest",
            &"a".repeat(64),
        ]
        .map(str::to_string);
        assert_eq!(
            parse_recover_host_request(&apply, 0).expect("apply request"),
            RecoverHostRequest::Apply {
                expected_plan_digest: "a".repeat(64),
                term_only: true,
            }
        );

        let missing_digest =
            ["session", "supervisor", "recover-host", "--apply"].map(str::to_string);
        assert!(parse_recover_host_request(&missing_digest, 0)
            .unwrap_err()
            .contains("requires --expected-plan-digest"));

        let resume = [
            "session",
            "supervisor",
            "recover-host",
            "--resume",
            "--transaction-id",
            "runtime-host-takeover-one",
            "--expected-revision",
            "7",
        ]
        .map(str::to_string);
        assert_eq!(
            parse_recover_host_request(&resume, 0).expect("resume request"),
            RecoverHostRequest::Resume {
                transaction_id: "runtime-host-takeover-one".to_string(),
                expected_revision: 7,
            }
        );
    }

    #[test]
    fn empty_supervisor_inventory_is_ready_without_systemd_probe() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-supervisor-empty-{}",
            uuid::Uuid::new_v4()
        ));
        let health = session_supervisor_health_for_paths(&SessionSupervisorPaths {
            manifest_dir: root.join("manifests"),
            unit_dir: root.join("units"),
        });
        assert_eq!(health["ready"], true);
        assert_eq!(health["count"], 0);
        assert_eq!(health["sessions"], json!([]));
    }

    #[cfg(unix)]
    #[test]
    fn systemctl_probe_is_bounded_when_the_child_stalls() {
        let mut command = Command::new("sh");
        command.args(["-c", "sleep 10"]);
        let started = Instant::now();
        let error = run_command_with_timeout(command, Duration::from_millis(50))
            .expect_err("stalled systemctl probe must time out");
        assert!(error.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
