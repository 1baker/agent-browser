use std::process::Command;

#[test]
fn version_json_reports_embedded_build_provenance() {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("AGENT_BROWSER_ENV_FILE", "")
        .args(["--version", "--json"])
        .output()
        .expect("run version command");
    assert!(output.status.success());
    let version: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("version command must emit JSON");
    assert_eq!(version["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        version["sourceRevision"],
        option_env!("AGENT_BROWSER_BUILD_SOURCE_REVISION").unwrap_or("unknown")
    );
    assert_eq!(
        version["sourceBranch"],
        option_env!("AGENT_BROWSER_BUILD_SOURCE_BRANCH").unwrap_or("unknown")
    );
    let dirty = match option_env!("AGENT_BROWSER_BUILD_SOURCE_TREE_STATE") {
        Some("clean") => serde_json::json!(false),
        Some("dirty") => serde_json::json!(true),
        _ => serde_json::json!("unknown"),
    };
    assert_eq!(version["dirty"], dirty);
}
