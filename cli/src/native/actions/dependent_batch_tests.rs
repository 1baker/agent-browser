#![allow(unused_imports)]
use super::*;
use crate::native::action_runtime::cancellation::{cancellable, cancellation_error};
use crate::native::action_runtime::DaemonState;
use crate::native::auth;
use crate::native::browser::{
    should_track_target, BrowserManager, BrowserShutdownOutcome, PageInfo, ProcessExitObservation,
    WaitUntil,
};
use crate::native::cancellation::CancellationToken;
use crate::native::cdp::chrome::{launch_chrome_detached, LaunchOptions, ManualChromeLaunch};
use crate::native::cookies;
use crate::native::network::{self, DomainFilter, EventTracker};
use crate::native::policy::{ActionPolicy, ConfirmActions, PolicyResult};
use crate::native::providers;
use crate::native::remote_view::open::*;
use crate::native::remote_view::{
    display_allocation_id_for_route_pool_entry, normalize_remote_view_open_intent,
    plan_remote_view_acquisition, readiness_state, route_binding_readiness,
    route_bound_display_content, route_display_content, visible_browser_window_proof,
    RemoteViewAcquisitionPlan, RemoteViewRouteBinding,
};
use crate::native::remote_view_handoff::{
    apply_retained_remote_view_route, begin_route_bound_handoff_failure_recovery,
    begin_route_bound_handoff_plan_acquisition, complete_route_bound_handoff_failure_cleanup,
    complete_route_bound_handoff_open, planned_route_bound_handoff_response,
    remote_view_handoff_resolution_command, remote_view_handoff_was_explicitly_closed,
    route_bound_handoff_checkout_command_with_visible_window_proof,
    route_bound_handoff_checkout_failure, route_bound_handoff_failure_cleanup_task_result,
    route_bound_handoff_focus_command, route_bound_handoff_focus_failure,
    route_bound_handoff_immediate_failure, route_bound_handoff_launch_failure_cleanup,
    route_bound_handoff_operator_visible,
    route_bound_handoff_operator_visible_failure_if_not_ready, route_bound_handoff_plan,
    route_bound_handoff_post_checkout_proof, route_bound_handoff_pre_launch_failure_cleanup,
    route_bound_handoff_reused_browser_launch_result, route_bound_handoff_tab_open_failure,
    route_bound_handoff_target_url_readiness, route_bound_handoff_visible_window_proof_failure,
    shared_profile_acquisition_result, CompleteRouteBoundHandoffOpenInput,
    RouteBoundHandoffFailureCleanupInput, RouteBoundHandoffFailureCleanupSummary,
    RouteBoundHandoffFailureCleanupTask, RouteBoundHandoffFailureRecoveryInput,
    RouteBoundHandoffImmediateFailureInput, RouteBoundHandoffPlan,
    RouteBoundHandoffPlannedResponseInput, RouteBoundHandoffPostCheckoutProofInput,
    SharedProfileAcquisitionResultInput,
};
use crate::native::service_diagnostics::*;
use crate::native::service_file_transfer::*;
use crate::native::service_health::{
    close_health_from_outcome, recovery_policy_for_next_attempt, stale_browser_process_record,
};
use crate::native::service_health::{
    persist_browser_recovery_started_in_repository, persist_closed_browser_health_in_repository,
    persist_current_browser_stale_health_in_repository,
    persist_reconciled_service_state_in_repository, persist_service_browser_record_in_repository,
    reconcile_service_state, retry_degraded_service_browser_in_state,
    retry_persisted_service_browser_in_repository, retry_service_browser_in_state,
    BrowserRecoveryPersistence, BrowserRecoveryPolicyConfig, BrowserRecoveryPolicySource,
    BrowserRecoveryPolicyValueSource, BrowserRecoveryReasonKind,
};
use crate::native::service_lifecycle::{
    profile_lease_telemetry, select_service_profile_for_request, service_profile_id,
    ProfileSelectionRequest, ServiceLaunchMetadata,
};
use crate::native::service_model::{
    assert_service_browser_capability_registry_upsert_response_contract,
    assert_service_browser_retry_response_contract, assert_service_collection_response_contract,
    assert_service_event_record_contract, assert_service_events_response_contract,
    assert_service_incident_acknowledge_response_contract,
    assert_service_incident_activity_response_contract, assert_service_incident_record_contract,
    assert_service_incident_resolve_response_contract, assert_service_incidents_response_contract,
    assert_service_job_cancel_response_contract, assert_service_job_naming_warning_contract,
    assert_service_jobs_response_contract, assert_service_monitor_delete_response_contract,
    assert_service_monitor_state_response_contract,
    assert_service_monitor_triage_response_contract,
    assert_service_monitor_upsert_response_contract,
    assert_service_profile_delete_response_contract,
    assert_service_profile_upsert_response_contract,
    assert_service_provider_delete_response_contract,
    assert_service_provider_upsert_response_contract, assert_service_reconcile_response_contract,
    assert_service_remedies_apply_response_contract,
    assert_service_session_delete_response_contract,
    assert_service_session_upsert_response_contract,
    assert_service_site_policy_delete_response_contract,
    assert_service_site_policy_upsert_response_contract, assert_service_status_response_contract,
    assert_service_trace_activity_record_contract, assert_service_trace_response_contract,
    assert_service_trace_summary_record_contract, service_job_naming_warning_values,
    BrowserCapabilityRegistry, BrowserProcess, BrowserProfile, BrowserSession, BrowserTab,
    DisplayAllocation, ProfileSeedingHandoffState, RemoteViewRoute, RoutePoolEntry, ViewStream,
    ViewerLease,
};
use crate::native::service_model::{
    retained_display_allocation_candidates, service_profile_allocations,
    service_profile_seeding_handoff, service_profile_sources, BrowserBuild,
    BrowserHealth as ServiceBrowserHealth, BrowserHost as ServiceBrowserHost, ControlInputProvider,
    JobState as ServiceJobState, MonitorState, ProfileClass, ProfileKeyringPolicy,
    ProfileLeaseDisposition, ProfileOrigin, ProfileSelectionReason, RemoteViewAcquisitionLease,
    RemoteViewHandoff, ServiceEntitySource, ServiceEvent, ServiceEventKind, ServiceState,
    ServiceTabHandle, SessionCleanupPolicy, TabLifecycle, ViewStreamProvider,
};
use crate::native::service_model::{JobState, ServiceJob};
use crate::native::service_model::{LeaseState, ProfileAllocationPolicy};
use crate::native::service_network_capture::*;
use crate::native::service_probe::*;
use crate::native::service_store::{JsonServiceStateStore, ServiceStateStore};
use crate::native::service_store::{LockedServiceStateRepository, ServiceStateRepository};
use crate::native::service_ui_action::*;
use crate::native::state;
use crate::test_utils::EnvGuard;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
#[tokio::test]
async fn dependent_batch_executes_ordered_steps_under_one_command() {
    let _env = EnvGuard::new(&[]);
    let mut state = DaemonState::new();
    let result = execute_command(
        &json!(
            { "id" : "dependent-1", "action" : "dependent_batch", "bail" : true,
            "commands" : [{ "id" : "step-1", "action" : "__test_sleep", "ms" : 2 }, {
            "id" : "step-2", "action" : "__test_sleep", "ms" : 1 }] }
        ),
        &mut state,
    )
    .await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["data"]["completed"], 2);
    assert_eq!(result["data"]["hadError"], false);
    assert_eq!(result["data"]["results"][0]["result"]["sleptMs"], 2);
    assert_eq!(result["data"]["results"][1]["result"]["sleptMs"], 1);
    assert!(result["data"]["results"][0]["timings"]["actionExecutionMs"].is_u64());
}
#[tokio::test]
async fn dependent_batch_bails_before_a_step_after_rejected_lifecycle_action() {
    let _env = EnvGuard::new(&[]);
    let mut state = DaemonState::new();
    let result = execute_command(
        &json!(
            { "id" : "dependent-bail-1", "action" : "dependent_batch", "bail" : true,
            "commands" : [{ "id" : "step-1", "action" : "close" }, { "id" : "step-2",
            "action" : "__test_sleep", "ms" : 1 }] }
        ),
        &mut state,
    )
    .await;
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["data"]["completed"], 1);
    assert_eq!(result["data"]["hadError"], true);
    assert_eq!(result["data"]["results"][0]["action"], "close");
    assert!(result["data"]["results"][0]["error"]
        .as_str()
        .unwrap()
        .contains("cannot run"));
}

