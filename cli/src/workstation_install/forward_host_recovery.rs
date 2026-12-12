//! Recovery for a committed forward adoption with an unregistered probe host.
use super::*;
use crate::process_identity::{observe_process, BootEpochStatus, ProcessObservation};
use crate::runtime_adoption::{
    RuntimeAdmissionDrain, RuntimeLaneTransferState, UpgradeTransaction, UpgradeTransactionState,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    ingress_revision: u64,
    source_pid: u32,
    source_start_token: String,
    probe_pid: u32,
    probe_start_token: String,
    lane: String,
    stream_port: u16,
}

pub(super) fn parse_request(
    args: &[String],
) -> Result<(InstallTransactionMutationGuard, Request), String> {
    let mut standard = Vec::new();
    let mut path = None;
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        if argument == "--forward-host-recovery" {
            if path.is_some() {
                return Err("forward_recovery_duplicate_request".into());
            }
            path = Some(args.next().ok_or("forward_recovery_request_missing")?);
        } else {
            standard.push(argument.clone());
        }
    }
    let guard = parse_install_transaction_mutation_guard(&standard, "resume")?;
    let path = Path::new(path.ok_or("forward_recovery_request_missing")?);
    if !path.is_absolute() {
        return Err("forward_recovery_request_path_not_absolute".into());
    }
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "forward_recovery_request_unreadable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "forward_recovery_request_unreadable")?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("forward_recovery_request_not_private".into());
    }
    let mut bytes = Vec::new();
    file.take(8193)
        .read_to_end(&mut bytes)
        .map_err(|_| "forward_recovery_request_unreadable")?;
    if bytes.len() > 8192 {
        return Err("forward_recovery_request_too_large".into());
    }
    let request = serde_json::from_slice(&bytes).map_err(|_| "forward_recovery_request_invalid")?;
    Ok((guard, request))
}

pub(crate) fn verify_forward_runtime_process(
    identity: &RuntimeHostIdentityEvidence,
) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let proc_dir = PathBuf::from(format!("/proc/{}", identity.pid));
    let executable = proc_dir.join("exe");
    if fs::metadata(&proc_dir).map(|metadata| metadata.uid()).ok()
        != Some(unsafe { libc::geteuid() })
        || workstation_file_sha256(&executable).as_deref() != Ok(identity.binary_sha256.as_str())
        || !matches!(observe_process(identity.pid), ProcessObservation::Observed(observed)
            if observed.start_token.as_deref() == Some(identity.process_start_token.as_str())
                && identity.executable_path.as_ref().is_none_or(|path| observed.executable_path.as_ref() == Some(path)))
    {
        return Err("forward_recovery_process_identity_changed".into());
    }
    Ok(())
}

#[derive(Clone)]
struct Hosts {
    old: RuntimeHostIdentityEvidence,
    probe: RuntimeHostIdentityEvidence,
    selected: RuntimeHostBackend,
    candidate: RuntimeHostBackend,
}

trait Effects {
    fn qualify(
        &self,
        transaction: &UpgradeTransaction,
        registry: &RuntimeHostIngressRegistry,
        request: &Request,
    ) -> Result<Hosts, String>;
    fn qualify_lane(
        &self,
        paths: &InstallPaths,
        executable: &Path,
        request: &Request,
    ) -> Result<(), String>;
    fn prepare(&self, executable: &Path, request: &Request) -> Result<(), String>;
    fn finalize(&self, hosts: &Hosts, session: &str) -> Result<(), String>;
    fn retire(&self, transaction: &UpgradeTransaction, hosts: &Hosts) -> Result<(), String>;
    fn supervise(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        executable: &Path,
        request: &Request,
    ) -> Result<(), String>;
    fn validate_completion(
        &self,
        paths: &InstallPaths,
        prepared: &PreparedPayloadTransaction,
    ) -> Result<PostCommitValidationReceipt, String>;
}

struct Live;

