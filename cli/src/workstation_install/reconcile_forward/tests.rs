use super::*;
use crate::runtime_adoption::RuntimeHostConvergenceRecord;
use crate::runtime_host_ingress::RuntimeHostBackend;
use crate::session_supervisor::SessionSupervisorProvenance;
use std::cell::{Cell, RefCell};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::symlink;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

const GENERATION: &str = "candidate";
const TRANSACTION: &str = "upgrade-reconcile-fixture";
const SOURCE_REVISION: &str = "70393cbe83f7d96dbf0eb6a3541a4527c8541388";

struct Shadow {
    port: u16,
    healthy: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    digest: String,
}

impl Shadow {
    fn new(executable: &Path, sha256: &str) -> Self {
        let body = serde_json::json!({
            "schemaVersion": "agent-browser.runtime-manifest.v1",
            "executable": {"path": executable, "sha256": sha256},
        })
        .to_string();
        let digest = workstation_bytes_sha256(body.as_bytes());
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let healthy = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let read_health = Arc::clone(&healthy);
        let read_stop = Arc::clone(&stop);
        let worker = thread::spawn(move || {
            for connection in listener.incoming() {
                if read_stop.load(Ordering::Relaxed) {
                    break;
                }
                let mut connection = connection.unwrap();
                connection
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = [0; 1024];
                let count = std::io::Read::read(&mut connection, &mut request).unwrap();
                assert!(request[..count].starts_with(b"GET /api/runtime/manifest "));
                let status = if read_health.load(Ordering::Relaxed) {
                    "200 OK"
                } else {
                    "503 Unavailable"
                };
                write!(
                    connection,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        Self {
            port,
            healthy,
            stop,
            worker: Some(worker),
            digest,
        }
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        self.worker.take().unwrap().join().unwrap();
    }
}

struct Fixture {
    root: PathBuf,
    transaction: UpgradeTransaction,
    request: Request,
    runtime: RuntimeHostIngressRepository,
    dashboard: DashboardIngressRepository,
    supervisor: SessionSupervisorPaths,
    manifest: SessionSupervisorManifest,
    shadow: Shadow,
    managed: Shadow,
    probes: FixtureProbes,
}

struct FixtureProbes {
    peer_error: Option<&'static str>,
    source_revision: Option<&'static str>,
    census_digest: &'static str,
    chrome_changes_after: Option<usize>,
    chrome_calls: Cell<usize>,
    on_peer: RefCell<Box<dyn FnMut(usize)>>,
    peer_calls: Cell<usize>,
    reload_calls: Cell<usize>,
    on_reload: Box<dyn Fn() -> Result<(), String>>,
}

impl Default for FixtureProbes {
    fn default() -> Self {
        Self {
            peer_error: None,
            source_revision: Some(SOURCE_REVISION),
            census_digest: "fresh-fixture-census",
            chrome_changes_after: None,
            chrome_calls: Cell::new(0),
            on_peer: RefCell::new(Box::new(|_| {})),
            peer_calls: Cell::new(0),
            reload_calls: Cell::new(0),
            on_reload: Box::new(|| Ok(())),
        }
    }
}

impl RecoveryHost for FixtureProbes {
    fn managed_dashboard(
        &self,
        _: &InstallPaths,
        target: &ManagedDashboard<'_>,
        _: &dyn Fn() -> Result<(), String>,
    ) -> Result<DashboardBackend, String> {
        target.observe()
    }

    fn reload_user_units(&self) -> Result<(), String> {
        self.reload_calls.set(self.reload_calls.get() + 1);
        (self.on_reload)()
    }

    fn peer(&self, _: &Path, _: &RuntimeHostIdentityEvidence) -> Result<(), String> {
        let call = self.peer_calls.get() + 1;
        self.peer_calls.set(call);
        (self.on_peer.borrow_mut())(call);
        self.peer_error.map_or(Ok(()), |error| Err(error.into()))
    }

    fn source_revision(&self, _: &Path) -> Result<String, String> {
        self.source_revision
            .map(str::to_owned)
            .ok_or_else(|| "reconcile_forward_selected_source_revision_unavailable".into())
    }

    fn chrome_token(&self, pid: u32) -> Result<String, String> {
        let call = self.chrome_calls.get() + 1;
        self.chrome_calls.set(call);
        if pid != 4103 {
            return Err("reconcile_forward_chrome_identity_unproven".into());
        }
        if self
            .chrome_changes_after
            .is_some_and(|before| call > before)
        {
            return Ok("chrome-reused".into());
        }
        Ok("chrome-original".into())
    }

    fn census_digest(&self, _: &SessionSupervisorPaths, _: &Path) -> Result<String, String> {
        Ok(self.census_digest.into())
    }
}

impl Fixture {
    fn new() -> Self {
        let root = env::temp_dir().join(format!("ab-reconcile-{}", uuid::Uuid::new_v4()));
        let install = install_paths(&root);
        let old_executable = install.generations_dir.join("old/bin/agent-browser");
        fs::create_dir_all(old_executable.parent().unwrap()).unwrap();
        fs::write(&old_executable, b"old binary").unwrap();

        let generation = install.generations_dir.join(GENERATION);
        let executable = generation.join("bin/agent-browser");
        let support = generation.join("support/manifest.json");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::create_dir_all(support.parent().unwrap()).unwrap();
        fs::write(&executable, b"candidate binary").unwrap();
        let sha256 = workstation_file_sha256(&executable).unwrap();
        let managed = Shadow::new(&executable, &sha256);
        fs::write(
            &support,
            serde_json::json!({"dashboardPort": managed.port - 1}).to_string(),
        )
        .unwrap();
        seal_generation_tree(&generation).unwrap();
        symlink(
            format!("generations/{GENERATION}"),
            &install.current_selector,
        )
        .unwrap();

        let mut transaction = new_upgrade_transaction(
            &install,
            GENERATION.into(),
            sha256.clone(),
            workstation_file_sha256(&support).unwrap(),
        );
        transaction.transaction_id = TRANSACTION.into();
        transaction.old_generation_id = Some("old".into());
        transaction.runtime_census_digest = Some("a".repeat(64));
        transaction.state = UpgradeTransactionState::OperatorRecoveryRequired;
        transaction.revision = 13;
        transaction.stop_reason = Some(FAILURE.into());
        transaction.terminal_result = Some("forward_completion_required".into());

        let expected_peer = RuntimeHostIdentityEvidence {
            endpoint_key: "runtime-host".into(),
            generation_id: GENERATION.into(),
            pid: 4102,
            process_start_token: "linux:fixture:4102".into(),
            binary_sha256: sha256.clone(),
            executable_path: Some(executable.display().to_string()),
            socket_identity: "unix:1:2".into(),
            observation_only: false,
        };
        transaction.runtime_host_convergence = Some(RuntimeHostConvergenceRecord {
            schema_version: "agent-browser.runtime-host-convergence.v1".into(),
            deadline_at: "fixture".into(),
            deadline_unix_seconds: 0,
            queue_transfer_policy: "drain_then_commit".into(),
            old_host: None,
            candidate_host: Some(expected_peer.clone()),
            lanes: Vec::new(),
        });
        let shadow = Shadow::new(&executable, &sha256);
        transaction
            .successor_fields
            .insert("dashboardShadowPort".into(), shadow.port.into());
        write_private_json_atomic(&transaction_path(&root, TRANSACTION), &transaction).unwrap();
        persist_admission_drain(&Self::drain_path(&root), &transaction).unwrap();

        let supervisor = SessionSupervisorPaths {
            manifest_dir: root.join("manifests"),
            unit_dir: root.join("units"),
        };
        let manifest = SessionSupervisorManifest {
            schema_version: "agent-browser.session-supervisor.v1".into(),
            session: "fixture".into(),
            executable_path: old_executable.display().to_string(),
            executable_sha256: workstation_file_sha256(&old_executable).unwrap(),
            stream_port: 9223,
            runtime_profile: None,
            service_config_path: None,
            provenance: SessionSupervisorProvenance {
                package_version: "0.28.0".into(),
                installed_at: "fixture".into(),
                installed_by: "fixture".into(),
            },
        };
        write_private_json_atomic(
            &session_supervisor::manifest_path(&supervisor, "fixture"),
            &manifest,
        )
        .unwrap();

        let runtime = RuntimeHostIngressRepository::new(root.join("host-ingress.json"));
        let candidate_backend = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: GENERATION.into(),
            socket_dir: root.join("runtime-candidate"),
            binary_sha256: sha256,
            host_id: "candidate-host".into(),
            pid: expected_peer.pid,
            socket_identity: expected_peer.socket_identity,
        };
        let mut old_backend = candidate_backend.clone();
        old_backend.generation_id = "old".into();
        old_backend.socket_dir = root.join("runtime-old");
        old_backend.host_id = "old-host".into();
        old_backend.pid = 4101;
        old_backend.socket_identity = "unix:1:1".into();
        let initial = runtime.initialize(old_backend).unwrap();
        let staged = runtime
            .stage_candidate(initial.revision, TRANSACTION, candidate_backend)
            .unwrap();
        runtime
            .commit_candidate(staged.revision, TRANSACTION, GENERATION)
            .unwrap();

        let dashboard = DashboardIngressRepository::new(root.join("dashboard-ingress.json"));
        let initial = dashboard
            .initialize(DashboardBackend::new("old", 9876, "old"))
            .unwrap();
        dashboard
            .stage_candidate(
                initial.revision,
                DashboardBackend::new(GENERATION, shadow.port, &shadow.digest),
            )
            .unwrap();

        let request = Request {
            guard: InstallTransactionMutationGuard {
                transaction_id: TRANSACTION.into(),
                expected_revision: transaction.revision,
                candidate_generation_id: GENERATION.into(),
                census_digest: transaction.runtime_census_digest.clone(),
            },
            candidate_pid: expected_peer.pid,
            candidate_start_token: expected_peer.process_start_token,
            chrome_pid: 4103,
            recovery_digest: None,
        };
        Self {
            root,
            transaction,
            request,
            runtime,
            dashboard,
            supervisor,
            manifest,
            shadow,
            managed,
            probes: FixtureProbes::default(),
        }
    }

    fn drain_path(root: &Path) -> PathBuf {
        root.join(".agent-browser/runtime-adoption/admission-drain.json")
    }

    fn write_transaction(&self) {
        write_private_json_atomic(
            &transaction_path(&self.root, TRANSACTION),
            &self.transaction,
        )
        .unwrap();
    }

    fn execute(&self) -> Result<Value, String> {
        self.probes.peer_calls.set(0);
        self.probes.chrome_calls.set(0);
        execute(
            &self.root,
            &self.request,
            &self.runtime,
            &self.dashboard,
            &self.supervisor,
            &self.probes,
        )
    }

    fn pin_apply(&mut self) -> Value {
        self.request.recovery_digest = None;
        let report = self.execute().unwrap();
        self.request.recovery_digest = Some(report["recoveryDigest"].as_str().unwrap().to_owned());
        report
    }

    fn assert_refused(&self, reason: &str) {
        let error = self.refusal_with_drain_intact();
        assert!(error.contains(reason), "{error}");
    }

    fn refusal_with_drain_intact(&self) -> String {
        let error = self.execute().unwrap_err();
        assert!(Self::drain_path(&self.root).exists());
        let bytes = fs::read(transaction_path(&self.root, TRANSACTION)).unwrap();
        assert_eq!(
            serde_json::from_slice::<UpgradeTransaction>(&bytes).unwrap(),
            self.transaction
        );
        error
    }

    fn lane_manifest(&self) -> SessionSupervisorManifest {
        session_supervisor::supervised_manifests(&self.supervisor)
            .unwrap()
            .remove(0)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = remove_generation_tree(&self.root);
    }
}

#[test]
fn red_2312_resumes_admission_after_crash_between_accept_and_drain_removal() {
    let mut fixture = Fixture::new();
    let drain = leave_accepted_with_drain(&mut fixture);
    let drain_path = Fixture::drain_path(&fixture.root);
    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let ledger = fs::read(&ledger_path).unwrap();
    let manifest = fixture.lane_manifest();
    let dashboard = fixture.dashboard.load().unwrap();
    let reloads = fixture.probes.reload_calls.get();
    let dry = fixture.execute();
    assert!(
        matches!(&dry, Ok(report) if report["resume"] == true),
        "{dry:?}"
    );
    let dry = dry.unwrap();
    assert_eq!(dry["action"], "reconcile-forward");
    assert_eq!(dry["changed"], false);
    assert_eq!(dry["admissionDraining"], true);
    assert_eq!(dry["state"], "accepted");
    assert_eq!(dry["revision"], 14);
    assert_eq!(fs::read(&drain_path).unwrap(), drain);

    fixture.request.recovery_digest = Some(dry["recoveryDigest"].as_str().unwrap().to_owned());
    let applied = fixture.execute().unwrap();
    assert_eq!(applied["changed"], true);
    assert_eq!(applied["resume"], true);
    assert_eq!(applied["state"], "accepted");
    assert_eq!(applied["admissionDraining"], false);
    assert!(!drain_path.exists());
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger);
    assert_eq!(fixture.lane_manifest(), manifest);
    assert_eq!(fixture.dashboard.load().unwrap(), dashboard);
    assert_eq!(fixture.probes.reload_calls.get(), reloads);
}

fn leave_accepted_with_drain(fixture: &mut Fixture) -> Vec<u8> {
    let drain_path = Fixture::drain_path(&fixture.root);
    let drain = fs::read(&drain_path).unwrap();
    fixture.pin_apply();
    assert_eq!(fixture.execute().unwrap()["revision"], 14);
    assert!(!drain_path.exists());
    fs::write(&drain_path, &drain).unwrap();
    fixture.request.recovery_digest = None;
    fixture.request.guard.expected_revision = 14;
    drain
}

fn assert_resume_refused_without_writes(fixture: &Fixture, expected: &str) {
    let drain_path = Fixture::drain_path(&fixture.root);
    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let drain = fs::read(&drain_path).unwrap();
    let ledger = fs::read(&ledger_path).unwrap();
    assert_eq!(fixture.execute().unwrap_err(), expected);
    assert_eq!(fs::read(&drain_path).unwrap(), drain);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger);
}

#[test]
fn resume_refuses_a_drain_with_the_wrong_transaction_generation_or_revision() {
    let mut fixture = Fixture::new();
    let drain_bytes = leave_accepted_with_drain(&mut fixture);
    let mut drain: RuntimeAdmissionDrain = serde_json::from_slice(&drain_bytes).unwrap();
    let drain_path = Fixture::drain_path(&fixture.root);

    drain.transaction_id = "different-transaction".into();
    write_private_json_atomic(&drain_path, &drain).unwrap();
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_resume_drain_mismatch");

    drain.transaction_id = TRANSACTION.into();
    drain.candidate_generation_id = "different-generation".into();
    write_private_json_atomic(&drain_path, &drain).unwrap();
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_resume_drain_mismatch");

    drain.candidate_generation_id = GENERATION.into();
    drain.transaction_revision = 14;
    write_private_json_atomic(&drain_path, &drain).unwrap();
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_resume_drain_mismatch");
}

#[test]
fn resume_refuses_an_accepted_record_from_another_workflow() {
    let mut fixture = Fixture::new();
    leave_accepted_with_drain(&mut fixture);
    let path = transaction_path(&fixture.root, TRANSACTION);
    let mut accepted: UpgradeTransaction =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    accepted.dashboard_validation_summary = Some("another_workflow".into());
    write_private_json_atomic(&path, &accepted).unwrap();
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_transaction_not_eligible");
}

#[test]
fn resume_refuses_a_digest_pinned_to_the_previous_chrome_token() {
    let mut fixture = Fixture::new();
    leave_accepted_with_drain(&mut fixture);
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(0);
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_recovery_digest_changed");
}

#[test]
fn resume_refuses_an_old_generation_lane_manifest() {
    let mut fixture = Fixture::new();
    leave_accepted_with_drain(&mut fixture);
    write_private_json_atomic(
        &session_supervisor::manifest_path(&fixture.supervisor, "fixture"),
        &fixture.manifest,
    )
    .unwrap();
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_resume_not_applied");
}

#[test]
fn resume_checks_the_selected_managed_backend() {
    let mut fixture = Fixture::new();
    remove_staged_shadow(&fixture);
    leave_accepted_with_drain(&mut fixture);
    fixture.pin_apply();

    fixture.managed.healthy.store(false, Ordering::Relaxed);
    assert_resume_refused_without_writes(&fixture, "reconcile_forward_resume_not_applied");

    fixture.managed.healthy.store(true, Ordering::Relaxed);
    let report = fixture.execute().unwrap();
    assert_eq!(report["resume"], true);
    assert_eq!(report["changed"], true);
    assert!(!Fixture::drain_path(&fixture.root).exists());
}

#[test]
fn resume_refuses_to_remove_drain_bytes_changed_during_apply() {
    let mut fixture = Fixture::new();
    let mut changed = leave_accepted_with_drain(&mut fixture);
    fixture.pin_apply();
    changed.push(b' ');
    let path = Fixture::drain_path(&fixture.root);
    let changed_path = path.clone();
    let replacement = changed.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |call| {
        if call == 2 {
            fs::write(&changed_path, &replacement).unwrap();
        }
    });

    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let ledger = fs::read(&ledger_path).unwrap();
    assert_eq!(
        fixture.execute().unwrap_err(),
        "reconcile_forward_admission_changed"
    );
    assert_eq!(fs::read(&path).unwrap(), changed);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger);
}

