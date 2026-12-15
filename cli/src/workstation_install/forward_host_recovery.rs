//! Recovery for a committed forward adoption with an unregistered probe host.
use super::*;
use crate::process_identity::{observe_process, BootEpochStatus, ProcessObservation};
use crate::runtime_adoption::{
    RuntimeAdmissionDrain, RuntimeLaneTransferState, UpgradeTransaction, UpgradeTransactionState,
};

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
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
    let request = read_request(Path::new(path.ok_or("forward_recovery_request_missing")?))?;
    Ok((guard, request))
}

fn read_request(path: &Path) -> Result<Request, String> {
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
    serde_json::from_slice(&bytes).map_err(|_| "forward_recovery_request_invalid".into())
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
        observation_only: bool,
    ) -> Result<Hosts, String>;
    fn qualify_lane(
        &self,
        paths: &InstallPaths,
        executable: &Path,
        request: &Request,
    ) -> Result<(), String>;
    fn qualify_terminal_supervisor(
        &self,
        paths: &InstallPaths,
        executable: &Path,
        request: &Request,
    ) -> Result<String, String>;
    fn prove_terminal(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        source_available: bool,
        report: &mut Qualification,
    ) -> Result<(), String>;
    fn prepare(&self, executable: &Path, request: &Request) -> Result<(), String>;
    fn finalize(&self, hosts: &Hosts, session: &str) -> Result<(), String>;
    fn retire(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        terminal: bool,
    ) -> Result<(), String>;
    fn clear_descriptors(
        &self,
        _transaction: &UpgradeTransaction,
        _hosts: &Hosts,
    ) -> Result<(), String> {
        Ok(())
    }
    fn supervise(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        executable: &Path,
        request: &Request,
        terminal_unit_state: Option<&str>,
    ) -> Result<(), String>;
    fn validate_completion(
        &self,
        paths: &InstallPaths,
        prepared: &PreparedPayloadTransaction,
    ) -> Result<PostCommitValidationReceipt, String>;
}

struct Live;

const TERMINAL_RECOVERY_STOP: &str = "forward_host_recovery_effect_uncertain";

fn is_terminal_recovery(transaction: &UpgradeTransaction) -> bool {
    transaction.stop_reason.as_deref() == Some(TERMINAL_RECOVERY_STOP)
}

fn prove_terminal_lane(
    registry: &crate::runtime_owner_transfer::RuntimeOwnerRegistry,
    lane: &crate::runtime_adoption::RuntimeLaneTransferRecord,
    descriptor: &crate::native::action_runtime::runtime::RuntimeHandoffDescriptor,
) -> Result<
    (
        crate::process_identity::RecordedProcessIdentity,
        u32,
        PathBuf,
    ),
    String,
> {
    use crate::runtime_owner_transfer::{CleanupObligationState, RuntimeLaneLifecycleState};

    let unproven = || "forward_terminal_lane_identity_unproven".to_string();
    let proposal = descriptor.owner_transfer.as_ref().ok_or_else(unproven)?;
    let transfer = &proposal.request;
    let identity = descriptor.process_identity.as_ref().ok_or_else(unproven)?;
    let profile = descriptor.runtime_profile.as_deref().ok_or_else(unproven)?;
    let profile = crate::runtime_profile::runtime_profile_user_data_dir(profile)?;
    let profile_digest =
        agent_browser_lease_authority::canonical_profile_identity_digest(&profile)?;
    let process_digest =
        workstation_bytes_sha256(&serde_json::to_vec(identity).map_err(|_| unproven())?);
    let owner = registry.owner(&profile_digest).ok_or_else(unproven)?;
    let lifecycle = registry
        .lifecycle_records()
        .get(&owner.browser_id)
        .ok_or_else(unproven)?;
    if descriptor.schema_version != 2
        || descriptor.session_name != lane.session_name
        || descriptor.browser_pid != Some(identity.pid)
        || identity.pid == 0
        || identity.start_token.is_empty()
        || transfer.profile_identity_digest != profile_digest
        || transfer.process_instance_digest != process_digest
        || owner.profile_identity_digest != profile_digest
        || owner.process_instance_digest != process_digest
        || owner.browser_id != transfer.logical_browser_id
        || owner.daemon_session_route != transfer.candidate_daemon_session_route
        || lane.candidate_session_name.as_deref() != Some(owner.daemon_session_route.as_str())
        || lane.owner_generation_before != Some(proposal.previous_owner_generation)
        || lane.owner_generation_after != Some(proposal.candidate_owner_generation)
        || transfer.expected_owner_generation != proposal.previous_owner_generation
        || owner.owner_generation < proposal.candidate_owner_generation
        || owner.pending_transfer.is_some()
        || lifecycle.logical_browser_id != owner.browser_id
        || lifecycle.profile_identity_digest != profile_digest
        || lifecycle.owner_generation != owner.owner_generation
        || lifecycle.lifecycle_state != RuntimeLaneLifecycleState::Terminal
        || lifecycle.cleanup_obligation_state != CleanupObligationState::Satisfied
        || lifecycle.terminal_evidence.is_empty()
        || lifecycle.boot_epoch != crate::process_identity::current_boot_epoch()
    {
        return Err(unproven());
    }
    let process_group = lifecycle
        .process_group_id
        .filter(|group| *group > 0)
        .ok_or_else(unproven)?;
    Ok((identity.clone(), process_group, profile))
}

fn read_handoff_evidence(
    backend: &RuntimeHostBackend,
    session: &str,
) -> Result<crate::native::action_runtime::runtime::RuntimeHandoffDescriptor, String> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let unavailable = |_| "forward_terminal_handoff_evidence_unavailable";
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(backend.socket_dir.join(format!("{session}.handoff.json")))
        .map_err(unavailable)?;
    let metadata = file.metadata().map_err(unavailable)?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
    {
        return Err("forward_terminal_handoff_evidence_unsafe".into());
    }
    let mut bytes = Vec::new();
    file.take(65537)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() > 65536 {
        return Err("forward_terminal_handoff_evidence_oversized".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "forward_terminal_handoff_evidence_invalid".into())
}

fn prove_terminal_recorded_browser_absent(
    identity: &crate::process_identity::RecordedProcessIdentity,
) -> Result<(), String> {
    prove_terminal_recorded_browser_absent_from(identity, observe_process(identity.pid))
}

fn prove_terminal_recorded_browser_absent_from(
    identity: &crate::process_identity::RecordedProcessIdentity,
    observation: ProcessObservation,
) -> Result<(), String> {
    match observation {
        ProcessObservation::Missing => {}
        ProcessObservation::Observed(observed)
            if observed
                .start_token
                .as_ref()
                .is_some_and(|token| token != &identity.start_token) => {}
        _ => return Err("forward_terminal_recorded_browser_absence_unproven".into()),
    }
    Ok(())
}

