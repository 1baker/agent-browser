//! Production-dispatch integration over disposable durable stores and loopback
//! CDP. Physical browser/profile authority is explicitly synthetic: no browser
//! is launched. Process/boot, native child admission, ledger, and cached client
//! checks are real and are not replaced by positive admission callbacks.
use super::{authority, policy, Controller};
use crate::native::{
    browser::BrowserManager,
    browser_session_host::load_default_browser_session_host,
    browser_session_store::BrowserSessionSqliteStore,
    service_profile_access_policy::{
        ProfileChildAccess, ProfileConnectionState, ProfileIdentityAssurance, ProfilePermission,
        ServiceProfileAccessPolicy, PROFILE_CHILD_ACCESS_SCHEMA_V1,
    },
    service_store::{LockedServiceStateRepository, ServiceStateRepository},
};
use agent_browser_cdp::client::CdpClient;
use agent_browser_service_model::{
    BrowserHealth, BrowserProcess, BrowserProfile, BrowserProfileCatalogEntry, BrowserProfileKind,
    BrowserSession, BrowserSessionState, BrowserTab, ManagedBrowserInstance, ManagedBrowserSession,
    ManagedBrowserTab, ServiceState,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tokio_tungstenite::tungstenite::Message;

const LANE: &str = "synthetic-owned-lane";
const SESSION: &str = "native-session:synthetic-owner";
const BROWSER: &str = "synthetic-browser";
const PROFILE: &str = "synthetic-profile";
const TAB: &str = "target:synthetic-tab";
const TARGET: &str = "synthetic-tab";
const PAGE_SESSION: &str = "synthetic-page-session";
const URL: &str = "https://example.test/retained";
const SERVICE: &str = "public-service";
const AGENT: &str = "public-agent";
const TASK: &str = "public-controller-integration";

struct TempRoot(PathBuf);
impl TempRoot {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("ab-guarded-integration-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}
impl Drop for TempRoot {
    fn drop(&mut self) {
        let removed = crate::test_utils::remove_disposable_tree(&self.0);
        if !std::thread::panicking() {
            removed.expect("remove disposable integration stores");
        }
    }
}

fn populate_authoritative_stores(profile_path: &str, endpoint: &str) -> Value {
    let subject = crate::native::service_request_provenance::stable_self_declared_subject(
        Some(SERVICE),
        Some(AGENT),
        Some(TASK),
    )
    .unwrap();
    let mut snapshot = ServiceState::default();
    snapshot.profiles.insert(
        PROFILE.into(),
        BrowserProfile {
            id: PROFILE.into(),
            user_data_dir: Some(profile_path.into()),
            access_policy: Some(ServiceProfileAccessPolicy::shared_local_default(PROFILE)),
            ..BrowserProfile::default()
        },
    );
    snapshot.browsers.insert(
        BROWSER.into(),
        BrowserProcess {
            id: BROWSER.into(),
            profile_id: Some(PROFILE.into()),
            health: BrowserHealth::Ready,
            pid: Some(std::process::id()),
            cdp_endpoint: Some(endpoint.into()),
            active_session_ids: vec![SESSION.into()],
            ..BrowserProcess::default()
        },
    );
    snapshot.sessions.insert(
        SESSION.into(),
        BrowserSession {
            id: SESSION.into(),
            profile_id: Some(PROFILE.into()),
            browser_ids: vec![BROWSER.into()],
            tab_ids: vec![TAB.into()],
            service_name: Some(SERVICE.into()),
            agent_name: Some(AGENT.into()),
            task_name: Some(TASK.into()),
            ..BrowserSession::default()
        },
    );
    snapshot.tabs.insert(
        TAB.into(),
        BrowserTab {
            id: TAB.into(),
            browser_id: BROWSER.into(),
            session_id: Some(SESSION.into()),
            owner_session_id: Some(SESSION.into()),
            target_id: Some(TARGET.into()),
            url: Some(URL.into()),
            profile_access: Some(ProfileChildAccess {
                schema_version: PROFILE_CHILD_ACCESS_SCHEMA_V1.into(),
                parent_policy_revision: 1,
                access_decision_id: "synthetic-disposable-admission".into(),
                subject_id: Some(subject),
                identity_assurance: ProfileIdentityAssurance::SelfDeclared,
                connection_instance_id: None,
                connection_state: ProfileConnectionState::Disconnected,
                permissions: vec![
                    ProfilePermission::TabObserve,
                    ProfilePermission::TabControlOwn,
                    ProfilePermission::TabCloseOwn,
                ],
            }),
            ..BrowserTab::default()
        },
    );
    let mut handle = serde_json::to_value(snapshot.service_tab_handle(TAB).unwrap()).unwrap();
    assert_eq!(handle["valid"], true);
    handle["logicalSessionName"] = json!(LANE);
    LockedServiceStateRepository::default_json()
        .unwrap()
        .mutate(|state| {
            *state = snapshot.clone();
            Ok(())
        })
        .unwrap();

    let _ = populate_managed_store(profile_path, endpoint, TAB, PROFILE);
    handle
}

fn populate_managed_store(
    profile_path: &str,
    endpoint: &str,
    tab_id: &str,
    profile_id: &str,
) -> u64 {
    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
    let mut catalog = store.load_profile_catalog().unwrap().catalog;
    catalog.profiles.insert(
        profile_id.into(),
        BrowserProfileCatalogEntry {
            id: profile_id.into(),
            name: "public synthetic physical profile".into(),
            user_data_dir: profile_path.into(),
            kind: BrowserProfileKind::Named,
        },
    );
    store.save_profile_catalog(&catalog).unwrap();
    let now = u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap();
    let mut managed = BrowserSessionState::default();
    managed.sessions.insert(
        SESSION.into(),
        ManagedBrowserSession {
            restricted_instance: None,
            id: SESSION.into(),
            name: LANE.into(),
            profile_id: profile_id.into(),
            browser_id: BROWSER.into(),
            created_at_ms: now,
            last_activity_at_ms: now,
            expires_at_ms: now + 300_000,
            current_tab_id: Some(tab_id.into()),
        },
    );
    managed.browsers.insert(
        BROWSER.into(),
        ManagedBrowserInstance {
            id: BROWSER.into(),
            profile_id: profile_id.into(),
            pid: std::process::id(),
            cdp_endpoint: endpoint.into(),
            desktop: None,
            active_session_ids: vec![SESSION.into()],
        },
    );
    managed.tabs.insert(
        tab_id.into(),
        ManagedBrowserTab {
            id: tab_id.into(),
            target_id: TARGET.into(),
            browser_id: BROWSER.into(),
            session_id: SESSION.into(),
            created_at_ms: now,
            last_activity_at_ms: now,
        },
    );
    store.save_session_state(&managed).unwrap();
    now
}

fn selected(command: Value, handle: &Value) -> Value {
    let mut command = command;
    command["serviceTabHandle"] = handle.clone();
    command["sessionName"] = json!(LANE);
    command["runtimeProfile"] = json!(PROFILE);
    command["requiresCdpFree"] = json!(false);
    command["cdpAttachmentAllowed"] = json!(true);
    command["serviceName"] = json!(SERVICE);
    command["agentName"] = json!(AGENT);
    command["taskName"] = json!(TASK);
    command
}

async fn issue_and_confirm(
    controller: &Controller,
    shared: &crate::native::browser_session_host::SharedBrowserSessionHost,
    lane: &crate::native::daemon::RetainedBrokerLane,
    handle: &Value,
    id: &str,
    action: &str,
) -> Value {
    let mut step = json!({"action":action,"evidenceBytes":4096});
    if action == "broker_attach" {
        step["url"] = json!(URL);
    }
    let ceiling = policy::action_consequence(action).as_str();
    let request = selected(
        json!({"id":id,"action":"task_authority_issue","request":{
            "taskName":TASK,"serviceName":SERVICE,"agentName":AGENT,
            "expectedTargetId":TARGET,"expectedUrl":URL,
            "issuer":{"kind":"service","id":SERVICE},"approvalReference":"public synthetic test",
        "expiresInSeconds":300,"consequenceCeiling":ceiling,
        "steps":[step]
        }}),
        handle,
    );
    let stage = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &request)
        .await
        .unwrap();
    assert_eq!(stage["success"], true, "stage {id}: {stage}");
    let confirmation = selected(
        json!({"id":format!("confirm-{id}"),"action":"confirm",
        "confirmationId":stage["data"]["confirmationId"],"expectedAction":"task_authority_issue",
        "decidedBy":{"kind":"service","id":SERVICE}}),
        handle,
    );
    let confirmed = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &confirmation)
        .await
        .unwrap();
    assert_eq!(confirmed["success"], true, "confirm {id}: {confirmed}");
    assert_eq!(
        confirmed["data"]["result"]["success"], true,
        "issue {id}: {confirmed}"
    );
    confirmed["data"]["result"]["data"].clone()
}

fn task_context(issued: &Value) -> Value {
    json!({"taskAuthority":issued["envelope"],
        "taskStepId":issued["approvedPlan"]["steps"][0]["stepId"],"taskEvidenceBytes":4096,
        "taskName":TASK,"serviceName":SERVICE,"agentName":AGENT})
}

fn assert_completed_ledger(issued: &Value, command_id: &str) {
    let ledger = authority::task_authority_ledger_root()
        .join(SESSION.replace(':', "_"))
        .join(format!("{}.json", issued["id"].as_str().unwrap()));
    let ledger: Value = serde_json::from_slice(&std::fs::read(ledger).unwrap()).unwrap();
    assert_eq!(ledger["admittedActions"], 1);
    assert_eq!(ledger["nextStepIndex"], 1);
    assert_eq!(ledger["stepReceipts"].as_array().unwrap().len(), 1);
    assert_eq!(ledger["stepReceipts"][0]["commandId"], command_id);
    assert_eq!(ledger["stepReceipts"][0]["outcome"]["state"], "completed");
}

fn fixture_environment(root: &TempRoot) -> crate::test_utils::EnvGuard<'static> {
    let variables = [
        "HOME",
        "AGENT_BROWSER_HOME",
        "AGENT_BROWSER_TEST_ALLOW_LIVE_HOME",
        "AGENT_BROWSER_SOCKET_DIR",
        "AGENT_BROWSER_TASK_AUTHORITY_DIR",
        "AGENT_BROWSER_RUNTIME_HOST",
        "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        "AGENT_BROWSER_REMOTE_VIEW_ORIGIN",
        "AGENT_BROWSER_REMOTE_VIEW_CONTROL_TOKEN_FILE",
        "AGENT_BROWSER_REMOTE_VIEW_POOL",
        "AGENT_BROWSER_REMOTE_VIEW_APPLICATION",
        "AGENT_BROWSER_REMOTE_VIEW_DESKTOP_COUNT",
        "AGENT_BROWSER_ACTION_POLICY",
        "AGENT_BROWSER_POLICY",
        "AGENT_BROWSER_ALLOWED_DOMAINS",
        "AGENT_BROWSER_CONFIRM_ACTIONS",
        "AGENT_BROWSER_CDP_BOOTSTRAP_MODE",
        "AGENT_BROWSER_SESSION_IDLE_TIMEOUT_MS",
        "AGENT_BROWSER_DISPOSABLE_CLEANUP_DELAY_MS",
        "AGENT_BROWSER_DISPOSABLE_PROFILE_ROOT",
        "AGENT_BROWSER_SESSION_DISPLAY",
        "AGENT_BROWSER_EXECUTABLE_PATH",
        "AGENT_BROWSER_DURABLE_HANDOFF_TTL_MS",
        "AGENT_BROWSER_DISPOSABLE_HANDOFF_TTL_MS",
        "AGENT_BROWSER_DISPOSABLE_INACTIVITY_MS",
    ];
    let env = crate::test_utils::EnvGuard::new(&variables);
    for key in variables {
        env.remove(key);
    }
    env.set("HOME", root.0.to_str().unwrap());
    env.set(
        "AGENT_BROWSER_HOME",
        root.0.join("agent-home").to_str().unwrap(),
    );
    env.set("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1");
    env.set("AGENT_BROWSER_SOCKET_DIR", root.0.to_str().unwrap());
    env.set(
        "AGENT_BROWSER_TASK_AUTHORITY_DIR",
        root.0.join("authority").to_str().unwrap(),
    );
    env.set(
        "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
        root.0.join("supervisor").to_str().unwrap(),
    );
    env.set("AGENT_BROWSER_RUNTIME_HOST", "1");
    env
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_broker_controller_integrated_retained_issue_command_and_detach() {
    let root = TempRoot::new();
    let _env = fixture_environment(&root);

    let packets = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let observed = packets.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(message) = ws.next().await {
            let Ok(Message::Text(text)) = message else {
                continue;
            };
            let command: Value = serde_json::from_str(&text).unwrap();
            observed.lock().unwrap().push(command.clone());
            let result = match command["method"].as_str().unwrap() {
                "Target.getTargets" => json!({"targetInfos":[{"targetId":TARGET,"type":"page",
                    "url":URL,"title":"Synthetic retained tab","attached":true}]}),
                "Target.attachToTarget" => json!({"sessionId":PAGE_SESSION}),
                "Target.getTargetInfo" => json!({"targetInfo":{"targetId":TARGET,"type":"page",
                    "url":URL,"title":"Synthetic retained tab","attached":true}}),
                _ => json!({}),
            };
            if command["method"] == "Input.insertText" {
                // Actual WebSocket -> CdpClient broadcast -> retained Events
                // receiver. No direct event-buffer injection is used.
                for page in ["foreign-page", PAGE_SESSION] {
                    ws.send(Message::Text(
                        json!({"sessionId":page,
                        "method":"Page.loadEventFired","params":{"timestamp":1}})
                        .to_string(),
                    ))
                    .await
                    .unwrap();
                }
            }
            ws.send(Message::Text(
                json!({"id":command["id"],"result":result}).to_string(),
            ))
            .await
            .unwrap();
        }
    });
    let client = Arc::new(CdpClient::connect(&endpoint).await.unwrap());
    let manager = BrowserManager::connect_cdp_background(endpoint.clone(), client.clone())
        .await
        .unwrap();
    assert_eq!(manager.page_session_for_target(TARGET), Some(PAGE_SESSION));
    let handle = populate_authoritative_stores(root.0.join("profile").to_str().unwrap(), &endpoint);
    let host = load_default_browser_session_host().unwrap();
    let gateway = host.retained_runtime_for_fixture();
    let crate::process_identity::ProcessObservation::Observed(process) =
        crate::process_identity::observe_process(std::process::id())
    else {
        panic!("kernel identity");
    };
    gateway
        .install_fixture_cache(BROWSER.into(), manager, process)
        .unwrap();
    let shared = Arc::new(Mutex::new(Some(host)));
    let lane = crate::native::daemon::retained_broker_lane_for_fixture(root.0.clone(), LANE);
    let controller = Controller::new();
    let before = packets.lock().unwrap().len();

    let issued = issue_and_confirm(
        &controller,
        &shared,
        &lane,
        &handle,
        "stage-attach",
        "broker_attach",
    )
    .await;
    let context = task_context(&issued);
    let mut attach = selected(
        json!({"id":"attach","action":"cdp_attach","url":URL,
        "params":{"brokerTransport":true,"expectedUrl":URL}}),
        &handle,
    );
    for (key, value) in context.as_object().unwrap() {
        attach[key] = value.clone();
    }
    let attached = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &attach)
        .await
        .unwrap();
    assert_eq!(attached["success"], true, "{attached}");
    assert_eq!(attached["data"]["serviceTabHandle"], handle);
    let binding = attached["data"]["binding"].clone();
    assert_eq!(binding["sessionName"], LANE);
    let repository = LockedServiceStateRepository::default_json().unwrap();
    let snapshot = repository.load_snapshot().unwrap();
    let owner_connection = snapshot.tabs[TAB]
        .profile_access
        .as_ref()
        .unwrap()
        .connection_instance_id
        .clone()
        .unwrap();
    assert_eq!(
        snapshot.tabs[TAB]
            .profile_access
            .as_ref()
            .unwrap()
            .connection_state,
        ProfileConnectionState::Active
    );

    // This must reuse the attachment's native parent; a fresh parent conflicts
    // with the active profile child even when its task labels are identical.
    let fresh = issue_and_confirm(
        &controller,
        &shared,
        &lane,
        &handle,
        "stage-command",
        "diagnostics",
    )
    .await;
    let command = json!({"id":"enable","action":"__broker_transport","brokerRequest":{
        "operation":"command","requestId":"enable","binding":binding,"method":"Runtime.enable",
        "params":{},"taskContext":task_context(&fresh)}});
    let enabled = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &command)
        .await
        .unwrap();
    assert_eq!(enabled["success"], true, "{enabled}");
    assert_eq!(enabled["data"]["result"], json!({}));
    assert_completed_ledger(&issued, "attach");
    assert_completed_ledger(&fresh, "enable");

    let mutation =
        issue_and_confirm(&controller, &shared, &lane, &handle, "stage-input", "type").await;
    let insert = json!({"id":"insert-public-text","action":"__broker_transport","brokerRequest":{
        "operation":"command","requestId":"insert-public-text","binding":binding,
        "method":"Input.insertText","params":{"text":"public synthetic input"},
        "taskContext":task_context(&mutation)}});
    let inserted = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &insert)
        .await
        .unwrap();
    assert_eq!(inserted["success"], true, "{inserted}");
    assert_completed_ledger(&mutation, "insert-public-text");
    let events = json!({"id":"poll-page-event","action":"__broker_transport","brokerRequest":{
        "operation":"events","requestId":"poll-page-event","binding":binding,"cursor":0}});
    let polled = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &events)
        .await
        .unwrap();
    assert_eq!(polled["success"], true, "{polled}");
    assert_eq!(polled["data"]["overflow"], false);
    assert_eq!(polled["data"]["events"].as_array().unwrap().len(), 1);
    assert_eq!(polled["data"]["events"][0]["method"], "Page.loadEventFired");
    assert_eq!(
        polled["data"]["events"][0]["params"],
        json!({"timestamp":1})
    );
    assert_eq!(
        repository.load_snapshot().unwrap().tabs[TAB]
            .profile_access
            .as_ref()
            .unwrap()
            .connection_instance_id
            .as_deref(),
        Some(owner_connection.as_str())
    );

    let mut unsupported = command.clone();
    unsupported["id"] = json!("unsupported");
    unsupported["brokerRequest"]["requestId"] = json!("unsupported");
    unsupported["brokerRequest"]["method"] = json!("Browser.close");
    let refused = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &unsupported)
        .await
        .unwrap();
    assert_eq!(refused["success"], false);
    assert_eq!(refused["error"], "broker_method_not_admitted");
    let detach = json!({"id":"detach","action":"__broker_transport","brokerRequest":{
        "operation":"detach","requestId":"detach","binding":binding}});
    let detached = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &detach)
        .await
        .unwrap();
    assert_eq!(detached["success"], true, "{detached}");
    assert_eq!(detached["data"]["browserPreserved"], true);
    assert_eq!(
        repository.load_snapshot().unwrap().tabs[TAB]
            .profile_access
            .as_ref()
            .unwrap()
            .connection_state,
        ProfileConnectionState::Disconnected
    );

    // Real worker capture reuses exactly the already cached client pointer.
    let (_, captured) = crate::native::browser_session_host::capture_shared_guarded_client(
        shared.clone(),
        LANE.into(),
        attach,
    )
    .await
    .unwrap();
    assert!(Arc::ptr_eq(captured.client(), &client));
    {
        let packets = packets.lock().unwrap();
        let operation_packets = &packets[before..];
        assert_eq!(
            operation_packets
                .iter()
                .filter(|p| p["method"] == "Runtime.enable")
                .count(),
            1
        );
        assert!(operation_packets.iter().all(|p| matches!(
            p["method"].as_str(),
            Some("Target.getTargetInfo" | "Runtime.enable" | "Input.insertText")
        )));
        assert_eq!(
            operation_packets
                .iter()
                .find(|p| p["method"] == "Runtime.enable")
                .unwrap()["sessionId"],
            PAGE_SESSION
        );
        let input: Vec<_> = operation_packets
            .iter()
            .filter(|p| p["method"] == "Input.insertText")
            .collect();
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["sessionId"], PAGE_SESSION);
        assert_eq!(input[0]["params"], json!({"text":"public synthetic input"}));
    }
    drop(captured);
    drop(controller);
    drop(shared);
    drop(gateway);
    drop(lane);
    drop(client);
    server.abort();
    let _ = server.await;
}