#[test]
fn resume_refences_at_accepted_revision_if_chrome_changes_after_removal() {
    let mut fixture = Fixture::new();
    leave_accepted_with_drain(&mut fixture);
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(2);
    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let ledger = fs::read(&ledger_path).unwrap();

    assert_eq!(
        fixture.execute().unwrap_err(),
        "reconcile_forward_chrome_identity_changed"
    );
    let accepted = serde_json::from_slice(&ledger).unwrap();
    let drain = require_drain(&Fixture::drain_path(&fixture.root), &accepted).unwrap();
    assert_eq!(drain.transaction_revision, 14);
    assert_eq!(fs::read(&ledger_path).unwrap(), ledger);
}

#[test]
fn dry_run_then_apply_rebinds_and_reopens_without_replacing_processes() {
    let mut fixture = Fixture::new();
    let before = fixture.runtime.observe().unwrap();
    let initial_dashboard = fixture.dashboard.load().unwrap();
    let dry = fixture.pin_apply();
    assert_eq!(dry["changed"], false);
    assert_eq!(dry["admissionDraining"], true);
    assert_eq!(dry["historicalCensusDigest"], "a".repeat(64));
    assert_ne!(dry["historicalCensusDigest"], dry["recoveryDigest"]);
    assert_eq!(fixture.lane_manifest(), fixture.manifest);
    assert_eq!(fixture.dashboard.load().unwrap(), initial_dashboard);
    assert!(!fixture.supervisor.unit_dir.exists());

    let applied = fixture.execute().unwrap();
    assert_eq!(applied["state"], "accepted");
    assert_eq!(applied["revision"], 14);
    assert_eq!(applied["admissionDraining"], false);
    assert!(!Fixture::drain_path(&fixture.root).exists());
    assert_eq!(fixture.runtime.observe().unwrap(), before);
    let ledger: UpgradeTransaction =
        serde_json::from_slice(&fs::read(transaction_path(&fixture.root, TRANSACTION)).unwrap())
            .unwrap();
    assert_eq!(ledger.state, UpgradeTransactionState::Accepted);
    assert_eq!(ledger.terminal_result.as_deref(), Some("accepted"));
    assert_eq!(
        fixture.lane_manifest().executable_sha256,
        fixture.transaction.candidate_binary_sha256
    );
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        GENERATION
    );
    assert!(fixture.probes.chrome_calls.get() >= 4);
}

