//! Forward-only repair of an already committed payload with a live runtime peer.

use super::*;
use crate::dashboard_ingress::{DashboardBackend, DashboardIngressRepository};
use crate::process_identity::{observe_process, BootEpochStatus, ProcessObservation};
use crate::runtime_adoption::{
    RuntimeAdmissionDrain, RuntimeHostIdentityEvidence, UpgradeTransaction, UpgradeTransactionState,
};
use crate::runtime_host_ingress::{
    RuntimeHostIngressRegistry, RuntimeHostIngressRepository, RuntimeHostTopology,
};
use crate::session_supervisor::{self, SessionSupervisorManifest, SessionSupervisorPaths};
use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;

const FAILURE: &str = "post_commit_reconciliation_failed";

struct Request {
    guard: InstallTransactionMutationGuard,
    candidate_pid: u32,
    candidate_start_token: String,
    chrome_pid: u32,
    recovery_digest: Option<String>,
}

fn parse(args: &[String]) -> Result<Request, String> {
    let mut ordinary = Vec::new();
    let mut options = BTreeMap::new();
    let mut mode = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--apply" | "--dry-run" => {
                if mode.replace(arg.as_str()).is_some() {
                    return Err("reconcile_forward_conflicting_mode".into());
                }
            }
            "--expect-candidate-pid"
            | "--expect-start-token"
            | "--protect-chrome-pid"
            | "--expect-recovery-digest" => {
                let value = args
                    .next()
                    .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
                    .ok_or_else(|| format!("{arg} requires a value"))?;
                if options.insert(arg.as_str(), value).is_some() {
                    return Err(format!("{arg} may be specified only once"));
                }
            }
            _ => ordinary.push(arg.clone()),
        }
    }
    let required = |key| {
        options
            .get(key)
            .copied()
            .ok_or_else(|| format!("reconcile-forward requires {key}"))
    };
    let pid = |key| {
        required(key)?
            .parse::<u32>()
            .ok()
            .filter(|pid| *pid > 1 && *pid <= i32::MAX as u32)
            .ok_or_else(|| format!("{key} requires a valid process ID"))
    };
    let recovery_digest = match (mode, options.get("--expect-recovery-digest")) {
        (Some("--apply"), Some(digest)) if is_sha256(digest) => Some(digest.to_string()),
        (Some("--apply"), _) => {
            return Err("--apply requires --expect-recovery-digest <sha256>".into())
        }
        (_, None) => None,
        _ => return Err("--expect-recovery-digest requires --apply".into()),
    };
    let guard = parse_install_transaction_mutation_guard(&ordinary, "reconcile-forward")?;
    if guard.census_digest.is_none() {
        return Err("reconcile_forward_historical_census_missing".into());
    }
    Ok(Request {
        guard,
        candidate_pid: pid("--expect-candidate-pid")?,
        candidate_start_token: required("--expect-start-token")?.clone(),
        chrome_pid: pid("--protect-chrome-pid")?,
        recovery_digest,
    })
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub(super) fn eligible(transaction: &UpgradeTransaction) -> bool {
    transaction.schema_version == crate::runtime_adoption::RUNTIME_ADOPTION_SCHEMA_VERSION
        && transaction.state == UpgradeTransactionState::OperatorRecoveryRequired
        && transaction.stop_reason.as_deref() == Some(FAILURE)
        && transaction.terminal_result.as_deref() == Some("forward_completion_required")
}

