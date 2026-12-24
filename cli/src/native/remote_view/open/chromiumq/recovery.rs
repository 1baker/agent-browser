//! Repair live native attachments or settle a proven-absent prior-boot registration.

use super::{
    configured_profile_path, profile_processes, registered_current_tab, select_attachment,
    validate_profile_aliases, verify_identity, PROFILE,
};
use crate::native::{
    browser_launch_custody_store::published_process_identity,
    browser_session_host::current_unix_ms, browser_session_store::BrowserSessionSqliteStore,
};
use agent_browser_cdp::client::CdpClient;
use agent_browser_service_model::{
    retain_remote_view_tab_handoff_at, BrowserProfileCatalog, BrowserSessionState,
    ManagedBrowserInstance, ManagedBrowserTab, RecordedProcessIdentity, RemoteViewTabHandoff,
};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

const BINDING_CHANGED: &str = "chromiumq_attachment_binding_changed";
const TARGETS_UNAVAILABLE: &str = "chromiumq_attachment_target_inventory_unavailable";

pub(crate) const WORKER_REFRESH_ACTION: &str = "__chromiumq_attachment_refresh";
const WORKER_UNVERIFIED: &str = "chromiumq_attachment_worker_unverified";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WorkerGate {
    Socket,
    Build,
    Auth,
    Send,
    Ack,
    Route,
    Fence,
    NoLaunch,
    LaneConfig,
    HostLock,
    ManagerOwned,
    Endpoint,
    Pid,
    ProcessIdentity,
    Binding,
    Timeout,
}

impl WorkerGate {
    pub(crate) fn code(self) -> String {
        let suffix = match self {
            Self::Socket => "socket",
            Self::Build => "build",
            Self::Auth => "auth",
            Self::Send => "send",
            Self::Ack => "ack",
            Self::Route => "route",
            Self::Fence => "fence",
            Self::NoLaunch => "no_launch",
            Self::LaneConfig => "lane_config",
            Self::HostLock => "host_lock",
            Self::ManagerOwned => "manager_owned",
            Self::Endpoint => "endpoint",
            Self::Pid => "pid",
            Self::ProcessIdentity => "process_identity",
            Self::Binding => "binding",
            Self::Timeout => "timeout",
        };
        format!("{WORKER_UNVERIFIED}:{suffix}")
    }

    fn from_code(code: &str) -> Option<Self> {
        use serde::de::value::{Error, StrDeserializer};
        use serde::Deserialize;
        let suffix = code.strip_prefix(WORKER_UNVERIFIED)?.strip_prefix(':')?;
        Self::deserialize(StrDeserializer::<Error>::new(suffix)).ok()
    }
}

