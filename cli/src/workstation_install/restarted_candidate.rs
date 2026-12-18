//! Resume a previously committed takeover whose exact candidate is already
//! running under its supervisor. This path publishes proof and ledger state
//! without starting, stopping, or signalling any process.
use super::*;
use crate::runtime_adoption::{
    RuntimeHostIdentityEvidence, UpgradeTransaction, UpgradeTransactionState,
};
use crate::runtime_host_ingress::{RuntimeHostIngressRegistry, RuntimeHostIngressRepository};
use crate::runtime_host_supervisor_takeover::{
    recorded_host_exit_proven, verify_selected_unix_listener,
};

const REBIND: &str = "restartedRuntimeHostPriorCandidate";
const CHANGED: &str = "runtime_host_takeover_recovery_candidate_changed";

fn repository() -> RuntimeHostIngressRepository {
    RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path())
}

pub(super) fn rebind_recorded(transaction: &UpgradeTransaction) -> bool {
    transaction.successor_fields.contains_key(REBIND)
}

pub(super) fn resume_selection(
    transaction: &UpgradeTransaction,
) -> Result<Option<RuntimeHostIngressRegistry>, String> {
    use UpgradeTransactionState::*;
    if !interrupted_supervisor_takeover(transaction)
        || transaction.successor_fields.contains_key(COLD_FORWARD_HOST)
        || !matches!(
            transaction.state,
            OperatorRecoveryRequired | RuntimesTransferring | PostCommitValidating | Accepted
        )
    {
        return Ok(None);
    }
    if rebind_recorded(transaction) {
        return repository().observe().map(Some);
    }
    if transaction.state != OperatorRecoveryRequired
        || transaction.stop_reason.as_deref() != Some("accepted_supervisor_transition_failed")
        || !install_transaction_requires_forward_completion(transaction)?
    {
        return Ok(None);
    }
    let registry = repository().observe()?;
    let (_, recorded) = convergence_hosts(transaction)?;
    if cold_forward::matches_backend(recorded, registry.selected_backend()) {
        return Ok(None);
    }
    Ok(Some(registry))
}

fn convergence_hosts(
    transaction: &UpgradeTransaction,
) -> Result<(&RuntimeHostIdentityEvidence, &RuntimeHostIdentityEvidence), String> {
    let convergence = transaction
        .runtime_host_convergence
        .as_ref()
        .ok_or(CHANGED)?;
    let old = convergence.old_host.as_ref().ok_or(CHANGED)?;
    let candidate = convergence.candidate_host.as_ref().ok_or(CHANGED)?;
    Ok((old, candidate))
}

fn qualify(
    transaction: &UpgradeTransaction,
    registry: &RuntimeHostIngressRegistry,
    prior: &RuntimeHostIdentityEvidence,
) -> Result<RuntimeHostIdentityEvidence, String> {
    let (old, _) = convergence_hosts(transaction)?;
    let selected = registry.selected_backend();
    if registry.boot_epoch_status() != BootEpochStatus::Current
        || registry.active_transaction_id.is_some()
        || registry.candidate_backend().is_some()
        || registry
            .selected_transaction_id()
            .is_some_and(|owner| owner != transaction.transaction_id)
        || selected.topology != crate::runtime_host_ingress::RuntimeHostTopology::SingleHost
        || selected.socket_dir != candidate_runtime_host_socket_dir(&transaction.transaction_id)?
        || prior.endpoint_key != crate::runtime_host::RUNTIME_HOST_ENDPOINT_KEY
        || prior.generation_id != transaction.candidate_generation_id
        || prior.binary_sha256 != transaction.candidate_binary_sha256
        || selected.generation_id != prior.generation_id
        || selected.binary_sha256 != prior.binary_sha256
        || prior.pid == 0
        || old.pid == 0
        || selected.pid == prior.pid
        || selected.pid == old.pid
        || prior.pid == old.pid
        || transaction.old_generation_id.as_deref() != Some(old.generation_id.as_str())
        || !recorded_host_exit_proven(old)
        || !recorded_host_exit_proven(prior)
        || registry
            .fallback_backend()
            .is_some_and(|fallback| !cold_forward::matches_backend(old, fallback))
    {
        return Err(CHANGED.into());
    }

    let socket = selected.socket_dir.join("runtime-host.sock");
    let namespace = selected.socket_dir.parent().ok_or(CHANGED)?;
    if cold_forward::listener_paths(namespace)? != [socket.clone()] {
        return Err("runtime_host_takeover_recovery_listener_unproven".into());
    }
    verify_selected_unix_listener(selected.pid, &socket)?;

    let supervisor = crate::session_supervisor::runtime_host_supervisor_configuration()?;
    let supervised_executable = PathBuf::from(format!("/proc/{}/exe", selected.pid));
    if supervisor.main_pid != Some(selected.pid)
        || supervisor.load_state != "loaded"
        || supervisor.active_state != "active"
        || supervisor.sub_state != "running"
        || supervisor.manifests.iter().any(|manifest| {
            manifest.executable_sha256 != selected.binary_sha256
                || crate::session_supervisor::verify_manifest_for_executable(
                    manifest,
                    &supervised_executable,
                )
                .is_err()
        })
    {
        return Err("runtime_host_takeover_recovery_supervisor_changed".into());
    }

    let (identity, captured) = capture_runtime_host_identity(
        &selected.socket_dir,
        &selected.generation_id,
        &selected.binary_sha256,
        true,
    )?;
    if &captured != selected {
        return Err(CHANGED.into());
    }
    // Authenticate the kernel peer and /proc start token and executable after
    // the supervisor observation, then ensure the unit and listener stayed put.
    let _peer = crate::connection::connect_exact_runtime_peer(&selected.socket_dir, &identity)?;
    if crate::session_supervisor::runtime_host_supervisor_configuration()? != supervisor
        || cold_forward::listener_paths(namespace)? != [socket.clone()]
    {
        return Err("runtime_host_takeover_recovery_supervisor_changed".into());
    }
    verify_selected_unix_listener(selected.pid, &socket)?;
    verify_forward_runtime_process(&identity)?;
    Ok(identity)
}

