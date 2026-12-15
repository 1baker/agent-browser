//! Resume the interrupted workstation upgrade from proven cold runtime ingress.
use super::*;
use crate::runtime_adoption::{RuntimeAdmissionDrain, UpgradeTransaction, UpgradeTransactionState};
use crate::runtime_host_supervisor_takeover as takeover;
use crate::session_supervisor::{self, RuntimeHostSupervisorObservation};
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

pub(super) const FLAG: &str = "--exited-cold-recovery";
const RETIRED_CANDIDATE: &str = "exitedColdRetiredCandidate";

struct Evidence {
    path: PathBuf,
    transaction: UpgradeTransaction,
    ingress: RuntimeHostIngressRegistry,
    supervisor: RuntimeHostSupervisorObservation,
    protection: BrowserProtection,
}

#[derive(Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProtectedBrowserPin {
    pid: u32,
    start_token: String,
    executable_sha256: String,
    user_data_dir: PathBuf,
    cdp_port: u16,
}

#[derive(PartialEq, Eq)]
enum BrowserProtection {
    Strict(takeover::RecoveryLaneProtection),
    Legacy {
        session: String,
        stream_port: u16,
        listener_inodes: BTreeSet<String>,
    },
}

fn qualify_browser(
    lane: &session_supervisor::SessionSupervisorManifest,
    runtime_pid: u32,
    pin: Option<&ProtectedBrowserPin>,
) -> Result<BrowserProtection, String> {
    let Some(pin) = pin else {
        return takeover::qualify_protected_lane(lane, runtime_pid).map(BrowserProtection::Strict);
    };
    use crate::native::service_store::{JsonServiceStateStore, ServiceStateStore};
    let store = JsonServiceStateStore::new(JsonServiceStateStore::default_path()?);
    if lane.runtime_profile.is_some() {
        return Err("protected_browser_pin_not_applicable".into());
    }
    if store.recovery_required() {
        return Err("runtime_host_takeover_recovery_service_state_unstable".into());
    }
    let state = store.load_without_recovery()?;
    if !state.browser_process_identities.is_empty() {
        return Err("protected_browser_pin_not_applicable".into());
    }

    let listener_inodes = qualify_pinned_process(pin, runtime_pid, lane.stream_port)?;
    if store.recovery_required() {
        return Err("runtime_host_takeover_recovery_service_state_unstable".into());
    }
    Ok(BrowserProtection::Legacy {
        session: lane.session.clone(),
        stream_port: lane.stream_port,
        listener_inodes,
    })
}

fn qualify_pinned_process(
    pin: &ProtectedBrowserPin,
    runtime_pid: u32,
    stream_port: u16,
) -> Result<BTreeSet<String>, String> {
    use crate::process_identity::{current_boot_epoch, observe_process, ProcessObservation};
    if pin.pid == 0 || pin.pid == runtime_pid {
        return Err("protected_browser_pin_pid_invalid".into());
    }
    let ProcessObservation::Observed(before) = observe_process(pin.pid) else {
        return Err("protected_browser_pin_process_unavailable".into());
    };
    if before.start_token.as_deref() != Some(&pin.start_token)
        || !current_boot_epoch().is_some_and(|boot| {
            pin.start_token
                .strip_prefix(&boot)
                .and_then(|ticks| ticks.strip_prefix(':'))
                .is_some_and(|ticks| ticks.parse::<u64>().is_ok())
        })
    {
        return Err("protected_browser_pin_start_token_changed".into());
    }
    let proc_dir = PathBuf::from(format!("/proc/{}", pin.pid));
    if workstation_file_sha256(&proc_dir.join("exe")).as_deref()
        != Ok(pin.executable_sha256.as_str())
    {
        return Err("protected_browser_pin_executable_changed".into());
    }
    qualify_pin_profile(pin, &proc_dir)?;
    let cgroups =
        read_pin_cgroups(pin.pid).map_err(|_| "protected_browser_pin_cgroup_unavailable")?;
    require_safe_recovery_cgroups(
        &cgroups,
        pin.pid,
        session_supervisor::runtime_host_process_mode_main_pid,
    )?;
    if pin.cdp_port == 0 || pin.cdp_port == stream_port {
        return Err("protected_browser_pin_cdp_port_invalid".into());
    }
    let listeners = takeover::verify_ipv4_loopback_listener_owner(pin.pid, pin.cdp_port)
        .map_err(|_| "protected_browser_pin_cdp_listener_unproven")?;
    qualify_pin_profile(pin, &proc_dir)?;
    if observe_process(pin.pid) != ProcessObservation::Observed(before)
        || read_pin_cgroups(pin.pid).as_deref().ok() != Some(&cgroups)
    {
        return Err("protected_browser_pin_observation_changed".into());
    }
    Ok(listeners)
}

