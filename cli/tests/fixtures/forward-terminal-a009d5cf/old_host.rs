// Included as a test-only child module of native::daemon in the pinned checkout.
use super::*;
use crate::runtime_owner_transfer::{OwnerAuthorityClaim, RuntimeOwnerBinding};
use std::os::unix::fs::PermissionsExt;
use std::task::Poll;

#[tokio::test]
#[ignore = "started by the forward-terminal convergence fixture"]
async fn stale_terminal_host() {
    use super::super::service_store::{LockedServiceStateRepository, ServiceStateRepository};

    let directory = PathBuf::from(env::var_os("AB_PINNED_SHUTDOWN_ROOT").unwrap());
    assert_eq!(env::var_os("HOME").as_deref(), Some(directory.as_os_str()));
    let endpoint = directory.join("runtime-host.sock");
    let listener = std::os::unix::net::UnixListener::bind(&endpoint).unwrap();
    listener.set_nonblocking(true).unwrap();
    fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o600)).unwrap();

    let cdp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cdp_url = format!("ws://{}", cdp_listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let (stream, _) = cdp_listener.accept().await.unwrap();
        let _socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        std::future::pending::<()>().await;
    });
    let client = Arc::new(CdpClient::connect(&cdp_url).await.unwrap());
    peer.abort();
    assert!(peer.await.unwrap_err().is_cancelled());

    let names = ["retained-source", "second-source"];
    let router = RuntimeHostRouter::new(
        directory.clone(),
        names[0],
        None,
        None,
        None,
        RuntimeHostWorkerOptions {
            service_reconcile_interval_ms: None,
            service_job_timeout_ms: None,
            service_monitor_interval_ms: None,
        },
    )
    .unwrap();
    let mut owners = serde_json::Map::new();
    let mut lifecycle = serde_json::Map::new();
    let mut lanes = Vec::new();
    for (name, digit) in names.into_iter().zip(["1", "2"]) {
        let profile = digit.repeat(64);
        let browser = format!("fixture-{name}");
        let process = "a".repeat(64);
        let candidate = format!("{name}-candidate");
        owners.insert(
            profile.clone(),
            serde_json::json!({
                "ownerId": candidate, "profileIdentityDigest": profile,
                "state": "ready", "ownerGeneration": 2, "browserId": browser,
                "daemonSessionRoute": candidate, "processInstanceDigest": process,
                "browserFamily": "chrome", "cdpEndpointIdentityDigest": "b".repeat(64),
                "targetSetDigest": "c".repeat(64),
            }),
        );
        lifecycle.insert(
            browser.clone(),
            serde_json::json!({
                "logicalBrowserId": browser, "profileIdentityDigest": profile,
                "bootEpoch": crate::process_identity::current_boot_epoch(),
                "ownerGeneration": 2, "lifecycleState": "terminal",
                "cleanupObligationState": "satisfied", "processGroupId": u32::MAX,
                "terminalEvidence": ["exact_process_exited", "profile_lock_released"],
            }),
        );
        let mut state = DaemonState::new_for_session_with_stream(name, None, None);
        let manager = super::super::browser::BrowserManager::recording_fixture(client.clone());
        assert!(!manager.is_connection_alive().await);
        state.browser = Some(manager);
        state.runtime_owner_binding = Some(RuntimeOwnerBinding {
            claim: OwnerAuthorityClaim {
                owner_id: name.into(),
                profile_identity_digest: profile,
                owner_generation: 1,
                logical_browser_id: browser,
                daemon_session_route: name.into(),
                process_instance_digest: process,
            },
            effect_capable: true,
        });
        lanes.push((name, state));
    }
    let registry =
        serde_json::json!({"revision": 1, "owners": owners, "lifecycleRecords": lifecycle});
    let repository = LockedServiceStateRepository::default_json().unwrap();
    repository
        .mutate(|state| {
            state.runtime_owner_registry = serde_json::from_value(registry.clone()).unwrap();
            Ok(())
        })
        .unwrap();

    for (name, state) in lanes {
        if let Some(lane) = router.lanes.remove(name) {
            lane.control_plane.shutdown().await;
        }
        router
            .lanes
            .insert(
                name.into(),
                RuntimeLane {
                    broker_generation: Arc::new(()),
                    effect_policy_generation: "fixture".into(),
                    control_plane: ControlPlaneWorker::start(state),
                    stream_client: None,
                    stream_server: None,
                    stream_file: None,
                    config: Default::default(),
                    configuration_committed: true,
                },
            )
            .unwrap();
    }

    // Poll once to install the real handlers before publishing readiness.
    let signal = shutdown_signal();
    tokio::pin!(signal);
    assert!(matches!(futures_util::poll!(&mut signal), Poll::Pending));
    fs::write(directory.join("ready"), b"a009d5cf").unwrap();
    signal.await;
    router.shutdown().await;
    assert!(names
        .into_iter()
        .all(|name| router.lanes.get(name).is_none()));
    assert!(
        matches!(listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    fs::write(directory.join("shutdown-complete"), b"a009d5cf").unwrap();
}
