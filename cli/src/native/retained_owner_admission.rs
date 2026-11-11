//! Explicit local-owner admission of an existing native task. No browser launch.
//!
//! A request selects facts to verify, not authority. The managed host supplies
//! the original process/target and URL; current profile policy supplies child
//! permissions. Receipts survive a lost response and never replay effects.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use agent_browser_service_model::{
    evaluate_profile_access, BrowserHealth, BrowserHost, BrowserProcess, BrowserProfile,
    BrowserProfileCatalog, BrowserProfileCatalogEntry, BrowserSession, BrowserSessionState,
    BrowserTab, LeaseState, ManagedBrowserInstance, ManagedBrowserSession, ManagedBrowserTab,
    ProfileAccessEvaluation, ProfileChildAccess, ProfileClass, ProfileConnectionState,
    ProfileIdentityAssurance, ProfileOrigin, ProfilePermission, ServiceActor, ServiceState,
    SessionCleanupPolicy, TabLifecycle,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) const REQUEST_SCHEMA: &str = "agent-browser.retained-owner-admission-request.v1";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    pub schema_version: String,
    pub admission_id: String,
    pub session_name: String,
    pub session_id: String,
    pub browser_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub target_id: String,
    pub expected_pid: u32,
    pub expected_start_token: String,
    pub expected_executable_sha256: String,
    pub expires_at_ms: u64,
    pub minimum_remaining_ms: u64,
    pub service_name: String,
    pub agent_name: String,
    pub task_name: String,
}

pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Request {
    pub(crate) fn parse(value: Value) -> Result<Self, String> {
        let request: Self =
            serde_json::from_value(value).map_err(|_| "retained_admission_request_invalid")?;
        if request.schema_version != REQUEST_SCHEMA
            || !valid_id(&request.admission_id)
            || !crate::validation::is_valid_session_name(&request.session_name)
            || request.expected_pid == 0
            || request.expected_start_token.is_empty()
            || request.expected_start_token.len() > 128
            || request.expected_executable_sha256.len() != 64
            || !request
                .expected_executable_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || [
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
            .any(|s| s.trim().is_empty() || s.len() > 1024)
        {
            return Err("retained_admission_request_invalid".into());
        }
        if i64::try_from(request.expires_at_ms)
            .ok()
            .and_then(chrono::DateTime::from_timestamp_millis)
            .is_none()
        {
            return Err("retained_admission_expiry_invalid".into());
        }
        Ok(request)
    }

    pub(crate) fn check_lifetime(&self, now_ms: u64, policy_ms: u64) -> Result<(), String> {
        let remaining = self
            .expires_at_ms
            .checked_sub(now_ms)
            .ok_or("retained_admission_expired")?;
        if self.minimum_remaining_ms == 0
            || remaining < self.minimum_remaining_ms
            || remaining > policy_ms
        {
            return Err("retained_admission_lifetime_outside_owner_policy".into());
        }
        Ok(())
    }
}

/// A bounded private request file is an explicit local operator input. Its JSON
/// cannot claim authenticated/registered assurance or change policy.
pub(crate) fn read_request(path: &Path) -> Result<Request, String> {
    Request::parse(
        serde_json::from_slice(&read_private_bytes(path, 32_768)?)
            .map_err(|_| "retained_admission_request_invalid")?,
    )
}

fn read_private_bytes(path: &Path, maximum: u64) -> Result<Vec<u8>, String> {
    #[cfg(unix)]
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    let mut file = options
        .open(path)
        .map_err(|_| "retained_admission_private_request_unavailable")?;
    let meta = file
        .metadata()
        .map_err(|_| "retained_admission_private_request_unavailable")?;
    #[cfg(unix)]
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err("retained_admission_request_requires_private_owner_file".into());
    }
    if !meta.is_file() || meta.len() > maximum {
        return Err("retained_admission_private_request_invalid".into());
    }
    let mut bytes = Vec::new();
    Read::by_ref(&mut file)
        .take(maximum + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "retained_admission_request_read_failed")?;
    if bytes.len() as u64 > maximum {
        return Err("retained_admission_private_request_invalid".into());
    }
    Ok(bytes)
}

#[derive(Clone)]
pub(crate) struct Selected {
    pub session: ManagedBrowserSession,
    pub browser: ManagedBrowserInstance,
    pub tab: ManagedBrowserTab,
    pub profile: BrowserProfileCatalogEntry,
}