pub(super) fn run(root: &Path, args: &[String]) -> Result<Value, String> {
    let request = parse(args)?;
    let _lock = if request.recovery_digest.is_some() {
        Some(WorkstationLock::acquire(root)?)
    } else {
        None
    };
    let ingress = RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
    let dashboard = DashboardIngressRepository::new(
        env::var_os("AGENT_BROWSER_DASHBOARD_INGRESS_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join(".agent-browser/dashboard-ingress.json")),
    );
    execute(
        root,
        &request,
        &ingress,
        &dashboard,
        &session_supervisor::default_paths()?,
        &SystemRecoveryHost,
    )
}

/// The recovery writes use the normal repositories. Fixtures supply bounded
/// observations and reload results without touching the host's runtime.
trait RecoveryHost {
    fn reload_user_units(&self) -> Result<(), String>;
    fn peer(
        &self,
        socket_dir: &Path,
        candidate: &RuntimeHostIdentityEvidence,
    ) -> Result<(), String>;
    fn source_revision(&self, executable: &Path) -> Result<String, String>;
    fn chrome_token(&self, pid: u32) -> Result<String, String>;
    fn census_digest(
        &self,
        supervisor: &SessionSupervisorPaths,
        socket_dir: &Path,
    ) -> Result<String, String>;
}

struct SystemRecoveryHost;

impl RecoveryHost for SystemRecoveryHost {
    fn reload_user_units(&self) -> Result<(), String> {
        session_supervisor::reload_user_units()
    }

    fn peer(
        &self,
        socket_dir: &Path,
        candidate: &RuntimeHostIdentityEvidence,
    ) -> Result<(), String> {
        crate::connection::connect_exact_runtime_peer(socket_dir, candidate).map(drop)
    }

    fn source_revision(&self, executable: &Path) -> Result<String, String> {
        selected_source_revision(executable)
    }

    fn chrome_token(&self, pid: u32) -> Result<String, String> {
        observe_chrome(pid)
    }

    fn census_digest(
        &self,
        supervisor: &SessionSupervisorPaths,
        socket_dir: &Path,
    ) -> Result<String, String> {
        let mut first =
            crate::runtime_adoption::observe_recovery_census_digest(supervisor, socket_dir)?;
        for _ in 1..MAX_RUNTIME_CENSUS_ROUNDS {
            let second =
                crate::runtime_adoption::observe_recovery_census_digest(supervisor, socket_dir)?;
            if first == second {
                return Ok(second);
            }
            first = second;
        }
        Err("reconcile_forward_recovery_census_unstable".into())
    }
}

fn execute(
    root: &Path,
    request: &Request,
    ingress: &RuntimeHostIngressRepository,
    dashboard: &DashboardIngressRepository,
    supervisor: &SessionSupervisorPaths,
    probes: &impl RecoveryHost,
) -> Result<Value, String> {
    let (ledger, transaction) = load_guarded_install_transaction(root, &request.guard)?;
    if !eligible(&transaction) {
        return Err("reconcile_forward_transaction_not_eligible".into());
    }
    let paths = install_paths(root);
    let drain_path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    require_drain(&drain_path, &transaction)?;
    let candidate = candidate_identity(&transaction, request)?;
    let generation = &transaction.candidate_generation_id;
    let executable = selected_executable(root, &paths, &transaction)?;
    let host = ingress.observe()?;
    require_runtime_peer(&host, &transaction, candidate, probes)?;
    let source_revision = probes.source_revision(&executable)?;
    let chrome_start_token = probes.chrome_token(request.chrome_pid)?;
    let manifests = session_supervisor::supervised_manifests(supervisor)?;
    require_lane_generation(&paths, &transaction, &executable, &manifests)?;

    let dashboard_state = dashboard.load()?;
    let (shadow, needs_promotion) = recovery_shadow(&dashboard_state, &transaction)?;
    verify_shadow(shadow, &executable, &transaction.candidate_binary_sha256)?;

    let recheck_live = || {
        require_drain(&drain_path, &transaction)?;
        if selected_executable(root, &paths, &transaction)? != executable {
            return Err("reconcile_forward_selected_generation_changed".into());
        }
        let observed_host = ingress.observe()?;
        if observed_host != host {
            return Err("reconcile_forward_runtime_ingress_changed".into());
        }
        require_runtime_peer(&observed_host, &transaction, candidate, probes)?;
        if probes.chrome_token(request.chrome_pid).as_deref() != Ok(chrome_start_token.as_str()) {
            return Err("reconcile_forward_chrome_identity_changed".into());
        }
        Ok(())
    };
    let recheck_identity = || {
        let (_, current) = load_guarded_install_transaction(root, &request.guard)?;
        if current != transaction {
            return Err("reconcile_forward_ledger_changed".into());
        }
        recheck_live()
    };
    let live_census_digest =
        probes.census_digest(supervisor, &host.selected_backend().socket_dir)?;
    let recovery_digest = workstation_bytes_sha256(
        &serde_json::to_vec(&(
            &transaction,
            &live_census_digest,
            &host,
            &source_revision,
            request.chrome_pid,
            &chrome_start_token,
            &manifests,
            dashboard_state.revision,
            shadow,
        ))
        .map_err(|_| "reconcile_forward_digest_encoding_failed")?,
    );
    recheck_identity()?;
    require_manifests(supervisor, &paths, &transaction, &executable, &manifests)?;
    if dashboard.load()? != dashboard_state {
        return Err("reconcile_forward_dashboard_cas_conflict".into());
    }
    let mut report = serde_json::json!({
        "success": true,
        "changed": false,
        "action": "reconcile-forward",
        "transactionId": transaction.transaction_id,
        "revision": transaction.revision,
        "state": transaction.state,
        "selectedGenerationId": generation,
        "sourceRevision": source_revision,
        "historicalCensusDigest": transaction.runtime_census_digest,
        "recoveryDigest": recovery_digest,
        "admissionDraining": true,
    });
    let Some(expected) = &request.recovery_digest else {
        return Ok(report);
    };
    if expected != &recovery_digest {
        return Err("reconcile_forward_recovery_digest_changed".into());
    }

    let rebound = session_supervisor::rebind_running_candidate_manifests(
        supervisor,
        &manifests,
        &executable,
        &transaction.candidate_binary_sha256,
        &host.selected_backend().socket_dir,
        recheck_identity,
    )?;
    let recheck_rebound = || {
        recheck_identity()?;
        require_manifests(supervisor, &paths, &transaction, &executable, &rebound)
    };
    recheck_rebound()?;
    probes
        .reload_user_units()
        .map_err(|error| format!("reconcile_forward_daemon_reload_failed:{error}"))?;
    let selected_dashboard = if needs_promotion {
        dashboard.commit_candidate_deployment_guarded(dashboard_state.revision, |current| {
            if current != shadow {
                return Err("reconcile_forward_dashboard_cas_conflict".into());
            }
            recheck_rebound()
        })?
    } else {
        dashboard_state.clone()
    };
    verify_shadow(shadow, &executable, &transaction.candidate_binary_sha256)?;
    recheck_rebound()?;
    if selected_dashboard.selected_backend() != shadow || dashboard.load()? != selected_dashboard {
        return Err("reconcile_forward_dashboard_cas_conflict".into());
    }

    let mut accepted = transaction.clone();
    accepted.stop_reason = None;
    accepted.dashboard_validation_summary = Some("reconcile_forward_shadow_selected".into());
    accepted.terminal_result = Some("accepted".into());
    persist_upgrade_transition(
        &ledger,
        &mut accepted,
        UpgradeTransactionState::Accepted,
        "reconcile_forward_accepted",
    )?;
    let mut accepted_guard = request.guard.clone();
    accepted_guard.expected_revision = accepted.revision;
    let require_accepted = || -> Result<(), String> {
        if load_guarded_install_transaction(root, &accepted_guard)?.1 != accepted {
            return Err("reconcile_forward_ledger_changed".into());
        }
        Ok(())
    };
    let open_admission = || -> Result<(), String> {
        recheck_live()?;
        require_manifests(supervisor, &paths, &transaction, &executable, &rebound)?;
        if dashboard.load()? != selected_dashboard {
            return Err("reconcile_forward_dashboard_cas_conflict".into());
        }
        require_accepted()?;
        require_drain(&drain_path, &transaction)?;
        fs::remove_file(&drain_path)
            .map_err(display_io("reopen exact runtime admission", &drain_path))?;
        Ok(())
    };
    if let Err(error) = open_admission() {
        if require_accepted().is_ok() && require_drain(&drain_path, &transaction).is_ok() {
            write_private_json_atomic(&ledger, &transaction)?;
        }
        return Err(error);
    }
    if probes.chrome_token(request.chrome_pid).as_deref() != Ok(chrome_start_token.as_str()) {
        require_accepted()?;
        restore_admission_after_chrome_change(&drain_path, &transaction)?;
        write_private_json_atomic(&ledger, &transaction)?;
        return Err("reconcile_forward_chrome_identity_changed".into());
    }
    report["changed"] = true.into();
    report["revision"] = accepted.revision.into();
    report["state"] = "accepted".into();
    report["admissionDraining"] = false.into();
    Ok(report)
}

// Re-fence admission without replacing another operation's drain. An incomplete
// write leaves a malformed drain, which the admission reader also refuses.
fn restore_admission_after_chrome_change(
    path: &Path,
    transaction: &UpgradeTransaction,
) -> Result<(), String> {
    let drain = RuntimeAdmissionDrain {
        schema_version: crate::runtime_adoption::RUNTIME_ADOPTION_SCHEMA_VERSION.into(),
        transaction_id: transaction.transaction_id.clone(),
        candidate_generation_id: transaction.candidate_generation_id.clone(),
        transaction_revision: transaction.revision,
        recorded_at: runtime_adoption_timestamp(),
    };
    use std::os::unix::fs::OpenOptionsExt;
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(display_io("restore runtime admission drain", path))?;
    serde_json::to_writer(file, &drain)
        .map_err(|error| format!("reconcile_forward_admission_restore_failed:{error}"))
}

fn require_drain(path: &Path, transaction: &UpgradeTransaction) -> Result<(), String> {
    let drain: RuntimeAdmissionDrain =
        serde_json::from_slice(&fs::read(path).map_err(|_| "reconcile_forward_admission_missing")?)
            .map_err(|_| "reconcile_forward_admission_invalid")?;
    if drain.schema_version != crate::runtime_adoption::RUNTIME_ADOPTION_SCHEMA_VERSION
        || drain.transaction_id != transaction.transaction_id
        || drain.transaction_revision != transaction.revision
        || drain.candidate_generation_id != transaction.candidate_generation_id
    {
        return Err("reconcile_forward_admission_changed".into());
    }
    Ok(())
}

fn candidate_identity<'a>(
    transaction: &'a UpgradeTransaction,
    request: &Request,
) -> Result<&'a RuntimeHostIdentityEvidence, String> {
    transaction
        .runtime_host_convergence
        .as_ref()
        .and_then(|record| record.candidate_host.as_ref())
        .filter(|candidate| {
            candidate.pid == request.candidate_pid
                && candidate.process_start_token == request.candidate_start_token
                && candidate.generation_id == transaction.candidate_generation_id
                && candidate.binary_sha256 == transaction.candidate_binary_sha256
                && candidate.endpoint_key == crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY
        })
        .ok_or_else(|| "reconcile_forward_ledger_candidate_mismatch".into())
}

