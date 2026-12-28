//! Exact-profile selection for the chromiumQ Remote View entry.

use agent_browser_service_model::{
    BrowserSessionState, ManagedBrowserInstance, ManagedBrowserSession, ManagedBrowserTab,
    RemoteViewTabHandoff,
};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) mod recovery;

pub(crate) const PROFILE: &str = "baker-personal";
pub(crate) const SESSION: &str = "chromiumq-baker-personal";
const ENTRY_LANE: &str = "chromiumq-entry";

/// Use the same authenticated daemon action for the local CLI and local MCP.
/// Once the old shared host exits, ordinary daemon startup recreates the
/// browserless entry lane and the new host reads the exact retained registration.
pub(crate) fn request(flags: &crate::flags::Flags) -> Result<Value, String> {
    let options = crate::connection::DaemonOptions {
        profile: None,
        runtime_profile: None,
        executable_path: None,
        provider: None,
        cdp: None,
        auto_connect: false,
        service_reconcile_interval_ms: Some(0),
        service_monitor_interval_ms: Some(0),
        ..crate::connection::DaemonOptions::from_flags(flags)
    };
    crate::connection::ensure_daemon(ENTRY_LANE, &options)?;
    let response = crate::connection::send_command_once(
        &json!({
            "action":"remote_view_open", "id":uuid::Uuid::new_v4().to_string(),
            "chromiumqOpenOrAttach":true,
        }),
        ENTRY_LANE,
    )?;
    if !response.success {
        return Err(response
            .error
            .unwrap_or_else(|| "chromiumq_request_refused".into()));
    }
    let result = response.data.ok_or("chromiumq_result_missing")?;
    if !matches!(result["status"].as_str(), Some("opened" | "attached"))
        || !result["viewerUrl"].is_string()
    {
        return Err("chromiumq_viewer_not_ready: rerun chromiumQ to check the same browser".into());
    }
    Ok(result)
}

/// Resolve an existing configured profile directory without the runtime default.
pub(crate) fn configured_profile_path(
    catalog_path: Option<&str>,
) -> Result<std::path::PathBuf, String> {
    let config = crate::flags::load_config(&[])?;
    let configured = config
        .runtime_profiles
        .as_ref()
        .and_then(|profiles| profiles.get(PROFILE))
        .and_then(|profile| profile.user_data_dir.as_deref())
        .or_else(|| {
            config
                .service
                .as_ref()?
                .profiles
                .as_ref()?
                .get(PROFILE)?
                .user_data_dir
                .as_deref()
        });
    let path = configured.or(catalog_path).filter(|path| !path.trim().is_empty()).ok_or(
        "chromiumq_profile_unconfigured: set runtimeProfiles.baker-personal.userDataDir or register baker-personal in the profile catalog",
    )?;
    if !path.starts_with("~/") && !std::path::Path::new(path).is_absolute() {
        return Err(
            "chromiumq_profile_path_unavailable: baker-personal requires an absolute directory"
                .into(),
        );
    }
    let path = crate::runtime_profile::resolve_profile(Some(path), Some(PROFILE))?.user_data_dir;
    path.canonicalize()
        .ok()
        .filter(|path| path.is_dir())
        .ok_or_else(|| "chromiumq_profile_path_unavailable: check runtimeProfiles.baker-personal.userDataDir or the profile catalog".into())
}

/// Serialize the decision with its launch or attachment across runtime hosts.
pub(crate) fn lock_profile(path: &std::path::Path) -> Result<std::fs::File, String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options
        .open(path)
        .map_err(|_| "chromiumq_profile_lock_unavailable")?;
    lock.lock()
        .map_err(|_| "chromiumq_profile_lock_unavailable")?;
    Ok(lock)
}

pub(crate) fn profile_lock() -> Result<std::fs::File, String> {
    let state_path = crate::native::service_store::default_service_state_path()?;
    let dir = state_path
        .parent()
        .ok_or("chromiumq_profile_lock_unavailable")?;
    std::fs::create_dir_all(dir).map_err(|_| "chromiumq_profile_lock_unavailable")?;
    lock_profile(&dir.join(format!("{SESSION}.lock")))
}

pub(crate) struct Attachment<'a> {
    pub session: &'a ManagedBrowserSession,
    pub handoff: &'a RemoteViewTabHandoff,
    pub stale_sessions: Vec<&'a str>,
}

/// Find the reciprocal session and current-tab records for a registered browser.
fn registered_current_tab<'a>(
    state: &'a BrowserSessionState,
    browser: &ManagedBrowserInstance,
    session_id: &str,
) -> Option<(&'a ManagedBrowserSession, &'a ManagedBrowserTab)> {
    let session = state.sessions.get(session_id).filter(|session| {
        session.id == session_id
            && session.profile_id == PROFILE
            && session.browser_id == browser.id
    })?;
    let tab_id = session.current_tab_id.as_ref()?;
    let tab = state.tabs.get(tab_id).filter(|tab| {
        tab.id == *tab_id
            && tab.browser_id == browser.id
            && tab.session_id == session.id
            && !tab.target_id.is_empty()
    })?;
    Some((session, tab))
}

/// Prefer the current tab's handoff, then consider live handoffs in the same session.
pub(crate) fn select_attachment<'a>(
    state: &'a BrowserSessionState,
    browser: &ManagedBrowserInstance,
    is_live: impl Fn(&str) -> bool,
) -> Result<Attachment<'a>, String> {
    select_attachment_with_trace(state, browser, is_live, |_, _| {})
}

