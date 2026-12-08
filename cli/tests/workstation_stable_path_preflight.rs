#![cfg(target_os = "linux")]

use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const BINARY: &str = ".local/bin/agent-browser";
const CURRENT: &str = ".local/lib/agent-browser/current";
const GENERATION: &str = ".local/lib/agent-browser/generations/incumbent";
const UNIT_DIR: &str = ".config/systemd/user";
const DASHBOARD: &str = "agent-browser-dashboard.service";
const DASHBOARD_UNIT: &str = ".config/systemd/user/agent-browser-dashboard.service";
const UNITS: [&str; 6] = [
    "agent-browser-dashboard-backend.service",
    DASHBOARD,
    "agent-browser-runtime-interlock.service",
    "agent-browser-runtime-interlock.timer",
    "agent-browser-guacamole-postgres-backup.service",
    "agent-browser-guacamole-postgres-backup.timer",
];
const REGULAR_BINARY: &[u8] = b"proof for incumbent binary\n";
const INCUMBENT_SHA256: &str = "0ed058c6a314619956e619683779e90037a749074f14693d0657af76394e3b67";
const STABLE_BINARY_TARGET: &str = "../lib/agent-browser/current/bin/agent-browser";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("workstation-preflight-{}", uuid::Uuid::new_v4()));
        let fixture = Self(root);
        for directory in [".local/bin", UNIT_DIR] {
            fs::create_dir_all(fixture.0.join(directory)).unwrap();
        }
        let generation = fixture.0.join(GENERATION);
        fs::create_dir_all(generation.join("bin")).unwrap();
        fs::create_dir_all(generation.join("units")).unwrap();
        fs::write(generation.join("bin/agent-browser"), b"generation binary").unwrap();
        symlink("generations/incumbent", fixture.0.join(CURRENT)).unwrap();
        fs::write(fixture.0.join(BINARY), REGULAR_BINARY).unwrap();
        fs::set_permissions(fixture.0.join(BINARY), fs::Permissions::from_mode(0o751)).unwrap();
        for unit in UNITS {
            fs::write(generation.join("units").join(unit), unit).unwrap();
            let installed = fixture.0.join(UNIT_DIR).join(unit);
            if unit == DASHBOARD {
                fs::write(installed, unit).unwrap();
            } else {
                let relative_target =
                    Path::new("../../../.local/lib/agent-browser/current/units").join(unit);
                symlink(relative_target, installed).unwrap();
            }
        }
        fixture
    }

    fn report(&self, expected: Option<&str>) -> (bool, Value) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
        command
            .env_clear()
            .env("AGENT_BROWSER_WORKSTATION_ROOT", &self.0)
            .args(["install", "doctor", "--preflight", "--json"]);
        if let Some(expected) = expected {
            command.args(["--expected-stable-binary-sha256", expected]);
        }
        let output = command.output().unwrap();
        assert!(output.stderr.is_empty());
        let json: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.success(), json)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn entry<'a>(report: &'a Value, name: &str) -> &'a Value {
    report["data"]["stablePathPreflight"]["paths"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == name)
        .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
