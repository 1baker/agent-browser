//! Preconditions and exact listener evidence for cold workstation recovery.
use super::*;
use crate::process_identity::{observe_process, ProcessObservation};
use crate::runtime_adoption::{RuntimeHostIdentityEvidence, UpgradeTransaction};
use crate::runtime_host_ingress::{
    RuntimeHostBackend, RuntimeHostIngressRepository, RuntimeHostTopology,
};

pub(super) fn validate_ledger(
    transaction: &UpgradeTransaction,
) -> Result<&RuntimeHostIdentityEvidence, String> {
    use crate::runtime_adoption::UpgradeTransactionState;
    let recorded_recovery = transaction.successor_fields.contains_key(COLD_FORWARD_HOST)
        && matches!(
            transaction.state,
            UpgradeTransactionState::RuntimesTransferring
                | UpgradeTransactionState::PostCommitValidating
        );
    if !forward_adoption_eligible(transaction) && !recorded_recovery {
        return Err("cold_forward_wrong_transaction_state".into());
    }
    let convergence = transaction
        .runtime_host_convergence
        .as_ref()
        .ok_or("cold_forward_convergence_missing")?;
    if convergence.old_host.is_some() {
        return Err("cold_forward_old_host_recorded".into());
    }
    if !convergence.lanes.is_empty() {
        return Err("cold_forward_transfer_lanes_present".into());
    }
    if !crate::runtime_adoption::upgrade_runtime_preservation_proven(transaction) {
        return Err("cold_forward_runtime_obligations_unresolved".into());
    }
    convergence
        .candidate_host
        .as_ref()
        .filter(|host| {
            host.observation_only && host.pid > 0 && !host.process_start_token.is_empty()
        })
        .ok_or_else(|| "cold_forward_candidate_observation_missing".into())
}

pub(super) fn prove_process_absent(
    recorded: &RuntimeHostIdentityEvidence,
    observed: ProcessObservation,
) -> Result<(), String> {
    match observed {
        ProcessObservation::Missing => Ok(()),
        ProcessObservation::Observed(observed)
            if observed.start_token.as_ref().is_some_and(|token| {
                !token.is_empty() && token != &recorded.process_start_token
            }) =>
        {
            Ok(())
        }
        ProcessObservation::Observed(_) => {
            Err("cold_forward_stale_candidate_live_or_unproven".into())
        }
        ProcessObservation::Failed { .. } => {
            Err("cold_forward_stale_process_observation_unavailable".into())
        }
    }
}

pub(super) fn stale_process_absent(recorded: &RuntimeHostIdentityEvidence) -> Result<(), String> {
    prove_process_absent(recorded, observe_process(recorded.pid))
}

pub(super) fn matches_backend(
    identity: &RuntimeHostIdentityEvidence,
    backend: &RuntimeHostBackend,
) -> bool {
    backend.topology == RuntimeHostTopology::SingleHost
        && identity.pid == backend.pid
        && identity.generation_id == backend.generation_id
        && identity.binary_sha256 == backend.binary_sha256
        && identity.socket_identity == backend.socket_identity
}

/// The kernel table also shows listeners whose owning PID is not visible to
/// the current UID. Do not treat an ownerless row in the namespace as absence.
pub(super) fn listener_paths(namespace: &Path) -> Result<Vec<PathBuf>, String> {
    let table = fs::read_to_string("/proc/net/unix")
        .map_err(|_| "cold_forward_listener_census_unavailable")?;
    parse_listener_paths(&table, namespace)
}

fn parse_listener_paths(table: &str, namespace: &Path) -> Result<Vec<PathBuf>, String> {
    let mut lines = table.lines();
    if !lines
        .next()
        .is_some_and(|line| line.contains("Flags") && line.contains("Path"))
    {
        return Err("cold_forward_listener_census_invalid".into());
    }
    let mut listeners = Vec::new();
    for line in lines {
        let mut remainder = line;
        let mut fields = [""; 7];
        for field in &mut fields {
            remainder = remainder.trim_start();
            let end = remainder
                .find(char::is_whitespace)
                .unwrap_or(remainder.len());
            if end == 0 {
                return Err("cold_forward_listener_census_invalid".into());
            }
            *field = &remainder[..end];
            remainder = &remainder[end..];
        }
        let flags = u64::from_str_radix(fields[3], 16)
            .map_err(|_| "cold_forward_listener_census_invalid")?;
        let path = Path::new(remainder.trim_start());
        if flags & 0x10000 != 0 && path.starts_with(namespace) {
            listeners.push(path.to_path_buf());
        }
    }
    Ok(listeners)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cold_forward_census_counts_kernel_rows_without_visible_owners() {
        let table = "Num RefCount Protocol Flags Type St Inode Path\n\
000: 00000002 00000000 00010000 0001 01 123 /run/user/1/agent-browser/runtime-hosts/alpha/runtime-host.sock\n\
001: 00000002 00000000 00010000 0001 01 124 /run/user/1/agent-browser-dev/runtime-host.sock\n\
002: 00000002 00000000 00000000 0001 03 125 /run/user/1/agent-browser/runtime-hosts/alpha/runtime-host.sock\n";
        assert_eq!(
            parse_listener_paths(table, Path::new("/run/user/1/agent-browser")).unwrap(),
            [PathBuf::from(
                "/run/user/1/agent-browser/runtime-hosts/alpha/runtime-host.sock"
            )]
        );
    }
}