fn select_attachment_with_trace<'a>(
    state: &'a BrowserSessionState,
    browser: &ManagedBrowserInstance,
    is_live: impl Fn(&str) -> bool,
    mut trace: impl FnMut(&str, &'static str),
) -> Result<Attachment<'a>, String> {
    const REFUSED: &str = "chromiumq_managed_session_missing_or_ambiguous";

    let mut eligible = None;
    let mut ambiguous = false;
    let mut stale_sessions = Vec::new();
    let mut seen_sessions = HashSet::new();
    for id in &browser.active_session_ids {
        if !seen_sessions.insert(id) {
            continue;
        }
        let Some((session, current_tab)) = registered_current_tab(state, browser, id) else {
            trace(id, "invalid_session_or_current_tab");
            continue;
        };

        let handoffs = state
            .remote_view_tab_handoffs
            .iter()
            .filter(|(id, handoff)| {
                &handoff.id == *id
                    && handoff.session_id == session.id
                    && !handoff.attachment_retired
            })
            .map(|(_, handoff)| handoff);
        let mut current = handoffs
            .clone()
            .filter(|handoff| handoff.tab_id == current_tab.id);
        let handoff = if let Some(handoff) = current.next() {
            if !is_live(&current_tab.target_id) {
                stale_sessions.push(session.id.as_str());
                trace(id, "current_handoff_target_missing");
                continue;
            }
            if current.next().is_some() {
                trace(id, "ambiguous_current_handoff");
                ambiguous = true;
                continue;
            }
            trace(id, "eligible_current_handoff");
            handoff
        } else {
            let mut fallback = handoffs
                .filter_map(|handoff| {
                    match state.tabs.get(&handoff.tab_id) {
                        Some(tab)
                            if tab.id == handoff.tab_id
                                && tab.session_id == session.id
                                && tab.browser_id == browser.id
                                && !tab.target_id.is_empty() =>
                        {
                            Some((handoff, is_live(&tab.target_id)))
                        }
                        // Closing a tab can leave its durable handoff behind.
                        None => Some((handoff, false)),
                        _ => None,
                    }
                })
                .peekable();
            let has_handoff = fallback.peek().is_some();
            let mut live = fallback.filter(|(_, live)| *live);
            let Some((handoff, _)) = live.next() else {
                if has_handoff || !is_live(&current_tab.target_id) {
                    stale_sessions.push(session.id.as_str());
                }
                trace(
                    id,
                    if has_handoff {
                        "fallback_handoff_target_missing"
                    } else {
                        "no_handoff"
                    },
                );
                continue;
            };
            if live.next().is_some() {
                trace(id, "ambiguous_fallback_handoff");
                ambiguous = true;
                continue;
            }
            trace(id, "eligible_fallback_handoff");
            handoff
        };

        if eligible.replace((session, handoff)).is_some() {
            ambiguous = true;
        }
    }
    if ambiguous {
        return Err(REFUSED.into());
    }
    let (session, handoff) = eligible.ok_or(REFUSED)?;
    Ok(Attachment {
        session,
        handoff,
        stale_sessions,
    })
}

/// Return the verified handoff without requiring the original worker's cache.
pub(crate) fn attach(
    browser: &ManagedBrowserInstance,
    attachment: &Attachment<'_>,
    viewer: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Value, String> {
    let Attachment {
        session, handoff, ..
    } = attachment;
    Ok(json!({
        "status":"attached", "sessionId":session.id, "sessionName":session.name,
        "profileId":PROFILE, "browserId":browser.id, "pid":browser.pid, "handoffId":handoff.id,
        "viewerUrl":viewer(&handoff.id)?,
    }))
}

/// Read CDP target IDs from the verified browser endpoint without activating a tab.
pub(crate) fn live_targets(endpoint: &str) -> Result<HashSet<String>, String> {
    #[derive(serde::Deserialize)]
    struct Target {
        id: String,
    }

    let unavailable = || "chromiumq_target_inventory_unavailable".to_string();
    let mut url = url::Url::parse(endpoint).map_err(|_| unavailable())?;
    url.set_scheme("http").map_err(|_| unavailable())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| unavailable())?;
    runtime.block_on(async {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(2))
            .build()
            .map_err(|_| unavailable())?;
        url.set_path("/json/version");
        let response = client
            .get(url.clone())
            .send()
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let version: Value = response.json().await.map_err(|_| unavailable())?;
        if version["webSocketDebuggerUrl"].as_str() != Some(endpoint) {
            return Err(unavailable());
        }
        url.set_path("/json/list");
        let response = client.get(url).send().await.map_err(|_| unavailable())?;
        if !response.status().is_success() {
            return Err(unavailable());
        }
        let inventory: Vec<Target> = response.json().await.map_err(|_| unavailable())?;
        let mut ids = HashSet::new();
        for target in inventory {
            if target.id.is_empty() || !ids.insert(target.id) {
                return Err(unavailable());
            }
        }
        Ok(ids)
    })
}

/// Run the open-or-attach decision against persisted inventory without a daemon.
/// Evaluate attachment eligibility using an offline snapshot and supplied page target IDs.
pub(crate) fn check_store_copy(
    path: &std::path::Path,
    target_file: &std::path::Path,
) -> Result<(Value, bool), String> {
    use crate::native::browser_session_store::BrowserSessionSqliteStore;

    let invalid_targets = || "chromiumq_preflight_invalid_targets".to_owned();
    let targets: HashSet<String> =
        serde_json::from_reader(std::fs::File::open(target_file).map_err(|_| invalid_targets())?)
            .map_err(|_| invalid_targets())?;
    if targets.contains("") {
        return Err(invalid_targets());
    }
    let state = BrowserSessionSqliteStore::open_standalone_copy(path)?
        .load_session_state()
        .map_err(|_| "chromiumq_preflight_invalid_store")?;
    let mut browsers = state
        .browsers
        .values()
        .filter(|row| row.profile_id == PROFILE);
    let (Some(browser), None) = (browsers.next(), browsers.next()) else {
        return Err("chromiumq_preflight_expected_one_profile_browser".into());
    };

    let mut eligibility = Vec::new();
    let selection = select_attachment_with_trace(
        &state,
        browser,
        |id| targets.contains(id),
        |id, reason| eligibility.push(json!({"sessionId":id,"reason":reason})),
    );
    let (action, session, reason) = match &selection {
        Ok(attachment) => ("attach", Some(attachment.session.id.as_str()), None),
        Err(reason) => ("refuse", None, Some(reason.as_str())),
    };
    Ok((
        json!({
            "action":action,"session":session,"reason":reason,"eligibility":eligibility,
        }),
        selection.is_ok(),
    ))
}