fn verify_worker_acknowledgement(
    response: crate::connection::Response,
    id: &str,
    expected: &Value,
) -> Result<(), WorkerGate> {
    if response.id.as_deref() != Some(id) {
        return Err(WorkerGate::Ack);
    }
    if !response.success {
        return Err(response
            .error
            .as_deref()
            .and_then(WorkerGate::from_code)
            .unwrap_or(WorkerGate::Ack));
    }
    if response.data.as_ref() != Some(expected) {
        return Err(WorkerGate::Ack);
    }
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkerRefresh {
    pub browser: ManagedBrowserInstance,
    pub process: RecordedProcessIdentity,
    pub session_id: String,
    pub handoff_id: String,
    pub target_id: String,
    pub session_name: String,
}

impl WorkerRefresh {
    pub(crate) fn validate_registration(&self, state: &BrowserSessionState) -> Result<(), String> {
        let (session_id, browser) = recovery_registration(state, &self.session_name)?;
        let (session, tab) =
            registered_current_tab(state, browser, session_id).ok_or(BINDING_CHANGED)?;
        if session_id != self.session_id
            || session.expires_at_ms <= current_unix_ms()
            || state.idle_closed_browsers.contains_key(&browser.id)
            || browser != &self.browser
            || tab.target_id != self.target_id
            || !linked_tabs(state, browser, session_id)
                .any(|(link, linked_tab)| link.id == self.handoff_id && linked_tab.id == tab.id)
        {
            return Err(BINDING_CHANGED.into());
        }
        Ok(())
    }

    pub(crate) fn acknowledgement(&self) -> Value {
        json!({
            "sessionId": self.session_id,
            "handoffId": self.handoff_id,
            "targetId": self.target_id,
        })
    }
}

pub(crate) fn recover(session_name: &str, handoff_id: Option<&str>) -> Result<Value, String> {
    let (report, refresh) = publish_recovery(session_name, handoff_id)?;
    if let Some(refresh) = refresh {
        let id = uuid::Uuid::new_v4().to_string();
        let response = crate::connection::send_to_current_existing_daemon_classified(
            json!({"id": id, "action": WORKER_REFRESH_ACTION, "binding": refresh}),
            session_name,
        )
        .map_err(|(gate, _)| gate.code())?;
        verify_worker_acknowledgement(response, &id, &refresh.acknowledgement())
            .map_err(WorkerGate::code)?;
    }
    Ok(report)
}

/// Publish only the durable attachment change. The worker acknowledgement is
/// collected after dropping the store and the publication-time CDP client.
pub(crate) fn publish_recovery(
    session_name: &str,
    handoff_id: Option<&str>,
) -> Result<(Value, Option<WorkerRefresh>), String> {
    let mut store = BrowserSessionSqliteStore::open_existing_for_attachment_recovery(
        &BrowserSessionSqliteStore::default_sqlite_path()?,
    )?;
    let (state, catalog) = store.load_workspace_snapshot()?;
    let (session_id, browser) = recovery_registration(&state, session_name)?;
    let profile = recovery_profile(&catalog)?;
    let recorded = published_process_identity(store.remote_view_read_connection(), browser)
        .map_err(|_| BINDING_CHANGED)?
        .ok_or(BINDING_CHANGED)?;
    #[cfg(target_os = "linux")]
    if session_name == super::SESSION
        && handoff_id.is_none()
        && matches!(
            crate::process_identity::observe_process(browser.pid),
            crate::process_identity::ProcessObservation::Missing
        )
    {
        return settle_absent_registration(
            &mut store, &state, session_id, browser, &profile, &recorded,
        )
        .map(|report| (report, None));
    }
    let process = verify_profile_process(&profile, browser, &recorded)?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| TARGETS_UNAVAILABLE)?;
    let _activity = crate::native::guarded_broker::private_receiver::unscoped_command_guard()?;
    let client = runtime.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(2),
            CdpClient::connect(&browser.cdp_endpoint),
        )
        .await
        .map_err(|_| TARGETS_UNAVAILABLE)?
        .map_err(|_| TARGETS_UNAVAILABLE)
    })?;
    let inventory = runtime.block_on(read_verified_targets(&client, browser.pid))?;
    let new_id = uuid::Uuid::new_v4().to_string();
    let now_ms = current_unix_ms();
    let (mut next, report) = plan_recovery(
        &state, browser, session_id, handoff_id, &inventory, &new_id, now_ms,
    )?;

    // Recheck CDP immediately before publication. The SQLite write lock
    // covers only the owner CAS and local identity checks, never the socket.
    let inventory = runtime.block_on(read_verified_targets(&client, browser.pid))?;
    let (verified, verified_report) = plan_recovery(
        &state, browser, session_id, handoff_id, &inventory, &new_id, now_ms,
    )?;
    if verified != next || verified_report != report {
        return Err(BINDING_CHANGED.into());
    }
    if !next.idle_closed_browsers.contains_key(&browser.id) {
        let session = next.sessions.get_mut(session_id).ok_or(BINDING_CHANGED)?;
        let now_ms = current_unix_ms();
        if session.expires_at_ms <= now_ms {
            use crate::native::browser_session_host::{
                configured_session_idle_timeout_ms, SESSION_IDLE_TIMEOUT_ENV,
            };

            let timeout_ms = configured_session_idle_timeout_ms()?;
            if timeout_ms == 0 {
                return Err(format!(
                    "browser_session_config_invalid:{SESSION_IDLE_TIMEOUT_ENV}:must be positive"
                ));
            }
            session.expires_at_ms = now_ms.saturating_add(timeout_ms);
            session.last_activity_at_ms = now_ms;
        }
    }
    store.compare_and_save_verified_attachment(&state, &next, |transaction, current_catalog| {
        if recovery_profile(current_catalog)? != profile
            || published_process_identity(transaction, browser)
                .map_err(|_| BINDING_CHANGED)?
                .as_ref()
                != Some(&recorded)
            || verify_profile_process(&profile, browser, &recorded)? != process
        {
            return Err(BINDING_CHANGED.into());
        }
        Ok(())
    })?;
    let refresh = WorkerRefresh {
        browser: browser.clone(),
        process: recorded,
        session_id: session_id.to_owned(),
        handoff_id: report["handoffId"].as_str().ok_or(BINDING_CHANGED)?.into(),
        target_id: report["targetId"].as_str().ok_or(BINDING_CHANGED)?.into(),
        session_name: session_name.to_owned(),
    };
    Ok((report, Some(refresh)))
}