#[test]
fn rebind_keeps_installed_unit_resources_and_refreshes_provenance() {
    assert!(std::env::var_os("AGENT_BROWSER_RUNTIME_MEMORY_HIGH_BYTES").is_none());
    assert!(std::env::var_os("AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS").is_none());
    let mut fixture = Fixture::new();
    let unit_path = session_supervisor::unit_path(&fixture.supervisor);
    fs::create_dir_all(&fixture.supervisor.unit_dir).unwrap();
    let installed = session_supervisor::render_unit(&fixture.manifest.executable_path)
        .unwrap()
        .replace(
            "MemoryHigh=25%\n",
            "MemoryHigh=12345\nEnvironment=AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS=5000\n",
        );
    fs::write(&unit_path, installed).unwrap();

    fixture.pin_apply();
    assert_eq!(fixture.execute().unwrap()["state"], "accepted");
    let unit = fs::read_to_string(unit_path).unwrap();
    assert!(unit.contains("MemoryHigh=12345\n"));
    assert!(unit.contains("Environment=AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS=5000\n"));
    let manifest = fixture.lane_manifest();
    let candidate = install_paths(&fixture.root)
        .generations_dir
        .join(GENERATION)
        .join("bin/agent-browser")
        .canonicalize()
        .unwrap();
    assert_eq!(Path::new(&manifest.executable_path), candidate);
    assert!(unit.contains(&format!(
        "ExecStart=\"{}\" session supervisor run-host\n",
        candidate.display()
    )));
    assert_eq!(
        manifest.provenance.installed_by,
        "agent-browser reconcile-forward"
    );
    assert_ne!(manifest.provenance.installed_at, "fixture");
    assert_eq!(
        manifest.provenance.package_version,
        env!("CARGO_PKG_VERSION")
    );
}

