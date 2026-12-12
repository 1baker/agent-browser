//! Read-only diagnostics bound to a published isolated installation.
use super::{binary_fingerprint, find_path_command, sha256_bytes};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{fs, path::Path, time::Duration};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Binding {
    schema_version: u32,
    command_path: std::path::PathBuf,
    command_sha256: String,
    dashboard_port: u16,
    #[serde(default)]
    legacy_presentation_required: bool,
}

impl Binding {
    pub(super) fn command_fingerprint(&self, executable: &Value) -> Value {
        let mut result = executable.clone();
        result["path"] = json!(self.command_path);
        result["launcherSha256"] = json!(self.command_sha256);
        result["scope"] = json!("development_selected_generation");
        result
    }

    pub(super) fn presentation_readiness(&self) -> Value {
        select_presentation_readiness(
            crate::native::browser_session_remote_view::remote_view_settings_present(),
            self.legacy_presentation_required,
            || native_provider_readiness(None),
            super::remote_view_privilege_status,
        )
    }

    pub(super) fn dashboard_target(&self) -> (String, String, u16) {
        (
            format!(
                "http://127.0.0.1:{}/api/runtime/manifest",
                self.dashboard_port
            ),
            format!("127.0.0.1:{}", self.dashboard_port),
            self.dashboard_port,
        )
    }
}

/// A manifest is evidence only after its binary, selected pointer and exact
/// launcher bytes match. Missing bindings never fall back to production.
pub(super) fn load_binding(
    executable: &Path,
    namespace: Option<&str>,
) -> Result<Binding, &'static str> {
    load_binding_with_command(executable, namespace, find_path_command)
}

fn load_binding_with_command(
    executable: &Path,
    namespace: Option<&str>,
    lookup: impl Fn(&str) -> Option<std::path::PathBuf>,
) -> Result<Binding, &'static str> {
    let generation = executable
        .parent()
        .and_then(Path::parent)
        .ok_or("development_generation_unavailable")?;
    let root = generation
        .parent()
        .and_then(Path::parent)
        .ok_or("development_install_root_unavailable")?;
    let manifest: Value = serde_json::from_slice(
        &fs::read(generation.join("generation.json"))
            .map_err(|_| "development_manifest_unavailable")?,
    )
    .map_err(|_| "development_manifest_invalid")?;
    if manifest.get("schemaVersion").and_then(Value::as_str)
        != Some("agent-browser.development-runtime.v1")
        || manifest.get("environment").and_then(Value::as_str) != Some("development")
        || manifest.get("namespace").and_then(Value::as_str) != namespace
        || manifest.get("generationId").and_then(Value::as_str)
            != generation.file_name().and_then(|n| n.to_str())
        || manifest.get("sha256").and_then(Value::as_str).is_none()
        || manifest.get("sha256")
            != binary_fingerprint(Some(executable.to_path_buf())).get("sha256")
        || fs::canonicalize(root.join("current/bin/agent-browser"))
            .ok()
            .as_deref()
            != Some(executable)
    {
        return Err("development_generation_identity_mismatch");
    }
    let binding: Binding = serde_json::from_value(
        manifest
            .get("installDoctor")
            .cloned()
            .ok_or("development_doctor_binding_missing")?,
    )
    .map_err(|_| "development_doctor_binding_invalid")?;
    let launcher =
        fs::read(&binding.command_path).map_err(|_| "development_launcher_unavailable")?;
    let path_command = binding
        .command_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(lookup)
        .and_then(|path| fs::canonicalize(path).ok());
    if binding.schema_version != 1
        || binding.dashboard_port == 0
        || !binding.command_path.is_absolute()
        || sha256_bytes(&launcher) != binding.command_sha256
        || path_command != fs::canonicalize(&binding.command_path).ok()
    {
        return Err("development_launcher_identity_mismatch");
    }
    Ok(binding)
}