enum FileState {
    Directory(u32),
    Link(PathBuf),
    Regular(u32, Vec<u8>),
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, FileState> {
    fn collect(path: &Path, snapshot: &mut BTreeMap<PathBuf, FileState>) {
        let metadata = fs::symlink_metadata(path).unwrap();
        let mode = metadata.permissions().mode();
        let state = if metadata.is_symlink() {
            FileState::Link(fs::read_link(path).unwrap())
        } else if metadata.is_dir() {
            for child in fs::read_dir(path).unwrap() {
                collect(&child.unwrap().path(), snapshot);
            }
            FileState::Directory(mode)
        } else {
            FileState::Regular(mode, fs::read(path).unwrap())
        };
        snapshot.insert(path.to_path_buf(), state);
    }
    let mut result = BTreeMap::new();
    collect(root, &mut result);
    result
}

#[test]
fn stable_path_preflight_classifies_every_path_without_changing_the_fixture() {
    let fixture = Fixture::new();
    let before = snapshot(&fixture.0);

    let (exit_success, report) = fixture.report(Some(&INCUMBENT_SHA256.to_uppercase()));

    assert!(exit_success, "{report}");
    assert_eq!(report["data"]["stablePathPreflight"]["ready"], true);
    assert_eq!(
        report["data"]["stablePathPreflight"]["paths"]
            .as_array()
            .unwrap()
            .len(),
        UNITS.len() + 2,
    );
    let binary = entry(&report, "binary");
    assert_eq!(binary["path"], fixture.0.join(BINARY).to_str().unwrap());
    assert_eq!(binary["status"], "adoptable_regular");
    assert_eq!(binary["sha256"], INCUMBENT_SHA256);
    assert_eq!(entry(&report, "current")["status"], "ok_link");
    for name in UNITS {
        let expected = if name == DASHBOARD {
            "adoptable_regular"
        } else {
            "ok_link"
        };
        assert_eq!(entry(&report, name)["status"], expected, "{name}");
    }

    let mismatched = "0".repeat(64);
    for digest in [None, Some(mismatched.as_str())] {
        let (exit_success, report) = fixture.report(digest);
        assert!(!exit_success, "{report}");
        assert_eq!(report["data"]["stablePathPreflight"]["ready"], false);
        assert_eq!(entry(&report, "binary")["status"], "blocking");
        assert_eq!(entry(&report, "binary")["reason"], "regular_unverified");
    }

    assert_eq!(snapshot(&fixture.0), before);
}

#[test]
fn stable_path_preflight_stays_ready_when_interlock_units_are_absent() {
    let fixture = Fixture::new();
    let interlocks = [
        "agent-browser-runtime-interlock.service",
        "agent-browser-runtime-interlock.timer",
    ];
    for name in interlocks {
        fs::remove_file(fixture.0.join(UNIT_DIR).join(name)).unwrap();
    }
    let before = snapshot(&fixture.0);

    let (exit_success, report) = fixture.report(Some(INCUMBENT_SHA256));

    for name in interlocks {
        assert_eq!(entry(&report, name)["status"], "absent_will_link", "{name}");
    }
    assert!(exit_success, "{report}");
    assert_eq!(report["data"]["stablePathPreflight"]["ready"], true);
    assert_eq!(snapshot(&fixture.0), before);
}

#[test]
fn stable_path_preflight_checks_link_targets_and_rejects_unsupported_layouts() {
    let fixture = Fixture::new();
    let binary = fixture.0.join(BINARY);
    fs::remove_file(&binary).unwrap();
    symlink(STABLE_BINARY_TARGET, &binary).unwrap();
    let (exit_success, report) = fixture.report(None);
    assert!(exit_success, "{report}");
    assert_eq!(entry(&report, "binary")["status"], "ok_link");

    fs::remove_file(fixture.0.join(GENERATION).join("bin/agent-browser")).unwrap();
    let (exit_success, report) = fixture.report(None);
    assert!(!exit_success, "{report}");
    assert_eq!(
        entry(&report, "binary")["reason"],
        "link_target_unavailable"
    );

    fs::remove_file(&binary).unwrap();
    symlink("some-other-binary", &binary).unwrap();
    fs::write(
        fixture.0.join(".local/bin/some-other-binary"),
        REGULAR_BINARY,
    )
    .unwrap();
    fs::write(fixture.0.join(DASHBOARD_UNIT), "locally modified unit").unwrap();
    let timer = fixture
        .0
        .join(UNIT_DIR)
        .join("agent-browser-runtime-interlock.timer");
    fs::remove_file(&timer).unwrap();
    fs::create_dir(&timer).unwrap();
    fs::remove_file(
        fixture
            .0
            .join(UNIT_DIR)
            .join("agent-browser-runtime-interlock.service"),
    )
    .unwrap();
    fs::remove_file(fixture.0.join(CURRENT)).unwrap();
    symlink("../generations/incumbent", fixture.0.join(CURRENT)).unwrap();

    let before = snapshot(&fixture.0);
    let (exit_success, report) = fixture.report(Some(INCUMBENT_SHA256));

    assert!(!exit_success, "{report}");
    for (name, reason) in [
        ("binary", "unexpected_target"),
        (DASHBOARD, "regular_unverified"),
        (
            "agent-browser-runtime-interlock.timer",
            "unsupported_file_type",
        ),
        ("current", "unexpected_target"),
    ] {
        assert_eq!(entry(&report, name)["status"], "blocking", "{name}");
        assert_eq!(entry(&report, name)["reason"], reason, "{name}");
    }
    assert_eq!(
        entry(&report, "agent-browser-runtime-interlock.service")["status"],
        "absent_will_link",
    );
    assert_eq!(snapshot(&fixture.0), before);
}
