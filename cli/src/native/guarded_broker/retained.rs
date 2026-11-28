//! Source-owned selection of an already cached manager. No attach/recovery path.
use agent_browser_cdp::{client::CdpClient, types::CdpEvent};
use agent_browser_service_model::{
    BrowserProfileCatalog, BrowserSessionState, ManagedBrowserInstance, ManagedBrowserSession,
    ManagedBrowserTab,
};
use serde_json::Value;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::broadcast;

use crate::native::action_runtime::runtime::DaemonState;
use crate::process_identity::{ObservedProcessIdentity, ProcessObservation};

const INVALID: &str = "broker_retained_identity_unproven";

pub(crate) fn require_service_owner_current(
    owner: &agent_browser_service_model::BrowserSession,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    if owner.lease.is_inactive() {
        return Err("broker_service_owner_lease_inactive".into());
    }
    if let Some(expiry) = owner.expires_at.as_deref() {
        let expiry = chrono::DateTime::parse_from_rfc3339(expiry)
            .map_err(|_| "broker_service_owner_expiry_unproven")?;
        if expiry <= now {
            return Err("broker_service_owner_lease_expired".into());
        }
    }
    Ok(())
}

/// Created from the current managed owner tables, never deserialized or exported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Selection {
    session: ManagedBrowserSession,
    browser: ManagedBrowserInstance,
    tab: ManagedBrowserTab,
    profile: PathBuf,
    #[cfg(test)]
    fixture_profile_process: Option<ObservedProcessIdentity>,
}

impl Selection {
    pub(crate) fn from_state(
        state: &BrowserSessionState,
        catalog: &BrowserProfileCatalog,
        lane: &str,
        command: &Value,
        now_ms: u64,
    ) -> Result<Self, String> {
        let handle = command["serviceTabHandle"].as_object().ok_or(INVALID)?;
        if handle.get("valid").and_then(Value::as_bool) != Some(true)
            || handle.get("logicalSessionName").and_then(Value::as_str) != Some(lane)
        {
            return Err(INVALID.into());
        }
        let mut sessions = state
            .sessions
            .values()
            .filter(|session| session.name == lane);
        let session = sessions.next().ok_or(INVALID)?;
        if sessions.next().is_some() || session.expires_at_ms <= now_ms {
            return Err(INVALID.into());
        }
        let tab = handle
            .get("tabId")
            .and_then(Value::as_str)
            .and_then(|id| state.tabs.get(id))
            .ok_or(INVALID)?;
        let browser = state.browsers.get(&session.browser_id).ok_or(INVALID)?;
        let profile = &crate::native::retained_owner_admission::retained_profile(
            state,
            catalog,
            &session.profile_id,
            &session.name,
        )
        .map_err(|_| INVALID)?;
        if handle.get("sessionName").and_then(Value::as_str) != Some(session.id.as_str())
            || handle.get("ownerSessionId").and_then(Value::as_str) != Some(session.id.as_str())
            || handle.get("browserId").and_then(Value::as_str) != Some(browser.id.as_str())
            || handle.get("profileId").and_then(Value::as_str) != Some(profile.id.as_str())
            || handle.get("targetId").and_then(Value::as_str) != Some(tab.target_id.as_str())
            || tab.browser_id != browser.id
            || tab.session_id != session.id
            || browser.profile_id != profile.id
            || !browser.active_session_ids.contains(&session.id)
        {
            return Err(INVALID.into());
        }
        for field in [
            "sessionName",
            "browserId",
            "targetId",
            "runtimeProfile",
            "profileId",
        ] {
            if let Some(value) = command.get(field).filter(|value| !value.is_null()) {
                let expected = match field {
                    "sessionName" => lane,
                    "browserId" => &browser.id,
                    "targetId" => &tab.target_id,
                    _ => &profile.id,
                };
                if value.as_str() != Some(expected) {
                    return Err(INVALID.into());
                }
            }
        }
        let profile_path = PathBuf::from(&profile.user_data_dir);
        if !profile_path.is_absolute() {
            return Err(INVALID.into());
        }
        Ok(Self {
            session: session.clone(),
            browser: browser.clone(),
            tab: tab.clone(),
            profile: profile_path,
            #[cfg(test)]
            fixture_profile_process: None,
        })
    }