/// Select prerequisites for the bound development workflow without borrowing production.
fn select_presentation_readiness(
    native: bool,
    legacy_required: bool,
    native_probe: impl FnOnce() -> Value,
    legacy_probe: impl FnOnce() -> Value,
) -> Value {
    if native {
        native_probe()
    } else if legacy_required {
        legacy_probe()
    } else {
        json!({"mode":"headless_development", "ready":true, "helperRequired":false})
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn issue79_headless_development_does_not_probe_legacy_helper() {
        let status = select_presentation_readiness(
            false,
            false,
            || panic!("native provider not selected"),
            || serde_json::json!({"mode":"legacy", "ready":false}),
        );
        assert_eq!(status["mode"], "headless_development");
        assert_eq!(status["ready"], true);
        assert_eq!(status["helperRequired"], false);
        assert_eq!(
            select_presentation_readiness(
                false,
                true,
                || panic!("native provider not selected"),
                || serde_json::json!({"mode":"legacy"})
            )["mode"],
            "legacy"
        );
        assert_eq!(
            select_presentation_readiness(
                true,
                false,
                || serde_json::json!({"mode":"native_remote_view", "ready":false}),
                || panic!("legacy provider not selected")
            )["ready"],
            false
        );
    }

    fn fixture_inventory_readiness(inventory: &Value) -> Value {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
            "AGENT_BROWSER_REMOTE_VIEW_POOL",
            "AGENT_BROWSER_REMOTE_VIEW_APPLICATION",
            "AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE",
        ]);
        guard.set("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", &origin);
        guard.set("AGENT_BROWSER_REMOTE_VIEW_POOL", "main");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_APPLICATION", "agent-browser");
        guard.remove("AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE");

        let body = inventory.to_string();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = BufReader::new(&mut socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                assert_ne!(request.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut request_body = vec![0; length.unwrap()];
            request.read_exact(&mut request_body).unwrap();
            let envelope: Value = serde_json::from_slice(&request_body).unwrap();
            assert_eq!(envelope["request"]["operation"], "inventory");
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let report = native_provider_readiness(None);
        server.join().unwrap();
        report
    }

    fn fixture_inventory() -> Value {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        fixture["inventory"].clone()
    }

    #[test]
    fn inventory_readiness_error_diagnostic_reports_field_only() {
        let mut inventory = fixture_inventory();
        inventory["desktops"][0]["lifecycle"]["unexpectedField"] =
            json!("fixture-value-must-remain-private");
        let report = fixture_inventory_readiness(&inventory);
        assert_eq!(report["ready"], false);
        assert_eq!(report["reason"], "inventory_unavailable_or_invalid");
        assert_eq!(report["decodeField"], "unexpectedField");
        assert!(!report
            .to_string()
            .contains("fixture-value-must-remain-private"));
        assert!(!report.to_string().contains("expected one of"));
    }

    #[test]
    fn native_pool_capacity_excludes_reserved_desktops() {
        let mut inventory = fixture_inventory();
        let capacity = |inventory: &Value| {
            let report = fixture_inventory_readiness(inventory);
            assert_eq!(report["ready"], true, "{report}");
            report["poolCapacity"].clone()
        };
        let reserved = capacity(&inventory);
        assert_eq!(reserved["configuredCapacity"], 2);
        assert_eq!(reserved["policyMaximumReserved"], 2);
        assert_eq!(reserved["reservedAssignments"], 1);
        assert_eq!(reserved["unassignedReadyDesktops"], 0);
        inventory["assignments"][0]["state"] = json!("released");
        let free = capacity(&inventory);
        assert_eq!(free["reservedAssignments"], 0);
        assert_eq!(free["unassignedReadyDesktops"], 1);
    }

    struct Fixture {
        root: std::path::PathBuf,
        binary: std::path::PathBuf,
        command: std::path::PathBuf,
        manifest: Value,
    }

    impl Fixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("development-doctor-{}", uuid::Uuid::new_v4()));
            let generation = root.join("generations/fixture");
            let binary = generation.join("bin/agent-browser");
            fs::create_dir_all(binary.parent().unwrap()).unwrap();
            fs::write(&binary, b"fixture binary; must never execute").unwrap();
            let command = root.join("agent-browser-dev-fixture");
            fs::write(&command, b"fixture launcher; must never execute").unwrap();
            std::os::unix::fs::symlink(&generation, root.join("current")).unwrap();
            let manifest = json!({
                "schemaVersion":"agent-browser.development-runtime.v1",
                "environment":"development", "namespace":"fixture", "generationId":"fixture",
                "sha256":sha256_bytes(&fs::read(&binary).unwrap()),
                "installDoctor": {"schemaVersion":1,"commandPath":command,
                    "commandSha256":sha256_bytes(&fs::read(&command).unwrap()),"dashboardPort":5048}
            });
            let fixture = Self {
                root,
                binary,
                command,
                manifest,
            };
            fixture.save();
            fixture
        }
        fn save(&self) {
            fs::write(
                self.binary
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("generation.json"),
                serde_json::to_vec(&self.manifest).unwrap(),
            )
            .unwrap();
        }
        fn load(&self) -> Result<Binding, &'static str> {
            load_binding_with_command(&self.binary, Some("fixture"), |_| {
                Some(self.command.clone())
            })
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn isolated_doctor_binds_selected_binary_launcher_and_port_without_execution() {
        let fixture = Fixture::new();
        let binding = fixture.load().unwrap();
        assert_eq!(binding.dashboard_target().2, 5048);
        let fingerprint =
            binding.command_fingerprint(&binary_fingerprint(Some(fixture.binary.clone())));
        assert_eq!(fingerprint["path"], json!(fixture.command));
        assert_eq!(fingerprint["sha256"], fixture.manifest["sha256"]);
    }

    #[test]
    fn isolated_doctor_rejects_cross_namespace_and_unselected_binary() {
        let fixture = Fixture::new();
        assert!(
            load_binding_with_command(&fixture.binary, Some("foreign"), |_| Some(
                fixture.command.clone()
            ))
            .is_err()
        );
        fs::remove_file(fixture.root.join("current")).unwrap();
        std::os::unix::fs::symlink(fixture.root.join("other"), fixture.root.join("current"))
            .unwrap();
        assert!(fixture.load().is_err());
    }

    #[test]
    fn isolated_doctor_rejects_launcher_drift_and_missing_path_command() {
        let fixture = Fixture::new();
        assert!(load_binding_with_command(&fixture.binary, Some("fixture"), |_| None).is_err());
        fs::write(&fixture.command, b"unreviewed launcher").unwrap();
        assert!(fixture.load().is_err());
    }

    #[test]
    fn isolated_doctor_rejects_missing_digest_binding_and_invalid_port() {
        let mut fixture = Fixture::new();
        fixture.manifest["sha256"] = Value::Null;
        fixture.save();
        assert!(fixture.load().is_err());
        fixture.manifest["sha256"] = json!(sha256_bytes(&fs::read(&fixture.binary).unwrap()));
        fixture.manifest["installDoctor"]["dashboardPort"] = json!(0);
        fixture.save();
        assert!(fixture.load().is_err());
        fixture
            .manifest
            .as_object_mut()
            .unwrap()
            .remove("installDoctor");
        fixture.save();
        assert!(fixture.load().is_err());
    }
}