/// The same profile lock as chromiumq open covers inspection and publication.
#[cfg(target_os = "linux")]
fn settle_absent_registration(
    store: &mut BrowserSessionSqliteStore,
    state: &BrowserSessionState,
    session_id: &str,
    browser: &ManagedBrowserInstance,
    profile: &Path,
    recorded: &agent_browser_service_model::RecordedProcessIdentity,
) -> Result<Value, String> {
    let _profile_lock = super::profile_lock()?;
    verify_prior_boot_absence(profile, recorded)?;
    super::require_no_legacy_owner(profile).map_err(|_| BINDING_CHANGED)?;

    let mut next = state.clone();
    next.archive_proven_absent_session(session_id, &browser.id, current_unix_ms())
        .map_err(|_| BINDING_CHANGED)?;
    store.compare_and_save_verified_attachment(state, &next, |transaction, catalog| {
        if recovery_profile(catalog)? != profile
            || published_process_identity(transaction, browser)
                .map_err(|_| BINDING_CHANGED)?
                .as_ref()
                != Some(recorded)
        {
            return Err(BINDING_CHANGED.into());
        }
        crate::native::browser_launch_custody_store::reject_profile_metadata_mutation(
            transaction,
            PROFILE,
        )
        .map_err(|_| BINDING_CHANGED)?;
        verify_prior_boot_absence(profile, recorded)
    })?;
    Ok(json!({"status":"settled","sessionId":session_id,"browserId":browser.id}))
}

#[cfg(target_os = "linux")]
fn verify_prior_boot_absence(
    profile: &Path,
    recorded: &agent_browser_service_model::RecordedProcessIdentity,
) -> Result<(), String> {
    use crate::process_identity::{boot_epoch_status, current_boot_epoch, BootEpochStatus};

    let (epoch, ticks) = recorded
        .start_token
        .rsplit_once(':')
        .ok_or(BINDING_CHANGED)?;
    let boot_id = epoch.strip_prefix("linux:").ok_or(BINDING_CHANGED)?;
    let boot_id = uuid::Uuid::parse_str(boot_id).map_err(|_| BINDING_CHANGED)?;
    let recorded_epoch = format!("linux:{boot_id}");
    if ticks.parse::<u64>().is_err()
        || boot_epoch_status(Some(&recorded_epoch), current_boot_epoch().as_deref())
            != BootEpochStatus::Prior
        || !super::scan_profile_processes(profile, true)
            .map_err(|_| BINDING_CHANGED)?
            .is_empty()
    {
        return Err(BINDING_CHANGED.into());
    }

    // Signal 0 is an existence probe. Unlike /proc visibility alone, EPERM
    // proves that a process may exist and must block settlement.
    let pid = libc::pid_t::try_from(recorded.pid)
        .ok()
        .filter(|pid| *pid > 0)
        .ok_or(BINDING_CHANGED)?;
    if unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    {
        Ok(())
    } else {
        Err(BINDING_CHANGED.into())
    }
}

