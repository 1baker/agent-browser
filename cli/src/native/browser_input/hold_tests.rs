use crate::native::{
    action_runtime::DaemonState, actions::execute_command, browser::BrowserManager,
    cancellation::CancellationToken,
};
use agent_browser_cdp::client::CdpClient;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_tungstenite::tungstenite::Message;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Timed,
    Missing,
    PressError,
    PressTimeout,
    Cancelled,
    Navigation,
    RendererError,
    Dropped,
}

async fn run_hold(scenario: Scenario) -> (Result<Value, String>, Vec<(Value, Instant)>) {
    // The native dispatcher reads the process-wide policy and authority root.
    // Other fixtures redirect those paths behind the same environment guard.
    let _env = crate::test_utils::EnvGuard::new(&[]);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, mut observed) = mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let server_cancellation = cancellation.clone();
    let press_seen = std::sync::Arc::new(tokio::sync::Notify::new());
    let server_press_seen = press_seen.clone();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(message)) = socket.next().await {
            let request: Value = serde_json::from_str(message.to_text().unwrap()).unwrap();
            let id = &request["id"];
            let kind = &request["params"]["type"];
            let reply = if request["method"] == "Browser.getVersion" {
                json!({"id": id, "result": {}})
            } else if request["method"] == "Runtime.evaluate" {
                assert!(matches!(scenario, Scenario::Missing | Scenario::Timed));
                let value = if scenario == Scenario::Missing {
                    Value::Null
                } else {
                    json!({"x": 25, "y": 40})
                };
                json!({"id": id, "result": {"result": {"type": "object", "value": value}}})
            } else {
                assert_eq!(request["method"], "Input.dispatchMouseEvent");
                assert_eq!(request["sessionId"], "synthetic-page");
                sent.send((request["params"].clone(), Instant::now()))
                    .unwrap();
                if kind == "mousePressed" && scenario == Scenario::PressTimeout {
                    continue;
                }
                if kind == "mousePressed" && scenario == Scenario::PressError {
                    json!({"id": id, "error": {"code": -32000, "message": "injected error"}})
                } else {
                    json!({"id": id, "result": {}})
                }
            };
            socket.send(Message::Text(reply.to_string())).await.unwrap();

            if kind == "mousePressed" {
                server_press_seen.notify_one();
                let event = match scenario {
                    Scenario::Navigation => Some(json!({
                        "method": "Page.frameNavigated", "sessionId": "synthetic-page",
                        "params": {"frame": {"id": "main"}}
                    })),
                    Scenario::RendererError => Some(json!({
                        "method": "Inspector.targetCrashed", "sessionId": "synthetic-page",
                        "params": {}
                    })),
                    Scenario::Cancelled => {
                        server_cancellation.cancel();
                        None
                    }
                    _ => None,
                };
                if let Some(event) = event {
                    socket.send(Message::Text(event.to_string())).await.unwrap();
                }
            }
        }
    });

    let client = Arc::new(
        CdpClient::connect(&format!("ws://{address}"))
            .await
            .unwrap(),
    );
    let mut state = DaemonState::new();
    // A fake-peer failure must never fall back to a local browser launch.
    state.browser_session_manager_owned = true;
    state.browser = Some(BrowserManager::recording_fixture(client));
    state.current_cancellation = Some(cancellation);
    let target = match scenario {
        Scenario::Missing => {
            state.mouse_state.buttons = 1;
            "#missing"
        }
        Scenario::Timed => "#charge",
        _ => "25,40",
    };
    let args = ["hold", target, "--ms", "1500"].map(str::to_string);
    let command = crate::commands::parse_command(&args, &crate::flags::parse_flags(&[])).unwrap();
    let response = if scenario == Scenario::Dropped {
        tokio::select! {
            _ = press_seen.notified() => json!({"error": "hold future dropped"}),
            result = execute_command(&command, &mut state) => result,
        }
    } else {
        execute_command(&command, &mut state).await
    };
    assert_eq!(
        state.mouse_state.buttons,
        i32::from(scenario == Scenario::Missing),
        "{response}"
    );
    let result = if response["success"] == true {
        Ok(response["data"].clone())
    } else {
        Err(response["error"].as_str().unwrap_or_default().to_owned())
    };
    let mut events = Vec::new();
    if scenario == Scenario::Dropped {
        for _ in 0..3 {
            events.push(
                tokio::time::timeout(Duration::from_secs(2), observed.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
    }
    while let Ok(event) = observed.try_recv() {
        events.push(event);
    }
    server.abort();
    (result, events)
}

fn assert_press_and_release(events: &[(Value, Instant)]) {
    assert_eq!(events.len(), 3, "mouse events: {events:?}");
    for ((params, _), (kind, buttons)) in
        events
            .iter()
            .zip([("mouseMoved", 0), ("mousePressed", 1), ("mouseReleased", 0)])
    {
        assert_eq!(params["type"], kind);
        assert_eq!(params["buttons"], buttons);
        assert_eq!(params["x"], 25.0);
        assert_eq!(params["y"], 40.0);
    }
}

#[tokio::test]
async fn hold_fake_cdp_waits_between_press_and_release() {
    let (result, events) = run_hold(Scenario::Timed).await;
    let result = result.unwrap();
    assert_press_and_release(&events);
    let observed_ms = (events[2].1 - events[1].1).as_millis();
    // The peer observes and acknowledges the press before the hold timer
    // starts. Scheduler delay can increase the interval on a loaded runner.
    assert!(
        observed_ms >= 1500,
        "release arrived after {observed_ms} ms"
    );
    let held_ms = result["held_ms"].as_u64().unwrap();
    assert!(held_ms >= 1500, "reported hold was {held_ms} ms");
    assert_eq!(
        result["released_at_ms"].as_u64().unwrap() - result["pressed_at_ms"].as_u64().unwrap(),
        held_ms
    );
}

#[tokio::test]
async fn hold_fake_cdp_missing_selector_sends_no_mouse_events() {
    let (result, events) = run_hold(Scenario::Missing).await;
    let error = result.unwrap_err();
    assert!(error.contains("Element not found"), "{error}");
    assert!(events.is_empty(), "unexpected mouse events: {events:?}");
}

#[tokio::test]
async fn hold_fake_cdp_releases_on_press_error() {
    let (result, events) = run_hold(Scenario::PressError).await;
    let error = result.unwrap_err();
    assert!(error.contains("injected error"), "{error}");
    assert_press_and_release(&events);
}

#[tokio::test]
async fn hold_fake_cdp_releases_on_press_timeout() {
    let (result, events) = run_hold(Scenario::PressTimeout).await;
    let error = result.unwrap_err();
    assert!(error.to_ascii_lowercase().contains("timed out"), "{error}");
    assert_press_and_release(&events);
}

#[tokio::test]
async fn hold_fake_cdp_releases_on_cancellation() {
    let (result, events) = run_hold(Scenario::Cancelled).await;
    let error = result.unwrap_err();
    assert!(error.contains("cancelled"), "{error}");
    assert_press_and_release(&events);
}

#[tokio::test]
async fn hold_fake_cdp_releases_on_navigation() {
    let (result, events) = run_hold(Scenario::Navigation).await;
    let error = result.unwrap_err();
    assert!(error.contains("navigated"), "{error}");
    assert_press_and_release(&events);
}

#[tokio::test]
async fn hold_fake_cdp_releases_on_mid_hold_renderer_error() {
    let (result, events) = run_hold(Scenario::RendererError).await;
    let error = result.unwrap_err();
    assert!(
        error.contains("CDP target interrupted") || error.contains("crash"),
        "{error}"
    );
    assert_press_and_release(&events);
}

#[tokio::test]
async fn hold_fake_cdp_releases_when_outer_future_is_dropped() {
    let (result, events) = run_hold(Scenario::Dropped).await;
    assert_eq!(result.unwrap_err(), "hold future dropped");
    assert_press_and_release(&events);
}
