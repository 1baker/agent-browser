use super::*;
use agent_browser_service_model::{BrowserProfileCatalogEntry, BrowserProfileKind};
use serde_json::json;

#[test]
fn native_broker_retained_formal_owner_expiry_is_independent_of_native_expiry() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-09T12:00:00Z")
        .unwrap()
        .to_utc();
    let mut owner = agent_browser_service_model::BrowserSession {
        expires_at: Some("2026-11-09T12:00:01Z".into()),
        ..agent_browser_service_model::BrowserSession::default()
    };
    assert!(require_service_owner_current(&owner, now).is_ok());
    for expiry in ["2026-11-09T11:59:59Z", "2026-11-09T12:00:00Z", "unproven"] {
        owner.expires_at = Some(expiry.into());
        assert!(require_service_owner_current(&owner, now).is_err());
    }
    owner.expires_at = None; // No service TTL is invented; native expiry is checked separately.
    assert!(require_service_owner_current(&owner, now).is_ok());
    owner.lease = agent_browser_service_model::LeaseState::Released;
    assert!(require_service_owner_current(&owner, now).is_err());
}

fn fixture() -> (BrowserSessionState, BrowserProfileCatalog, Value) {
    let mut state = BrowserSessionState::default();
    state.sessions.insert(
        "native-session:fixture".into(),
        ManagedBrowserSession {
            restricted_instance: None,
            id: "native-session:fixture".into(),
            name: "owned-pro".into(),
            profile_id: "profile".into(),
            browser_id: "browser".into(),
            created_at_ms: 10,
            last_activity_at_ms: 10,
            expires_at_ms: 1000,
            current_tab_id: Some("tab".into()),
        },
    );
    state.browsers.insert(
        "browser".into(),
        ManagedBrowserInstance {
            id: "browser".into(),
            profile_id: "profile".into(),
            pid: 42,
            cdp_endpoint: "synthetic".into(),
            desktop: None,
            active_session_ids: vec!["native-session:fixture".into()],
        },
    );
    state.tabs.insert(
        "tab".into(),
        ManagedBrowserTab {
            id: "tab".into(),
            target_id: "target".into(),
            browser_id: "browser".into(),
            session_id: "native-session:fixture".into(),
            created_at_ms: 10,
            last_activity_at_ms: 10,
        },
    );
    let mut catalog = BrowserProfileCatalog::default();
    catalog.profiles.insert(
        "profile".into(),
        BrowserProfileCatalogEntry {
            id: "profile".into(),
            name: "synthetic".into(),
            user_data_dir: "/synthetic/not-opened".into(),
            kind: BrowserProfileKind::Named,
        },
    );
    (
        state,
        catalog,
        json!({"serviceTabHandle": {"valid":true, "logicalSessionName":"owned-pro", "sessionName":"native-session:fixture",
        "ownerSessionId":"native-session:fixture", "profileId":"profile", "browserId":"browser",
        "tabId":"tab", "targetId":"target"}}),
    )
}

#[test]
fn native_broker_retained_selection_separates_recorded_lane_and_formal_owner() {
    let (state, catalog, command) = fixture();
    let selected = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    assert_eq!(selected.lane(), "owned-pro");
    assert_eq!(selected.session_id(), "native-session:fixture");
    for field in [
        "sessionName",
        "logicalSessionName",
        "ownerSessionId",
        "profileId",
        "browserId",
        "tabId",
        "targetId",
        "valid",
    ] {
        let mut invalid = command.clone();
        invalid["serviceTabHandle"][field] = json!("foreign");
        assert!(
            Selection::from_state(&state, &catalog, "owned-pro", &invalid, 100).is_err(),
            "{field}"
        );
    }
    assert!(
        Selection::from_state(&state, &catalog, "native-session:fixture", &command, 100).is_err()
    );
}