fn qualify_pin_profile(pin: &ProtectedBrowserPin, proc_dir: &Path) -> Result<(), String> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    let profile = &pin.user_data_dir;
    if !profile.is_absolute()
        || fs::canonicalize(profile)
            .as_deref()
            .ok()
            .map(Path::as_os_str)
            != Some(profile.as_os_str())
    {
        return Err("protected_browser_pin_user_data_dir_invalid".into());
    }

    const LOCK_MISMATCH: &str = "protected_browser_pin_profile_lock_mismatch";
    let mut hostname = [0u8; 256];
    // The bounded buffer is writable for its full length. A truncated or
    // otherwise unterminated hostname cannot establish the lock identity.
    if unsafe { libc::gethostname(hostname.as_mut_ptr().cast(), hostname.len()) } != 0 {
        return Err(LOCK_MISMATCH.into());
    }
    let end = hostname
        .iter()
        .position(|byte| *byte == 0)
        .filter(|end| *end > 0)
        .ok_or(LOCK_MISMATCH)?;
    let mut expected_lock = hostname[..end].to_vec();
    expected_lock.extend(format!("-{}", pin.pid).bytes());
    let expected_lock = std::ffi::OsString::from_vec(expected_lock);
    if fs::read_link(profile.join("SingletonLock"))
        .as_deref()
        .ok()
        .map(Path::as_os_str)
        != Some(expected_lock.as_os_str())
    {
        return Err(LOCK_MISMATCH.into());
    }

    const FDS_ABSENT: &str = "protected_browser_pin_profile_fds_absent";
    let entries = fs::read_dir(proc_dir.join("fd")).map_err(|_| FDS_ABSENT)?;
    let has_profile_fd = entries.filter_map(Result::ok).any(|entry| {
        let descriptor = entry.path();
        let Ok(target) = fs::read_link(&descriptor) else {
            return false;
        };
        if !target.is_absolute() || target.as_os_str().as_bytes().ends_with(b" (deleted)") {
            return false;
        }
        fs::canonicalize(descriptor).is_ok_and(|resolved| {
            resolved
                .strip_prefix(profile)
                .is_ok_and(|relative| !relative.as_os_str().is_empty())
        })
    });
    if !has_profile_fd {
        return Err(FDS_ABSENT.into());
    }
    Ok(())
}

fn read_pin_cgroups(pid: u32) -> std::io::Result<String> {
    #[cfg(test)]
    if let Some(cgroups) = FIXTURE_CGROUP.with(|entry| {
        entry
            .get()
            .filter(|(fixture_pid, _)| *fixture_pid == pid)
            .map(|(_, cgroup)| cgroup)
    }) {
        return Ok(cgroups.into());
    }
    fs::read_to_string(format!("/proc/{pid}/cgroup"))
}

#[cfg(test)]
thread_local! {
    static FIXTURE_CGROUP: std::cell::Cell<Option<(u32, &'static str)>> = const {
        std::cell::Cell::new(None)
    };
}

#[cfg(test)]
pub(super) fn fixture_runtime_cgroup(pid: u32) -> impl Drop {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            FIXTURE_CGROUP.with(|entry| entry.set(None));
        }
    }
    FIXTURE_CGROUP.with(|entry| {
        let old = entry.replace(Some((
            pid,
            "0::/user.slice/user@1000.service/app.slice/agent-browser-runtime-host.service",
        )));
        assert!(old.is_none());
    });
    Restore
}

