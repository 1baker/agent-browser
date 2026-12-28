//! Response-only logical session names for `GET /api/service/browsers`.
//!
//! Service State tab handles carry the formal native session ID in
//! `sessionName`, `leaseId` and `traceFilter.sessionId`. The logical daemon
//! name exists only on the native `ManagedBrowserSession` record. This module
//! joins the two from one read-only native snapshot and adds
//! `tabHandles[].logicalSessionName` to the in-memory response. It never
//! rewrites a formal field, persists state, promotes validity or grants
//! authority. Missing or unqualified evidence omits the field.
use crate::native::browser_session_store::BrowserSessionSqliteStore;
use agent_browser_service_model::{
    BrowserProcess, BrowserSessionState, ServiceState, ServiceTabHandle,
};
use serde_json::{json, Value};

/// Response field added beside the unchanged formal handle fields.
pub(crate) const LOGICAL_SESSION_NAME_FIELD: &str = "logicalSessionName";

/// A formal native session ID joined to its logical daemon name from one
/// native snapshot. Factual projection only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalOwnerSessionName {
    pub(crate) formal_session_id: String,
    pub(crate) logical_name: String,
    pub(crate) browser_id: String,
    pub(crate) profile_id: String,
    pub(crate) browser_pid: u32,
}

/// Why a formal native session ID has no qualified logical name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalOwnerSessionNameRefusal {
    SessionMissing,
    SessionExpired,
    NameInvalid,
    NameAmbiguous,
    BrowserMissing,
    BrowserIdleClosed,
    ProfileUnbound,
    BrowserSessionBindingAmbiguous,
}

fn logical_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Resolve the logical daemon name for `formal_session_id` from the native
/// snapshot only. The name is the native record's own `name`; it is never
/// derived from the ID spelling, a prefix, caller JSON or Service State.
pub(crate) fn local_owner_session_name(
    snapshot: &BrowserSessionState,
    formal_session_id: &str,
    now_ms: u64,
) -> Result<LocalOwnerSessionName, LocalOwnerSessionNameRefusal> {
    use LocalOwnerSessionNameRefusal as Refusal;
    let session = snapshot
        .sessions
        .get(formal_session_id)
        .filter(|session| session.id == formal_session_id)
        .ok_or(Refusal::SessionMissing)?;
    if session.expires_at_ms <= now_ms {
        return Err(Refusal::SessionExpired);
    }
    if !logical_name_is_valid(&session.name) {
        return Err(Refusal::NameInvalid);
    }
    // One live session per name, and no collision with another formal ID.
    let live_with_name = snapshot
        .sessions
        .values()
        .filter(|candidate| candidate.expires_at_ms > now_ms && candidate.name == session.name)
        .count();
    let collides_with_formal_id = snapshot
        .sessions
        .keys()
        .any(|id| id != formal_session_id && id == &session.name);
    if live_with_name != 1 || collides_with_formal_id {
        return Err(Refusal::NameAmbiguous);
    }
    let browser = snapshot
        .browsers
        .get(&session.browser_id)
        .filter(|browser| browser.id == session.browser_id)
        .ok_or(Refusal::BrowserMissing)?;
    if snapshot.idle_closed_browsers.contains_key(&browser.id) {
        return Err(Refusal::BrowserIdleClosed);
    }
    if browser.pid == 0
        || browser.profile_id.is_empty()
        || session.profile_id.is_empty()
        || browser.profile_id != session.profile_id
    {
        return Err(Refusal::ProfileUnbound);
    }
    let listed_here = browser
        .active_session_ids
        .iter()
        .filter(|id| *id == formal_session_id)
        .count();
    let listing_browsers = snapshot
        .browsers
        .values()
        .filter(|candidate| {
            candidate
                .active_session_ids
                .iter()
                .any(|id| id == formal_session_id)
        })
        .count();
    let same_pid = snapshot
        .browsers
        .values()
        .filter(|candidate| candidate.pid == browser.pid)
        .count();
    if listed_here != 1 || listing_browsers != 1 || same_pid != 1 {
        return Err(Refusal::BrowserSessionBindingAmbiguous);
    }
    Ok(LocalOwnerSessionName {
        formal_session_id: formal_session_id.to_owned(),
        logical_name: session.name.clone(),
        browser_id: browser.id.clone(),
        profile_id: browser.profile_id.clone(),
        browser_pid: browser.pid,
    })
}