/// Execute only under the workstation mutation lock. The command does not
/// publish a payload or select a generation.
pub(super) fn recover(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
) -> Result<Value, String> {
    if !cfg!(target_os = "linux")
        || env::var("AGENT_BROWSER_RUNTIME_ENVIRONMENT").as_deref() == Ok("development")
    {
        return Err("cold_forward_workstation_namespace_required".into());
    }
    let repository =
        RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
    let resumed_guard = prepare(root, guard, &repository, &LiveWorkstation)?;
    // The existing post-commit path owns validation and admission release.
    resume_install_transaction(root, &resumed_guard)
}

pub(super) trait ColdHostEffects {
    fn listeners(&self, namespace: &Path) -> Result<Vec<PathBuf>, String>;
    fn prove_absent(&self, identity: &RuntimeHostIdentityEvidence) -> Result<(), String>;
    fn check_census(&self) -> Result<(), String>;
    fn bootstrap(
        &self,
        staged: &StagedWorkstationGeneration,
        transaction: &UpgradeTransaction,
        drain_revision: u64,
        socket_dir: &Path,
    ) -> Result<RuntimeHostIdentityEvidence, String>;
    fn observe(
        &self,
        socket_dir: &Path,
        identity: &RuntimeHostIdentityEvidence,
    ) -> Result<RuntimeHostBackend, String>;
}

struct LiveWorkstation;

impl ColdHostEffects for LiveWorkstation {
    fn listeners(&self, namespace: &Path) -> Result<Vec<PathBuf>, String> {
        listener_paths(namespace)
    }

    fn prove_absent(&self, identity: &RuntimeHostIdentityEvidence) -> Result<(), String> {
        stale_process_absent(identity)
    }

    fn check_census(&self) -> Result<(), String> {
        if !browserless_override_census_is_safe(&collect_stable_host_runtime_census()?) {
            return Err("cold_forward_runtime_census_unsafe".into());
        }
        Ok(())
    }

    fn bootstrap(
        &self,
        staged: &StagedWorkstationGeneration,
        transaction: &UpgradeTransaction,
        drain_revision: u64,
        socket_dir: &Path,
    ) -> Result<RuntimeHostIdentityEvidence, String> {
        start_candidate_runtime_host_after_source_prepares(
            &staged.generation_path.join("bin/agent-browser"),
            &transaction.transaction_id,
            drain_revision,
            socket_dir,
            true,
        )?;
        capture_runtime_host_identity(
            socket_dir,
            &staged.generation_id,
            &staged.binary_sha256,
            true,
        )
        .map(|(identity, _)| identity)
    }

    fn observe(
        &self,
        socket_dir: &Path,
        identity: &RuntimeHostIdentityEvidence,
    ) -> Result<RuntimeHostBackend, String> {
        observe_candidate(socket_dir, identity)
    }
}