fn require_safe_recovery_cgroups(
    cgroups: &str,
    pin_pid: u32,
    observe_runtime_main_pid: impl FnOnce() -> Result<u32, String>,
) -> Result<(), String> {
    if cgroups.is_empty() {
        return Err("protected_browser_pin_cgroup_unavailable".into());
    }
    let mut in_runtime_host = false;
    for row in cgroups.lines() {
        let path = row
            .splitn(3, ':')
            .nth(2)
            .filter(|path| path.starts_with('/'))
            .ok_or("protected_browser_pin_cgroup_unavailable")?;
        for name in path.split('/') {
            match name {
                "agent-browser-dashboard.service" => {
                    return Err("protected_browser_pin_in_recovery_cgroup".into());
                }
                "agent-browser-runtime-host.service" => in_runtime_host = true,
                _ => {}
            }
        }
    }
    if in_runtime_host && observe_runtime_main_pid()? == pin_pid {
        return Err("protected_browser_pin_is_runtime_main_pid".into());
    }
    Ok(())
}

#[derive(Default)]
struct Report {
    checks: Vec<Value>,
    first_failure: Option<String>,
}

impl Report {
    fn check<T>(
        &mut self,
        name: &str,
        run: impl FnOnce() -> Option<Result<T, String>>,
    ) -> Option<T> {
        let (record, value) = match run() {
            Some(Ok(value)) => (
                serde_json::json!({"name": name, "status": "pass"}),
                Some(value),
            ),
            Some(Err(code)) => {
                let record = serde_json::json!({"name": name, "status": "fail", "code": code});
                self.first_failure.get_or_insert(code);
                (record, None)
            }
            None => (serde_json::json!({"name": name, "status": "skipped"}), None),
        };
        self.checks.push(record);
        value
    }

    fn refusal(&self) -> String {
        self.first_failure
            .clone()
            .unwrap_or_else(|| "exited_cold_qualification_incomplete".into())
    }
}

pub(super) fn parse(
    args: &[String],
    qualification: bool,
) -> Result<(InstallTransactionMutationGuard, Option<ProtectedBrowserPin>), String> {
    if !args
        .iter()
        .take(3)
        .map(String::as_str)
        .eq(["install", "transactions", "resume"])
        || args.iter().filter(|arg| arg.as_str() == FLAG).count() != 1
        || args
            .iter()
            .filter(|arg| arg.as_str() == "--qualify-only")
            .count()
            != usize::from(qualification)
    {
        return Err("exited_cold_invalid_command".into());
    }
    let mut guard_args = Vec::new();
    let mut pin = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            FLAG | "--qualify-only" => {}
            "--protected-browser" if pin.is_none() => {
                let value = args.next().ok_or("protected_browser_pin_invalid")?;
                pin =
                    Some(serde_json::from_str(value).map_err(|_| "protected_browser_pin_invalid")?);
            }
            "--protected-browser" => return Err("protected_browser_pin_repeated".into()),
            _ => guard_args.push(arg.clone()),
        }
    }
    Ok((
        parse_install_transaction_mutation_guard(&guard_args, "resume")?,
        pin,
    ))
}

pub(super) fn qualification(args: &[String]) -> (bool, Value) {
    let mut report = Report::default();
    let request = report.check("request", || Some(parse(args, true)));
    let root = report.check("workstation", || Some(workstation_root()));
    let (guard, pin) = request
        .as_ref()
        .map_or((None, None), |(guard, pin)| (Some(guard), pin.as_ref()));
    let result = qualify(root.as_deref(), guard, pin, &mut report);
    (
        result.is_ok(),
        serde_json::json!({
            "schemaVersion": 1,
            "mode": "qualify_only",
            "recovery": "exited_cold",
            "result": if result.is_ok() { "pass" } else { "refused" },
            "checks": report.checks,
        }),
    )
}

