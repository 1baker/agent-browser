#![cfg(target_os = "linux")]

use agent_browser_service_model::BrowserProcess;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let home = Self(std::env::temp_dir().join(format!("ab-ending-{}", uuid::Uuid::new_v4())));
        // CLI flag resolution takes the ordinary Service State lock before
        // dispatch. Include that existing lock in the fixture snapshot.
        let service = home.state();
        fs::create_dir_all(service.parent().unwrap()).unwrap();
        fs::write(service.with_file_name("state.json.lock"), []).unwrap();
        home
    }

    fn state(&self) -> PathBuf {
        self.0.join(".agent-browser/service/state.json")
    }

    fn manifest(&self) -> PathBuf {
        self.0
            .join(".config/agent-browser/session-supervisors/fixture.json")
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
        command
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .args(["install", "workstation", "--dry-run"]);
        command
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn write_json(path: &Path, value: Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn manifest() -> Value {
    json!({
        "schemaVersion": "agent-browser.session-supervisor.v1",
        "session": "fixture",
        "executablePath": env!("CARGO_BIN_EXE_agent-browser"),
        "executableSha256": "a".repeat(64),
        "streamPort": 39716,
        "provenance": {
            "packageVersion": "fixture",
            "installedAt": "2026-01-01T00:00:00Z",
            "installedBy": "fixture"
        }
    })
}

fn owner(id: &str, profile: &str) -> Value {
    json!({
        "ownerId": id,
        "profileIdentityDigest": profile,
        "state": "ready",
        "ownerGeneration": 1,
        "browserId": id,
        "daemonSessionRoute": "fixture",
        "processInstanceDigest": "b".repeat(64),
        "browserFamily": "chrome",
        "cdpEndpointIdentityDigest": "c".repeat(64),
        "targetSetDigest": "d".repeat(64)
    })
}

fn process_identity(pid: u32, start_token: &str) -> Value {
    json!({ "processIdentity": { "pid": pid, "startToken": start_token } })
}

fn stat_fields(pid: u32) -> Vec<String> {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .unwrap()
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn start_token(pid: u32) -> String {
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    format!("linux:{}:{}", boot.trim(), stat_fields(pid)[19])
}

fn report(command: &mut Command) -> Value {
    let output = command.arg("--json").output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn write_owners(home: &Home, entries: &[(&str, Option<Value>)]) {
    let mut browsers = Map::new();
    let mut owners = Map::new();
    let mut identities = Map::new();
    for (index, (id, identity)) in entries.iter().enumerate() {
        let profile = format!("{:064x}", index + 1);
        let browser = BrowserProcess {
            id: (*id).into(),
            ..BrowserProcess::default()
        };
        browsers.insert((*id).into(), json!(browser));
        owners.insert(profile.clone(), owner(id, &profile));
        if let Some(identity) = identity {
            identities.insert((*id).into(), identity.clone());
        }
    }
    write_json(
        &home.state(),
        json!({
            "browsers": browsers,
            "runtimeOwnerRegistry": {"owners": owners},
            "browserProcessIdentities": identities
        }),
    );
}

#[test]
fn browsers_ending_with_host_dry_run_lists_live_owner() {
    let home = Home::new();
    let process = Process(Command::new("sleep").arg("60").spawn().unwrap());
    let pid = process.0.id();
    // The fixture process is a child of the test runner, not the reporting CLI.
    assert_eq!(stat_fields(pid)[1], std::process::id().to_string());
    write_owners(
        &home,
        &[(
            "session:fixture",
            Some(process_identity(pid, &start_token(pid))),
        )],
    );
    write_json(&home.manifest(), manifest());
    let state_bytes = fs::read(home.state()).unwrap();
    let manifest_bytes = fs::read(home.manifest()).unwrap();

    let result = report(&mut home.command());
    assert_eq!(
        result
            .pointer("/serviceStateMigrationPreview/plan/status")
            .and_then(Value::as_str),
        Some("required"),
        "{}",
        result["serviceStateMigrationPreview"]
    );
    assert_eq!(
        result
            .pointer("/browsersEndingWithHost/browsers/0/browserId")
            .and_then(Value::as_str),
        Some("session:fixture")
    );
    assert_eq!(
        result["browsersEndingWithHost"],
        json!({
            "status": "incomplete",
            "gaps": ["host_unidentified"],
            "browsersWithoutOwner": [],
            "browsers": [{"browserId": "session:fixture", "pid": pid, "observation": "live"}]
        })
    );
    let output = home.command().output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .any(|line| line == "  Browsers expected to close: 1 (session:fixture) (incomplete: host_unidentified)"));
    assert_eq!(fs::read(home.state()).unwrap(), state_bytes);
    assert_eq!(fs::read(home.manifest()).unwrap(), manifest_bytes);
}

#[test]
fn browsers_ending_with_host_excludes_dead_and_replaced_and_reports_unrecorded() {
    let home = Home::new();
    let process = Process(Command::new("sleep").arg("60").spawn().unwrap());
    let mut exited = Command::new("true").spawn().unwrap();
    let exited_pid = exited.id();
    assert!(exited.wait().unwrap().success());
    write_json(&home.manifest(), manifest());
    write_owners(
        &home,
        &[
            (
                "session:missing",
                Some(process_identity(exited_pid, "fixture-exited")),
            ),
            (
                "session:replaced",
                Some(process_identity(process.0.id(), "fixture-replaced")),
            ),
            ("session:unrecorded", None),
        ],
    );

    assert_eq!(
        report(&mut home.command())["browsersEndingWithHost"],
        json!({
            "status": "incomplete",
            "gaps": ["host_unidentified", "owner_unproven"],
            "browsersWithoutOwner": [],
            "browsers": [{
                "browserId": "session:unrecorded",
                "pid": null,
                "observation": "unknown",
                "reason": "identity_unrecorded"
            }]
        })
    );
}

fn assert_empty_prediction(result: &Value, status: &str, reason: &str) {
    assert_eq!(
        result["browsersEndingWithHost"],
        json!({"status": status, "reason": reason, "browsers": []})
    );
    assert_eq!(result["success"], true);
    assert_eq!(result["ready"], false);
    assert_eq!(
        result["nextAction"],
        "workstation substrate provisioning is required before service activation"
    );
}

#[test]
fn browsers_ending_with_host_reports_applicability_and_missing_state() {
    let home = Home::new();
    assert_empty_prediction(
        &report(&mut home.command()),
        "not_applicable",
        "no_supervised_lanes",
    );
    write_json(&home.manifest(), manifest());
    assert_eq!(
        report(&mut home.command())["browsersEndingWithHost"],
        json!({"status": "incomplete", "browsers": [], "browsersWithoutOwner": [], "gaps": ["host_unidentified"]})
    );
    assert_empty_prediction(
        &report(
            home.command()
                .env("AGENT_BROWSER_WORKSTATION_ROOT", &home.0),
        ),
        "not_applicable",
        "isolated_root",
    );
    assert!(!home.state().exists());
}

#[test]
fn browsers_ending_with_host_reports_unavailable_inputs_without_blocking() {
    let home = Home::new();
    write_json(&home.manifest(), manifest());
    fs::create_dir_all(home.state().parent().unwrap()).unwrap();
    fs::write(home.state(), b"{ invalid").unwrap();
    assert_empty_prediction(&report(&mut home.command()), "unavailable", "state_invalid");
    assert_eq!(fs::read(home.state()).unwrap(), b"{ invalid");

    fs::remove_file(home.state()).unwrap();
    fs::create_dir(home.state()).unwrap();
    assert_empty_prediction(
        &report(&mut home.command()),
        "unavailable",
        "state_unreadable",
    );

    fs::write(home.manifest(), b"{ bad manifest").unwrap();
    assert_empty_prediction(
        &report(&mut home.command()),
        "unavailable",
        "supervisor_manifests_unreadable",
    );
    assert_eq!(fs::read(home.manifest()).unwrap(), b"{ bad manifest");

    let manifests = home.manifest();
    let directory = manifests.parent().unwrap();
    fs::remove_dir_all(directory).unwrap();
    fs::write(directory, b"not a directory").unwrap();
    assert_empty_prediction(
        &report(&mut home.command()),
        "unavailable",
        "supervisor_manifests_unreadable",
    );
}

#[test]
fn browsers_ending_with_host_lists_live_launch_without_owner() {
    let home = Home::new();
    write_json(&home.manifest(), manifest());
    let child = Process(Command::new("sleep").arg("60").spawn().unwrap());
    let pid = child.0.id();
    write_browser_launch(&home, pid, &start_token(pid));

    let result = report(&mut home.command());
    assert_eq!(
        result
            .pointer("/browsersEndingWithHost/browsersWithoutOwner/0/pid")
            .and_then(Value::as_u64),
        Some(u64::from(pid))
    );
    let prediction = &result["browsersEndingWithHost"];
    assert_eq!(prediction["status"], "incomplete");
    assert_eq!(
        prediction["gaps"],
        json!(["holder_unproven", "host_unidentified"])
    );
    assert_eq!(prediction["browsers"], json!([]));
    assert_eq!(
        prediction["browsersWithoutOwner"],
        json!([{
            "pid": pid, "hostChild": false, "expectedOutcome": "unknown", "reason": "holder_unproven"
        }])
    );
}

fn write_browser_launch(home: &Home, pid: u32, token: &str) {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(token.as_bytes());
    let path = home
        .state()
        .parent()
        .unwrap()
        .join("browser-launches")
        .join(format!("{pid}-{digest:x}.json"));
    write_json(
        &path,
        json!({
            "identity": {"pid": pid, "startToken": token},
            "display": null,
            "profileDirectory": home.0.join("fixture-profile"),
            "disposable": true,
            "createdAt": "2026-01-01T00:00:00Z"
        }),
    );
}

fn write_selected_host(home: &Home, pid: u32, token: &str) -> PathBuf {
    let socket_dir = home.0.join("fixture-sockets");
    write_json(
        &home.0.join(".agent-browser/runtime-host-ingress.json"),
        json!({
            "schemaVersion": "agent-browser.runtime-host-ingress.v1",
            "revision": 1,
            "bootEpoch": start_token(pid).rsplit_once(':').unwrap().0,
            "activeTransactionId": null,
            "selectedBackend": {
                "topology": "single_host",
                "generationId": "fixture-generation",
                "socketDir": socket_dir,
                "binarySha256": "a".repeat(64),
                "hostId": "fixture-host",
                "pid": pid,
                "socketIdentity": "fixture-socket"
            },
            "candidateBackend": null,
            "fallbackBackend": null
        }),
    );
    write_json(
        &socket_dir.join("runtime-host.identity.json"),
        json!({"pid": pid, "startToken": token}),
    );
    socket_dir
}

fn fixture_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(
        root: &Path,
        dir: &Path,
        files: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if entry.file_type().unwrap().is_dir() {
                files.insert(relative, None);
                visit(root, &path, files);
            } else {
                files.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    visit(root, root, &mut files);
    files
}

fn read_only_prediction(home: &Home) -> Value {
    let before = fixture_snapshot(&home.0);
    let output = report(&mut home.command());
    let after = fixture_snapshot(&home.0);
    assert!(
        before.keys().eq(after.keys()),
        "dry-run changed fixture entries: before {:?}, after {:?}",
        before.keys(),
        after.keys()
    );
    for (path, contents) in before {
        assert!(after[&path] == contents, "dry-run modified {path:?}");
    }
    output["browsersEndingWithHost"].clone()
}

#[test]
fn browsers_ending_with_host_reports_lanes_and_unrecorded_children() {
    let home = Home::new();
    write_json(&home.manifest(), manifest());
    let host = Process(Command::new("sleep").arg("60").spawn().unwrap());
    let socket_dir = write_selected_host(&home, host.0.id(), &start_token(host.0.id()));
    fs::write(socket_dir.join("fixture.stream"), b"fixture").unwrap();

    assert_eq!(
        read_only_prediction(&home)["gaps"],
        json!(["lane_unproven"])
    );
    let browser = Process(Command::new("sleep").arg("60").spawn().unwrap());
    let pid = browser.0.id();
    write_owners(
        &home,
        &[(
            "session:fixture",
            Some(process_identity(pid, &start_token(pid))),
        )],
    );
    let proven = read_only_prediction(&home);
    assert_eq!(proven["status"], "reported");
    assert_eq!(proven["browsers"][0]["pid"], pid);
    assert_eq!(proven["browsersWithoutOwner"], json!([]));

    let runner = std::process::id();
    write_selected_host(&home, runner, &start_token(runner));
    assert_eq!(
        read_only_prediction(&home)["gaps"],
        json!(["host_child_unrecorded"])
    );
    write_browser_launch(&home, host.0.id(), &start_token(host.0.id()));
    let prediction = read_only_prediction(&home);
    assert_eq!(prediction["browsersWithoutOwner"][0]["hostChild"], true);
}

#[test]
fn browsers_ending_with_host_reports_unreadable_inputs_and_replaced_host() {
    let home = Home::new();
    write_json(&home.manifest(), manifest());
    let host = Process(Command::new("sleep").arg("60").spawn().unwrap());
    write_selected_host(&home, host.0.id(), "replaced");
    let service = home.state();
    let service = service.parent().unwrap();
    write_json(
        &service.join("browser-launches/bad.json"),
        json!({"invalid": true}),
    );
    fs::write(service.join("runtime.sqlite3"), b"invalid").unwrap();

    let prediction = read_only_prediction(&home);
    assert_eq!(prediction["status"], "incomplete");
    assert_eq!(
        prediction["gaps"],
        json!([
            "host_unidentified",
            "launch_records_unreadable",
            "session_store_unreadable"
        ])
    );
}

fn session_store_fixture(
    home: &Home,
    pid: u32,
    token: Option<&str>,
    wal: bool,
) -> rusqlite::Connection {
    use agent_browser_service_model::{
        BrowserSessionState, ManagedBrowserInstance, BROWSER_SESSION_STATE_SCHEMA_V1,
    };

    let service_file = home.state();
    let service = service_file.parent().unwrap();
    fs::create_dir_all(service).unwrap();
    let db = rusqlite::Connection::open(service.join("runtime.sqlite3")).unwrap();
    if wal {
        db.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
    }
    db.execute_batch(
        "CREATE TABLE state_documents (kind TEXT PRIMARY KEY, schema_version TEXT NOT NULL, json TEXT NOT NULL);
         PRAGMA user_version=2;",
    ).unwrap();
    let id = "browser:fixture";
    let mut state = BrowserSessionState::default();
    state.browsers.insert(
        id.into(),
        ManagedBrowserInstance {
            id: id.into(),
            profile_id: "profile-a".into(),
            pid,
            cdp_endpoint: "http://127.0.0.1:9222".into(),
            desktop: None,
            active_session_ids: vec![],
        },
    );
    db.execute(
        "INSERT INTO state_documents VALUES (?1, ?2, ?3)",
        (
            "browser_session_state",
            BROWSER_SESSION_STATE_SCHEMA_V1,
            serde_json::to_string(&state).unwrap(),
        ),
    )
    .unwrap();
    if let Some(token) = token {
        let contract: Value = serde_json::from_str(include_str!(
            "../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let intent_id = uuid::Uuid::new_v4().to_string();
        let ledger = json!({"records": {
            &intent_id: {
                "schemaVersion": 1,
                "intent": {"intentId": intent_id, "profileId": "profile-a", "assignment": contract["assignment"]},
                "observedBrowserId": id, "observedPid": pid,
                "observedProcessIdentity": {
                    "pid": pid, "startToken": token, "executablePath": "/usr/bin/sleep"
                },
                "published": true
            }
        }});
        db.execute(
            "INSERT INTO state_documents VALUES (?1, ?2, ?3)",
            (
                "browser_launch_custody",
                "agent-browser.browser-launch-custody.v1",
                ledger.to_string(),
            ),
        )
        .unwrap();
    }
    db
}

#[test]
fn browsers_ending_with_host_requires_current_session_custody_and_no_profile_holder() {
    for wal in [false, true] {
        let home = Home::new();
        write_json(&home.manifest(), manifest());
        let process = Process(Command::new("sleep").arg("60").spawn().unwrap());
        let pid = process.0.id();
        let token = start_token(pid);
        write_browser_launch(&home, pid, &token);
        let db = session_store_fixture(&home, pid, Some(&token), wal);
        let path = home.state().with_file_name("runtime.sqlite3");
        assert_eq!(path.with_extension("sqlite3-wal").exists(), wal);
        assert_eq!(path.with_extension("sqlite3-shm").exists(), wal);

        let prediction = read_only_prediction(&home);
        assert_eq!(prediction["browsers"], json!([]));
        assert_eq!(
            prediction["browsersWithoutOwner"],
            json!([{
                "pid": pid, "browserId": "browser:fixture", "hostChild": false,
                "expectedOutcome": "kept", "reason": "session_manager_released"
            }])
        );
        assert_eq!(prediction["gaps"], json!(["host_unidentified"]));
        let text = home.command().output().unwrap();
        assert!(text.status.success());
        let text = String::from_utf8(text.stdout).unwrap();
        assert!(text.contains("Browsers expected to close: 0 (incomplete: host_unidentified)"));
        assert!(text.contains(&format!("Browsers without an owner: {pid} (kept)")));
        assert!(!text.contains("127.0.0.1:9222"));

        let profile_state = home
            .0
            .join(".agent-browser/runtime-profiles/fixture/runtime-state.json");
        write_json(
            &profile_state,
            json!({
                "runtimeProfile": "fixture", "userDataDir": "/fixture", "browserPid": pid
            }),
        );
        let prediction = read_only_prediction(&home);
        assert_eq!(
            prediction["browsersWithoutOwner"][0]["expectedOutcome"],
            "unknown"
        );
        assert_eq!(
            prediction["gaps"],
            json!(["holder_unproven", "host_unidentified"])
        );

        fs::write(&profile_state, b"{ invalid").unwrap();
        assert_eq!(
            read_only_prediction(&home)["browsersWithoutOwner"][0]["expectedOutcome"],
            "unknown"
        );
        fs::remove_file(profile_state).unwrap();
        db.execute(
            "DELETE FROM state_documents WHERE kind = 'browser_launch_custody'",
            [],
        )
        .unwrap();
        assert_eq!(
            read_only_prediction(&home)["browsersWithoutOwner"][0]["expectedOutcome"],
            "unknown"
        );

        let launch_dir = home.state().parent().unwrap().join("browser-launches");
        fs::remove_dir_all(launch_dir).unwrap();
        let without_token = read_only_prediction(&home);
        assert_eq!(without_token["browsersWithoutOwner"][0]["pid"], pid);
        assert_eq!(
            without_token["browsersWithoutOwner"][0]["expectedOutcome"],
            "unknown"
        );
    }
}

#[test]
fn browsers_ending_with_host_excludes_replaced_launch_token() {
    let home = Home::new();
    write_json(&home.manifest(), manifest());
    let child = Process(Command::new("sleep").arg("60").spawn().unwrap());
    write_browser_launch(&home, child.0.id(), "replaced");
    assert_eq!(
        read_only_prediction(&home)["browsersWithoutOwner"],
        json!([])
    );
}