/// Admission must not bootstrap a missing native database/catalog while the
/// generic managed host is being loaded. This preflight is strictly read-only.
pub(crate) fn require_existing_owner(request: &Request) -> Result<(), String> {
    let store = super::browser_session_store::BrowserSessionSqliteStore::open_read_only(
        &super::browser_session_store::BrowserSessionSqliteStore::default_sqlite_path()?,
    )?;
    let native = store.load_session_state()?;
    let catalog = store.load_profile_catalog()?.catalog;
    let selected = select(&native, &catalog, request)?;
    preflight(
        &super::service_store::load_default_service_state_snapshot()?,
        &selected,
        request,
    )?;
    observe(&selected, request)
}

pub(crate) fn select(
    state: &BrowserSessionState,
    catalog: &BrowserProfileCatalog,
    request: &Request,
) -> Result<Selected, String> {
    let session = state
        .sessions
        .get(&request.session_id)
        .ok_or("retained_admission_owner_missing")?;
    let browser = state
        .browsers
        .get(&request.browser_id)
        .ok_or("retained_admission_browser_missing")?;
    let tab = state
        .tabs
        .get(&request.tab_id)
        .ok_or("retained_admission_tab_missing")?;
    let profile = &retained_profile(state, catalog, &request.profile_id, &session.name)?;
    if session.id != request.session_id
        || session.name != request.session_name
        || session.browser_id != browser.id
        || session.profile_id != profile.id
        || browser.id != request.browser_id
        || browser.pid != request.expected_pid
        || browser.profile_id != profile.id
        || tab.id != request.tab_id
        || tab.target_id != request.target_id
        || tab.browser_id != browser.id
        || tab.session_id != session.id
        || profile.id != request.profile_id
        || !Path::new(&profile.user_data_dir).is_absolute()
        || browser
            .active_session_ids
            .iter()
            .filter(|id| *id == &session.id)
            .count()
            != 1
        || state
            .sessions
            .values()
            .filter(|other| other.name == session.name)
            .count()
            != 1
        || state.idle_closed_browsers.contains_key(&browser.id)
    {
        return Err("retained_admission_owner_binding_mismatch".into());
    }
    Ok(Selected {
        session: session.clone(),
        browser: browser.clone(),
        tab: tab.clone(),
        profile: profile.clone(),
    })
}

/// Production observer uses the existing original-profile lock/FD observer,
/// then pins the kernel start and executable bytes. No endpoint or client is
/// created here. Tests substitute this one physical dependency, not admission.
pub(crate) fn observe(selected: &Selected, request: &Request) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let identity = super::browser_session_profile_reuse::current_profile_browser_identity(
            Path::new(&selected.profile.user_data_dir),
        )?
        .ok_or("retained_admission_physical_owner_missing")?;
        if identity.pid != request.expected_pid
            || identity.start_token.as_deref() != Some(request.expected_start_token.as_str())
            || fs::metadata(format!("/proc/{}", identity.pid))
                .map_err(|_| "retained_admission_process_missing")?
                .uid()
                != unsafe { libc::geteuid() }
        {
            return Err("retained_admission_physical_owner_changed".into());
        }
        let mut executable = fs::File::open(format!("/proc/{}/exe", identity.pid))
            .map_err(|_| "retained_admission_executable_unavailable")?;
        let mut digest = Sha256::new();
        let mut buffer = [0_u8; 65536];
        loop {
            let count = executable
                .read(&mut buffer)
                .map_err(|_| "retained_admission_executable_unavailable")?;
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
        }
        if format!("{:x}", digest.finalize())
            != request.expected_executable_sha256.to_ascii_lowercase()
            || crate::process_identity::observe_process(identity.pid)
                != crate::process_identity::ProcessObservation::Observed(identity)
        {
            return Err("retained_admission_physical_owner_changed".into());
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (selected, request);
        Err("retained_admission_physical_observer_unsupported".into())
    }
}

fn admitted_child(
    state: &ServiceState,
    selected: &Selected,
    request: &Request,
) -> Result<
    (
        agent_browser_service_model::ServiceProfileAccessPolicy,
        ProfileChildAccess,
    ),
    String,
