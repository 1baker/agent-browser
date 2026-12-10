//! Explicit adoption of a registered chromiumQ browser after runtime host loss.

use super::daemon::CloseBehavior;
use super::navigation::{
    runtime_engine_accepts_browser_family, runtime_handoff_digest, runtime_handoff_json_digest,
    runtime_handoff_service_repository, runtime_handoff_target_set_digest,
};
use super::recovery::DaemonState;
use crate::native::browser::BrowserManager;
#[cfg(target_os = "linux")]
use crate::native::service_model::BrowserBuild;
use crate::native::service_model::{
    BrowserHealth, BrowserProcess, BrowserProfile, BrowserSession, ServiceBrowserProcessIdentity,
    ServiceState,
};
use crate::native::service_store::ServiceStateRepository;
use crate::process_identity::{observe_process, ObservedProcessIdentity, ProcessObservation};
use crate::runtime_owner_transfer::{
    CandidateOwnerAttachment, OwnerAuthorityClaim, OwnerTransferRequest, ProfileOwner,
    ProfileOwnerState, RuntimeOwnerBinding,
};
use agent_browser_lease_authority::{
    canonical_profile_identity_digest, RuntimeLifecycleIntent as Intent,
    RuntimeLifecycleTransition as Transition,
};
use serde_json::{json, Value};
use std::env;
#[cfg(target_os = "linux")]
use std::fs;
use std::path::Path;

#[derive(PartialEq)]
struct RegisteredOrphan<'a> {
    session: &'a BrowserSession,
    browser: &'a BrowserProcess,
    profile: &'a BrowserProfile,
    recorded: &'a ServiceBrowserProcessIdentity,
    pid: u32,
    endpoint: &'a str,
    profile_digest: String,
    process_digest: String,
    endpoint_digest: String,
}

impl<'a> RegisteredOrphan<'a> {
    fn load(snapshot: &'a ServiceState, name: &str) -> Result<Self, String> {
        let session = snapshot
            .sessions
            .get(name)
            .filter(|session| session.id == name)
            .ok_or("runtime_adopt_session_unregistered")?;
        let [browser_id] = session.browser_ids.as_slice() else {
            return Err("runtime_adopt_browser_ambiguous".into());
        };
        let browser = snapshot
            .browsers
            .get(browser_id)
            .filter(|browser| {
                browser.id == *browser_id
                    && browser.active_session_ids.as_slice() == [name]
                    && browser.profile_id == session.profile_id
            })
            .ok_or("runtime_adopt_browser_registration_mismatch")?;
        let profile = session
            .profile_id
            .as_ref()
            .and_then(|id| {
                snapshot
                    .profiles
                    .get(id)
                    .filter(|profile| profile.id == *id)
            })
            .ok_or("runtime_adopt_profile_unregistered")?;
        let recorded = snapshot
            .browser_process_identities
            .get(browser_id)
            .ok_or("runtime_adopt_process_unregistered")?;
        let pid = browser.pid.ok_or("runtime_adopt_pid_missing")?;
        let endpoint = browser
            .cdp_endpoint
            .as_deref()
            .ok_or("runtime_adopt_endpoint_missing")?;
        let profile_path = recorded
            .user_data_dir
            .as_deref()
            .map(Path::new)
            .filter(|path| path.is_absolute())
            .ok_or("runtime_adopt_profile_path_unavailable")?;
        Ok(Self {
            session,
            browser,
            profile,
            recorded,
            pid,
            endpoint,
            profile_digest: canonical_profile_identity_digest(profile_path)?,
            process_digest: runtime_handoff_json_digest(&recorded.process_identity)?,
            endpoint_digest: runtime_handoff_digest(endpoint),
        })
    }