#[test]
fn refuses_unproven_unit_resources_before_writing() {
    let cases: &[(&[u8], &str)] = &[
        (b"[Service]\nMemoryHigh=12345\nMemoryHigh=25%\n", "duplicate MemoryHigh"),
        (
            b"[Service]\nMemoryHigh=12345\nEnvironment=AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS=60001\n",
            "runtime_resource_config_invalid:AGENT_BROWSER_LAUNCH_PRESSURE_WAIT_MS",
        ),
        (b"\xff", "could not read installed unit"),
    ];
    for (installed, detail) in cases {
        let mut fixture = Fixture::new();
        let unit = session_supervisor::unit_path(&fixture.supervisor);
        let manifest = session_supervisor::manifest_path(&fixture.supervisor, "fixture");
        let drain = Fixture::drain_path(&fixture.root);
        let ledger = transaction_path(&fixture.root, TRANSACTION);
        fs::create_dir_all(&fixture.supervisor.unit_dir).unwrap();
        fs::write(&unit, installed).unwrap();

        fixture.pin_apply();
        let paths = [unit, manifest, drain, ledger];
        let before = paths.each_ref().map(|path| fs::read(path).unwrap());
        let error = fixture.execute().unwrap_err();
        let expected = format!("reconcile_forward_unit_resources_unproven:{detail}");
        assert!(error.starts_with(&expected), "{error}");
        assert_eq!(paths.each_ref().map(|path| fs::read(path).unwrap()), before);
    }
}