#[tokio::test]
async fn no_launch_batch_lists_existing_tabs_and_refuses_a_stale_browser() {
    use agent_browser_cdp::client::CdpClient;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let _env = EnvGuard::new(&[]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let (observed_tx, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut healthy = true;
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            observed_tx.send(command["method"].clone()).unwrap();
            let response = if healthy {
                json!({"id": command["id"], "result": {}})
            } else {
                json!({"id": command["id"], "error": {"code": -32000, "message": "fixture stale"}})
            };
            healthy = false;
            socket
                .send(Message::Text(response.to_string()))
                .await
                .unwrap();
        }
    });
    let client = Arc::new(CdpClient::connect(&endpoint).await.unwrap());
    let mut state = DaemonState::new();
    state.browser = Some(BrowserManager::recording_fixture(client.clone()));
    let batch = json!({
        "action": "dependent_batch", "noLaunch": true, "bail": true,
        "commands": [{"action": "tab_list", "verbose": true, "noLaunch": false}],
    });
    let listed = execute_command(&batch, &mut state).await;
    assert_eq!(
        listed["data"]["results"][0]["result"]["tabs"][0]["targetId"], "synthetic-target",
        "{listed}"
    );
    let stale = execute_command(&batch, &mut state).await;
    assert_eq!(
        stale["data"]["results"][0]["error"], "no_launch_browser_stale",
        "{stale}"
    );
    assert_eq!(stale["data"]["hadError"], true);
    assert!(Arc::ptr_eq(
        &state.browser.as_ref().unwrap().client,
        &client
    ));
    assert_eq!(observed.try_recv().unwrap(), "Browser.getVersion");
    assert_eq!(observed.try_recv().unwrap(), "Browser.getVersion");
    assert!(
        observed.try_recv().is_err(),
        "guard must refuse before recovery probes"
    );

    let effectful = json!({
        "action": "dependent_batch", "noLaunch": true,
        "commands": [
            {"action": "evaluate", "script": "1+1"},
            {"action": "click", "selector": "@e1", "newTab": true}
        ],
    });
    let refused = execute_command(&effectful, &mut state).await;
    assert_eq!(refused["error"], "no_launch_action_refused", "{refused}");
    assert!(observed.try_recv().is_err());
    peer.abort();
}

