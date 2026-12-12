#[allow(dead_code, unused_imports)]
pub(crate) mod action_commands {
    use crate::native::action_runtime::cancellation::{cancellable, cancellation_error};
    use crate::native::action_runtime::runtime::{
        is_stale_page_session_error, optional_command_string, recover_browser_command_channel,
        relaunch_and_restore_page, service_browser_id,
        validate_service_tab_handle_for_current_session,
        validate_service_tab_handle_route_for_current_session, DaemonState, FetchPausedRequest,
        HarEntry, MouseState, RouteEntry, RouteResponse, TrackedRequest,
        AUTH_LOGIN_PREFERRED_SELECTOR_WINDOW_MS, AUTH_LOGIN_SELECTOR_POLL_INTERVAL_MS,
        AUTH_LOGIN_WAIT_UNTIL,
    };
    use crate::native::cancellation::CancellationToken;
    use crate::native::element::resolve_element_center;
    use crate::native::interaction;
    use crate::native::service_diagnostics::truncate_utf8;
    use crate::native::state;
    use agent_browser_cdp::client::CdpClient;
    use agent_browser_cdp::types::{
        AttachToTargetParams, AttachToTargetResult, CdpEvent, CreateTargetResult,
        DispatchMouseEventParams, ExceptionThrownEvent, JavascriptDialogOpeningEvent,
        TargetCreatedEvent, TargetDestroyedEvent, TargetInfoChangedEvent,
    };
    use serde_json::{json, Map, Value};
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    pub(crate) async fn handle_mouse(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let event_type = cmd
            .get("eventType")
            .and_then(|v| v.as_str())
            .unwrap_or("mouseMoved");
        let x = cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("none");
        let click_count = cmd.get("clickCount").and_then(|v| v.as_i64()).unwrap_or(0);
        mgr.client
            .send_command(
                "Input.dispatchMouseEvent",
                Some(json!(
                    { "type" : event_type, "x" : x, "y" : y, "button" : button,
                    "clickCount" : click_count, }
                )),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "dispatched" : event_type }))
    }
    pub(crate) async fn handle_keyboard(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        match cmd.get("subaction").and_then(|v| v.as_str()) {
            Some("type") => {
                let text = cmd
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing 'text' parameter")?;
                interaction::type_text_into_active_context(&mgr.client, &session_id, text, None)
                    .await?;
                return Ok(json!({ "typed" : text }));
            }
            Some("insertText") => {
                let text = cmd
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing 'text' parameter")?;
                mgr.client
                    .send_command(
                        "Input.insertText",
                        Some(json!({ "text" : text })),
                        Some(&session_id),
                    )
                    .await?;
                return Ok(json!({ "inserted" : true }));
            }
            _ => {}
        }
        let event_type = cmd
            .get("eventType")
            .and_then(|v| v.as_str())
            .unwrap_or("keyDown");
        let key = cmd.get("key").and_then(|v| v.as_str());
        let code = cmd.get("code").and_then(|v| v.as_str());
        let text = cmd.get("text").and_then(|v| v.as_str());
        let mut params = json!({ "type" : event_type });
        if let Some(k) = key {
            params["key"] = Value::String(k.to_string());
        }
        if let Some(c) = code {
            params["code"] = Value::String(c.to_string());
        }
        if let Some(t) = text {
            params["text"] = Value::String(t.to_string());
        }
        mgr.client
            .send_command("Input.dispatchKeyEvent", Some(params), Some(&session_id))
            .await?;
        Ok(json!({ "dispatched" : event_type }))
    }
    pub(crate) async fn handle_wheel(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let x = cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let delta_x = cmd.get("deltaX").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let delta_y = cmd.get("deltaY").and_then(|v| v.as_f64()).unwrap_or(0.0);
        mgr.client
            .send_command(
                "Input.dispatchMouseEvent",
                Some(json!(
                    { "type" : "mouseWheel", "x" : x, "y" : y, "deltaX" : delta_x,
                    "deltaY" : delta_y, }
                )),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "scrolled" : true, "deltaX" : delta_x, "deltaY" : delta_y }))
    }
    pub(crate) fn mouse_button_mask(button: &str) -> i32 {
        match button {
            "left" => 1,
            "right" => 2,
            "middle" => 4,
            "back" => 8,
            "forward" => 16,
            _ => 0,
        }
    }
    pub(crate) fn primary_button_from_mask(buttons: i32) -> &'static str {
        if buttons & 1 != 0 {
            "left"
        } else if buttons & 2 != 0 {
            "right"
        } else if buttons & 4 != 0 {
            "middle"
        } else if buttons & 8 != 0 {
            "back"
        } else if buttons & 16 != 0 {
            "forward"
        } else {
            "none"
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn build_mouse_event_params(
        mouse_state: &mut MouseState,
        event_type: &str,
        x: Option<f64>,
        y: Option<f64>,
        button: Option<&str>,
        buttons: Option<i32>,
        click_count: Option<i32>,
        delta_x: Option<f64>,
        delta_y: Option<f64>,
        modifiers: Option<i32>,
    ) -> DispatchMouseEventParams {
        let x = x.unwrap_or(mouse_state.x);
        let y = y.unwrap_or(mouse_state.y);
        mouse_state.x = x;
        mouse_state.y = y;
        let mut next_buttons = buttons.unwrap_or(mouse_state.buttons);
        if buttons.is_none() {
            match event_type {
                "mousePressed" => {
                    next_buttons |= mouse_button_mask(button.unwrap_or("left"));
                }
                "mouseReleased" => {
                    next_buttons &= !mouse_button_mask(button.unwrap_or("left"));
                }
                _ => {}
            }
        }
        mouse_state.buttons = next_buttons;
        DispatchMouseEventParams {
            event_type: event_type.to_string(),
            x,
            y,
            button: Some(
                button
                    .unwrap_or(primary_button_from_mask(next_buttons))
                    .to_string(),
            ),
            buttons: Some(next_buttons),
            click_count,
            delta_x,
            delta_y,
            modifiers,
        }
    }
    pub(crate) async fn handle_input_mouse(
        cmd: &Value,
        state: &mut DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let event_type = cmd
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("mouseMoved");
        let params = build_mouse_event_params(
            &mut state.mouse_state,
            event_type,
            cmd.get("x").and_then(|v| v.as_f64()),
            cmd.get("y").and_then(|v| v.as_f64()),
            cmd.get("button").and_then(|v| v.as_str()),
            cmd.get("buttons")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            cmd.get("clickCount")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
            cmd.get("deltaX").and_then(|v| v.as_f64()),
            cmd.get("deltaY").and_then(|v| v.as_f64()),
            cmd.get("modifiers")
                .and_then(|v| v.as_i64())
                .map(|v| v as i32),
        );
        mgr.client
            .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
            .await?;
        Ok(json!({ "dispatched" : event_type }))
    }
    pub(crate) async fn handle_input_keyboard(
        cmd: &Value,
        state: &DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let event_type = cmd
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("keyDown");
        let mut params = json!({ "type" : event_type });
        for key in &["key", "code", "text"] {
            if let Some(v) = cmd.get(*key) {
                params[*key] = v.clone();
            }
        }
        mgr.client
            .send_command("Input.dispatchKeyEvent", Some(params), Some(&session_id))
            .await?;
        Ok(json!({ "dispatched" : event_type }))
    }
    pub(crate) async fn handle_input_touch(
        cmd: &Value,
        state: &DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let event_type = cmd
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("touchStart");
        mgr.client
            .send_command(
                "Input.dispatchTouchEvent",
                Some(json!(
                    { "type" : event_type, "touchPoints" : cmd.get("touchPoints")
                    .unwrap_or(& json!([])), }
                )),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "dispatched" : event_type }))
    }
    pub(crate) async fn handle_keydown(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let key = cmd
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'key' parameter")?;
        mgr.client
            .send_command(
                "Input.dispatchKeyEvent",
                Some(json!({ "type" : "keyDown", "key" : key })),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "keydown" : key }))
    }
    pub(crate) async fn handle_keyup(cmd: &Value, state: &DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let key = cmd
            .get("key")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'key' parameter")?;
        mgr.client
            .send_command(
                "Input.dispatchKeyEvent",
                Some(json!({ "type" : "keyUp", "key" : key })),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "keyup" : key }))
    }
    pub(crate) async fn handle_inserttext(
        cmd: &Value,
        state: &DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let text = cmd
            .get("text")
            .and_then(|v| v.as_str())
            .ok_or("Missing 'text' parameter")?;
        mgr.client
            .send_command(
                "Input.insertText",
                Some(json!({ "text" : text })),
                Some(&session_id),
            )
            .await?;
        Ok(json!({ "inserted" : true }))
    }
    const HOLD_INPUT_TIMEOUT: Duration = Duration::from_secs(2);

    pub(crate) async fn handle_hold(cmd: &Value, state: &mut DaemonState) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?;
        let result = hold_on_session(cmd, state, &mgr.client, session_id).await;
        let (mouse, result) = result?;
        state.mouse_state = mouse;
        result
    }

    /// Resolve the target before emitting input. After press is attempted, every
    /// outcome passes through release on the same CDP target and coordinates.
    async fn hold_on_session(
        cmd: &Value,
        state: &DaemonState,
        client: &Arc<CdpClient>,
        session: &str,
    ) -> Result<(MouseState, Result<Value, String>), String> {
        let ms = cmd["ms"]
            .as_u64()
            .filter(|ms| (100..=10_000).contains(ms))
            .ok_or("--ms must be an integer from 100 to 10000")?;
        if cmd.get("button").is_some_and(|button| button != "left") {
            return Err("hold supports only the left button".into());
        }
        let cancellation = state.current_cancellation.clone();
        let (x, y, session) = if let Some(selector) = cmd["selector"].as_str() {
            cancellable(
                resolve_element_center(
                    client,
                    session,
                    &state.ref_map,
                    selector,
                    &state.iframe_sessions,
                ),
                cancellation.clone(),
            )
            .await?
        } else {
            let x = cmd["x"].as_f64().ok_or("Missing hold target")?;
            let y = cmd["y"].as_f64().ok_or("Missing hold target")?;
            (x, y, session.to_string())
        };
        if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
            return Err("Hold target must have finite, non-negative coordinates".into());
        }
        let mut mouse = state.mouse_state;
        if mouse.buttons & mouse_button_mask("left") != 0 {
            return Err("Left button is already pressed".into());
        }

        let movement = build_mouse_event_params(
            &mut mouse,
            "mouseMoved",
            Some(x),
            Some(y),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        cancellable(
            dispatch_hold_mouse(client, &session, movement),
            cancellation.clone(),
        )
        .await?;
        if cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(cancellation_error());
        }

        let mut events = client.subscribe();
        let pressed_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?
            .as_millis();
        let press_started = tokio::time::Instant::now();
        let press = build_mouse_event_params(
            &mut mouse,
            "mousePressed",
            None,
            None,
            Some("left"),
            None,
            Some(1),
            None,
            None,
            None,
        );
        let mut release_mouse = mouse;
        let release = build_mouse_event_params(
            &mut release_mouse,
            "mouseReleased",
            None,
            None,
            Some("left"),
            None,
            Some(1),
            None,
            None,
            None,
        );
        let mut release_guard = HoldRelease {
            client,
            session: &session,
            pending: None,
        };
        let hold_result = cancellable(
            async {
                tokio::select! {
                    biased;
                    result = hold_interrupted(&mut events, &session) => result,
                    result = async {
                        release_guard.pending = Some(release);
                        dispatch_hold_mouse(client, &session, press).await?;
                        tokio::time::sleep(Duration::from_millis(ms)).await;
                        Ok(())
                    } => result,
                }
            },
            cancellation,
        )
        .await;

        let held_ms = press_started.elapsed().as_millis();
        let Some(release) = release_guard.start() else {
            return Ok((release_mouse, hold_result.map(|()| Value::Null)));
        };
        let release_result = release
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result);
        let mut mouse = release_mouse;
        let result = match (hold_result, release_result) {
            (Ok(()), Ok(())) => Ok(json!({
                "pressed_at_ms": pressed_at_ms,
                "released_at_ms": pressed_at_ms + held_ms,
                "held_ms": held_ms,
            })),
            (Err(error), Ok(())) => Err(error),
            (held, Err(error)) => {
                // Retain the outstanding button state when CDP did not confirm release.
                mouse.buttons |= mouse_button_mask("left");
                let cleanup = format!("Hold release could not be confirmed: {error}");
                Err(match held {
                    Ok(()) => cleanup,
                    Err(error) => format!("{error}; {cleanup}"),
                })
            }
        };
        Ok((mouse, result))
    }

    /// Keep release alive if an enclosing command future is dropped. The
    /// normal hold path awaits the same release task before replying.
    struct HoldRelease<'a> {
        client: &'a Arc<CdpClient>,
        session: &'a str,
        pending: Option<DispatchMouseEventParams>,
    }

    impl HoldRelease<'_> {
        fn start(&mut self) -> Option<tokio::task::JoinHandle<Result<(), String>>> {
            let params = self.pending.take()?;
            let client = self.client.clone();
            let session = self.session.to_string();
            Some(tokio::spawn(async move {
                dispatch_hold_mouse(&client, &session, params).await
            }))
        }
    }

    impl Drop for HoldRelease<'_> {
        fn drop(&mut self) {
            // A dropped Tokio JoinHandle detaches the release task.
            drop(self.start());
        }
    }

    async fn dispatch_hold_mouse(
        client: &CdpClient,
        session: &str,
        params: DispatchMouseEventParams,
    ) -> Result<(), String> {
        let send = client.send_command_with_timeout(
            "Input.dispatchMouseEvent",
            Some(serde_json::to_value(params).map_err(|error| error.to_string())?),
            Some(session),
            HOLD_INPUT_TIMEOUT,
        );
        tokio::time::timeout(HOLD_INPUT_TIMEOUT, send)
            .await
            .map_err(|_| "Timed out dispatching hold mouse event".to_string())?
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    async fn hold_interrupted(
        events: &mut tokio::sync::broadcast::Receiver<CdpEvent>,
        session: &str,
    ) -> Result<(), String> {
        loop {
            let event = events
                .recv()
                .await
                .map_err(|error| format!("Hold event stream: {error}"))?;
            if event.session_id.as_deref() == Some(session) {
                match event.method.as_str() {
                    "Page.frameNavigated" if event.params.pointer("/frame/parentId").is_none() => {
                        return Err("Page navigated during hold".into());
                    }
                    "Page.navigatedWithinDocument" => {
                        return Err("Page navigated during hold".into())
                    }
                    "Inspector.targetCrashed" | "Inspector.detached" => {
                        return Err("CDP target interrupted during hold".into());
                    }
                    _ => {}
                }
            }
            if event.method == "Target.detachedFromTarget" && event.params["sessionId"] == session {
                return Err("CDP target detached during hold".into());
            }
        }
    }

    pub(crate) async fn handle_mousemove(
        cmd: &Value,
        state: &mut DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let x = cmd.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let y = cmd.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let params = build_mouse_event_params(
            &mut state.mouse_state,
            "mouseMoved",
            Some(x),
            Some(y),
            None,
            None,
            None,
            None,
            None,
            None,
        );
        mgr.client
            .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
            .await?;
        Ok(json!({ "moved" : true }))
    }
    pub(crate) async fn handle_mousedown(
        cmd: &Value,
        state: &mut DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
        let params = build_mouse_event_params(
            &mut state.mouse_state,
            "mousePressed",
            None,
            None,
            Some(button),
            None,
            Some(1),
            None,
            None,
            None,
        );
        mgr.client
            .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
            .await?;
        Ok(json!({ "pressed" : true }))
    }
    pub(crate) async fn handle_mouseup(
        cmd: &Value,
        state: &mut DaemonState,
    ) -> Result<Value, String> {
        let mgr = state.browser.as_ref().ok_or("Browser not launched")?;
        let session_id = mgr.active_session_id()?.to_string();
        let button = cmd.get("button").and_then(|v| v.as_str()).unwrap_or("left");
        let params = build_mouse_event_params(
            &mut state.mouse_state,
            "mouseReleased",
            None,
            None,
            Some(button),
            None,
            Some(1),
            None,
            None,
            None,
        );
        mgr.client
            .send_command_typed::<_, Value>("Input.dispatchMouseEvent", &params, Some(&session_id))
            .await?;
        Ok(json!({ "released" : true }))
    }
}
pub(crate) use action_commands::*;
#[cfg(test)]
mod action_tests;
#[cfg(test)]
mod hold_tests;