#[test]
fn refuses_other_transaction_state() {
    let mut fixture = Fixture::new();
    fixture.transaction.state = UpgradeTransactionState::PostCommitValidating;
    fixture.write_transaction();
    fixture.assert_refused("transaction_not_eligible");
}

#[test]
fn refuses_other_recovery_reason() {
    let mut fixture = Fixture::new();
    fixture.transaction.stop_reason = Some("unrelated_failure".into());
    fixture.write_transaction();
    fixture.assert_refused("transaction_not_eligible");
}

#[test]
fn refuses_superseded_admission_drain() {
    let fixture = Fixture::new();
    let mut other = fixture.transaction.clone();
    other.revision += 1;
    persist_admission_drain(&Fixture::drain_path(&fixture.root), &other).unwrap();
    fixture.assert_refused("admission_changed");
}

#[test]
fn refuses_candidate_pid_mismatch() {
    let mut fixture = Fixture::new();
    fixture.request.candidate_pid += 1;
    fixture.assert_refused("ledger_candidate_mismatch");
}

#[test]
fn refuses_candidate_start_token_mismatch() {
    let mut fixture = Fixture::new();
    fixture.request.candidate_start_token.push('x');
    fixture.assert_refused("ledger_candidate_mismatch");
}

#[test]
fn refuses_wrong_kernel_peer() {
    let mut fixture = Fixture::new();
    fixture.probes.peer_error = Some("forward_finalize_connected_peer_mismatch");
    fixture.assert_refused("runtime_peer_unproven");
}

#[test]
fn refuses_missing_selected_source_revision() {
    let mut fixture = Fixture::new();
    fixture.probes.source_revision = None;
    fixture.assert_refused("selected_source_revision_unavailable");
}

#[test]
fn refuses_changed_selected_generation() {
    let fixture = Fixture::new();
    let selector = install_paths(&fixture.root).current_selector;
    fs::remove_file(&selector).unwrap();
    symlink("generations/old", selector).unwrap();
    fixture.assert_refused("selected_generation_changed");
}

#[test]
fn refuses_changed_recovery_census() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.census_digest = "changed-census";
    fixture.assert_refused("recovery_digest_changed");
    assert_eq!(fixture.lane_manifest(), fixture.manifest);
}

#[test]
fn refuses_wrong_protected_chrome_pid() {
    let mut fixture = Fixture::new();
    fixture.request.chrome_pid += 1;
    fixture.assert_refused("chrome_identity_unproven");
}

#[test]
fn refuses_chrome_token_change_before_effect() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(2);
    fixture.assert_refused("chrome_identity_changed");
    assert_eq!(fixture.lane_manifest(), fixture.manifest);
}

#[test]
fn refuses_lane_executable_change() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let mut changed = fixture.manifest.clone();
    changed.executable_path = "/unrelated/bin/agent-browser".into();
    write_private_json_atomic(
        &session_supervisor::manifest_path(&fixture.supervisor, "fixture"),
        &changed,
    )
    .unwrap();
    fixture.assert_refused("lane_executable_changed");
}

#[test]
fn refuses_apply_if_shadow_disappeared_after_dry_run() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let dashboard = fixture.dashboard.load().unwrap();
    fixture
        .dashboard
        .rollback_candidate(dashboard.revision, GENERATION)
        .unwrap();
    fixture.assert_refused("recovery_digest_changed");
    assert_eq!(fixture.lane_manifest(), fixture.manifest);
}