pub(super) fn prepare(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    repository: &RuntimeHostIngressRepository,
    effects: &impl ColdHostEffects,
) -> Result<InstallTransactionMutationGuard, String> {
    let (ledger_path, mut transaction) = load_guarded_install_transaction(root, guard)?;
    let prior_evidence = validate_ledger(&transaction)?.clone();
    let paths = install_paths(root);
    let staged = validate_payload(&paths, &transaction)?;
    let drain_path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    let drain_bytes = fs::read(&drain_path).map_err(|_| "cold_forward_drain_unavailable")?;
    forward_adoption_drain(
        &drain_path,
        &transaction,
        &transaction.candidate_generation_id,
    )
    .map_err(|_| "cold_forward_drain_mismatch")?;
    let drain: crate::runtime_adoption::RuntimeAdmissionDrain =
        serde_json::from_slice(&drain_bytes).map_err(|_| "cold_forward_drain_mismatch")?;
    let ledger_bytes = fs::read(&ledger_path).map_err(|_| "cold_forward_ledger_unavailable")?;
    let socket_dir = candidate_runtime_host_socket_dir(&transaction.transaction_id)?;
    let namespace = socket_dir
        .parent()
        .and_then(Path::parent)
        .ok_or("cold_forward_listener_namespace_invalid")?;
    if !namespace.is_absolute() {
        return Err("cold_forward_listener_namespace_invalid".into());
    }
    with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
        let registry = repository
            .load()
            .map_err(|_| "cold_forward_ingress_unavailable")?;
        let recorded = transaction.successor_fields.get(COLD_FORWARD_HOST).cloned();
        if let Some(recorded) = recorded {
            let record: ColdHostReceipt =
                serde_json::from_value(recorded).map_err(|_| "cold_forward_receipt_invalid")?;
            if record.candidate != prior_evidence {
                return Err("cold_forward_recorded_candidate_mismatch".into());
            }
            require_one_candidate_listener(effects, namespace, &socket_dir)?;
            let backend = effects.observe(&socket_dir, &record.candidate)?;
            ensure_unchanged(&ledger_path, &ledger_bytes, &drain_path, &drain_bytes)?;
            validate_payload(&paths, transaction)?;
            if registry.selected_backend() == &backend {
                return verify_committed_ingress(transaction, &registry);
            }
            if registry != record.previous_ingress {
                return Err("cold_forward_ingress_changed".into());
            }
            qualify_previous_ingress(
                &registry,
                &record.previous_candidate,
                namespace,
                &transaction.transaction_id,
                effects,
            )?;
            repository.commit_cold_replacement(&registry, &transaction.transaction_id, backend)?;
            return Ok(());
        }

        if !effects.listeners(namespace)?.is_empty() {
            return Err("cold_forward_live_workstation_listener".into());
        }
        effects.prove_absent(&prior_evidence)?;
        qualify_previous_ingress(
            &registry,
            &prior_evidence,
            namespace,
            &transaction.transaction_id,
            effects,
        )?;
        effects.check_census()?;
        ensure_unchanged(&ledger_path, &ledger_bytes, &drain_path, &drain_bytes)?;
        validate_payload(&paths, transaction)?;
        if repository.load()? != registry {
            return Err("cold_forward_ingress_changed".into());
        }
        if !effects.listeners(namespace)?.is_empty() {
            return Err("cold_forward_live_workstation_listener".into());
        }
        effects.prove_absent(&prior_evidence)?;
        let identity = effects.bootstrap(
            &staged,
            transaction,
            drain.transaction_revision,
            &socket_dir,
        )?;
        require_one_candidate_listener(effects, namespace, &socket_dir)?;
        let backend = effects.observe(&socket_dir, &identity)?;
        ensure_unchanged(&ledger_path, &ledger_bytes, &drain_path, &drain_bytes)?;
        validate_payload(&paths, transaction)?;
        transaction
            .runtime_host_convergence
            .as_mut()
            .ok_or("cold_forward_convergence_missing")?
            .candidate_host = None;
        crate::runtime_adoption::record_runtime_host_identity(transaction, true, identity.clone())?;
        effects.prove_absent(&prior_evidence)?;
        let record = ColdHostReceipt {
            candidate: identity,
            previous_candidate: prior_evidence,
            previous_ingress: registry.clone(),
        };
        transaction.successor_fields.insert(
            COLD_FORWARD_HOST.into(),
            serde_json::to_value(record).map_err(|_| "cold_forward_receipt_invalid")?,
        );
        persist_upgrade_transition(
            &ledger_path,
            transaction,
            crate::runtime_adoption::UpgradeTransactionState::RuntimesTransferring,
            "cold_forward_candidate_host_recorded",
        )?;
        repository.commit_cold_replacement(&registry, &transaction.transaction_id, backend)?;
        Ok(())
    })?;

    Ok(InstallTransactionMutationGuard {
        expected_revision: transaction.revision,
        ..guard.clone()
    })
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ColdHostReceipt {
    candidate: RuntimeHostIdentityEvidence,
    previous_candidate: RuntimeHostIdentityEvidence,
    previous_ingress: crate::runtime_host_ingress::RuntimeHostIngressRegistry,
}

fn validate_payload(
    paths: &InstallPaths,
    transaction: &UpgradeTransaction,
) -> Result<StagedWorkstationGeneration, String> {
    let selector = fs::read_link(&paths.current_selector)
        .map_err(|_| "cold_forward_selected_generation_unavailable")?;
    if selector != Path::new("generations").join(&transaction.candidate_generation_id) {
        return Err("cold_forward_selected_generation_mismatch".into());
    }
    let candidate =
        validate_forward_adoption_generation(paths, &transaction.candidate_generation_id)
            .map_err(|error| format!("cold_forward_sealed_payload_invalid:{error}"))?;
    if candidate.binary_sha256 != transaction.candidate_binary_sha256
        || candidate.support_manifest_sha256 != transaction.candidate_support_manifest_sha256
    {
        return Err("cold_forward_candidate_digest_mismatch".into());
    }
    if remote_view_settings::read_generation(&candidate.generation_path.join("support"))?.is_none()
    {
        return Err("cold_forward_sealed_settings_missing".into());
    }
    Ok(candidate)
}

