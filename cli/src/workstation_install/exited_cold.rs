//! Resume the interrupted workstation upgrade from proven cold runtime ingress.
use super::*;
use crate::runtime_adoption::{RuntimeAdmissionDrain, UpgradeTransaction, UpgradeTransactionState};
use crate::runtime_host_supervisor_takeover as takeover;
use crate::session_supervisor::{self, RuntimeHostSupervisorObservation};
use std::time::{Duration, Instant};

pub(super) const FLAG: &str = "--exited-cold-recovery";
const RETIRED_CANDIDATE: &str = "exitedColdRetiredCandidate";

struct Evidence {
    path: PathBuf,
    transaction: UpgradeTransaction,
    ingress: RuntimeHostIngressRegistry,
    supervisor: RuntimeHostSupervisorObservation,
    protection: takeover::RecoveryLaneProtection,
}

#[derive(Default)]
struct Report(Vec<Value>);

impl Report {
    fn check<T>(&mut self, name: &str, result: Result<T, String>) -> Result<T, String> {
        self.0.push(match &result {
            Ok(_) => serde_json::json!({"name": name, "status": "pass"}),
            Err(code) => serde_json::json!({"name": name, "status": "fail", "code": code}),
        });
        result
    }
}

pub(super) fn parse(
    args: &[String],
    qualification: bool,
) -> Result<InstallTransactionMutationGuard, String> {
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
    let args = args
        .iter()
        .filter(|arg| !matches!(arg.as_str(), FLAG | "--qualify-only"))
        .cloned()
        .collect::<Vec<_>>();
    parse_install_transaction_mutation_guard(&args, "resume")
}

pub(super) fn qualification(args: &[String]) -> (bool, Value) {
    let mut report = Report::default();
    let result = (|| {
        let guard = report.check("request", parse(args, true))?;
        let root = report.check("workstation", workstation_root())?;
        qualify(&root, &guard, &mut report).map(|_| ())
    })();
    for name in [
        "request",
        "workstation",
        "transaction",
        "phase",
        "payload",
        "drain",
        "ledger_hosts",
        "old_host_exited",
        "candidate_host_exited",
        "socket_scope",
        "ingress",
        "selected_scope",
        "selected_host_exited",
        "unit",
        "manifest",
        "listeners_absent",
        "protected_browser",
        "prior_takeover",
    ]
    .into_iter()
    .skip(report.0.len())
    {
        report
            .0
            .push(serde_json::json!({"name": name, "status": "skipped"}));
    }
    (
        result.is_ok(),
        serde_json::json!({
            "schemaVersion": 1,
            "mode": "qualify_only",
            "recovery": "exited_cold",
            "result": if result.is_ok() { "pass" } else { "refused" },
            "checks": report.0,
        }),
    )
}

fn qualify(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    report: &mut Report,
) -> Result<Evidence, String> {
    let (path, transaction) =
        report.check("transaction", load_guarded_install_transaction(root, guard))?;
    report.check(
        "phase",
        if forward_adoption_eligible(&transaction)
            && interrupted_supervisor_takeover(&transaction)
            && !transaction.successor_fields.contains_key(RETIRED_CANDIDATE)
            && crate::runtime_adoption::upgrade_runtime_preservation_proven(&transaction)
        {
            Ok(())
        } else {
            Err("exited_cold_transaction_not_eligible".into())
        },
    )?;
    let paths = install_paths(root);
    report.check(
        "payload",
        validate_install_transaction_candidate(root, &transaction)
            .and_then(|()| verify_selector(&paths, &transaction)),
    )?;
    report.check("drain", require_exact_drain(root, &transaction))?;
    let (old, candidate) = report.check("ledger_hosts", ledger_hosts(&transaction))?;
    for (name, host) in [
        ("old_host_exited", old),
        ("candidate_host_exited", candidate),
    ] {
        report.check(
            name,
            if takeover::recorded_host_exit_proven(host) {
                Ok(())
            } else {
                Err(format!("exited_cold_{name}_unproven"))
            },
        )?;
    }
    let socket = report.check(
        "socket_scope",
        candidate_runtime_host_socket_dir(&transaction.transaction_id),
    )?;
    let ingress = report.check("ingress", repository().observe())?;
    let selected = ingress.selected_backend();
    report.check(
        "selected_scope",
        if ingress.boot_epoch_status() == BootEpochStatus::Current
            && ingress.active_transaction_id.is_none()
            && ingress.candidate_backend().is_none()
            && ingress.fallback_backend().is_none()
            && selected.topology == crate::runtime_host_ingress::RuntimeHostTopology::SingleHost
            && selected.generation_id == candidate.generation_id
            && selected.binary_sha256 == candidate.binary_sha256
            && selected.socket_dir == socket
        {
            Ok(())
        } else {
            Err("exited_cold_ingress_scope_changed".into())
        },
    )?;
    report.check(
        "selected_host_exited",
        verify_selected_exit(selected, candidate),
    )?;
    let supervisor = report.check("unit", observe_inactive_unit())?;
    let lane = report.check(
        "manifest",
        verify_manifest(&paths, &transaction, &supervisor),
    )?;
    report.check(
        "listeners_absent",
        verify_cold_listeners(&socket, &supervisor),
    )?;
    let protection = report.check(
        "protected_browser",
        takeover::qualify_protected_lane(lane, selected.pid),
    )?;
    report.check(
        "prior_takeover",
        takeover::qualify_cold_supersession(&transaction, &ingress),
    )?;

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
    if supervisor.main_pid.is_some()
        || !matches!(supervisor.active_state.as_str(), "inactive" | "failed")
    {
        return Err("exited_cold_unit_not_inactive".into());
    }
    Ok(supervisor)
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

pub(super) fn is_exited_cold(transaction: &UpgradeTransaction) -> bool {
    transaction.successor_fields.contains_key(RETIRED_CANDIDATE)
}

pub(super) fn resume(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
) -> Result<Value, String> {
    let Evidence {
        path,
        mut transaction,
        ingress,
        supervisor,
        protection,
    } = qualify(root, guard, &mut Report::default())?;
    let paths = install_paths(root);
    with_transaction_candidate_install_custody(&paths, &mut transaction, |_| Ok(()))?;
    let repo = repository();
    let socket = &ingress.selected_backend().socket_dir;
    takeover::archive_cold_supersession(&transaction, &ingress, || {
        let repeated = qualify(root, guard, &mut Report::default())?;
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
        || takeover::qualify_protected_lane(lane, ingress.selected_backend().pid)? != protection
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
    let (identity, selected) = wait_for_unit(&transaction, socket, &protection)?;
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
        || takeover::qualify_recovery_lane(published.selected_backend())? != protection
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

fn wait_for_unit(
    transaction: &UpgradeTransaction,
    socket: &Path,
    protection: &takeover::RecoveryLaneProtection,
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
                if &takeover::qualify_recovery_lane(&backend)? != protection {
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
