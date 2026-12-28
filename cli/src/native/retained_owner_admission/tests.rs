use super::*;
use agent_browser_service_model::{
    ProfileAccessMode, ProfileAccessPolicyState, ServiceProfileAccessPolicy,
};

pub(crate) fn fixture() -> (Request, BrowserSessionState, BrowserProfileCatalog) {
    let request = Request::parse(json!({
        "schemaVersion":REQUEST_SCHEMA,"admissionId":"synthetic-admission-001",
        "sessionName":"synthetic-owner","sessionId":"session:synthetic-owner:fixture:1",
        "browserId":"browser:fixture:1","profileId":"fixture","tabId":"target:SYNTHETIC","targetId":"SYNTHETIC",
        "expectedPid":4242,"expectedStartToken":"synthetic-start","expectedExecutableSha256":"a".repeat(64),
        "expiresAtMs":1300000,"minimumRemainingMs":120000,
        "serviceName":"chatgpt","agentName":"AuraCall","taskName":"Synthetic original roundtrip"
    })).unwrap();
    let mut native = BrowserSessionState::default();
    native.sessions.insert(
        request.session_id.clone(),
        ManagedBrowserSession {
            restricted_instance: None,
            id: request.session_id.clone(),
            name: request.session_name.clone(),
            profile_id: request.profile_id.clone(),
            browser_id: request.browser_id.clone(),
            created_at_ms: 1,
            last_activity_at_ms: 2,
            expires_at_ms: 3,
            current_tab_id: Some(request.tab_id.clone()),
        },
    );
    native.browsers.insert(
        request.browser_id.clone(),
        ManagedBrowserInstance {
            id: request.browser_id.clone(),
            profile_id: request.profile_id.clone(),
            pid: 4242,
            cdp_endpoint: "http://127.0.0.1:9422".into(),
            desktop: None,
            active_session_ids: vec![request.session_id.clone()],
        },
    );
    native.tabs.insert(
        request.tab_id.clone(),
        ManagedBrowserTab {
            id: request.tab_id.clone(),
            target_id: request.target_id.clone(),
            browser_id: request.browser_id.clone(),
            session_id: request.session_id.clone(),
            created_at_ms: 1,
            last_activity_at_ms: 2,
        },
    );
    let mut catalog = BrowserProfileCatalog::default();
    catalog.profiles.insert(
        request.profile_id.clone(),
        BrowserProfileCatalogEntry {
            id: request.profile_id.clone(),
            name: "Existing synthetic profile".into(),
            user_data_dir: "/synthetic/profile".into(),
            kind: agent_browser_service_model::BrowserProfileKind::Disposable,
        },
    );
    (request, native, catalog)
}

#[test]
fn retained_owner_admission_actual_http_projection_has_no_handle_until_explicit_publication() {
    let (request, mut native, catalog) = fixture();
    let mut state = ServiceState::default();
    let before = super::super::browser_navigation::managed_observation::service_browsers_response(
        &state,
        Some(&native),
        1000000,
    );
    assert_eq!(before["count"], 0);
    let selected = select(&native, &catalog, &request).unwrap();
    request.check_lifetime(1000000, 300000).unwrap();
    let result = publish(
        &mut state,
        &selected,
        &request,
        "https://example.test/original",
        1000000,
    )
    .unwrap();
    native
        .sessions
        .get_mut(&request.session_id)
        .unwrap()
        .expires_at_ms = request.expires_at_ms;
    let after = super::super::browser_navigation::managed_observation::service_browsers_response(
        &state,
        Some(&native),
        1000000,
    );
    assert_eq!(after["count"], 1);
    let handle = &after["browsers"][0]["tabHandles"][0];
    assert_eq!(handle["valid"], true);
    assert_eq!(handle["sessionName"], request.session_id);
    assert_eq!(handle["logicalSessionName"], request.session_name);
    assert_eq!(handle["profileId"], request.profile_id);
    assert_eq!(handle["targetId"], request.target_id);
    assert_eq!(result["serviceTabHandle"], *handle);
    let child = state.tabs[&request.tab_id].profile_access.as_ref().unwrap();
    assert_eq!(
        child.identity_assurance,
        ProfileIdentityAssurance::SelfDeclared
    );
    assert_eq!(child.connection_state, ProfileConnectionState::Disconnected);
    assert!(child.permissions.contains(&ProfilePermission::TabObserve));
    assert!(child
        .permissions
        .contains(&ProfilePermission::TabControlOwn));
    assert!(!child
        .permissions
        .contains(&ProfilePermission::LifecycleManage));
    assert!(!child.permissions.contains(&ProfilePermission::PolicyWrite));
    assert_eq!(
        state.sessions[&request.session_id].cleanup,
        SessionCleanupPolicy::Detach
    );
}