fn qualify(
    root: Option<&Path>,
    guard: Option<&InstallTransactionMutationGuard>,
    pin: Option<&ProtectedBrowserPin>,
    report: &mut Report,
) -> Result<Evidence, String> {
    let loaded = report.check("transaction", || {
        Some(load_guarded_install_transaction(root?, guard?))
    });
    let transaction = loaded.as_ref().map(|(_, transaction)| transaction);
    let paths = root.map(install_paths);
    report.check("phase", || {
        let transaction = transaction?;
        Some(
            if forward_adoption_eligible(transaction)
                && interrupted_supervisor_takeover(transaction)
                && !transaction.successor_fields.contains_key(RETIRED_CANDIDATE)
                && crate::runtime_adoption::upgrade_runtime_preservation_proven(transaction)
            {
                Ok(())
            } else {
                Err("exited_cold_transaction_not_eligible".into())
            },
        )
    });
    report.check("payload", || {
        let transaction = transaction?;
        let paths = paths.as_ref()?;
        Some(
            validate_install_transaction_candidate(root?, transaction)
                .and_then(|()| verify_selector(paths, transaction)),
        )
    });
    report.check("drain", || Some(require_exact_drain(root?, transaction?)));
    let hosts = report.check("ledger_hosts", || Some(ledger_hosts(transaction?)));
    for (name, index) in [("old_host_exited", 0), ("candidate_host_exited", 1)] {
        report.check(name, || {
            let (old, candidate) = hosts?;
            Some(
                if takeover::recorded_host_exit_proven([old, candidate][index]) {
                    Ok(())
                } else {
                    Err(format!("exited_cold_{name}_unproven"))
                },
            )
        });
    }
    let socket = report.check("socket_scope", || {
        Some(candidate_runtime_host_socket_dir(
            &transaction?.transaction_id,
        ))
    });
    let ingress = report.check("ingress", || Some(repository().observe()));
    let selected = ingress
        .as_ref()
        .map(RuntimeHostIngressRegistry::selected_backend);
    report.check("selected_scope", || {
        let ingress = ingress.as_ref()?;
        let selected = selected?;
        let (_, candidate) = hosts?;
        Some(
            if ingress.boot_epoch_status() == BootEpochStatus::Current
                && ingress.active_transaction_id.is_none()
                && ingress.candidate_backend().is_none()
                && ingress.fallback_backend().is_none()
                && selected.topology == crate::runtime_host_ingress::RuntimeHostTopology::SingleHost
                && selected.generation_id == candidate.generation_id
                && selected.binary_sha256 == candidate.binary_sha256
                && &selected.socket_dir == socket.as_ref()?
            {
                Ok(())
            } else {
                Err("exited_cold_ingress_scope_changed".into())
            },
        )
    });
    report.check("selected_host_exited", || {
        Some(verify_selected_exit(selected?, hosts?.1))
    });
    let mut observed_unit = None;
    report.check("unit", || {
        Some(
            session_supervisor::runtime_host_supervisor_configuration().and_then(|unit| {
                let status = require_inactive_unit(&unit);
                observed_unit = Some(unit);
                status
            }),
        )
    });
    let lane = report.check("manifest", || {
        Some(verify_manifest(
            paths.as_ref()?,
            transaction?,
            observed_unit.as_ref()?,
        ))
    });
    report.check("listeners_absent", || {
        Some(verify_cold_listeners(
            socket.as_ref()?,
            observed_unit.as_ref()?,
        ))
    });
    let protection = report.check("protected_browser", || {
        Some(qualify_browser(lane?, selected?.pid, pin))
    });
    report.check("prior_takeover", || {
        Some(takeover::qualify_cold_supersession(
            transaction?,
            ingress.as_ref()?,
        ))
    });

    if report.checks.iter().any(|check| check["status"] != "pass") {
        return Err(report.refusal());
    }
    let ((path, transaction), ingress, supervisor, protection) = loaded
        .zip(ingress)
        .zip(observed_unit)
        .zip(protection)
        .map(|(((loaded, ingress), unit), protection)| (loaded, ingress, unit, protection))
        .ok_or_else(|| report.refusal())?;
    Ok(Evidence {
        path,
        transaction,
        ingress,
        supervisor,
        protection,
    })
}

fn repository() -> RuntimeHostIngressRepository {
    RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path())
}