    fn prior_owner<'s>(
        &self,
        snapshot: &'s ServiceState,
        prior_daemon_exited: bool,
    ) -> Result<Option<&'s ProfileOwner>, String> {
        let registry = &snapshot.runtime_owner_registry;
        if snapshot
            .protected_browser_owner_observations
            .contains_key(&self.browser.id)
            || registry
                .principal_bindings()
                .contains_key(&self.profile_digest)
        {
            return Err("runtime_adopt_protected_owner_requires_authority".into());
        }
        if registry.owners().values().any(|owner| {
            owner.profile_identity_digest != self.profile_digest
                && (owner.browser_id == self.browser.id
                    || owner.daemon_session_route == self.session.id)
        }) {
            return Err("runtime_adopt_owner_ambiguous".into());
        }
        let Some(owner) = registry.owner(&self.profile_digest) else {
            return Ok(None);
        };
        if owner.browser_id != self.browser.id
            || owner.daemon_session_route != self.session.id
            || owner.pending_transfer.is_some()
            || owner.process_instance_digest != self.process_digest
            || !runtime_engine_accepts_browser_family("chrome", &owner.browser_family)
            || owner.cdp_endpoint_identity_digest != self.endpoint_digest
            || !(owner.state == ProfileOwnerState::Orphaned
                || (owner.state == ProfileOwnerState::Ready && prior_daemon_exited))
        {
            return Err("runtime_adopt_owner_mismatch".into());
        }
        Ok(Some(owner))
    }
}

/// Refuse known mismatches before starting a daemon. The receiving daemon
/// repeats verification and attaches over its verified CDP connection.
pub(crate) fn preflight_registered_orphan(
    name: &str,
    prior_daemon_exited: bool,
) -> Result<(), String> {
    let snapshot = runtime_handoff_service_repository()?.load_snapshot()?;
    let orphan = RegisteredOrphan::load(&snapshot, name)?;
    orphan.prior_owner(&snapshot, prior_daemon_exited)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("runtime_adopt_preflight_runtime: {error}"))?
        .block_on(verify_registered_orphan(&orphan))
        .map(|_| ())
}

