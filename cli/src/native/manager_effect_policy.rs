//! Private, non-consuming policy evidence from an existing retained worker.
//! A successful inspection is neither an admission nor an effect allowance.

use std::collections::HashSet;
use std::fs::OpenOptions;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::action_runtime::runtime::DaemonState;
use super::network::DomainFilter;
use super::policy::{ActionPolicy, ConfirmActions, PolicyResult};

pub(crate) const REQUEST_SCHEMA: &str = "agent-browser.retained-manager-effect-policy-request.v1";
pub(crate) const RESPONSE_SCHEMA: &str = "agent-browser.retained-manager-effect-policy-result.v1";
pub(crate) const MAX_BYTES: usize = 65_536;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub schema_version: String,
    pub session_name: String,
    pub session_id: String,
    pub browser_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub target_id: String,
    pub service_name: String,
    pub agent_name: String,
    pub task_name: String,
    pub actions: Vec<String>,
    pub origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_lane_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_worker_generation: Option<String>,
}

impl Request {
    pub(crate) fn parse(value: serde_json::Value) -> Result<Self, String> {
        let request: Self =
            serde_json::from_value(value).map_err(|_| "manager_effect_policy_request_invalid")?;
        if request.schema_version != REQUEST_SCHEMA
            || [
                &request.session_name,
                &request.session_id,
                &request.browser_id,
                &request.profile_id,
                &request.tab_id,
                &request.target_id,
                &request.service_name,
                &request.agent_name,
                &request.task_name,
            ]
            .iter()
            .any(|value| {
                value.is_empty() || value.len() > 512 || value.chars().any(char::is_control)
            })
            || request.actions.is_empty()
            || request.actions.len() > 64
            || request.actions.iter().any(|action| {
                action.is_empty()
                    || action.len() > 96
                    || !action
                        .bytes()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
            })
            || request.origins.is_empty()
            || request.origins.len() > 8
        {
            return Err("manager_effect_policy_request_invalid".into());
        }
        if request.actions.iter().collect::<HashSet<_>>().len() != request.actions.len()
            || request.origins.iter().collect::<HashSet<_>>().len() != request.origins.len()
        {
            return Err("manager_effect_policy_request_invalid".into());
        }
        for origin in &request.origins {
            let url =
                url::Url::parse(origin).map_err(|_| "manager_effect_policy_origin_invalid")?;
            if origin.len() > 512
                || !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || url.path() != "/"
            {
                return Err("manager_effect_policy_origin_invalid".into());
            }
        }
        for generation in [
            &request.expected_lane_generation,
            &request.expected_worker_generation,
        ]
        .into_iter()
        .flatten()
        {
            uuid::Uuid::parse_str(generation)
                .map_err(|_| "manager_effect_policy_generation_invalid")?;
        }
        Ok(request)
    }
}

pub(crate) fn read_request(path: &Path) -> Result<Request, String> {
    Request::parse(read_private_value(path)?)
}