#[test]
fn refuses_unhealthy_shadow_without_rebinding() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.shadow.healthy.store(false, Ordering::Relaxed);
    fixture.assert_refused("dashboard_shadow_unhealthy");
    assert_eq!(fixture.lane_manifest(), fixture.manifest);
}

#[test]
fn refuses_ingress_cas_conflict_without_reopening_admission() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let dashboard = fixture.dashboard.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |call| {
        if call == 4 {
            let revision = dashboard.load().unwrap().revision;
            dashboard.rollback_candidate(revision, GENERATION).unwrap();
        }
    });
    let error = fixture.refusal_with_drain_intact();
    assert!(
        error.starts_with("reconcile_forward_dashboard_cas_conflict"),
        "{error}"
    );
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        "old"
    );
}

#[test]
fn red_2312_post_acceptance_revert_never_rewinds_revision() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(8);
    let error = fixture.execute().unwrap_err();
    assert!(error.contains("chrome_identity_changed"), "{error}");
    assert_reverted_with_drain(&fixture);
}

fn assert_reverted_with_drain(fixture: &Fixture) -> UpgradeTransaction {
    let ledger = read_fixture_ledger(&transaction_path(&fixture.root, TRANSACTION));
    assert_eq!(
        ledger.revision,
        fixture.transaction.revision + 2,
        "revision rewound"
    );
    assert_eq!(
        ledger.state,
        UpgradeTransactionState::OperatorRecoveryRequired
    );
    assert!(eligible(&ledger));
    assert_eq!(
        ledger.dashboard_validation_summary,
        fixture.transaction.dashboard_validation_summary
    );
    assert!(ledger
        .checkpoints
        .starts_with(&fixture.transaction.checkpoints));
    let checkpoints = &ledger.checkpoints[fixture.transaction.checkpoints.len()..];
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(checkpoints[0].name, "reconcile_forward_accepted");
    assert_eq!(checkpoints[1].name, "reconcile_forward_reverted");
    require_drain(&Fixture::drain_path(&fixture.root), &ledger).unwrap();
    ledger
}

#[test]
fn detects_chrome_replacement_at_admission_open_and_restores_drain() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(8);
    let error = fixture.execute().unwrap_err();
    assert!(error.contains("chrome_identity_changed"), "{error}");
    let reverted = assert_reverted_with_drain(&fixture);
    assert_eq!(fixture.probes.chrome_calls.get(), 9);
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        GENERATION
    );
    fixture.probes.chrome_changes_after = None;
    fixture.request.guard.expected_revision = reverted.revision;
    fixture.pin_apply();
    assert_eq!(fixture.execute().unwrap()["state"], "accepted");
}

#[test]
fn reverts_when_admission_open_rechecks_chrome_after_acceptance() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(7);

    let error = fixture.execute().unwrap_err();
    assert!(error.contains("chrome_identity_changed"), "{error}");
    assert_eq!(fixture.probes.chrome_calls.get(), 8);
    assert_reverted_with_drain(&fixture);
}

#[test]
fn keeps_admission_drained_when_revert_cannot_replace_original_drain() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.chrome_changes_after = Some(7);
    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let observed_ledger = ledger_path.clone();
    let drain_path = Fixture::drain_path(&fixture.root);
    let mut newer_drain = require_drain(&drain_path, &fixture.transaction).unwrap();
    newer_drain.recorded_at.push_str("-replacement");
    let replacement = newer_drain.clone();
    let replacement_path = drain_path.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |_| {
        if read_fixture_ledger(&observed_ledger).state == UpgradeTransactionState::Accepted {
            write_private_json_atomic(&replacement_path, &replacement).unwrap();
        }
    });

    assert_eq!(
        fixture.execute().unwrap_err(),
        "reconcile_forward_admission_changed"
    );
    assert_eq!(fixture.probes.chrome_calls.get(), 8);
    let ledger = read_fixture_ledger(&ledger_path);
    assert_eq!(ledger.revision, fixture.transaction.revision + 2);
    assert!(eligible(&ledger));
    assert_eq!(
        require_drain(&drain_path, &fixture.transaction).unwrap(),
        newer_drain
    );
    fixture.request.guard.expected_revision = ledger.revision;
    assert_eq!(
        fixture.execute().unwrap_err(),
        "reconcile_forward_admission_changed"
    );
}

#[test]
fn keeps_admission_drained_when_revert_cannot_write_ledger() {
    let mut fixture = Fixture::new();
    let ledger_path = transaction_path(&fixture.root, TRANSACTION);
    let drain_path = Fixture::drain_path(&fixture.root);
    let mut accepted = fixture.transaction.clone();
    accepted.stop_reason = None;
    accepted.terminal_result = Some("accepted".into());
    persist_upgrade_transition(
        &ledger_path,
        &mut accepted,
        UpgradeTransactionState::Accepted,
        "reconcile_forward_accepted",
    )
    .unwrap();
    fs::remove_file(&drain_path).unwrap();

    let error = revert_accepted(
        &accepted,
        &fixture.transaction,
        &drain_path,
        RevertDrain::Removed,
        |_| {
            let drain: RuntimeAdmissionDrain =
                serde_json::from_slice(&fs::read(&drain_path).unwrap()).unwrap();
            assert_eq!(drain.transaction_revision, accepted.revision + 1);
            Err("fixture ledger write failed".into())
        },
    )
    .unwrap_err();
    assert_eq!(error, "fixture ledger write failed");
    assert!(drain_path.exists());
    let ledger = read_fixture_ledger(&ledger_path);
    assert_eq!(ledger, accepted);
    fixture.request.guard.expected_revision = ledger.revision;
    assert_eq!(
        fixture.execute().unwrap_err(),
        "reconcile_forward_transaction_not_eligible"
    );
}