pub(crate) fn check() -> Result<Value, String> {
    use crate::native::browser_session_store::BrowserSessionSqliteStore;
    use crate::process_identity::{observe_process, ProcessObservation};
    crate::native::browser_session_remote_view::require_chromiumq_remote_view_configuration()?;
    let db = BrowserSessionSqliteStore::default_sqlite_path()?;
    let store = match std::fs::symlink_metadata(&db) {
        Ok(_) => Some(BrowserSessionSqliteStore::open_for_chromiumq_check(&db)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return Err("chromiumq_runtime_inventory_unavailable".into()),
    };
    let (state, catalog) = store
        .as_ref()
        .map(BrowserSessionSqliteStore::load_workspace_snapshot)
        .transpose()?
        .unwrap_or_default();
    let path = configured_profile_path(
        catalog
            .profiles
            .get(PROFILE)
            .map(|row| row.user_data_dir.as_str()),
    )?;
    validate_profile_aliases(&path, &catalog)?;
    let processes = profile_processes(&path)?;
    let managed = state
        .browsers
        .values()
        .filter(|browser| browser.profile_id == PROFILE)
        .filter(|browser| !matches!(observe_process(browser.pid), ProcessObservation::Missing))
        .collect::<Vec<_>>();
    let mut result = json!({
        "profilePath": path, "inMemoryProvenance": "unknown", "browserRowSource": null,
        "remoteViewConfigured": true,
        "pid": null, "cdpPort": null, "session": null, "handoffId": null,
        "worker": "not_applicable"
    });
    match select_profile(&managed, &processes)? {
        ProfileSelection::Open => {
            result["action"] = json!("open");
            result["session"] = json!(SESSION);
            result["proposedHandoff"] = json!(SESSION);
        }
        ProfileSelection::Legacy(process) => {
            result["action"] = json!("legacy_unbound");
            result["reason"] = json!("no owned desktop binding");
            result["pid"] = json!(process.pid);
            result["cdpPort"] =
                json!(crate::native::cdp::chrome::read_devtools_active_port(&path)
                    .map(|(port, _)| port));
        }
        ProfileSelection::Managed(browser, process) => {
            let store = store
                .as_ref()
                .ok_or("chromiumq_runtime_inventory_unavailable")?;
            let recorded = crate::native::browser_launch_custody_store::published_process_identity(
                store.remote_view_read_connection(),
                browser,
            )
            .map_err(|_| "chromiumq_managed_process_unregistered")?
            .ok_or("chromiumq_managed_process_unregistered")?;
            verify_identity(&path, process, &recorded, &browser.cdp_endpoint)?;
            let targets = live_targets(&browser.cdp_endpoint)?;
            verify_identity(&path, process, &recorded, &browser.cdp_endpoint)?;
            let attachment = select_attachment(&state, browser, |id| targets.contains(id))?;
            result["action"] = json!("attach");
            result["worker"] = json!(worker_status());
            result["browserRowSource"] = json!("persisted_sqlite");
            result["pid"] = json!(browser.pid);
            result["session"] = json!(attachment.session.id);
            result["handoffId"] = json!(attachment.handoff.id);
            result["staleSessions"] = json!(attachment.stale_sessions);
            result["cdpPort"] = json!(url::Url::parse(&browser.cdp_endpoint)
                .ok()
                .and_then(|url| url.port()));
        }
    }
    Ok(result)
}

/// A missing routed endpoint makes the worker unavailable to this invocation.
/// An existing pathname cannot establish the original worker's in-memory cache.
fn worker_status() -> &'static str {
    #[cfg(unix)]
    if std::fs::symlink_metadata(crate::connection::get_socket_path(ENTRY_LANE))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return "unavailable";
    }
    "unknown"
}

pub(crate) fn validate_profile_aliases(
    path: &std::path::Path,
    catalog: &agent_browser_service_model::BrowserProfileCatalog,
) -> Result<(), String> {
    if catalog.profiles.values().any(|candidate| {
        candidate.id != PROFILE
            && std::path::Path::new(&candidate.user_data_dir)
                .canonicalize()
                .ok()
                .as_deref()
                == Some(path)
    }) {
        return Err("chromiumq_profile_alias_ambiguous".into());
    }
    Ok(())
}

pub(crate) enum ProfileSelection<'a> {
    Open,
    Legacy(&'a crate::process_identity::ObservedProcessIdentity),
    Managed(
        &'a ManagedBrowserInstance,
        &'a crate::process_identity::ObservedProcessIdentity,
    ),
}

pub(crate) fn select_profile<'a>(
    managed: &[&'a ManagedBrowserInstance],
    processes: &'a [crate::process_identity::ObservedProcessIdentity],
) -> Result<ProfileSelection<'a>, String> {
    match (managed, processes) {
        ([], []) => Ok(ProfileSelection::Open),
        ([], [process]) => Ok(ProfileSelection::Legacy(process)),
        ([browser], [process]) if browser.pid == process.pid => {
            Ok(ProfileSelection::Managed(browser, process))
        }
        _ => Err("chromiumq_profile_owner_mismatch_or_ambiguous".into()),
    }
}

/// Locate physical users of the exact profile, regardless of registry state.
#[cfg(target_os = "linux")]
pub(crate) fn profile_processes(
    profile: &std::path::Path,
) -> Result<Vec<crate::process_identity::ObservedProcessIdentity>, String> {
    scan_profile_processes(profile, false)
}