#[test]
fn native_broker_retained_selection_refuses_ambiguity_expiry_and_retarget() {
    let (mut state, catalog, command) = fixture();
    let selected = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    assert!(Selection::from_state(&state, &catalog, "owned-pro", &command, 1000).is_err());
    let mut duplicate = state.sessions.values().next().unwrap().clone();
    duplicate.id = "other-owner".into();
    state.sessions.insert(duplicate.id.clone(), duplicate);
    assert!(Selection::from_state(&state, &catalog, "owned-pro", &command, 100).is_err());
    state.sessions.remove("other-owner");
    state.sessions.values_mut().next().unwrap().expires_at_ms = 2000;
    let renewed = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    assert!(selected.require_current(&renewed).is_err());
    state.sessions.values_mut().next().unwrap().expires_at_ms = 1000;
    state.browsers.values_mut().next().unwrap().pid = 43;
    let replaced = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    assert!(selected.require_current(&replaced).is_err());
}

#[test]
fn native_broker_retained_cache_missing_refuses_without_browser_or_profile_io() {
    let (state, catalog, command) = fixture();
    let selected = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    let mut daemon = DaemonState::new();
    daemon.browser_session_manager_owned = true;
    assert!(
        matches!(CachedClient::capture(&daemon, selected), Err(error) if error == "broker_retained_cache_missing")
    );
    assert!(daemon.browser.is_none());
}

#[test]
fn native_broker_retained_worker_refuses_missing_cache_without_recovery() {
    let (state, catalog, command) = fixture();
    let selected = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    let runtime =
        crate::native::browser_session_runtime::BrowserManagerRuntime::start(Default::default())
            .unwrap();
    let gateway = runtime.retained_broker_runtime();
    assert!(
        matches!(gateway.capture(selected.clone()), Err(error) if error == "broker_retained_cache_missing")
    );
    assert!(
        matches!(gateway.capture(selected), Err(error) if error == "broker_retained_cache_missing")
    );
}

#[tokio::test]
async fn native_broker_retained_missing_host_does_not_construct_one() {
    let shared = Arc::new(std::sync::Mutex::new(None));
    assert!(
        crate::native::browser_session_host::capture_shared_guarded_client(
            shared.clone(),
            "owned-pro".into(),
            serde_json::json!({})
        )
        .await
        .is_err()
    );
    assert!(shared.lock().unwrap().is_none());
}

fn disposable_fixture() -> (BrowserSessionState, BrowserProfileCatalog, Value) {
    let (mut state, mut catalog, command) = fixture();
    let mut profile = catalog.profiles.remove("profile").unwrap();
    profile.kind = BrowserProfileKind::Disposable;
    state.disposable_profiles.insert(
        "profile".into(),
        agent_browser_service_model::ManagedDisposableProfile {
            profile,
            policy_id: "synthetic-policy".into(),
            session_name: "owned-pro".into(),
            user_data_root: "/synthetic".into(),
            created_at_ms: 10,
            cleanup_delay_ms: 0,
            cleanup_eligible_at_ms: None,
        },
    );
    (state, catalog, command)
}

#[test]
fn native_broker_retained_selection_reads_disposable_allocation_without_catalog_entry() {
    let (state, catalog, command) = disposable_fixture();
    assert!(catalog.profiles.is_empty());
    let selected = Selection::from_state(&state, &catalog, "owned-pro", &command, 100).unwrap();
    assert_eq!(selected.profile, PathBuf::from("/synthetic/not-opened"));
}

#[test]
fn native_broker_retained_selection_refuses_conflicting_disposable_sources() {
    let (state, catalog, command) = disposable_fixture();
    let (_, named, _) = fixture();
    // Same ID in both sources.
    assert!(Selection::from_state(&state, &named, "owned-pro", &command, 100).is_err());
    // Allocation recorded for another lane.
    let mut other_lane = state.clone();
    other_lane
        .disposable_profiles
        .get_mut("profile")
        .unwrap()
        .session_name = "other".into();
    assert!(Selection::from_state(&other_lane, &catalog, "owned-pro", &command, 100).is_err());
    // Missing from both sources.
    let mut missing = state.clone();
    missing.disposable_profiles.clear();
    assert!(Selection::from_state(&missing, &catalog, "owned-pro", &command, 100).is_err());
}