fn listener_paths(backend: &RuntimeHostBackend) -> Result<Vec<PathBuf>, String> {
    let namespace = backend
        .socket_dir
        .parent()
        .filter(|path| path.file_name().is_some_and(|name| name == "runtime-hosts"))
        .and_then(Path::parent)
        .ok_or("forward_recovery_namespace_missing")?;
    let mut paths = cold_forward::listener_paths(namespace)
        .map_err(|_| "forward_recovery_listener_inventory_unavailable")?;
    paths.sort();
    Ok(paths)
}

impl Effects for Live {
    fn qualify(
        &self,
        transaction: &UpgradeTransaction,
        registry: &RuntimeHostIngressRegistry,
        request: &Request,
    ) -> Result<Hosts, String> {
        let convergence = transaction
            .runtime_host_convergence
            .as_ref()
            .ok_or("forward_recovery_convergence_missing")?;
        let old = convergence
            .old_host
            .as_ref()
            .ok_or("forward_recovery_source_unrecorded")?;
        let historic = convergence
            .candidate_host
            .as_ref()
            .ok_or("forward_recovery_history_missing")?;
        if !matches!(observe_process(historic.pid), ProcessObservation::Missing) {
            return Err("forward_recovery_historical_candidate_not_absent".into());
        }

        let selected = registry.selected_backend();
        let candidate_dir = candidate_runtime_host_socket_dir(&transaction.transaction_id)?;
        if selected.socket_dir.parent() != candidate_dir.parent()
            || selected.socket_dir == candidate_dir
        {
            return Err("forward_recovery_socket_scope_changed".into());
        }
        let mut expected = vec![
            selected.socket_dir.join("runtime-host.sock"),
            candidate_dir.join("runtime-host.sock"),
        ];
        expected.sort();
        if listener_paths(selected)? != expected {
            return Err("forward_recovery_listener_inventory_mismatch".into());
        }
        let (seen_old, old_backend) = capture_runtime_host_identity(
            &selected.socket_dir,
            &old.generation_id,
            &old.binary_sha256,
            false,
        )?;
        if !old.matches_capture(&seen_old) || &old_backend != selected {
            return Err("forward_recovery_source_identity_changed".into());
        }
        crate::connection::connect_exact_runtime_peer(&selected.socket_dir, old)?;
        let (probe, candidate) = capture_runtime_host_identity(
            &candidate_dir,
            &transaction.candidate_generation_id,
            &transaction.candidate_binary_sha256,
            true,
        )?;
        if probe.pid != request.probe_pid || probe.process_start_token != request.probe_start_token
        {
            return Err("forward_recovery_probe_identity_changed".into());
        }
        let env = fs::read(format!("/proc/{}/environ", probe.pid))
            .map_err(|_| "forward_recovery_probe_environment_unavailable")?;
        let value = |key: &str| {
            env.split(|byte| *byte == 0)
                .find_map(|item| item.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
        };
        let validating = transaction
            .checkpoints
            .iter()
            .rev()
            .find(|checkpoint| checkpoint.name == "forward_adoption_post_commit_validating")
            .ok_or("forward_recovery_probe_revision_unrecorded")?
            .transaction_revision;
        let probe_revision = validating
            .checked_add(1)
            .filter(|revision| {
                transaction.checkpoints.iter().any(|checkpoint| {
                    checkpoint.name == "resume_requalified_before_admission"
                        && checkpoint.transaction_revision == *revision
                })
            })
            .ok_or("forward_recovery_probe_revision_unrecorded")?
            .to_string();
        if value(crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_ID_ENV)
            != Some(transaction.transaction_id.as_bytes())
            || value(crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV)
                != Some(probe_revision.as_bytes())
            || value("AGENT_BROWSER_SOCKET_DIR")
                != Some(candidate_dir.as_os_str().as_encoded_bytes())
        {
            return Err("forward_recovery_probe_admission_mismatch".into());
        }
        crate::connection::connect_exact_runtime_peer(&candidate_dir, &probe)?;
        Ok(Hosts {
            old: old.clone(),
            probe,
            selected: selected.clone(),
            candidate,
        })
    }

    fn qualify_lane(
        &self,
        paths: &InstallPaths,
        executable: &Path,
        request: &Request,
    ) -> Result<(), String> {
        if runtime_executable_remote_view_settings(executable)?.is_none() {
            return Err("forward_recovery_remote_view_settings_missing".into());
        }
        let path = paths.root.join(".agent-browser/dashboard-ingress.json");
        let dashboard = crate::dashboard_ingress::DashboardIngressRepository::new(path).load()?;
        let generation = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str());
        if Some(dashboard.selected_backend().generation_id.as_str()) != generation
            || dashboard.candidate_backend().is_some()
        {
            return Err("forward_recovery_dashboard_selection_unproven".into());
        }
        crate::session_supervisor::qualify_forward_recovery_lane(&request.lane, request.stream_port)
    }

