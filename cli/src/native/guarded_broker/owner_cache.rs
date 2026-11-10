//! Restrictive owner preparation of the original worker cache. No recovery.
use super::retained::{admit_selection, Selection};
use crate::native::{
    action_runtime::runtime::{guarded_service_tab_current_url, DaemonState},
    browser_session_host::{self, SharedBrowserSessionHost},
    daemon::RetainedBrokerLane,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc, Mutex,
};

const PENDING: u8 = 0;
const READY: u8 = 1;
const HELD: u8 = 2;

/// A private one-attempt fence. Dropping the receiving future cannot publish a
/// late worker result as usable. A held attempt is never retried implicitly.
pub(crate) struct Preparation {
    phase: AtomicU8,
    original: Mutex<Option<Arc<Preparation>>>,
}
impl Preparation {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            phase: AtomicU8::new(PENDING),
            original: Mutex::new(None),
        })
    }
    pub(crate) fn require_pending(&self) -> Result<(), String> {
        if self.phase.load(Ordering::Acquire) == PENDING {
            Ok(())
        } else {
            Err("retained_cache_prepare_held".into())
        }
    }
    pub(crate) fn begin_repeat(&self, original: Arc<Self>) -> Result<(), String> {
        *self
            .original
            .lock()
            .map_err(|_| "retained_cache_marker_poisoned")? = Some(original.clone());
        // A receive timeout can precede worker dequeue. Link the original even
        // then, before any subsequent queued capture can inspect that cache.
        if self.require_pending().is_err() {
            original.hold();
            return Err("retained_cache_prepare_held".into());
        }
        original
            .phase
            .compare_exchange(READY, PENDING, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "retained_cache_prepare_pending_or_held")?;
        if self.require_pending().is_err() {
            original.hold();
            return Err("retained_cache_prepare_held".into());
        }
        Ok(())
    }
    pub(crate) fn require_ready(&self) -> Result<(), String> {
        if self.phase.load(Ordering::Acquire) == READY {
            Ok(())
        } else {
            Err("retained_cache_prepare_pending_or_held".into())
        }
    }
    fn publish(&self) -> Result<(), String> {
        self.phase
            .compare_exchange(PENDING, READY, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| "retained_cache_prepare_held")?;
        if let Some(original) = self
            .original
            .lock()
            .map_err(|_| "retained_cache_marker_poisoned")?
            .as_ref()
        {
            if original
                .phase
                .compare_exchange(PENDING, READY, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                self.phase.store(HELD, Ordering::Release);
                return Err("retained_cache_prepare_held".into());
            }
        }
        Ok(())
    }
    fn hold(&self) {
        self.phase.store(HELD, Ordering::Release);
        if let Ok(original) = self.original.lock() {
            if let Some(original) = original.as_ref() {
                original.hold();
            }
        }
    }
}

struct Attempt(Arc<Preparation>);
impl Drop for Attempt {
    fn drop(&mut self) {
        if self.0.phase.load(Ordering::Acquire) != READY {
            self.0.hold();
        }
    }
}

/// Successful preparation remains private until the authenticated transport
/// writes its response. EOF, failed delivery or a dropped future holds it.
pub(crate) struct PreparedReply {
    pub(crate) response: Value,
    attempt: Option<Attempt>,
}
impl PreparedReply {
    pub(crate) fn delivered(self) -> Result<(), String> {
        if let Some(attempt) = &self.attempt {
            attempt.0.publish()?;
        }
        Ok(())
    }
}

struct TemporaryConnection {
    id: String,
    release_on_drop: bool,
}
impl TemporaryConnection {
    fn retain_unknown(&mut self) {
        self.release_on_drop = false;
    }
    fn release(&mut self) -> Result<(), String> {
        self.release_on_drop = false;
        match crate::native::control_plane::persist_profile_connection_disconnected(&self.id)? {
            0 => Err("retained_cache_connection_release_unproven".into()),
            _ => Ok(()),
        }
    }
}
impl Drop for TemporaryConnection {
    fn drop(&mut self) {
        // A failed durable release is uncertainty; never manufacture a release.
        if self.release_on_drop {
            let _ = crate::native::control_plane::persist_profile_connection_disconnected(&self.id);
        }
    }
}

pub(crate) fn selected(command: &Value) -> bool {
    command.get("retainedCacheOnly").is_some()
        || command
            .get("params")
            .is_some_and(|params| params.get("retainedCacheOnly").is_some())
}

pub(crate) fn validate(command: &Value) -> Result<(), String> {
    if command["action"] != "url"
        || command["retainedCacheOnly"] != true
        || command
            .get("params")
            .and_then(|p| p.get("retainedCacheOnly"))
            .is_some()
        || [
            "url",
            "index",
            "target_id",
            "browserBuild",
            "operatorFocus",
            "humanHandoff",
            "cdp",
            "cdpUrl",
            "cdpPort",
            "cdpEndpoint",
            "autoConnect",
            "headless",
            "executablePath",
            "launchOptions",
            "taskAuthority",
            "taskStepId",
            "taskEvidenceBytes",
        ]
        .iter()
        .any(|key| command.get(*key).is_some())
    {
        return Err("retained_cache_only_requires_selected_url".into());
    }
    Ok(())
}

