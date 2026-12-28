#![recursion_limit = "512"]

mod agent_env;
mod candidate;
mod candidate_build;
mod candidate_coordination;
mod candidate_test;
mod chat;
mod color;
mod commands;
mod connection;
mod dashboard_ingress;
mod flags;
mod install;
mod mcp;
mod native;
mod output;
mod process_identity;
mod remote_view_doctor;
mod remote_view_helper_contract;
mod remote_view_open_viewers;
#[allow(dead_code)]
mod runtime_adoption;
mod runtime_host;
mod runtime_host_ingress;
mod runtime_host_supervisor_takeover;
mod runtime_multiplicity;
#[allow(dead_code)]
mod runtime_owner_transfer;
mod runtime_profile;
mod runtime_replacement;
mod runtime_retention;
mod sanitize_audit;
mod session_supervisor;
mod stream_view;
#[cfg(test)]
mod test_utils;
mod upgrade;
mod validation;
mod windows_browser_doctor;
mod windows_browser_setup;
mod workstation_convergence;
mod workstation_install;

use serde_json::json;
use std::env;
use std::fs;
use std::process::exit;

#[cfg(windows)]
use windows_sys::Win32::Foundation::CloseHandle;
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

use commands::{gen_id, parse_command, ParseError};
use connection::{
    cleanup_stale_files, daemon_ready, ensure_daemon, get_socket_dir, load_daemon_process_identity,
    send_command, DaemonOptions,
};
#[cfg(test)]
use flags::clean_args;
use flags::{parse_flags, upsert_runtime_profile_in_user_config, Flags};
use install::{run_install, run_install_doctor, run_install_stealthcdp_chromium};
use native::cdp::chrome::{launch_chrome_detached, LaunchOptions};
use native::service_config::record_persisted_profile_seeding_handoff_launch;
use output::{
    print_command_help, print_help, print_response_with_opts, print_version, OutputOptions,
};
use process_identity::{VerifiedProcessSignal, VerifiedProcessTermination};
use runtime_profile::{
    list_runtime_profiles, runtime_status_with_user_data_dir, RuntimeProfileSummary, RuntimeStatus,
};
use upgrade::run_upgrade;

fn serialize_json_value(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| {
        r#"{"success":false,"error":"Failed to serialize JSON response"}"#.to_string()
    })
}

/// Original-name retained-owner routing preserves the actual parsed CLI
/// restrictions. It never substitutes an app profile alias for native policy.
fn retained_owner_lane_config(
    flags: &Flags,
    profile_id: Option<&str>,
) -> runtime_host::RuntimeLaneConfig {
    runtime_host::RuntimeLaneConfig {
        runtime_profile: profile_id.map(str::to_owned),
        session_name: Some(flags.session.clone()),
        allowed_domains: flags
            .allowed_domains
            .as_ref()
            .map(|domains| domains.join(",")),
        action_policy: flags.action_policy.clone(),
        confirm_actions: flags.confirm_actions.clone(),
        no_auto_dialog: flags.no_auto_dialog,
        engine: flags.engine.clone(),
        service_reconcile_interval_ms: Some(0),
        service_monitor_interval_ms: Some(0),
        ..runtime_host::RuntimeLaneConfig::default()
    }
}

fn print_json_value(value: serde_json::Value) {
    println!("{}", serialize_json_value(&value));
}

fn print_json_error(message: impl AsRef<str>) {
    print_json_value(json!({
        "success": false,
        "error": message.as_ref(),
    }));
}

fn daemon_startup_error_details(error: &str) -> Option<serde_json::Value> {
    use runtime_host_supervisor_takeover::{AUTOSPAWN_TAKEOVER_ERROR, AUTOSPAWN_TAKEOVER_RETRY_MS};
    if error == AUTOSPAWN_TAKEOVER_ERROR {
        return Some(json!({
            "success": false,
            "type": "runtime_takeover_in_progress",
            "error": error,
            "retryAfterMs": AUTOSPAWN_TAKEOVER_RETRY_MS,
        }));
    }
    let code = error.split(':').next()?;
    matches!(
        code,
        "supervisor_takeover_transaction_unreadable"
            | "supervisor_takeover_transaction_invalid"
            | "supervisor_takeover_transaction_schema_unsupported"
    )
    .then(|| {
        json!({
            "success": false,
            "type": "runtime_takeover_journal_invalid",
            "error": error,
        })
    })
}

fn print_daemon_startup_error(error: &str, json_mode: bool) {
    if !json_mode {
        eprintln!("{} {}", color::error_indicator(), error);
    } else if let Some(diagnostic) = daemon_startup_error_details(error) {
        print_json_value(diagnostic);
    } else {
        print_json_error(error);
    }
}

fn format_service_watch_line(resp: &connection::Response) -> String {
    let Some(data) = resp.data.as_ref() else {
        return "service status unavailable".to_string();
    };
    let control_plane = data
        .get("control_plane")
        .unwrap_or(&serde_json::Value::Null);
    let service_state = data
        .get("service_state")
        .unwrap_or(&serde_json::Value::Null);
    let reconciliation = service_state
        .get("reconciliation")
        .unwrap_or(&serde_json::Value::Null);

    let worker = control_plane
        .get("worker_state")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let browser = control_plane
        .get("browser_health")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let queue_depth = control_plane
        .get("queue_depth")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let waiting_profile_leases = control_plane
        .get("waiting_profile_lease_job_count")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let last_reconciled = reconciliation
        .get("lastReconciledAt")
        .and_then(|v| v.as_str())
        .unwrap_or("never");
    let browser_count = reconciliation
        .get("browserCount")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let changed_browsers = reconciliation
        .get("changedBrowsers")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let last_error = reconciliation
        .get("lastError")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("none");

    format!(
        "worker={worker} browser={browser} queue={queue_depth} waiting_profile_leases={waiting_profile_leases} reconciled={last_reconciled} browsers={browser_count} changed={changed_browsers} error={last_error}"
    )
}

fn format_profile_lease_watch_line(resp: &connection::Response) -> String {
    let Some(data) = resp.data.as_ref() else {
        return "profile leases unavailable".to_string();
    };
    let count = data
        .get("count")
        .and_then(|value| value.as_u64())
        .unwrap_or(0);
    let doctor = data.get("doctor").unwrap_or(&serde_json::Value::Null);
    let healthy = doctor
        .get("healthy")
        .and_then(|value| value.as_bool())
        .map(|value| if value { "true" } else { "false" })
        .unwrap_or("unknown");
    let findings = doctor
        .get("findings")
        .and_then(|value| value.as_array())
        .map(Vec::len)
        .unwrap_or(0);
    let observed_at = data
        .get("observedAt")
        .and_then(|value| value.as_str())
        .unwrap_or("unknown");
    format!(
        "profile_leases={count} healthy={healthy} findings={findings} observed_at={observed_at}"
    )
}

fn run_service_watch(cmd: &serde_json::Value, flags: &Flags) -> ! {
    let interval_ms = cmd
        .get("watchIntervalMs")
        .and_then(|v| v.as_u64())
        .unwrap_or(1000)
        .max(100);
    let count = cmd.get("watchCount").and_then(|v| v.as_u64());
    let mut iterations = 0u64;
    let mut current_cmd = cmd.clone();

    loop {
        let mut poll_cmd = current_cmd.clone();
        if let Some(obj) = poll_cmd.as_object_mut() {
            obj.insert("id".to_string(), json!(gen_id()));
            obj.remove("watch");
            obj.remove("watchIntervalMs");
            obj.remove("watchCount");
        }

        match send_command(poll_cmd, &flags.session) {
            Ok(resp) => {
                if let Some(service_state) = resp
                    .data
                    .as_ref()
                    .and_then(|data| data.get("service_state"))
                    .cloned()
                {
                    current_cmd["serviceState"] = service_state;
                }
                if flags.json {
                    println!("{}", serde_json::to_string(&resp).unwrap_or_default());
                } else if resp.success {
                    let line = if cmd.get("action").and_then(|value| value.as_str())
                        == Some("service_profile_leases")
                    {
                        format_profile_lease_watch_line(&resp)
                    } else {
                        format_service_watch_line(&resp)
                    };
                    println!("{line}");
                } else {
                    eprintln!(
                        "{} {}",
                        color::error_indicator(),
                        resp.error.as_deref().unwrap_or("service status failed")
                    );
                }
                if !resp.success {
                    exit(1);
                }
            }
            Err(e) => {
                if flags.json {
                    print_json_error(e);
                } else {
                    eprintln!("{} {}", color::error_indicator(), e);
                }
                exit(1);
            }
        }

        {
            use std::io::Write as _;
            let _ = std::io::stdout().flush();
        }

        iterations += 1;
        if count.is_some_and(|limit| iterations >= limit) {
            exit(0);
        }
        std::thread::sleep(std::time::Duration::from_millis(interval_ms));
    }
}

fn parse_viewport_size(value: &str) -> Result<(u32, u32), String> {
    let Some((width, height)) = value.split_once(['x', 'X', ',']) else {
        return Err(format!(
            "Invalid default viewport '{}'. Use WIDTHxHEIGHT, for example 960x640",
            value
        ));
    };

    let width = width
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("Invalid viewport width in '{}'", value))?;
    let height = height
        .trim()
        .parse::<u32>()
        .map_err(|_| format!("Invalid viewport height in '{}'", value))?;

    if width == 0 || height == 0 {
        return Err("Default viewport width and height must be greater than zero".to_string());
    }

    Ok((width, height))
}