/// Restore only a missing legacy session projection from its exact reciprocal
/// browser, process, profile and Remote View route bindings.
pub(crate) fn repair_chromiumq_session(
    profile_path: &Path,
    process: &crate::process_identity::ObservedProcessIdentity,
) -> Result<Value, String> {
    use crate::native::remote_view::open::chromiumq::{verify_identity, PROFILE};
    use crate::native::service_model::ViewStreamProvider;
    let repository = runtime_handoff_service_repository()?;
    let original = repository.load_snapshot()?;
    let candidates = original
        .browsers
        .values()
        .filter(|browser| {
            browser.profile_id.as_deref() == Some(PROFILE) && browser.pid == Some(process.pid)
        })
        .collect::<Vec<_>>();
    let [browser] = candidates.as_slice() else {
        return Err(
            "chromiumq_unregistered_live_browser: close that browser window and rerun chromiumQ"
                .into(),
        );
    };
    let [session_name] = browser.active_session_ids.as_slice() else {
        return Err("chromiumq_legacy_session_ambiguous".into());
    };
    if !crate::validation::is_valid_session_name(session_name) || session_name == "chromiumq-entry"
    {
        return Err("chromiumq_legacy_session_invalid".into());
    }
    let recorded = original
        .browser_process_identities
        .get(&browser.id)
        .ok_or("chromiumq_legacy_process_unregistered")?;
    let endpoint = browser
        .cdp_endpoint
        .as_deref()
        .ok_or("chromiumq_endpoint_mismatch")?;
    verify_identity(profile_path, process, &recorded.process_identity, endpoint)?;

    let configured = env::var("AGENT_BROWSER_REMOTE_VIEW_PUBLIC_ORIGIN")
        .map_err(|_| "remote_view_public_origin_missing")?;
    let origin = crate::native::browser_session_remote_view::public_origin(&configured)?;
    let routes = browser
        .view_streams
        .iter()
        .filter(|stream| stream.provider == ViewStreamProvider::RdpGateway)
        .filter_map(|stream| stream.route_id.as_ref())
        .collect::<Vec<_>>();
    let [route_id] = routes.as_slice() else {
        return Err("chromiumq_legacy_viewer_binding_missing_or_ambiguous".into());
    };
    let route = original
        .remote_view_routes
        .get(*route_id)
        .filter(|route| {
            route.browser_id.as_deref() == Some(&browser.id)
                && route.session_id.as_deref() == Some(session_name)
                && route.display_allocation_id == browser.display_allocation_id
        })
        .ok_or("chromiumq_legacy_viewer_binding_mismatch")?;
    let viewer = route
        .external_url
        .as_ref()
        .and_then(|url| url::Url::parse(url).ok())
        .filter(|url| {
            url.origin() == origin.origin()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && url
                    .path()
                    .strip_prefix('/')
                    .is_some_and(|slot| slot.parse::<u32>().is_ok())
        })
        .ok_or("chromiumq_legacy_viewer_url_invalid")?;

    let missing = !original.sessions.contains_key(session_name);
    let mut projected = original.clone();
    if missing {
        projected.sessions.insert(
            session_name.clone(),
            BrowserSession {
                id: session_name.clone(),
                profile_id: Some(PROFILE.into()),
                browser_ids: vec![browser.id.clone()],
                ..BrowserSession::default()
            },
        );
    }
    let orphan = RegisteredOrphan::load(&projected, session_name)?;
    if orphan.profile_digest != canonical_profile_identity_digest(profile_path)? {
        return Err("chromiumq_legacy_profile_mismatch".into());
    }
    let already_attached = !missing
        && original
            .runtime_owner_registry
            .owner(&orphan.profile_digest)
            .is_some_and(|owner| {
                owner.state == ProfileOwnerState::Ready
                    && owner.daemon_session_route == *session_name
                    && owner.browser_id == browser.id
                    && owner.process_instance_digest == orphan.process_digest
                    && owner.cdp_endpoint_identity_digest == orphan.endpoint_digest
                    && owner.pending_transfer.is_none()
            });
    if !already_attached {
        let mut command = json!({"id":uuid::Uuid::new_v4().to_string(),"action":"runtime_adopt"});
        let drain = crate::runtime_adoption::runtime_admission_drain_path()?;
        crate::runtime_adoption::require_runtime_admission(&drain, "runtime_adopt", &command)?;
        if missing {
            // Check the existing owner fences before restoring descriptive state.
            // The adoption path rechecks actual daemon exit and owner authority.
            let prior = orphan.prior_owner(&original, true)?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "chromiumq_legacy_verifier_unavailable")?
                .block_on(verify_registered_orphan(&orphan))?;
            repository.mutate(|current| {
                if current.sessions.contains_key(session_name)
                    || current.browsers.get(&browser.id) != Some(*browser)
                    || current.browser_process_identities.get(&browser.id) != Some(recorded)
                    || current.profiles.get(PROFILE) != original.profiles.get(PROFILE)
                    || current.remote_view_routes.get(*route_id) != Some(route)
                    || orphan.prior_owner(current, true)? != prior
                {
                    return Err("chromiumq_legacy_registration_changed".into());
                }
                verify_identity(profile_path, process, &recorded.process_identity, endpoint)?;
                current
                    .sessions
                    .insert(session_name.clone(), orphan.session.clone());
                Ok(())
            })?;
        }
        let flags = crate::flags::parse_flags(&[]);
        let options = crate::connection::DaemonOptions {
            profile: None,
            runtime_profile: None,
            executable_path: None,
            provider: None,
            cdp: None,
            auto_connect: false,
            service_reconcile_interval_ms: Some(0),
            service_monitor_interval_ms: Some(0),
            ..crate::connection::DaemonOptions::from_flags(&flags)
        };
        match crate::connection::prepare_daemon_for_adoption(session_name, &options)? {
            Some(nonce) => command["_adoptStartupNonce"] = json!(nonce),
            None => command[crate::connection::REGISTERED_ADOPTION_HOST_FIELD] = json!(true),
        }
        let response = crate::connection::send_command_once(&command, session_name)?;
        if !response.success {
            return Err(response
                .error
                .unwrap_or_else(|| "chromiumq_legacy_adoption_failed".into()));
        }
    }
    verify_identity(profile_path, process, &recorded.process_identity, endpoint)?;
    Ok(
        json!({"status":"attached","sessionId":session_name,"sessionName":session_name,
        "profileId":PROFILE,"browserId":browser.id,"pid":process.pid,"viewerUrl":viewer.as_str()}),
    )
}