/// The daemon dispatches every presence of the selector here. A refusal is a
/// terminal response, never an invitation to ordinary lane/browser fallback.
pub(crate) async fn handle_for_connection(
    shared: SharedBrowserSessionHost,
    lane: Option<RetainedBrokerLane>,
    supplied_config: Option<crate::runtime_host::RuntimeLaneConfig>,
    command: Value,
) -> PreparedReply {
    let id = command["id"].clone();
    let result = match lane {
        Some(lane) => match lane.current_config() {
            Ok(current)
                if supplied_config
                    .as_ref()
                    .is_none_or(|config| config == current) =>
            {
                prepare(shared, lane, command).await
            }
            _ => Err("retained_cache_only_lane_config_changed".into()),
        },
        None => Err("retained_cache_only_requires_existing_lane".into()),
    };
    match result {
        Ok((data, attempt)) => PreparedReply {
            response: json!({"id":id,"success":true,"data":data}),
            attempt: Some(attempt),
        },
        Err(error) => PreparedReply {
            response: json!({"id":id,"success":false,"error":error}),
            attempt: None,
        },
    }
}

/// Direct component fixtures model a completed delivery explicitly. Production
/// uses the authenticated daemon writer and its actual disconnect signal.
#[cfg(test)]
pub(crate) async fn handle(
    shared: SharedBrowserSessionHost,
    lane: Option<RetainedBrokerLane>,
    supplied_config: Option<crate::runtime_host::RuntimeLaneConfig>,
    command: Value,
) -> Value {
    let reply = handle_for_connection(shared, lane, supplied_config, command).await;
    let response = reply.response.clone();
    match reply.delivered() {
        Ok(()) => response,
        Err(error) => json!({"id":response["id"],"success":false,"error":error}),
    }
}

/// Policy is built from the existing lane witness, never a caller's config.
pub(crate) fn admit(
    lane: &RetainedBrokerLane,
    selection: &Selection,
    command: &Value,
    url: &str,
) -> Result<(), String> {
    for (field, expected) in [
        ("tabId", selection.tab().id.as_str()),
        ("ownerSessionId", selection.session_id()),
        ("leaseId", selection.session_id()),
    ] {
        if command
            .get(field)
            .is_some_and(|value| value.as_str() != Some(expected))
        {
            return Err(format!("retained_cache_selector_conflict:{field}"));
        }
    }
    // Preserve the managed worker's process-wide restrictions as well as the
    // selected lane's restrictions. Invalid configured policy must not vanish.
    let mut inherited = DaemonState::new();
    inherited.policy = std::env::var("AGENT_BROWSER_ACTION_POLICY")
        .or_else(|_| std::env::var("AGENT_BROWSER_POLICY"))
        .ok()
        .map(|path| crate::native::policy::ActionPolicy::load(&path))
        .transpose()?;
    admit_selection(&mut inherited, selection, command, url)?;
    let mut policy = DaemonState::new_for_runtime_lane_with_stream(
        lane.name(),
        None,
        None,
        lane.current_config()?,
    )?;
    admit_selection(&mut policy, selection, command, url)
}

async fn prepare(
    shared: SharedBrowserSessionHost,
    lane: RetainedBrokerLane,
    mut command: Value,
) -> Result<(Value, Attempt), String> {
    validate(&command)?;
    lane.current_config()?;
    let attempt = Attempt(Preparation::new());
    let marker = attempt.0.clone();
    let connection = TemporaryConnection {
        id: crate::native::service_connection_lifetime::new_connection_id(),
        release_on_drop: true,
    };
    command["connectionInstanceId"] = json!(connection.id);
    // This local owner path supplies no registered ingress proof. JSON labels
    // cannot raise assurance, even when they resemble a registered principal.
    if let Some(object) = command.as_object_mut() {
        for key in [
            "servicePrincipalId",
            "servicePrincipalProvenance",
            "serviceProfileCapabilityId",
            "serviceProfileCapabilityRevision",
            "clientSubjectId",
            "identityAssurance",
            "profileChildAccess",
        ] {
            object.remove(key);
        }
    }
    if let Some(subject) = crate::native::service_request_provenance::stable_self_declared_subject(
        command["serviceName"].as_str(),
        command["agentName"].as_str(),
        command["taskName"].as_str(),
    ) {
        command["clientSubjectId"] = json!(subject);
        command["identityAssurance"] = json!("self-declared");
    }
    let result = tokio::task::spawn_blocking(move || {
        // The connection lifetime belongs to the worker operation, including a
        // cancelled receiving future. It ends only when native work has ended.
        let mut connection = connection;
        let (runtime, selection) =
            browser_session_host::select_shared_cache_owner(&shared, lane.name(), &command, None)?;
        let url = guarded_service_tab_current_url(&command, &selection)?;
        admit(&lane, &selection, &command, &url)?;
        let client =
            match runtime.prepare_cache(selection.clone(), lane.clone(), command.clone(), marker) {
                Ok(client) => client,
                Err(error) => {
                    if matches!(
                        error.as_str(),
                        "broker_retained_worker_unavailable" | "broker_retained_worker_ended"
                    ) {
                        // The worker may still own in-flight endpoint I/O. Keep its
                        // native custody as well as the held publication marker.
                        connection.retain_unknown();
                    }
                    return Err(error);
                }
            };
        browser_session_host::select_shared_cache_owner(
            &shared,
            lane.name(),
            &command,
            Some(&selection),
        )?;
        lane.current_config()?;
        connection.release()?;
        Ok(
            json!({"url":client.observed_url(), "retainedCachePrepared":true,
            "serviceTabHandle":command["serviceTabHandle"]}),
        )
    })
    .await
    .map_err(|_| "retained_cache_prepare_join_failed")?;
    match result {
        Ok(data) => Ok((data, attempt)),
        Err(error) => Err(error),
    }
}