fn non_empty_env_var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn launch_cmd_string(cmd: &serde_json::Value, field: &str) -> Option<String> {
    cmd.get(field)
        .and_then(|value| value.as_str())
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

fn launch_cmd_requests_remote_headed(cmd: &serde_json::Value) -> bool {
    launch_cmd_string(cmd, "browserHost").as_deref() == Some("remote_headed")
        || launch_cmd_string(cmd, "viewStreamProvider").as_deref() == Some("rdp_gateway")
}

fn set_launch_cmd_string_if_absent(
    cmd: &mut serde_json::Value,
    field: &str,
    value: Option<String>,
) {
    let Some(value) = value else {
        return;
    };
    if launch_cmd_string(cmd, field).is_some() {
        return;
    }
    cmd[field] = json!(value);
}

fn apply_remote_headed_launch_env_hints(launch_cmd: &mut serde_json::Value) {
    if !launch_cmd_requests_remote_headed(launch_cmd) {
        return;
    }

    set_launch_cmd_string_if_absent(
        launch_cmd,
        "remoteHeadedDisplay",
        non_empty_env_var("AGENT_BROWSER_REMOTE_HEADED_DISPLAY"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "remoteViewUrl",
        non_empty_env_var("AGENT_BROWSER_REMOTE_VIEW_URL"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "frameUrl",
        non_empty_env_var("AGENT_BROWSER_REMOTE_VIEW_FRAME_URL"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "externalUrl",
        non_empty_env_var("AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "routeId",
        non_empty_env_var("AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "connectionId",
        non_empty_env_var("AGENT_BROWSER_GUACAMOLE_CONNECTION_ID"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "connectionName",
        non_empty_env_var("AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "viewStreamProvider",
        non_empty_env_var("AGENT_BROWSER_REMOTE_VIEW_PROVIDER"),
    );
    set_launch_cmd_string_if_absent(
        launch_cmd,
        "controlInputProvider",
        non_empty_env_var("AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER"),
    );
}

fn print_json_error_with_type(message: impl AsRef<str>, error_type: &str) {
    print_json_value(json!({
        "success": false,
        "error": message.as_ref(),
        "type": error_type,
    }));
}

struct ParsedProxy {
    server: String,
    username: Option<String>,
    password: Option<String>,
}

fn parse_proxy(proxy_str: &str) -> ParsedProxy {
    let Some(protocol_end) = proxy_str.find("://") else {
        return ParsedProxy {
            server: proxy_str.to_string(),
            username: None,
            password: None,
        };
    };
    let protocol = &proxy_str[..protocol_end + 3];
    let rest = &proxy_str[protocol_end + 3..];

    let Some(at_pos) = rest.rfind('@') else {
        return ParsedProxy {
            server: proxy_str.to_string(),
            username: None,
            password: None,
        };
    };

    let creds = &rest[..at_pos];
    let server_part = &rest[at_pos + 1..];
    let server = format!("{}{}", protocol, server_part);

    let (username, password) = match creds.find(':') {
        Some(colon_pos) => {
            let u = &creds[..colon_pos];
            let p = &creds[colon_pos + 1..];
            (
                if u.is_empty() {
                    None
                } else {
                    Some(u.to_string())
                },
                if p.is_empty() {
                    None
                } else {
                    Some(p.to_string())
                },
            )
        }
        None => (
            if creds.is_empty() {
                None
            } else {
                Some(creds.to_string())
            },
            None,
        ),
    };

    ParsedProxy {
        server,
        username,
        password,
    }
}

fn run_profiles(json_mode: bool) {
    use crate::native::cdp::chrome::{find_chrome_user_data_dir, list_chrome_profiles};

    let user_data_dir = match find_chrome_user_data_dir() {
        Some(dir) => dir,
        None => {
            if json_mode {
                print_json_error("No Chrome user data directory found");
            } else {
                eprintln!("{}", color::red("No Chrome user data directory found"));
            }
            exit(1);
        }
    };

    let profiles = list_chrome_profiles(&user_data_dir);
    if profiles.is_empty() {
        if json_mode {
            print_json_value(json!({
                "success": true,
                "data": []
            }));
        } else {
            println!("No Chrome profiles found");
        }
        return;
    }

    if json_mode {
        let items: Vec<serde_json::Value> = profiles
            .iter()
            .map(|p| {
                json!({
                    "directory": p.directory,
                    "name": p.name
                })
            })
            .collect();
        print_json_value(json!({
            "success": true,
            "data": items
        }));
    } else {
        println!(
            "{} ({}):\n",
            color::bold("Chrome profiles"),
            user_data_dir.display()
        );
        for p in &profiles {
            println!(
                "  {}  {}",
                color::bold(&p.directory),
                color::dim(&format!("({})", p.name))
            );
        }
    }
}

fn print_runtime_status(status: &RuntimeStatus, json_mode: bool) {
    if json_mode {
        print_json_value(serde_json::to_value(status).unwrap_or_default());
        return;
    }

    println!("Runtime profile: {}", status.runtime_profile);
    println!("User data dir: {}", status.user_data_dir);
    println!("State file: {}", status.state_path);
    println!(
        "Browser PID: {}",
        status
            .browser_pid
            .map(|pid| pid.to_string())
            .unwrap_or_else(|| "none".to_string())
    );
    println!("Browser alive: {}", status.browser_alive);
    if let Some(ref launch_mode) = status.launch_mode {
        println!("Launch mode: {}", launch_mode);
    }
    if let Some(headed) = status.headed {
        println!("Headed: {}", headed);
    }
    if let Some(port) = status.devtools_port {
        println!("DevTools port: {}", port);
        println!("DevTools reachable: {}", status.devtools_reachable);
    }
    if let Some(ref ws_url) = status.ws_url {
        println!("CDP URL: {}", ws_url);
    }
    if status.targets.is_empty() {
        println!("Targets: none");
    } else {
        println!("Targets:");
        for target in &status.targets {
            println!(
                "  - [{}] {} {}",
                target.target_type,
                if target.title.is_empty() {
                    "<untitled>"
                } else {
                    &target.title
                },
                target.url
            );
        }
    }
}

fn print_runtime_list(items: &[RuntimeProfileSummary], json_mode: bool) {
    if json_mode {
        print_json_value(serde_json::to_value(items).unwrap_or_default());
        return;
    }

    if items.is_empty() {
        println!("Runtime profiles: none");
        return;
    }

    println!("Runtime profiles:");
    for item in items {
        let mut labels = Vec::new();
        if item.default {
            labels.push("default");
        }
        if item.configured {
            labels.push("configured");
        }
        if item.browser_alive {
            labels.push("running");
        }

        let label_suffix = if labels.is_empty() {
            String::new()
        } else {
            format!(" ({})", labels.join(", "))
        };

        println!("  {}{}", item.runtime_profile, label_suffix);
        println!("    User data dir: {}", item.user_data_dir);
        println!("    State file: {}", item.state_path);
        println!(
            "    Browser PID: {}",
            item.browser_pid
                .map(|pid| pid.to_string())
                .unwrap_or_else(|| "none".to_string())
        );
        if let Some(ref launch_mode) = item.launch_mode {
            println!("    Launch mode: {}", launch_mode);
        }
        if let Some(headed) = item.headed {
            println!("    Headed: {}", headed);
        }
        if let Some(port) = item.devtools_port {
            println!("    DevTools port: {}", port);
        }
    }
}

fn first_runtime_positional(clean: &[String], start_index: usize) -> Option<String> {
    clean
        .iter()
        .skip(start_index)
        .find(|arg| !arg.starts_with("--"))
        .cloned()
}

fn selected_runtime_name(clean: &[String], flags: &Flags, positional_index: usize) -> String {
    first_runtime_positional(clean, positional_index)
        .or_else(|| flags.runtime_profile.clone())
        .or_else(|| {
            flags.profile.as_ref().and_then(|profile| {
                if runtime_profile::looks_like_path(profile) {
                    None
                } else {
                    Some(profile.clone())
                }
            })
        })
        .or_else(|| flags.default_runtime_profile.clone())
        .unwrap_or_else(runtime_profile::default_runtime_profile_name)
}

fn runtime_create_browser_family(clean: &[String]) -> Option<String> {
    clean
        .iter()
        .position(|arg| arg == "--browser-family")
        .and_then(|index| clean.get(index + 1))
        .map(|value| value.trim())
        .filter(|value| !value.is_empty() && !value.starts_with("--"))
        .map(str::to_string)
}

fn validate_browser_family(value: &str) -> Result<(), String> {
    match value {
        "chrome" | "chromium" | "brave" | "edge" | "unknown" => Ok(()),
        _ => Err(format!(
            "Invalid browser family '{}'. Expected chrome, chromium, brave, edge, or unknown",
            value
        )),
    }
}

fn daemon_launch_profiles(flags: &Flags) -> (Option<String>, Option<&str>) {
    use native::remote_view::open::chromiumq::{PROFILE, SESSION};

    // An ordinary CLI request must not replace the registered lane's binding
    // with a workstation launch default. Explicit selectors still reach the
    // retained owner checks with their original identity.
    if flags.session == SESSION
        && flags.implicit_profile
        && flags.cdp.is_none()
        && flags.provider.is_none()
        && !flags.auto_connect
        && runtime_host::admission_enabled()
        && native::browser_session_host::retained_chromiumq_name_registered(SESSION)
            .unwrap_or(false)
    {
        let profile = flags
            .configured_runtime_profiles
            .get(PROFILE)
            .and_then(Option::as_deref);
        return (Some(PROFILE.to_owned()), profile);
    }

    (
        runtime_profile_name_for_launch(flags),
        flags.profile.as_deref(),
    )
}

fn runtime_profile_name_for_launch(flags: &Flags) -> Option<String> {
    runtime_profile_name_for_launch_parts(
        flags.runtime_profile.as_deref(),
        flags.profile.as_deref(),
        flags.cli_profile,
        flags.cli_runtime_profile,
        flags.default_runtime_profile.as_deref(),
    )
}

/// Keep a native lane's proven profile ahead of generic CLI startup defaults.
fn apply_existing_lane_profile_to_flags(
    flags: &mut Flags,
    command: &serde_json::Value,
    state: &native::service_model::ServiceState,
) -> Result<(), String> {
    native::browser_session_host::admit_generic_browser_prestart(&flags.session)?;
    // An explicit runtime-profile selector loads its configured userDataDir
    // before CLI provenance is recorded. For a canonical route with retained
    // owner evidence, that path is a startup default rather than an explicit
    // caller assertion. Let continuity choose the proven current generation.
    // A caller-authored --profile remains a hard identity constraint.
    let configured_profile_is_inherited = flags.cli_runtime_profile
        && !flags.cli_profile
        && flags.runtime_profile.as_deref() == Some(flags.session.as_str())
        && flags
            .runtime_profile
            .as_deref()
            .is_some_and(native::action_runtime::runtime::canonical_route_viewer_runtime_profile)
        && flags
            .runtime_profile
            .as_ref()
            .and_then(|profile| flags.configured_runtime_profiles.get(profile))
            .and_then(|path| path.as_deref())
            == flags.profile.as_deref()
        && matches!(
            state.runtime_owner_binding_for_session(&flags.session),
            Ok(Some(_))
        );
    let selected_profile = (!configured_profile_is_inherited)
        .then(|| flags.profile.clone())
        .flatten();
    let mut request = command.clone();
    attribute_native_request_identity(&mut request, &flags.session);
    for (field, value) in [
        ("runtimeProfile", flags.runtime_profile.as_ref()),
        ("profile", selected_profile.as_ref()),
    ] {
        if let Some(value) = value {
            request[field] = json!(value);
        }
    }
    let mut options = LaunchOptions {
        runtime_profile: flags.runtime_profile.clone(),
        profile: selected_profile,
        ..LaunchOptions::default()
    };
    native::action_runtime::runtime::apply_existing_session_profile_selection(
        &mut options,
        &request,
        Some(&flags.session),
        state,
    )?;
    flags.runtime_profile = options.runtime_profile;
    flags.profile = options.profile;
    Ok(())
}

fn attribute_native_request_identity(command: &mut serde_json::Value, session: &str) {
    native::service_request_provenance::attribute_native_session(command, session);
    if command
        .get("clientSubjectId")
        .and_then(serde_json::Value::as_str)
        .is_none_or(|value| value.trim().is_empty())
    {
        let field = |name| {
            command
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        if let Some(subject) = native::service_request_provenance::stable_self_declared_subject(
            field("serviceName"),
            field("agentName"),
            field("taskName"),
        ) {
            command["clientSubjectId"] = json!(subject);
        }
    }
    if command
        .get("clientSubjectId")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
        && command.get("identityAssurance").is_none()
    {
        command["identityAssurance"] = json!("self-declared");
    }
}

fn apply_browser_session_manager_route(command: &mut serde_json::Value, flags: &Flags) -> bool {
    // Managed commands bypass prestart launch, so carry the preservation
    // preference on the command itself, including an explicit false override.
    if flags.leave_open || flags.cli_leave_open {
        command["leaveOpen"] = json!(flags.leave_open);
    }
    let Some(action) = command.get("action").and_then(serde_json::Value::as_str) else {
        return false;
    };
    if action == "window_new" {
        // Only a registered ChromiumQ session opts out of the legacy window route.
        let selected = flags.cli_session
            && crate::runtime_host::admission_enabled()
            && flags.cdp.is_none()
            && flags.provider.is_none()
            && !flags.auto_connect
            && !flags.cli_profile
            && !flags.cli_runtime_profile
            && native::browser_session_host::retained_chromiumq_name_registered(&flags.session)
                .unwrap_or(false);
        if selected {
            command["sessionName"] = json!(&flags.session);
        }
        return selected;
    }
    if native::browser_session_host::has_explicit_tab_close_selector(command) {
        let selected = flags.session_is_explicit
            && crate::runtime_host::admission_enabled()
            && flags.cdp.is_none()
            && flags.provider.is_none()
            && !flags.auto_connect
            && native::browser_session_host::retained_managed_session_selected(
                &flags.session,
                command,
            );
        if selected {
            command["sessionName"] = json!(&flags.session);
            if flags.cli_runtime_profile || flags.cli_profile {
                if let Some(profile) = &flags.runtime_profile {
                    command["runtimeProfile"] = json!(profile);
                }
                if let Some(path) = &flags.profile {
                    command["profile"] = json!(path);
                }
            }
        }
        return selected;
    }
    if flags.cli_session
        && crate::runtime_host::admission_enabled()
        && native::browser_session_remote_view::remote_view_settings_present()
        && (native::browser_session_host::ordinary_managed_action(action) || action == "batch")
        && !matches!(action, "launch" | "connect")
        && flags.cdp.is_none()
        && flags.provider.is_none()
        && !flags.auto_connect
        && flags.proxy.is_none()
        && flags.state.is_none()
        && flags.extensions.is_empty()
        && flags
            .engine
            .as_deref()
            .is_none_or(|engine| engine == "chrome")
    {
        command["sessionName"] = json!(&flags.session);
        // Match admission for remote-view open: implicit startup defaults do
        // not override the disposable session selected by its name.
        if flags.cli_runtime_profile || flags.cli_profile {
            if let Some(profile) = flags.runtime_profile.as_ref() {
                command["runtimeProfile"] = json!(profile);
            }
            if let Some(profile) = flags.profile.as_ref() {
                command["profile"] = json!(profile);
            }
        }
        if let Some(build) = flags.browser_build.as_ref() {
            command["browserBuild"] = json!(build);
        }
        return true;
    }
    if flags.cli_session
        && crate::runtime_host::admission_enabled()
        && native::browser_session_host::ordinary_managed_action(action)
        && !matches!(
            action,
            "navigate" | "close" | "tab_new" | "tab_close" | "launch" | "connect"
        )
        && flags.cdp.is_none()
        && flags.provider.is_none()
        && !flags.auto_connect
    {
        command["sessionName"] = json!(&flags.session);
        return true;
    }
    if !matches!(action, "navigate" | "close" | "tab_new" | "tab_close")
        || !flags.cli_session
        || !crate::runtime_host::admission_enabled()
    {
        return false;
    }
    if matches!(action, "navigate" | "tab_new")
        && (flags.cdp.is_some()
            || flags.provider.is_some()
            || flags.auto_connect
            || !flags.extensions.is_empty()
            || flags.state.is_some()
            || flags.proxy.is_some()
            || flags.args.is_some()
            || flags.headers.is_some()
            || flags.allowed_domains.is_some()
            || flags.action_policy.is_some()
            || flags.confirm_actions.is_some()
            || flags.headed
            || flags.browser_host.is_some()
            || flags.view_stream_provider.is_some()
            || flags.control_input_provider.is_some()
            || flags.display_isolation.is_some()
            || flags.ignore_https_errors
            || flags.allow_file_access
            || flags
                .engine
                .as_deref()
                .is_some_and(|engine| engine != "chrome"))
    {
        return false;
    }
    let explicit_profile = flags.cli_profile || flags.cli_runtime_profile;
    let profile_id = explicit_profile
        .then_some(flags.runtime_profile.as_deref())
        .flatten();
    if explicit_profile && profile_id.is_none() {
        return false;
    }
    command["action"] = json!(match action {
        "navigate" => "browser_session_navigate",
        "close" => "browser_session_close",
        "tab_new" => "browser_session_tab_new",
        "tab_close" => "browser_session_tab_close",
        _ => unreachable!("action was validated above"),
    });
    command["sessionName"] = json!(&flags.session);
    if let Some(profile_id) = profile_id {
        command["profileId"] = json!(profile_id);
        command["runtimeProfile"] = json!(profile_id);
        if let Some(path) = flags.profile.as_ref() {
            command["profile"] = json!(path);
        }
    }
    true
}

fn attribute_prestart_launch(
    launch: &mut serde_json::Value,
    command: &serde_json::Value,
    session: &str,
) {
    for field in [
        "serviceName",
        "agentName",
        "taskName",
        "clientSubjectId",
        "identityAssurance",
        "traceId",
        "runtimeAdmissionClaim",
    ] {
        if let Some(value) = command.get(field) {
            launch[field] = value.clone();
        }
    }
    attribute_native_request_identity(launch, session);
    if let Some(id) = command.get("id") {
        launch["causedByRequestId"] = id.clone();
    }
}

fn runtime_profile_name_for_launch_parts(
    runtime_profile: Option<&str>,
    profile: Option<&str>,
    cli_profile: bool,
    cli_runtime_profile: bool,
    default_runtime_profile: Option<&str>,
) -> Option<String> {
    if cli_profile && !cli_runtime_profile && profile.is_some_and(runtime_profile::looks_like_path)
    {
        return None;
    }

    if let Some(runtime_profile) = runtime_profile {
        return Some(runtime_profile.to_string());
    }

    if let Some(profile) = profile {
        if runtime_profile::looks_like_path(profile) {
            return None;
        }
        return Some(profile.to_string());
    }

    Some(
        default_runtime_profile
            .map(str::to_string)
            .unwrap_or_else(runtime_profile::default_runtime_profile_name),
    )
}

fn live_runtime_status_for_flags(flags: &Flags, runtime_name: &str) -> Option<RuntimeStatus> {
    let configured_user_data_dir = flags
        .configured_runtime_profiles
        .get(runtime_name)
        .and_then(|path| path.as_deref())
        .map(std::path::Path::new);
    let status = runtime_status_with_user_data_dir(runtime_name, configured_user_data_dir).ok()?;
    (status.browser_alive && status.devtools_port.is_some() && status.devtools_reachable)
        .then_some(status)
}

fn daemon_profile_for_launch<'a>(
    profile: Option<&'a str>,
    live_runtime_status: Option<&RuntimeStatus>,
) -> Option<&'a str> {
    // A live managed runtime profile is reached by CDP. Forwarding its
    // user-data-dir as AGENT_BROWSER_PROFILE makes the daemon validate an
    // impossible "CDP attach plus local profile launch" combination.
    if live_runtime_status.is_some() {
        None
    } else {
        profile
    }
}

fn run_runtime_command(clean: &[String], flags: &Flags) {
    match clean.get(1).map(|s| s.as_str()) {
        Some("history") => {
            let result = (|| -> Result<serde_json::Value, String> {
                if clean.len() > 5 {
                    return Err("terminal_history_arguments_invalid".into());
                }
                let kind = clean.get(2).map(String::as_str).unwrap_or("sessions");
                let limit = clean
                    .get(3)
                    .map(|value| value.parse::<usize>())
                    .transpose()
                    .map_err(|_| "terminal_history_page_invalid")?
                    .unwrap_or(100);
                let before = clean
                    .get(4)
                    .map(|value| value.parse::<i64>())
                    .transpose()
                    .map_err(|_| "terminal_history_page_invalid")?;
                if !matches!(kind, "sessions" | "tabs")
                    || !(1..=1000).contains(&limit)
                    || before.is_some_and(|value| value <= 0)
                {
                    return Err("terminal_history_page_invalid".into());
                }
                let path =
                    native::browser_session_store::BrowserSessionSqliteStore::default_sqlite_path(
                    )?;
                if !path.exists() {
                    return Ok(json!({"records":[],"nextCursor":null}));
                }
                native::browser_session_store::BrowserSessionSqliteStore::open_read_only(&path)?
                    .archived_terminal_history(kind, limit, before)
            })();
            match result {
                Ok(data) => print_json_value(json!({"success":true,"data":data})),
                Err(error) => {
                    print_json_error(error);
                    std::process::exit(1);
                }
            }
        }
        Some("create") => {
            let runtime_name = selected_runtime_name(clean, flags, 2);
            if let Err(e) =
                agent_browser_lease_authority::validate_runtime_profile_name(&runtime_name)
            {
                if flags.json {
                    print_json_error(e);
                } else {
                    eprintln!("{} {}", color::error_indicator(), e);
                }
                exit(1);
            }

            let user_data_dir = flags
                .configured_runtime_profiles
                .get(&runtime_name)
                .and_then(|value| value.clone())
                .or_else(|| {
                    flags
                        .service_state
                        .profiles
                        .get(&runtime_name)
                        .and_then(|profile| profile.user_data_dir.clone())
                })
                .unwrap_or_else(|| {
                    runtime_profile::runtime_profile_user_data_dir(&runtime_name)
                        .unwrap_or_else(|_| std::path::PathBuf::from("."))
                        .display()
                        .to_string()
                });
            let profile_root = runtime_profile::runtime_profile_root(&runtime_name)
                .unwrap_or_else(|_| std::path::PathBuf::from("."));
            let set_default = clean.iter().any(|arg| arg == "--set-default");
            let browser_family = runtime_create_browser_family(clean);
            if let Some(family) = browser_family.as_deref() {
                if let Err(e) = validate_browser_family(family) {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }

            if let Err(e) = fs::create_dir_all(&user_data_dir) {
                let msg = format!(
                    "Failed to create runtime profile user-data-dir {}: {}",
                    user_data_dir, e
                );
                if flags.json {
                    print_json_error(msg);
                } else {
                    eprintln!("{} {}", color::error_indicator(), msg);
                }
                exit(1);
            }

            if let Err(e) = fs::create_dir_all(&profile_root) {
                let msg = format!(
                    "Failed to create runtime profile root {}: {}",
                    profile_root.display(),
                    e
                );
                if flags.json {
                    print_json_error(msg);
                } else {
                    eprintln!("{} {}", color::error_indicator(), msg);
                }
                exit(1);
            }

            // Runtime creation and service planning share the same exact profile.
            // Repeated creation preserves an existing profile's policy and state.
            if let Err(err) =
                native::service_config::register_runtime_profile(&runtime_name, &user_data_dir)
            {
                if flags.json {
                    print_json_error(err);
                } else {
                    eprintln!("{} {}", color::error_indicator(), err);
                }
                exit(1);
            }

            match upsert_runtime_profile_in_user_config(
                &runtime_name,
                Some(&user_data_dir),
                set_default,
                browser_family.as_deref(),
            ) {
                Ok(config_path) => {
                    if flags.json {
                        print_json_value(json!({
                            "created": true,
                            "runtimeProfile": runtime_name,
                            "userDataDir": user_data_dir,
                            "configPath": config_path.display().to_string(),
                            "default": set_default,
                            "browserFamily": browser_family,
                        }));
                    } else {
                        println!(
                            "Runtime profile created\nName: {}\nUser data dir: {}\nConfig: {}{}{}",
                            runtime_name,
                            user_data_dir,
                            config_path.display(),
                            if set_default {
                                "\nDefault runtime profile: true"
                            } else {
                                ""
                            },
                            browser_family
                                .as_ref()
                                .map(|family| format!("\nBrowser family: {}", family))
                                .unwrap_or_default()
                        );
                    }
                }
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }
        }
        Some("list") => {
            let configured_profiles = flags
                .configured_runtime_profiles
                .iter()
                .map(|(name, path)| (name.clone(), path.as_ref().map(std::path::PathBuf::from)))
                .collect::<Vec<_>>();
            let default_name = flags.default_runtime_profile.as_deref().or(Some("default"));
            match list_runtime_profiles(&configured_profiles, default_name) {
                Ok(items) => print_runtime_list(&items, flags.json),
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }
        }
        Some("status") => {
            let runtime_name = selected_runtime_name(clean, flags, 2);
            let configured_user_data_dir = flags
                .configured_runtime_profiles
                .get(&runtime_name)
                .and_then(|path| path.as_deref())
                .map(std::path::Path::new);
            match runtime_status_with_user_data_dir(&runtime_name, configured_user_data_dir) {
                Ok(status) => print_runtime_status(&status, flags.json),
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }
        }
        Some("login") => {
            let attachable = clean.iter().any(|arg| arg == "--attachable");
            let (proxy_server, proxy_username, proxy_password) =
                if let Some(ref proxy_str) = flags.proxy {
                    let parsed = parse_proxy(proxy_str);
                    (Some(parsed.server), parsed.username, parsed.password)
                } else {
                    (None, None, None)
                };
            let mut options = LaunchOptions {
                headless: false,
                executable_path: flags.executable_path.clone(),
                proxy: proxy_server,
                proxy_bypass: flags.proxy_bypass.clone(),
                proxy_username,
                proxy_password,
                profile: flags.profile.clone(),
                runtime_profile: flags.runtime_profile.clone(),
                session_managed_runtime_profile: None,
                session_managed_disposable: false,
                expected_browser_family: flags.runtime_profile.as_ref().and_then(|name| {
                    flags
                        .configured_runtime_profile_browser_families
                        .get(name)
                        .cloned()
                }),
                args: Vec::new(),
                allow_file_access: flags.allow_file_access,
                extensions: if flags.extensions.is_empty() {
                    None
                } else {
                    Some(flags.extensions.clone())
                },
                storage_state: flags.state.clone(),
                user_agent: flags.user_agent.clone(),
                ignore_https_errors: flags.ignore_https_errors,
                color_scheme: flags.color_scheme.clone(),
                download_path: flags.download_path.clone(),
                viewport_size: None,
                use_real_keychain: env::var("AGENT_BROWSER_USE_REAL_KEYCHAIN").is_ok_and(|v| {
                    !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "")
                }) || env::var("AGENT_BROWSER_KEYCHAIN_PASSWORD").is_ok(),
                keychain_password: env::var("AGENT_BROWSER_KEYCHAIN_PASSWORD").ok(),
                manual_login: true,
                attachable,
                display: None,
                remote_headed: false,
                remote_headed_display_isolation: None,
                private_launch_environment: None,
            };

            if let Some(url) = first_runtime_positional(clean, 2) {
                let url = if url.contains("://") {
                    url
                } else {
                    format!("https://{}", url)
                };
                options.args.push(url);
            }

            match launch_chrome_detached(&options) {
                Ok(result) => {
                    if !attachable {
                        if let Some(runtime_profile) = result.runtime_profile.as_deref() {
                            let _ = record_persisted_profile_seeding_handoff_launch(
                                runtime_profile,
                                options.args.first().map(String::as_str),
                                result.pid,
                            );
                        }
                    }
                    if flags.json {
                        print_json_value(json!({
                            "launched": true,
                            "manual": true,
                            "attachable": attachable,
                            "pid": result.pid,
                            "userDataDir": result.user_data_dir.display().to_string(),
                            "runtimeProfile": result.runtime_profile,
                            "devtoolsPort": result.devtools_port,
                        }));
                    } else {
                        println!(
                            "Manual browser launched\nPID: {}\nUser data dir: {}{}{}",
                            result.pid,
                            result.user_data_dir.display(),
                            result
                                .runtime_profile
                                .as_ref()
                                .map_or(String::new(), |name| {
                                    format!("\nRuntime profile: {}", name)
                                }),
                            result.devtools_port.map_or(String::new(), |port| {
                                format!("\nDevTools port: {}", port)
                            }),
                        );
                    }
                }
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }
        }
        Some("attach") => {
            let runtime_name = selected_runtime_name(clean, flags, 2);
            let configured_user_data_dir = flags
                .configured_runtime_profiles
                .get(&runtime_name)
                .and_then(|path| path.as_deref())
                .map(std::path::Path::new);
            let status =
                match runtime_status_with_user_data_dir(&runtime_name, configured_user_data_dir) {
                    Ok(status) => status,
                    Err(e) => {
                        if flags.json {
                            print_json_error(e);
                        } else {
                            eprintln!("{} {}", color::error_indicator(), e);
                        }
                        exit(1);
                    }
                };

            let attach_to_existing = status.browser_alive && status.devtools_port.is_some();
            if status.browser_alive && status.devtools_port.is_none() {
                let msg = format!(
                    "Runtime profile '{}' has a live browser without a DevTools port. Close that browser before attaching automation, or relaunch manual login with `agent-browser runtime login --attachable`.",
                    runtime_name
                );
                if flags.json {
                    print_json_error(msg);
                } else {
                    eprintln!("{} {}", color::error_indicator(), msg);
                }
                exit(1);
            }

            let cdp_port_str = status.devtools_port.map(|port| port.to_string());
            let keychain_password = env::var("AGENT_BROWSER_KEYCHAIN_PASSWORD").ok();
            let use_real_keychain = env::var("AGENT_BROWSER_USE_REAL_KEYCHAIN").is_ok_and(|v| {
                !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "")
            }) || keychain_password.is_some();
            let daemon_opts = DaemonOptions {
                no_launch: false,
                headed: flags.headed,
                debug: flags.debug,
                leave_open: flags.leave_open,
                executable_path: flags.executable_path.as_deref(),
                executable_path_source: flags.executable_path_source.as_deref(),
                extensions: &flags.extensions,
                args: flags.args.as_deref(),
                user_agent: flags.user_agent.as_deref(),
                runtime_profile: Some(&runtime_name),
                proxy: None,
                proxy_bypass: None,
                proxy_username: None,
                proxy_password: None,
                ignore_https_errors: flags.ignore_https_errors,
                allow_file_access: flags.allow_file_access,
                profile: if attach_to_existing {
                    None
                } else {
                    Some(status.user_data_dir.as_str())
                },
                state: flags.state.as_deref(),
                provider: None,
                device: None,
                session_name: flags.session_name.as_deref(),
                download_path: flags.download_path.as_deref(),
                allowed_domains: flags.allowed_domains.as_deref(),
                action_policy: flags.action_policy.as_deref(),
                confirm_actions: flags.confirm_actions.as_deref(),
                engine: flags.engine.as_deref(),
                use_real_keychain,
                keychain_password: keychain_password.as_deref(),
                auto_connect: false,
                idle_timeout: flags.idle_timeout.as_deref(),
                service_reconcile_interval_ms: flags.service_reconcile_interval_ms,
                service_job_timeout_ms: flags.service_job_timeout_ms,
                service_monitor_interval_ms: flags.service_monitor_interval_ms,
                service_recovery_retry_budget: flags.service_recovery_retry_budget,
                service_recovery_base_backoff_ms: flags.service_recovery_base_backoff_ms,
                service_recovery_max_backoff_ms: flags.service_recovery_max_backoff_ms,
                service_recovery_retry_budget_source: flags
                    .service_recovery_retry_budget_source
                    .as_str(),
                service_recovery_base_backoff_ms_source: flags
                    .service_recovery_base_backoff_ms_source
                    .as_str(),
                service_recovery_max_backoff_ms_source: flags
                    .service_recovery_max_backoff_ms_source
                    .as_str(),
                default_timeout: flags.default_timeout,
                cdp: cdp_port_str.as_deref(),
                runtime_attach_managed: attach_to_existing,
                no_auto_dialog: flags.no_auto_dialog,
                allow_stale_daemon_handoff: false,
            };

            let daemon_result = match ensure_daemon(&flags.session, &daemon_opts) {
                Ok(result) => result,
                Err(e) => {
                    print_daemon_startup_error(&e, flags.json);
                    exit(1);
                }
            };

            let launch_cmd = if let Some(port) = status.devtools_port {
                json!({
                    "id": gen_id(),
                    "action": "launch",
                    "cdpPort": port,
                    "runtimeProfile": runtime_name,
                    "runtimeAttachManaged": true,
                    "leaveOpen": flags.leave_open,
                })
            } else {
                json!({
                    "id": gen_id(),
                    "action": "launch",
                    "headless": !flags.headed,
                    "runtimeProfile": runtime_name,
                    "leaveOpen": flags.leave_open,
                })
            };

            match send_command(launch_cmd, &flags.session) {
                Ok(resp) if resp.success => {
                    if flags.json {
                        print_json_value(json!({
                            "attached": true,
                            "runtimeProfile": runtime_name,
                            "session": flags.session,
                            "reusedDaemon": daemon_result.already_running,
                            "attachedToExistingBrowser": attach_to_existing,
                            "devtoolsPort": status.devtools_port,
                        }));
                    } else {
                        println!(
                            "Runtime profile attached\nName: {}\nSession: {}\nMode: {}",
                            runtime_name,
                            flags.session,
                            if attach_to_existing {
                                "existing browser"
                            } else {
                                "new automation browser"
                            }
                        );
                    }
                }
                Ok(resp) => {
                    let msg = resp
                        .error
                        .unwrap_or_else(|| "Failed to attach runtime profile".to_string());
                    if flags.json {
                        print_json_error(msg);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), msg);
                    }
                    exit(1);
                }
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), e);
                    }
                    exit(1);
                }
            }
        }
        _ => {
            let msg =
                "Usage: agent-browser runtime <create|list|status|login|attach|history> [name|url]";
            if flags.json {
                print_json_error(msg);
            } else {
                eprintln!("{}", color::red(msg));
            }
            exit(1);
        }
    }
}

