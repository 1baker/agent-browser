#![cfg(target_os = "linux")]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::{
    fs::{symlink, MetadataExt, PermissionsExt},
    net::UnixListener,
    process::CommandExt,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const ID: &str = "upgrade-00000000-0000-4000-8000-000000000001";
const PROFILE: &str = "rdp-guac-route-a-viewer";

struct Fixture {
    root: PathBuf,
    proc_root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "ab-preflight-canary-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..12]
        ));
        let proc_root = root.join("proc");
        let fixture = Self { root, proc_root };
        let adoption = fixture.root.join(".agent-browser/runtime-adoption");
        fs::create_dir_all(adoption.join("transactions")).unwrap();
        fs::create_dir_all(fixture.epochs()).unwrap();
        fs::set_permissions(fixture.epochs(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir_all(fixture.proc_root.join("self")).unwrap();
        fs::write(fixture.proc_root.join("self/status"), "Umask:\t0077\n").unwrap();
        fs::write(fixture.proc_root.join("locks"), "").unwrap();
        fixture.set_transaction("operator_recovery_required", 13);
        fs::write(
            adoption.join("admission-drain.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": "agent-browser.runtime-admission-drain.v1",
                "transactionId": ID,
                "candidateGenerationId": "fixture",
                "transactionRevision": 13,
                "recordedAt": "2026-12-08T00:00:00Z"
            }))
            .unwrap(),
        )
        .unwrap();
        fixture
    }

    fn set_transaction(&self, state: &str, revision: u64) {
        let transaction = json!({
            "schemaVersion": "agent-browser.upgrade-transaction.v1",
            "transactionId": ID,
            "requestedBy": "fixture",
            "candidateGenerationId": "fixture",
            "candidateBinarySha256": "fixture",
            "candidateSupportManifestSha256": "fixture",
            "runtimeMigrations": [],
            "state": state,
            "revision": revision,
            "checkpoints": []
        });
        let path = self
            .root
            .join(".agent-browser/runtime-adoption/transactions")
            .join(format!("{ID}.json"));
        fs::write(path, serde_json::to_vec(&transaction).unwrap()).unwrap();
    }

    fn epochs(&self) -> PathBuf {
        self.root
            .join(".agent-browser/task-authority/private-epochs")
    }

    fn socket_dir(&self) -> PathBuf {
        let digest = format!("{:x}", Sha256::digest(ID.as_bytes()));
        self.root
            .join(".agent-browser/runtime-hosts")
            .join(&digest[..16])
    }

    fn fake_host(&self, pid: u32, id: Option<&str>, revision: &str, children: &str) {
        let host = self.proc_root.join(pid.to_string());
        let task = host.join("task").join(pid.to_string());
        fs::create_dir_all(&task).unwrap();
        fs::write(task.join("children"), children).unwrap();
        let mut bytes = format!(
            "AGENT_BROWSER_SOCKET_DIR={}\0AGENT_BROWSER_RUNTIME_ADMISSION_TRANSACTION_REVISION={revision}\0UNRELATED=proc-canary\0",
            self.socket_dir().display(),
        );
        if let Some(id) = id {
            bytes.push_str(&format!(
                "AGENT_BROWSER_RUNTIME_ADMISSION_TRANSACTION_ID={id}\0"
            ));
        }
        fs::write(host.join("environ"), bytes).unwrap();
    }

    fn command(&self, scenario: Option<&str>, umask: u32) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("AGENT_BROWSER_WORKSTATION_ROOT", &self.root)
            .env("AGENT_BROWSER_PREFLIGHT_PROC_ROOT", &self.proc_root)
            .args([
                "install",
                "transactions",
                "preflight",
                "--transaction",
                ID,
                "--expected-revision",
                "13",
                "--route-profile",
                PROFILE,
                "--session",
                PROFILE,
                "--json",
            ]);
        if let Some(scenario) = scenario {
            command.args(["--scenario", scenario]);
        }
        unsafe {
            command.pre_exec(move || {
                libc::umask(umask);
                Ok(())
            });
        }
        command.output().unwrap()
    }

    fn report(&self) -> Value {
        let before = snapshot(&self.root);
        let output = self.command(Some("cold-local"), 0o077);
        assert_eq!(snapshot(&self.root), before);
        assert_eq!(output.status.code(), Some(0));
        read_report(output)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn read_report(output: Output) -> Value {
    assert!(output.stderr.is_empty());
    let stdout = String::from_utf8(output.stdout).unwrap();
    for canary in ["proc-canary", "ab-preflight-canary", PROFILE] {
        assert!(!stdout.contains(canary));
    }
    serde_json::from_str(&stdout).unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    inode: u64,
    mode: u32,
    uid: u32,
    size: u64,
    mtime: (i64, i64),
    data: Option<Vec<u8>>,
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    fn visit(path: &Path, entries: &mut BTreeMap<PathBuf, Entry>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let data = if metadata.is_file() {
            Some(Sha256::digest(fs::read(path).unwrap()).to_vec())
        } else if metadata.is_symlink() {
            Some(
                fs::read_link(path)
                    .unwrap()
                    .into_os_string()
                    .into_encoded_bytes(),
            )
        } else {
            None
        };
        entries.insert(
            path.to_path_buf(),
            Entry {
                inode: metadata.ino(),
                mode: metadata.mode(),
                uid: metadata.uid(),
                size: metadata.size(),
                mtime: (metadata.mtime(), metadata.mtime_nsec()),
                data,
            },
        );
        if metadata.is_dir() {
            for child in fs::read_dir(path).unwrap() {
                visit(&child.unwrap().path(), entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, &mut entries);
    entries
}

fn checks(report: &Value) -> &[Value] {
    report["checks"].as_array().unwrap()
}

fn refusal(report: &Value, site: &str, stage: &str, conditional: bool) {
    let first = &report["firstRefusal"];
    assert_eq!(first["site"], site);
    assert_eq!(first["stage"], stage);
    assert_eq!(first["conditional"], conditional);
    assert_eq!(first["scenarioDependent"], true);
    let later = &checks(report)[first["seq"].as_u64().unwrap() as usize..];
    assert!(!later.is_empty());
    assert!(later.iter().all(|entry| entry["verdict"] == "unreached"));
}

#[test]
fn preflight_reports_dispatch_namespace_before_scoped_launch() {
    let fixture = Fixture::new();
    fs::remove_dir(fixture.epochs()).unwrap();
    symlink(fixture.root.join("missing-namespace"), fixture.epochs()).unwrap();
    let config = fixture.root.join(".agent-browser/config.json");
    fs::write(&config, serde_json::to_vec(&json!({
        "runtimeProfiles": {
            (PROFILE): { "userDataDir": fixture.root.join("absent-parent/profile").display().to_string() }
        }
    })).unwrap()).unwrap();
    refusal(&fixture.report(), "namespace_traverse", "dispatch", false);
    fs::remove_file(fixture.epochs()).unwrap();
    fs::create_dir(fixture.epochs()).unwrap();
    fs::set_permissions(fixture.epochs(), fs::Permissions::from_mode(0o700)).unwrap();
    refusal(
        &fixture.report(),
        "profile_binding_path",
        "scoped_launch",
        true,
    );
}

#[test]
fn preflight_simulates_creation_without_connecting_or_mutating() {
    let fixture = Fixture::new();
    let socket_dir = fixture.socket_dir();
    fs::create_dir_all(&socket_dir).unwrap();
    let socket = UnixListener::bind(socket_dir.join("runtime-host.sock")).unwrap();
    socket.set_nonblocking(true).unwrap();
    let report = fixture.report();
    assert!(report["firstRefusal"].is_null(), "{report}");
    assert_eq!(
        report["evaluates"]["source"],
        format!(
            "main@{}",
            option_env!("AGENT_BROWSER_BUILD_SOURCE_REVISION").unwrap_or("unknown")
        )
    );
    assert_eq!(
        report["evaluates"]["parityBasis"],
        option_env!("AGENT_BROWSER_PREFLIGHT_PARITY_BASIS").unwrap_or("unverified")
    );
    assert!(checks(&report)
        .iter()
        .any(|entry| entry["step"] == "enumerate" && entry["reason"] == "zero_scopes"));

    assert_eq!(report["scenarioConsistentWithHost"], "unknown");
    assert!(checks(&report)
        .iter()
        .any(|entry| entry["step"] == "registry_lock_open" && entry["verdict"] == "would_create"));
    assert!(
        checks(&report)
            .iter()
            .any(|entry| entry["step"] == "profile_binding_path"
                && entry["verdict"] == "would_create")
    );
    assert!(checks(&report)
        .iter()
        .any(|entry| entry["step"] == "scope_flock"
            && entry["verdict"] == "lock_not_acquired"
            && entry["simulated"] == true));
    assert_eq!(
        socket.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn preflight_registry_metadata_and_holder_have_distinct_verdicts() {
    let fixture = Fixture::new();
    let lock = fixture.epochs().join(".registry.lock");
    fs::write(&lock, "").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
    refusal(
        &fixture.report(),
        "dispatch_registry_open",
        "dispatch",
        false,
    );
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    let metadata = fs::metadata(&lock).unwrap();
    fs::write(
        fixture.proc_root.join("locks"),
        format!(
            "1: FLOCK ADVISORY WRITE 999 {:x}:{:x}:{} 0 EOF\n",
            libc::major(metadata.dev()),
            libc::minor(metadata.dev()),
            metadata.ino(),
        ),
    )
    .unwrap();
    let report = fixture.report();
    assert!(checks(&report)
        .iter()
        .any(|entry| entry["step"] == "registry_flock"
            && entry["verdict"] == "lock_not_acquired"
            && entry["reason"] == "held_by_other"));
    fs::write(fixture.proc_root.join("locks"), "").unwrap();
    assert!(checks(&fixture.report())
        .iter()
        .any(|entry| entry["step"] == "registry_flock" && entry["reason"] == "not_held"));
}

#[test]
fn preflight_downstream_refusal_is_conditional() {
    let fixture = Fixture::new();
    let scope = fixture.epochs().join("a".repeat(64));
    fs::create_dir(&scope).unwrap();
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(scope.join("bad-record"), "").unwrap();
    refusal(&fixture.report(), "record_read", "dispatch", true);
}

#[test]
fn preflight_requires_scenario_and_exact_transaction_state() {
    let fixture = Fixture::new();
    for scenario in [None, Some("warm")] {
        let output = fixture.command(scenario, 0o077);
        assert_eq!(output.status.code(), Some(64));
        assert!(output.stdout.is_empty());
    }
    for (state, revision, reason) in [
        ("planned", 13, "transaction_phase_mismatch"),
        (
            "operator_recovery_required",
            12,
            "transaction_revision_mismatch",
        ),
    ] {
        fixture.set_transaction(state, revision);
        let output = fixture.command(Some("cold-local"), 0o077);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(
            read_report(output),
            json!({
                "schema": "ab.preflight.v1", "error": "state_mismatch", "reason": reason
            })
        );
    }
}

#[test]
fn preflight_runtime_host_evidence_does_not_prove_socket_ownership() {
    let fixture = Fixture::new();
    assert_eq!(fixture.report()["runtimeHost"]["correlation"], "none");
    fixture.fake_host(200, Some(ID), "8", "");
    let report = fixture.report();
    assert_eq!(
        report["runtimeHost"],
        json!({
            "correlation": "env_match_unverified", "envTransactionIdMatches": "true",
            "envRevision": 8, "matchesDrain": "false",
        })
    );
    assert_eq!(
        report["scenario"]["hostEvidence"],
        json!({
            "childProcessCount": 0, "browserChildPresent": false,
        })
    );
    assert_eq!(report["scenarioConsistentWithHost"], "true");

    fixture.fake_host(200, None, "invalid", "201");
    let child = fixture.proc_root.join("201");
    fs::create_dir_all(&child).unwrap();
    fs::write(child.join("environ"), "").unwrap();
    fs::write(child.join("comm"), "sleep\n").unwrap();
    let report = fixture.report();
    assert_eq!(report["scenarioConsistentWithHost"], "true");
    assert_eq!(report["runtimeHost"]["matchesDrain"], "unknown");
    fs::write(child.join("comm"), "chrome\n").unwrap();
    let report = fixture.report();
    assert_eq!(
        report["scenario"]["hostEvidence"],
        json!({
            "childProcessCount": 1, "browserChildPresent": true,
        })
    );
    assert_eq!(report["scenarioConsistentWithHost"], "false");

    fixture.fake_host(202, Some(ID), "13", "");
    assert_eq!(fixture.report()["runtimeHost"]["correlation"], "ambiguous");
}

#[test]
fn preflight_supports_umask_022() {
    let fixture = Fixture::new();
    fs::write(fixture.proc_root.join("self/status"), "Umask:\t0022\n").unwrap();
    let before = snapshot(&fixture.root);
    let output = fixture.command(Some("cold-local"), 0o022);
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(snapshot(&fixture.root), before);
    let report = read_report(output);
    assert_eq!(report["umask"], "0022");
    assert!(report["firstRefusal"].is_null());
}

#[test]
fn preflight_names_namespace_scope_and_profile_refusals() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let fixture = Fixture::new();
    let namespace = fixture.epochs();
    fs::set_permissions(&namespace, fs::Permissions::from_mode(0o755)).unwrap();
    refusal(&fixture.report(), "namespace_owner_mode", "dispatch", false);
    fs::set_permissions(&namespace, fs::Permissions::from_mode(0o700)).unwrap();

    let scope = namespace.join("c".repeat(64));
    symlink(fixture.root.join("missing-scope"), &scope).unwrap();
    refusal(&fixture.report(), "scope_lock", "dispatch", true);
    fs::remove_file(&scope).unwrap();

    let config = fixture.root.join(".agent-browser/config.json");
    let alias = fixture.root.join("profile-alias");
    let target = fixture
        .root
        .join(OsStr::from_bytes(b"non-utf8-profile-\xff"));
    fs::create_dir(&target).unwrap();
    symlink(&target, &alias).unwrap();
    fs::write(
        &config,
        serde_json::to_vec(&json!({
            "runtimeProfiles": { (PROFILE): { "userDataDir": alias.display().to_string() } }
        }))
        .unwrap(),
    )
    .unwrap();
    refusal(&fixture.report(), "profile_key", "scoped_launch", true);
}

#[test]
fn preflight_repeats_discovered_scopes_in_registry_order() {
    let fixture = Fixture::new();
    let namespace = fixture.epochs();
    for name in ["b".repeat(64), "a".repeat(64)] {
        let scope = namespace.join(name);
        fs::create_dir(&scope).unwrap();
        fs::set_permissions(&scope, fs::Permissions::from_mode(0o700)).unwrap();
        let lock = scope.join(".scope.lock");
        fs::write(&lock, "").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let report = fixture.report();
    assert!(report["firstRefusal"].is_null(), "{report}");
    let scopes = checks(&report)
        .iter()
        .filter(|entry| entry["stage"] == "dispatch" && entry["step"] == "record_active")
        .map(|entry| entry["scopeIndex"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(scopes, vec![0, 1]);
    assert!(checks(&report)
        .iter()
        .any(|entry| entry["step"] == "launch_fence" && entry["verdict"] == "pass"));
}

#[test]
fn preflight_reports_unreadable_proc_evidence_without_claiming_a_host() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.proc_root.join("200/environ")).unwrap();
    assert_eq!(fixture.report()["runtimeHost"]["correlation"], "unknown");
}

#[test]
fn preflight_preserves_the_live_managed_binding_code() {
    let fixture = Fixture::new();
    let profiles = fixture.root.join(".agent-browser/runtime-profiles");
    fs::create_dir_all(&profiles).unwrap();
    fs::write(profiles.join(PROFILE), "not a directory").unwrap();
    refusal(
        &fixture.report(),
        "managed_profile_parent_identity",
        "scoped_launch",
        true,
    );
}
