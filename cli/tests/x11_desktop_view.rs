#![cfg(unix)]

#[test]
fn x11_desktop_view_help_documents_explicit_display_and_authority() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_agent-browser"))
        .env_clear()
        .env("HOME", std::env::var_os("HOME").unwrap())
        .args(["desktop", "view", "--help"])
        .output()
        .unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(
        output.status.success() && help.contains("--display") && help.contains("--xauthority"),
        "expected desktop-view help, got {help:?}, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