fn recovery_registration<'a>(
    state: &'a BrowserSessionState,
    name: &str,
) -> Result<(&'a str, &'a ManagedBrowserInstance), String> {
    let mut matches = state
        .sessions
        .iter()
        .filter(|(_, session)| session.name == name);
    let (id, session) = matches
        .next()
        .ok_or("chromiumq_attachment_session_missing")?;
    if matches.next().is_some() || session.profile_id != PROFILE {
        return Err(BINDING_CHANGED.into());
    }
    let browser = state
        .browsers
        .get(&session.browser_id)
        .filter(|browser| browser.id == session.browser_id && browser.profile_id == PROFILE)
        .ok_or(BINDING_CHANGED)?;
    if browser
        .active_session_ids
        .iter()
        .filter(|peer| *peer == id)
        .count()
        != 1
    {
        return Err(BINDING_CHANGED.into());
    }
    Ok((id, browser))
}

fn recovery_profile(catalog: &BrowserProfileCatalog) -> Result<std::path::PathBuf, String> {
    let catalog_path = catalog
        .profiles
        .get(PROFILE)
        .map(|row| row.user_data_dir.as_str());
    let path = configured_profile_path(catalog_path).map_err(|_| BINDING_CHANGED)?;
    validate_profile_aliases(&path, catalog).map_err(|_| BINDING_CHANGED)?;
    if let Some(registered) = catalog_path {
        let registered_path =
            crate::runtime_profile::resolve_profile(Some(registered), Some(PROFILE)).and_then(
                |profile| {
                    profile
                        .user_data_dir
                        .canonicalize()
                        .map_err(|_| BINDING_CHANGED.into())
                },
            )?;
        if registered_path != path {
            return Err(BINDING_CHANGED.into());
        }
    }
    Ok(path)
}

fn verify_profile_process(
    profile: &Path,
    browser: &ManagedBrowserInstance,
    recorded: &agent_browser_service_model::RecordedProcessIdentity,
) -> Result<crate::process_identity::ObservedProcessIdentity, String> {
    let processes = profile_processes(profile).map_err(|_| BINDING_CHANGED)?;
    let [process] = processes.as_slice() else {
        return Err(BINDING_CHANGED.into());
    };
    if process.pid != browser.pid {
        return Err(BINDING_CHANGED.into());
    }
    verify_identity(profile, process, recorded, &browser.cdp_endpoint)
        .map_err(|_| BINDING_CHANGED)?;
    Ok(process.clone())
}

/// Ask the already verified WebSocket for browser identity and page target IDs.
async fn read_verified_targets(client: &CdpClient, pid: u32) -> Result<HashSet<String>, String> {
    let timeout = Duration::from_secs(2);
    let process_info = client
        .send_command_with_timeout("SystemInfo.getProcessInfo", None, None, timeout)
        .await
        .map_err(|_| TARGETS_UNAVAILABLE)?;
    let browser_processes = process_info["processInfo"]
        .as_array()
        .ok_or(TARGETS_UNAVAILABLE)?
        .iter()
        .filter(|process| process["type"] == "browser")
        .collect::<Vec<_>>();
    if !matches!(browser_processes.as_slice(), [browser] if browser["id"].as_u64() == Some(u64::from(pid)))
    {
        return Err(BINDING_CHANGED.into());
    }

    let inventory = client
        .send_command_with_timeout("Target.getTargets", None, None, timeout)
        .await
        .map_err(|_| TARGETS_UNAVAILABLE)?;
    let mut ids = HashSet::new();
    for target in inventory["targetInfos"]
        .as_array()
        .ok_or(TARGETS_UNAVAILABLE)?
    {
        if target["type"] != "page" {
            continue;
        }
        let id = target["targetId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(TARGETS_UNAVAILABLE)?;
        if !ids.insert(id.to_owned()) {
            return Err(TARGETS_UNAVAILABLE.into());
        }
    }
    Ok(ids)
}

fn linked_tabs<'a>(
    state: &'a BrowserSessionState,
    browser: &'a ManagedBrowserInstance,
    session_id: &'a str,
) -> impl Iterator<Item = (&'a RemoteViewTabHandoff, &'a ManagedBrowserTab)> + 'a {
    state
        .remote_view_tab_handoffs
        .iter()
        .filter_map(move |(id, link)| {
            let tab = state.tabs.get(&link.tab_id)?;
            (id == &link.id
                && !link.attachment_retired
                && link.session_id == session_id
                && tab.session_id == session_id
                && tab.browser_id == browser.id
                && tab.id == link.tab_id
                && !tab.target_id.is_empty())
            .then_some((link, tab))
        })
}

