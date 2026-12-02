//! Retained-broker authority primitives adapted from agent-browser c78f7515.
//!
//! This module exposes no transport endpoint and grants no native custody.
//! The dispatcher must serialize all mutations for a ledger, require broker
//! authority, and provide current Source-owned session/target/URL evidence.
//! Release that serialization before awaiting CDP. Leave admitted outcomes
//! unfinalized when dispatch may have occurred but its result is unknown.
//! Extracted from task_authority.rs lines 1-1210, 1452-1889 and 2293-2624;
//! maintenance-only tombstone writers and unused request/configuration surfaces
//! are omitted. Stored tombstone and revocation formats remain closed.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use url::Url;

use super::policy::ActionConsequence;

const DEFAULT_EVIDENCE_RESERVATION_BYTES: u64 = 4096;
const LARGE_EVIDENCE_RESERVATION_BYTES: u64 = 65_536;
const MAX_ISSUED_AUTHORITY_TTL_SECONDS: u64 = 3_600;
const MAX_ISSUED_AUTHORITY_STEPS: usize = 100;
const TASK_AUTHORITY_CONFIRMATION_SCHEMA: &str = "agent-browser.task-authority-confirmation.v1";
const CONFIRMATION_TOMBSTONE_SEGMENT_CAPACITY: usize = 256;

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityEnvelope {
    pub id: String,
    pub task_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub allowed_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage: Option<TaskAuthorityLineage>,
    pub target_binding: TaskAuthorityTargetBinding,
    pub evidence_budget: TaskAuthorityEvidenceBudget,
    pub consequence_ceiling: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityLineage {
    pub reconciliation_id: String,
    pub predecessor_authority_id: String,
    pub predecessor_step_id: String,
    pub predecessor_step_index: u64,
    pub predecessor_command_id: String,
    pub predecessor_outcome_state: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityTargetBinding {
    pub target_id: String,
    pub initial_url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityEvidenceBudget {
    pub max_actions: u64,
    pub max_evidence_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityLedger {
    schema: String,
    authority_id: String,
    envelope_sha256: String,
    session_id: String,
    admitted_actions: u64,
    reserved_evidence_bytes: u64,
    #[serde(default)]
    next_step_index: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    step_receipts: Vec<TaskAuthorityStepReceipt>,
    updated_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityStepReceipt {
    step_id: String,
    step_index: u64,
    command_id: String,
    action: String,
    target_id: String,
    current_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_url: Option<String>,
    reserved_evidence_bytes: u64,
    admitted_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outcome: Option<TaskAuthorityStepOutcome>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityStepOutcome {
    state: String,
    success: bool,
    response_sha256: String,
    response_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    finalized_at: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityIssuer {
    pub kind: String,
    pub id: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityConfirmationTargetBinding {
    pub target_id: String,
    pub url: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityConfirmationRecord {
    schema: String,
    pub confirmation_id: String,
    pub session_id: String,
    pub action: String,
    pub consequence_class: String,
    pub target_binding: TaskAuthorityConfirmationTargetBinding,
    pub request_sha256: String,
    pub requested_by: TaskAuthorityIssuer,
    pub requested_at: String,
    pub expires_at: String,
    pub state: String,
    pub execution_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<TaskAuthorityIssuer>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalidation_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_success: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    command: Value,
}

impl TaskAuthorityConfirmationRecord {
    pub fn command(&self) -> &Value {
        &self.command
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct LegacyTaskAuthorityConfirmationTombstones {
    #[serde(default = "legacy_confirmation_tombstone_schema")]
    schema: String,
    #[serde(default)]
    confirmation_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

fn legacy_confirmation_tombstone_schema() -> String {
    "agent-browser.task-authority-confirmation-tombstones.v1".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityConfirmationTombstoneManifest {
    schema: String,
    segment_capacity: usize,
    segment_count: u64,
    confirmation_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_sha256: Option<String>,
    #[serde(default)]
    active_confirmation_ids: BTreeSet<String>,
    active_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

impl Default for TaskAuthorityConfirmationTombstoneManifest {
    fn default() -> Self {
        Self {
            schema: confirmation_tombstone_manifest_schema(),
            segment_capacity: CONFIRMATION_TOMBSTONE_SEGMENT_CAPACITY,
            segment_count: 0,
            confirmation_count: 0,
            head_sha256: None,
            active_confirmation_ids: BTreeSet::new(),
            active_sha256: format!("{:x}", Sha256::digest(b"[]")),
            updated_at: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityConfirmationTombstoneSegment {
    schema: String,
    index: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_sha256: Option<String>,
    confirmation_ids: Vec<String>,
    created_at: String,
}

#[derive(Debug, Clone)]
struct LoadedTaskAuthorityConfirmationTombstones {
    confirmation_ids: BTreeSet<String>,
}

fn confirmation_tombstone_manifest_schema() -> String {
    "agent-browser.task-authority-confirmation-tombstone-manifest.v2".to_string()
}

fn confirmation_tombstone_segment_schema() -> String {
    "agent-browser.task-authority-confirmation-tombstone-segment.v1".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityPlanStep {
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_bytes: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskAuthorityIssueRequest {
    pub task_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    pub expected_target_id: String,
    pub expected_url: String,
    pub issuer: TaskAuthorityIssuer,
    pub approval_reference: String,
    pub expires_in_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consequence_ceiling: Option<String>,
    pub steps: Vec<TaskAuthorityPlanStep>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityApprovedPlan {
    actions: Vec<String>,
    origins: Vec<String>,
    action_count: u64,
    evidence_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    steps: Vec<TaskAuthorityApprovedStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan_sha256: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityApprovedStep {
    step_id: String,
    index: u64,
    action: String,
    expected_current_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requested_url: Option<String>,
    evidence_bytes: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityRevocation {
    revoked_at: String,
    revoked_by: String,
    reason: String,
    #[serde(default)]
    target_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reconciliation: Option<TaskAuthorityReconciliation>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityReconciliation {
    reconciliation_id: String,
    request_sha256: String,
    predecessor_step_id: String,
    predecessor_step_index: u64,
    predecessor_command_id: String,
    predecessor_outcome_state: String,
    replacement_authority_id: String,
    state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    completed_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TaskAuthorityIssuanceRecord {
    schema: String,
    session_id: String,
    envelope: TaskAuthorityEnvelope,
    envelope_sha256: String,
    issuer: TaskAuthorityIssuer,
    approval_reference: String,
    approved_plan: TaskAuthorityApprovedPlan,
    issued_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revocation: Option<TaskAuthorityRevocation>,
}

#[derive(Debug, Clone)]
pub struct TaskAuthorityContext<'a> {
    pub session_id: &'a str,
    pub target_id: Option<&'a str>,
    pub url: Option<&'a str>,
    pub confirmed_authority_id: Option<&'a str>,
    pub require_authority: bool,
    pub ledger_root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskAuthorityAdmission {
    pub authority_id: String,
    pub envelope_sha256: String,
    pub consequence_ceiling: ActionConsequence,
    pub consequence: ActionConsequence,
    pub admitted_actions: u64,
    pub reserved_evidence_bytes: u64,
    pub expires_at: String,
    pub step_id: Option<String>,
    pub step_index: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskAuthorityDecision {
    NotPresent,
    Admitted(TaskAuthorityAdmission),
    RequiresConfirmation(TaskAuthorityAdmission),
}

pub fn task_authority_ledger_root() -> PathBuf {
    env::var_os("AGENT_BROWSER_TASK_AUTHORITY_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".agent-browser/task-authority")))
        .unwrap_or_else(|| PathBuf::from(".agent-browser/task-authority"))
}

fn safe_component(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

fn ledger_path(root: &Path, session_id: &str, authority_id: &str) -> PathBuf {
    root.join(safe_component(session_id))
        .join(format!("{}.json", safe_component(authority_id)))
}

fn issuance_path(root: &Path, session_id: &str, authority_id: &str) -> PathBuf {
    root.join(safe_component(session_id))
        .join(format!("{}.issuance.json", safe_component(authority_id)))
}

fn normalized_origin(value: &str) -> Result<String, String> {
    let parsed = Url::parse(value).map_err(|error| format!("Invalid authority URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Task authority permits only http or https origins, got '{}'",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .ok_or("Task authority URL has no host")?
        .to_ascii_lowercase();
    let mut origin = format!("{}://{}", parsed.scheme(), host);
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Ok(origin)
}

fn envelope_sha256(envelope: &TaskAuthorityEnvelope) -> Result<String, String> {
    let bytes = serde_json::to_vec(envelope)
        .map_err(|error| format!("Failed to serialize task authority: {error}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn approved_plan_sha256(steps: &[TaskAuthorityApprovedStep]) -> Result<String, String> {
    let bytes = serde_json::to_vec(steps)
        .map_err(|error| format!("Failed to serialize task authority plan: {error}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn normalized_url(value: &str) -> Result<String, String> {
    let mut parsed =
        Url::parse(value).map_err(|error| format!("Invalid authority URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "Task authority permits only http or https URLs, got '{}'",
            parsed.scheme()
        ));
    }
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

fn explicit_requested_url(cmd: &Value) -> Option<&str> {
    cmd.get("url").and_then(Value::as_str).or_else(|| {
        cmd.get("params")
            .and_then(|params| params.get("url"))
            .and_then(Value::as_str)
    })
}

fn requested_url<'a>(cmd: &'a Value, fallback: Option<&'a str>) -> Option<&'a str> {
    cmd.get("url")
        .and_then(Value::as_str)
        .or_else(|| {
            cmd.get("params")
                .and_then(|params| params.get("url"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            cmd.get("serviceTabHandle")
                .and_then(|handle| handle.get("url"))
                .and_then(Value::as_str)
        })
        .or(fallback)
}

fn default_evidence_reservation(action: &str) -> u64 {
    if matches!(
        action,
        "snapshot" | "content" | "read_page" | "screenshot" | "pdf"
    ) {
        LARGE_EVIDENCE_RESERVATION_BYTES
    } else {
        DEFAULT_EVIDENCE_RESERVATION_BYTES
    }
}

fn requested_consequence_ceiling(
    requested: Option<&str>,
) -> Result<(ActionConsequence, ActionConsequence), String> {
    let Some(requested) = requested else {
        return Ok((ActionConsequence::Navigation, ActionConsequence::ReadOnly));
    };
    let ceiling = ActionConsequence::parse(requested)
        .ok_or_else(|| format!("Invalid task authority consequenceCeiling '{requested}'"))?;
    if ceiling.authority_rank() > ActionConsequence::ScriptExecution.authority_rank() {
        return Err(format!(
            "Task authority consequenceCeiling '{}' exceeds the broker-issued maximum 'script_execution'",
            ceiling.as_str()
        ));
    }
    Ok((ceiling, ceiling))
}

fn evidence_reservation(cmd: &Value, action: &str) -> u64 {
    if let Some(explicit) = cmd.get("taskEvidenceBytes").and_then(Value::as_u64) {
        return explicit;
    }
    for field in ["maxReturnBytes", "maxTextBytes", "maxBodyBytes"] {
        if let Some(value) = cmd.get(field).and_then(Value::as_u64) {
            return value;
        }
    }
    default_evidence_reservation(action)
}

fn read_ledger(path: &Path) -> Result<Option<TaskAuthorityLedger>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)
        .map_err(|error| format!("Failed to read task authority ledger: {error}"))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Invalid task authority ledger: {error}"))
}

fn write_ledger(path: &Path, ledger: &TaskAuthorityLedger) -> Result<(), String> {
    write_private_json(path, ledger, "task authority ledger")
}

fn validate_ordered_ledger(
    ledger: &TaskAuthorityLedger,
    record: &TaskAuthorityIssuanceRecord,
) -> Result<(), String> {
    if ledger.schema != "agent-browser.task-authority-ledger.v2"
        || ledger.next_step_index
            != u64::try_from(ledger.step_receipts.len())
                .map_err(|_| "Task authority receipt count overflow")?
        || ledger.admitted_actions != ledger.next_step_index
    {
        return Err("Task authority ordered ledger cursor is invalid".to_string());
    }
    let mut evidence_bytes = 0u64;
    let mut command_ids = BTreeSet::new();
    for (index, receipt) in ledger.step_receipts.iter().enumerate() {
        let step = record
            .approved_plan
            .steps
            .get(index)
            .ok_or("Task authority ordered ledger exceeds the approved plan")?;
        if receipt.step_id != step.step_id
            || receipt.step_index != step.index
            || receipt.action != step.action
            || receipt.target_id != record.envelope.target_binding.target_id
            || receipt.current_url != step.expected_current_url
            || receipt.requested_url != step.requested_url
            || receipt.reserved_evidence_bytes != step.evidence_bytes
            || receipt.command_id.is_empty()
            || !command_ids.insert(receipt.command_id.clone())
        {
            return Err("Task authority ordered ledger receipt is invalid".to_string());
        }
        if let Some(outcome) = receipt.outcome.as_ref() {
            if !matches!(outcome.state.as_str(), "completed" | "failed")
                || outcome.success != (outcome.state == "completed")
                || outcome.response_bytes == 0
                || outcome.response_sha256.len() != 64
                || !outcome
                    .response_sha256
                    .chars()
                    .all(|value| value.is_ascii_hexdigit())
                || DateTime::parse_from_rfc3339(&outcome.finalized_at).is_err()
                || outcome
                    .target_id
                    .as_deref()
                    .is_some_and(|value| value != receipt.target_id)
                || outcome.url.as_deref().map(normalized_url).transpose()? != outcome.url
            {
                return Err("Task authority ordered ledger outcome is invalid".to_string());
            }
        }
        evidence_bytes = evidence_bytes
            .checked_add(receipt.reserved_evidence_bytes)
            .ok_or("Task authority ordered ledger evidence overflow")?;
    }
    if ledger.reserved_evidence_bytes != evidence_bytes {
        return Err("Task authority ordered ledger evidence total is invalid".to_string());
    }
    Ok(())
}

/// Publish before returning: callers must not dispatch an effect until both
/// the complete file and its containing directory have reached stable storage.
/// A publication error can leave private evidence and is not a replay grant.
fn write_private_json<T: Serialize>(path: &Path, value: &T, label: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or("Task authority ledger path has no parent")?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create {label} directory: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("Failed to secure {label} directory: {error}"))?;
    }
    let temporary = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("authority"),
        uuid::Uuid::new_v4()
    ));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| format!("Failed to serialize {label}: {error}"))?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("Failed to stage {label}: {error}"))?;
    file.write_all(&bytes)
        .map_err(|error| format!("Failed to write staged {label}: {error}"))?;
    file.sync_all()
        .map_err(|error| format!("Failed to sync staged {label}: {error}"))?;
    drop(file);
    fs::rename(&temporary, path).map_err(|error| format!("Failed to publish {label}: {error}"))?;
    let directory = fs::File::open(parent)
        .map_err(|error| format!("Failed to open published {label} directory: {error}"))?;
    directory
        .sync_all()
        .map_err(|error| format!("Failed to sync published {label} directory: {error}"))
}

fn confirmation_root(root: &Path, session_id: &str) -> PathBuf {
    root.join(safe_component(session_id)).join("confirmations")
}

fn pending_confirmation_path(root: &Path, session_id: &str) -> PathBuf {
    confirmation_root(root, session_id).join("pending.json")
}

fn terminal_confirmation_path(root: &Path, session_id: &str, confirmation_id: &str) -> PathBuf {
    confirmation_root(root, session_id)
        .join("receipts")
        .join(format!("{}.json", safe_component(confirmation_id)))
}

fn confirmation_tombstones_path(root: &Path, session_id: &str) -> PathBuf {
    confirmation_root(root, session_id).join("retired-ids.json")
}

fn confirmation_tombstone_segment_path(root: &Path, session_id: &str, index: u64) -> PathBuf {
    confirmation_root(root, session_id)
        .join("retired-id-segments")
        .join(format!("{index:020}.json"))
}

fn confirmation_tombstone_segment_sha256(
    segment: &TaskAuthorityConfirmationTombstoneSegment,
) -> Result<String, String> {
    let bytes = serde_json::to_vec(segment)
        .map_err(|error| format!("Failed to serialize confirmation tombstone segment: {error}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn confirmation_tombstone_active_sha256(
    confirmation_ids: &BTreeSet<String>,
) -> Result<String, String> {
    let bytes = serde_json::to_vec(confirmation_ids)
        .map_err(|error| format!("Failed to serialize active confirmation tombstones: {error}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn load_confirmation_tombstones(
    root: &Path,
    session_id: &str,
) -> Result<LoadedTaskAuthorityConfirmationTombstones, String> {
    let path = confirmation_tombstones_path(root, session_id);
    if !path.exists() {
        return Ok(LoadedTaskAuthorityConfirmationTombstones {
            confirmation_ids: BTreeSet::new(),
        });
    }
    let text = fs::read_to_string(&path).map_err(|error| {
        format!("Failed to read task authority confirmation tombstones: {error}")
    })?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("Invalid task authority confirmation tombstones: {error}"))?;
    let schema = value.get("schema").and_then(Value::as_str).unwrap_or("");
    if schema == legacy_confirmation_tombstone_schema() {
        let legacy: LegacyTaskAuthorityConfirmationTombstones = serde_json::from_value(value)
            .map_err(|error| format!("Invalid legacy confirmation tombstones: {error}"))?;
        return Ok(LoadedTaskAuthorityConfirmationTombstones {
            confirmation_ids: legacy.confirmation_ids,
        });
    }
    let manifest: TaskAuthorityConfirmationTombstoneManifest = serde_json::from_value(value)
        .map_err(|error| format!("Invalid confirmation tombstone manifest: {error}"))?;
    if manifest.schema != confirmation_tombstone_manifest_schema()
        || manifest.segment_capacity != CONFIRMATION_TOMBSTONE_SEGMENT_CAPACITY
        || manifest.active_confirmation_ids.len() > manifest.segment_capacity
        || manifest.active_sha256
            != confirmation_tombstone_active_sha256(&manifest.active_confirmation_ids)?
    {
        return Err("Task authority confirmation tombstone ledger is invalid".to_string());
    }
    let mut confirmation_ids = BTreeSet::new();
    let mut previous_sha256 = None;
    for index in 0..manifest.segment_count {
        let segment_path = confirmation_tombstone_segment_path(root, session_id, index);
        let segment_text = fs::read_to_string(&segment_path).map_err(|error| {
            format!("Failed to read confirmation tombstone segment {index}: {error}")
        })?;
        let segment: TaskAuthorityConfirmationTombstoneSegment =
            serde_json::from_str(&segment_text).map_err(|error| {
                format!("Invalid confirmation tombstone segment {index}: {error}")
            })?;
        if segment.schema != confirmation_tombstone_segment_schema()
            || segment.index != index
            || segment.previous_sha256 != previous_sha256
            || segment.confirmation_ids.is_empty()
            || segment.confirmation_ids.len() > manifest.segment_capacity
        {
            return Err(format!(
                "Task authority confirmation tombstone segment {index} failed closed"
            ));
        }
        for confirmation_id in &segment.confirmation_ids {
            if confirmation_id.trim().is_empty()
                || !confirmation_ids.insert(confirmation_id.clone())
            {
                return Err(format!(
                    "Task authority confirmation tombstone segment {index} contains invalid or duplicate IDs"
                ));
            }
        }
        previous_sha256 = Some(confirmation_tombstone_segment_sha256(&segment)?);
    }
    if manifest.head_sha256 != previous_sha256 {
        return Err("Task authority confirmation tombstone head digest is invalid".to_string());
    }
    for confirmation_id in &manifest.active_confirmation_ids {
        if confirmation_id.trim().is_empty() || !confirmation_ids.insert(confirmation_id.clone()) {
            return Err(
                "Task authority confirmation tombstone manifest contains invalid or duplicate IDs"
                    .to_string(),
            );
        }
    }
    if u64::try_from(confirmation_ids.len()).ok() != Some(manifest.confirmation_count) {
        return Err("Task authority confirmation tombstone count is invalid".to_string());
    }
    Ok(LoadedTaskAuthorityConfirmationTombstones { confirmation_ids })
}

fn confirmation_request_sha256(command: &Value) -> Result<String, String> {
    let bytes = serde_json::to_vec(command)
        .map_err(|error| format!("Failed to serialize task authority confirmation: {error}"))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn task_authority_confirmation_requester(
    action: &str,
    command: &Value,
) -> Result<TaskAuthorityIssuer, String> {
    if action == "task_authority_revoke" {
        let id = command
            .get("revokedBy")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or("Task authority revoke confirmation requires revokedBy")?;
        return Ok(TaskAuthorityIssuer {
            kind: "operator".to_string(),
            id: id.to_string(),
        });
    }
    serde_json::from_value(
        command
            .get("request")
            .and_then(|request| request.get("issuer"))
            .cloned()
            .ok_or("Task authority confirmation request requires issuer")?,
    )
    .map_err(|error| format!("Invalid task authority confirmation issuer: {error}"))
}

fn validate_confirmation_record(
    record: &TaskAuthorityConfirmationRecord,
    session_id: &str,
) -> Result<(), String> {
    if record.schema != TASK_AUTHORITY_CONFIRMATION_SCHEMA
        || record.session_id != session_id
        || !matches!(
            record.action.as_str(),
            "task_authority_issue" | "task_authority_reconcile" | "task_authority_revoke"
        )
        || record.command.get("action").and_then(Value::as_str) != Some(record.action.as_str())
        || record.request_sha256.len() != 64
        || !record
            .request_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
        || confirmation_request_sha256(&record.command)? != record.request_sha256
        || record.confirmation_id.trim().is_empty()
        || record.target_binding.target_id.trim().is_empty()
        || record.target_binding.url.trim().is_empty()
        || DateTime::parse_from_rfc3339(&record.requested_at).is_err()
        || DateTime::parse_from_rfc3339(&record.expires_at).is_err()
    {
        return Err("Task authority confirmation record is invalid".to_string());
    }
    Ok(())
}

fn read_confirmation_record(
    path: &Path,
    session_id: &str,
) -> Result<Option<TaskAuthorityConfirmationRecord>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)
        .map_err(|error| format!("Failed to read task authority confirmation: {error}"))?;
    let record: TaskAuthorityConfirmationRecord = serde_json::from_str(&text)
        .map_err(|error| format!("Invalid task authority confirmation: {error}"))?;
    validate_confirmation_record(&record, session_id)?;
    Ok(Some(record))
}

fn archive_confirmation(
    root: &Path,
    record: &TaskAuthorityConfirmationRecord,
) -> Result<(), String> {
    let terminal = terminal_confirmation_path(root, &record.session_id, &record.confirmation_id);
    if let Some(existing) = read_confirmation_record(&terminal, &record.session_id)? {
        if existing == *record {
            return Ok(());
        }
        return Err(
            "Task authority confirmation already has a different decision receipt".to_string(),
        );
    }
    write_private_json(&terminal, record, "task authority confirmation receipt")
}

fn remove_pending_confirmation(root: &Path, session_id: &str) -> Result<(), String> {
    let path = pending_confirmation_path(root, session_id);
    if path.exists() {
        fs::remove_file(path)
            .map_err(|error| format!("Failed to consume task authority confirmation: {error}"))?;
    }
    Ok(())
}

fn expire_pending_confirmation(
    root: &Path,
    mut record: TaskAuthorityConfirmationRecord,
) -> Result<(), String> {
    record.state = "expired".to_string();
    record.execution_state = "not_dispatched".to_string();
    record.invalidation_reason = Some("confirmation expired before decision".to_string());
    archive_confirmation(root, &record)?;
    remove_pending_confirmation(root, &record.session_id)
}

/// Persist one private, exact-session task-authority control confirmation.
/// Arbitrary browser actions are intentionally excluded from this ledger.
pub struct StageTaskAuthorityConfirmation<'a> {
    pub root: &'a Path,
    pub session_id: &'a str,
    pub confirmation_id: &'a str,
    pub action: &'a str,
    pub consequence_class: &'a str,
    pub command: &'a Value,
    pub target_id: &'a str,
    pub url: &'a str,
    pub ttl_seconds: u64,
}

pub fn stage_task_authority_confirmation(
    input: StageTaskAuthorityConfirmation<'_>,
) -> Result<TaskAuthorityConfirmationRecord, String> {
    let StageTaskAuthorityConfirmation {
        root,
        session_id,
        confirmation_id,
        action,
        consequence_class,
        command,
        target_id,
        url,
        ttl_seconds,
    } = input;
    if !matches!(
        action,
        "task_authority_issue" | "task_authority_reconcile" | "task_authority_revoke"
    ) || ttl_seconds == 0
    {
        return Err("Only bounded task authority control confirmations are durable".to_string());
    }
    if terminal_confirmation_path(root, session_id, confirmation_id).exists()
        || load_confirmation_tombstones(root, session_id)?
            .confirmation_ids
            .contains(confirmation_id)
    {
        return Err("Task authority confirmation ID already has a terminal receipt".to_string());
    }
    if let Some(existing) =
        read_confirmation_record(&pending_confirmation_path(root, session_id), session_id)?
    {
        let expires_at = DateTime::parse_from_rfc3339(&existing.expires_at)
            .map_err(|error| format!("Invalid task authority confirmation expiry: {error}"))?
            .with_timezone(&Utc);
        if Utc::now() < expires_at {
            return Err(format!(
                "Confirmation '{}' for action '{}' is still pending",
                existing.confirmation_id, existing.action
            ));
        }
        expire_pending_confirmation(root, existing)?;
    }
    let requested_at = Utc::now();
    let expires_at = requested_at
        + chrono::Duration::seconds(
            i64::try_from(ttl_seconds).map_err(|_| "Confirmation TTL overflow")?,
        );
    let record = TaskAuthorityConfirmationRecord {
        schema: TASK_AUTHORITY_CONFIRMATION_SCHEMA.to_string(),
        confirmation_id: confirmation_id.to_string(),
        session_id: session_id.to_string(),
        action: action.to_string(),
        consequence_class: consequence_class.to_string(),
        target_binding: TaskAuthorityConfirmationTargetBinding {
            target_id: target_id.to_string(),
            url: url.to_string(),
        },
        request_sha256: confirmation_request_sha256(command)?,
        requested_by: task_authority_confirmation_requester(action, command)?,
        requested_at: requested_at.to_rfc3339(),
        expires_at: expires_at.to_rfc3339(),
        state: "pending".to_string(),
        execution_state: "not_dispatched".to_string(),
        decided_by: None,
        decided_at: None,
        decision: None,
        invalidation_reason: None,
        result_sha256: None,
        result_success: None,
        completed_at: None,
        command: command.clone(),
    };
    validate_confirmation_record(&record, session_id)?;
    write_private_json(
        &pending_confirmation_path(root, session_id),
        &record,
        "task authority pending confirmation",
    )?;
    Ok(record)
}

pub fn load_task_authority_pending_confirmation(
    root: &Path,
    session_id: &str,
) -> Result<Option<TaskAuthorityConfirmationRecord>, String> {
    let record =
        read_confirmation_record(&pending_confirmation_path(root, session_id), session_id)?;
    let Some(record) = record else {
        return Ok(None);
    };
    let terminal = terminal_confirmation_path(root, session_id, &record.confirmation_id);
    if terminal.exists() {
        remove_pending_confirmation(root, session_id)?;
        return Ok(None);
    }
    Ok(Some(record))
}

pub fn active_task_authority_pending_confirmation(
    root: &Path,
    session_id: &str,
) -> Result<Option<TaskAuthorityConfirmationRecord>, String> {
    let Some(record) = load_task_authority_pending_confirmation(root, session_id)? else {
        return Ok(None);
    };
    let expires_at = DateTime::parse_from_rfc3339(&record.expires_at)
        .map_err(|error| format!("Invalid task authority confirmation expiry: {error}"))?
        .with_timezone(&Utc);
    if Utc::now() >= expires_at {
        expire_pending_confirmation(root, record)?;
        return Ok(None);
    }
    Ok(Some(record))
}

/// Commit a single-use decision before dispatch. Every mismatch consumes and
/// archives the pending record so callers cannot probe or replay it.
pub struct DecideTaskAuthorityConfirmation<'a> {
    pub root: &'a Path,
    pub session_id: &'a str,
    pub confirmation_id: &'a str,
    pub expected_action: &'a str,
    pub decision: &'a str,
    pub decided_by: TaskAuthorityIssuer,
    pub target_id: Option<&'a str>,
    pub url: Option<&'a str>,
}

pub fn decide_task_authority_confirmation(
    input: DecideTaskAuthorityConfirmation<'_>,
) -> Result<TaskAuthorityConfirmationRecord, String> {
    let DecideTaskAuthorityConfirmation {
        root,
        session_id,
        confirmation_id,
        expected_action,
        decision,
        decided_by,
        target_id,
        url,
    } = input;
    if !matches!(decision, "confirm" | "deny")
        || decided_by.id.trim().is_empty()
        || !matches!(decided_by.kind.as_str(), "operator" | "service")
    {
        return Err("Task authority confirmation requires a valid decision actor".to_string());
    }
    let mut record = load_task_authority_pending_confirmation(root, session_id)?
        .ok_or("No pending task authority confirmation")?;
    let expires_at = DateTime::parse_from_rfc3339(&record.expires_at)
        .map_err(|error| format!("Invalid task authority confirmation expiry: {error}"))?
        .with_timezone(&Utc);
    let mismatch = if Utc::now() >= expires_at {
        Some("confirmation expired before decision".to_string())
    } else if record.confirmation_id != confirmation_id {
        Some("confirmation ID mismatch".to_string())
    } else if record.action != expected_action {
        Some("confirmation action mismatch".to_string())
    } else if record.requested_by != decided_by {
        Some("confirmation decision actor mismatch".to_string())
    } else if decision == "confirm" && record.target_binding.target_id != target_id.unwrap_or("") {
        Some("confirmation target changed before decision".to_string())
    } else if decision == "confirm" && record.target_binding.url != url.unwrap_or("") {
        Some("confirmation URL changed before decision".to_string())
    } else if confirmation_request_sha256(&record.command)? != record.request_sha256 {
        Some("confirmation request digest changed before decision".to_string())
    } else {
        None
    };
    if let Some(reason) = mismatch {
        record.state = if reason.starts_with("confirmation expired") {
            "expired".to_string()
        } else {
            "invalidated".to_string()
        };
        record.invalidation_reason = Some(reason.clone());
        archive_confirmation(root, &record)?;
        remove_pending_confirmation(root, session_id)?;
        return Err(format!(
            "Task authority confirmation failed closed: {reason}"
        ));
    }
    record.decision = Some(decision.to_string());
    record.decided_by = Some(decided_by);
    record.decided_at = Some(Utc::now().to_rfc3339());
    record.state = if decision == "confirm" {
        "confirmed".to_string()
    } else {
        "denied".to_string()
    };
    record.execution_state = if decision == "confirm" {
        "dispatched".to_string()
    } else {
        "not_dispatched".to_string()
    };
    archive_confirmation(root, &record)?;
    remove_pending_confirmation(root, session_id)?;
    Ok(record)
}

pub fn finalize_task_authority_confirmation(
    root: &Path,
    record: &TaskAuthorityConfirmationRecord,
    result: &Value,
) -> Result<(), String> {
    let path = terminal_confirmation_path(root, &record.session_id, &record.confirmation_id);
    let existing = read_confirmation_record(&path, &record.session_id)?
        .ok_or("Task authority confirmation decision receipt disappeared before finalization")?;
    if existing != *record {
        return Err(
            "Task authority confirmation decision receipt changed before finalization".to_string(),
        );
    }
    let mut completed = record.clone();
    let bytes = serde_json::to_vec(result)
        .map_err(|error| format!("Failed to serialize confirmation result: {error}"))?;
    completed.result_sha256 = Some(format!("{:x}", Sha256::digest(&bytes)));
    completed.result_success = result.get("success").and_then(Value::as_bool);
    completed.execution_state = if completed.result_success == Some(true) {
        "completed".to_string()
    } else {
        "failed".to_string()
    };
    completed.completed_at = Some(Utc::now().to_rfc3339());
    write_private_json(&path, &completed, "task authority confirmation receipt")
}

fn require_label(cmd: &Value, field: &str, expected: &str) -> Result<(), String> {
    let actual = cmd
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Task authority requires top-level {field}"))?;
    if actual != expected {
        return Err(format!(
            "Task authority {field} mismatch: expected '{expected}', got '{actual}'"
        ));
    }
    Ok(())
}

fn read_issuance(path: &Path) -> Result<Option<TaskAuthorityIssuanceRecord>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)
        .map_err(|error| format!("Failed to read task authority issuance: {error}"))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| format!("Invalid task authority issuance: {error}"))
}

fn authority_status_receipt(
    record: &TaskAuthorityIssuanceRecord,
    ledger: Option<&TaskAuthorityLedger>,
) -> Result<Value, String> {
    if envelope_sha256(&record.envelope)? != record.envelope_sha256 {
        return Err("Task authority issuance envelope hash is invalid".to_string());
    }
    if record.schema == "agent-browser.task-authority-issuance.v2" {
        if record.approved_plan.steps.is_empty() {
            return Err("Task authority ordered plan is empty".to_string());
        }
        let plan_sha256 = approved_plan_sha256(&record.approved_plan.steps)?;
        if record.approved_plan.plan_sha256.as_deref() != Some(plan_sha256.as_str())
            || record.envelope.plan_sha256.as_deref() != Some(plan_sha256.as_str())
        {
            return Err("Task authority issuance plan hash is invalid".to_string());
        }
        if let Some(ledger) = ledger {
            validate_ordered_ledger(ledger, record)?;
        }
    }
    let admitted_actions = ledger.map(|value| value.admitted_actions).unwrap_or(0);
    let reserved_evidence_bytes = ledger
        .map(|value| value.reserved_evidence_bytes)
        .unwrap_or(0);
    let max_actions = record.envelope.evidence_budget.max_actions;
    let max_evidence_bytes = record.envelope.evidence_budget.max_evidence_bytes;
    let expires_at = DateTime::parse_from_rfc3339(&record.envelope.expires_at)
        .map_err(|error| format!("Invalid issued task authority expiry: {error}"))?;
    let expired = expires_at.with_timezone(&Utc) <= Utc::now();
    let exhausted =
        admitted_actions >= max_actions || reserved_evidence_bytes >= max_evidence_bytes;
    let state = if record.revocation.is_some() {
        "revoked"
    } else if expired {
        "expired"
    } else if exhausted {
        "exhausted"
    } else {
        "active"
    };
    let next_step_index = ledger.map(|value| value.next_step_index).unwrap_or(0);
    let next_step = record
        .approved_plan
        .steps
        .get(usize::try_from(next_step_index).unwrap_or(usize::MAX));
    let step_receipts = ledger
        .map(|value| value.step_receipts.clone())
        .unwrap_or_default();
    let step_outcomes = step_receipts
        .iter()
        .map(|receipt| {
            let mut value = serde_json::to_value(receipt)
                .expect("task authority step receipt serialization must succeed");
            if receipt.outcome.is_none() {
                value["outcome"] = json!({
                    "state": "indeterminate",
                    "success": Value::Null,
                    "reason": "admitted_without_durable_terminal_outcome"
                });
            }
            value
        })
        .collect::<Vec<_>>();
    let completed_steps = step_outcomes
        .iter()
        .filter(|value| value["outcome"]["state"] == "completed")
        .cloned()
        .collect::<Vec<_>>();
    let failed_steps = step_outcomes
        .iter()
        .filter(|value| value["outcome"]["state"] == "failed")
        .cloned()
        .collect::<Vec<_>>();
    let indeterminate_steps = step_outcomes
        .iter()
        .filter(|value| value["outcome"]["state"] == "indeterminate")
        .cloned()
        .collect::<Vec<_>>();
    let completed_count = completed_steps.len();
    let failed_count = failed_steps.len();
    let indeterminate_count = indeterminate_steps.len();
    Ok(json!({
        "schema": "agent-browser.task-authority-status.v1",
        "id": record.envelope.id,
        "sessionId": record.session_id,
        "state": state,
        "usable": state == "active",
        "envelope": record.envelope,
        "envelopeSha256": record.envelope_sha256,
        "issuer": record.issuer,
        "approvalReference": record.approval_reference,
        "approvedPlan": record.approved_plan,
        "issuedAt": record.issued_at,
        "revocation": record.revocation,
        "usage": {
            "admittedActions": admitted_actions,
            "maxActions": max_actions,
            "remainingActions": max_actions.saturating_sub(admitted_actions),
            "reservedEvidenceBytes": reserved_evidence_bytes,
            "maxEvidenceBytes": max_evidence_bytes,
            "remainingEvidenceBytes": max_evidence_bytes.saturating_sub(reserved_evidence_bytes),
            "ledgerUpdatedAt": ledger.map(|value| value.updated_at.clone()),
            "nextStepIndex": next_step_index,
            "nextStep": next_step,
            "admittedSteps": step_receipts,
            "stepOutcomes": step_outcomes,
            "completedSteps": completed_steps,
            "failedSteps": failed_steps,
            "indeterminateSteps": indeterminate_steps,
            "outcomeSummary": {
                "completed": completed_count,
                "failed": failed_count,
                "indeterminate": indeterminate_count,
            },
            "remainingSteps": record.approved_plan.steps.len().saturating_sub(next_step_index as usize),
        },
    }))
}

/// Durably classify one already-admitted ordered step before its response is
/// published. An admitted receipt without this terminal outcome is projected
/// as indeterminate after restart and remains consumed; callers must replan
/// rather than replay it.
pub fn finalize_task_authority_step(
    cmd: &Value,
    context: &TaskAuthorityContext<'_>,
    response: &Value,
) -> Result<(), String> {
    let Some(raw_authority) = cmd.get("taskAuthority") else {
        return Ok(());
    };
    let authority: TaskAuthorityEnvelope = serde_json::from_value(raw_authority.clone())
        .map_err(|error| format!("Invalid taskAuthority envelope: {error}"))?;
    let step_id = cmd
        .get("taskStepId")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("Task authority outcome requires top-level taskStepId")?;
    let command_id = cmd
        .get("id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or("Task authority outcome requires a top-level command id")?;
    let issuance = read_issuance(&issuance_path(
        &context.ledger_root,
        context.session_id,
        &authority.id,
    ))?
    .ok_or_else(|| {
        format!(
            "Task authority '{}' was not issued by this broker",
            authority.id
        )
    })?;
    if issuance.schema != "agent-browser.task-authority-issuance.v2"
        || issuance.session_id != context.session_id
        || issuance.envelope != authority
        || issuance.envelope_sha256 != envelope_sha256(&authority)?
        || issuance.revocation.is_some()
    {
        return Err("Task authority outcome issuance identity is invalid".to_string());
    }
    let path = ledger_path(&context.ledger_root, context.session_id, &authority.id);
    let mut ledger =
        read_ledger(&path)?.ok_or("Task authority outcome has no durable admission ledger")?;
    validate_ordered_ledger(&ledger, &issuance)?;
    let receipt = ledger
        .step_receipts
        .iter_mut()
        .find(|receipt| receipt.step_id == step_id && receipt.command_id == command_id)
        .ok_or_else(|| {
            format!(
                "Task authority outcome does not match admitted step '{}' and command '{}'",
                step_id, command_id
            )
        })?;
    let response_bytes = serde_json::to_vec(response)
        .map_err(|error| format!("Failed to serialize task authority outcome: {error}"))?;
    let success = response
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let outcome = TaskAuthorityStepOutcome {
        state: if success { "completed" } else { "failed" }.to_string(),
        success,
        response_sha256: format!("{:x}", Sha256::digest(&response_bytes)),
        response_bytes: u64::try_from(response_bytes.len())
            .map_err(|_| "Task authority outcome response size overflow")?,
        target_id: context.target_id.map(str::to_string),
        url: context.url.map(normalized_url).transpose()?,
        finalized_at: Utc::now().to_rfc3339(),
    };
    if let Some(existing) = receipt.outcome.as_ref() {
        let same_terminal_evidence = existing.state == outcome.state
            && existing.success == outcome.success
            && existing.response_sha256 == outcome.response_sha256
            && existing.response_bytes == outcome.response_bytes
            && existing.target_id == outcome.target_id
            && existing.url == outcome.url;
        if same_terminal_evidence {
            return Ok(());
        }
        return Err(format!(
            "Task authority step '{}' already has a conflicting terminal outcome",
            step_id
        ));
    }
    receipt.outcome = Some(outcome);
    ledger.updated_at = Utc::now().to_rfc3339();
    write_ledger(&path, &ledger)
}

/// Mint an immutable authority from bounded plan steps and the exact active
/// target observed by the broker. This initial issuer intentionally permits
/// only read and navigation actions; navigation remains above the read-only
/// consequence ceiling and therefore requires a fresh target confirmation.
pub fn issue_task_authority(
    raw_request: &Value,
    session_id: &str,
    target_id: &str,
    current_url: &str,
    root: &Path,
) -> Result<Value, String> {
    issue_task_authority_with_identity(
        raw_request,
        session_id,
        target_id,
        current_url,
        root,
        None,
        None,
    )
}

fn issue_task_authority_with_identity(
    raw_request: &Value,
    session_id: &str,
    target_id: &str,
    current_url: &str,
    root: &Path,
    authority_id: Option<String>,
    lineage: Option<TaskAuthorityLineage>,
) -> Result<Value, String> {
    let request: TaskAuthorityIssueRequest = serde_json::from_value(raw_request.clone())
        .map_err(|error| format!("Invalid task authority issue request: {error}"))?;
    if request.task_name.trim().is_empty()
        || request.expected_target_id.trim().is_empty()
        || request.expected_url.trim().is_empty()
    {
        return Err(
            "Task authority issue requires taskName, expectedTargetId, and expectedUrl".to_string(),
        );
    }
    if request.expected_target_id != target_id || request.expected_url != current_url {
        return Err(format!(
            "Task authority issue target changed: expected '{}' at '{}', got '{}' at '{}'",
            request.expected_target_id, request.expected_url, target_id, current_url
        ));
    }
    if !matches!(request.issuer.kind.as_str(), "operator" | "service")
        || request.issuer.id.trim().is_empty()
        || request.approval_reference.trim().is_empty()
    {
        return Err(
            "Task authority issue requires operator or service issuer id and approvalReference"
                .to_string(),
        );
    }
    if request.expires_in_seconds == 0
        || request.expires_in_seconds > MAX_ISSUED_AUTHORITY_TTL_SECONDS
    {
        return Err(format!(
            "Task authority expiresInSeconds must be between 1 and {MAX_ISSUED_AUTHORITY_TTL_SECONDS}"
        ));
    }
    if request.steps.is_empty() || request.steps.len() > MAX_ISSUED_AUTHORITY_STEPS {
        return Err(format!(
            "Task authority steps must contain between 1 and {MAX_ISSUED_AUTHORITY_STEPS} entries"
        ));
    }

    let (plan_consequence_ceiling, envelope_consequence_ceiling) =
        requested_consequence_ceiling(request.consequence_ceiling.as_deref())?;

    let authority_id =
        authority_id.unwrap_or_else(|| format!("authority-{}", uuid::Uuid::new_v4()));
    let mut actions = BTreeSet::new();
    let mut origins = BTreeSet::from([normalized_origin(current_url)?]);
    let mut evidence_bytes = 0u64;
    let mut approved_steps = Vec::with_capacity(request.steps.len());
    let mut expected_current_url = normalized_url(current_url)?;
    for (index, step) in request.steps.iter().enumerate() {
        let action = step.action.trim();
        if action.is_empty() {
            return Err("Task authority plan action must be non-empty".to_string());
        }
        let consequence = super::policy::action_consequence(action);
        if consequence.authority_rank() > plan_consequence_ceiling.authority_rank() {
            return Err(format!(
                "Task authority consequenceCeiling '{}' does not permit '{}' ({}) in an approved plan",
                plan_consequence_ceiling.as_str(),
                action,
                consequence.as_str()
            ));
        }
        actions.insert(action.to_string());
        let requested_url = step.url.as_deref().map(normalized_url).transpose()?;
        if consequence == ActionConsequence::Navigation && requested_url.is_none() {
            return Err(format!(
                "Task authority navigation step '{}' requires an exact url",
                action
            ));
        }
        if let Some(url) = requested_url.as_deref() {
            origins.insert(normalized_origin(url)?);
        }
        let reservation = step
            .evidence_bytes
            .unwrap_or_else(|| default_evidence_reservation(action));
        if reservation == 0 {
            return Err("Task authority plan evidenceBytes must be positive".to_string());
        }
        evidence_bytes = evidence_bytes
            .checked_add(reservation)
            .ok_or("Task authority plan evidence budget overflow")?;
        let step_index = u64::try_from(index).map_err(|_| "Task authority step index overflow")?;
        approved_steps.push(TaskAuthorityApprovedStep {
            step_id: format!("{authority_id}:step-{step_index}"),
            index: step_index,
            action: action.to_string(),
            expected_current_url: expected_current_url.clone(),
            requested_url: requested_url.clone(),
            evidence_bytes: reservation,
        });
        if consequence == ActionConsequence::Navigation {
            expected_current_url =
                requested_url.ok_or("Task authority navigation step lost its requested URL")?;
        }
    }

    let issued_at = Utc::now();
    let expires_at = issued_at
        + chrono::Duration::seconds(
            i64::try_from(request.expires_in_seconds)
                .map_err(|_| "Task authority expiry is too large")?,
        );
    let plan_sha256 = approved_plan_sha256(&approved_steps)?;
    let allowed_actions = actions.into_iter().collect::<Vec<_>>();
    let allowed_origins = origins.into_iter().collect::<Vec<_>>();
    let envelope = TaskAuthorityEnvelope {
        id: authority_id.clone(),
        task_name: request.task_name,
        service_name: request.service_name,
        agent_name: request.agent_name,
        allowed_origins: allowed_origins.clone(),
        allowed_actions: allowed_actions.clone(),
        plan_sha256: Some(plan_sha256.clone()),
        lineage,
        target_binding: TaskAuthorityTargetBinding {
            target_id: target_id.to_string(),
            initial_url: current_url.to_string(),
        },
        evidence_budget: TaskAuthorityEvidenceBudget {
            max_actions: u64::try_from(request.steps.len())
                .map_err(|_| "Task authority action count overflow")?,
            max_evidence_bytes: evidence_bytes,
        },
        consequence_ceiling: envelope_consequence_ceiling.as_str().to_string(),
        expires_at: expires_at.to_rfc3339(),
    };
    let hash = envelope_sha256(&envelope)?;
    let record = TaskAuthorityIssuanceRecord {
        schema: "agent-browser.task-authority-issuance.v2".to_string(),
        session_id: session_id.to_string(),
        envelope,
        envelope_sha256: hash,
        issuer: request.issuer,
        approval_reference: request.approval_reference,
        approved_plan: TaskAuthorityApprovedPlan {
            actions: allowed_actions,
            origins: allowed_origins,
            action_count: u64::try_from(request.steps.len())
                .map_err(|_| "Task authority action count overflow")?,
            evidence_bytes,
            steps: approved_steps,
            plan_sha256: Some(plan_sha256),
        },
        issued_at: issued_at.to_rfc3339(),
        revocation: None,
    };
    let path = issuance_path(root, session_id, &authority_id);
    if path.exists() {
        let existing = read_issuance(&path)?
            .ok_or("Task authority issuance disappeared during idempotency check")?;
        if existing == record {
            let ledger = read_ledger(&ledger_path(root, session_id, &authority_id))?;
            let mut receipt = authority_status_receipt(&existing, ledger.as_ref())?;
            receipt["idempotent"] = json!(true);
            return Ok(receipt);
        }
        return Err(
            "Generated task authority id already exists with different evidence".to_string(),
        );
    }
    write_private_json(&path, &record, "task authority issuance")?;
    let mut receipt = authority_status_receipt(&record, None)?;
    receipt["idempotent"] = json!(false);
    Ok(receipt)
}

/// Return durable broker issuance, revocation, and usage evidence without
/// requiring or changing browser state.
pub fn admit_task_authority(
    cmd: &Value,
    action: &str,
    consequence: ActionConsequence,
    context: &TaskAuthorityContext<'_>,
    reserve_budget: bool,
) -> Result<TaskAuthorityDecision, String> {
    let Some(raw) = cmd.get("taskAuthority") else {
        if context.require_authority {
            return Err("Task authority is required for this agentic browser command".to_string());
        }
        return Ok(TaskAuthorityDecision::NotPresent);
    };
    let envelope: TaskAuthorityEnvelope = serde_json::from_value(raw.clone())
        .map_err(|error| format!("Invalid taskAuthority envelope: {error}"))?;
    if envelope.id.trim().is_empty() || envelope.task_name.trim().is_empty() {
        return Err("Task authority id and taskName must be non-empty".to_string());
    }
    if envelope.allowed_origins.is_empty() {
        return Err("Task authority allowedOrigins must be non-empty".to_string());
    }
    if !envelope.allowed_actions.is_empty()
        && !envelope
            .allowed_actions
            .iter()
            .any(|allowed| allowed == action)
    {
        return Err(format!(
            "Task authority '{}' does not allow action '{}'",
            envelope.id, action
        ));
    }
    if envelope.target_binding.target_id.trim().is_empty()
        || envelope.target_binding.initial_url.trim().is_empty()
    {
        return Err("Task authority targetBinding requires targetId and initialUrl".to_string());
    }
    if envelope.evidence_budget.max_actions == 0 || envelope.evidence_budget.max_evidence_bytes == 0
    {
        return Err("Task authority evidenceBudget values must be positive".to_string());
    }
    require_label(cmd, "taskName", &envelope.task_name)?;
    if let Some(service_name) = envelope.service_name.as_deref() {
        require_label(cmd, "serviceName", service_name)?;
    }
    if let Some(agent_name) = envelope.agent_name.as_deref() {
        require_label(cmd, "agentName", agent_name)?;
    }
    let expires_at = DateTime::parse_from_rfc3339(&envelope.expires_at)
        .map_err(|error| format!("Invalid task authority expiresAt: {error}"))?;
    if expires_at.with_timezone(&Utc) <= Utc::now() {
        return Err(format!("Task authority '{}' expired", envelope.id));
    }
    let ceiling = ActionConsequence::parse(&envelope.consequence_ceiling).ok_or_else(|| {
        format!(
            "Invalid task authority consequenceCeiling '{}'",
            envelope.consequence_ceiling
        )
    })?;
    let target_id = context
        .target_id
        .ok_or("Task authority requires a live retained target")?;
    if target_id != envelope.target_binding.target_id {
        return Err(format!(
            "Task authority target mismatch: expected '{}', got '{}'",
            envelope.target_binding.target_id, target_id
        ));
    }

    let allowed_origins = envelope
        .allowed_origins
        .iter()
        .map(|origin| normalized_origin(origin))
        .collect::<Result<Vec<_>, _>>()?;
    let current_url = context
        .url
        .ok_or("Task authority requires the retained target URL")?;
    let current_origin = normalized_origin(current_url)?;
    if !allowed_origins.contains(&current_origin) {
        return Err(format!(
            "Task authority origin '{}' is not allowed",
            current_origin
        ));
    }
    if let Some(url) = requested_url(cmd, context.url) {
        let origin = normalized_origin(url)?;
        if !allowed_origins.contains(&origin) {
            return Err(format!("Task authority origin '{}' is not allowed", origin));
        }
    }

    let hash = envelope_sha256(&envelope)?;
    let issued = read_issuance(&issuance_path(
        &context.ledger_root,
        context.session_id,
        &envelope.id,
    ))?;
    if context.require_authority && issued.is_none() {
        return Err(format!(
            "Task authority '{}' was not issued by this broker",
            envelope.id
        ));
    }
    if let Some(record) = issued.as_ref() {
        if !matches!(
            record.schema.as_str(),
            "agent-browser.task-authority-issuance.v1" | "agent-browser.task-authority-issuance.v2"
        ) || record.session_id != context.session_id
            || record.envelope.id != envelope.id
            || record.envelope_sha256 != hash
            || record.envelope != envelope
        {
            return Err("Task authority broker issuance does not match the envelope".to_string());
        }
        if context.require_authority && record.schema != "agent-browser.task-authority-issuance.v2"
        {
            return Err(format!(
                "Task authority '{}' uses legacy broker issuance; required mode accepts only ordered v2 authority",
                envelope.id
            ));
        }
        if record.revocation.is_some() {
            return Err(format!("Task authority '{}' was revoked", envelope.id));
        }
        if record.schema == "agent-browser.task-authority-issuance.v2" {
            let plan_sha256 = approved_plan_sha256(&record.approved_plan.steps)?;
            if record.approved_plan.steps.is_empty()
                || record.approved_plan.plan_sha256.as_deref() != Some(plan_sha256.as_str())
                || envelope.plan_sha256.as_deref() != Some(plan_sha256.as_str())
            {
                return Err("Task authority broker plan binding is invalid".to_string());
            }
        }
    }
    let path = ledger_path(&context.ledger_root, context.session_id, &envelope.id);
    let existing = read_ledger(&path)?;
    if let Some(ledger) = existing.as_ref() {
        if ledger.envelope_sha256 != hash {
            return Err(format!(
                "Task authority '{}' changed after first use",
                envelope.id
            ));
        }
        if ledger.session_id != context.session_id || ledger.authority_id != envelope.id {
            return Err("Task authority ledger identity mismatch".to_string());
        }
    } else if current_url != envelope.target_binding.initial_url {
        return Err(format!(
            "Task authority initial URL mismatch: expected '{}', got '{}'",
            envelope.target_binding.initial_url, current_url
        ));
    }

    let admitted_actions = existing
        .as_ref()
        .map(|ledger| ledger.admitted_actions)
        .unwrap_or(0);
    let reserved_evidence_bytes = existing
        .as_ref()
        .map(|ledger| ledger.reserved_evidence_bytes)
        .unwrap_or(0);
    let ordered_record = issued
        .as_ref()
        .filter(|record| record.schema == "agent-browser.task-authority-issuance.v2");
    if let (Some(record), Some(ledger)) = (ordered_record, existing.as_ref()) {
        validate_ordered_ledger(ledger, record)?;
    }
    let next_step_index = existing
        .as_ref()
        .map(|ledger| ledger.next_step_index)
        .unwrap_or(0);
    let planned_step = ordered_record
        .map(|record| {
            let supplied_step_id = cmd
                .get("taskStepId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or("Broker-issued task authority requires top-level taskStepId")?;
            let step = record
                .approved_plan
                .steps
                .get(
                    usize::try_from(next_step_index)
                        .map_err(|_| "Task authority cursor overflow")?,
                )
                .ok_or_else(|| {
                    format!("Task authority '{}' ordered plan is exhausted", envelope.id)
                })?;
            if supplied_step_id != step.step_id {
                return Err(format!(
                    "Task authority expected step '{}' at index {}, got '{}'",
                    step.step_id, step.index, supplied_step_id
                ));
            }
            if step.action != action {
                return Err(format!(
                    "Task authority step '{}' permits action '{}', not '{}'",
                    step.step_id, step.action, action
                ));
            }
            let normalized_current_url = normalized_url(current_url)?;
            if normalized_current_url != step.expected_current_url {
                return Err(format!(
                    "Task authority step '{}' expected current URL '{}', got '{}'",
                    step.step_id, step.expected_current_url, normalized_current_url
                ));
            }
            let explicit_url = explicit_requested_url(cmd)
                .map(normalized_url)
                .transpose()?;
            if explicit_url != step.requested_url {
                return Err(format!(
                    "Task authority step '{}' requested URL mismatch: expected {:?}, got {:?}",
                    step.step_id, step.requested_url, explicit_url
                ));
            }
            let supplied = cmd
                .get("taskEvidenceBytes")
                .and_then(Value::as_u64)
                .ok_or("Broker-issued task authority requires positive taskEvidenceBytes")?;
            if supplied != step.evidence_bytes {
                return Err(format!(
                    "Task authority step '{}' evidence reservation must equal {} bytes",
                    step.step_id, step.evidence_bytes
                ));
            }
            let command_id = cmd
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or("Broker-issued task authority requires a top-level command id")?;
            if existing.as_ref().is_some_and(|ledger| {
                ledger.step_receipts.iter().any(|receipt| {
                    receipt.step_id == step.step_id || receipt.command_id == command_id
                })
            }) {
                return Err(format!(
                    "Task authority step '{}' or command '{}' was already admitted",
                    step.step_id, command_id
                ));
            }
            Ok::<_, String>((step, command_id.to_string()))
        })
        .transpose()?;
    let reservation = planned_step
        .as_ref()
        .map(|(step, _)| step.evidence_bytes)
        .unwrap_or_else(|| evidence_reservation(cmd, action));
    if reservation == 0 {
        return Err("taskEvidenceBytes must be positive".to_string());
    }
    if admitted_actions >= envelope.evidence_budget.max_actions {
        return Err(format!(
            "Task authority '{}' action budget exhausted",
            envelope.id
        ));
    }
    if reservation
        > envelope
            .evidence_budget
            .max_evidence_bytes
            .saturating_sub(reserved_evidence_bytes)
    {
        return Err(format!(
            "Task authority '{}' evidence budget exhausted",
            envelope.id
        ));
    }

    let admission = TaskAuthorityAdmission {
        authority_id: envelope.id.clone(),
        envelope_sha256: hash.clone(),
        consequence_ceiling: ceiling,
        consequence,
        admitted_actions: admitted_actions + 1,
        reserved_evidence_bytes: reserved_evidence_bytes + reservation,
        expires_at: envelope.expires_at.clone(),
        step_id: planned_step.as_ref().map(|(step, _)| step.step_id.clone()),
        step_index: planned_step.as_ref().map(|(step, _)| step.index),
    };
    if consequence.authority_rank() > ceiling.authority_rank()
        && context.confirmed_authority_id != Some(envelope.id.as_str())
    {
        return Ok(TaskAuthorityDecision::RequiresConfirmation(admission));
    }

    if reserve_budget {
        let admitted_at = Utc::now().to_rfc3339();
        let mut step_receipts = existing
            .as_ref()
            .map(|ledger| ledger.step_receipts.clone())
            .unwrap_or_default();
        if let Some((step, command_id)) = planned_step.as_ref() {
            step_receipts.push(TaskAuthorityStepReceipt {
                step_id: step.step_id.clone(),
                step_index: step.index,
                command_id: command_id.clone(),
                action: action.to_string(),
                target_id: target_id.to_string(),
                current_url: normalized_url(current_url)?,
                requested_url: step.requested_url.clone(),
                reserved_evidence_bytes: reservation,
                admitted_at: admitted_at.clone(),
                outcome: None,
            });
        }
        write_ledger(
            &path,
            &TaskAuthorityLedger {
                schema: if ordered_record.is_some() {
                    "agent-browser.task-authority-ledger.v2".to_string()
                } else {
                    "agent-browser.task-authority-ledger.v1".to_string()
                },
                authority_id: envelope.id,
                envelope_sha256: hash,
                session_id: context.session_id.to_string(),
                admitted_actions: admission.admitted_actions,
                reserved_evidence_bytes: admission.reserved_evidence_bytes,
                next_step_index: if ordered_record.is_some() {
                    next_step_index + 1
                } else {
                    0
                },
                step_receipts,
                updated_at: admitted_at,
            },
        )?;
    }
    Ok(TaskAuthorityDecision::Admitted(admission))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: &str = "public-session";
    const TARGET: &str = "public-target";
    const URL: &str = "https://example.com/start";
    const CONFIRMATION: &str = "public-confirmation";

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "agent-browser-broker-authority-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir(&path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn issue_request(steps: Value) -> Value {
        json!({
            "taskName": "public-task",
            "serviceName": "public-service",
            "agentName": "public-agent",
            "expectedTargetId": TARGET,
            "expectedUrl": URL,
            "issuer": {"kind": "service", "id": "public-service"},
            "approvalReference": "public-review",
            "expiresInSeconds": 300,
            "consequenceCeiling": "read_only",
            "steps": steps,
        })
    }

    fn one_step() -> Value {
        issue_request(json!([{"action": "title", "evidenceBytes": 1024}]))
    }

    fn context(root: &TempRoot) -> TaskAuthorityContext<'static> {
        TaskAuthorityContext {
            session_id: SESSION,
            target_id: Some(TARGET),
            url: Some(URL),
            confirmed_authority_id: None,
            require_authority: true,
            ledger_root: root.0.clone(),
        }
    }

    fn issue(root: &TempRoot, request: &Value) -> Value {
        issue_task_authority(request, SESSION, TARGET, URL, &root.0).unwrap()
    }

    fn step_command(issued: &Value, index: usize, id: &str, action: &str) -> Value {
        json!({
            "id": id,
            "action": action,
            "taskName": "public-task",
            "serviceName": "public-service",
            "agentName": "public-agent",
            "taskAuthority": issued["envelope"],
            "taskStepId": issued["approvedPlan"]["steps"][index]["stepId"],
            "taskEvidenceBytes": 1024,
        })
    }

    fn stage(root: &TempRoot, id: &str) -> TaskAuthorityConfirmationRecord {
        let command = json!({
            "id": id,
            "action": "task_authority_issue",
            "taskName": "public-task",
            "serviceName": "public-service",
            "agentName": "public-agent",
            "request": one_step(),
        });
        stage_task_authority_confirmation(StageTaskAuthorityConfirmation {
            root: &root.0,
            session_id: SESSION,
            confirmation_id: id,
            action: "task_authority_issue",
            consequence_class: "control_plane",
            command: &command,
            target_id: TARGET,
            url: URL,
            ttl_seconds: 60,
        })
        .unwrap()
    }

    fn decision<'a>(root: &'a TempRoot) -> DecideTaskAuthorityConfirmation<'a> {
        DecideTaskAuthorityConfirmation {
            root: &root.0,
            session_id: SESSION,
            confirmation_id: CONFIRMATION,
            expected_action: "task_authority_issue",
            decision: "confirm",
            decided_by: TaskAuthorityIssuer {
                kind: "service".into(),
                id: "public-service".into(),
            },
            target_id: Some(TARGET),
            url: Some(URL),
        }
    }

    #[test]
    fn native_broker_authority_issue_confirm_then_consumed_attach_step() {
        let root = TempRoot::new();
        let mut staged = stage(&root, CONFIRMATION);
        staged.command["request"]["steps"][0]["action"] = json!("broker_attach");
        staged.request_sha256 = confirmation_request_sha256(&staged.command).unwrap();
        write_private_json(
            &pending_confirmation_path(&root.0, SESSION),
            &staged,
            "public pending fixture",
        )
        .unwrap();
        let decided = decide_task_authority_confirmation(decision(&root)).unwrap();
        assert_eq!(decided.execution_state, "dispatched");
        let issued = issue(&root, &decided.command()["request"]);
        finalize_task_authority_confirmation(
            &root.0,
            &decided,
            &json!({"success": true, "data": issued}),
        )
        .unwrap();
        let command = step_command(&issued, 0, "public-attach", "broker_attach");
        let current = context(&root);
        assert!(matches!(
            admit_task_authority(
                &command,
                "broker_attach",
                ActionConsequence::ReadOnly,
                &current,
                true,
            )
            .unwrap(),
            TaskAuthorityDecision::Admitted(_)
        ));
        finalize_task_authority_step(
            &command,
            &current,
            &json!({"id": "public-attach", "success": true, "data": {"attached": true}}),
        )
        .unwrap();
        assert!(admit_task_authority(
            &command,
            "broker_attach",
            ActionConsequence::ReadOnly,
            &current,
            true,
        )
        .is_err());
    }

    #[test]
    fn native_broker_authority_confirmed_without_result_remains_consumed() {
        let root = TempRoot::new();
        stage(&root, CONFIRMATION);
        let record = decide_task_authority_confirmation(decision(&root)).unwrap();
        assert_eq!(record.state, "confirmed");
        assert_eq!(record.execution_state, "dispatched");
        assert!(load_task_authority_pending_confirmation(&root.0, SESSION)
            .unwrap()
            .is_none());
        let reopened = read_confirmation_record(
            &terminal_confirmation_path(&root.0, SESSION, CONFIRMATION),
            SESSION,
        )
        .unwrap()
        .unwrap();
        assert_eq!(reopened, record);
        assert!(reopened.result_success.is_none());
        assert!(decide_task_authority_confirmation(decision(&root))
            .unwrap_err()
            .contains("No pending"));
        assert!(
            stage_task_authority_confirmation(StageTaskAuthorityConfirmation {
                root: &root.0,
                session_id: SESSION,
                confirmation_id: CONFIRMATION,
                action: "task_authority_issue",
                consequence_class: "control_plane",
                command: record.command(),
                target_id: TARGET,
                url: URL,
                ttl_seconds: 60,
            })
            .is_err()
        );
    }

    #[test]
    fn native_broker_authority_confirmation_mismatches_consume_before_dispatch() {
        for mismatch in ["id", "actor", "action", "target", "url"] {
            let root = TempRoot::new();
            stage(&root, CONFIRMATION);
            let mut input = decision(&root);
            match mismatch {
                "id" => input.confirmation_id = "other-id",
                "actor" => input.decided_by.id = "other-service".into(),
                "action" => input.expected_action = "other-action",
                "target" => input.target_id = Some("other-target"),
                "url" => input.url = Some("https://example.com/other"),
                _ => unreachable!(),
            }
            assert!(
                decide_task_authority_confirmation(input).is_err(),
                "{mismatch}"
            );
            assert!(load_task_authority_pending_confirmation(&root.0, SESSION)
                .unwrap()
                .is_none());
            let record = read_confirmation_record(
                &terminal_confirmation_path(&root.0, SESSION, CONFIRMATION),
                SESSION,
            )
            .unwrap()
            .unwrap();
            assert_eq!(record.state, "invalidated");
            assert_eq!(record.execution_state, "not_dispatched");
        }
    }

    #[test]
    fn native_broker_authority_expired_confirmation_is_not_dispatched() {
        let root = TempRoot::new();
        let mut record = stage(&root, CONFIRMATION);
        record.expires_at = (Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
        write_private_json(
            &pending_confirmation_path(&root.0, SESSION),
            &record,
            "public expired fixture",
        )
        .unwrap();
        assert!(active_task_authority_pending_confirmation(&root.0, SESSION)
            .unwrap()
            .is_none());
        let record = read_confirmation_record(
            &terminal_confirmation_path(&root.0, SESSION, CONFIRMATION),
            SESSION,
        )
        .unwrap()
        .unwrap();
        assert_eq!(record.state, "expired");
        assert_eq!(record.execution_state, "not_dispatched");
    }

    #[test]
    fn native_broker_authority_unknown_ordered_step_cannot_be_replayed() {
        let root = TempRoot::new();
        let issued = issue(
            &root,
            &issue_request(json!([
                {"action": "title", "evidenceBytes": 1024},
                {"action": "title", "evidenceBytes": 1024},
            ])),
        );
        let command = step_command(&issued, 0, "public-unknown", "title");
        let current = context(&root);
        admit_task_authority(
            &command,
            "title",
            ActionConsequence::ReadOnly,
            &current,
            true,
        )
        .unwrap();
        // No finalizer call: a crash or uncertain CDP result must stay unknown.
        let id = issued["id"].as_str().unwrap();
        let issuance = read_issuance(&issuance_path(&root.0, SESSION, id))
            .unwrap()
            .unwrap();
        let ledger = read_ledger(&ledger_path(&root.0, SESSION, id))
            .unwrap()
            .unwrap();
        let status = authority_status_receipt(&issuance, Some(&ledger)).unwrap();
        assert_eq!(status["usage"]["nextStepIndex"], 1);
        assert_eq!(
            status["usage"]["indeterminateSteps"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(ledger.step_receipts[0].outcome, None);
        assert!(admit_task_authority(
            &command,
            "title",
            ActionConsequence::ReadOnly,
            &context(&root),
            true,
        )
        .is_err());
        assert_eq!(
            read_ledger(&ledger_path(&root.0, SESSION, id)).unwrap(),
            Some(ledger)
        );
    }

    #[test]
    fn native_broker_authority_known_outcome_is_idempotent_but_conflicts_refuse() {
        let root = TempRoot::new();
        let issued = issue(&root, &one_step());
        let command = step_command(&issued, 0, "public-known", "title");
        let current = context(&root);
        let success = json!({"id": "public-known", "success": true, "data": {"title": "Public"}});
        assert!(finalize_task_authority_step(&command, &current, &success).is_err());
        admit_task_authority(
            &command,
            "title",
            ActionConsequence::ReadOnly,
            &current,
            true,
        )
        .unwrap();
        finalize_task_authority_step(&command, &current, &success).unwrap();
        let path = ledger_path(&root.0, SESSION, issued["id"].as_str().unwrap());
        let before = fs::read(&path).unwrap();
        finalize_task_authority_step(&command, &current, &success).unwrap();
        assert!(finalize_task_authority_step(
            &command,
            &current,
            &json!({"id": "public-known", "success": false, "error": "public refusal"}),
        )
        .is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn native_broker_authority_required_mode_rejects_unissued_or_missing_envelope() {
        let issuer = TempRoot::new();
        let other = TempRoot::new();
        let issued = issue(&issuer, &one_step());
        let command = step_command(&issued, 0, "public-unissued", "title");
        assert!(admit_task_authority(
            &command,
            "title",
            ActionConsequence::ReadOnly,
            &context(&other),
            true,
        )
        .unwrap_err()
        .contains("not issued by this broker"));
        assert!(admit_task_authority(
            &json!({"action": "title"}),
            "title",
            ActionConsequence::ReadOnly,
            &context(&other),
            true,
        )
        .unwrap_err()
        .contains("required"));
    }

    #[test]
    fn native_broker_authority_closed_issue_target_and_plan_bounds() {
        let root = TempRoot::new();
        for field in [
            "unexpected",
            "expiresInSeconds",
            "expectedTargetId",
            "steps",
        ] {
            let mut request = one_step();
            request[field] = match field {
                "unexpected" => json!(true),
                "expiresInSeconds" => json!(3601),
                "expectedTargetId" => json!("different-target"),
                "steps" => json!([]),
                _ => unreachable!(),
            };
            assert!(
                issue_task_authority(&request, SESSION, TARGET, URL, &root.0).is_err(),
                "{field}"
            );
        }
        for ceiling in ["browser_lifecycle", "control_plane", "unknown"] {
            let mut request = one_step();
            request["consequenceCeiling"] = json!(ceiling);
            assert!(issue_task_authority(&request, SESSION, TARGET, URL, &root.0).is_err());
        }
        let request = issue_request(json!([{"action": "unrecognized"}]));
        assert!(issue_task_authority(&request, SESSION, TARGET, URL, &root.0).is_err());
    }

    #[test]
    fn native_broker_authority_legacy_tombstone_prevents_confirmation_reuse() {
        let root = TempRoot::new();
        write_private_json(
            &confirmation_tombstones_path(&root.0, SESSION),
            &LegacyTaskAuthorityConfirmationTombstones {
                schema: legacy_confirmation_tombstone_schema(),
                confirmation_ids: BTreeSet::from([CONFIRMATION.into()]),
                updated_at: Some(Utc::now().to_rfc3339()),
            },
            "public retired confirmation fixture",
        )
        .unwrap();
        let command = json!({"action": "task_authority_issue", "request": one_step()});
        let error = stage_task_authority_confirmation(StageTaskAuthorityConfirmation {
            root: &root.0,
            session_id: SESSION,
            confirmation_id: CONFIRMATION,
            action: "task_authority_issue",
            consequence_class: "control_plane",
            command: &command,
            target_id: TARGET,
            url: URL,
            ttl_seconds: 60,
        })
        .unwrap_err();
        assert!(error.contains("terminal receipt"));
    }

    #[test]
    fn native_broker_authority_segmented_tombstones_validate_chain_before_staging() {
        let root = TempRoot::new();
        let segment = TaskAuthorityConfirmationTombstoneSegment {
            schema: confirmation_tombstone_segment_schema(),
            index: 0,
            previous_sha256: None,
            confirmation_ids: vec![CONFIRMATION.into()],
            created_at: Utc::now().to_rfc3339(),
        };
        write_private_json(
            &confirmation_tombstone_segment_path(&root.0, SESSION, 0),
            &segment,
            "public retired segment fixture",
        )
        .unwrap();
        let mut manifest = TaskAuthorityConfirmationTombstoneManifest {
            segment_count: 1,
            confirmation_count: 1,
            head_sha256: Some(confirmation_tombstone_segment_sha256(&segment).unwrap()),
            ..Default::default()
        };
        let path = confirmation_tombstones_path(&root.0, SESSION);
        write_private_json(&path, &manifest, "public tombstone fixture").unwrap();
        assert!(load_confirmation_tombstones(&root.0, SESSION)
            .unwrap()
            .confirmation_ids
            .contains(CONFIRMATION));
        manifest.head_sha256 = Some("0".repeat(64));
        write_private_json(&path, &manifest, "public corrupt fixture").unwrap();
        assert!(load_confirmation_tombstones(&root.0, SESSION).is_err());
        assert!(!pending_confirmation_path(&root.0, SESSION).exists());
    }

    #[test]
    fn native_broker_authority_private_publication_sync_path_and_atomic_replacement() {
        let root = TempRoot::new();
        let path = root.0.join("publication/state.json");
        write_private_json(&path, &json!({"version": 1}), "public fixture").unwrap();
        write_private_json(&path, &json!({"version": 2}), "public fixture").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
            json!({"version": 2})
        );
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(path.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
    }

    #[test]
    fn native_broker_authority_publication_failure_is_reported() {
        let root = TempRoot::new();
        let path = root.0.join("cannot-replace-directory");
        fs::create_dir(&path).unwrap();
        assert!(
            write_private_json(&path, &json!({"version": 1}), "public fixture")
                .unwrap_err()
                .contains("publish")
        );
        assert!(path.is_dir());
    }
}