fn run_session(args: &[String], session: &str, json_mode: bool) {
    let subcommand = args.get(1).map(|s| s.as_str());

    match subcommand {
        Some("list") => {
            let socket_dir = get_socket_dir();
            let mut sessions: Vec<String> = Vec::new();

            if let Ok(entries) = fs::read_dir(&socket_dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    // Look for pid files in socket directory
                    if name.ends_with(".pid") {
                        let session_name = name.strip_suffix(".pid").unwrap_or("");
                        if !session_name.is_empty() {
                            // Check if session is actually running
                            let pid_path = socket_dir.join(&name);
                            if let Ok(pid_str) = fs::read_to_string(&pid_path) {
                                if let Ok(pid) = pid_str.trim().parse::<u32>() {
                                    #[cfg(unix)]
                                    let running = unsafe {
                                        libc::kill(pid as i32, 0) == 0
                                            || std::io::Error::last_os_error().raw_os_error()
                                                != Some(libc::ESRCH)
                                    };
                                    #[cfg(windows)]
                                    let running = unsafe {
                                        let handle =
                                            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
                                        if handle != 0 {
                                            CloseHandle(handle);
                                            true
                                        } else {
                                            false
                                        }
                                    };
                                    if running {
                                        sessions.push(session_name.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if json_mode {
                println!(
                    r#"{{"success":true,"data":{{"sessions":{}}}}}"#,
                    serde_json::to_string(&sessions).unwrap_or_default()
                );
            } else if sessions.is_empty() {
                println!("No active sessions");
            } else {
                println!("Active sessions:");
                for s in &sessions {
                    let marker = if s == session {
                        color::cyan("→")
                    } else {
                        " ".to_string()
                    };
                    println!("{} {}", marker, s);
                }
            }
        }
        None | Some(_) => {
            // Just show current session
            if json_mode {
                print_json_value(json!({
                    "success": true,
                    "data": {
                        "session": session,
                    },
                }));
            } else {
                println!("{}", session);
            }
        }
    }
}

fn get_dashboard_pid_path() -> std::path::PathBuf {
    get_socket_dir().join("dashboard.pid")
}

fn get_dashboard_backend_pid_path() -> std::path::PathBuf {
    get_socket_dir().join("dashboard-backend.pid")
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(windows)]
    {
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle != 0 {
                CloseHandle(handle);
                true
            } else {
                false
            }
        }
    }
}

fn fail_dashboard_start(error: impl AsRef<str>, json_mode: bool) -> ! {
    if json_mode {
        print_json_error(error.as_ref());
    } else {
        eprintln!("{} {}", color::error_indicator(), error.as_ref());
    }
    exit(1);
}

fn run_dashboard_start(port: u16, json_mode: bool) {
    let pid_path = get_dashboard_pid_path();
    let backend_pid_path = get_dashboard_backend_pid_path();
    let Some(backend_port) = port.checked_add(1) else {
        fail_dashboard_start("Dashboard port cannot reserve a backend port", json_mode);
    };

    // Check if already running
    if let Ok(pid_str) = fs::read_to_string(&pid_path) {
        if let Ok(pid) = pid_str.trim().parse::<u32>() {
            if is_pid_alive(pid) {
                if json_mode {
                    print_json_value(json!({
                        "success": true,
                        "data": { "port": port, "pid": pid, "already_running": true },
                    }));
                } else {
                    println!("Dashboard already running at http://localhost:{}", port);
                }
                return;
            }
        }
        let _ = fs::remove_file(&pid_path);
    }

    let socket_dir = get_socket_dir();
    if !socket_dir.exists() {
        let _ = fs::create_dir_all(&socket_dir);
    }

    let exe_path = match env::current_exe() {
        Ok(p) => p.canonicalize().unwrap_or(p),
        Err(e) => {
            if json_mode {
                print_json_error(format!("Failed to get executable path: {}", e));
            } else {
                eprintln!(
                    "{} Failed to get executable path: {}",
                    color::error_indicator(),
                    e
                );
            }
            exit(1);
        }
    };

    let repository = dashboard_ingress::DashboardIngressRepository::new(
        dashboard_ingress::DashboardIngressRepository::default_path(),
    );
    let registry =
        match repository.initialize(dashboard_ingress::current_dashboard_backend(backend_port)) {
            Ok(registry) => registry,
            Err(error) => {
                fail_dashboard_start(error, json_mode);
            }
        };
    if registry.selected_backend().port != backend_port {
        fail_dashboard_start(
            format!(
                "Dashboard ingress already selects backend port {}; requested start would launch port {backend_port}",
                registry.selected_backend().port
            ),
            json_mode,
        );
    }

    let mut backend_cmd = std::process::Command::new(&exe_path);
    backend_cmd
        .env("AGENT_BROWSER_DASHBOARD", "1")
        .env("AGENT_BROWSER_DASHBOARD_BACKEND_ONLY", "1")
        .env("AGENT_BROWSER_DASHBOARD_PORT", backend_port.to_string());
    configure_detached_process(&mut backend_cmd);
    let backend = match backend_cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            fail_dashboard_start(
                format!("Failed to start dashboard backend: {error}"),
                json_mode,
            );
        }
    };
    let backend_pid = backend.id();
    let _ = fs::write(&backend_pid_path, backend_pid.to_string());

    let mut cmd = std::process::Command::new(&exe_path);
    cmd.env("AGENT_BROWSER_DASHBOARD_INGRESS", "1")
        .env("AGENT_BROWSER_DASHBOARD_PORT", port.to_string())
        .env(
            "AGENT_BROWSER_DASHBOARD_BACKEND_PORT",
            backend_port.to_string(),
        );
    configure_detached_process(&mut cmd);

    match cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => {
            let pid = child.id();
            let _ = fs::write(&pid_path, pid.to_string());

            if json_mode {
                print_json_value(json!({
                    "success": true,
                    "data": {
                        "port": port,
                        "pid": pid,
                        "backendPort": backend_port,
                        "backendPid": backend_pid,
                        "ingress": "stable",
                    },
                }));
            } else {
                println!("Dashboard started at http://localhost:{}", port);
            }
        }
        Err(error) => {
            terminate_process(backend_pid);
            let _ = fs::remove_file(&backend_pid_path);
            if json_mode {
                print_json_error(format!("Failed to start dashboard ingress: {error}"));
            } else {
                eprintln!(
                    "{} Failed to start dashboard ingress: {}",
                    color::error_indicator(),
                    error
                );
            }
            exit(1);
        }
    }
}

fn configure_detached_process(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        const DETACHED_PROCESS: u32 = 0x00000008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }
}

fn terminate_process(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    unsafe {
        let handle = OpenProcess(1, 0, pid);
        if handle != 0 {
            windows_sys::Win32::System::Threading::TerminateProcess(handle, 0);
            CloseHandle(handle);
        }
    }
}

fn run_dashboard_stop(json_mode: bool) {
    let pid_path = get_dashboard_pid_path();
    let backend_pid_path = get_dashboard_backend_pid_path();
    let ingress_pid = fs::read_to_string(&pid_path)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok());
    let backend_pid = fs::read_to_string(&backend_pid_path)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok());
    if let Some(pid) = ingress_pid {
        terminate_process(pid);
    }
    if let Some(backend_pid) = backend_pid {
        terminate_process(backend_pid);
    }

    let _ = fs::remove_file(&pid_path);
    let _ = fs::remove_file(&backend_pid_path);

    let stopped = ingress_pid.is_some() || backend_pid.is_some();
    if json_mode {
        print_json_value(json!({
            "success": true,
            "data": {
                "stopped": stopped,
                "ingressStopped": ingress_pid.is_some(),
                "backendStopped": backend_pid.is_some(),
                "reason": (!stopped).then_some("not running"),
            }
        }));
    } else if stopped {
        println!("{} Dashboard stopped", color::green("✓"));
    } else {
        println!("Dashboard is not running");
    }
}

fn dashboard_argument<'a>(args: &'a [String], flag: &str) -> Result<&'a str, String> {
    let index = args
        .iter()
        .position(|argument| argument == flag)
        .ok_or_else(|| format!("Missing required dashboard ingress flag: {flag}"))?;
    args.get(index + 1)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
        .ok_or_else(|| format!("Missing value for dashboard ingress flag: {flag}"))
}

fn print_dashboard_ingress_result(result: Result<serde_json::Value, String>, json_mode: bool) {
    match result {
        Ok(data) => {
            if json_mode {
                print_json_value(json!({ "success": true, "data": data }));
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&data).unwrap_or_default()
                );
            }
        }
        Err(error) => {
            if json_mode {
                print_json_error(&error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    }
}

fn run_dashboard_ingress_command(args: &[String], json_mode: bool) {
    let action = args.get(2).map(String::as_str).unwrap_or("status");
    let result = match action {
        "status" => Ok(dashboard_ingress::dashboard_ingress_status_json()),
        "stage" => (|| {
            let expected_revision = dashboard_argument(args, "--expected-revision")?
                .parse::<u64>()
                .map_err(|_| "Invalid --expected-revision value".to_string())?;
            let generation = dashboard_argument(args, "--generation")?;
            let port = dashboard_argument(args, "--port")?
                .parse::<u16>()
                .map_err(|_| "Invalid --port value".to_string())?;
            let manifest_sha256 = dashboard_argument(args, "--manifest-sha256")?;
            dashboard_ingress::stage_dashboard_candidate(
                expected_revision,
                dashboard_ingress::DashboardBackend::new(generation, port, manifest_sha256),
            )
        })(),
        "commit" => (|| {
            let expected_revision = dashboard_argument(args, "--expected-revision")?
                .parse::<u64>()
                .map_err(|_| "Invalid --expected-revision value".to_string())?;
            let has_evidence = args.iter().any(|argument| argument == "--evidence");
            let has_handoff = args.iter().any(|argument| argument == "--handoff-id");
            if has_evidence == has_handoff {
                return Err(
                    "dashboard ingress commit requires exactly one of --evidence or --handoff-id"
                        .to_string(),
                );
            }
            if has_handoff {
                let handoff_id = dashboard_argument(args, "--handoff-id")?;
                dashboard_ingress::commit_dashboard_candidate_from_handoff(
                    expected_revision,
                    handoff_id,
                )
            } else {
                let evidence_path = dashboard_argument(args, "--evidence")?;
                let body = fs::read(evidence_path).map_err(|error| {
                    format!("Unable to read presentation evidence {evidence_path}: {error}")
                })?;
                let evidence = serde_json::from_slice(&body).map_err(|error| {
                    format!("Unable to parse presentation evidence {evidence_path}: {error}")
                })?;
                dashboard_ingress::commit_dashboard_candidate(expected_revision, evidence)
            }
        })(),
        "rollback" => (|| {
            let expected_revision = dashboard_argument(args, "--expected-revision")?
                .parse::<u64>()
                .map_err(|_| "Invalid --expected-revision value".to_string())?;
            let generation = dashboard_argument(args, "--generation")?;
            dashboard_ingress::rollback_dashboard_candidate(expected_revision, generation)
        })(),
        unknown => Err(format!("Unknown dashboard ingress action: {unknown}")),
    };
    print_dashboard_ingress_result(result, json_mode);
}

fn run_close_all(flags: &Flags) {
    let socket_dir = get_socket_dir();
    let mut sessions: Vec<(String, VerifiedProcessTermination)> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();

    if let Ok(entries) = fs::read_dir(&socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(session_name) = close_all_session_from_metadata_name(&name, ".pid") {
                let pid_path = socket_dir.join(&name);
                let pid = match fs::read_to_string(&pid_path)
                    .ok()
                    .and_then(|value| value.trim().parse::<u32>().ok())
                {
                    Some(pid) => pid,
                    None => {
                        failed.push((
                            session_name.to_string(),
                            "daemon PID metadata is unreadable; preserving evidence".to_string(),
                        ));
                        continue;
                    }
                };
                let identity = match load_daemon_process_identity(session_name) {
                    Ok(identity) if identity.pid == pid => identity,
                    Ok(identity) => {
                        failed.push((
                            session_name.to_string(),
                            format!(
                                "daemon process identity records PID {} but PID metadata records {}; preserving evidence",
                                identity.pid, pid
                            ),
                        ));
                        continue;
                    }
                    Err(error) => {
                        failed.push((session_name.to_string(), error));
                        continue;
                    }
                };
                match VerifiedProcessTermination::open(&identity) {
                    Ok(Some(process)) => sessions.push((session_name.to_string(), process)),
                    Ok(None) => cleanup_stale_files(session_name),
                    Err(error) => failed.push((session_name.to_string(), error)),
                }
            }
        }
    }

    // Also scan for orphaned .sock files without corresponding .pid files
    #[cfg(unix)]
    if let Ok(entries) = fs::read_dir(&socket_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(session_name) = close_all_session_from_metadata_name(&name, ".sock") {
                let pid_path = socket_dir.join(format!("{}.pid", session_name));
                if !pid_path.exists() {
                    failed.push((
                        session_name.to_string(),
                        "daemon socket has no PID or process identity; preserving evidence"
                            .to_string(),
                    ));
                }
            }
        }
    }

    if sessions.is_empty() && failed.is_empty() {
        if flags.json {
            print_json_value(json!({
                "success": true,
                "data": { "closed": 0, "sessions": [] },
            }));
        } else {
            println!("No active sessions");
        }
        return;
    }

    let mut closed: Vec<String> = Vec::new();

    for (session, process) in &sessions {
        let cmd = json!({ "id": gen_id(), "action": "close" });
        match send_command(cmd, session) {
            Ok(resp) if resp.success => closed.push(session.clone()),
            Ok(resp) => {
                let err = resp.error.unwrap_or_else(|| "Unknown error".to_string());
                failed.push((session.clone(), err));
            }
            Err(command_error) => match process.signal(VerifiedProcessSignal::Kill) {
                Ok(_) => {
                    cleanup_stale_files(session);
                    closed.push(session.clone());
                }
                Err(identity_error) => failed.push((
                    session.clone(),
                    format!(
                        "daemon was unreachable ({command_error}); verified termination refused: {identity_error}"
                    ),
                )),
            }
        }
    }

    if flags.json {
        print_json_value(json!({
            "success": failed.is_empty(),
            "data": {
                "closed": closed.len(),
                "sessions": closed,
                "failed": failed.iter().map(|(s, e)| json!({"session": s, "error": e})).collect::<Vec<_>>(),
            },
        }));
    } else {
        for s in &closed {
            println!("{} Closed session: {}", color::green("✓"), s);
        }
        for (s, e) in &failed {
            eprintln!("{} Failed to close {}: {}", color::error_indicator(), s, e);
        }
        if closed.is_empty() && !failed.is_empty() {
            exit(1);
        }
    }

    if !failed.is_empty() {
        exit(1);
    }
}

fn close_all_session_from_metadata_name<'a>(name: &'a str, suffix: &str) -> Option<&'a str> {
    let session_name = name.strip_suffix(suffix)?;
    if session_name.is_empty() || session_name == runtime_host::RUNTIME_HOST_ENDPOINT_KEY {
        None
    } else {
        Some(session_name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CloseScopeIssue {
    code: &'static str,
    message: &'static str,
    suggestion: String,
}

fn close_all_scope_issue(flags: &Flags) -> Option<CloseScopeIssue> {
    flags.cli_session.then(|| CloseScopeIssue {
        code: "explicit_session_with_global_close",
        message: "close --all is global and cannot be combined with an explicit --session",
        suggestion: format!(
            "Use `agent-browser --session {} close` to close only that session",
            flags.session
        ),
    })
}

fn print_close_scope_issue(issue: &CloseScopeIssue, json_mode: bool) {
    if json_mode {
        print_json_value(json!({
            "success": false,
            "error": issue.message,
            "type": "usage_error",
            "code": issue.code,
            "suggestion": issue.suggestion,
        }));
    } else {
        eprintln!("{} {}", color::error_indicator(), issue.message);
        eprintln!("{}", issue.suggestion);
    }
}

fn force_close_session_from_metadata(session: &str) -> Result<bool, String> {
    if session == runtime_host::RUNTIME_HOST_ENDPOINT_KEY {
        return Err(
            "refusing to close shared runtime-host control metadata as a browser lane".to_string(),
        );
    }
    native::remote_view::open::chromiumq::require_legacy_browser_closed(session)?;
    let pid_path = get_socket_dir().join(format!("{}.pid", session));
    let pid = fs::read_to_string(&pid_path)
        .ok()
        .and_then(|value| value.trim().parse::<u32>().ok());
    let Some(pid) = pid else {
        cleanup_stale_files(session);
        return Ok(true);
    };

    let identity = load_daemon_process_identity(session)?;
    if identity.pid != pid {
        return Err(format!(
            "daemon process identity records PID {} but PID metadata records {}; preserving evidence",
            identity.pid, pid
        ));
    }
    let Some(process) = VerifiedProcessTermination::open(&identity)? else {
        cleanup_stale_files(session);
        return Ok(true);
    };
    process.signal(VerifiedProcessSignal::Kill)?;
    cleanup_stale_files(session);
    Ok(true)
}

fn exit_close_identity_failure(error: &str, json_mode: bool) -> ! {
    if json_mode {
        print_json_value(json!({
            "success": false,
            "error": error,
            "type": "process_identity_error",
        }));
    } else {
        eprintln!("{} {}", color::error_indicator(), error);
    }
    exit(1)
}

enum AttachmentRecovery<'a> {
    Help,
    Run {
        session: &'a str,
        handoff: Option<&'a str>,
    },
}

/// Parse this local owner command before generic browser-lane startup.
fn attachment_recovery_args(
    args: &[String],
) -> Option<Result<AttachmentRecovery<'_>, &'static str>> {
    const USAGE: &str =
        "usage: agent-browser --session <s> recover-attachment [--handoff <id>] --json";
    let (session, options) = match args {
        [flag, session, command, options @ ..]
            if flag == "--session" && command == "recover-attachment" =>
        {
            (Some(session.as_str()), options)
        }
        [command, options @ ..] if command == "recover-attachment" => (None, options),
        _ => return None,
    };
    if matches!(options, [flag] if flag == "--help" || flag == "-h") {
        return Some(Ok(AttachmentRecovery::Help));
    }
    let Some(session) = session.filter(|name| crate::validation::is_valid_session_name(name))
    else {
        return Some(Err(USAGE));
    };
    let handoff = match options {
        [json] if json == "--json" => None,
        [flag, handoff, json]
            if flag == "--handoff"
                && json == "--json"
                && !handoff.is_empty()
                && handoff
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) =>
        {
            Some(handoff.as_str())
        }
        _ => return Some(Err(USAGE)),
    };
    Some(Ok(AttachmentRecovery::Run { session, handoff }))
}

fn run_attachment_recovery(session: &str, handoff: Option<&str>) {
    match native::remote_view::open::chromiumq::recovery::recover(session, handoff) {
        Ok(result) => println!("{result}"),
        Err(error) => {
            print_json_error(error);
            exit(2);
        }
    }
}

