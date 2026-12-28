//! Durable host for the ordinary Browser Session Manager path.

#[path = "browser_session_restricted.rs"]
mod browser_session_restricted;

use crate::stream_view::LookupFailure;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_browser_service_model::{
    BrowserDisposableProfilePolicy, BrowserLaunchCustodyStore, BrowserLaunchIntent,
    BrowserProfileCatalog, BrowserSessionEffects, BrowserSessionManager,
    BrowserSessionManagerConfig, BrowserSessionState, BrowserTabAcquisition, BrowserTabSource,
    CloseBrowserSessionResult, CloseBrowserTabResult, ManagedBrowserInstance, ManagedBrowserTab,
    ManagedTabAbandonment, ManagedTabCreation, ManagedTabReconciliation, OpenBrowserSession,
    OpenBrowserSessionResult, ReapBrowserSessionsResult, RemoteViewDesktopCandidate,
    SessionEndReason,
};

use super::browser_session_runtime::{
    BrowserManagerRuntime, BrowserManagerRuntimeConfig, BrowserSessionEffectAdapter,
    ManagedBrowserCommandEffects,
};
#[cfg(test)]
use super::browser_session_store::BrowserSessionJsonStore;
use super::browser_session_store::{BrowserProfileCatalogLoad, BrowserSessionSqliteStore};

pub(super) const SESSION_IDLE_TIMEOUT_ENV: &str = "AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS";
const DEFAULT_SESSION_IDLE_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_DISPOSABLE_CLEANUP_DELAY_MS: u64 = 300_000;
const DEFAULT_DISPOSABLE_POLICY_ID: &str = "default";
const TAB_CREATION_RECONCILE_AFTER_MS: u64 = 120_000;
const TAB_CREATION_MARKER_PREFIX: &str = "about:blank#agent-browser-task-";

pub(crate) type DefaultBrowserSessionHost = BrowserSessionHost<
    BrowserSessionSqliteStore,
    super::browser_session_remote_view::RuntimeSessionEffects,
>;

pub(crate) type SharedBrowserSessionHost =
    std::sync::Arc<std::sync::Mutex<Option<DefaultBrowserSessionHost>>>;

/// A terminal lookup pins one retained session's current tab in the existing owner.
#[derive(Clone)]
pub(crate) struct RetainedStreamTarget {
    host: SharedBrowserSessionHost,
    owner_generation: String,
    lane: String,
    session_id: String,
    browser: ManagedBrowserInstance,
    tab: ManagedBrowserTab,
}

impl RetainedStreamTarget {
    pub(crate) fn lookup(
        shared: &SharedBrowserSessionHost,
        lane: &str,
        profile: Option<&str>,
    ) -> Result<Option<Self>, LookupFailure> {
        let owner = shared
            .lock()
            .map_err(|_| LookupFailure::RetainedOwnerUnavailable)?;
        let Some(owner) = owner.as_ref() else {
            let registered = BrowserSessionSqliteStore::default_session_state_read_only()
                .map_err(|_| LookupFailure::RetainedStoreUnavailable)?
                .is_some_and(|state| state.sessions.values().any(|row| row.name == lane));
            return if registered {
                Err(LookupFailure::RetainedOwnerUnavailable)
            } else {
                Ok(None)
            };
        };
        let mut sessions = owner
            .persisted_state
            .sessions
            .values()
            .filter(|row| row.name == lane);
        let Some(session) = sessions.next() else {
            return Ok(None);
        };
        if sessions.next().is_some() || profile.is_some_and(|id| id != session.profile_id) {
            return Err(LookupFailure::RetainedLaneMismatch);
        }
        let browser = owner
            .persisted_state
            .browsers
            .get(&session.browser_id)
            .ok_or(LookupFailure::RetainedOwnerUnavailable)?
            .clone();
        let tab = session
            .current_tab_id
            .as_ref()
            .and_then(|id| owner.persisted_state.tabs.get(id))
            .ok_or(LookupFailure::RetainedTargetUnavailable)?
            .clone();
        let target = Self {
            host: shared.clone(),
            owner_generation: owner.instance_generation.clone(),
            lane: lane.into(),
            session_id: session.id.clone(),
            browser,
            tab,
        };
        if !target.matches_owner(owner)
            || owner
                .persistence
                .load_session_state()
                .map_err(|_| LookupFailure::RetainedStoreUnavailable)?
                != owner.persisted_state
        {
            return Err(LookupFailure::RetainedTargetChanged);
        }
        Ok(Some(target))
    }

    fn matches_owner(&self, owner: &DefaultBrowserSessionHost) -> bool {
        owner.instance_generation == self.owner_generation
            && self.matches_state(&owner.persisted_state)
            && self.matches_state(&owner.state)
    }

    fn matches_state(&self, state: &BrowserSessionState) -> bool {
        state
            .sessions
            .values()
            .filter(|row| row.name == self.lane)
            .count()
            == 1
            && state.sessions.get(&self.session_id).is_some_and(|session| {
                session.name == self.lane
                    // Terminal projection can outlast the command lease.
                    && session.browser_id == self.browser.id
                    && session.profile_id == self.browser.profile_id
                    && session.current_tab_id.as_ref() == Some(&self.tab.id)
            })
            && state.browsers.get(&self.browser.id).is_some_and(|browser| {
                browser.pid == self.browser.pid
                    && browser.cdp_endpoint == self.browser.cdp_endpoint
                    && browser.profile_id == self.browser.profile_id
                    && browser.active_session_ids.contains(&self.session_id)
            })
            && !state.idle_closed_browsers.contains_key(&self.browser.id)
            && state.tabs.get(&self.tab.id).is_some_and(|tab| {
                tab.session_id == self.session_id
                    && tab.browser_id == self.browser.id
                    && tab.target_id == self.tab.target_id
            })
    }

    pub(crate) fn currentness(&self) -> Option<bool> {
        match self.host.try_lock() {
            Ok(host) => Some(host.as_ref().is_some_and(|owner| self.matches_owner(owner))),
            Err(std::sync::TryLockError::WouldBlock) => None,
            Err(std::sync::TryLockError::Poisoned(_)) => Some(false),
        }
    }

    pub(crate) fn projection_owner(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, Option<DefaultBrowserSessionHost>>, String> {
        let owner = self
            .host
            .try_lock()
            .map_err(|_| "retained_stream_owner_unavailable")?;
        if owner.as_ref().is_some_and(|host| self.matches_owner(host)) {
            Ok(owner)
        } else {
            Err("retained_stream_target_changed".into())
        }
    }

    pub(crate) fn same_page(&self, other: &Self) -> bool {
        self.owner_generation == other.owner_generation
            && self.session_id == other.session_id
            && self.browser.id == other.browser.id
            && self.browser.pid == other.browser.pid
            && self.browser.cdp_endpoint == other.browser.cdp_endpoint
            && self.tab.id == other.tab.id
            && self.tab.target_id == other.tab.target_id
    }

    pub(crate) fn attached_page(
        &self,
    ) -> Result<super::browser_session_runtime::RetainedStreamPage, String> {
        let owner = self
            .host
            .lock()
            .map_err(|_| "retained_stream_owner_unavailable")?;
        let owner = owner
            .as_ref()
            .filter(|owner| self.matches_owner(owner))
            .ok_or("retained_stream_target_changed")?;
        if owner.persistence.load_session_state()? != owner.persisted_state {
            return Err("retained_stream_target_changed".into());
        }
        owner
            .retained_broker_runtime
            .as_ref()
            .ok_or("retained_stream_worker_unavailable")?
            .retained_stream_page(self.browser.clone(), self.tab.clone())
    }
}

#[cfg(test)]
pub(crate) fn effect_policy_fixture_host(
    state: BrowserSessionState,
    catalog: BrowserProfileCatalog,
) -> DefaultBrowserSessionHost {
    let runtime = BrowserManagerRuntime::start(BrowserManagerRuntimeConfig::default()).unwrap();
    let retained_broker_runtime = Some(runtime.retained_broker_runtime());
    BrowserSessionHost {
        persistence: BrowserSessionSqliteStore::launch_custody_fixture(
            rusqlite::Connection::open_in_memory().unwrap(),
            true,
        )
        .unwrap(),
        effects: super::browser_session_remote_view::RuntimeSessionEffects::Local(
            BrowserSessionEffectAdapter::new(runtime),
        ),
        catalog,
        state: state.clone(),
        persisted_state: state,
        manager_config: BrowserSessionManagerConfig::default(),
        instance_generation: uuid::Uuid::new_v4().to_string(),
        exact_url_history_maximum_bytes: 1024,
        native_use_cursor: 0,
        listed_tabs: Default::default(),
        retained_broker_runtime,
    }
}

/// Metadata lookup only: do not load a missing host, refresh durable state,
/// select a command, acquire a tab or renew an expired owner's activity.
pub(crate) fn existing_effect_policy_context(
    shared: &SharedBrowserSessionHost,
    request: &super::manager_effect_policy::Request,
) -> Result<
    (
        super::browser_session_runtime::RetainedBrokerRuntime,
        ManagedBrowserInstance,
        ManagedBrowserTab,
        String,
    ),
    String,
> {
    let shared = shared
        .try_lock()
        .map_err(|_| "manager_effect_policy_host_busy")?;
    let host = shared
        .as_ref()
        .ok_or("manager_effect_policy_host_unavailable")?;
    if host.state != host.persisted_state {
        return Err("manager_effect_policy_host_unsettled".into());
    }
    let stamp = super::manager_effect_policy::native_scope_fingerprint(&host.state, request)?;
    let browser = host
        .state
        .browsers
        .get(&request.browser_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let tab = host
        .state
        .tabs
        .get(&request.tab_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let runtime = host
        .retained_broker_runtime
        .clone()
        .ok_or("manager_effect_policy_worker_unavailable")?;
    Ok((runtime, browser.clone(), tab.clone(), stamp))
}

/// An explicit construction stage, unlike the existing-only inspection above.
/// Store/catalog initialization and a runtime thread may be created, but no
/// retained browser/cache/URL operation or finite admission is performed.
pub(crate) fn prepare_shared_host_witness(
    shared: &SharedBrowserSessionHost,
    scope: &super::manager_effect_policy::Request,
    construct: bool,
) -> Result<Option<super::retained_owner_prepare::SharedHostWitness>, String> {
    let mut shared = shared
        .try_lock()
        .map_err(|_| "retained_owner_prepare_host_busy")?;
    let constructed_now = shared.is_none() && construct;
    if constructed_now {
        *shared = Some(load_default_browser_session_host()?);
    }
    let Some(host) = shared.as_ref() else {
        return Ok(None);
    };
    if host.state != host.persisted_state {
        return Err("retained_owner_prepare_host_unsettled".into());
    }
    let stamp = super::manager_effect_policy::native_scope_fingerprint(&host.state, scope)?;
    Ok(Some(super::retained_owner_prepare::SharedHostWitness {
        instance_generation: host.instance_generation.clone(),
        session_idle_timeout_ms: host.manager_config.session_idle_timeout_ms,
        native_scope_sha256: stamp,
        constructed_now,
        runtime_thread_present: host.retained_broker_runtime.is_some(),
    }))
}

/// Load metadata and its original worker only; this route never runs ordinary
/// command selection, recovery, activity renewal or tab acquisition.
pub(crate) fn select_shared_cache_owner(
    shared: &SharedBrowserSessionHost,
    lane: &str,
    command: &serde_json::Value,
    previous: Option<&super::guarded_broker::retained::Selection>,
) -> Result<
    (
        super::browser_session_runtime::RetainedBrokerRuntime,
        super::guarded_broker::retained::Selection,
    ),
    String,
> {
    let mut shared = shared
        .lock()
        .map_err(|_| "browser_session_host_lock_poisoned")?;
    if shared.is_none() {
        *shared = Some(load_default_browser_session_host()?);
    }
    let host = shared.as_mut().ok_or("broker_retained_host_missing")?;
    host.refresh_before_ordinary_command()?;
    let selection = super::guarded_broker::retained::Selection::from_state(
        &host.state,
        &host.catalog,
        lane,
        command,
        current_unix_ms(),
    )?;
    if let Some(previous) = previous {
        previous.require_current(&selection)?;
    }
    let runtime = host
        .retained_broker_runtime
        .clone()
        .ok_or("broker_retained_runtime_missing")?;
    Ok((runtime, selection))
}

/// Source-owned retained cache acquisition only. Missing hosts refuse; they
/// are never loaded, migrated, launched or recovered by this private route.
pub(crate) async fn capture_shared_guarded_client(
    shared: SharedBrowserSessionHost,
    lane: String,
    command: serde_json::Value,
) -> Result<
    (
        super::browser_session_runtime::RetainedBrokerRuntime,
        std::sync::Arc<super::guarded_broker::retained::CachedClient>,
    ),
    String,
> {
    tokio::task::spawn_blocking(move || {
        let (runtime, selection) = {
            let mut shared = shared
                .lock()
                .map_err(|_| "browser_session_host_lock_poisoned")?;
            let host = shared.as_mut().ok_or("broker_retained_host_missing")?;
            host.refresh_before_ordinary_command()?;
            let runtime = host
                .retained_broker_runtime
                .clone()
                .ok_or("broker_retained_runtime_missing")?;
            let selection = super::guarded_broker::retained::Selection::from_state(
                &host.state,
                &host.catalog,
                &lane,
                &command,
                current_unix_ms(),
            )?;
            (runtime, selection)
        };
        let client = runtime.capture(selection)?;
        Ok((runtime, client))
    })
    .await
    .map_err(|_| "broker_retained_join_failed")?
}

pub(crate) async fn check_shared_guarded_client(
    shared: SharedBrowserSessionHost,
    runtime: super::browser_session_runtime::RetainedBrokerRuntime,
    client: std::sync::Arc<super::guarded_broker::retained::CachedClient>,
    command: serde_json::Value,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        {
            let mut shared = shared
                .lock()
                .map_err(|_| "browser_session_host_lock_poisoned")?;
            let host = shared.as_mut().ok_or("broker_retained_host_missing")?;
            host.refresh_before_ordinary_command()?;
            let current = super::guarded_broker::retained::Selection::from_state(
                &host.state,
                &host.catalog,
                client.selection().lane(),
                &command,
                current_unix_ms(),
            )?;
            client.selection().require_current(&current)?;
        }
        runtime.check(client)
    })
    .await
    .map_err(|_| "broker_retained_join_failed")?
}

/// Validate pending-human configuration before any owner or browser effect.
/// Zero selects no automatic deadline; ordinary agent work has no human hold.
fn pending_human_retention(command: &serde_json::Value) -> Result<Option<u64>, String> {
    let human_handoff = match command.get("humanHandoff") {
        None => false,
        Some(value) => value.as_bool().ok_or("remote_view_human_handoff_invalid")?,
    };
    if !human_handoff {
        return Ok(None);
    }
    let ttl = match command.get("pendingHumanRetentionMs") {
        Some(value) => value
            .as_u64()
            .ok_or("remote_view_pending_human_retention_invalid")?,
        None => configured_u64("AGENT_BROWSER_PENDING_HUMAN_RETENTION_MS", 0)?,
    };
    if ttl != 0 {
        command
            .get("activityAtMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(current_unix_ms)
            .checked_add(ttl)
            .ok_or("remote_view_pending_human_retention_invalid")?;
    }
    Ok(Some(ttl))
}

pub(crate) fn has_explicit_tab_close_selector(command: &serde_json::Value) -> bool {
    command["action"] == "tab_close"
        && (command.get("index").is_some() || command.get("targetId").is_some())
}

pub(crate) fn is_native_exact_tab_close(command: &serde_json::Value) -> bool {
    has_explicit_tab_close_selector(command)
        && optional_string(command, "sessionName").is_some()
        && command["operatorClose"] != true
        && command.get("connectionInstanceId").is_none()
        && command.get("serviceTabHandle").is_none()
}

/// One route definition shared by sockets, scheduler admission and execution.
pub(crate) fn ordinary_managed_action(action: &str) -> bool {
    !super::actions::action_skips_browser_launch(action) && action != "tab_switch"
}

pub(crate) fn managed_command_session_name(lane: &str, command: &serde_json::Value) -> String {
    optional_string(command, "sessionName")
        .unwrap_or(lane)
        .to_string()
}

fn matching_ordinary_session(
    state: &BrowserSessionState,
    name: &str,
    command: &serde_json::Value,
) -> bool {
    let profile = optional_string(command, "profileId")
        .or_else(|| optional_string(command, "runtimeProfile"));
    state.sessions.values().any(|session| {
        session.name == name
            && (session.profile_id == super::remote_view::open::chromiumq::PROFILE
                || profile.is_none_or(|profile| session.profile_id == profile))
    })
}

/// Read retained session routing without constructing a runtime or launching.
pub(crate) fn retained_managed_session_selected(name: &str, command: &serde_json::Value) -> bool {
    BrowserSessionSqliteStore::default_sqlite()
        .and_then(|store| store.load_session_state())
        .is_ok_and(|state| matching_ordinary_session(&state, name, command))
}

/// Metadata-only selection. No host construction, provider read or browser launch.
pub(crate) async fn shared_managed_request_selected(
    shared: SharedBrowserSessionHost,
    name: String,
    command: serde_json::Value,
) -> Result<bool, String> {
    let action = command
        .get("action")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if is_native_exact_tab_close(&command) {
        return Ok(true);
    }
    if !ordinary_managed_action(action) {
        return Ok(false);
    }
    let viewport_release = action == "viewport_release";
    let window_new = action == "window_new";
    tokio::task::spawn_blocking(move || {
        let host = shared
            .lock()
            .map_err(|_| "browser_session_host_lock_poisoned")?;
        if window_new {
            return Ok(command.get("sessionName").is_some()
                || host
                    .as_ref()
                    .is_some_and(|host| chromiumq_name_registered(host.state(), &name))
                || retained_chromiumq_name_registered(&name)?);
        }
        if viewport_release {
            return Ok(host
                .as_ref()
                .is_some_and(|host| matching_ordinary_session(host.state(), &name, &command)));
        }
        if let Some(host) = host.as_ref() {
            return Ok(host.effects.admits_ordinary_sessions()
                || matching_ordinary_session(host.state(), &name, &command));
        }
        if super::browser_session_remote_view::remote_view_settings_present() {
            return Ok(true);
        }
        Ok(matching_ordinary_session(
            &BrowserSessionSqliteStore::default_sqlite()?.load_session_state()?,
            &name,
            &command,
        ))
    })
    .await
    .map_err(|_| "browser_session_host_join_failed")?
}

/// The executable that launches `build`, as the launch path selects it.
/// Shared with response-time retained build evidence so both bind builds to
/// executables the same way. Unsupported or unavailable builds are errors.
pub(crate) fn browser_build_executable(build: &str) -> Result<PathBuf, String> {
    match build {
        "stock_chrome" => {
            let launcher = super::cdp::chrome::find_chrome()
                .ok_or("browser_build_executable_unavailable:stock_chrome")?
                .canonicalize()
                .map_err(|_| "browser_build_executable_unavailable:stock_chrome")?;
            // Linux Google Chrome discovery can return its shell wrapper.
            // Launch the sibling browser binary so the process proof binds
            // the executable itself rather than the wrapper script.
            let binary = launcher.parent().map(|parent| parent.join("chrome"));
            Ok(
                if launcher
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("google-chrome"))
                    && binary.as_ref().is_some_and(|path| path.is_file())
                {
                    binary.ok_or("browser_build_executable_unavailable:stock_chrome")?
                } else {
                    launcher
                },
            )
        }
        "stealthcdp_chromium" => {
            let flags = crate::flags::parse_flags(&["agent-browser".into()]);
            let manifest = flags
                .browser_build_manifest_status
                .get("stealthcdp_chromium")
                .filter(|status| status["ready"] == true)
                .ok_or("browser_build_manifest_unavailable:stealthcdp_chromium")?;
            Ok(PathBuf::from(required_string(manifest, "executablePath")?))
        }
        _ => Err("browser_build_selector_unsupported".into()),
    }
}

/// Observe an executable through the existing cross-namespace process adapter.
/// Retained browsers can outlive the runtime host that launched them.
fn shared_browser_executable(pid: u32) -> Result<Option<PathBuf>, String> {
    match crate::process_identity::observe_process(pid) {
        crate::process_identity::ProcessObservation::Missing => Ok(None),
        crate::process_identity::ProcessObservation::Observed(observation) => observation
            .executable_path
            .map(PathBuf::from)
            .map(Some)
            .ok_or_else(|| format!("browser_build_process_identity_unavailable:pid={pid}")),
        crate::process_identity::ProcessObservation::Failed { reason } => Err(format!(
            "browser_build_process_identity_unavailable:pid={pid}:{reason}"
        )),
    }
}

/// Select the existing-tab operator workflow, never profile acquisition or
/// navigation. This is dispatch shape only; the owner still verifies the signed
/// focus, current target binding and Native readiness before any effect.
pub(crate) fn existing_native_task_handoff(command: &serde_json::Value) -> bool {
    command["action"] == "remote_view_open"
        && command["operatorFocus"] == true
        && command["dryRun"] != true
        && command.get("url").is_none()
        && command["browserId"]
            .as_str()
            .is_some_and(|id| id.starts_with("browser:"))
        && ["sessionName", "targetId"].iter().all(|field| {
            command
                .get(field)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| !value.trim().is_empty())
        })
}

const CHROMIUMQ_BUILD: &str = "stealthcdp_chromium";
const CHROMIUMQ_ATTACHMENT_UNRESOLVED: &str =
    "chromiumq_attachment_unresolved: run recover-attachment for the registered session";
const CHROMIUMQ_LAST_TAB_CLOSED: &str =
    "chromiumq_attachment_unresolved: run chromiumQ --json, then use its sessionName with agent-browser --session";

fn chromiumq_name_registered(state: &BrowserSessionState, name: &str) -> bool {
    state.sessions.values().any(|session| {
        session.name == name && session.profile_id == super::remote_view::open::chromiumq::PROFILE
    })
}

pub(crate) fn retained_chromiumq_name_registered(name: &str) -> Result<bool, String> {
    Ok(
        BrowserSessionSqliteStore::default_session_state_read_only()?
            .is_some_and(|state| chromiumq_name_registered(&state, name)),
    )
}

/// A registered ChromiumQ name must use the managed route, even when a plain
/// CLI invocation would otherwise inherit the generic startup profile.
pub(crate) fn admit_generic_browser_prestart(name: &str) -> Result<(), String> {
    if retained_chromiumq_name_registered(name)? {
        return Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into());
    }
    Ok(())
}

fn chromiumq_recovery_required_after_last_tab(state: &BrowserSessionState, name: &str) -> bool {
    use agent_browser_service_model::BrowserTabEndReason;

    if state.sessions.values().any(|session| session.name == name) {
        return false;
    }
    let Some(closed) = state
        .session_history
        .iter()
        .rev()
        .find(|session| session.name == name)
    else {
        return false;
    };
    let chromiumq = super::remote_view::open::chromiumq::PROFILE;
    (closed.profile_id == chromiumq
        || state
            .sessions
            .values()
            .any(|session| session.profile_id == chromiumq))
        && closed.reason == SessionEndReason::ExplicitClose
        && state.tab_history.iter().rev().any(|tab| {
            tab.session_id == closed.id
                && tab.closed_at_ms == closed.ended_at_ms
                && tab.reason == BrowserTabEndReason::ExplicitClose
        })
}

/// Check the durable tab-close receipt before an alternate browser can launch.
pub(crate) fn admit_tab_new_fallback(name: &str) -> Result<(), String> {
    if BrowserSessionSqliteStore::default_session_state_read_only()?
        .is_some_and(|state| chromiumq_recovery_required_after_last_tab(&state, name))
    {
        return Err(CHROMIUMQ_LAST_TAB_CLOSED.into());
    }
    Ok(())
}

pub(crate) const CHROMIUMQ_NATIVE_POOL: &str = "ab01-dev";

/// An explicit build with disposable custody selects a new native ChromiumQ
/// launch. Existing named-profile and existing-target workflows are separate.
pub(crate) fn requests_native_chromiumq(command: &serde_json::Value) -> bool {
    command["browserBuild"] == CHROMIUMQ_BUILD
        && command.get("url").is_some()
        && ["profile", "profileId", "runtimeProfile"]
            .into_iter()
            .all(|key| {
                command.get(key).is_none()
                    && command
                        .get("params")
                        .and_then(|params| params.get(key))
                        .is_none()
            })
}

fn chromiumq_artifact_proof(
    manifests: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<serde_json::Value, String> {
    let status = manifests
        .get(CHROMIUMQ_BUILD)
        .filter(|status| {
            status["schema"] == "chromiumQ.artifact.v1"
                && status["platform"] == "linux"
                && status["executablePathExists"] == true
        })
        .ok_or("native_browser_artifact_unknown")?;
    if status["warnings"].as_array().is_some_and(|warnings| {
        warnings
            .iter()
            .any(|warning| warning["code"] == "browser_build_manifest_executable_sha256_mismatch")
    }) {
        return Err("native_browser_artifact_hash_mismatch".into());
    }
    if status["ready"] != true {
        return Err("native_browser_artifact_unknown".into());
    }
    Ok(serde_json::json!({
        "state": "verified",
        "requestedBrowserBuild": CHROMIUMQ_BUILD,
        "selectedBrowserBuild": CHROMIUMQ_BUILD,
        "artifactName": required_string(status, "artifactName")?,
        "executablePath": required_string(status, "executablePath")?,
        "executableSha256": required_string(status, "executableSha256")?,
    }))
}

fn validate_exact_chromiumq_target(command: &serde_json::Value, name: &str) -> Result<(), String> {
    if required_string(command, "sessionName")? != name {
        return Err("native_browser_session_name_mismatch".into());
    }
    for selector in [
        "browserId",
        "targetId",
        "remoteHeadedDisplay",
        "displayAllocationId",
        "routeId",
        "routePoolEntryId",
        "routePoolEntry",
        "disposablePolicyId",
    ] {
        if command.get(selector).is_some()
            || command
                .get("params")
                .and_then(|params| params.get(selector))
                .is_some()
        {
            return Err("native_desktop_explicit_target_conflict".into());
        }
    }
    Ok(())
}

/// Plan without a daemon, provider transport, session repository or lease.
pub(crate) fn native_remote_view_open_plan(
    command: &serde_json::Value,
    name: &str,
    manifests: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<serde_json::Value, String> {
    if requests_native_chromiumq(command) {
        validate_exact_chromiumq_target(command, name)?;
    }
    let build = match optional_string(command, "browserBuild") {
        Some(CHROMIUMQ_BUILD) => chromiumq_artifact_proof(manifests)?,
        Some("stock_chrome") => serde_json::json!({
            "state": "resolved",
            "requestedBrowserBuild": "stock_chrome",
            "executablePath": browser_build_executable("stock_chrome")?,
        }),
        Some(_) => return Err("native_browser_artifact_unknown".into()),
        None => serde_json::json!({"state": "owner_default"}),
    };
    let pool = if requests_native_chromiumq(command) {
        CHROMIUMQ_NATIVE_POOL.to_owned()
    } else {
        std::env::var("AGENT_BROWSER_REMOTE_VIEW_POOL")
            .unwrap_or_else(|_| CHROMIUMQ_NATIVE_POOL.to_owned())
    };
    Ok(serde_json::json!({
        "status": "planned",
        "dryRun": true,
        "browserBuildProof": build,
        "pool": pool,
        "sessionName": name,
        "desktopAssignment": {"state": "pending_provider_acquire"},
    }))
}

/// Open a client-selected persistent profile through the application pool.
/// Explicit paths are registered once; a changed ID/path binding fails closed.
pub(crate) async fn execute_shared_remote_view_open(
    shared: SharedBrowserSessionHost,
    name: String,
    mut command: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    if super::remote_view::open::remote_view_open_dry_run(&command) {
        let manifests = crate::flags::load_browser_build_manifest_status()?;
        let plan = native_remote_view_open_plan(&command, &name, &manifests)?;
        return Ok(Some(serde_json::json!({"success": true, "data": plan})));
    }
    let exact_build = requests_native_chromiumq(&command)
        .then(|| {
            if !cfg!(target_os = "linux") {
                return Err("native_browser_artifact_unknown".into());
            }
            validate_exact_chromiumq_target(&command, &name)?;
            chromiumq_artifact_proof(&crate::flags::load_browser_build_manifest_status()?)
        })
        .transpose()?;
    command["humanHandoff"] = serde_json::json!(true);
    pending_human_retention(&command)?;
    tokio::task::spawn_blocking(move || {
        let open_or_attach = command["chromiumqOpenOrAttach"] == true;
        let _profile_lock = open_or_attach
            .then(super::remote_view::open::chromiumq::profile_lock)
            .transpose()?;
        let mut shared = shared
            .lock()
            .map_err(|_| "browser_session_host_lock_poisoned")?;
        if shared.is_none() {
            *shared = Some(load_default_browser_session_host()?);
        }
        let host = shared.as_mut().ok_or("browser_session_host_missing")?;
        host.refresh_before_ordinary_command()?;
        // The same managed host lock fences selection, launch and publication
        // for CLI and API calls. The provider also retains its launch fence.
        if open_or_attach {
            use super::remote_view::open::chromiumq;
            let catalog_profile = host.catalog.profiles.get(chromiumq::PROFILE);
            let path = chromiumq::configured_profile_path(
                catalog_profile.map(|profile| profile.user_data_dir.as_str()),
            )?;
            if let Some(result) = host.attach_chromiumq(&path)? {
                return Ok(Some(result));
            }
            // The exact-open path uses explicit profile registration and cannot
            // fall back to a default named runtime directory.
            command["profile"] = serde_json::json!(path);
        }
        if command.get("url").is_none() && command.get("browserId").is_some() && command.get("targetId").is_some() {
            return host.prepare_existing_task_handoff(&name, &command).map(Some);
        }
        require_managed_runtime_admission("launch", &command)?;
        validate_handoff_ttl(&command, current_unix_ms(), &agent_browser_service_model::BrowserRetentionPolicy::default())?;
        if let Some(proof) = exact_build {
            return host.open_exact_chromiumq(&name, &command, proof).map(Some);
        }
        let managed_runtime_profile = host.managed_runtime_profile_for_command(&command)?;
        let selected_build = optional_string(&command, "browserBuild");
        let selected_executable = selected_build
            .map(browser_build_executable)
            .transpose()?;
        if let Some(path) = &selected_executable {
            let expected = path
                .canonicalize()
                .map_err(|_| "browser_build_executable_unavailable")?;
            let profile = optional_string(&command, "runtimeProfile");
            for browser in host
                .state
                .browsers
                .values()
                .filter(|browser| profile == Some(browser.profile_id.as_str()))
            {
                let Some(actual) = shared_browser_executable(browser.pid)? else {
                    // Idle cleanup can leave retained logical ownership.
                    // Recovery below checks absence and launches the selected build.
                    continue;
                };
                if actual != expected {
                    return Err("browser_build_reuse_conflict".into());
                }
            }
            if let Some(profile) = profile {
                host.state.profile_executables.insert(profile.into(), expected.to_string_lossy().into_owned());
                host.commit_state()?;
            }
            host.effects
                .select_browser_executable(expected.to_string_lossy().into_owned())?;
        }

        let mut response = host.with_managed_runtime_profile(managed_runtime_profile, |host| {
            host.execute_remote_view_managed_launch(&name, &command, open_or_attach)
        })?;
        if let Some(response) = response
            .as_mut()
            .filter(|response| response["success"] == true)
        {
            let identity = response["browserSession"].clone();
            if let Some(build) = selected_build {
                let browser = host
                    .state
                    .browsers
                    .get(required_string(&identity, "browserId")?)
                    .ok_or("browser_build_process_identity_missing")?;
                let actual = shared_browser_executable(browser.pid)?
                    .ok_or("browser_build_process_identity_unavailable")?;
                if selected_executable
                    .as_ref()
                    .and_then(|path| path.canonicalize().ok())
                    .as_ref()
                    != Some(&actual)
                {
                    return Err("browser_build_executable_mismatch".into());
                }
                let profile_id = browser.profile_id.clone();
                host.state.profile_executables.insert(profile_id, actual.to_string_lossy().into_owned());
                host.commit_state()?;
                response["browserBuildProof"] = serde_json::json!({
                    "state":"matched", "requestedBrowserBuild":build,
                    "selectedBrowserBuild":build, "actualExecutablePath":actual,
                });
            }

            let handoff_id = required_string(&identity, "handoffId")?;
            if host.effects.admits_ordinary_sessions() {
                let presentation = host.handle_command_result(&serde_json::json!({
                    "action":"service_remote_view_handoff_resolve",
                    "handoffId":handoff_id,
                    "nativeDesktop":true,
                }))?;
                response["presentationState"] = serde_json::json!("native_desktop");
                response["operatorVisible"] = presentation["operatorVisible"].clone();
                if open_or_attach {
                    use super::remote_view::open::chromiumq;
                    let viewer = chromiumq::managed_viewer(handoff_id)?;
                    response["browserSession"]["viewerUrl"] = serde_json::json!(viewer);
                }
                return Ok(Some(response.clone()));
            }
            let now_ms = current_unix_ms();
            let presentation = host.resolve_tab_handoff_view(handoff_id, now_ms).and_then(|view| {
                host.qualify_tab_handoff_presentation(handoff_id, &view, now_ms)?;
                Ok(view)
            });
            match presentation {
                Ok(view) => {
                    response["presentationState"] = serde_json::json!(view.presentation_state);
                    response["operatorVisible"] = serde_json::json!({"state":"ready","proofScope":"addressed_tab_owned_window_and_installed_transport"});
                }
                Err(error) => response["presentationError"] = serde_json::json!(error),
            }
        }
        Ok(response)
    })
    .await
    .map_err(|_| "browser_session_host_join_failed")?
}

impl DefaultBrowserSessionHost {
    fn attach_chromiumq(&mut self, path: &Path) -> Result<Option<serde_json::Value>, String> {
        use super::remote_view::open::chromiumq;
        use crate::process_identity::{observe_process, ProcessObservation};
        chromiumq::validate_profile_aliases(path, &self.catalog)?;
        let processes = chromiumq::profile_processes(path)?;
        let managed = self
            .state
            .browsers
            .values()
            .filter(|browser| browser.profile_id == chromiumq::PROFILE)
            .filter(|browser| !matches!(observe_process(browser.pid), ProcessObservation::Missing))
            .collect::<Vec<_>>();
        let (browser, process) = match chromiumq::select_profile(&managed, &processes)? {
            chromiumq::ProfileSelection::Open => {
                chromiumq::require_no_legacy_owner(path)?;
                return Ok(None);
            }
            chromiumq::ProfileSelection::Legacy(process) => {
                let attached =
                    super::action_runtime::runtime::repair_chromiumq_session(path, process)?;
                return Ok(Some(
                    serde_json::json!({"success":true,"chromiumqAttachment":attached}),
                ));
            }
            chromiumq::ProfileSelection::Managed(browser, process) => (browser, process),
        };
        let recorded = super::browser_launch_custody_store::published_process_identity(
            self.persistence.remote_view_mutation_connection(),
            browser,
        )
        .map_err(|_| "chromiumq_managed_process_unregistered")?
        .ok_or("chromiumq_managed_process_unregistered")?;
        chromiumq::verify_identity(path, process, &recorded, &browser.cdp_endpoint)?;
        let targets = chromiumq::live_targets(&browser.cdp_endpoint)?;
        let attachment =
            chromiumq::select_attachment(&self.state, browser, |id| targets.contains(id))?;
        let result = chromiumq::attach(browser, &attachment, chromiumq::managed_viewer)?;
        chromiumq::verify_identity(path, process, &recorded, &browser.cdp_endpoint)?;
        if !attachment.stale_sessions.is_empty() {
            let rechecked_targets = chromiumq::live_targets(&browser.cdp_endpoint)?;
            chromiumq::verify_identity(path, process, &recorded, &browser.cdp_endpoint)?;
            if targets != rechecked_targets || self.state != self.persisted_state {
                return Err("chromiumq_attachment_changed".into());
            }
            let mut next = self.state.clone();
            next.browsers
                .get_mut(&browser.id)
                .ok_or("chromiumq_attachment_changed")?
                .active_session_ids
                .retain(|id| !attachment.stale_sessions.contains(&id.as_str()));
            self.persistence
                .compare_and_save_session_state(&self.state, &next)?;
            self.state = next.clone();
            self.persisted_state = next;
        }
        Ok(Some(
            serde_json::json!({"success":true,"chromiumqAttachment":result}),
        ))
    }

    fn open_exact_chromiumq(
        &mut self,
        name: &str,
        command: &serde_json::Value,
        mut proof: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let path = required_string(&proof, "executablePath")?.to_owned();
        let sha256 = required_string(&proof, "executableSha256")?.to_owned();
        // Stable identity for one fresh task name. Acquire's durable store
        // fences retries whose earlier provider outcome is still unknown.
        let key = format!(
            "native-open-{}",
            crate::install::sha256_bytes(name.as_bytes())
        );
        let previous = self.effects.begin_exact_chromiumq_open(path.clone(), key)?;
        let response = self.execute_managed_command_inner(name, command, Some(&path), true);
        self.effects.end_exact_chromiumq_open(previous)?;
        let mut response = response?.ok_or("browser_session_managed_open_not_selected")?;
        if response["success"] != true {
            return Ok(response);
        }

        let identity = &response["browserSession"];
        let browser_id = required_string(identity, "browserId")?;
        let browser = self
            .state
            .browsers
            .get(browser_id)
            .ok_or("browser_build_process_identity_missing")?
            .clone();
        let actual = shared_browser_executable(browser.pid)?
            .ok_or("browser_build_process_identity_unavailable")?;
        if actual != Path::new(&path) {
            return Err("browser_build_executable_mismatch".into());
        }
        if crate::install::file_sha256(&actual).as_deref() != Ok(sha256.as_str()) {
            return Err("native_browser_artifact_hash_mismatch".into());
        }
        required_string(identity, "handoffId")?;
        // Focus the just-launched target. The retained-handoff resolver can
        // recover a missing browser, which would change this launch receipt.
        self.focus_browser(
            browser_id,
            Some(required_string(identity, "targetId")?),
            current_unix_ms(),
        )?;
        let evidence = self.effects.exact_open_evidence(&browser)?;
        proof["state"] = serde_json::json!("matched");
        proof["actualExecutablePath"] = serde_json::json!(actual);
        response["browserBuildProof"] = proof;
        response["presentationState"] = serde_json::json!("native_desktop");
        response["operatorVisible"] = serde_json::json!({
            "state": "ready", "proofScope": "owned_browser_window",
        });
        response["desktopAssignment"] = evidence["desktopAssignment"].clone();
        response["windowEvidence"] = evidence["windowEvidence"].clone();
        Ok(response)
    }

    fn managed_runtime_profile_for_command(
        &self,
        command: &serde_json::Value,
    ) -> Result<Option<String>, String> {
        // An explicit or configured path keeps path binding, even if it
        // coincides with the default directory for the runtime name.
        if command.get("profile").is_some()
            || command
                .get("params")
                .and_then(|params| params.get("profile"))
                .is_some()
        {
            return Ok(None);
        }
        let Some(name) = optional_string(command, "runtimeProfile") else {
            return Ok(None);
        };
        let Some(profile) = self.catalog.profiles.get(name) else {
            return Ok(None);
        };
        if profile.kind != agent_browser_service_model::BrowserProfileKind::Named {
            return Ok(None);
        }
        super::cdp::chrome::validate_session_managed_profile_path(
            name,
            Path::new(&profile.user_data_dir),
        )?;
        Ok(Some(name.to_owned()))
    }

    fn with_managed_runtime_profile<T>(
        &mut self,
        name: Option<String>,
        operation: impl FnOnce(&mut Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let previous = self.effects.replace_managed_runtime_profile(name);
        let result = operation(self);
        self.effects.replace_managed_runtime_profile(previous);
        result
    }
}

/// Refresh the registered managed worker addressed by an explicit recovery
/// command, rebuilding its host after restart if necessary. This must never
/// enter ordinary session admission.
pub(crate) async fn refresh_shared_chromiumq_worker(
    shared: SharedBrowserSessionHost,
    name: String,
    command: &serde_json::Value,
) -> Result<serde_json::Value, super::remote_view::open::chromiumq::recovery::WorkerGate> {
    use super::remote_view::open::chromiumq::recovery::{
        WorkerGate, WorkerRefresh, WORKER_REFRESH_ACTION,
    };

    require_managed_runtime_admission(WORKER_REFRESH_ACTION, command)
        .map_err(|_| WorkerGate::Fence)?;
    let binding: WorkerRefresh =
        serde_json::from_value(command["binding"].clone()).map_err(|_| WorkerGate::Binding)?;
    if binding.session_name != name {
        return Err(WorkerGate::Binding);
    }
    tokio::task::spawn_blocking(move || {
        let mut shared = shared.try_lock().map_err(|_| WorkerGate::HostLock)?;
        let mut cold_host = None;
        let host = if let Some(host) = shared.as_mut() {
            host
        } else {
            let state = BrowserSessionSqliteStore::default_session_state_read_only()
                .map_err(|_| WorkerGate::Binding)?
                .ok_or(WorkerGate::Binding)?;
            binding
                .validate_registration(&state)
                .map_err(|_| WorkerGate::Binding)?;
            cold_host
                .insert(load_default_browser_session_host().map_err(|_| WorkerGate::ManagerOwned)?)
        };
        host.refresh_before_ordinary_command()
            .map_err(|_| WorkerGate::Binding)?;
        binding
            .validate_registration(&host.persisted_state)
            .map_err(|_| WorkerGate::Binding)?;
        if host.state != host.persisted_state
            || host.effects.pending_launch_intent().is_some()
            || !host.effects.pending_idle_retirement_ids().is_empty()
        {
            return Err(WorkerGate::Binding);
        }
        let acknowledgement = binding.acknowledgement();
        host.retained_broker_runtime
            .as_ref()
            .ok_or(WorkerGate::ManagerOwned)?
            .refresh_chromiumq_attachment(binding)?;
        if let Some(host) = cold_host {
            *shared = Some(host);
        }
        Ok(acknowledgement)
    })
    .await
    .map_err(|_| WorkerGate::HostLock)?
}

/// Route only to the already loaded owner of this exact named managed session.
pub(crate) async fn execute_shared_existing_no_launch(
    shared: SharedBrowserSessionHost,
    name: String,
    lane_owner_browser: Option<String>,
    required_profile: Option<&'static str>,
    command: serde_json::Value,
) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        let mut shared = shared.try_lock().map_err(|error| match error {
            std::sync::TryLockError::WouldBlock => "no_launch_admission_busy",
            std::sync::TryLockError::Poisoned(_) => "no_launch_browser_unavailable",
        })?;
        let host = if let Some(profile) = required_profile {
            shared
                .as_mut()
                .filter(|host| {
                    host.persisted_state
                        .sessions
                        .values()
                        .any(|session| session.name == name && session.profile_id == profile)
                })
                .ok_or(crate::connection::NO_LAUNCH_SESSION_ABSENT)?
        } else {
            shared.as_mut().ok_or("no_launch_browser_unavailable")?
        };
        host.execute_attached_command(&name, lane_owner_browser.as_deref(), command)
    })
    .await
    .map_err(|_| "no_launch_browser_unavailable")?
}

pub(crate) async fn execute_shared_managed_command(
    shared: SharedBrowserSessionHost,
    name: String,
    mut command: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    if command["action"] == "navigate"
        && optional_string(&command, "browserBuild").is_some()
        && super::browser_session_remote_view::remote_view_settings_present()
    {
        return execute_shared_remote_view_open(shared, name, command).await;
    }
    tokio::task::spawn_blocking(move || {
        let mut host = shared
            .lock()
            .map_err(|_| "browser_session_host_lock_poisoned")?;
        if command["action"] == "window_new" {
            let registered = host
                .as_ref()
                .is_some_and(|host| chromiumq_name_registered(&host.persisted_state, &name))
                || retained_chromiumq_name_registered(&name)?;
            if !registered && command.get("sessionName").is_none() {
                return Ok(None);
            }
            let host = host.as_mut().ok_or(CHROMIUMQ_ATTACHMENT_UNRESOLVED)?;
            require_managed_runtime_admission("window_new", &command)?;
            host.refresh_before_window_new()?;
            if !chromiumq_name_registered(&host.persisted_state, &name) {
                return Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into());
            }
            if command.get("serviceTabHandle").is_some() {
                return Err("browser_session_window_new_requires_session_scope".into());
            }
            // A separate window in the signed-in profile uses the default CDP context.
            command["sameProfile"] = serde_json::Value::Bool(true);
            return host
                .execute_attached_command(&name, None, command)
                .map(Some);
        }
        if command["action"] == "viewport_release" {
            let Some(host) = host
                .as_mut()
                .filter(|host| matching_ordinary_session(host.state(), &name, &command))
            else {
                return Ok(None);
            };
            require_managed_runtime_admission("viewport_release", &command)?;
            return host
                .execute_attached_command(&name, None, command)
                .map(Some);
        }
        if host.is_none() {
            if !super::browser_session_remote_view::remote_view_settings_present()
                && !matching_ordinary_session(
                    &BrowserSessionSqliteStore::default_sqlite()?.load_session_state()?,
                    &name,
                    &command,
                )
            {
                if has_explicit_tab_close_selector(&command) && command.get("sessionName").is_some()
                {
                    return Err("tab_close_unowned: managed session is unavailable".into());
                }
                return Ok(None);
            }
            *host = Some(load_default_browser_session_host()?);
        }
        let host = host.as_mut().ok_or("browser_session_host_missing")?;
        if matches!(command["action"].as_str(), Some("navigate" | "tab_new"))
            && host.effects.admits_ordinary_sessions()
        {
            host.refresh_before_ordinary_command()?;
            let managed_runtime_profile = host.managed_runtime_profile_for_command(&command)?;
            return host.with_managed_runtime_profile(managed_runtime_profile, |host| {
                host.execute_managed_command(&name, &command)
            });
        }
        host.execute_managed_command(&name, &command)
    })
    .await
    .map_err(|_| "browser_session_host_join_failed")?
}

/// Explicit managed closure never falls back to a different daemon or launches
/// a replacement. Authenticate before constructing the retained runtime owner.
pub(crate) async fn close_shared_operator_tab(
    shared: SharedBrowserSessionHost,
    command: serde_json::Value,
) -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        use super::service_store::{LockedServiceStateRepository, ServiceStateRepository};
        let mut host = shared
            .lock()
            .map_err(|_| "browser_session_host_lock_poisoned")?;
        let snapshot = LockedServiceStateRepository::default_json()?.load_snapshot()?;
        super::stream::verify_operator_tab_close(&snapshot, &command)?;
        if host.is_none() {
            *host = Some(load_default_browser_session_host()?);
        }
        host.as_mut()
            .ok_or("browser_session_host_missing")?
            .close_operator_tab(&command)
    })
    .await
    .map_err(|_| "browser_session_host_join_failed")?
}

/// Both socket dispatch and queued service resolution borrow the same owner.
pub(crate) async fn resolve_shared_handoff_command(
    shared: SharedBrowserSessionHost,
    command: serde_json::Value,
) -> Result<Option<serde_json::Value>, String> {
    let Some(id) = optional_string(&command, "handoffId").map(str::to_string) else {
        return Ok(None);
    };
    tokio::task::spawn_blocking(move || {
        let mut host = shared
            .lock()
            .map_err(|_| "browser_session_host_lock_poisoned")?;
        if host.is_none() {
            if !BrowserSessionSqliteStore::default_sqlite()?
                .load_session_state()?
                .remote_view_tab_handoffs
                .contains_key(&id)
            {
                return Ok(None);
            }
            *host = Some(load_default_browser_session_host()?);
        }
        let host = host.as_mut().ok_or("browser_session_host_missing")?;
        if !host.state().remote_view_tab_handoffs.contains_key(&id) {
            return Ok(None);
        }
        // Native Remote View owns operator authentication and desktop access.
        // Ordinary client resolution must not issue a separate viewer grant.
        let mut command = command;
        if host.effects.admits_ordinary_sessions() {
            command["nativeDesktop"] = serde_json::json!(true);
        }
        host.handle_command_result(&command).map(Some)
    })
    .await
    .map_err(|_| "browser_session_host_join_failed")?
}

/// Reaping loads retained physical ownership after restart, without admitting
/// launches or creating an empty session host in an unused environment.
pub(crate) fn reap_shared_browser_sessions(shared: SharedBrowserSessionHost) -> Result<(), String> {
    let mut host = shared
        .lock()
        .map_err(|_| "browser_session_host_lock_poisoned")?;
    reap_browser_session_host(&mut host, || {
        let state = BrowserSessionSqliteStore::default_sqlite()?.load_session_state()?;
        if state.browsers.is_empty() && state.disposable_profiles.is_empty() {
            return Ok(None);
        }
        load_default_browser_session_host().map(Some)
    })
}

/// Use the shared owner for startup and pressure retirement.
#[cfg(target_os = "linux")]
pub(super) fn reap_shared_disposables(
    shared: SharedBrowserSessionHost,
    startup: bool,
) -> Result<ReapBrowserSessionsResult, String> {
    use super::browser_session_reaper::{receipt_path, run_pass, timing};

    let mut host = shared
        .lock()
        .map_err(|_| "browser_session_host_lock_poisoned")?;
    run_pass(&receipt_path()?, startup, || {
        if host.is_none() {
            let stored = timing::measure(
                "loadStoredOwner",
                BrowserSessionSqliteStore::default_session_state_read_only,
            )?;
            if stored.is_none_or(|state| state.disposable_profiles.is_empty()) {
                return Ok(ReapBrowserSessionsResult::default());
            }
            *host = Some(timing::measure(
                "loadOwnerHost",
                load_default_browser_session_host,
            )?);
        }
        let host = host.as_mut().expect("browser session host initialized");
        host.reap_owned_disposables(current_unix_ms(), startup)
    })
}

fn reap_browser_session_host<P: BrowserSessionPersistence, E: BrowserSessionEffects>(
    host: &mut Option<BrowserSessionHost<P, E>>,
    load: impl FnOnce() -> Result<Option<BrowserSessionHost<P, E>>, String>,
) -> Result<(), String> {
    if host.is_none() {
        *host = load()?;
    }
    if let Some(host) = host.as_mut() {
        host.reap_current()?;
    }
    Ok(())
}

pub(super) fn configured_session_idle_timeout_ms() -> Result<u64, String> {
    configured_u64(SESSION_IDLE_TIMEOUT_ENV, DEFAULT_SESSION_IDLE_TIMEOUT_MS)
}

pub(crate) fn load_default_browser_session_host() -> Result<DefaultBrowserSessionHost, String> {
    let legacy_state_path = super::service_store::default_service_state_path()?;
    let store = BrowserSessionSqliteStore::default_sqlite()?;
    let session_idle_timeout_ms = configured_session_idle_timeout_ms()?;
    let cleanup_delay_ms = configured_u64(
        "AGENT_BROWSER_DISPOSABLE_CLEANUP_DELAY_MS",
        DEFAULT_DISPOSABLE_CLEANUP_DELAY_MS,
    )?;
    let disposable_root = match std::env::var_os("AGENT_BROWSER_DISPOSABLE_PROFILE_ROOT") {
        Some(value) => PathBuf::from(value),
        None => legacy_state_path
            .parent()
            .ok_or_else(|| "browser_session_service_directory_missing".to_string())?
            .join("disposable-profiles"),
    };
    if !disposable_root.is_absolute() {
        return Err("browser_disposable_root_not_absolute".to_string());
    }
    let display = std::env::var("AGENT_BROWSER_SESSION_DISPLAY").ok();
    // Remote View desktop candidates must arrive through its public consumer
    // contract. Never reconstruct them from Agent Browser's legacy route pool.
    let remote_view = super::browser_session_remote_view::configured_remote_view()?;
    let remote_view_desktops = Vec::new();
    let runtime = BrowserManagerRuntime::start(BrowserManagerRuntimeConfig {
        headless: display.is_none(),
        executable_path: std::env::var("AGENT_BROWSER_EXECUTABLE_PATH").ok(),
        display,
        remote_headed: false,
        maximum_browser_processes: None,
        remote_view_desktop_contexts: Vec::new(),
    })?;
    let retained_broker_runtime = runtime.retained_broker_runtime();
    let effects = super::browser_session_remote_view::runtime_effects(
        BrowserSessionEffectAdapter::new(runtime),
        remote_view,
    )?;
    let mut host = BrowserSessionHost::load(
        store,
        effects,
        &legacy_state_path,
        BrowserSessionHostConfig {
            session_idle_timeout_ms,
            remote_view_desktops,
            default_disposable_policy: Some(BrowserDisposableProfilePolicy {
                id: DEFAULT_DISPOSABLE_POLICY_ID.to_string(),
                user_data_root: disposable_root.to_string_lossy().into_owned(),
                cleanup_delay_ms,
                maximum_retained_profiles: 20,
                maximum_total_bytes: 10 * 1024 * 1024 * 1024,
            }),
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        },
    )?;
    host.retained_broker_runtime = Some(retained_broker_runtime);
    let mut policy = host.state.retention_policy.clone();
    if std::env::var_os("AGENT_BROWSER_DURABLE_HANDOFF_TTL_MS").is_some() {
        let ttl = configured_u64("AGENT_BROWSER_DURABLE_HANDOFF_TTL_MS", 0)?;
        policy.durable_handoff_ttl_ms = (ttl != 0).then_some(ttl);
    }
    if std::env::var_os("AGENT_BROWSER_DISPOSABLE_HANDOFF_TTL_MS").is_some() {
        let ttl = configured_u64("AGENT_BROWSER_DISPOSABLE_HANDOFF_TTL_MS", 0)?;
        policy.disposable_handoff_ttl_ms = (ttl != 0).then_some(ttl);
    }
    if std::env::var_os("AGENT_BROWSER_DISPOSABLE_INACTIVITY_MS").is_some() {
        policy.disposable_inactivity_ms = configured_u64(
            "AGENT_BROWSER_DISPOSABLE_INACTIVITY_MS",
            policy.disposable_inactivity_ms,
        )?;
    }
    policy.validate()?;
    if host.state.retention_policy != policy {
        host.state.retention_policy = policy;
        host.commit_state()?;
    }
    Ok(host)
}

fn configured_u64(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => value
            .parse::<u64>()
            .map_err(|error| format!("browser_session_config_invalid:{name}:{error}")),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(error) => Err(format!("browser_session_config_invalid:{name}:{error}")),
    }
}

pub(crate) trait BrowserSessionPersistence {
    /// Publish observed launch custody and the aggregate in one transaction.
    /// Persistence implementations without that facility fail closed.
    fn publish_session_state(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
        intent: Option<&BrowserLaunchIntent>,
    ) -> Result<(), String> {
        if intent.is_some() {
            return Err("browser_session_launch_publication_unsupported".to_string());
        }
        self.compare_and_save_session_state(expected, state)
    }
    /// Join retirement custody to session publication; legacy stores refuse
    /// this operation instead of publishing a partially settled close.
    fn publish_session_effects(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
        intent: Option<&BrowserLaunchIntent>,
        retirement_ids: &[String],
        activity_ids: &[String],
    ) -> Result<(), String> {
        if !retirement_ids.is_empty() || !activity_ids.is_empty() {
            return Err("browser_session_idle_publication_unsupported".into());
        }
        self.publish_session_state(expected, state, intent)
    }
    fn load_session_state(&self) -> Result<BrowserSessionState, String>;
    fn compare_and_save_session_state(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
    ) -> Result<(), String>;
    fn load_or_import_profile_catalog(
        &self,
        legacy_service_state_path: &Path,
    ) -> Result<BrowserProfileCatalogLoad, String>;
    fn save_profile_catalog(&self, catalog: &BrowserProfileCatalog) -> Result<(), String>;
    fn load_owner_snapshot(&self) -> Result<(BrowserSessionState, BrowserProfileCatalog), String> {
        Ok((
            self.load_session_state()?,
            self.load_or_import_profile_catalog(Path::new(""))?.catalog,
        ))
    }
    fn publish_profile_catalog(
        &self,
        expected: &BrowserProfileCatalog,
        next: &BrowserProfileCatalog,
    ) -> Result<(), String> {
        if self.load_or_import_profile_catalog(Path::new(""))?.catalog != *expected {
            return Err("browser_profile_catalog_publication_conflict".into());
        }
        self.save_profile_catalog(next)
    }
}

impl BrowserSessionPersistence for BrowserSessionSqliteStore {
    fn load_owner_snapshot(&self) -> Result<(BrowserSessionState, BrowserProfileCatalog), String> {
        self.load_workspace_snapshot()
    }
    fn publish_profile_catalog(
        &self,
        expected: &BrowserProfileCatalog,
        next: &BrowserProfileCatalog,
    ) -> Result<(), String> {
        self.compare_and_save_profile_catalog(expected, next)
    }

    fn publish_session_effects(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
        intent: Option<&BrowserLaunchIntent>,
        retirement_ids: &[String],
        activity_ids: &[String],
    ) -> Result<(), String> {
        if retirement_ids.is_empty() && activity_ids.is_empty() {
            self.publish_session_state(expected, state, intent)
        } else {
            self.publish_session_retirements(expected, state, retirement_ids, intent, activity_ids)
                .map_err(|_| "browser_session_idle_publication_conflict".into())
        }
    }
    fn publish_session_state(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
        intent: Option<&BrowserLaunchIntent>,
    ) -> Result<(), String> {
        if let Some(intent) = intent {
            self.publish_launch_intent(intent, expected, state)
                .map_err(|_| "browser_session_launch_publication_conflict".to_string())
        } else {
            self.compare_and_save_session_state(expected, state)
        }
    }
    fn load_session_state(&self) -> Result<BrowserSessionState, String> {
        BrowserSessionSqliteStore::load_session_state(self)
    }

    fn compare_and_save_session_state(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
    ) -> Result<(), String> {
        BrowserSessionSqliteStore::compare_and_save_session_state(self, expected, state)
    }

    fn load_or_import_profile_catalog(
        &self,
        _legacy_service_state_path: &Path,
    ) -> Result<BrowserProfileCatalogLoad, String> {
        BrowserSessionSqliteStore::load_profile_catalog(self)
    }

    fn save_profile_catalog(&self, catalog: &BrowserProfileCatalog) -> Result<(), String> {
        BrowserSessionSqliteStore::save_profile_catalog(self, catalog)
    }
}

#[cfg(test)]
impl BrowserSessionPersistence for super::browser_session_store::BrowserSessionJsonStore {
    fn load_session_state(&self) -> Result<BrowserSessionState, String> {
        self.load_session_state()
    }

    fn compare_and_save_session_state(
        &mut self,
        expected: &BrowserSessionState,
        state: &BrowserSessionState,
    ) -> Result<(), String> {
        if self.load_session_state()? != *expected {
            return Err("browser_session_publication_conflict".into());
        }
        self.save_session_state(state)
    }

    fn load_or_import_profile_catalog(
        &self,
        legacy_service_state_path: &Path,
    ) -> Result<BrowserProfileCatalogLoad, String> {
        self.load_or_import_profile_catalog(legacy_service_state_path)
    }

    fn save_profile_catalog(&self, catalog: &BrowserProfileCatalog) -> Result<(), String> {
        self.save_profile_catalog(catalog)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BrowserSessionHostConfig {
    pub(crate) session_idle_timeout_ms: u64,
    pub(crate) remote_view_desktops: Vec<RemoteViewDesktopCandidate>,
    pub(crate) default_disposable_policy: Option<BrowserDisposableProfilePolicy>,
    pub(crate) exact_url_history_maximum_bytes: u64,
}

struct ListedTabs {
    browser_id: String,
    pid: u32,
    cdp_endpoint: String,
    targets_by_index: std::collections::BTreeMap<u64, String>,
}

pub(crate) struct BrowserSessionHost<P, E> {
    persistence: P,
    effects: E,
    catalog: BrowserProfileCatalog,
    state: BrowserSessionState,
    persisted_state: BrowserSessionState,
    manager_config: BrowserSessionManagerConfig,
    instance_generation: String,
    exact_url_history_maximum_bytes: u64,
    native_use_cursor: usize,
    listed_tabs: std::collections::BTreeMap<String, ListedTabs>,
    retained_broker_runtime: Option<super::browser_session_runtime::RetainedBrokerRuntime>,
}

impl<P: BrowserSessionPersistence, E: BrowserSessionEffects> BrowserSessionHost<P, E> {
    #[cfg(test)]
    pub(crate) fn retained_runtime_for_fixture(
        &self,
    ) -> super::browser_session_runtime::RetainedBrokerRuntime {
        self.retained_broker_runtime
            .clone()
            .expect("existing runtime")
    }

    pub(crate) fn load(
        mut persistence: P,
        effects: E,
        legacy_service_state_path: &Path,
        config: BrowserSessionHostConfig,
    ) -> Result<Self, String> {
        let previous = persistence.load_session_state()?;
        let mut state = previous.clone();
        state.retention_policy.validate()?;
        for link in state.remote_view_tab_handoffs.values_mut() {
            // Migration adds creation metadata without imposing a new lifetime
            // on an existing link or renewing its recorded finite expiry.
            link.initialize_profile_retention(current_unix_ms(), None)?;
        }
        if state != previous {
            persistence.compare_and_save_session_state(&previous, &state)?;
        }
        let mut catalog_load =
            persistence.load_or_import_profile_catalog(legacy_service_state_path)?;
        let original_catalog = catalog_load.catalog.clone();
        let mut catalog_changed = false;
        if let Some(policy) = config.default_disposable_policy {
            if !catalog_load
                .catalog
                .disposable_policies
                .contains_key(&policy.id)
            {
                catalog_load
                    .catalog
                    .disposable_policies
                    .insert(policy.id.clone(), policy);
                catalog_changed = true;
            }
        }
        if catalog_changed {
            persistence.publish_profile_catalog(&original_catalog, &catalog_load.catalog)?;
        }
        Ok(Self {
            persistence,
            effects,
            catalog: catalog_load.catalog,
            persisted_state: state.clone(),
            state,
            manager_config: BrowserSessionManagerConfig {
                session_idle_timeout_ms: config.session_idle_timeout_ms,
                remote_view_desktops: config.remote_view_desktops,
            },
            instance_generation: uuid::Uuid::new_v4().to_string(),
            exact_url_history_maximum_bytes: config.exact_url_history_maximum_bytes,
            native_use_cursor: 0,
            listed_tabs: Default::default(),
            retained_broker_runtime: None,
        })
    }

    pub(crate) fn open(
        &mut self,
        request: OpenBrowserSession,
    ) -> Result<OpenBrowserSessionResult, String> {
        self.open_with_build(request, None, false)
    }

    fn open_with_build(
        &mut self,
        request: OpenBrowserSession,
        exact_executable: Option<&str>,
        fresh: bool,
    ) -> Result<OpenBrowserSessionResult, String> {
        if chromiumq_name_registered(&self.state, &request.session_name) {
            return Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into());
        }
        let existing_task = self
            .state
            .sessions
            .values()
            .any(|session| session.name == request.session_name);
        let existing_profile = match &request.profile_intent {
            agent_browser_service_model::BrowserProfileIntent::Exact { profile_id } => self
                .state
                .browsers
                .values()
                .any(|browser| browser.profile_id == *profile_id),
            _ => false,
        };
        if !existing_task
            && !existing_profile
            && super::browser_launch_admission::observe_browser_launch_admission(
                Path::new("."),
                None,
            )
            .is_memory_pressure_only()
        {
            // Reuse only the owner reaper's established idle/expiry eligibility.
            // Existing task/profile continuation is never reclaimed here.
            self.reap(request.activity_at_ms)?;
        }
        let open = |manager: &mut BrowserSessionManager<'_, E>, request| {
            if fresh {
                manager.open_fresh(request)
            } else {
                manager.open(request)
            }
        };
        let result = match open(&mut self.manager()?, request.clone()) {
            Err(error)
                if error.starts_with("browser_session_retirement_publication_required:")
                    && !self.effects.pending_idle_retirement_ids().is_empty() =>
            {
                let profile_id = error
                    .strip_prefix("browser_session_retirement_publication_required:")
                    .expect("matched publication boundary");
                let continuation = match &request.profile_intent {
                    agent_browser_service_model::BrowserProfileIntent::Disposable { .. }
                        if self.state.disposable_profiles.contains_key(profile_id) =>
                    {
                        OpenBrowserSession::existing_disposable(
                            &request.session_name,
                            profile_id,
                            request.activity_at_ms,
                        )
                    }
                    agent_browser_service_model::BrowserProfileIntent::Exact {
                        profile_id: requested,
                    }
                    | agent_browser_service_model::BrowserProfileIntent::ExistingDisposable {
                        profile_id: requested,
                    } if requested == profile_id => request,
                    _ => return Err("browser_session_retirement_continuation_invalid".into()),
                };
                // This is a declared pre-launch phase boundary, not a retry of
                // any unknown effect. Completion failure stops before replacement.
                self.commit_state()?;
                open(&mut self.manager()?, continuation)?
            }
            Err(error)
                if error.starts_with("disposable_browser_cap_reached:")
                    && self.state != self.persisted_state =>
            {
                // A completed profile-quota cleanup can leave the separate
                // browser cap saturated. Publish that cleanup before refusing.
                self.commit_state()?;
                return Err(error);
            }
            result => result?,
        };
        if let Some(path) = exact_executable {
            self.state
                .profile_executables
                .insert(result.profile_id.clone(), path.to_owned());
        }
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn tab_for_navigation(
        &mut self,
        session_id: &str,
        activity_at_ms: u64,
    ) -> Result<agent_browser_service_model::BrowserTabAcquisition, String> {
        let result = self
            .manager()?
            .tab_for_navigation(session_id, activity_at_ms)?;
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn record_navigation(
        &mut self,
        session_id: &str,
        url: &str,
        visited_at_ms: u64,
    ) -> Result<agent_browser_service_model::BrowserNavigationRecord, String> {
        let result = self
            .manager()?
            .record_navigation(session_id, url, visited_at_ms)?;
        self.retain_handoff_destination(&result.tab_id, url);
        self.compact_navigation_history()?;
        self.commit_state()?;
        Ok(result)
    }

    fn retain_handoff_destination(&mut self, tab_id: &str, url: &str) {
        for link in self
            .state
            .remote_view_tab_handoffs
            .values_mut()
            .filter(|link| link.tab_id == tab_id)
        {
            if let Some(intent) = &mut link.resume {
                intent.url = Some(url.to_owned());
            }
        }
    }

    pub(crate) fn navigate(
        &mut self,
        session_id: &str,
        url: &str,
        activity_at_ms: u64,
    ) -> Result<agent_browser_service_model::BrowserNavigationRecord, String> {
        let result = self.manager()?.navigate(session_id, url, activity_at_ms)?;
        self.retain_handoff_destination(&result.tab_id, url);
        self.compact_navigation_history()?;
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn focus_browser(
        &mut self,
        browser_id: &str,
        target_id: Option<&str>,
        activity_at_ms: u64,
    ) -> Result<agent_browser_service_model::FocusBrowserResult, String> {
        let result = self
            .manager()?
            .focus_browser(browser_id, target_id, activity_at_ms)?;
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn new_tab(
        &mut self,
        session_id: &str,
        activity_at_ms: u64,
    ) -> Result<agent_browser_service_model::BrowserTabAcquisition, String> {
        let result = self.manager()?.new_tab(session_id, activity_at_ms)?;
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn close_current_tab(
        &mut self,
        session_id: &str,
        activity_at_ms: u64,
    ) -> Result<CloseBrowserTabResult, String> {
        let result = self
            .manager()?
            .close_current_tab(session_id, activity_at_ms)?;
        self.commit_state()?;
        Ok(result)
    }

    /// Resolve the named owner target rather than its mutable current tab.
    /// The physical runtime revalidates operator authority before sending close.
    pub(crate) fn close_operator_tab(
        &mut self,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String>
    where
        E: ManagedBrowserCommandEffects,
    {
        if command["action"] != "tab_close" || command["operatorClose"] != true {
            return Err("operator_tab_close_binding_changed".into());
        }
        let browser_id = required_string(command, "browserId")?;
        let target_id = required_string(command, "targetId")?;
        let name = required_string(command, "sessionName")?;
        let mut matches = self
            .state
            .tabs
            .values()
            .filter(|tab| tab.browser_id == browser_id && tab.target_id == target_id);
        let tab = matches
            .next()
            .ok_or("operator_tab_close_target_missing")?
            .clone();
        if matches.next().is_some() {
            return Err("operator_tab_close_target_ambiguous".into());
        }
        let session = self
            .state
            .sessions
            .get(&tab.session_id)
            .filter(|session| session.name == name && session.browser_id == browser_id)
            .ok_or("operator_tab_close_binding_changed")?
            .clone();
        let now_ms = current_unix_ms();
        let mut physical = serde_json::Value::Null;
        let closed = self.manager()?.close_exact_tab_with(
            &session.id,
            &tab.id,
            now_ms,
            |effects, browser, target| {
                let response = effects.execute_command(
                    browser,
                    target,
                    &session.id,
                    &session.name,
                    command,
                )?;
                if response["success"] != true {
                    return Err(response["error"]
                        .as_str()
                        .unwrap_or("tab_close_effect_uncertain")
                        .to_string());
                }
                if response["data"]["targetId"] != target.target_id
                    || response["data"]["physicalTabClosed"] != true
                    || response["data"]["unrelatedTargetsPreserved"] != true
                    || !response["data"]["closed"].is_u64()
                    || !response["data"]["activeIndex"].is_u64()
                {
                    return Err("tab_close_effect_uncertain: exact physical receipt missing".into());
                }
                physical = response["data"].clone();
                Ok(())
            },
        )?;
        self.commit_state()?;
        // Preserve the existing tab_close numeric index fields. Managed owner
        // identities augment that receipt rather than changing their types.
        physical["source"] = serde_json::json!("managed-owner");
        physical["closedTabId"] = serde_json::json!(closed.closed_tab_id);
        physical["currentTabId"] = serde_json::json!(closed.current_tab_id);
        physical["browserClosed"] =
            serde_json::json!(!self.state.browsers.contains_key(browser_id));
        Ok(physical)
    }

    pub(crate) fn close_session(
        &mut self,
        session_id: &str,
        reason: SessionEndReason,
        ended_at_ms: u64,
    ) -> Result<CloseBrowserSessionResult, String> {
        let result = self
            .manager()?
            .close_session(session_id, reason, ended_at_ms)?;
        self.commit_state()?;
        Ok(result)
    }

    fn native_handoff_target(
        &self,
        id: &str,
        now_ms: u64,
    ) -> Result<
        (
            agent_browser_service_model::RemoteViewTabHandoffTarget,
            String,
        ),
        String,
    > {
        self.state
            .remote_view_tab_handoffs
            .get(id)
            .ok_or("remote_view_tab_handoff_missing")?
            .check_link_at(now_ms)?;
        let target = agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, id)?;
        let digest = agent_browser_service_model::remote_view_native_target_digest(id, &target)?;
        Ok((target, digest))
    }

    fn prepare_native_handoff_observation(
        &mut self,
        id: &str,
        now_ms: u64,
    ) -> Result<serde_json::Value, String> {
        self.prepare_native_observation_read(id, now_ms)
            .map(|(response, _)| response)
    }

    fn prepare_native_observation_read(
        &mut self,
        id: &str,
        now_ms: u64,
    ) -> Result<
        (
            serde_json::Value,
            Option<agent_browser_service_model::RemoteViewNativeHandoffUseRead>,
        ),
        String,
    > {
        use agent_browser_service_model::{
            RemoteViewNativeHandoffUseState, RemoteViewTabNativeObservation,
        };
        let (target, digest) = self.native_handoff_target(id, now_ms)?;
        let previous = self
            .state
            .remote_view_tab_handoffs
            .get(id)
            .and_then(|link| link.native_observation.clone());
        let mut expired = false;
        let mut read_error = None;
        if let Some(binding) = previous
            .as_ref()
            .filter(|binding| binding.target_digest == digest)
        {
            if let Some(observation) = &binding.observation {
                if observation.target_digest != digest
                    || observation.target != binding.provider_target
                {
                    return Err("remote_view_human_use_target_changed".into());
                }
                match self.effects.observe_native_handoff_use(
                    &self.persisted_state,
                    &target,
                    observation,
                ) {
                    Ok(read) => {
                        if self.native_handoff_target(id, now_ms)?.1 != digest
                            || self.persistence.load_session_state()? != self.persisted_state
                        {
                            return Err("remote_view_human_use_target_changed".into());
                        }
                        if read.state != RemoteViewNativeHandoffUseState::Expired {
                            return Ok((
                                serde_json::json!({"handoffId":id,"tabId":target.tab.id,"targetId":target.tab.target_id,"correlationId":observation.correlation_id,"status":"native_use_pending"}),
                                Some(read),
                            ));
                        }
                        expired = true;
                    }
                    Err(error) => read_error = Some(error),
                }
            }
        }
        self.effects.begin_operation(&self.persisted_state)?;
        let provider_target = self.effects.native_handoff_assignment_target(&target)?;
        if self.native_handoff_target(id, now_ms)?.1 != digest
            || self.persistence.load_session_state()? != self.persisted_state
        {
            return Err("remote_view_human_use_target_changed".into());
        }
        let changed = previous.as_ref().is_none_or(|binding| {
            binding.target_digest != digest || binding.provider_target != provider_target
        });
        // A failed read can only lead to a new registration if the full
        // preparation path independently establishes a changed assignment.
        if !changed {
            if let Some(error) = read_error {
                return Err(error);
            }
        }
        if expired || changed {
            self.state
                .remote_view_tab_handoffs
                .get_mut(id)
                .ok_or("remote_view_tab_handoff_missing")?
                .native_observation = Some(RemoteViewTabNativeObservation {
                target_digest: digest.clone(),
                provider_target: provider_target.clone(),
                idempotency_key: uuid::Uuid::new_v4().to_string(),
                observation: None,
            });
            self.commit_state()?;
        }
        let binding = self
            .state
            .remote_view_tab_handoffs
            .get(id)
            .and_then(|link| link.native_observation.clone())
            .ok_or("remote_view_native_registration_missing")?;
        let observation = match binding.observation {
            Some(observation) => observation,
            None => {
                self.effects.begin_operation(&self.persisted_state)?;
                let observation = self.effects.register_native_handoff_observation(
                    &target,
                    &binding.provider_target,
                    &digest,
                    &binding.idempotency_key,
                )?;
                if self.native_handoff_target(id, now_ms)?.1 != digest
                    || self.persistence.load_session_state()? != self.persisted_state
                {
                    return Err("remote_view_human_use_target_changed".into());
                }
                self.state
                    .remote_view_tab_handoffs
                    .get_mut(id)
                    .and_then(|link| link.native_observation.as_mut())
                    .ok_or("remote_view_native_registration_missing")?
                    .observation = Some(observation.clone());
                self.commit_state()?;
                observation
            }
        };
        Ok((
            serde_json::json!({"handoffId":id,"tabId":target.tab.id,"targetId":target.tab.target_id,"correlationId":observation.correlation_id,"status":"native_use_pending"}),
            None,
        ))
    }

    /// Successful-use facts come only from the private provider transport. The
    /// host joins current state again before native focus and one-time mutation.
    fn consume_native_handoff_use(
        &mut self,
        id: &str,
        now_ms: u64,
    ) -> Result<serde_json::Value, String> {
        self.consume_native_handoff_read(id, now_ms, None)
    }

    fn consume_native_handoff_read(
        &mut self,
        id: &str,
        now_ms: u64,
        prepared: Option<agent_browser_service_model::RemoteViewNativeHandoffUseRead>,
    ) -> Result<serde_json::Value, String> {
        use agent_browser_service_model::RemoteViewNativeHandoffUseState;
        let (target, digest) = self.native_handoff_target(id, now_ms)?;
        let binding = self
            .state
            .remote_view_tab_handoffs
            .get(id)
            .and_then(|link| link.native_observation.clone())
            .ok_or("remote_view_native_registration_missing")?;
        if binding.target_digest != digest {
            return Err("remote_view_human_use_target_changed".into());
        }
        let observation = binding
            .observation
            .as_ref()
            .ok_or("remote_view_native_registration_missing")?;
        if observation.target_digest != digest || observation.target != binding.provider_target {
            return Err("remote_view_human_use_target_changed".into());
        }
        let read = match prepared {
            Some(read) => read,
            None => self.effects.observe_native_handoff_use(
                &self.persisted_state,
                &target,
                observation,
            )?,
        };
        if self.native_handoff_target(id, now_ms)?.1 != digest
            || self.persistence.load_session_state()? != self.persisted_state
        {
            return Err("remote_view_human_use_target_changed".into());
        }
        if read.state != RemoteViewNativeHandoffUseState::Used {
            return Ok(
                serde_json::json!({"handoffId":id,"tabId":target.tab.id,"status":if read.state == RemoteViewNativeHandoffUseState::Expired {"native_use_expired"} else {"native_use_pending"}}),
            );
        }
        let used_at_ms = read
            .observation
            .used
            .as_ref()
            .ok_or("remote_view_human_use_evidence_invalid")?
            .recorded_at_ms;
        if !self.state.pending_human_tabs.contains_key(&target.tab.id)
            && self
                .state
                .tab_metadata
                .get(&target.tab.id)
                .is_some_and(|metadata| metadata.first_human_use_at_ms.is_some())
        {
            return Ok(
                serde_json::json!({"handoffId":id,"tabId":target.tab.id,"status":"human_use_already_confirmed"}),
            );
        }
        let activity_at_ms = used_at_ms.max(target.tab.last_activity_at_ms);
        let session_activity_at_ms = target.session.last_activity_at_ms;
        let session_expires_at_ms = target.session.expires_at_ms;
        self.manager()?.focus_browser(
            &target.browser.id,
            Some(&target.tab.target_id),
            activity_at_ms,
        )?;
        if let Some(session) = self.state.sessions.get_mut(&target.session.id) {
            session.last_activity_at_ms = session.last_activity_at_ms.max(session_activity_at_ms);
            session.expires_at_ms = session.expires_at_ms.max(session_expires_at_ms);
        }
        self.state.pending_human_tabs.remove(&target.tab.id);
        self.state
            .tab_metadata
            .entry(target.tab.id.clone())
            .or_default()
            .first_human_use_at_ms
            .get_or_insert(used_at_ms);
        let metadata = self.state.tab_metadata.get(&target.tab.id).cloned();
        let resume = agent_browser_service_model::remote_view_handoff_resume_intent(
            &self.state,
            id,
            now_ms,
        )?;
        for link in self
            .state
            .remote_view_tab_handoffs
            .values_mut()
            .filter(|link| link.tab_id == target.tab.id && link.session_id == target.session.id)
        {
            link.resume
                .get_or_insert_with(|| resume.clone())
                .task_metadata = metadata.clone();
        }
        self.state
            .remote_view_tab_handoffs
            .get_mut(id)
            .and_then(|link| link.native_observation.as_mut())
            .ok_or("remote_view_native_registration_missing")?
            .observation = Some(read.observation);
        if let Err(error) = self.commit_state() {
            // A lost reply is successful only when the complete proposed
            // aggregate is already durable. Otherwise discard staged use so
            // Properties and a later retry retain the last published truth.
            if self
                .persistence
                .load_session_state()
                .is_ok_and(|state| state == self.state)
            {
                self.persisted_state = self.state.clone();
                // Exact publication readback includes the transaction's
                // activity release. Drop its stale process-local IDs too.
                self.effects.acknowledge_launch_publication();
            } else {
                self.state = self.persisted_state.clone();
                return Err(error);
            }
        }
        Ok(
            serde_json::json!({"handoffId":id,"tabId":target.tab.id,"status":"human_use_confirmed","usedAtMs":used_at_ms}),
        )
    }

    pub(crate) fn reap(&mut self, now_ms: u64) -> Result<ReapBrowserSessionsResult, String> {
        // One handoff per pass bounds private transport work under the host
        // mutex. Refresh pending context through the owner, so a perpetual
        // public link does not depend on dashboard navigation for registration.
        let candidates = self
            .state
            .remote_view_tab_handoffs
            .values()
            .filter(|link| {
                link.check_link_at(now_ms).is_ok()
                    && (self.state.pending_human_tabs.contains_key(&link.tab_id)
                        || link
                            .native_observation
                            .as_ref()
                            .is_some_and(|binding| binding.observation.is_some()))
                    && self.state.tabs.contains_key(&link.tab_id)
                    && (self.state.pending_human_tabs.contains_key(&link.tab_id)
                        || self
                            .state
                            .tab_metadata
                            .get(&link.tab_id)
                            .is_none_or(|metadata| metadata.first_human_use_at_ms.is_none()))
            })
            .map(|link| link.id.clone())
            .collect::<Vec<_>>();
        let mut observation_error = None;
        if !candidates.is_empty() {
            let id = &candidates[self.native_use_cursor % candidates.len()];
            self.native_use_cursor = self.native_use_cursor.wrapping_add(1);
            let id = id.clone();
            match self.prepare_native_observation_read(&id, now_ms) {
                Ok((_, Some(read))) if read.state == agent_browser_service_model::RemoteViewNativeHandoffUseState::Pending => {}
                Ok((_, read)) => {
                    if let Err(reason) = self.consume_native_handoff_read(&id, now_ms, read) {
                        observation_error = Some(reason);
                    }
                }
                Err(reason) if reason == "remote_view_native_observation_unsupported" => {}
                Err(reason) => observation_error = Some(reason),
            }
        }
        let retained_control_sessions = self
            .state
            .sessions
            .values()
            .filter(|session| session.profile_id == super::remote_view::open::chromiumq::PROFILE)
            .map(|session| session.id.clone())
            .collect();
        let result = self
            .manager()?
            .with_protected_sessions(retained_control_sessions)
            .reap(now_ms)?;
        self.commit_state()?;
        // A provider observation failure must remain visible, but cannot
        // starve unrelated eligible expiry. Existing manager/publication fences
        // still reject conflicting state before any cleanup is published.
        if let Some(reason) = observation_error {
            return Err(reason);
        }
        Ok(result)
    }

    /// Resolve a logical tab's provider grant. Issuance is not pixel readiness.
    /// An unresolved request keeps its durable key across host restart.
    pub(crate) fn resolve_tab_handoff_view(
        &mut self,
        handoff_id: &str,
        now_ms: u64,
    ) -> Result<agent_browser_service_model::RemoteViewApplicationViewIssuance, String> {
        if self.persistence.load_session_state()? != self.persisted_state {
            return Err("browser_session_publication_conflict".into());
        }
        let retained =
            agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff_id)?;
        self.manager()?
            .recover_retained_browser(&retained.browser.id)?;
        self.commit_state()?;
        let target =
            agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff_id)?;
        let record = self
            .state
            .remote_view_tab_handoffs
            .get_mut(handoff_id)
            .ok_or("remote_view_tab_handoff_missing")?;
        if record.view.is_none() {
            record.view = Some(agent_browser_service_model::RemoteViewTabView {
                idempotency_key: uuid::Uuid::new_v4().to_string(),
                issuance: None,
            });
            self.commit_state()?;
        }
        for attempt in 0..2 {
            let view = self
                .state
                .remote_view_tab_handoffs
                .get(handoff_id)
                .and_then(|record| record.view.clone())
                .ok_or("remote_view_tab_view_missing")?;
            self.effects.begin_operation(&self.persisted_state)?;
            let issuance = match self
                .effects
                .resolve_remote_view_tab_view(&target, &view, now_ms)
            {
                Ok(issuance) => issuance,
                Err(error) if error == "remote_view_tab_view_grant_terminal" && attempt == 0 => {
                    // A qualified retained expiry or durable provider terminal
                    // proof permits one replacement. Preserve issuance history
                    // and the durable handoff identity.
                    self.state
                        .remote_view_tab_handoffs
                        .get_mut(handoff_id)
                        .ok_or("remote_view_tab_handoff_missing")?
                        .view = Some(agent_browser_service_model::RemoteViewTabView {
                        idempotency_key: uuid::Uuid::new_v4().to_string(),
                        issuance: None,
                    });
                    self.commit_state()?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            if view.issuance.as_ref() != Some(&issuance) {
                self.state
                    .remote_view_tab_handoffs
                    .get_mut(handoff_id)
                    .and_then(|record| record.view.as_mut())
                    .ok_or("remote_view_tab_view_missing")?
                    .issuance = Some(issuance.clone());
                self.commit_state()?;
            }
            return Ok(issuance);
        }
        Err("remote_view_tab_view_grant_terminal".into())
    }

    /// Join the addressed foreground tab to the provider's current transport.
    /// Ready means a qualified presentation route; viewer pixels/input require
    /// independent live acceptance after opening the authenticated handoff.
    fn qualify_tab_handoff_presentation(
        &mut self,
        handoff_id: &str,
        issuance: &agent_browser_service_model::RemoteViewApplicationViewIssuance,
        now_ms: u64,
    ) -> Result<(), String> {
        let origin = super::browser_session_remote_view::configured_public_origin()?;
        let target =
            agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff_id)?;
        self.focus_browser(&target.browser.id, Some(&target.tab.target_id), now_ms)?;
        let current =
            agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff_id)?;
        self.effects.begin_operation(&self.persisted_state)?;
        let observation =
            self.effects
                .observe_remote_view_tab_view(&current, issuance, current_unix_ms())?;
        if observation.state
            != agent_browser_service_model::RemoteViewApplicationViewReadiness::Ready
        {
            return Err("remote_view_tab_transport_pending".into());
        }
        let observed_origin = observation
            .public_origin
            .as_deref()
            .ok_or("remote_view_public_origin_missing")?;
        if super::browser_session_remote_view::public_origin(observed_origin)? != origin {
            return Err("remote_view_public_origin_mismatch".into());
        }
        // Check the exact owned foreground window again after provider transport.
        self.focus_browser(
            &current.browser.id,
            Some(&current.tab.target_id),
            current_unix_ms(),
        )?;
        issuance
            .grant
            .validate_target(
                &observation.grant.request.target,
                &observation.grant.request.application,
                "remote_view",
                current_unix_ms(),
            )
            .map_err(|_| "remote_view_tab_view_issuance_invalid")?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn fixture_effects(&mut self) -> &mut E {
        &mut self.effects
    }

    pub(crate) fn state(&self) -> &BrowserSessionState {
        &self.state
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn reap_owned_disposables(
        &mut self,
        now_ms: u64,
        startup: bool,
    ) -> Result<ReapBrowserSessionsResult, String> {
        use super::browser_session_reaper::timing;

        timing::stage("refreshOwner");
        self.refresh_before_ordinary_command()?;
        timing::stage("retireDisposables");
        let result = self.manager()?.reap_disposable_profiles(now_ms, startup)?;
        timing::stage("publishOwner");
        self.commit_state()?;
        Ok(result)
    }

    pub(crate) fn reap_current(&mut self) -> Result<ReapBrowserSessionsResult, String> {
        self.refresh_before_ordinary_command()?;
        self.reap(current_unix_ms())
    }

    /// Explicit local operator admission. All page observation uses this host's
    /// existing worker; no launch, recovery, focus, navigation or task is created.
    fn admit_retained_service<R, O, C>(
        &mut self,
        request: &super::retained_owner_admission::Request,
        repository: &R,
        receipt_root: &Path,
        observe: O,
        clock: C,
    ) -> Result<serde_json::Value, String>
    where
        E: ManagedBrowserCommandEffects,
        R: super::service_store::ServiceStateRepository,
        O: Fn(
            &super::retained_owner_admission::Selected,
            &super::retained_owner_admission::Request,
        ) -> Result<(), String>,
        C: Fn() -> u64,
    {
        use super::retained_owner_admission as admission;
        request.check_lifetime(clock(), self.manager_config.session_idle_timeout_ms)?;
        if self.state != self.persisted_state
            || self.effects.pending_launch_intent().is_some()
            || !self.effects.pending_idle_retirement_ids().is_empty()
            || !self.effects.pending_browser_activity_ids().is_empty()
        {
            return Err("retained_admission_existing_operation_unsettled".into());
        }
        let original = self.persisted_state.clone();
        let selected = admission::select(&original, &self.catalog, request)?;
        observe(&selected, request)?;
        let continuation = request
            .is_parent_linked()
            .then(|| admission::Continuation::load(receipt_root, request))
            .transpose()?;
        if let Some(continuation) = &continuation {
            continuation.check(&repository.load_snapshot()?, &selected, clock())?;
        } else {
            admission::preflight(&repository.load_snapshot()?, &selected, request)?;
        }
        let claim = admission::Claim::create(receipt_root, request)?;
        let result = (|| {
            self.effects.begin_operation(&original)?;
            if !self.effects.browser_is_live(&selected.browser)? {
                return Err("retained_admission_existing_browser_unavailable".into());
            }
            let url = self
                .effects
                .observe_owned_target_url(&selected.browser, &selected.tab)?;
            observe(&selected, request)?;
            request.check_lifetime(clock(), self.manager_config.session_idle_timeout_ms)?;
            if self.persistence.load_session_state()? != original {
                return Err("retained_admission_native_publication_conflict".into());
            }
            // Admission and its explicit continuation publish the same finite
            // deadline in native and Service State. Preserve all other native
            // identity/task/history fields; failures remain consumed/inspect-only.
            let session = self
                .state
                .sessions
                .get_mut(&request.session_id)
                .ok_or("retained_admission_owner_missing")?;
            session.last_activity_at_ms = clock();
            session.expires_at_ms = request.expires_at_ms;
            self.commit_state()?;
            let admitted_native = self.persisted_state.clone();
            // Repository retries can repeat only pure checks and publication,
            // never endpoint observation or native lease effects.
            repository.mutate(|state| {
                if self.persistence.load_session_state()? != admitted_native {
                    return Err("retained_admission_native_publication_conflict".into());
                }
                observe(&selected, request)?;
                request.check_lifetime(clock(), self.manager_config.session_idle_timeout_ms)?;
                if let Some(continuation) = &continuation {
                    // Re-read the immutable predecessor before publication; a
                    // changed receipt cannot be accepted after intent consumption.
                    admission::Continuation::load(receipt_root, request)?;
                    continuation.publish(state, &selected, request, &url, clock())
                } else {
                    admission::publish(state, &selected, request, &url, clock())
                }
            })
        })();
        // A failed terminal write leaves the original durable claim uncertain.
        // It must be inspected and never replayed automatically.
        claim.finish(&result)?;
        result
    }

    #[cfg(test)]
    pub(crate) fn admit_retained_service_for_fixture(
        &mut self,
        request: &super::retained_owner_admission::Request,
        receipt_root: &Path,
        now: u64,
    ) -> Result<serde_json::Value, String>
    where
        E: ManagedBrowserCommandEffects,
    {
        self.admit_retained_service(
            request,
            &super::service_store::LockedServiceStateRepository::default_json()?,
            receipt_root,
            |_, _| Ok(()),
            || now,
        )
    }

    pub(crate) fn handle_command(&mut self, command: &serde_json::Value) -> serde_json::Value
    where
        E: ManagedBrowserCommandEffects,
    {
        let id = command
            .get("id")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let result = self.handle_command_result(command);
        match result {
            Ok(data) => serde_json::json!({ "id": id, "success": true, "data": data }),
            Err(error) => serde_json::json!({ "id": id, "success": false, "error": error }),
        }
    }

    fn handle_command_result(
        &mut self,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String>
    where
        E: ManagedBrowserCommandEffects,
    {
        let action = command
            .get("action")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "browser_session_action_missing".to_string())?;
        if action.starts_with("browser_session_") && action != "browser_session_status" {
            self.refresh_before_ordinary_command()?;
        }
        if command
            .get("leaveOpen")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err("browser_session_leave_open_invalid".into());
        }
        require_managed_runtime_admission(
            match action {
                "browser_session_admit_service" => "launch",
                "browser_session_status" => "service_status",
                "browser_session_open" | "remote_view_open" => "launch",
                "browser_session_navigate" => "navigate",
                "browser_session_close" => "close",
                _ => action,
            },
            command,
        )?;
        let now_ms = command
            .get("activityAtMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(current_unix_ms);
        match action {
            "browser_session_restricted" => self.restricted_command(command, now_ms),
            "browser_session_admit_service" => {
                let request =
                    super::retained_owner_admission::Request::parse(command["request"].clone())?;
                if command["sessionName"].as_str() != Some(request.session_name.as_str()) {
                    return Err("retained_admission_transport_session_mismatch".into());
                }
                let repository =
                    super::service_store::LockedServiceStateRepository::default_json()?;
                self.admit_retained_service(
                    &request,
                    &repository,
                    &super::retained_owner_admission::default_receipt_root()?,
                    super::retained_owner_admission::observe,
                    current_unix_ms,
                )
            }
            "service_remote_view_handoff_resolve" => {
                let handoff_id = required_string(command, "handoffId")?;
                if self.persistence.load_session_state()? != self.persisted_state {
                    return Err("browser_session_publication_conflict".into());
                }
                if command["handoffOperation"] == "delete" {
                    // Revoke only the durable link. Tab lifetime and pending-human
                    // retention belong to the target, independent of this record.
                    self.state
                        .remote_view_tab_handoffs
                        .remove(handoff_id)
                        .ok_or("remote_view_tab_handoff_missing")?;
                    self.commit_state()?;
                    return Ok(serde_json::json!({"handoffId":handoff_id,"status":"deleted"}));
                }
                let link = self
                    .state
                    .remote_view_tab_handoffs
                    .get(handoff_id)
                    .ok_or("remote_view_tab_handoff_missing")?;
                if command["handoffOperation"] == "inspect" {
                    let tab_lifetime = self.state.tab_lifetimes.get(&link.tab_id).or_else(|| {
                        link.resume
                            .as_ref()
                            .and_then(|intent| intent.tab_lifetime.as_ref())
                    });
                    let task_metadata = self.state.tab_metadata.get(&link.tab_id).or_else(|| {
                        link.resume
                            .as_ref()
                            .and_then(|intent| intent.task_metadata.as_ref())
                    });
                    return Ok(serde_json::json!({"handoffId":handoff_id,
                        "handoffUrl":format!("/remote-view/{handoff_id}"),
                        "createdAtMs":link.created_at_ms,"expiresAtMs":link.expires_at_ms,
                        "tabId":link.tab_id,"tabLifetime":tab_lifetime,"taskMetadata":task_metadata,
                        "pendingHuman":self.state.pending_human_tabs.get(&link.tab_id).map(|hold| serde_json::json!({
                            "awaitingUse":true,"requestedAtMs":hold.requested_at_ms,"expiresAtMs":hold.expires_at_ms,
                            "retained":hold.expires_at_ms.is_none_or(|deadline| now_ms < deadline),
                        })),
                        "expired":link.check_link_at(now_ms).is_err(),
                        "status":if link.check_link_at(now_ms).is_err() {"expired"} else {"active"}}));
                }
                link.check_link_at(now_ms)?;
                if command["handoffOperation"] == "prepare_human" {
                    let ttl = command["pendingHumanRetentionMs"]
                        .as_u64()
                        .ok_or("remote_view_pending_human_retention_invalid")?;
                    let expires_at_ms = if ttl == 0 {
                        None
                    } else {
                        Some(
                            now_ms
                                .checked_add(ttl)
                                .ok_or("remote_view_pending_human_retention_invalid")?,
                        )
                    };
                    let target = agent_browser_service_model::resolve_remote_view_tab_handoff(
                        &self.state,
                        handoff_id,
                    )?;
                    let hold = agent_browser_service_model::PendingHumanTabRetention {
                        handoff_id: handoff_id.to_string(),
                        requested_at_ms: now_ms,
                        expires_at_ms,
                    };
                    self.state
                        .pending_human_tabs
                        .insert(target.tab.id.clone(), hold.clone());
                    // A new hold requires a new native observation. Historical
                    // qualified use must not release another handoff attempt.
                    for link in self
                        .state
                        .remote_view_tab_handoffs
                        .values_mut()
                        .filter(|link| {
                            link.tab_id == target.tab.id && link.session_id == target.session.id
                        })
                    {
                        link.native_observation = None;
                    }
                    self.commit_state()?;
                    return Ok(
                        serde_json::json!({"handoffId":handoff_id,"tabId":target.tab.id,
                        "status":"pending_human","pendingHuman":hold}),
                    );
                }
                if command["handoffOperation"] == "prepare_native_use" {
                    let target = agent_browser_service_model::resolve_remote_view_tab_handoff(
                        &self.state,
                        handoff_id,
                    )?;
                    if command["expectedTabId"] != target.tab.id
                        || command["expectedTargetId"] != target.tab.target_id
                    {
                        return Err("remote_view_human_use_target_changed".into());
                    }
                    return self.prepare_native_handoff_observation(handoff_id, now_ms);
                }
                if command["handoffOperation"] == "confirm_human_use"
                    || command["handoffOperation"] == "observe_native_use"
                {
                    if command.get("humanUseEvidence").is_some() {
                        return Err("remote_view_human_use_evidence_invalid".into());
                    }
                    return self.consume_native_handoff_use(handoff_id, now_ms);
                }
                if command["handoffOperation"] == "set_tab_lifetime" {
                    let ttl = command["tabInactivityMs"]
                        .as_u64()
                        .ok_or("browser_tab_lifetime_invalid")?;
                    let target = agent_browser_service_model::resolve_remote_view_tab_handoff(
                        &self.state,
                        handoff_id,
                    )?;
                    target
                        .tab
                        .last_activity_at_ms
                        .checked_add(ttl)
                        .ok_or("browser_tab_lifetime_invalid")?;
                    let pressure_inactivity_ms = match command.get("pressureInactivityMs") {
                        Some(value) => {
                            let duration = value
                                .as_u64()
                                .ok_or("browser_tab_pressure_lifetime_invalid")?;
                            target
                                .tab
                                .last_activity_at_ms
                                .checked_add(duration)
                                .ok_or("browser_tab_pressure_lifetime_invalid")?;
                            (duration != 0).then_some(duration)
                        }
                        None => self
                            .state
                            .tab_lifetimes
                            .get(&target.tab.id)
                            .and_then(|lifetime| lifetime.pressure_inactivity_ms),
                    };
                    let lifetime = agent_browser_service_model::BrowserTabLifetime {
                        inactivity_ms: (ttl != 0).then_some(ttl),
                        pressure_inactivity_ms,
                    };
                    let mut intent =
                        agent_browser_service_model::remote_view_handoff_resume_intent(
                            &self.state,
                            handoff_id,
                            now_ms,
                        )?;
                    intent.tab_lifetime = Some(lifetime.clone());
                    self.state
                        .tab_lifetimes
                        .insert(target.tab.id.clone(), lifetime.clone());
                    for link in self
                        .state
                        .remote_view_tab_handoffs
                        .values_mut()
                        .filter(|link| link.tab_id == target.tab.id)
                    {
                        link.resume = Some(intent.clone());
                    }
                    self.commit_state()?;
                    return Ok(serde_json::json!({"handoffId":handoff_id,
                        "tabId":target.tab.id,"status":"tab_lifetime_updated",
                        "tabLifetime":lifetime}));
                }
                if command["handoffOperation"] == "extend"
                    || command["handoffOperation"] == "set_link_lifetime"
                {
                    // Link lifetime management does not require a live target
                    // and must not recreate one as a side effect.
                    let ttl = command["ttlMs"]
                        .as_u64()
                        .ok_or("remote_view_handoff_ttl_invalid")?;
                    let link = self
                        .state
                        .remote_view_tab_handoffs
                        .get_mut(handoff_id)
                        .ok_or("remote_view_tab_handoff_missing")?;
                    let status = if command["handoffOperation"] == "extend" {
                        link.extend_link_retention(now_ms, ttl)?;
                        "link_extended"
                    } else {
                        link.set_link_lifetime(now_ms, ttl)?;
                        "link_lifetime_updated"
                    };
                    let response = serde_json::json!({"handoffId":handoff_id,
                        "handoffUrl":format!("/remote-view/{handoff_id}"),
                        "status":status,"createdAtMs":link.created_at_ms,
                        "expiresAtMs":link.expires_at_ms});
                    self.commit_state()?;
                    return Ok(response);
                }
                self.recreate_expired_handoff(handoff_id, now_ms, command)?;
                if command["nativeDesktop"] == true {
                    if self.persistence.load_session_state()? != self.persisted_state {
                        return Err("browser_session_publication_conflict".into());
                    }
                    let retained = agent_browser_service_model::resolve_remote_view_tab_handoff(
                        &self.state,
                        handoff_id,
                    )?;
                    self.recover_browser_for_command(&retained.browser.id, command)?;
                    let target = agent_browser_service_model::resolve_remote_view_tab_handoff(
                        &self.state,
                        handoff_id,
                    )?;
                    self.focus_browser(&target.browser.id, Some(&target.tab.target_id), now_ms)?;
                    return Ok(serde_json::json!({
                        "handoffId":handoff_id, "status":"opened",
                        "createdAtMs":self.state.remote_view_tab_handoffs[handoff_id].created_at_ms,
                        "expiresAtMs":self.state.remote_view_tab_handoffs[handoff_id].expires_at_ms,
                        "browserId":target.browser.id, "sessionName":target.session.name,
                        "tabId":target.tab.id, "targetId":target.tab.target_id,
                        "operatorVisible":{"state":"ready","proofScope":"owned_browser_window"},
                    }));
                }
                let view = self.resolve_tab_handoff_view(handoff_id, now_ms)?;
                let qualification =
                    self.qualify_tab_handoff_presentation(handoff_id, &view, now_ms);
                let operator_visible = match qualification {
                    Ok(()) => {
                        serde_json::json!({"state":"ready","proofScope":"addressed_tab_owned_window_and_installed_transport"})
                    }
                    Err(reason) => serde_json::json!({"state":"pending","reason":reason}),
                };
                let ready = operator_visible["state"] == "ready";
                let target = agent_browser_service_model::resolve_remote_view_tab_handoff(
                    &self.state,
                    handoff_id,
                )?;
                Ok(serde_json::json!({
                    "handoffId": handoff_id,
                    "status": if ready { "opened" } else { "converging" },
                    "presentationState": view.presentation_state,
                    "readinessScope": view.readiness_scope,
                    "browserId": target.browser.id,
                    "sessionId": target.session.id,
                    "sessionName": target.session.name,
                    "tabId": target.tab.id,
                    "targetId": target.tab.target_id,
                    "operatorVisible": operator_visible,
                }))
            }
            "browser_session_open" => {
                let opened = self.open_request_from_command(command, now_ms)?;
                Ok(serde_json::json!({
                    "sessionId": opened.session_id,
                    "sessionName": opened.session_name,
                    "profileId": opened.profile_id,
                    "browserId": opened.browser_id,
                    "browserDisposition": format!("{:?}", opened.disposition).to_lowercase(),
                    "sessionDisposition": format!("{:?}", opened.session_disposition).to_lowercase(),
                }))
            }
            "browser_session_close" => {
                let session_id = self.session_id_from_command(command).or_else(|error| {
                    if error.starts_with("browser_session_not_found_by_name:") {
                        let name = required_string(command, "sessionName")?;
                        super::remote_view::open::chromiumq::require_legacy_browser_closed(name)?;
                    }
                    Err(error)
                })?;
                let preserve = match command.get("leaveOpen") {
                    Some(value) => value
                        .as_bool()
                        .ok_or("browser_session_leave_open_invalid")?,
                    None => self.state.leave_open_session_ids.contains(&session_id),
                };
                let closed = if preserve {
                    let result = self.manager()?.preserve_session(&session_id)?;
                    self.commit_state()?;
                    result
                } else {
                    self.close_session(&session_id, SessionEndReason::ExplicitClose, now_ms)?
                };
                Ok(serde_json::json!({
                    "closed": true,
                    "sessionId": closed.session_id,
                    "browserId": closed.browser_id,
                    "disposition": session_close_disposition_name(closed.disposition),
                    "taskRetained": preserve,
                }))
            }
            "browser_session_navigate" => {
                let opened = if optional_string(command, "sessionId").is_none() {
                    Some(self.open_request_from_command(command, now_ms)?)
                } else {
                    None
                };
                let session_id = optional_string(command, "sessionId")
                    .map(str::to_string)
                    .or_else(|| opened.as_ref().map(|result| result.session_id.clone()))
                    .ok_or_else(|| "browser_session_field_missing:sessionId".to_string())?;
                let url = required_string(command, "url")?;
                let navigation = self.navigate(&session_id, url, now_ms)?;
                Ok(serde_json::json!({
                    "sessionId": session_id,
                    "profileId": navigation.profile_id,
                    "browserId": navigation.browser_id,
                    "tabId": navigation.tab_id,
                    "targetId": navigation.target_id,
                    "url": navigation.url,
                    "visitedAtMs": navigation.visited_at_ms,
                }))
            }
            "browser_session_tab_reconcile" => self.reconcile_tab_command(command),
            "browser_session_tab_new" => {
                let session_id = self.session_id_from_command(command)?;
                let session = &self.state.sessions[&session_id];
                let (name, profile) = (session.name.clone(), session.profile_id.clone());
                self.reconcile_tab_overlaps(&name, Some(&profile))?;
                self.require_chromiumq_attachment(&session_id)?;
                let tab = self.new_tab(&session_id, now_ms)?;
                let navigation = optional_string(command, "url")
                    .map(|url| self.navigate(&session_id, url, now_ms))
                    .transpose()?;
                Ok(serde_json::json!({
                    "sessionId": session_id,
                    "tabId": tab.tab_id,
                    "targetId": tab.target_id,
                    "source": "explicit_new",
                    "url": navigation.map(|record| record.url),
                }))
            }
            "browser_session_tab_close" => {
                let session_id = self.session_id_from_command(command)?;
                // A task client can bind its earlier selection across commands.
                // Reject a changed current tab before any physical close effect.
                if command.get("expectedTabId").is_some() {
                    let expected = required_string(command, "expectedTabId")?;
                    let current = self
                        .state
                        .sessions
                        .get(&session_id)
                        .and_then(|session| session.current_tab_id.as_deref());
                    if current != Some(expected) {
                        return Err("browser_session_tab_close_selection_changed".into());
                    }
                }
                let closed = self.close_current_tab(&session_id, now_ms)?;
                // Use the latest URL recorded for the exact task tab, if available.
                let closed_tab_host = self
                    .state
                    .navigation_history
                    .iter()
                    .rev()
                    .find(|record| record.tab_id == closed.closed_tab_id)
                    .and_then(|record| url::Url::parse(&record.url).ok())
                    .and_then(|url| url.host_str().map(str::to_owned));
                Ok(serde_json::json!({
                    "sessionId": session_id,
                    "closed": true,
                    "closedTabId": closed.closed_tab_id,
                    "closedTabHost": closed_tab_host,
                    "currentTabId": closed.current_tab_id,
                }))
            }
            "browser_session_focus" => {
                let browser_id = required_string(command, "browserId")?;
                let focused =
                    self.focus_browser(browser_id, optional_string(command, "targetId"), now_ms)?;
                Ok(serde_json::json!({
                    "browserId": focused.browser_id,
                    "tabId": focused.tab_id,
                    "targetId": focused.target_id,
                    "focused": true,
                    "maximized": true,
                }))
            }
            "browser_session_reap" => {
                let reaped = self.reap(now_ms)?;
                Ok(serde_json::json!({
                    "expiredSessionIds": reaped.expired_session_ids,
                    "expiredTabIds": reaped.expired_tab_ids,
                    "quotaEvictedSessionIds": reaped.quota_evicted_session_ids,
                    "closedBrowserIds": reaped.closed_browser_ids,
                    "deletedDisposableProfileIds": reaped.deleted_disposable_profile_ids,
                }))
            }
            "browser_session_status" => serde_json::to_value(self.state())
                .map_err(|error| format!("browser_session_status_serialize_failed:{error}")),
            _ => Err(format!("browser_session_action_unsupported:{action}")),
        }
    }

    /// Start a new ordinary command from current durable state. This is not an
    /// effect retry: keep the adapter and all of its original-operation journals.
    /// Unpublished local state or launch/retirement work cannot be discarded.
    fn refresh_before_ordinary_command(&mut self) -> Result<(), String> {
        let (current, catalog) = self.persistence.load_owner_snapshot()?;
        if current == self.persisted_state {
            self.catalog = catalog;
            return Ok(());
        }
        if self.state != self.persisted_state
            || self.effects.pending_launch_intent().is_some()
            || !self.effects.pending_idle_retirement_ids().is_empty()
        {
            return Err("browser_session_publication_conflict".into());
        }
        current.retention_policy.validate()?;
        self.catalog = catalog;
        self.state = current.clone();
        self.persisted_state = current;
        Ok(())
    }

    fn attached_stale_guard(&self) -> Result<Option<&'static str>, String> {
        if self.state != self.persisted_state {
            Ok(Some("divergence"))
        } else if self.effects.pending_launch_intent().is_some() {
            Ok(Some("pending_launch"))
        } else if !self.effects.pending_idle_retirement_ids().is_empty() {
            Ok(Some("idle_retirement"))
        } else if self.persistence.load_session_state()? != self.persisted_state {
            Ok(Some("divergence"))
        } else {
            Ok(None)
        }
    }

    fn refresh_before_window_new(&mut self) -> Result<(), String> {
        self.refresh_before_ordinary_command().map_err(|error| {
            if error == "browser_session_publication_conflict" {
                window_new_stale_error(
                    self.attached_stale_guard()
                        .ok()
                        .flatten()
                        .unwrap_or("divergence"),
                )
            } else {
                error
            }
        })
    }

    fn manager(&mut self) -> Result<BrowserSessionManager<'_, E>, String> {
        if self.persistence.load_session_state()? != self.persisted_state {
            return Err("browser_session_publication_conflict".into());
        }
        self.effects.begin_operation(&self.persisted_state)?;
        Ok(BrowserSessionManager::new(
            &mut self.state,
            &self.catalog,
            &mut self.effects,
            self.manager_config.clone(),
        ))
    }

    fn require_chromiumq_attachment(&mut self, session_id: &str) -> Result<(), String> {
        let Some(session) =
            self.state.sessions.get(session_id).filter(|session| {
                session.profile_id == super::remote_view::open::chromiumq::PROFILE
            })
        else {
            return Ok(());
        };
        let browser_id = session.browser_id.clone();
        let _ = self.manager()?;
        let browser = self
            .state
            .browsers
            .get(&browser_id)
            .ok_or(CHROMIUMQ_ATTACHMENT_UNRESOLVED)?;
        if self.effects.browser_is_live(browser) == Ok(true) {
            return Ok(());
        }
        Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into())
    }

    /// Attach a live recorded browser during drain, but admit any physical
    /// recovery through the same upgrade authority as an explicit launch.
    fn recover_browser_for_command(
        &mut self,
        browser_id: &str,
        command: &serde_json::Value,
    ) -> Result<(), String> {
        // Use the same publication and operation fence as manager recovery.
        let _ = self.manager()?;
        let browser = self
            .state
            .browsers
            .get(browser_id)
            .ok_or("browser_session_browser_missing")?
            .clone();
        let live = self.effects.browser_is_live(&browser);
        if live == Ok(true) {
            return Ok(());
        }
        if browser.active_session_ids.iter().any(|id| {
            self.state
                .sessions
                .get(id)
                .is_some_and(|task| task.restricted_instance.is_some())
        }) {
            return Err("restricted_headless_unavailable".into());
        }
        if browser.profile_id == super::remote_view::open::chromiumq::PROFILE {
            return Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into());
        }
        live?;
        require_managed_runtime_admission("launch", command)?;
        self.manager()?.recover_retained_browser(browser_id)?;
        self.commit_state()
    }

    fn compact_navigation_history(&mut self) -> Result<(), String> {
        self.state
            .compact_navigation_history(self.exact_url_history_maximum_bytes)?;
        Ok(())
    }

    fn commit_state(&mut self) -> Result<(), String> {
        super::remote_view::open::chromiumq::recovery::preserve_attachment_after_tab_change(
            &self.persisted_state,
            &mut self.state,
        );
        let intent = self.effects.pending_launch_intent();
        let retirement_ids = self.effects.pending_idle_retirement_ids();
        self.persistence.publish_session_effects(
            &self.persisted_state,
            &self.state,
            intent.as_ref(),
            &retirement_ids,
            &self.effects.pending_browser_activity_ids(),
        )?;
        // Publication may move completed history into the same durable archive.
        // Adopt its exact active projection so the next CAS sees the same state.
        self.state = self.persistence.load_session_state()?;
        self.persisted_state = self.state.clone();
        self.effects.acknowledge_launch_publication();
        self.effects
            .finish_idle_retirement_publication(&retirement_ids)?;
        if intent.is_some() {
            super::browser_session_remote_view::request_pool_maintenance();
        }
        Ok(())
    }

    /// Register an explicitly selected profile path using the same identity
    /// checks for ordinary commands and remote-view opens.
    fn register_explicit_profile(&mut self, command: &serde_json::Value) -> Result<(), String> {
        if let (Some(id), Some(path)) = (
            optional_string(command, "runtimeProfile"),
            optional_string(command, "profile"),
        ) {
            if let Some(selector) = command.get("profileId") {
                let selector = selector
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .ok_or("browser_session_profile_selector_invalid")?;
                if selector != id {
                    return Err("browser_session_profile_selector_conflict".into());
                }
            }
            let path = Path::new(path);
            if !path.is_absolute() || !path.is_dir() {
                return Err("browser_session_explicit_profile_path_invalid".into());
            }
            let path = path
                .canonicalize()
                .map_err(|_| "browser_session_explicit_profile_path_invalid")?;
            let path = path.to_string_lossy().into_owned();
            if let Some(existing) = self.catalog.profiles.get(id) {
                if existing.user_data_dir != path {
                    return Err("browser_session_profile_selector_conflict".into());
                }
            } else {
                require_managed_runtime_admission("launch", command)?;
                if self
                    .catalog
                    .profiles
                    .values()
                    .any(|profile| profile.user_data_dir == path)
                {
                    return Err("browser_session_profile_selector_conflict".into());
                }
                let original_catalog = self.catalog.clone();
                self.catalog.profiles.insert(
                    id.into(),
                    agent_browser_service_model::BrowserProfileCatalogEntry {
                        id: id.into(),
                        name: id.into(),
                        user_data_dir: path,
                        kind: agent_browser_service_model::BrowserProfileKind::Named,
                    },
                );
                self.persistence
                    .publish_profile_catalog(&original_catalog, &self.catalog)?;
            }
        }
        Ok(())
    }

    fn open_request_from_command(
        &mut self,
        command: &serde_json::Value,
        activity_at_ms: u64,
    ) -> Result<OpenBrowserSessionResult, String> {
        self.register_explicit_profile(command)?;
        let session_name = required_string(command, "sessionName")?;
        let request = if let Some(profile_id) = optional_string(command, "profileId") {
            OpenBrowserSession::exact_profile(session_name, profile_id, activity_at_ms)
        } else {
            OpenBrowserSession::disposable(
                session_name,
                optional_string(command, "disposablePolicyId")
                    .unwrap_or(DEFAULT_DISPOSABLE_POLICY_ID),
                activity_at_ms,
            )
        };
        let opened = self.open(request)?;
        self.apply_leave_open_choice(&opened.session_id, command)?;
        Ok(opened)
    }

    /// Retain managed task identity and physical occupancy rather than claiming
    /// that an externally consumed browser's profile became available.
    fn apply_leave_open_choice(
        &mut self,
        session_id: &str,
        command: &serde_json::Value,
    ) -> Result<(), String> {
        match command.get("leaveOpen") {
            Some(serde_json::Value::Bool(true)) => {
                self.manager()?.preserve_session(session_id)?;
                self.commit_state()?;
            }
            Some(serde_json::Value::Bool(false)) => {
                self.manager()?;
                self.state.leave_open_session_ids.remove(session_id);
                self.commit_state()?;
            }
            Some(_) => return Err("browser_session_leave_open_invalid".into()),
            None => {}
        }
        Ok(())
    }

    fn session_id_from_command(&self, command: &serde_json::Value) -> Result<String, String> {
        if let Some(session_id) = optional_string(command, "sessionId") {
            return Ok(session_id.to_string());
        }
        let session_name = required_string(command, "sessionName")?;
        let profile_id = optional_string(command, "profileId");
        let matching_ids: Vec<&str> = self
            .state
            .sessions
            .values()
            .filter(|session| {
                session.name == session_name
                    && profile_id.is_none_or(|profile_id| session.profile_id == profile_id)
            })
            .map(|session| session.id.as_str())
            .collect();
        match matching_ids.as_slice() {
            [session_id] => Ok((*session_id).to_string()),
            [] => Err(format!("browser_session_not_found_by_name:{session_name}")),
            _ => Err(format!("browser_session_name_ambiguous:{session_name}")),
        }
    }
}

impl<P, E> BrowserSessionHost<P, E>
where
    P: BrowserSessionPersistence,
    E: BrowserSessionEffects + ManagedBrowserCommandEffects,
{
    fn execute_remote_view_managed_launch(
        &mut self,
        name: &str,
        command: &serde_json::Value,
        fresh: bool,
    ) -> Result<Option<serde_json::Value>, String> {
        // Ordinary navigation resumes retained targets. The chromiumQ open
        // decision starts a new owner through the fresh manager path.
        if let Some(profile) = optional_string(command, "runtimeProfile").filter(|_| !fresh) {
            let retained: Vec<String> = self
                .state
                .browsers
                .values()
                .filter(|browser| browser.profile_id == profile)
                .map(|browser| browser.id.clone())
                .collect();
            for browser_id in retained {
                self.manager()?.recover_retained_browser(&browser_id)?;
                self.commit_state()?;
            }
        }
        self.execute_managed_command_inner(name, command, None, fresh)
    }

    /// Recreate only an automatically expired addressed task. Freeze the request
    /// before effects and use the ordinary no-replay tab creation protocol.
    fn recreate_expired_handoff(
        &mut self,
        handoff_id: &str,
        now_ms: u64,
        command: &serde_json::Value,
    ) -> Result<(), String> {
        if agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff_id)
            .is_ok()
        {
            return Ok(());
        }
        let intent = agent_browser_service_model::remote_view_handoff_resume_intent(
            &self.state,
            handoff_id,
            now_ms,
        )?;
        require_managed_runtime_admission("launch", command)?;
        require_managed_runtime_admission("tab_new", command)?;
        let mut link = self
            .state
            .remote_view_tab_handoffs
            .get(handoff_id)
            .ok_or("remote_view_tab_handoff_missing")?
            .clone();
        if link.recreation.is_none() {
            link.resume = Some(intent.clone());
            link.recreation = Some(
                agent_browser_service_model::RemoteViewTabHandoffRecreation {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    requested_at_ms: now_ms,
                },
            );
            self.state
                .remote_view_tab_handoffs
                .insert(handoff_id.to_owned(), link.clone());
            self.commit_state()?;
        }
        let pending = link
            .recreation
            .ok_or("remote_view_handoff_recreation_missing")?;
        let mut request = serde_json::json!({
            "id":pending.request_id, "tabRequestId":pending.request_id,
            "action":"tab_new", "activityAtMs":pending.requested_at_ms,
            "resumeHandoffId":handoff_id,
        });
        if self.catalog.profiles.contains_key(&intent.profile_id)
            || self
                .state
                .disposable_profiles
                .contains_key(&intent.profile_id)
        {
            request["profileId"] = serde_json::json!(intent.profile_id);
        } else if let Some(policy) = intent.disposable_policy_id {
            request["disposablePolicyId"] = serde_json::json!(policy);
        } else {
            return Err("remote_view_handoff_resume_profile_unavailable".into());
        }
        if let Some(url) = intent.url {
            request["url"] = serde_json::json!(url);
        }
        let response = self.execute_managed_tab_new(&intent.session_name, &request)?;
        if response["success"] != true {
            return Err("remote_view_handoff_recreation_navigation_failed".into());
        }
        Ok(())
    }

    /// Admit ordinary requests through the configured Remote View owner, or
    /// route to an existing managed session. Only unconfigured, unowned lanes
    /// return None for legacy routing. Retained idle browsers recover through
    /// the existing fenced owner before refreshing or executing a tab command.
    /// Explicit humanHandoff commands prepare a configured pending tab hold;
    /// AGENT_BROWSER_PENDING_HUMAN_RETENTION_MS supplies the default maximum.
    /// Prepare a durable native handoff for an existing task without a URL,
    /// navigation, new task admission, or replacement of original provenance.
    fn prepare_existing_task_handoff(
        &mut self,
        name: &str,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let now_ms = current_unix_ms();
        let mut focus = command.clone();
        focus["action"] = serde_json::json!("view_focus");
        focus["operatorFocus"] = serde_json::json!(true);
        use super::service_store::{LockedServiceStateRepository, ServiceStateRepository};
        super::stream::verify_operator_focus(
            &LockedServiceStateRepository::default_json()?.load_snapshot()?,
            &focus,
        )?;
        let browser_id = required_string(command, "browserId")?;
        let target_id = required_string(command, "targetId")?;
        let tab = self
            .state
            .tabs
            .values()
            .find(|tab| tab.browser_id == browser_id && tab.target_id == target_id)
            .ok_or("operator_focus_target_missing")?
            .clone();
        let session = self
            .state
            .sessions
            .get(&tab.session_id)
            .ok_or("operator_focus_session_missing")?
            .clone();
        if session.name != name {
            return Err("operator_focus_binding_changed".into());
        }
        validate_handoff_ttl(command, now_ms, &self.state.retention_policy)?;
        let ttl = pending_human_retention(command)?;
        let id = self
            .state
            .remote_view_tab_handoffs
            .values()
            .find(|link| {
                link.session_id == session.id
                    && link.tab_id == tab.id
                    && link.check_link_at(now_ms).is_ok()
            })
            .map(|link| link.id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut link = agent_browser_service_model::retain_remote_view_tab_handoff_at(
            &mut self.state,
            &id,
            &session.id,
            &tab.id,
            now_ms,
        )?;
        if let Some(ttl) = command
            .get("handoffTtlMs")
            .and_then(serde_json::Value::as_u64)
        {
            link.extend_link_retention(now_ms, ttl)?;
            self.state
                .remote_view_tab_handoffs
                .insert(id.clone(), link.clone());
        }
        self.commit_state()?;
        let unused = self
            .state
            .tab_metadata
            .get(&tab.id)
            .is_none_or(|metadata| metadata.first_human_use_at_ms.is_none());
        if unused && !self.state.pending_human_tabs.contains_key(&tab.id) {
            if let Some(ttl) = ttl {
                self.handle_command_result(&serde_json::json!({"action":"service_remote_view_handoff_resolve",
                    "handoffId":id,"handoffOperation":"prepare_human","pendingHumanRetentionMs":ttl,"activityAtMs":now_ms}))?;
            }
        }
        self.prepare_native_handoff_observation(&id, now_ms)?;
        let selected = self.execute_operator_focus(&focus)?;
        if selected["success"] != true {
            return Ok(selected);
        }
        Ok(serde_json::json!({"id":command["id"],"success":true,
            "data":{"handoffPrepared":true,"tabNavigation":false},
            "browserSession":{"browserId":browser_id,"profileId":session.profile_id,
                "sessionId":session.id,"sessionName":session.name,"tabId":tab.id,"targetId":tab.target_id,
                "handoffId":id,"handoffUrl":format!("/remote-view/{id}"),
                "handoffCreatedAtMs":link.created_at_ms,"handoffExpiresAtMs":link.expires_at_ms},
            "presentationState":"native_desktop","operatorVisible":{"state":"ready","proofScope":"owned_browser_window"}}))
    }

    /// Keep signed operator focus separate from agent child custody. The runtime
    /// rechecks the proof under the desktop effect fence before any tab switch.
    pub(crate) fn execute_operator_focus(
        &mut self,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        if command["action"] != "view_focus" || command["operatorFocus"] != true {
            return Err("operator_focus_action_mismatch".into());
        }
        let browser_id = required_string(command, "browserId")?;
        let target_id = required_string(command, "targetId")?;
        let name = required_string(command, "sessionName")?;
        let browser = self
            .state
            .browsers
            .get(browser_id)
            .ok_or("operator_focus_browser_missing")?
            .clone();
        let mut matching = self
            .state
            .tabs
            .values()
            .filter(|tab| tab.browser_id == browser_id && tab.target_id == target_id);
        let tab = matching
            .next()
            .ok_or("operator_focus_target_missing")?
            .clone();
        if matching.next().is_some() {
            return Err("operator_focus_target_ambiguous".into());
        }
        let session = self
            .state
            .sessions
            .get(&tab.session_id)
            .ok_or("operator_focus_session_missing")?
            .clone();
        if session.name != name
            || session.browser_id != browser.id
            || self.persistence.load_session_state()? != self.persisted_state
        {
            return Err("operator_focus_binding_changed".into());
        }
        self.effects.begin_operation(&self.persisted_state)?;
        // Restart keeps the owned process but drops its in-memory CDP manager.
        // Reattach by exact recorded identity without launching a replacement.
        if !self.effects.browser_is_live(&browser)? {
            return Err("operator_focus_browser_unavailable".into());
        }
        let response =
            self.effects
                .execute_command(&browser, &tab, &session.id, &session.name, command)?;
        if !self.effects.pending_browser_activity_ids().is_empty() {
            self.commit_state()?;
        }
        Ok(response)
    }

    fn remember_tab_list(
        &mut self,
        session_id: &str,
        browser: &ManagedBrowserInstance,
        response: &serde_json::Value,
    ) {
        if response["success"] != true {
            return;
        }
        let Some(rows) = response["data"]["tabs"].as_array() else {
            return;
        };
        let targets_by_index = rows
            .iter()
            .filter_map(|row| Some((row["index"].as_u64()?, row["targetId"].as_str()?.to_owned())))
            .collect();
        self.listed_tabs
            .retain(|id, _| self.state.sessions.contains_key(id));
        self.listed_tabs.insert(
            session_id.to_owned(),
            ListedTabs {
                browser_id: browser.id.clone(),
                pid: browser.pid,
                cdp_endpoint: browser.cdp_endpoint.clone(),
                targets_by_index,
            },
        );
    }

    fn register_window_target(
        &mut self,
        session_id: &str,
        browser_id: &str,
        target_id: &str,
    ) -> Result<(), String> {
        if self.state.tabs.contains_key(target_id)
            || self
                .state
                .tabs
                .values()
                .any(|tab| tab.target_id == target_id)
        {
            return Err("browser_session_window_target_already_attributed".into());
        }
        let now = current_unix_ms();
        self.state.tabs.insert(
            target_id.to_owned(),
            ManagedBrowserTab {
                id: target_id.to_owned(),
                target_id: target_id.to_owned(),
                browser_id: browser_id.to_owned(),
                session_id: session_id.to_owned(),
                created_at_ms: now,
                last_activity_at_ms: now,
            },
        );
        self.commit_state()
    }

    fn execute_exact_tab_close(
        &mut self,
        session_name: &str,
        command: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, String> {
        use serde_json::json;

        let profile = optional_string(command, "profileId")
            .or_else(|| optional_string(command, "runtimeProfile"));
        let mut sessions = self.state.sessions.values().filter(|session| {
            session.name == session_name && profile.is_none_or(|id| id == session.profile_id)
        });
        let Some(session) = sessions.next().cloned() else {
            return if command.get("sessionName").is_some() {
                Err("tab_close_unowned: managed session is unavailable".into())
            } else {
                Ok(None)
            };
        };
        if sessions.next().is_some() || session.expires_at_ms <= current_unix_ms() {
            return Err("tab_close_unowned: managed session is ambiguous or expired".into());
        }
        if [
            ("sessionName", session_name),
            ("sessionId", session.id.as_str()),
            ("browserId", session.browser_id.as_str()),
            ("profileId", session.profile_id.as_str()),
            ("runtimeProfile", session.profile_id.as_str()),
        ]
        .into_iter()
        .any(|(field, expected)| {
            command
                .get(field)
                .is_some_and(|value| value.as_str() != Some(expected))
        }) {
            return Err("tab_close_unowned: managed session or profile binding changed".into());
        }
        if let Some(path) = command.get("profile") {
            let profile = self.catalog.profiles.get(&session.profile_id).or_else(|| {
                self.state
                    .disposable_profiles
                    .get(&session.profile_id)
                    .map(|value| &value.profile)
            });
            if profile.is_none_or(|profile| path.as_str() != Some(profile.user_data_dir.as_str())) {
                return Err("tab_close_unowned: managed profile path differs".into());
            }
        }
        let browser = self
            .state
            .browsers
            .get(&session.browser_id)
            .filter(|browser| {
                browser.active_session_ids.contains(&session.id)
                    && !self.state.idle_closed_browsers.contains_key(&browser.id)
            })
            .cloned()
            .ok_or("tab_close_unowned: managed browser is unavailable")?;
        if self.attached_stale_guard()?.is_some() {
            return Err("tab_close_unowned: managed ownership may be stale".into());
        }
        let listed = self.listed_tabs.get(&session.id).filter(|list| {
            list.browser_id == browser.id
                && list.pid == browser.pid
                && list.cdp_endpoint == browser.cdp_endpoint
        });
        let target = match (command.get("index"), command.get("targetId")) {
            (Some(index), None) => {
                let index = index
                    .as_u64()
                    .ok_or("tab_close_argument_invalid: invalid index")?;
                listed.and_then(|list| list.targets_by_index.get(&index))
                    .map(String::as_str)
                    .ok_or("tab_close_argument_invalid: index is absent from the last tab list in this session")?
            }
            (None, Some(target)) => target
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .ok_or("tab_close_argument_invalid: invalid target ID")?,
            _ => return Err("tab_close_argument_invalid: supply one selector".into()),
        };
        if command
            .get("tabId")
            .is_some_and(|value| value != &json!(format!("target:{target}")))
        {
            return Err(
                "tab_close_selector_conflict: explicit selectors name different targets".into(),
            );
        }
        let mut target_records = self
            .state
            .tabs
            .values()
            .filter(|tab| tab.target_id == target);
        let recorded = target_records.next().cloned();
        if target_records.next().is_some()
            || recorded
                .as_ref()
                .is_some_and(|tab| tab.session_id != session.id || tab.browser_id != browser.id)
        {
            return Err("tab_close_unowned: target belongs to another session or browser".into());
        }
        let mut command = command.clone();
        command["targetId"] = json!(target);
        command["managedCloseUnrecordedAllowed"] = json!(false);
        let now = current_unix_ms();
        if let Some(tab) = recorded {
            let mut response = None;
            let closed = self.manager()?.close_exact_tab_preserving_browser_with(
                &session.id,
                &tab.id,
                now,
                |effects, browser, tab| {
                    let result = effects.execute_command(
                        browser,
                        tab,
                        &session.id,
                        session_name,
                        &command,
                    )?;
                    require_exact_close_receipt(&result, &tab.target_id)?;
                    response = Some(result);
                    Ok(())
                },
            )?;
            self.commit_state()?;
            let mut response =
                response.ok_or("tab_close_effect_uncertain: missing close response")?;
            response["data"]["closedTabId"] = json!(closed.closed_tab_id);
            response["data"]["currentTabId"] = json!(closed.current_tab_id);
            return Ok(Some(response));
        }
        let was_listed =
            listed.is_some_and(|list| list.targets_by_index.values().any(|id| id == target));
        // The worker distinguishes an unknown target from a visible target
        // without ownership. This flag is set by the host, never the caller.
        command["managedCloseUnrecordedAllowed"] = json!(
            was_listed
                && command["sessionName"] == session_name
                && session.profile_id == super::remote_view::open::chromiumq::PROFILE
                && browser.active_session_ids.as_slice() == [session.id.as_str()]
        );
        let target = ManagedBrowserTab {
            id: String::new(),
            target_id: target.to_owned(),
            browser_id: browser.id.clone(),
            session_id: session.id.clone(),
            created_at_ms: now,
            last_activity_at_ms: now,
        };
        self.effects.begin_operation(&self.persisted_state)?;
        let mut response =
            self.effects
                .execute_command(&browser, &target, &session.id, session_name, &command)?;
        require_exact_close_receipt(&response, &target.target_id)?;
        response["data"]["attribution"] = json!("unrecorded");
        eprintln!("tab_close attribution=unrecorded");
        Ok(Some(response))
    }

    fn execute_attached_command(
        &mut self,
        name: &str,
        lane_owner_browser: Option<&str>,
        mut command: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        use serde_json::{json, Value};

        let window_new = command["action"] == "window_new";
        let stale_error = |guard| {
            if window_new {
                window_new_stale_error(guard)
            } else {
                "no_launch_browser_stale".into()
            }
        };
        if let Some(guard) = self.attached_stale_guard()? {
            return Err(stale_error(guard));
        }
        let state = &self.persisted_state;
        let mut sessions = state
            .sessions
            .values()
            .filter(|session| session.name == name);
        let session = sessions.next().ok_or("no_launch_browser_unavailable")?;
        if sessions.next().is_some() {
            return Err(stale_error("duplicate_name"));
        }
        if session.expires_at_ms <= current_unix_ms() {
            return Err(stale_error("expired"));
        }
        let browser = state
            .browsers
            .get(&session.browser_id)
            .filter(|browser| {
                browser.profile_id == session.profile_id
                    && browser.active_session_ids.contains(&session.id)
                    && !state.idle_closed_browsers.contains_key(&browser.id)
            })
            .ok_or("no_launch_browser_unavailable")?;
        if lane_owner_browser.is_some_and(|id| id != browser.id) {
            return Err("no_launch_admission_unavailable".into());
        }
        let tab = if command["action"] == "viewport_release" {
            let target = command["targetId"]
                .as_str()
                .ok_or("viewport_release_target_required")?;
            let mut tabs = state.tabs.values().filter(|tab| {
                tab.target_id == target
                    && tab.browser_id == browser.id
                    && tab.session_id == session.id
            });
            let tab = tabs.next().ok_or("viewport_release_target_not_owned")?;
            if tabs.next().is_some() {
                return Err("viewport_release_target_ambiguous".into());
            }
            tab
        } else {
            session
                .current_tab_id
                .as_ref()
                .and_then(|id| state.tabs.get(id))
                .filter(|tab| tab.browser_id == browser.id && tab.session_id == session.id)
                .ok_or("no_launch_target_absent")?
        };

        let profile = self
            .catalog
            .profiles
            .get(&session.profile_id)
            .or_else(|| {
                state
                    .disposable_profiles
                    .get(&session.profile_id)
                    .map(|allocation| &allocation.profile)
            })
            .ok_or("no_launch_admission_unavailable")?;
        let target_selector = format!("target:{}", tab.target_id);
        let pin = |request: &mut Value| -> Result<(), String> {
            for (field, expected) in [
                ("browserId", browser.id.as_str()),
                ("sessionId", session.id.as_str()),
                ("profileId", session.profile_id.as_str()),
                ("runtimeProfile", session.profile_id.as_str()),
                ("profile", profile.user_data_dir.as_str()),
                ("targetId", tab.target_id.as_str()),
                ("tabId", target_selector.as_str()),
            ] {
                if [request.get(field), request["params"].get(field)]
                    .into_iter()
                    .flatten()
                    .any(|value| !value.is_null() && value.as_str() != Some(expected))
                {
                    return Err("no_launch_target_absent".into());
                }
            }
            if request
                .get("sessionName")
                .filter(|value| !value.is_null())
                .is_some_and(|value| {
                    value.as_str() != Some(name) && value.as_str() != Some(session.id.as_str())
                })
            {
                return Err("no_launch_target_absent".into());
            }
            if let Some(handle) = request.get("serviceTabHandle") {
                if handle["browserId"] != browser.id
                    || handle["sessionName"] != session.id
                    || handle["tabId"] != tab.id
                    || handle["targetId"] != tab.target_id
                {
                    return Err("no_launch_target_absent".into());
                }
            }
            request["targetId"] = json!(tab.target_id);
            Ok(())
        };
        pin(&mut command)?;
        if command["action"] == "dependent_batch" {
            for step in command["commands"]
                .as_array_mut()
                .ok_or("no_launch_action_refused")?
            {
                pin(step)?;
            }
        }

        self.effects.begin_operation(state)?;
        let response = self
            .effects
            .execute_command(browser, tab, &session.id, name, &command)?;
        let session_id = session.id.clone();
        let browser = browser.clone();
        if window_new
            && response["success"] == true
            && response["data"]["confirmation_required"] != true
        {
            let target_id = required_string(&response["data"], "targetId")?;
            self.register_window_target(&session_id, &browser.id, target_id)?;
        }
        if command["action"] == "tab_list" {
            self.remember_tab_list(&session_id, &browser, &response);
        }
        if !self.effects.pending_browser_activity_ids().is_empty() {
            self.commit_state()?;
        }
        Ok(response)
    }

    pub(crate) fn execute_managed_command(
        &mut self,
        session_name: &str,
        command: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>, String> {
        self.execute_managed_command_inner(session_name, command, None, false)
    }

    fn execute_managed_command_inner(
        &mut self,
        session_name: &str,
        command: &serde_json::Value,
        exact_executable: Option<&str>,
        fresh: bool,
    ) -> Result<Option<serde_json::Value>, String> {
        self.refresh_before_ordinary_command()?;
        if exact_executable.is_some()
            && (self
                .state
                .sessions
                .values()
                .any(|session| session.name == session_name)
                || self
                    .state
                    .disposable_profiles
                    .values()
                    .any(|profile| profile.session_name == session_name))
        {
            return Err("native_browser_session_not_fresh".into());
        }
        let pending_human_ttl = pending_human_retention(command)?;
        if command
            .get("leaveOpen")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err("browser_session_leave_open_invalid".into());
        }
        validate_handoff_ttl(
            command,
            command
                .get("activityAtMs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_else(current_unix_ms),
            &self.state.retention_policy,
        )?;
        require_managed_runtime_admission(command["action"].as_str().unwrap_or_default(), command)?;
        if is_native_exact_tab_close(command) {
            return self.execute_exact_tab_close(session_name, command);
        }
        self.register_explicit_profile(command)?;
        let automatic = self.effects.admits_ordinary_sessions();
        // Existing managed tasks need the same owned, replayable tab operation
        // even when this host has no ordinary presentation provider configured.
        let existing_task = self
            .state
            .sessions
            .values()
            .any(|task| task.name == session_name);
        // Last-task closure must not turn a retained creation replay into a
        // fresh fallback launch. The existing validator owns identity conflicts,
        // uncertain outcomes and closed-target rejection.
        let retained_tab_request = command
            .get("tabRequestId")
            .or_else(|| command.get("id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|id| self.state.managed_tab_requests.contains_key(id));
        if (automatic || existing_task || retained_tab_request) && command["action"] == "tab_new" {
            return self
                .execute_managed_tab_new(session_name, command)
                .map(Some);
        }
        if automatic
            && command.get("action").and_then(serde_json::Value::as_str) == Some("navigate")
        {
            required_string(command, "url")?;
        }
        let requested_profile = if automatic {
            self.ordinary_profile_selector(command)?
        } else {
            optional_string(command, "profileId")
                .or_else(|| optional_string(command, "runtimeProfile"))
                .map(str::to_string)
        };
        let profile_id = requested_profile.as_deref();
        if chromiumq_name_registered(&self.state, session_name)
            && profile_id.is_some_and(|id| id != super::remote_view::open::chromiumq::PROFILE)
        {
            return Err(CHROMIUMQ_ATTACHMENT_UNRESOLVED.into());
        }
        let now_ms = command
            .get("activityAtMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(current_unix_ms);
        let matching_ids = self
            .state
            .sessions
            .values()
            .filter(|session| {
                !fresh
                    && session.name == session_name
                    && profile_id.is_none_or(|profile_id| session.profile_id == profile_id)
            })
            .map(|session| session.id.clone())
            .collect::<Vec<_>>();
        let session_id = match matching_ids.as_slice() {
            [] if automatic => {
                require_managed_runtime_admission("launch", command)?;
                if let Some(pending) = self.pending_tab_requests(session_name, profile_id).first() {
                    return Err(tab_creation_pending(pending));
                }
                let request = match profile_id {
                    Some(profile_id) if self.state.disposable_profiles.contains_key(profile_id) => {
                        OpenBrowserSession::existing_disposable(session_name, profile_id, now_ms)
                    }
                    Some(profile_id) => {
                        OpenBrowserSession::exact_profile(session_name, profile_id, now_ms)
                    }
                    None => OpenBrowserSession::disposable(
                        session_name,
                        optional_string(command, "disposablePolicyId")
                            .unwrap_or(DEFAULT_DISPOSABLE_POLICY_ID),
                        now_ms,
                    ),
                };
                self.open_with_build(request, exact_executable, fresh)?
                    .session_id
            }
            [] => return Ok(None),
            [session_id] => session_id.clone(),
            _ => return Err(format!("browser_session_name_ambiguous:{session_name}")),
        };
        let browser_id = self
            .state
            .sessions
            .get(&session_id)
            .ok_or_else(|| format!("browser_session_not_found:{session_id}"))?
            .browser_id
            .clone();
        self.recover_browser_for_command(&browser_id, command)?;
        if self.state.sessions[&session_id].current_tab_id.is_none() {
            require_managed_runtime_admission("tab_new", command)?;
        }
        self.apply_leave_open_choice(&session_id, command)?;
        let tab = self.tab_for_navigation(&session_id, now_ms)?;
        let session = self
            .state
            .sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| format!("browser_session_not_found:{session_id}"))?;
        let browser = self
            .state
            .browsers
            .get(&session.browser_id)
            .cloned()
            .ok_or_else(|| "browser_session_browser_missing".to_string())?;
        let tab = self
            .state
            .tabs
            .get(&tab.tab_id)
            .cloned()
            .ok_or_else(|| "browser_session_current_tab_missing".to_string())?;
        // Capture original context once; later polling and navigation do not
        // replace provenance with the inspecting client's descriptive labels.
        if !self.state.tab_metadata.contains_key(&tab.id) {
            let metadata = capture_browser_task_metadata(command, &tab);
            self.state.tab_metadata.insert(tab.id.clone(), metadata);
            self.commit_state()?;
        }
        // Retain the logical target before returning an identity to a client.
        // Provider route issuance and the operator URL are separate joins.
        let handoff = if automatic
            && session.restricted_instance.is_none()
            && command.get("resumeHandoffId").is_none()
        {
            let id = self
                .state
                .remote_view_tab_handoffs
                .values()
                .find(|record| {
                    record.session_id == session.id
                        && record.tab_id == tab.id
                        && record.check_link_at(now_ms).is_ok()
                })
                .map(|record| record.id.clone())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let mut record = agent_browser_service_model::retain_remote_view_tab_handoff_at(
                &mut self.state,
                &id,
                &session.id,
                &tab.id,
                now_ms,
            )?;
            let ttl = match command.get("handoffTtlMs") {
                Some(value) => Some(
                    value
                        .as_u64()
                        .filter(|ttl| *ttl > 0)
                        .ok_or("remote_view_handoff_ttl_invalid")?,
                ),
                None if self
                    .state
                    .disposable_profiles
                    .contains_key(&session.profile_id) =>
                {
                    self.state.retention_policy.disposable_handoff_ttl_ms
                }
                None => self.state.retention_policy.durable_handoff_ttl_ms,
            };
            record.initialize_profile_retention(now_ms, ttl)?;
            record.resume = Some(
                agent_browser_service_model::RemoteViewTabHandoffResumeIntent {
                    tab_lifetime: self.state.tab_lifetimes.get(&tab.id).cloned(),
                    task_metadata: self.state.tab_metadata.get(&tab.id).cloned(),
                    session_name: session.name.clone(),
                    profile_id: session.profile_id.clone(),
                    disposable_policy_id: self
                        .state
                        .disposable_profiles
                        .get(&session.profile_id)
                        .map(|allocation| allocation.policy_id.clone()),
                    url: record.resume.as_ref().and_then(|intent| intent.url.clone()),
                },
            );
            self.state
                .remote_view_tab_handoffs
                .insert(record.id.clone(), record.clone());
            if self.state != self.persisted_state {
                self.commit_state()?;
            }
            Some(record)
        } else {
            None
        };
        self.effects.begin_operation(&self.persisted_state)?;
        let mut response =
            self.effects
                .execute_command(&browser, &tab, &session.id, &session.name, command)?;
        if command["action"] == "tab_list" {
            self.remember_tab_list(&session.id, &browser, &response);
        }
        if command["observeChildTabs"] == true {
            let observed = self.effects.execute_command(
                &browser,
                &tab,
                &session.id,
                &session.name,
                &serde_json::json!({"action":"__observe_owned_popup_targets"}),
            )?;
            let children = observed["children"]
                .as_array()
                .ok_or("browser_session_popup_observation_invalid")?
                .iter()
                .map(|child| {
                    Ok((
                        required_string(child, "targetId")?.to_owned(),
                        required_string(child, "openerId")?.to_owned(),
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            self.manager()?
                .observe_child_tabs(&session.id, &children, now_ms)?;
            if self.state != self.persisted_state {
                self.commit_state()?;
            }
        }
        if command.get("action").and_then(serde_json::Value::as_str) == Some("navigate")
            && response.get("success").and_then(serde_json::Value::as_bool) == Some(true)
        {
            if let Some(url) = optional_string(command, "url") {
                self.record_navigation(&session.id, url, now_ms)?;
            }
        }
        if response["success"] == true {
            if let Some(ttl) = pending_human_ttl {
                let id = &handoff
                    .as_ref()
                    .ok_or("remote_view_tab_handoff_missing")?
                    .id;
                // An uncertain registration retains its exact key and hold
                // until the owner reconciles it; replay must not discard intent.
                let registration_pending = self
                    .state
                    .pending_human_tabs
                    .get(&tab.id)
                    .is_some_and(|hold| hold.handoff_id == *id)
                    && self.state.remote_view_tab_handoffs[id]
                        .native_observation
                        .as_ref()
                        .is_some_and(|binding| binding.observation.is_none());
                if !registration_pending {
                    self.handle_command_result(&serde_json::json!({
                        "action":"service_remote_view_handoff_resolve", "handoffId":id,
                        "handoffOperation":"prepare_human", "pendingHumanRetentionMs":ttl,
                        "activityAtMs":now_ms,
                    }))?;
                }
                // Registration is continuity context, never evidence of use.
                // Prepare it while the authorized task owner produces the
                // handoff; the public locator remains a read-only projection.
                match self.prepare_native_handoff_observation(id, now_ms) {
                    Ok(_) => {}
                    Err(reason) if reason == "remote_view_native_observation_unsupported" => {}
                    Err(reason) => return Err(reason),
                }
            }
        }
        if let Some(object) = response.as_object_mut() {
            object.insert("browserSession".into(), serde_json::json!({
                "sessionId": session.id, "sessionName": session.name, "profileId": session.profile_id,
                "browserId": browser.id, "tabId": tab.id, "targetId": tab.target_id,
            }));
            if let Some(handoff) = handoff {
                if let Some(identity) = object.get_mut("browserSession") {
                    identity["handoffId"] = serde_json::json!(handoff.id);
                    identity["handoffCreatedAtMs"] = serde_json::json!(handoff.created_at_ms);
                    identity["handoffExpiresAtMs"] = serde_json::json!(handoff.expires_at_ms);
                    identity["handoffUrl"] =
                        serde_json::json!(format!("/remote-view/{}", handoff.id));
                }
            }
        }
        if !self.effects.pending_browser_activity_ids().is_empty() {
            self.commit_state()?;
        }
        Ok(Some(response))
    }

    fn pending_tab_requests(&self, session_name: &str, profile_id: Option<&str>) -> Vec<String> {
        self.state
            .managed_tab_requests
            .iter()
            .filter(|(id, request)| {
                request.response.is_none()
                    && !self.tab_request_abandoned(id)
                    && (request.session_name == session_name
                        || profile_id.is_some_and(|id| request.profile_id.as_deref() == Some(id)))
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn tab_request_abandoned(&self, id: &str) -> bool {
        self.state
            .managed_tab_reconciliation
            .get(id)
            .is_some_and(|record| record.abandonment.is_some())
    }

    fn tab_request_creation(&self, id: &str) -> Option<&ManagedTabCreation> {
        self.state
            .managed_tab_reconciliation
            .get(id)?
            .creation
            .as_ref()
    }

    fn reconcile_tab_overlaps(
        &mut self,
        session_name: &str,
        profile_id: Option<&str>,
    ) -> Result<(), String> {
        for pending in self.pending_tab_requests(session_name, profile_id) {
            if self.reconcile_pending_tab(&pending, current_unix_ms())? == "pending" {
                return Err(tab_creation_pending(&pending));
            }
        }
        Ok(())
    }

    fn commit_tab_request(&mut self) -> Result<(), String> {
        if let Err(error) = self.commit_state() {
            // An uncommitted outcome must never admit a subsequent attempt.
            self.state = self.persisted_state.clone();
            return Err(error);
        }
        Ok(())
    }

    fn reconcile_tab_command(
        &mut self,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let session_name = required_string(command, "sessionName")?;
        let ids = self.pending_tab_requests(session_name, None);
        let now_ms = current_unix_ms();
        let mut reports = Vec::new();
        let abandon_legacy = command.get("abandonLegacy").is_some();
        let abandon_unbound = command.get("abandonUnbound").is_some();
        if abandon_legacy || abandon_unbound {
            if abandon_legacy && abandon_unbound {
                return Err("browser_session_reconcile_actions_conflict".into());
            }
            if self.effects.pending_launch_intent().is_some()
                || !self.effects.pending_idle_retirement_ids().is_empty()
                || !self.effects.pending_browser_activity_ids().is_empty()
            {
                return Err("browser_session_reconcile_operation_pending".into());
            }
            let (id, reason) = if abandon_legacy {
                let digest = required_string(command, "abandonLegacy")?;
                let matches: Vec<_> = ids
                    .iter()
                    .filter(|id| {
                        let request = &self.state.managed_tab_requests[*id];
                        self.tab_request_creation(id).is_none() && request.command_digest == digest
                    })
                    .collect();
                let [id] = matches.as_slice() else {
                    return Err("browser_session_legacy_tab_request_not_unique".into());
                };
                (id.as_str(), "legacy_unverifiable")
            } else {
                let id = required_string(command, "abandonUnbound")?;
                let Some(creation) = self.tab_request_creation(id).filter(|creation| {
                    ids.iter().any(|pending| pending == id)
                        && creation.session_id.is_none()
                        && creation.browser.is_none()
                        && creation.target_id.is_none()
                        && !self.tab_request_is_handoff_recreation(id)
                }) else {
                    return Err("browser_session_tab_request_not_unbound".into());
                };
                if !tab_creation_expired(creation, now_ms) {
                    return Err(tab_creation_pending(id));
                }
                (id, "unbound_after_timeout")
            };
            #[cfg(unix)]
            let actor = format!("local-runtime-uid:{}", unsafe { libc::geteuid() });
            #[cfg(not(unix))]
            let actor = std::env::var("USERNAME")
                .map_err(|_| "browser_session_reconcile_actor_unavailable")?;
            self.abandon_tab_request(id, now_ms, actor, reason)?;
            reports.push(serde_json::json!({"requestId": id, "status": "abandoned"}));
        } else {
            for id in ids {
                let status = self.reconcile_pending_tab(&id, now_ms)?;
                let mut report = serde_json::json!({"requestId": id, "status": status});
                let request = &self.state.managed_tab_requests[&id];
                if self.tab_request_creation(&id).is_none() {
                    report["commandDigest"] = serde_json::json!(request.command_digest);
                } else if status == "adopted" {
                    report["readback"] = request.response.as_ref().unwrap()["data"].clone();
                }
                reports.push(report);
            }
        }
        Ok(serde_json::json!({"requests": reports}))
    }

    fn abandon_tab_request(
        &mut self,
        id: &str,
        now_ms: u64,
        actor: String,
        reason: &str,
    ) -> Result<(), String> {
        self.state
            .managed_tab_reconciliation
            .entry(id.to_owned())
            .or_default()
            .abandonment = Some(ManagedTabAbandonment {
            abandoned_at_ms: now_ms,
            actor,
            reason: reason.to_owned(),
        });
        self.commit_tab_request()
    }

    fn tab_request_is_handoff_recreation(&self, id: &str) -> bool {
        self.state.remote_view_tab_handoffs.values().any(|link| {
            link.recreation
                .as_ref()
                .is_some_and(|request| request.request_id == id)
        })
    }

    fn reconcile_missing_tab_browser(
        &mut self,
        id: &str,
        creation: &ManagedTabCreation,
        now_ms: u64,
    ) -> Result<&'static str, String> {
        let Some(browser) = &creation.browser else {
            return Ok("pending");
        };
        if !tab_creation_expired(creation, now_ms) {
            return Ok("pending");
        }
        let binding_gone = !self.state.browsers.contains_key(&browser.id)
            || creation
                .session_id
                .as_ref()
                .is_some_and(|session| !self.state.sessions.contains_key(session));
        if !binding_gone {
            // Browser-level retirement readback with no birth token requires
            // positive process absence. An unavailable browser connection or
            // PID observation cannot by itself authorize abandonment.
            let scope = agent_browser_service_model::BrowserIdleRetirementScope {
                browser: browser.clone(),
                process_identity: None,
                tabs: Vec::new(),
            };
            if self.effects.observe_idle_retirement_effect(&scope, None) != Ok(true) {
                return Ok("pending");
            }
        }
        self.abandon_tab_request(
            id,
            now_ms,
            "runtime".into(),
            "browser_replaced_after_timeout",
        )?;
        Ok("abandoned")
    }

    fn reconcile_pending_tab(&mut self, id: &str, now_ms: u64) -> Result<&'static str, String> {
        // Reconciliation of a tab alone cannot complete a handoff link.
        if self.tab_request_is_handoff_recreation(id) {
            return Ok("pending");
        }
        let request = &self.state.managed_tab_requests[id];
        let Some(creation) = self.tab_request_creation(id).cloned() else {
            return Ok("pending");
        };
        if creation
            .marker
            .strip_prefix(TAB_CREATION_MARKER_PREFIX)
            .is_none_or(|nonce| uuid::Uuid::parse_str(nonce).is_err())
        {
            return Ok("pending");
        }
        let Some(session) = creation
            .session_id
            .as_ref()
            .and_then(|id| self.state.sessions.get(id))
            .filter(|session| session.name == request.session_name)
            .cloned()
        else {
            return self.reconcile_missing_tab_browser(id, &creation, now_ms);
        };
        let Some(browser) = self
            .state
            .browsers
            .get(&session.browser_id)
            .filter(|current| {
                creation.browser.as_ref().is_some_and(|recorded| {
                    current.id == recorded.id
                        && current.pid == recorded.pid
                        && current.cdp_endpoint == recorded.cdp_endpoint
                        && current.profile_id == recorded.profile_id
                        && current.desktop == recorded.desktop
                })
            })
            .cloned()
        else {
            return self.reconcile_missing_tab_browser(id, &creation, now_ms);
        };
        if self.reconcile_missing_tab_browser(id, &creation, now_ms)? == "abandoned" {
            return Ok("abandoned");
        }
        let _ = self.manager()?;
        let Ok(targets) = self.effects.observe_tab_creation_targets(&browser) else {
            return Ok("pending");
        };
        let matches: Vec<_> = targets
            .iter()
            .filter(|(target, url)| {
                Some(target.as_str()) == creation.target_id.as_deref() || *url == &creation.marker
            })
            .map(|(target, _)| target)
            .collect();
        let target = match matches.as_slice() {
            [] if tab_creation_expired(&creation, now_ms) => {
                self.abandon_tab_request(
                    id,
                    now_ms,
                    "runtime".into(),
                    "target_absent_after_timeout",
                )?;
                return Ok("abandoned");
            }
            [target]
                if !target.is_empty()
                    && creation
                        .target_id
                        .as_ref()
                        .is_none_or(|known| known == *target) =>
            {
                *target
            }
            _ => return Ok("pending"),
        };

        let mut attributed = self
            .state
            .tabs
            .values()
            .filter(|tab| tab.browser_id == browser.id && tab.target_id == *target);
        let tab_id = match (attributed.next(), attributed.next()) {
            (None, None) => {
                let acquired = self.manager()?.new_tab_with(&session.id, now_ms, |_, _| {
                    Ok(BrowserTabAcquisition {
                        tab_id: target.clone(),
                        target_id: target.clone(),
                        source: BrowserTabSource::ExplicitNew,
                    })
                })?;
                acquired.tab_id
            }
            (Some(tab), None)
                if tab.session_id == session.id && creation.target_id.as_ref() == Some(target) =>
            {
                tab.id.clone()
            }
            _ => return Ok("pending"),
        };
        self.state
            .managed_tab_reconciliation
            .get_mut(id)
            .unwrap()
            .creation
            .as_mut()
            .unwrap()
            .target_id = Some(target.clone());
        self.state
            .managed_tab_requests
            .get_mut(id)
            .unwrap()
            .response = Some(serde_json::json!({
            "id": id,
            "success": true,
            "data": {
                "tabId": tab_id, "targetId": target, "recovered": true, "navigation": "unverified"
            },
            "browserSession": {
                "sessionId": session.id, "sessionName": session.name, "profileId": session.profile_id,
                "browserId": browser.id, "tabId": tab_id, "targetId": target
            }
        }));
        self.commit_tab_request()?;
        Ok("adopted")
    }

    /// Retain one request before session admission or CDP tab creation. Completed
    /// responses replay without navigation; unknown outcomes require readback.
    fn execute_managed_tab_new(
        &mut self,
        session_name: &str,
        command: &serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.execute_bound_tab_new(session_name, command, None)
    }

    fn execute_bound_tab_new(
        &mut self,
        session_name: &str,
        command: &serde_json::Value,
        restricted_task_id: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        use sha2::{Digest, Sha256};
        let response_id = required_string(command, "id")?;
        let id = if command.get("tabRequestId").is_some() {
            required_string(command, "tabRequestId")?
        } else {
            response_id
        };
        if id.len() > 256 {
            return Err("browser_session_tab_request_id_invalid".into());
        }
        let mut identity = command.clone();
        for field in [
            "id",
            "jobId",
            "serviceJobId",
            "connectionInstanceId",
            "requestId",
            "callerId",
            "requestPrincipalSource",
            "dashboardDeploymentGeneration",
        ] {
            identity
                .as_object_mut()
                .ok_or("browser_session_command_invalid")?
                .remove(field);
        }
        let digest = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&identity).map_err(|_| "browser_session_command_invalid")?
            )
        );
        self.effects.begin_operation(&self.persisted_state)?;
        if let Some(retained) = self.state.managed_tab_requests.get(id) {
            if retained.session_name != session_name || retained.command_digest != digest {
                return Err("browser_session_tab_request_conflict".into());
            }
            let creating = self
                .state
                .managed_tab_reconciliation
                .get(id)
                .and_then(|record| record.creation.as_ref())
                .and_then(|record| record.session_id.as_deref());
            if creating
                .and_then(|id| self.state.sessions.get(id))
                .is_some_and(|task| {
                    task.restricted_instance.is_some()
                        && restricted_task_id != Some(task.id.as_str())
                })
            {
                return Err("restricted_task_not_owned".into());
            }
            if retained.response.is_none() && !self.tab_request_abandoned(id) {
                self.reconcile_pending_tab(id, current_unix_ms())?;
            }
            if self.tab_request_abandoned(id) {
                return Err(format!(
                    "browser_session_tab_request_abandoned:{}",
                    id.escape_debug()
                ));
            }
            let response = self.state.managed_tab_requests[id]
                .response
                .clone()
                .ok_or_else(|| tab_creation_pending(id))?;
            if let Some(handoff) = response
                .pointer("/browserSession/handoffId")
                .and_then(serde_json::Value::as_str)
            {
                self.state
                    .remote_view_tab_handoffs
                    .get(handoff)
                    .ok_or("remote_view_tab_handoff_missing")?
                    .check_link_at(
                        command
                            .get("activityAtMs")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or_else(current_unix_ms),
                    )?;
                agent_browser_service_model::resolve_remote_view_tab_handoff(&self.state, handoff)
                    .map_err(|_| "browser_session_tab_request_target_closed")?;
            } else {
                // A headless task has no viewer handoff. Its retained native
                // session/tab identity still fences replay after scoped close.
                let session_id = response
                    .pointer("/browserSession/sessionId")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("browser_session_tab_request_invalid")?;
                let tab_id = response
                    .pointer("/browserSession/tabId")
                    .and_then(serde_json::Value::as_str)
                    .ok_or("browser_session_tab_request_invalid")?;
                let session = self
                    .state
                    .sessions
                    .get(session_id)
                    .filter(|session| session.name == session_name)
                    .ok_or("browser_session_tab_request_target_closed")?;
                if session.restricted_instance.is_some() && restricted_task_id != Some(session_id) {
                    return Err("restricted_task_not_owned".into());
                }
                if self.effects.admits_ordinary_sessions()
                    && response["data"]["recovered"] != true
                    && session.restricted_instance.is_none()
                {
                    return Err("browser_session_tab_request_invalid".into());
                }
                self.state
                    .tabs
                    .get(tab_id)
                    .filter(|tab| {
                        tab.session_id == session.id && tab.browser_id == session.browser_id
                    })
                    .ok_or("browser_session_tab_request_target_closed")?;
            }
            let mut response = response;
            response["id"] = serde_json::json!(response_id);
            return Ok(response);
        }
        if chromiumq_recovery_required_after_last_tab(&self.state, session_name) {
            return Err(CHROMIUMQ_LAST_TAB_CLOSED.into());
        }
        let profile = self.ordinary_profile_selector(command)?;
        if command.get("url").is_some() {
            required_string(command, "url")?;
        }
        if command.get("serviceTabHandle").is_some() {
            return Err("browser_session_tab_handle_join_unavailable".into());
        }
        let matches = self
            .state
            .sessions
            .values()
            .filter(|session| {
                session.name == session_name
                    && profile.as_ref().is_none_or(|id| &session.profile_id == id)
            })
            .map(|session| session.id.clone())
            .collect::<Vec<_>>();
        let existing = match matches.as_slice() {
            [] => None,
            [id] => Some(id.clone()),
            _ => return Err("browser_session_name_ambiguous".into()),
        };
        if let Some(browser_id) = optional_string(command, "browserId") {
            if existing
                .as_ref()
                .and_then(|id| self.state.sessions.get(id))
                .is_none_or(|session| session.browser_id != browser_id)
            {
                return Err("browser_session_browser_selector_conflict".into());
            }
        }
        if (restricted_task_id.is_some() && existing.as_deref() != restricted_task_id)
            || existing
                .as_ref()
                .and_then(|id| self.state.sessions.get(id))
                .is_some_and(|task| {
                    task.restricted_instance.is_some()
                        && restricted_task_id != Some(task.id.as_str())
                })
        {
            return Err("restricted_task_not_owned".into());
        }
        let overlap_profile = profile.as_deref().or_else(|| {
            existing
                .as_ref()
                .and_then(|id| self.state.sessions.get(id))
                .map(|session| session.profile_id.as_str())
        });
        let overlap_profile = overlap_profile.map(str::to_owned);
        self.reconcile_tab_overlaps(session_name, overlap_profile.as_deref())?;
        if chromiumq_name_registered(&self.state, session_name) {
            let session_id = existing
                .as_deref()
                .filter(|id| {
                    self.state.sessions[*id].profile_id
                        == super::remote_view::open::chromiumq::PROFILE
                })
                .ok_or(CHROMIUMQ_ATTACHMENT_UNRESOLVED)?;
            self.require_chromiumq_attachment(session_id)?;
        }
        let marker = format!("{TAB_CREATION_MARKER_PREFIX}{}", uuid::Uuid::new_v4());
        let browser = existing
            .as_ref()
            .and_then(|id| self.state.sessions.get(id))
            .and_then(|session| self.state.browsers.get(&session.browser_id))
            .cloned();
        self.state.managed_tab_requests.insert(
            id.to_string(),
            agent_browser_service_model::ManagedBrowserTabRequest {
                session_name: session_name.to_string(),
                profile_id: profile.clone().or_else(|| {
                    existing
                        .as_ref()
                        .and_then(|id| self.state.sessions.get(id))
                        .map(|session| session.profile_id.clone())
                }),
                command_digest: digest,
                response: None,
            },
        );
        self.state.managed_tab_reconciliation.insert(
            id.to_owned(),
            ManagedTabReconciliation {
                creation: Some(ManagedTabCreation {
                    created_at_ms: current_unix_ms(),
                    marker: marker.clone(),
                    url: optional_string(command, "url").map(str::to_owned),
                    session_id: existing.clone(),
                    browser,
                    target_id: None,
                }),
                abandonment: None,
            },
        );
        self.commit_tab_request()?;
        let now_ms = command
            .get("activityAtMs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_else(current_unix_ms);
        let session_id = match existing {
            Some(session_id) => {
                self.manager()?
                    .new_tab_with(&session_id, now_ms, |effects, browser| {
                        effects.create_marked_tab(browser, &marker)
                    })?;
                session_id
            }
            None => {
                let request = match profile {
                    Some(profile) if self.state.disposable_profiles.contains_key(&profile) => {
                        OpenBrowserSession::existing_disposable(session_name, profile, now_ms)
                    }
                    Some(profile) => {
                        OpenBrowserSession::exact_profile(session_name, profile, now_ms)
                    }
                    None => OpenBrowserSession::disposable(
                        session_name,
                        optional_string(command, "disposablePolicyId")
                            .unwrap_or(DEFAULT_DISPOSABLE_POLICY_ID),
                        now_ms,
                    ),
                };
                self.open(request)?.session_id
            }
        };
        if self.state.sessions[&session_id].current_tab_id.is_none() {
            // First-open acquisition retains its own claim. Until it returns,
            // this journal cannot prove absence using the explicit-new marker.
            self.tab_for_navigation(&session_id, now_ms)?;
        }
        let session = &self.state.sessions[&session_id];
        let tab = session
            .current_tab_id
            .as_ref()
            .and_then(|id| self.state.tabs.get(id));
        let creation = self
            .state
            .managed_tab_reconciliation
            .get_mut(id)
            .and_then(|request| request.creation.as_mut())
            .ok_or("browser_session_tab_request_missing")?;
        creation.session_id = Some(session_id.clone());
        creation.browser = self.state.browsers.get(&session.browser_id).cloned();
        creation.target_id = tab.map(|tab| tab.target_id.clone());
        self.commit_tab_request()?;
        // Execute against the selected tab, never another native tab_new.
        let mut addressed = command.clone();
        addressed["action"] = serde_json::json!(if command.get("url").is_some() {
            "navigate"
        } else {
            "get_url"
        });
        let mut response = if restricted_task_id.is_some() {
            let destination = required_string(command, "url")?;
            self.navigate(&session_id, destination, now_ms)?;
            serde_json::json!({
                "id": response_id, "success": true, "data": {},
                "browserSession": {"sessionId":session_id,"tabId":self.state.sessions[&session_id].current_tab_id},
            })
        } else {
            self.execute_managed_command(session_name, &addressed)?
                .ok_or("browser_session_managed_route_changed")?
        };
        if let Some(data) = response
            .get_mut("data")
            .and_then(serde_json::Value::as_object_mut)
        {
            let tab_id = response_identity_tab(&self.state, &session_id)?;
            let tab = &self.state.tabs[tab_id
                .as_str()
                .ok_or("browser_session_current_tab_missing")?];
            data.insert("tabId".into(), tab_id);
            data.insert("targetId".into(), serde_json::json!(tab.target_id));
        }
        if let Some(handoff_id) = optional_string(command, "resumeHandoffId") {
            if response["success"] == true {
                let mut link = self
                    .state
                    .remote_view_tab_handoffs
                    .get(handoff_id)
                    .ok_or("remote_view_tab_handoff_missing")?
                    .clone();
                if link
                    .recreation
                    .as_ref()
                    .is_none_or(|pending| pending.request_id != id)
                {
                    return Err("remote_view_handoff_recreation_conflict".into());
                }
                link.check_link_at(now_ms)?;
                link.session_id = response["browserSession"]["sessionId"]
                    .as_str()
                    .ok_or("remote_view_handoff_recreation_identity_missing")?
                    .to_owned();
                link.tab_id = response["browserSession"]["tabId"]
                    .as_str()
                    .ok_or("remote_view_handoff_recreation_identity_missing")?
                    .to_owned();
                let target = agent_browser_service_model::RemoteViewTabHandoffResumeIntent {
                    task_metadata: link
                        .resume
                        .as_ref()
                        .and_then(|intent| intent.task_metadata.clone()),
                    tab_lifetime: link
                        .resume
                        .as_ref()
                        .and_then(|intent| intent.tab_lifetime.clone()),
                    session_name: session_name.to_owned(),
                    profile_id: response["browserSession"]["profileId"]
                        .as_str()
                        .ok_or("remote_view_handoff_recreation_identity_missing")?
                        .to_owned(),
                    disposable_policy_id: link
                        .resume
                        .as_ref()
                        .and_then(|intent| intent.disposable_policy_id.clone()),
                    url: optional_string(command, "url").map(str::to_owned),
                };
                if let Some(lifetime) = &target.tab_lifetime {
                    self.state
                        .tab_lifetimes
                        .insert(link.tab_id.clone(), lifetime.clone());
                }
                if let Some(metadata) = &target.task_metadata {
                    self.state
                        .tab_metadata
                        .insert(link.tab_id.clone(), metadata.clone());
                }
                link.resume = Some(target);
                link.recreation = None;
                link.target_expired = false;
                link.view = None;
                response["browserSession"]["handoffId"] = serde_json::json!(link.id);
                response["browserSession"]["handoffUrl"] =
                    serde_json::json!(format!("/remote-view/{}", link.id));
                response["browserSession"]["handoffCreatedAtMs"] =
                    serde_json::json!(link.created_at_ms);
                response["browserSession"]["handoffExpiresAtMs"] =
                    serde_json::json!(link.expires_at_ms);
                self.state
                    .remote_view_tab_handoffs
                    .insert(handoff_id.to_owned(), link);
            }
        }
        self.state
            .managed_tab_requests
            .get_mut(id)
            .ok_or("browser_session_tab_request_missing")?
            .response = Some(response.clone());
        self.commit_tab_request()?;
        Ok(response)
    }

    /// Exact catalog selection; a raw profile path must already belong to a
    /// catalog entry. Conflicting explicit selectors fail before admission.
    fn ordinary_profile_selector(
        &self,
        command: &serde_json::Value,
    ) -> Result<Option<String>, String> {
        let mut selected: Option<String> = None;
        for field in ["profileId", "runtimeProfile", "profile"] {
            let Some(raw) = command.get(field) else {
                continue;
            };
            let value = raw
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "browser_session_profile_selector_invalid".to_string())?;
            let matches = self
                .catalog
                .profiles
                .values()
                .chain(
                    self.state
                        .disposable_profiles
                        .values()
                        .map(|allocation| &allocation.profile),
                )
                .filter(|profile| {
                    profile.id == value
                        || (field == "profile"
                            && (profile.name == value || profile.user_data_dir == value))
                })
                .map(|profile| profile.id.clone())
                .collect::<Vec<_>>();
            let id = match matches.as_slice() {
                [id] => id.clone(),
                [] => return Err("browser_session_profile_selector_unknown".into()),
                _ => return Err("browser_session_profile_selector_ambiguous".into()),
            };
            if selected.as_ref().is_some_and(|current| *current != id) {
                return Err("browser_session_profile_selector_conflict".into());
            }
            selected = Some(id);
        }
        Ok(selected)
    }
}

/// Managed dispatch precedes the native action adapter, so it must enforce
/// that adapter's admission authority before its own profile/browser effects.
fn window_new_stale_error(guard: &str) -> String {
    format!("no_launch_browser_stale: {guard}")
}

fn require_exact_close_receipt(response: &serde_json::Value, target: &str) -> Result<(), String> {
    if response["success"] != true {
        return Err(response["error"]
            .as_str()
            .unwrap_or("tab_close_effect_uncertain")
            .into());
    }
    if response["data"]["targetId"] != target
        || response["data"]["physicalTabClosed"] != true
        || response["data"]["unrelatedTargetsPreserved"] != true
    {
        return Err("tab_close_effect_uncertain: exact physical receipt missing".into());
    }
    Ok(())
}

fn require_managed_runtime_admission(
    action: &str,
    command: &serde_json::Value,
) -> Result<(), String> {
    let path = crate::runtime_adoption::runtime_admission_drain_path()?;
    crate::runtime_adoption::require_runtime_admission(&path, action, command)
}

fn session_close_disposition_name(
    disposition: agent_browser_service_model::SessionCloseDisposition,
) -> &'static str {
    match disposition {
        agent_browser_service_model::SessionCloseDisposition::BrowserPreserved => {
            "browser_preserved"
        }
        agent_browser_service_model::SessionCloseDisposition::BrowserClosed => "browser_closed",
    }
}

fn tab_creation_expired(creation: &ManagedTabCreation, now_ms: u64) -> bool {
    now_ms.saturating_sub(creation.created_at_ms) >= TAB_CREATION_RECONCILE_AFTER_MS
}

fn tab_creation_pending(id: &str) -> String {
    format!(
        "browser_session_tab_creation_readback_required:{}: run agent-browser tab reconcile",
        id.escape_debug()
    )
}

fn required_string<'a>(command: &'a serde_json::Value, field: &str) -> Result<&'a str, String> {
    optional_string(command, field).ok_or_else(|| format!("browser_session_field_missing:{field}"))
}

/// Keep supplied context explicitly descriptive; absent identity is unknown.
fn capture_browser_task_metadata(
    command: &serde_json::Value,
    tab: &agent_browser_service_model::ManagedBrowserTab,
) -> agent_browser_service_model::BrowserTaskMetadata {
    let value = |field| {
        optional_string(command, field)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let mut metadata = agent_browser_service_model::BrowserTaskMetadata {
        created_at_ms: Some(tab.created_at_ms),
        service_name: value("serviceName"),
        agent_name: value("agentName"),
        human_name: value("humanName"),
        origin_kind: value("originKind"),
        task_name: value("taskName"),
        purpose: value("purpose"),
        request_id: value("requestId"),
        job_id: value("serviceJobId").or_else(|| value("jobId")),
        ..Default::default()
    };
    if [
        &metadata.service_name,
        &metadata.agent_name,
        &metadata.human_name,
        &metadata.origin_kind,
        &metadata.task_name,
        &metadata.purpose,
        &metadata.request_id,
        &metadata.job_id,
    ]
    .iter()
    .any(|field| field.is_some())
    {
        metadata.attribution = "supplied".into();
    }
    metadata
}

fn optional_string<'a>(command: &'a serde_json::Value, field: &str) -> Option<&'a str> {
    command
        .get(field)
        .or_else(|| command.get("params").and_then(|params| params.get(field)))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

pub(super) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or_default()
}

fn response_identity_tab(
    state: &BrowserSessionState,
    session_id: &str,
) -> Result<serde_json::Value, String> {
    let tab = state
        .sessions
        .get(session_id)
        .and_then(|session| session.current_tab_id.as_ref())
        .ok_or("browser_session_current_tab_missing")?;
    Ok(serde_json::json!(tab))
}

/// Reject malformed creation TTLs before profile registration or browser effects.
fn validate_handoff_ttl(
    command: &serde_json::Value,
    now_ms: u64,
    policy: &agent_browser_service_model::BrowserRetentionPolicy,
) -> Result<(), String> {
    policy.validate()?;
    for ttl in [
        policy.durable_handoff_ttl_ms,
        policy.disposable_handoff_ttl_ms,
    ]
    .into_iter()
    .flatten()
    {
        now_ms
            .checked_add(ttl)
            .ok_or("browser_retention_policy_invalid")?;
    }
    if let Some(value) = command.get("handoffTtlMs") {
        let ttl = value
            .as_u64()
            .filter(|ttl| *ttl > 0)
            .ok_or("remote_view_handoff_ttl_invalid")?;
        now_ms
            .checked_add(ttl)
            .ok_or("remote_view_handoff_ttl_invalid")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native::browser_session_runtime::{
        BrowserRuntimeDriver, BrowserSessionEffectAdapter,
    };
    use agent_browser_service_model::{
        BrowserLaunch, BrowserProfileCatalogEntry, BrowserTabAcquisition, ManagedBrowserInstance,
        ManagedBrowserTab,
    };
    use std::fs;
    use std::path::PathBuf;

    #[cfg(target_os = "linux")]
    #[test]
    fn chromiumq_fresh_hosts_attach_same_managed_browser() {
        chromiumq_fixture("chromiumq_fresh_hosts_attach_same_managed_browser");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_preserves_registered_no_launch_and_navigation() {
        chromiumq_fixture("recover_attachment_preserves_registered_no_launch_and_navigation");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_rebuilds_worker_after_host_restart() {
        chromiumq_fixture("recover_attachment_rebuilds_worker_after_host_restart");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_renews_expired_session_on_cold_host() {
        chromiumq_fixture("recover_attachment_renews_expired_session_on_cold_host");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_renews_expired_session_on_loaded_host() {
        chromiumq_fixture("recover_attachment_renews_expired_session_on_loaded_host");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_refuses_expired_idle_closed_session() {
        chromiumq_fixture("recover_attachment_refuses_expired_idle_closed_session");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_refuses_zero_timeout_for_expired_session() {
        chromiumq_fixture("recover_attachment_refuses_zero_timeout_for_expired_session");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_ignores_zero_timeout_for_unexpired_session() {
        chromiumq_fixture("recover_attachment_ignores_zero_timeout_for_unexpired_session");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_rejects_cold_binding_mismatch() {
        chromiumq_fixture("recover_attachment_rejects_cold_binding_mismatch");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_leaves_host_empty_on_load_failure() {
        chromiumq_fixture("recover_attachment_leaves_host_empty_on_load_failure");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recover_attachment_refuses_unverified_worker() {
        chromiumq_fixture("recover_attachment_refuses_unverified_worker");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stream_viewer_receives_frame_after_attach() {
        chromiumq_fixture("retained_stream_viewer_receives_frame_after_attach");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stream_view_status_matches_ordinary_status() {
        chromiumq_fixture("retained_stream_view_status_matches_ordinary_status");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_stream_viewer_warmup_uses_existing_owner() {
        chromiumq_fixture("retained_stream_viewer_warmup_uses_existing_owner");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn retained_lane_chromiumq_implicit_profile_preserves_owner_binding() {
        chromiumq_fixture("retained_lane_chromiumq_implicit_profile_preserves_owner_binding");
    }

    #[cfg(target_os = "linux")]
    async fn check_retained_stream_warmup(
        socket_dir: PathBuf,
        host: DefaultBrowserSessionHost,
        implicit_profile: bool,
    ) {
        use super::super::{daemon::RetainedBrokerSocketFixture, remote_view::open::chromiumq};
        use tokio::{io::BufReader, net::UnixStream};

        let fixture = RetainedBrokerSocketFixture::new(socket_dir.clone(), "default", host);
        let fixture_owner = fixture.shared_host();
        *fixture_owner.lock().unwrap() = None;
        let (client, socket) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move { fixture.serve(socket).await });
        let mut client = BufReader::new(client);
        let stream_file = socket_dir.join(format!("{}.stream", chromiumq::SESSION));
        let cold = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(cold["error"], "lane_absent");
        assert!(!stream_file.exists());

        let tabs = retained_stream_fixture_exchange(&mut client, "tab_list", false).await;
        assert_eq!(tabs["success"], true, "{tabs}");
        assert_eq!(tabs["browserSession"]["tabId"], "fixture-tab");
        let stream_before = fs::read(&stream_file).ok();
        let check = tokio::task::spawn_blocking(chromiumq::check)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(check["action"], "attach");
        assert_eq!(check["session"], chromiumq::SESSION);
        let status = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(
            status["success"], true,
            "warm viewer lookup failed: {status}"
        );
        assert!(status["data"]["terminalTicket"].is_string());
        assert!(stream_before.is_some());
        assert_eq!(fs::read(&stream_file).ok(), stream_before);

        // An ordinary request can commit configuration after passive warm-up.
        let args = [
            "--session",
            chromiumq::SESSION,
            "--json",
            "stream",
            "status",
        ];
        let mut args = args.map(str::to_owned).to_vec();
        if !implicit_profile {
            args.splice(
                0..0,
                ["--runtime-profile".into(), "different-profile".into()],
            );
        }
        let flags = crate::flags::parse_flags(&args);
        assert_eq!(flags.runtime_profile.as_deref(), Some("different-profile"));
        let (runtime_profile, profile) = crate::daemon_launch_profiles(&flags);
        let config = crate::runtime_host::RuntimeLaneConfig {
            runtime_profile,
            profile: profile.map(str::to_owned),
            session_name: Some(chromiumq::SESSION.into()),
            ..Default::default()
        };
        let request = crate::runtime_host::attach_lane_config(
            crate::runtime_host::attach_lane(
                serde_json::json!({
                    "id": "commit-config",
                    "action": "stream_status",
                    "_agentBrowserAuthToken": "public-synthetic-cache-auth",
                }),
                chromiumq::SESSION,
            ),
            &config,
        );
        let ordinary = retained_stream_fixture_exchange_command(&mut client, request).await;
        assert_eq!(ordinary["success"], true);
        assert_eq!(ordinary["data"]["port"], status["data"]["port"]);
        let changed = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        if implicit_profile {
            assert_eq!(
                changed["success"], true,
                "implicit profile changed owner binding: {changed}"
            );
            assert_eq!(changed["data"]["port"], status["data"]["port"]);
            assert!(changed["data"]["terminalTicket"].is_string());

            {
                let mut shared = fixture_owner.lock().unwrap();
                let owner = shared.as_mut().unwrap();
                let sessions = &mut owner.persisted_state.sessions;
                let mut duplicate = sessions
                    .values()
                    .find(|session| session.name == chromiumq::SESSION)
                    .unwrap()
                    .clone();
                duplicate.id = "duplicate-session".into();
                sessions.insert(duplicate.id.clone(), duplicate);
            }
            let duplicate =
                retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
            assert_eq!(duplicate["error"], "retained_lane_mismatch");
        } else {
            assert_eq!(changed["error"], "retained_lane_mismatch");
        }
        drop(client);
        server.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    async fn retained_stream_fixture_exchange(
        client: &mut tokio::io::BufReader<tokio::net::UnixStream>,
        action: &str,
        existing_only: bool,
    ) -> serde_json::Value {
        let request = crate::runtime_host::attach_lane(
            serde_json::json!({
                "id": action,
                "action": action,
                "existing_only": existing_only,
                "noLaunch": existing_only,
                "_agentBrowserAuthToken": "public-synthetic-cache-auth",
            }),
            super::super::remote_view::open::chromiumq::SESSION,
        );
        retained_stream_fixture_exchange_command(client, request).await
    }

    #[cfg(target_os = "linux")]
    async fn retained_stream_fixture_exchange_command(
        client: &mut tokio::io::BufReader<tokio::net::UnixStream>,
        request: serde_json::Value,
    ) -> serde_json::Value {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        client
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            client.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[cfg(target_os = "linux")]
    async fn compare_retained_stream_status(socket_dir: PathBuf, host: DefaultBrowserSessionHost) {
        use super::super::remote_view::open::chromiumq::{PROFILE, SESSION};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let fixture =
            super::super::daemon::RetainedBrokerSocketFixture::new(socket_dir, "default", host);
        let (client, socket) = UnixStream::pair().unwrap();
        let setup_fixture = fixture.clone();
        let setup = tokio::spawn(async move { setup_fixture.serve(socket).await });
        let mut client = BufReader::new(client);
        let config = crate::runtime_host::RuntimeLaneConfig {
            runtime_profile: Some(PROFILE.into()),
            session_name: Some(SESSION.into()),
            ..Default::default()
        };
        let warmup = crate::runtime_host::attach_lane_config(
            crate::runtime_host::attach_lane(
                serde_json::json!({
                    "id": "warmup",
                    "action": "stream_status",
                    "_agentBrowserAuthToken": "public-synthetic-cache-auth",
                }),
                SESSION,
            ),
            &config,
        );
        client
            .write_all(format!("{warmup}\n").as_bytes())
            .await
            .unwrap();
        let mut line = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            client.read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        let configured: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(configured["success"], true);
        assert_eq!(configured["data"]["enabled"], true);
        let warmed = retained_stream_fixture_exchange(&mut client, "tab_list", false).await;
        assert_eq!(warmed["success"], true);
        drop(client);
        setup.await.unwrap();

        let (client, socket) = UnixStream::pair().unwrap();
        let status_fixture = fixture.clone();
        let status_task = tokio::spawn(async move { status_fixture.serve(socket).await });
        let mut client = BufReader::new(client);
        let ordinary = retained_stream_fixture_exchange(&mut client, "stream_status", false).await;
        drop(client);
        status_task.await.unwrap();
        assert_eq!(ordinary["success"], true);
        assert_eq!(ordinary["data"]["enabled"], true);
        assert_eq!(ordinary["data"]["connected"], false);
        assert_eq!(ordinary["data"]["screencasting"], false);

        let (client, socket) = UnixStream::pair().unwrap();
        let retained_owner = fixture.shared_host();
        let view_task = tokio::spawn(async move { fixture.serve(socket).await });
        let mut client = BufReader::new(client);
        let existing = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(
            existing["success"], true,
            "existing-only stream lookup failed"
        );
        assert_eq!(existing["data"]["port"], ordinary["data"]["port"]);
        assert!(crate::stream_view::viewer_request(&existing["data"]).is_ok());

        // Keep the lane and listener fixed while varying the retained lookup's inputs.
        let saved = retained_owner
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .persisted_state
            .clone();
        for reason in [
            "retained_lane_mismatch",
            "retained_target_unavailable",
            "retained_target_changed",
        ] {
            {
                let mut guard = retained_owner.lock().unwrap();
                let owner = guard.as_mut().unwrap();
                match reason {
                    "retained_lane_mismatch" => {
                        owner
                            .persisted_state
                            .sessions
                            .get_mut(SESSION)
                            .unwrap()
                            .profile_id = "different-profile".into();
                    }
                    "retained_target_unavailable" => {
                        owner
                            .persisted_state
                            .sessions
                            .get_mut(SESSION)
                            .unwrap()
                            .current_tab_id = None;
                    }
                    "retained_target_changed" => {
                        owner
                            .state
                            .sessions
                            .get_mut(SESSION)
                            .unwrap()
                            .current_tab_id = None;
                    }
                    _ => unreachable!(),
                }
            }
            let refusal =
                retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
            assert_eq!(refusal["success"], false);
            assert_eq!(refusal["error"], reason);
            let mut guard = retained_owner.lock().unwrap();
            let owner = guard.as_mut().unwrap();
            owner.persisted_state = saved.clone();
            owner.state = saved.clone();
        }

        let owner = retained_owner.lock().unwrap().take().unwrap();
        let unavailable =
            retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        let ordinary = retained_stream_fixture_exchange(&mut client, "stream_status", false).await;
        assert_eq!(ordinary["data"]["enabled"], true);
        assert_eq!(unavailable["success"], false);
        assert_eq!(unavailable["error"], "retained_owner_unavailable");

        // Malformed disposable state must not expose the underlying SQLite error.
        *retained_owner.lock().unwrap() = Some(owner);
        rusqlite::Connection::open(BrowserSessionSqliteStore::default_sqlite_path().unwrap())
            .unwrap()
            .execute(
                "UPDATE state_documents SET json = 'invalid' WHERE kind = ?1",
                [super::super::browser_session_store::SESSION_STATE_DOCUMENT],
            )
            .unwrap();
        let unavailable =
            retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(unavailable["success"], false);
        assert_eq!(unavailable["error"], "retained_store_unavailable");
        drop(client);
        view_task.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    fn retained_stream_fixture_jpeg() -> Vec<u8> {
        let mut jpeg = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2, 2)
            .write_to(&mut jpeg, image::ImageFormat::Jpeg)
            .unwrap();
        jpeg.into_inner()
    }

    #[cfg(target_os = "linux")]
    async fn check_retained_stream_viewer(socket_dir: PathBuf, host: DefaultBrowserSessionHost) {
        use base64::Engine;
        use futures_util::{SinkExt, StreamExt};
        use serde_json::{json, Value};
        use tokio::io::BufReader;
        use tokio::net::{TcpStream, UnixStream};
        use tokio::time::{timeout, Duration};
        use tokio_tungstenite::{tungstenite::Message, MaybeTlsStream, WebSocketStream};

        async fn receive_frame(
            viewer: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
            jpeg: &[u8],
        ) {
            timeout(Duration::from_secs(3), async {
                let mut active = false;
                while let Some(message) = viewer.next().await {
                    let data: Value = serde_json::from_str(message.unwrap().to_text().unwrap()).unwrap();
                    if data["type"] == "status" {
                        eprintln!("retained viewer status: {data}");
                        active = data["connected"] == true && data["screencasting"] == true;
                    } else if data["type"] == "frame" {
                        let payload = base64::engine::general_purpose::STANDARD
                            .decode(data["data"].as_str().unwrap()).unwrap();
                        assert_eq!(payload, jpeg, "frame came from an unrelated CDP session");
                        assert!(active, "frame arrived without active stream status");
                        return;
                    }
                }
                panic!("retained viewer closed instead of receiving the active page");
            }).await.expect("retained tab list succeeded but the viewer did not receive a frame with an active screencast");
        }

        // Control messages can share the socket with the latest picture.
        async fn receive_control(
            viewer: &mut WebSocketStream<MaybeTlsStream<TcpStream>>,
            jpeg: &[u8],
        ) -> Message {
            timeout(Duration::from_secs(3), async {
                loop {
                    match viewer.next().await.unwrap().unwrap() {
                        Message::Text(text) => {
                            let frame: Value = serde_json::from_str(&text).unwrap();
                            let payload = base64::engine::general_purpose::STANDARD
                                .decode(frame["data"].as_str().unwrap())
                                .unwrap();
                            assert_eq!(payload, jpeg);
                        }
                        control => return control,
                    }
                }
            })
            .await
            .unwrap()
        }

        async fn wait_for_stopped(client: &mut BufReader<UnixStream>) {
            timeout(Duration::from_secs(5), async {
                loop {
                    let status =
                        retained_stream_fixture_exchange(client, "stream_status", false).await;
                    if status["data"]["screencasting"] == false {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("last terminal viewer did not stop the screencast");
        }

        fn assert_frames_not_persisted(root: &Path, jpeg: &[u8], encoded: &[u8]) {
            for entry in fs::read_dir(root).unwrap() {
                let entry = entry.unwrap();
                let kind = entry.file_type().unwrap();
                if kind.is_dir() {
                    assert_frames_not_persisted(&entry.path(), jpeg, encoded);
                } else if kind.is_file() {
                    let bytes = fs::read(entry.path()).unwrap();
                    assert!(!bytes.windows(jpeg.len()).any(|window| window == jpeg));
                    assert!(!bytes.windows(encoded.len()).any(|window| window == encoded));
                }
            }
        }

        let fixture = super::super::daemon::RetainedBrokerSocketFixture::new(
            socket_dir.clone(),
            super::super::remote_view::open::chromiumq::SESSION,
            host,
        );
        let owner = fixture.shared_host();
        let (client, socket) = UnixStream::pair().unwrap();
        let server = tokio::spawn(async move { fixture.serve(socket).await });
        let mut client = BufReader::new(client);
        let enabled = retained_stream_fixture_exchange(&mut client, "stream_enable", false).await;
        assert_eq!(enabled["success"], true, "{enabled}");
        assert_eq!(enabled["data"]["screencasting"], false, "{enabled}");
        let tabs = retained_stream_fixture_exchange(&mut client, "tab_list", false).await;
        assert_eq!(
            tabs["success"], true,
            "retained lane is unreachable: {tabs}"
        );
        let initial = retained_stream_fixture_exchange(&mut client, "stream_status", false).await;
        assert_eq!(initial["data"]["enabled"], true, "{initial}");
        assert_eq!(initial["data"]["screencasting"], false, "{initial}");
        let status = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(status["success"], true, "{status}");
        assert_eq!(status["data"]["port"], initial["data"]["port"]);
        let port = status["data"]["port"].as_u64().unwrap();
        let port_hex = format!("{port:04X}");
        let listeners: Vec<_> = ["/proc/net/tcp", "/proc/net/tcp6"]
            .into_iter()
            .flat_map(|path| {
                fs::read_to_string(path)
                    .unwrap_or_default()
                    .lines()
                    .skip(1)
                    .filter_map(|line| {
                        let mut fields = line.split_whitespace().skip(1);
                        let address = fields.next()?;
                        let state = fields.nth(1)?;
                        (state == "0A" && address.ends_with(&format!(":{port_hex}")))
                            .then(|| address.to_owned())
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(listeners, [format!("0100007F:{port_hex}")]);

        let endpoint = crate::output::stream_status_endpoint(&status["data"]).unwrap();
        let reserved = format!("{endpoint}{}", crate::native::stream::TERMINAL_PATH);
        assert!(tokio_tungstenite::connect_async(&reserved).await.is_err());
        let request = crate::stream_view::viewer_request(&status["data"]).unwrap();
        let (mut viewer, _) = tokio_tungstenite::connect_async(request.clone())
            .await
            .unwrap();
        let jpeg = retained_stream_fixture_jpeg();
        receive_frame(&mut viewer, &jpeg).await;
        assert!(
            tokio_tungstenite::connect_async(request).await.is_err(),
            "ticket replay succeeded"
        );

        let active = retained_stream_fixture_exchange(&mut client, "stream_status", false).await;
        assert_eq!(active["data"]["connected"], true, "{active}");
        assert_eq!(active["data"]["screencasting"], true, "{active}");
        let (mut bare, _) = tokio_tungstenite::connect_async(endpoint).await.unwrap();
        assert!(timeout(Duration::from_millis(150), async {
            while let Some(Ok(message)) = bare.next().await {
                let data: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
                assert_ne!(
                    data["type"], "frame",
                    "bare root viewer received a retained frame"
                );
                assert_ne!(data["connected"], true);
            }
        })
        .await
        .is_err());

        // Move the fixture past expiry without issuing a session command that
        // could renew it. Update both copies as the real host would observe them.
        let expired_state = {
            let mut guard = owner.lock().unwrap();
            let host = guard.as_mut().unwrap();
            let session = host
                .state
                .sessions
                .values_mut()
                .find(|session| session.name == super::super::remote_view::open::chromiumq::SESSION)
                .unwrap();
            session.expires_at_ms = current_unix_ms() - 1;
            host.commit_state().unwrap();
            let state = host.state.clone();
            assert_eq!(
                host.execute_exact_tab_close(
                    super::super::remote_view::open::chromiumq::SESSION,
                    &json!({"action":"tab_close","index":0}),
                )
                .unwrap_err(),
                "tab_close_unowned: managed session is ambiguous or expired"
            );
            state
        };
        assert!(tokio_tungstenite::connect_async(&reserved).await.is_err());
        let second_status =
            retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(second_status["success"], true, "{second_status}");
        let (mut second, _) = tokio_tungstenite::connect_async(
            crate::stream_view::viewer_request(&second_status["data"]).unwrap(),
        )
        .await
        .unwrap();
        receive_frame(&mut second, &jpeg).await;
        // The original subscription stays active after expiry.
        viewer.send(Message::Ping(vec![17])).await.unwrap();
        assert_eq!(
            receive_control(&mut viewer, &jpeg).await,
            Message::Pong(vec![17])
        );
        viewer
            .send(Message::Text(
                json!({"type":"input_mouse","eventType":"mousePressed",
            "x":10,"y":20,"button":"left","clickCount":1})
                .to_string(),
            ))
            .await
            .unwrap();
        let closed = receive_control(&mut viewer, &jpeg).await;
        let Message::Close(Some(close)) = closed else {
            panic!("input was not rejected");
        };
        assert_eq!(
            close.code,
            tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
        );
        let remaining = retained_stream_fixture_exchange(&mut client, "stream_status", false).await;
        assert_eq!(remaining["data"]["screencasting"], true, "{remaining}");
        second.close(None).await.unwrap();
        wait_for_stopped(&mut client).await;
        bare.close(None).await.unwrap();
        let expired_endpoint =
            retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        let (mut reconnected, _) = tokio_tungstenite::connect_async(
            crate::stream_view::viewer_request(&expired_endpoint["data"]).unwrap(),
        )
        .await
        .unwrap();
        receive_frame(&mut reconnected, &jpeg).await;
        reconnected.close(None).await.unwrap();
        wait_for_stopped(&mut client).await;
        {
            let mut guard = owner.lock().unwrap();
            let host = guard.as_mut().unwrap();
            assert_eq!(host.state.sessions, expired_state.sessions);
            assert_eq!(
                host.persistence.load_session_state().unwrap().sessions,
                expired_state.sessions
            );
            host.state
                .idle_closed_browsers
                .insert("fixture-browser".into(), current_unix_ms());
            host.commit_state().unwrap();
        }
        let closed = retained_stream_fixture_exchange(&mut client, "stream_status", true).await;
        assert_eq!(closed["success"], false, "{closed}");
        assert_frames_not_persisted(
            &socket_dir,
            &jpeg,
            base64::engine::general_purpose::STANDARD
                .encode(&jpeg)
                .as_bytes(),
        );
        drop(client);
        server.await.unwrap();
    }

    #[cfg(target_os = "linux")]
    fn chromiumq_fixture(case: &str) {
        use serde_json::{json, Value};
        use std::io::{BufRead, BufReader};
        use std::process::{Child, Command, Stdio};
        use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        const CHILD_MODE: &str = "AB_CHROMIUMQ_FIXTURE_CHILD_MODE";
        let test = format!("native::browser_session_host::tests::{case}");
        let stream_viewer = case == "retained_stream_viewer_receives_frame_after_attach";
        let implicit_profile =
            case == "retained_lane_chromiumq_implicit_profile_preserves_owner_binding";
        let warmup =
            implicit_profile || case == "retained_stream_viewer_warmup_uses_existing_owner";
        let compare_stream_status = case == "retained_stream_view_status_matches_ordinary_status";
        let post_recovery = case.starts_with("recover_attachment_");
        let missing_worker = case == "recover_attachment_refuses_unverified_worker";
        let cold_binding_mismatch = case == "recover_attachment_rejects_cold_binding_mismatch";
        let cold_load_failure = case == "recover_attachment_leaves_host_empty_on_load_failure";
        let renew_expired = case.starts_with("recover_attachment_renews_expired_session_");
        let idle_closed = case == "recover_attachment_refuses_expired_idle_closed_session";
        let zero_expired = case == "recover_attachment_refuses_zero_timeout_for_expired_session";
        let zero_unexpired =
            case == "recover_attachment_ignores_zero_timeout_for_unexpired_session";
        let expired = renew_expired || idle_closed || zero_expired;
        let cold_host = case == "recover_attachment_renews_expired_session_on_cold_host"
            || cold_binding_mismatch
            || cold_load_failure
            || case == "recover_attachment_rebuilds_worker_after_host_restart";
        const HANDOFF: &str = "fixture-handoff";
        use super::super::remote_view::open::chromiumq::SESSION;
        if let Ok(mode) = std::env::var(CHILD_MODE) {
            let result = match mode.as_str() {
                "publish" | "publish-before-restart" => {
                    let pid = std::env::var("AB_CHROMIUMQ_FIXTURE_PID")
                        .unwrap()
                        .parse()
                        .unwrap();
                    let endpoint = std::env::var("AB_CHROMIUMQ_FIXTURE_CDP").unwrap();
                    let target = std::env::var("AB_CHROMIUMQ_FIXTURE_TARGET")
                        .unwrap_or_else(|_| "fixture-target".into());
                    let name = if mode == "publish-before-restart" {
                        SESSION
                    } else {
                        "fixture-session"
                    };
                    publish_chromiumq_fixture(pid, endpoint, &target, HANDOFF, name);
                    Ok(json!({"published":true}))
                }
                "managed-open"
                | "managed-reopen"
                | "managed-retained-recovery"
                | "managed-reconciled-recovery" => {
                    let pid = std::env::var("AB_CHROMIUMQ_FIXTURE_PID")
                        .unwrap()
                        .parse()
                        .unwrap();
                    let endpoint = std::env::var("AB_CHROMIUMQ_FIXTURE_CDP").unwrap();
                    managed_chromiumq_fixture(pid, endpoint, &mode)
                }
                "tab-new-three" => {
                    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
                    let state = store.load_session_state().unwrap();
                    let catalog = store.load_profile_catalog().unwrap().catalog;
                    let mut host = BrowserSessionHost {
                        persistence: store,
                        effects: BrowserSessionEffectAdapter::new(FixtureRuntime::default()),
                        catalog,
                        state: state.clone(),
                        persisted_state: state,
                        manager_config: BrowserSessionManagerConfig::default(),
                        instance_generation: uuid::Uuid::new_v4().to_string(),
                        exact_url_history_maximum_bytes: 1024,
                        native_use_cursor: 0,
                        listed_tabs: Default::default(),
                        retained_broker_runtime: None,
                    };
                    for index in 1..=3 {
                        let tab = host.new_tab("fixture-session", current_unix_ms()).unwrap();
                        assert_eq!(tab.target_id, format!("target-{index}"));
                    }
                    Ok(
                        json!({"currentTabId":host.state.sessions["fixture-session"].current_tab_id}),
                    )
                }
                "recover-mismatched-binding" => {
                    use super::super::remote_view::open::chromiumq::recovery::{
                        publish_recovery, WORKER_REFRESH_ACTION,
                    };
                    let (_, binding) = publish_recovery(SESSION, None).unwrap();
                    let mut binding = binding.unwrap();
                    binding.target_id = "wrong-target".into();
                    let response = crate::connection::send_to_current_existing_daemon_classified(
                        json!({"id":"mismatched-binding","action":WORKER_REFRESH_ACTION,"binding":binding}),
                        SESSION,
                    )
                    .unwrap();
                    Ok(json!({"success":response.success,"error":response.error}))
                }
                "recover-registered" => {
                    let args =
                        ["--session", SESSION, "recover-attachment", "--json"].map(str::to_owned);
                    let Some(Ok(crate::AttachmentRecovery::Run { session, handoff })) =
                        crate::attachment_recovery_args(&args)
                    else {
                        panic!("default recovery arguments were refused");
                    };
                    crate::run_attachment_recovery(session, handoff);
                    return;
                }
                "stream-viewer" | "stream-status" | "stream-warmup" => {
                    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
                    let mut catalog = store.load_profile_catalog().unwrap().catalog;
                    let chromiumq = super::super::remote_view::open::chromiumq::PROFILE;
                    catalog.profiles.insert(
                        chromiumq.into(),
                        BrowserProfileCatalogEntry {
                            id: chromiumq.into(),
                            name: chromiumq.into(),
                            user_data_dir:
                                super::super::remote_view::open::chromiumq::configured_profile_path(
                                    None,
                                )
                                .unwrap()
                                .into_os_string()
                                .into_string()
                                .unwrap(),
                            kind: agent_browser_service_model::BrowserProfileKind::Named,
                        },
                    );
                    store.save_profile_catalog(&catalog).unwrap();
                    let mut host = load_default_browser_session_host().unwrap();
                    let browser = host.state.browsers["fixture-browser"].clone();
                    if mode != "stream-warmup" {
                        let _ = host.manager().unwrap();
                        assert_eq!(host.effects.browser_is_live(&browser), Ok(true));
                    }
                    let socket_dir = crate::connection::get_socket_dir();
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(async {
                            match mode.as_str() {
                                "stream-status" => {
                                    compare_retained_stream_status(socket_dir, host).await
                                }
                                "stream-warmup" => {
                                    check_retained_stream_warmup(socket_dir, host, implicit_profile)
                                        .await
                                }
                                _ => check_retained_stream_viewer(socket_dir, host).await,
                            }
                        });
                    Ok(json!({"streamViewer": true}))
                }
                "continued-after-recovery" => {
                    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

                    use super::super::remote_view::open::chromiumq;

                    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
                    let mut catalog = store.load_profile_catalog().unwrap().catalog;
                    catalog.profiles.insert(
                        chromiumq::PROFILE.into(),
                        BrowserProfileCatalogEntry {
                            id: chromiumq::PROFILE.into(),
                            name: chromiumq::PROFILE.into(),
                            user_data_dir: chromiumq::configured_profile_path(None)
                                .unwrap()
                                .into_os_string()
                                .into_string()
                                .unwrap(),
                            kind: agent_browser_service_model::BrowserProfileKind::Named,
                        },
                    );
                    store.save_profile_catalog(&catalog).unwrap();

                    let mut host = load_default_browser_session_host().unwrap();
                    let browser = host.state.browsers["fixture-browser"].clone();
                    let _ = host.manager().unwrap();
                    assert_eq!(host.effects.browser_is_live(&browser), Ok(true));
                    let mut before_recovery = store.load_session_state().unwrap();
                    if expired {
                        // Simulate inactivity after loading the host, without sleeping or reaping.
                        let mut expired_state = before_recovery.clone();
                        expired_state
                            .sessions
                            .get_mut(SESSION)
                            .unwrap()
                            .expires_at_ms = 1;
                        if idle_closed {
                            expired_state
                                .idle_closed_browsers
                                .insert(browser.id.clone(), 2);
                        }
                        if zero_expired {
                            // Recovery would otherwise publish a new handoff for the current tab.
                            expired_state.remote_view_tab_handoffs.clear();
                        }
                        let mut writer = BrowserSessionSqliteStore::default_sqlite().unwrap();
                        writer
                            .compare_and_save_session_state(&before_recovery, &expired_state)
                            .unwrap();
                        before_recovery = expired_state;
                    }
                    let socket_dir = crate::connection::get_socket_path(SESSION)
                        .parent()
                        .unwrap()
                        .to_path_buf();
                    fs::write(
                        socket_dir.join("runtime-host.pid"),
                        std::process::id().to_string(),
                    )
                    .unwrap();
                    fs::write(
                        socket_dir.join("runtime-host.version"),
                        env!("CARGO_PKG_VERSION"),
                    )
                    .unwrap();
                    fs::write(
                        socket_dir.join("runtime-host.token"),
                        "public-synthetic-cache-auth",
                    )
                    .unwrap();
                    let flags = crate::flags::parse_flags(&["--session".into(), SESSION.into()]);
                    let list = crate::parse_cli_command(
                        &["tab".into(), "list".into(), "--verbose".into()],
                        &flags,
                        true,
                    )
                    .unwrap();
                    let batch = json!({"id":"post-recovery-list","action":"dependent_batch",
                        "commands":[list],"noLaunch":true,"bail":true,"includeTimings":true});
                    let mut navigate = crate::parse_cli_command(
                        &["open".into(), "https://fixture.example.test/page".into()],
                        &flags,
                        false,
                    )
                    .unwrap();
                    assert!(crate::apply_browser_session_manager_route(
                        &mut navigate,
                        &flags
                    ));
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    let results = runtime.block_on(async {
                        let fixture = crate::native::daemon::RetainedBrokerSocketFixture::new(
                            socket_dir,
                            "host-default",
                            host,
                        );
                        if cold_host {
                            *fixture.shared_host().lock().unwrap() = None;
                        }
                        if cold_binding_mismatch || cold_load_failure {
                            let database =
                                BrowserSessionSqliteStore::default_sqlite_path().unwrap();
                            let archive = fs::read_dir(database.parent().unwrap())
                                .unwrap()
                                .map(|entry| entry.unwrap().path())
                                .find(|path| {
                                    path.file_name()
                                        .unwrap()
                                        .to_string_lossy()
                                        .starts_with("migration-archive-")
                                })
                                .unwrap();
                            // The publisher only needs the database. Holding the archive
                            // makes the normal loader fail, so a binding refusal here also
                            // proves validation ran before the loader.
                            fs::rename(&archive, archive.with_file_name("held-fixture-archive"))
                                .unwrap();
                        }
                        let listener = tokio::net::UnixListener::bind(
                            crate::connection::get_socket_path(SESSION),
                        )
                        .unwrap();
                        let refresh_router = fixture.clone();
                        let refresh_server = tokio::spawn(async move {
                            let (socket, _) = listener.accept().await.unwrap();
                            refresh_router.serve(socket).await;
                        });
                        let child = tokio::task::spawn_blocking(move || {
                            let mode = if cold_binding_mismatch {
                                "recover-mismatched-binding"
                            } else {
                                "recover-registered"
                            };
                            let mut child = Command::new(std::env::current_exe().unwrap());
                            child.args(["--exact", &test, "--nocapture"]).env(CHILD_MODE, mode);
                            if zero_expired || zero_unexpired {
                                child.env("AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS", "0");
                            } else if renew_expired {
                                child.env("AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS", "120000");
                            }
                            child.output().unwrap()
                        })
                        .await
                        .unwrap();
                        let status = child.status.code();
                        let stdout = String::from_utf8(child.stdout).unwrap();
                        let payload = stdout
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("fixture-result=")
                                    .or_else(|| line.starts_with('{').then_some(line))
                            })
                            .unwrap();
                        let report: Value = serde_json::from_str(payload).unwrap();
                        if idle_closed || zero_expired {
                            assert_eq!(status, Some(2), "{report}");
                            if zero_expired {
                                assert!(report["error"].as_str().unwrap().starts_with(
                                    "browser_session_config_invalid:AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS:"
                                ), "{report}");
                                assert_eq!(store.load_session_state().unwrap(), before_recovery);
                                refresh_server.abort();
                            } else {
                                assert_eq!(report["error"], "chromiumq_attachment_worker_unverified:binding");
                                let after = store.load_session_state().unwrap();
                                assert_eq!(after.sessions, before_recovery.sessions);
                                refresh_server.await.unwrap();
                            }
                            return Vec::new();
                        }
                        assert_eq!(status, Some(if cold_load_failure { 2 } else { 0 }), "{report}");
                        if cold_binding_mismatch || cold_load_failure {
                            let suffix = if cold_binding_mismatch {
                                "binding"
                            } else {
                                "manager_owned"
                            };
                            assert_eq!(
                                report["error"],
                                format!("chromiumq_attachment_worker_unverified:{suffix}")
                            );
                            refresh_server.await.unwrap();
                            assert!(fixture.shared_host().lock().unwrap().is_none());
                            return Vec::new();
                        }
                        assert_eq!(report["sessionId"], SESSION);
                        assert_eq!(report["targetId"], "fixture-target");
                        assert_eq!(report["liveHandoffCount"], 1);
                        refresh_server.await.unwrap();
                        let saved = store.load_session_state().unwrap();
                        if renew_expired {
                            let session = &saved.sessions[SESSION];
                            assert!(session.expires_at_ms > current_unix_ms());
                            assert!(session.last_activity_at_ms > before_recovery.sessions[SESSION].last_activity_at_ms);
                            assert_eq!(session.expires_at_ms - session.last_activity_at_ms, 120_000);
                        } else {
                            assert_eq!(saved.sessions, before_recovery.sessions);
                        }

                        let (client, socket) = tokio::net::UnixStream::pair().unwrap();
                        let server = tokio::spawn(async move { fixture.serve(socket).await });
                        let mut client = tokio::io::BufReader::new(client);
                        let mut results = Vec::new();
                        for (lane, request) in [
                            ("unregistered-fixture", batch.clone()),
                            (SESSION, batch),
                            (SESSION, navigate),
                        ] {
                            let mut request = crate::runtime_host::attach_lane(request, lane);
                            request["_agentBrowserAuthToken"] =
                                json!("public-synthetic-cache-auth");
                            client
                                .write_all(format!("{request}\n").as_bytes())
                                .await
                                .unwrap();
                            let mut line = String::new();
                            tokio::time::timeout(
                                std::time::Duration::from_secs(30),
                                client.read_line(&mut line),
                            )
                            .await
                            .unwrap()
                            .unwrap();
                            results.push(serde_json::from_str::<Value>(&line).unwrap());
                        }
                        drop(client);
                        server.await.unwrap();
                        results
                    });
                    Ok(json!(results))
                }
                "recover" | "recover-unknown-override" => {
                    super::super::remote_view::open::chromiumq::recovery::publish_recovery(
                        "fixture-session",
                        (mode == "recover-unknown-override").then_some("unowned-handoff"),
                    )
                    .map(|(report, _)| report)
                }
                "runtime-new" | "runtime-close" => {
                    let action = if mode == "runtime-new" {
                        "browser_session_tab_new"
                    } else {
                        "browser_session_tab_close"
                    };
                    let mut host = load_default_browser_session_host().unwrap();
                    Ok(host
                        .handle_command(&json!({"action":action,"sessionName":"fixture-session"})))
                }
                "runtime-screenshot" => {
                    let mut host = load_default_browser_session_host().unwrap();
                    let path = PathBuf::from(std::env::var("HOME").unwrap()).join("fixture.png");
                    host.execute_managed_command(
                        "fixture-session",
                        &json!({"action":"screenshot","id":"fixture-shot","path":path}),
                    )
                    .map(|result| result.unwrap())
                }
                "restart-unresolved-tab" => {
                    let args = [
                        "agent-browser",
                        "--session",
                        SESSION,
                        "--json",
                        "tab",
                        "new",
                        "about:blank",
                    ]
                    .map(str::to_owned);
                    let flags = crate::flags::parse_flags(&args);
                    let mut command = crate::commands::parse_command(&args[4..], &flags).unwrap();
                    assert!(crate::apply_browser_session_manager_route(
                        &mut command,
                        &flags
                    ));
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(execute_shared_managed_command(
                            Arc::new(Mutex::new(None)),
                            SESSION.into(),
                            command,
                        ))
                        .map(|result| result.unwrap())
                }
                "restart-disposable-open" => {
                    let state = BrowserSessionSqliteStore::default_sqlite()
                        .unwrap()
                        .load_session_state()
                        .unwrap();
                    let workspace = TempDirectory::new();
                    let store = BrowserSessionJsonStore::new(&workspace.0);
                    store.save_session_state(&state).unwrap();
                    let mut host = BrowserSessionHost::load(
                        store,
                        BrowserSessionEffectAdapter::new(FixtureRuntime {
                            initial_tabs: true,
                            ..FixtureRuntime::default()
                        }),
                        &workspace.0.join("legacy.json"),
                        BrowserSessionHostConfig {
                            session_idle_timeout_ms: 300_000,
                            remote_view_desktops: Vec::new(),
                            default_disposable_policy: Some(BrowserDisposableProfilePolicy {
                                id: DEFAULT_DISPOSABLE_POLICY_ID.into(),
                                user_data_root: workspace
                                    .0
                                    .join("disposable")
                                    .to_string_lossy()
                                    .into_owned(),
                                cleanup_delay_ms: 60_000,
                                maximum_retained_profiles: 5,
                                maximum_total_bytes: 1024,
                            }),
                            exact_url_history_maximum_bytes: 1024,
                        },
                    )
                    .unwrap();
                    let response = host.handle_command(&json!({
                        "action":"browser_session_open","sessionName":SESSION
                    }));
                    Ok(json!({
                        "response":response,
                        "sessions":host.state().sessions.len(),
                        "browsers":host.state().browsers.len(),
                        "disposableProfiles":host.state().disposable_profiles.len()
                    }))
                }
                "reattach" => {
                    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
                    let state = store.load_session_state().unwrap();
                    let mut runtime =
                        BrowserManagerRuntime::start(BrowserManagerRuntimeConfig::default())
                            .unwrap();
                    runtime
                        .browser_is_live(&state.browsers["fixture-browser"])
                        .map(|live| json!({"live":live}))
                }
                "check" => super::super::remote_view::open::chromiumq::check(),
                "attach" => tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(execute_shared_remote_view_open(
                        Arc::new(Mutex::new(None)),
                        "chromiumq-entry".into(),
                        json!({"action":"remote_view_open","chromiumqOpenOrAttach":true}),
                    ))
                    .map(|result| result.unwrap()["chromiumqAttachment"].clone()),
                _ => panic!("unknown fixture mode"),
            };
            println!(
                "fixture-result={}",
                result.unwrap_or_else(|error| json!({"error":error}))
            );
            return;
        }

        struct FixtureBrowser(Child);
        impl Drop for FixtureBrowser {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let root = TempDirectory::new();
        let profile = root.0.join("fixture-profile");
        fs::create_dir(&profile).unwrap();
        let chrome = root.0.join("chrome");
        {
            let mut bash = fs::File::open("/bin/bash").unwrap();
            let mut executable = fs::File::create(&chrome).unwrap();
            std::io::copy(&mut bash, &mut executable).unwrap();
            executable
                .set_permissions(bash.metadata().unwrap().permissions())
                .unwrap();
            executable.sync_all().unwrap();
        }

        fn spawn_fixture_browser(command: &mut Command) -> std::io::Result<Child> {
            use std::io::ErrorKind::ExecutableFileBusy;

            // A concurrent fork can retain the copy's write fd until its child
            // execs, even though this fixture has already closed its own fd.
            let original = match command.spawn() {
                Err(error) if error.kind() == ExecutableFileBusy => error,
                result => return result,
            };
            for _ in 1..10 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                match command.spawn() {
                    Err(error) if error.kind() == ExecutableFileBusy => {}
                    result => return result,
                }
            }
            Err(original)
        }

        let mut command = Command::new(&chrome);
        command
            .args(["-c", "printf 'ready\n'; read -r", "chrome"])
            .arg(format!("--user-data-dir={}", profile.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut browser_process = FixtureBrowser(spawn_fixture_browser(&mut command).unwrap());
        let mut ready = String::new();
        BufReader::new(browser_process.0.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready.trim(), "ready");
        let pid = browser_process.0.id();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let endpoint = format!("ws://{address}/devtools/browser/fixture");
        fs::write(
            profile.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/fixture\n", address.port()),
        )
        .unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let mut inventory = fixture["inventory"].clone();
        inventory["desktops"][0]["viewing"] = json!({
            "lifecycleGeneration":7, "desktopId":"33333333-3333-4333-8333-333333333333",
            "generation":4, "publicRoute":"/1"
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = {
            let _entered = runtime.enter();
            tokio::net::TcpListener::from_std(listener).unwrap()
        };
        let reported_endpoint = endpoint.clone();
        let target_present = Arc::new(AtomicBool::new(true));
        let server_target_present = target_present.clone();
        let new_targets = Arc::new(AtomicUsize::new(0));
        let server_new_targets = new_targets.clone();
        let use_recovery_census = Arc::new(AtomicBool::new(false));
        let server_use_recovery_census = use_recovery_census.clone();
        let browser_pid = Arc::new(AtomicU32::new(pid));
        let server_browser_pid = browser_pid.clone();
        let commands = Arc::new(Mutex::new(Vec::<String>::new()));
        let server_commands = commands.clone();
        let runtime_targets = Arc::new(Mutex::new(std::collections::BTreeSet::<String>::new()));
        let server_runtime_targets = runtime_targets.clone();
        let drop_current_after_inventory = Arc::new(AtomicBool::new(false));
        let server_drop_current = drop_current_after_inventory.clone();
        let network = std::thread::spawn(move || {
            use futures_util::{SinkExt, StreamExt};
            use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
            use tokio_tungstenite::tungstenite::{
                handshake::derive_accept_key, protocol::Role, Message,
            };
            use tokio_tungstenite::WebSocketStream;

            let relationships: Value =
                serde_json::from_str(include_str!("chromiumq-retained-recovery.fixture.json"))
                    .unwrap();
            let mut created = 0_u32;
            let mut disconnect_first_worker = post_recovery;
            let mut fixture_page_url = "about:blank".to_owned();
            let mut png = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(2, 2)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            let png = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                png.into_inner(),
            );
            let jpeg = stream_viewer.then(|| {
                base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    retained_stream_fixture_jpeg(),
                )
            });
            let census_new_targets = server_new_targets.clone();
            let census_runtime_targets = server_runtime_targets.clone();
            let target_ids = move || {
                if server_use_recovery_census.load(Ordering::Relaxed) {
                    return serde_json::from_value(relationships["targets"].clone()).unwrap();
                }
                let mut targets = (1..=census_new_targets.load(Ordering::Relaxed))
                    .map(|index| format!("target-{index}"))
                    .collect::<Vec<_>>();
                if server_target_present.load(Ordering::Relaxed) {
                    targets.push("fixture-target".into());
                }
                targets.extend(census_runtime_targets.lock().unwrap().iter().cloned());
                targets
            };

            runtime.block_on(async {
                let mut retained_workers = tokio::task::JoinSet::new();
                loop {
                    let (socket, _) = listener.accept().await.unwrap();
                    let mut reader = tokio::io::BufReader::new(socket);
                    let mut request = String::new();
                    if reader.read_line(&mut request).await.unwrap() == 0 {
                        while let Some(worker) = retained_workers.join_next().await {
                            worker.unwrap();
                        }
                        return;
                    }
                    let mut header = String::new();
                    let mut content_length = 0;
                    let mut websocket_key = None;
                    loop {
                        header.clear();
                        if reader.read_line(&mut header).await.unwrap() == 0 {
                            return;
                        }
                        if header == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':') {
                            if name.eq_ignore_ascii_case("content-length") {
                                content_length = value.trim().parse().unwrap();
                            }
                            if name.eq_ignore_ascii_case("sec-websocket-key") {
                                websocket_key = Some(value.trim().to_owned());
                            }
                        }
                    }
                    if request.starts_with("GET /devtools/browser/fixture ") {
                        let target_ids = target_ids.clone();
                        let server_commands = server_commands.clone();
                        let server_browser_pid = server_browser_pid.clone();
                        let server_drop_current = server_drop_current.clone();
                        let server_new_targets = server_new_targets.clone();
                        let server_runtime_targets = server_runtime_targets.clone();
                        let png = png.clone();
                        let jpeg = jpeg.clone();
                        let mut page_url = fixture_page_url.clone();
                        let serve = async move {
                        let accept_key = derive_accept_key(websocket_key.unwrap().as_bytes());
                        reader.write_all(format!(
                            "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept_key}\r\n\r\n"
                        ).as_bytes()).await.unwrap();
                        let mut socket =
                            WebSocketStream::from_raw_socket(reader, Role::Server, None).await;
                        while let Some(Ok(Message::Text(command))) = socket.next().await {
                            let command: Value = serde_json::from_str(&command).unwrap();
                            let method = command["method"].as_str().unwrap();
                            server_commands.lock().unwrap().push(method.to_owned());
                            let result = match method {
                                "SystemInfo.getProcessInfo" => {
                                    let reported = server_browser_pid.load(Ordering::Relaxed);
                                    json!({"processInfo":[{"type":"browser","id":reported}]})
                                }
                                "Target.getTargets" => {
                                    let targets = target_ids();
                                    if server_drop_current.swap(false, Ordering::Relaxed) {
                                        server_new_targets.store(3, Ordering::Relaxed);
                                    }
                                    json!({
                                        "targetInfos": targets.into_iter().map(|id| json!({
                                            "targetId":id, "type":"page", "title":"Fixture", "url":"about:blank"
                                        })).collect::<Vec<_>>()
                                    })
                                }
                                "Target.attachToTarget" => json!({
                                    "sessionId":format!("cdp-{}", command["params"]["targetId"].as_str().unwrap())
                                }),
                                "Target.createTarget" => {
                                    created += 1;
                                    let id = format!("runtime-target-{created}");
                                    server_runtime_targets.lock().unwrap().insert(id.clone());
                                    json!({"targetId":id})
                                }
                                "Target.closeTarget" => {
                                    let id = command["params"]["targetId"].as_str().unwrap();
                                    assert!(server_runtime_targets.lock().unwrap().remove(id), "closed a peer target");
                                    json!({"success":true})
                                }
                                "Page.navigate" if post_recovery => {
                                    assert_eq!(command["sessionId"], "cdp-fixture-target");
                                    page_url = command["params"]["url"].as_str().unwrap().into();
                                    json!({"frameId":"fixture-frame"})
                                }
                                "Target.getTargetInfo" if post_recovery => json!({"targetInfo":{
                                    "targetId":"fixture-target","type":"page","title":"Fixture",
                                    "url":page_url,"attached":true,
                                }}),
                                "Page.getFrameTree" => json!({"frameTree":{"frame":{"id":"fixture-frame"}}}),
                                "Page.createIsolatedWorld" => json!({"executionContextId":37}),
                                "Runtime.evaluate" => {
                                    let expression = command["params"]["expression"].as_str().unwrap();
                                    if expression.contains("const changes") {
                                        json!({"result":{"type":"object","value":{"ok":true,"expected":[],"originals":[],"text":""}}})
                                    } else {
                                        json!({"result":{"type":"boolean","value":true}})
                                    }
                                }
                                "Page.captureScreenshot" => json!({"data":png}),
                                _ => json!({}),
                            };
                            socket.send(Message::Text(json!({
                                "id":command["id"], "result":result
                            }).to_string())).await.unwrap();
                            if let Some(jpeg) = &jpeg {
                                if method == "Page.startScreencast" {
                                    assert_eq!(command["sessionId"], "cdp-fixture-target");
                                    for (session, data, ack) in [
                                        ("cdp-peer-target", "not-the-active-page", 4),
                                        ("cdp-fixture-target", jpeg.as_str(), 5),
                                    ] {
                                        socket.send(Message::Text(json!({
                                            "method":"Page.screencastFrame","sessionId":session,
                                            "params":{"data":data,"sessionId":ack,"metadata":{"deviceWidth":2,"deviceHeight":2}}
                                        }).to_string())).await.unwrap();
                                    }
                                } else if method == "Page.screencastFrameAck" {
                                    assert_eq!(command["sessionId"], "cdp-fixture-target");
                                    assert_eq!(command["params"]["sessionId"], 5);
                                } else if method == "Page.stopScreencast" {
                                    assert_eq!(command["sessionId"], "cdp-fixture-target");
                                }
                            }
                            if method == "Browser.getVersion" && disconnect_first_worker {
                                disconnect_first_worker = false;
                                socket.close(None).await.unwrap();
                                break;
                            }
                        }
                            (created, disconnect_first_worker, page_url)
                        };
                        if warmup {
                            // The real read-only check opens HTTP inventory while
                            // the managed worker keeps its CDP websocket attached.
                            retained_workers.spawn(serve);
                        } else {
                            (created, disconnect_first_worker, fixture_page_url) = serve.await;
                        }
                        continue;
                    }
                    let body = match request.split_whitespace().nth(1) {
                        Some("/json/version") => json!({"webSocketDebuggerUrl":reported_endpoint}),
                        Some("/json/list") => json!(target_ids().into_iter()
                            .map(|id| json!({"id":id})).collect::<Vec<_>>()),
                        Some("/v1/consumer") => inventory.clone(),
                        _ => panic!("unexpected fixture request {request:?}"),
                    }.to_string();
                    if request.starts_with("POST ") {
                        let mut payload = vec![0; content_length];
                        reader.read_exact(&mut payload).await.unwrap();
                        let payload: Value = serde_json::from_slice(&payload).unwrap();
                        assert_eq!(payload["request"]["operation"], "inventory");
                    }
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()
                    );
                    reader.get_mut().write_all(response.as_bytes()).await.unwrap();
                }
            });
        });

        let config = if implicit_profile {
            root.0.join(".agent-browser/config.json")
        } else {
            root.0.join("config.json")
        };
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        let mut config_json = json!({
            "runtimeProfiles":{"baker-personal":{"userDataDir":profile}}
        });
        if implicit_profile {
            config_json["defaultRuntimeProfile"] = json!("different-profile");
            config_json["runtimeProfiles"]["different-profile"] =
                json!({"userDataDir":root.0.join("different-profile")});
        }
        fs::write(&config, config_json.to_string()).unwrap();

        let marker = root.0.join("unexpected-launch");
        let launcher = root.0.join("launcher");
        use std::os::unix::fs::PermissionsExt;
        fs::write(
            &launcher,
            "#!/bin/sh\ntouch \"$AB_LAUNCH_MARKER\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let child_in = |mode: &str, home: &Path| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child.env_clear();
            if implicit_profile {
                child.current_dir(home);
            } else {
                child.env("AGENT_BROWSER_CONFIG", &config);
            }
            child
                .args(["--exact", &test, "--nocapture"])
                .env("HOME", home)
                .env("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1")
                .env(CHILD_MODE, mode)
                // env_clear would otherwise drop the CI runner's debug stack budget.
                .env(
                    "RUST_MIN_STACK",
                    std::env::var("RUST_MIN_STACK").unwrap_or_else(|_| "16777216".into()),
                )
                .env("AB_CHROMIUMQ_FIXTURE_PID", pid.to_string())
                .env("AB_CHROMIUMQ_FIXTURE_CDP", &endpoint)
                .env("AGENT_BROWSER_SOCKET_DIR", &root.0)
                .env("AGENT_BROWSER_RUNTIME_HOST", "1")
                .env(
                    "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
                    format!("http://{address}"),
                )
                .env("AGENT_BROWSER_REMOTE_VIEW_POOL", "main")
                .env(
                    "AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN",
                    "https://fixture.example.test",
                )
                .env("AGENT_BROWSER_EXECUTABLE_PATH", &launcher)
                .env("AB_LAUNCH_MARKER", &marker)
                .output()
                .unwrap()
        };
        let call_in = |mode: &str, home: &Path| {
            let child = child_in(mode, home);
            assert!(
                child.status.success(),
                "{}{}",
                String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr)
            );
            let out = String::from_utf8(child.stdout).unwrap();
            serde_json::from_str::<Value>(
                out.lines()
                    .find_map(|line| line.strip_prefix("fixture-result="))
                    .unwrap(),
            )
            .unwrap()
        };
        let call = |mode| call_in(mode, &root.0);
        if missing_worker {
            assert_eq!(call("publish-before-restart"), json!({"published":true}));
            let child = child_in("recover-registered", &root.0);
            assert_eq!(child.status.code(), Some(2), "{child:?}");
            let stdout = String::from_utf8(child.stdout).unwrap();
            let failure: Value =
                serde_json::from_str(stdout.lines().find(|line| line.starts_with('{')).unwrap())
                    .unwrap();
            assert_eq!(
                failure["error"],
                "chromiumq_attachment_worker_unverified:socket"
            );
            assert!(!marker.exists());
            assert!(!root.0.join("runtime-host.sock").exists());
            assert_eq!(
                commands
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|method| *method == "Target.getTargets")
                    .count(),
                2,
                "failure must occur after the live inventory is verified twice"
            );
            drop(std::net::TcpStream::connect(address).unwrap());
            network.join().unwrap();
            return;
        }
        if compare_stream_status || warmup {
            assert_eq!(call("publish-before-restart"), json!({"published":true}));
            let mode = if warmup {
                "stream-warmup"
            } else {
                "stream-status"
            };
            assert_eq!(call(mode), json!({"streamViewer":true}));
            assert!(!marker.exists());
            assert!(!commands
                .lock()
                .unwrap()
                .iter()
                .any(|method| method == "Page.startScreencast"));
            drop(std::net::TcpStream::connect(address).unwrap());
            network.join().unwrap();
            return;
        }
        if stream_viewer {
            assert_eq!(call("publish-before-restart"), json!({"published":true}));
            assert_eq!(call("stream-viewer"), json!({"streamViewer":true}));
            let methods = commands.lock().unwrap();
            let capture_methods: Vec<_> = methods
                .iter()
                .map(String::as_str)
                .filter(|method| {
                    matches!(
                        *method,
                        "Page.startScreencast" | "Page.stopScreencast" | "Page.screencastFrameAck"
                    )
                })
                .collect();
            assert_eq!(
                capture_methods,
                [
                    "Page.startScreencast",
                    "Page.screencastFrameAck",
                    "Page.stopScreencast",
                    "Page.startScreencast",
                    "Page.screencastFrameAck",
                    "Page.stopScreencast",
                ]
            );
            assert!(!methods.iter().any(|method| method.starts_with("Input.")));
            drop(methods);
            assert!(!marker.exists());
            drop(std::net::TcpStream::connect(address).unwrap());
            network.join().unwrap();
            return;
        }
        if post_recovery {
            assert_eq!(call("publish-before-restart"), json!({"published":true}));
            let results = call("continued-after-recovery");
            assert!(
                !marker.exists(),
                "post-recovery request tried to launch a browser"
            );
            if cold_binding_mismatch || cold_load_failure || idle_closed || zero_expired {
                assert_eq!(results, json!([]));
                assert!(browser_process.0.try_wait().unwrap().is_none());
                drop(std::net::TcpStream::connect(address).unwrap());
                network.join().unwrap();
                return;
            }
            assert_eq!(results[0]["error"], "no_launch_session_absent", "{results}");
            assert_eq!(
                results[1]["data"]["results"][0]["result"]["tabs"][0]["targetId"], "fixture-target",
                "{results}"
            );
            assert_eq!(results[2]["success"], true, "{results}");
            assert_eq!(
                results[2]["browserSession"]["targetId"], "fixture-target",
                "{results}"
            );
            assert_eq!(
                results[2]["data"]["url"],
                "https://fixture.example.test/page"
            );
            let trace = commands.lock().unwrap();
            assert_eq!(
                trace
                    .iter()
                    .filter(|method| *method == "Page.navigate")
                    .count(),
                1
            );
            assert_eq!(
                trace
                    .iter()
                    .filter(|method| *method == "Target.activateTarget")
                    .count(),
                1
            );
            assert!(!trace
                .iter()
                .any(|method| matches!(method.as_str(), "Browser.close" | "Target.createTarget")));
            drop(trace);
            assert!(browser_process.0.try_wait().unwrap().is_none());
            assert!(runtime_targets.lock().unwrap().is_empty());
            // An empty request stops the fixture listener.
            drop(std::net::TcpStream::connect(address).unwrap());
            network.join().unwrap();
            return;
        }
        let unavailable_home = TempDirectory::new();
        let unavailable = |mode| call_in(mode, &unavailable_home.0);
        assert_eq!(
            unavailable("publish-before-restart"),
            json!({"published":true})
        );
        let unavailable_store =
            BrowserSessionSqliteStore::open(&unavailable_home.0.join(".agent-browser/service"))
                .unwrap();
        let initial = unavailable_store.load_session_state().unwrap();
        assert_eq!(initial.sessions.len(), 1);
        let check = unavailable("check");
        assert_eq!(check["action"], "attach", "{check}");
        target_present.store(false, Ordering::Relaxed);
        let unresolved = unavailable("restart-unresolved-tab");
        let fallback = unavailable("restart-disposable-open");
        target_present.store(true, Ordering::Relaxed);
        eprintln!("unresolved CLI tab={unresolved}; disposable open={fallback}");
        let after = unavailable_store.load_session_state().unwrap();
        assert_eq!(after.sessions, initial.sessions);
        assert_eq!(after.browsers, initial.browsers);
        assert_eq!(after.managed_tab_requests, initial.managed_tab_requests);
        assert_eq!(fallback["sessions"], 1, "{fallback}");
        assert_eq!(fallback["browsers"], 1, "{fallback}");
        assert_eq!(fallback["disposableProfiles"], 0, "{fallback}");
        for response in [&unresolved, &fallback["response"]] {
            let error = response["error"].as_str().unwrap_or_default();
            assert!(
                error.starts_with("chromiumq_attachment_unresolved"),
                "{response}"
            );
            assert!(error.contains("recover-attachment"), "{response}");
        }

        let managed_home = TempDirectory::new();
        let launched = call_in("managed-open", &managed_home.0);
        let _managed_store =
            BrowserSessionSqliteStore::open(&managed_home.0.join(".agent-browser/service"))
                .unwrap();
        let check = call_in("check", &managed_home.0);
        assert_eq!(check["action"], "attach", "launch={launched} check={check}");
        assert_eq!(check["session"], launched["browserSession"]["sessionId"]);
        assert_eq!(check["handoffId"], launched["browserSession"]["handoffId"]);

        let relaunch_home = TempDirectory::new();
        new_targets.store(1, Ordering::Relaxed);
        let relaunched = call_in("managed-reopen", &relaunch_home.0);
        let _relaunch_store =
            BrowserSessionSqliteStore::open(&relaunch_home.0.join(".agent-browser/service"))
                .unwrap();
        let check = call_in("check", &relaunch_home.0);
        assert_eq!(
            check["action"], "attach",
            "launch={relaunched} check={check}"
        );
        assert_eq!(check["session"], relaunched["browserSession"]["sessionId"]);
        assert_eq!(
            check["handoffId"],
            relaunched["browserSession"]["handoffId"]
        );
        assert_eq!(relaunched["activeSessionIds"], json!([check["session"]]));
        assert_eq!(relaunched["persistedPid"], pid);
        assert_ne!(relaunched["priorCdpPort"], json!(address.port()));
        assert_eq!(relaunched["workspaceCdpPort"], json!(address.port()));
        assert_eq!(check["cdpPort"], json!(address.port()));
        assert_eq!(
            relaunched["browserSession"]["browserId"],
            launched["browserSession"]["browserId"]
        );
        assert_eq!(
            relaunched["sessionHistory"],
            json!(["session:old-task:baker-personal:1"])
        );
        assert_eq!(relaunched["tabHistory"], json!(["old-target"]));
        use_recovery_census.store(true, Ordering::Relaxed);
        for mode in ["managed-retained-recovery", "managed-reconciled-recovery"] {
            let recovery_home = TempDirectory::new();
            let recovery = call_in(mode, &recovery_home.0);
            let _recovery_store =
                BrowserSessionSqliteStore::open(&recovery_home.0.join(".agent-browser/service"))
                    .unwrap();
            let check = call_in("check", &recovery_home.0);
            assert_eq!(check["action"], "attach", "launch={recovery} check={check}");
            assert_eq!(check["session"], recovery["browserSession"]["sessionId"]);
            assert_eq!(check["handoffId"], recovery["browserSession"]["handoffId"]);
            assert_eq!(recovery["activeSessionIds"], json!([check["session"]]));
            assert_eq!(
                recovery["sessionHistory"],
                json!([
                    "session:chromiumq-3:baker-personal:3",
                    "session:chromiumq-4:baker-personal:4"
                ])
            );
            assert_eq!(recovery["tabHistory"].as_array().unwrap().len(), 6);
        }
        use_recovery_census.store(false, Ordering::Relaxed);
        new_targets.store(0, Ordering::Relaxed);

        // The publisher exits after recording an exact managed launch while
        // the synthetic browser and its target remain available.
        assert_eq!(call("publish"), json!({"published":true}));
        let store =
            BrowserSessionSqliteStore::open(&root.0.join(".agent-browser/service")).unwrap();
        let check = call("check");
        assert_eq!(check["action"], "attach", "{check}");
        assert_eq!(check["worker"], "unavailable");
        assert_eq!(check["session"], "fixture-session");
        assert_eq!(check["handoffId"], HANDOFF);
        // A filesystem entry alone supplies no cache or liveness evidence.
        let socket_path = root.0.join("runtime-host.sock");
        let socket = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        assert_eq!(call("check")["worker"], "unknown");
        drop(socket);
        fs::remove_file(socket_path).unwrap();
        let first = call("attach");
        assert_eq!(first["status"], "attached", "{first}");
        assert_eq!(first, call("attach"));
        assert_eq!(first["pid"], pid);
        assert_eq!(first["sessionId"], "fixture-session");
        assert_eq!(first["handoffId"], HANDOFF);
        assert_eq!(first["viewerUrl"], "https://fixture.example.test/1");
        assert_eq!(call("tab-new-three")["currentTabId"], "tab-3");
        new_targets.store(3, Ordering::Relaxed);
        let published = store.load_session_state().unwrap();
        assert_eq!(published.remote_view_tab_handoffs.len(), 1);
        let check = call("check");
        assert_eq!(check["action"], "attach", "{check}");
        assert_eq!(check["pid"], pid);
        assert_eq!(check["session"], "fixture-session");
        assert_eq!(check["handoffId"], HANDOFF);
        assert_eq!(call("attach"), first);
        assert_eq!(call("reattach"), json!({"live":true}));
        target_present.store(false, Ordering::Relaxed);
        assert_eq!(
            call("attach")["error"],
            "chromiumq_managed_session_missing_or_ambiguous"
        );
        assert_eq!(
            call("check")["error"],
            "chromiumq_managed_session_missing_or_ambiguous"
        );
        assert_eq!(
            call("reattach")["error"],
            "chromiumq_managed_session_missing_or_ambiguous"
        );
        target_present.store(true, Ordering::Relaxed);

        // Isolate the broken registration from the fixture's original tests.
        // Its current page and four fallback pages survive every worker exit.
        let recovery_home = TempDirectory::new();
        let recover = |mode| call_in(mode, &recovery_home.0);
        assert_eq!(recover("publish")["published"], true);
        let mut recovery_store =
            BrowserSessionSqliteStore::open(&recovery_home.0.join(".agent-browser/service"))
                .unwrap();
        let initial = recovery_store.load_session_state().unwrap();
        let mut broken = initial.clone();
        for index in 1..=4 {
            let id = format!("fallback-tab-{index}");
            let mut tab = initial.tabs["fixture-tab"].clone();
            tab.id = id.clone();
            tab.target_id = format!("target-{index}");
            broken.tabs.insert(id.clone(), tab);
            if index == 4 {
                broken
                    .sessions
                    .get_mut("fixture-session")
                    .unwrap()
                    .current_tab_id = Some(id);
            } else {
                agent_browser_service_model::retain_remote_view_tab_handoff(
                    &mut broken,
                    &format!("fallback-link-{index}"),
                    "fixture-session",
                    &id,
                )
                .unwrap();
            }
        }
        recovery_store
            .compare_and_save_session_state(&initial, &broken)
            .unwrap();
        let mut expired = broken.clone();
        expired
            .sessions
            .get_mut("fixture-session")
            .unwrap()
            .expires_at_ms = 1;
        recovery_store
            .compare_and_save_session_state(&broken, &expired)
            .unwrap();
        // target-5 is a physical peer without an owner row.
        new_targets.store(5, Ordering::Relaxed);
        assert_eq!(
            recover("reattach")["error"],
            "chromiumq_managed_session_missing_or_ambiguous"
        );
        browser_pid.store(pid + 1, Ordering::Relaxed);
        assert_eq!(
            recover("recover")["error"],
            "chromiumq_attachment_binding_changed"
        );
        browser_pid.store(pid, Ordering::Relaxed);
        assert_eq!(
            recover("recover-unknown-override")["error"],
            "chromiumq_attachment_override_unverified"
        );
        // The second inventory still contains owned fallback targets.
        // Recovery must refuse to publish when the verified plan changes.
        drop_current_after_inventory.store(true, Ordering::Relaxed);
        assert_eq!(
            recover("recover")["error"],
            "chromiumq_attachment_binding_changed"
        );
        new_targets.store(5, Ordering::Relaxed);
        assert_eq!(recovery_store.load_session_state().unwrap(), expired);
        recovery_store
            .compare_and_save_session_state(&expired, &broken)
            .unwrap();

        commands.lock().unwrap().clear();
        let recovered = recover("recover");
        assert_eq!(recovered["targetId"], "target-4", "{recovered}");
        assert_eq!(recovered["retiredHandoffCount"], 4);
        assert_eq!(recovered["liveTargetCount"], 5);
        assert_eq!(
            commands.lock().unwrap().as_slice(),
            [
                "SystemInfo.getProcessInfo",
                "Target.getTargets",
                "SystemInfo.getProcessInfo",
                "Target.getTargets"
            ]
        );
        let repaired = recovery_store.load_session_state().unwrap();
        assert_eq!(repaired.tabs, broken.tabs);
        assert_eq!(repaired.browsers, broken.browsers);
        assert_eq!(repaired.sessions, broken.sessions);
        assert!(runtime_targets.lock().unwrap().is_empty());
        let id = recovered["handoffId"].as_str().unwrap();
        assert_eq!(
            repaired.remote_view_tab_handoffs[id].tab_id,
            "fallback-tab-4"
        );
        assert_eq!(recover("recover")["handoffId"], id);
        assert_eq!(recover("check")["pid"], pid);

        // Every call starts a fresh process, including the call immediately
        // after creating an unlinked tab while older tabs and links are live.
        for _ in 0..3 {
            let created = recover("runtime-new");
            assert_eq!(created["success"], true, "{created}");
            commands.lock().unwrap().clear();
            let shot = recover("runtime-screenshot");
            assert_eq!(
                shot["success"],
                true,
                "{shot}, CDP methods: {:?}",
                commands.lock().unwrap()
            );
            assert_eq!(
                shot["browserSession"]["targetId"],
                created["data"]["targetId"]
            );
        }
        let shot = image::open(recovery_home.0.join("fixture.png")).unwrap();
        assert_eq!((shot.width(), shot.height()), (2, 2));
        let created = recover("runtime-new");
        assert_eq!(created["success"], true, "{created}");
        assert_eq!(recover("reattach"), json!({"live":true}));
        for _ in 0..4 {
            let closed = recover("runtime-close");
            assert_eq!(closed["success"], true, "{closed}");
            assert_eq!(recover("reattach"), json!({"live":true}));
        }
        assert!(runtime_targets.lock().unwrap().is_empty());
        let settled = recovery_store.load_session_state().unwrap();
        assert_eq!(settled.tabs, broken.tabs);
        assert_eq!(settled.browsers, broken.browsers);
        assert_eq!(recover("check")["pid"], pid);

        for _ in 0..30 {
            let tab = recover("runtime-new");
            assert_eq!(tab["success"], true, "{tab}");
            let shot = recover("runtime-screenshot");
            assert_eq!(shot["success"], true, "{shot}");
            assert_eq!(shot["browserSession"]["targetId"], tab["data"]["targetId"]);
            let closed = recover("runtime-close");
            assert_eq!(closed["success"], true, "{closed}");
        }
        let settled = recovery_store.load_session_state().unwrap();
        assert_eq!(settled.sessions.len(), 1);
        assert_eq!(settled.browsers, broken.browsers);
        assert_eq!(settled.tabs, broken.tabs);
        assert!(settled.remote_view_tab_handoffs.contains_key(id));
        assert_eq!(recover("check")["pid"], pid);

        new_targets.store(3, Ordering::Relaxed);
        fs::write(
            profile.join("DevToolsActivePort"),
            format!("{}\n/devtools/browser/other\n", address.port()),
        )
        .unwrap();
        assert_eq!(
            call("attach")["error"],
            "chromiumq_process_identity_mismatch"
        );
        assert!(!marker.exists());
        assert_eq!(store.load_session_state().unwrap(), published);
        // An empty request stops the fixture listener.
        drop(std::net::TcpStream::connect(address).unwrap());
        network.join().unwrap();
    }

    #[cfg(target_os = "linux")]
    fn managed_chromiumq_fixture(
        pid: u32,
        endpoint: String,
        mode: &str,
    ) -> Result<serde_json::Value, String> {
        use agent_browser_service_model::{
            BrowserProfileKind, BrowserRecovery, BrowserTabSource, LaunchCustodyAdmission,
            RemoteViewFixedDesktop,
        };
        use serde_json::{json, Value};

        struct LaunchEffects {
            store: BrowserSessionSqliteStore,
            expected: BrowserSessionState,
            intent: BrowserLaunchIntent,
            pending: bool,
            launch: BrowserLaunch,
            target: String,
            recovery_targets: std::collections::BTreeMap<String, String>,
            reconcile: bool,
        }

        impl LaunchEffects {
            fn observe(
                &mut self,
                prior: Option<&ManagedBrowserInstance>,
            ) -> Result<BrowserLaunch, String> {
                self.intent.intent_id = uuid::Uuid::new_v4().to_string();
                let admission = match prior {
                    Some(browser) => self.store.admit_recovery_launch_intent(
                        &self.intent,
                        &self.expected,
                        browser,
                    ),
                    None => self.store.admit_launch_intent(&self.intent, &self.expected),
                };
                assert_eq!(admission.unwrap(), LaunchCustodyAdmission::New);
                self.store
                    .observe_launch_intent(&self.intent, &self.launch)
                    .unwrap();
                self.pending = true;
                Ok(self.launch.clone())
            }
        }

        impl BrowserSessionEffects for LaunchEffects {
            fn admits_ordinary_sessions(&self) -> bool {
                true
            }

            fn begin_operation(&mut self, expected: &BrowserSessionState) -> Result<(), String> {
                self.expected = expected.clone();
                Ok(())
            }

            fn pending_launch_intent(&self) -> Option<BrowserLaunchIntent> {
                self.pending.then(|| self.intent.clone())
            }

            fn acknowledge_launch_publication(&mut self) {
                self.pending = false;
            }

            fn remote_view_desktop_candidates(
                &mut self,
            ) -> Result<Option<Vec<RemoteViewDesktopCandidate>>, String> {
                Ok(Some(vec![RemoteViewDesktopCandidate {
                    desktop: self.launch.desktop.clone().unwrap(),
                    ready: true,
                }]))
            }

            fn select_browser_executable(&mut self, _: String) -> Result<(), String> {
                Ok(())
            }

            fn browser_is_live(
                &mut self,
                browser: &ManagedBrowserInstance,
            ) -> Result<bool, String> {
                Ok(browser.pid == self.launch.pid)
            }

            fn launch_browser(
                &mut self,
                _: &BrowserProfileCatalogEntry,
                _: Option<&RemoteViewFixedDesktop>,
            ) -> Result<BrowserLaunch, String> {
                self.observe(None)
            }

            fn reconcile_profile_browser(
                &mut self,
                profile: &BrowserProfileCatalogEntry,
                browser: Option<&ManagedBrowserInstance>,
                tabs: &[ManagedBrowserTab],
                navigation: &[agent_browser_service_model::BrowserNavigationRecord],
            ) -> Result<Option<BrowserRecovery>, String> {
                if self.reconcile {
                    assert!(tabs.is_empty());
                    assert!(navigation.is_empty());
                    return self
                        .recover_browser(
                            browser.expect("fixture retained row"),
                            profile,
                            tabs,
                            navigation,
                        )
                        .map(Some);
                }
                Ok(None)
            }

            fn recover_browser(
                &mut self,
                browser: &ManagedBrowserInstance,
                _: &BrowserProfileCatalogEntry,
                tabs: &[ManagedBrowserTab],
                _: &[agent_browser_service_model::BrowserNavigationRecord],
            ) -> Result<BrowserRecovery, String> {
                let launch = self.observe(Some(browser))?;
                Ok(BrowserRecovery {
                    launch,
                    target_ids: tabs
                        .iter()
                        .map(|tab| (tab.id.clone(), self.recovery_targets[&tab.id].clone()))
                        .collect(),
                })
            }

            fn close_browser(&mut self, _: &ManagedBrowserInstance) -> Result<(), String> {
                Ok(())
            }

            fn acquire_initial_tab(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &[String],
            ) -> Result<BrowserTabAcquisition, String> {
                Ok(BrowserTabAcquisition {
                    tab_id: self.target.clone(),
                    target_id: self.target.clone(),
                    source: BrowserTabSource::SessionInitial,
                })
            }

            fn create_tab(
                &mut self,
                _: &ManagedBrowserInstance,
            ) -> Result<BrowserTabAcquisition, String> {
                panic!("unexpected explicit tab creation")
            }

            fn close_tab(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
            ) -> Result<(), String> {
                panic!("unexpected tab close")
            }

            fn navigate(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
                _: &str,
            ) -> Result<(), String> {
                panic!("unexpected navigation")
            }

            fn focus_browser(
                &mut self,
                _: &ManagedBrowserInstance,
                _: Option<&ManagedBrowserTab>,
            ) -> Result<(), String> {
                Ok(())
            }

            fn allocate_disposable_profile(
                &mut self,
                _: &BrowserDisposableProfilePolicy,
                _: &str,
                _: &str,
            ) -> Result<BrowserProfileCatalogEntry, String> {
                panic!("unexpected disposable profile")
            }

            fn delete_disposable_profile(
                &mut self,
                _: &agent_browser_service_model::ManagedDisposableProfile,
            ) -> Result<(), String> {
                panic!("unexpected profile deletion")
            }
        }

        impl ManagedBrowserCommandEffects for LaunchEffects {
            fn execute_command(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
                _: &str,
                _: &str,
                _: &Value,
            ) -> Result<Value, String> {
                Ok(json!({"success": true}))
            }
        }

        let profile_id = super::super::remote_view::open::chromiumq::PROFILE;
        let profile = super::super::remote_view::open::chromiumq::configured_profile_path(None)?;
        let mut store = BrowserSessionSqliteStore::default_sqlite()?;
        let catalog = BrowserProfileCatalog {
            profiles: std::collections::BTreeMap::from([(
                profile_id.into(),
                BrowserProfileCatalogEntry {
                    id: profile_id.into(),
                    name: profile_id.into(),
                    user_data_dir: profile.to_string_lossy().into_owned(),
                    kind: BrowserProfileKind::Named,
                },
            )]),
            ..Default::default()
        };
        store.save_profile_catalog(&catalog)?;
        let mut state = store.load_session_state()?;
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let intent = BrowserLaunchIntent {
            intent_id: String::new(),
            profile_id: profile_id.into(),
            assignment: serde_json::from_value(fixture["assignment"].clone()).unwrap(),
        };
        let relationships: Value =
            serde_json::from_str(include_str!("chromiumq-retained-recovery.fixture.json")).unwrap();
        let reconcile = mode == "managed-reconciled-recovery";
        let replay = reconcile || mode == "managed-retained-recovery";
        let field = |row: &Value, key: &str| row[key].as_str().unwrap().to_owned();
        let browser_id = if replay {
            field(&relationships["launch"], "browserId")
        } else {
            "managed-fixture-browser".into()
        };
        let launch = BrowserLaunch {
            process_identity: crate::process_identity::capture_process_identity(pid, None, None),
            browser_id: browser_id.clone(),
            pid,
            cdp_endpoint: endpoint,
            desktop: Some(RemoteViewFixedDesktop {
                desktop_id: intent.assignment.desktop_id.clone(),
                generation: intent.assignment.generation,
                friendly_route_label: "fixture".into(),
            }),
        };
        let mut recovery_targets = std::collections::BTreeMap::new();
        if replay {
            let initial = state.clone();
            let launch_session = field(&relationships["launch"], "sessionId");
            let activity = current_unix_ms();
            state.next_session_sequence = 7;
            let mut active_session_ids = Vec::new();
            for (id, session) in relationships["sessions"].as_object().unwrap() {
                if *id == launch_session {
                    continue;
                }
                active_session_ids.push(id.clone());
                state.sessions.insert(
                    id.clone(),
                    serde_json::from_value(json!({
                        "id":id,"name":id.split(':').nth(1).unwrap(),"profileId":profile_id,
                        "browserId":browser_id,"createdAtMs":activity,"lastActivityAtMs":activity,
                        "expiresAtMs":u64::MAX,"currentTabId":session["currentTabId"]
                    }))
                    .unwrap(),
                );
            }
            for row in relationships["tabs"].as_array().unwrap() {
                if row["sessionId"] == launch_session {
                    continue;
                }
                let id = field(row, "id");
                recovery_targets.insert(id.clone(), field(row, "targetId"));
                let mut old = row.clone();
                old["targetId"] = json!(format!("prior-{id}"));
                old["createdAtMs"] = json!(activity);
                old["lastActivityAtMs"] = json!(activity);
                state.tabs.insert(id, serde_json::from_value(old).unwrap());
            }
            for row in relationships["handoffs"].as_array().unwrap() {
                if row["sessionId"] == launch_session {
                    continue;
                }
                let mut old = row.clone();
                old.as_object_mut().unwrap().remove("key");
                old["createdAtMs"] = json!(activity);
                state
                    .remote_view_tab_handoffs
                    .insert(field(row, "id"), serde_json::from_value(old).unwrap());
            }
            state.browsers.insert(
                browser_id.clone(),
                ManagedBrowserInstance {
                    id: browser_id,
                    profile_id: profile_id.into(),
                    pid: u32::MAX,
                    cdp_endpoint: launch.cdp_endpoint.clone(),
                    desktop: launch.desktop.clone(),
                    active_session_ids,
                },
            );
            let mut prior = intent.clone();
            prior.intent_id = uuid::Uuid::new_v4().to_string();
            let mut old_launch = launch.clone();
            old_launch.pid = u32::MAX;
            old_launch.process_identity = None;
            assert_eq!(
                store.admit_launch_intent(&prior, &initial).unwrap(),
                LaunchCustodyAdmission::New
            );
            store.observe_launch_intent(&prior, &old_launch).unwrap();
            store
                .publish_launch_intent(&prior, &initial, &state)
                .unwrap();
        }
        let executable = launch
            .process_identity
            .as_ref()
            .unwrap()
            .executable_path
            .clone()
            .unwrap();
        let mut host = BrowserSessionHost {
            persistence: store,
            effects: LaunchEffects {
                store: BrowserSessionSqliteStore::default_sqlite()?,
                expected: state.clone(),
                intent,
                pending: false,
                launch: launch.clone(),
                target: "fixture-target".into(),
                recovery_targets,
                reconcile,
            },
            catalog,
            state: state.clone(),
            persisted_state: state,
            manager_config: BrowserSessionManagerConfig::default(),
            instance_generation: uuid::Uuid::new_v4().to_string(),
            exact_url_history_maximum_bytes: 1024,
            native_use_cursor: 0,
            listed_tabs: Default::default(),
            retained_broker_runtime: None,
        };
        let command = json!({"action":"navigate", "profileId":profile_id, "url":"about:blank"});
        let mut prior_cdp_port = None;
        if mode == "managed-reopen" {
            use super::super::cdp::chrome::read_devtools_active_port;

            let (port, path) = read_devtools_active_port(&profile).unwrap();
            // The first launch belonged to a retired identity and a different port.
            let old_port = if port == 1 { 2 } else { port - 1 };
            host.effects.launch.cdp_endpoint = format!("ws://127.0.0.1:{old_port}{path}");
            host.effects.launch.pid = u32::MAX;
            host.effects.launch.process_identity = None;
            host.effects.target = "old-target".into();
            assert_eq!(
                host.execute_managed_command_inner("old-task", &command, Some(&executable), true)?
                    .unwrap()["success"],
                true
            );
            prior_cdp_port = Some(old_port);
            let (port, path) = read_devtools_active_port(&profile).unwrap();
            host.effects.launch = BrowserLaunch {
                cdp_endpoint: format!("ws://127.0.0.1:{port}{path}"),
                ..launch
            };
            host.effects.target = "fixture-target".into();
        }
        let mut result = if replay {
            use super::super::remote_view::open::chromiumq;
            let command = json!({
                "action":"navigate","chromiumqOpenOrAttach":true,"runtimeProfile":profile_id,
                "profile":profile,"sessionName":chromiumq::SESSION,
                "browserBuild":CHROMIUMQ_BUILD,"humanHandoff":true,"url":"about:blank"
            });
            assert!(!requests_native_chromiumq(&command));
            host.effects.target = field(&relationships["launch"], "targetId");
            host.execute_remote_view_managed_launch(chromiumq::SESSION, &command, true)?
                .unwrap()
        } else {
            host.execute_managed_command_inner("new-task", &command, Some(&executable), true)?
                .unwrap()
        };
        let (state, _) = host.persistence.load_workspace_snapshot()?;
        let browser = &state.browsers[result["browserSession"]["browserId"].as_str().unwrap()];
        result["activeSessionIds"] = json!(browser.active_session_ids);
        result["persistedPid"] = json!(browser.pid);
        if let Some(prior_port) = prior_cdp_port {
            let status = BrowserSessionSqliteStore::default_operational_status_read_only();
            let workspace_browser = &status["workspace"]["browsers"][&browser.id];
            assert!(workspace_browser.get("cdpEndpoint").is_none());
            assert_eq!(
                workspace_browser["activeSessionIds"],
                json!(browser.active_session_ids)
            );
            result["priorCdpPort"] = json!(prior_port);
            result["workspaceCdpPort"] = workspace_browser["cdpPort"].clone();
        }
        result["sessionHistory"] = json!(state
            .session_history
            .iter()
            .filter(|session| session.reason == SessionEndReason::BrowserUnresponsive)
            .map(|session| &session.id)
            .collect::<Vec<_>>());
        result["tabHistory"] = json!(state
            .tab_history
            .iter()
            .filter(|tab| tab.session_end_reason == Some(SessionEndReason::BrowserUnresponsive))
            .map(|tab| &tab.target_id)
            .collect::<Vec<_>>());
        result["persistedBindings"] = json!(browser
            .active_session_ids
            .iter()
            .map(|id| {
                let session = &state.sessions[id];
                let tab = session
                    .current_tab_id
                    .as_ref()
                    .and_then(|id| state.tabs.get(id));
                let handoffs = state.remote_view_tab_handoffs.values().filter(|handoff| handoff.session_id == *id)
                    .map(|handoff| json!({"id":handoff.id,"tabId":handoff.tab_id}))
                    .collect::<Vec<_>>();
                json!({"session":id,"tabId":session.current_tab_id,"targetId":tab.map(|tab| &tab.target_id),"handoffs":handoffs})
            })
            .collect::<Vec<_>>());
        Ok(result)
    }

    #[cfg(target_os = "linux")]
    fn publish_chromiumq_fixture(
        pid: u32,
        endpoint: String,
        target: &str,
        handoff: &str,
        session: &str,
    ) {
        use agent_browser_service_model::{RecordedProcessIdentity, RemoteViewFixedDesktop};
        use serde_json::{json, Value};

        let crate::process_identity::ProcessObservation::Observed(observed) =
            crate::process_identity::observe_process(pid)
        else {
            panic!("fixture browser identity missing");
        };

        let mut store = BrowserSessionSqliteStore::default_sqlite().unwrap();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let intent = BrowserLaunchIntent {
            intent_id: uuid::Uuid::new_v4().to_string(),
            profile_id: "baker-personal".into(),
            assignment: serde_json::from_value(fixture["assignment"].clone()).unwrap(),
        };
        let initial = store.load_session_state().unwrap();
        store.admit_launch_intent(&intent, &initial).unwrap();
        let launch = BrowserLaunch {
            process_identity: Some(RecordedProcessIdentity {
                pid,
                start_token: observed.start_token.unwrap(),
                executable_path: observed.executable_path,
                browser_family: observed.browser_family,
            }),
            browser_id: "fixture-browser".into(),
            pid,
            cdp_endpoint: endpoint,
            desktop: Some(RemoteViewFixedDesktop {
                desktop_id: intent.assignment.desktop_id.clone(),
                generation: intent.assignment.generation,
                friendly_route_label: "fixture".into(),
            }),
        };
        store.observe_launch_intent(&intent, &launch).unwrap();
        let mut published = initial.clone();
        published.browsers.insert(
            launch.browser_id.clone(),
            ManagedBrowserInstance {
                id: launch.browser_id,
                profile_id: intent.profile_id.clone(),
                pid,
                cdp_endpoint: launch.cdp_endpoint,
                desktop: launch.desktop,
                active_session_ids: vec![session.into()],
            },
        );
        published.sessions.insert(
            session.into(),
            serde_json::from_value(json!({
                "id":session,"name":session,"profileId":intent.profile_id,
                "browserId":"fixture-browser","createdAtMs":1,"lastActivityAtMs":1,
                "expiresAtMs":u64::MAX,"currentTabId":"fixture-tab"
            }))
            .unwrap(),
        );
        published.tabs.insert(
            "fixture-tab".into(),
            serde_json::from_value(json!({
                "id":"fixture-tab","browserId":"fixture-browser","sessionId":session,
                "targetId":target,"createdAtMs":1,"lastActivityAtMs":1
            }))
            .unwrap(),
        );
        published.remote_view_tab_handoffs.insert(
            handoff.into(),
            serde_json::from_value(json!({
                "id":handoff,"sessionId":session,"tabId":"fixture-tab","createdAtMs":1
            }))
            .unwrap(),
        );
        store
            .publish_launch_intent(&intent, &initial, &published)
            .unwrap();
    }

    #[tokio::test]
    async fn native_open_dry_run_leaves_existing_session_untouched() {
        let mut state = BrowserSessionState::default();
        state.sessions.insert(
            "fixture-session".into(),
            agent_browser_service_model::ManagedBrowserSession {
                restricted_instance: None,
                id: "fixture-session".into(),
                name: "existing-fixture".into(),
                profile_id: "fixture-profile".into(),
                browser_id: "fixture-browser".into(),
                created_at_ms: 1,
                last_activity_at_ms: 2,
                expires_at_ms: 3,
                current_tab_id: None,
            },
        );
        let host = effect_policy_fixture_host(state.clone(), BrowserProfileCatalog::default());
        let shared = std::sync::Arc::new(std::sync::Mutex::new(Some(host)));
        let result = execute_shared_remote_view_open(
            shared.clone(),
            "existing-fixture".into(),
            serde_json::json!({
                "action": "navigate",
                "url": "https://example.test/",
                "dryRun": true,
                "sessionName": "existing-fixture"
            }),
        )
        .await
        .expect("native dry-run should plan without consulting the session owner")
        .unwrap();
        assert_eq!(result["data"]["sessionName"], "existing-fixture");
        assert_eq!(
            result["data"]["desktopAssignment"]["state"],
            "pending_provider_acquire"
        );
        let host = shared.lock().unwrap();
        assert_eq!(host.as_ref().unwrap().state, state);
    }

    #[test]
    fn managed_binding_preserves_explicit_path_provenance() {
        use agent_browser_service_model::BrowserProfileKind;

        let name = "fixture-route";
        let path = crate::runtime_profile::runtime_profile_user_data_dir(name).unwrap();
        let mut catalog = BrowserProfileCatalog::default();
        catalog.profiles.insert(
            name.into(),
            BrowserProfileCatalogEntry {
                id: name.into(),
                name: name.into(),
                user_data_dir: path.to_str().unwrap().into(),
                kind: BrowserProfileKind::Named,
            },
        );
        let mut host = effect_policy_fixture_host(BrowserSessionState::default(), catalog);
        let named = serde_json::json!({"runtimeProfile": name});
        assert_eq!(
            host.managed_runtime_profile_for_command(&named)
                .unwrap()
                .as_deref(),
            Some(name)
        );
        for explicit in [
            serde_json::json!({"runtimeProfile": name, "profile": path}),
            serde_json::json!({"runtimeProfile": name, "params": {"profile": path}}),
        ] {
            assert_eq!(
                host.managed_runtime_profile_for_command(&explicit),
                Ok(None)
            );
        }
        host.catalog.profiles.get_mut(name).unwrap().user_data_dir =
            path.with_file_name("custom-data").to_str().unwrap().into();
        assert_eq!(
            host.managed_runtime_profile_for_command(&named)
                .unwrap_err(),
            "browser_session_managed_profile_path_mismatch"
        );
    }

    #[derive(Default)]
    struct FixtureRuntime {
        launches: usize,
        launch_attempts: std::rc::Rc<std::cell::Cell<usize>>,
        live: bool,
        attachment_required: bool,
        attached: bool,
        next_tab: usize,
        pending_intent: Option<BrowserLaunchIntent>,
        initial_tabs: bool,
        navigation_failure: bool,
        navigation_attempts: std::rc::Rc<std::cell::Cell<u32>>,
        acknowledgements: std::rc::Rc<std::cell::Cell<u32>>,
        owner_url_observations: std::rc::Rc<std::cell::Cell<u32>>,
        restricted_commands: Option<std::rc::Rc<std::cell::RefCell<Vec<serde_json::Value>>>>,
        restricted_browser_dead: std::rc::Rc<std::cell::Cell<bool>>,
        restricted_launches: Vec<String>,
        restricted_url: std::rc::Rc<std::cell::RefCell<Option<String>>>,
        restricted_screenshot_failure: std::rc::Rc<std::cell::Cell<Option<&'static str>>>,
        restricted_capture_paths: std::rc::Rc<std::cell::RefCell<Vec<PathBuf>>>,
    }

    impl BrowserRuntimeDriver for FixtureRuntime {
        fn observe_owned_target_url(
            &mut self,
            _browser: &ManagedBrowserInstance,
            _tab: &ManagedBrowserTab,
        ) -> Result<String, String> {
            self.owner_url_observations
                .set(self.owner_url_observations.get() + 1);
            Ok(self
                .restricted_url
                .borrow()
                .clone()
                .unwrap_or_else(|| "https://example.test/original".into()))
        }
        fn pending_launch_intent(&self) -> Option<BrowserLaunchIntent> {
            self.pending_intent.clone()
        }
        fn acknowledge_launch_publication(&mut self) {
            if self.pending_intent.take().is_some() {
                self.acknowledgements.set(self.acknowledgements.get() + 1);
            }
        }
        fn browser_is_live(&mut self, _browser: &ManagedBrowserInstance) -> Result<bool, String> {
            self.attached = self.live;
            Ok(self.live)
        }

        fn launch_browser(
            &mut self,
            profile: &BrowserProfileCatalogEntry,
            desktop: Option<&agent_browser_service_model::RemoteViewFixedDesktop>,
        ) -> Result<BrowserLaunch, String> {
            self.launches += 1;
            self.launch_attempts.set(self.launch_attempts.get() + 1);
            Ok(BrowserLaunch {
                process_identity: None,
                browser_id: format!("browser:{}:{}", profile.id, self.launches),
                pid: 4242,
                cdp_endpoint: "ws://127.0.0.1:9422/devtools/browser/test".to_string(),
                desktop: desktop.cloned(),
            })
        }

        fn launch_restricted_browser(
            &mut self,
            profile: &BrowserProfileCatalogEntry,
        ) -> Result<BrowserLaunch, String> {
            let launch = self.launch_browser(profile, None)?;
            self.restricted_launches.push(launch.browser_id.clone());
            Ok(launch)
        }

        fn restricted_browser_is_headless(&mut self, browser: &ManagedBrowserInstance) -> bool {
            !self.restricted_browser_dead.get()
                && browser.desktop.is_none()
                && self.restricted_launches.contains(&browser.id)
        }

        fn close_browser(&mut self, _browser: &ManagedBrowserInstance) -> Result<(), String> {
            Ok(())
        }

        fn acquire_initial_tab(
            &mut self,
            browser: &ManagedBrowserInstance,
            _attributed_target_ids: &[String],
        ) -> Result<BrowserTabAcquisition, String> {
            if self.initial_tabs {
                let mut tab = self.create_tab(browser)?;
                tab.source = agent_browser_service_model::BrowserTabSource::SessionInitial;
                return Ok(tab);
            }
            Err("unused".to_string())
        }

        fn create_tab(
            &mut self,
            _browser: &ManagedBrowserInstance,
        ) -> Result<BrowserTabAcquisition, String> {
            self.next_tab += 1;
            Ok(BrowserTabAcquisition {
                tab_id: format!("tab-{}", self.next_tab),
                target_id: format!("target-{}", self.next_tab),
                source: agent_browser_service_model::BrowserTabSource::ExplicitNew,
            })
        }

        fn create_marked_tab(
            &mut self,
            browser: &ManagedBrowserInstance,
            _marker: &str,
        ) -> Result<BrowserTabAcquisition, String> {
            self.create_tab(browser)
        }

        fn close_tab(
            &mut self,
            _browser: &ManagedBrowserInstance,
            _tab: &ManagedBrowserTab,
        ) -> Result<(), String> {
            Ok(())
        }

        fn navigate(
            &mut self,
            _browser: &ManagedBrowserInstance,
            _tab: &ManagedBrowserTab,
            _url: &str,
        ) -> Result<(), String> {
            self.navigation_attempts
                .set(self.navigation_attempts.get() + 1);
            if self.navigation_failure {
                return Err("synthetic_navigation_outcome_unknown".into());
            }
            Ok(())
        }

        fn focus_browser(
            &mut self,
            _browser: &ManagedBrowserInstance,
            _tab: Option<&ManagedBrowserTab>,
        ) -> Result<(), String> {
            Ok(())
        }

        fn execute_command(
            &mut self,
            browser: &ManagedBrowserInstance,
            tab: &ManagedBrowserTab,
            session_id: &str,
            session_name: &str,
            command: &serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            if self.attachment_required && !self.attached {
                return Err("browser_session_runtime_browser_missing".into());
            }
            if let Some(commands) = &self.restricted_commands {
                commands.borrow_mut().push(command.clone());
            }
            if command["action"] == "screenshot" {
                let path = PathBuf::from(command["path"].as_str().unwrap());
                self.restricted_capture_paths
                    .borrow_mut()
                    .push(path.clone());
                if let Some(error) = self.restricted_screenshot_failure.get() {
                    return Ok(serde_json::json!({"success":false,"error":error}));
                }
                fs::write(&path, b"\x89PNG\r\n\x1a\n").unwrap();
                return Ok(serde_json::json!({"success":true,"data":{"path":path}}));
            }
            Ok(serde_json::json!({
                "id": command.get("id").cloned().unwrap_or_default(),
                "success": true,
                "data": {
                    "browserId": browser.id,
                    "tabId": tab.id,
                    "targetId": tab.target_id,
                    "sessionId": session_id,
                    "sessionName": session_name,
                    "action": command.get("action").cloned().unwrap_or_default(),
                }
            }))
        }
    }

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "agent-browser-session-host-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn retained_owner_admission_fixture(
        directory: &TempDirectory,
    ) -> (
        BrowserSessionHost<BrowserSessionJsonStore, BrowserSessionEffectAdapter<FixtureRuntime>>,
        super::super::retained_owner_admission::Request,
    ) {
        let (request, state, catalog) = super::super::retained_owner_admission::tests::fixture();
        let store = BrowserSessionJsonStore::new(&directory.0);
        store.save_session_state(&state).unwrap();
        let host = BrowserSessionHost {
            persistence: store,
            effects: BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                ..FixtureRuntime::default()
            }),
            catalog,
            state: state.clone(),
            persisted_state: state,
            manager_config: BrowserSessionManagerConfig {
                session_idle_timeout_ms: 300000,
                remote_view_desktops: vec![],
            },
            instance_generation: uuid::Uuid::new_v4().to_string(),
            exact_url_history_maximum_bytes: 1024,
            native_use_cursor: 0,
            listed_tabs: Default::default(),
            retained_broker_runtime: None,
        };
        (host, request)
    }

    #[test]
    fn restricted_owner_enforces_binding_limit_paths_and_cleanup() {
        use serde_json::json;
        let directory = TempDirectory::new();
        let legacy = directory.0.join("state.json");
        fs::write(&legacy, "{}").unwrap();
        let observations = std::rc::Rc::new(std::cell::Cell::new(0));
        let capture_paths = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let observed_url =
            std::rc::Rc::new(std::cell::RefCell::new(Some("about:blank".to_owned())));
        let screenshot_failure = std::rc::Rc::new(std::cell::Cell::new(None));
        let commands = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let browser_dead = std::rc::Rc::new(std::cell::Cell::new(false));
        let launches = std::rc::Rc::new(std::cell::Cell::new(0));
        let fixture = FixtureRuntime {
            live: true,
            initial_tabs: true,
            owner_url_observations: observations.clone(),
            restricted_capture_paths: capture_paths.clone(),
            restricted_commands: Some(commands.clone()),
            restricted_browser_dead: browser_dead.clone(),
            launch_attempts: launches.clone(),
            restricted_url: observed_url.clone(),
            restricted_screenshot_failure: screenshot_failure.clone(),
            ..Default::default()
        };
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: vec![agent_browser_service_model::RemoteViewDesktopCandidate {
                desktop: agent_browser_service_model::RemoteViewFixedDesktop {
                    desktop_id: "fixture-desktop".into(),
                    generation: 1,
                    friendly_route_label: "fixture".into(),
                },
                ready: true,
            }],
            default_disposable_policy: Some(BrowserDisposableProfilePolicy {
                id: "default".into(),
                user_data_root: directory.0.join("profiles").to_string_lossy().into_owned(),
                cleanup_delay_ms: 0,
                maximum_retained_profiles: 10,
                maximum_total_bytes: 1024 * 1024,
            }),
            exact_url_history_maximum_bytes: 1024 * 1024,
        };
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(fixture),
            &legacy,
            config,
        )
        .unwrap();
        let rule_source = crate::mcp::restricted::rule_source().unwrap();
        let first = uuid::Uuid::new_v4().to_string();
        let second = uuid::Uuid::new_v4().to_string();
        let command = |tool: &str, instance: &str, args: serde_json::Value| {
            json!({"id":uuid::Uuid::new_v4().to_string(),"action":"browser_session_restricted",
                "tool":tool,"instance":instance,"arguments":args,"allowedOrigins":[],
                "sanitizerRules":rule_source,"requireHeadless":true})
        };
        let open = |instance: &str, key: &str| {
            command(
                "browser_open",
                instance,
                json!({"taskKey":key,"taskName":"fixture","url":"about:blank"}),
            )
        };
        let a = host.handle_command(&open(&first, "shared-key"));
        assert_eq!(a["success"], true, "{a}");
        let a_id = a["data"]["taskId"].as_str().unwrap();
        let replay = host.handle_command(&open(&first, "shared-key"));
        assert_eq!(replay["data"]["taskId"], a_id);
        let b = host.handle_command(&open(&second, "shared-key"));
        assert_eq!(b["success"], true, "{b}");
        let b_id = b["data"]["taskId"].as_str().unwrap();
        assert_ne!(a_id, b_id);
        assert_ne!(
            host.state.sessions[a_id].profile_id,
            host.state.sessions[b_id].profile_id
        );
        assert_ne!(
            host.state.sessions[a_id].browser_id,
            host.state.sessions[b_id].browser_id
        );
        assert!(host
            .state
            .browsers
            .values()
            .all(|browser| browser.desktop.is_none()));
        let third = host.handle_command(&open(&first, "third"));
        assert_eq!(third["error"], "restricted_task_limit");
        let before = observations.get();
        for (tool, extra) in [
            ("browser_navigate", json!({"url":"about:blank"})),
            ("browser_snapshot", json!({})),
            ("browser_screenshot", json!({})),
            ("browser_click", json!({"selector":"#button"})),
            (
                "browser_fill",
                json!({"selector":"#input","value":"fixture"}),
            ),
            ("browser_tab", json!({"operation":"list"})),
            ("browser_close", json!({})),
        ] {
            for id in [b_id, "missing"] {
                let mut args = extra.clone();
                args["taskId"] = json!(id);
                let denied = host.handle_command(&command(tool, &first, args));
                assert_eq!(denied["error"], "restricted_task_not_owned", "{denied}");
            }
        }
        assert_eq!(observations.get(), before);

        let new_tab = command(
            "browser_tab",
            &first,
            json!({"taskId":a_id,"operation":"new","tabKey":"one","url":"about:blank"}),
        );
        let created = host.handle_command(&new_tab);
        assert_eq!(created["success"], true, "{created}");
        let tab_id = created["data"]["tabId"].as_str().unwrap();
        assert_ne!(tab_id, a["data"]["tabId"]);
        let tab_replay = host.handle_command(&new_tab);
        assert_eq!(tab_replay["data"]["tabId"], tab_id, "{tab_replay}");
        let selected = host.handle_command(&command(
            "browser_tab",
            &first,
            json!({"taskId":a_id,"operation":"select","tabId":a["data"]["tabId"]}),
        ));
        assert_eq!(selected["success"], true, "{selected}");
        let closed_tab = host.handle_command(&command(
            "browser_tab",
            &first,
            json!({"taskId":a_id,"operation":"close","tabId":tab_id}),
        ));
        assert_eq!(closed_tab["data"]["closedTabId"], tab_id, "{closed_tab}");
        assert_eq!(
            host.state.sessions[a_id].current_tab_id.as_deref(),
            a["data"]["tabId"].as_str()
        );

        for (action, fields) in [
            ("snapshot", json!({"selector":"#section"})),
            ("screenshot", json!({"fullPage":true,"annotate":true})),
            ("click", json!({"selector":"#button"})),
            ("fill", json!({"selector":"#input","value":"fixture"})),
        ] {
            let mut args = fields.clone();
            args["taskId"] = json!(a_id);
            let request = command(&format!("browser_{action}"), &first, args);
            let reply = host.handle_command(&request);
            assert_eq!(reply["success"], true, "{reply}");
            let written = commands.borrow();
            let sent = written.last().unwrap();
            assert_eq!(sent["action"], action);
            assert_eq!(
                sent["targetId"],
                host.state.tabs[a["data"]["tabId"].as_str().unwrap()].target_id
            );
            assert_eq!(sent["serviceName"], "agent-harness");
            assert_eq!(sent["agentName"], "harness-chat");
            assert!(
                sent.get("noLaunch").is_none(),
                "{action} must use the managed worker's normal page dispatch"
            );
            for (name, value) in fields.as_object().unwrap() {
                assert_eq!(&sent[name], value);
            }
            drop(written);
            let attempted = commands.borrow().len();
            let launched = launches.get();
            browser_dead.set(true);
            let refused = host.handle_command(&request);
            assert_eq!(refused["error"], "restricted_task_not_owned");
            assert_eq!(commands.borrow().len(), attempted);
            assert_eq!(launches.get(), launched);
            browser_dead.set(false);
        }
        let screenshot = command("browser_screenshot", &first, json!({"taskId":a_id}));
        let verified = host.handle_command(&screenshot);
        assert_eq!(verified["data"]["image"], "iVBORw0KGgo=");
        assert_eq!(verified["data"]["sizeBytes"], 8);
        assert!(verified["data"].get("path").is_none());
        for code in [
            "sanitize_failed:dom_redaction",
            "sanitize_inconclusive:ocr_inconclusive",
        ] {
            screenshot_failure.set(Some(code));
            let denied = host.handle_command(&screenshot);
            assert_eq!(denied["error"], code);
            assert!(denied.get("data").is_none());
        }
        assert!(capture_paths
            .borrow()
            .iter()
            .all(|path| !path.parent().unwrap().exists()));
        *observed_url.borrow_mut() = Some("file:///private".into());
        let before = capture_paths.borrow().len();
        let denied = host.handle_command(&screenshot);
        assert_eq!(denied["error"], "restricted_address_unavailable");
        assert_eq!(capture_paths.borrow().len(), before);
        let cleaned = host.handle_command(&command("cleanup", &first, json!({})));
        assert_eq!(cleaned["success"], true, "{cleaned}");
        assert!(!host.state.sessions.contains_key(a_id));
        assert!(host.state.sessions.contains_key(b_id));

        // Emulate an old build reading and rewriting the ordinary v1 document.
        let mut encoded = serde_json::to_value(&host.state).unwrap();
        assert_eq!(encoded["sessions"][b_id]["restrictedInstance"], second);
        encoded["sessions"][b_id]
            .as_object_mut()
            .unwrap()
            .remove("restrictedInstance");
        let ordinary: BrowserSessionState = serde_json::from_value(encoded).unwrap();
        host.persistence.save_session_state(&ordinary).unwrap();
        let refused =
            host.handle_command(&command("browser_close", &second, json!({"taskId":b_id})));
        assert_eq!(refused["error"], "restricted_task_not_owned");
        assert!(host.state.sessions.contains_key(b_id));
    }

    #[test]
    fn retained_owner_admission_host_joins_real_repository_and_http_without_launch_or_history_reset(
    ) {
        use super::super::service_store::{
            JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
        };
        let directory = TempDirectory::new();
        let (mut host, request) = retained_owner_admission_fixture(&directory);
        let original = host.state.clone();
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let result = host
            .admit_retained_service(
                &request,
                &repository,
                &directory.0.join("admissions"),
                |_, _| Ok(()),
                || 1000000,
            )
            .unwrap();
        assert_eq!(result["state"], "ADMITTED_AT_RECORDED_TIME");
        let state = repository.load_snapshot().unwrap();
        assert_eq!(state.browsers.len(), 1);
        assert_eq!(state.tabs.len(), 1);
        let response =
            super::super::browser_navigation::managed_observation::service_browsers_response(
                &state,
                Some(&host.state),
                1000000,
            );
        assert_eq!(
            response["browsers"][0]["tabHandles"][0]["logicalSessionName"],
            request.session_name
        );
        let mut expected = original;
        let session = expected.sessions.get_mut(&request.session_id).unwrap();
        session.last_activity_at_ms = 1000000;
        session.expires_at_ms = request.expires_at_ms;
        assert_eq!(
            host.state, expected,
            "no old task, target, history or once state may change"
        );
        assert!(host
            .admit_retained_service(
                &request,
                &repository,
                &directory.0.join("admissions"),
                |_, _| Ok(()),
                || 1000000
            )
            .is_err());
        let readback = super::super::retained_owner_admission::inspect(
            &directory.0.join("admissions"),
            &request.admission_id,
        )
        .unwrap();
        assert_eq!(readback["state"], "COMPLETED");
        assert_eq!(readback["freshAuthority"], false);
    }

    #[test]
    fn retained_owner_admission_continuation_is_receivable_with_coherent_finite_leases() {
        use super::super::{
            retained_owner_admission as admission,
            service_store::{
                JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
            },
        };
        use sha2::{Digest, Sha256};
        let directory = TempDirectory::new();
        let (mut host, original) = retained_owner_admission_fixture(&directory);
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let root = directory.0.join("admissions");
        host.admit_retained_service(&original, &repository, &root, |_, _| Ok(()), || 1000000)
            .unwrap();
        let old_files: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        let terminal =
            std::fs::read(root.join(format!("{}.terminal.json", original.admission_id))).unwrap();
        let mut value = serde_json::to_value(&original).unwrap();
        value["schemaVersion"] = serde_json::json!(admission::CONTINUATION_SCHEMA);
        value["admissionId"] = serde_json::json!("synthetic-continuation-001");
        value["originalAdmissionId"] = serde_json::json!(original.admission_id);
        value["originalTerminalSha256"] =
            serde_json::json!(format!("{:x}", Sha256::digest(&terminal)));
        value["expiresAtMs"] = serde_json::json!(1600000);
        let request = admission::Request::parse(value).unwrap();
        let mut expected_native = host.persisted_state.clone();
        let expired_native = expected_native.clone();
        let result = host
            .admit_retained_service(&request, &repository, &root, |_, _| Ok(()), || 1300001)
            .unwrap();
        assert_eq!(
            result["schemaVersion"],
            "agent-browser.retained-owner-admission-continuation-result.v1"
        );
        assert_eq!(result["originalAdmissionId"], original.admission_id);
        let command = serde_json::json!({"serviceTabHandle":result["serviceTabHandle"]});
        use super::super::guarded_broker::retained::Selection;
        assert!(
            Selection::from_state(
                &expired_native,
                &host.catalog,
                &request.session_name,
                &command,
                1300001
            )
            .is_err(),
            "expired native lease remains refused"
        );
        Selection::from_state(
            &host.state,
            &host.catalog,
            &request.session_name,
            &command,
            1300001,
        )
        .expect("continued admission must pass actual native broker selection");
        assert!(
            Selection::from_state(
                &host.state,
                &host.catalog,
                &request.session_name,
                &command,
                request.expires_at_ms
            )
            .is_err(),
            "new finite expiry remains enforced"
        );
        let session = expected_native
            .sessions
            .get_mut(&request.session_id)
            .unwrap();
        session.last_activity_at_ms = 1300001;
        session.expires_at_ms = request.expires_at_ms;
        assert_eq!(
            host.persisted_state, expected_native,
            "only selected finite lease bookkeeping changes"
        );
        assert_eq!(host.state, expected_native);
        for (path, bytes) in old_files {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        let state = repository.load_snapshot().unwrap();
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.browsers.len(), 1);
        assert_eq!(state.tabs.len(), 1);
        assert_eq!(
            state.sessions[&request.session_id].expires_at.as_deref(),
            Some("1970-01-01T00:26:40+00:00")
        );
        assert!(host
            .admit_retained_service(&request, &repository, &root, |_, _| Ok(()), || 1600001)
            .is_err());
        let readback = admission::inspect(&root, &request.admission_id).unwrap();
        assert_eq!(readback["state"], "COMPLETED");
        assert_eq!(readback["freshAuthority"], false);
    }

    #[test]
    fn retained_owner_admission_successor_preserves_parent_and_is_receivable() {
        use super::super::{
            guarded_broker::retained::Selection,
            retained_owner_admission as admission,
            service_store::{
                JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
            },
        };
        use sha2::{Digest, Sha256};
        let directory = TempDirectory::new();
        let (mut host, original) = retained_owner_admission_fixture(&directory);
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let root = directory.0.join("admissions");
        host.admit_retained_service(&original, &repository, &root, |_, _| Ok(()), || 1000000)
            .unwrap();
        let original_terminal =
            std::fs::read(root.join(format!("{}.terminal.json", original.admission_id))).unwrap();
        let mut value = serde_json::to_value(&original).unwrap();
        value["schemaVersion"] = serde_json::json!(admission::CONTINUATION_SCHEMA);
        value["admissionId"] = serde_json::json!("synthetic-continuation-001");
        value["originalAdmissionId"] = serde_json::json!(original.admission_id);
        value["originalTerminalSha256"] =
            serde_json::json!(format!("{:x}", Sha256::digest(&original_terminal)));
        value["expiresAtMs"] = serde_json::json!(1600000);
        let continuation = admission::Request::parse(value.clone()).unwrap();
        host.admit_retained_service(&continuation, &repository, &root, |_, _| Ok(()), || 1300001)
            .unwrap();
        let parent_terminal =
            std::fs::read(root.join(format!("{}.terminal.json", continuation.admission_id)))
                .unwrap();
        let parent_digest = format!("{:x}", Sha256::digest(&parent_terminal));
        let parent_files: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let bytes = std::fs::read(&path).unwrap();
                (path, bytes)
            })
            .collect();
        let mut expected_native = host.persisted_state.clone();
        let expired_native = expected_native.clone();
        value["schemaVersion"] =
            serde_json::json!("agent-browser.retained-owner-admission-successor-request.v1");
        value["admissionId"] = serde_json::json!("synthetic-successor-001");
        value["expiresAtMs"] = serde_json::json!(1900000);
        value["successor"] = serde_json::json!({
            "parentAdmissionId":continuation.admission_id,
            "parentTerminalSha256":parent_digest,
            "nextUseId":"synthetic-receiving-use-001"
        });
        let request = admission::Request::parse(value).unwrap();
        let result = host
            .admit_retained_service(&request, &repository, &root, |_, _| Ok(()), || 1600001)
            .unwrap();
        assert_eq!(
            result["schemaVersion"],
            "agent-browser.retained-owner-admission-successor-result.v1"
        );
        assert_eq!(result["originalAdmissionId"], original.admission_id);
        assert_eq!(result["parentAdmissionId"], continuation.admission_id);
        assert_eq!(result["parentTerminalSha256"], parent_digest);
        assert_eq!(result["nextUseId"], "synthetic-receiving-use-001");
        let command = serde_json::json!({"serviceTabHandle":result["serviceTabHandle"]});
        assert!(Selection::from_state(
            &expired_native,
            &host.catalog,
            &request.session_name,
            &command,
            1600001,
        )
        .is_err());
        Selection::from_state(
            &host.state,
            &host.catalog,
            &request.session_name,
            &command,
            1600001,
        )
        .expect("successor must pass the unchanged native broker selector");
        assert!(Selection::from_state(
            &host.state,
            &host.catalog,
            &request.session_name,
            &command,
            1900000,
        )
        .is_err());
        let session = expected_native
            .sessions
            .get_mut(&request.session_id)
            .unwrap();
        session.last_activity_at_ms = 1600001;
        session.expires_at_ms = 1900000;
        assert_eq!(host.persisted_state, expected_native);
        let service = repository.load_snapshot().unwrap();
        assert_eq!(
            service.sessions[&request.session_id].expires_at.as_deref(),
            Some("1970-01-01T00:31:40+00:00")
        );
        for (path, bytes) in parent_files {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        let readback = admission::inspect(&root, &request.admission_id).unwrap();
        assert_eq!(readback["state"], "COMPLETED");
        assert_eq!(readback["freshAuthority"], false);
    }

    #[test]
    fn retained_owner_admission_successor_partial_publication_is_consumed_and_inspect_only() {
        use super::super::{
            retained_owner_admission as admission,
            service_store::{
                JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
            },
        };
        for failure_call in [2, 3] {
            let directory = TempDirectory::new();
            let (mut host, original) = retained_owner_admission_fixture(&directory);
            let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
                directory.0.join("service.json"),
            ));
            let root = directory.0.join("admissions");
            host.admit_retained_service(&original, &repository, &root, |_, _| Ok(()), || 1000000)
                .unwrap();
            let original_receipt = admission::inspect(&root, &original.admission_id).unwrap();
            let mut value = serde_json::to_value(&original).unwrap();
            value["schemaVersion"] = serde_json::json!(admission::CONTINUATION_SCHEMA);
            value["admissionId"] = serde_json::json!("synthetic-parent");
            value["originalAdmissionId"] = serde_json::json!(original.admission_id);
            value["originalTerminalSha256"] = original_receipt["terminalSha256"].clone();
            value["expiresAtMs"] = serde_json::json!(1600000);
            let parent = admission::Request::parse(value.clone()).unwrap();
            host.admit_retained_service(&parent, &repository, &root, |_, _| Ok(()), || 1300001)
                .unwrap();
            let parent_receipt = admission::inspect(&root, &parent.admission_id).unwrap();
            value["schemaVersion"] = serde_json::json!(admission::SUCCESSOR_SCHEMA);
            value["admissionId"] = serde_json::json!("synthetic-failed-successor");
            value["expiresAtMs"] = serde_json::json!(1900000);
            value["successor"] = serde_json::json!({"parentAdmissionId":parent.admission_id,
                "parentTerminalSha256":parent_receipt["terminalSha256"],"nextUseId":"synthetic-next-use"});
            let request = admission::Request::parse(value).unwrap();
            let service_before = repository.load_snapshot().unwrap();
            let mut native_before = host.persisted_state.clone();
            let calls = std::cell::Cell::new(0);
            let error = host
                .admit_retained_service(
                    &request,
                    &repository,
                    &root,
                    |_, _| {
                        calls.set(calls.get() + 1);
                        if calls.get() == failure_call {
                            Err("synthetic_physical_owner_changed".into())
                        } else {
                            Ok(())
                        }
                    },
                    || 1600001,
                )
                .unwrap_err();
            assert_eq!(error, "synthetic_physical_owner_changed");
            if failure_call == 3 {
                let session = native_before.sessions.get_mut(&request.session_id).unwrap();
                session.last_activity_at_ms = 1600001;
                session.expires_at_ms = 1900000;
            }
            assert_eq!(host.persisted_state, native_before);
            assert_eq!(repository.load_snapshot().unwrap(), service_before);
            assert_eq!(
                admission::inspect(&root, &original.admission_id).unwrap(),
                original_receipt
            );
            assert_eq!(
                admission::inspect(&root, &parent.admission_id).unwrap(),
                parent_receipt
            );
            assert_eq!(
                admission::inspect(&root, &request.admission_id).unwrap()["state"],
                "FAILED_OR_HELD"
            );
            let resource =
                serde_json::to_vec(&(&request.session_id, &request.browser_id, &request.tab_id))
                    .unwrap();
            use sha2::{Digest, Sha256};
            assert!(root
                .join(format!(
                    "resource-{:x}.successor.once",
                    Sha256::digest(resource)
                ))
                .is_file());
            let mut retry = request.clone();
            retry.admission_id = "synthetic-other-successor".into();
            retry.successor.as_mut().unwrap().next_use_id = "synthetic-other-use".into();
            assert!(host
                .admit_retained_service(&retry, &repository, &root, |_, _| Ok(()), || 1600001)
                .is_err());
        }
    }

    #[test]
    fn retained_owner_admission_continuation_partial_publication_stays_consumed_and_incomplete() {
        use super::super::{
            retained_owner_admission as admission,
            service_store::{
                JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
            },
        };
        for failure_call in [2, 3] {
            let directory = TempDirectory::new();
            let (mut host, original) = retained_owner_admission_fixture(&directory);
            let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
                directory.0.join("service.json"),
            ));
            let root = directory.0.join("admissions");
            host.admit_retained_service(&original, &repository, &root, |_, _| Ok(()), || 1000000)
                .unwrap();
            let receipt = admission::inspect(&root, &original.admission_id).unwrap();
            let mut request = original.clone();
            request.schema_version = admission::CONTINUATION_SCHEMA.into();
            request.admission_id = "synthetic-failed-continuation".into();
            request.original_admission_id = Some(original.admission_id.clone());
            request.original_terminal_sha256 =
                Some(receipt["terminalSha256"].as_str().unwrap().into());
            request.expires_at_ms = 1600000;
            let mut expected_native = host.persisted_state.clone();
            let service = repository.load_snapshot().unwrap();
            let calls = std::cell::Cell::new(0);
            let result = host.admit_retained_service(
                &request,
                &repository,
                &root,
                |_, _| {
                    calls.set(calls.get() + 1);
                    if calls.get() < failure_call {
                        Ok(())
                    } else {
                        Err("synthetic_physical_owner_changed".into())
                    }
                },
                || 1300001,
            );
            assert_eq!(result.unwrap_err(), "synthetic_physical_owner_changed");
            if failure_call == 3 {
                let session = expected_native
                    .sessions
                    .get_mut(&request.session_id)
                    .unwrap();
                session.last_activity_at_ms = 1300001;
                session.expires_at_ms = request.expires_at_ms;
            }
            assert_eq!(host.persisted_state, expected_native);
            assert_eq!(
                admission::inspect(&root, &original.admission_id).unwrap(),
                receipt
            );
            assert_eq!(repository.load_snapshot().unwrap(), service);
            assert_eq!(
                admission::inspect(&root, &request.admission_id).unwrap()["state"],
                "FAILED_OR_HELD"
            );
            request.admission_id = "synthetic-retry-continuation".into();
            assert!(host
                .admit_retained_service(&request, &repository, &root, |_, _| Ok(()), || 1300001)
                .is_err());
        }
    }

    #[test]
    fn retained_owner_admission_production_wrapper_publishes_or_preserves_worker_refusal() {
        use super::super::browser_session_remote_view::RuntimeSessionEffects;
        use super::super::browser_session_runtime::retained_owner_admission_worker_fixture;
        use super::super::service_store::{
            JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
        };
        for remote in [false, true] {
            for observation in [
                Ok("https://example.test/original".into()),
                Err("synthetic_original_target_changed".into()),
                Err("browser_session_owned_url_observation_unsupported".into()),
            ] {
                let directory = TempDirectory::new();
                let (request, state, catalog) =
                    super::super::retained_owner_admission::tests::fixture();
                let persistence = BrowserSessionSqliteStore::launch_custody_fixture(
                    rusqlite::Connection::open_in_memory().unwrap(),
                    true,
                )
                .unwrap();
                persistence.save_session_state(&state).unwrap();
                persistence.save_profile_catalog(&catalog).unwrap();
                let (runtime, trace) = retained_owner_admission_worker_fixture(
                    state.browsers[&request.browser_id].clone(),
                    state.tabs[&request.tab_id].clone(),
                    observation.clone(),
                );
                let local = BrowserSessionEffectAdapter::new(runtime);
                let effects = if remote {
                    let store = BrowserSessionSqliteStore::launch_custody_fixture(
                        rusqlite::Connection::open_in_memory().unwrap(),
                        true,
                    )
                    .unwrap();
                    let adapter = agent_browser_service_model::RemoteViewApplicationAdapter::new(
                        "synthetic".into(),
                        super::super::remote_view_application_http::RemoteViewApplicationHttp::new(
                            "http://127.0.0.1:1",
                            std::time::Duration::from_secs(1),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    RuntimeSessionEffects::Remote(Box::new(
                        agent_browser_service_model::RemoteViewSessionEffects::new(
                            local,
                            adapter,
                            store,
                            vec![],
                            || "synthetic-intent".into(),
                        )
                        .unwrap(),
                    ))
                } else {
                    RuntimeSessionEffects::Local(local)
                };
                let mut host: DefaultBrowserSessionHost = BrowserSessionHost {
                    persistence,
                    effects,
                    catalog,
                    state: state.clone(),
                    persisted_state: state.clone(),
                    manager_config: BrowserSessionManagerConfig {
                        session_idle_timeout_ms: 300000,
                        remote_view_desktops: vec![],
                    },
                    instance_generation: uuid::Uuid::new_v4().to_string(),
                    exact_url_history_maximum_bytes: 1024,
                    native_use_cursor: 0,
                    listed_tabs: Default::default(),
                    retained_broker_runtime: None,
                };
                let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
                    directory.0.join("service.json"),
                ));
                let result = host.admit_retained_service(
                    &request,
                    &repository,
                    &directory.0.join("admissions"),
                    |_, _| Ok(()),
                    || 1000000,
                );
                match &observation {
                    Ok(url) => {
                        assert_eq!(result.unwrap()["state"], "ADMITTED_AT_RECORDED_TIME");
                        let published = repository.load_snapshot().unwrap();
                        assert_eq!(
                            published.tabs[&request.tab_id].url.as_deref(),
                            Some(url.as_str())
                        );
                        let response = super::super::browser_navigation::managed_observation::service_browsers_response(
                        &published, Some(&host.state), 1000000,
                    );
                        assert_eq!(response["browsers"][0]["tabHandles"][0]["valid"], true);
                    }
                    Err(error) => {
                        assert_eq!(result.unwrap_err(), *error);
                        assert!(repository.load_snapshot().unwrap().browsers.is_empty());
                        assert_eq!(host.persistence.load_session_state().unwrap(), state);
                        let readback = super::super::retained_owner_admission::inspect(
                            &directory.0.join("admissions"),
                            &request.admission_id,
                        )
                        .unwrap();
                        assert_eq!(readback["state"], "FAILED_OR_HELD");
                    }
                }
                assert_eq!(*trace.lock().unwrap(), ["baseline", "is_live", "owned_url"]);
            }
        }
    }

    #[test]
    fn retained_owner_admission_host_refuses_changed_physical_owner_before_service_grant() {
        use super::super::service_store::{
            JsonServiceStateStore, LockedServiceStateRepository, ServiceStateRepository,
        };
        let directory = TempDirectory::new();
        let (mut host, request) = retained_owner_admission_fixture(&directory);
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let calls = std::cell::Cell::new(0);
        let result = host.admit_retained_service(
            &request,
            &repository,
            &directory.0.join("admissions"),
            |_, _| {
                calls.set(calls.get() + 1);
                if calls.get() >= 3 {
                    Err("synthetic_original_process_changed".into())
                } else {
                    Ok(())
                }
            },
            || 1000000,
        );
        assert_eq!(result.unwrap_err(), "synthetic_original_process_changed");
        assert!(repository.load_snapshot().unwrap().browsers.is_empty());
        assert!(host
            .admit_retained_service(
                &request,
                &repository,
                &directory.0.join("admissions"),
                |_, _| Ok(()),
                || 1000000
            )
            .is_err());
        let readback = super::super::retained_owner_admission::inspect(
            &directory.0.join("admissions"),
            &request.admission_id,
        )
        .unwrap();
        assert_eq!(readback["state"], "FAILED_OR_HELD");
    }

    #[test]
    fn retained_owner_admission_host_does_not_claim_or_renew_when_full_wait_cannot_fit() {
        use super::super::service_store::{JsonServiceStateStore, LockedServiceStateRepository};
        let directory = TempDirectory::new();
        let (mut host, mut request) = retained_owner_admission_fixture(&directory);
        request.expires_at_ms = 10000000;
        request.minimum_remaining_ms = 9000000;
        let original = host.state.clone();
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let root = directory.0.join("admissions");
        let result = host.admit_retained_service(
            &request,
            &repository,
            &root,
            |_, _| panic!("physical/effect work before finite policy admission"),
            || 1000000,
        );
        assert!(result
            .unwrap_err()
            .contains("lifetime_outside_owner_policy"));
        assert_eq!(host.state, original);
        assert!(!root.exists());
    }

    #[test]
    fn retained_owner_admission_host_preserves_an_existing_unpublished_operation() {
        use super::super::service_store::{JsonServiceStateStore, LockedServiceStateRepository};
        let directory = TempDirectory::new();
        let (mut host, request) = retained_owner_admission_fixture(&directory);
        host.state
            .sessions
            .get_mut(&request.session_id)
            .unwrap()
            .last_activity_at_ms += 1;
        let pending = host.state.clone();
        let original = host.persisted_state.clone();
        let repository = LockedServiceStateRepository::new(JsonServiceStateStore::new(
            directory.0.join("service.json"),
        ));
        let root = directory.0.join("admissions");
        let result = host.admit_retained_service(
            &request,
            &repository,
            &root,
            |_, _| panic!("existing unsettled owner must refuse before physical/effect work"),
            || 1000000,
        );
        assert_eq!(
            result.unwrap_err(),
            "retained_admission_existing_operation_unsettled"
        );
        assert_eq!(host.state, pending);
        assert_eq!(host.persisted_state, original);
        assert!(!root.exists());
    }

    #[test]
    fn host_publishes_observed_launch_and_aggregate_atomically_before_acknowledgement() {
        use agent_browser_service_model::{LaunchCustodyAdmission, RemoteViewFixedDesktop};
        let directory = TempDirectory::new();
        let database = directory.0.join("runtime.sqlite3");
        let open_store = |initialize| {
            BrowserSessionSqliteStore::launch_custody_fixture(
                rusqlite::Connection::open(&database).unwrap(),
                initialize,
            )
            .unwrap()
        };
        let mut store = open_store(true);
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let intent = BrowserLaunchIntent {
            intent_id: uuid::Uuid::new_v4().to_string(),
            profile_id: "profile-a".into(),
            assignment: serde_json::from_value(fixture["assignment"].clone()).unwrap(),
        };
        let initial = store.load_session_state().unwrap();
        let mut unsupported = BrowserSessionJsonStore::new(directory.0.join("unsupported"));
        assert_eq!(
            unsupported
                .publish_session_state(&initial, &initial, Some(&intent))
                .unwrap_err(),
            "browser_session_launch_publication_unsupported"
        );
        store.admit_launch_intent(&intent, &initial).unwrap();
        let launch = BrowserLaunch {
            process_identity: None,
            browser_id: "host-browser".into(),
            pid: 42,
            cdp_endpoint: "http://127.0.0.1:9222".into(),
            desktop: Some(RemoteViewFixedDesktop {
                desktop_id: intent.assignment.desktop_id.clone(),
                generation: intent.assignment.generation,
                friendly_route_label: String::new(),
            }),
        };
        store.observe_launch_intent(&intent, &launch).unwrap();
        let acknowledgements = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut host = BrowserSessionHost {
            persistence: store,
            effects: BrowserSessionEffectAdapter::new(FixtureRuntime {
                pending_intent: Some(intent.clone()),
                acknowledgements: acknowledgements.clone(),
                ..FixtureRuntime::default()
            }),
            catalog: BrowserProfileCatalog::default(),
            state: initial.clone(),
            persisted_state: initial.clone(),
            manager_config: BrowserSessionManagerConfig::default(),
            instance_generation: uuid::Uuid::new_v4().to_string(),
            exact_url_history_maximum_bytes: 1024,
            native_use_cursor: 0,
            listed_tabs: Default::default(),
            retained_broker_runtime: None,
        };
        host.state.browsers.insert(
            launch.browser_id.clone(),
            ManagedBrowserInstance {
                id: launch.browser_id.clone(),
                profile_id: intent.profile_id.clone(),
                pid: launch.pid + 1,
                cdp_endpoint: launch.cdp_endpoint,
                desktop: launch.desktop,
                active_session_ids: vec![],
            },
        );
        assert_eq!(
            host.commit_state().unwrap_err(),
            "browser_session_launch_publication_conflict"
        );
        assert_eq!(acknowledgements.get(), 0);
        assert_eq!(host.persisted_state, initial);
        assert!(host.effects.pending_launch_intent().is_some());
        let mut peer = open_store(false);
        assert_eq!(peer.load_session_state().unwrap(), initial);
        host.state.browsers.get_mut(&launch.browser_id).unwrap().pid = launch.pid;
        // Ordinary observations do not publish or consume process-effect custody.
        peer.compare_and_save_session_state(&initial, &host.state)
            .unwrap();
        assert_eq!(peer.load_session_state().unwrap(), host.state);
        assert!(!peer.unpublished_launch_records().unwrap()[0].published);
        peer.compare_and_save_session_state(&host.state, &initial)
            .unwrap();
        let mut competing = initial.clone();
        competing.next_session_sequence += 1;
        peer.compare_and_save_session_state(&initial, &competing)
            .unwrap();
        assert!(host.commit_state().is_err());
        assert_eq!(acknowledgements.get(), 0);
        assert_eq!(peer.load_session_state().unwrap(), competing);
        peer.compare_and_save_session_state(&competing, &initial)
            .unwrap();
        host.commit_state().unwrap();
        assert_eq!(acknowledgements.get(), 1);
        assert!(host.effects.pending_launch_intent().is_none());
        assert_eq!(host.persisted_state, host.state);
        assert_eq!(peer.load_session_state().unwrap(), host.state);
        match peer.admit_launch_intent(&intent, &host.state).unwrap() {
            LaunchCustodyAdmission::Existing(record) => assert!(record.published),
            LaunchCustodyAdmission::New => panic!("publication must retain the original intent"),
        }
    }

    #[test]
    fn startup_reaper_preserves_empty_and_failed_loads_without_a_host() {
        type FixtureHost = BrowserSessionHost<
            BrowserSessionJsonStore,
            BrowserSessionEffectAdapter<FixtureRuntime>,
        >;
        let mut host: Option<FixtureHost> = None;
        reap_browser_session_host(&mut host, || Ok(None)).unwrap();
        assert!(host.is_none());
        assert_eq!(
            reap_browser_session_host(&mut host, || Err("retained state unavailable".into()))
                .unwrap_err(),
            "retained state unavailable"
        );
        assert!(host.is_none());
    }

    #[test]
    fn startup_reaper_loads_retained_sessions_without_a_client_request() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(&legacy_path, serde_json::json!({"profiles":{"work":{"id":"work","name":"Work","userDataDir":directory.0.join("work"),"profileClass":"durable_named"}}}).to_string()).unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: vec![],
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 1024,
        };
        let mut initial = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime::default()),
            &legacy_path,
            config.clone(),
        )
        .unwrap();
        let opened = initial
            .open(OpenBrowserSession::exact_profile("alice", "work", 1_000))
            .unwrap();
        let tab = initial
            .manager()
            .unwrap()
            .new_tab(&opened.session_id, 1_000)
            .unwrap();
        agent_browser_service_model::retain_remote_view_tab_handoff(
            &mut initial.state,
            "startup-handoff",
            &opened.session_id,
            &tab.tab_id,
        )
        .unwrap();
        initial.commit_state().unwrap();
        drop(initial);
        let mut restarted = None;
        reap_browser_session_host(&mut restarted, || {
            BrowserSessionHost::load(
                BrowserSessionJsonStore::new(&directory.0),
                BrowserSessionEffectAdapter::new(FixtureRuntime::default()),
                &legacy_path,
                config,
            )
            .map(Some)
        })
        .unwrap();
        let host = restarted
            .as_ref()
            .expect("restart reaping must load retained ownership without a client request");
        assert!(host
            .state
            .idle_closed_browsers
            .contains_key(&opened.browser_id));
        assert!(
            agent_browser_service_model::resolve_remote_view_tab_handoff(
                &host.state,
                "startup-handoff"
            )
            .is_ok()
        );
        assert_eq!(
            BrowserSessionJsonStore::new(&directory.0)
                .load_session_state()
                .unwrap(),
            host.state
        );
    }

    #[test]
    fn first_named_task_command_after_restart_attaches_existing_browser() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({"profiles": {"work": {
                "id": "work", "name": "Work",
                "userDataDir": directory.0.join("work"),
                "profileClass": "durable_named"
            }}})
            .to_string(),
        )
        .unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: Vec::new(),
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        };
        let (first, tab_id) = {
            let mut host = BrowserSessionHost::load(
                BrowserSessionJsonStore::new(&directory.0),
                BrowserSessionEffectAdapter::new(FixtureRuntime::default()),
                &legacy_path,
                config.clone(),
            )
            .unwrap();
            let opened = host
                .open(OpenBrowserSession::exact_profile("alice", "work", 1_000))
                .unwrap();
            let tab = host.handle_command(&serde_json::json!({
                "action": "browser_session_tab_new", "sessionName": "alice",
                "profileId": "work", "activityAtMs": 1_100
            }));
            assert_eq!(tab["success"], true);
            (opened, tab["data"]["tabId"].as_str().unwrap().to_string())
        };
        let mut restarted = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                attachment_required: true,
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            config.clone(),
        )
        .unwrap();
        let result = restarted
            .execute_managed_command(
                "alice",
                &serde_json::json!({
                    "action": "title", "profileId": "work", "activityAtMs": 1_500
                }),
            )
            .unwrap()
            .unwrap();
        assert_eq!(result["data"]["browserId"], first.browser_id);
        assert_eq!(result["data"]["sessionId"], first.session_id);
        assert_eq!(result["data"]["tabId"], tab_id);
        assert_eq!(restarted.state().browsers.len(), 1);
        assert_eq!(restarted.state().tabs.len(), 1);
        let mut focused = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                attachment_required: true,
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            config.clone(),
        )
        .unwrap();
        let target = focused.state().tabs[&tab_id].target_id.clone();
        let before_focus = focused.state().clone();
        let selected = focused
            .execute_operator_focus(&serde_json::json!({
                "action":"view_focus", "operatorFocus":true,
                "browserId":first.browser_id, "targetId":target, "sessionName":"alice"
            }))
            .expect("operator focus must attach the exact live browser after restart");
        assert_eq!(selected["success"], true);
        assert_eq!(selected["data"]["browserId"], first.browser_id);
        assert_eq!(focused.state(), &before_focus);

        let mut unavailable = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: false,
                attachment_required: true,
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            config,
        )
        .unwrap();
        assert_eq!(
            unavailable
                .execute_operator_focus(&serde_json::json!({
                    "action":"view_focus", "operatorFocus":true,
                    "browserId":first.browser_id, "targetId":target, "sessionName":"alice"
                }))
                .unwrap_err(),
            "operator_focus_browser_unavailable"
        );
        assert_eq!(unavailable.state(), &before_focus);
    }

    #[test]
    fn window_new_reports_the_pending_launch_and_divergence_guards() {
        let directory = TempDirectory::new();
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime::default()),
            &directory.0.join("legacy.json"),
            BrowserSessionHostConfig {
                session_idle_timeout_ms: 300_000,
                remote_view_desktops: Vec::new(),
                default_disposable_policy: None,
                exact_url_history_maximum_bytes: 0,
            },
        )
        .unwrap();
        let command = serde_json::json!({"action":"window_new"});
        host.state
            .shared_browser_ids
            .insert("fixture-divergence".into());
        let divergence = host.execute_attached_command("fixture", None, command.clone());
        host.state = host.persisted_state.clone();

        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../docs/dev/contracts/remote-view-application-r3.v1.fixture.json"
        ))
        .unwrap();
        let runtime = FixtureRuntime {
            pending_intent: Some(BrowserLaunchIntent {
                intent_id: "fixture-launch".into(),
                profile_id: "fixture-profile".into(),
                assignment: serde_json::from_value(fixture["assignment"].clone()).unwrap(),
            }),
            ..Default::default()
        };
        host.effects = BrowserSessionEffectAdapter::new(runtime);
        let pending = host.execute_attached_command("fixture", None, command);

        assert_eq!(
            divergence.unwrap_err(),
            "no_launch_browser_stale: divergence"
        );
        assert_eq!(
            pending.unwrap_err(),
            "no_launch_browser_stale: pending_launch"
        );
    }

    #[test]
    fn window_new_reports_the_idle_retirement_guard() {
        use agent_browser_service_model::RemoteViewFixedDesktop;

        struct PendingRetirement;

        impl BrowserSessionEffects for PendingRetirement {
            fn pending_idle_retirement_ids(&self) -> Vec<String> {
                vec!["fixture-retirement".into()]
            }

            fn browser_is_live(&mut self, _: &ManagedBrowserInstance) -> Result<bool, String> {
                unreachable!("the pending retirement must block before checking the browser")
            }

            fn launch_browser(
                &mut self,
                _: &BrowserProfileCatalogEntry,
                _: Option<&RemoteViewFixedDesktop>,
            ) -> Result<BrowserLaunch, String> {
                unreachable!()
            }

            fn close_browser(&mut self, _: &ManagedBrowserInstance) -> Result<(), String> {
                unreachable!()
            }

            fn acquire_initial_tab(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &[String],
            ) -> Result<BrowserTabAcquisition, String> {
                unreachable!()
            }

            fn create_tab(
                &mut self,
                _: &ManagedBrowserInstance,
            ) -> Result<BrowserTabAcquisition, String> {
                unreachable!()
            }

            fn close_tab(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
            ) -> Result<(), String> {
                unreachable!()
            }

            fn navigate(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
                _: &str,
            ) -> Result<(), String> {
                unreachable!()
            }

            fn focus_browser(
                &mut self,
                _: &ManagedBrowserInstance,
                _: Option<&ManagedBrowserTab>,
            ) -> Result<(), String> {
                unreachable!()
            }

            fn allocate_disposable_profile(
                &mut self,
                _: &BrowserDisposableProfilePolicy,
                _: &str,
                _: &str,
            ) -> Result<BrowserProfileCatalogEntry, String> {
                unreachable!()
            }

            fn delete_disposable_profile(
                &mut self,
                _: &agent_browser_service_model::ManagedDisposableProfile,
            ) -> Result<(), String> {
                unreachable!()
            }
        }

        impl ManagedBrowserCommandEffects for PendingRetirement {
            fn execute_command(
                &mut self,
                _: &ManagedBrowserInstance,
                _: &ManagedBrowserTab,
                _: &str,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<serde_json::Value, String> {
                unreachable!("a pending retirement must block the command")
            }
        }

        let directory = TempDirectory::new();
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            PendingRetirement,
            &directory.0.join("legacy.json"),
            BrowserSessionHostConfig {
                session_idle_timeout_ms: 300_000,
                remote_view_desktops: Vec::new(),
                default_disposable_policy: None,
                exact_url_history_maximum_bytes: 0,
            },
        )
        .unwrap();
        host.refresh_before_window_new().unwrap();
        let command = serde_json::json!({"action":"window_new"});
        assert_eq!(
            host.execute_attached_command("fixture", None, command)
                .unwrap_err(),
            "no_launch_browser_stale: idle_retirement"
        );
    }

    #[test]
    fn task_tab_close_rejects_a_changed_current_tab_before_effects() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({"profiles":{"work":{
            "id":"work","name":"Work","userDataDir":directory.0.join("work"),
            "profileClass":"durable_named"}}})
            .to_string(),
        )
        .unwrap();
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            BrowserSessionHostConfig {
                session_idle_timeout_ms: 300_000,
                remote_view_desktops: Vec::new(),
                default_disposable_policy: None,
                exact_url_history_maximum_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();
        let task = host
            .open(OpenBrowserSession::exact_profile("alice", "work", 1_000))
            .unwrap();
        let first = host.new_tab(&task.session_id, 1_100).unwrap();
        // A different client selects another owned tab after MCP selected first.
        let second = host.new_tab(&task.session_id, 1_200).unwrap();
        host.record_navigation(
            &task.session_id,
            "https://closed.example/private?key=value",
            1_250,
        )
        .unwrap();
        let before = host.state().clone();
        let stale = host.handle_command(&serde_json::json!({"id":"stale-close",
            "action":"browser_session_tab_close","sessionId":task.session_id,
            "expectedTabId":first.tab_id,"activityAtMs":1_300}));
        assert_eq!(
            stale["success"], false,
            "stale close must not close the current peer"
        );
        assert_eq!(
            stale["error"],
            "browser_session_tab_close_selection_changed"
        );
        assert_eq!(host.state(), &before);
        let exact = host.handle_command(&serde_json::json!({"id":"exact-close",
            "action":"browser_session_tab_close","sessionId":task.session_id,
            "expectedTabId":second.tab_id,"activityAtMs":1_400}));
        assert_eq!(exact["success"], true);
        assert_eq!(exact["data"]["closedTabId"], second.tab_id);
        assert_eq!(exact["data"]["closedTabHost"], "closed.example");
        assert!(host.state().tabs.contains_key(&first.tab_id));
        let legacy = host.handle_command(&serde_json::json!({"id":"legacy-close",
            "action":"browser_session_tab_close","sessionId":task.session_id,"activityAtMs":1_500}));
        assert_eq!(legacy["success"], true);
        assert_eq!(legacy["data"]["closedTabId"], first.tab_id);
        assert!(legacy["data"]["closedTabHost"].is_null());
    }

    #[test]
    fn last_task_tab_close_never_falls_back_to_another_browser_with_chromiumq_registered() {
        use crate::native::remote_view::open::chromiumq::{PROFILE, SESSION};
        use serde_json::json;

        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            json!({"profiles": {
                (PROFILE): {
                    "id": PROFILE, "name": "ChromiumQ fixture",
                    "userDataDir": directory.0.join("retained"),
                    "profileClass": "durable_named"
                },
                "task": {
                    "id": "task", "name": "Task fixture",
                    "userDataDir": directory.0.join("task"),
                    "profileClass": "durable_named"
                }
            }})
            .to_string(),
        )
        .unwrap();
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                launch_attempts: attempts.clone(),
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            BrowserSessionHostConfig {
                session_idle_timeout_ms: 300_000,
                remote_view_desktops: Vec::new(),
                default_disposable_policy: Some(BrowserDisposableProfilePolicy {
                    id: DEFAULT_DISPOSABLE_POLICY_ID.into(),
                    user_data_root: directory
                        .0
                        .join("disposable")
                        .to_string_lossy()
                        .into_owned(),
                    cleanup_delay_ms: 60_000,
                    maximum_retained_profiles: 5,
                    maximum_total_bytes: 1024,
                }),
                exact_url_history_maximum_bytes: 64 * 1024 * 1024,
            },
        )
        .unwrap();
        let retained = host
            .open(OpenBrowserSession::exact_profile(SESSION, PROFILE, 1_000))
            .unwrap();
        let task = host
            .open(OpenBrowserSession::exact_profile("default", "task", 1_000))
            .unwrap();
        let tab = host.new_tab(&task.session_id, 1_100).unwrap();
        let closed = host.handle_command(&json!({
            "id": "close-last", "action": "browser_session_tab_close",
            "sessionId": task.session_id, "expectedTabId": tab.tab_id, "activityAtMs": 1_200
        }));
        assert_eq!(closed["success"], true, "{closed}");
        assert!(host.state().tabs.is_empty());
        assert!(host.state().sessions.contains_key(&retained.session_id));

        let before = attempts.get();
        let result = host.execute_managed_tab_new(
            "default",
            &json!({"id": "new-after-close", "action": "tab_new",
                "url": "about:blank", "activityAtMs": 1_300}),
        );

        assert_eq!(
            attempts.get(),
            before,
            "tab new launched a browser: {result:?}"
        );
        let error = result.expect_err("the removed task session needs explicit recovery");
        assert!(
            error.starts_with("chromiumq_attachment_unresolved:"),
            "{error}"
        );
        assert!(
            error.contains("chromiumQ --json") && error.contains("sessionName"),
            "{error}"
        );
    }

    #[test]
    fn headless_managed_tab_retry_replays_without_presentation_and_rejects_closed_target() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({"profiles":{"work":{
            "id":"work","name":"Work","userDataDir":directory.0.join("work"),
            "profileClass":"durable_named"}}})
            .to_string(),
        )
        .unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: Vec::new(),
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        };
        let mut host = BrowserSessionHost::load(
            BrowserSessionJsonStore::new(&directory.0),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                ..FixtureRuntime::default()
            }),
            &legacy_path,
            config,
        )
        .unwrap();
        let task = host
            .open(OpenBrowserSession::exact_profile("alice", "work", 1_000))
            .unwrap();
        let command = serde_json::json!({"id":"first","action":"tab_new",
            "tabRequestId":"stable-key","activityAtMs":1_100});
        let first = host
            .execute_managed_command("alice", &command)
            .unwrap()
            .unwrap();
        assert!(first["browserSession"]["handoffId"].is_null());
        let mut retry = command.clone();
        retry["id"] = "retry".into();
        let replay = host
            .execute_managed_command("alice", &retry)
            .unwrap()
            .unwrap();
        assert_eq!(first["data"]["tabId"], replay["data"]["tabId"]);
        assert_eq!(host.state.tabs.len(), 1);
        host.close_current_tab(&task.session_id, 1_200).unwrap();
        assert_eq!(
            host.execute_managed_command("alice", &retry).unwrap_err(),
            "browser_session_tab_request_target_closed"
        );
        assert!(host.state.tabs.is_empty());
    }

    #[test]
    fn ordinary_task_open_refreshes_peer_changes_without_losing_or_replaying_tasks() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({"profiles":{"work":{
                "id":"work", "name":"Work", "userDataDir":directory.0.join("work"),
                "profileClass":"durable_named"
            }}})
            .to_string(),
        )
        .unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: Vec::new(),
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        };
        let mut stale = BrowserSessionHost::load(
            BrowserSessionSqliteStore::open_or_migrate(&directory.0, &legacy_path)
                .unwrap()
                .0,
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                initial_tabs: true,
                next_tab: 10,
                ..Default::default()
            }),
            &legacy_path,
            config.clone(),
        )
        .unwrap();
        let mut peer = BrowserSessionHost::load(
            BrowserSessionSqliteStore::open(&directory.0).unwrap(),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                initial_tabs: true,
                ..Default::default()
            }),
            &legacy_path,
            config,
        )
        .unwrap();
        let bob = peer
            .open(OpenBrowserSession::exact_profile("bob", "work", 1_000))
            .unwrap();
        let bob_acquired = peer.tab_for_navigation(&bob.session_id, 1_100).unwrap();
        let bob_session = peer.state().sessions[&bob.session_id].clone();
        let bob_tab = peer.state().tabs[&bob_acquired.tab_id].clone();
        let command = serde_json::json!({"action":"browser_session_open",
            "sessionName":"alice", "profileId":"work", "activityAtMs":2_000});
        let opened = stale.handle_command(&command);
        assert_eq!(opened["success"], true, "{opened}");
        let alice_id = opened["data"]["sessionId"].as_str().unwrap();
        assert_eq!(stale.state().sessions[&bob.session_id], bob_session);
        assert_eq!(stale.state().tabs[&bob_acquired.tab_id], bob_tab);
        let replay = stale.handle_command(&command);
        assert_eq!(replay["data"]["sessionId"], alice_id);
        let navigated = stale
            .handle_command(&serde_json::json!({"action":"browser_session_navigate",
            "sessionId":alice_id, "url":"https://synthetic.example/alice", "activityAtMs":2_100}));
        assert_eq!(navigated["success"], true, "{navigated}");
        assert_eq!(stale.state().browsers.len(), 1);
        assert_eq!(stale.state().tabs.len(), 2);
        let closed = stale.handle_command(&serde_json::json!({"action":"browser_session_close",
            "sessionName":"alice", "profileId":"work", "activityAtMs":3_000}));
        assert_eq!(closed["success"], true, "{closed}");
        assert_eq!(stale.state().sessions[&bob.session_id], bob_session);
        assert_eq!(stale.state().tabs[&bob_acquired.tab_id], bob_tab);
        assert_eq!(stale.state().tabs.len(), 1);
    }

    #[test]
    fn ordinary_refresh_preserves_unpublished_navigation_after_peer_advances() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({"profiles":{"work":{
                "id":"work", "name":"Work", "userDataDir":directory.0.join("work"),
                "profileClass":"durable_named"
            }}})
            .to_string(),
        )
        .unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: Vec::new(),
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        };
        let attempts = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut uncertain = BrowserSessionHost::load(
            BrowserSessionSqliteStore::open_or_migrate(&directory.0, &legacy_path)
                .unwrap()
                .0,
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                initial_tabs: true,
                navigation_failure: true,
                navigation_attempts: attempts.clone(),
                ..Default::default()
            }),
            &legacy_path,
            config.clone(),
        )
        .unwrap();
        let failed =
            uncertain.handle_command(&serde_json::json!({"action":"browser_session_navigate",
            "sessionName":"alice", "profileId":"work", "url":"https://synthetic.example/unknown",
            "activityAtMs":1_000}));
        assert_eq!(failed["error"], "synthetic_navigation_outcome_unknown");
        let held = uncertain.state().clone();
        let mut peer = BrowserSessionHost::load(
            BrowserSessionSqliteStore::open(&directory.0).unwrap(),
            BrowserSessionEffectAdapter::new(FixtureRuntime {
                live: true,
                initial_tabs: true,
                ..Default::default()
            }),
            &legacy_path,
            config,
        )
        .unwrap();
        peer.open(OpenBrowserSession::exact_profile("bob", "work", 2_000))
            .unwrap();
        let durable = peer.state().clone();
        let rejected = uncertain
            .handle_command(&serde_json::json!({"action":"browser_session_open",
            "sessionName":"charlie", "profileId":"work", "activityAtMs":3_000}));
        assert_eq!(rejected["error"], "browser_session_publication_conflict");
        assert_eq!(uncertain.state(), &held);
        let status =
            uncertain.handle_command(&serde_json::json!({"action":"browser_session_status"}));
        assert_eq!(
            status["success"], true,
            "diagnostics must remain available: {status}"
        );
        assert_eq!(
            attempts.get(),
            1,
            "uncertain navigation must not be replayed"
        );
        assert_eq!(
            BrowserSessionSqliteStore::open(&directory.0)
                .unwrap()
                .load_session_state()
                .unwrap(),
            durable
        );
    }

    #[test]
    fn restart_loads_independent_state_and_reuses_healthy_session() {
        let directory = TempDirectory::new();
        let legacy_path = directory.0.join("state.json");
        fs::write(
            &legacy_path,
            serde_json::json!({
                "profiles": {
                    "work": {
                        "id": "work",
                        "name": "Work",
                        "userDataDir": directory.0.join("work"),
                        "profileClass": "durable_named"
                    }
                },
                "sessions": "ignored legacy contradiction"
            })
            .to_string(),
        )
        .unwrap();
        let config = BrowserSessionHostConfig {
            session_idle_timeout_ms: 300_000,
            remote_view_desktops: Vec::new(),
            default_disposable_policy: None,
            exact_url_history_maximum_bytes: 64 * 1024 * 1024,
        };
        let first = {
            let store = BrowserSessionJsonStore::new(&directory.0);
            let effects = BrowserSessionEffectAdapter::new(FixtureRuntime::default());
            let mut host =
                BrowserSessionHost::load(store, effects, &legacy_path, config.clone()).unwrap();
            host.open(OpenBrowserSession::exact_profile("alice", "work", 1_000))
                .unwrap()
        };

        let store = BrowserSessionJsonStore::new(&directory.0);
        let effects = BrowserSessionEffectAdapter::new(FixtureRuntime {
            launches: 0,
            live: true,
            next_tab: 0,
            ..FixtureRuntime::default()
        });
        let mut restarted = BrowserSessionHost::load(store, effects, &legacy_path, config).unwrap();
        let resumed = restarted
            .open(OpenBrowserSession::exact_profile("alice", "work", 2_000))
            .unwrap();

        assert_eq!(resumed.session_id, first.session_id);
        assert_eq!(resumed.browser_id, first.browser_id);
        assert_eq!(restarted.state().sessions.len(), 1);

        let new_tab = restarted.handle_command(&serde_json::json!({
            "id": "new-alice-tab",
            "action": "browser_session_tab_new",
            "sessionName": "alice",
            "profileId": "work",
            "url": "https://example.test/next",
            "activityAtMs": 2_500
        }));
        assert_eq!(new_tab["success"], true);
        assert_eq!(new_tab["data"]["source"], "explicit_new");
        assert_eq!(new_tab["data"]["url"], "https://example.test/next");
        assert_eq!(restarted.state().tabs.len(), 1);
        assert_eq!(restarted.state().navigation_history.len(), 1);
        restarted.exact_url_history_maximum_bytes = 2;
        restarted
            .record_navigation(
                &first.session_id,
                "https://example.test/compacted",
                1_758_758_400_000,
            )
            .unwrap();
        assert!(restarted.state().navigation_history.is_empty());
        assert_eq!(restarted.state().navigation_daily_summaries.len(), 2);
        assert_eq!(restarted.state().history_compaction_events.len(), 1);
        let persisted = BrowserSessionJsonStore::new(&directory.0)
            .load_session_state()
            .unwrap();
        assert_eq!(persisted, *restarted.state());

        let focus = restarted.handle_command(&serde_json::json!({
            "id": "focus-alice-browser",
            "action": "browser_session_focus",
            "browserId": resumed.browser_id,
            "targetId": "target-1",
            "activityAtMs": 2_600
        }));
        assert_eq!(focus["success"], true);
        assert_eq!(focus["data"]["focused"], true);
        assert_eq!(focus["data"]["maximized"], true);
        assert_eq!(focus["data"]["targetId"], "target-1");

        let snapshot = restarted
            .execute_managed_command(
                "alice",
                &serde_json::json!({
                    "id": "snapshot-alice",
                    "action": "snapshot",
                    "activityAtMs": 2_700
                }),
            )
            .unwrap()
            .expect("alice's active manager session should own the command");
        assert_eq!(snapshot["success"], true);
        assert_eq!(snapshot["data"]["browserId"], resumed.browser_id);
        assert_eq!(snapshot["data"]["tabId"], "tab-1");
        assert_eq!(snapshot["data"]["targetId"], "target-1");
        assert_eq!(snapshot["data"]["sessionId"], first.session_id);
        assert_eq!(snapshot["data"]["sessionName"], "alice");
        assert_eq!(snapshot["data"]["action"], "snapshot");
        assert_eq!(
            restarted
                .state()
                .sessions
                .get(&first.session_id)
                .unwrap()
                .last_activity_at_ms,
            2_700
        );
        assert!(restarted
            .execute_managed_command("bob", &serde_json::json!({ "action": "snapshot" }))
            .unwrap()
            .is_none());

        let close_tab = restarted.handle_command(&serde_json::json!({
            "id": "close-alice-tab",
            "action": "browser_session_tab_close",
            "sessionName": "alice",
            "profileId": "work",
            "activityAtMs": 2_750
        }));
        assert_eq!(close_tab["success"], true);
        assert_eq!(close_tab["data"]["closedTabId"], "tab-1");
        assert!(restarted.state().tabs.is_empty());

        let response = restarted.handle_command(&serde_json::json!({
            "id": "close-alice",
            "action": "browser_session_close",
            "sessionName": "alice",
            "profileId": "work",
            "activityAtMs": 3_000
        }));
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "browser_session_not_found_by_name:alice");
        assert!(restarted.state().sessions.is_empty());
        assert!(restarted.state().browsers.is_empty());

        // A different persistence owner advances state after this host loaded it.
        // Refuse the next manager operation before it can launch a browser.
        let peer = BrowserSessionJsonStore::new(&directory.0);
        let mut newer = peer.load_session_state().unwrap();
        newer.next_session_sequence += 1;
        peer.save_session_state(&newer).unwrap();
        let before = restarted.state().clone();
        assert_eq!(
            restarted
                .open(OpenBrowserSession::exact_profile("alice", "work", 4_000))
                .unwrap_err(),
            "browser_session_publication_conflict"
        );
        assert_eq!(*restarted.state(), before);
        assert_eq!(peer.load_session_state().unwrap(), newer);
    }
}