/// Probe the selected provider's public, no-effect inventory. This proves
/// configuration admission, not visible pixels, controls or authentication.
pub(super) fn native_provider_readiness(
    settings: Option<&crate::workstation_install::RemoteViewSettings>,
) -> Value {
    let mut decode_field = None;
    let result = (|| {
        use crate::native::remote_view_application_http::RemoteViewApplicationHttp;
        use agent_browser_service_model::{
            RemoteViewApplicationAdapter, RemoteViewApplicationAdapterError,
            RemoteViewApplicationReadinessScope, RemoteViewAssignmentState,
            RemoteViewResourceState,
        };
        let get = |key| match settings {
            Some(settings) => settings.get(key).map(str::to_owned),
            None => std::env::var(key).ok(),
        };
        let origin = get("AGENT_BROWSER_REMOTE_VIEW_ORIGIN").ok_or("origin_missing")?;
        let pool = get("AGENT_BROWSER_REMOTE_VIEW_POOL").ok_or("pool_missing")?;
        let application =
            get("AGENT_BROWSER_REMOTE_VIEW_APPLICATION").unwrap_or_else(|| "agent-browser".into());
        let timeout = Duration::from_secs(5);
        let transport = match settings {
            Some(settings) => RemoteViewApplicationHttp::with_token_file(
                &origin,
                timeout,
                settings
                    .get("AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE")
                    .map(std::ffi::OsStr::new),
            ),
            None => RemoteViewApplicationHttp::new(&origin, timeout),
        }
        .map_err(|_| "origin_invalid")?;
        let mut adapter = RemoteViewApplicationAdapter::new(application, transport)
            .map_err(|_| "application_invalid")?;
        let inventory = adapter.inventory().map_err(|error| {
            if let RemoteViewApplicationAdapterError::InventoryDecodeField(field) = error {
                decode_field = Some(field);
            }
            "inventory_unavailable_or_invalid"
        })?;
        let policy = inventory
            .policy
            .pools
            .get(&pool)
            .ok_or("pool_not_admitted")?;
        let resolved = inventory.pools.iter().find(|entry| entry.name == pool);
        if settings.is_some() && resolved.is_none() {
            return Err("pool_not_resolved");
        }
        let capacity = resolved.map(|entry| {
            let reserved = inventory
                .assignments
                .iter()
                .filter(|assignment| {
                    assignment.pool_id == entry.pool_id
                        && assignment.state != RemoteViewAssignmentState::Released
                })
                .count();
            let unassigned_ready_desktops = inventory
                .desktops
                .iter()
                .filter(|desktop| {
                    entry.desktop_members.contains(&desktop.desktop_id)
                        && desktop.lifecycle.as_ref().is_some_and(|lifecycle| {
                            lifecycle.state == RemoteViewResourceState::Ready
                                && lifecycle.readiness_scope
                                    == RemoteViewApplicationReadinessScope::LiveResource
                                && lifecycle.readiness_error.is_none()
                        })
                        && !inventory.assignments.iter().any(|assignment| {
                            assignment.desktop_id == desktop.desktop_id
                                && !matches!(assignment.state, RemoteViewAssignmentState::Released)
                        })
                })
                .count();
            json!({
                "configuredCapacity": entry.capacity,
                "policyMaximumReserved": policy.maximum_reserved,
                "reservedAssignments": reserved,
                "unassignedReadyDesktops": unassigned_ready_desktops,
            })
        });
        Ok((pool, capacity))
    })();
    match result {
        Ok((pool, capacity)) => {
            json!({"mode":"native_remote_view","ready":true,"helperRequired":false,
            "proofScope":"provider_inventory","pool":pool,"poolCapacity":capacity})
        }
        Err(reason) => {
            let mut report = json!({"mode":"native_remote_view","ready":false,"helperRequired":false,
                "proofScope":"provider_inventory","reason":reason});
            if let Some(field) = decode_field {
                report["decodeField"] = json!(field);
            }
            report
        }
    }
}