fn main() {
    let mut local_args = env::args_os().skip(1);
    let first = local_args.next();
    if first.as_deref() == Some(std::ffi::OsStr::new("mcp")) {
        match local_args
            .next()
            .as_deref()
            .and_then(std::ffi::OsStr::to_str)
        {
            Some("serve-restricted") => {
                let args = env::args().skip(1).collect::<Vec<_>>();
                exit(mcp::run_mcp_command(
                    &args,
                    false,
                    "default",
                    false,
                    &native::service_model::ServiceState::default(),
                ));
            }
            Some("serve") => {
                let options = local_args.collect::<Vec<_>>();
                if !options.is_empty()
                    && options.as_slice() != ["--help"]
                    && options.as_slice() != ["-h"]
                {
                    eprintln!("Unknown mcp serve argument");
                    exit(1);
                }
            }
            _ => {}
        }
    }
    let mut local_args = env::args_os().skip(2);
    // Keep the local viewer out of daemon, install, and global flag handling.
    if first.as_deref() == Some(std::ffi::OsStr::new("desktop"))
        && local_args.next().as_deref() == Some(std::ffi::OsStr::new("view"))
    {
        let options = local_args
            .map(std::ffi::OsString::into_string)
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|_| {
                eprintln!("desktop_view_invalid_option_encoding");
                exit(2);
            });
        stream_view::run_desktop(&options);
        return;
    }

    if env::args_os().skip(1).any(|arg| arg == "--qualify-only") {
        workstation_install::run_qualify_only(env::args_os().skip(1));
    }

    if first.as_deref() == Some(std::ffi::OsStr::new("sanitize")) {
        exit(sanitize_audit::run(local_args));
    }

    if let Err(error) = agent_browser_cdp::client::install_native_restriction_factory(
        native::guarded_broker::private_receiver::default_fence,
    ) {
        eprintln!("{error}");
        exit(1);
    }

    let args: Vec<String> = env::args().skip(1).collect();
    // The systemd condition is read-only even if service-mode variables
    // are present. Dispatch before loading the workstation environment.
    if matches!(args.as_slice(), [command, scope, operation, ..]
        if command == "install" && scope == "workstation" && operation == "hold-status")
    {
        if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
        {
            print_command_help("install");
        } else {
            workstation_install::run_workstation_command(&args);
        }
        return;
    }
    #[cfg(target_os = "linux")]
    if let Some(desktop_args) = match args.as_slice() {
        [command, rest @ ..] if command == "desktops" => Some(rest),
        [json, command, rest @ ..] if json == "--json" && command == "desktops" => Some(rest),
        _ => None,
    } {
        match desktop_args {
            [flag] if flag == "-h" || flag == "--help" => {
                print_command_help("desktops");
            }
            [] | [_] if desktop_args.first().is_none_or(|flag| flag == "--json") => {
                match native::desktop_inventory::status() {
                    Ok(report) => println!("{report:#}"),
                    Err(error) => {
                        eprintln!("{error}");
                        exit(1);
                    }
                }
            }
            _ => {
                eprintln!("Usage: agent-browser desktops [--json]");
                exit(2);
            }
        }
        return;
    }
    if let Some(recovery) = attachment_recovery_args(&args) {
        match recovery {
            Ok(AttachmentRecovery::Help) => {
                print_command_help("recover-attachment");
            }
            Ok(AttachmentRecovery::Run { session, handoff }) => {
                run_attachment_recovery(session, handoff);
            }
            Err(error) => {
                print_json_error(error);
                exit(2);
            }
        }
        return;
    }
    if args.first().is_some_and(|arg| arg == "chromiumq") {
        use native::remote_view::open::chromiumq;
        if matches!(args.get(1).map(String::as_str), Some("--help" | "-h")) && args.len() == 2 {
            print_command_help("chromiumq");
            return;
        }
        if args.get(1).is_some_and(|arg| arg == "check") {
            let result = match args.as_slice() {
                [_, _, store_flag, store, targets_flag, targets]
                    if store_flag == "--store" && targets_flag == "--targets" =>
                {
                    chromiumq::check_store_copy(
                        std::path::Path::new(store),
                        std::path::Path::new(targets),
                    )
                }
                _ => Err(
                    "usage: agent-browser chromiumq check --store <copy.sqlite> --targets <file>"
                        .into(),
                ),
            };
            match result {
                Ok((trace, attachable)) => {
                    println!("{trace}");
                    if !attachable {
                        exit(2);
                    }
                }
                Err(error) => {
                    eprintln!("{error}");
                    exit(2);
                }
            }
            return;
        }
        if args.len() == 2 && args[1] == "--check" {
            match agent_env::load_env_file()
                .map_err(|error| error.to_string())
                .and_then(|_| chromiumq::check())
            {
                Ok(plan) => println!("{plan}"),
                Err(error) => {
                    eprintln!("{error}");
                    exit(2);
                }
            }
            return;
        }
        let json_mode = args.get(1).is_some_and(|arg| arg == "--json") && args.len() == 2;
        let result = if args.len() == 1 || json_mode {
            agent_env::load_env_file()
                .map_err(|error| error.to_string())
                .and_then(|_| chromiumq::request(&parse_flags(&[])))
        } else {
            Err("chromiumq_invalid_arguments: use agent-browser chromiumq --help".into())
        };
        match result {
            Ok(data) => {
                if json_mode {
                    println!("{data}");
                } else if let Some(viewer) = data["viewerUrl"].as_str() {
                    println!("{viewer}");
                }
                exit(if data["status"] == "attached" { 3 } else { 0 });
            }
            Err(error) => {
                if json_mode {
                    print_json_error(error);
                } else {
                    eprintln!("{error}");
                }
                exit(2);
            }
        }
    }
    let (clean, no_launch) = flags::clean_args_with_no_launch(&args);
    if matches!(clean.as_slice(), [command, subcommand, ..]
        if command == "mcp" && subcommand == "serve-restricted")
    {
        eprintln!("Use mcp serve-restricted with optional --allow-local-origin arguments");
        exit(1);
    }
    if let [command, subcommand, options @ ..] = clean.as_slice() {
        if command == "stream" && subcommand == "view" {
            stream_view::run(&args, options);
            return;
        }
    }
    if no_launch {
        if let Err(error) = agent_env::load_env_file() {
            eprintln!("{} {}", color::warning_indicator(), error);
        }
        let flags = parse_flags(&args);
        let command = parse_cli_command_or_exit(&clean, &flags, true);
        if command["action"] == "batch" {
            run_cli_batch(&command, &flags, true);
        } else {
            let action = command["action"].as_str().map(str::to_owned);
            let response = match send_cli_command(command, &flags, true) {
                Ok(response) => response,
                Err(error) => connection::Response {
                    success: false,
                    error: Some(error),
                    ..Default::default()
                },
            };
            print_response_with_opts(
                &response,
                action.as_deref(),
                &OutputOptions::from_flags(&flags),
            );
            if !response.success {
                exit(1);
            }
        }
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use native::guarded_broker::private_receiver::massive_handoff;
        if env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new(massive_handoff::ENTRY)) {
            // No qualified launch producer is bound to this private entry yet.
            print!("{}", massive_handoff::HOLD);
            exit(78);
        }
    }

    #[cfg(target_os = "linux")]
    if let Some(result) = process_identity::run_namespace_observer_entry(
        &env::args().collect::<Vec<_>>(),
    )
    .or_else(|| {
        native::remote_view::display_owner::run_namespace_observer_entry(
            &env::args().collect::<Vec<_>>(),
        )
    }) {
        if let Err(error) = result {
            eprintln!("{error}");
            exit(1);
        }
        return;
    }
    // Rust ignores SIGPIPE by default, causing println! to panic on broken pipes.
    // Reset to SIG_DFL so the OS terminates the process cleanly instead.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    if env::args_os()
        .skip(1)
        .take(3)
        .eq(["install", "transactions", "preflight"])
    {
        workstation_install::run_transaction_preflight();
    }

    let mut entry_args = env::args_os().skip(1);
    if entry_args.next().is_some_and(|arg| arg == "install")
        && entry_args.next().is_some_and(|arg| arg == "doctor")
        && workstation_install::stable_path_preflight::run_if_requested(
            &env::args().skip(1).collect::<Vec<_>>(),
        )
    {
        return;
    }

    // The one-shot authority bootstrap is entered only by the interactive
    // privileged installer. It is deliberately not exposed through the
    // passwordless helper and runs before user-scoped environment loading.
    #[cfg(target_os = "linux")]
    if let Ok(value) =
        env::var(agent_browser_lease_authority::LEASE_AUTHORITY_BOOTSTRAP_PROCESS_ENV)
    {
        if value != "1" {
            eprintln!("lease_authority_bootstrap_process_marker_invalid");
            exit(1);
        }
        if let Err(error) = agent_browser_lease_authority::run_linux_lease_authority_bootstrap() {
            eprintln!("{error}");
            exit(1);
        }
        return;
    }

    // The protected lease-authority service is entered only from the root
    // system unit. Dispatch happens before user-scoped environment loading so
    // a repository or home .env file cannot configure the authority process.
    #[cfg(target_os = "linux")]
    if let Ok(value) = env::var(agent_browser_lease_authority::LEASE_AUTHORITY_SERVICE_PROCESS_ENV)
    {
        if value != "1" {
            eprintln!("lease_authority_service_process_marker_invalid");
            exit(1);
        }
        if let Err(error) = agent_browser_lease_authority::run_linux_lease_authority_service() {
            eprintln!("{error}");
            exit(1);
        }
        return;
    }

    // Prevent MSYS/Git Bash path translation from mangling arguments
    #[cfg(windows)]
    {
        env::set_var("MSYS_NO_PATHCONV", "1");
        env::set_var("MSYS2_ARG_CONV_EXCL", "*");
    }

    // This command uses an explicit CDP endpoint and public route inventory.
    // Dispatch before loading the shared environment or entering a daemon lane.
    let mut viewer_args = env::args().skip(1).filter(|arg| arg != "--json");
    if viewer_args.next().as_deref() == Some("remote-view")
        && viewer_args.next().as_deref() == Some("open-viewers")
    {
        let args: Vec<_> = viewer_args.collect();
        if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
        {
            print_command_help("remote-view open-viewers");
            return;
        }
        let cdp = match args.as_slice() {
            [key, endpoint] if key == "--cdp" => Some(endpoint.as_str()),
            _ => None,
        };
        if let Err(error) = remote_view_open_viewers::run(cdp) {
            eprintln!("{error}");
            exit(1);
        }
        return;
    }

    if let Err(err) = agent_env::load_env_file() {
        if !env::args().any(|arg| arg == "--help" || arg == "-h") {
            eprintln!("{} {}", color::warning_indicator(), err);
        }
    }

    // One admitted runtime-host process owns all logical browser lanes. New
    // binaries no longer accept the legacy per-session daemon entry point.
    if env::var(runtime_host::RUNTIME_HOST_PROCESS_ENV).is_ok() {
        // Ignore SIGPIPE so the daemon isn't killed when the parent drops
        // the piped stderr handle after confirming the daemon is ready.
        #[cfg(unix)]
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let session = env::var("AGENT_BROWSER_SESSION").unwrap_or_else(|_| "default".to_string());
        let rt = native::daemon::build_runtime(
            std::thread::available_parallelism()
                .map(std::num::NonZeroUsize::get)
                .unwrap_or(1),
        )
        .expect("Failed to create tokio runtime");
        rt.block_on(native::daemon::run_daemon(&session));
        return;
    }
    if env::var("AGENT_BROWSER_DAEMON").is_ok() {
        eprintln!(
            "{} legacy per-session daemon launch is retired; use an admitted runtime host",
            color::error_indicator()
        );
        exit(1);
    }

    // Stable dashboard ingress mode. The ingress process survives backend
    // generation changes and resolves the selected backend per connection.
    if env::var("AGENT_BROWSER_DASHBOARD_INGRESS").is_ok() {
        let port: u16 = env::var("AGENT_BROWSER_DASHBOARD_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4848);
        let backend_port: u16 = env::var("AGENT_BROWSER_DASHBOARD_BACKEND_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .or_else(|| port.checked_add(1))
            .unwrap_or(4849);
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        rt.block_on(dashboard_ingress::run_dashboard_ingress_server(
            port,
            backend_port,
        ));
        return;
    }

    // Generation-specific dashboard backend mode.
    if env::var("AGENT_BROWSER_DASHBOARD").is_ok() {
        let port: u16 = env::var("AGENT_BROWSER_DASHBOARD_PORT")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(4848);
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        if let Err(error) = rt.block_on(native::stream::run_dashboard_server(port)) {
            eprintln!("{}", error.message());
            std::process::exit(1);
        }
        return;
    }

    // Parsing and read-only commands must not persist lifecycle observations.
    // Explicit Service reconciliation owns detached seeding-handoff refresh.
    let mut flags = parse_flags(&args);

    let has_help = args.iter().any(|a| a == "--help" || a == "-h");
    let has_version = args.iter().any(|a| a == "--version" || a == "-V");

    if has_help {
        // Help switches select this read-only path, never a command subcommand.
        let help_args: Vec<String> = clean
            .iter()
            .filter(|arg| !matches!(arg.as_str(), "--help" | "-h"))
            .cloned()
            .collect();
        if let Some(cmd) = help_args.first() {
            // Reuse read-only command parsing for unsupported subcommands.
            // Explicit stdin modes must never consume input merely for help.
            if help_args.len() > 1
                && !help_args
                    .iter()
                    .any(|arg| arg == "--stdin" || arg == "--password-stdin")
            {
                if let Err(error @ ParseError::UnknownSubcommand { .. }) =
                    parse_command(&help_args, &flags)
                {
                    let message = format!(
                        "{}\nUse agent-browser {cmd} --help for supported subcommands.",
                        error.format()
                    );
                    if flags.json {
                        print_json_error_with_type(message, "unknown_subcommand");
                    } else {
                        eprintln!("{}", color::red(&message));
                    }
                    exit(1);
                }
            }
            // Help is read-only. Reject unsupported paths before falling back
            // to a broad command listing, and focus profile creation help.
            if cmd == "runtime" {
                if let Some(subcommand) = help_args.get(1) {
                    if subcommand == "create" {
                        print_command_help("runtime create");
                        return;
                    }
                    if subcommand == "history" {
                        print_command_help("runtime history");
                        return;
                    }
                    if !["list", "status", "login", "attach", "history"]
                        .contains(&subcommand.as_str())
                    {
                        let message = format!("Unknown runtime subcommand: {subcommand}\nUse agent-browser runtime create --help to create a profile, or agent-browser runtime --help for supported commands.");
                        if flags.json {
                            print_json_error_with_type(message, "unknown_subcommand");
                        } else {
                            eprintln!("{}", color::red(&message));
                        }
                        exit(1);
                    }
                }
            }
            if print_command_help(cmd) {
                return;
            }
            let guidance = if cmd == "runtime-profile" {
                "Use agent-browser runtime create --help to create a named profile."
            } else {
                "Use agent-browser --help to list supported commands."
            };
            let message = format!("Unknown command: {cmd}\n{guidance}");
            if flags.json {
                print_json_error_with_type(message, "unknown_command");
            } else {
                eprintln!("{}", color::red(&message));
            }
            exit(1);
        }
        print_help();
        return;
    }

    if has_version {
        print_version(flags.json);
        return;
    }

    if clean.is_empty() {
        print_help();
        return;
    }

    // Candidate inspection is read-only and must never launch a browser daemon.
    if clean.first().map(|s| s.as_str()) == Some("candidate") {
        candidate::run_candidate_command(&clean, flags.json);
        return;
    }

    // Handle install separately
    if clean.first().map(|s| s.as_str()) == Some("install") {
        if clean.get(1).map(|s| s.as_str()) == Some("doctor") {
            run_install_doctor(&flags);
            return;
        }
        if clean.get(1).map(String::as_str) == Some("candidate") {
            if clean.get(2).map(String::as_str) != Some("stage") {
                workstation_install::fail("Expected install candidate stage", flags.json);
            }
            candidate::run_candidate_command(&clean[1..], flags.json);
            return;
        }
        if clean.get(1).map(|s| s.as_str()) == Some("workstation") {
            workstation_install::run_workstation_command(&args);
            return;
        }
        if clean.get(1).map(|s| s.as_str()) == Some("transactions") {
            workstation_install::run_install_transactions_command(&args);
            return;
        }
        if clean.get(1).map(|s| s.as_str()) == Some("stealthcdp-chromium") {
            let force = args.iter().any(|a| a == "--force");
            run_install_stealthcdp_chromium(force);
            return;
        }
        if args.iter().any(|arg| arg == "--remote-view-settings") {
            workstation_install::fail(
                "--remote-view-settings requires install workstation or install candidate stage",
                flags.json,
            );
        }
        let with_deps = args.iter().any(|a| a == "--with-deps" || a == "-d");
        let with_remote_view_privileges = args
            .iter()
            .any(|a| a == "--with-remote-view-privileges" || a == "--remote-view-privileges");
        run_install(with_deps, with_remote_view_privileges);
        return;
    }

    // Handle upgrade separately
    if clean.first().map(|s| s.as_str()) == Some("upgrade") {
        run_upgrade();
        return;
    }

    // Handle dashboard subcommand
    if clean.first().map(|s| s.as_str()) == Some("dashboard") {
        match clean.get(1).map(|s| s.as_str()) {
            Some("start") | None => {
                let port = clean
                    .iter()
                    .position(|a| a == "--port")
                    .and_then(|i| clean.get(i + 1))
                    .and_then(|s| s.parse::<u16>().ok())
                    .unwrap_or(4848);
                run_dashboard_start(port, flags.json);
                return;
            }
            Some("stop") => {
                run_dashboard_stop(flags.json);
                return;
            }
            Some("ingress") => {
                run_dashboard_ingress_command(&clean, flags.json);
                return;
            }
            Some(unknown) => {
                eprintln!(
                    "{} Unknown dashboard subcommand: {}",
                    color::error_indicator(),
                    unknown
                );
                exit(1);
            }
        }
    }

    // Handle profiles command (doesn't need daemon)
    if clean.first().map(|s| s.as_str()) == Some("profiles") {
        run_profiles(flags.json);
        return;
    }

    if clean.first().map(|s| s.as_str()) == Some("runtime") {
        run_runtime_command(&clean, &flags);
        return;
    }

    if clean.first().map(|s| s.as_str()) == Some("doctor") {
        match clean.get(1).map(|s| s.as_str()) {
            Some("windows-browser") => {
                windows_browser_doctor::run_windows_browser_doctor(&clean, flags.json);
                return;
            }
            Some("remote-view") => {
                exit(remote_view_doctor::run_remote_view_doctor(
                    &args, flags.json,
                ));
            }
            Some(unknown) => {
                if flags.json {
                    print_json_error(format!("Unknown doctor subcommand: {unknown}"));
                } else {
                    eprintln!(
                        "{} Unknown doctor subcommand: {}",
                        color::error_indicator(),
                        unknown
                    );
                }
                exit(1);
            }
            None => {
                if flags.json {
                    print_json_error(
                        "Usage: agent-browser doctor <windows-browser|remote-view> [options]",
                    );
                } else {
                    eprintln!(
                        "Usage: agent-browser doctor <windows-browser|remote-view> [options]"
                    );
                }
                exit(1);
            }
        }
    }

    if clean.first().map(|s| s.as_str()) == Some("setup") {
        match clean.get(1).map(|s| s.as_str()) {
            Some("windows-browser") => {
                windows_browser_setup::run_windows_browser_setup(&clean, flags.json);
                return;
            }
            Some(unknown) => {
                if flags.json {
                    print_json_error(format!("Unknown setup subcommand: {unknown}"));
                } else {
                    eprintln!(
                        "{} Unknown setup subcommand: {}",
                        color::error_indicator(),
                        unknown
                    );
                }
                exit(1);
            }
            None => {
                if flags.json {
                    print_json_error("Usage: agent-browser setup windows-browser --print-powershell [--port <port>] [--mode mirrored|nat|ssh]");
                } else {
                    eprintln!(
                        "Usage: agent-browser setup windows-browser --print-powershell [--port <port>] [--mode mirrored|nat|ssh]"
                    );
                }
                exit(1);
            }
        }
    }

    if clean.first().map(|s| s.as_str()) == Some("mcp") {
        // Keep server subcommand arguments intact. The global CLI parser
        // otherwise strips flags such as --profile or --headed before dispatch.
        let server_args = args
            .windows(2)
            .position(|pair| {
                pair[0] == "mcp" && matches!(pair[1].as_str(), "serve" | "serve-restricted")
            })
            .map(|index| &args[index..]);
        exit(mcp::run_mcp_command(
            server_args.unwrap_or(&clean),
            flags.json,
            &flags.session,
            flags.session_is_explicit,
            &flags.configured_service_state,
        ));
    }

    // Handle session separately (doesn't need daemon)
    if clean.first().map(|s| s.as_str()) == Some("session") {
        if clean.get(1).map(String::as_str) == Some("supervisor") {
            exit(session_supervisor::run_session_supervisor(
                &args, flags.json,
            ));
        }
        run_session(&clean, &flags.session, flags.json);
        return;
    }

    // Handle close --all: close all active sessions
    if matches!(
        clean.first().map(|s| s.as_str()),
        Some("close") | Some("quit") | Some("exit")
    ) && clean.iter().any(|a| a == "--all")
    {
        if let Some(issue) = close_all_scope_issue(&flags) {
            print_close_scope_issue(&issue, flags.json);
            exit(2);
        }
        run_close_all(&flags);
        return;
    }

    // Handle chat command
    if clean.first().map(|s| s.as_str()) == Some("chat") {
        let message = if clean.len() > 1 {
            Some(clean[1..].join(" "))
        } else {
            None
        };
        chat::run_chat(&flags, message);
        return;
    }

    let mut cmd = parse_cli_command_or_exit(&clean, &flags, false);
    if cmd["action"] == "remote_view_open"
        && native::remote_view::open::remote_view_open_dry_run(&cmd)
        && (native::browser_session_remote_view::remote_view_settings_present()
            || native::browser_session_host::requests_native_chromiumq(&cmd))
    {
        let name = cmd["sessionName"].as_str().unwrap_or(&flags.session);
        print_dashboard_ingress_result(
            native::browser_session_host::native_remote_view_open_plan(
                &cmd,
                name,
                &flags.browser_build_manifest_status,
            ),
            flags.json,
        );
        return;
    }

    apply_runtime_admission_claim_from_sources(
        &mut cmd,
        env::var(crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_ID_ENV).ok(),
        env::var(crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV).ok(),
        &flags.session,
        flags.runtime_profile.as_deref(),
    );

    if cmd["action"] == "viewport_release" {
        let response = connection::send_to_current_existing_daemon(cmd, &flags.session)
            .unwrap_or_else(|error| connection::Response {
                success: false,
                error: Some(error),
                ..Default::default()
            });
        print_response_with_opts(
            &response,
            Some("viewport_release"),
            &OutputOptions::from_flags(&flags),
        );
        if !response.success {
            exit(1);
        }
        return;
    }

    if cmd["action"] == "runtime_adopt" {
        let result = (|| {
            if !flags.session_is_explicit {
                return Err("runtime_adopt_explicit_session_required".into());
            }
            let options = DaemonOptions {
                profile: None,
                runtime_profile: None,
                executable_path: None,
                provider: None,
                cdp: None,
                auto_connect: false,
                service_reconcile_interval_ms: Some(0),
                service_monitor_interval_ms: Some(0),
                ..DaemonOptions::from_flags(&flags)
            };
            let drain = runtime_adoption::runtime_admission_drain_path()?;
            runtime_adoption::require_runtime_admission(&drain, "runtime_adopt", &cmd)?;
            match connection::prepare_daemon_for_adoption(&flags.session, &options)? {
                Some(nonce) => cmd["_adoptStartupNonce"] = json!(nonce),
                None => cmd[connection::REGISTERED_ADOPTION_HOST_FIELD] = json!(true),
            }
            let response = connection::send_command_once(&cmd, &flags.session)?;
            if !response.success {
                return Err(response
                    .error
                    .unwrap_or_else(|| "runtime_adopt_failed".into()));
            }
            response
                .data
                .ok_or_else(|| "runtime_adopt_result_missing".into())
        })();
        print_dashboard_ingress_result(result, flags.json);
        return;
    }

    let authority_selected_session = match cmd.get("action").and_then(|value| value.as_str()) {
        Some("service_profile_acquire") => {
            native::service_profile_acquisition::profile_acquisition_daemon_route(&cmd).map(Some)
        }
        Some("service_profile_recovery_apply" | "service_profile_repair_apply") => {
            native::service_profile_acquisition::profile_recovery_apply_daemon_route(&cmd).map(Some)
        }
        _ => Ok(None),
    };
    if let Some(session) = match authority_selected_session {
        Ok(session) => session,
        Err(error) => {
            if flags.json {
                print_json_error(&error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    } {
        flags.session = session;
    }
    let routed = apply_browser_session_manager_route(&mut cmd, &flags);
    if (routed
        && (cmd["action"] == "window_new"
            || native::browser_session_host::has_explicit_tab_close_selector(&cmd)))
        || cmd["action"] == "browser_session_tab_reconcile"
    {
        let output_action = match cmd["action"].as_str() {
            Some("window_new") => "window_new",
            Some("tab_close") => "tab_close",
            _ => "browser_session_tab_reconcile",
        };
        let response =
            send_cli_command(cmd, &flags, false).unwrap_or_else(|error| connection::Response {
                success: false,
                error: Some(error),
                ..Default::default()
            });
        print_response_with_opts(
            &response,
            Some(output_action),
            &OutputOptions::from_flags(&flags),
        );
        if !response.success {
            exit(1);
        }
        return;
    }

    if cmd["action"] == "tab_new" {
        let name = native::browser_session_host::managed_command_session_name(&flags.session, &cmd);
        if let Err(error) = native::browser_session_host::admit_tab_new_fallback(&name) {
            if flags.json {
                print_json_error(&error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    }

    if cmd["action"] == "retained_manager_effect_policy" {
        let result =
            connection::inspect_manager_effect_policy(&cmd, &flags.session).and_then(|response| {
                if response.success {
                    response
                        .data
                        .ok_or_else(|| "manager_effect_policy_result_missing".to_string())
                } else {
                    Err(response
                        .error
                        .unwrap_or_else(|| "manager_effect_policy_failed".into()))
                }
            });
        match result {
            Ok(data) => print_json_value(json!({"success":true,"data":data})),
            Err(error) => {
                print_json_error(&error);
                exit(1);
            }
        }
        return;
    }

    if cmd["action"] == "retained_owner_prepare" {
        connection::register_runtime_lane_config(
            &flags.session,
            retained_owner_lane_config(&flags, cmd["request"]["scope"]["profileId"].as_str()),
        );
        match connection::prepare_retained_owner(&cmd, &flags.session) {
            Ok(response) => {
                let succeeded = response.success;
                // Preserve the server's partial-stage data even on refusal.
                print_json_value(json!({"id":response.id,"success":response.success,
                    "data":response.data,"error":response.error}));
                if !succeeded {
                    exit(1);
                }
            }
            Err(error) => {
                // A missing/uncertain reply cannot undo construction that the
                // host may already have completed. Never invite a retry.
                print_json_value(json!({"success":false,"error":error,"data":{
                    "schemaVersion":native::retained_owner_prepare::RESULT_SCHEMA,
                    "stage":"transport","partialStatePossible":true,
                    "responseUncertain":true,"rollbackPerformed":false,
                    "admissionGranted":false
                }}));
                exit(1);
            }
        }
        return;
    }

    // Owner admission never starts/reconnects a daemon or enters the legacy
    // close/force/retry paths. An uncertain response is original-readback only.
    if matches!(
        cmd["action"].as_str(),
        Some("browser_session_admit_service" | "retained_owner_admission_inspect")
    ) {
        let result = if cmd["action"] == "retained_owner_admission_inspect" {
            native::retained_owner_admission::default_receipt_root().and_then(|root| {
                native::retained_owner_admission::inspect(
                    &root,
                    cmd["admissionId"].as_str().unwrap_or(""),
                )
            })
        } else if !daemon_ready(&flags.session) {
            Err("retained_admission_existing_daemon_not_ready".into())
        } else {
            // Commit an actual original-name lane through the normal native
            // constructor, without ensure_daemon or a preliminary client.
            // Preserve CLI policy restrictions and keep background work off.
            connection::register_runtime_lane_config(
                &flags.session,
                retained_owner_lane_config(&flags, cmd["request"]["profileId"].as_str()),
            );
            connection::send_command_once(&cmd, &flags.session).and_then(|response| {
                if response.success {
                    response
                        .data
                        .ok_or_else(|| "retained_admission_result_missing".into())
                } else {
                    Err(response
                        .error
                        .unwrap_or_else(|| "retained_admission_failed".into()))
                }
            })
        };
        match result {
            Ok(data) => print_json_value(json!({"success":true,"data":data})),
            Err(error) => {
                print_json_error(&error);
                exit(1);
            }
        }
        return;
    }

    // Handle --password-stdin for auth save
    if cmd.get("action").and_then(|v| v.as_str()) == Some("auth_save") {
        if cmd.get("password").is_some() {
            eprintln!(
                "{} Passwords on the command line may be visible in process listings and shell history. Use --password-stdin instead.",
                color::warning_indicator()
            );
        }
        if cmd
            .get("passwordStdin")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let mut pass = String::new();
            if std::io::stdin().read_line(&mut pass).is_err() || pass.is_empty() {
                eprintln!(
                    "{} Failed to read password from stdin",
                    color::error_indicator()
                );
                exit(1);
            }
            let pass = pass.trim_end_matches('\n').trim_end_matches('\r');
            if pass.is_empty() {
                eprintln!("{} Password from stdin is empty", color::error_indicator());
                exit(1);
            }
            cmd["password"] = json!(pass);
            cmd.as_object_mut().unwrap().remove("passwordStdin");
        }
    }

    // Validate session name before starting daemon
    if let Some(ref name) = flags.session_name {
        if !validation::is_valid_session_name(name) {
            let msg = validation::session_name_error(name);
            if flags.json {
                print_json_error_with_type(msg, "invalid_session_name");
            } else {
                eprintln!("{} {}", color::error_indicator(), msg);
            }
            exit(1);
        }
    }

    // Handle state management commands locally — these are pure file operations
    // that don't need a daemon, avoiding an unnecessary daemon startup that
    // would lack runtime config like session_name.
    if let Some(result) = native::state::dispatch_state_command(&cmd) {
        let action = cmd.get("action").and_then(|v| v.as_str());
        let resp = match result {
            Ok(data) => connection::Response {
                id: None,
                failure: None,
                terminal_outcome: None,
                success: true,
                data: Some(data),
                error: None,
                warning: None,
            },
            Err(e) => connection::Response {
                id: None,
                failure: None,
                terminal_outcome: None,
                success: false,
                data: None,
                error: Some(e),
                warning: None,
            },
        };
        let output_opts = OutputOptions::from_flags(&flags);
        output::print_response_with_opts(&resp, action, &output_opts);
        if !resp.success {
            exit(1);
        }
        return;
    }

    // Local operator maintenance never routes through consumer service ingress.
    if let Some(result) = native::service_connection_reconcile::dispatch(&cmd) {
        let response = match result {
            Ok(data) => connection::Response {
                success: true,
                data: Some(data),
                ..Default::default()
            },
            Err(error) => connection::Response {
                error: Some(error),
                ..Default::default()
            },
        };
        output::print_response_with_opts(
            &response,
            Some("service_connections_reconcile"),
            &OutputOptions::from_flags(&flags),
        );
        if !response.success {
            exit(1);
        }
        return;
    }

    // Validate an explicitly selected Service State file before any daemon or
    // default-store path. The receipt binds the exact bytes to this executable.
    if let Some(result) = native::service_state_validation::dispatch_service_state_validation(&cmd)
    {
        let action = cmd.get("action").and_then(|value| value.as_str());
        let resp = match result {
            Ok(receipt) => {
                let success = receipt.accepted;
                let error = receipt
                    .error
                    .as_ref()
                    .map(|validation_error| validation_error.message.clone());
                connection::Response {
                    id: None,
                    failure: None,
                    terminal_outcome: None,
                    success,
                    data: serde_json::to_value(receipt).ok(),
                    error,
                    warning: None,
                }
            }
            Err(error) => connection::Response {
                id: None,
                failure: None,
                terminal_outcome: None,
                success: false,
                data: None,
                error: Some(error),
                warning: None,
            },
        };
        output::print_response_with_opts(&resp, action, &OutputOptions::from_flags(&flags));
        if !resp.success {
            exit(1);
        }
        return;
    }

    if !command_skips_browser_launch_for_prestart(&cmd)
        && !connection::daemon_startup_ready(&flags.session)
    {
        cmd["serviceState"] = json!(flags.service_state.clone());
    }

    if command_executes_locally_before_daemon(&cmd) {
        let action = cmd.get("action").and_then(|value| value.as_str());
        let rt = tokio::runtime::Runtime::new().expect("Failed to create tokio runtime");
        let mut state = native::action_runtime::DaemonState::new();
        let raw = rt.block_on(native::actions::execute_command(&cmd, &mut state));
        let resp = connection::Response {
            id: raw
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string),
            failure: raw.get("failure").cloned(),
            terminal_outcome: raw.get("terminalOutcome").cloned(),
            success: raw
                .get("success")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
            data: raw.get("data").cloned(),
            error: raw
                .get("error")
                .and_then(|value| value.as_str())
                .map(str::to_string),
            warning: raw
                .get("warning")
                .and_then(|value| value.as_str())
                .map(str::to_string),
        };
        let output_opts = OutputOptions::from_flags(&flags);
        output::print_response_with_opts(&resp, action, &output_opts);
        if !resp.success {
            exit(1);
        }
        return;
    }

    if command_targets_existing_daemon_before_prestart(&cmd) && !daemon_ready(&flags.session) {
        match force_close_session_from_metadata(&flags.session) {
            Ok(true) => {
                let resp = connection::Response {
                    id: None,
                    failure: None,
                    terminal_outcome: None,
                    success: true,
                    data: Some(json!({
                        "closed": true,
                        "forced": true,
                        "reason": "existing_daemon_not_ready",
                    })),
                    error: None,
                    warning: Some(
                        "Closed stale session metadata before daemon prestart".to_string(),
                    ),
                };
                let action = cmd.get("action").and_then(|value| value.as_str());
                let output_opts = OutputOptions::from_flags(&flags);
                if flags.json {
                    print_json_value(json!({
                        "success": true,
                        "data": resp.data,
                        "error": null,
                        "warning": resp.warning,
                    }));
                } else {
                    print_response_with_opts(&resp, action, &output_opts);
                }
                return;
            }
            Ok(false) => {}
            Err(error) => exit_close_identity_failure(&error, flags.json),
        }
    }

    if command_targets_existing_daemon_before_prestart(&cmd) && daemon_ready(&flags.session) {
        let action = cmd.get("action").and_then(|value| value.as_str());
        let output_opts = OutputOptions::from_flags(&flags);
        match send_command(cmd.clone(), &flags.session) {
            Ok(resp) => {
                if action == Some("close")
                    && !resp.success
                    && resp.error.as_deref() == Some("Unauthorized daemon command")
                {
                    match force_close_session_from_metadata(&flags.session) {
                        Ok(true) => {
                            let resp = connection::Response {
                                id: None,
                                failure: None,
                                terminal_outcome: None,
                                success: true,
                                data: Some(json!({
                                    "closed": true,
                                    "forced": true,
                                    "reason": "unauthorized_daemon_command",
                                })),
                                error: None,
                                warning: Some(
                                    "Closed stale session metadata after daemon auth failed"
                                        .to_string(),
                                ),
                            };
                            if flags.json {
                                print_json_value(json!({
                                    "success": true,
                                    "data": resp.data,
                                    "error": null,
                                    "warning": resp.warning,
                                }));
                            } else {
                                print_response_with_opts(&resp, action, &output_opts);
                            }
                            return;
                        }
                        Ok(false) => {}
                        Err(error) => exit_close_identity_failure(&error, flags.json),
                    }
                }
                if flags.json {
                    print_json_value(json!({
                        "success": resp.success,
                        "data": resp.data,
                        "error": resp.error,
                    }));
                } else {
                    print_response_with_opts(&resp, action, &output_opts);
                }
                if !resp.success {
                    exit(1);
                }
                return;
            }
            Err(_) => {
                if action == Some("close") {
                    match force_close_session_from_metadata(&flags.session) {
                        Ok(true) => {
                            let resp = connection::Response {
                                id: None,
                                failure: None,
                                terminal_outcome: None,
                                success: true,
                                data: Some(json!({
                                    "closed": true,
                                    "forced": true,
                                    "reason": "existing_daemon_unreachable",
                                })),
                                error: None,
                                warning: Some(
                                    "Closed stale session metadata after daemon connection failed"
                                        .to_string(),
                                ),
                            };
                            if flags.json {
                                print_json_value(json!({
                                    "success": true,
                                    "data": resp.data,
                                    "error": null,
                                    "warning": resp.warning,
                                }));
                            } else {
                                print_response_with_opts(&resp, action, &output_opts);
                            }
                            return;
                        }
                        Ok(false) => {}
                        Err(error) => exit_close_identity_failure(&error, flags.json),
                    }
                }
                // Fall through to the normal daemon prestart path. This keeps
                // token-missing or mid-shutdown sessions repairable when there
                // is no explicit stale metadata to clean up.
            }
        }
    }

    // Parse proxy URL to separate server from credentials for the daemon.
    let (proxy_server, proxy_username, proxy_password) = if let Some(ref proxy_str) = flags.proxy {
        let parsed = parse_proxy(proxy_str);
        (Some(parsed.server), parsed.username, parsed.password)
    } else {
        (None, None, None)
    };
    let keychain_password = env::var("AGENT_BROWSER_KEYCHAIN_PASSWORD").ok();
    let use_real_keychain = env::var("AGENT_BROWSER_USE_REAL_KEYCHAIN")
        .is_ok_and(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | ""))
        || keychain_password.is_some();
    if !command_skips_browser_launch_for_prestart(&cmd) {
        use native::service_store::ServiceStateRepository;
        let continuity = native::service_store::LockedServiceStateRepository::default_json()
            .and_then(|repository| repository.load_snapshot())
            .and_then(|state| apply_existing_lane_profile_to_flags(&mut flags, &cmd, &state));
        if let Err(error) = continuity {
            if flags.json {
                print_json_error(error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    }
    let (selected_runtime_profile, selected_profile) = daemon_launch_profiles(&flags);
    let live_runtime_status = if flags.cdp.is_none() && flags.provider.is_none() {
        selected_runtime_profile
            .as_deref()
            .and_then(|profile| live_runtime_status_for_flags(&flags, profile))
    } else {
        None
    };
    let live_runtime_cdp = live_runtime_status
        .as_ref()
        .and_then(|status| status.devtools_port)
        .map(|port| port.to_string());
    let daemon_runtime_profile = live_runtime_status
        .as_ref()
        .map(|status| status.runtime_profile.as_str())
        .or(selected_runtime_profile.as_deref());
    let daemon_opts = DaemonOptions {
        runtime_profile: daemon_runtime_profile,
        proxy: proxy_server.as_deref(),
        proxy_username: proxy_username.as_deref(),
        proxy_password: proxy_password.as_deref(),
        profile: daemon_profile_for_launch(selected_profile, live_runtime_status.as_ref()),
        use_real_keychain,
        keychain_password: keychain_password.as_deref(),
        cdp: flags.cdp.as_deref().or(live_runtime_cdp.as_deref()),
        runtime_attach_managed: live_runtime_status.is_some(),
        allow_stale_daemon_handoff: cmd
            .get("action")
            .and_then(|value| value.as_str())
            .is_some_and(action_allows_stale_daemon_handoff),
        ..DaemonOptions::from_flags(&flags)
    };

    let daemon_result = match ensure_daemon(&flags.session, &daemon_opts) {
        Ok(result) => result,
        Err(e) => {
            print_daemon_startup_error(&e, flags.json);
            exit(1);
        }
    };

    // Warn if launch-time options were explicitly passed via CLI but daemon was already running
    // Only warn about flags that were passed on the command line, not those set via environment
    // variables (since the daemon already uses the env vars when it starts).
    if daemon_result.already_running {
        let ignored_flags: Vec<&str> = [
            if flags.cli_executable_path {
                Some("--executable-path")
            } else {
                None
            },
            if flags.cli_extensions {
                Some("--extension")
            } else {
                None
            },
            if flags.cli_profile {
                Some("--profile")
            } else {
                None
            },
            if flags.cli_runtime_profile && live_runtime_status.is_none() {
                Some("--runtime-profile")
            } else {
                None
            },
            if flags.cli_state {
                Some("--state")
            } else {
                None
            },
            if flags.cli_args { Some("--args") } else { None },
            if flags.cli_user_agent {
                Some("--user-agent")
            } else {
                None
            },
            if flags.cli_proxy {
                Some("--proxy")
            } else {
                None
            },
            if flags.cli_proxy_bypass {
                Some("--proxy-bypass")
            } else {
                None
            },
            flags.ignore_https_errors.then_some("--ignore-https-errors"),
            flags.cli_allow_file_access.then_some("--allow-file-access"),
            flags.cli_download_path.then_some("--download-path"),
            flags.cli_headed.then_some("--headed"),
            flags.cli_browser_host.then_some("--browser-host"),
            flags
                .cli_view_stream_provider
                .then_some("--view-stream-provider"),
            flags
                .cli_control_input_provider
                .then_some("--control-input-provider"),
            flags.cli_display_isolation.then_some("--display-isolation"),
        ]
        .into_iter()
        .flatten()
        .collect();

        if !ignored_flags.is_empty() && !flags.json {
            eprintln!(
                "{} {} ignored: daemon already running. Use 'agent-browser close' first to restart with new options.",
                color::warning_indicator(),
                ignored_flags.join(", ")
            );
        }
    }

    // Validate mutually exclusive options
    if flags.cdp.is_some() && flags.provider.is_some() {
        let msg = "Cannot use --cdp and -p/--provider together";
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    if flags.auto_connect && flags.cdp.is_some() {
        let msg = "Cannot use --auto-connect and --cdp together";
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    if flags.auto_connect && flags.provider.is_some() {
        let msg = "Cannot use --auto-connect and -p/--provider together";
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    if flags.provider.is_some() && !flags.extensions.is_empty() {
        let msg = "Cannot use --extension with -p/--provider (extensions require local browser)";
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    if flags.cdp.is_some() && !flags.extensions.is_empty() {
        let msg = "Cannot use --extension with --cdp (extensions require local browser)";
        if flags.json {
            print_json_error(msg);
        } else {
            eprintln!("{} {}", color::error_indicator(), msg);
        }
        exit(1);
    }

    // Auto-connect to existing browser.
    // Skip when the daemon was already running — it already holds the connection
    // from a previous auto-connect launch, so re-sending the launch command would
    // redundantly probe Chrome and may trigger repeated permission prompts (#962).
    if flags.auto_connect && !daemon_result.already_running {
        let mut launch_cmd = json!({
            "id": gen_id(),
            "action": "launch",
            "autoConnect": true
        });

        if flags.ignore_https_errors {
            launch_cmd["ignoreHTTPSErrors"] = json!(true);
        }

        if let Some(ref cs) = flags.color_scheme {
            launch_cmd["colorScheme"] = json!(cs);
        }

        if let Some(ref dp) = flags.download_path {
            launch_cmd["downloadPath"] = json!(dp);
        }

        let err = match send_command(launch_cmd, &flags.session) {
            Ok(resp) if resp.success => None,
            Ok(resp) => Some(
                resp.error
                    .unwrap_or_else(|| "Auto-connect failed".to_string()),
            ),
            Err(e) => Some(e.to_string()),
        };

        if let Some(msg) = err {
            if flags.json {
                print_json_error(msg);
            } else {
                eprintln!("{} {}", color::error_indicator(), msg);
            }
            exit(1);
        }
    }

    // Connect via CDP if --cdp flag is set
    // Accepts either a port number (e.g., "9222") or a full URL (e.g., "ws://..." or "wss://...")
    // Skip when daemon already running — it already holds the CDP connection.
    if let Some(ref cdp_value) = flags.cdp {
        // Validate CDP value eagerly (even when daemon is already running) so
        // the user gets an immediate error for bad input instead of a silent no-op.
        let launch_cmd = if cdp_value.starts_with("ws://")
            || cdp_value.starts_with("wss://")
            || cdp_value.starts_with("http://")
            || cdp_value.starts_with("https://")
        {
            // It's a URL - use cdpUrl field
            json!({
                "id": gen_id(),
                "action": "launch",
                "cdpUrl": cdp_value
            })
        } else {
            // It's a port number - validate and use cdpPort field
            let cdp_port: u16 = match cdp_value.parse::<u32>() {
                Ok(0) => {
                    let msg = "Invalid CDP port: port must be greater than 0".to_string();
                    if flags.json {
                        print_json_error(&msg);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), msg);
                    }
                    exit(1);
                }
                Ok(p) if p > 65535 => {
                    let msg = format!(
                        "Invalid CDP port: {} is out of range (valid range: 1-65535)",
                        p
                    );
                    if flags.json {
                        print_json_error(&msg);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), msg);
                    }
                    exit(1);
                }
                Ok(p) => p as u16,
                Err(_) => {
                    let msg = format!(
                        "Invalid CDP value: '{}' is not a valid port number or URL",
                        cdp_value
                    );
                    if flags.json {
                        print_json_error(&msg);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), msg);
                    }
                    exit(1);
                }
            };
            json!({
                "id": gen_id(),
                "action": "launch",
                "cdpPort": cdp_port
            })
        };

        if !daemon_result.already_running {
            let mut launch_cmd = launch_cmd;

            if flags.ignore_https_errors {
                launch_cmd["ignoreHTTPSErrors"] = json!(true);
            }

            if let Some(ref cs) = flags.color_scheme {
                launch_cmd["colorScheme"] = json!(cs);
            }

            if let Some(ref dp) = flags.download_path {
                launch_cmd["downloadPath"] = json!(dp);
            }

            let err = match send_command(launch_cmd, &flags.session) {
                Ok(resp) if resp.success => None,
                Ok(resp) => Some(
                    resp.error
                        .unwrap_or_else(|| "CDP connection failed".to_string()),
                ),
                Err(e) => Some(e.to_string()),
            };

            if let Some(msg) = err {
                if flags.json {
                    print_json_error(msg);
                } else {
                    eprintln!("{} {}", color::error_indicator(), msg);
                }
                exit(1);
            }
        }
    }

    // Launch with cloud provider if -p flag is set
    // Skip when daemon already running — it already holds the provider connection.
    if let Some(ref provider) = flags.provider {
        if !daemon_result.already_running {
            let mut launch_cmd = json!({
                "id": gen_id(),
                "action": "launch",
                "provider": provider
            });

            if let Some(ref cs) = flags.color_scheme {
                launch_cmd["colorScheme"] = json!(cs);
            }

            let err = match send_command(launch_cmd, &flags.session) {
                Ok(resp) if resp.success => None,
                Ok(resp) => Some(
                    resp.error
                        .unwrap_or_else(|| "Provider connection failed".to_string()),
                ),
                Err(e) => Some(e.to_string()),
            };

            if let Some(msg) = err {
                if flags.json {
                    print_json_error(msg);
                } else {
                    eprintln!("{} {}", color::error_indicator(), msg);
                }
                exit(1);
            }
        }
    }

    let default_viewport = flags
        .default_viewport
        .as_deref()
        .map(parse_viewport_size)
        .transpose()
        .unwrap_or_else(|e| {
            if flags.json {
                print_json_error(e);
            } else {
                eprintln!("{} {}", color::error_indicator(), e);
            }
            exit(1);
        });

    let executable_launch_config_requested = flags.executable_path.is_some()
        && flags.executable_path_source.as_deref() != Some("manifest");
    let launch_config_requested = flags.headed
        || flags.cli_headed  // User explicitly set --headed (even if false)
        || executable_launch_config_requested
        || flags.runtime_profile.is_some()
        || flags.profile.is_some()
        || flags.state.is_some()
        || flags.proxy.is_some()
        || flags.args.is_some()
        || flags.user_agent.is_some()
        || flags.allow_file_access
        || flags.color_scheme.is_some()
        || flags.download_path.is_some()
        || flags.engine.is_some()
        || flags.browser_host.is_some()
        || flags.view_stream_provider.is_some()
        || flags.control_input_provider.is_some()
        || flags.display_isolation.is_some()
        || !flags.extensions.is_empty()
        || live_runtime_status.is_some();
    let explicit_cli_launch_config_requested = flags.cli_headed
        || flags.cli_executable_path
        || flags.cli_runtime_profile
        || flags.cli_profile
        || flags.cli_state
        || flags.cli_proxy
        || flags.cli_args
        || flags.cli_user_agent
        || flags.cli_allow_file_access
        || flags.cli_download_path
        || flags.cli_browser_host
        || flags.cli_view_stream_provider
        || flags.cli_control_input_provider
        || flags.cli_display_isolation
        || flags.cli_extensions;
    let should_send_prestart_launch = launch_config_requested
        && (!daemon_result.already_running
            || explicit_cli_launch_config_requested
            || live_runtime_status.is_some());

    // Launch headed browser or configure browser options (without CDP or provider).
    if !command_skips_browser_launch_for_prestart(&cmd)
        && should_send_prestart_launch
        && flags.cdp.is_none()
        && flags.provider.is_none()
        && !flags.auto_connect
    {
        let mut launch_cmd = json!({
            "id": gen_id(),
            "action": "launch",
            "headless": !flags.headed,
            "serviceState": flags.service_state.clone()
        });
        if flags.cli_headed {
            launch_cmd["headlessExplicit"] = json!(true);
        }

        let cmd_obj = launch_cmd
            .as_object_mut()
            .expect("json! macro guarantees object type");

        // Add executable path if specified
        if let Some(ref exec_path) = flags.executable_path {
            cmd_obj.insert("executablePath".to_string(), json!(exec_path));
            if let Some(ref source) = flags.executable_path_source {
                cmd_obj.insert("executablePathSource".to_string(), json!(source));
            }
        }

        if let Some(status) = live_runtime_status.as_ref() {
            if let Some(port) = status.devtools_port {
                cmd_obj.insert("cdpPort".to_string(), json!(port));
                cmd_obj.insert("runtimeAttachManaged".to_string(), json!(true));
            }
        }

        if flags.leave_open || flags.cli_leave_open {
            cmd_obj.insert("leaveOpen".to_string(), json!(flags.leave_open));
        }

        // Add profile path if specified. A live runtime profile attaches by CDP
        // instead of reopening the locked Chrome user-data-dir.
        if live_runtime_status.is_none() {
            if let Some(ref profile_path) = flags.profile {
                cmd_obj.insert("profile".to_string(), json!(profile_path));
            }
        }
        let launch_runtime_profile = live_runtime_status
            .as_ref()
            .map(|status| status.runtime_profile.as_str())
            .or(flags.runtime_profile.as_deref());
        if let Some(runtime_profile) = launch_runtime_profile {
            cmd_obj.insert("runtimeProfile".to_string(), json!(runtime_profile));
            if let Some(browser_family) = flags
                .configured_runtime_profile_browser_families
                .get(runtime_profile)
            {
                cmd_obj.insert(
                    "runtimeProfileBrowserFamily".to_string(),
                    json!(browser_family),
                );
            }
        }

        // Add state path if specified
        if let Some(ref state_path) = flags.state {
            cmd_obj.insert("storageState".to_string(), json!(state_path));
        }

        if let Some(ref proxy_str) = flags.proxy {
            let parsed = parse_proxy(proxy_str);
            let mut proxy_obj = json!({ "server": parsed.server });
            if let Some(ref username) = parsed.username {
                proxy_obj["username"] = json!(username);
            }
            if let Some(ref password) = parsed.password {
                proxy_obj["password"] = json!(password);
            }
            if let Some(ref bypass) = flags.proxy_bypass {
                proxy_obj["bypass"] = json!(bypass);
            }
            cmd_obj.insert("proxy".to_string(), proxy_obj);
        }

        if let Some(ref ua) = flags.user_agent {
            cmd_obj.insert("userAgent".to_string(), json!(ua));
        }

        if let Some(ref a) = flags.args {
            // Parse args (comma or newline separated)
            let args_vec: Vec<String> = a
                .split(&[',', '\n'][..])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            cmd_obj.insert("args".to_string(), json!(args_vec));
        }

        if !flags.extensions.is_empty() {
            cmd_obj.insert("extensions".to_string(), json!(&flags.extensions));
        }

        if flags.ignore_https_errors {
            launch_cmd["ignoreHTTPSErrors"] = json!(true);
        }

        if flags.allow_file_access {
            launch_cmd["allowFileAccess"] = json!(true);
        }

        if let Some(ref cs) = flags.color_scheme {
            launch_cmd["colorScheme"] = json!(cs);
        }

        if let Some(ref dp) = flags.download_path {
            launch_cmd["downloadPath"] = json!(dp);
        }

        if let Some(ref domains) = flags.allowed_domains {
            launch_cmd["allowedDomains"] = json!(domains);
        }

        if let Some(ref engine) = flags.engine {
            launch_cmd["engine"] = json!(engine);
        }

        if let Some(ref browser_host) = flags.browser_host {
            launch_cmd["browserHost"] = json!(browser_host);
        }

        if let Some(ref view_stream_provider) = flags.view_stream_provider {
            launch_cmd["viewStreamProvider"] = json!(view_stream_provider);
        }

        if let Some(ref control_input_provider) = flags.control_input_provider {
            launch_cmd["controlInputProvider"] = json!(control_input_provider);
        }

        if let Some(ref display_isolation) = flags.display_isolation {
            launch_cmd["displayIsolation"] = json!(display_isolation);
        }

        if let Some((width, height)) = default_viewport {
            launch_cmd["viewport"] = json!({
                "width": width,
                "height": height,
            });
        }

        apply_remote_headed_launch_env_hints(&mut launch_cmd);
        attribute_prestart_launch(&mut launch_cmd, &cmd, &flags.session);

        match send_command(launch_cmd, &flags.session) {
            Ok(resp) if !resp.success => {
                print_response_with_opts(&resp, Some("launch"), &OutputOptions::from_flags(&flags));
                exit(1);
            }
            Err(e) => {
                if flags.json {
                    print_json_error(e);
                } else {
                    eprintln!(
                        "{} Could not configure browser: {}",
                        color::error_indicator(),
                        e
                    );
                }
                exit(1);
            }
            Ok(_) => {
                // Launch succeeded
            }
        }

        if let Some((width, height)) = default_viewport {
            let viewport_cmd = json!({
                "id": gen_id(),
                "action": "viewport",
                "width": width,
                "height": height,
            });
            match send_command(viewport_cmd, &flags.session) {
                Ok(resp) if !resp.success => {
                    let error_msg = resp
                        .error
                        .unwrap_or_else(|| "Failed to apply default viewport".to_string());
                    if flags.json {
                        print_json_error(error_msg);
                    } else {
                        eprintln!("{} {}", color::error_indicator(), error_msg);
                    }
                    exit(1);
                }
                Err(e) => {
                    if flags.json {
                        print_json_error(e);
                    } else {
                        eprintln!(
                            "{} Could not apply default viewport: {}",
                            color::error_indicator(),
                            e
                        );
                    }
                    exit(1);
                }
                Ok(_) => {}
            }
        }
    }

    if cmd["action"] == "batch" {
        run_cli_batch(&cmd, &flags, false);
        return;
    }

    if matches!(
        cmd.get("action").and_then(|v| v.as_str()),
        Some("service_status" | "service_profile_leases")
    ) && cmd.get("watch").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        run_service_watch(&cmd, &flags);
    }

    let output_opts = OutputOptions::from_flags(&flags);

    match send_cli_command(cmd.clone(), &flags, false) {
        Ok(resp) => {
            let success = resp.success;
            // Handle interactive confirmation
            if flags.confirm_interactive {
                if let Some(data) = &resp.data {
                    if data
                        .get("confirmation_required")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                    {
                        let desc = data
                            .get("description")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown action");
                        let category = data.get("category").and_then(|v| v.as_str()).unwrap_or("");
                        let cid = data
                            .get("confirmation_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");

                        eprintln!("[agent-browser] Action requires confirmation:");
                        eprintln!("  {}: {}", category, desc);
                        eprint!("  Allow? [y/N]: ");

                        let mut input = String::new();
                        let approved = if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                            std::io::stdin().read_line(&mut input).is_ok()
                                && matches!(input.trim().to_lowercase().as_str(), "y" | "yes")
                        } else {
                            false
                        };

                        let confirm_cmd = if approved {
                            json!({ "id": gen_id(), "action": "confirm", "confirmationId": cid })
                        } else {
                            json!({ "id": gen_id(), "action": "deny", "confirmationId": cid })
                        };

                        match send_command(confirm_cmd, &flags.session) {
                            Ok(r) => {
                                if !approved {
                                    eprintln!("{} Action denied", color::error_indicator());
                                    exit(1);
                                }
                                let confirmed = r.success;
                                let response = project_navigation_response(
                                    cmd["action"].as_str(),
                                    r,
                                    native::observation_sanitizer::sanitize_json,
                                );
                                print_response_with_opts(&response, None, &output_opts);
                                if confirmed && !response.success {
                                    exit(1);
                                }
                            }
                            Err(e) => {
                                eprintln!("{} {}", color::error_indicator(), e);
                                exit(1);
                            }
                        }
                        return;
                    }
                }
            }
            // Extract action for context-specific output handling
            let action = cmd.get("action").and_then(|v| v.as_str());
            print_response_with_opts(&resp, action, &output_opts);
            if !success {
                exit(1);
            }
        }
        Err(e) => {
            if flags.json {
                print_json_error(e);
            } else {
                eprintln!("{} {}", color::error_indicator(), e);
            }
            exit(1);
        }
    }
}

fn action_allows_stale_daemon_handoff(action: &str) -> bool {
    matches!(
        action,
        "runtime_handoff_prepare"
            | "runtime_handoff_abort"
            | "runtime_handoff_rollback"
            | "runtime_handoff_finalize"
    )
}

fn apply_runtime_admission_claim_from_sources(
    command: &mut serde_json::Value,
    transaction_id: Option<String>,
    transaction_revision: Option<String>,
    cli_session: &str,
    cli_runtime_profile: Option<&str>,
) {
    let Some(transaction_id) = transaction_id.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    let Some(transaction_revision) =
        transaction_revision.and_then(|value| value.parse::<u64>().ok())
    else {
        return;
    };
    let Some(action) = command
        .get("action")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    if matches!(action.as_str(), "launch" | "navigate" | "headers" | "close") {
        if command.get("runtimeProfile").is_none()
            && cli_runtime_profile.is_some_and(|profile| profile == cli_session)
        {
            command["runtimeProfile"] = json!(cli_runtime_profile);
        }
        if command
            .get("runtimeProfile")
            .and_then(serde_json::Value::as_str)
            != Some(cli_session)
        {
            return;
        }
    }
    if !crate::runtime_adoption::runtime_admission_claim_action_allowed(&action, command) {
        return;
    }
    command["runtimeAdmissionClaim"] = json!({
        "transactionId": transaction_id,
        "transactionRevision": transaction_revision,
    });
}

fn parse_cli_command_or_exit(args: &[String], flags: &Flags, no_launch: bool) -> serde_json::Value {
    match parse_cli_command(args, flags, no_launch) {
        Ok(c) => c,
        Err(e) => {
            if flags.json {
                let error_type = match &e {
                    ParseError::UnknownCommand { .. } => "unknown_command",
                    ParseError::UnknownSubcommand { .. } => "unknown_subcommand",
                    ParseError::MissingArguments { .. } => "missing_arguments",
                    ParseError::InvalidValue { .. } => "invalid_value",
                    ParseError::InvalidSessionName { .. } => "invalid_session_name",
                };
                print_json_error_with_type(e.format(), error_type);
            } else {
                eprintln!("{}", color::red(&e.format()));
            }
            exit(1);
        }
    }
}

fn parse_cli_command(
    args: &[String],
    flags: &Flags,
    no_launch: bool,
) -> Result<serde_json::Value, ParseError> {
    if !no_launch {
        return parse_command(args, flags);
    }
    let (args, target) = match args.split_first() {
        Some((flag, rest)) if flag == "--tab" => {
            let Some((id, command)) = rest.split_first().filter(|(id, _)| !id.starts_with('-'))
            else {
                return Err(ParseError::MissingArguments {
                    context: "--tab".into(),
                    usage: "--tab <target-id> <page-action>",
                });
            };
            (command, Some(id.strip_prefix("target:").unwrap_or(id)))
        }
        _ => (args, None),
    };
    if let Some((verb, rest)) = args.split_first() {
        if verb == "tab" || verb == "batch" {
            for option in rest.iter().filter(|arg| arg.starts_with('-')) {
                let allowed = match verb.as_str() {
                    "tab" => option == "--verbose",
                    _ => matches!(option.as_str(), "--dependent" | "--bail"),
                };
                if !allowed {
                    return Err(ParseError::UnknownCommand {
                        command: option.clone(),
                    });
                }
            }
        }
    }
    let mut command = parse_command(args, flags)?;
    if command["action"] != "tab_list" {
        if flags.auto_connect || flags.cdp.is_some() {
            return Err(ParseError::InvalidValue {
                message: "no_launch_action_refused".into(),
                usage: "--no-launch <page-action>",
            });
        }
        if let Some(profile) = flags.profile.as_ref().filter(|_| flags.cli_profile) {
            command["profile"] = json!(profile);
        }
        if let Some(profile) = flags
            .runtime_profile
            .as_ref()
            .filter(|_| flags.cli_runtime_profile)
        {
            command["runtimeProfile"] = json!(profile);
        }
    }
    if let Some(target) = target {
        if target.is_empty() || matches!(command["action"].as_str(), Some("batch" | "tab_list")) {
            return Err(ParseError::InvalidValue {
                message: "no_launch_action_refused".into(),
                usage: "--tab <target-id> <page-action>",
            });
        }
        command["targetId"] = json!(target);
    }
    Ok(command)
}

/// Redact URL echoes after the response has crossed the effect/persistence boundary.
fn project_navigation_response(
    action: Option<&str>,
    mut response: connection::Response,
    mut sanitize: impl FnMut(serde_json::Value) -> Result<serde_json::Value, String>,
) -> connection::Response {
    if let Some(data) = response.data.as_mut() {
        if let Err(error) = project_command_result(action, data, &mut sanitize) {
            return connection::Response {
                id: response.id,
                error: Some(error),
                ..Default::default()
            };
        }
    }
    response
}

fn project_command_result(
    action: Option<&str>,
    data: &mut serde_json::Value,
    sanitize: &mut impl FnMut(serde_json::Value) -> Result<serde_json::Value, String>,
) -> Result<(), String> {
    match action {
        Some("navigate" | "tab_new" | "browser_session_navigate" | "browser_session_tab_new") => {
            sanitize_result_urls(data, sanitize)?;
        }
        Some("dependent_batch") => {
            let mut had_error = false;
            if let Some(steps) = data
                .get_mut("results")
                .and_then(serde_json::Value::as_array_mut)
            {
                for step in steps {
                    let action = step["action"].as_str().map(str::to_owned);
                    if let Some(result) = step.get_mut("result") {
                        if let Err(error) =
                            project_command_result(action.as_deref(), result, sanitize)
                        {
                            step["success"] = json!(false);
                            step["result"] = serde_json::Value::Null;
                            step["error"] = json!(error);
                            had_error = true;
                        }
                    }
                }
            }
            if had_error {
                data["hadError"] = json!(true);
            }
        }
        _ => {}
    }
    Ok(())
}

fn sanitize_result_urls(
    data: &mut serde_json::Value,
    sanitize: &mut impl FnMut(serde_json::Value) -> Result<serde_json::Value, String>,
) -> Result<(), String> {
    fn collect_urls<'a>(
        data: &'a mut serde_json::Value,
        urls: &mut Vec<&'a mut serde_json::Value>,
    ) {
        match data {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    if value.is_string()
                        && (key == "url" || key.ends_with("Url") || key.ends_with("_url"))
                    {
                        urls.push(value);
                    } else {
                        collect_urls(value, urls);
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_urls(item, urls);
                }
            }
            _ => {}
        }
    }

    let mut urls = Vec::new();
    collect_urls(data, &mut urls);
    if !urls.is_empty() {
        let input = urls.iter().map(|url| (**url).clone()).collect();
        let serde_json::Value::Array(sanitized) = sanitize(serde_json::Value::Array(input))? else {
            return Err(agent_browser_sanitizer::FAILED.to_owned());
        };
        if sanitized.len() != urls.len() || !sanitized.iter().all(serde_json::Value::is_string) {
            return Err(agent_browser_sanitizer::FAILED.to_owned());
        }
        for (url, sanitized) in urls.into_iter().zip(sanitized) {
            *url = sanitized;
        }
    }
    Ok(())
}

fn send_cli_command(
    command: serde_json::Value,
    flags: &Flags,
    no_launch: bool,
) -> Result<connection::Response, String> {
    let action = command["action"].as_str().map(str::to_owned);
    let response = if no_launch {
        connection::send_existing_no_launch(command, &flags.session)
    } else if (matches!(
        action.as_deref(),
        Some("window_new" | "browser_session_tab_reconcile")
    ) || native::browser_session_host::has_explicit_tab_close_selector(&command))
        && command.get("sessionName").is_some()
    {
        // An uncertain effect response must not be replayed on another daemon.
        connection::send_to_current_existing_daemon(command, &flags.session)
    } else {
        send_command(command, &flags.session)
    }?;
    Ok(project_navigation_response(
        action.as_deref(),
        response,
        native::observation_sanitizer::sanitize_json,
    ))
}

fn run_cli_batch(command: &serde_json::Value, flags: &Flags, no_launch: bool) {
    let bail = command["bail"].as_bool().unwrap_or(false);
    let dependent = command["dependent"].as_bool().unwrap_or(false);
    let arg_commands = command["commands"].as_array().map(|items| {
        items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(commands::shell_words_split)
            .collect()
    });
    run_batch(flags, bail, dependent, arg_commands, no_launch);
}

fn run_batch(
    flags: &Flags,
    bail: bool,
    dependent: bool,
    arg_commands: Option<Vec<Vec<String>>>,
    no_launch: bool,
) {
    let commands: Vec<Vec<String>> = if let Some(cmds) = arg_commands {
        cmds
    } else {
        use std::io::Read as _;

        let mut input = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut input) {
            if flags.json {
                print_json_error(format!("Failed to read stdin: {}", e));
            } else {
                eprintln!("{} Failed to read stdin: {}", color::error_indicator(), e);
            }
            exit(1);
        }

        match serde_json::from_str(&input) {
            Ok(c) => c,
            Err(e) => {
                if flags.json {
                    print_json_error(format!(
                        "Invalid JSON input: {}. Expected an array of string arrays, e.g. [[\"open\", \"https://example.com\"], [\"snapshot\"]]",
                        e
                    ));
                } else {
                    eprintln!(
                        "{} Invalid JSON input: {}. Expected an array of string arrays.",
                        color::error_indicator(),
                        e
                    );
                }
                exit(1);
            }
        }
    };

    if commands.is_empty() {
        if flags.json {
            println!("[]");
        }
        return;
    }

    if dependent || no_launch {
        run_dependent_batch(flags, bail, &commands, no_launch, dependent);
        return;
    }

    let output_opts = OutputOptions::from_flags(flags);

    let mut results: Vec<serde_json::Value> = Vec::new();
    let mut had_error = false;

    for (i, cmd_args) in commands.iter().enumerate() {
        if cmd_args.is_empty() {
            continue;
        }

        let mut parsed = match parse_cli_command(cmd_args, flags, no_launch) {
            Ok(c) => c,
            Err(e) => {
                had_error = true;
                if flags.json {
                    results.push(json!({
                        "command": cmd_args,
                        "success": false,
                        "error": e.format(),
                    }));
                    if bail {
                        break;
                    }
                } else {
                    eprintln!(
                        "{} Command {}: {}",
                        color::error_indicator(),
                        i + 1,
                        e.format()
                    );
                    if bail {
                        exit(1);
                    }
                }
                continue;
            }
        };

        if !no_launch {
            apply_browser_session_manager_route(&mut parsed, flags);
        }

        let action = parsed
            .get("action")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        match send_cli_command(parsed, flags, no_launch) {
            Ok(resp) => {
                if flags.json {
                    results.push(json!({
                        "command": cmd_args,
                        "success": resp.success,
                        "result": resp.data,
                        "error": resp.error,
                    }));
                } else {
                    if i > 0 {
                        println!();
                    }
                    print_response_with_opts(&resp, action.as_deref(), &output_opts);
                }
                if !resp.success {
                    had_error = true;
                    if bail {
                        if !flags.json {
                            exit(1);
                        }
                        break;
                    }
                }
            }
            Err(e) => {
                had_error = true;
                if flags.json {
                    results.push(json!({
                        "command": cmd_args,
                        "success": false,
                        "error": e.to_string(),
                    }));
                    if bail {
                        break;
                    }
                } else {
                    eprintln!("{} Command {}: {}", color::error_indicator(), i + 1, e);
                    if bail {
                        exit(1);
                    }
                }
            }
        }
    }

    if flags.json {
        println!(
            "{}",
            serde_json::to_string(&results).unwrap_or_else(|_| "[]".to_string())
        );
    }

    if had_error {
        exit(1);
    }
}