/// The Service owner session for `formal` must exist under that ID, hold an
/// active lease whose deadline has not passed, own `browser_id`, and agree on
/// the profile. A missing or unparseable deadline field is treated strictly:
/// absent is allowed (no deadline), unparseable refuses.
fn service_owner_is_current(
    service_state: &ServiceState,
    formal: &str,
    browser_id: &str,
    profile_id: &str,
    now_ms: u64,
) -> bool {
    let Some(owner) = service_state
        .sessions
        .get(formal)
        .filter(|owner| owner.id == formal)
    else {
        return false;
    };
    if owner.lease.is_inactive()
        || !owner.browser_ids.iter().any(|id| id == browser_id)
        || owner
            .profile_id
            .as_deref()
            .is_some_and(|profile| profile != profile_id)
    {
        return false;
    }
    match owner.expires_at.as_deref() {
        None => true,
        Some(expires_at) => {
            let Ok(deadline) = chrono::DateTime::parse_from_rfc3339(expires_at) else {
                return false;
            };
            let Some(now) = i64::try_from(now_ms)
                .ok()
                .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
            else {
                return false;
            };
            // Same rule as Service lease expiry: due when deadline <= now.
            deadline > now
        }
    }
}

/// The logical name for one formal handle, or `None` when any part of the
/// handle, its Service browser and owner, or the native tab disagrees.
fn qualified_logical_name(
    service_state: &ServiceState,
    service_browser: &BrowserProcess,
    handle: &ServiceTabHandle,
    snapshot: &BrowserSessionState,
    now_ms: u64,
) -> Option<String> {
    if !handle.valid || handle.stale_reason.is_some() {
        return None;
    }
    let formal = handle.session_name.as_deref()?;
    let target_id = handle.target_id.as_deref().filter(|id| !id.is_empty())?;
    let joined = local_owner_session_name(snapshot, formal, now_ms).ok()?;
    let mut native_tabs = snapshot
        .tabs
        .values()
        .filter(|tab| tab.target_id == target_id);
    let native_tab = native_tabs.next()?;
    let formal_fields_agree = handle.lease_id.as_deref() == Some(formal)
        && handle.trace_filter.session_id.as_deref() == Some(formal)
        && handle
            .owner_session_id
            .as_deref()
            .is_none_or(|owner| owner == formal);
    let same_tuple = native_tabs.next().is_none()
        && native_tab.session_id == joined.formal_session_id
        && native_tab.browser_id == joined.browser_id
        && handle.browser_id == joined.browser_id
        && service_browser.id == joined.browser_id
        && service_browser.pid == Some(joined.browser_pid)
        && service_browser.profile_id.as_deref() == Some(joined.profile_id.as_str())
        && handle.profile_id.as_deref() == Some(joined.profile_id.as_str())
        && service_browser
            .active_session_ids
            .iter()
            .any(|id| id == formal);
    let owner_current = service_owner_is_current(
        service_state,
        formal,
        &joined.browser_id,
        &joined.profile_id,
        now_ms,
    );
    (formal_fields_agree && same_tuple && owner_current).then_some(joined.logical_name)
}

/// Build the `GET /api/service/browsers` body. Every stored field is
/// serialized unchanged; qualified handles additionally carry
/// `logicalSessionName`. Without a native snapshot the body equals the
/// previous response.
pub(crate) fn service_browsers_response(
    service_state: &ServiceState,
    snapshot: Option<&BrowserSessionState>,
    now_ms: u64,
) -> Value {
    let browsers = service_state
        .browsers
        .values()
        .map(|browser| {
            let mut value = serde_json::to_value(browser).unwrap_or(Value::Null);
            let Some(snapshot) = snapshot else {
                return value;
            };
            if let Some(handles) = value.get_mut("tabHandles").and_then(Value::as_array_mut) {
                for (handle, rendered) in browser.tab_handles.iter().zip(handles.iter_mut()) {
                    if let (Some(name), Some(object)) = (
                        qualified_logical_name(service_state, browser, handle, snapshot, now_ms),
                        rendered.as_object_mut(),
                    ) {
                        object.insert(LOGICAL_SESSION_NAME_FIELD.to_owned(), json!(name));
                    }
                }
            }
            value
        })
        .collect::<Vec<_>>();
    json!({
        "count": browsers.len(),
        "browsers": browsers,
    })
}

/// Response field added to a browser row whose handle passed the qualified join.
pub(crate) const BROWSER_BUILD_PROOF_FIELD: &str = "browserBuildProof";

/// One live observation of a browser process instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedBrowserProcess {
    pub(crate) executable: std::path::PathBuf,
    pub(crate) start_token: String,
}

/// Live, read-only evidence used to attest a retained browser's build.
pub(crate) trait RetainedBuildEvidence {
    /// The live process at `pid` with its executable and instance start
    /// token, or `None` when it is gone or not fully observable.
    fn observed_process(&self, pid: u32) -> Option<ObservedBrowserProcess>;
    /// The executable of every currently resolvable build. Unavailable builds
    /// are omitted; no default is substituted.
    fn build_executables(
        &self,
    ) -> Vec<(
        agent_browser_service_model::BrowserBuild,
        std::path::PathBuf,
    )>;
    /// The current host boot epoch, when the platform exposes one.
    fn current_boot_epoch(&self) -> Option<String>;
}