fn prove_terminal_group_and_profile_absent(
    proc_root: &Path,
    process_group: u32,
    profile: &Path,
) -> Result<(), String> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let unavailable = |_| "forward_terminal_process_inventory_unavailable";
    let profile_canonical = profile.canonicalize().map_err(unavailable)?;
    for entry in fs::read_dir(proc_root).map_err(unavailable)? {
        let entry = entry.map_err(unavailable)?;
        if !entry.file_name().as_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let path = entry.path();
        let stat = match fs::read_to_string(path.join("stat")) {
            Ok(stat) => stat,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unavailable(error).into()),
        };
        let (_, fields) = stat
            .rsplit_once(") ")
            .ok_or("forward_terminal_process_inventory_invalid")?;
        let mut fields = fields.split_whitespace();
        let state = fields
            .next()
            .ok_or("forward_terminal_process_inventory_invalid")?;
        let group = fields
            .nth(1)
            .and_then(|group| group.parse::<u32>().ok())
            .ok_or("forward_terminal_process_inventory_invalid")?;
        if matches!(state, "Z" | "X") {
            continue;
        }
        if group == process_group {
            return Err("forward_terminal_process_group_live".into());
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unavailable(error).into()),
        };
        if metadata.uid() != unsafe { libc::geteuid() } {
            continue;
        }
        let args = match fs::read(path.join("cmdline")) {
            Ok(args) => args,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(unavailable(error).into()),
        };
        let mut args = args.split(|byte| *byte == 0);
        while let Some(arg) = args.next() {
            let user_data_dir = if arg == b"--user-data-dir" {
                Some(
                    args.next()
                        .filter(|value| !value.is_empty())
                        .ok_or("forward_terminal_profile_argument_invalid")?,
                )
            } else {
                arg.strip_prefix(b"--user-data-dir=")
            };
            if let Some(user_data_dir) = user_data_dir {
                let dir = Path::new(std::ffi::OsStr::from_bytes(user_data_dir));
                let dir = if dir.is_relative() {
                    match fs::read_link(path.join("cwd")) {
                        Ok(cwd) => cwd.join(dir),
                        Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                        Err(error) => return Err(unavailable(error).into()),
                    }
                } else {
                    dir.to_path_buf()
                };
                if dir == profile
                    || dir == profile_canonical
                    || dir.canonicalize().ok().as_ref() == Some(&profile_canonical)
                {
                    return Err("forward_terminal_profile_in_use".into());
                }
            }
        }
    }
    Ok(())
}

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

const TERMINAL_SNAPSHOT: &str = "terminal.registry_snapshot";
const TERMINAL_LANE_CHECKS: &[&str] = &["descriptors", "os_pre", "registry_recheck", "os_post"];

fn terminal_lane_check(session: &str, check: &str) -> String {
    format!("terminal.lane[{session}].{check}")
}

fn prove_terminal_lane_checks<T>(
    report: &mut Qualification,
    session: &str,
    descriptors: impl FnOnce() -> Result<T, String>,
    prove_os: impl Fn(&T) -> Result<(), String>,
    recheck_registry: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let proof = report.check(&terminal_lane_check(session, "descriptors"), descriptors())?;
    report.check(&terminal_lane_check(session, "os_pre"), prove_os(&proof))?;
    report.check(
        &terminal_lane_check(session, "registry_recheck"),
        recheck_registry(),
    )?;
    report.check(&terminal_lane_check(session, "os_post"), prove_os(&proof))
}

fn qualify_source_peer(
    directory: &Path,
    source: &RuntimeHostIdentityEvidence,
    observation_only: bool,
) -> Result<(), String> {
    if observation_only {
        verify_source_without_ipc(directory, source)
    } else {
        crate::connection::connect_exact_runtime_peer(directory, source).map(|_| ())
    }
}

fn verify_source_without_ipc(
    directory: &Path,
    source: &RuntimeHostIdentityEvidence,
) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let socket = fs::symlink_metadata(directory.join("runtime-host.sock"))
        .map_err(|_| "forward_recovery_source_socket_unavailable")?;
    if !socket.file_type().is_socket()
        || socket.uid() != unsafe { libc::geteuid() }
        || socket.mode() & 0o077 != 0
        || format!("unix:{}:{}", socket.dev(), socket.ino()) != source.socket_identity
    {
        return Err("forward_recovery_source_socket_changed".into());
    }
    verify_forward_runtime_process(source)
}

impl Live {
    fn qualify_dashboard(paths: &InstallPaths, executable: &Path) -> Result<(), String> {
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
        Ok(())
    }
}

fn qualify_terminal_unit(executable: &Path, request: &Request) -> Result<String, String> {
    let observation = crate::session_supervisor::runtime_host_supervisor_observation()?;
    if observation.load_state != "loaded"
        || !matches!(observation.unit_file_state.as_str(), "enabled" | "disabled")
        || observation.active_state != "inactive"
        || observation.main_pid.is_some()
        || observation.manifests.len() != 1
        || observation.manifests[0].session != request.lane
        || observation.manifests[0].stream_port != request.stream_port
        || !observation.reachable_stream_ports.is_empty()
    {
        return Err("forward_terminal_supervisor_unproven".into());
    }
    crate::session_supervisor::verify_manifest_for_executable(
        &observation.manifests[0],
        executable,
    )?;
    Ok(observation.unit_file_state)
}

impl Effects for Live {
    fn qualify(
        &self,
        transaction: &UpgradeTransaction,
        registry: &RuntimeHostIngressRegistry,
        request: &Request,
        observation_only: bool,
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

        let selected = registry
            .fallback_backend()
            .unwrap_or_else(|| registry.selected_backend());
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
        qualify_source_peer(&selected.socket_dir, old, observation_only)?;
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
        if registry.fallback_backend().is_some() && registry.selected_backend() != &candidate {
            return Err("forward_terminal_probe_backend_changed".into());
        }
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
        Self::qualify_dashboard(paths, executable)?;
        crate::session_supervisor::qualify_forward_recovery_lane(&request.lane, request.stream_port)
    }

    fn qualify_terminal_supervisor(
        &self,
        paths: &InstallPaths,
        executable: &Path,
        request: &Request,
    ) -> Result<String, String> {
        Self::qualify_dashboard(paths, executable)?;
        qualify_terminal_unit(executable, request)
    }