fn normalized_cache_request(handle: &Value) -> Value {
    use crate::native::service_request::{
        normalize_service_request, ServiceRequestFallbackPrincipal, ServiceRequestNormalization,
        ServiceRequestPrincipalSource,
    };
    let request = selected(
        json!({"action":"url", "params":{"retainedCacheOnly":true}}),
        handle,
    );
    normalize_service_request(ServiceRequestNormalization {
        request: &request,
        service_state: None,
        authenticated_principal: None,
        fallback_principal: Some(ServiceRequestFallbackPrincipal {
            source: ServiceRequestPrincipalSource::LocalProcess,
            principal: "public-local-fixture",
        }),
        request_id: "cache-only-fixture",
        effective_session: Some(LANE),
    })
    .unwrap()
    .command
}

/// Source ownership, Service/native child policy, endpoint verification, cache
/// publication and dispatcher refusal are real. Only physical profile binding
/// and the browser's CDP replies are explicitly synthetic.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_broker_cache_only_normalized_prepare_reuses_original_worker() {
    let root = TempRoot::new();
    let _env = fixture_environment(&root);
    let packets = Arc::new(Mutex::new(Vec::<Value>::new()));
    let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let observed = packets.clone();
    let accepts = connections.clone();
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let observed = observed.clone();
            tokio::spawn(async move {
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                while let Some(Ok(Message::Text(text))) = ws.next().await {
                    let command: Value = serde_json::from_str(&text).unwrap();
                    observed.lock().unwrap().push(command.clone());
                    let result = match command["method"].as_str().unwrap() {
                        "SystemInfo.getProcessInfo" => {
                            json!({"processInfo":[{"type":"browser","id":std::process::id()}]})
                        }
                        "Target.getTargets" => {
                            json!({"targetInfos":[{"targetId":TARGET,"type":"page","url":URL,"title":"Synthetic","attached":true}]})
                        }
                        "Target.getTargetInfo" => {
                            json!({"targetInfo":{"targetId":TARGET,"type":"page","url":URL,"title":"Synthetic","attached":true}})
                        }
                        "Target.attachToTarget" => json!({"sessionId":PAGE_SESSION}),
                        _ => json!({}),
                    };
                    if ws
                        .send(Message::Text(
                            json!({"id":command["id"],"result":result}).to_string(),
                        ))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    let handle = populate_authoritative_stores(root.0.join("profile").to_str().unwrap(), &endpoint);
    let host = load_default_browser_session_host().unwrap();
    let gateway = host.retained_runtime_for_fixture();
    let crate::process_identity::ProcessObservation::Observed(process) =
        crate::process_identity::observe_process(std::process::id())
    else {
        panic!("kernel identity")
    };
    gateway
        .register_prepare_fixture_process(BROWSER.into(), process)
        .unwrap();
    let shared = Arc::new(Mutex::new(Some(host)));
    let lane = crate::native::daemon::retained_broker_lane_for_fixture(root.0.clone(), LANE);
    let command = normalized_cache_request(&handle);
    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
    let original_managed = store.load_session_state().unwrap();
    assert_eq!(command["retainedCacheOnly"], true);
    assert!(gateway
        .capture(
            super::retained::Selection::from_state(
                &BrowserSessionSqliteStore::default_sqlite()
                    .unwrap()
                    .load_session_state()
                    .unwrap(),
                &BrowserSessionSqliteStore::default_sqlite()
                    .unwrap()
                    .load_profile_catalog()
                    .unwrap()
                    .catalog,
                LANE,
                &command,
                u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap()
            )
            .unwrap()
        )
        .is_err());

    for (field, value) in [
        ("retainedCacheOnly", json!(false)),
        ("retainedCacheOnly", json!("true")),
        ("targetId", json!("foreign")),
        ("tabId", json!("foreign")),
        ("ownerSessionId", json!("foreign")),
        ("leaseId", json!("foreign")),
        ("sessionName", json!("foreign")),
        ("cdpAttachmentAllowed", json!(false)),
        ("servicePrincipalId", json!("foreign-registered")),
    ] {
        let mut refused = command.clone();
        refused[field] = value;
        if field == "servicePrincipalId" {
            // A JSON principal cannot raise assurance or change the actor.
            refused["serviceName"] = json!("foreign-service");
        }
        let result =
            super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, refused).await;
        assert_eq!(result["success"], false, "{field}: {result}");
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
    let absent = super::owner_cache::handle(shared.clone(), None, None, command.clone()).await;
    assert_eq!(absent["success"], false);
    let mut changed = lane.current_config().unwrap().clone();
    changed.allowed_domains = Some("foreign.test".into());
    assert_eq!(
        super::owner_cache::handle(
            shared.clone(),
            Some(lane.clone()),
            Some(changed),
            command.clone()
        )
        .await["success"],
        false
    );
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);

    let mut duplicate = original_managed.clone();
    let mut other = duplicate.sessions[SESSION].clone();
    other.id = "foreign-formal-owner".into();
    duplicate.sessions.insert(other.id.clone(), other);
    store.save_session_state(&duplicate).unwrap();
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    let mut expired = original_managed.clone();
    expired.sessions.get_mut(SESSION).unwrap().expires_at_ms = 1;
    store.save_session_state(&expired).unwrap();
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    store.save_session_state(&original_managed).unwrap();
    let repository = LockedServiceStateRepository::default_json().unwrap();
    repository
        .mutate(|snapshot| {
            snapshot.sessions.get_mut(SESSION).unwrap().expires_at =
                Some("1970-01-01T00:00:00Z".into());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    repository
        .mutate(|snapshot| {
            snapshot.sessions.get_mut(SESSION).unwrap().expires_at = None;
            let child = snapshot
                .tabs
                .get_mut(TAB)
                .unwrap()
                .profile_access
                .as_mut()
                .unwrap();
            child.connection_state = ProfileConnectionState::Active;
            child.connection_instance_id =
                Some(crate::native::service_connection_lifetime::new_connection_id());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    repository
        .mutate(|snapshot| {
            let child = snapshot
                .tabs
                .get_mut(TAB)
                .unwrap()
                .profile_access
                .as_mut()
                .unwrap();
            child.connection_state = ProfileConnectionState::Disconnected;
            child.connection_instance_id = None;
            Ok(())
        })
        .unwrap();
    let policy = root.0.join("deny-url.json");
    std::fs::write(&policy, r#"{"deny":["url"]}"#).unwrap();
    _env.set("AGENT_BROWSER_ACTION_POLICY", policy.to_str().unwrap());
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    _env.remove("AGENT_BROWSER_ACTION_POLICY");
    _env.set("AGENT_BROWSER_ALLOWED_DOMAINS", "foreign.test");
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    _env.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    _env.set("AGENT_BROWSER_CONFIRM_ACTIONS", "url");
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    _env.remove("AGENT_BROWSER_CONFIRM_ACTIONS");
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);

    for _ in 0..2 {
        let result = super::owner_cache::handle(
            shared.clone(),
            Some(lane.clone()),
            Some(lane.current_config().unwrap().clone()),
            command.clone(),
        )
        .await;
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["data"]["serviceTabHandle"], handle);
        assert_eq!(result["data"]["url"], URL);
    }
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    let (_, first) = crate::native::browser_session_host::capture_shared_guarded_client(
        shared.clone(),
        LANE.into(),
        command.clone(),
    )
    .await
    .unwrap();
    let (_, second) = crate::native::browser_session_host::capture_shared_guarded_client(
        shared.clone(),
        LANE.into(),
        command.clone(),
    )
    .await
    .unwrap();
    assert!(Arc::ptr_eq(first.client(), second.client()));
    _env.set("AGENT_BROWSER_ALLOWED_DOMAINS", "foreign.test");
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane.clone()), None, command.clone()).await
            ["success"],
        false
    );
    _env.remove("AGENT_BROWSER_ALLOWED_DOMAINS");
    let (_, after_preflight_refusal) =
        crate::native::browser_session_host::capture_shared_guarded_client(
            shared.clone(),
            LANE.into(),
            command.clone(),
        )
        .await
        .unwrap();
    assert!(
        Arc::ptr_eq(first.client(), after_preflight_refusal.client()),
        "known refusal before entering worker preserves the ready original cache"
    );
    drop(after_preflight_refusal);
    // The production broker consumes this newly prepared cache, rather than
    // a fixture-preinstalled manager, through genuine ordered admission.
    let controller = Controller::new();
    let issued = issue_and_confirm(
        &controller,
        &shared,
        &lane,
        &handle,
        "stage-cache-attach",
        "broker_attach",
    )
    .await;
    let mut attach = selected(
        json!({"id":"cache-attach","action":"cdp_attach","url":URL,
        "params":{"brokerTransport":true,"expectedUrl":URL}}),
        &handle,
    );
    for (key, value) in task_context(&issued).as_object().unwrap() {
        attach[key] = value.clone();
    }
    let attached = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &attach)
        .await
        .unwrap();
    assert_eq!(attached["success"], true, "{attached}");
    assert_eq!(attached["data"]["serviceTabHandle"], handle);
    assert_completed_ledger(&issued, "cache-attach");
    let detach = json!({"id":"cache-detach","action":"__broker_transport","brokerRequest":{
        "operation":"detach","requestId":"cache-detach","binding":attached["data"]["binding"]}});
    let detached = controller
        .handle(shared.clone(), LANE, Some(lane.clone()), &detach)
        .await
        .unwrap();
    assert_eq!(detached["success"], true, "{detached}");
    assert_eq!(detached["data"]["browserPreserved"], true);
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(controller);
    let snapshot = LockedServiceStateRepository::default_json()
        .unwrap()
        .load_snapshot()
        .unwrap();
    assert_eq!(
        snapshot.tabs[TAB]
            .profile_access
            .as_ref()
            .unwrap()
            .connection_state,
        ProfileConnectionState::Disconnected
    );
    let methods: Vec<String> = packets
        .lock()
        .unwrap()
        .iter()
        .map(|p| p["method"].as_str().unwrap().into())
        .collect();
    assert_eq!(
        methods
            .iter()
            .filter(|m| m.as_str() == "SystemInfo.getProcessInfo")
            .count(),
        1
    );
    for forbidden in [
        "Target.createTarget",
        "Target.activateTarget",
        "Page.navigate",
        "Browser.close",
        "Browser.setWindowBounds",
        "Input.insertText",
    ] {
        assert!(
            !methods.iter().any(|method| method == forbidden),
            "{forbidden}: {methods:?}"
        );
    }
    let mut state = store.load_session_state().unwrap();
    assert_eq!(
        state, original_managed,
        "preparation cannot renew or rewrite managed ownership"
    );
    let original_expiry = state.sessions[SESSION].expires_at_ms;
    assert!(original_expiry > u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap());
    state.sessions.get_mut(SESSION).unwrap().expires_at_ms = 1;
    store.save_session_state(&state).unwrap();
    assert_eq!(
        super::owner_cache::handle(shared.clone(), Some(lane), None, command).await["success"],
        false
    );
    assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    drop(first);
    drop(second);
    drop(gateway);
    drop(shared);
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_broker_cache_only_failed_and_unknown_prepare_never_reconnect() {
    for (delayed_reply, cancelled) in [(false, false), (true, false), (false, true)] {
        let root = TempRoot::new();
        let _env = fixture_environment(&root);
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let accepts = connections.clone();
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let server_entered = entered.clone();
        let server_release = release.clone();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let entered = server_entered.clone();
                let release = server_release.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let command: Value = serde_json::from_str(&text).unwrap();
                        let result = match command["method"].as_str().unwrap() {
                            "SystemInfo.getProcessInfo" => {
                                if cancelled {
                                    entered.notify_one();
                                    release.notified().await;
                                }
                                if delayed_reply {
                                    tokio::time::sleep(std::time::Duration::from_millis(5500))
                                        .await;
                                }
                                json!({"processInfo":[{"type":"browser","id":std::process::id()}]})
                            }
                            "Target.getTargets" if delayed_reply || cancelled => {
                                json!({"targetInfos":[{"targetId":TARGET,"type":"page","url":URL,"title":"Synthetic","attached":true}]})
                            }
                            "Target.getTargets" => json!({"targetInfos":[]}),
                            "Target.attachToTarget" => json!({"sessionId":PAGE_SESSION}),
                            _ => json!({}),
                        };
                        if ws
                            .send(Message::Text(
                                json!({"id":command["id"],"result":result}).to_string(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        let handle =
            populate_authoritative_stores(root.0.join("profile").to_str().unwrap(), &endpoint);
        let host = load_default_browser_session_host().unwrap();
        let gateway = host.retained_runtime_for_fixture();
        let crate::process_identity::ProcessObservation::Observed(process) =
            crate::process_identity::observe_process(std::process::id())
        else {
            panic!("kernel identity")
        };
        gateway
            .register_prepare_fixture_process(BROWSER.into(), process)
            .unwrap();
        let shared = Arc::new(Mutex::new(Some(host)));
        let lane = crate::native::daemon::retained_broker_lane_for_fixture(root.0.clone(), LANE);
        let command = normalized_cache_request(&handle);
        let failed = if cancelled {
            let request_shared = shared.clone();
            let request_lane = lane.clone();
            let request_command = command.clone();
            let receiving = tokio::spawn(async move {
                super::owner_cache::handle(
                    request_shared,
                    Some(request_lane),
                    None,
                    request_command,
                )
                .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
                .await
                .unwrap();
            receiving.abort();
            assert!(receiving.await.unwrap_err().is_cancelled());
            release.notify_one();
            None
        } else {
            Some(
                super::owner_cache::handle(
                    shared.clone(),
                    Some(lane.clone()),
                    None,
                    command.clone(),
                )
                .await,
            )
        };
        if let Some(failed) = &failed {
            assert_eq!(failed["success"], false, "{failed}");
        }
        if delayed_reply {
            let failed = failed.as_ref().unwrap();
            assert_eq!(failed["error"], "broker_retained_worker_unavailable");
            let snapshot = LockedServiceStateRepository::default_json()
                .unwrap()
                .load_snapshot()
                .unwrap();
            assert_eq!(
                snapshot.tabs[TAB]
                    .profile_access
                    .as_ref()
                    .unwrap()
                    .connection_state,
                ProfileConnectionState::Active,
                "unknown I/O cannot publish a native custody release"
            );
        } else if !cancelled {
            let failed = failed.as_ref().unwrap();
            assert_eq!(failed["error"], "broker_retained_page_session_missing");
        }
        // Queue behind the real late I/O, then prove even its eventual partial
        // cache cannot become a guarded attachment or trigger another connect.
        let capture = crate::native::browser_session_host::capture_shared_guarded_client(
            shared.clone(),
            LANE.into(),
            command.clone(),
        )
        .await;
        assert!(
            matches!(capture,Err(ref error) if error=="retained_cache_prepare_pending_or_held")
        );
        let retried = super::owner_cache::handle(shared.clone(), Some(lane), None, command).await;
        assert_eq!(retried["success"], false, "{retried}");
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "no automatic retry after failure/unknown"
        );
        drop(gateway);
        drop(shared);
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_broker_cache_only_socket_delivery_fences_cache_publication() {
    // The socket handler consults process-wide environment and service-store locks.
    if crate::test_utils::run_in_isolated_process(
        module_path!(),
        "native_broker_cache_only_socket_delivery_fences_cache_publication",
        &[],
    ) {
        return;
    }

    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    // EOF during preparation, failed response write without caller EOF, then
    // successful response delivery. All enter the authenticated socket handler.
    for mode in ["eof", "write-failed", "delivered"] {
        let root = TempRoot::new();
        let _env = fixture_environment(&root);
        let connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let accepts = connections.clone();
        let server_entered = entered.clone();
        let server_release = release.clone();
        let cdp_server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let entered = server_entered.clone();
                let release = server_release.clone();
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let command: Value = serde_json::from_str(&text).unwrap();
                        let result = match command["method"].as_str().unwrap() {
                            "SystemInfo.getProcessInfo" => {
                                entered.notify_one();
                                release.notified().await;
                                json!({"processInfo":[{"type":"browser","id":std::process::id()}]})
                            }
                            "Target.getTargets" => {
                                json!({"targetInfos":[{"targetId":TARGET,"type":"page","url":URL,"title":"Synthetic","attached":true}]})
                            }
                            "Target.getTargetInfo" => {
                                json!({"targetInfo":{"targetId":TARGET,"type":"page","url":URL,"title":"Synthetic","attached":true}})
                            }
                            "Target.attachToTarget" => json!({"sessionId":PAGE_SESSION}),
                            _ => json!({}),
                        };
                        if ws
                            .send(Message::Text(
                                json!({"id":command["id"],"result":result}).to_string(),
                            ))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });
        let handle =
            populate_authoritative_stores(root.0.join("profile").to_str().unwrap(), &endpoint);
        let host = load_default_browser_session_host().unwrap();
        let gateway = host.retained_runtime_for_fixture();
        let crate::process_identity::ProcessObservation::Observed(process) =
            crate::process_identity::observe_process(std::process::id())
        else {
            panic!("kernel identity")
        };
        gateway
            .register_prepare_fixture_process(BROWSER.into(), process)
            .unwrap();
        let fixture =
            crate::native::daemon::RetainedBrokerSocketFixture::new(root.0.clone(), LANE, host);
        let shared = fixture.shared_host();
        let mut command = normalized_cache_request(&handle);
        command["_agentBrowserAuthToken"] = json!("public-synthetic-cache-auth");
        let command = crate::runtime_host::attach_lane(command, LANE);
        let (client_std, server_std) = std::os::unix::net::UnixStream::pair().unwrap();
        client_std.set_nonblocking(true).unwrap();
        server_std.set_nonblocking(true).unwrap();
        let mut shutdown_peer = Some(client_std.try_clone().unwrap());
        let mut client = Some(tokio::net::UnixStream::from_std(client_std).unwrap());
        let stream = tokio::net::UnixStream::from_std(server_std).unwrap();
        let server_fixture = fixture.clone();
        let mut socket_task = tokio::spawn(async move { server_fixture.serve(stream).await });
        client
            .as_mut()
            .unwrap()
            .write_all(format!("{command}\n").as_bytes())
            .await
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), entered.notified())
            .await
            .unwrap();
        let mut early_eof = true;
        let delivered = if mode == "eof" {
            drop(client.take());
            drop(shutdown_peer.take());
            early_eof =
                match tokio::time::timeout(std::time::Duration::from_millis(300), &mut socket_task)
                    .await
                {
                    Ok(result) => {
                        result.unwrap();
                        true
                    }
                    Err(_) => false,
                };
            release.notify_one();
            if !early_eof {
                tokio::time::timeout(std::time::Duration::from_secs(3), &mut socket_task)
                    .await
                    .unwrap()
                    .unwrap();
            }
            None
        } else {
            if mode == "write-failed" {
                shutdown_peer
                    .as_ref()
                    .unwrap()
                    .shutdown(std::net::Shutdown::Read)
                    .unwrap();
            }
            release.notify_one();
            let response = if mode == "delivered" {
                let mut reader = tokio::io::BufReader::new(client.take().unwrap());
                let mut line = String::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    reader.read_line(&mut line),
                )
                .await
                .unwrap()
                .unwrap();
                client = Some(reader.into_inner());
                Some(serde_json::from_str::<Value>(&line).unwrap())
            } else {
                None
            };
            if mode == "write-failed" {
                // Keep the caller's write side open: only response delivery
                // fails, so EOF cancellation cannot mask this control.
                tokio::time::timeout(std::time::Duration::from_secs(3), &mut socket_task)
                    .await
                    .unwrap()
                    .unwrap();
                drop(client.take());
                drop(shutdown_peer.take());
            }
            response
        };
        let capture = crate::native::browser_session_host::capture_shared_guarded_client(
            shared.clone(),
            LANE.into(),
            command.clone(),
        )
        .await;
        let held =
            matches!(capture,Err(ref error) if error=="retained_cache_prepare_pending_or_held");
        assert_eq!(
            held,
            mode != "delivered",
            "socket {mode}: cache publication must follow successful caller delivery"
        );
        assert!(
            early_eof,
            "socket EOF must cancel preparation before endpoint release"
        );
        if let Some(response) = delivered {
            assert_eq!(response["success"], true, "{response}");
        }
        if mode == "delivered" {
            let original = capture.as_ref().unwrap().1.clone();
            let controller = Controller::new();
            let lane = fixture.lane();
            let issued = issue_and_confirm(
                &controller,
                &shared,
                &lane,
                &handle,
                "socket-stage-attach",
                "broker_attach",
            )
            .await;
            let mut attach = selected(
                json!({"id":"socket-attach","action":"cdp_attach","url":URL,
                "params":{"brokerTransport":true,"expectedUrl":URL}}),
                &handle,
            );
            for (key, value) in task_context(&issued).as_object().unwrap() {
                attach[key] = value.clone();
            }
            let attached = controller
                .handle(shared.clone(), LANE, Some(lane.clone()), &attach)
                .await
                .unwrap();
            assert_eq!(attached["success"], true, "{attached}");
            assert_completed_ledger(&issued, "socket-attach");
            let (_, current) = crate::native::browser_session_host::capture_shared_guarded_client(
                shared.clone(),
                LANE.into(),
                attach,
            )
            .await
            .unwrap();
            assert!(Arc::ptr_eq(original.client(), current.client()));
            let detach = json!({"id":"socket-detach","action":"__broker_transport","brokerRequest":{
                "operation":"detach","requestId":"socket-detach","binding":attached["data"]["binding"]}});
            assert_eq!(
                controller
                    .handle(shared.clone(), LANE, Some(lane), &detach)
                    .await
                    .unwrap()["success"],
                true
            );
            drop(controller);
            drop(current);
            drop(original);
            drop(client.take());
            drop(shutdown_peer.take());
            tokio::time::timeout(std::time::Duration::from_secs(3), &mut socket_task)
                .await
                .unwrap()
                .unwrap();
        }
        if mode != "delivered" {
            let (mut retry_client, retry_server) = tokio::net::UnixStream::pair().unwrap();
            let retry_fixture = fixture.clone();
            let retry_task = tokio::spawn(async move { retry_fixture.serve(retry_server).await });
            retry_client
                .write_all(format!("{command}\n").as_bytes())
                .await
                .unwrap();
            let mut retry_reader = tokio::io::BufReader::new(retry_client);
            let mut line = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                retry_reader.read_line(&mut line),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap()["success"],
                false
            );
            drop(retry_reader);
            retry_task.await.unwrap();
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
        drop(capture);
        drop(fixture);
        drop(gateway);
        drop(shared);
        cdp_server.abort();
    }
}

async fn attached_managed_fixture(
    root: &std::path::Path,
    profile_id: &str,
) -> (
    crate::native::browser_session_host::DefaultBrowserSessionHost,
    Value,
    u64,
    Arc<Mutex<Vec<Value>>>,
    tokio::task::JoinHandle<()>,
) {
    use crate::native::remote_view::open::managed_remote_view_open_result;

    let packets = Arc::new(Mutex::new(Vec::<Value>::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let observed = packets.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut targets = vec![
            json!({"targetId":TARGET,"type":"page","url":URL,"title":"Fixture target","attached":true}),
            json!({"targetId":"other","type":"page","url":"https://example.test/other","title":"Other target","attached":true}),
        ];
        while let Some(Ok(Message::Text(text))) = ws.next().await {
            let command: Value = serde_json::from_str(&text).unwrap();
            observed.lock().unwrap().push(command.clone());
            let result = match command["method"].as_str().unwrap() {
                "Target.createTarget" => {
                    targets.push(json!({"targetId":"new-window-target","type":"page",
                        "url":command["params"]["url"],"title":"New window","attached":true}));
                    json!({"targetId":"new-window-target"})
                }
                "Target.closeTarget" => {
                    let before = targets.len();
                    targets.retain(|target| target["targetId"] != command["params"]["targetId"]);
                    json!({"success":targets.len() < before})
                }
                "Target.getTargets" => json!({"targetInfos":targets}),
                "Target.attachToTarget" if command["params"]["targetId"] == TARGET => {
                    json!({"sessionId": PAGE_SESSION})
                }
                "Target.attachToTarget" => json!({"sessionId": "other-page-session"}),
                "Target.getTargetInfo" => json!({"targetInfo":{"targetId":TARGET,
                    "type":"page","url":URL,"title":"Fixture target","attached":true}}),
                "Page.getFrameTree" => {
                    json!({"frameTree":{"frame":{"id":"root","url":URL,"securityOrigin":"https://example.test"}}})
                }
                "Runtime.evaluate" if command["params"]["expression"] == "1+1" => {
                    json!({"result":{"type":"number","value":2}})
                }
                "Runtime.evaluate" => json!({"result":{"type":"string","value":URL}}),
                _ => json!({}),
            };
            ws.send(Message::Text(
                json!({"id":command["id"],"result":result}).to_string(),
            ))
            .await
            .unwrap();
        }
    });
    let client = Arc::new(CdpClient::connect(&endpoint).await.unwrap());
    let manager = BrowserManager::connect_cdp_background(endpoint.clone(), client)
        .await
        .unwrap();
    assert_eq!(manager.page_session_for_target(TARGET), Some(PAGE_SESSION));
    let now = populate_managed_store(
        root.join("profile").to_str().unwrap(),
        &endpoint,
        TARGET,
        profile_id,
    );
    let host = load_default_browser_session_host().unwrap();
    let crate::process_identity::ProcessObservation::Observed(process) =
        crate::process_identity::observe_process(std::process::id())
    else {
        panic!("fixture process identity");
    };
    host.retained_runtime_for_fixture()
        .install_fixture_cache(BROWSER.into(), manager, process)
        .unwrap();

    // Synthesize the Remote View provider's successful presentation result
    // over the committed managed identities and original connected worker.
    let opened = managed_remote_view_open_result(json!({
        "success": true,
        "browserSession":{"sessionName":LANE,"sessionId":SESSION,"browserId":BROWSER,
            "profileId":profile_id,"tabId":TARGET,"targetId":TARGET},
        "operatorVisible":{"state":"ready"}
    }))
    .unwrap();
    assert_eq!(opened["status"], "opened");
    (host, opened, now, packets, server)
}

async fn send_managed_fixture_command(
    client: &mut tokio::io::BufReader<tokio::net::UnixStream>,
    lane: &str,
    command: Value,
) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let mut command = crate::runtime_host::attach_lane(command, lane);
    command["_agentBrowserAuthToken"] = json!("public-synthetic-cache-auth");
    client
        .get_mut()
        .write_all(format!("{command}\n").as_bytes())
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(60),
        client.read_line(&mut line),
    )
    .await
    .unwrap()
    .unwrap();
    serde_json::from_str(&line).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_binds_list_index_and_closes_unrecorded_target() {
    managed_exact_close_fixture(
        "managed_tab_close_binds_list_index_and_closes_unrecorded_target",
        "index",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_uses_created_window_record() {
    managed_exact_close_fixture("managed_tab_close_uses_created_window_record", "window").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_refuses_unknown_index_and_target() {
    managed_exact_close_fixture(
        "managed_tab_close_refuses_unknown_index_and_target",
        "invalid",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_list_includes_target_ids_for_ordinary_window_rows() {
    managed_exact_close_fixture(
        "managed_tab_list_includes_target_ids_for_ordinary_window_rows",
        "list",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_window_new_names_the_expired_guard() {
    managed_exact_close_fixture("managed_window_new_names_the_expired_guard", "expired").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_window_new_names_the_duplicate_name_guard() {
    managed_exact_close_fixture(
        "managed_window_new_names_the_duplicate_name_guard",
        "duplicate_name",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_refuses_unrecorded_target_with_active_peer_session() {
    managed_exact_close_fixture(
        "managed_tab_close_refuses_unrecorded_target_with_active_peer_session",
        "active_peer",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_refuses_target_owned_by_another_session() {
    managed_exact_close_fixture(
        "managed_tab_close_refuses_target_owned_by_another_session",
        "foreign",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_refuses_index_that_now_identifies_another_target() {
    managed_exact_close_fixture(
        "managed_tab_close_refuses_index_that_now_identifies_another_target",
        "shifted",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_tab_close_refuses_unrecorded_service_child() {
    managed_exact_close_fixture(
        "managed_tab_close_refuses_unrecorded_service_child",
        "service",
    )
    .await;
}

async fn managed_exact_close_fixture(test_name: &str, scenario: &str) {
    use crate::native::daemon::RetainedBrokerSocketFixture;
    use crate::native::remote_view::open::chromiumq::PROFILE;
    use std::os::unix::fs::PermissionsExt;
    let root = TempRoot::new();
    let launch_trap = root.0.join("unexpected-browser-launch");
    std::fs::write(&launch_trap, "#!/bin/sh\ntouch \"$0.started\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&launch_trap, std::fs::Permissions::from_mode(0o700)).unwrap();
    if crate::test_utils::run_in_isolated_process(
        module_path!(),
        test_name,
        &[
            ("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1"),
            ("AGENT_BROWSER_RUNTIME_HOST", "1"),
            (
                "AGENT_BROWSER_EXECUTABLE_PATH",
                launch_trap.to_str().unwrap(),
            ),
            (
                "AGENT_BROWSER_HOME",
                root.0.join("agent-home").to_str().unwrap(),
            ),
            ("AGENT_BROWSER_SOCKET_DIR", root.0.to_str().unwrap()),
        ],
    ) {
        return;
    }
    let socket_dir = PathBuf::from(std::env::var_os("AGENT_BROWSER_SOCKET_DIR").unwrap());
    let (host, _, _, packets, cdp_server) = attached_managed_fixture(&socket_dir, PROFILE).await;
    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
    if matches!(scenario, "foreign" | "active_peer") {
        let mut state = store.load_session_state().unwrap();
        let mut peer = state.sessions[SESSION].clone();
        peer.id = "peer-session".into();
        peer.name = "peer-lane".into();
        peer.current_tab_id = None;
        state.sessions.insert(peer.id.clone(), peer);
        state
            .browsers
            .get_mut(BROWSER)
            .unwrap()
            .active_session_ids
            .push("peer-session".into());
        store.save_session_state(&state).unwrap();
    }
    if scenario == "service" {
        let managed = store.load_session_state().unwrap();
        populate_authoritative_stores(
            socket_dir.join("profile").to_str().unwrap(),
            &managed.browsers[BROWSER].cdp_endpoint,
        );
        store.save_session_state(&managed).unwrap();
        LockedServiceStateRepository::default_json()
            .unwrap()
            .mutate(|state| {
                let mut child = state.tabs[TAB].clone();
                child.id = "target:other".into();
                child.target_id = Some("other".into());
                child.lifecycle = agent_browser_service_model::TabLifecycle::Ready;
                state.tabs.insert(child.id.clone(), child);
                Ok(())
            })
            .unwrap();
    }
    let fixture = RetainedBrokerSocketFixture::new(socket_dir, "host-default", host);
    let (client, socket) = tokio::net::UnixStream::pair().unwrap();
    let server = tokio::spawn(async move { fixture.serve(socket).await });
    let mut client = tokio::io::BufReader::new(client);
    let list =
        send_managed_fixture_command(&mut client, LANE, json!({"id":"list","action":"tab_list"}))
            .await;
    assert_eq!(list["success"], true, "{list}");
    let rows = list["data"]["tabs"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{list}");
    let index = rows
        .iter()
        .find(|row| row["url"] == "https://example.test/other")
        .unwrap()["index"]
        .clone();

    let expected_close = match scenario {
        "list" => {
            assert!(rows.iter().all(|row| row["targetId"].is_string()), "{list}");
            None
        }
        "invalid" => {
            for (request, error) in [
                (
                    json!({"id":"unknown","action":"tab_close","sessionName":LANE,"targetId":"nonexistent"}),
                    "tab_close_target_unknown",
                ),
                (
                    json!({"id":"bad-index","action":"tab_close","sessionName":LANE,"index":99}),
                    "tab_close_argument_invalid",
                ),
            ] {
                let refused = send_managed_fixture_command(&mut client, LANE, request).await;
                assert!(
                    refused["error"].as_str().unwrap().starts_with(error),
                    "{refused}"
                );
            }
            None
        }
        "expired" | "duplicate_name" => {
            let mut current = store.load_session_state().unwrap();
            let session = current.sessions.get_mut(SESSION).unwrap();
            if scenario == "duplicate_name" {
                let mut peer = session.clone();
                peer.id = "duplicate-session".into();
                peer.current_tab_id = None;
                current.sessions.insert(peer.id.clone(), peer);
            } else {
                session.expires_at_ms = session.created_at_ms;
            }
            store.save_session_state(&current).unwrap();
            let refused = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"window","action":"window_new","sessionName":LANE}),
            )
            .await;
            assert_eq!(
                refused["error"],
                format!("no_launch_browser_stale: {scenario}"),
                "{refused}"
            );
            assert!(!packets
                .lock()
                .unwrap()
                .iter()
                .any(|command| command["method"] == "Target.createTarget"));
            None
        }
        "active_peer" => {
            let refused = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"peer-close","action":"tab_close","sessionName":LANE,"index":index}),
            )
            .await;
            assert_eq!(
                refused["error"],
                "tab_close_unowned: target lacks this named session's attachment or listing",
                "{refused}"
            );
            None
        }
        "index" => {
            let close = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"close-index","action":"tab_close","sessionName":LANE,"index":index}),
            )
            .await;
            assert_eq!(close["data"]["targetId"], "other", "{close}");
            assert_eq!(close["data"]["attribution"], "unrecorded", "{close}");
            assert_eq!(close["data"]["unrelatedTargetsPreserved"], true, "{close}");
            let stale = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"stale-index","action":"tab_close","sessionName":LANE,"index":index}),
            )
            .await;
            assert_eq!(stale["success"], false, "{stale}");
            Some("other")
        }
        "shifted" => {
            let opened = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"window","action":"window_new","sessionName":LANE}),
            )
            .await;
            assert_eq!(opened["success"], true, "{opened}");
            let flags = crate::flags::parse_flags(&["--session".into(), LANE.into()]);
            let mut close = crate::parse_cli_command(
                &[
                    "tab".into(),
                    "close".into(),
                    "--target".into(),
                    TARGET.into(),
                ],
                &flags,
                false,
            )
            .unwrap();
            assert!(crate::apply_browser_session_manager_route(
                &mut close, &flags
            ));
            assert_eq!(close["action"], "tab_close", "{close}");
            let closed = send_managed_fixture_command(&mut client, LANE, close).await;
            assert_eq!(closed["data"]["targetId"], TARGET, "{closed}");
            let refused = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"shifted","action":"tab_close","sessionName":LANE,"index":index}),
            )
            .await;
            assert_eq!(refused["success"], false, "{refused}");
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("tab_close_target_changed"),
                "{refused}"
            );
            Some(TARGET)
        }
        "window" => {
            // A durable change from another writer is refreshable and should not
            // trip the attached-command divergence guard before window creation.
            let mut current = store.load_session_state().unwrap();
            current
                .sessions
                .get_mut(SESSION)
                .unwrap()
                .last_activity_at_ms += 1;
            store.save_session_state(&current).unwrap();
            let opened = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"window","action":"window_new","sessionName":LANE}),
            )
            .await;
            assert_eq!(opened["success"], true, "{opened}");
            let target = opened["data"]["targetId"].as_str().unwrap();
            let snapshot = store.load_session_state().unwrap();
            assert!(snapshot
                .tabs
                .values()
                .any(|tab| tab.target_id == target && tab.session_id == SESSION));
            let closed = send_managed_fixture_command(
                &mut client, LANE, json!({"id":"close-target","action":"tab_close","sessionName":LANE,"targetId":target}),
            ).await;
            assert_eq!(closed["data"]["targetId"], target, "{closed}");
            assert!(closed["data"].get("attribution").is_none(), "{closed}");
            assert!(!store
                .load_session_state()
                .unwrap()
                .tabs
                .values()
                .any(|tab| tab.target_id == target));
            Some("new-window-target")
        }
        "foreign" | "service" => {
            let refused = send_managed_fixture_command(
                &mut client,
                LANE,
                json!({"id":"foreign","action":"tab_close","sessionName":LANE,"index":index}),
            )
            .await;
            assert!(
                refused["error"]
                    .as_str()
                    .unwrap()
                    .starts_with("tab_close_unowned"),
                "{refused}"
            );
            None
        }
        _ => unreachable!(),
    };
    let closes = packets
        .lock()
        .unwrap()
        .iter()
        .filter(|command| command["method"] == "Target.closeTarget")
        .map(|command| command["params"]["targetId"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(closes, expected_close.into_iter().collect::<Vec<_>>());
    drop(client);
    server.await.unwrap();
    cdp_server.abort();
    let launch_trap = PathBuf::from(std::env::var_os("AGENT_BROWSER_EXECUTABLE_PATH").unwrap());
    assert!(!launch_trap.with_extension("started").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_window_new_uses_attached_chromiumq_worker() {
    use crate::native::{browser_session_host, daemon::RetainedBrokerSocketFixture};
    use std::os::unix::fs::PermissionsExt;

    const WINDOW_URL: &str = "https://example.test/new-window";
    let subprocess_root = TempRoot::new();
    let socket_dir = &subprocess_root.0;
    let executable = socket_dir.join("unexpected-browser-launch");
    // Route and socket workers need the same disposable service state.
    if crate::test_utils::run_in_isolated_process(
        module_path!(),
        "managed_window_new_uses_attached_chromiumq_worker",
        &[
            ("AGENT_BROWSER_TEST_ALLOW_LIVE_HOME", "1"),
            ("AGENT_BROWSER_RUNTIME_HOST", "1"),
            (
                "AGENT_BROWSER_HOME",
                socket_dir.join("agent-home").to_str().unwrap(),
            ),
            ("AGENT_BROWSER_SOCKET_DIR", socket_dir.to_str().unwrap()),
            (
                "AGENT_BROWSER_TASK_AUTHORITY_DIR",
                socket_dir.join("authority").to_str().unwrap(),
            ),
            (
                "AGENT_BROWSER_SESSION_SUPERVISOR_ROOT",
                socket_dir.join("supervisor").to_str().unwrap(),
            ),
            (
                "AGENT_BROWSER_EXECUTABLE_PATH",
                executable.to_str().unwrap(),
            ),
        ],
    ) {
        return;
    }

    let socket_dir = PathBuf::from(std::env::var_os("AGENT_BROWSER_SOCKET_DIR").unwrap());
    let executable = socket_dir.join("unexpected-browser-launch");
    std::fs::write(&executable, "#!/bin/sh\ntouch \"$0.started\"\nexit 1\n").unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let (host, _, _, packets, cdp_server) = attached_managed_fixture(
        &socket_dir,
        crate::native::remote_view::open::chromiumq::PROFILE,
    )
    .await;
    let fixture = RetainedBrokerSocketFixture::new(socket_dir, "host-default", host);
    let (client, socket) = tokio::net::UnixStream::pair().unwrap();
    let server = tokio::spawn(async move { fixture.serve(socket).await });
    let mut client = tokio::io::BufReader::new(client);

    let flags = crate::flags::parse_flags(&["--session".into(), LANE.into()]);
    let args = ["window".into(), "new".into(), WINDOW_URL.into()];
    let mut command = crate::parse_cli_command(&args, &flags, false).unwrap();
    if !crate::apply_browser_session_manager_route(&mut command, &flags) {
        browser_session_host::admit_generic_browser_prestart(LANE)
            .expect("registered window new should bypass generic prestart");
        panic!("registered window new did not select the attached worker");
    }
    assert!(crate::command_skips_browser_launch_for_prestart(&command));
    let before = packets.lock().unwrap().len();
    let mut guarded = command.clone();
    guarded["noLaunch"] = json!(true);
    let refused = send_managed_fixture_command(&mut client, LANE, guarded).await;
    assert_eq!(refused["success"], false, "{refused}");

    let response = send_managed_fixture_command(&mut client, LANE, command.clone()).await;
    assert_eq!(response["success"], true, "{response}");
    assert_eq!(
        response["data"]["targetId"], "new-window-target",
        "{response}"
    );
    {
        let packets = packets.lock().unwrap();
        let observed = &packets[before..];
        assert!(observed
            .iter()
            .all(|p| p["method"] != "Target.createBrowserContext"));
        let created: Vec<_> = observed
            .iter()
            .filter(|p| p["method"] == "Target.createTarget")
            .collect();
        assert_eq!(created.len(), 1, "{observed:?}");
        assert_eq!(
            created[0]["params"],
            json!({"newWindow":true,"url":WINDOW_URL})
        );
    }
    assert!(browser_session_host::admit_generic_browser_prestart(LANE).is_err());
    let mut switch = crate::parse_cli_command(&["tab".into(), "0".into()], &flags, false).unwrap();
    assert!(!crate::apply_browser_session_manager_route(
        &mut switch,
        &flags
    ));

    let legacy_flags = crate::flags::parse_flags(&["--session".into(), "unregistered".into()]);
    let mut legacy = crate::parse_cli_command(&args, &legacy_flags, false).unwrap();
    assert!(!crate::apply_browser_session_manager_route(
        &mut legacy,
        &legacy_flags
    ));
    assert!(!crate::command_skips_browser_launch_for_prestart(&legacy));
    assert_ne!(legacy["sameProfile"], true);

    cdp_server.abort();
    assert!(cdp_server.await.unwrap_err().is_cancelled());
    let stale = send_managed_fixture_command(&mut client, LANE, command).await;
    assert_eq!(stale["success"], false, "{stale}");
    assert!(!executable.with_extension("started").exists());
    drop(client);
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_launch_batch_lists_tabs_from_registered_managed_attachment() {
    use crate::native::{browser_session_host, daemon::RetainedBrokerSocketFixture};

    let root = TempRoot::new();
    let _env = fixture_environment(&root);
    let (host, _, _, packets, cdp_server) = attached_managed_fixture(
        &root.0,
        crate::native::remote_view::open::chromiumq::PROFILE,
    )
    .await;
    assert!(browser_session_host::admit_generic_browser_prestart(LANE).is_err());
    // A shared runtime host starts with a different lane from the managed session.
    let fixture = RetainedBrokerSocketFixture::new(root.0.clone(), "host-default", host);
    let (client, socket) = tokio::net::UnixStream::pair().unwrap();
    let server = tokio::spawn(async move { fixture.serve(socket).await });
    let mut client = tokio::io::BufReader::new(client);
    let flags = crate::flags::parse_flags(&["--session".into(), LANE.into()]);
    let args = ["tab".into(), "list".into(), "--verbose".into()];

    let mut ordinary = crate::parse_cli_command(&args, &flags, false).unwrap();
    assert!(crate::apply_browser_session_manager_route(
        &mut ordinary,
        &flags
    ));
    let listed = send_managed_fixture_command(&mut client, LANE, ordinary).await;
    assert_eq!(listed["data"]["tabs"][0]["targetId"], TARGET, "{listed}");

    // Guarded CLI batch uses the exact session lane and a dependent batch envelope.
    let mut step = crate::parse_cli_command(&args, &flags, true).unwrap();
    step["includeTimings"] = json!(true);
    let batch = json!({
        "id": "guarded-managed-list",
        "action": "dependent_batch",
        "commands": [step],
        "bail": true,
        "noLaunch": true,
        "includeTimings": true
    });

    let unknown = send_managed_fixture_command(&mut client, "unknown-lane", batch.clone()).await;
    assert_eq!(unknown["error"], "no_launch_session_absent", "{unknown}");
    let page_command = send_managed_fixture_command(
        &mut client,
        LANE,
        json!({"id": "guarded-page", "action": "evaluate", "script": "1+1", "noLaunch": true}),
    )
    .await;
    assert_eq!(
        page_command["error"], "no_launch_session_absent",
        "{page_command}"
    );

    let before = packets.lock().unwrap().len();
    let listed = send_managed_fixture_command(&mut client, LANE, batch.clone()).await;
    assert_eq!(listed["success"], true, "{listed}");
    assert_eq!(
        listed["data"]["results"][0]["result"]["tabs"][0]["targetId"], TARGET,
        "{listed}"
    );
    assert_eq!(
        listed["data"]["results"][0]["result"]["tabs"][0]["url"], URL,
        "{listed}"
    );
    assert!(packets.lock().unwrap()[before..].iter().all(|packet| {
        !matches!(
            packet["method"].as_str(),
            Some(
                "Target.createTarget"
                    | "Target.attachToTarget"
                    | "Target.activateTarget"
                    | "Page.navigate"
            )
        )
    }));

    cdp_server.abort();
    assert!(cdp_server.await.unwrap_err().is_cancelled());
    let stale = send_managed_fixture_command(&mut client, LANE, batch).await;
    assert_eq!(
        stale["data"]["results"][0]["error"], "no_launch_browser_stale",
        "{stale}"
    );
    drop(client);
    server.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_managed_open_keeps_exact_no_launch_lane() {
    use crate::native::retained_owner_admission;
    use tokio::io::BufReader;

    let root = TempRoot::new();
    let _env = fixture_environment(&root);
    let (host, opened, now, packets, server) = attached_managed_fixture(&root.0, PROFILE).await;
    let fixture =
        crate::native::daemon::RetainedBrokerSocketFixture::new(root.0.clone(), LANE, host);
    let shared = fixture.shared_host();
    let (client, socket) = tokio::net::UnixStream::pair().unwrap();
    let server_task = tokio::spawn(async move { fixture.serve(socket).await });
    let mut client = BufReader::new(client);

    let eval = json!({"id":"guarded-eval","action":"evaluate","noLaunch":true,
        "script":"1+1","targetId":opened["targetId"],"serviceName":SERVICE,
        "agentName":AGENT,"taskName":TASK});
    let mut without_admission = eval.clone();
    without_admission["id"] = json!("unadmitted");
    let unadmitted = send_managed_fixture_command(&mut client, LANE, without_admission).await;
    assert_eq!(
        unadmitted["error"], "no_launch_admission_unavailable",
        "{unadmitted}"
    );
    let repository = LockedServiceStateRepository::default_json().unwrap();
    let initial = repository.load_snapshot().unwrap();
    assert!(initial.tabs.is_empty());
    let inventory = crate::native::service_inventory::handle_service_browsers(
        &json!({"serviceState": initial}),
    )
    .await
    .unwrap();
    assert_eq!(inventory["browsers"][0]["health"], "reconnecting");

    let admission = retained_owner_admission::Request::parse(json!({
        "schemaVersion":retained_owner_admission::REQUEST_SCHEMA,"admissionId":"fresh-fixture-001",
        "sessionName":LANE,"sessionId":SESSION,"browserId":BROWSER,"profileId":PROFILE,
        "tabId":TARGET,"targetId":TARGET,"expectedPid":std::process::id(),
        "expectedStartToken":"fixture-start","expectedExecutableSha256":"a".repeat(64),
        "expiresAtMs":now+240_000,"minimumRemainingMs":120_000,
        "serviceName":SERVICE,"agentName":AGENT,"taskName":TASK
    }))
    .unwrap();
    let admission_result = shared
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .admit_retained_service_for_fixture(&admission, &root.0.join("admissions"), now)
        .unwrap();
    assert_eq!(
        admission_result["serviceTabHandle"]["valid"], true,
        "{admission_result}"
    );
    let before = packets.lock().unwrap().len();
    let mut wrong_target = eval.clone();
    wrong_target["id"] = json!("wrong-target");
    wrong_target["targetId"] = json!("other");
    let wrong = send_managed_fixture_command(&mut client, LANE, wrong_target).await;
    let absent = send_managed_fixture_command(&mut client, "missing-lane", eval.clone()).await;
    assert_eq!(absent["error"], "no_launch_session_absent", "{absent}");
    assert_eq!(wrong["error"], "no_launch_target_absent", "{wrong}");

    let mut conflicting_selectors = eval.clone();
    conflicting_selectors["id"] = json!("conflicting-selectors");
    conflicting_selectors["tabId"] = json!("target:other");
    let ambiguous = send_managed_fixture_command(&mut client, LANE, conflicting_selectors).await;
    assert_eq!(ambiguous["error"], "no_launch_target_absent", "{ambiguous}");

    let mut other_subject = eval.clone();
    other_subject["id"] = json!("other-subject");
    other_subject["taskName"] = json!("another caller task");
    let refused = send_managed_fixture_command(&mut client, LANE, other_subject).await;
    assert_eq!(
        refused["error"], "no_launch_admission_unavailable",
        "{refused}"
    );

    let listed = send_managed_fixture_command(
        &mut client,
        LANE,
        json!({
            "id":"managed-list","action":"tab_list","noLaunch":true,"verbose":true
        }),
    )
    .await;
    let tabs = listed["data"]["tabs"]
        .as_array()
        .expect("managed lane tab list");
    assert_eq!(tabs.len(), 1, "{listed}");
    assert_eq!(tabs[0]["targetId"], TARGET);

    let attached = send_managed_fixture_command(&mut client, LANE, eval.clone()).await;
    assert_eq!(attached["data"]["result"], 2, "{attached}");
    let mut configured = eval.clone();
    configured["id"] = json!("configured-managed-profile");
    configured["runtimeProfile"] = json!(PROFILE);
    configured["browserId"] = json!(BROWSER);
    configured["sessionName"] = json!(SESSION);
    let profiled = send_managed_fixture_command(&mut client, LANE, configured).await;
    assert_eq!(profiled["data"]["result"], 2, "{profiled}");

    let snapshot = repository.load_snapshot().unwrap();
    let inventory = crate::native::service_inventory::handle_service_browsers(
        &json!({"serviceState": snapshot}),
    )
    .await
    .unwrap();
    assert_eq!(inventory["browsers"][0]["id"], BROWSER);
    assert_eq!(inventory["browsers"][0]["health"], "ready");
    {
        let observed = packets.lock().unwrap();
        let packets = &observed[before..];
        for command in packets {
            assert!(
                !matches!(
                    command["method"].as_str(),
                    Some(
                        "Target.createTarget"
                            | "Target.attachToTarget"
                            | "Target.activateTarget"
                            | "Page.navigate"
                    )
                ),
                "{command}"
            );
        }
        let page_effects = packets
            .iter()
            .filter(|command| command["method"] == "Runtime.evaluate")
            .collect::<Vec<_>>();
        assert_eq!(page_effects.len(), 2, "{page_effects:?}");
        for command in page_effects {
            assert_eq!(command["sessionId"], PAGE_SESSION);
        }
    }
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    let mut stale = eval;
    stale["id"] = json!("stale-transport");
    let stale = send_managed_fixture_command(&mut client, LANE, stale).await;
    assert_eq!(stale["error"], "no_launch_browser_stale", "{stale}");

    drop(client);
    server_task.await.unwrap();
}
