use sha2::{Digest, Sha256};
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempSupervisor {
    root: PathBuf,
}

impl TempSupervisor {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-session-supervisor-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }
}

impl Drop for TempSupervisor {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sha256(path: &Path) -> String {
    let bytes = fs::read(path).unwrap();
    format!("{:x}", Sha256::digest(bytes))
}

#[cfg(unix)]
#[test]
fn status_reports_a_ready_named_daemon_without_browser_or_install_effects() {
    use std::os::unix::fs::PermissionsExt;

    let temp = TempSupervisor::new();
    let supervisor_root = temp.root.join("supervisor");
    let manifest_dir = supervisor_root.join("manifests");
    let socket_dir = temp.root.join("sockets");
    fs::create_dir_all(&manifest_dir).unwrap();
    fs::create_dir_all(&socket_dir).unwrap();

    let executable = Path::new(env!("CARGO_BIN_EXE_agent-browser"))
        .canonicalize()
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stream_port = listener.local_addr().unwrap().port();
    let session = "supervisor-contract";
    fs::write(
        socket_dir.join(format!("{session}.stream")),
        stream_port.to_string(),
    )
    .unwrap();
    fs::write(
        manifest_dir.join(format!("{session}.json")),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schemaVersion": "agent-browser.session-supervisor.v1",
            "session": session,
            "executablePath": executable,
            "executableSha256": sha256(&executable),
            "streamPort": stream_port,
            "provenance": {
                "packageVersion": env!("CARGO_PKG_VERSION"),
                "installedAt": "2026-08-11T12:00:00Z",
                "installedBy": "integration-test"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let fake_systemctl = temp.root.join("systemctl");
    fs::write(
        &fake_systemctl,
        "#!/bin/sh\nprintf '%s\\n' 'LoadState=loaded' 'ActiveState=active' 'SubState=running' 'Result=success' 'NRestarts=1' 'MainPID=4242'\n",
    )
    .unwrap();
    fs::set_permissions(&fake_systemctl, fs::Permissions::from_mode(0o700)).unwrap();

    let output = Command::new(&executable)
        .args(["--json", "session", "supervisor", "status", session])
        .env("HOME", &temp.root)
        .env("AGENT_BROWSER_SOCKET_DIR", &socket_dir)
        .env("AGENT_BROWSER_SESSION_SUPERVISOR_ROOT", &supervisor_root)
        .env(
            "AGENT_BROWSER_SESSION_SUPERVISOR_SYSTEMCTL",
            &fake_systemctl,
        )
        .output()
        .unwrap();

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["success"], true);
    assert_eq!(response["data"]["state"], "ready");
    assert_eq!(response["data"]["ready"], true);
    assert_eq!(response["data"]["streamPort"], stream_port);
    assert_eq!(response["data"]["publishedStreamPort"], stream_port);
    assert_eq!(response["data"]["executableMatches"], true);
    assert_eq!(response["data"]["mainPid"], 4242);
    assert!(!temp.root.join(".agent-browser/runtime-profiles").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn dashboard_service_backend_bootstraps_on_first_attempt() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    struct DashboardProcess(Child);

    impl Drop for DashboardProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let temp = TempSupervisor::new();
    let sockets = temp.root.join("sockets");
    fs::create_dir(&sockets).unwrap();
    let owner = UnixListener::bind(sockets.join("runtime-host.sock")).unwrap();
    owner.set_nonblocking(true).unwrap();
    fs::write(
        sockets.join("runtime-host.version"),
        env!("CARGO_PKG_VERSION"),
    )
    .unwrap();
    // A dashboard update can leave an admitted runtime host running the prior
    // executable at the same package version.
    fs::write(sockets.join("runtime-host.sha256"), "b".repeat(64)).unwrap();
    let token = "a".repeat(64);
    let token_path = sockets.join("runtime-host.token");
    fs::write(&token_path, &token).unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o600)).unwrap();

    let stream = TcpListener::bind("127.0.0.1:0").unwrap();
    stream.set_nonblocking(true).unwrap();
    let port = stream.local_addr().unwrap().port();
    let stderr_path = temp.root.join("dashboard.stderr");
    let stderr = fs::File::create(&stderr_path).unwrap();
    let mut dashboard = DashboardProcess(
        Command::new(env!("CARGO_BIN_EXE_agent-browser"))
            .env_clear()
            .env("HOME", &temp.root)
            .env("XDG_RUNTIME_DIR", &temp.root)
            .env("AGENT_BROWSER_SOCKET_DIR", &sockets)
            .env("AGENT_BROWSER_RUNTIME_HOST", "1")
            .env("AGENT_BROWSER_DASHBOARD_INGRESS", "1")
            .env("AGENT_BROWSER_DASHBOARD_PORT", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap(),
    );

    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let diagnostics = fs::read_to_string(&stderr_path).unwrap();
        assert!(
            !diagnostics.contains("bootstrap attempt")
                && !diagnostics.contains("Failed to initialize dashboard service backend"),
            "{diagnostics}"
        );
        assert!(
            dashboard.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "dashboard failed to request backend startup: {diagnostics}"
        );
        let mut connection = match owner.accept() {
            Ok((connection, _)) => connection,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            Err(error) => panic!("runtime-host fixture accept failed: {error}"),
        };
        connection
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut line = String::new();
        if BufReader::new(&connection).read_line(&mut line).unwrap() == 0 {
            // The production readiness checks probe the socket without sending a command.
            continue;
        }
        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(request["action"], "stream_enable");
        assert_eq!(
            request["_agentBrowserRuntimeLane"],
            "dashboard-service-backend"
        );
        assert_eq!(request["_agentBrowserAuthToken"], token);
        assert!(request["id"].is_string());
        fs::write(
            sockets.join("dashboard-service-backend.stream"),
            port.to_string(),
        )
        .unwrap();
        writeln!(
            connection,
            "{}",
            serde_json::json!({
                "id": request["id"],
                "success": true,
                "data": {"enabled": true, "port": port}
            })
        )
        .unwrap();
        break;
    }

    loop {
        match stream.accept() {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    Instant::now() < deadline,
                    "dashboard did not verify the published stream port"
                );
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("stream fixture accept failed: {error}"),
        }
    }
    let diagnostics = fs::read_to_string(&stderr_path).unwrap();
    assert!(!diagnostics.contains("bootstrap attempt"), "{diagnostics}");
}