    fn prepare(&self, executable: &Path, request: &Request) -> Result<(), String> {
        let output = Command::new(executable)
            .args([
                "session",
                "supervisor",
                "prepare",
                &request.lane,
                "--stream-port",
                &request.stream_port.to_string(),
                "--json",
            ])
            .stdin(Stdio::null())
            .output()
            .map_err(|_| "forward_recovery_prepare_unavailable")?;
        if !output.status.success() {
            return Err("forward_recovery_prepare_failed".into());
        }
        Ok(())
    }

    fn finalize(&self, hosts: &Hosts, session: &str) -> Result<(), String> {
        crate::connection::finalize_existing_runtime_peer(
            &hosts.selected.socket_dir,
            &hosts.old,
            session,
        )
    }

    fn retire(&self, transaction: &UpgradeTransaction, hosts: &Hosts) -> Result<(), String> {
        verify_forward_runtime_process(&hosts.old)?;
        retire_finalized_source_runtime_host(transaction, &hosts.selected)?;
        for handoff in &transaction.runtime_handoffs {
            crate::connection::connect_exact_runtime_peer(
                &hosts.candidate.socket_dir,
                &hosts.probe,
            )?;
            clear_candidate_runtime_handoff_descriptor(
                &transaction.transaction_id,
                &handoff.source_session,
            )?;
        }
        Ok(())
    }

    fn supervise(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        executable: &Path,
        request: &Request,
    ) -> Result<(), String> {
        if listener_paths(&hosts.candidate)?
            != [hosts.candidate.socket_dir.join("runtime-host.sock")]
        {
            return Err("forward_recovery_source_exit_unproven".into());
        }
        crate::runtime_host_supervisor_takeover::ensure_exact_selected_runtime_host_supervised(
            Some(&transaction.transaction_id),
            Some((&hosts.candidate, &hosts.probe.process_start_token)),
        )?;
        let repository =
            RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
        let registry = repository.load()?;
        let selected = registry.selected_backend();
        let observation = crate::session_supervisor::runtime_host_supervisor_observation()?;
        if selected.generation_id != hosts.candidate.generation_id
            || selected.binary_sha256 != hosts.candidate.binary_sha256
            || selected.pid == hosts.old.pid
            || selected.pid == hosts.probe.pid
            || selected.socket_dir != hosts.candidate.socket_dir
            || registry.active_transaction_id.is_some()
            || registry.fallback_backend().is_some()
            || registry.boot_epoch_status() != BootEpochStatus::Current
            || observation.main_pid != Some(selected.pid)
            || observation.active_state != "active"
            || observation.sub_state != "running"
            || observation.manifests.len() != 1
            || crate::session_supervisor::verify_manifest_for_executable(
                &observation.manifests[0],
                executable,
            )
            .is_err()
            || observation.manifests[0].session != request.lane
            || listener_paths(selected)? != [selected.socket_dir.join("runtime-host.sock")]
        {
            return Err("forward_recovery_supervisor_completion_unproven".into());
        }
        let (identity, backend) = capture_runtime_host_identity(
            &selected.socket_dir,
            &selected.generation_id,
            &selected.binary_sha256,
            false,
        )?;
        if &backend != selected {
            return Err("forward_recovery_supervisor_identity_changed".into());
        }
        verify_forward_runtime_process(&identity)
    }

    fn validate_completion(
        &self,
        paths: &InstallPaths,
        prepared: &PreparedPayloadTransaction,
    ) -> Result<PostCommitValidationReceipt, String> {
        validate_post_commit_transaction(&paths.root, paths, prepared)
    }
}

