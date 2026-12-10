#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const DOTS_ARGS: &[&str] = &[
    "--session",
    "dots-cli",
    "--no-launch",
    "true",
    "batch",
    "--json",
    "--dependent",
    "--bail",
];

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("ab-nl-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        Self { root }
    }

    fn cli(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_agent-browser"));
        command
            .env_clear()
            .env("HOME", &self.root)
            .env("AGENT_BROWSER_SOCKET_DIR", &self.root)
            .env("AGENT_BROWSER_RUNTIME_HOST", "0")
            .env(
                "DBUS_SESSION_BUS_ADDRESS",
                format!("unix:path={}/no-bus", self.root.display()),
            )
            .args(args);
        for namespace in [
            "RUNTIME_DIR",
            "CONFIG_HOME",
            "CACHE_HOME",
            "DATA_HOME",
            "STATE_HOME",
        ] {
            let path = self.root.join(namespace);
            fs::create_dir_all(&path).unwrap();
            command.env(format!("XDG_{namespace}"), path);
        }
        command
    }

    fn batch(&self, args: &[&str]) -> (bool, Value) {
        self.batch_with_input(args, r#"[["tab","list","--verbose"]]"#)
    }

    fn batch_with_input(&self, args: &[&str], input: &str) -> (bool, Value) {
        let mut child = self
            .cli(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let response = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {output:?}"));
        (output.status.success(), response)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn daemon_fixture(fixture: &Fixture, data: Value) -> std::thread::JoinHandle<Value> {
    let listener = UnixListener::bind(fixture.root.join("dots-cli.sock")).unwrap();
    fs::write(fixture.root.join("dots-cli.token"), "fixture-token").unwrap();
    fs::write(
        fixture.root.join("dots-cli.version"),
        env!("CARGO_PKG_VERSION"),
    )
    .unwrap();
    let mut digest = Sha256::new();
    std::io::copy(
        &mut fs::File::open(env!("CARGO_BIN_EXE_agent-browser")).unwrap(),
        &mut digest,
    )
    .unwrap();
    fs::write(
        fixture.root.join("dots-cli.sha256"),
        format!("{:x}", digest.finalize()),
    )
    .unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("{error}"),
            };
            stream
                .set_read_timeout(Some(Duration::from_secs(30)))
                .unwrap();
            let mut line = String::new();
            if BufReader::new(&stream).read_line(&mut line).unwrap() == 0 {
                continue; // Readiness probe.
            }
            let request: Value = serde_json::from_str(&line).unwrap();
            let reply = json!({
                "id": request["id"],
                "success": true,
                "data": data,
            });
            writeln!(stream, "{reply}").unwrap();
            return request;
        }
        panic!("fixture received no batch request");
    })
}

#[test]
fn no_launch_dots_batch_returns_existing_session_results() {
    let fixture = Fixture::new();
    let peer = daemon_fixture(
        &fixture,
        json!({
            "results": [{
                "index": 0, "success": true,
                "result": {"tabs": [{"targetId": "fixture-tab"}]}
            }],
            "hadError": false
        }),
    );

    let (success, response) = fixture.batch(DOTS_ARGS);
    assert!(success, "{response}");
    let request = peer.join().unwrap();
    assert_eq!(request["_agentBrowserAuthToken"], "fixture-token");
    assert_eq!(request["action"], "dependent_batch");
    assert_eq!(request["noLaunch"], true);
    assert_eq!(request["commands"][0]["action"], "tab_list");
    assert_eq!(request["commands"][0]["verbose"], true);
    assert_eq!(
        response["data"]["results"][0]["result"]["tabs"][0]["targetId"],
        "fixture-tab"
    );
}

#[test]
fn no_launch_dots_batch_reports_absent_endpoint() {
    let fixture = Fixture::new();
    let (success, response) = fixture.batch(DOTS_ARGS);
    assert!(!success);
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .contains("no_launch_session_absent"),
        "{response}"
    );
    assert!(!fixture.root.join("dots-cli.token").exists());
    assert!(!fixture.root.join("dots-cli.pid").exists());
}

#[test]
fn no_launch_keeps_unknown_global_flags_rejected() {
    let fixture = Fixture::new();
    for index in [0, 5] {
        let mut args = DOTS_ARGS.to_vec();
        args.insert(index, "--unknown-fixture-flag");
        let output = fixture.cli(&args).output().unwrap();
        assert!(!output.status.success());
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["type"], "unknown_command");
        assert!(response["error"]
            .as_str()
            .unwrap()
            .contains("--unknown-fixture-flag"));
    }
}

#[test]
fn no_launch_page_actions_refuse_absent_endpoints_without_spawning() {
    let fixture = Fixture::new();
    for action in [
        &["eval", "1+1"][..],
        &["click", "@e1"],
        &["type", "@e1", "fixture"],
    ] {
        let mut args = vec!["--json", "--session", "dots-cli", "--no-launch"];
        args.extend_from_slice(action);
        let output = fixture.cli(&args).output().unwrap();
        assert!(!output.status.success());
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["error"], "no_launch_session_absent", "{response}");
        for artifact in ["dots-cli.token", "dots-cli.pid", "dots-cli.sock"] {
            assert!(!fixture.root.join(artifact).exists(), "{artifact}");
        }
    }
}

#[test]
fn no_launch_cli_submits_one_preflight_batch_for_page_actions() {
    let fixture = Fixture::new();
    let peer = daemon_fixture(
        &fixture,
        json!({
            "results": [
                {"index": 0, "success": true, "result": {"result": 2}},
                {"index": 1, "success": true, "result": {"clicked": "#button"}},
                {"index": 2, "success": true, "result": {"typed": "x"}}
            ],
            "hadError": false
        }),
    );
    let args: Vec<_> = DOTS_ARGS
        .iter()
        .copied()
        .filter(|arg| *arg != "--dependent")
        .collect();
    let (success, response) = fixture.batch_with_input(
        &args,
        r##"[["--tab","fixture-tab","eval","1+1"],["click","#button"],["type","#box","x"]]"##,
    );
    assert!(success, "{response}");
    assert_eq!(response[0]["result"]["result"], 2, "{response}");
    let request = peer.join().unwrap();
    assert_eq!(request["action"], "dependent_batch");
    assert_eq!(request["noLaunch"], true);
    assert_eq!(request["commands"][0]["action"], "evaluate");
    assert_eq!(request["commands"][0]["targetId"], "fixture-tab");
    assert_eq!(request["commands"][1]["action"], "click");
    assert_eq!(request["commands"][2]["action"], "type");
    assert!(!fixture.root.join("dots-cli.pid").exists());
}

#[test]
fn no_launch_cli_refuses_mixed_batch_before_connecting() {
    let fixture = Fixture::new();
    let (success, response) =
        fixture.batch_with_input(DOTS_ARGS, r#"[["eval","1+1"],["tab","new"]]"#);
    assert!(!success);
    assert_eq!(response["error"], "no_launch_action_refused", "{response}");
    assert!(!fixture.root.join("dots-cli.sock").exists());
}