/// Adopt only in the daemon or isolated lane started by the explicit adopt command.
pub(crate) async fn handle_registered_orphan_adopt(
    cmd: &Value,
    state: &mut DaemonState,
) -> Result<Value, String> {
    let supplied = cmd["_adoptStartupNonce"].as_str();
    let startup = match state.registered_adoption_nonce.as_deref() {
        Some(nonce) if supplied == Some(nonce) => state.registered_adoption_nonce.take(),
        Some(_) => None,
        None => env::var(crate::connection::REGISTERED_ADOPTION_STARTUP_ENV)
            .ok()
            .filter(|startup| {
                supplied == Some(startup.as_str())
                    && env::var("AGENT_BROWSER_SESSION").as_deref() == Ok(state.session_id.as_str())
            }),
    }
    .ok_or("runtime_adopt_startup_required")?;
    if state.browser.is_some() {
        return Err("runtime_adopt_browser_already_attached".into());
    }
    let name = &state.session_id;
    let prior_daemon_exited = startup.starts_with("exited:");
    let repository = runtime_handoff_service_repository()?;
    let snapshot = repository.load_snapshot()?;
    let orphan = RegisteredOrphan::load(&snapshot, name)?;
    let prior = orphan.prior_owner(&snapshot, prior_daemon_exited)?;
    let verified = verify_registered_orphan(&orphan).await?;
    let manager =
        BrowserManager::attach_retained_targets(orphan.endpoint.to_owned(), verified.client, None)
            .await?;

    let owner = repository.mutate(|current| {
        if RegisteredOrphan::load(current, name)? != orphan
            || observe_process(orphan.pid) != ProcessObservation::Observed(verified.process.clone())
            || orphan.prior_owner(current, prior_daemon_exited)? != prior
        {
            return Err("runtime_adopt_registration_changed".into());
        }
        commit_registered_orphan(current, &orphan, prior, &manager, &startup)
    })?;
    state.runtime_owner_binding = Some(RuntimeOwnerBinding::effect_capable(owner));
    state.reset_input_state();
    state.attached_runtime_profile = orphan.recorded.runtime_profile.clone();
    state.attached_browser_pid = Some(orphan.pid);
    state.close_behavior = CloseBehavior::Detach;
    state.browser = Some(manager);
    state.subscribe_to_browser_events();
    state.start_fetch_handler();
    state.start_dialog_handler();
    Ok(json!({"adopted": true, "sessionName": state.session_id, "browserPid": orphan.pid}))
}