fn selected_executable(
    root: &Path,
    paths: &InstallPaths,
    transaction: &UpgradeTransaction,
) -> Result<PathBuf, String> {
    let generation = Path::new(&transaction.candidate_generation_id);
    let mut parts = generation.components();
    if !matches!(parts.next(), Some(std::path::Component::Normal(_)))
        || parts.next().is_some()
        || fs::read_link(&paths.current_selector).as_deref().ok()
            != Some(Path::new("generations").join(generation).as_path())
    {
        return Err("reconcile_forward_selected_generation_changed".into());
    }
    validate_install_transaction_candidate(root, transaction)?;
    let executable = paths
        .generations_dir
        .join(generation)
        .join("bin/agent-browser");
    if !fs::symlink_metadata(&executable).is_ok_and(|metadata| metadata.is_file()) {
        return Err("reconcile_forward_selected_executable_invalid".into());
    }
    Ok(executable)
}

fn require_runtime_peer(
    registry: &RuntimeHostIngressRegistry,
    transaction: &UpgradeTransaction,
    candidate: &RuntimeHostIdentityEvidence,
    probes: &impl RecoveryHost,
) -> Result<(), String> {
    let backend = registry.selected_backend();
    if registry.boot_epoch_status() != BootEpochStatus::Current
        || registry.active_transaction_id.is_some()
        || registry.candidate_backend().is_some()
        || registry.selected_transaction_id() != Some(transaction.transaction_id.as_str())
        || backend.topology != RuntimeHostTopology::SingleHost
        || backend.pid != candidate.pid
        || backend.generation_id != candidate.generation_id
        || backend.binary_sha256 != candidate.binary_sha256
        || backend.socket_identity != candidate.socket_identity
    {
        return Err("reconcile_forward_runtime_ingress_mismatch".into());
    }
    probes
        .peer(&backend.socket_dir, candidate)
        .map_err(|error| format!("reconcile_forward_runtime_peer_unproven:{error}"))
}