/// Build the exact state to publish, under a fixed CDP target inventory. A
/// recovery fallback or explicit override changes the logical current tab
/// without changing physical focus.
pub(super) fn plan_recovery(
    state: &BrowserSessionState,
    browser: &ManagedBrowserInstance,
    session_id: &str,
    override_id: Option<&str>,
    inventory: &HashSet<String>,
    new_id: &str,
    now_ms: u64,
) -> Result<(BrowserSessionState, Value), String> {
    let (_, current) = registered_current_tab(state, browser, session_id).ok_or(BINDING_CHANGED)?;
    let mut live_tabs = state
        .tabs
        .iter()
        .filter(|(id, tab)| {
            *id == &tab.id
                && tab.session_id == session_id
                && tab.browser_id == browser.id
                && !tab.target_id.is_empty()
                && inventory.contains(&tab.target_id)
        })
        .map(|(_, tab)| tab)
        .collect::<Vec<_>>();
    // A physical target cannot be claimed by two logical rows, including peers.
    for owned in &live_tabs {
        if state
            .tabs
            .values()
            .filter(|tab| tab.browser_id == browser.id && tab.target_id == owned.target_id)
            .count()
            != 1
        {
            return Err(BINDING_CHANGED.into());
        }
    }
    live_tabs.sort_unstable_by(|a, b| a.target_id.cmp(&b.target_id));

    let candidates = linked_tabs(state, browser, session_id)
        .filter(|(_, tab)| inventory.contains(&tab.target_id))
        .collect::<Vec<_>>();
    let current_target_fallback = override_id.is_none() && !inventory.contains(&current.target_id);
    let (selected, tab) = if let Some(id) = override_id {
        let (link, tab) = candidates
            .iter()
            .find(|(link, _)| link.id == id)
            .ok_or("chromiumq_attachment_override_unverified")?;
        (Some(*link), *tab)
    } else {
        let tab = if current_target_fallback {
            *live_tabs
                .first()
                .ok_or("chromiumq_attachment_current_target_missing")?
        } else {
            current
        };
        let mut links = candidates
            .iter()
            .filter(|(_, candidate)| candidate.id == tab.id);
        let selected = links.next().map(|(link, _)| *link);
        if links.next().is_some() {
            return Err("chromiumq_attachment_current_handoff_ambiguous".into());
        }
        (selected, tab)
    };

    let mut next = state.clone();
    let selected_id = match selected {
        Some(link) => link.id.clone(),
        None => {
            let id =
                retain_remote_view_tab_handoff_at(&mut next, new_id, session_id, &tab.id, now_ms)?
                    .id;
            let link = next
                .remote_view_tab_handoffs
                .get_mut(&id)
                .ok_or(BINDING_CHANGED)?;
            if id == new_id {
                link.initialize_profile_retention(
                    now_ms,
                    state.retention_policy.durable_handoff_ttl_ms,
                )?;
            }
            link.attachment_retired = false;
            id
        }
    };
    next.sessions
        .get_mut(session_id)
        .ok_or(BINDING_CHANGED)?
        .current_tab_id = Some(tab.id.clone());
    let mut retired = Vec::new();
    for (link, candidate_tab) in &candidates {
        if candidate_tab.id != tab.id {
            next.remote_view_tab_handoffs
                .get_mut(&link.id)
                .ok_or(BINDING_CHANGED)?
                .attachment_retired = true;
            retired.push(link.id.as_str());
        }
    }
    let attachment = select_attachment(&next, browser, |id| inventory.contains(id))?;
    if attachment.handoff.id != selected_id || attachment.session.id != session_id {
        return Err(BINDING_CHANGED.into());
    }
    let report = json!({
        "sessionId": session_id,
        "handoffId": selected_id,
        "targetId": tab.target_id,
        "currentTargetFallback": current_target_fallback,
        "liveTargetCount": live_tabs.len(),
        "liveTargetIds": live_tabs.iter().map(|tab| tab.target_id.as_str()).collect::<Vec<_>>(),
        "liveHandoffCount": candidates.len(),
        "liveHandoffs": candidates.iter().map(|(link, tab)| json!({
            "handoffId":link.id, "targetId":tab.target_id
        })).collect::<Vec<_>>(),
        "retiredHandoffCount": retired.len(),
        "retiredHandoffIds": retired,
    });
    Ok((next, report))
}

