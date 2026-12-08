use std::fs;
use std::path::Path;

/// Ensure `packages/dashboard/out/` exists so `rust-embed` does not fail during
/// Rust-only development builds where the dashboard has not been built. The
/// placeholder is written only when the directory is completely absent.
fn ensure_dashboard_dir() {
    let dashboard_out = Path::new("../packages/dashboard/out");
    println!("cargo:rerun-if-changed=../packages/dashboard/out");
    if !dashboard_out.join("index.html").exists() {
        let _ = fs::create_dir_all(dashboard_out);
        let _ = fs::write(
            dashboard_out.join("index.html"),
            "<!DOCTYPE html><html><body><p>Dashboard not built. Run: cd packages/dashboard &amp;&amp; pnpm build</p></body></html>\n",
        );
    }
}

// #1846: candidate-to-main changed only the #70 diagnostics on the inspected
// guard paths. Retain the stamp only for the reviewed predicate sources.
// Build provenance records the actual head separately.
const PREFLIGHT_PARITY_INPUTS: &[(&str, &str)] = &[
    (
        "cli/src/main.rs",
        "1c662ab12ebffd56e1196d8a0e2d50481fc96d90",
    ),
    (
        "cli/src/flags.rs",
        "d6cb16c4ffebde7184116c460c79837d88e07623",
    ),
    (
        "cli/src/workstation_install.rs",
        "93068832b67016420d8e35792fbb0ee8ed05c0a5",
    ),
    (
        "cli/src/workstation_install/transaction_preflight.rs",
        "ba43cfa1063280a373ce77f3b8b88371c8793169",
    ),
    (
        "cli/src/runtime_adoption.rs",
        "c236d924fc0d7d9506468a0bebb26f946bf11a1e",
    ),
    (
        "cli/src/runtime_profile.rs",
        "3646103252d777eb9bcc2248d6475ca37a8bba46",
    ),
    (
        "cli/src/native/runtime_lifecycle.rs",
        "ea85efaf6b15131f957d571c2c868e2a04df4353",
    ),
    (
        "cli/src/native/browser.rs",
        "375e23103d791d1bd21cd2ea6646927afd8d0bcf",
    ),
    (
        "cli/src/native/actions.rs",
        "fcf062e1c9605157ff937f261a6701e9a505ce0f",
    ),
    (
        "cli/src/native/action_runtime/runtime/launch.rs",
        "02b3efa7a0ebe6cc1fa8cd2b22d11080a3f5fded",
    ),
    (
        "cli/src/native/action_runtime/runtime/daemon.rs",
        "1ecdc9c28f6573d45cdaa50d1042f9e1bb884174",
    ),
    (
        "cli/src/native/cdp/chrome.rs",
        "35f528b4ee390a7313269bd76b438c96243cc6c5",
    ),
    (
        "cli/src/native/guarded_broker/authority.rs",
        "7dd6cc29c5c29e344ab2d1388c97d94ddc43e6ad",
    ),
    (
        "cli/src/native/guarded_broker/private_receiver.rs",
        "f7b2038f417fb96c0071b82dc3dab0e1b9e70c8f",
    ),
    (
        "cli/src/native/guarded_broker/private_receiver/journal.rs",
        "81f127e79f9bfa2cf57419b6aec67140d1687831",
    ),
    (
        "cli/src/native/guarded_broker/private_receiver/preflight.rs",
        "32edb46848b188e03776825e318f361b190323b1",
    ),
];

fn main() {
    ensure_dashboard_dir();
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=../crates");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir("..")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .map(|text| text.trim().to_string())
    };
    // A source archive may be unpacked inside an unrelated Git checkout.
    if git(&["rev-parse", "--show-prefix"]).as_deref() != Some("") {
        println!("cargo:rustc-env=AGENT_BROWSER_BUILD_SOURCE_TREE_STATE=unknown");
        return;
    }
    if let Some(revision) = git(&["rev-parse", "HEAD"])
        .filter(|value| value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        println!("cargo:rustc-env=AGENT_BROWSER_BUILD_SOURCE_REVISION={revision}");
    }
    let tree = git(&["status", "--porcelain"])
        .map(|status| if status.is_empty() { "clean" } else { "dirty" })
        .unwrap_or("unknown");
    println!("cargo:rustc-env=AGENT_BROWSER_BUILD_SOURCE_TREE_STATE={tree}");
    if tree == "clean"
        && PREFLIGHT_PARITY_INPUTS
            .iter()
            .all(|(path, expected)| git(&["hash-object", "--", path]).as_deref() == Some(*expected))
    {
        println!("cargo:rustc-env=AGENT_BROWSER_PREFLIGHT_PARITY_BASIS=diff_is_pr70_only");
    }

    let mut paths = vec![
        "HEAD".to_string(),
        "packed-refs".to_string(),
        "index".to_string(),
    ];
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(branch) = reference.strip_prefix("refs/heads/") {
            println!("cargo:rustc-env=AGENT_BROWSER_BUILD_SOURCE_BRANCH={branch}");
        }
        paths.push(reference);
    }
    for path in paths {
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", &path]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