fn qualify_previous_ingress(
    registry: &crate::runtime_host_ingress::RuntimeHostIngressRegistry,
    previous: &RuntimeHostIdentityEvidence,
    namespace: &Path,
    transaction_id: &str,
    effects: &impl ColdHostEffects,
) -> Result<(), String> {
    let selected = registry.selected_backend();
    if !matches_backend(previous, selected) || !selected.socket_dir.starts_with(namespace) {
        return Err("cold_forward_ingress_selected_identity_unproven".into());
    }
    if registry
        .active_transaction_id
        .as_deref()
        .is_some_and(|owner| owner != transaction_id)
    {
        return Err("cold_forward_ingress_owned_elsewhere".into());
    }
    if registry
        .candidate_backend()
        .is_some_and(|candidate| candidate != selected)
    {
        return Err("cold_forward_ingress_candidate_unproven".into());
    }
    effects.prove_absent(previous)
}

fn ensure_unchanged(
    ledger: &Path,
    ledger_bytes: &[u8],
    drain: &Path,
    drain_bytes: &[u8],
) -> Result<(), String> {
    if fs::read(ledger).as_deref().ok() != Some(ledger_bytes) {
        return Err("cold_forward_ledger_changed".into());
    }
    if fs::read(drain).as_deref().ok() != Some(drain_bytes) {
        return Err("cold_forward_drain_changed".into());
    }
    Ok(())
}

fn require_one_candidate_listener(
    effects: &impl ColdHostEffects,
    namespace: &Path,
    socket_dir: &Path,
) -> Result<(), String> {
    if effects.listeners(namespace)? != [socket_dir.join("runtime-host.sock")] {
        return Err("cold_forward_candidate_listener_count_or_path_mismatch".into());
    }
    Ok(())
}

fn observe_candidate(
    socket_dir: &Path,
    expected: &RuntimeHostIdentityEvidence,
) -> Result<RuntimeHostBackend, String> {
    let socket = socket_dir.join("runtime-host.sock");
    let (observed, backend) = capture_runtime_host_identity(
        socket_dir,
        &expected.generation_id,
        &expected.binary_sha256,
        true,
    )?;
    let inventory = crate::install::daemon_listener_inventory(None);
    if !expected.matches_capture(&observed)
        || inventory["available"] != true
        || !matches!(inventory["listeners"].as_array().map(Vec::as_slice), Some([listener])
            if listener_matches(listener, expected, &socket))
    {
        return Err("cold_forward_candidate_listener_identity_mismatch".into());
    }
    Ok(backend)
}

pub(super) fn listener_matches(
    listener: &Value,
    identity: &RuntimeHostIdentityEvidence,
    socket: &Path,
) -> bool {
    listener["pid"].as_u64() == Some(u64::from(identity.pid))
        && listener["processStartToken"].as_str() == Some(&identity.process_start_token)
        && listener["binarySha256"].as_str() == Some(&identity.binary_sha256)
        && listener["socketIdentity"].as_str() == Some(&identity.socket_identity)
        && listener["socketPath"].as_str().map(Path::new) == Some(socket)
}

pub(super) fn require_committed_ingress(transaction: &UpgradeTransaction) -> Result<(), String> {
    let repository =
        RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
    let registry = repository
        .load()
        .map_err(|_| "cold_forward_ingress_unavailable")?;
    verify_committed_ingress(transaction, &registry)
}

fn verify_committed_ingress(
    transaction: &UpgradeTransaction,
    registry: &crate::runtime_host_ingress::RuntimeHostIngressRegistry,
) -> Result<(), String> {
    let candidate = transaction
        .runtime_host_convergence
        .as_ref()
        .and_then(|record| record.candidate_host.as_ref())
        .ok_or("cold_forward_candidate_observation_missing")?;
    if registry.boot_epoch_status() != crate::process_identity::BootEpochStatus::Current
        || registry.active_transaction_id.is_some()
        || registry.selected_transaction_id() != Some(&transaction.transaction_id)
        || !matches_backend(candidate, registry.selected_backend())
        || registry.selected_backend().socket_dir
            != candidate_runtime_host_socket_dir(&transaction.transaction_id)?
    {
        return Err("cold_forward_ingress_not_committed".into());
    }
    Ok(())
}
