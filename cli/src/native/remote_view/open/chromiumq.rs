//! Exact-profile selection for the chromiumQ Remote View entry.

use agent_browser_service_model::{BrowserSessionState, ManagedBrowserInstance};
use serde_json::{json, Value};

pub(crate) const PROFILE: &str = "baker-personal";
pub(crate) const SESSION: &str = "chromiumq-baker-personal";

/// Use the same authenticated daemon action for the local CLI and local MCP.
pub(crate) fn request(flags: &crate::flags::Flags) -> Result<Value, String> {
    let session = "chromiumq-entry";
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
    crate::connection::ensure_daemon(session, &options)?;
    let response = crate::connection::send_command_once(
        &json!({
            "action":"remote_view_open", "id":uuid::Uuid::new_v4().to_string(),
            "chromiumqOpenOrAttach":true,
        }),
        session,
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

/// Return the same logical session on every call while its worker remains available.
pub(crate) fn attach(
    state: &BrowserSessionState,
    browser: &ManagedBrowserInstance,
    worker_ready: impl FnOnce() -> Result<bool, String>,
    viewer: impl FnOnce(&str) -> Result<String, String>,
) -> Result<Value, String> {
    let mut sessions = browser
        .active_session_ids
        .iter()
        .filter_map(|id| {
            state.sessions.get(id).filter(|session| {
                session.id == *id
                    && session.profile_id == PROFILE
                    && session.browser_id == browser.id
            })
        })
        .collect::<Vec<_>>();
    let session = if let [session] = sessions.as_slice() {
        *session
    } else {
        sessions.retain(|session| session.name == SESSION);
        let [session] = sessions.as_slice() else {
            return Err("chromiumq_managed_session_missing_or_ambiguous".into());
        };
        *session
    };
    let mut handoffs = state.remote_view_tab_handoffs.values().filter(|handoff| {
        handoff.session_id == session.id && Some(&handoff.tab_id) == session.current_tab_id.as_ref()
    });
    let handoff = handoffs.next().ok_or("chromiumq_viewer_binding_missing")?;
    if handoffs.next().is_some() {
        return Err("chromiumq_viewer_binding_ambiguous".into());
    }
    if !worker_ready().unwrap_or(false) {
        return Err("chromiumq_worker_lost: close that browser window and rerun chromiumQ".into());
    }
    Ok(json!({
        "status":"attached", "sessionId":session.id, "sessionName":session.name,
        "profileId":PROFILE, "browserId":browser.id, "pid":browser.pid, "handoffId":handoff.id,
        "viewerUrl":viewer(&handoff.id)?,
    }))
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
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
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
        if command_line_option_value(&args, "--type").is_none()
            && command_line_option_value(&args, "--user-data-dir")
                .and_then(|path| std::fs::canonicalize(path).ok())
                .as_deref()
                == Some(profile)
        {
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
    let configured = std::env::var("AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN")
        .map_err(|_| "remote_view_public_origin_missing")?;
    let origin = super::super::super::browser_session_remote_view::public_origin(&configured)?;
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
    use agent_browser_service_model::{ManagedBrowserSession, RemoteViewTabHandoff};

    #[test]
    fn chromiumq_open_or_attach_reuses_exact_session_and_viewer() {
        let browser = ManagedBrowserInstance {
            id: "browser".into(),
            profile_id: PROFILE.into(),
            pid: 7,
            cdp_endpoint: "ws://127.0.0.1:9222/devtools/browser/fixture".into(),
            desktop: None,
            active_session_ids: vec!["session".into()],
        };
        let session = ManagedBrowserSession {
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
        let mut state = BrowserSessionState::default();
        state.sessions.insert(session.id.clone(), session);
        state
            .remote_view_tab_handoffs
            .insert(handoff.id.clone(), handoff);
        let before = state.clone();
        let viewer = |id: &str| {
            assert_eq!(id, "handoff");
            Ok("https://viewer.example.test:9443/1".into())
        };
        let first = attach(&state, &browser, || Ok(true), viewer).unwrap();
        let second = attach(&state, &browser, || Ok(true), viewer).unwrap();
        assert_eq!(first, second);
        assert_eq!(first["status"], "attached");
        assert_eq!(first["sessionId"], "session");
        assert_eq!(first["viewerUrl"], "https://viewer.example.test:9443/1");
        assert_eq!(state, before);
        let error = attach(&state, &browser, || Ok(false), |_| panic!("worker lost")).unwrap_err();
        assert!(error.starts_with("chromiumq_worker_lost:"));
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