    fn prove_terminal(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        source_available: bool,
        report: &mut Qualification,
    ) -> Result<(), String> {
        use crate::native::service_store::{JsonServiceStateStore, ServiceStateStore};

        let state_path = report.check(TERMINAL_SNAPSHOT, JsonServiceStateStore::default_path())?;
        let store = JsonServiceStateStore::new(state_path);
        let read_state = || -> Result<_, String> {
            if store.recovery_required() {
                return Err("forward_terminal_service_state_recovery_required".into());
            }
            let state = store.load_without_recovery()?;
            if store.recovery_required() {
                return Err("forward_terminal_service_state_recovery_required".into());
            }
            Ok(state)
        };
        let convergence = report.check(
            TERMINAL_SNAPSHOT,
            transaction
                .runtime_host_convergence
                .as_ref()
                .ok_or_else(|| "forward_recovery_convergence_missing".to_owned()),
        )?;
        let state = report.check(TERMINAL_SNAPSHOT, read_state())?;
        for lane in &convergence.lanes {
            prove_terminal_lane_checks(
                report,
                &lane.session_name,
                || {
                    let candidate = read_handoff_evidence(&hosts.candidate, &lane.session_name)?;
                    let proof =
                        prove_terminal_lane(&state.runtime_owner_registry, lane, &candidate)?;
                    if source_available {
                        let source = read_handoff_evidence(&hosts.selected, &lane.session_name)?;
                        if prove_terminal_lane(&state.runtime_owner_registry, lane, &source)?
                            != proof
                        {
                            return Err("forward_terminal_handoff_evidence_changed".into());
                        }
                    }
                    Ok(proof)
                },
                |(identity, group, profile)| {
                    prove_terminal_recorded_browser_absent(identity)?;
                    prove_terminal_group_and_profile_absent(Path::new("/proc"), *group, profile)
                },
                || {
                    if state.runtime_owner_registry != read_state()?.runtime_owner_registry {
                        return Err("forward_terminal_owner_registry_changed".into());
                    }
                    Ok(())
                },
            )?;
        }
        Ok(())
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

    fn retire(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
        terminal: bool,
    ) -> Result<(), String> {
        verify_forward_runtime_process(&hosts.old)?;
        let check = || self.prove_terminal(transaction, hosts, true, &mut Qualification::default());
        let guard = terminal.then_some(&check as &dyn Fn() -> Result<(), String>);
        retire_finalized_source_runtime_host_guarded(transaction, &hosts.selected, guard)
    }

    fn clear_descriptors(
        &self,
        transaction: &UpgradeTransaction,
        hosts: &Hosts,
    ) -> Result<(), String> {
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
        terminal_unit_state: Option<&str>,
    ) -> Result<(), String> {
        if !recorded_runtime_host_is_absent(&hosts.old)?
            || listener_paths(&hosts.candidate)?
                != [hosts.candidate.socket_dir.join("runtime-host.sock")]
        {
            return Err("forward_recovery_source_exit_unproven".into());
        }
        let before_signal = || {
            self.prove_terminal(transaction, hosts, false, &mut Qualification::default())?;
            let unit = crate::session_supervisor::runtime_host_supervisor_observation()?;
            if terminal_unit_state != Some(unit.unit_file_state.as_str())
                || unit.active_state != "inactive"
                || unit.main_pid.is_some()
            {
                return Err("forward_terminal_takeover_unit_changed".into());
            }
            self.clear_descriptors(transaction, hosts)
        };
        crate::runtime_host_supervisor_takeover::ensure_exact_selected_runtime_host_supervised(
            Some(&transaction.transaction_id),
            Some((&hosts.candidate, &hosts.probe.process_start_token)),
            terminal_unit_state,
            terminal_unit_state.map(|_| &before_signal as &dyn Fn() -> Result<(), String>),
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
            || terminal_unit_state.is_some_and(|state| state != observation.unit_file_state)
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

const PREFLIGHT_CHECKS: &[&str] = &[
    "request",
    "guard",
    "ledger",
    "drain.pre",
    "ingress",
    "ledger_hosts",
    "candidate_seal",
    "selector.pre",
    "supervisor",
    "hosts",
    TERMINAL_SNAPSHOT,
    "selector.post",
    "drain.post",
];

#[derive(Default)]
struct Qualification {
    checks: Vec<Value>,
    terminal_lanes: Vec<String>,
}

fn qualification_failure_code<'a>(name: &str, error: &'a str) -> &'a str {
    let prefix = error.split(':').next().unwrap_or(error);
    if prefix.starts_with(|character: char| character.is_ascii_lowercase())
        && prefix
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
    {
        return prefix;
    }
    match name {
        "guard" => "forward_recovery_guard_invalid",
        "ledger" => "forward_recovery_ledger_unreadable",
        "supervisor" => "forward_recovery_supervisor_unproven",
        TERMINAL_SNAPSHOT => "forward_terminal_registry_unavailable",
        _ => "forward_recovery_check_failed",
    }
}

impl Qualification {
    fn check<T>(&mut self, name: &str, result: Result<T, String>) -> Result<T, String> {
        let row = match &result {
            Ok(_) => serde_json::json!({"name":name,"status":"pass"}),
            Err(error) => serde_json::json!({
                "name":name,"status":"fail",
                "code":qualification_failure_code(name, error),"reason":error,
            }),
        };
        self.checks.retain(|check| check["name"] != name);
        self.checks.push(row);
        result
    }

    fn terminal_names(&self) -> impl Iterator<Item = String> + '_ {
        std::iter::once(TERMINAL_SNAPSHOT.to_owned()).chain(self.terminal_lanes.iter().flat_map(
            |session| {
                TERMINAL_LANE_CHECKS
                    .iter()
                    .map(move |check| terminal_lane_check(session, check))
            },
        ))
    }

    fn skip_terminal(&mut self) {
        let rows = self.terminal_names().map(|name| {
            serde_json::json!({"name":name,"status":"skipped","reason":"not_applicable"})
        }).collect::<Vec<_>>();
        self.checks.extend(rows);
    }

    fn report(self, result: &Result<(), String>) -> Value {
        let names = PREFLIGHT_CHECKS.iter().flat_map(|name| {
            if *name == TERMINAL_SNAPSHOT {
                self.terminal_names().collect::<Vec<_>>()
            } else {
                vec![(*name).to_owned()]
            }
        });
        let mut checks = names
            .map(|name| {
                self.checks
                    .iter()
                    .find(|row| row["name"] == name)
                    .cloned()
                    .unwrap_or_else(|| {
                        serde_json::json!({
                            "name":name,"status":"skipped","reason":"prerequisite_failed"
                        })
                    })
            })
            .collect::<Vec<_>>();
        checks.extend(["source_exit", "takeover_state", "completion"].map(|name| {
            serde_json::json!({"name":name,"status":"not_run","reason":"requires_recovery_effects"})
        }));
        serde_json::json!({"schemaVersion":1,"mode":"qualify_only",
            "result":if result.is_ok() {"pass"} else {"refused"},"checks":checks})
    }
}

pub(super) fn qualify_only(args: impl Iterator<Item = std::ffi::OsString>) -> (bool, Value) {
    let args = args
        .map(std::ffi::OsString::into_string)
        .collect::<Result<Vec<_>, _>>();
    match args {
        Ok(args) => qualify_only_with(&args, &Live),
        Err(_) => {
            let mut report = Qualification::default();
            let result = report.check(
                "request",
                Err("forward_recovery_request_argument_invalid".into()),
            );
            (false, report.report(&result))
        }
    }
}

fn qualify_only_with(args: &[String], effects: &impl Effects) -> (bool, Value) {
    let mut report = Qualification::default();
    let result = (|| {
        let (args, request) = report.check(
            "request",
            qualification_args(args).and_then(|(args, path)| {
                read_request(Path::new(&path)).map(|request| (args, request))
            }),
        )?;
        let guard = report.check(
            "guard",
            parse_install_transaction_mutation_guard(&args, "resume"),
        )?;
        let root = report.check("ledger", workstation_root())?;
        let repository =
            RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
        recover_with_report(
            &root,
            &guard,
            &request,
            &repository,
            effects,
            &mut report,
            true,
        )?;
        Ok(())
    })();
    (result.is_ok(), report.report(&result))
}

fn qualification_args(args: &[String]) -> Result<(Vec<String>, String), String> {
    if args.iter().filter(|arg| *arg == "--qualify-only").count() != 1 {
        return Err("forward_recovery_duplicate_qualify_only".into());
    }
    if !args
        .iter()
        .take(3)
        .map(String::as_str)
        .eq(["install", "transactions", "resume"])
    {
        return Err("forward_recovery_qualify_only_requires_forward_resume".into());
    }
    let mut forward_flags = args
        .iter()
        .enumerate()
        .filter(|(_, arg)| *arg == "--forward-host-recovery");
    let (index, _) = forward_flags
        .next()
        .ok_or("forward_recovery_qualify_only_requires_forward_resume")?;
    if forward_flags.next().is_some() {
        return Err("forward_recovery_duplicate_request".into());
    }
    let path = args
        .get(index + 1)
        .filter(|arg| !arg.starts_with('-'))
        .ok_or("forward_recovery_request_missing")?;
    let guard_args = args
        .iter()
        .enumerate()
        .filter(|(position, arg)| {
            *position != index && *position != index + 1 && *arg != "--qualify-only"
        })
        .map(|(_, arg)| arg.clone())
        .collect();
    Ok((guard_args, path.clone()))
}

fn recover(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    request: &Request,
    repository: &RuntimeHostIngressRepository,
    effects: &impl Effects,
) -> Result<Value, String> {
    recover_with_report(
        root,
        guard,
        request,
        repository,
        effects,
        &mut Qualification::default(),
        false,
    )
}

fn recover_with_report(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    request: &Request,
    repository: &RuntimeHostIngressRepository,
    effects: &impl Effects,
    report: &mut Qualification,
    observation_only: bool,
) -> Result<Value, String> {
    let (ledger, mut transaction) =
        report.check("ledger", load_guarded_install_transaction(root, guard))?;
    if let Some(convergence) = &transaction.runtime_host_convergence {
        report.terminal_lanes = convergence
            .lanes
            .iter()
            .map(|lane| lane.session_name.clone())
            .collect();
    }
    let history = report.check("ledger", forward_adoption_history(&transaction))?;
    let adoption = report.check(
        "ledger",
        history
            .last()
            .ok_or_else(|| "forward_recovery_adoption_missing".into()),
    )?;
    let terminal = is_terminal_recovery(&transaction);
    let eligible = if terminal {
        transaction.state == UpgradeTransactionState::OperatorRecoveryRequired
            && transaction.terminal_result.as_deref() == Some("forward_completion_required")
            && transaction
                .service_state_migration
                .as_ref()
                .is_some_and(|migration| {
                    migration.committed && migration.status == "committed_no_change"
                })
            && transaction
                .checkpoints
                .iter()
                .any(|checkpoint| checkpoint.name == "forward_host_recovery_started")
            && !transaction
                .checkpoints
                .iter()
                .any(|checkpoint| checkpoint.name == "forward_terminal_recovery_started")
            && transaction.checkpoints.last().is_some_and(|checkpoint| {
                checkpoint.name == TERMINAL_RECOVERY_STOP
                    && checkpoint.transaction_revision == transaction.revision
            })
    } else {
        forward_adoption_eligible(&transaction)
            && transaction.stop_reason.as_deref() == Some("resume_transaction_acceptance_failed")
    };
    if !eligible
        || adoption.replacement_generation_id != transaction.candidate_generation_id
        || adoption.replacement_binary_sha256 != transaction.candidate_binary_sha256
        || adoption.replacement_support_manifest_sha256
            != transaction.candidate_support_manifest_sha256
        || !crate::runtime_adoption::upgrade_runtime_preservation_proven(&transaction)
    {
        return report.check(
            "ledger",
            Err("forward_recovery_transaction_not_eligible".into()),
        );
    }
    let paths = install_paths(root);
    let drain_path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    report.check("drain.pre", require_drain(&drain_path, &transaction))?;
    let registry = report.check(
        "ingress",
        if observation_only {
            repository.observe()
        } else {
            repository.load()
        },
    )?;
    report.check(
        "ledger_hosts",
        qualify_ledger_hosts(&transaction, adoption, &registry, request),
    )?;
    let staged = report.check(
        "candidate_seal",
        validate_forward_adoption_generation(&paths, &transaction.candidate_generation_id),
    )?;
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
    report.check("selector.pre", check_selector())?;
    let terminal_unit_state = if terminal {
        Some(report.check(
            "supervisor",
            effects.qualify_terminal_supervisor(&paths, &executable, request),
        )?)
    } else {
        report.check(
            "supervisor",
            effects.qualify_lane(&paths, &executable, request),
        )?;
        None
    };
    let hosts = report.check(
        "hosts",
        effects.qualify(
            &transaction,
            &registry,
            request,
            observation_only || terminal,
        ),
    )?;
    if terminal {
        effects.prove_terminal(&transaction, &hosts, true, report)?;
    } else {
        report.skip_terminal();
    }
    report.check("selector.post", check_selector())?;
    report.check("drain.post", require_drain(&drain_path, &transaction))?;
    if observation_only {
        return Ok(Value::Null);
    }

    let started = if terminal {
        "forward_terminal_recovery_started"
    } else {
        "forward_host_recovery_started"
    };
    with_transaction_candidate_install_custody(&paths, &mut transaction, |transaction| {
        transaction.stop_reason = Some(started.into());
        persist_upgrade_transition(
            &ledger,
            transaction,
            UpgradeTransactionState::RuntimesTransferring,
            started,
        )?;
        persist_admission_drain(&drain_path, transaction)
    })?;
    let result = (|| {
        let current = if terminal {
            registry.clone()
        } else {
            repository.commit_forward_recovery(
                &registry,
                &transaction.transaction_id,
                hosts.candidate.clone(),
            )?
        };
        let requalify = |transaction: &UpgradeTransaction| -> Result<(), String> {
            check_selector()?;
            require_drain(&drain_path, transaction)?;
            if repository.load()? != current {
                return Err("forward_recovery_ingress_changed".into());
            }
            let seen = effects.qualify(transaction, &registry, request, terminal)?;
            if seen.old != hosts.old
                || seen.probe != hosts.probe
                || seen.candidate != hosts.candidate
            {
                return Err("forward_recovery_process_identity_changed".into());
            }
            Ok(())
        };
        requalify(&transaction)?;
        if terminal {
            if Some(effects.qualify_terminal_supervisor(&paths, &executable, request)?)
                != terminal_unit_state
            {
                return Err("forward_terminal_supervisor_enablement_changed".into());
            }
            effects.prove_terminal(&transaction, &hosts, true, &mut Qualification::default())?;
        } else {
            effects.prepare(&executable, request)?;
        }
        for index in 0..transaction.runtime_handoffs.len() {
            let handoff = &transaction.runtime_handoffs[index];
            if !terminal {
                requalify(&transaction)?;
                effects.finalize(&hosts, &handoff.source_session)?;
            }
            let candidate_session = handoff.candidate_session.clone();
            transaction.runtime_handoffs[index].source_finalized = true;
            crate::runtime_adoption::finalize_runtime_lane_transfer(
                &mut transaction,
                &candidate_session,
            )?;
            if !terminal {
                write_private_json_atomic(&ledger, &transaction)?;
            }
        }
        if terminal {
            transaction.successor_fields.insert(
                "runtimeHandoffsFinalizedByTerminalEvidence".into(),
                serde_json::json!(transaction
                    .runtime_handoffs
                    .iter()
                    .map(|handoff| &handoff.source_session)
                    .collect::<Vec<_>>()),
            );
            write_private_json_atomic(&ledger, &transaction)?;
        }
        requalify(&transaction)?;
        effects.retire(&transaction, &hosts, terminal)?;
        check_selector()?;
        require_drain(&drain_path, &transaction)?;
        if workstation_file_sha256(&executable).as_deref() != Ok(staged.binary_sha256.as_str()) {
            return Err("forward_recovery_candidate_executable_changed".into());
        }
        if terminal {
            if repository.load()? != current
                || Some(effects.qualify_terminal_supervisor(&paths, &executable, request)?)
                    != terminal_unit_state
            {
                return Err("forward_terminal_takeover_state_changed".into());
            }
            effects.prove_terminal(&transaction, &hosts, false, &mut Qualification::default())?;
        } else {
            effects.clear_descriptors(&transaction, &hosts)?;
        }
        effects.supervise(
            &transaction,
            &hosts,
            &executable,
            request,
            terminal_unit_state.as_deref(),
        )?;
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
    let source = if is_terminal_recovery(transaction) {
        if registry.selected_backend().generation_id != adoption.replacement_generation_id
            || registry.selected_backend().binary_sha256 != adoption.replacement_binary_sha256
            || registry.selected_backend().pid != request.probe_pid
        {
            return Err("forward_terminal_probe_backend_changed".into());
        }
        registry
            .fallback_backend()
            .ok_or("forward_terminal_fallback_missing")?
    } else {
        if registry.fallback_backend().is_some() {
            return Err("forward_recovery_ingress_changed".into());
        }
        registry.selected_backend()
    };
    if registry.revision != request.ingress_revision
        || registry.boot_epoch_status() != BootEpochStatus::Current
        || registry.active_transaction_id.is_some()
        || registry.candidate_backend().is_some()
    {
        return Err("forward_recovery_ingress_changed".into());
    }
    if !cold_forward::matches_backend(old, source)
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
                    .is_none_or(|dir| Path::new(dir) == source.socket_dir)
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
pub(super) struct PinnedShutdownChild {
    child: std::process::Child,
    directory: PathBuf,
    pub(super) identity: RuntimeHostIdentityEvidence,
}

#[cfg(test)]
impl PinnedShutdownChild {
    pub(super) fn start(binary: &Path, directory: &Path) -> Result<Self, String> {
        use std::os::unix::fs::MetadataExt;
        let binary = binary.canonicalize().map_err(|error| error.to_string())?;
        let binary_sha256 = workstation_file_sha256(&binary)?;
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        let child = std::process::Command::new(&binary)
            .args([
                "--ignored",
                "--exact",
                "native::daemon::pinned_shutdown_fixture::stale_terminal_host",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", directory)
            .env("AGENT_BROWSER_HOME", directory)
            .env("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1")
            .env("AB_PINNED_SHUTDOWN_ROOT", directory)
            .env("RUST_MIN_STACK", "16777216")
            .spawn()
            .map_err(|error| error.to_string())?;
        let pid = child.id();
        let mut host = Self {
            child,
            directory: directory.into(),
            identity: RuntimeHostIdentityEvidence {
                endpoint_key: "runtime-host".into(),
                generation_id: String::new(),
                binary_sha256,
                pid,
                process_start_token: String::new(),
                executable_path: None,
                socket_identity: String::new(),
                observation_only: false,
            },
        };
        let started = std::time::Instant::now();
        while fs::read(directory.join("ready")).as_deref().ok() != Some(b"a009d5cf") {
            if let Some(status) = host.child.try_wait().map_err(|error| error.to_string())? {
                return Err(format!(
                    "pinned shutdown harness exited before readiness: {status}"
                ));
            }
            if started.elapsed() >= std::time::Duration::from_secs(20) {
                return Err("pinned shutdown harness readiness timed out".into());
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let process = crate::process_identity::capture_process_identity(pid, Some(&binary), None)
            .ok_or("pinned shutdown harness process identity unavailable")?;
        let socket = fs::symlink_metadata(directory.join("runtime-host.sock"))
            .map_err(|error| error.to_string())?;
        host.identity.process_start_token = process.start_token.clone();
        host.identity.executable_path = process.executable_path.clone();
        host.identity.socket_identity = format!("unix:{}:{}", socket.dev(), socket.ino());
        write_private_json_atomic(&directory.join("runtime-host.identity.json"), &process)?;
        Ok(host)
    }

    fn assert_clean_shutdown(mut self) {
        assert!(self.child.wait().unwrap().success());
        assert_eq!(
            fs::read(self.directory.join("shutdown-complete")).unwrap(),
            b"a009d5cf"
        );
    }
}

#[cfg(test)]
impl Drop for PinnedShutdownChild {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
// The only caller is frozen while PR #51 is in review.
#[allow(clippy::too_many_arguments)]
pub(super) fn exercise_fixture(
    root: &Path,
    guard: &InstallTransactionMutationGuard,
    old: RuntimeHostIdentityEvidence,
    selected: RuntimeHostBackend,
    candidate: RuntimeHostBackend,
    ingress_path: &Path,
    terminal_unit_state: Option<&str>,
    pinned_host: Option<PinnedShutdownChild>,
) {
    let terminal = terminal_unit_state.is_some();
    use std::cell::{Cell, RefCell};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    struct Fixture {
        hosts: Hosts,
        listeners: RefCell<Vec<u32>>,
        effects: RefCell<Vec<String>>,
        terminal_observations: RefCell<Vec<bool>>,
        source_trap: Option<(UnixListener, RuntimeHostIdentityEvidence)>,
        pinned_host: RefCell<Option<PinnedShutdownChild>>,
        unknown: Cell<bool>,
        browser_still_live: Cell<bool>,
        terminal_unit_state: Option<String>,
        lane_path: PathBuf,
        ingress_path: PathBuf,
    }

    impl Effects for Fixture {
        fn qualify(
            &self,
            _: &UpgradeTransaction,
            _: &RuntimeHostIngressRegistry,
            request: &Request,
            observation_only: bool,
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
            if self.pinned_host.borrow().is_some() {
                qualify_source_peer(
                    &self.hosts.selected.socket_dir,
                    &self.hosts.old,
                    observation_only,
                )?;
            } else if let Some((_, source)) = &self.source_trap {
                qualify_source_peer(&self.hosts.selected.socket_dir, source, observation_only)?;
            }
            Ok(self.hosts.clone())
        }

        fn qualify_lane(&self, _: &InstallPaths, _: &Path, _: &Request) -> Result<(), String> {
            assert!(!self.lane_path.exists());
            Ok(())
        }

        fn qualify_terminal_supervisor(
            &self,
            _: &InstallPaths,
            executable: &Path,
            request: &Request,
        ) -> Result<String, String> {
            assert!(self.lane_path.exists());
            qualify_terminal_unit(executable, request)
        }

        fn prove_terminal(
            &self,
            transaction: &UpgradeTransaction,
            _: &Hosts,
            source_available: bool,
            report: &mut Qualification,
        ) -> Result<(), String> {
            report.check(TERMINAL_SNAPSHOT, Ok(()))?;
            for lane in &transaction.runtime_host_convergence.as_ref().unwrap().lanes {
                prove_terminal_lane_checks(
                    report,
                    &lane.session_name,
                    || Ok(()),
                    |_| {
                        if self.browser_still_live.get() {
                            return Err("forward_terminal_profile_in_use".into());
                        }
                        Ok(())
                    },
                    || Ok(()),
                )?;
            }
            self.terminal_observations
                .borrow_mut()
                .push(source_available);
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

        fn retire(
            &self,
            transaction: &UpgradeTransaction,
            hosts: &Hosts,
            terminal: bool,
        ) -> Result<(), String> {
            assert_eq!(terminal, self.terminal_unit_state.is_some());
            assert!(transaction
                .runtime_handoffs
                .iter()
                .all(|handoff| handoff.source_finalized));
            if terminal {
                assert_eq!(*self.terminal_observations.borrow(), [true, true]);
            }
            if let Some(child) = self.pinned_host.borrow_mut().take() {
                verify_forward_runtime_process(&hosts.old)?;
                let check =
                    || self.prove_terminal(transaction, hosts, true, &mut Qualification::default());
                retire_finalized_source_runtime_host_guarded(
                    transaction,
                    &hosts.selected,
                    Some(&check),
                )?;
                child.assert_clean_shutdown();
                // The signal-time proof is additional to the controller's
                // preflight and effect-time checks tracked by this fixture.
                assert_eq!(self.terminal_observations.borrow_mut().pop(), Some(true));
            }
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
            terminal_unit_state: Option<&str>,
        ) -> Result<(), String> {
            assert_eq!(terminal_unit_state, self.terminal_unit_state.as_deref());
            if terminal_unit_state.is_some() {
                assert_eq!(*self.terminal_observations.borrow(), [true, true, false]);
            }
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
    // Hold the port without listening so supervisor observation sees an inactive stream.
    let stream_socket =
        socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
    stream_socket
        .bind(&std::net::SocketAddr::from(([127, 0, 0, 1], 0)).into())
        .unwrap();
    let stream_port = stream_socket
        .local_addr()
        .unwrap()
        .as_socket()
        .unwrap()
        .port();
    let mut request = Request {
        ingress_revision: if terminal { 60 } else { 58 },
        source_pid: old.pid,
        source_start_token: old.process_start_token.clone(),
        probe_pid: probe.pid,
        probe_start_token: probe.process_start_token.clone(),
        lane: "fixture-supervised".into(),
        stream_port,
    };
    let observations_dir = root.join("observations");
    let systemctl_trace = observations_dir.join("systemctl.trace");
    let source_trap = (terminal && pinned_host.is_none())
        .then(|| source_observation_fixture(&selected.socket_dir));
    let unit_path = root.join("supervisor/units/agent-browser-runtime-host.service");
    let effects = Fixture {
        listeners: RefCell::new(vec![old.pid, probe.pid]),
        hosts: Hosts {
            old,
            probe,
            selected,
            candidate,
        },
        effects: RefCell::default(),
        terminal_observations: RefCell::default(),
        source_trap,
        pinned_host: RefCell::new(pinned_host),
        unknown: Cell::new(false),
        browser_still_live: Cell::new(false),
        terminal_unit_state: terminal_unit_state.map(str::to_owned),
        lane_path: if terminal {
            unit_path
        } else {
            root.join("fixture-lane.json")
        },
        ingress_path: ingress_path.to_path_buf(),
    };
    let ledger = transaction_path(root, &guard.transaction_id);
    let drain = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    let snapshot = || {
        [
            fs::read(&ledger).unwrap(),
            fs::read(&drain).unwrap(),
            fs::read(ingress_path).unwrap(),
            fs::read(&effects.lane_path).unwrap_or_else(|error| {
                assert!(!terminal && error.kind() == io::ErrorKind::NotFound);
                Vec::new()
            }),
        ]
    };
    let assert_no_source_connections = || {
        if let Some((listener, _)) = &effects.source_trap {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    };
    if let Some(unit_state) = terminal_unit_state {
        let manifest_path = root.join("supervisor/manifests/fixture-supervised.json");
        let executable = root
            .join(".local/lib/agent-browser/current/bin/agent-browser")
            .canonicalize()
            .unwrap();
        write_private_json_atomic(
            &manifest_path,
            &serde_json::json!({
                "schemaVersion": "agent-browser.session-supervisor.v1",
                "session": request.lane,
                "streamPort": request.stream_port,
                "executablePath": executable,
                "executableSha256": effects.hosts.candidate.binary_sha256,
                "provenance": {"packageVersion": env!("CARGO_PKG_VERSION"),
                    "installedAt": "fixture", "installedBy": "fixture"}
            }),
        )
        .unwrap();
        fs::create_dir_all(effects.lane_path.parent().unwrap()).unwrap();
        fs::write(&effects.lane_path, b"fixture existing lane").unwrap();
        fs::create_dir(&observations_dir).unwrap();
        let systemctl = observations_dir.join("systemctl");
        fs::write(&systemctl, format!(r#"#!/bin/sh
printf '%s %s\n' "$1" "$2" >> "${{0%/*}}/systemctl.trace"
[ "$1" = "--user" ] && [ "$2" = "show" ] || exit 1
printf '%s\n' LoadState=loaded ActiveState=inactive SubState=dead MainPID=0 UnitFileState={unit_state}
"#)).unwrap();
        fs::set_permissions(&systemctl, fs::Permissions::from_mode(0o700)).unwrap();
        env::set_var("AGENT_BROWSER_SESSION_SUPERVISOR_SYSTEMCTL", systemctl);
    }
    let before = snapshot();
    if terminal {
        let request_path = root.join("forward-request.json");
        write_private_json_atomic(&request_path, &request).unwrap();
        let args = [
            "install",
            "transactions",
            "resume",
            "--transaction-id",
            &guard.transaction_id,
            "--expected-revision",
            &guard.expected_revision.to_string(),
            "--candidate-generation",
            &guard.candidate_generation_id,
            "--census-digest",
            guard.census_digest.as_deref().unwrap_or("none"),
            "--forward-host-recovery",
            request_path.to_str().unwrap(),
            "--qualify-only",
        ]
        .map(str::to_string);
        let mut mutation_trace = watch_fixture_writes(&[
            root,
            &root.join(".agent-browser"),
            ledger.parent().unwrap(),
            drain.parent().unwrap(),
            effects.lane_path.parent().unwrap(),
            &root.join("supervisor/manifests"),
        ]);
        let (passed, report) = qualify_only_with(&args, &effects);
        assert!(passed, "{report}");
        assert_no_fixture_writes(&mut mutation_trace);
        assert!(!root
            .join(".agent-browser/convergence/workstation.lock")
            .exists());
        assert_eq!(report["result"], "pass");
        let terminal_checks = report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|row| {
                row["name"]
                    .as_str()
                    .filter(|name| name.starts_with("terminal"))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            terminal_checks,
            [
                "terminal.registry_snapshot",
                "terminal.lane[retained-source].descriptors",
                "terminal.lane[retained-source].os_pre",
                "terminal.lane[retained-source].registry_recheck",
                "terminal.lane[retained-source].os_post",
                "terminal.lane[second-source].descriptors",
                "terminal.lane[second-source].os_pre",
                "terminal.lane[second-source].registry_recheck",
                "terminal.lane[second-source].os_post",
            ]
        );
        assert!(report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .take_while(|row| row["name"] != "source_exit")
            .all(|row| row["status"] == "pass"));
        assert_eq!(snapshot(), before);
        assert_eq!(
            fs::read_to_string(&systemctl_trace).unwrap(),
            "--user show\n"
        );
        assert_no_source_connections();
        assert!(effects.effects.borrow().is_empty());
        assert_eq!(effects.terminal_observations.take(), [true]);

        effects.browser_still_live.set(true);
        let (passed, report) = qualify_only_with(&args, &effects);
        assert!(!passed);
        assert_no_fixture_writes(&mut mutation_trace);
        assert_eq!(report["result"], "refused");
        let checks = report["checks"].as_array().unwrap();
        let failed = checks
            .iter()
            .position(|row| row["status"] == "fail")
            .unwrap();
        assert_eq!(
            checks[failed]["name"],
            "terminal.lane[retained-source].os_pre"
        );
        assert_eq!(checks[failed]["code"], "forward_terminal_profile_in_use");
        assert!(checks[failed + 1..]
            .iter()
            .take_while(|row| row["name"] != "source_exit")
            .all(|row| row["status"] == "skipped" && row["reason"] == "prerequisite_failed"));
        assert!(checks[checks.len() - 3..].iter().all(|row| {
            row["status"] == "not_run" && row["reason"] == "requires_recovery_effects"
        }));
        effects.browser_still_live.set(false);
        assert_eq!(snapshot(), before);
        assert_eq!(
            fs::read_to_string(&systemctl_trace).unwrap(),
            "--user show\n--user show\n"
        );
        assert_no_source_connections();
        assert!(effects.effects.borrow().is_empty());
        assert!(effects.terminal_observations.borrow().is_empty());

        let mut stale_guard = args.clone();
        stale_guard[6] = "0".into();
        let (passed, report) = qualify_only_with(&stale_guard, &effects);
        assert!(!passed);
        assert_no_fixture_writes(&mut mutation_trace);
        assert_eq!(
            fs::read_to_string(&systemctl_trace).unwrap(),
            "--user show\n--user show\n"
        );
        assert_eq!(report["checks"][2]["name"], "ledger");
        assert_eq!(
            report["checks"][2]["code"],
            "install_transaction_compare_and_swap_rejected"
        );
        assert_eq!(report["checks"][3]["reason"], "prerequisite_failed");
        assert_eq!(snapshot(), before);
    }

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
    assert!(effects.effects.borrow().is_empty());
    assert_eq!(effects.lane_path.exists(), terminal);
    if terminal {
        effects.browser_still_live.set(true);
        assert_eq!(
            recover(root, guard, &request, &repository, &effects).unwrap_err(),
            "forward_terminal_profile_in_use"
        );
        effects.browser_still_live.set(false);
        assert_eq!(snapshot(), before);
        assert!(effects.effects.borrow().is_empty());
    }

    let report = recover(root, guard, &request, &repository, &effects).unwrap();
    assert_no_source_connections();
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
    let transaction: UpgradeTransaction =
        serde_json::from_slice(&fs::read(&ledger).unwrap()).unwrap();
    let expected: &[&str] = if terminal {
        assert_eq!(
            transaction.successor_fields["runtimeHandoffsFinalizedByTerminalEvidence"],
            serde_json::json!(["retained-source", "second-source"])
        );
        &["retire-old", "retire-probe", "start-supervisor"]
    } else {
        &[
            "prepare",
            "finalize:retained-source",
            "finalize:second-source",
            "retire-old",
            "retire-probe",
            "start-supervisor",
        ]
    };
    assert_eq!(effects.effects.borrow().as_slice(), expected);
    assert_eq!(&*effects.listeners.borrow(), &[4104]);
    assert!(effects.lane_path.is_file());
}

#[cfg(test)]
#[test]
fn terminal_lane_evidence_joins_current_owner_and_rejects_a_live_browser_or_group() {
    use crate::native::action_runtime::runtime::RuntimeHandoffDescriptor;
    use crate::process_identity::RecordedProcessIdentity;
    use crate::runtime_owner_transfer::RuntimeOwnerRegistry;

    let profile_name = format!("fixture-terminal-{}", uuid::Uuid::new_v4());
    let profile = crate::runtime_profile::runtime_profile_user_data_dir(&profile_name).unwrap();
    fs::create_dir_all(&profile).unwrap();
    let profile_digest =
        agent_browser_lease_authority::canonical_profile_identity_digest(&profile).unwrap();
    let identity = RecordedProcessIdentity {
        pid: u32::MAX,
        start_token: "linux:fixture:1".into(),
        executable_path: None,
        browser_family: None,
    };
    let process_digest = workstation_bytes_sha256(&serde_json::to_vec(&identity).unwrap());
    let lane = crate::runtime_adoption::RuntimeLaneTransferRecord {
        session_name: "fixture-source".into(),
        candidate_session_name: Some("fixture-candidate".into()),
        source_generation_id: Some("fixture-generation".into()),
        candidate_generation_id: "fixture-generation".into(),
        state: RuntimeLaneTransferState::Committed,
        owner_generation_before: Some(2),
        owner_generation_after: Some(3),
        rollback_owner_generation: None,
        observation_receipt_id: Some("fixture-observation".into()),
        commit_receipt_id: Some("fixture-commit".into()),
        rollback_receipt_id: None,
        queued_work_count: 0,
    };
    let descriptor: RuntimeHandoffDescriptor = serde_json::from_value(serde_json::json!({
        "schemaVersion": 2,
        "sessionName": lane.session_name,
        "cdpUrl": "ws://127.0.0.1:1/devtools/browser/fixture",
        "browserPid": identity.pid,
        "runtimeProfile": profile_name,
        "processIdentity": identity,
        "engine": "chrome",
        "host": "attached_existing",
        "closeBrowserOnClose": false,
        "preparedAt": "2026-01-01T00:00:00Z",
        "ownerTransfer": {
            "request": {
                "mode": "cooperative_transfer",
                "logicalBrowserId": "fixture-browser",
                "profileIdentityDigest": profile_digest,
                "expectedOwnerId": "fixture-source",
                "expectedOwnerGeneration": 2,
                "candidateOwnerId": "fixture-candidate",
                "candidateDaemonSessionRoute": "fixture-candidate",
                "processInstanceDigest": process_digest,
                "browserFamily": "chrome",
                "cdpEndpointIdentityDigest": "fixture-endpoint",
                "targetSetDigest": "fixture-target-set",
                "selectedTargetIdentityDigest": "fixture-target",
                "transferNonceDigest": "fixture-nonce"
            },
            "previousOwnerGeneration": 2,
            "candidateOwnerGeneration": 3,
            "candidateEffectCapable": false
        }
    }))
    .unwrap();
    let mut registry_json = serde_json::json!({
        "revision": 68,
        "owners": {
            (profile_digest.clone()): {
                "ownerId": "fixture-candidate",
                "profileIdentityDigest": profile_digest,
                "state": "ready",
                "ownerGeneration": 4,
                "browserId": "fixture-browser",
                "daemonSessionRoute": "fixture-candidate",
                "processInstanceDigest": process_digest,
                "browserFamily": "chrome",
                "cdpEndpointIdentityDigest": "fixture-endpoint",
                "targetSetDigest": "fixture-target-set"
            }
        },
        "lifecycleRecords": {
            "fixture-browser": {
                "logicalBrowserId": "fixture-browser",
                "bootEpoch": crate::process_identity::current_boot_epoch(),
                "profileIdentityDigest": profile_digest,
                "ownerGeneration": 4,
                "lifecycleState": "terminal",
                "cleanupObligationState": "satisfied",
                "processGroupId": u32::MAX,
                "terminalEvidence": ["exact_process_exited", "profile_lock_released"]
            }
        }
    });
    let registry: RuntimeOwnerRegistry = serde_json::from_value(registry_json.clone()).unwrap();
    let (recorded, group, proved_profile) =
        prove_terminal_lane(&registry, &lane, &descriptor).unwrap();
    assert_eq!(recorded, identity);
    assert_eq!(proved_profile, profile);
    prove_terminal_recorded_browser_absent(&recorded).unwrap();
    let live =
        crate::process_identity::capture_process_identity(std::process::id(), None, None).unwrap();
    assert_eq!(
        prove_terminal_recorded_browser_absent(&live).unwrap_err(),
        "forward_terminal_recorded_browser_absence_unproven"
    );

    let proc_root = profile.parent().unwrap().join("fixture-proc");
    let process = proc_root.join("101");
    fs::create_dir_all(&process).unwrap();
    fs::write(process.join("stat"), format!("101 (fixture) Z 1 {group}")).unwrap();
    prove_terminal_group_and_profile_absent(&proc_root, group, &profile).unwrap();
    fs::write(process.join("stat"), format!("101 (fixture) S 1 {group}")).unwrap();
    assert_eq!(
        prove_terminal_group_and_profile_absent(&proc_root, group, &profile).unwrap_err(),
        "forward_terminal_process_group_live"
    );
    fs::write(process.join("stat"), "101 (fixture) S 1 101").unwrap();
    fs::write(
        process.join("cmdline"),
        format!("fixture\0--user-data-dir={}\0", profile.display()),
    )
    .unwrap();
    assert_eq!(
        prove_terminal_group_and_profile_absent(&proc_root, group, &profile).unwrap_err(),
        "forward_terminal_profile_in_use"
    );

    registry_json["lifecycleRecords"]["fixture-browser"]["ownerGeneration"] = serde_json::json!(3);
    let stale: RuntimeOwnerRegistry = serde_json::from_value(registry_json).unwrap();
    assert!(prove_terminal_lane(&stale, &lane, &descriptor).is_err());
    fs::remove_dir_all(profile.parent().unwrap()).unwrap();
}

#[cfg(test)]
#[test]
fn forward_terminal_second_os_pass_refuses_each_race() {
    use std::cell::Cell;

    let root = env::temp_dir().join(format!("ab-forward-race-{}", uuid::Uuid::new_v4()));
    let proc_root = root.join("proc");
    let process = proc_root.join("101");
    let profile = root.join("profile");
    fs::create_dir_all(&process).unwrap();
    fs::create_dir(&profile).unwrap();
    let pid = std::process::id();
    let live = crate::process_identity::capture_process_identity(pid, None, None).unwrap();
    let group = 200;
    for (race, code) in [
        "forward_terminal_recorded_browser_absence_unproven",
        "forward_terminal_process_group_live",
        "forward_terminal_profile_in_use",
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(process.join("stat"), "101 (fixture) S 1 101").unwrap();
        fs::write(process.join("cmdline"), b"fixture\0").unwrap();
        let rechecked = Cell::new(false);
        let mut report = Qualification::default();
        let failure = prove_terminal_lane_checks(
            &mut report,
            "fixture",
            || Ok(()),
            |_| {
                let observation = if race == 0 && rechecked.get() {
                    observe_process(pid)
                } else {
                    ProcessObservation::Missing
                };
                prove_terminal_recorded_browser_absent_from(&live, observation)?;
                prove_terminal_group_and_profile_absent(&proc_root, group, &profile)
            },
            || {
                rechecked.set(true);
                if race == 1 {
                    fs::write(process.join("stat"), format!("101 (fixture) S 1 {group}")).unwrap();
                }
                if race == 2 {
                    fs::write(
                        process.join("cmdline"),
                        format!("fixture\0--user-data-dir={}\0", profile.display()),
                    )
                    .unwrap();
                }
                Ok(())
            },
        );
        assert_eq!(failure.unwrap_err(), code);
        assert_eq!(report.checks[1]["status"], "pass");
        assert_eq!(report.checks[2]["status"], "pass");
        assert_eq!(report.checks[3]["name"], "terminal.lane[fixture].os_post");
        assert_eq!(report.checks[3]["code"], code);
    }
    fs::remove_dir_all(root).unwrap();
}

#[cfg(test)]
fn watch_fixture_writes(directories: &[&Path]) -> fs::File {
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;

    let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
    assert!(fd >= 0, "{}", io::Error::last_os_error());
    let trace = unsafe { fs::File::from_raw_fd(fd) };
    for dir in directories {
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).unwrap();
        let changes = libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_CLOSE_WRITE
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        let watch = unsafe { libc::inotify_add_watch(trace.as_raw_fd(), path.as_ptr(), changes) };
        assert!(
            watch >= 0,
            "{}: {}",
            dir.display(),
            io::Error::last_os_error()
        );
    }
    trace
}

#[cfg(test)]
fn assert_no_fixture_writes(trace: &mut fs::File) {
    use std::io::Read;
    let mut event = [0; 4096];
    assert_eq!(
        trace.read(&mut event).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[cfg(test)]
fn source_observation_fixture(
    directory: &Path,
) -> (
    std::os::unix::net::UnixListener,
    RuntimeHostIdentityEvidence,
) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::UnixListener;

    fs::create_dir_all(directory).unwrap();
    let path = directory.join("runtime-host.sock");
    let listener = UnixListener::bind(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let metadata = fs::metadata(&path).unwrap();
    let pid = std::process::id();
    let identity = crate::process_identity::capture_process_identity(pid, None, None).unwrap();
    let source = RuntimeHostIdentityEvidence {
        endpoint_key: "runtime-host".into(),
        generation_id: "fixture".into(),
        binary_sha256: workstation_file_sha256(&std::env::current_exe().unwrap()).unwrap(),
        pid,
        process_start_token: identity.start_token,
        executable_path: identity.executable_path,
        socket_identity: format!("unix:{}:{}", metadata.dev(), metadata.ino()),
        observation_only: false,
    };
    (listener, source)
}