#[test]
fn retained_owner_admission_closed_request_cannot_confer_grant_or_assurance() {
    let (request, _, _) = fixture();
    for key in [
        "valid",
        "profileAccess",
        "identityAssurance",
        "policy",
        "taskAuthority",
        "activityAtMs",
    ] {
        let mut value = serde_json::to_value(&request).unwrap();
        value[key] = json!(true);
        assert!(Request::parse(value).is_err(), "{key}");
    }
}

#[test]
fn retained_owner_admission_finite_horizon_never_exceeds_actual_policy() {
    let (mut request, _, _) = fixture();
    assert!(request.check_lifetime(1000000, 300000).is_ok());
    assert!(request.check_lifetime(1300001, 300000).is_err());
    assert!(request.check_lifetime(1000000, 299999).is_err());
    request.minimum_remaining_ms = 300001;
    assert!(request.check_lifetime(1000000, 300000).is_err());
    request.expires_at_ms = 10000000;
    request.minimum_remaining_ms = 9000000;
    assert!(request.check_lifetime(1000000, 300000).is_err());
}

#[test]
fn retained_owner_admission_requires_exact_native_tuple_and_unique_owner() {
    let (request, native, catalog) = fixture();
    let mut changed = native.clone();
    changed.tabs.get_mut(&request.tab_id).unwrap().target_id = "OTHER".into();
    assert!(select(&changed, &catalog, &request).is_err());
    let mut changed = native.clone();
    changed.browsers.get_mut(&request.browser_id).unwrap().pid += 1;
    assert!(select(&changed, &catalog, &request).is_err());
    let mut changed = native.clone();
    let mut peer = changed.sessions[&request.session_id].clone();
    peer.id = "other".into();
    changed.sessions.insert(peer.id.clone(), peer);
    assert!(select(&changed, &catalog, &request).is_err());
    let mut changed = native.clone();
    changed.tabs.get_mut(&request.tab_id).unwrap().session_id = "foreign".into();
    assert!(select(&changed, &catalog, &request).is_err());
}

#[test]
fn retained_owner_admission_existing_profile_policy_is_not_elevated_by_local_labels() {
    let (request, native, catalog) = fixture();
    let selected = select(&native, &catalog, &request).unwrap();
    for mode in [ProfileAccessMode::Restricted, ProfileAccessMode::Exclusive] {
        let mut state = ServiceState::default();
        let mut policy = ServiceProfileAccessPolicy::shared_local_default(&request.profile_id);
        policy.mode = mode;
        state.profiles.insert(
            request.profile_id.clone(),
            BrowserProfile {
                id: request.profile_id.clone(),
                user_data_dir: Some(selected.profile.user_data_dir.clone()),
                access_policy: Some(policy),
                ..BrowserProfile::default()
            },
        );
        let before = state.clone();
        assert!(preflight(&state, &selected, &request).is_err());
        assert_eq!(state, before);
    }
    let mut state = ServiceState::default();
    let mut policy = ServiceProfileAccessPolicy::shared_local_default(&request.profile_id);
    policy.state = ProfileAccessPolicyState::Draining;
    state.profiles.insert(
        request.profile_id.clone(),
        BrowserProfile {
            id: request.profile_id.clone(),
            user_data_dir: Some(selected.profile.user_data_dir.clone()),
            access_policy: Some(policy),
            ..BrowserProfile::default()
        },
    );
    assert!(preflight(&state, &selected, &request).is_err());
}