#[cfg(target_os = "linux")]
fn scan_profile_processes(
    profile: &std::path::Path,
    require_complete_inventory: bool,
) -> Result<Vec<crate::process_identity::ObservedProcessIdentity>, String> {
    use crate::process_identity::{command_line_option_value, observe_process, ProcessObservation};
    let mut matches = Vec::new();
    for entry in
        std::fs::read_dir("/proc").map_err(|_| "chromiumq_process_inventory_unavailable")?
    {
        let entry = entry.map_err(|_| "chromiumq_process_inventory_unavailable")?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        // Read only argv before collecting executable evidence. Observing an
        // unrelated process through the namespace observer would be excessive.
        let raw = match std::fs::read(entry.path().join("cmdline")) {
            Ok(raw) => raw,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error)
                if !require_complete_inventory
                    && error.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                continue
            }
            Err(_) => return Err("chromiumq_process_inventory_unavailable".into()),
        };
        let args = raw
            .split(|byte| *byte == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8_lossy(arg).into_owned())
            .collect::<Vec<_>>();
        if command_line_option_value(&args, "--type").is_some() {
            continue;
        }
        let Some(candidate) = command_line_option_value(&args, "--user-data-dir") else {
            continue;
        };
        // A relative profile argument is relative to that process, not this
        // recovery command. Without an absolute candidate we cannot rule it out.
        if require_complete_inventory && !std::path::Path::new(candidate).is_absolute() {
            return Err("chromiumq_process_inventory_unavailable".into());
        }
        let candidate = match std::fs::canonicalize(candidate) {
            Ok(candidate) => candidate,
            Err(_) if !require_complete_inventory => continue,
            Err(_) => return Err("chromiumq_process_inventory_unavailable".into()),
        };
        if candidate == profile {
            let ProcessObservation::Observed(process) = observe_process(pid) else {
                return Err("chromiumq_profile_process_changed: rerun chromiumQ".into());
            };
            if process.command_line.as_ref() != Some(&args) {
                return Err("chromiumq_profile_process_changed: rerun chromiumQ".into());
            }
            matches.push(process);
        }
    }
    if matches.is_empty()
        && crate::native::browser_session_profile_reuse::current_profile_browser_identity(profile)?
            .is_some()
    {
        return Err("chromiumq_profile_process_inventory_mismatch".into());
    }
    Ok(matches)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn profile_processes(
    _: &std::path::Path,
) -> Result<Vec<crate::process_identity::ObservedProcessIdentity>, String> {
    Err("chromiumq_requires_linux".into())
}

pub(crate) fn verify_identity(
    profile: &std::path::Path,
    process: &crate::process_identity::ObservedProcessIdentity,
    recorded: &agent_browser_service_model::RecordedProcessIdentity,
    endpoint: &str,
) -> Result<(), String> {
    use crate::process_identity::{observe_process, ProcessObservation};
    let (port, endpoint_path) = crate::native::cdp::chrome::read_devtools_active_port(profile)
        .filter(|(port, path)| *port != 0 && path.starts_with("/devtools/browser/"))
        .ok_or("chromiumq_endpoint_mismatch")?;
    let endpoint = url::Url::parse(endpoint).map_err(|_| "chromiumq_endpoint_mismatch")?;
    let loopback = match endpoint.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !loopback
        || endpoint.scheme() != "ws"
        || endpoint.port() != Some(port)
        || endpoint.path() != endpoint_path
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || process.pid != recorded.pid
        || recorded.start_token.is_empty()
        || process.start_token.as_deref() != Some(&recorded.start_token)
        || process.executable_path.is_none()
        || process.executable_path != recorded.executable_path
        || observe_process(process.pid) != ProcessObservation::Observed(process.clone())
    {
        return Err("chromiumq_process_identity_mismatch".into());
    }
    Ok(())
}

pub(crate) fn managed_viewer(handoff: &str) -> Result<String, String> {
    let origin = super::super::super::browser_session_remote_view::configured_public_origin()?;
    let route =
        super::super::super::browser_session_remote_view::resolve_handoff_desktop_route(handoff)?;
    if route
        .strip_prefix('/')
        .is_none_or(|slot| slot.parse::<u32>().is_err())
    {
        return Err("remote_view_presentation_path_invalid".into());
    }
    origin
        .join(&route)
        .map(|viewer| viewer.to_string())
        .map_err(|_| "remote_view_presentation_path_invalid".into())
}

/// A legacy route may have a live browser even after its CLI daemon exits.
pub(crate) fn require_legacy_browser_closed(session: &str) -> Result<(), String> {
    let state = crate::native::service_store::load_default_service_state_snapshot()?;
    for browser in state.browsers.values().filter(|browser| {
        browser.profile_id.as_deref() == Some(PROFILE)
            && browser
                .active_session_ids
                .iter()
                .any(|name| name == session)
    }) {
        if let Some(pid) = browser.pid {
            require_browser_pid_exited(pid)?;
        }
    }
    Ok(())
}

/// Report success only after the known browser PID has left the process table.
pub(crate) fn require_browser_pid_exited(pid: u32) -> Result<(), String> {
    use crate::process_identity::{observe_process, ProcessObservation};
    if matches!(observe_process(pid), ProcessObservation::Missing) {
        Ok(())
    } else {
        Err(format!("close_incomplete:pid={pid}"))
    }
}

