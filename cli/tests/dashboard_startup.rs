#![cfg(unix)]

use std::fs;
use std::net::TcpListener;
use std::process::Command;

#[test]
fn dashboard_startup_auth_failure_exits_nonzero() {
    let auth_path =
        std::env::temp_dir().join(format!("dashboard-auth-fixture-{}", uuid::Uuid::new_v4()));
    fs::write(&auth_path, b"not a directory").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("AGENT_BROWSER_ENV_FILE", "")
        .env("AGENT_BROWSER_DASHBOARD", "1")
        .env("AGENT_BROWSER_DASHBOARD_BACKEND_ONLY", "1")
        .env("AGENT_BROWSER_DASHBOARD_PORT", "0")
        .env("AGENT_BROWSER_DASHBOARD_AUTH_DIR", &auth_path)
        .output()
        .unwrap();
    fs::remove_file(auth_path).unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(std::str::from_utf8(&output.stderr)
        .unwrap()
        .contains("unable to initialize auth"));
}

#[test]
fn dashboard_startup_bind_failure_exits_nonzero() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let auth_path =
        std::env::temp_dir().join(format!("dashboard-bind-fixture-{}", uuid::Uuid::new_v4()));
    fs::write(&auth_path, b"not a directory").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("AGENT_BROWSER_ENV_FILE", "")
        .env("AGENT_BROWSER_DASHBOARD", "1")
        .env("AGENT_BROWSER_DASHBOARD_BACKEND_ONLY", "1")
        .env("AGENT_BROWSER_DASHBOARD_PORT", port.to_string())
        .env("AGENT_BROWSER_DASHBOARD_AUTH_DIR", &auth_path)
        .output()
        .unwrap();
    fs::remove_file(auth_path).unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(std::str::from_utf8(&output.stderr)
        .unwrap()
        .contains("unable to bind (address already in use)"));
}