/// Keep normal tab transitions attachable when a new current tab is published
/// before its viewer link, or a close removes the only usable attachment.
/// Never repair a pre-existing ambiguity in an unrelated owner transaction.
pub(crate) fn preserve_attachment_after_tab_change(
    previous: &BrowserSessionState,
    next: &mut BrowserSessionState,
) {
    if previous.tabs.keys().eq(next.tabs.keys())
        && previous.sessions.iter().all(|(id, old)| {
            next.sessions
                .get(id)
                .is_some_and(|current| current.current_tab_id == old.current_tab_id)
        })
    {
        return;
    }
    for (id, session) in &next.sessions {
        let Some(old) = previous
            .sessions
            .get(id)
            .filter(|old| old.profile_id == PROFILE)
        else {
            continue;
        };
        let Some(browser) = next.browsers.get(&session.browser_id).filter(|browser| {
            browser.desktop.is_some() && previous.browsers.get(&old.browser_id) == Some(*browser)
        }) else {
            continue;
        };
        let registered = |state: &BrowserSessionState, target_id: &str| {
            state
                .tabs
                .values()
                .any(|tab| tab.browser_id == browser.id && tab.target_id == target_id)
        };
        let Ok(prior) = select_attachment(previous, browser, |target| registered(previous, target))
        else {
            continue;
        };
        if prior.session.id != *id
            || (old.current_tab_id == session.current_tab_id
                && next.tabs.contains_key(&prior.handoff.tab_id))
            || select_attachment(next, browser, |target| registered(next, target)).is_ok()
        {
            continue;
        }
        let targets = next
            .tabs
            .values()
            .filter(|tab| tab.browser_id == browser.id)
            .map(|tab| tab.target_id.clone())
            .collect();
        if let Ok((repaired, _)) = plan_recovery(
            next,
            browser,
            id,
            None,
            &targets,
            &uuid::Uuid::new_v4().to_string(),
            current_unix_ms(),
        ) {
            next.remote_view_tab_handoffs = repaired.remote_view_tab_handoffs;
        }
    }
}

#[cfg(test)]
mod worker_ack_tests {
    use super::*;
    use crate::connection::Response;

    #[test]
    fn chromiumq_refresh_refusal_accepts_only_allowlisted_correlated_ack_errors() {
        let expected = json!({"targetId":"fixture"});
        for (id, error, gate) in [
            (
                "request",
                "chromiumq_attachment_worker_unverified:binding",
                WorkerGate::Binding,
            ),
            (
                "other",
                "chromiumq_attachment_worker_unverified:binding",
                WorkerGate::Ack,
            ),
            (
                "request",
                "chromiumq_attachment_worker_unverified:binding:private-payload",
                WorkerGate::Ack,
            ),
            (
                "request",
                "raw error carrying a private payload",
                WorkerGate::Ack,
            ),
        ] {
            assert_eq!(
                verify_worker_acknowledgement(
                    Response {
                        id: Some(id.into()),
                        error: Some(error.into()),
                        ..Response::default()
                    },
                    "request",
                    &expected
                ),
                Err(gate)
            );
        }
        assert_eq!(
            verify_worker_acknowledgement(
                Response {
                    success: true,
                    id: Some("request".into()),
                    data: Some(json!({"targetId":"other"})),
                    ..Response::default()
                },
                "request",
                &expected
            ),
            Err(WorkerGate::Ack)
        );
    }
}