#[test]
fn exact_peer_probe_checks_kernel_pid_start_token_and_executable_hash() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    let root = env::temp_dir().join(format!("ab-peer-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&root).unwrap();
    let socket = root.join("runtime-host.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let metadata = fs::metadata(&socket).unwrap();
    let pid = std::process::id();
    let ProcessObservation::Observed(process) = observe_process(pid) else {
        panic!("test process not observable");
    };
    let mut candidate = RuntimeHostIdentityEvidence {
        endpoint_key: "runtime-host".into(),
        generation_id: GENERATION.into(),
        binary_sha256: workstation_file_sha256(Path::new("/proc/self/exe")).unwrap(),
        pid,
        process_start_token: process.start_token.unwrap(),
        executable_path: process.executable_path,
        socket_identity: format!("unix:{}:{}", metadata.dev(), metadata.ino()),
        observation_only: true,
    };
    SystemRecoveryHost.peer(&root, &candidate).unwrap();
    let (mut accepted, _) = listener.accept().unwrap();
    let mut sent = [0; 1];
    assert_eq!(std::io::Read::read(&mut accepted, &mut sent).unwrap(), 0);
    candidate.pid += 1;
    assert_eq!(
        SystemRecoveryHost.peer(&root, &candidate).unwrap_err(),
        "forward_finalize_connected_peer_mismatch",
    );
    candidate.pid = pid;
    candidate.process_start_token.push('x');
    assert_eq!(
        SystemRecoveryHost.peer(&root, &candidate).unwrap_err(),
        "forward_recovery_process_identity_changed",
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn apply_requires_a_dry_run_digest() {
    let digest = "a".repeat(64);
    let args = [
        "install",
        "transactions",
        "reconcile-forward",
        "--transaction-id",
        TRANSACTION,
        "--expected-revision",
        "13",
        "--candidate-generation",
        GENERATION,
        "--census-digest",
        &digest,
        "--expect-candidate-pid",
        "4102",
        "--expect-start-token",
        "token",
        "--protect-chrome-pid",
        "4103",
        "--apply",
    ]
    .map(str::to_owned);
    assert_eq!(
        parse(&args).err().unwrap(),
        "--apply requires --expect-recovery-digest <sha256>",
    );
}

#[test]
fn reloads_user_units_after_rebind_and_before_dashboard_promotion() {
    let mut fixture = Fixture::new();
    let supervisor = fixture.supervisor.clone();
    let dashboard = fixture.dashboard.clone();
    let drain = Fixture::drain_path(&fixture.root);
    let expected_sha = fixture.transaction.candidate_binary_sha256.clone();
    fixture.probes.on_reload = Box::new(move || {
        let manifests = session_supervisor::supervised_manifests(&supervisor)?;
        assert_eq!(manifests[0].executable_sha256, expected_sha);
        assert_eq!(dashboard.load()?.selected_backend().generation_id, "old");
        assert!(drain.exists());
        Ok(())
    });
    fixture.pin_apply();
    assert_eq!(fixture.probes.reload_calls.get(), 0);
    assert_eq!(fixture.execute().unwrap()["state"], "accepted");
    assert_eq!(fixture.probes.reload_calls.get(), 1);
}

#[test]
fn reload_failure_keeps_admission_closed_and_dashboard_unpromoted() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    fixture.probes.on_reload = Box::new(|| Err("fixture systemd reload failed".into()));
    fixture.assert_refused("reconcile_forward_daemon_reload_failed");
    assert_eq!(fixture.probes.reload_calls.get(), 1);
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        "old"
    );
}

fn remove_staged_shadow(fixture: &Fixture) {
    let staged = fixture.dashboard.load().unwrap();
    fixture
        .dashboard
        .rollback_candidate(staged.revision, GENERATION)
        .unwrap();
}

#[test]
fn missing_shadow_dry_run_selects_managed_path_without_staging() {
    let mut fixture = Fixture::new();
    remove_staged_shadow(&fixture);
    let before = fixture.dashboard.load().unwrap();
    assert_eq!(before.selected_backend().generation_id, "old");
    assert!(before.candidate_backend().is_none());

    let dry_run = fixture.pin_apply();
    assert_eq!(dry_run["dashboardPath"], "managed_stage");
    assert_eq!(dry_run["changed"], false);
    assert_eq!(fixture.dashboard.load().unwrap(), before);
    assert_eq!(fixture.probes.reload_calls.get(), 0);
    assert!(Fixture::drain_path(&fixture.root).exists());

    let apply = fixture.execute().unwrap();
    assert_eq!(apply["state"], "accepted");
    let ingress = fixture.dashboard.load().unwrap();
    assert_eq!(ingress.selected_backend().generation_id, GENERATION);
    assert_eq!(ingress.selected_backend().port, fixture.managed.port);
    assert_eq!(ingress.revision, before.revision + 2);
    assert!(ingress.candidate_backend().is_none());
    assert!(!Fixture::drain_path(&fixture.root).exists());
}

#[test]
fn managed_stage_failure_preserves_drain() {
    let mut fixture = Fixture::new();
    remove_staged_shadow(&fixture);
    fixture.pin_apply();
    let lock = fixture.root.join("dashboard-ingress.json.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    fixture.assert_refused("reconcile_forward_dashboard_stage_failed");
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        "old"
    );
}

#[test]
fn managed_backend_verify_failure_preserves_drain() {
    let mut fixture = Fixture::new();
    remove_staged_shadow(&fixture);
    fixture.pin_apply();
    fixture.managed.healthy.store(false, Ordering::Relaxed);
    fixture.assert_refused("reconcile_forward_dashboard_verify_failed");
    assert!(fixture
        .dashboard
        .load()
        .unwrap()
        .candidate_backend()
        .is_none());
}

#[test]
fn managed_backend_cas_conflict_preserves_drain() {
    let mut fixture = Fixture::new();
    remove_staged_shadow(&fixture);
    fixture.pin_apply();
    let dashboard = fixture.dashboard.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |_| {
        let ingress = dashboard.load().unwrap();
        if ingress.candidate_backend().is_some() {
            dashboard
                .rollback_candidate(ingress.revision, GENERATION)
                .unwrap();
        }
    });
    fixture.assert_refused("reconcile_forward_dashboard_cas_conflict");
    assert_eq!(
        fixture
            .dashboard
            .load()
            .unwrap()
            .selected_backend()
            .generation_id,
        "old"
    );
}

fn stage_spare_runtime(runtime: &RuntimeHostIngressRepository) {
    let ingress = runtime.observe().unwrap();
    let mut spare = ingress.selected_backend().clone();
    spare.generation_id = "spare".into();
    spare.host_id = "spare-host".into();
    runtime
        .stage_candidate(ingress.revision, "spare-transaction", spare)
        .unwrap();
}

#[test]
fn refuses_runtime_ingress_mismatch() {
    let fixture = Fixture::new();
    stage_spare_runtime(&fixture.runtime);
    fixture.assert_refused("reconcile_forward_runtime_ingress_mismatch");
}

#[test]
fn refuses_runtime_ingress_changed_after_first_peer_check() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let runtime = fixture.runtime.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |call| {
        if call == 1 {
            stage_spare_runtime(&runtime);
        }
    });

    fixture.assert_refused("reconcile_forward_runtime_ingress_changed");
}

