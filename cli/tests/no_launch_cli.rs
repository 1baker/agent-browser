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
fn viewport_release_cli_uses_only_the_existing_owner_socket() {
    let fixture = Fixture::new();
    let args = [
        "--session",
        "dots-cli",
        "--json",
        "set",
        "viewport-release",
        "exact-target",
    ];
    let absent = fixture.cli(&args).output().unwrap();
    assert!(!absent.status.success());
    let absent: Value = serde_json::from_slice(&absent.stdout).unwrap();
    assert_eq!(absent["error"], "no_launch_session_absent");
    assert!(!fixture.root.join("dots-cli.pid").exists());
    assert!(!fixture.root.join("dots-cli.sock").exists());

    let peer = daemon_fixture(
        &fixture,
        json!({
            "targetId":"exact-target", "deviceMetricsCleared":true
        }),
    );
    let released = fixture.cli(&args).output().unwrap();
    assert!(released.status.success(), "{released:?}");
    let released: Value = serde_json::from_slice(&released.stdout).unwrap();
    assert_eq!(released["data"]["deviceMetricsCleared"], true);
    let request = peer.join().unwrap();
    assert_eq!(request["action"], "viewport_release");
    assert_eq!(request["targetId"], "exact-target");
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

#[cfg(target_os = "linux")]
#[test]
fn adopt_registered_orphan_keeps_browser_pid() {
    check_registered_orphan_adoption(false, false);
}

#[cfg(target_os = "linux")]
#[test]
fn adopt_registered_orphan_under_admission() {
    check_registered_orphan_adoption(true, false);
}

#[test]
fn adopt_with_admission_disabled_keeps_existing_refusal() {
    let fixture = Fixture::new();
    let output = fixture
        .cli(&["--session", "fixture", "--json", "adopt"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .starts_with("runtime_host_admission_required"),
        "{response}"
    );
    assert!(!fixture.root.join("fixture.sock").exists());
    assert!(!fixture.root.join("runtime-host.sock").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn chromiumq_open_or_attach_recovers_missing_session_row() {
    check_registered_orphan_adoption(false, true);
}

#[cfg(target_os = "linux")]
#[test]
fn chromiumq_check_does_not_create_runtime_state() {
    let fixture = Fixture::new();
    let profile = fixture.root.join("profile");
    fs::create_dir(&profile).unwrap();
    let config = fixture.root.join("config.json");
    fs::write(
        &config,
        json!({"runtimeProfiles":{"baker-personal":{"userDataDir":profile}}}).to_string(),
    )
    .unwrap();
    let legacy = fixture
        .cli(&["chromiumq", "--check"])
        .env("AGENT_BROWSER_CONFIG", &config)
        .env("AGENT_BROWSER_REMOTE_VIEW_PROVIDER", "rdp_gateway")
        .output()
        .unwrap();
    assert_eq!(legacy.status.code(), Some(2), "{legacy:?}");
    assert_eq!(
        String::from_utf8_lossy(&legacy.stderr).trim(),
        "chromiumq_remote_view_not_configured"
    );
    let check = || {
        let output = fixture
            .cli(&["chromiumq", "--check"])
            .env("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", "http://127.0.0.1:19443")
            .env("AGENT_BROWSER_REMOTE_VIEW_POOL", "fixture")
            .env(
                "AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE",
                fixture.root.join("deliberately-absent.token"),
            )
            .env("AGENT_BROWSER_CONFIG", &config)
            .env("AGENT_BROWSER_RUNTIME_HOST", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(!fixture.root.join(".agent-browser").exists());
        assert!(!fixture.root.join("runtime-host.sock").exists());
        assert!(!fixture.root.join("chromiumq-entry.sock").exists());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let open = check();
    assert_eq!(open["action"], "open");
    assert_eq!(open["remoteViewConfigured"], true);
    assert_eq!(open["inMemoryProvenance"], "unknown");

    let mut browser = Command::new("/bin/bash")
        .args(["-c", "read -r", "chrome"])
        .arg(format!("--user-data-dir={}", profile.display()))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = browser.id();
    let legacy = check();
    browser.kill().unwrap();
    browser.wait().unwrap();
    assert_eq!(legacy["action"], "legacy_unbound");
    assert_eq!(legacy["reason"], "no owned desktop binding");
    assert_eq!(legacy["pid"], pid);
}

#[cfg(target_os = "linux")]
fn check_registered_orphan_adoption(existing_host: bool, chromiumq_entry: bool) {
    use futures_util::{SinkExt, StreamExt};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    struct FixtureChild(std::process::Child);
    impl Drop for FixtureChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let fixture = Fixture::new();
    let profile = fixture.root.join(if chromiumq_entry {
        ".local/share/agent-browser-dev/profiles/baker-personal/user-data"
    } else {
        "profile"
    });
    fs::create_dir_all(&profile).unwrap();
    let sentinel = profile.join("sentinel");
    fs::write(&sentinel, "retained").unwrap();
    let executable = fixture.root.join("chrome");
    fs::copy("/bin/bash", &executable).unwrap();
    let mut command = Command::new(&executable);
    command
        .args(["-c", "read -r", "chrome"])
        .arg(format!("--user-data-dir={}", profile.display()))
        .stdin(Stdio::piped());
    // A concurrent fork can briefly inherit the copied executable's write
    // descriptor before exec closes it. Retry only that transient spawn error.
    let mut remaining_retries = 50;
    let mut browser = FixtureChild(loop {
        match command.spawn() {
            Ok(child) => break child,
            Err(error)
                if error.kind() == std::io::ErrorKind::ExecutableFileBusy
                    && remaining_retries > 0 =>
            {
                remaining_retries -= 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("could not start the copied browser fixture: {error}"),
        }
    });
    let pid = browser.0.id();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime.block_on(async { TcpListener::bind("127.0.0.1:0").await.unwrap() });
    let address = listener.local_addr().unwrap();
    let endpoint = format!("ws://{address}/devtools/browser/fixture");
    let reported_endpoint = endpoint.clone();
    let wrong_version = Arc::new(AtomicBool::new(false));
    let wrong_endpoint = Arc::new(AtomicBool::new(false));
    let wrong_endpoint_pid = Arc::new(AtomicBool::new(false));
    let unexpected_browser_effect = Arc::new(AtomicBool::new(false));
    let observations = (
        wrong_version.clone(),
        wrong_endpoint.clone(),
        wrong_endpoint_pid.clone(),
        unexpected_browser_effect.clone(),
    );
    runtime.spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        while let Ok((mut socket, _)) = listener.accept().await {
            let reported_endpoint = reported_endpoint.clone();
            let (wrong_version, wrong_endpoint, wrong_endpoint_pid, unexpected_browser_effect) = observations.clone();
            tokio::spawn(async move {
                let mut request = [0; 256];
                let size = socket.peek(&mut request).await.unwrap_or(0);
                if request[..size].starts_with(b"GET /json/version ") {
                    let _ = socket.read(&mut request).await;
                    let body = json!({
                        "Browser": if wrong_version.load(Ordering::Relaxed) {
                            "Chrome/149.0.0.1"
                        } else {
                            "Chrome/158.0.8127.36"
                        },
                        "Protocol-Version": "1.3",
                        "webSocketDebuggerUrl": if wrong_endpoint.load(Ordering::Relaxed) {
                            format!("ws://{address}/devtools/browser/other")
                        } else {
                            reported_endpoint
                        },
                    })
                    .to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    return;
                }
                let Ok(mut ws) = tokio_tungstenite::accept_async(socket).await else {
                    return;
                };
                while let Some(Ok(Message::Text(command))) = ws.next().await {
                    let command: Value = serde_json::from_str(&command).unwrap();
                    let result = match command["method"].as_str().unwrap() {
                        "SystemInfo.getProcessInfo" => {
                            let reported_pid = if wrong_endpoint_pid.load(Ordering::Relaxed) { pid + 1 } else { pid };
                            json!({"processInfo":[{"type":"browser","id":reported_pid}]})
                        }
                        "Browser.close" | "Target.createTarget" | "Target.closeTarget" => {
                            unexpected_browser_effect.store(true, Ordering::Relaxed);
                            json!({})
                        }
                        "Browser.getVersion" => json!({"product":"Chrome/158.0.8127.36","protocolVersion":"1.3"}),
                        "Target.getTargets" => json!({"targetInfos":[{
                            "targetId":"retained-tab","type":"page","title":"Fixture","url":"about:blank","attached":false
                        }]}),
                        "Target.attachToTarget" => json!({"sessionId":"retained-page"}),
                        "Target.getTargetInfo" => json!({"targetInfo":{
                            "targetId":"retained-tab","type":"page","title":"Fixture","url":"about:blank"
                        }}),
                        "Runtime.evaluate" => json!({"result":{"type":"number","value":2}}),
                        _ => json!({}),
                    };
                    let mut reply = json!({"id":command["id"],"result":result});
                    if let Some(session) = command.get("sessionId") {
                        reply["sessionId"] = session.clone();
                    }
                    if ws.send(Message::Text(reply.to_string())).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap();
    let ticks = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap();
    let identity = json!({
        "pid": pid,
        "startToken": format!("linux:{}:{ticks}", boot.trim()),
        "executablePath": executable,
    });
    let state_path = fixture.root.join(".agent-browser/service/state.json");
    fs::create_dir_all(state_path.parent().unwrap()).unwrap();
    let mut state = json!({
        "profiles": {"fixture": {
            "id":"fixture","name":"fixture","userDataDir":profile,"browserBuild":"stealthcdp_chromium"
        }},
        "sessions": {"fixture":{
            "id":"fixture","profileId":"fixture","browserIds":["session:fixture"],"lease":"exclusive",
            "workLeaseId":"fixture-lease","workLeaseRevision":7,"tabIds":["target:retained-tab"]
        }},
        "tabs": {"target:retained-tab":{
            "id":"target:retained-tab","browserId":"session:fixture","targetId":"retained-tab",
            "ownerSessionId":"fixture","sessionId":"fixture","lifecycle":"ready",
            "profileAccess":{
                "schemaVersion":"agent-browser.profile-child-access.v1","parentPolicyRevision":1,
                "accessDecisionId":"existing-fixture-child","subjectId":"service:agent-browser-cli/agent:fixture",
                "identityAssurance":"self-declared","connectionState":"disconnected",
                "permissions":["tab_control_own"]
            }
        }},
        "browsers": {"session:fixture":{
            "id":"session:fixture","profileId":"fixture","pid":pid,"cdpEndpoint":endpoint,
            "health":"reconnecting","activeSessionIds":["fixture"]
        }},
        "browserProcessIdentities": {"session:fixture":{
            "processIdentity":identity,"userDataDir":profile,"runtimeProfile":"fixture"
        }}
    });
    let smoke = br#"{"success":true,"checks":{"navigatorWebdriver":"false"}}"#;
    fs::write(fixture.root.join("smoke.json"), smoke).unwrap();
    fs::write(
        fixture.root.join("manifest.json"),
        json!({
            "schema":"chromiumQ.artifact.v1","artifactName":"chromiumq.fixture","platform":"linux",
            "chromeVersion":"Chromium 158.0.8127.36",
            "executable":{"relativePath":"chrome","sha256":format!("{:x}", Sha256::digest(fs::read(&executable).unwrap()))},
            "smoke":{"relativePath":"smoke.json","sha256":format!("{:x}", Sha256::digest(smoke))}
        })
        .to_string(),
    )
    .unwrap();
    let config = fixture.root.join("config.json");
    fs::write(
        &config,
        json!({"service":{"browserBuildManifests":{"stealthcdp_chromium":{"manifestPath":fixture.root.join("manifest.json")}}}}).to_string(),
    ).unwrap();

    let launch_marker = fixture.root.join("browser-launched");
    let launcher = fixture.root.join("unexpected-launch");
    fs::write(
        &launcher,
        r#"#!/bin/sh
printf launched > "$ADOPT_FIXTURE_LAUNCH_MARKER"
exit 19
"#,
    )
    .unwrap();
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();

    if chromiumq_entry {
        let mut profile_row = state["profiles"]["fixture"].clone();
        profile_row["id"] = json!("baker-personal");
        profile_row["name"] = json!("baker-personal");
        state["profiles"] = json!({"baker-personal":profile_row});
        const SESSION: &str = "chromiumq-4";
        const BROWSER: &str = "session:chromiumq-4";
        let mut remote_browser = state["browsers"]["session:fixture"].take();
        remote_browser["id"] = json!(BROWSER);
        remote_browser["activeSessionIds"] = json!([SESSION]);
        remote_browser["profileId"] = json!("baker-personal");
        remote_browser["host"] = json!("remote_headed");
        remote_browser["displayName"] = json!(":190");
        remote_browser["displayAllocationId"] = json!("fixture-display");
        remote_browser["viewStreams"] = json!([{
            "id":"fixture-view","provider":"rdp_gateway","routeId":"fixture-route",
            "viewportWidth":1280,"viewportHeight":720,"state":"ready"
        }]);
        state["browsers"] = json!({(BROWSER): remote_browser});
        let mut process_identity = state["browserProcessIdentities"]["session:fixture"].take();
        process_identity["runtimeProfile"] = json!("baker-personal");
        state["browserProcessIdentities"] = json!({(BROWSER): process_identity});
        state["sessions"] = json!({});
        state["tabs"] = json!({});
        state["remoteViewRoutes"] = json!({"fixture-route":{
            "id":"fixture-route","provider":"rdp_gateway","browserId":BROWSER,
            "sessionId":SESSION,"displayAllocationId":"fixture-display",
            "externalUrl":"https://viewer.example.test:9443/1","state":"ready"
        }});
        state["displayAllocations"] = json!({"fixture-display":{
            "id":"fixture-display","displayName":":190","ownerSessionId":SESSION,
            "ownerBrowserId":BROWSER,"profileId":"baker-personal",
            "browserBuild":"stealthcdp_chromium","host":"remote_headed",
            "routeIds":["fixture-route"],"state":"ready"
        }});
        fs::write(
            profile.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/fixture\n", address.port()),
        )
        .unwrap();
        let configured_cli = |args: &[&str]| {
            let mut command = fixture.cli(args);
            command
                .env("AGENT_BROWSER_RUNTIME_HOST", "1")
                .env("AGENT_BROWSER_CONFIG", &config)
                .env(
                    "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
                    format!("http://{address}"),
                )
                .env("AGENT_BROWSER_REMOTE_VIEW_POOL", "fixture")
                .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "3000")
                .env(
                    "AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN",
                    "https://viewer.example.test:9443",
                )
                .env("AGENT_BROWSER_EXECUTABLE_PATH", &launcher)
                .env("ADOPT_FIXTURE_LAUNCH_MARKER", &launch_marker);
            command
        };
        let call = || configured_cli(&["chromiumq", "--json"]).output().unwrap();
        let help = fixture.cli(&["chromiumq", "--help"]).output().unwrap();
        assert!(help.status.success());
        assert!(String::from_utf8_lossy(&help.stdout).contains("3 attached"));
        let missing = call();
        assert_eq!(missing.status.code(), Some(2), "{missing:?}");
        assert!(
            String::from_utf8_lossy(&missing.stdout)
                .contains("runtimeProfiles.baker-personal.userDataDir"),
            "{missing:?}"
        );
        let mut settings: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
        settings["runtimeProfiles"]["baker-personal"]["userDataDir"] =
            json!("~/.local/share/agent-browser-dev/profiles/baker-personal/user-data");
        fs::write(&config, settings.to_string()).unwrap();
        let mut unregistered = state.clone();
        unregistered["browserProcessIdentities"] = json!({});
        unregistered["browsers"] = json!({});
        fs::write(&state_path, unregistered.to_string()).unwrap();
        let refused = call();
        assert_eq!(refused.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&refused.stdout)
                .contains("chromiumq_unregistered_live_browser"),
            "{refused:?}"
        );
        fs::write(&state_path, state.to_string()).unwrap();

        let mut stale = state.clone();
        stale["browserProcessIdentities"][BROWSER]["processIdentity"]["startToken"] =
            json!("stale");
        fs::write(&state_path, stale.to_string()).unwrap();
        let refused = call();
        assert_eq!(refused.status.code(), Some(2));
        assert!(
            String::from_utf8_lossy(&refused.stdout)
                .contains("chromiumq_process_identity_mismatch"),
            "{refused:?}"
        );
        assert!(
            serde_json::from_slice::<Value>(&fs::read(&state_path).unwrap()).unwrap()["sessions"]
                .as_object()
                .unwrap()
                .is_empty()
        );
        fs::write(&state_path, state.to_string()).unwrap();

        let (first, second) = std::thread::scope(|scope| {
            let peer = scope.spawn(call);
            (call(), peer.join().unwrap())
        });
        assert_eq!(first.status.code(), Some(3), "{first:?}");
        let first: Value = serde_json::from_slice(&first.stdout).unwrap();
        assert_eq!(second.status.code(), Some(3), "{second:?}");
        let second: Value = serde_json::from_slice(&second.stdout).unwrap();
        assert_eq!(first, second);
        assert_eq!(first["status"], "attached");
        assert_eq!(first["pid"], pid);
        assert_eq!(first["sessionId"], SESSION);
        assert_eq!(first["viewerUrl"], "https://viewer.example.test:9443/1");
        let mut agent = configured_cli(&["mcp", "serve"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(
            agent.stdin.take().unwrap(),
            "{}",
            json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"chromiumq_open_or_attach","arguments":{}}
            })
        )
        .unwrap();
        let agent = agent.wait_with_output().unwrap();
        assert!(agent.status.success(), "{agent:?}");
        let response: Value = serde_json::from_slice(&agent.stdout).unwrap();
        let payload: Value =
            serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["data"], first);
        let recovered: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        assert_eq!(
            recovered["sessions"][SESSION]["browserIds"],
            json!([BROWSER])
        );
        assert_eq!(recovered["browsers"][BROWSER]["pid"], pid);
        assert!(!launch_marker.exists());
        assert!(!unexpected_browser_effect.load(Ordering::Relaxed));
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "retained");

        let assert_close_incomplete = |closed: std::process::Output| {
            let response: Value = serde_json::from_slice(&closed.stdout).unwrap();
            assert!(!closed.status.success(), "{response}");
            let error = response["error"].as_str().unwrap();
            assert!(error.contains("close_incomplete"), "{response}");
            assert!(error.contains(&format!("pid={pid}")), "{response}");
            assert!(PathBuf::from(format!("/proc/{pid}/exe")).exists());
        };
        // The managed CLI, native lane, and stale-daemon fallback must all
        // refuse to claim the browser closed while this exact PID survives.
        assert_close_incomplete(
            configured_cli(&["--session", SESSION, "--json", "close"])
                .output()
                .unwrap(),
        );
        assert_close_incomplete(
            configured_cli(&["--json", "close"])
                .env("AGENT_BROWSER_SESSION", SESSION)
                .output()
                .unwrap(),
        );
        assert_close_incomplete(
            configured_cli(&["--session", SESSION, "--json", "close"])
                .env("AGENT_BROWSER_RUNTIME_HOST", "0")
                .output()
                .unwrap(),
        );
        assert!(!unexpected_browser_effect.load(Ordering::Relaxed));
        // A stale browser registration can be closed once its process has exited.
        browser.0.kill().unwrap();
        browser.0.wait().unwrap();
        let closed = configured_cli(&["--session", SESSION, "--json", "close"])
            .env("AGENT_BROWSER_RUNTIME_HOST", "0")
            .output()
            .unwrap();
        assert!(closed.status.success(), "{closed:?}");
        let response: Value = serde_json::from_slice(&closed.stdout).unwrap();
        assert_eq!(response["data"]["closed"], true);
        return;
    }

    let adopt = || {
        fixture
            .cli(&["--session", "fixture", "--json", "adopt"])
            .env("AGENT_BROWSER_RUNTIME_HOST", "1")
            .env("AGENT_BROWSER_CONFIG", &config)
            .env("AGENT_BROWSER_IDLE_TIMEOUT_MS", "3000")
            .env("AGENT_BROWSER_EXECUTABLE_PATH", &launcher)
            .env("ADOPT_FIXTURE_LAUNCH_MARKER", &launch_marker)
            .output()
            .unwrap()
    };
    let assert_refused = |candidate: &Value, expected: &str| {
        let bytes = candidate.to_string();
        fs::write(&state_path, &bytes).unwrap();
        let output = adopt();
        assert!(!output.status.success());
        let response = String::from_utf8_lossy(&output.stdout);
        assert!(response.contains(expected), "{response}");
        assert_eq!(fs::read_to_string(&state_path).unwrap(), bytes);
        assert!(!fixture.root.join("runtime-host.sock").exists());
        assert!(!launch_marker.exists());
        assert_eq!(fs::read_to_string(&sentinel).unwrap(), "retained");
    };
    // A missing socket alone does not prove that its recorded daemon exited.
    let daemon_identity_path = fixture.root.join("runtime-host.identity.json");
    fs::write(&daemon_identity_path, identity.to_string()).unwrap();
    assert_refused(&state, "runtime_adopt_daemon_present");
    fs::remove_file(&daemon_identity_path).unwrap();

    let mut wrong = state.clone();
    wrong["sessions"]["fixture"]["browserIds"] = json!(["session:fixture", "session:other"]);
    assert_refused(&wrong, "runtime_adopt_browser_ambiguous");
    let mut wrong = state.clone();
    wrong["browserProcessIdentities"]["session:fixture"]["processIdentity"]["startToken"] =
        json!("reused");
    assert_refused(&wrong, "runtime_adopt_process_mismatch");
    let mut wrong = state.clone();
    wrong["browserProcessIdentities"]["session:fixture"]["processIdentity"]["pid"] = json!(pid + 1);
    assert_refused(&wrong, "runtime_adopt_process_mismatch");
    let mut wrong = state.clone();
    let wrong_profile = fixture.root.join("other-profile");
    fs::create_dir(&wrong_profile).unwrap();
    wrong["profiles"]["fixture"]["userDataDir"] = json!(wrong_profile);
    assert_refused(&wrong, "runtime_adopt_profile_mismatch");
    let mut wrong = state.clone();
    wrong["browserProcessIdentities"]["session:fixture"]["processIdentity"]["executablePath"] =
        json!(launcher);
    assert_refused(&wrong, "runtime_adopt_process_mismatch");
    let manifest_path = fixture.root.join("manifest.json");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let mut wrong_manifest: Value = serde_json::from_str(&manifest).unwrap();
    wrong_manifest["executable"] = json!({
        "relativePath":"unexpected-launch",
        "sha256":format!("{:x}", Sha256::digest(fs::read(&launcher).unwrap()))
    });
    fs::write(&manifest_path, wrong_manifest.to_string()).unwrap();
    assert_refused(&state, "runtime_adopt_executable_digest_mismatch");
    fs::write(&manifest_path, manifest).unwrap();
    for (fault, error) in [
        (&wrong_version, "runtime_adopt_endpoint_version_mismatch"),
        (&wrong_endpoint, "runtime_adopt_endpoint_version_mismatch"),
        (
            &wrong_endpoint_pid,
            "runtime_adopt_endpoint_process_mismatch",
        ),
    ] {
        fault.store(true, Ordering::Relaxed);
        assert_refused(&state, error);
        fault.store(false, Ordering::Relaxed);
    }

    fs::write(&state_path, state.to_string()).unwrap();
    let eval = || {
        fixture
            .cli(&[
                "--session",
                "fixture",
                "--json",
                "--no-launch",
                "eval",
                "1+1",
            ])
            .env("AGENT_BROWSER_RUNTIME_HOST", "1")
            .output()
            .unwrap()
    };
    let host = existing_host.then(|| {
        let token_path = fixture.root.join("runtime-host.token");
        fs::write(&token_path, "fixture-host-token").unwrap();
        fs::set_permissions(token_path, fs::Permissions::from_mode(0o600)).unwrap();
        let child = FixtureChild(
            fixture
                .cli(&[])
                .env("AGENT_BROWSER_RUNTIME_HOST", "1")
                .env("AGENT_BROWSER_RUNTIME_HOST_PROCESS", "1")
                .env("AGENT_BROWSER_DAEMON_AUTH_TOKEN", "fixture-host-token")
                .env("AGENT_BROWSER_SESSION", "unrelated")
                .env("AGENT_BROWSER_CONFIG", &config)
                .env("AGENT_BROWSER_EXECUTABLE_PATH", &launcher)
                .env("ADOPT_FIXTURE_LAUNCH_MARKER", &launch_marker)
                .env("AGENT_BROWSER_SERVICE_RECONCILE_INTERVAL_MS", "0")
                .env("AGENT_BROWSER_SERVICE_MONITOR_INTERVAL_MS", "0")
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while std::os::unix::net::UnixStream::connect(fixture.root.join("runtime-host.sock"))
            .is_err()
        {
            assert!(
                Instant::now() < deadline,
                "fixture runtime host did not start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        child
    });
    if host.is_some() {
        let mut wrong = state.clone();
        wrong["browserProcessIdentities"]["session:fixture"]["processIdentity"]["startToken"] =
            json!("reused");
        let bytes = wrong.to_string();
        fs::write(&state_path, &bytes).unwrap();
        let rejected = adopt();
        assert!(!rejected.status.success());
        let response: Value = serde_json::from_slice(&rejected.stdout).unwrap();
        assert_eq!(response["error"], "runtime_adopt_process_mismatch");
        assert_eq!(fs::read_to_string(&state_path).unwrap(), bytes);
        assert!(!fixture.root.join("fixture.stream").exists());
        let absent = eval();
        assert!(!absent.status.success());
        let response: Value = serde_json::from_slice(&absent.stdout).unwrap();
        assert_eq!(response["error"], "no_launch_session_absent");
        fs::write(&state_path, state.to_string()).unwrap();
    }
    let output = adopt();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let adopted: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(adopted["data"]["browserPid"], pid);
    let eval = eval();
    assert!(
        eval.status.success(),
        "{}",
        String::from_utf8_lossy(&eval.stdout)
    );
    let eval: Value = serde_json::from_slice(&eval.stdout).unwrap();
    assert_eq!(eval["data"]["result"], 2);
    state = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(state["browsers"]["session:fixture"]["pid"], pid);
    assert_eq!(state["browsers"]["session:fixture"]["health"], "ready");
    assert_eq!(state["sessions"]["fixture"]["lease"], "exclusive");
    assert_eq!(state["sessions"]["fixture"]["workLeaseId"], "fixture-lease");
    assert_eq!(state["sessions"]["fixture"]["workLeaseRevision"], 7);
    let second = adopt();
    assert!(!second.status.success());
    assert!(String::from_utf8_lossy(&second.stdout).contains("runtime_adopt_daemon_present"));

    assert!(!launch_marker.exists());
    assert!(!unexpected_browser_effect.load(Ordering::Relaxed));
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "retained");
    if let Some(host) = host {
        assert_eq!(
            fs::read_to_string(fixture.root.join("runtime-host.pid"))
                .unwrap()
                .trim(),
            host.0.id().to_string()
        );
        return;
    }

    // Keep a dead daemon's exact identity record, as after abrupt loss.
    let daemon_identity = fs::read(&daemon_identity_path).unwrap();
    let daemon: Value = serde_json::from_slice(&daemon_identity).unwrap();
    let daemon_pid = daemon["pid"].as_u64().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while fixture.root.join("runtime-host.sock").exists() || daemon_identity_path.exists() {
        assert!(Instant::now() < deadline, "fixture daemon did not exit");
        std::thread::sleep(Duration::from_millis(25));
    }
    fs::write(&daemon_identity_path, daemon_identity).unwrap();
    fs::write(
        fixture.root.join("runtime-host.pid"),
        daemon_pid.to_string(),
    )
    .unwrap();
    let recovered = adopt();
    assert!(
        recovered.status.success(),
        "{}",
        String::from_utf8_lossy(&recovered.stdout)
    );
    let recovered: Value = serde_json::from_slice(&recovered.stdout).unwrap();
    assert_eq!(recovered["data"]["browserPid"], pid);
    assert_eq!(recovered["data"]["sessionName"], "fixture");
    let recovered_state: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
    assert_eq!(
        recovered_state["sessions"]["fixture"],
        state["sessions"]["fixture"]
    );
    assert!(!launch_marker.exists());
    assert!(!unexpected_browser_effect.load(Ordering::Relaxed));
    assert_eq!(fs::read_to_string(sentinel).unwrap(), "retained");
}

#[cfg(target_os = "linux")]
#[test]
fn standalone_forward_recovery_controller_refuses_wrong_reviewed_source() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let tx = "upgrade-controller-fixture";
    let adoption = root.join(".agent-browser/runtime-adoption");
    let ledger = adoption.join("transactions").join(format!("{tx}.json"));
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    let candidate = "fixture-sealed-candidate";
    let binary = b"sealed candidate fixture, distinct from invoking controller";
    let digest = format!("{:x}", Sha256::digest(binary));
    let install = root.join(".local/lib/agent-browser");
    let sealed = install.join("generations").join(candidate).join("bin");
    fs::create_dir_all(&sealed).unwrap();
    fs::write(sealed.join("agent-browser"), binary).unwrap();
    std::os::unix::fs::symlink(format!("generations/{candidate}"), install.join("current"))
        .unwrap();
    let old_digest = "a".repeat(64);
    let seal_digest = "b".repeat(64);
    let census = "c".repeat(64);
    let ledger_bytes = serde_json::to_vec(&json!({
        "schemaVersion": "agent-browser.runtime-adoption.v1",
        "transactionId": tx, "requestedBy": "fixture", "oldGenerationId": "old",
        "candidateGenerationId": candidate, "candidateBinarySha256": digest,
        "candidateSupportManifestSha256": seal_digest, "runtimeCensusDigest": census,
        "runtimeMigrations": [], "runtimeHandoffs": [],
        "runtimeHostConvergence": {
            "schemaVersion": "agent-browser.runtime-host-convergence.v1",
            "deadlineAt": "fixture", "queueTransferPolicy": "drain_then_commit",
            "oldHost": {
                "endpointKey": "runtime-host", "generationId": "old",
                "binarySha256": old_digest, "pid": 4101,
                "processStartToken": "linux:fixture:4101", "socketIdentity": "fixture-old",
                "observationOnly": false,
            },
            "candidateHost": {
                "endpointKey": "runtime-host", "generationId": "old",
                "binarySha256": old_digest, "pid": 4103,
                "processStartToken": "linux:fixture:4103", "socketIdentity": "fixture-historical",
                "observationOnly": true,
            },
            "lanes": [],
        },
        "serviceStateMigration": {
            "schemaVersion": "fixture", "sourceStateSchema": "fixture", "targetStateSchema": "fixture",
            "targetProfileLeaseSchema": "fixture", "status": "committed_no_change",
            "authoritativeStatePath": "fixture", "authoritativeStateExisted": true,
            "committed": true, "rollbackReady": true, "oldReaderCompatible": true,
        },
        "state": "operator_recovery_required", "revision": 20, "checkpoints": [],
        "stopReason": "resume_transaction_acceptance_failed", "terminalResult": "forward_completion_required",
        "forwardAdoptions": [{
            "previousGenerationId": "old", "previousBinarySha256": old_digest,
            "previousSupportManifestSha256": seal_digest,
            "replacementGenerationId": candidate, "replacementBinarySha256": digest,
            "replacementSupportManifestSha256": seal_digest, "revision": 17,
        }],
    })).unwrap();
    fs::write(&ledger, &ledger_bytes).unwrap();
    let drain = adoption.join("admission-drain.json");
    let drain_bytes = serde_json::to_vec(&json!({
        "schemaVersion": "agent-browser.runtime-adoption.v1",
        "transactionId": tx, "candidateGenerationId": candidate,
        "transactionRevision": 20, "recordedAt": "fixture",
    }))
    .unwrap();
    fs::write(&drain, &drain_bytes).unwrap();
    let ingress = root.join("ingress.json");
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let ingress_bytes = serde_json::to_vec(&json!({
        "schemaVersion": "agent-browser.runtime-host-ingress.v1", "revision": 58,
        "bootEpoch": format!("linux:{}", boot.trim()),
        "selectedBackend": {
            "topology": "single_host", "generationId": "old",
            "socketDir": root.join("old-socket"), "binarySha256": old_digest,
            "hostId": "fixture-old", "pid": 4101, "socketIdentity": "fixture-old",
        },
    }))
    .unwrap();
    fs::write(&ingress, &ingress_bytes).unwrap();
    let request = root.join("reviewed-request.json");
    fs::write(
        &request,
        json!({
            "ingressRevision": 58, "sourcePid": 9999, "sourceStartToken": "linux:fixture:4101",
            "probePid": 4102, "probeStartToken": "linux:fixture:4102",
            "lane": "fixture-supervised", "streamPort": 39716,
        })
        .to_string(),
    )
    .unwrap();

    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&request, fs::Permissions::from_mode(0o600)).unwrap();

    let controller = |args: &[&str]| {
        fixture
            .cli(args)
            .env("AGENT_BROWSER_WORKSTATION_ROOT", root)
            .env("AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE", &ingress)
            .output()
            .unwrap()
    };
    let observed = controller(&[
        "install",
        "transactions",
        "inspect",
        "--transaction-id",
        tx,
        "--json",
    ]);
    assert!(
        observed.status.success(),
        "{}",
        String::from_utf8_lossy(&observed.stdout)
    );
    let result = controller(&[
        "install",
        "transactions",
        "resume",
        "--transaction-id",
        tx,
        "--expected-revision",
        "20",
        "--candidate-generation",
        candidate,
        "--census-digest",
        &census,
        "--forward-host-recovery",
        request.to_str().unwrap(),
        "--json",
    ]);
    assert!(!result.status.success());
    let response: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        response["error"],
        "forward_recovery_reviewed_host_identity_mismatch"
    );
    assert_eq!(fs::read(&ledger).unwrap(), ledger_bytes);
    assert_eq!(fs::read(&drain).unwrap(), drain_bytes);
    assert_eq!(fs::read(&ingress).unwrap(), ingress_bytes);
    assert_eq!(
        fs::read_link(install.join("current")).unwrap(),
        PathBuf::from(format!("generations/{candidate}"))
    );
    assert_eq!(fs::read(sealed.join("agent-browser")).unwrap(), binary);
}

#[test]
fn production_install_packet_cli_commands_have_help() {
    let packet =
        include_str!("../../docs/dev/receipts/2074-production-runtime-host-install-packet.md");
    let fixture = Fixture::new();
    let mut commands = std::collections::BTreeSet::new();
    for line in packet.lines() {
        for program in [
            "$selected_binary",
            "$reviewed_binary",
            "$reviewed_controller",
        ] {
            let prefix = format!("\"{program}\" ");
            if let Some(command) = line.trim_start().strip_prefix(&prefix) {
                let path = command
                    .split_whitespace()
                    .take_while(|part| {
                        part.bytes()
                            .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
                            && !part.starts_with('-')
                    })
                    .collect::<Vec<_>>();
                assert!(
                    !path.is_empty(),
                    "packet command without a CLI path: {line}"
                );
                commands.insert(path);
            }
        }
    }
    assert!(commands.contains(&vec!["doctor", "remote-view"]));
    for mut command in commands {
        command.push("--help");
        let output = fixture.cli(&command).output().unwrap();
        assert!(
            output.status.success() && !output.stdout.is_empty(),
            "packet help failed for {command:?}: {}",
            String::from_utf8_lossy(&output.stderr),
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn exited_cold_qualify_dispatch_refuses_a_missing_transaction_without_effects() {
    let fixture = Fixture::new();
    let output = fixture
        .cli(&[
            "install",
            "transactions",
            "resume",
            "--transaction-id",
            "upgrade-00000000-0000-4000-8000-000000000001",
            "--expected-revision",
            "18",
            "--candidate-generation",
            "fixture",
            "--census-digest",
            "none",
            "--exited-cold-recovery",
            "--qualify-only",
            "--json",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["recovery"], "exited_cold");
    assert_eq!(report["result"], "refused");
    assert_eq!(report["checks"][2]["name"], "transaction");
    assert_eq!(report["checks"][2]["status"], "fail");
    assert!(!fixture.root.join(".agent-browser").exists());
    assert!(!fixture.root.join("runtime-host.sock").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn qualify_only_rejects_invalid_dispatch_without_effects() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let request = fixture.root.join("request.json");
    let body = br#"{"ingressRevision":60,"sourcePid":1,"sourceStartToken":"source","probePid":2,"probeStartToken":"probe","lane":"fixture","streamPort":39716}"#;
    fs::write(&request, body).unwrap();
    fs::set_permissions(&request, fs::Permissions::from_mode(0o600)).unwrap();
    let path = request.to_str().unwrap();
    let cases: &[(&[&str], &str, &str)] = &[
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                "--qualify-only",
            ],
            "request",
            "forward_recovery_request_missing",
        ),
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                "--json",
                "--qualify-only",
            ],
            "request",
            "forward_recovery_request_missing",
        ),
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                "--qualify-only",
                path,
            ],
            "request",
            "forward_recovery_request_missing",
        ),
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                path,
                "--qualify-only",
                "--qualify-only",
            ],
            "request",
            "forward_recovery_duplicate_qualify_only",
        ),
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                path,
                "--forward-host-recovery",
                path,
                "--qualify-only",
            ],
            "request",
            "forward_recovery_duplicate_request",
        ),
        (
            &[
                "install",
                "transactions",
                "rollback",
                "--forward-host-recovery",
                path,
                "--qualify-only",
            ],
            "request",
            "forward_recovery_qualify_only_requires_forward_resume",
        ),
        (
            &["install", "transactions", "resume", "--qualify-only"],
            "request",
            "forward_recovery_qualify_only_requires_forward_resume",
        ),
        (
            &[
                "install",
                "transactions",
                "resume",
                "--forward-host-recovery",
                path,
                "--qualify-only",
            ],
            "guard",
            "forward_recovery_guard_invalid",
        ),
    ];
    for (args, name, code) in cases {
        let output = fixture.cli(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["schemaVersion"], 1);
        assert_eq!(report["mode"], "qualify_only");
        assert_eq!(report["result"], "refused");
        let checks = report["checks"].as_array().unwrap();
        let failed = checks
            .iter()
            .filter(|row| row["status"] == "fail")
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 1, "{report}");
        assert_eq!(failed[0]["name"], *name);
        assert_eq!(failed[0]["code"], *code);
        assert!(!fixture.root.join(".agent-browser").exists());
        assert!(!fixture.root.join("runtime-host.sock").exists());
        assert_eq!(fs::read(&request).unwrap(), body);
    }
    use std::os::unix::ffi::OsStrExt;
    let output = fixture
        .cli(&[
            "install",
            "transactions",
            "resume",
            "--forward-host-recovery",
        ])
        .arg(std::ffi::OsStr::from_bytes(b"/tmp/\xff"))
        .arg("--qualify-only")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["checks"][0]["code"],
        "forward_recovery_request_argument_invalid"
    );
    assert!(!fixture.root.join(".agent-browser").exists());
}