pub(super) fn resume(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    request: &Request,
) -> Result<Value, String> {
    let repository =
        RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
    recover(root, guard, request, &repository, &Live)
}

fn recover(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    request: &Request,
    repository: &RuntimeHostIngressRepository,
    effects: &impl Effects,
) -> Result<Value, String> {
    let (ledger, mut transaction) = load_guarded_install_transaction(root, guard)?;
    let history = forward_adoption_history(&transaction)?;
    let adoption = history.last().ok_or("forward_recovery_adoption_missing")?;
    if !forward_adoption_eligible(&transaction)
        || transaction.stop_reason.as_deref() != Some("resume_transaction_acceptance_failed")
        || adoption.replacement_generation_id != transaction.candidate_generation_id
        || adoption.replacement_binary_sha256 != transaction.candidate_binary_sha256
        || adoption.replacement_support_manifest_sha256
            != transaction.candidate_support_manifest_sha256
        || !crate::runtime_adoption::upgrade_runtime_preservation_proven(&transaction)
    {
        return Err("forward_recovery_transaction_not_eligible".into());
    }
    let paths = install_paths(root);
    let drain_path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    require_drain(&drain_path, &transaction)?;
    let registry = repository.load()?;
    qualify_ledger_hosts(&transaction, adoption, &registry, request)?;
    let staged =
        validate_forward_adoption_generation(&paths, &transaction.candidate_generation_id)?;
    let executable = staged.generation_path.join("bin/agent-browser");
    let check_selector = || {
        if fs::read_link(&paths.current_selector).ok().as_deref()
            != Some(
                Path::new("generations")
                    .join(&staged.generation_id)
                    .as_path(),
            )
            || staged.binary_sha256 != adoption.replacement_binary_sha256
            || staged.support_manifest_sha256 != adoption.replacement_support_manifest_sha256
        {
            return Err("forward_recovery_selector_or_seal_changed".into());
        }
        Ok::<_, String>(())
    };
    check_selector()?;
    effects.qualify_lane(&paths, &executable, request)?;
    let hosts = effects.qualify(&transaction, &registry, request)?;
    check_selector()?;
    require_drain(&drain_path, &transaction)?;

    with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
        transaction.stop_reason = Some("forward_host_recovery_started".into());
        persist_upgrade_transition(
            &ledger,
            transaction,
            UpgradeTransactionState::RuntimesTransferring,
            "forward_host_recovery_started",
        )?;
        persist_admission_drain(&drain_path, transaction)
    })?;
    let result = (|| {
        let current = repository.commit_forward_recovery(
            &registry,
            &transaction.transaction_id,
            hosts.candidate.clone(),
        )?;
        let requalify = |transaction: &UpgradeTransaction| -> Result<(), String> {
            check_selector()?;
            require_drain(&drain_path, transaction)?;
            if repository.load()? != current {
                return Err("forward_recovery_ingress_changed".into());
            }
            let seen = effects.qualify(transaction, &registry, request)?;
            if seen.old != hosts.old
                || seen.probe != hosts.probe
                || seen.candidate != hosts.candidate
            {
                return Err("forward_recovery_process_identity_changed".into());
            }
            Ok(())
        };
        requalify(&transaction)?;
        effects.prepare(&executable, request)?;
        for index in 0..transaction.runtime_handoffs.len() {
            requalify(&transaction)?;
            let handoff = &transaction.runtime_handoffs[index];
            effects.finalize(&hosts, &handoff.source_session)?;
            let candidate_session = handoff.candidate_session.clone();
            transaction.runtime_handoffs[index].source_finalized = true;
            crate::runtime_adoption::finalize_runtime_lane_transfer(
                &mut transaction,
                &candidate_session,
            )?;
            write_private_json_atomic(&ledger, &transaction)?;
        }
        requalify(&transaction)?;
        effects.retire(&transaction, &hosts)?;
        check_selector()?;
        require_drain(&drain_path, &transaction)?;
        if workstation_file_sha256(&executable).as_deref() != Ok(staged.binary_sha256.as_str()) {
            return Err("forward_recovery_candidate_executable_changed".into());
        }
        effects.supervise(&transaction, &hosts, &executable, request)?;
        check_selector()?;
        require_drain(&drain_path, &transaction)?;
        with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
            persist_upgrade_transition(
                &ledger,
                transaction,
                UpgradeTransactionState::PostCommitValidating,
                "forward_host_recovery_supervisor_verified",
            )?;
            persist_admission_drain(&drain_path, transaction)
        })?;
        let (_, mut prepared) = rehydrate_prepared_payload_transaction(
            root,
            ledger.clone(),
            transaction.clone(),
            false,
        )?;
        let validation = effects.validate_completion(&paths, &prepared)?;
        complete_candidate_install_custody(&paths, &mut prepared, |prepared| {
            prepared.transaction.dashboard_validation_summary = Some(validation.dashboard_summary);
            prepared.transaction.presentation_validation_summary =
                Some(validation.presentation_summary);
            prepared.transaction.terminal_result = Some("accepted".into());
            prepared.transaction.stop_reason = None;
            persist_upgrade_transition(
                &ledger,
                &mut prepared.transaction,
                UpgradeTransactionState::Accepted,
                "accepted",
            )
        })?;
        transaction = prepared.transaction;
        clear_admission_drain(&drain_path)?;
        Ok::<_, String>(())
    })();
    if let Err(error) = result {
        if transaction.state != UpgradeTransactionState::Accepted {
            transaction.stop_reason = Some("forward_host_recovery_effect_uncertain".into());
            transaction.terminal_result = Some("forward_completion_required".into());
            persist_upgrade_transition(
                &ledger,
                &mut transaction,
                UpgradeTransactionState::OperatorRecoveryRequired,
                "forward_host_recovery_effect_uncertain",
            )?;
            persist_admission_drain(&drain_path, &transaction)?;
        }
        return Err(error);
    }
    Ok(serde_json::json!({
        "schemaVersion": "agent-browser.install-transaction-action.v1",
        "success": true,
        "changed": true,
        "action": "resume",
        "admissionDraining": false,
        "transaction": install_transaction_summary(&transaction),
    }))
}