    /// The integration fixture replaces only physical profile observation.
    /// Kernel process/boot, cached-client and native custody checks stay real.
    #[cfg(test)]
    pub(crate) fn with_fixture_profile_process(mut self, process: ObservedProcessIdentity) -> Self {
        self.fixture_profile_process = Some(process);
        self
    }

    pub(crate) fn session_id(&self) -> &str {
        &self.session.id
    }
    pub(crate) fn lane(&self) -> &str {
        &self.session.name
    }
    pub(crate) fn browser(&self) -> &ManagedBrowserInstance {
        &self.browser
    }
    pub(crate) fn tab(&self) -> &ManagedBrowserTab {
        &self.tab
    }
    pub(crate) fn profile_id(&self) -> &str {
        &self.session.profile_id
    }

    /// Activity bookkeeping cannot renew an original finite selection. Compare
    /// identity, original expiry and owner/target membership on every use.
    pub(crate) fn require_current(&self, current: &Self) -> Result<(), String> {
        if self.session.id != current.session.id
            || self.session.name != current.session.name
            || self.session.profile_id != current.session.profile_id
            || self.session.browser_id != current.session.browser_id
            || self.session.expires_at_ms != current.session.expires_at_ms
            || self.browser != current.browser
            || self.tab.id != current.tab.id
            || self.tab.target_id != current.tab.target_id
            || self.tab.session_id != current.tab.session_id
            || self.tab.browser_id != current.tab.browser_id
            || self.profile != current.profile
        {
            return Err("broker_retained_identity_changed".into());
        }
        Ok(())
    }

    pub(crate) fn observe_profile_process(&self) -> Result<ObservedProcessIdentity, String> {
        #[cfg(test)]
        if let Some(process) = &self.fixture_profile_process {
            return Ok(process.clone());
        }
        #[cfg(target_os = "linux")]
        {
            let identity =
                crate::native::browser_session_profile_reuse::current_profile_browser_identity(
                    &self.profile,
                )?
                .filter(|identity| identity.pid == self.browser.pid)
                .ok_or(INVALID)?;
            Ok(identity)
        }
        #[cfg(not(target_os = "linux"))]
        Err("broker_retained_profile_observer_unsupported".into())
    }
}

/// This object can be made only by borrowing an existing cached DaemonState.
/// Its client never comes from a URL, caller JSON, reconnect or constructor.
pub(crate) struct CachedClient {
    selection: Selection,
    process: ObservedProcessIdentity,
    boot: String,
    client: Arc<CdpClient>,
    page_session: String,
    observed_url: String,
}

impl CachedClient {
    pub(crate) fn capture(state: &DaemonState, selection: Selection) -> Result<Self, String> {
        if !state.browser_session_manager_owned {
            return Err(INVALID.into());
        }
        let manager = state
            .browser
            .as_ref()
            .ok_or("broker_retained_cache_missing")?;
        let page_session = manager
            .page_session_for_target(&selection.tab.target_id)
            .ok_or("broker_retained_page_session_missing")?
            .to_owned();
        let observed_url = manager
            .pages_list()
            .into_iter()
            .find(|page| page.target_id == selection.tab.target_id)
            .map(|page| page.url)
            .filter(|url| !url.is_empty())
            .ok_or("broker_retained_url_unavailable")?;
        let boot = crate::process_identity::current_boot_epoch().ok_or(INVALID)?;
        let process = selection.observe_profile_process()?;
        if manager.browser_pid().is_some_and(|pid| pid != process.pid) {
            return Err(INVALID.into());
        }
        let result = Self {
            selection,
            process,
            boot,
            client: manager.client.clone(),
            page_session,
            observed_url,
        };
        result.require_cached(state)?;
        Ok(result)
    }

    pub(crate) fn private_epoch_observation(
        &self,
    ) -> (&std::path::Path, &ObservedProcessIdentity, &str) {
        (&self.selection.profile, &self.process, &self.boot)
    }