/// `GET /api/service/browsers` with response-time retained build evidence.
///
/// A browser row gains `browserBuildProof` only when one of its handles passed
/// the same qualified join that yields `logicalSessionName`, and the live
/// process executable resolves to exactly one configured build. Every other
/// case omits the field, so strict consumers keep refusing.
pub(crate) fn service_browsers_response_with_build_evidence(
    service_state: &ServiceState,
    snapshot: Option<&BrowserSessionState>,
    now_ms: u64,
    evidence: &dyn RetainedBuildEvidence,
) -> Value {
    let mut body = service_browsers_response(service_state, snapshot, now_ms);
    let Some(snapshot) = snapshot else {
        return body;
    };
    let Some(rows) = body.get_mut("browsers").and_then(Value::as_array_mut) else {
        return body;
    };
    for (browser, rendered) in service_state.browsers.values().zip(rows.iter_mut()) {
        let qualified = browser.tab_handles.iter().any(|handle| {
            qualified_logical_name(service_state, browser, handle, snapshot, now_ms).is_some()
        });
        if !qualified {
            continue;
        }
        if let (Some(proof), Some(object)) = (
            retained_build_proof(browser, snapshot, evidence),
            rendered.as_object_mut(),
        ) {
            object.insert(BROWSER_BUILD_PROOF_FIELD.to_owned(), proof);
        }
    }
    body
}

fn retained_build_proof(
    browser: &BrowserProcess,
    snapshot: &BrowserSessionState,
    evidence: &dyn RetainedBuildEvidence,
) -> Option<Value> {
    let pid = browser.pid?;
    let cdp_endpoint = browser
        .cdp_endpoint
        .as_deref()
        .filter(|value| !value.is_empty())?;
    let profile_id = browser
        .profile_id
        .as_deref()
        .filter(|value| !value.is_empty())?;
    // The proof echoes only an endpoint the native owner itself records for
    // this browser, PID and profile.
    let native = snapshot.browsers.get(&browser.id)?;
    if native.cdp_endpoint != cdp_endpoint || native.pid != pid || native.profile_id != profile_id {
        return None;
    }
    if let Some(recorded_boot) = browser.boot_epoch.as_deref() {
        if evidence.current_boot_epoch().as_deref() != Some(recorded_boot) {
            return None;
        }
    }
    let observed = evidence.observed_process(pid)?;
    let actual = observed.executable.clone();
    if let Some(recorded) = snapshot.profile_executables.get(profile_id) {
        if std::path::Path::new(recorded) != actual {
            return None;
        }
    }
    let mut builds = evidence
        .build_executables()
        .into_iter()
        .filter(|(_, executable)| *executable == actual)
        .map(|(build, _)| build);
    let build = builds.next()?;
    if builds.next().is_some() {
        return None;
    }
    // Build resolution takes time; publish only if the same process instance
    // with the same executable is still there afterwards.
    if evidence.observed_process(pid).as_ref() != Some(&observed) {
        return None;
    }
    Some(json!({
        "applied": true,
        "state": "matched",
        "source": "live_process_executable",
        "browserBuild": build,
        "browserPid": pid,
        "cdpEndpoint": cdp_endpoint,
        "profileId": profile_id,
        "actualExecutablePath": actual,
    }))
}

/// Production evidence: the live process executable, as the launch-time
/// `browserBuildProof` observes it, resolved against each build's executable
/// through the launch path's own resolver. Read-only; launches nothing.
pub(crate) struct LiveRetainedBuildEvidence;

impl RetainedBuildEvidence for LiveRetainedBuildEvidence {
    fn observed_process(&self, pid: u32) -> Option<ObservedBrowserProcess> {
        // The same namespace-neutral observer the launch-time proof uses.
        match crate::process_identity::observe_process(pid) {
            crate::process_identity::ProcessObservation::Observed(observation)
                if observation.pid == pid =>
            {
                Some(ObservedBrowserProcess {
                    executable: std::path::PathBuf::from(observation.executable_path?),
                    start_token: observation.start_token.filter(|token| !token.is_empty())?,
                })
            }
            _ => None,
        }
    }

    fn build_executables(
        &self,
    ) -> Vec<(
        agent_browser_service_model::BrowserBuild,
        std::path::PathBuf,
    )> {
        use agent_browser_service_model::BrowserBuild;
        [
            (BrowserBuild::StockChrome, "stock_chrome"),
            (BrowserBuild::StealthcdpChromium, "stealthcdp_chromium"),
        ]
        .into_iter()
        .filter_map(|(build, name)| {
            crate::native::browser_session_host::browser_build_executable(name)
                .ok()
                .and_then(|path| path.canonicalize().ok())
                .map(|path| (build, path))
        })
        .collect()
    }

    fn current_boot_epoch(&self) -> Option<String> {
        crate::process_identity::current_boot_epoch()
    }
}

/// Production read adapter: the current native snapshot, opened read-only.
/// An absent or unreadable store yields `None`, which projects no names.
pub(crate) fn native_snapshot_read_only() -> Option<BrowserSessionState> {
    BrowserSessionSqliteStore::default_session_state_read_only()
        .ok()
        .flatten()
}