> {
    if state.sessions.contains_key(&request.session_id)
        || state.browsers.contains_key(&request.browser_id)
        || state.tabs.contains_key(&request.tab_id)
    {
        return Err("retained_admission_service_record_conflict".into());
    }
    if state.profiles.values().any(|other| {
        other.id != request.profile_id
            && other
                .user_data_dir
                .as_deref()
                .is_some_and(|path| same_profile_path(path, &selected.profile.user_data_dir))
    }) || state
        .browsers
        .values()
        .any(|other| other.profile_id.as_deref() == Some(request.profile_id.as_str()))
        || state
            .sessions
            .values()
            .any(|other| other.profile_id.as_deref() == Some(request.profile_id.as_str()))
    {
        return Err("retained_admission_existing_profile_owner_conflict".into());
    }
    let existing = state.profiles.get(&request.profile_id);
    if existing.is_some_and(|profile| {
        profile.user_data_dir.as_deref() != Some(selected.profile.user_data_dir.as_str())
    }) {
        return Err("retained_admission_profile_conflict".into());
    }
    let subject = super::service_request_provenance::stable_self_declared_subject(
        Some(&request.service_name),
        Some(&request.agent_name),
        Some(&request.task_name),
    )
    .ok_or("retained_admission_caller_labels_invalid")?;
    let (policy, decision) = evaluate_profile_access(ProfileAccessEvaluation {
        profile_id: &request.profile_id,
        explicit_policy: existing.and_then(|profile| profile.access_policy.as_ref()),
        subject_id: Some(subject),
        assurance: ProfileIdentityAssurance::SelfDeclared,
        connection_instance_id: None,
        permission: ProfilePermission::ProfileUse,
        operation: "retained_owner_admission",
        incompatible_occupancy: vec![],
    });
    if !decision.allowed {
        return Err("retained_admission_profile_policy_denied".into());
    }
    let mut child = ProfileChildAccess::from_admission(&policy, &decision, None);
    child.permissions.retain(|permission| {
        matches!(
            permission,
            ProfilePermission::ProfileUse
                | ProfilePermission::TabObserve
                | ProfilePermission::TabControlOwn
        )
    });
    if ![
        ProfilePermission::TabObserve,
        ProfilePermission::TabControlOwn,
    ]
    .iter()
    .all(|p| child.permissions.contains(p))
    {
        return Err("retained_admission_profile_policy_denied".into());
    }
    child.connection_state = ProfileConnectionState::Disconnected;
    Ok((policy, child))
}

/// The one profile reader shared by admission and broker revalidation. A retained
/// owner's profile is either a named catalog entry or the authoritative native
/// disposable allocation for that same lane, never both. Nothing is inserted,
/// copied or substituted; any other profile aliasing the same path refuses.
pub(crate) fn retained_profile(
    state: &BrowserSessionState,
    catalog: &BrowserProfileCatalog,
    profile_id: &str,
    session_name: &str,
) -> Result<BrowserProfileCatalogEntry, String> {
    let named = catalog.profiles.get(profile_id);
    let disposable = state.disposable_profiles.get(profile_id);
    let profile = match (named, disposable) {
        (Some(_), Some(_)) => return Err("retained_admission_profile_ambiguous".into()),
        (Some(profile), None) => profile,
        (None, Some(allocation))
            if allocation.profile.id == profile_id
                && allocation.profile.kind
                    == agent_browser_service_model::BrowserProfileKind::Disposable
                && allocation.session_name == session_name =>
        {
            &allocation.profile
        }
        (None, Some(_)) => return Err("retained_admission_owner_binding_mismatch".into()),
        (None, None) => return Err("retained_admission_profile_missing".into()),
    };
    if !Path::new(&profile.user_data_dir).is_absolute()
        || catalog
            .profiles
            .values()
            .chain(
                state
                    .disposable_profiles
                    .values()
                    .map(|allocation| &allocation.profile),
            )
            .any(|other| {
                other.id != profile.id
                    && same_profile_path(&other.user_data_dir, &profile.user_data_dir)
            })
    {
        return Err("retained_admission_owner_binding_mismatch".into());
    }
    Ok(profile.clone())
}

fn same_profile_path(left: &str, right: &str) -> bool {
    left == right
        || matches!((fs::canonicalize(left),fs::canonicalize(right)),(Ok(left),Ok(right)) if left == right)
}

pub(crate) fn preflight(
    state: &ServiceState,
    selected: &Selected,
    request: &Request,
) -> Result<(), String> {
    admitted_child(state, selected, request).map(|_| ())
}

