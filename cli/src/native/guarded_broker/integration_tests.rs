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
        // The real SQLite migration archives owned inputs read-only. Make
        // only this disposable tree's directories writable for removal.
        fn writable_directories(path: &std::path::Path) -> std::io::Result<()> {
            use std::os::unix::fs::PermissionsExt;
            if !std::fs::symlink_metadata(path)?.is_dir() {
                return Ok(());
            }
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            for entry in std::fs::read_dir(path)? {
                writable_directories(&entry?.path())?;
            }
            Ok(())
        }
        let removed = writable_directories(&self.0).and_then(|()| std::fs::remove_dir_all(&self.0));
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

    let store = BrowserSessionSqliteStore::default_sqlite().unwrap();
    let mut catalog = store.load_profile_catalog().unwrap().catalog;
    catalog.profiles.insert(
        PROFILE.into(),
        BrowserProfileCatalogEntry {
            id: PROFILE.into(),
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
            id: SESSION.into(),
            name: LANE.into(),
            profile_id: PROFILE.into(),
            browser_id: BROWSER.into(),
            created_at_ms: now,
            last_activity_at_ms: now,
            expires_at_ms: now + 300_000,
            current_tab_id: Some(TAB.into()),
        },
    );
    managed.browsers.insert(
        BROWSER.into(),
        ManagedBrowserInstance {
            id: BROWSER.into(),
            profile_id: PROFILE.into(),
            pid: std::process::id(),
            cdp_endpoint: endpoint.into(),
            desktop: None,
            active_session_ids: vec![SESSION.into()],
        },
    );
    managed.tabs.insert(
        TAB.into(),
        ManagedBrowserTab {
            id: TAB.into(),
            target_id: TARGET.into(),
            browser_id: BROWSER.into(),
            session_id: SESSION.into(),
            created_at_ms: now,
            last_activity_at_ms: now,
        },
    );
    store.save_session_state(&managed).unwrap();
    handle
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_broker_controller_integrated_retained_issue_command_and_detach() {
    let root = TempRoot::new();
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
    drop(packets);
    drop(captured);
    drop(controller);
    drop(shared);
    drop(gateway);
    drop(lane);
    drop(client);
    server.abort();
    let _ = server.await;
}