/// Update the runtime owner and existing browser health in one repository
/// mutation. Session, tab, profile and lease records retain their identities.
fn commit_registered_orphan(
    current: &mut ServiceState,
    orphan: &RegisteredOrphan<'_>,
    prior: Option<&ProfileOwner>,
    manager: &BrowserManager,
    startup: &str,
) -> Result<OwnerAuthorityClaim, String> {
    let mut generation = prior.map_or(0, |owner| owner.owner_generation);
    if let Some(owner) = prior.filter(|owner| owner.state == ProfileOwnerState::Ready) {
        let Transition::LegacyOwnerRevoked(revoked) = current
            .apply_runtime_lifecycle_transition_atomically(Intent::RevokeLegacyOwner {
                profile_identity_digest: orphan.profile_digest.clone(),
                logical_browser_id: orphan.browser.id.clone(),
                expected_daemon_session_route: orphan.session.id.clone(),
                expected_owner_id: owner.owner_id.clone(),
                expected_owner_generation: generation,
            })?
        else {
            return Err("runtime_adopt_owner_revoke_failed".into());
        };
        generation = revoked.owner_generation;
    }
    let transfer_nonce_digest = runtime_handoff_digest(startup);
    let request = OwnerTransferRequest {
        mode: crate::runtime_adoption::BrowserAdoptionMode::OrphanAdoption,
        logical_browser_id: orphan.browser.id.clone(),
        profile_identity_digest: orphan.profile_digest.clone(),
        expected_owner_id: prior.map(|owner| owner.owner_id.clone()),
        expected_owner_generation: generation,
        candidate_owner_id: format!("owner-{}", &transfer_nonce_digest[..20]),
        candidate_daemon_session_route: orphan.session.id.clone(),
        process_instance_digest: orphan.process_digest.clone(),
        browser_family: "chrome".into(),
        cdp_endpoint_identity_digest: orphan.endpoint_digest.clone(),
        target_set_digest: runtime_handoff_target_set_digest(manager)?,
        selected_target_identity_digest: runtime_handoff_digest(manager.active_target_id()?),
        transfer_nonce_digest,
    };
    let Transition::TransferPrepared(proposal) =
        current.apply_runtime_lifecycle_transition_atomically(Intent::BeginTransfer(request))?
    else {
        return Err("runtime_adopt_owner_prepare_failed".into());
    };
    let attachment = CandidateOwnerAttachment::from_request(
        &proposal.request,
        proposal.candidate_owner_generation,
    );
    let Transition::CandidateCommitted(_) = current
        .apply_runtime_lifecycle_transition_atomically(Intent::CommitCandidate(attachment))?
    else {
        return Err("runtime_adopt_owner_commit_failed".into());
    };
    let row = current
        .browsers
        .get_mut(&orphan.browser.id)
        .ok_or("runtime_adopt_browser_unregistered")?;
    row.health = BrowserHealth::Ready;
    row.last_error = None;
    let owner = current
        .runtime_owner_registry
        .owner(&orphan.profile_digest)
        .ok_or("runtime_adopt_owner_missing")?;
    Ok(OwnerAuthorityClaim::from_owner(owner))
}

struct VerifiedOrphanEndpoint {
    client: std::sync::Arc<agent_browser_cdp::client::CdpClient>,
    process: crate::process_identity::ObservedProcessIdentity,
}