fn read_fixture_ledger(path: &Path) -> UpgradeTransaction {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn refuses_ledger_changed_before_acceptance() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let ledger = transaction_path(&fixture.root, TRANSACTION);
    let mut external = fixture.transaction.clone();
    external.stop_reason = Some("external recovery update".into());
    let external_write = external.clone();
    let external_ledger = ledger.clone();
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |call| {
        if call == 1 {
            write_private_json_atomic(&external_ledger, &external_write).unwrap();
        }
    });

    let error = fixture.execute().unwrap_err();
    assert!(
        error.starts_with("reconcile_forward_ledger_changed"),
        "{error}"
    );
    assert!(Fixture::drain_path(&fixture.root).exists());
    assert_eq!(read_fixture_ledger(&ledger), external);
}

#[test]
fn refuses_missing_admission_drain() {
    let fixture = Fixture::new();
    let drain = Fixture::drain_path(&fixture.root);
    fs::remove_file(&drain).unwrap();

    let error = fixture.execute().unwrap_err();
    assert!(
        error.starts_with("reconcile_forward_admission_missing"),
        "{error}"
    );
    assert!(!drain.exists());
}

#[test]
fn refuses_changed_dashboard_shadow_manifest() {
    let fixture = Fixture::new();
    let staged = fixture.dashboard.load().unwrap();
    remove_staged_shadow(&fixture);
    let revision = fixture.dashboard.load().unwrap().revision;
    let mut shadow = staged.candidate_backend().unwrap().clone();
    shadow.runtime_manifest_sha256 = "b".repeat(64);
    fixture.dashboard.stage_candidate(revision, shadow).unwrap();

    fixture.assert_refused("reconcile_forward_dashboard_shadow_manifest_changed");
}

#[test]
fn refuses_ledger_changed_after_acceptance() {
    let mut fixture = Fixture::new();
    fixture.pin_apply();
    let ledger = transaction_path(&fixture.root, TRANSACTION);
    let external_ledger = ledger.clone();
    let written = std::rc::Rc::new(RefCell::new(None));
    let peer_write = std::rc::Rc::clone(&written);
    *fixture.probes.on_peer.borrow_mut() = Box::new(move |_| {
        let mut transaction = read_fixture_ledger(&external_ledger);
        if transaction.state == UpgradeTransactionState::Accepted {
            assert!(peer_write.borrow().is_none());
            transaction.stop_reason = Some("external acceptance update".into());
            write_private_json_atomic(&external_ledger, &transaction).unwrap();
            peer_write.replace(Some(transaction));
        }
    });

    let error = fixture.execute().unwrap_err();
    assert!(
        error.starts_with("reconcile_forward_ledger_changed"),
        "{error}"
    );
    assert!(Fixture::drain_path(&fixture.root).exists());
    let external = written.take().expect("peer mutated the accepted ledger");
    assert_eq!(read_fixture_ledger(&ledger), external);
}