/// Pure Service State join, used both before effects and at serialized commit.
/// Existing policy is authoritative. Existing owner/tab/browser records never
/// get overwritten, and this operation gives no lifecycle/admin permissions.
pub(crate) fn publish(
    state: &mut ServiceState,
    selected: &Selected,
    request: &Request,
    url: &str,
    now_ms: u64,
) -> Result<Value, String> {
    let (policy, child) = admitted_child(state, selected, request)?;
    let parsed = url::Url::parse(url).map_err(|_| "retained_admission_observed_url_invalid")?;
    if !matches!(parsed.scheme(), "http" | "https")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err("retained_admission_observed_url_invalid".into());
    }
    let existing = state.profiles.get(&request.profile_id);
    if existing.is_none() {
        state.profiles.insert(
            request.profile_id.clone(),
            BrowserProfile {
                id: selected.profile.id.clone(),
                name: selected.profile.name.clone(),
                user_data_dir: Some(selected.profile.user_data_dir.clone()),
                profile_origin: ProfileOrigin::AgentBrowserOwned,
                profile_class: ProfileClass::OperatorSupplied,
                persistent: true,
                access_policy: Some(policy),
                ..BrowserProfile::default()
            },
        );
    }
    let expiry = chrono::DateTime::from_timestamp_millis(
        i64::try_from(request.expires_at_ms).map_err(|_| "retained_admission_expiry_invalid")?,
    )
    .ok_or("retained_admission_expiry_invalid")?
    .to_rfc3339();
    state.sessions.insert(
        request.session_id.clone(),
        BrowserSession {
            id: selected.session.id.clone(),
            service_name: Some(request.service_name.clone()),
            agent_name: Some(request.agent_name.clone()),
            task_name: Some(request.task_name.clone()),
            owner: ServiceActor::Agent(request.agent_name.clone()),
            lease: LeaseState::Shared,
            profile_id: Some(request.profile_id.clone()),
            cleanup: SessionCleanupPolicy::Detach,
            browser_ids: vec![request.browser_id.clone()],
            tab_ids: vec![request.tab_id.clone()],
            expires_at: Some(expiry),
            ..BrowserSession::default()
        },
    );
    state.browsers.insert(
        request.browser_id.clone(),
        BrowserProcess {
            id: selected.browser.id.clone(),
            profile_id: Some(request.profile_id.clone()),
            pid: Some(selected.browser.pid),
            cdp_endpoint: Some(selected.browser.cdp_endpoint.clone()),
            host: BrowserHost::AttachedExisting,
            health: BrowserHealth::Ready,
            active_session_ids: vec![request.session_id.clone()],
            ..BrowserProcess::default()
        },
    );
    state.tabs.insert(
        request.tab_id.clone(),
        BrowserTab {
            id: selected.tab.id.clone(),
            browser_id: request.browser_id.clone(),
            target_id: Some(selected.tab.target_id.clone()),
            session_id: Some(request.session_id.clone()),
            owner_session_id: Some(request.session_id.clone()),
            lifecycle: TabLifecycle::Ready,
            url: Some(url.into()),
            profile_access: Some(child),
            ..BrowserTab::default()
        },
    );
    state.refresh_service_tab_handles();
    let mut handle = serde_json::to_value(
        state
            .service_tab_handle(&request.tab_id)
            .ok_or("retained_admission_handle_missing")?,
    )
    .map_err(|_| "retained_admission_handle_invalid")?;
    handle["logicalSessionName"] = json!(selected.session.name);
    Ok(
        json!({"schemaVersion":"agent-browser.retained-owner-admission-result.v1",
        "admissionId":request.admission_id, "state":"ADMITTED_AT_RECORDED_TIME",
        "admittedAtMs":now_ms,"expiresAtMs":request.expires_at_ms,"serviceTabHandle":handle}),
    )
}

pub(crate) fn default_receipt_root() -> Result<PathBuf, String> {
    Ok(super::service_store::default_service_state_path()?
        .parent()
        .ok_or("retained_admission_service_root_missing")?
        .join("retained-owner-admissions"))
}