fn require_drain(path: &Path, transaction: &UpgradeTransaction) -> Result<(), String> {
    let drain: RuntimeAdmissionDrain =
        serde_json::from_slice(&fs::read(path).map_err(|_| "forward_recovery_admission_missing")?)
            .map_err(|_| "forward_recovery_admission_invalid")?;
    if drain.schema_version != crate::runtime_adoption::RUNTIME_ADOPTION_SCHEMA_VERSION
        || drain.transaction_id != transaction.transaction_id
        || drain.candidate_generation_id != transaction.candidate_generation_id
        || drain.transaction_revision != transaction.revision
    {
        return Err("forward_recovery_admission_changed".into());
    }
    Ok(())
}

fn qualify_ledger_hosts(
    transaction: &UpgradeTransaction,
    adoption: &ForwardAdoption,
    registry: &RuntimeHostIngressRegistry,
    request: &Request,
) -> Result<(), String> {
    let convergence = transaction
        .runtime_host_convergence
        .as_ref()
        .ok_or("forward_recovery_convergence_missing")?;
    let old = convergence
        .old_host
        .as_ref()
        .ok_or("forward_recovery_source_unrecorded")?;
    let historical = convergence
        .candidate_host
        .as_ref()
        .ok_or("forward_recovery_history_missing")?;
    if registry.revision != request.ingress_revision
        || registry.boot_epoch_status() != BootEpochStatus::Current
        || registry.active_transaction_id.is_some()
        || registry.candidate_backend().is_some()
        || registry.fallback_backend().is_some()
    {
        return Err("forward_recovery_ingress_changed".into());
    }
    if !cold_forward::matches_backend(old, registry.selected_backend())
        || old.observation_only
        || old.pid != request.source_pid
        || old.process_start_token != request.source_start_token
        || !historical.observation_only
        || historical.generation_id != adoption.previous_generation_id
        || historical.binary_sha256 != adoption.previous_binary_sha256
        || historical.pid == old.pid
        || request.probe_pid == 0
        || request.probe_pid == historical.pid
        || request.probe_pid == old.pid
        || request.probe_start_token.trim().is_empty()
    {
        return Err("forward_recovery_reviewed_host_identity_mismatch".into());
    }
    let sources = transaction
        .runtime_handoffs
        .iter()
        .map(|handoff| handoff.source_session.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let candidates = transaction
        .runtime_handoffs
        .iter()
        .map(|handoff| handoff.candidate_session.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if transaction.runtime_handoffs.is_empty()
        || sources.len() != transaction.runtime_handoffs.len()
        || candidates.len() != transaction.runtime_handoffs.len()
        || convergence.lanes.len() != transaction.runtime_handoffs.len()
        || !transaction.runtime_handoffs.iter().all(|handoff| {
            handoff.should_finalize_source()
                && crate::validation::is_valid_session_name(&handoff.source_session)
                && crate::validation::is_valid_session_name(&handoff.candidate_session)
                && handoff.source_runtime_host
                && !handoff.irreversible_source_revocation
                && handoff
                    .source_process_identity
                    .as_ref()
                    .is_some_and(|identity| {
                        identity.pid == old.pid && identity.start_token == old.process_start_token
                    })
                && handoff
                    .source_socket_dir
                    .as_ref()
                    .is_none_or(|dir| Path::new(dir) == registry.selected_backend().socket_dir)
                && convergence
                    .lanes
                    .iter()
                    .filter(|lane| {
                        lane.session_name == handoff.source_session
                            && lane.candidate_session_name.as_deref()
                                == Some(&handoff.candidate_session)
                            && lane.state == RuntimeLaneTransferState::Committed
                            && lane.queued_work_count == 0
                    })
                    .count()
                    == 1
        })
    {
        return Err("forward_recovery_handoff_source_unproven".into());
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn exercise_fixture(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    old: RuntimeHostIdentityEvidence,
    selected: RuntimeHostBackend,
    candidate: RuntimeHostBackend,
    ingress_path: &Path,
) {
    use std::cell::{Cell, RefCell};

    struct Fixture {
        hosts: Hosts,
        listeners: RefCell<Vec<u32>>,
        effects: RefCell<Vec<String>>,
        unknown: Cell<bool>,
        lane_path: PathBuf,
        ingress_path: PathBuf,
    }

    impl Effects for Fixture {
        fn qualify(
            &self,
            _: &UpgradeTransaction,
            _: &RuntimeHostIngressRegistry,
            request: &Request,
        ) -> Result<Hosts, String> {
            if self.unknown.get() {
                return Err("forward_recovery_listener_inventory_mismatch".into());
            }
            if self.hosts.probe.pid != request.probe_pid
                || self.hosts.probe.process_start_token != request.probe_start_token
            {
                return Err("forward_recovery_probe_identity_changed".into());
            }
            assert_eq!(
                &*self.listeners.borrow(),
                &[self.hosts.old.pid, self.hosts.probe.pid]
            );
            Ok(self.hosts.clone())
        }

        fn qualify_lane(&self, _: &InstallPaths, _: &Path, _: &Request) -> Result<(), String> {
            assert!(!self.lane_path.exists());
            Ok(())
        }

        fn prepare(&self, executable: &Path, request: &Request) -> Result<(), String> {
            self.effects.borrow_mut().push("prepare".into());
            fs::write(
                &self.lane_path,
                serde_json::json!({
                    "session": request.lane, "executable": executable,
                })
                .to_string(),
            )
            .unwrap();
            Ok(())
        }

        fn finalize(&self, _: &Hosts, session: &str) -> Result<(), String> {
            self.effects
                .borrow_mut()
                .push(format!("finalize:{session}"));
            Ok(())
        }

        fn retire(&self, transaction: &UpgradeTransaction, hosts: &Hosts) -> Result<(), String> {
            assert!(transaction
                .runtime_handoffs
                .iter()
                .all(|handoff| handoff.source_finalized));
            self.effects.borrow_mut().push("retire-old".into());
            self.listeners
                .borrow_mut()
                .retain(|pid| *pid != hosts.old.pid);
            Ok(())
        }

        fn supervise(
            &self,
            _: &UpgradeTransaction,
            hosts: &Hosts,
            _: &Path,
            _: &Request,
        ) -> Result<(), String> {
            assert!(self.lane_path.is_file());
            assert_eq!(&*self.listeners.borrow(), &[hosts.probe.pid]);
            self.effects.borrow_mut().push("retire-probe".into());
            self.listeners.borrow_mut().clear();
            assert!(self.listeners.borrow().is_empty());
            self.effects.borrow_mut().push("start-supervisor".into());
            self.listeners.borrow_mut().push(4104);
            let replacement = RuntimeHostBackend {
                pid: 4104,
                host_id: "fixture-supervisor".into(),
                socket_identity: "fixture-supervised-socket".into(),
                ..hosts.candidate.clone()
            };
            let mut registry = RuntimeHostIngressRegistry::new(replacement).unwrap();
            registry.revision = 61;
            write_private_json_atomic(&self.ingress_path, &registry).unwrap();
            Ok(())
        }

        fn validate_completion(
            &self,
            paths: &InstallPaths,
            prepared: &PreparedPayloadTransaction,
        ) -> Result<PostCommitValidationReceipt, String> {
            isolated_post_commit_validation(paths, prepared)
        }
    }

    let repository = RuntimeHostIngressRepository::new(ingress_path);
    let probe = RuntimeHostIdentityEvidence {
        generation_id: candidate.generation_id.clone(),
        binary_sha256: candidate.binary_sha256.clone(),
        pid: candidate.pid,
        process_start_token: "linux:fixture:4102".into(),
        socket_identity: candidate.socket_identity.clone(),
        observation_only: true,
        ..old.clone()
    };
    let mut request = Request {
        ingress_revision: 58,
        source_pid: old.pid,
        source_start_token: old.process_start_token.clone(),
        probe_pid: probe.pid,
        probe_start_token: probe.process_start_token.clone(),
        lane: "fixture-supervised".into(),
        stream_port: 39716,
    };
    let effects = Fixture {
        listeners: RefCell::new(vec![old.pid, probe.pid]),
        hosts: Hosts {
            old,
            probe,
            selected,
            candidate,
        },
        effects: RefCell::default(),
        unknown: Cell::new(false),
        lane_path: root.join("fixture-lane.json"),
        ingress_path: ingress_path.to_path_buf(),
    };
    let ledger = transaction_path(root, &guard.transaction_id);
    let drain = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    let snapshot = || {
        [
            fs::read(&ledger).unwrap(),
            fs::read(&drain).unwrap(),
            fs::read(ingress_path).unwrap(),
        ]
    };
    let before = snapshot();
    request.source_pid += 1;
    assert_eq!(
        recover(root, guard, &request, &repository, &effects).unwrap_err(),
        "forward_recovery_reviewed_host_identity_mismatch"
    );
    request.source_pid -= 1;
    request.probe_start_token.push('x');
    assert_eq!(
        recover(root, guard, &request, &repository, &effects).unwrap_err(),
        "forward_recovery_probe_identity_changed"
    );
    request.probe_start_token.pop();
    effects.unknown.set(true);
    assert_eq!(
        recover(root, guard, &request, &repository, &effects).unwrap_err(),
        "forward_recovery_listener_inventory_mismatch"
    );
    effects.unknown.set(false);
    assert_eq!(snapshot(), before);
    assert!(effects.effects.borrow().is_empty() && !effects.lane_path.exists());

    let report = recover(root, guard, &request, &repository, &effects).unwrap();
    assert_eq!(report["transaction"]["state"], "accepted");
    assert_eq!(report["admissionDraining"], false);
    assert!(!drain.exists());
    let registry = repository.load().unwrap();
    assert_eq!(registry.selected_backend().pid, 4104);
    assert_eq!(
        registry.selected_backend().generation_id,
        effects.hosts.candidate.generation_id
    );
    assert!(registry.fallback_backend().is_none());
    assert_eq!(
        &*effects.effects.borrow(),
        &[
            "prepare",
            "finalize:retained-source",
            "finalize:second-source",
            "retire-old",
            "retire-probe",
            "start-supervisor"
        ]
    );
    assert_eq!(&*effects.listeners.borrow(), &[4104]);
    assert!(effects.lane_path.is_file());
}