pub(crate) fn require_no_legacy_owner(profile: &std::path::Path) -> Result<(), String> {
    use crate::process_identity::{observe_process, ProcessObservation};
    use crate::runtime_owner_transfer::ProfileOwnerState;
    let state = crate::native::service_store::load_default_service_state_snapshot()?;
    let digest = agent_browser_lease_authority::canonical_profile_identity_digest(profile)?;
    let live = |pid| !matches!(observe_process(pid), ProcessObservation::Missing);
    let owner_blocks_open = state
        .runtime_owner_registry
        .owner(&digest)
        .is_some_and(|owner| {
            owner.pending_transfer.is_some()
                || (owner.state == ProfileOwnerState::Ready
                    && state
                        .browsers
                        .get(&owner.browser_id)
                        .filter(|browser| browser.profile_id.as_deref() == Some(PROFILE))
                        .and_then(|browser| browser.pid)
                        .is_none_or(live))
        });
    if owner_blocks_open
        || state.browsers.values().any(|browser| {
            browser.profile_id.as_deref() == Some(PROFILE) && browser.pid.is_some_and(live)
        })
    {
        return Err("chromiumq_legacy_owner_present".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_browser_service_model::ManagedBrowserTab;

    #[test]
    fn chromiumq_copy_preflight_reports_all_candidates_without_mutating_store() {
        use crate::native::browser_session_store::BrowserSessionSqliteStore;

        struct TempDirectory(std::path::PathBuf);
        impl Drop for TempDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let root = TempDirectory(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
        std::fs::create_dir(&root.0).unwrap();
        let (mut state, browser) = chromiumq_attachment_fixture(true);
        state.browsers.insert(browser.id.clone(), browser);
        state.remote_view_tab_handoffs.insert(
            "old-handoff".into(),
            serde_json::from_value(json!({
                "id":"old-handoff", "sessionId":"stale", "tabId":"stale-tab"
            }))
            .unwrap(),
        );
        let (store, _) =
            BrowserSessionSqliteStore::open_or_migrate(&root.0, &root.0.join("legacy.json"))
                .unwrap();
        store.save_session_state(&state).unwrap();
        store.create_verified_backup().unwrap();
        let copy = root
            .0
            .join("browser-runtime-backups/runtime.current.sqlite3");
        let targets = root.0.join("page-targets.json");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o400)).unwrap();
        }
        let before = std::fs::read(&copy).unwrap();
        let copy_dir = copy.parent().unwrap();
        let directory_entries = || {
            std::fs::read_dir(copy_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<HashSet<_>>()
        };
        let entries = directory_entries();

        std::fs::write(&targets, r#"["live-target","stale-target"]"#).unwrap();
        let (ambiguous, attachable) = check_store_copy(&copy, &targets).unwrap();
        assert!(!attachable);
        assert_eq!(
            ambiguous,
            json!({
                "action":"refuse","session":null,"reason":"chromiumq_managed_session_missing_or_ambiguous",
                "eligibility":[
                    {"sessionId":"session","reason":"eligible_current_handoff"},
                    {"sessionId":"stale","reason":"eligible_current_handoff"}
                ],
            })
        );

        std::fs::write(&targets, r#"["live-target"]"#).unwrap();
        let (single, attachable) = check_store_copy(&copy, &targets).unwrap();
        assert!(attachable);
        assert_eq!(
            single,
            json!({
                "action":"attach","session":"session","reason":null,
                "eligibility":[
                    {"sessionId":"session","reason":"eligible_current_handoff"},
                    {"sessionId":"stale","reason":"current_handoff_target_missing"}
                ],
            })
        );
        assert_eq!(before, std::fs::read(&copy).unwrap());
        assert_eq!(entries, directory_entries());

        let wal = copy.with_extension("sqlite3-wal");
        std::fs::write(&wal, b"unmerged fixture sidecar").unwrap();
        assert_eq!(
            check_store_copy(&copy, &targets).unwrap_err(),
            "chromiumq_preflight_invalid_store"
        );
        assert_eq!(std::fs::read(&wal).unwrap(), b"unmerged fixture sidecar");
    }

    #[test]
    fn chromiumq_open_or_attach_reuses_exact_session_and_viewer() {
        check_chromiumq_attachment(false);
    }

    #[test]
    fn chromiumq_attach_ignores_stale_session() {
        check_chromiumq_attachment(true);
    }

    #[test]
    fn chromiumq_refuses_two_live_fallback_handoffs_in_one_session() {
        let (mut state, browser) = chromiumq_attachment_fixture(false);
        let original = state.tabs["tab"].clone();
        for (tab_id, target_id) in [("second", "second-target"), ("current", "current-target")] {
            state.tabs.insert(
                tab_id.into(),
                ManagedBrowserTab {
                    id: tab_id.into(),
                    target_id: target_id.into(),
                    ..original.clone()
                },
            );
        }
        state.remote_view_tab_handoffs.insert(
            "second-handoff".into(),
            serde_json::from_value(json!({
                "id":"second-handoff", "sessionId":"session", "tabId":"second"
            }))
            .unwrap(),
        );
        let targets = HashSet::from([
            "live-target".to_owned(),
            "second-target".to_owned(),
            "current-target".to_owned(),
        ]);
        assert_eq!(
            select_attachment(&state, &browser, |id| targets.contains(id))
                .unwrap()
                .handoff
                .id,
            "handoff"
        );
        state.sessions.get_mut("session").unwrap().current_tab_id = Some("current".into());
        assert_eq!(
            select_attachment(&state, &browser, |id| targets.contains(id))
                .err()
                .as_deref(),
            Some("chromiumq_managed_session_missing_or_ambiguous")
        );
        let mut targets = targets;
        targets.remove("second-target");
        assert_eq!(
            select_attachment(&state, &browser, |id| targets.contains(id))
                .unwrap()
                .handoff
                .id,
            "handoff"
        );
    }

    #[cfg(target_os = "linux")]
    const ABSENT_PID: u32 = 4_194_305;
    #[cfg(target_os = "linux")]
    const PRIOR_BOOT: &str = "linux:00000000-0000-4000-8000-000000000001";

    #[cfg(target_os = "linux")]
    fn persisted_chromiumq_attachment(
        pid: u32,
        boot_epoch: &str,
    ) -> (
        crate::native::browser_session_store::BrowserSessionSqliteStore,
        BrowserSessionState,
        agent_browser_service_model::BrowserLaunchIntent,
        std::path::PathBuf,
    ) {
        use crate::native::browser_session_store::BrowserSessionSqliteStore;
        use agent_browser_service_model::{
            BrowserLaunch, BrowserLaunchCustodyStore, BrowserLaunchIntent, BrowserProfileCatalog,
            BrowserProfileCatalogEntry, BrowserProfileKind, RecordedProcessIdentity,
            RemoteViewAssignmentRecord, RemoteViewFixedDesktop,
        };

        let db = BrowserSessionSqliteStore::default_sqlite_path().unwrap();
        let directory = db.parent().unwrap();
        let (mut store, _) =
            BrowserSessionSqliteStore::open_or_migrate(directory, &directory.join("legacy.json"))
                .unwrap();
        let profile = directory.join("profile");
        std::fs::create_dir(&profile).unwrap();
        let mut catalog = BrowserProfileCatalog::default();
        catalog.profiles.insert(
            PROFILE.into(),
            BrowserProfileCatalogEntry {
                id: PROFILE.into(),
                name: PROFILE.into(),
                user_data_dir: profile.to_str().unwrap().into(),
                kind: BrowserProfileKind::Named,
            },
        );
        store.save_profile_catalog(&catalog).unwrap();

        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let assignment: RemoteViewAssignmentRecord =
            serde_json::from_value(fixture["assignment"].clone()).unwrap();
        let (mut state, mut browser) = chromiumq_attachment_fixture(false);
        browser.pid = pid;
        browser.desktop = Some(RemoteViewFixedDesktop {
            desktop_id: assignment.desktop_id.clone(),
            generation: assignment.generation,
            friendly_route_label: "fixture".into(),
        });
        state.sessions.get_mut("session").unwrap().name = SESSION.into();
        state.browsers.insert(browser.id.clone(), browser.clone());
        let baseline = store.load_session_state().unwrap();
        let intent = BrowserLaunchIntent {
            intent_id: uuid::Uuid::new_v4().to_string(),
            profile_id: PROFILE.into(),
            assignment,
        };
        store.admit_launch_intent(&intent, &baseline).unwrap();
        store
            .observe_launch_intent(
                &intent,
                &BrowserLaunch {
                    process_identity: Some(RecordedProcessIdentity {
                        pid: browser.pid,
                        start_token: format!("{boot_epoch}:123"),
                        executable_path: Some("/fixture/chromium".into()),
                        browser_family: None,
                    }),
                    browser_id: browser.id,
                    pid: browser.pid,
                    cdp_endpoint: browser.cdp_endpoint,
                    desktop: browser.desktop,
                },
            )
            .unwrap();
        store
            .publish_launch_intent(&intent, &baseline, &state)
            .unwrap();
        (store, state, intent, profile)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chromiumq_recover_attachment_settles_proven_absence() {
        if crate::test_utils::run_in_isolated_process(
            module_path!(),
            "chromiumq_recover_attachment_settles_proven_absence",
            &[],
        ) {
            return;
        }
        use agent_browser_service_model::{BrowserLaunchCustodyStore, LaunchCustodyAdmission};
        let (mut store, state, mut intent, profile) =
            persisted_chromiumq_attachment(ABSENT_PID, PRIOR_BOOT);
        let lock = profile.join("SingletonLock");
        std::os::unix::fs::symlink("unknown-host-42", &lock).unwrap();
        assert_eq!(
            recovery::recover(SESSION, None).unwrap_err(),
            "chromiumq_attachment_binding_changed"
        );
        assert_eq!(store.load_session_state().unwrap(), state);
        std::fs::remove_file(lock).unwrap();

        let result = recovery::recover(SESSION, None).unwrap();
        assert_eq!(
            result,
            json!({"status":"settled","sessionId":"session","browserId":"browser"})
        );
        let current = store.load_session_state().unwrap();
        assert!(current
            .sessions
            .values()
            .all(|session| session.name != SESSION));
        assert!(current.browsers.is_empty());
        assert_eq!(current.session_history[0].name, SESSION);
        assert_eq!(current.tab_history[0].id, "tab");
        assert!(current.remote_view_tab_handoffs["handoff"].target_expired);
        assert!(profile.read_dir().unwrap().next().is_none());

        // The next ordinary open can reserve a new browser for the profile.
        intent.intent_id = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            store.admit_launch_intent(&intent, &current).unwrap(),
            LaunchCustodyAdmission::New
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chromiumq_recover_attachment_refuses_missing_pid_on_same_boot() {
        if crate::test_utils::run_in_isolated_process(
            module_path!(),
            "chromiumq_recover_attachment_refuses_missing_pid_on_same_boot",
            &[],
        ) {
            return;
        }
        let boot = crate::process_identity::current_boot_epoch().unwrap();
        let (store, state, _, _) = persisted_chromiumq_attachment(ABSENT_PID, &boot);
        assert_eq!(
            recovery::recover(SESSION, None).unwrap_err(),
            "chromiumq_attachment_binding_changed"
        );
        assert_eq!(store.load_session_state().unwrap(), state);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn chromiumq_recover_attachment_refuses_present_pid_from_prior_boot() {
        if crate::test_utils::run_in_isolated_process(
            module_path!(),
            "chromiumq_recover_attachment_refuses_present_pid_from_prior_boot",
            &[],
        ) {
            return;
        }
        let (store, state, _, _) = persisted_chromiumq_attachment(std::process::id(), PRIOR_BOOT);
        assert_eq!(
            recovery::recover(SESSION, None).unwrap_err(),
            "chromiumq_attachment_binding_changed"
        );
        assert_eq!(store.load_session_state().unwrap(), state);
    }

    #[test]
    fn chromiumq_recovers_live_current_target_without_a_handoff() {
        let (mut state, mut browser) = chromiumq_attachment_fixture(false);
        browser.desktop = Some(agent_browser_service_model::RemoteViewFixedDesktop {
            desktop_id: "fixture-desktop".into(),
            generation: 1,
            friendly_route_label: "fixture".into(),
        });
        state.browsers.insert(browser.id.clone(), browser.clone());
        let original = state.tabs["tab"].clone();
        let mut targets = HashSet::from([original.target_id.clone()]);
        for index in 1..=4 {
            let tab_id = format!("extra-{index}");
            let target_id = format!("extra-target-{index}");
            let mut tab = original.clone();
            tab.id = tab_id.clone();
            tab.target_id = target_id.clone();
            state.tabs.insert(tab_id.clone(), tab);
            targets.insert(target_id);
            if index == 4 {
                state.sessions.get_mut("session").unwrap().current_tab_id = Some(tab_id);
            } else {
                let id = format!("extra-handoff-{index}");
                agent_browser_service_model::retain_remote_view_tab_handoff(
                    &mut state, &id, "session", &tab_id,
                )
                .unwrap();
            }
        }
        assert_eq!(
            select_attachment(&state, &browser, |id| targets.contains(id))
                .err()
                .as_deref(),
            Some("chromiumq_managed_session_missing_or_ambiguous")
        );

        state.retention_policy.durable_handoff_ttl_ms = Some(1_000);
        let (recovered, report) = recovery::plan_recovery(
            &state,
            &browser,
            "session",
            None,
            &targets,
            "new-binding",
            5,
        )
        .unwrap();
        assert_eq!(report["liveTargetCount"], 5);
        assert_eq!(report["liveHandoffCount"], 4);
        assert_eq!(report["retiredHandoffCount"], 4);
        assert_eq!(report["targetId"], "extra-target-4");
        assert_eq!(report["currentTargetFallback"], false);
        assert_eq!(report["handoffId"], "new-binding");
        assert_eq!(
            recovered.remote_view_tab_handoffs["new-binding"].expires_at_ms,
            Some(1_005)
        );
        assert_eq!(recovered.tabs, state.tabs);
        assert_eq!(recovered.browsers, state.browsers);
        assert_eq!(recovered.sessions, state.sessions);
        for id in state.remote_view_tab_handoffs.keys() {
            let mut original = state.remote_view_tab_handoffs[id].clone();
            original.attachment_retired = true;
            assert_eq!(recovered.remote_view_tab_handoffs[id], original);
        }
        let attachment =
            select_attachment(&recovered, &browser, |id| targets.contains(id)).unwrap();
        assert_eq!(attachment.handoff.tab_id, "extra-4");

        // Explicit override uses the registered fallback rather than the live
        // current target, and leaves every physical tab and viewer link intact.
        let (selected, override_report) = recovery::plan_recovery(
            &state,
            &browser,
            "session",
            Some("handoff"),
            &targets,
            "unused",
            5,
        )
        .unwrap();
        assert_eq!(override_report["targetId"], "live-target");
        assert_eq!(override_report["currentTargetFallback"], false);
        assert_eq!(override_report["retiredHandoffCount"], 3);
        assert_eq!(selected.tabs, state.tabs);
        assert_eq!(
            select_attachment(&selected, &browser, |id| targets.contains(id))
                .unwrap()
                .handoff
                .id,
            "handoff"
        );
        assert!(
            agent_browser_service_model::resolve_remote_view_tab_handoff(
                &selected,
                "extra-handoff-1"
            )
            .is_ok()
        );

        let mut missing = targets.clone();
        missing.remove("live-target");
        assert_eq!(
            recovery::plan_recovery(
                &state,
                &browser,
                "session",
                Some("handoff"),
                &missing,
                "unused",
                5,
            )
            .unwrap_err(),
            "chromiumq_attachment_override_unverified"
        );
    }

    #[test]
    fn chromiumq_recovers_externally_closed_current_target() {
        let (mut state, mut browser) = chromiumq_attachment_fixture(false);
        browser.desktop = Some(agent_browser_service_model::RemoteViewFixedDesktop {
            desktop_id: "fixture-desktop".into(),
            generation: 1,
            friendly_route_label: "fixture".into(),
        });
        state.browsers.insert(browser.id.clone(), browser.clone());
        let original = state.tabs["tab"].clone();
        for (tab_id, target_id) in [("first-tab", "target-b"), ("second-tab", "target-a")] {
            let mut tab = original.clone();
            tab.id = tab_id.into();
            tab.target_id = target_id.into();
            state.tabs.insert(tab.id.clone(), tab);
            agent_browser_service_model::retain_remote_view_tab_handoff(
                &mut state, tab_id, "session", tab_id,
            )
            .unwrap();
            state
                .remote_view_tab_handoffs
                .get_mut(tab_id)
                .unwrap()
                .attachment_retired = true;
        }
        let mut foreign = original.clone();
        foreign.id = "foreign-tab".into();
        foreign.session_id = "foreign-session".into();
        foreign.target_id = "aaa-foreign".into();
        state.tabs.insert(foreign.id.clone(), foreign.clone());

        let inventory = HashSet::from(["target-b".into(), "target-a".into(), "aaa-foreign".into()]);
        let (recovered, report) =
            recovery::plan_recovery(&state, &browser, "session", None, &inventory, "new", 5)
                .unwrap();
        assert_eq!(report["currentTargetFallback"], true);
        assert_eq!(report["targetId"], "target-a");
        assert_eq!(
            recovered.sessions["session"].current_tab_id.as_deref(),
            Some("second-tab")
        );
        assert_eq!(recovered.tabs, state.tabs);
        assert_eq!(recovered.browsers, state.browsers);
        let attachment =
            select_attachment(&recovered, &browser, |id| inventory.contains(id)).unwrap();
        assert_eq!(attachment.handoff.tab_id, "second-tab");
        assert!(recovered.remote_view_tab_handoffs["first-tab"].attachment_retired);

        let only_foreign = HashSet::from(["aaa-foreign".into()]);
        assert_eq!(
            recovery::plan_recovery(&state, &browser, "session", None, &only_foreign, "new", 5)
                .unwrap_err(),
            "chromiumq_attachment_current_target_missing"
        );

        foreign.target_id = "target-a".into();
        state.tabs.insert(foreign.id.clone(), foreign);
        assert_eq!(
            recovery::plan_recovery(&state, &browser, "session", None, &inventory, "new", 5)
                .unwrap_err(),
            "chromiumq_attachment_binding_changed"
        );
    }

    fn chromiumq_attachment_fixture(
        with_stale_session: bool,
    ) -> (BrowserSessionState, ManagedBrowserInstance) {
        let mut browser = ManagedBrowserInstance {
            id: "browser".into(),
            profile_id: PROFILE.into(),
            pid: 7,
            cdp_endpoint: "ws://127.0.0.1:9222/devtools/browser/fixture".into(),
            desktop: None,
            active_session_ids: vec!["session".into()],
        };
        let session = ManagedBrowserSession {
            restricted_instance: None,
            id: "session".into(),
            name: "chromiumq-fixture".into(),
            profile_id: PROFILE.into(),
            browser_id: browser.id.clone(),
            created_at_ms: 1,
            last_activity_at_ms: 1,
            expires_at_ms: 10,
            current_tab_id: Some("tab".into()),
        };
        let handoff: RemoteViewTabHandoff = serde_json::from_value(json!({
            "id":"handoff","sessionId":session.id,"tabId":"tab"
        }))
        .unwrap();
        let tab = ManagedBrowserTab {
            id: "tab".into(),
            target_id: "live-target".into(),
            browser_id: browser.id.clone(),
            session_id: session.id.clone(),
            created_at_ms: 1,
            last_activity_at_ms: 1,
        };
        let mut state = BrowserSessionState::default();
        if with_stale_session {
            let stale = ManagedBrowserSession {
                restricted_instance: None,
                id: "stale".into(),
                name: "chromiumq-old-fixture".into(),
                current_tab_id: Some("stale-tab".into()),
                ..session.clone()
            };
            browser.active_session_ids.push(stale.id.clone());
            state.tabs.insert(
                "stale-tab".into(),
                ManagedBrowserTab {
                    id: "stale-tab".into(),
                    target_id: "stale-target".into(),
                    session_id: stale.id.clone(),
                    ..tab.clone()
                },
            );
            state.sessions.insert(stale.id.clone(), stale);
        }
        state.sessions.insert(session.id.clone(), session);
        state
            .remote_view_tab_handoffs
            .insert(handoff.id.clone(), handoff);
        state.tabs.insert(tab.id.clone(), tab);
        (state, browser)
    }

    fn check_chromiumq_attachment(with_stale_session: bool) {
        let (mut state, browser) = chromiumq_attachment_fixture(with_stale_session);
        let before = state.clone();
        let targets = HashSet::from(["live-target".to_owned()]);
        let attachment = select_attachment(&state, &browser, |id| targets.contains(id)).unwrap();
        if with_stale_session {
            assert_eq!(attachment.stale_sessions, ["stale"]);
        } else {
            assert!(attachment.stale_sessions.is_empty());
        }

        let viewer = |id: &str| {
            assert_eq!(id, "handoff");
            Ok("https://viewer.example.test:9443/1".into())
        };
        let first = attach(&browser, &attachment, viewer).unwrap();
        let second = attach(&browser, &attachment, viewer).unwrap();
        assert_eq!(first, second);
        assert_eq!(first["status"], "attached");
        assert_eq!(first["sessionId"], "session");
        assert_eq!(first["viewerUrl"], "https://viewer.example.test:9443/1");
        assert_eq!(state, before);
        if with_stale_session {
            let mut both_live = targets;
            both_live.insert("stale-target".into());
            let attachment =
                select_attachment(&state, &browser, |id| both_live.contains(id)).unwrap();
            assert!(attachment.stale_sessions.is_empty());
            assert_eq!(attachment.session.id, "session");

            state.remote_view_tab_handoffs.insert(
                "other".into(),
                serde_json::from_value(json!({
                    "id":"other", "sessionId":"stale", "tabId":"stale-tab"
                }))
                .unwrap(),
            );
            assert_eq!(
                select_attachment(&state, &browser, |id| both_live.contains(id))
                    .err()
                    .as_deref(),
                Some("chromiumq_managed_session_missing_or_ambiguous"),
            );
        }
    }

    #[test]
    fn chromiumq_marks_closed_handoff_tab_stale_when_its_session_has_a_live_current_tab() {
        let (mut state, browser) = chromiumq_attachment_fixture(true);
        state.remote_view_tab_handoffs.insert(
            "closed-handoff".into(),
            serde_json::from_value(json!({
                "id":"closed-handoff", "sessionId":"stale", "tabId":"closed-tab"
            }))
            .unwrap(),
        );
        let attachment = select_attachment(&state, &browser, |id| {
            matches!(id, "live-target" | "stale-target")
        })
        .unwrap();
        assert_eq!(attachment.handoff.id, "handoff");
        assert_eq!(attachment.stale_sessions, ["stale"]);
    }

    #[test]
    fn chromiumq_target_inventory_requires_successful_exact_endpoint() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        for status in ["200 OK", "503 Unavailable"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = format!(
                "ws://{}/devtools/browser/fixture",
                listener.local_addr().unwrap()
            );
            std::thread::scope(|scope| {
                listener.set_nonblocking(true).unwrap();
                scope.spawn(|| {
                    for (path, status, body) in [
                        (
                            "/json/version",
                            "200 OK",
                            json!({"webSocketDebuggerUrl": endpoint}).to_string(),
                        ),
                        (
                            "/json/list",
                            status,
                            json!([{"id":"live-target"}]).to_string(),
                        ),
                    ] {
                        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
                        let mut socket = loop {
                            match listener.accept() {
                                Ok((socket, _)) => break socket,
                                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
                                    && std::time::Instant::now() < deadline =>
                                {
                                    std::thread::sleep(std::time::Duration::from_millis(5));
                                }
                                Err(error) => panic!("target fixture accepts a request: {error}"),
                            }
                        };
                        socket.set_read_timeout(Some(std::time::Duration::from_secs(3))).unwrap();
                        let mut request = String::new();
                        BufReader::new(&socket).read_line(&mut request).unwrap();
                        assert!(request.starts_with(&format!("GET {path} ")));
                        write!(
                            socket,
                            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len(),
                        ).unwrap();
                    }
                });
                let targets = live_targets(&endpoint);
                if status == "200 OK" {
                    assert_eq!(targets.unwrap(), HashSet::from(["live-target".to_owned()]));
                } else {
                    assert_eq!(
                        targets.unwrap_err(),
                        "chromiumq_target_inventory_unavailable"
                    );
                }
            });
        }
    }

    #[test]
    fn chromiumq_open_or_attach_serializes_concurrent_empty_profile_decisions() {
        use std::sync::{Arc, Barrier, Mutex};
        let temp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&temp).unwrap();
        let lock = temp.join("profile.lock");
        let ready = Arc::new(Barrier::new(2));
        let published = Mutex::new(None);
        let mut outcomes = std::thread::scope(|scope| {
            let calls = (0..2)
                .map(|_| {
                    let ready = ready.clone();
                    let lock = &lock;
                    let published = &published;
                    scope.spawn(move || {
                        ready.wait();
                        let _guard = lock_profile(lock).unwrap();
                        // Fixture substitutes only profile inventory and launch
                        // publication. Both callers use the production lock/selector.
                        let owner = published.lock().unwrap().clone();
                        let result = match owner {
                            None => {
                                assert!(matches!(
                                    select_profile(&[], &[]),
                                    Ok(ProfileSelection::Open)
                                ));
                                std::thread::yield_now();
                                let browser = ManagedBrowserInstance {
                                    id: "browser".into(),
                                    profile_id: PROFILE.into(),
                                    pid: 7,
                                    cdp_endpoint: "ws://127.0.0.1:9222/devtools/browser/fixture"
                                        .into(),
                                    desktop: None,
                                    active_session_ids: vec!["session".into()],
                                };
                                let process = crate::process_identity::ObservedProcessIdentity {
                                    pid: 7,
                                    start_token: Some("fixture".into()),
                                    executable_path: None,
                                    browser_family: None,
                                    command_line: None,
                                };
                                *published.lock().unwrap() = Some((browser, process));
                                "opened"
                            }
                            Some((browser, process)) => {
                                assert!(matches!(
                                    select_profile(&[&browser], &[process]),
                                    Ok(ProfileSelection::Managed(_, _))
                                ));
                                "attached"
                            }
                        };
                        result
                    })
                })
                .collect::<Vec<_>>();
            calls
                .into_iter()
                .map(|call| call.join().unwrap())
                .collect::<Vec<_>>()
        });
        outcomes.sort_unstable();
        assert_eq!(outcomes, ["attached", "opened"]);
        std::fs::remove_dir_all(temp).unwrap();
    }
}