pub(super) fn verify_rebound(
    transaction: &UpgradeTransaction,
    registry: &RuntimeHostIngressRegistry,
) -> Result<(), String> {
    let prior = serde_json::from_value(
        transaction
            .successor_fields
            .get(REBIND)
            .ok_or(CHANGED)?
            .clone(),
    )
    .map_err(|_| CHANGED)?;
    let (_, recorded) = convergence_hosts(transaction)?;
    if registry.fallback_backend().is_some()
        || !recorded.matches_capture(&qualify(transaction, registry, &prior)?)
    {
        return Err(CHANGED.into());
    }
    Ok(())
}

pub(super) fn resume(
    root: &Path,
    path: PathBuf,
    mut transaction: UpgradeTransaction,
    mut registry: RuntimeHostIngressRegistry,
) -> Result<Value, String> {
    use UpgradeTransactionState::*;
    let paths = install_paths(root);
    let drain = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    forward_adoption_drain(&drain, &transaction, &transaction.candidate_generation_id)?;
    validate_install_transaction_candidate(root, &transaction)?;
    if selected_generation_id(&paths).as_deref()
        != Some(transaction.candidate_generation_id.as_str())
        || !transaction
            .service_state_migration
            .as_ref()
            .is_some_and(|migration| migration.committed)
        || !crate::runtime_adoption::upgrade_runtime_preservation_proven(&transaction)
    {
        return Err("runtime_host_takeover_recovery_selector_changed".into());
    }

    if rebind_recorded(&transaction) {
        verify_rebound(&transaction, &registry)?;
    } else {
        with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
            let (_, prior) = convergence_hosts(transaction)?;
            let prior = prior.clone();
            let replacement = qualify(transaction, &registry, &prior)?;
            if registry.fallback_backend().is_some() {
                registry = repository().retire_exited_fallback(&registry, || {
                    if !replacement.matches_capture(&qualify(transaction, &registry, &prior)?) {
                        return Err(CHANGED.into());
                    }
                    Ok(())
                })?;
            }
            let prior = serde_json::to_value(prior).map_err(|_| CHANGED)?;
            transaction
                .successor_fields
                .insert(REBIND.to_owned(), prior);
            transaction
                .runtime_host_convergence
                .as_mut()
                .ok_or(CHANGED)?
                .candidate_host = Some(replacement);
            verify_rebound(transaction, &registry)
        })?;
    }

    if transaction.state == OperatorRecoveryRequired {
        with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
            transaction.stop_reason = None;
            transaction.terminal_result = None;
            persist_upgrade_transition(
                &path,
                transaction,
                RuntimesTransferring,
                "restarted_candidate_rebound",
            )
        })?;
    }
    if transaction.state == RuntimesTransferring {
        with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
            persist_upgrade_transition(
                &path,
                transaction,
                PostCommitValidating,
                "restarted_candidate_post_commit",
            )
        })?;
    }
    if !matches!(transaction.state, PostCommitValidating | Accepted) {
        return Err("runtime_host_restarted_candidate_phase_refused".into());
    }
    persist_admission_drain(&drain, &transaction)?;
    let (_, mut prepared) = rehydrate_prepared_payload_transaction(root, path, transaction, false)?;
    let revalidate = || {
        let current = repository().observe()?;
        if current != registry {
            return Err("runtime_host_takeover_recovery_ingress_changed".into());
        }
        verify_rebound(&prepared.transaction, &current)
    };
    revalidate()?;
    if prepared.transaction.state == Accepted {
        ensure_transaction_candidate_install_completed(&paths, &prepared.transaction)?;
        clear_admission_drain(&drain)?;
    } else {
        let validation = validate_post_commit_transaction(root, &paths, &prepared)?;
        crate::runtime_host_supervisor_takeover::complete_restarted_supersession(
            &prepared.transaction,
            &registry,
            revalidate,
        )?;
        // The exact supervisor is already running. The common acceptance
        // step retains dashboard evidence and clears the owned admission drain.
        accept_prepared_payload_transaction(&paths, &mut prepared, validation, None)?;
    }
    Ok(serde_json::json!({
        "schemaVersion":"agent-browser.install-transaction-action.v1",
        "success":true, "changed":true, "action":"resume",
        "transaction":install_transaction_summary(&prepared.transaction),
    }))
}