#[cfg(target_os = "linux")]
async fn verify_registered_orphan(
    orphan: &RegisteredOrphan<'_>,
) -> Result<VerifiedOrphanEndpoint, String> {
    use crate::process_identity::{observe_process, ProcessObservation};

    let (session, profile, recorded, pid, endpoint) = (
        orphan.session,
        orphan.profile,
        orphan.recorded,
        orphan.pid,
        orphan.endpoint,
    );
    let identity = &recorded.process_identity;
    let ProcessObservation::Observed(before) = observe_process(pid) else {
        return Err("runtime_adopt_process_unavailable".into());
    };
    if pid != identity.pid
        || identity.start_token.is_empty()
        || before.start_token.as_deref() != Some(identity.start_token.as_str())
        || before.executable_path.is_none()
        || before.executable_path != identity.executable_path
    {
        return Err("runtime_adopt_process_mismatch".into());
    }
    let profile_path = recorded
        .user_data_dir
        .as_deref()
        .filter(|path| Path::new(path).is_absolute())
        .and_then(|path| fs::canonicalize(path).ok())
        .filter(|path| path.is_dir())
        .ok_or("runtime_adopt_profile_path_unavailable")?;
    let args = before
        .command_line
        .as_ref()
        .ok_or("runtime_adopt_process_args_unavailable")?;
    let mut profile_args = args
        .iter()
        .enumerate()
        .filter(|(_, argument)| {
            argument.as_str() == "--user-data-dir" || argument.starts_with("--user-data-dir=")
        })
        .map(|(index, argument)| {
            argument
                .strip_prefix("--user-data-dir=")
                .or_else(|| args.get(index + 1).map(String::as_str))
        });
    let same_profile = |path: &str| {
        Path::new(path).is_absolute()
            && fs::canonicalize(path).is_ok_and(|observed| observed == profile_path)
    };
    if !profile.user_data_dir.as_deref().is_some_and(same_profile)
        || !profile_args.next().flatten().is_some_and(same_profile)
        || profile_args.next().is_some()
    {
        return Err("runtime_adopt_profile_mismatch".into());
    }
    let launch_build = session
        .browser_capability_launch
        .as_ref()
        .and_then(|launch| launch["browserBuild"].as_str());
    if launch_build.is_some_and(|build| build != "stealthcdp_chromium")
        || profile
            .browser_build
            .is_some_and(|build| build != BrowserBuild::StealthcdpChromium)
        || (launch_build.is_none() && profile.browser_build.is_none())
    {
        return Err("runtime_adopt_browser_build_unverified".into());
    }
    let manifests = crate::flags::load_browser_build_manifest_status()?;
    let manifest = manifests
        .get("stealthcdp_chromium")
        .ok_or("runtime_adopt_build_manifest_unverified")?;
    let expected_digest = manifest["executableSha256"]
        .as_str()
        .filter(|_| manifest["ready"] == true && manifest["schema"] == "chromiumQ.artifact.v1")
        .ok_or("runtime_adopt_build_manifest_unverified")?;
    if crate::install::file_sha256(Path::new(&format!("/proc/{pid}/exe"))).as_deref()
        != Ok(expected_digest)
    {
        return Err("runtime_adopt_executable_digest_mismatch".into());
    }

    let url = url::Url::parse(endpoint).map_err(|_| "runtime_adopt_endpoint_invalid")?;
    let host = url.host_str().ok_or("runtime_adopt_endpoint_invalid")?;
    let address = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .map_err(|_| "runtime_adopt_endpoint_invalid")?;
    if url.scheme() != "ws"
        || !address.is_loopback()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url
            .path()
            .strip_prefix("/devtools/browser/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    {
        return Err("runtime_adopt_endpoint_invalid".into());
    }
    if url.port().is_none() {
        return Err("runtime_adopt_endpoint_invalid".into());
    }
    let mut version_url = url.clone();
    version_url
        .set_scheme("http")
        .map_err(|_| "runtime_adopt_endpoint_invalid")?;
    version_url.set_path("/json/version");
    let response = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .map_err(|_| "runtime_adopt_endpoint_client_unavailable")?
        .get(version_url)
        .send()
        .await
        .map_err(|_| "runtime_adopt_endpoint_version_unavailable")?;
    if !response.status().is_success() {
        return Err("runtime_adopt_endpoint_version_unavailable".into());
    }
    let version: agent_browser_cdp::types::BrowserVersionInfo = response
        .json()
        .await
        .map_err(|_| "runtime_adopt_endpoint_version_invalid")?;
    let expected_version = manifest["chromeVersion"]
        .as_str()
        .and_then(|value| value.split_whitespace().last())
        .ok_or("runtime_adopt_build_version_missing")?;
    if version.web_socket_debugger_url.as_deref() != Some(endpoint)
        || !version.browser.as_deref().is_some_and(|product| {
            product.split_once('/').is_some_and(|(family, build)| {
                matches!(family, "Chrome" | "Chromium" | "HeadlessChrome")
                    && build == expected_version
            })
        })
    {
        return Err("runtime_adopt_endpoint_version_mismatch".into());
    }
    let (client, processes) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let client = agent_browser_cdp::client::CdpClient::connect(endpoint).await?;
        let processes = client
            .send_command_no_params("SystemInfo.getProcessInfo", None)
            .await?;
        Ok::<_, String>((std::sync::Arc::new(client), processes))
    })
    .await
    .map_err(|_| "runtime_adopt_endpoint_identity_timeout")??;
    let browser_pids = processes["processInfo"]
        .as_array()
        .ok_or("runtime_adopt_endpoint_process_missing")?
        .iter()
        .filter(|process| process["type"] == "browser")
        .map(|process| process["id"].as_u64())
        .collect::<Vec<_>>();
    if browser_pids != [Some(u64::from(pid))]
        || observe_process(pid) != ProcessObservation::Observed(before.clone())
    {
        return Err("runtime_adopt_endpoint_process_mismatch".into());
    }
    Ok(VerifiedOrphanEndpoint {
        client,
        process: before,
    })
}

#[cfg(not(target_os = "linux"))]
async fn verify_registered_orphan(
    _orphan: &RegisteredOrphan<'_>,
) -> Result<VerifiedOrphanEndpoint, String> {
    Err("runtime_adopt_platform_unsupported".into())
}