fn verify_selector(paths: &InstallPaths, transaction: &UpgradeTransaction) -> Result<(), String> {
    if selected_generation_id(paths).as_deref()
        != Some(transaction.candidate_generation_id.as_str())
    {
        return Err("exited_cold_selector_changed".into());
    }
    Ok(())
}

fn require_exact_drain(root: &Path, transaction: &UpgradeTransaction) -> Result<(), String> {
    let path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    let drain: RuntimeAdmissionDrain =
        serde_json::from_slice(&fs::read(&path).map_err(|_| "exited_cold_drain_unavailable")?)
            .map_err(|_| "exited_cold_drain_invalid")?;
    if drain.schema_version != crate::runtime_adoption::RUNTIME_ADOPTION_SCHEMA_VERSION
        || drain.transaction_id != transaction.transaction_id
        || drain.transaction_revision != transaction.revision
        || drain.candidate_generation_id != transaction.candidate_generation_id
    {
        return Err("exited_cold_drain_changed".into());
    }
    Ok(())
}

fn ledger_hosts(
    transaction: &UpgradeTransaction,
) -> Result<(&RuntimeHostIdentityEvidence, &RuntimeHostIdentityEvidence), String> {
    let record = transaction
        .runtime_host_convergence
        .as_ref()
        .ok_or("exited_cold_convergence_unavailable")?;
    let (Some(old), Some(candidate)) = (&record.old_host, &record.candidate_host) else {
        return Err("exited_cold_ledger_identity_unavailable".into());
    };
    if old.pid == candidate.pid
        || transaction.old_generation_id.as_deref() != Some(&old.generation_id)
        || candidate.generation_id != transaction.candidate_generation_id
        || candidate.binary_sha256 != transaction.candidate_binary_sha256
    {
        return Err("exited_cold_ledger_identity_changed".into());
    }
    Ok((old, candidate))
}

fn verify_selected_exit(
    selected: &RuntimeHostBackend,
    candidate: &RuntimeHostIdentityEvidence,
) -> Result<(), String> {
    if cold_forward::matches_backend(candidate, selected)
        && takeover::recorded_host_exit_proven(candidate)
    {
        return Ok(());
    }
    if matches!(
        crate::process_identity::observe_process(selected.pid),
        crate::process_identity::ProcessObservation::Missing
    ) {
        return Ok(());
    }
    Err("exited_cold_stray_alive_or_unknown".into())
}

fn observe_inactive_unit() -> Result<RuntimeHostSupervisorObservation, String> {
    let supervisor = session_supervisor::runtime_host_supervisor_configuration()?;
    require_inactive_unit(&supervisor)?;
    Ok(supervisor)
}

fn require_inactive_unit(supervisor: &RuntimeHostSupervisorObservation) -> Result<(), String> {
    if supervisor.main_pid.is_some()
        || !matches!(supervisor.active_state.as_str(), "inactive" | "failed")
    {
        return Err("exited_cold_unit_not_inactive".into());
    }
    Ok(())
}

fn verify_manifest<'a>(
    paths: &InstallPaths,
    transaction: &UpgradeTransaction,
    supervisor: &'a RuntimeHostSupervisorObservation,
) -> Result<&'a session_supervisor::SessionSupervisorManifest, String> {
    let [lane] = supervisor.manifests.as_slice() else {
        return Err("exited_cold_lane_vector_unproven".into());
    };
    let executable = paths
        .generations_dir
        .join(&transaction.candidate_generation_id)
        .join("bin/agent-browser");
    session_supervisor::verify_manifest_for_executable(lane, &executable)
        .map_err(|_| "exited_cold_supervisor_manifest_executable_changed")?;
    Ok(lane)
}

fn verify_cold_listeners(
    socket: &Path,
    supervisor: &RuntimeHostSupervisorObservation,
) -> Result<(), String> {
    let namespace = socket
        .parent()
        .ok_or("exited_cold_socket_namespace_missing")?;
    if !cold_forward::listener_paths(namespace)?.is_empty() {
        return Err("exited_cold_runtime_socket_still_listening".into());
    }
    takeover::require_released_lane_ports(supervisor)
}