/// Shared owner-file validation only; callers still parse their own closed
/// request and choose an explicit operation. Reading never constructs a lane.
pub(crate) fn read_private_value(path: &Path) -> Result<serde_json::Value, String> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let mut file = options
        .open(path)
        .map_err(|_| "manager_effect_policy_private_request_unavailable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "manager_effect_policy_private_request_unavailable")?;
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err("manager_effect_policy_private_owner_file_required".into());
    }
    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Err("manager_effect_policy_request_invalid".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "manager_effect_policy_private_request_unavailable")?;
    if bytes.len() > MAX_BYTES {
        return Err("manager_effect_policy_request_invalid".into());
    }
    serde_json::from_slice(&bytes).map_err(|_| "manager_effect_policy_request_invalid".into())
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Decision {
    Allow,
    StagedConfirmation,
    SeparateConfirmationRequired,
    Deny,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActionDecision {
    pub action: String,
    pub decision: Decision,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OriginDecision {
    pub origin: String,
    pub allowed: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PolicyView {
    pub fingerprint_sha256: String,
    pub policy_object_present: bool,
    pub actions: Vec<ActionDecision>,
    pub origins: Vec<OriginDecision>,
    pub policy_allows_scope: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WorkerView {
    pub generation: String,
    pub browser_attached: bool,
    pub policy: PolicyView,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Evidence {
    pub schema_version: &'static str,
    pub request_sha256: String,
    pub scope: Request,
    pub host_pid: u32,
    pub observed_at_ms: i64,
    pub lane_generation: String,
    pub lane: PolicyView,
    pub worker: WorkerView,
    pub policy_allows_scope: bool,
    pub metadata_only: bool,
    pub admission_granted: bool,
    pub browser_currentness_qualified: bool,
    pub aggregate_allowance_granted: bool,
}

pub(crate) fn fingerprint(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_vec(value)
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
        .map_err(|_| "manager_effect_policy_encoding_failed".into())
}

/// Read only the already-existing primary formal document. Do not run the
/// store's transaction recovery, provider overlays, migration writes or locks.
pub(crate) fn formal_scope_stamp(request: &Request) -> Result<String, String> {
    use super::service_store::ServiceStateStore;
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = super::service_store::default_service_state_path()?;
    let store = super::service_store::JsonServiceStateStore::new(&path);
    if store.recovery_required() {
        return Err("manager_effect_policy_formal_state_unsettled".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options
        .open(&path)
        .map_err(|_| "manager_effect_policy_formal_state_unavailable")?;
    let metadata = file
        .metadata()
        .map_err(|_| "manager_effect_policy_formal_state_unavailable")?;
    if !metadata.is_file() || metadata.len() > 67_108_864 {
        return Err("manager_effect_policy_formal_state_unavailable".into());
    }
    #[cfg(unix)]
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err("manager_effect_policy_formal_state_unavailable".into());
    }
    let mut bytes = Vec::new();
    file.take(67_108_865)
        .read_to_end(&mut bytes)
        .map_err(|_| "manager_effect_policy_formal_state_unavailable")?;
    if bytes.len() > 67_108_864 {
        return Err("manager_effect_policy_formal_state_unavailable".into());
    }
    let raw =
        String::from_utf8(bytes).map_err(|_| "manager_effect_policy_formal_state_unavailable")?;
    let state = super::service_store::parse_service_state_json(raw, &path)
        .map_err(|_| "manager_effect_policy_formal_state_unavailable")?;
    let result = formal_scope_fingerprint(&state, request)?;
    if store.recovery_required() {
        return Err("manager_effect_policy_formal_state_unsettled".into());
    }
    Ok(result)
}

pub(crate) fn formal_scope_fingerprint(
    state: &super::service_model::ServiceState,
    request: &Request,
) -> Result<String, String> {
    let owner = state
        .sessions
        .get(&request.session_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let browser = state
        .browsers
        .get(&request.browser_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let tab = state
        .tabs
        .get(&request.tab_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    if owner.service_name.as_deref() != Some(&request.service_name)
        || owner.agent_name.as_deref() != Some(&request.agent_name)
        || owner.task_name.as_deref() != Some(&request.task_name)
        || owner.profile_id.as_deref() != Some(&request.profile_id)
        || !owner.browser_ids.contains(&request.browser_id)
        || !owner.tab_ids.contains(&request.tab_id)
        || browser.profile_id.as_deref() != Some(&request.profile_id)
        || !browser.active_session_ids.contains(&request.session_id)
        || tab.browser_id != request.browser_id
        || tab.target_id.as_deref() != Some(&request.target_id)
        || tab.session_id.as_deref() != Some(&request.session_id)
        || tab.owner_session_id.as_deref() != Some(&request.session_id)
    {
        return Err("manager_effect_policy_scope_changed".into());
    }
    // An expired lease can be inspected, never renewed or used by this route.
    fingerprint(&(owner, browser, tab))
}

/// The original native owner/resource join, shared by inspection and explicit
/// construction. It does not acquire a worker, grant a lease, or touch a page.
pub(crate) fn native_scope_fingerprint(
    state: &agent_browser_service_model::BrowserSessionState,
    request: &Request,
) -> Result<String, String> {
    let owner = state
        .sessions
        .get(&request.session_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let browser = state
        .browsers
        .get(&request.browser_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    let tab = state
        .tabs
        .get(&request.tab_id)
        .ok_or("manager_effect_policy_scope_unavailable")?;
    if owner.name != request.session_name
        || owner.browser_id != browser.id
        || owner.profile_id != request.profile_id
        || browser.profile_id != request.profile_id
        || tab.browser_id != browser.id
        || tab.session_id != owner.id
        || tab.target_id != request.target_id
        || !browser.active_session_ids.contains(&owner.id)
        || state.idle_closed_browsers.contains_key(&browser.id)
        || state
            .sessions
            .values()
            .filter(|session| session.name == owner.name)
            .count()
            != 1
    {
        return Err("manager_effect_policy_scope_changed".into());
    }
    fingerprint(&(owner, browser, tab))
}

fn view(
    policy: Option<&ActionPolicy>,
    confirm: Option<&ConfirmActions>,
    domains: Option<&DomainFilter>,
    request: &Request,
) -> Result<PolicyView, String> {
    let mut confirmations = confirm
        .map(|c| c.categories.iter().collect::<Vec<_>>())
        .unwrap_or_default();
    confirmations.sort();
    let fingerprint = serde_json::to_vec(&serde_json::json!({
        "policy":policy,"confirmations":confirmations,
        "domains":domains.map(|filter| &filter.allowed_domains)
    }))
    .map_err(|_| "manager_effect_policy_encoding_failed")?;
    let actions = request
        .actions
        .iter()
        .map(|action| {
            let staged = action == "task_authority_issue";
            let decision = match policy
                .map(|p| p.check(action))
                .unwrap_or(PolicyResult::Allow)
            {
                PolicyResult::Deny(_) => Decision::Deny,
                PolicyResult::RequiresConfirmation if !staged => {
                    Decision::SeparateConfirmationRequired
                }
                _ if !staged && confirm.is_some_and(|c| c.requires_confirmation(action)) => {
                    Decision::SeparateConfirmationRequired
                }
                PolicyResult::RequiresConfirmation => Decision::StagedConfirmation,
                _ => Decision::Allow,
            };
            ActionDecision {
                action: action.clone(),
                decision,
            }
        })
        .collect::<Vec<_>>();
    let origins = request
        .origins
        .iter()
        .map(|origin| OriginDecision {
            origin: origin.clone(),
            allowed: domains.is_none_or(|filter| filter.check_url(origin).is_ok()),
        })
        .collect::<Vec<_>>();
    let policy_allows_scope = origins.iter().all(|origin| origin.allowed)
        && actions.iter().all(|action| {
            matches!(
                action.decision,
                Decision::Allow | Decision::StagedConfirmation
            )
        });
    Ok(PolicyView {
        fingerprint_sha256: format!("{:x}", Sha256::digest(fingerprint)),
        policy_object_present: policy.is_some(),
        actions,
        origins,
        policy_allows_scope,
    })
}

/// Inputs come from the router's actual retained-lane witness, never request JSON.
pub(crate) fn inspect_lane(
    config: &crate::runtime_host::RuntimeLaneConfig,
    request: &Request,
) -> Result<PolicyView, String> {
    let policy = config
        .action_policy
        .as_deref()
        .map(ActionPolicy::load_metadata_snapshot)
        .transpose()?;
    // Preserve the lane guard's case-sensitive confirmation semantics.
    let confirm = config.confirm_actions.as_ref().map(|value| ConfirmActions {
        categories: value.split(',').map(|s| s.trim().to_string()).collect(),
    });
    let domains = config.allowed_domains.as_deref().map(DomainFilter::new);
    view(policy.as_ref(), confirm.as_ref(), domains.as_ref(), request)
}

/// Runs on the real retained browser actor without dispatching a browser action.
pub(crate) fn inspect_worker(state: &DaemonState, request: &Request) -> Result<WorkerView, String> {
    if !state.browser_session_manager_owned {
        return Err("manager_effect_policy_worker_unavailable".into());
    }
    if request
        .expected_worker_generation
        .as_ref()
        .is_some_and(|expected| expected != &state.effect_policy_generation)
    {
        return Err("manager_effect_policy_worker_changed".into());
    }
    let policy = state
        .policy
        .as_ref()
        .map(ActionPolicy::metadata_snapshot)
        .transpose()?;
    let domains = state
        .domain_filter
        .try_read()
        .map_err(|_| "manager_effect_policy_worker_busy")?;
    Ok(WorkerView {
        generation: state.effect_policy_generation.clone(),
        browser_attached: state.browser.is_some(),
        policy: view(
            policy.as_ref(),
            state.confirm_actions.as_ref(),
            domains.as_ref(),
            request,
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn isolated_worker() -> DaemonState {
        let guard = crate::test_utils::EnvGuard::new(&[
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
        ]);
        for key in [
            "AGENT_BROWSER_ACTION_POLICY",
            "AGENT_BROWSER_POLICY",
            "AGENT_BROWSER_CONFIRM_ACTIONS",
            "AGENT_BROWSER_ALLOWED_DOMAINS",
        ] {
            guard.remove(key);
        }
        DaemonState::new()
    }

    pub(crate) fn request() -> Request {
        Request::parse(serde_json::json!({
            "schemaVersion":REQUEST_SCHEMA,"sessionName":"fixture-lane","sessionId":"fixture-owner",
            "browserId":"fixture-browser","profileId":"fixture-profile","tabId":"fixture-tab",
            "targetId":"fixture-target","serviceName":"FixtureService","agentName":"fixture-agent",
            "taskName":"policy-check","actions":["evaluate","task_authority_issue","confirm","tab_handle_refresh"],
            "origins":["https://example.test"]
        })).unwrap()
    }

    #[test]
    fn manager_effect_policy_closed_request_rejects_executable_input_and_nonorigins() {
        let baseline = serde_json::to_value(request()).unwrap();
        for extra in [
            "expiresAtMs",
            "script",
            "capability",
            "aggregateAllowance",
            "scriptExecutionAllowed",
        ] {
            let mut invalid = baseline.clone();
            invalid[extra] = serde_json::json!(true);
            assert!(Request::parse(invalid).is_err(), "{extra}");
        }
        for origin in [
            "file:///tmp/public",
            "https://example.test/private",
            "https://user:pass@example.test",
            "https://example.test/?x=1",
        ] {
            let mut invalid = baseline.clone();
            invalid["origins"] = serde_json::json!([origin]);
            assert!(Request::parse(invalid).is_err(), "{origin}");
        }
        for actions in [
            serde_json::json!([]),
            serde_json::json!(["evaluate", "evaluate"]),
            serde_json::json!(["evaluate;click"]),
        ] {
            let mut invalid = baseline.clone();
            invalid["actions"] = actions;
            assert!(Request::parse(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn manager_effect_policy_private_file_rejects_links_public_mode_oversize_and_fifo() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = std::env::temp_dir().join(format!("policy-input-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("request.json");
        std::fs::write(&path, serde_json::to_vec(&request()).unwrap()).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(read_request(&path).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_request(&path).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = root.join("symlink");
        symlink(&path, &link).unwrap();
        assert!(read_request(&link).is_err());
        let hardlink = root.join("hardlink");
        std::fs::hard_link(&path, &hardlink).unwrap();
        assert!(read_request(&path).is_err());
        std::fs::remove_file(hardlink).unwrap();
        std::fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
        assert!(read_request(&path).is_err());
        let fifo = root.join("fifo");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        assert!(read_request(&fifo).is_err());
        assert!(ActionPolicy::load_metadata_snapshot(fifo.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manager_effect_policy_uses_worker_policy_not_permissive_caller_configuration() {
        let path = std::env::temp_dir().join(format!("policy-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(&path, r#"{"default":"allow","deny":["evaluate"]}"#).unwrap();
        let mut state = isolated_worker();
        state.browser_session_manager_owned = true;
        state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
        let request = request();
        let worker = inspect_worker(&state, &request).unwrap();
        let lane =
            inspect_lane(&crate::runtime_host::RuntimeLaneConfig::default(), &request).unwrap();
        assert!(lane.policy_allows_scope);
        assert!(!worker.policy.policy_allows_scope);
        assert_eq!(worker.policy.actions[0].decision, Decision::Deny);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn manager_effect_policy_reports_confirmation_domains_and_current_policy_drift() {
        let path = std::env::temp_dir().join(format!("policy-{}.json", uuid::Uuid::new_v4()));
        std::fs::write(
            &path,
            r#"{"default":"allow","confirm":["evaluate","task_authority_issue"]}"#,
        )
        .unwrap();
        let mut state = isolated_worker();
        state.browser_session_manager_owned = true;
        state.policy = Some(ActionPolicy::load(path.to_str().unwrap()).unwrap());
        let request = request();
        let before = inspect_worker(&state, &request).unwrap();
        assert_eq!(
            before.policy.actions[0].decision,
            Decision::SeparateConfirmationRequired
        );
        assert_eq!(
            before.policy.actions[1].decision,
            Decision::StagedConfirmation
        );
        std::fs::write(&path, r#"{"default":"allow"}"#).unwrap();
        let after = inspect_worker(&state, &request).unwrap();
        assert_eq!(before.generation, after.generation);
        assert_ne!(
            before.policy.fingerprint_sha256,
            after.policy.fingerprint_sha256
        );
        assert!(after.policy.policy_allows_scope);
        *state.domain_filter.blocking_write() = Some(DomainFilter::new("other.test"));
        assert!(
            !inspect_worker(&state, &request)
                .unwrap()
                .policy
                .policy_allows_scope
        );
        std::fs::remove_file(&path).unwrap();
        assert!(inspect_worker(&state, &request).is_err());
    }

    #[test]
    fn manager_effect_policy_refuses_bad_scope_and_changed_worker_without_grant() {
        let request = request();
        let mut state = isolated_worker();
        assert!(inspect_worker(&state, &request).is_err());
        state.browser_session_manager_owned = true;
        let mut changed = request.clone();
        changed.expected_worker_generation = Some(uuid::Uuid::new_v4().to_string());
        assert!(inspect_worker(&state, &changed).is_err());
        let mut invalid = serde_json::to_value(request).unwrap();
        invalid["scriptExecutionAllowed"] = serde_json::json!(true);
        assert!(Request::parse(invalid).is_err());
    }
}