    pub(crate) fn selection(&self) -> &Selection {
        &self.selection
    }
    pub(crate) fn client(&self) -> &Arc<CdpClient> {
        &self.client
    }
    pub(crate) fn page_session(&self) -> &str {
        &self.page_session
    }
    pub(crate) fn observed_url(&self) -> &str {
        &self.observed_url
    }
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.client.subscribe()
    }

    pub(crate) fn require_cached(&self, state: &DaemonState) -> Result<(), String> {
        let manager = state
            .browser
            .as_ref()
            .ok_or("broker_retained_cache_missing")?;
        if !state.browser_session_manager_owned
            || !Arc::ptr_eq(&manager.client, &self.client)
            || manager.page_session_for_target(&self.selection.tab.target_id)
                != Some(self.page_session.as_str())
            || crate::process_identity::current_boot_epoch().as_ref() != Some(&self.boot)
            || crate::process_identity::observe_process(self.process.pid)
                != ProcessObservation::Observed(self.process.clone())
            || self.selection.observe_profile_process()? != self.process
        {
            return Err("broker_retained_cache_changed".into());
        }
        Ok(())
    }

    /// Reuse the current native admission and profile-child policy on the
    /// original cached state. This operation never executes a browser command.
    pub(crate) fn admit_native(
        &self,
        state: &mut DaemonState,
        command: &Value,
        current_url: &str,
    ) -> Result<(), String> {
        self.require_cached(state)?;
        let mut command = command.clone();
        command["runtimeProfile"] = serde_json::json!(self.selection.profile_id());
        check_selection_policy(state, &command, current_url)?;
        self.require_cached(state)?;
        crate::native::action_runtime::runtime::validate_guarded_service_tab_handle(
            &command,
            &self.selection,
        )?;
        self.require_cached(state)
    }
}

/// The same native policy applies before a cache-only connection exists.
/// Selection and lane configuration are Source-created, never JSON approval.
pub(crate) fn admit_selection(
    state: &mut DaemonState,
    selection: &Selection,
    command: &Value,
    current_url: &str,
) -> Result<(), String> {
    let mut command = command.clone();
    command["runtimeProfile"] = serde_json::json!(selection.profile_id());
    check_selection_policy(state, &command, current_url)?;
    crate::native::action_runtime::runtime::validate_guarded_service_tab_handle(
        &command, selection,
    )?;
    Ok(())
}

fn check_selection_policy(
    state: &mut DaemonState,
    command: &Value,
    current_url: &str,
) -> Result<(), String> {
    let action = command["action"].as_str().ok_or("broker_action_missing")?;
    if !matches!(action, "task_authority_issue" | "confirm" | "deny")
        && (command["requiresCdpFree"] == true || command["cdpAttachmentAllowed"] != true)
    {
        return Err("broker_cdp_policy_refused".into());
    }
    let drain = crate::runtime_adoption::runtime_admission_drain_path()?;
    crate::runtime_adoption::require_runtime_admission(&drain, action, command)?;
    if let Some(error) = crate::native::actions::active_manual_seeding_cdp_blocker(command, state) {
        return Err(error);
    }
    if let Some(policy) = state.policy.as_mut() {
        policy.reload()?;
        match policy.check(action) {
            crate::native::policy::PolicyResult::Allow => {}
            crate::native::policy::PolicyResult::Deny(reason) => return Err(reason),
            crate::native::policy::PolicyResult::RequiresConfirmation
                if action == "task_authority_issue" => {}
            crate::native::policy::PolicyResult::RequiresConfirmation => {
                return Err("broker_action_requires_separate_confirmation".into())
            }
        }
    }
    if action != "task_authority_issue"
        && state
            .confirm_actions
            .as_ref()
            .is_some_and(|policy| policy.requires_confirmation(action))
    {
        return Err("broker_action_requires_separate_confirmation".into());
    }
    if let Some(filter) = state.domain_filter.blocking_read().as_ref() {
        filter.check_url(current_url)?;
        if action == "navigate" {
            filter.check_url(
                command["url"]
                    .as_str()
                    .ok_or("broker_navigation_url_missing")?,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