pub(crate) struct Claim {
    path: PathBuf,
    admission_id: String,
    request_sha256: String,
}
impl Claim {
    /// Both request and original resource are consumed before any endpoint or
    /// lease effect. A failed/uncertain claim is inspect-only, not refundable.
    pub(crate) fn create(root: &Path, request: &Request) -> Result<Self, String> {
        #[cfg(unix)]
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        match builder.create(root) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(_) => return Err("retained_admission_journal_unavailable".into()),
        }
        let meta =
            fs::symlink_metadata(root).map_err(|_| "retained_admission_journal_unavailable")?;
        #[cfg(unix)]
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.permissions().mode() & 0o077 != 0
        {
            return Err("retained_admission_journal_not_private".into());
        }
        let path = root.join(format!("{}.json", request.admission_id));
        let request_sha256 = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(request).map_err(|_| "retained_admission_request_invalid")?
            )
        );
        create_private(
            &path,
            &json!({"state":"PENDING_OR_UNCERTAIN","admissionId":request.admission_id,"requestSha256":request_sha256,"request":request}),
        )?;
        let resource =
            serde_json::to_vec(&(&request.session_id, &request.browser_id, &request.tab_id))
                .map_err(|_| "retained_admission_resource_invalid")?;
        let resource = root.join(format!("resource-{:x}.once", Sha256::digest(resource)));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options
            .open(resource)
            .map_err(|_| "retained_admission_resource_consumed_inspect_original")?;
        file.write_all(request.admission_id.as_bytes())
            .and_then(|_| file.sync_all())
            .map_err(|_| "retained_admission_journal_uncertain")?;
        sync_directory(root)?;
        Ok(Self {
            path,
            admission_id: request.admission_id.clone(),
            request_sha256,
        })
    }
    pub(crate) fn finish(&self, result: &Result<Value, String>) -> Result<(), String> {
        if result
            .as_ref()
            .is_ok_and(|value| value["admissionId"].as_str() != Some(self.admission_id.as_str()))
        {
            return Err("retained_admission_terminal_correlation_mismatch".into());
        }
        let terminal = self.path.with_extension("terminal.json");
        create_private(
            &terminal,
            &match result {
                Ok(value) => {
                    json!({"state":"COMPLETED","admissionId":self.admission_id,"requestSha256":self.request_sha256,"result":value})
                }
                Err(error) => {
                    json!({"state":"FAILED_OR_HELD","admissionId":self.admission_id,"requestSha256":self.request_sha256,"error":error})
                }
            },
        )
    }
}

fn create_private(path: &Path, value: &Value) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let bytes = serde_json::to_vec(value).map_err(|_| "retained_admission_journal_invalid")?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options
        .open(path)
        .map_err(|_| "retained_admission_claim_consumed_inspect_original")?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|_| "retained_admission_journal_uncertain")?;
    sync_directory(
        path.parent()
            .ok_or("retained_admission_journal_unavailable")?,
    )
}
fn sync_directory(path: &Path) -> Result<(), String> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| "retained_admission_journal_uncertain".into())
}
pub(crate) fn inspect(root: &Path, id: &str) -> Result<Value, String> {
    if !valid_id(id) {
        return Err("retained_admission_id_invalid".into());
    }
    let original = root.join(format!("{id}.json"));
    let mut value: Value = serde_json::from_slice(&read_private_bytes(&original, 1_048_576)?)
        .map_err(|_| "retained_admission_original_invalid")?;
    let request = Request::parse(value["request"].clone())?;
    let digest = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&request).map_err(|_| "retained_admission_original_invalid")?
        )
    );
    if request.admission_id != id || value["admissionId"] != id || value["requestSha256"] != digest
    {
        return Err("retained_admission_original_correlation_mismatch".into());
    }
    // Readback is historical evidence, never current live authority.
    let terminal = root.join(format!("{id}.terminal.json"));
    if terminal.exists() {
        value = serde_json::from_slice(&read_private_bytes(&terminal, 1_048_576)?)
            .map_err(|_| "retained_admission_terminal_invalid")?;
        if value["admissionId"] != id
            || value["requestSha256"] != digest
            || !matches!(
                value["state"].as_str(),
                Some("COMPLETED" | "FAILED_OR_HELD")
            )
            || (value["state"] == "COMPLETED" && value["result"]["admissionId"] != id)
        {
            return Err("retained_admission_terminal_correlation_mismatch".into());
        }
    } else {
        value
            .as_object_mut()
            .ok_or("retained_admission_original_invalid")?
            .remove("request");
    }
    value["historicalReadback"] = json!(true);
    value["freshAuthority"] = json!(false);
    Ok(value)
}

#[cfg(test)]
pub(crate) mod tests;