pub(crate) fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_browser_service_model::{
        BrowserBuild, BrowserSession, LeaseState, ManagedBrowserInstance, ManagedBrowserSession,
        ManagedBrowserTab, ServiceTabHandleTraceFilter,
    };

    const NOW: u64 = 1_000_000;
    const FORMAL: &str = "session:native:chatgpt-pro";
    const LOGICAL: &str = "research-lane";

    fn native_session(id: &str, name: &str, browser: &str, profile: &str) -> ManagedBrowserSession {
        ManagedBrowserSession {
            restricted_instance: None,
            id: id.to_owned(),
            name: name.to_owned(),
            profile_id: profile.to_owned(),
            browser_id: browser.to_owned(),
            created_at_ms: 1,
            last_activity_at_ms: NOW - 1,
            expires_at_ms: NOW + 60_000,
            current_tab_id: None,
        }
    }

    fn native_browser(
        id: &str,
        profile: &str,
        pid: u32,
        sessions: &[&str],
    ) -> ManagedBrowserInstance {
        ManagedBrowserInstance {
            id: id.to_owned(),
            profile_id: profile.to_owned(),
            pid,
            cdp_endpoint: format!("ws://127.0.0.1:9222/devtools/browser/{id}"),
            desktop: None,
            active_session_ids: sessions.iter().map(|id| (*id).to_owned()).collect(),
        }
    }

    fn native_tab(id: &str, target: &str, browser: &str, session: &str) -> ManagedBrowserTab {
        ManagedBrowserTab {
            id: id.to_owned(),
            target_id: target.to_owned(),
            browser_id: browser.to_owned(),
            session_id: session.to_owned(),
            created_at_ms: 1,
            last_activity_at_ms: NOW - 1,
        }
    }

    fn snapshot() -> BrowserSessionState {
        let mut state = BrowserSessionState::default();
        state.sessions.insert(
            FORMAL.into(),
            native_session(FORMAL, LOGICAL, "browser-1", "profile-1"),
        );
        state.browsers.insert(
            "browser-1".into(),
            native_browser("browser-1", "profile-1", 4242, &[FORMAL]),
        );
        state.tabs.insert(
            "tab-1".into(),
            native_tab("tab-1", "target-1", "browser-1", FORMAL),
        );
        state
    }

    fn handle(session: &str, target: &str) -> ServiceTabHandle {
        ServiceTabHandle {
            browser_id: "browser-1".into(),
            session_name: Some(session.into()),
            tab_id: format!("target:{target}"),
            target_id: Some(target.into()),
            url: Some("https://chatgpt.com/".into()),
            profile_id: Some("profile-1".into()),
            lease_id: Some(session.into()),
            trace_filter: ServiceTabHandleTraceFilter {
                browser_id: Some("browser-1".into()),
                profile_id: Some("profile-1".into()),
                session_id: Some(session.into()),
                ..ServiceTabHandleTraceFilter::default()
            },
            valid: true,
            ..ServiceTabHandle::default()
        }
    }

    // NOW is 1_000_000 ms after the epoch, i.e. 1970-01-01T00:16:40Z.
    const OWNER_FUTURE: &str = "1970-01-01T00:17:40Z";
    const OWNER_PAST: &str = "1970-01-01T00:16:40Z";

    fn owner_session(id: &str) -> BrowserSession {
        BrowserSession {
            id: id.into(),
            lease: LeaseState::Shared,
            profile_id: Some("profile-1".into()),
            browser_ids: vec!["browser-1".into()],
            expires_at: Some(OWNER_FUTURE.into()),
            ..BrowserSession::default()
        }
    }

    fn service_state() -> ServiceState {
        let mut state = ServiceState::default();
        state.sessions.insert(FORMAL.into(), owner_session(FORMAL));
        state.browsers.insert(
            "browser-1".into(),
            BrowserProcess {
                id: "browser-1".into(),
                profile_id: Some("profile-1".into()),
                pid: Some(4242),
                active_session_ids: vec![FORMAL.into()],
                tab_handles: vec![handle(FORMAL, "target-1")],
                ..BrowserProcess::default()
            },
        );
        state.browsers.insert(
            "browser-2".into(),
            BrowserProcess {
                id: "browser-2".into(),
                profile_id: Some("profile-2".into()),
                pid: Some(5151),
                ..BrowserProcess::default()
            },
        );
        state
    }

    fn handles(body: &Value, browser: &str) -> Vec<Value> {
        body["browsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == browser)
            .unwrap()["tabHandles"]
            .as_array()
            .unwrap()
            .clone()
    }

    fn previous_body(state: &ServiceState) -> Value {
        let browsers = state.browsers.values().cloned().collect::<Vec<_>>();
        json!({ "browsers": browsers, "count": browsers.len() })
    }

    fn logical_names(state: &ServiceState, native: &BrowserSessionState) -> Vec<Value> {
        let body = service_browsers_response(state, Some(native), NOW);
        handles(&body, "browser-1")
            .iter()
            .map(|handle| {
                handle
                    .get(LOGICAL_SESSION_NAME_FIELD)
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect()
    }

    #[test]
    fn local_owner_projection_adds_logical_name_and_keeps_formal_fields() {
        let state = service_state();
        let native = snapshot();
        let state_before = serde_json::to_vec(&state).unwrap();
        let native_before = serde_json::to_vec(&native).unwrap();
        let body = service_browsers_response(&state, Some(&native), NOW);
        let handle = &handles(&body, "browser-1")[0];
        assert_eq!(handle[LOGICAL_SESSION_NAME_FIELD], LOGICAL);
        assert_eq!(handle["sessionName"], FORMAL);
        assert_eq!(handle["leaseId"], FORMAL);
        assert_eq!(handle["traceFilter"]["sessionId"], FORMAL);
        assert_eq!(handle["valid"], true);
        // Removing only the added field yields the previous response exactly.
        let mut stripped = body.clone();
        for browser in stripped["browsers"].as_array_mut().unwrap() {
            for handle in browser["tabHandles"].as_array_mut().unwrap() {
                handle
                    .as_object_mut()
                    .unwrap()
                    .remove(LOGICAL_SESSION_NAME_FIELD);
            }
        }
        assert_eq!(stripped, previous_body(&state));
        assert_eq!(serde_json::to_vec(&state).unwrap(), state_before);
        assert_eq!(serde_json::to_vec(&native).unwrap(), native_before);
        // The stored handle remains the formal one existing validators read.
        assert_eq!(
            state.browsers["browser-1"].tab_handles[0]
                .session_name
                .as_deref(),
            Some(FORMAL)
        );
    }

    #[test]
    fn local_owner_projection_without_snapshot_equals_previous_response() {
        let state = service_state();
        assert_eq!(
            service_browsers_response(&state, None, NOW),
            previous_body(&state)
        );
        let empty = BrowserSessionState::default();
        assert_eq!(logical_names(&state, &empty), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_never_parses_formal_id_spelling() {
        let state = service_state();
        let mut native = snapshot();
        native.sessions.get_mut(FORMAL).unwrap().name = String::new();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        native.sessions.get_mut(FORMAL).unwrap().name = "chatgpt:pro".into();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_duplicate_name_and_formal_id_collision() {
        let state = service_state();
        let mut native = snapshot();
        native.sessions.insert(
            "session-9".into(),
            native_session("session-9", LOGICAL, "browser-3", "profile-3"),
        );
        native.browsers.insert(
            "browser-3".into(),
            native_browser("browser-3", "profile-3", 6161, &["session-9"]),
        );
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        native.sessions.get_mut("session-9").unwrap().expires_at_ms = NOW;
        assert_eq!(logical_names(&state, &native), vec![json!(LOGICAL)]);
        let mut native = snapshot();
        let mut other = native_session(LOGICAL, "other-lane", "browser-1", "profile-1");
        other.expires_at_ms = NOW - 1;
        native.sessions.insert(LOGICAL.into(), other);
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_missing_or_expired_native_session() {
        let state = service_state();
        let mut native = snapshot();
        native.sessions.clear();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        native.sessions.get_mut(FORMAL).unwrap().expires_at_ms = NOW;
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        let mut renamed = native_session("session-other", LOGICAL, "browser-1", "profile-1");
        renamed.expires_at_ms = NOW + 1;
        native.sessions.insert(FORMAL.into(), renamed);
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_stale_or_duplicate_target() {
        let state = service_state();
        let mut native = snapshot();
        native.tabs.clear();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        native.tabs.get_mut("tab-1").unwrap().session_id = "session-other".into();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        native.tabs.insert(
            "tab-2".into(),
            native_tab("tab-2", "target-1", "browser-1", FORMAL),
        );
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        let stale = &mut state.browsers.get_mut("browser-1").unwrap().tab_handles[0];
        stale.valid = false;
        stale.stale_reason = Some("tab_closed".into());
        assert_eq!(logical_names(&state, &snapshot()), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_pid_or_process_mismatch() {
        let native = snapshot();
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().pid = Some(9999);
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().pid = None;
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        native.browsers.insert(
            "browser-4".into(),
            native_browser("browser-4", "profile-4", 4242, &[]),
        );
        assert_eq!(logical_names(&service_state(), &native), vec![Value::Null]);
        let mut native = snapshot();
        native
            .idle_closed_browsers
            .insert("browser-1".into(), NOW - 5);
        assert_eq!(logical_names(&service_state(), &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_null_or_mismatched_profile() {
        let native = snapshot();
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().tab_handles[0].profile_id = None;
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().profile_id = None;
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut native = snapshot();
        native.browsers.get_mut("browser-1").unwrap().profile_id = String::new();
        assert_eq!(logical_names(&service_state(), &native), vec![Value::Null]);
        let mut native = snapshot();
        native.sessions.get_mut(FORMAL).unwrap().profile_id = "profile-2".into();
        assert_eq!(logical_names(&service_state(), &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_refuses_disagreeing_formal_fields_or_owner() {
        let native = snapshot();
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().tab_handles[0].lease_id =
            Some("session-other".into());
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state.browsers.get_mut("browser-1").unwrap().tab_handles[0].owner_session_id =
            Some("foreign-owner".into());
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state
            .browsers
            .get_mut("browser-1")
            .unwrap()
            .active_session_ids
            .clear();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_requires_current_service_owner() {
        let native = snapshot();
        // Positive: current Shared owner with a future deadline, and an owner
        // without any deadline.
        assert_eq!(
            logical_names(&service_state(), &native),
            vec![json!(LOGICAL)]
        );
        let mut state = service_state();
        state.sessions.get_mut(FORMAL).unwrap().expires_at = None;
        assert_eq!(logical_names(&state, &native), vec![json!(LOGICAL)]);
        // Elapsed Service deadline while the cached handle is still valid and
        // the native session is still unexpired.
        let mut state = service_state();
        state.sessions.get_mut(FORMAL).unwrap().expires_at = Some(OWNER_PAST.into());
        assert!(state.browsers["browser-1"].tab_handles[0].valid);
        assert!(native.sessions[FORMAL].expires_at_ms > NOW);
        let before = serde_json::to_vec(&state).unwrap();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        assert_eq!(serde_json::to_vec(&state).unwrap(), before);
        assert_eq!(state.sessions[FORMAL].lease, LeaseState::Shared);
        // Retained expired or released lease state.
        for lease in [LeaseState::Expired, LeaseState::Released] {
            let mut state = service_state();
            state.sessions.get_mut(FORMAL).unwrap().lease = lease;
            assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        }
        // Unparseable deadline refuses.
        let mut state = service_state();
        state.sessions.get_mut(FORMAL).unwrap().expires_at = Some("tomorrow".into());
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        // Missing, rekeyed or mismatched owner data.
        let mut state = service_state();
        state.sessions.clear();
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state
            .sessions
            .insert(FORMAL.into(), owner_session("session-other"));
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state.sessions.get_mut(FORMAL).unwrap().browser_ids = vec!["browser-2".into()];
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
        let mut state = service_state();
        state.sessions.get_mut(FORMAL).unwrap().profile_id = Some("profile-2".into());
        assert_eq!(logical_names(&state, &native), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_ignores_forged_service_state_names() {
        // A caller-shaped Service State that already claims a logical name, or
        // names the logical lane as its session, gains nothing from that claim.
        let mut forged = service_state();
        forged.browsers.get_mut("browser-1").unwrap().tab_handles[0] = handle(LOGICAL, "target-1");
        let forged_value = serde_json::to_value(&forged).unwrap();
        let reparsed: ServiceState = serde_json::from_value(forged_value).unwrap();
        assert_eq!(logical_names(&reparsed, &snapshot()), vec![Value::Null]);
        let mut injected = serde_json::to_value(service_state()).unwrap();
        injected["browsers"]["browser-1"]["tabHandles"][0][LOGICAL_SESSION_NAME_FIELD] =
            json!("forged-lane");
        let reparsed: ServiceState = serde_json::from_value(injected).unwrap();
        let empty = BrowserSessionState::default();
        assert_eq!(logical_names(&reparsed, &empty), vec![Value::Null]);
    }

    #[test]
    fn local_owner_projection_leaves_unrelated_browsers_unchanged() {
        let state = service_state();
        let body = service_browsers_response(&state, Some(&snapshot()), NOW);
        assert_eq!(body["count"], 2);
        let unrelated = body["browsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == "browser-2")
            .unwrap()
            .clone();
        assert_eq!(
            unrelated,
            serde_json::to_value(&state.browsers["browser-2"]).unwrap()
        );
    }

    // --- #173: response-time retained-browser build evidence ---------------

    struct FakeEvidence {
        executable: Option<std::path::PathBuf>,
        builds: Vec<(BrowserBuild, std::path::PathBuf)>,
        boot: Option<String>,
        /// What every observation after the first returns; `None` repeats the first.
        later: Option<Option<ObservedBrowserProcess>>,
        observations: std::cell::Cell<u32>,
    }

    impl RetainedBuildEvidence for FakeEvidence {
        fn observed_process(&self, pid: u32) -> Option<ObservedBrowserProcess> {
            let count = self.observations.get();
            self.observations.set(count + 1);
            if pid != 4242 {
                return None;
            }
            if count > 0 {
                if let Some(later) = &self.later {
                    return later.clone();
                }
            }
            self.executable
                .clone()
                .map(|executable| ObservedBrowserProcess {
                    executable,
                    start_token: "linux:boot-1:100".into(),
                })
        }
        fn build_executables(&self) -> Vec<(BrowserBuild, std::path::PathBuf)> {
            self.builds.clone()
        }
        fn current_boot_epoch(&self) -> Option<String> {
            self.boot.clone()
        }
    }

    const STOCK: &str = "/opt/google/chrome/chrome";
    const STEALTH: &str = "/opt/stealthcdp/chrome";

    fn evidence(executable: &str) -> FakeEvidence {
        FakeEvidence {
            executable: Some(executable.into()),
            builds: vec![
                (BrowserBuild::StockChrome, STOCK.into()),
                (BrowserBuild::StealthcdpChromium, STEALTH.into()),
            ],
            boot: Some("boot-1".into()),
            later: None,
            observations: std::cell::Cell::new(0),
        }
    }

    fn retained_state() -> ServiceState {
        let mut state = service_state();
        let browser = state.browsers.get_mut("browser-1").unwrap();
        browser.cdp_endpoint = Some("ws://127.0.0.1:9222/devtools/browser/browser-1".into());
        browser.boot_epoch = Some("boot-1".into());
        state
    }

    fn proof_of(
        state: &ServiceState,
        native: &BrowserSessionState,
        evidence: &FakeEvidence,
    ) -> Value {
        let body =
            service_browsers_response_with_build_evidence(state, Some(native), NOW, evidence);
        body["browsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == "browser-1")
            .unwrap()
            .get(BROWSER_BUILD_PROOF_FIELD)
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[test]
    fn retained_build_proof_projects_the_live_executable_build_in_the_consumer_shape() {
        let state = retained_state();
        let native = snapshot();
        let state_before = serde_json::to_vec(&state).unwrap();
        let body = service_browsers_response_with_build_evidence(
            &state,
            Some(&native),
            NOW,
            &evidence(STOCK),
        );
        let browser = body["browsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == "browser-1")
            .unwrap()
            .clone();
        let proof = &browser[BROWSER_BUILD_PROOF_FIELD];
        assert_eq!(proof["applied"], true);
        assert_eq!(proof["state"], "matched");
        assert_eq!(proof["source"], "live_process_executable");
        assert_eq!(proof["browserBuild"], "stock_chrome");
        assert_eq!(proof["browserPid"], 4242);
        assert_eq!(proof["cdpEndpoint"], browser["cdpEndpoint"]);
        assert_eq!(proof["profileId"], browser["profileId"]);
        assert_eq!(proof["actualExecutablePath"], STOCK);
        // The same row still carries the qualified logical name.
        assert_eq!(
            browser["tabHandles"][0][LOGICAL_SESSION_NAME_FIELD],
            LOGICAL
        );
        // Removing only the added fields yields the previous response exactly.
        let mut stripped = body.clone();
        for browser in stripped["browsers"].as_array_mut().unwrap() {
            browser
                .as_object_mut()
                .unwrap()
                .remove(BROWSER_BUILD_PROOF_FIELD);
            for handle in browser["tabHandles"].as_array_mut().unwrap() {
                handle
                    .as_object_mut()
                    .unwrap()
                    .remove(LOGICAL_SESSION_NAME_FIELD);
            }
        }
        assert_eq!(stripped, previous_body(&state));
        assert_eq!(serde_json::to_vec(&state).unwrap(), state_before);
        // Stealth is reported as stealth, from the executable, not a label.
        assert_eq!(
            proof_of(&state, &native, &evidence(STEALTH))["browserBuild"],
            "stealthcdp_chromium"
        );
    }

    #[test]
    fn retained_build_proof_is_absent_for_missing_or_unmatched_live_evidence() {
        let state = retained_state();
        let native = snapshot();
        // Process gone or unobservable.
        let gone = FakeEvidence {
            executable: None,
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &gone), Value::Null);
        // Executable is no configured build.
        assert_eq!(
            proof_of(&state, &native, &evidence("/usr/bin/other")),
            Value::Null
        );
        // Ambiguous: two builds resolve to the same executable.
        let ambiguous = FakeEvidence {
            builds: vec![
                (BrowserBuild::StockChrome, STOCK.into()),
                (BrowserBuild::StealthcdpChromium, STOCK.into()),
            ],
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &ambiguous), Value::Null);
        // No configured build is available at all (no default is guessed).
        let none = FakeEvidence {
            builds: vec![],
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &none), Value::Null);
    }

    #[test]
    fn retained_build_proof_is_absent_for_stale_or_mismatched_identity() {
        let native = snapshot();
        // Row recorded on a prior boot.
        let mut state = retained_state();
        state.browsers.get_mut("browser-1").unwrap().boot_epoch = Some("boot-0".into());
        assert_eq!(proof_of(&state, &native, &evidence(STOCK)), Value::Null);
        // Current boot unknown while the row claims one.
        let unknown = FakeEvidence {
            boot: None,
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&retained_state(), &native, &unknown), Value::Null);
        // Missing endpoint on the row.
        let mut state = retained_state();
        state.browsers.get_mut("browser-1").unwrap().cdp_endpoint = None;
        assert_eq!(proof_of(&state, &native, &evidence(STOCK)), Value::Null);
        // Recorded profile executable disagrees with the live executable.
        let mut recorded = snapshot();
        recorded
            .profile_executables
            .insert("profile-1".into(), STEALTH.into());
        assert_eq!(
            proof_of(&retained_state(), &recorded, &evidence(STOCK)),
            Value::Null
        );
        // ...and agreeing record keeps the proof.
        let mut agreeing = snapshot();
        agreeing
            .profile_executables
            .insert("profile-1".into(), STOCK.into());
        assert_eq!(
            proof_of(&retained_state(), &agreeing, &evidence(STOCK))["browserBuild"],
            "stock_chrome"
        );
    }

    #[test]
    fn retained_build_proof_requires_the_same_qualified_join_as_the_logical_name() {
        // Native pid disagrees: no logical name and no build proof.
        let mut native = snapshot();
        native.browsers.get_mut("browser-1").unwrap().pid = 9999;
        assert_eq!(
            proof_of(&retained_state(), &native, &evidence(STOCK)),
            Value::Null
        );
        // No native snapshot: response equals the previous body.
        let state = retained_state();
        assert_eq!(
            service_browsers_response_with_build_evidence(&state, None, NOW, &evidence(STOCK)),
            previous_body(&state)
        );
        // Owner expired: no proof.
        let mut expired = retained_state();
        expired.sessions.get_mut(FORMAL).unwrap().expires_at = Some(OWNER_PAST.into());
        assert_eq!(
            proof_of(&expired, &snapshot(), &evidence(STOCK)),
            Value::Null
        );
        // A forged stored proof is not trusted or echoed as qualified evidence.
        let mut forged = serde_json::to_value(retained_state()).unwrap();
        forged["browsers"]["browser-1"][BROWSER_BUILD_PROOF_FIELD] =
            json!({"applied": true, "browserBuild": "stock_chrome"});
        let reparsed: ServiceState = serde_json::from_value(forged).unwrap();
        let empty = BrowserSessionState::default();
        assert_eq!(proof_of(&reparsed, &empty, &evidence(STOCK)), Value::Null);
    }

    #[test]
    fn retained_build_proof_leaves_unrelated_browsers_unchanged() {
        let state = retained_state();
        let body = service_browsers_response_with_build_evidence(
            &state,
            Some(&snapshot()),
            NOW,
            &evidence(STOCK),
        );
        let unrelated = body["browsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|candidate| candidate["id"] == "browser-2")
            .unwrap()
            .clone();
        assert_eq!(
            unrelated,
            serde_json::to_value(&state.browsers["browser-2"]).unwrap()
        );
    }

    #[test]
    fn retained_build_proof_requires_the_native_owner_cdp_endpoint() {
        // Same browser, pid, profile, lease and handles; only the Service row's
        // endpoint differs from the native owner's endpoint.
        let mut state = retained_state();
        state.browsers.get_mut("browser-1").unwrap().cdp_endpoint =
            Some("ws://127.0.0.1:9333/devtools/browser/unrelated".into());
        assert_eq!(proof_of(&state, &snapshot(), &evidence(STOCK)), Value::Null);
        // Native owner missing its endpoint agreement entirely.
        let mut native = snapshot();
        native.browsers.get_mut("browser-1").unwrap().cdp_endpoint = String::new();
        assert_eq!(
            proof_of(&retained_state(), &native, &evidence(STOCK)),
            Value::Null
        );
        // Control: agreeing endpoints keep the proof and echo the agreed value.
        let proof = proof_of(&retained_state(), &snapshot(), &evidence(STOCK));
        assert_eq!(
            proof["cdpEndpoint"],
            "ws://127.0.0.1:9222/devtools/browser/browser-1"
        );
    }

    #[test]
    fn retained_build_proof_requires_the_same_process_across_build_resolution() {
        let state = retained_state();
        let native = snapshot();
        // Process disappears while builds are being resolved.
        let vanished = FakeEvidence {
            later: Some(None),
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &vanished), Value::Null);
        // A different process instance (new start token) takes the pid.
        let replaced = FakeEvidence {
            later: Some(Some(ObservedBrowserProcess {
                executable: STOCK.into(),
                start_token: "linux:boot-1:999".into(),
            })),
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &replaced), Value::Null);
        // The executable changes between observations.
        let swapped = FakeEvidence {
            later: Some(Some(ObservedBrowserProcess {
                executable: STEALTH.into(),
                start_token: "linux:boot-1:100".into(),
            })),
            ..evidence(STOCK)
        };
        assert_eq!(proof_of(&state, &native, &swapped), Value::Null);
        // Control: a steady process keeps the proof, observed before and after.
        let steady = evidence(STOCK);
        assert_eq!(
            proof_of(&state, &native, &steady)["browserBuild"],
            "stock_chrome"
        );
        assert!(steady.observations.get() >= 2);
    }
}