#[tokio::test]
async fn no_launch_page_actions_rebind_only_an_existing_disconnected_child() {
    use crate::native::service_profile_access_policy::{
        ProfileChildAccess, ProfileConnectionState, ProfileIdentityAssurance, ProfilePermission,
        PROFILE_CHILD_ACCESS_SCHEMA_V1,
    };
    use agent_browser_cdp::client::CdpClient;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let home = std::env::temp_dir().join(format!("ab-guarded-page-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&home).unwrap();
    let env = EnvGuard::new(&["HOME", "AGENT_BROWSER_HOME", "AGENT_BROWSER_SOCKET_DIR"]);
    for variable in ["HOME", "AGENT_BROWSER_HOME", "AGENT_BROWSER_SOCKET_DIR"] {
        env.set(variable, home.as_path().to_str().unwrap());
    }
    let session = "guarded-page-fixture";
    let profile_id = "guarded-fixture-profile";
    let browser_id = format!("session:{session}");
    let tab_id = "target:synthetic-target";
    let subject = crate::native::service_request_provenance::stable_self_declared_subject(
        Some("agent-browser-cli"),
        Some(session),
        None,
    )
    .unwrap();
    let connection = crate::native::service_connection_lifetime::new_connection_id();
    let other_connection = crate::native::service_connection_lifetime::new_connection_id();
    let repository = LockedServiceStateRepository::default_json().unwrap();
    repository
        .mutate(|snapshot| {
            snapshot.profiles.insert(
                profile_id.into(),
                BrowserProfile {
                    id: profile_id.into(),
                    ..BrowserProfile::default()
                },
            );

            snapshot.browsers.insert(
                browser_id.clone(),
                BrowserProcess {
                    id: browser_id.clone(),
                    health: ServiceBrowserHealth::Ready,
                    profile_id: Some(profile_id.into()),
                    active_session_ids: vec![session.to_string()],
                    ..BrowserProcess::default()
                },
            );
            snapshot.sessions.insert(
                session.into(),
                BrowserSession {
                    id: session.into(),
                    profile_id: Some(profile_id.into()),
                    browser_ids: vec![browser_id.clone()],
                    tab_ids: vec![tab_id.into()],
                    ..BrowserSession::default()
                },
            );
            snapshot.tabs.insert(
                tab_id.into(),
                BrowserTab {
                    id: tab_id.into(),
                    target_id: Some("synthetic-target".into()),
                    browser_id: browser_id.clone(),
                    owner_session_id: Some(session.into()),
                    lifecycle: TabLifecycle::Ready,
                    profile_access: Some(ProfileChildAccess {
                        schema_version: PROFILE_CHILD_ACCESS_SCHEMA_V1.into(),
                        parent_policy_revision: 1,
                        access_decision_id: "fixture-child".into(),
                        subject_id: Some(subject.clone()),
                        identity_assurance: ProfileIdentityAssurance::SelfDeclared,
                        connection_instance_id: Some(other_connection.clone()),
                        connection_state: ProfileConnectionState::Disconnected,
                        permissions: vec![ProfilePermission::TabControlOwn],
                    }),
                    ..BrowserTab::default()
                },
            );
            Ok(())
        })
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let (observed_tx, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let method = command["method"].as_str().unwrap();
            if !matches!(method, "Browser.getVersion" | "Target.getTargetInfo") {
                assert_eq!(command["sessionId"], "synthetic-page");
            }
            observed_tx
                .send((
                    method.to_owned(),
                    command["params"]["expression"].as_str().map(str::to_owned),
                ))
                .unwrap();
            let result =
                match method {
                    "Runtime.evaluate" if command["params"]["expression"] == "1+1" => {
                        json!({"result": {"type": "number", "value": 2}})
                    }
                    "Runtime.evaluate"
                        if command["params"]["expression"]
                            .as_str()
                            .is_some_and(|expression| {
                                expression.contains("const changes = []")
                            }) =>
                    {
                        json!({"result": {"type": "object", "value": {
                            "ok": true, "expected": [], "originals": [], "text": "Synthetic page"
                        }}})
                    }
                    "Runtime.evaluate"
                        if command["params"]["expression"]
                            .as_str()
                            .is_some_and(|expression| {
                                expression.contains("const restore = globalThis")
                            }) =>
                    {
                        json!({"result": {"type": "boolean", "value": true}})
                    }
                    "Runtime.evaluate" => {
                        json!({"result": {"type": "object", "objectId": "fixture-element"}})
                    }
                    "Runtime.callFunctionOn" => {
                        let function = command["params"]["functionDeclaration"].as_str().unwrap();
                        if function.contains("const href = String(el.href)") {
                            // The fixture target is a button without an href.
                            json!({"result": {"type": "object", "subtype": "null", "value": null}})
                        } else if function.contains("return \"dom-click\"") {
                            json!({"result": {"type": "string", "value": "dom-click"}})
                        } else {
                            json!({"result": {"type": "undefined"}})
                        }
                    }
                    "Browser.getVersion" | "Input.insertText" => json!({}),
                    "Page.getFrameTree" => {
                        json!({"frameTree": {"frame": {"id": "fixture-frame"}}})
                    }
                    "Page.createIsolatedWorld" => {
                        assert_eq!(command["params"]["frameId"], "fixture-frame");
                        json!({"executionContextId": 37})
                    }
                    "Page.navigate" if command["params"]["url"] == "https://example.test/ready" => {
                        json!({"frameId": "fixture-frame"})
                    }
                    "Target.getTargetInfo" => {
                        assert_eq!(command["params"]["targetId"], "synthetic-target");
                        json!({"targetInfo": {
                            "targetId": "synthetic-target", "type": "page",
                            "url": "https://example.test/ready", "title": "Fixture"
                        }})
                    }
                    "Page.navigate" | "Page.captureScreenshot" => {
                        socket.send(Message::Text(json!({
                        "id": command["id"],
                        "error": {"code": -32000, "message": "No session with given id"},
                    }).to_string())).await.unwrap();
                        continue;
                    }
                    unexpected => panic!("unexpected CDP method: {unexpected}"),
                };
            socket
                .send(Message::Text(
                    json!({
                        "id": command["id"], "result": result,
                    })
                    .to_string(),
                ))
                .await
                .unwrap();
        }
    });

    let client = Arc::new(CdpClient::connect(&endpoint).await.unwrap());
    let mut state = DaemonState::new();
    state.session_id = session.into();
    state.browser = Some(BrowserManager::recording_fixture(client.clone()));
    let command = json!({
        "action": "evaluate", "script": "1+1", "noLaunch": true,
        "clientSubjectId": subject, "connectionInstanceId": connection,
        "identityAssurance": "self-declared",
        "serviceName": "agent-browser-cli", "agentName": session,
    });
    let mut mixed = command.clone();
    mixed["action"] = json!("dependent_batch");
    mixed["commands"] = json!([
        {"action": "evaluate", "script": "1+1"},
        {"action": "click", "targetId": "missing-target", "selector": "#button"}
    ]);
    let mut conflicting_profile = mixed.clone();
    conflicting_profile["runtimeProfile"] = json!(profile_id);
    conflicting_profile["commands"][1]["runtimeProfile"] = json!("different-profile");
    let refused_profile = execute_command(&conflicting_profile, &mut state).await;
    assert_eq!(
        refused_profile["error"], "no_launch_action_refused",
        "{refused_profile}"
    );
    let rejected_batch = execute_command(&mixed, &mut state).await;
    assert_eq!(
        rejected_batch["error"], "no_launch_target_absent",
        "{rejected_batch}"
    );
    let initial = repository.load_snapshot().unwrap();
    let child = initial.tabs[tab_id].profile_access.as_ref().unwrap();
    assert_eq!(
        child.connection_instance_id.as_deref(),
        Some(other_connection.as_str())
    );
    assert_eq!(child.connection_state, ProfileConnectionState::Disconnected);

    let evaluated = execute_command(&command, &mut state).await;
    assert_eq!(evaluated["data"]["result"], 2, "{evaluated}");
    let rebound = repository.load_snapshot().unwrap();
    let child = rebound.tabs[tab_id].profile_access.as_ref().unwrap();
    assert_eq!(
        child.connection_instance_id.as_deref(),
        Some(connection.as_str())
    );
    assert_eq!(child.connection_state, ProfileConnectionState::Active);

    let mut busy = command.clone();
    busy["connectionInstanceId"] = json!(other_connection);
    let refused = execute_command(&busy, &mut state).await;
    assert_eq!(refused["error"], "no_launch_admission_busy", "{refused}");

    let mut batch = command.clone();
    batch["action"] = json!("dependent_batch");
    batch["commands"] = json!([
        {"action": "click", "selector": "#button"},
        {"action": "type", "selector": "#box", "text": "x"}
    ]);
    let actions = execute_command(&batch, &mut state).await;
    assert_eq!(
        actions["data"]["results"][0]["result"]["clicked"], "#button",
        "{actions}"
    );
    assert_eq!(
        actions["data"]["results"][1]["result"]["typed"], "x",
        "{actions}"
    );

    let mut navigation = command.clone();
    navigation["action"] = json!("navigate");
    navigation["url"] = json!("https://example.test/ready");
    navigation["waitUntil"] = json!("none");
    let navigated = execute_command(&navigation, &mut state).await;
    assert_eq!(
        navigated["data"]["url"], "https://example.test/ready",
        "{navigated}"
    );
    navigation["url"] = json!("https://example.test/stale");
    let stale = execute_command(&navigation, &mut state).await;
    assert_eq!(stale["error"], "no_launch_target_absent", "{stale}");

    let mut screenshot = command.clone();
    screenshot["action"] = json!("screenshot");
    let stale_capture = execute_command(&screenshot, &mut state).await;
    assert_eq!(
        stale_capture["error"], "no_launch_target_absent",
        "{stale_capture}"
    );

    let retained = repository.load_snapshot().unwrap();
    assert_eq!(retained.profiles, initial.profiles);
    assert_eq!(retained.sessions, initial.sessions);

    repository
        .mutate(|snapshot| {
            snapshot.sessions.get_mut(session).unwrap().expires_at =
                Some("2000-01-01T00:00:00Z".into());
            Ok(())
        })
        .unwrap();
    let expired = execute_command(&command, &mut state).await;
    assert_eq!(
        expired["error"], "no_launch_admission_unavailable",
        "{expired}"
    );
    repository
        .mutate(|snapshot| {
            snapshot.sessions.get_mut(session).unwrap().expires_at = None;
            snapshot.tabs.get_mut(tab_id).unwrap().profile_access = None;
            Ok(())
        })
        .unwrap();
    let absent_child = execute_command(&command, &mut state).await;
    assert_eq!(
        absent_child["error"], "no_launch_admission_unavailable",
        "{absent_child}"
    );

    state
        .browser
        .as_mut()
        .unwrap()
        .remove_page_by_target_id("synthetic-target");
    let absent_target = execute_command(&command, &mut state).await;
    assert_eq!(
        absent_target["error"], "no_launch_target_absent",
        "{absent_target}"
    );

    let calls: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok()).collect();
    assert_eq!(
        calls
            .iter()
            .filter(|(method, expression)| method == "Runtime.evaluate"
                && expression.as_deref() == Some("1+1"))
            .count(),
        1,
        "{calls:?}"
    );
    for (method, count) in [
        ("Page.navigate", 2),
        ("Page.createIsolatedWorld", 1),
        ("Page.captureScreenshot", 1),
        ("Input.insertText", 1),
    ] {
        assert_eq!(
            calls.iter().filter(|(call, _)| call == method).count(),
            count,
            "{calls:?}"
        );
    }
    assert!(Arc::ptr_eq(
        &state.browser.as_ref().unwrap().client,
        &client
    ));
    for suffix in ["pid", "sock", "token", "stream"] {
        assert!(!home.as_path().join(format!("{session}.{suffix}")).exists());
    }
    peer.abort();
    fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn viewport_release_clears_only_the_requested_target_on_its_own_session() {
    use agent_browser_cdp::client::CdpClient;
    use futures_util::{SinkExt, StreamExt};
    use std::sync::Arc;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    let _env = EnvGuard::new(&[]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let (observed_tx, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            let response = json!({"id": command["id"], "result": {}});
            observed_tx.send(command).unwrap();
            socket
                .send(Message::Text(response.to_string()))
                .await
                .unwrap();
        }
    });
    let client = Arc::new(CdpClient::connect(&endpoint).await.unwrap());
    let mut manager = BrowserManager::recording_fixture(client);
    manager.set_viewport(1, 1, 1.0, false).await.unwrap();
    manager.add_page(PageInfo {
        target_id: "peer-target".into(),
        session_id: "peer-session".into(),
        url: "about:blank".into(),
        title: String::new(),
        target_type: "page".into(),
    });
    assert_eq!(manager.active_session_id().unwrap(), "peer-session");
    let applied = observed.try_recv().unwrap();
    assert_eq!(applied["method"], "Emulation.setDeviceMetricsOverride");
    assert_eq!(applied["sessionId"], "synthetic-page");
    assert_eq!(applied["params"]["width"], 1);
    assert_eq!(
        observed.try_recv().unwrap()["method"],
        "Browser.getWindowForTarget"
    );

    manager.set_viewport(320, 240, 1.0, false).await.unwrap();
    let peer_override = observed.try_recv().unwrap();
    assert_eq!(
        peer_override["method"],
        "Emulation.setDeviceMetricsOverride"
    );
    assert_eq!(peer_override["sessionId"], "peer-session");
    assert_eq!(
        observed.try_recv().unwrap()["method"],
        "Browser.getWindowForTarget"
    );

    assert!(manager.update_page_session("synthetic-target", "replacement-page"));
    let mut state = DaemonState::new();
    state.browser = Some(manager);
    let response = execute_command(
        &json!({"id":"release", "action":"viewport_release", "targetId":"synthetic-target"}),
        &mut state,
    )
    .await;
    assert_eq!(response["success"], true, "{response}");
    let clear = observed.try_recv().unwrap();
    assert_eq!(clear["method"], "Emulation.clearDeviceMetricsOverride");
    assert_eq!(clear["sessionId"], "synthetic-page");
    assert!(
        observed.try_recv().is_err(),
        "release emitted another CDP command"
    );

    let unknown = execute_command(
        &json!({"id":"missing", "action":"viewport_release", "targetId":"missing-target"}),
        &mut state,
    )
    .await;
    assert_eq!(unknown["success"], false, "{unknown}");
    assert!(
        observed.try_recv().is_err(),
        "an unknown target emitted a CDP command"
    );
    assert_eq!(
        state.browser.as_ref().unwrap().active_session_id().unwrap(),
        "peer-session"
    );
    // Intentional detach clears the still-owned peer override exactly once.
    let manager = state.browser.as_mut().unwrap();
    manager.relinquish_browser_for_handoff().await;
    let detach_clear = observed.try_recv().unwrap();
    assert_eq!(
        detach_clear["method"],
        "Emulation.clearDeviceMetricsOverride"
    );
    assert_eq!(detach_clear["sessionId"], "peer-session");
    assert!(
        observed.try_recv().is_err(),
        "detach emitted another CDP command"
    );
    assert_eq!(manager.page_count(), 2);
    peer.abort();
}
