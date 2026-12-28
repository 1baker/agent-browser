//! Owner-side admission and dispatch for restricted MCP commands.
use super::*;
use agent_browser_service_model::{
    BrowserProfileKind, BrowserSessionEffects, ManagedBrowserInstance, ManagedBrowserSession,
    ManagedBrowserTab, OpenBrowserSession, SessionEndReason,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::mcp::restricted::{check_address, rule_source, validate_arguments};

const NOT_OWNED: &str = "restricted_task_not_owned";

impl<P: BrowserSessionPersistence, E: BrowserSessionEffects + ManagedBrowserCommandEffects>
    BrowserSessionHost<P, E>
{
    pub(super) fn restricted_command(
        &mut self,
        command: &Value,
        now: u64,
    ) -> Result<Value, String> {
        let instance = required_string(command, "instance")?;
        if uuid::Uuid::parse_str(instance).is_err() {
            return Err(NOT_OWNED.into());
        }
        let tool = required_string(command, "tool")?;
        if tool == "cleanup" {
            let tasks: Vec<_> = self
                .state
                .sessions
                .values()
                .filter(|task| task.restricted_instance.as_deref() == Some(instance))
                .map(|task| task.id.clone())
                .collect();
            let mut failed = false;
            for task in tasks {
                failed |= self.restricted_close(&task, instance, now).is_err();
            }
            return if failed {
                Err("restricted_cleanup_failed".into())
            } else {
                Ok(json!({}))
            };
        }
        let args = &command["arguments"];
        validate_arguments(tool, args)?;
        if tool == "browser_close" {
            return self.restricted_close(required_string(args, "taskId")?, instance, now);
        }
        let origins: Vec<String> = serde_json::from_value(command["allowedOrigins"].clone())
            .map_err(|_| "restricted_address_unavailable")?;
        if tool == "browser_open" {
            if command["requireHeadless"] != true {
                return Err("restricted_headless_unavailable".into());
            }
            require_managed_runtime_admission("launch", command)?;
            let url = required_string(args, "url")?;
            check_address(url, &origins)?;
            if command["sanitizerRules"] != rule_source()? {
                return Err("restricted_sanitizer_rules_changed".into());
            }
            return self.restricted_open(instance, args, &origins, now);
        }
        let task_id = required_string(args, "taskId")?;
        let (task, browser) = self.restricted_target(task_id, instance)?;
        if command["sanitizerRules"] != rule_source()? {
            return Err("restricted_sanitizer_rules_changed".into());
        }
        let result = match tool {
            "browser_navigate" => {
                let url = required_string(args, "url")?;
                check_address(url, &origins)?;
                self.navigate(task_id, url, now)?;
                self.restricted_current_page(task_id, &browser, &origins)
            }
            "browser_tab" => self.restricted_tab(command, &task, &browser, &origins, now),
            _ => self.restricted_page_action(tool, args, &task, &browser, &origins, now),
        }?;
        if command["sanitizerRules"] != rule_source()? {
            return Err("restricted_sanitizer_rules_changed".into());
        }
        Ok(result)
    }

    fn restricted_target(
        &mut self,
        id: &str,
        instance: &str,
    ) -> Result<(ManagedBrowserSession, ManagedBrowserInstance), String> {
        let task = self
            .state
            .sessions
            .get(id)
            .filter(|task| task.restricted_instance.as_deref() == Some(instance))
            .ok_or(NOT_OWNED)?
            .clone();
        let browser = self
            .state
            .browsers
            .get(&task.browser_id)
            .filter(|browser| {
                browser.desktop.is_none()
                    && browser.profile_id == task.profile_id
                    && !self.state.shared_browser_ids.contains(&browser.id)
                    && browser.active_session_ids.as_slice() == [task.id.as_str()]
            })
            .ok_or(NOT_OWNED)?
            .clone();
        if self
            .state
            .disposable_profiles
            .get(&task.profile_id)
            .is_none_or(|allocation| allocation.profile.kind != BrowserProfileKind::Disposable)
            || !self.effects.restricted_browser_is_headless(&browser)
        {
            return Err(NOT_OWNED.into());
        }
        Ok((task, browser))
    }

    fn restricted_open(
        &mut self,
        instance: &str,
        args: &Value,
        origins: &[String],
        now: u64,
    ) -> Result<Value, String> {
        let key = required_string(args, "taskKey")?;
        let name = format!(
            "restricted-{:x}",
            Sha256::digest(format!("{instance}\0{key}"))
        );
        let prior = self
            .state
            .sessions
            .values()
            .find(|task| task.name == name && task.restricted_instance.as_deref() == Some(instance))
            .map(|task| task.id.clone());
        if let Some(task_id) = prior {
            let (_, browser) = self.restricted_target(&task_id, instance)?;
            return self.restricted_current_page(&task_id, &browser, origins);
        }

        let result = self.manager()?.open_restricted(
            OpenBrowserSession::disposable(name, DEFAULT_DISPOSABLE_POLICY_ID, now),
            instance.to_owned(),
        );
        let opened = match result {
            Ok(opened) => opened,
            Err(error) => {
                // The manager can leave an allocated disposable profile eligible
                // for normal retirement. It does not count as an opened task.
                if self.state != self.persisted_state {
                    self.commit_state()?;
                }
                return Err(error);
            }
        };
        let browser = match self.restricted_target(&opened.session_id, instance) {
            Ok((_, browser)) => browser,
            Err(_) => {
                // This task has not been published. Retire the exact launch
                // through the owner even though its headless readback failed.
                self.close_session(&opened.session_id, SessionEndReason::ExplicitClose, now)?;
                return Err("restricted_headless_unavailable".into());
            }
        };
        if let Err(error) = self.commit_state() {
            if let Some(browser) = self.state.browsers.get(&opened.browser_id).cloned() {
                self.effects.close_browser(&browser)?;
            }
            self.state = self.persisted_state.clone();
            return Err(error);
        }
        let task_id = &opened.session_id;
        let result = (|| {
            let navigation = self.navigate(task_id, required_string(args, "url")?, now)?;
            let tab = self.state.tabs.get(&navigation.tab_id).ok_or(NOT_OWNED)?;
            let attribution = json!({
                "serviceName":"agent-harness","agentName":"harness-chat",
                "taskName":args["taskName"],"originKind":"agent",
            });
            let metadata = capture_browser_task_metadata(&attribution, tab);
            self.state.tab_metadata.insert(tab.id.clone(), metadata);
            self.commit_state()?;
            self.restricted_current_page(task_id, &browser, origins)
        })();
        if result.is_err() {
            self.restricted_close(task_id, instance, now)?;
        }
        result
    }

    fn restricted_close(&mut self, id: &str, instance: &str, now: u64) -> Result<Value, String> {
        self.restricted_target(id, instance)?;
        self.close_session(id, SessionEndReason::ExplicitClose, now)?;
        Ok(json!({"taskId":id,"closed":true}))
    }

    fn restricted_tab(
        &mut self,
        command: &Value,
        task: &ManagedBrowserSession,
        browser: &ManagedBrowserInstance,
        origins: &[String],
        now: u64,
    ) -> Result<Value, String> {
        let args = &command["arguments"];
        match required_string(args, "operation")? {
            "list" => Ok(json!({"taskId":task.id,"currentTabId":task.current_tab_id,
                "tabs":self.state.tabs.values().filter(|tab| tab.session_id == task.id && tab.browser_id == browser.id)
                    .map(|tab| json!({"tabId":tab.id})).collect::<Vec<_>>()})),
            "new" => {
                let key = required_string(args, "tabKey")?;
                let url = args["url"].as_str().unwrap_or("about:blank");
                check_address(url, origins)?;
                let request_id = format!(
                    "restricted-tab-{:x}",
                    Sha256::digest(format!("{}\0{key}", task.id))
                );
                let reply = self.execute_bound_tab_new(&task.name, &json!({
                    "id":command["id"],"action":"tab_new","tabRequestId":request_id,
                    "browserId":browser.id,"profileId":task.profile_id,"url":url,
                    "serviceName":"agent-harness","agentName":"harness-chat","originKind":"agent",
                }), Some(&task.id))?;
                if reply["success"] != true {
                    return Err("restricted_operation_failed".into());
                }
                let tab_id = reply["data"]["tabId"]
                    .as_str()
                    .ok_or("restricted_tab_not_owned")?;
                let tab = self.restricted_tab_record(task, browser, Some(tab_id))?;
                self.restricted_page(&task.id, browser, &tab, origins)
            }
            operation => {
                let tab = self.restricted_tab_record(task, browser, args["tabId"].as_str())?;
                if operation == "close" {
                    self.manager()?.close_exact_tab_with(
                        &task.id,
                        &tab.id,
                        now,
                        |effects, browser, tab| effects.close_tab(browser, tab),
                    )?;
                    self.commit_state()?;
                    return Ok(json!({"taskId":task.id,"closedTabId":tab.id}));
                }
                self.restricted_mark_activity(&task.id, &tab.id, now)?;
                Ok(json!({"taskId":task.id,"tabId":tab.id}))
            }
        }
    }

    fn restricted_tab_record(
        &self,
        task: &ManagedBrowserSession,
        browser: &ManagedBrowserInstance,
        id: Option<&str>,
    ) -> Result<ManagedBrowserTab, String> {
        id.or(task.current_tab_id.as_deref())
            .and_then(|id| self.state.tabs.get(id))
            .filter(|tab| tab.session_id == task.id && tab.browser_id == browser.id)
            .cloned()
            .ok_or_else(|| "restricted_tab_not_owned".into())
    }

    fn restricted_current_page(
        &mut self,
        id: &str,
        browser: &ManagedBrowserInstance,
        origins: &[String],
    ) -> Result<Value, String> {
        let task = self.state.sessions.get(id).ok_or(NOT_OWNED)?;
        let tab = self.restricted_tab_record(task, browser, None)?;
        self.restricted_page(id, browser, &tab, origins)
    }

    fn restricted_page(
        &mut self,
        id: &str,
        browser: &ManagedBrowserInstance,
        tab: &ManagedBrowserTab,
        origins: &[String],
    ) -> Result<Value, String> {
        let url = self.restricted_observe_url(browser, tab)?;
        check_address(&url, origins)?;
        let payload =
            crate::native::observation_sanitizer::sanitize_json_at(Some(&url), json!({"url":url}))?;
        Ok(json!({"taskId":id,"tabId":tab.id,"url":payload["url"]}))
    }

    fn restricted_page_action(
        &mut self,
        tool: &str,
        args: &Value,
        task: &ManagedBrowserSession,
        browser: &ManagedBrowserInstance,
        origins: &[String],
        now: u64,
    ) -> Result<Value, String> {
        let tab = self.restricted_tab_record(task, browser, None)?;
        let origin = self.restricted_observe_url(browser, &tab)?;
        check_address(&origin, origins)?;
        let action = tool
            .strip_prefix("browser_")
            .ok_or("restricted_tool_unavailable")?;
        let mut command = json!({"id":uuid::Uuid::new_v4().to_string(),"action":action,
            "targetId":tab.target_id,"noLaunch":true,"serviceName":"agent-harness","agentName":"harness-chat"});
        for field in ["selector", "value", "fullPage", "annotate"] {
            if let Some(value) = args.get(field) {
                command[field] = value.clone();
            }
        }
        if action == "screenshot" {
            let result = self.restricted_capture(command, task, browser, &tab, origins, &origin)?;
            self.restricted_mark_activity(&task.id, &tab.id, now)?;
            return Ok(result);
        }
        let response = self.restricted_execute(&command, task, browser, &tab)?;
        self.restricted_mark_activity(&task.id, &tab.id, now)?;
        if action == "snapshot" {
            let final_url = self.restricted_observe_url(browser, &tab)?;
            check_address(&final_url, origins)?;
            if final_url != origin {
                return Err("restricted_address_unavailable".into());
            }
            crate::native::observation_sanitizer::sanitize_json_at(Some(&final_url), response)
        } else {
            Ok(json!({"taskId":task.id,"tabId":tab.id,"completed":true}))
        }
    }

    fn restricted_observe_url(
        &mut self,
        browser: &ManagedBrowserInstance,
        tab: &ManagedBrowserTab,
    ) -> Result<String, String> {
        self.effects.begin_operation(&self.persisted_state)?;
        self.effects.observe_owned_target_url(browser, tab)
    }

    fn restricted_mark_activity(
        &mut self,
        task_id: &str,
        tab_id: &str,
        now: u64,
    ) -> Result<(), String> {
        let expires = now
            .checked_add(self.manager_config.session_idle_timeout_ms)
            .ok_or("browser_session_expiry_exhausted")?;
        let task = self.state.sessions.get_mut(task_id).ok_or(NOT_OWNED)?;
        task.current_tab_id = Some(tab_id.to_owned());
        task.last_activity_at_ms = now;
        task.expires_at_ms = expires;
        self.state
            .tabs
            .get_mut(tab_id)
            .ok_or("restricted_tab_not_owned")?
            .last_activity_at_ms = now;
        self.commit_state()
    }

    fn restricted_execute(
        &mut self,
        command: &Value,
        task: &ManagedBrowserSession,
        browser: &ManagedBrowserInstance,
        tab: &ManagedBrowserTab,
    ) -> Result<Value, String> {
        self.effects.begin_operation(&self.persisted_state)?;
        let response = self
            .effects
            .execute_command(browser, tab, &task.id, &task.name, command)?;
        if !self.effects.pending_browser_activity_ids().is_empty() {
            self.commit_state()?;
        }
        if response["success"] != true {
            return Err(response["error"]
                .as_str()
                .unwrap_or("restricted_operation_failed")
                .into());
        }
        Ok(response["data"].clone())
    }

    #[cfg(unix)]
    fn restricted_capture(
        &mut self,
        mut command: Value,
        task: &ManagedBrowserSession,
        browser: &ManagedBrowserInstance,
        tab: &ManagedBrowserTab,
        origins: &[String],
        initial_url: &str,
    ) -> Result<Value, String> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use std::os::unix::fs::DirBuilderExt;

        let directory =
            std::env::temp_dir().join(format!("agent-browser-capture-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .map_err(|_| "restricted_capture_unavailable")?;
        let path = directory.join("capture.png");
        command["path"] = json!(path);
        let result = (|| {
            self.restricted_execute(&command, task, browser, tab)?;
            let final_url = self.restricted_observe_url(browser, tab)?;
            check_address(&final_url, origins)?;
            if final_url != initial_url {
                return Err("restricted_address_unavailable".into());
            }
            let bytes = std::fs::read(&path).map_err(|_| "restricted_capture_unavailable")?;
            if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                return Err("restricted_capture_unavailable".into());
            }
            Ok(json!({"image":STANDARD.encode(&bytes),"sizeBytes":bytes.len()}))
        })();
        std::fs::remove_dir_all(directory).map_err(|_| "restricted_capture_cleanup_failed")?;
        result
    }

    #[cfg(not(unix))]
    fn restricted_capture(
        &mut self,
        _command: Value,
        _task: &ManagedBrowserSession,
        _browser: &ManagedBrowserInstance,
        _tab: &ManagedBrowserTab,
        _origins: &[String],
        _initial_url: &str,
    ) -> Result<Value, String> {
        Err("restricted_capture_unavailable".into())
    }
}