fn selected_source_revision(executable: &Path) -> Result<String, String> {
    // The kernel peer's executable hash was checked against this sealed
    // executable, so its embedded source revision is the peer's revision.
    let mut command = Command::new(executable);
    command.env_clear().args(["--version", "--json"]);
    let crate::remote_view_doctor::DoctorCommandResult::Output(output) =
        crate::remote_view_doctor::run_command_with_timeout(
            command,
            std::time::Duration::from_secs(5),
        )
    else {
        return Err("reconcile_forward_selected_source_revision_unavailable".into());
    };
    if !output.status.success() {
        return Err("reconcile_forward_selected_source_revision_unavailable".into());
    }
    let value: Value = serde_json::from_slice(&output.stdout)
        .map_err(|_| "reconcile_forward_selected_source_revision_unavailable")?;
    value["sourceRevision"]
        .as_str()
        .filter(|revision| {
            matches!(revision.len(), 40 | 64)
                && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
        .map(str::to_owned)
        .ok_or_else(|| "reconcile_forward_selected_source_revision_unavailable".into())
}

fn observe_chrome(pid: u32) -> Result<String, String> {
    if fs::metadata(format!("/proc/{pid}"))
        .map(|metadata| metadata.uid())
        .ok()
        == Some(unsafe { libc::geteuid() })
    {
        if let ProcessObservation::Observed(observed) = observe_process(pid) {
            if matches!(
                observed.browser_family.as_deref(),
                Some("chrome" | "chromium")
            ) {
                if let Some(token) = observed.start_token.filter(|token| !token.is_empty()) {
                    return Ok(token);
                }
            }
        }
    }
    Err("reconcile_forward_chrome_identity_unproven".into())
}

fn require_lane_generation(
    paths: &InstallPaths,
    transaction: &UpgradeTransaction,
    executable: &Path,
    manifests: &[SessionSupervisorManifest],
) -> Result<(), String> {
    let old = transaction.old_generation_id.as_deref().and_then(|id| {
        let path = Path::new(id);
        let mut parts = path.components();
        (matches!(parts.next(), Some(std::path::Component::Normal(_))) && parts.next().is_none())
            .then(|| paths.generations_dir.join(path).join("bin/agent-browser"))
    });
    if manifests.is_empty()
        || manifests.iter().any(|manifest| {
            let path = Path::new(&manifest.executable_path);
            if path == executable {
                manifest.executable_sha256 != transaction.candidate_binary_sha256
            } else {
                Some(path) != old.as_deref()
                    || workstation_file_sha256(path).as_deref()
                        != Ok(manifest.executable_sha256.as_str())
            }
        })
    {
        return Err("reconcile_forward_lane_executable_changed".into());
    }
    Ok(())
}

fn require_manifests(
    supervisor: &SessionSupervisorPaths,
    paths: &InstallPaths,
    transaction: &UpgradeTransaction,
    executable: &Path,
    expected: &[SessionSupervisorManifest],
) -> Result<(), String> {
    if session_supervisor::supervised_manifests(supervisor)? != expected {
        return Err("reconcile_forward_lane_executable_changed".into());
    }
    require_lane_generation(paths, transaction, executable, expected)
}

fn recovery_shadow<'a>(
    state: &'a crate::dashboard_ingress::DashboardIngressRegistry,
    transaction: &UpgradeTransaction,
) -> Result<(&'a DashboardBackend, bool), String> {
    let shadow_port = transaction
        .successor_fields
        .get("dashboardShadowPort")
        .and_then(Value::as_u64)
        .and_then(|port| u16::try_from(port).ok());
    let matches_shadow = |backend: &DashboardBackend| {
        backend.generation_id == transaction.candidate_generation_id
            && Some(backend.port) == shadow_port
    };
    match state.candidate_backend() {
        Some(candidate) if matches_shadow(candidate) => Ok((candidate, true)),
        None if matches_shadow(state.selected_backend()) => Ok((state.selected_backend(), false)),
        _ => Err("reconcile_forward_dashboard_shadow_missing".into()),
    }
}

fn verify_shadow(
    backend: &DashboardBackend,
    executable: &Path,
    sha256: &str,
) -> Result<(), String> {
    let observed = crate::dashboard_ingress::observe_dashboard_backend(
        backend.port,
        &backend.generation_id,
        executable,
        sha256,
    )
    .map_err(|error| format!("reconcile_forward_dashboard_shadow_unhealthy:{error}"))?;
    if observed != *backend {
        return Err("reconcile_forward_dashboard_shadow_manifest_changed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests;
