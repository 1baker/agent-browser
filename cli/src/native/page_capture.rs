#[allow(dead_code, unused_imports)]
pub(crate) mod action_commands {
    use crate::native::action_runtime::cancellation::cancellable;
    use crate::native::action_runtime::runtime::{
        is_stale_page_session_error, optional_command_string, recover_browser_command_channel,
        relaunch_and_restore_page, service_browser_id,
        validate_service_tab_handle_for_current_session,
        validate_service_tab_handle_route_for_current_session, DaemonState, FetchPausedRequest,
        HarEntry, MouseState, RouteEntry, RouteResponse, TrackedRequest,
        AUTH_LOGIN_PREFERRED_SELECTOR_WINDOW_MS, AUTH_LOGIN_SELECTOR_POLL_INTERVAL_MS,
        AUTH_LOGIN_WAIT_UNTIL,
    };
    use crate::native::observation_sanitizer::{
        isolated_world_unavailable_error, with_human_needed,
    };
    use crate::native::screenshot::{self, ScreenshotOptions};
    use crate::native::service_diagnostics::truncate_utf8;
    use crate::native::snapshot::{self, SnapshotOptions};
    use crate::native::state;
    use serde_json::{json, Map, Value};
    use std::env;
    use std::fs;
    pub(crate) async fn handle_screenshot(
        cmd: &Value,
        state: &mut DaemonState,
    ) -> Result<Value, String> {
        let cancellation = state.current_cancellation.clone();
        let annotate = cmd
            .get("annotate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if state.webdriver_backend.is_some() && state.browser.is_none() {
            if annotate {
                return Err(
                    "Annotated screenshots are not yet implemented on the WebDriver backend"
                        .to_string(),
                );
            }
            return Err(isolated_world_unavailable_error());
        }
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let format = cmd
            .get("format")
            .or_else(|| cmd.get("type"))
            .and_then(|v| v.as_str())
            .unwrap_or("png")
            .to_string();
        let options = ScreenshotOptions {
            selector: cmd
                .get("selector")
                .and_then(|v| v.as_str())
                .map(String::from),
            path: cmd.get("path").and_then(|v| v.as_str()).map(String::from),
            full_page: cmd
                .get("fullPage")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            format,
            quality: cmd
                .get("quality")
                .and_then(|v| v.as_i64())
                .map(|q| q as i32),
            annotate,
            include_sanitizer_detail: true,
            output_dir: cmd
                .get("screenshotDir")
                .and_then(|v| v.as_str())
                .map(String::from),
        };
        if annotate {
            state.ref_map.clear();
            let _ = cancellable(
                snapshot::take_snapshot(
                    &mgr.client,
                    &session_id,
                    &SnapshotOptions {
                        interactive: true,
                        ..SnapshotOptions::default()
                    },
                    &mut state.ref_map,
                    state.active_frame_id.as_deref(),
                    &state.iframe_sessions,
                ),
                cancellation.clone(),
            )
            .await?;
        }
        let result = match cancellable(
            screenshot::take_screenshot(
                &mgr.client,
                &session_id,
                &state.ref_map,
                &options,
                &state.iframe_sessions,
            ),
            cancellation.clone(),
        )
        .await
        {
            Ok(result) => result,
            Err(err)
                if !crate::native::actions::no_launch_requested(cmd)
                    && is_stale_page_session_error(&err) =>
            {
                let desired_url = state
                    .browser
                    .as_ref()
                    .and_then(|mgr| mgr.active_page_url().map(|s| s.to_string()));
                let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
                if recover_browser_command_channel(mgr, &err).await.is_err() {
                    // The session owner must authorize any replacement process.
                    if state.browser_session_manager_owned {
                        return Err("browser_session_managed_browser_unavailable".into());
                    }
                    relaunch_and_restore_page(state, desired_url).await?;
                }
                let mgr = state.browser.as_mut().ok_or("Browser not launched")?;
                let fresh_session_id = mgr.active_session_id()?.to_string();
                cancellable(
                    screenshot::take_screenshot(
                        &mgr.client,
                        &fresh_session_id,
                        &state.ref_map,
                        &options,
                        &state.iframe_sessions,
                    ),
                    cancellation,
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        let mut response = json!({ "path" : result.path });
        if !result.annotations.is_empty() {
            response["annotations"] = serde_json::to_value(&result.annotations)
                .map_err(|e| format!("Failed to serialize annotations: {}", e))?;
        }
        Ok(with_human_needed(response, result.human_needed))
    }

    /// Refuse page PDF exports until the Sanitizer can verify them.
    pub(crate) async fn handle_pdf(_cmd: &Value, _state: &DaemonState) -> Result<Value, String> {
        crate::native::observation_sanitizer::check_config()?;
        Err("sanitize_unsupported".to_owned())
    }
}
pub(crate) use action_commands::*;

#[cfg(test)]
mod tests {
    use super::handle_pdf;
    use crate::native::observation_sanitizer::isolated_test_home;
    use crate::native::{action_runtime::runtime::DaemonState, browser::BrowserManager};
    use futures_util::{SinkExt, StreamExt};
    use serde_json::{json, Value};
    use std::fs;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[tokio::test]
    async fn webdriver_screenshot_refuses_without_isolated_world() {
        use super::handle_screenshot;
        use crate::native::webdriver::{backend::WebDriverBackend, client::WebDriverClient};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::webdriver_screenshot_refuses_without_isolated_world"
            ),
            None,
        ) else {
            return;
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = DaemonState::new();
        state.browser = None;
        state.webdriver_backend = Some(WebDriverBackend::new(WebDriverClient::new_with_session(
            port,
            "fixture".into(),
        )));
        let path = home.join("webdriver.png");
        let command = json!({"path": path});
        let mut connections = 0;
        let fixture = async {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                connections += 1;
                let mut socket = BufReader::new(socket);
                let mut content_length = 0;
                loop {
                    let mut header = String::new();
                    assert_ne!(socket.read_line(&mut header).await.unwrap(), 0);
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(length) = header.strip_prefix("Content-Length: ") {
                        content_length = length.trim().parse().unwrap();
                    }
                }
                socket
                    .read_exact(&mut vec![0; content_length])
                    .await
                    .unwrap();
                let body = r#"{"value":"iVBORw0KGgo="}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        };
        let result = tokio::select! {
            result = handle_screenshot(&command, &mut state) => result,
            () = fixture => unreachable!("loopback fixture stopped"),
        };
        assert_eq!(
            result.unwrap_err(),
            "sanitize_failed:dom_redaction:isolated_world_unavailable"
        );
        assert_eq!(connections, 0);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn pdf_refuses_valid_sanitizer_override_before_printing() {
        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::pdf_refuses_valid_sanitizer_override_before_printing"
            ),
            Some(include_str!(
                "../../../crates/agent-browser-sanitizer/sanitizer.json"
            )),
        ) else {
            return;
        };
        assert_pdf_refused(&home, "sanitize_unsupported").await;
    }

    #[tokio::test]
    async fn sanitizer_redteam_pdf_refuses_shipped_defaults_before_printing() {
        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_redteam_pdf_refuses_shipped_defaults_before_printing"
            ),
            None,
        ) else {
            return;
        };
        assert_pdf_refused(&home, "sanitize_unsupported").await;
    }