pub(super) fn resume(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    pin: Option<&ProtectedBrowserPin>,
) -> Result<Value, String> {
    let Evidence {
        path,
        mut transaction,
        ingress,
        supervisor,
        protection,
    } = qualify(Some(root), Some(guard), pin, &mut Report::default())?;
    let paths = install_paths(root);
    with_transaction_candidate_install_custody(&paths, &mut transaction, |_| Ok(()))?;
    let repo = repository();
    let socket = &ingress.selected_backend().socket_dir;
    takeover::archive_cold_supersession(&transaction, &ingress, || {
        let repeated = qualify(Some(root), Some(guard), pin, &mut Report::default())?;
        if repeated.ingress != ingress
            || repeated.supervisor.manifests != supervisor.manifests
            || repeated.protection != protection
        {
            return Err("exited_cold_qualification_changed".into());
        }
        Ok(())
    })?;
    // The sealed supervisor predates this controller. Fence the registry so
    // its normal same-generation self-publication cannot select an unverified
    // process while the unit is coming up.
    let fenced = repo.fence_cold_start(&ingress, &transaction.transaction_id)?;
    transaction.stop_reason = None;
    transaction.terminal_result = None;
    persist_upgrade_transition(
        &path,
        &mut transaction,
        UpgradeTransactionState::RuntimesTransferring,
        "exited_cold_supervisor_starting",
    )?;
    persist_admission_drain(
        &root.join(".agent-browser/runtime-adoption/admission-drain.json"),
        &transaction,
    )?;

    let unit = observe_inactive_unit()?;
    if unit.manifests != supervisor.manifests {
        return Err("exited_cold_qualification_changed".into());
    }
    let executable = paths
        .generations_dir
        .join(&transaction.candidate_generation_id)
        .join("bin/agent-browser");
    session_supervisor::rebind_inactive_supervisors_after_accepted_upgrade(&executable)?;
    let unit = observe_inactive_unit()?;
    let lane = verify_manifest(&paths, &transaction, &unit)?;
    let mut expected_lane = supervisor.manifests[0].clone();
    expected_lane.provenance = lane.provenance.clone();
    if *lane != expected_lane
        || repo.observe()? != fenced
        || qualify_browser(lane, ingress.selected_backend().pid, pin)? != protection
    {
        return Err("exited_cold_qualification_changed".into());
    }
    let (old, candidate) = ledger_hosts(&transaction)?;
    if ![old, candidate]
        .into_iter()
        .all(takeover::recorded_host_exit_proven)
    {
        return Err("exited_cold_ledger_exit_changed".into());
    }
    verify_selected_exit(ingress.selected_backend(), candidate)?;
    verify_cold_listeners(socket, &unit)?;
    session_supervisor::start_runtime_host_supervisor_once()?;
    let (identity, selected) = wait_for_unit(&transaction, socket, &protection, pin)?;
    let published = repo.commit_cold_replacement(&fenced, &transaction.transaction_id, selected)?;
    takeover::complete_cold_supersession(&transaction, &published)?;
    let record = transaction
        .runtime_host_convergence
        .as_mut()
        .ok_or("exited_cold_convergence_unavailable")?;
    let retired = record
        .candidate_host
        .replace(identity)
        .ok_or("exited_cold_ledger_identity_unavailable")?;
    transaction.successor_fields.insert(
        RETIRED_CANDIDATE.into(),
        serde_json::to_value(retired).map_err(|error| error.to_string())?,
    );
    persist_upgrade_transition(
        &path,
        &mut transaction,
        UpgradeTransactionState::PostCommitValidating,
        "exited_cold_supervisor_verified",
    )?;
    let drain = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    persist_admission_drain(&drain, &transaction)?;
    let (_, mut prepared) = rehydrate_prepared_payload_transaction(root, path, transaction, false)?;
    let validation = validate_post_commit_transaction(root, &paths, &prepared)?;
    let unit = session_supervisor::runtime_host_supervisor_configuration()?;
    if repo.observe()? != published
        || qualify_published_browser(published.selected_backend(), pin)? != protection
        || unit.main_pid != Some(published.selected_backend().pid)
        || unit.active_state != "active"
        || unit.sub_state != "running"
    {
        return Err("exited_cold_supervisor_or_protected_browser_changed".into());
    }
    accept_prepared_payload_transaction(&paths, &mut prepared, validation, None)?;
    let status = workstation_upgrade_status_for_root(root)?;
    Ok(serde_json::json!({
        "schemaVersion": "agent-browser.install-transaction-action.v1",
        "success": true,
        "changed": true,
        "action": "resume",
        "transaction": install_transaction_summary(&prepared.transaction),
        "ready": status["ready"],
        "admissionDraining": status["admissionDraining"],
    }))
}

