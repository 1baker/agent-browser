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
        fs::create_dir(&home.0).unwrap();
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
            "status": "reported",
            "browsers": [{"browserId": "session:fixture", "pid": pid, "observation": "live"}]
        })
    );
    let output = home.command().output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .any(|line| line == "  Browsers expected to close: 1 (session:fixture)"));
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
            "status": "reported",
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
        json!({"status": "reported", "browsers": []})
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
