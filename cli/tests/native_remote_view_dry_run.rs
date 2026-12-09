#![cfg(target_os = "linux")]

use serde_json::json;
use sha2::{Digest, Sha256};
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn native_open_dry_run_is_read_only_from_the_cli() {
    let root =
        Fixture(std::env::temp_dir().join(format!("native-dry-run-{}", uuid::Uuid::new_v4())));
    fs::create_dir(&root.0).unwrap();
    let artifact = root.0.join("artifact");
    fs::create_dir(&artifact).unwrap();
    let manifest = artifact.join("manifest.json");
    let executable = b"fake chromiumQ executable";
    let smoke = br#"{"success":true,"checks":{"navigatorWebdriver":"false"}}"#;
    fs::write(artifact.join("chrome"), executable).unwrap();
    fs::write(artifact.join("smoke.json"), smoke).unwrap();
    let sha = hex::encode(Sha256::digest(executable));
    fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "schema": "chromiumQ.artifact.v1",
            "platform": "linux",
            "artifactName": "linux-fixture",
            "executable": {"relativePath": "chrome", "sha256": sha},
            "smoke": {"relativePath": "smoke.json", "sha256": hex::encode(Sha256::digest(smoke))}
        }))
        .unwrap(),
    )
    .unwrap();

    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let mut cli = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
    cli.current_dir(&root.0)
        .env_clear()
        .env("AGENT_BROWSER_STEALTHCDP_CHROMIUM_MANIFEST_PATH", manifest)
        .env(
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
            format!("http://{}", provider.local_addr().unwrap()),
        )
        .env("AGENT_BROWSER_REMOTE_VIEW_POOL", "ab01-dev")
        .env("AGENT_BROWSER_SOCKET_DIR", root.0.join("sockets"))
        .args([
            "--json",
            "remote-view",
            "open",
            "https://example.test/",
            "--browser-build",
            "stealthcdp_chromium",
            "--session-name",
            "fixture-only",
            "--dry-run",
        ]);
    for name in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "TMPDIR",
    ] {
        let directory = root.0.join(name);
        fs::create_dir(&directory).unwrap();
        cli.env(name, directory);
    }
    let fixture_bus = format!("unix:path={}/fixture-bus", root.0.display());
    let output = cli
        .env("DBUS_SESSION_BUS_ADDRESS", &fixture_bus)
        .env("DBUS_SYSTEM_BUS_ADDRESS", &fixture_bus)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let plan = &response["data"];
    assert_eq!(plan["status"], "planned");
    assert_eq!(plan["pool"], "ab01-dev");
    assert_eq!(plan["sessionName"], "fixture-only");
    assert_eq!(
        plan["desktopAssignment"]["state"],
        "pending_provider_acquire"
    );
    assert_eq!(plan["browserBuildProof"]["executableSha256"], sha);
    assert_eq!(
        provider.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert!(!root.0.join("sockets").exists());
    for name in [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "TMPDIR",
    ] {
        assert!(
            root.0.join(name).read_dir().unwrap().next().is_none(),
            "{name} was written"
        );
    }
}