fn run_dependent_batch(
    flags: &Flags,
    bail: bool,
    commands: &[Vec<String>],
    no_launch: bool,
    dependent_output: bool,
) {
    let parsed_commands = commands
        .iter()
        .map(|command| parse_cli_command(command, flags, no_launch))
        .collect::<Result<Vec<_>, _>>();
    let mut parsed_commands = match parsed_commands {
        Ok(commands) => commands,
        Err(error) => {
            if flags.json {
                print_json_error(error.format());
            } else {
                eprintln!("{} {}", color::error_indicator(), error.format());
            }
            exit(1);
        }
    };
    for command in &mut parsed_commands {
        command["includeTimings"] = json!(true);
    }
    let mut command = json!({
        "id": gen_id(),
        "action": "dependent_batch",
        "commands": parsed_commands,
        "bail": bail,
        "includeTimings": true,
    });
    if no_launch {
        if let Some(profile) = flags.profile.as_ref().filter(|_| flags.cli_profile) {
            command["profile"] = json!(profile);
        }
        if let Some(profile) = flags
            .runtime_profile
            .as_ref()
            .filter(|_| flags.cli_runtime_profile)
        {
            command["runtimeProfile"] = json!(profile);
        }
    }
    let response = match send_cli_command(command, flags, no_launch) {
        Ok(response) => response,
        Err(error) => {
            if flags.json {
                print_json_error(&error);
            } else {
                eprintln!("{} {}", color::error_indicator(), error);
            }
            exit(1);
        }
    };
    let had_error = !response.success
        || response
            .data
            .as_ref()
            .and_then(|data| data.get("hadError"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
    if !dependent_output && response.success {
        let steps = response
            .data
            .as_ref()
            .and_then(|data| data["results"].as_array())
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut results = Vec::new();
        for (args, step) in commands.iter().zip(steps) {
            if flags.json {
                results.push(json!({
                    "command": args,
                    "success": step["success"],
                    "result": step["result"],
                    "error": step["error"],
                }));
            } else {
                let step_response = connection::Response {
                    success: step["success"] == true,
                    data: step.get("result").filter(|value| !value.is_null()).cloned(),
                    error: step["error"].as_str().map(str::to_owned),
                    ..Default::default()
                };
                print_response_with_opts(
                    &step_response,
                    step["action"].as_str(),
                    &OutputOptions::from_flags(flags),
                );
            }
        }
        if flags.json {
            println!("{}", json!(results));
        }
    } else {
        print_response_with_opts(
            &response,
            Some("dependent_batch"),
            &OutputOptions::from_flags(flags),
        );
    }
    if had_error {
        exit(1);
    }
}

fn command_skips_browser_launch_for_prestart(cmd: &serde_json::Value) -> bool {
    if let Some(name) = cmd.get("sessionName").and_then(serde_json::Value::as_str) {
        let action = cmd["action"].as_str().unwrap_or("");
        if (native::browser_session_host::ordinary_managed_action(action) || action == "batch")
            && (native::browser_session_remote_view::remote_view_settings_present()
                || native::browser_session_host::retained_managed_session_selected(name, cmd))
        {
            return true;
        }
    }
    crate::native::actions::action_skips_browser_launch(
        cmd.get("action").and_then(|v| v.as_str()).unwrap_or(""),
    )
}

fn command_executes_locally_before_daemon(cmd: &serde_json::Value) -> bool {
    cmd.get("action")
        .and_then(|value| value.as_str())
        .is_some_and(|action| {
            matches!(
                action,
                "service_browser_close"
                    | "service_browser_repair"
                    | "service_resources"
                    | "service_resources_monitor_summary"
                    | "service_resources_write_monitor_summary"
                    | "service_status"
                    | "service_profile_leases"
                    | "service_profile_lease_inspect"
                    | "service_profile_lease_explain"
                    | "service_profile_lease_doctor"
                    | "service_profile_capability_status"
                    | "service_profile_lease_register"
                    | "service_profile_capability_rotate"
                    | "service_profile_lease_rejoin"
                    | "service_profile_lease_renew"
                    | "service_profile_lease_release"
                    | "service_profile_lease_reconcile_plan"
                    | "service_profile_lease_reconcile_apply"
                    | "service_profile_lease_recover_plan"
                    | "service_profile_lease_recover_apply"
                    | "service_profile_diagnose"
                    | "service_profile_repair_plan"
                    | "service_profile_reset_plan"
                    | "service_profile_recovery_plan"
                    | "service_profile_recovery_status"
                    | "service_gc"
                    | "service_prune_retained"
                    | "service_repair_retained"
                    | "service_access_plan"
            )
        })
}

fn command_targets_existing_daemon_before_prestart(cmd: &serde_json::Value) -> bool {
    cmd.get("action")
        .and_then(|value| value.as_str())
        .is_some_and(|action| matches!(action, "close"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::EnvGuard;

    #[test]
    fn takeover_invalid_journal_has_typed_startup_error() {
        for error in [
            "supervisor_takeover_transaction_invalid:bad json",
            "supervisor_takeover_transaction_unreadable:permission denied",
            "supervisor_takeover_transaction_schema_unsupported",
        ] {
            assert_eq!(
                daemon_startup_error_details(error),
                Some(json!({
                    "success": false,
                    "type": "runtime_takeover_journal_invalid",
                    "error": error,
                }))
            );
        }
        assert!(
            daemon_startup_error_details("supervisor_takeover_transaction_invalid_extra").is_none()
        );
        let takeover = "runtime_takeover_in_progress: retry when the supervisor takeover clears";
        assert_eq!(
            daemon_startup_error_details(takeover),
            Some(json!({
                "success": false,
                "type": "runtime_takeover_in_progress",
                "error": takeover,
                "retryAfterMs": 1000,
            }))
        );
    }

    #[test]
    fn navigation_echo_projects_urls_for_native_and_managed_actions() {
        let sanitizer = agent_browser_sanitizer::Sanitizer::from_config(
            r#"{"minimum_ocr_confidence":80,"rules":[
                {"replacement":"[publication site]","domains":["example-library.test"]}
            ]}"#,
        )
        .unwrap();
        for action in [
            "navigate",
            "tab_new",
            "browser_session_navigate",
            "browser_session_tab_new",
        ] {
            let input = connection::Response {
                success: true,
                data: Some(json!({
                    "url": "https://example-library.test/path",
                    "serviceTabHandle": {
                        "url": "https://example-library.test/path",
                        "tabId": "target:example-library.test",
                    },
                    "requestedUrl": null,
                })),
                ..Default::default()
            };
            let response = project_navigation_response(Some(action), input, |value| {
                sanitizer.sanitize_json(value).map_err(str::to_owned)
            });
            assert!(response.success);
            assert_eq!(
                response.data.unwrap(),
                json!({
                    "url": "https://[publication site]/path",
                    "serviceTabHandle": {
                        "url": "https://[publication site]/path",
                        "tabId": "target:example-library.test",
                    },
                    "requestedUrl": null,
                })
            );
        }
    }

    #[test]
    fn runtime_admission_claim_is_exact_and_installer_action_only() {
        let mut reconcile = json!({"action": "service_reconcile"});
        apply_runtime_admission_claim_from_sources(
            &mut reconcile,
            Some("upgrade-test".to_string()),
            Some("9".to_string()),
            "workstation-reconcile",
            None,
        );
        assert_eq!(
            reconcile["runtimeAdmissionClaim"],
            json!({
                "transactionId": "upgrade-test",
                "transactionRevision": 9,
            })
        );

        let mut stream_status = json!({"action": "stream_status"});
        apply_runtime_admission_claim_from_sources(
            &mut stream_status,
            Some("upgrade-test".to_string()),
            Some("9".to_string()),
            "runtime-host",
            None,
        );
        assert_eq!(
            stream_status["runtimeAdmissionClaim"],
            json!({
                "transactionId": "upgrade-test",
                "transactionRevision": 9,
            })
        );

        let mut route_navigate = json!({
            "action": "navigate",
            "runtimeProfile": "rdp-guac-route-a-viewer",
        });
        apply_runtime_admission_claim_from_sources(
            &mut route_navigate,
            Some("upgrade-test".to_string()),
            Some("9".to_string()),
            "rdp-guac-route-a-viewer",
            Some("rdp-guac-route-a-viewer"),
        );
        assert_eq!(
            route_navigate["runtimeAdmissionClaim"],
            json!({
                "transactionId": "upgrade-test",
                "transactionRevision": 9,
            })
        );
        let mut route_launch = json!({"action": "launch"});
        attribute_prestart_launch(
            &mut route_launch,
            &route_navigate,
            "rdp-guac-route-a-viewer",
        );
        assert_eq!(
            route_launch["runtimeAdmissionClaim"],
            route_navigate["runtimeAdmissionClaim"]
        );
        assert_eq!(route_launch["serviceName"], "agent-browser-cli");
        assert_eq!(route_launch["agentName"], "rdp-guac-route-a-viewer");
        assert_eq!(
            route_launch["clientSubjectId"],
            "service:agent-browser-cli/agent:rdp-guac-route-a-viewer"
        );
        assert_eq!(route_launch["identityAssurance"], "self-declared");

        let mut route_headers = json!({"action": "headers"});
        apply_runtime_admission_claim_from_sources(
            &mut route_headers,
            Some("upgrade-test".to_string()),
            Some("9".to_string()),
            "rdp-guac-route-a-viewer",
            Some("rdp-guac-route-a-viewer"),
        );
        assert_eq!(route_headers["runtimeProfile"], "rdp-guac-route-a-viewer");
        assert_eq!(
            route_headers["runtimeAdmissionClaim"],
            route_navigate["runtimeAdmissionClaim"]
        );

        let mut ordinary_navigate = json!({
            "action": "navigate",
            "runtimeProfile": "bill-soylei",
        });
        apply_runtime_admission_claim_from_sources(
            &mut ordinary_navigate,
            Some("upgrade-test".to_string()),
            Some("9".to_string()),
            "bill-soylei",
            Some("bill-soylei"),
        );
        assert!(ordinary_navigate.get("runtimeAdmissionClaim").is_none());

        let mut invalid_revision = json!({"action": "service_reconcile"});
        apply_runtime_admission_claim_from_sources(
            &mut invalid_revision,
            Some("upgrade-test".to_string()),
            Some("not-a-revision".to_string()),
            "workstation-reconcile",
            None,
        );
        assert!(invalid_revision.get("runtimeAdmissionClaim").is_none());
    }

    #[test]
    fn test_parse_proxy_simple() {
        let result = parse_proxy("http://proxy.com:8080");
        assert_eq!(result.server, "http://proxy.com:8080");
        assert!(result.username.is_none());
        assert!(result.password.is_none());
    }

    #[test]
    fn test_parse_proxy_with_auth() {
        let result = parse_proxy("http://user:pass@proxy.com:8080");
        assert_eq!(result.server, "http://proxy.com:8080");
        assert_eq!(result.username.as_deref(), Some("user"));
        assert_eq!(result.password.as_deref(), Some("pass"));
    }

    #[test]
    fn test_parse_proxy_username_only() {
        let result = parse_proxy("http://user@proxy.com:8080");
        assert_eq!(result.server, "http://proxy.com:8080");
        assert_eq!(result.username.as_deref(), Some("user"));
        assert!(result.password.is_none());
    }

    #[test]
    fn test_parse_proxy_no_protocol() {
        let result = parse_proxy("proxy.com:8080");
        assert_eq!(result.server, "proxy.com:8080");
        assert!(result.username.is_none());
    }

    #[test]
    fn test_parse_proxy_socks5() {
        let result = parse_proxy("socks5://proxy.com:1080");
        assert_eq!(result.server, "socks5://proxy.com:1080");
        assert!(result.username.is_none());
    }

    #[test]
    fn test_parse_proxy_socks5_with_auth() {
        let result = parse_proxy("socks5://admin:secret@proxy.com:1080");
        assert_eq!(result.server, "socks5://proxy.com:1080");
        assert_eq!(result.username.as_deref(), Some("admin"));
        assert_eq!(result.password.as_deref(), Some("secret"));
    }

    #[test]
    fn test_parse_proxy_complex_password() {
        let result = parse_proxy("http://user:p@ss:w0rd@proxy.com:8080");
        assert_eq!(result.server, "http://proxy.com:8080");
        assert_eq!(result.username.as_deref(), Some("user"));
        assert_eq!(result.password.as_deref(), Some("p@ss:w0rd"));
    }

    #[test]
    fn test_serialize_json_value_escapes_control_characters() {
        let payload = serialize_json_value(&json!({
            "success": false,
            "error": "Daemon process exited during startup:\nline \"quoted\"\u{001b}[2mansi\u{001b}[22m",
        }));

        let parsed: serde_json::Value = serde_json::from_str(&payload).unwrap();
        assert_eq!(parsed["success"], false);
        assert_eq!(
            parsed["error"],
            "Daemon process exited during startup:\nline \"quoted\"\u{001b}[2mansi\u{001b}[22m"
        );
    }

    #[test]
    fn test_command_skips_browser_launch_for_service_status() {
        assert!(command_skips_browser_launch_for_prestart(&json!({
            "action": "service_status"
        })));
    }

    #[test]
    fn test_desktop_capture_skips_browser_launch_and_uses_the_daemon_queue() {
        let command = json!({ "action": "desktop_capture" });

        assert!(command_skips_browser_launch_for_prestart(&command));
        assert!(!command_executes_locally_before_daemon(&command));
    }

    #[test]
    fn test_desktop_locate_skips_browser_launch_and_uses_the_daemon_queue() {
        let command = json!({ "action": "desktop_locate" });

        assert!(command_skips_browser_launch_for_prestart(&command));
        assert!(!command_executes_locally_before_daemon(&command));
    }

    #[test]
    fn test_desktop_evidence_observe_skips_browser_launch_and_uses_the_daemon_queue() {
        let command = json!({ "action": "desktop_evidence_observe" });

        assert!(command_skips_browser_launch_for_prestart(&command));
        assert!(!command_executes_locally_before_daemon(&command));
    }

    #[test]
    fn test_desktop_interact_skips_browser_launch_and_uses_the_daemon_queue() {
        let command = json!({
            "action": "desktop_interact",
            "operationId": "operation-7",
            "recipe": { "recipeId": "p110-foundation-stress-v1" }
        });

        assert!(command_skips_browser_launch_for_prestart(&command));
        assert!(!command_executes_locally_before_daemon(&command));
    }

    #[test]
    fn test_desktop_prompt_observe_skips_browser_launch_and_uses_the_daemon_queue() {
        let command = json!({ "action": "desktop_prompt_observe" });

        assert!(command_skips_browser_launch_for_prestart(&command));
        assert!(!command_executes_locally_before_daemon(&command));
    }

    #[test]
    fn test_command_skips_browser_launch_for_service_resource_maintenance() {
        for action in [
            "service_resources",
            "service_profile_leases",
            "service_profile_lease_inspect",
            "service_profile_lease_explain",
            "service_profile_lease_doctor",
            "service_profile_capability_status",
            "service_profile_lease_register",
            "service_profile_capability_rotate",
            "service_profile_lease_rejoin",
            "service_profile_lease_renew",
            "service_profile_lease_release",
            "service_profile_lease_reconcile_plan",
            "service_profile_lease_reconcile_apply",
            "service_profile_lease_recover_plan",
            "service_profile_lease_recover_apply",
            "service_profile_diagnose",
            "service_profile_repair_plan",
            "service_profile_repair_apply",
            "service_profile_reset_plan",
            "service_profile_reset_apply",
            "service_profile_acquire",
            "service_profile_recovery_plan",
            "service_profile_recovery_apply",
            "service_profile_recovery_status",
            "service_resources_monitor_summary",
            "service_resources_write_monitor_summary",
            "service_gc",
            "service_access_plan",
        ] {
            assert!(command_skips_browser_launch_for_prestart(&json!({
                "action": action
            })));
        }
    }

    #[test]
    fn test_command_executes_service_access_plan_locally_before_daemon() {
        assert!(command_executes_locally_before_daemon(&json!({
            "action": "service_access_plan"
        })));
    }

    #[test]
    fn test_command_executes_service_status_locally_before_daemon() {
        assert!(command_executes_locally_before_daemon(&json!({
            "action": "service_status"
        })));
    }

    #[test]
    fn profile_acquisition_runs_on_the_authority_selected_daemon_lane() {
        assert!(!command_executes_locally_before_daemon(&json!({
            "action": "service_profile_acquire"
        })));
    }

    #[test]
    fn profile_recovery_apply_runs_on_the_sealed_daemon_lane() {
        assert!(!command_executes_locally_before_daemon(&json!({
            "action": "service_profile_recovery_apply"
        })));
    }

    #[test]
    fn test_command_skips_browser_launch_for_close() {
        assert!(command_skips_browser_launch_for_prestart(&json!({
            "action": "close"
        })));
    }

    #[test]
    fn test_close_targets_existing_daemon_before_prestart() {
        assert!(command_targets_existing_daemon_before_prestart(&json!({
            "action": "close"
        })));
        assert!(!command_targets_existing_daemon_before_prestart(&json!({
            "action": "navigate"
        })));
    }

    #[test]
    fn test_force_close_session_from_metadata_cleans_missing_pid_session() {
        let dir = std::env::temp_dir().join(format!(
            "agent-browser-force-close-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let guard = EnvGuard::new(&["AGENT_BROWSER_SOCKET_DIR"]);
        guard.set("AGENT_BROWSER_SOCKET_DIR", dir.to_str().unwrap());
        std::fs::write(dir.join("stale.version"), env!("CARGO_PKG_VERSION")).unwrap();

        assert!(force_close_session_from_metadata("stale").unwrap());
        assert!(!dir.join("stale.version").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_close_all_excludes_runtime_host_control_metadata() {
        assert_eq!(
            close_all_session_from_metadata_name("payment.pid", ".pid"),
            Some("payment")
        );
        assert_eq!(
            close_all_session_from_metadata_name("runtime-host.pid", ".pid"),
            None
        );
        assert_eq!(
            close_all_session_from_metadata_name("runtime-host.sock", ".sock"),
            None
        );
    }

    #[test]
    fn test_command_does_not_skip_browser_launch_for_navigation() {
        assert!(!command_skips_browser_launch_for_prestart(&json!({
            "action": "navigate"
        })));
    }

    #[test]
    fn test_apply_remote_headed_launch_env_hints_carries_view_contract() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_REMOTE_HEADED_DISPLAY",
            "AGENT_BROWSER_REMOTE_VIEW_URL",
            "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
            "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
            "AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME",
            "AGENT_BROWSER_REMOTE_VIEW_PROVIDER",
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
        ]);
        guard.set("AGENT_BROWSER_REMOTE_HEADED_DISPLAY", ":10");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_URL", "/guacamole/#/client/test");
        guard.set(
            "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
            "/guacamole/#/client/test-frame",
        );
        guard.set(
            "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
            "/guacamole/#/client/test-external",
        );
        guard.set("AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID", "route-test");
        guard.set("AGENT_BROWSER_GUACAMOLE_CONNECTION_ID", "test");
        guard.set("AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME", "Test Browser");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_PROVIDER", "rdp_gateway");
        guard.set(
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
            "manual_attached_desktop",
        );
        let mut cmd = json!({
            "action": "launch",
            "browserHost": "remote_headed"
        });

        apply_remote_headed_launch_env_hints(&mut cmd);

        assert_eq!(cmd["remoteHeadedDisplay"], ":10");
        assert_eq!(cmd["remoteViewUrl"], "/guacamole/#/client/test");
        assert_eq!(cmd["frameUrl"], "/guacamole/#/client/test-frame");
        assert_eq!(cmd["externalUrl"], "/guacamole/#/client/test-external");
        assert_eq!(cmd["routeId"], "route-test");
        assert_eq!(cmd["connectionId"], "test");
        assert_eq!(cmd["connectionName"], "Test Browser");
        assert_eq!(cmd["viewStreamProvider"], "rdp_gateway");
        assert_eq!(cmd["controlInputProvider"], "manual_attached_desktop");
    }

    #[test]
    fn test_apply_remote_headed_launch_env_hints_preserves_explicit_values() {
        let guard = EnvGuard::new(&[
            "AGENT_BROWSER_REMOTE_HEADED_DISPLAY",
            "AGENT_BROWSER_REMOTE_VIEW_URL",
            "AGENT_BROWSER_REMOTE_VIEW_FRAME_URL",
            "AGENT_BROWSER_REMOTE_VIEW_EXTERNAL_URL",
            "AGENT_BROWSER_REMOTE_VIEW_ROUTE_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_ID",
            "AGENT_BROWSER_GUACAMOLE_CONNECTION_NAME",
            "AGENT_BROWSER_REMOTE_VIEW_PROVIDER",
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
        ]);
        guard.set("AGENT_BROWSER_REMOTE_HEADED_DISPLAY", ":10");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_URL", "/guacamole/#/client/env");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_PROVIDER", "rdp_gateway");
        guard.set(
            "AGENT_BROWSER_REMOTE_CONTROL_INPUT_PROVIDER",
            "manual_attached_desktop",
        );
        let mut cmd = json!({
            "action": "launch",
            "browserHost": "remote_headed",
            "remoteHeadedDisplay": ":95",
            "remoteViewUrl": "/guacamole/#/client/explicit",
            "viewStreamProvider": "external_url",
            "controlInputProvider": "cdp_input"
        });

        apply_remote_headed_launch_env_hints(&mut cmd);

        assert_eq!(cmd["remoteHeadedDisplay"], ":95");
        assert_eq!(cmd["remoteViewUrl"], "/guacamole/#/client/explicit");
        assert_eq!(cmd["viewStreamProvider"], "external_url");
        assert_eq!(cmd["controlInputProvider"], "cdp_input");
    }

    #[test]
    fn test_daemon_profile_for_launch_omits_profile_during_live_runtime_attach() {
        let status = RuntimeStatus {
            runtime_profile: "canva-stealthcdp-chromium".to_string(),
            user_data_dir: "/tmp/profile".to_string(),
            state_path: "/tmp/profile/runtime-state.json".to_string(),
            browser_pid: Some(1234),
            browser_alive: true,
            headed: Some(true),
            launch_mode: Some("automation".to_string()),
            devtools_port: Some(9222),
            devtools_reachable: true,
            ws_url: Some("ws://127.0.0.1:9222/devtools/browser/test".to_string()),
            targets: vec![],
            launch_record: None,
        };

        assert_eq!(
            daemon_profile_for_launch(Some("/tmp/profile"), None),
            Some("/tmp/profile")
        );
        assert_eq!(
            daemon_profile_for_launch(Some("/tmp/profile"), Some(&status)),
            None
        );
    }

    #[test]
    fn test_runtime_profile_name_for_launch_uses_default_when_implicit() {
        assert_eq!(
            runtime_profile_name_for_launch_parts(None, None, false, false, None).as_deref(),
            Some("default")
        );
        assert_eq!(
            runtime_profile_name_for_launch_parts(None, None, false, false, Some("work"))
                .as_deref(),
            Some("work")
        );
    }

    #[test]
    fn explicit_canonical_route_runtime_profile_migrates_configured_legacy_path() {
        use crate::runtime_owner_transfer::{
            CleanupObligationState, ProfileOwner, RuntimeLaneLifecycleState,
            RuntimeLifecycleRecord, RuntimeOwnerRegistry,
        };

        let guard = EnvGuard::new(&["HOME"]);
        let home = std::env::temp_dir().join(format!(
            "agent-browser-main-route-profile-provenance-{}",
            std::process::id()
        ));
        let legacy_profile = home.join("legacy-route-profile");
        std::fs::create_dir_all(home.join(".agent-browser")).unwrap();
        std::fs::create_dir_all(&legacy_profile).unwrap();
        guard.set("HOME", home.to_str().unwrap());
        std::fs::write(
            home.join(".agent-browser/config.json"),
            serde_json::to_vec(&json!({
                "runtimeProfiles": {
                    "rdp-guac-route-a-viewer": {
                        "browserFamily": "chromium",
                        "userDataDir": legacy_profile,
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let profile_id = "rdp-guac-route-a-viewer";
        let browser_id = format!("session:{profile_id}");
        let legacy_digest =
            agent_browser_lease_authority::canonical_profile_identity_digest(&legacy_profile)
                .unwrap();
        let owner = ProfileOwner {
            owner_id: "terminal-legacy-route-owner".to_string(),
            profile_identity_digest: legacy_digest.clone(),
            state: crate::runtime_owner_transfer::ProfileOwnerState::Ready,
            owner_generation: 1,
            browser_id: browser_id.clone(),
            daemon_session_route: profile_id.to_string(),
            process_instance_digest: "1".repeat(64),
            browser_family: "chromium".to_string(),
            cdp_endpoint_identity_digest: "2".repeat(64),
            target_set_digest: "3".repeat(64),
            pending_transfer: None,
            last_transition: None,
        };
        let mut owner_registry = RuntimeOwnerRegistry::from_owner(owner);
        crate::runtime_owner_transfer::edit_registry_fixture(&mut owner_registry)
            .lifecycle_rows
            .insert(
                browser_id.clone(),
                RuntimeLifecycleRecord {
                    logical_browser_id: browser_id,
                    profile_identity_digest: legacy_digest,
                    owner_generation: 1,
                    lifecycle_state: RuntimeLaneLifecycleState::Terminal,
                    cleanup_obligation_state: CleanupObligationState::Satisfied,
                    terminal_evidence: vec![
                        "exact_process_exited".to_string(),
                        "profile_lock_released".to_string(),
                    ],
                    ..RuntimeLifecycleRecord::default()
                },
            );
        let state = native::service_model::ServiceState {
            profiles: std::collections::BTreeMap::from([(
                profile_id.to_string(),
                native::service_model::BrowserProfile {
                    id: profile_id.to_string(),
                    user_data_dir: Some(legacy_profile.to_string_lossy().into_owned()),
                    ..native::service_model::BrowserProfile::default()
                },
            )]),
            runtime_owner_registry: owner_registry,
            ..native::service_model::ServiceState::default()
        };
        let args = vec![
            "agent-browser".to_string(),
            "--session".to_string(),
            profile_id.to_string(),
            "--runtime-profile".to_string(),
            profile_id.to_string(),
            "open".to_string(),
            "about:blank".to_string(),
        ];
        let mut flags = parse_flags(&args);

        apply_existing_lane_profile_to_flags(&mut flags, &json!({"action": "navigate"}), &state)
            .unwrap();

        let stable_profile = crate::runtime_profile::resolve_profile(None, Some(profile_id))
            .unwrap()
            .user_data_dir;
        assert_eq!(flags.runtime_profile.as_deref(), Some(profile_id));
        assert_eq!(flags.profile.as_deref(), stable_profile.to_str());

        let mut explicit_profile_flags = parse_flags(&[
            "agent-browser".to_string(),
            "--session".to_string(),
            profile_id.to_string(),
            "--runtime-profile".to_string(),
            profile_id.to_string(),
            "--profile".to_string(),
            legacy_profile.to_string_lossy().into_owned(),
            "open".to_string(),
            "about:blank".to_string(),
        ]);
        assert_eq!(
            apply_existing_lane_profile_to_flags(
                &mut explicit_profile_flags,
                &json!({"action": "navigate"}),
                &state,
            )
            .unwrap_err(),
            "existing_session_profile_identity_unproven"
        );
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn test_runtime_profile_name_for_launch_respects_explicit_profile_path() {
        assert_eq!(
            runtime_profile_name_for_launch_parts(
                Some("default"),
                Some("/tmp/throwaway-profile"),
                true,
                false,
                Some("default"),
            ),
            None
        );
        assert_eq!(
            runtime_profile_name_for_launch_parts(
                Some("work"),
                Some("/tmp/work-profile"),
                true,
                true,
                Some("default"),
            )
            .as_deref(),
            Some("work")
        );
    }

    #[test]
    fn registered_chromiumq_refuses_generic_prestart() {
        if crate::test_utils::run_in_isolated_process(
            module_path!(),
            "registered_chromiumq_refuses_generic_prestart",
            &[],
        ) {
            return;
        }
        use crate::native::browser_session_store::BrowserSessionSqliteStore;
        use agent_browser_service_model::{BrowserSessionState, ManagedBrowserSession};

        let name = "chromiumq-fixture";
        let mut inventory = BrowserSessionState::default();
        inventory.sessions.insert(
            "fixture-session".into(),
            ManagedBrowserSession {
                restricted_instance: None,
                id: "fixture-session".into(),
                name: name.into(),
                profile_id: native::remote_view::open::chromiumq::PROFILE.into(),
                browser_id: "missing-browser".into(),
                created_at_ms: 1,
                last_activity_at_ms: 1,
                expires_at_ms: 10,
                current_tab_id: None,
            },
        );
        BrowserSessionSqliteStore::default_sqlite()
            .unwrap()
            .save_session_state(&inventory)
            .unwrap();

        let mut flags =
            parse_flags(&["--session".into(), name.into(), "tab".into(), "list".into()]);
        let command = json!({"action":"tab_list"});
        let service_state = native::service_model::ServiceState::default();
        assert_eq!(
            apply_existing_lane_profile_to_flags(&mut flags, &command, &service_state)
                .unwrap_err()
                .split(':')
                .next(),
            Some("chromiumq_attachment_unresolved")
        );

        flags.session = "ordinary-fixture".into();
        apply_existing_lane_profile_to_flags(&mut flags, &command, &service_state).unwrap();
    }

    #[test]
    fn registered_chromiumq_managed_route_bypasses_generic_prestart() {
        if crate::test_utils::run_in_isolated_process(
            module_path!(),
            "registered_chromiumq_managed_route_bypasses_generic_prestart",
            &[
                (crate::runtime_host::RUNTIME_HOST_ENV, "1"),
                ("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", "http://127.0.0.1:19103"),
            ],
        ) {
            return;
        }
        let mut flags = parse_flags(&[
            "agent-browser".into(),
            "--session".into(),
            "chromiumq-fixture".into(),
            "tab".into(),
            "list".into(),
        ]);
        flags.runtime_profile = Some("default".into());
        flags.profile = Some("/startup/default/user-data".into());
        let mut command = json!({"action":"tab_list"});

        assert!(apply_browser_session_manager_route(&mut command, &flags));
        assert_eq!(command["sessionName"], "chromiumq-fixture");
        assert!(command.get("runtimeProfile").is_none());
        assert!(command.get("profile").is_none());
        assert!(command_skips_browser_launch_for_prestart(&command));
    }

    #[test]
    fn native_remote_view_unprofiled_commands_reuse_the_disposable_session() {
        let guard = EnvGuard::new(&[
            crate::runtime_host::RUNTIME_HOST_ENV,
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
        ]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", "http://127.0.0.1:19103");
        let mut flags = parse_flags(&[
            "agent-browser".into(),
            "--session".into(),
            "disposable-task".into(),
        ]);
        flags.runtime_profile = Some("default".into());
        flags.profile = Some("/startup/default/user-data".into());
        for action in ["navigate", "get_url", "close", "batch"] {
            let mut command = json!({"action": action});
            assert!(apply_browser_session_manager_route(&mut command, &flags));
            assert_eq!(command["sessionName"], "disposable-task");
            assert!(command.get("runtimeProfile").is_none(), "{action}");
            assert!(command.get("profile").is_none(), "{action}");
            assert!(command_skips_browser_launch_for_prestart(&command));
        }
    }

    #[test]
    fn native_remote_view_route_opener_preserves_the_managed_name() {
        let guard = EnvGuard::new(&[
            crate::runtime_host::RUNTIME_HOST_ENV,
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
        ]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", "http://127.0.0.1:19103");
        let args = [
            "--json".into(),
            "--session".into(),
            "fixture-route".into(),
            "--runtime-profile".into(),
            "fixture-route".into(),
            "--args".into(),
            "--no-sandbox".into(),
            "open".into(),
            "https://synthetic.example/".into(),
            "--headers".into(),
            r#"{"X-Fixture":"route"}"#.into(),
        ];
        let flags = parse_flags(&args);
        let mut open = parse_command(&clean_args(&args), &flags).unwrap();
        assert!(apply_browser_session_manager_route(&mut open, &flags));
        assert_eq!(open["action"], "navigate");
        assert_eq!(open["sessionName"], "fixture-route");
        assert_eq!(open["runtimeProfile"], "fixture-route");
        assert_eq!(open["headers"]["X-Fixture"], "route");
        assert!(open.get("profile").is_none());
        assert!(open.get("browserBuild").is_none());
        assert!(command_skips_browser_launch_for_prestart(&open));
    }

    #[test]
    fn native_remote_view_batch_preserves_profile_and_build_without_prestart() {
        let guard = EnvGuard::new(&[
            crate::runtime_host::RUNTIME_HOST_ENV,
            "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
        ]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        guard.set("AGENT_BROWSER_REMOTE_VIEW_ORIGIN", "http://127.0.0.1:19103");
        let flags = parse_flags(&[
            "agent-browser".into(),
            "--session".into(),
            "second-client".into(),
            "--runtime-profile".into(),
            "shared-profile".into(),
            "--headed".into(),
            "--browser-host".into(),
            "remote_headed".into(),
            "--browser-build".into(),
            "stock_chrome".into(),
            "batch".into(),
            "open https://synthetic.example/".into(),
        ]);
        let mut batch = json!({"action":"batch"});
        assert!(apply_browser_session_manager_route(&mut batch, &flags));
        assert!(command_skips_browser_launch_for_prestart(&batch));
        let mut open = parse_command(
            &["open".into(), "https://synthetic.example/".into()],
            &flags,
        )
        .unwrap();
        assert!(apply_browser_session_manager_route(&mut open, &flags));
        assert_eq!(open["sessionName"], "second-client");
        assert_eq!(open["runtimeProfile"], "shared-profile");
        assert_eq!(open["browserBuild"], "stock_chrome");
        assert!(command_skips_browser_launch_for_prestart(&open));
    }

    #[test]
    fn explicit_named_session_navigation_routes_to_shared_browser_service() {
        let guard = EnvGuard::new(&[crate::runtime_host::RUNTIME_HOST_ENV]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let flags = parse_flags(&[
            "agent-browser".to_string(),
            "--session".to_string(),
            "alice".to_string(),
            "--runtime-profile".to_string(),
            "work".to_string(),
            "--profile".to_string(),
            "/tmp/explicit-work-profile".to_string(),
            "open".to_string(),
            "https://example.test".to_string(),
        ]);
        let mut command = json!({
            "action": "navigate",
            "url": "https://example.test"
        });

        assert!(apply_browser_session_manager_route(&mut command, &flags));
        assert_eq!(command["action"], "browser_session_navigate");
        assert_eq!(command["sessionName"], "alice");
        assert_eq!(command["profileId"], "work");
        assert_eq!(command["runtimeProfile"], "work");
        assert_eq!(command["profile"], "/tmp/explicit-work-profile");
    }

    #[test]
    fn unprofiled_named_session_routes_to_disposable_policy() {
        let guard = EnvGuard::new(&[crate::runtime_host::RUNTIME_HOST_ENV]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let flags = parse_flags(&[
            "agent-browser".to_string(),
            "--session".to_string(),
            "alice".to_string(),
            "open".to_string(),
            "https://example.test".to_string(),
        ]);
        let mut command = json!({
            "action": "navigate",
            "url": "https://example.test"
        });

        assert!(apply_browser_session_manager_route(&mut command, &flags));
        assert_eq!(command["action"], "browser_session_navigate");
        assert!(command.get("profileId").is_none());
    }

    #[test]
    fn explicit_named_session_close_routes_without_stopping_shared_daemon() {
        let guard = EnvGuard::new(&[crate::runtime_host::RUNTIME_HOST_ENV]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let flags = parse_flags(&[
            "agent-browser".to_string(),
            "--session".to_string(),
            "alice".to_string(),
            "--runtime-profile".to_string(),
            "work".to_string(),
            "close".to_string(),
        ]);
        let mut command = json!({ "action": "close" });

        assert!(apply_browser_session_manager_route(&mut command, &flags));
        assert_eq!(command["action"], "browser_session_close");
        assert_eq!(command["sessionName"], "alice");
        assert_eq!(command["profileId"], "work");
    }

    #[test]
    fn managed_close_preserves_explicit_leave_open_choice() {
        let guard = EnvGuard::new(&[crate::runtime_host::RUNTIME_HOST_ENV]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        for choice in ["true", "false"] {
            let flags = parse_flags(&[
                "agent-browser".to_string(),
                "--session".to_string(),
                "alice".to_string(),
                "--leave-open".to_string(),
                choice.to_string(),
                "close".to_string(),
            ]);
            let mut command = json!({ "action": "close" });
            assert!(apply_browser_session_manager_route(&mut command, &flags));
            assert_eq!(command["leaveOpen"], choice == "true");
        }
    }

    #[test]
    fn explicit_named_session_routes_new_and_current_tab_close() {
        let guard = EnvGuard::new(&[crate::runtime_host::RUNTIME_HOST_ENV]);
        guard.set(crate::runtime_host::RUNTIME_HOST_ENV, "1");
        let flags = parse_flags(&[
            "agent-browser".to_string(),
            "--session".to_string(),
            "alice".to_string(),
            "--runtime-profile".to_string(),
            "work".to_string(),
            "tab".to_string(),
            "new".to_string(),
        ]);
        let mut new_tab = json!({
            "action": "tab_new",
            "url": "https://example.test/next"
        });
        assert!(apply_browser_session_manager_route(&mut new_tab, &flags));
        assert_eq!(new_tab["action"], "browser_session_tab_new");
        assert_eq!(new_tab["sessionName"], "alice");
        assert_eq!(new_tab["profileId"], "work");

        let mut close_current = json!({ "action": "tab_close" });
        assert!(apply_browser_session_manager_route(
            &mut close_current,
            &flags
        ));
        assert_eq!(close_current["action"], "browser_session_tab_close");

        let mut close_by_legacy_index = json!({ "action": "tab_close", "index": 2 });
        assert!(!apply_browser_session_manager_route(
            &mut close_by_legacy_index,
            &flags
        ));
    }

    #[test]
    fn test_runtime_profile_name_for_launch_treats_profile_alias_as_runtime_profile() {
        assert_eq!(
            runtime_profile_name_for_launch_parts(None, Some("work"), true, false, None).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn stale_daemon_reuse_is_limited_to_source_handoff_control_actions() {
        for action in [
            "runtime_handoff_prepare",
            "runtime_handoff_abort",
            "runtime_handoff_rollback",
            "runtime_handoff_finalize",
        ] {
            assert!(action_allows_stale_daemon_handoff(action), "{action}");
        }
        for action in [
            "runtime_handoff_resume",
            "navigate",
            "click",
            "service_request",
        ] {
            assert!(!action_allows_stale_daemon_handoff(action), "{action}");
        }
    }
}