    #[tokio::test]
    async fn pdf_reports_invalid_sanitizer_override_before_printing() {
        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::pdf_reports_invalid_sanitizer_override_before_printing"
            ),
            Some("{}"),
        ) else {
            return;
        };
        assert_pdf_refused(&home, "sanitize_failed").await;
    }

    #[tokio::test]
    async fn sanitizer_stats_pdf_guard_records_only_load_failure() {
        use crate::native::observation_sanitizer::sanitizer_stats;
        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_stats_pdf_guard_records_only_load_failure"
            ),
            None,
        ) else {
            return;
        };
        let state = DaemonState::new();
        let before = sanitizer_stats();
        assert_eq!(
            handle_pdf(&Value::Null, &state).await.unwrap_err(),
            "sanitize_unsupported"
        );
        assert_eq!(sanitizer_stats(), before);
        fs::write(home.join("sanitizer.json"), "{}").unwrap();
        assert_eq!(
            handle_pdf(&Value::Null, &state).await.unwrap_err(),
            "sanitize_failed"
        );
        let after = sanitizer_stats();
        assert_eq!(after["counts"], before["counts"]);
        assert_eq!(after["refusals"].as_array().unwrap().len(), 1);
        assert_eq!(after["refusals"][0]["reason"], "load_failed");
    }

    #[tokio::test]
    async fn observation_commands_report_human_handoff() {
        use crate::native::{
            action_runtime::runtime::handle_snapshot, interaction::handle_gettext,
        };
        use base64::Engine;

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::observation_commands_report_human_handoff"
            ),
            None,
        ) else {
            return;
        };
        let pixels = include_bytes!("test_fixtures/sanitizer/blank.png");
        let image = base64::engine::general_purpose::STANDARD.encode(pixels);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let fixture_mode = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let peer_mode = fixture_mode.clone();
        use std::sync::atomic::Ordering::Relaxed;
        let (record_world, mut handoff_worlds) = tokio::sync::mpsc::unbounded_channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                let expression = command["params"]["expression"].as_str().unwrap_or("");
                let mode = peer_mode.load(Relaxed);
                let human_needed = mode != 1;
                let result = match method {
                    "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "fixture"}}}),
                    "Page.createIsolatedWorld" => {
                        let name = command["params"]["worldName"].as_str().unwrap();
                        if name.starts_with("agent-browser-human-handoff") {
                            record_world.send(name.to_owned()).unwrap();
                            if mode == 4 {
                                socket
                                    .send(Message::Text(
                                        json!({
                                            "id": command["id"],
                                            "error": {"code": -32000, "message": "handoff world unavailable"}
                                        })
                                        .to_string(),
                                    ))
                                    .await
                                    .unwrap();
                                continue;
                            }
                        }
                        json!({"executionContextId": 37})
                    }
                    "Page.captureScreenshot" => json!({"data": image}),
                    "Accessibility.getFullAXTree" if mode == 2 => json!({"nodes": []}),
                    "Accessibility.getFullAXTree" => json!({"nodes": [{
                        "nodeId": "fixture",
                        "ignored": false,
                        "role": {"type": "role", "value": "button"},
                        "name": {"type": "computedString", "value": "[publication site]"}
                    }]}),
                    "Runtime.callFunctionOn" => json!({"result": {
                        "type": "string", "value": "[publication site]"
                    }}),
                    "Runtime.evaluate" if expression.ends_with(")(null)") => {
                        assert_ne!(mode, 2, "empty snapshot must skip the check");
                        assert_eq!(command["params"]["contextId"], 37);
                        if mode == 3 {
                            json!({
                                "result": {"type": "undefined"},
                                "exceptionDetails": {"text": "handoff check failed"}
                            })
                        } else {
                            json!({"result": {"type": "object", "value": {
                                "human_needed": human_needed
                            }}})
                        }
                    }
                    "Runtime.evaluate" if expression.contains("const changes") => {
                        json!({"result": {"type": "object", "value": {
                            "ok": true, "expected": [], "originals": [], "text": "[publication site]",
                            "human_needed": human_needed
                        }}})
                    }
                    "Runtime.evaluate" if expression.contains("const restore =") => {
                        json!({"result": {"type": "boolean", "value": true}})
                    }
                    "Runtime.evaluate" if expression == "location.href" => {
                        json!({"result": {"type": "string", "value": "https://publication.example/"}})
                    }
                    "Runtime.evaluate" => {
                        json!({"result": {"type": "object", "objectId": "fixture"}})
                    }
                    _ => json!({}),
                };
                socket
                    .send(Message::Text(
                        json!({"id": command["id"], "result": result}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
        });

        let mut state = DaemonState::new();
        state.browser = Some(BrowserManager::connect_cdp_direct(&endpoint).await.unwrap());
        let path = home.join("fixture.png");
        let screenshot = super::handle_screenshot(&json!({"path": path}), &mut state)
            .await
            .unwrap();
        let text = handle_gettext(&json!({"selector": "p"}), &mut state)
            .await
            .unwrap();
        let snapshot = handle_snapshot(&json!({}), &mut state).await.unwrap();
        for data in [&screenshot, &text, &snapshot] {
            assert_eq!(data["human_needed"], true);
            assert_eq!(data["human_needed_reason"], "challenge");
        }
        assert_eq!(screenshot["path"], json!(path));
        assert_eq!(fs::read(&path).unwrap().as_slice(), pixels);
        assert_eq!(text["text"], "[publication site]");
        assert!(snapshot["snapshot"]
            .as_str()
            .unwrap()
            .contains("[publication site]"));

        fixture_mode.store(1, Relaxed);
        let clean = super::handle_screenshot(&json!({"path": path}), &mut state)
            .await
            .unwrap();
        assert_eq!(clean["human_needed"], false);
        assert_eq!(clean["human_needed_reason"], Value::Null);
        assert_eq!(fs::read(&path).unwrap().as_slice(), pixels);

        let clean_text = handle_gettext(&json!({"selector": "p"}), &mut state)
            .await
            .unwrap();
        assert_eq!(clean_text["human_needed"], false, "clean get text");
        assert_eq!(clean_text["human_needed_reason"], Value::Null);

        let clean_snapshot = handle_snapshot(&json!({}), &mut state).await.unwrap();
        assert!(clean_snapshot["snapshot"]
            .as_str()
            .unwrap()
            .contains("[publication site]"));
        assert_eq!(clean_snapshot["human_needed"], false, "clean snapshot");
        assert_eq!(clean_snapshot["human_needed_reason"], Value::Null);

        fixture_mode.store(2, Relaxed);
        let empty = handle_snapshot(&json!({}), &mut state).await.unwrap();
        assert_eq!(empty["snapshot"], "(empty page)");
        assert_eq!(empty["human_needed"], false);
        assert_eq!(empty["human_needed_reason"], Value::Null);

        fixture_mode.store(3, Relaxed);
        let unavailable_text = handle_gettext(&json!({"selector": "p"}), &mut state)
            .await
            .unwrap();
        assert_eq!(unavailable_text["text"], "[publication site]");
        assert_eq!(
            unavailable_text.get("human_needed"),
            Some(&Value::Null),
            "check error must not read as false"
        );
        assert_eq!(unavailable_text["human_needed_reason"], "check_unavailable");

        let unavailable_snapshot = handle_snapshot(&json!({}), &mut state).await.unwrap();
        assert!(unavailable_snapshot["snapshot"]
            .as_str()
            .unwrap()
            .contains("[publication site]"));
        assert_eq!(unavailable_snapshot.get("human_needed"), Some(&Value::Null));
        assert_eq!(
            unavailable_snapshot["human_needed_reason"],
            "check_unavailable"
        );

        fixture_mode.store(4, Relaxed);
        let unavailable_world = handle_gettext(&json!({"selector": "p"}), &mut state)
            .await
            .unwrap();
        assert_eq!(unavailable_world["text"], "[publication site]");
        assert_eq!(unavailable_world.get("human_needed"), Some(&Value::Null));
        assert_eq!(
            unavailable_world["human_needed_reason"],
            "check_unavailable"
        );
        peer.abort();

        let mut names = Vec::new();
        while let Ok(name) = handoff_worlds.try_recv() {
            names.push(name);
        }
        assert!(
            names.len() >= 2,
            "expected repeated handoff checks: {names:?}"
        );
        assert!(
            names
                .iter()
                .all(|name| name.starts_with("agent-browser-human-handoff-")),
            "unexpected handoff world names: {names:?}"
        );
        let distinct: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(
            distinct.len(),
            names.len(),
            "repeated handoff world names: {names:?}"
        );
    }

    async fn assert_pdf_refused(home: &std::path::Path, expected_error: &str) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let (record, mut methods) = tokio::sync::mpsc::unbounded_channel();
        let peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = socket.next().await {
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                record.send(method.to_owned()).unwrap();
                let result = match method {
                    "Page.printToPDF" => json!({"data": "JVBERi0xLjQK"}),
                    _ => json!({}),
                };
                socket
                    .send(Message::Text(
                        json!({"id": command["id"], "result": result}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
        });

        let mut state = DaemonState::new();
        state.browser = Some(BrowserManager::connect_cdp_direct(&endpoint).await.unwrap());
        let output = home.join("page.pdf");
        let result = handle_pdf(&json!({"action": "pdf", "path": output}), &state).await;
        let wrote_pdf = output.exists();
        peer.abort();
        let mut sent_print = false;
        while let Ok(method) = methods.try_recv() {
            sent_print |= method == "Page.printToPDF";
        }

        assert_eq!(
            (result, sent_print, wrote_pdf),
            (Err(expected_error.to_owned()), false, false),
        );
    }
}