#[test]
fn recover_attachment_cli_help_and_missing_store_do_not_start_a_runtime() {
    let fixture = Fixture::new();
    let help = fixture
        .cli(&["recover-attachment", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    assert!(help.contains("recover-attachment [--handoff <id>] --json"));

    let refusal = fixture
        .cli(&["--session", "fixture", "recover-attachment", "--json"])
        .output()
        .unwrap();
    assert_eq!(refusal.status.code(), Some(2));
    let result: Value = serde_json::from_slice(&refusal.stdout).unwrap();
    assert_eq!(result["success"], false);
    assert_eq!(result["error"], "chromiumq_attachment_store_unavailable");
    assert!(!fixture.root.join(".agent-browser").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn reconcile_forward_dry_run_reads_ledger_without_creating_workstation_lock() {
    let fixture = Fixture::new();
    let adoption = fixture.root.join(".agent-browser/runtime-adoption");
    let ledger = adoption.join("transactions/upgrade-reconcile-fixture.json");
    fs::create_dir_all(ledger.parent().unwrap()).unwrap();
    let original = b"{}";
    fs::write(&ledger, original).unwrap();
    let digest = "a".repeat(64);
    let output = fixture
        .cli(&[
            "install",
            "transactions",
            "reconcile-forward",
            "--json",
            "--transaction-id",
            "upgrade-reconcile-fixture",
            "--expected-revision",
            "13",
            "--candidate-generation",
            "fixture",
            "--census-digest",
            &digest,
            "--expect-candidate-pid",
            "4102",
            "--expect-start-token",
            "linux:fixture:4102",
            "--protect-chrome-pid",
            "4103",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        response["error"]
            .as_str()
            .unwrap()
            .starts_with("install_transaction_invalid:"),
        "{response}"
    );
    assert_eq!(fs::read(ledger).unwrap(), original);
    assert!(!fixture.root.join(".agent-browser/convergence").exists());
}

#[test]
fn reconcile_forward_help_lists_recovery_guards() {
    let fixture = Fixture::new();
    let output = fixture
        .cli(&["install", "transactions", "reconcile-forward", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    let usage = help
        .lines()
        .find(|line| line.contains("install transactions reconcile-forward "))
        .expect("reconcile-forward usage is missing");
    for flag in [
        "--expected-revision",
        "--census-digest",
        "--expect-candidate-pid",
        "--expect-start-token",
        "--protect-chrome-pid",
        "--dry-run",
        "--expect-recovery-digest",
    ] {
        assert!(usage.contains(flag), "missing {flag}: {usage}");
    }
}