#[test]
fn retained_owner_admission_conflicts_preserve_existing_state() {
    let (request, native, catalog) = fixture();
    let selected = select(&native, &catalog, &request).unwrap();
    let mut state = ServiceState::default();
    state.tabs.insert(
        request.tab_id.clone(),
        BrowserTab {
            id: request.tab_id.clone(),
            browser_id: "foreign".into(),
            ..BrowserTab::default()
        },
    );
    let before = state.clone();
    assert!(publish(
        &mut state,
        &selected,
        &request,
        "https://example.test",
        1000000
    )
    .is_err());
    assert_eq!(state, before);
}

#[test]
fn retained_owner_admission_cannot_bypass_policy_through_an_alias_profile() {
    let (request, native, catalog) = fixture();
    let selected = select(&native, &catalog, &request).unwrap();
    let mut state = ServiceState::default();
    state.profiles.insert(
        "restricted-alias".into(),
        BrowserProfile {
            id: "restricted-alias".into(),
            user_data_dir: Some(selected.profile.user_data_dir.clone()),
            ..BrowserProfile::default()
        },
    );
    assert!(preflight(&state, &selected, &request)
        .unwrap_err()
        .contains("existing_profile_owner_conflict"));
    let mut catalog = catalog;
    let mut alias = selected.profile.clone();
    alias.id = "other".into();
    catalog.profiles.insert(alias.id.clone(), alias);
    assert!(select(&native, &catalog, &request).is_err());
}

#[test]
fn retained_owner_admission_child_rejects_task_label_changes_instead_of_loosening_authority() {
    use agent_browser_service_model::{evaluate_profile_child_access, ProfileChildAccessRequest};
    let (request, native, catalog) = fixture();
    let selected = select(&native, &catalog, &request).unwrap();
    let mut state = ServiceState::default();
    publish(
        &mut state,
        &selected,
        &request,
        "https://example.test/original",
        1000000,
    )
    .unwrap();
    let policy = state.profiles[&request.profile_id]
        .access_policy
        .as_ref()
        .unwrap();
    let child = state.tabs[&request.tab_id].profile_access.as_ref().unwrap();
    let changed = super::super::service_request_provenance::stable_self_declared_subject(
        Some(&request.service_name),
        Some(&request.agent_name),
        Some("different-run-task"),
    )
    .unwrap();
    let denial = evaluate_profile_child_access(ProfileChildAccessRequest {
        child,
        current_policy: policy,
        subject_id: Some(&changed),
        assurance: ProfileIdentityAssurance::SelfDeclared,
        connection_instance_id: "current-source-connection",
        permission: ProfilePermission::TabObserve,
        reconnect: true,
    });
    assert!(!denial.allowed);
    assert_eq!(denial.reason, "subject_mismatch");
}

struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p =
            std::env::temp_dir().join(format!("retained-owner-admission-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn retained_owner_admission_missing_native_store_does_not_bootstrap_a_profile_or_directory() {
    let temp = Temp::new();
    let guard = crate::test_utils::EnvGuard::new(&["HOME", "AGENT_BROWSER_TEST_ALLOW_LIVE_HOME"]);
    guard.set("HOME", temp.0.to_str().unwrap());
    guard.set("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1");
    let (request, _, _) = fixture();
    let path =
        super::super::browser_session_store::BrowserSessionSqliteStore::default_sqlite_path()
            .unwrap();
    assert!(!path.parent().unwrap().exists());
    assert!(require_existing_owner(&request).is_err());
    assert!(!path.parent().unwrap().exists());
}

#[test]
fn retained_owner_admission_claim_and_resource_are_once_and_inspect_is_historical() {
    let temp = Temp::new();
    let root = temp.0.join("journal");
    let (request, _, _) = fixture();
    let claim = Claim::create(&root, &request).unwrap();
    let pending = inspect(&root, &request.admission_id).unwrap();
    assert_eq!(pending["state"], "PENDING_OR_UNCERTAIN");
    assert_eq!(pending["freshAuthority"], false);
    assert!(pending.get("request").is_none());
    assert!(Claim::create(&root, &request).is_err());
    let mut second = request.clone();
    second.admission_id = "different-request".into();
    assert!(Claim::create(&root, &second).is_err());
    claim
        .finish(&Ok(
            json!({"admissionId":request.admission_id,"original":"receipt"}),
        ))
        .unwrap();
    assert!(claim.finish(&Ok(json!({"replayed":true}))).is_err());
    let readback = inspect(&root, &request.admission_id).unwrap();
    assert_eq!(readback["result"]["original"], "receipt");
    assert_eq!(readback["historicalReadback"], true);
    assert_eq!(readback["freshAuthority"], false);
}

#[test]
fn retained_owner_admission_readback_refuses_a_foreign_terminal_receipt() {
    let temp = Temp::new();
    let root = temp.0.join("journal");
    let (request, _, _) = fixture();
    let claim = Claim::create(&root, &request).unwrap();
    assert!(claim.finish(&Ok(json!({"admissionId":"foreign"}))).is_err());
    claim
        .finish(&Ok(json!({"admissionId":request.admission_id})))
        .unwrap();
    let terminal = root.join(format!("{}.terminal.json", request.admission_id));
    let mut value: Value = serde_json::from_slice(&fs::read(&terminal).unwrap()).unwrap();
    value["requestSha256"] = json!("wrong");
    fs::write(&terminal, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(inspect(&root, &request.admission_id)
        .unwrap_err()
        .contains("correlation_mismatch"));
}

#[cfg(unix)]
#[test]
fn retained_owner_admission_private_file_rejects_public_permissions_and_symlink() {
    use std::os::unix::fs::PermissionsExt;
    let temp = Temp::new();
    let path = temp.0.join("request.json");
    let (request, _, _) = fixture();
    fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read_request(&path).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(read_request(&path).is_ok());
    let link = temp.0.join("link.json");
    std::os::unix::fs::symlink(path, &link).unwrap();
    assert!(read_request(&link).is_err());
    assert!(inspect(&temp.0, "../escape").is_err());
}

/// Move the fixture profile from the named catalog into the native disposable
/// allocation table, the shape a disposable-launched retained owner actually has.
fn disposable_fixture() -> (Request, BrowserSessionState, BrowserProfileCatalog) {
    let (request, mut native, mut catalog) = fixture();
    let profile = catalog.profiles.remove(&request.profile_id).unwrap();
    native.disposable_profiles.insert(
        request.profile_id.clone(),
        agent_browser_service_model::ManagedDisposableProfile {
            profile,
            policy_id: "synthetic-policy".into(),
            session_name: request.session_name.clone(),
            user_data_root: "/synthetic".into(),
            created_at_ms: 1,
            cleanup_delay_ms: 0,
            cleanup_eligible_at_ms: None,
        },
    );
    (request, native, catalog)
}

#[test]
fn retained_owner_admission_selects_disposable_allocation_without_catalog_entry() {
    let (request, native, catalog) = disposable_fixture();
    assert!(catalog.profiles.is_empty());
    let selected = select(&native, &catalog, &request).unwrap();
    assert_eq!(
        selected.profile,
        native.disposable_profiles[&request.profile_id].profile
    );
}

#[test]
fn retained_owner_admission_refuses_conflicting_or_mismatched_profile_sources() {
    let (request, native, catalog) = fixture();
    // Absent from both sources keeps the original refusal.
    let mut empty = catalog.clone();
    empty.profiles.clear();
    assert_eq!(
        select(&native, &empty, &request).err().as_deref(),
        Some("retained_admission_profile_missing")
    );
    // The same ID in both the named catalog and a disposable allocation is ambiguous.
    let (_, disposable, _) = disposable_fixture();
    let mut both = native.clone();
    both.disposable_profiles = disposable.disposable_profiles.clone();
    assert!(select(&both, &catalog, &request).is_err());
    // A disposable allocation recorded for another lane, kind, or ID is refused.
    for mutate in [
        |a: &mut agent_browser_service_model::ManagedDisposableProfile| {
            a.session_name = "other-lane".into()
        },
        |a: &mut agent_browser_service_model::ManagedDisposableProfile| {
            a.profile.kind = agent_browser_service_model::BrowserProfileKind::Named
        },
        |a: &mut agent_browser_service_model::ManagedDisposableProfile| {
            a.profile.id = "other".into()
        },
        |a: &mut agent_browser_service_model::ManagedDisposableProfile| {
            a.profile.user_data_dir = "relative".into()
        },
    ] {
        let (request, mut native, catalog) = disposable_fixture();
        mutate(
            native
                .disposable_profiles
                .get_mut(&request.profile_id)
                .unwrap(),
        );
        assert!(select(&native, &catalog, &request).is_err());
    }
    // Another profile, named or disposable, aliasing the same path is refused.
    let (request, native, mut catalog) = disposable_fixture();
    let mut alias = native.disposable_profiles[&request.profile_id]
        .profile
        .clone();
    alias.id = "alias".into();
    catalog.profiles.insert("alias".into(), alias.clone());
    assert!(select(&native, &catalog, &request).is_err());
    let (request, mut native, catalog) = disposable_fixture();
    let mut allocation = native.disposable_profiles[&request.profile_id].clone();
    allocation.profile = alias;
    native
        .disposable_profiles
        .insert("alias".into(), allocation);
    assert!(select(&native, &catalog, &request).is_err());
}

#[test]
fn retained_owner_admission_explicit_continuation_request_is_closed_and_versioned() {
    let (request, _, _) = fixture();
    let mut value = serde_json::to_value(&request).unwrap();
    value["schemaVersion"] =
        json!("agent-browser.retained-owner-admission-continuation-request.v1");
    value["admissionId"] = json!("synthetic-continuation-001");
    value["originalAdmissionId"] = json!(request.admission_id);
    value["originalTerminalSha256"] = json!("b".repeat(64));
    assert!(
        Request::parse(value.clone()).is_ok(),
        "explicit continuation must be supported"
    );
    value["schemaVersion"] = json!(REQUEST_SCHEMA);
    assert!(
        Request::parse(value).is_err(),
        "legacy admission cannot carry continuation authority"
    );
}

fn continuation_fixture() -> (Temp, Request, Selected, ServiceState) {
    let temp = Temp::new();
    let root = temp.0.join("journal");
    let (original, native, catalog) = fixture();
    let selected = select(&native, &catalog, &original).unwrap();
    let mut state = ServiceState::default();
    let claim = Claim::create(&root, &original).unwrap();
    let result = publish(
        &mut state,
        &selected,
        &original,
        "https://example.test/original",
        1000000,
    )
    .unwrap();
    claim.finish(&Ok(result)).unwrap();
    let terminal = fs::read(root.join(format!("{}.terminal.json", original.admission_id))).unwrap();
    let mut value = serde_json::to_value(&original).unwrap();
    value["schemaVersion"] = json!(CONTINUATION_SCHEMA);
    value["admissionId"] = json!("synthetic-continuation-001");
    value["originalAdmissionId"] = json!(original.admission_id);
    value["originalTerminalSha256"] = json!(format!("{:x}", Sha256::digest(&terminal)));
    value["expiresAtMs"] = json!(1600000);
    (temp, Request::parse(value).unwrap(), selected, state)
}

fn successor_fixture() -> (Temp, Request, Selected, ServiceState) {
    let (temp, continuation, mut selected, mut state) = continuation_fixture();
    let root = temp.0.join("journal");
    let parent = Continuation::load(&root, &continuation).unwrap();
    let claim = Claim::create(&root, &continuation).unwrap();
    let result = parent
        .publish(
            &mut state,
            &selected,
            &continuation,
            "https://example.test/original",
            1300001,
        )
        .unwrap();
    claim.finish(&Ok(result)).unwrap();
    selected.session.expires_at_ms = continuation.expires_at_ms;
    let terminal =
        fs::read(root.join(format!("{}.terminal.json", continuation.admission_id))).unwrap();
    let mut value = serde_json::to_value(&continuation).unwrap();
    value["schemaVersion"] = json!(SUCCESSOR_SCHEMA);
    value["admissionId"] = json!("synthetic-successor-001");
    value["expiresAtMs"] = json!(1900000);
    value["successor"] = json!({
        "parentAdmissionId":continuation.admission_id,
        "parentTerminalSha256":format!("{:x}", Sha256::digest(terminal)),
        "nextUseId":"synthetic-receiving-use-001"
    });
    (temp, Request::parse(value).unwrap(), selected, state)
}

#[test]
fn retained_owner_admission_successor_request_is_closed_and_not_a_legacy_renewal() {
    let (_temp, request, _, _) = successor_fixture();
    let valid = serde_json::to_value(request).unwrap();
    assert_eq!(valid.as_object().unwrap().len(), 19);
    for case in [
        "missing-link",
        "unknown-field",
        "approval-flag",
        "same-id",
        "legacy",
    ] {
        let mut value = valid.clone();
        match case {
            "missing-link" => {
                value.as_object_mut().unwrap().remove("successor");
            }
            "unknown-field" => value["successor"]["role"] = json!("owner"),
            "approval-flag" => value["approved"] = json!(true),
            "same-id" => value["successor"]["nextUseId"] = value["admissionId"].clone(),
            "legacy" => value["schemaVersion"] = json!(CONTINUATION_SCHEMA),
            _ => unreachable!(),
        }
        assert!(Request::parse(value).is_err(), "{case}");
    }
}

#[test]
fn retained_owner_admission_successor_refuses_missing_changed_or_noncompleted_parent() {
    for case in [
        "missing",
        "pending",
        "failed",
        "changed-bytes",
        "changed-request",
        "wrong-result",
        "wrong-resource",
        "wrong-root",
        "missing-root",
        "parent-kind",
        "subject",
        "target",
    ] {
        let (temp, mut request, _, _) = successor_fixture();
        let root = temp.0.join("journal");
        let link = request.successor.as_mut().unwrap();
        let terminal = root.join(format!("{}.terminal.json", link.parent_admission_id));
        match case {
            "missing" => {
                fs::remove_file(root.join(format!("{}.json", link.parent_admission_id))).unwrap()
            }
            "pending" => fs::remove_file(&terminal).unwrap(),
            "failed" | "wrong-result" => {
                let mut value: Value =
                    serde_json::from_slice(&fs::read(&terminal).unwrap()).unwrap();
                if case == "failed" {
                    value["state"] = json!("FAILED_OR_HELD");
                } else {
                    value["result"]["schemaVersion"] = json!("unrecognized-result.v1");
                }
                let bytes = serde_json::to_vec(&value).unwrap();
                link.parent_terminal_sha256 = format!("{:x}", Sha256::digest(&bytes));
                fs::write(&terminal, bytes).unwrap();
            }
            "changed-bytes" => {
                let mut bytes = fs::read(&terminal).unwrap();
                bytes.push(b' ');
                fs::write(&terminal, bytes).unwrap();
            }
            "changed-request" => {
                let path = root.join(format!("{}.json", link.parent_admission_id));
                let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["request"]["taskName"] = json!("foreign-task");
                fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "wrong-resource" => {
                let resource = serde_json::to_vec(&(
                    &request.session_id,
                    &request.browser_id,
                    &request.tab_id,
                ))
                .unwrap();
                fs::write(
                    root.join(format!(
                        "resource-{:x}.continuation.once",
                        Sha256::digest(resource)
                    )),
                    b"different-continuation",
                )
                .unwrap();
            }
            "wrong-root" => request.original_terminal_sha256 = Some("f".repeat(64)),
            "missing-root" => {
                fs::remove_file(root.join(format!(
                    "{}.json",
                    request.original_admission_id.as_ref().unwrap()
                )))
                .unwrap();
            }
            "parent-kind" => {
                let path = root.join(format!("{}.json", link.parent_admission_id));
                let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["request"]["schemaVersion"] = json!(SUCCESSOR_SCHEMA);
                value["request"]["successor"] = json!({"parentAdmissionId":"another-parent","parentTerminalSha256":"d".repeat(64),"nextUseId":"another-use"});
                fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "subject" => request.task_name = "foreign-task".into(),
            "target" => request.target_id = "FOREIGN".into(),
            _ => unreachable!(),
        }
        assert!(Continuation::load(&root, &request).is_err(), "{case}");
        assert!(!root.join(format!("{}.json", request.admission_id)).exists());
    }
}

#[test]
fn retained_owner_admission_successor_requires_expired_unchanged_lease_and_current_policy() {
    for case in ["unexpired", "native-expiry", "policy", "formal-expiry"] {
        let (temp, request, mut selected, mut state) = successor_fixture();
        let parent = Continuation::load(&temp.0.join("journal"), &request).unwrap();
        match case {
            "native-expiry" => selected.session.expires_at_ms += 1,
            "policy" => {
                state
                    .profiles
                    .get_mut(&request.profile_id)
                    .unwrap()
                    .access_policy
                    .as_mut()
                    .unwrap()
                    .state = ProfileAccessPolicyState::Draining
            }
            "formal-expiry" => {
                state
                    .sessions
                    .get_mut(&request.session_id)
                    .unwrap()
                    .expires_at = Some("1970-01-01T00:30:00+00:00".into())
            }
            _ => (),
        }
        let before = state.clone();
        assert!(
            parent
                .check(
                    &state,
                    &selected,
                    if case == "unexpired" {
                        1500000
                    } else {
                        1600001
                    }
                )
                .is_err(),
            "{case}"
        );
        assert_eq!(state, before);
    }
}

#[test]
fn retained_owner_admission_successor_once_is_shared_by_all_use_and_request_ids() {
    let (temp, request, _, _) = successor_fixture();
    let root = temp.0.join("journal");
    let parents: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    let competitors: Vec<_> = (0..4)
        .map(|i| {
            let mut request = request.clone();
            request.admission_id = format!("successor-{i}");
            request.successor.as_mut().unwrap().next_use_id = format!("next-use-{i}");
            let root = root.clone();
            std::thread::spawn(move || Claim::create(&root, &request))
        })
        .collect();
    let winners: Vec<_> = competitors
        .into_iter()
        .filter_map(|t| t.join().unwrap().ok())
        .collect();
    assert_eq!(winners.len(), 1);
    winners[0]
        .finish(&Err("synthetic-publication-failure".into()))
        .unwrap();
    assert!(Claim::create(&root, &request).is_err());
    for (path, bytes) in parents {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn retained_owner_admission_successor_secondary_intent_failure_cannot_refund_once() {
    let (temp, request, _, _) = successor_fixture();
    let root = temp.0.join("journal");
    create_private(
        &root.join(format!("{}.json", request.admission_id)),
        &json!({"collision":true}),
    )
    .unwrap();
    assert!(Claim::create(&root, &request).is_err());
    let mut other = request.clone();
    other.admission_id = "different-successor".into();
    other.successor.as_mut().unwrap().next_use_id = "different-use".into();
    assert_eq!(
        Claim::create(&root, &other).err().as_deref(),
        Some("retained_admission_resource_consumed_inspect_original")
    );
    assert!(!root.join(format!("{}.json", other.admission_id)).exists());
}

#[test]
fn retained_owner_admission_continuation_refuses_changed_original_and_subject() {
    for case in [
        "missing",
        "pending",
        "failed",
        "changed-terminal",
        "changed-request",
        "foreign-subject",
        "foreign-resource",
        "resource-once",
    ] {
        let (temp, mut request, _, _) = continuation_fixture();
        let root = temp.0.join("journal");
        let id = request.original_admission_id.as_deref().unwrap();
        let terminal = root.join(format!("{id}.terminal.json"));
        let pending = root.join(format!("{id}.json"));
        match case {
            "missing" => fs::remove_file(pending).unwrap(),
            "pending" => fs::remove_file(terminal).unwrap(),
            "failed" => {
                let mut value: Value =
                    serde_json::from_slice(&fs::read(&terminal).unwrap()).unwrap();
                value["state"] = json!("FAILED_OR_HELD");
                let bytes = serde_json::to_vec(&value).unwrap();
                request.original_terminal_sha256 = Some(format!("{:x}", Sha256::digest(&bytes)));
                fs::write(terminal, bytes).unwrap();
            }
            "changed-terminal" => {
                let mut bytes = fs::read(&terminal).unwrap();
                bytes.push(b' ');
                fs::write(terminal, bytes).unwrap();
            }
            "changed-request" => {
                let mut value: Value =
                    serde_json::from_slice(&fs::read(&pending).unwrap()).unwrap();
                value["request"]["taskName"] = json!("foreign");
                fs::write(pending, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            "foreign-subject" => request.task_name = "foreign".into(),
            "foreign-resource" => request.target_id = "FOREIGN".into(),
            "resource-once" => {
                let path = fs::read_dir(&root)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.extension().is_some_and(|x| x == "once"))
                    .unwrap();
                fs::write(path, b"foreign-admission").unwrap();
            }
            _ => unreachable!(),
        }
        assert!(Continuation::load(&root, &request).is_err(), "{case}");
    }
}

#[test]
fn retained_owner_admission_continuation_refuses_drift_policy_and_conflicting_records() {
    for case in [
        "unexpired",
        "expiry",
        "subject",
        "target",
        "assurance",
        "policy",
        "extra-tab",
        "missing-profile",
    ] {
        let (temp, request, selected, mut state) = continuation_fixture();
        let continuation = Continuation::load(&temp.0.join("journal"), &request).unwrap();
        match case {
            "missing-profile" => {
                state.profiles.remove(&request.profile_id);
            }
            "expiry" => {
                state
                    .sessions
                    .get_mut(&request.session_id)
                    .unwrap()
                    .expires_at = None
            }
            "subject" => {
                state
                    .sessions
                    .get_mut(&request.session_id)
                    .unwrap()
                    .task_name = Some("foreign".into())
            }
            "target" => {
                state.tabs.get_mut(&request.tab_id).unwrap().target_id = Some("FOREIGN".into())
            }
            "assurance" => {
                state
                    .tabs
                    .get_mut(&request.tab_id)
                    .unwrap()
                    .profile_access
                    .as_mut()
                    .unwrap()
                    .identity_assurance = ProfileIdentityAssurance::Unknown
            }
            "policy" => {
                state
                    .profiles
                    .get_mut(&request.profile_id)
                    .unwrap()
                    .access_policy
                    .as_mut()
                    .unwrap()
                    .state = ProfileAccessPolicyState::Draining
            }
            "extra-tab" => {
                let mut other = state.tabs[&request.tab_id].clone();
                other.id = "foreign-tab".into();
                state.tabs.insert(other.id.clone(), other);
            }
            _ => (),
        }
        let before = state.clone();
        assert!(
            continuation
                .check(
                    &state,
                    &selected,
                    if case == "unexpired" {
                        1000000
                    } else {
                        1300001
                    }
                )
                .is_err(),
            "{case}"
        );
        assert_eq!(state, before);
    }
}

#[test]
fn retained_owner_admission_continuation_once_survives_failure_and_competing_ids() {
    let (temp, request, _, _) = continuation_fixture();
    let root = temp.0.join("journal");
    let originals: Vec<_> = fs::read_dir(&root)
        .unwrap()
        .map(|e| {
            let p = e.unwrap().path();
            let b = fs::read(&p).unwrap();
            (p, b)
        })
        .collect();
    let competitors: Vec<_> = (0..4)
        .map(|i| {
            let mut request = request.clone();
            request.admission_id = format!("continuation-{i}");
            let root = root.clone();
            std::thread::spawn(move || Claim::create(&root, &request))
        })
        .collect();
    let mut claims = Vec::new();
    for contender in competitors {
        if let Ok(claim) = contender.join().unwrap() {
            claims.push(claim);
        }
    }
    assert_eq!(
        claims.len(),
        1,
        "one original resource permits only one continuation intent"
    );
    claims[0]
        .finish(&Err("synthetic observation failure".into()))
        .unwrap();
    assert!(
        Claim::create(&root, &request).is_err(),
        "failed selected continuation cannot be refunded"
    );
    for (path, bytes) in originals {
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn retained_owner_admission_continuation_partial_intent_cannot_refund_resource() {
    let (temp, request, _, _) = continuation_fixture();
    let root = temp.0.join("journal");
    // A per-request receipt collision/failure after selecting a continuation
    // must not make the original resource eligible under another request ID.
    create_private(
        &root.join(format!("{}.json", request.admission_id)),
        &json!({"synthetic":"occupied"}),
    )
    .unwrap();
    assert!(Claim::create(&root, &request).is_err());
    let mut another = request.clone();
    another.admission_id = "different-continuation".into();
    assert!(
        Claim::create(&root, &another).is_err(),
        "a failed selected intent is not refundable"
    );
}
