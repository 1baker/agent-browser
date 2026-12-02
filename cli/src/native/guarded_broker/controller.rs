//! Private daemon routing onto the original retained native client.
use super::{
    authority, events::Events, policy, protocol, requests::Requests, retained::CachedClient,
};
use crate::native::{
    browser_session_host::{self, SharedBrowserSessionHost},
    browser_session_runtime::RetainedBrokerRuntime,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub(crate) struct Controller {
    slots: Arc<tokio::sync::Semaphore>,
    attachments: Mutex<HashMap<String, Arc<Attachment>>>,
    ledger: super::ledger::Ledger,
    root: PathBuf,
}

struct Attachment {
    _slot: tokio::sync::OwnedSemaphorePermit,
    binding: protocol::Binding,
    native: Native,
    requests: Mutex<Requests>,
    events: Mutex<Events>,
    command: tokio::sync::Mutex<()>,
}

struct Native {
    lane: crate::native::daemon::RetainedBrokerLane,
    shared: SharedBrowserSessionHost,
    runtime: RetainedBrokerRuntime,
    client: Arc<CachedClient>,
    command: Value,
    connection: String,
    admitted: std::sync::atomic::AtomicBool,
}

/// Controls issued after attach borrow its genuine parent connection. A new
/// controller would conflict with active profile custody even for one subject.
enum ControlNative {
    Attached(Arc<Attachment>),
    Temporary(Box<Native>),
}

impl std::ops::Deref for ControlNative {
    type Target = Native;

    fn deref(&self) -> &Native {
        match self {
            Self::Attached(attachment) => &attachment.native,
            Self::Temporary(native) => native,
        }
    }
}

impl Drop for ControlNative {
    fn drop(&mut self) {
        if let Self::Attached(attachment) = self {
            if let Ok(mut requests) = attachment.requests.lock() {
                requests.finish_control();
            }
        }
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // Only this Source-created controller lifetime is released. This never
        // closes a browser, refunds a step or changes an uncertain outcome.
        if self.admitted.load(std::sync::atomic::Ordering::Acquire) {
            let _ = crate::native::control_plane::persist_profile_connection_disconnected(
                &self.connection,
            );
        }
    }
}

impl Native {
    async fn capture(
        shared: SharedBrowserSessionHost,
        lane: crate::native::daemon::RetainedBrokerLane,
        command: &Value,
    ) -> Result<Self, String> {
        let (runtime, client) = browser_session_host::capture_shared_guarded_client(
            shared.clone(),
            lane.name().into(),
            command.clone(),
        )
        .await?;
        let connection = crate::native::service_connection_lifetime::new_connection_id();
        let mut command = command.clone();
        command["connectionInstanceId"] = json!(connection);
        if command["clientSubjectId"]
            .as_str()
            .is_none_or(|s| s.is_empty())
        {
            if let Some(subject) =
                crate::native::service_request_provenance::stable_self_declared_subject(
                    command["serviceName"].as_str(),
                    command["agentName"].as_str(),
                    command["taskName"].as_str(),
                )
            {
                command["clientSubjectId"] = json!(subject);
                command["identityAssurance"] = json!("self-declared");
            }
        }
        Ok(Self {
            lane,
            shared,
            runtime,
            client,
            command,
            connection,
            admitted: std::sync::atomic::AtomicBool::new(false),
        })
    }

    async fn current(&self) -> Result<(), String> {
        let _activity = super::private_receiver::cached_command_guard(&self.client)?;
        self.lane.current_config()?;
        browser_session_host::check_shared_guarded_client(
            self.shared.clone(),
            self.runtime.clone(),
            self.client.clone(),
            self.command.clone(),
        )
        .await?;
        self.lane.current_config()?;
        Ok(())
    }

    async fn admit(&self, command: &Value, url: &str) -> Result<(), String> {
        let _activity = super::private_receiver::cached_command_guard(&self.client)?;
        self.current().await?;
        let config = self.lane.current_config()?;
        let action = command["action"].as_str().ok_or("broker_action_missing")?;
        let is_staged_control = action == "task_authority_issue";
        if let Some(path) = config.action_policy.as_deref() {
            match crate::native::policy::ActionPolicy::load(path)?.check(action) {
                crate::native::policy::PolicyResult::Allow => {}
                crate::native::policy::PolicyResult::Deny(reason) => return Err(reason),
                crate::native::policy::PolicyResult::RequiresConfirmation if is_staged_control => {}
                _ => return Err("broker_action_requires_separate_confirmation".into()),
            }
        }
        if !is_staged_control
            && config
                .confirm_actions
                .as_deref()
                .is_some_and(|actions| actions.split(',').any(|value| value.trim() == action))
        {
            return Err("broker_action_requires_separate_confirmation".into());
        }
        if let Some(domains) = config.allowed_domains.as_deref() {
            let filter = crate::native::network::DomainFilter::new(domains);
            filter.check_url(url)?;
            if action == "navigate" {
                filter.check_url(
                    command["url"]
                        .as_str()
                        .ok_or("broker_navigation_url_missing")?,
                )?;
            }
        }
        let runtime = self.runtime.clone();
        let client = self.client.clone();
        let mut command = command.clone();
        command["connectionInstanceId"] = json!(self.connection);
        // Profile custody belongs to the original attached controller. Task
        // labels authenticate a plan separately and cannot change its principal.
        for field in ["clientSubjectId", "servicePrincipalId", "identityAssurance"] {
            command
                .as_object_mut()
                .ok_or("broker_command_invalid")?
                .remove(field);
            if let Some(value) = self.command.get(field) {
                command[field] = value.clone();
            }
        }
        let url = url.to_owned();
        tokio::task::spawn_blocking(move || runtime.admit(client, command, url))
            .await
            .map_err(|_| "broker_native_admission_join_failed")??;
        self.admitted
            .store(true, std::sync::atomic::Ordering::Release);
        self.current_owner().await
    }

    async fn current_owner(&self) -> Result<(), String> {
        self.current().await?;
        let command = self.command.clone();
        let selection = self.client.selection().clone();
        tokio::task::spawn_blocking(move || {
            crate::native::action_runtime::runtime::observe_guarded_service_tab_handle(
                &command, &selection,
            )
        })
        .await
        .map_err(|_| "broker_native_owner_observation_failed")??;
        self.current().await
    }

    async fn url(&self) -> Result<String, String> {
        self.current_owner().await?;
        let target = &self.client.selection().tab().target_id;
        let value = self
            .client
            .client()
            .send_command_with_timeout(
                "Target.getTargetInfo",
                Some(json!({"targetId":target})),
                None,
                Duration::from_secs(5),
            )
            .await
            .map_err(|_| "broker_target_observation_unknown")?;
        if value
            .pointer("/targetInfo/targetId")
            .and_then(Value::as_str)
            != Some(target.as_str())
        {
            return Err("broker_target_observation_mismatch".into());
        }
        let url = value
            .pointer("/targetInfo/url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .ok_or("broker_target_url_unavailable")?
            .to_owned();
        self.current().await?;
        Ok(url)
    }

    fn context<'a>(&'a self, root: &Path, url: &'a str) -> authority::TaskAuthorityContext<'a> {
        authority::TaskAuthorityContext {
            session_id: self.client.selection().session_id(),
            target_id: Some(&self.client.selection().tab().target_id),
            url: Some(url),
            confirmed_authority_id: None,
            require_authority: true,
            ledger_root: root.to_owned(),
        }
    }
}

impl Controller {
    pub(crate) fn new() -> Self {
        let root = authority::task_authority_ledger_root();
        Self {
            slots: Arc::new(tokio::sync::Semaphore::new(32)),
            attachments: Mutex::new(HashMap::new()),
            ledger: super::ledger::Ledger::new(root.clone()),
            root,
        }
    }

    async fn control_native(
        &self,
        shared: SharedBrowserSessionHost,
        lane: crate::native::daemon::RetainedBrokerLane,
        command: &Value,
    ) -> Result<ControlNative, String> {
        lane.current_config()?;
        let candidates: Vec<_> = self
            .attachments
            .lock()
            .map_err(|_| "broker_registry_poisoned")?
            .values()
            .filter(|attachment| attachment.native.lane.name() == lane.name())
            .cloned()
            .collect();
        let mut active = None;
        for attachment in candidates {
            if attachment
                .requests
                .lock()
                .map_err(|_| "broker_request_accounting_poisoned")?
                .is_detached()
            {
                continue;
            }
            if active.replace(attachment).is_some() {
                return Err("broker_control_attachment_ambiguous".into());
            }
        }
        let Some(attachment) = active else {
            return Ok(ControlNative::Temporary(Box::new(
                Native::capture(shared, lane, command).await?,
            )));
        };
        if !Arc::ptr_eq(&shared, &attachment.native.shared) {
            return Err("broker_control_attachment_mismatch".into());
        }
        attachment
            .requests
            .lock()
            .map_err(|_| "broker_request_accounting_poisoned")?
            .begin_control()
            .map_err(str::to_owned)?;
        let control = ControlNative::Attached(attachment);
        // Re-read genuine managed tables using the incoming selectors as data,
        // then compare with the attachment's retained selection and client.
        browser_session_host::check_shared_guarded_client(
            shared,
            control.runtime.clone(),
            control.client.clone(),
            command.clone(),
        )
        .await?;
        control.current().await?;
        lane.current_config()?;
        Ok(control)
    }

    /// Called only after native socket authentication and lane extraction.
    /// No ordinary managed-session router or lane constructor is involved.
    pub(crate) async fn handle(
        &self,
        shared: SharedBrowserSessionHost,
        lane: &str,
        witness: Option<crate::native::daemon::RetainedBrokerLane>,
        command: &Value,
    ) -> Option<Value> {
        let action = command["action"].as_str()?;
        if action != protocol::ACTION
            && action != "task_authority_issue"
            && !(action == "cdp_attach"
                && command.pointer("/params/brokerTransport") == Some(&Value::Bool(true)))
            && !(matches!(action, "confirm" | "deny")
                && command["confirmationId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("broker-confirmation:")))
        {
            return None;
        }
        let result = match witness {
            None => Err("broker_runtime_lane_not_retained".into()),
            Some(witness) => match action {
                "task_authority_issue" => self.stage(shared, witness, command).await,
                "confirm" | "deny" => self.confirm(shared, witness, command).await,
                "cdp_attach" => self.attach(shared, witness, command).await,
                _ => self.transport(lane, command).await,
            },
        };
        Some(match result {
            Ok(data) => json!({"id":command["id"],"success":true,"data":data}),
            Err(error) => json!({"id":command["id"],"success":false,"error":error}),
        })
    }

    async fn stage(
        &self,
        shared: SharedBrowserSessionHost,
        lane: crate::native::daemon::RetainedBrokerLane,
        command: &Value,
    ) -> Result<Value, String> {
        for field in ["taskName", "serviceName", "agentName"] {
            if command[field].as_str().filter(|s| !s.is_empty()).is_none()
                || command["request"][field] != command[field]
            {
                return Err("broker_authority_caller_labels_mismatch".into());
            }
        }
        let native = self.control_native(shared, lane, command).await?;
        native.admit(command, native.client.observed_url()).await?;
        let url = native.url().await?;
        let id = command["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128)
            .ok_or("broker_control_id_invalid")?;
        let confirmation_id = format!(
            "broker-confirmation:{:x}",
            Sha256::digest(
                serde_json::to_vec(&(native.lane.name(), id))
                    .map_err(|_| "broker_control_id_invalid")?
            )
        );
        let record = {
            let _ledger = self.ledger.lock()?;
            authority::stage_task_authority_confirmation(
                authority::StageTaskAuthorityConfirmation {
                    root: &self.root,
                    session_id: native.client.selection().session_id(),
                    confirmation_id: &confirmation_id,
                    action: "task_authority_issue",
                    consequence_class: "control_plane",
                    command,
                    target_id: &native.client.selection().tab().target_id,
                    url: &url,
                    ttl_seconds: 300,
                },
            )?
        };
        native.current().await?;
        Ok(
            json!({"confirmation_required":true,"confirmationId":record.confirmation_id,"action":"task_authority_issue"}),
        )
    }

    async fn confirm(
        &self,
        shared: SharedBrowserSessionHost,
        lane: crate::native::daemon::RetainedBrokerLane,
        command: &Value,
    ) -> Result<Value, String> {
        let mut native = self.control_native(shared, lane, command).await?;
        let session_id = native.client.selection().session_id().to_owned();
        let pending = {
            let _ledger = self.ledger.lock()?;
            authority::active_task_authority_pending_confirmation(&self.root, &session_id)?
                .ok_or("broker_confirmation_not_pending")?
        };
        let mut stored = pending.command().clone();
        stored["connectionInstanceId"] = json!(native.connection);
        if stored["clientSubjectId"]
            .as_str()
            .is_none_or(|value| value.is_empty())
        {
            if let Some(subject) =
                crate::native::service_request_provenance::stable_self_declared_subject(
                    stored["serviceName"].as_str(),
                    stored["agentName"].as_str(),
                    stored["taskName"].as_str(),
                )
            {
                stored["clientSubjectId"] = json!(subject);
                stored["identityAssurance"] = json!("self-declared");
            }
        }
        // Only an unattached temporary parent derives its principal from the
        // authenticated stored command. An active attachment keeps its own.
        if let ControlNative::Temporary(temporary) = &mut native {
            temporary.command = stored.clone();
        }
        native.admit(&stored, native.client.observed_url()).await?;
        let url = native.url().await?;
        let decided_by = serde_json::from_value(command["decidedBy"].clone())
            .map_err(|_| "broker_confirmation_actor_invalid")?;
        let record = {
            let _ledger = self.ledger.lock()?;
            authority::decide_task_authority_confirmation(
                authority::DecideTaskAuthorityConfirmation {
                    root: &self.root,
                    session_id: &session_id,
                    confirmation_id: command["confirmationId"]
                        .as_str()
                        .ok_or("broker_confirmation_id_missing")?,
                    expected_action: command["expectedAction"]
                        .as_str()
                        .ok_or("broker_confirmation_action_missing")?,
                    decision: command["action"]
                        .as_str()
                        .ok_or("broker_confirmation_decision_missing")?,
                    decided_by,
                    target_id: Some(&native.client.selection().tab().target_id),
                    url: Some(&url),
                },
            )?
        };
        if record.decision.as_deref() != Some("confirm") {
            return Ok(json!({"denied":true}));
        }
        // Dispatch only the authenticated stored command; caller JSON is never
        // reloaded as issuance authority after the decision has been consumed.
        let outcome = {
            let _ledger = self.ledger.lock()?;
            authority::issue_task_authority(
                &record.command()["request"],
                &session_id,
                &native.client.selection().tab().target_id,
                &url,
                &self.root,
            )
        };
        let result = match outcome {
            Ok(data) => json!({"success":true,"data":data}),
            Err(error) => json!({"success":false,"error":error}),
        };
        native.current().await?;
        {
            let _ledger = self.ledger.lock()?;
            authority::finalize_task_authority_confirmation(&self.root, &record, &result)?;
        }
        Ok(json!({"confirmed":true,"result":result}))
    }

    async fn attach(
        &self,
        shared: SharedBrowserSessionHost,
        lane: crate::native::daemon::RetainedBrokerLane,
        command: &Value,
    ) -> Result<Value, String> {
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "broker_attachment_capacity_held")?;
        let native = Native::capture(shared, lane, command).await?;
        native
            .admit(&native.command, native.client.observed_url())
            .await?;
        let url = native.url().await?;
        if command
            .pointer("/params/expectedUrl")
            .and_then(Value::as_str)
            != Some(url.as_str())
        {
            return Err("broker_attach_expected_url_changed".into());
        }
        {
            let _ledger = self.ledger.lock()?;
            match authority::admit_task_authority(
                command,
                "broker_attach",
                policy::action_consequence("broker_attach"),
                &native.context(&self.root, &url),
                true,
            )? {
                authority::TaskAuthorityDecision::Admitted(_) => {}
                _ => return Err("broker_attach_authority_not_admitted".into()),
            }
        }
        native.current().await?;
        let selection = native.client.selection();
        let binding = protocol::Binding {
            attachment_id: uuid::Uuid::new_v4().to_string(),
            browser_id: selection.browser().id.clone(),
            profile_id: selection.profile_id().into(),
            session_name: selection.lane().into(),
            target_id: selection.tab().target_id.clone(),
            generation: uuid::Uuid::new_v4().to_string(),
        };
        binding.validate().map_err(str::to_owned)?;
        let events = Events::new(
            native.client.subscribe(),
            native.client.page_session().into(),
        );
        let data = json!({"attached":true,"controlPlaneMode":"broker","transportAction":protocol::ACTION,
            "binding":binding,"detachRequired":true,"browserProcessPreserved":true,"closeBrowserOnDetach":false,
            "serviceTabHandle":command["serviceTabHandle"]});
        let attachment = Arc::new(Attachment {
            _slot: slot,
            requests: Mutex::new(Requests::new(binding.clone())),
            binding,
            native,
            events: Mutex::new(events),
            command: tokio::sync::Mutex::new(()),
        });
        let mut attachments = self
            .attachments
            .lock()
            .map_err(|_| "broker_registry_poisoned")?;
        attachments.insert(attachment.binding.attachment_id.clone(), attachment.clone());
        drop(attachments);
        // A publication error retains this original attachment and the
        // unresolved consumed step rather than issuing a positive receipt.
        {
            let _ledger = self.ledger.lock()?;
            authority::finalize_task_authority_step(
                command,
                &attachment.native.context(&self.root, &url),
                &json!({"success":true,"data":data}),
            )?;
        }
        Ok(data)
    }

    async fn transport(&self, lane: &str, command: &Value) -> Result<Value, String> {
        let request = protocol::decode(command).map_err(str::to_owned)?;
        let (request_id, binding) = request.identity();
        if binding.session_name != lane {
            return Err("broker_authenticated_lane_mismatch".into());
        }
        let attachment = self
            .attachments
            .lock()
            .map_err(|_| "broker_registry_poisoned")?
            .get(&binding.attachment_id)
            .cloned()
            .ok_or("broker_attachment_not_active")?;
        attachment
            .requests
            .lock()
            .map_err(|_| "broker_request_accounting_poisoned")?
            .reserve(&request)
            .map_err(str::to_owned)?;
        let data = match &request {
            protocol::Request::Detach { .. } => {
                crate::native::control_plane::persist_profile_connection_disconnected(
                    &attachment.native.connection,
                )?;
                json!({"detached":true,"browserPreserved":true})
            }
            protocol::Request::Events { cursor, .. } => {
                poll_guarded_events(
                    attachment.native.client.client(),
                    &attachment.events,
                    *cursor,
                    || attachment.native.current_owner(),
                )
                .await?
            }
            protocol::Request::Command {
                method,
                params,
                task_context,
                ..
            } => {
                self.execute(&attachment, request_id, method, params, task_context)
                    .await?
            }
        };
        let mut result = data;
        result["binding"] = serde_json::to_value(&attachment.binding)
            .map_err(|_| "broker_binding_encoding_failed")?;
        result["requestId"] = json!(request_id);
        Ok(result)
    }

    async fn execute(
        &self,
        attachment: &Attachment,
        id: &str,
        method: &str,
        params: &Value,
        context: &protocol::TaskContext,
    ) -> Result<Value, String> {
        // Dialog resolution must not wait behind the command it unblocks.
        // Events use their own receiver and never take this command lock.
        let _exclusive = if method == "Page.handleJavaScriptDialog" {
            None
        } else {
            Some(attachment.command.lock().await)
        };
        // Retain one scope lease across owner/admission waits, ordered-ledger
        // consumption, dispatch and result finalization. A pre-effect refusal
        // still uses the existing known-refusal request accounting below.
        let (_activity, admission) =
            match super::private_receiver::cached_command_guard(&attachment.native.client) {
                Ok(guard) => (Some(guard), Ok(())),
                Err(error) => (None, Err(error)),
            };
        let before = async {
            admission?;
            let (command, action) =
                transport_command(&attachment.native.command, id, method, params, context)?;
            attachment.native.current().await?;
            let url = attachment.native.url().await?;
            attachment.native.admit(&command, &url).await?;
            let _ledger = self.ledger.lock()?;
            match authority::admit_task_authority(
                &command,
                action,
                policy::action_consequence(action),
                &attachment.native.context(&self.root, &url),
                true,
            )? {
                authority::TaskAuthorityDecision::Admitted(_) => Ok((command, url)),
                _ => Err("broker_command_authority_not_admitted".into()),
            }
        }
        .await;
        let (command, url) = match before {
            Ok(prepared) => prepared,
            Err(error) => {
                attachment
                    .requests
                    .lock()
                    .map_err(|_| "broker_request_accounting_poisoned")?
                    .finish(id, true)
                    .map_err(str::to_owned)?;
                return Err(error);
            }
        };
        let result = attachment
            .native
            .client
            .client()
            .send_command_with_timeout(
                method,
                Some(params.clone()),
                Some(attachment.native.client.page_session()),
                Duration::from_secs(30),
            )
            .await;
        let current = attachment.native.current_owner().await;
        let known = result.as_ref().is_ok_and(|value| {
            serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= 8_388_608)
        }) && current.is_ok();
        // An error after possible dispatch leaves the durable ordered outcome
        // unset and attachment held. Never turn it into a replayable failure.
        if !known {
            attachment
                .requests
                .lock()
                .map_err(|_| "broker_request_accounting_poisoned")?
                .finish(id, false)
                .map_err(str::to_owned)?;
            return Err("broker_command_outcome_unknown".into());
        }
        let value = result.map_err(|_| "broker_command_outcome_unknown")?;
        let finalized = {
            let _ledger = self.ledger.lock()?;
            authority::finalize_task_authority_step(
                &command,
                &attachment.native.context(&self.root, &url),
                &json!({"success":true,"data":{"result":value}}),
            )
        };
        attachment
            .requests
            .lock()
            .map_err(|_| "broker_request_accounting_poisoned")?
            .finish(id, finalized.is_ok())
            .map_err(str::to_owned)?;
        finalized?;
        Ok(json!({"result":value}))
    }
}

/// The event operation's real transport/buffer boundary. Production always
/// supplies the captured Native owner's observation; requests cannot choose it.
async fn poll_guarded_events<F, Fut>(
    client: &agent_browser_cdp::client::CdpClient,
    events: &Mutex<Events>,
    cursor: u64,
    mut current_owner: F,
) -> Result<Value, String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    if !client.public_observations_available() {
        return Err("broker_private_observation_held".into());
    }
    current_owner().await?;
    let data = events
        .lock()
        .map_err(|_| "broker_events_poisoned")?
        .poll(cursor)?;
    current_owner().await?;
    if !client.public_observations_available() {
        return Err("broker_private_observation_held".into());
    }
    Ok(data)
}

fn transport_command(
    original: &Value,
    id: &str,
    method: &str,
    params: &Value,
    context: &protocol::TaskContext,
) -> Result<(Value, &'static str), String> {
    let action = method_action(method, params)?;
    let mut command = original.clone();
    let fields = command.as_object_mut().ok_or("broker_command_invalid")?;
    // Current URL remains genuine native context. The attach request's URL,
    // nested params and task proof are not selectors for a later command.
    for field in [
        "url",
        "params",
        "taskAuthority",
        "taskStepId",
        "taskEvidenceBytes",
    ] {
        fields.remove(field);
    }
    command["id"] = json!(id);
    command["action"] = json!(action);
    for (key, value) in serde_json::to_value(context)
        .map_err(|_| "broker_context_encoding_failed")?
        .as_object()
        .ok_or("broker_context_invalid")?
    {
        command[key] = value.clone();
    }
    if action == "navigate" {
        command["url"] = params["url"].clone();
    }
    Ok((command, action))
}

fn method_action(method: &str, params: &Value) -> Result<&'static str, String> {
    Ok(match method {
        "Runtime.evaluate" if params["expression"] == "location.href" => "url",
        "Runtime.evaluate" if params["expression"] == "document.title" => "title",
        "Runtime.evaluate" | "Runtime.callFunctionOn" => "evaluate",
        "Page.navigate" => "navigate",
        "Page.reload" => "reload",
        "Runtime.enable"
        | "Runtime.disable"
        | "Runtime.getProperties"
        | "Runtime.releaseObject"
        | "Runtime.releaseObjectGroup"
        | "Page.enable"
        | "Page.disable"
        | "Page.getFrameTree"
        | "DOM.enable"
        | "DOM.disable"
        | "DOM.getDocument"
        | "DOM.querySelector"
        | "DOM.querySelectorAll"
        | "DOM.describeNode"
        | "DOM.resolveNode"
        | "Network.enable"
        | "Network.disable"
        | "Network.getResponseBody" => "diagnostics",
        "Page.captureScreenshot" => "screenshot",
        "Page.bringToFront"
        | "Page.handleJavaScriptDialog"
        | "Input.dispatchKeyEvent"
        | "Input.dispatchMouseEvent" => "ui_action",
        "Input.insertText" => "type",
        "DOM.setFileInputFiles" => "upload",
        _ => return Err("broker_method_not_admitted".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exercise the real CDP reader and broker event buffer. Only the external
    /// Native currentness observation is replaced in the operation tests.
    async fn event_peer() -> (
        agent_browser_cdp::client::CdpClient,
        Mutex<Events>,
        tokio::task::JoinHandle<()>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut websocket = tokio_tungstenite::accept_async(stream).await.unwrap();
            let command = websocket.next().await.unwrap().unwrap();
            let command: Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
            websocket.send(Message::Text(json!({"sessionId":"page", "method":"Page.loadEventFired", "params":{"timestamp":17}}).to_string())).await.unwrap();
            websocket
                .send(Message::Text(
                    json!({"id":command["id"], "result":{"ack":true}}).to_string(),
                ))
                .await
                .unwrap();
            std::future::pending::<()>().await;
        });
        let client = agent_browser_cdp::client::CdpClient::connect(&endpoint)
            .await
            .unwrap();
        let events = Mutex::new(Events::new(client.subscribe(), "page".into()));
        // The command reply follows the event on the same socket, so the event
        // has reached the real reader before any operation under test starts.
        assert_eq!(
            client
                .send_command("Runtime.evaluate", None, Some("page"))
                .await
                .unwrap(),
            json!({"ack":true})
        );
        (client, events, server)
    }

    #[tokio::test]
    async fn private_event_poll_preserves_healthy_delivery_and_owner_checks() {
        let (client, events, server) = event_peer().await;
        let observed = std::cell::Cell::new(0);
        let result = poll_guarded_events(&client, &events, 0, || async {
            observed.set(observed.get() + 1);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(observed.get(), 2);
        assert_eq!(result["cursor"], 1);
        assert_eq!(result["overflow"], false);
        assert_eq!(result["events"].as_array().unwrap().len(), 1);
        assert_eq!(result["events"][0]["method"], "Page.loadEventFired");
        assert_eq!(result["events"][0]["params"]["timestamp"], 17);
        server.abort();
    }

    #[tokio::test]
    async fn private_event_poll_refuses_before_any_owner_observation_when_held() {
        let (client, events, server) = event_peer().await;
        let _window = client
            .begin_private_window("page", std::time::Instant::now() + Duration::from_secs(5))
            .unwrap();
        let observed = std::cell::Cell::new(0);
        let error = poll_guarded_events(&client, &events, 0, || async {
            observed.set(observed.get() + 1);
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error, "broker_private_observation_held");
        assert_eq!(observed.get(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn private_event_poll_refuses_if_the_window_starts_during_final_observation() {
        let (client, events, server) = event_peer().await;
        let observed = std::cell::Cell::new(0);
        let window = std::cell::RefCell::new(None);
        let error = poll_guarded_events(&client, &events, 0, || async {
            observed.set(observed.get() + 1);
            if observed.get() == 2 {
                window.replace(Some(
                    client
                        .begin_private_window(
                            "page",
                            std::time::Instant::now() + Duration::from_secs(5),
                        )
                        .unwrap(),
                ));
            }
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(error, "broker_private_observation_held");
        assert_eq!(observed.get(), 2);
        assert!(window.borrow().is_some());
        server.abort();
    }

    #[tokio::test]
    async fn private_event_poll_preserves_negative_owner_refusal_without_draining() {
        let (client, events, server) = event_peer().await;
        assert_eq!(
            poll_guarded_events(&client, &events, 0, || async {
                Err("public_fixture_owner_changed".into())
            })
            .await
            .unwrap_err(),
            "public_fixture_owner_changed"
        );
        // A failed owner check cannot consume the event or fabricate an empty
        // successful batch. The healthy control still receives the original.
        let result = poll_guarded_events(&client, &events, 0, || async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(result["events"].as_array().unwrap().len(), 1);
        assert_eq!(result["events"][0]["params"]["timestamp"], 17);
        server.abort();
    }

    fn inert_controller() -> Controller {
        let root = PathBuf::from("/synthetic-not-opened/native-broker");
        Controller {
            slots: Arc::new(tokio::sync::Semaphore::new(32)),
            attachments: Mutex::new(HashMap::new()),
            ledger: super::super::ledger::Ledger::new(root.clone()),
            root,
        }
    }

    #[tokio::test]
    async fn native_broker_controller_never_creates_missing_lane_or_steals_plain_confirmation() {
        let controller = inert_controller();
        let shared = Arc::new(Mutex::new(None));
        for action in ["url", "navigate", "confirm"] {
            let value =
                json!({"id":"ordinary", "action":action, "confirmationId":"ordinary-confirmation"});
            assert!(controller
                .handle(shared.clone(), "owned", None, &value)
                .await
                .is_none());
        }
        let value = json!({"id":"new-guarded", "action":"task_authority_issue"});
        let result = controller
            .handle(shared.clone(), "owned", None, &value)
            .await
            .unwrap();
        assert_eq!(result["success"], false);
        assert_eq!(result["error"], "broker_runtime_lane_not_retained");
        assert!(shared.lock().unwrap().is_none());
        assert!(controller.attachments.lock().unwrap().is_empty());
    }

    #[test]
    fn native_broker_controller_method_map_cannot_retarget_or_control_browser_lifecycle() {
        assert_eq!(
            method_action("Runtime.evaluate", &json!({"expression":"location.href"})).unwrap(),
            "url"
        );
        assert_eq!(
            method_action(
                "Runtime.evaluate",
                &json!({"expression":"location.href; sideEffect()"})
            )
            .unwrap(),
            "evaluate"
        );
        assert_eq!(
            method_action("Page.handleJavaScriptDialog", &json!({})).unwrap(),
            "ui_action"
        );
        for method in [
            "Browser.close",
            "Target.createTarget",
            "Target.closeTarget",
            "Target.attachToTarget",
            "Target.setAutoAttach",
            "Target.getTargets",
        ] {
            assert!(method_action(method, &json!({})).is_err(), "{method}");
        }
    }

    #[test]
    fn native_broker_command_selector_comes_only_from_the_new_operation() {
        let original = json!({
            "action":"cdp_attach", "url":"https://example.test/original",
            "params":{"brokerTransport":true,"url":"https://example.test/original"},
            "connectionInstanceId":"retained-parent", "serviceTabHandle":{"owner":"formal"},
            "taskAuthority":{"old":true}, "taskStepId":"attach", "taskEvidenceBytes":17
        });
        let context = protocol::TaskContext {
            task_authority: json!({"fresh":true}),
            task_step_id: "diagnostics".into(),
            task_evidence_bytes: 19,
            task_name: "current-task".into(),
            service_name: "service".into(),
            agent_name: "agent".into(),
        };
        let (diagnostics, action) =
            transport_command(&original, "enable", "Runtime.enable", &json!({}), &context).unwrap();
        assert_eq!(action, "diagnostics");
        assert!(diagnostics.get("url").is_none());
        assert!(diagnostics.get("params").is_none());
        assert_eq!(diagnostics["connectionInstanceId"], "retained-parent");
        assert_eq!(
            diagnostics["serviceTabHandle"],
            original["serviceTabHandle"]
        );
        assert_eq!(diagnostics["taskAuthority"], context.task_authority);
        let (navigation, action) = transport_command(
            &original,
            "navigate",
            "Page.navigate",
            &json!({"url":"https://example.test/selected"}),
            &context,
        )
        .unwrap();
        assert_eq!(action, "navigate");
        assert_eq!(navigation["url"], "https://example.test/selected");
        assert!(
            transport_command(&original, "close", "Browser.close", &json!({}), &context).is_err()
        );
        assert_eq!(original["url"], "https://example.test/original");
    }
}