fn qualify_published_browser(
    selected: &RuntimeHostBackend,
    pin: Option<&ProtectedBrowserPin>,
) -> Result<BrowserProtection, String> {
    let lane = takeover::qualify_runtime_lane(selected)?;
    qualify_browser(&lane, selected.pid, pin)
}

fn wait_for_unit(
    transaction: &UpgradeTransaction,
    socket: &Path,
    protection: &BrowserProtection,
    pin: Option<&ProtectedBrowserPin>,
) -> Result<(RuntimeHostIdentityEvidence, RuntimeHostBackend), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        let unit = session_supervisor::runtime_host_supervisor_observation()?;
        if unit.active_state == "active"
            && unit.sub_state == "running"
            && unit
                .manifests
                .iter()
                .all(|lane| unit.reachable_stream_ports.contains(&lane.stream_port))
        {
            if let Ok((identity, backend)) = capture_runtime_host_identity(
                socket,
                &transaction.candidate_generation_id,
                &transaction.candidate_binary_sha256,
                true,
            ) {
                if unit.main_pid != Some(identity.pid) {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
                takeover::verify_selected_unix_listener(
                    identity.pid,
                    &socket.join("runtime-host.sock"),
                )?;
                crate::connection::connect_exact_runtime_peer(socket, &identity)?;
                if &qualify_published_browser(&backend, pin)? != protection {
                    return Err("exited_cold_protected_browser_changed".into());
                }
                if cold_forward::listener_paths(
                    socket
                        .parent()
                        .ok_or("exited_cold_socket_namespace_missing")?,
                )? != [socket.join("runtime-host.sock")]
                {
                    return Err("exited_cold_unexpected_runtime_listener".into());
                }
                return Ok((identity, backend));
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err("exited_cold_supervisor_readiness_timeout".into())
}

#[cfg(test)]
mod tests {
    use super::require_safe_recovery_cgroups;

    const RUNTIME: &str =
        "0::/user.slice/user@1000.service/app.slice/agent-browser-runtime-host.service";
    const DASHBOARD: &str =
        "0::/user.slice/user@1000.service/app.slice/agent-browser-dashboard.service";

    #[test]
    fn exited_cold_pin_allows_non_main_browser_in_process_mode_runtime_cgroup() {
        assert_eq!(require_safe_recovery_cgroups(RUNTIME, 10, || Ok(0)), Ok(()));
        assert_eq!(
            require_safe_recovery_cgroups(RUNTIME, 10, || Ok(11)),
            Ok(())
        );
        assert_eq!(
            require_safe_recovery_cgroups(RUNTIME, 10, || Ok(10)).unwrap_err(),
            "protected_browser_pin_is_runtime_main_pid"
        );
        assert_eq!(
            require_safe_recovery_cgroups(RUNTIME, 10, || Err("unreadable".into())).unwrap_err(),
            "unreadable"
        );
    }

    #[test]
    fn exited_cold_pin_refuses_dashboard_cgroup_even_with_runtime_membership() {
        let never_query_unit = || panic!("the runtime-host properties are irrelevant");
        assert_eq!(
            require_safe_recovery_cgroups(&format!("{RUNTIME}\n{DASHBOARD}"), 10, never_query_unit)
                .unwrap_err(),
            "protected_browser_pin_in_recovery_cgroup"
        );
        assert!(require_safe_recovery_cgroups(
            "0::/user.slice/browser.scope",
            10,
            never_query_unit
        )
        .is_ok());
        assert!(require_safe_recovery_cgroups("", 10, never_query_unit).is_err());
    }
}
