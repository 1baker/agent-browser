//! Desktop inventory, private-display admission and owned cleanup, and RAM alerts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::Child;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::browser_session_store::BrowserSessionSqliteStore;
use super::service_resources::{collect_process_samples, ProcessSample};
use agent_browser_service_model::{BrowserSessionState, RecordedProcessIdentity};

const DESKTOP_LIMIT: usize = 3;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DisplayProcess {
    pid: u32,
    display: u16,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PrivateDisplayLaunch {
    pid: u32,
    start_token: String,
    display: u16,
    browser_pid: u32,
    browser_start_token: String,
    desktop_executable: String,
    #[serde(default)]
    disposable_profile_directory: Option<std::path::PathBuf>,
    created_at: String,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowserLaunchProjection {
    identity: RecordedProcessIdentity,
    display: Option<u16>,
    profile_directory: std::path::PathBuf,
    disposable: bool,
    created_at: String,
}

fn browser_record_directory() -> Result<std::path::PathBuf, String> {
    let state = super::service_store::default_service_state_path()?;
    Ok(state
        .parent()
        .ok_or("browser_registry_directory_unavailable")?
        .join("browser-launches"))
}

fn browser_record_path(pid: u32, token: &str) -> Result<std::path::PathBuf, String> {
    let birth = Sha256::digest(token.as_bytes());
    Ok(browser_record_directory()?.join(format!("{pid}-{birth:x}.json")))
}

pub(super) fn lock_disposable_browser_admission() -> Result<fs::File, String> {
    let lock = lock_admission("disposable-browser")
        .map_err(|error| format!("disposable_browser_inventory_unavailable: {error}"))?;
    let stored = BrowserSessionSqliteStore::default_session_state_read_only()?;
    if disposable_process_occupancy(stored.as_ref())?
        >= agent_browser_service_model::MAX_DISPOSABLE_BROWSERS
    {
        return Err("disposable_browser_cap_reached: maximum 2 disposable browsers".into());
    }
    Ok(lock)
}

fn disposable_process_occupancy(stored: Option<&BrowserSessionState>) -> Result<usize, String> {
    let mut occupied = BTreeSet::new();
    if let Some(state) = stored {
        for browser in state
            .browsers
            .values()
            .filter(|row| state.disposable_profiles.contains_key(&row.profile_id))
        {
            match crate::process_identity::observe_process(browser.pid) {
                crate::process_identity::ProcessObservation::Missing => {}
                crate::process_identity::ProcessObservation::Observed(_) => {
                    occupied.insert(browser.pid);
                }
                _ => return Err("disposable_browser_inventory_unavailable".into()),
            }
        }
    }
    let records = match fs::read_dir(browser_record_directory()?) {
        Ok(records) => Some(records),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("disposable_browser_inventory_unavailable: {error}")),
    };
    if let Some(records) = records {
        for entry in records {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let raw = match fs::read(&path) {
                Ok(raw) => raw,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(format!("disposable_browser_inventory_unavailable: {error}"))
                }
            };
            let launch: BrowserLaunchProjection = serde_json::from_slice(&raw)
                .map_err(|error| format!("disposable_browser_inventory_unavailable: {error}"))?;
            if !launch.disposable || occupied.contains(&launch.identity.pid) {
                continue;
            }
            match crate::process_identity::observe_process(launch.identity.pid) {
                crate::process_identity::ProcessObservation::Missing => {}
                crate::process_identity::ProcessObservation::Observed(process)
                    if process.start_token.as_deref() == Some(&launch.identity.start_token) =>
                {
                    occupied.insert(launch.identity.pid);
                }
                crate::process_identity::ProcessObservation::Observed(process)
                    if process.start_token.is_some() => {}
                _ => return Err("disposable_browser_inventory_unavailable".into()),
            }
        }
    }
    Ok(occupied.len())
}

pub(super) fn record_browser_launch(
    pid: u32,
    display: Option<&str>,
    profile: &Path,
    disposable: bool,
) -> Result<std::path::PathBuf, String> {
    let identity = crate::process_identity::capture_process_identity(pid, None, None)
        .ok_or("browser_registry_identity_unavailable")?;
    let file = browser_record_path(pid, &identity.start_token)?;
    let launch = BrowserLaunchProjection {
        identity,
        display: display.and_then(display_number),
        profile_directory: profile.to_path_buf(),
        disposable,
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    super::browser_session_store::write_private_json_atomic(&file, &launch)?;
    Ok(file)
}

fn browser_launch(
    pid: u32,
    token: &str,
    executable: Option<&str>,
) -> Option<BrowserLaunchProjection> {
    let launch: BrowserLaunchProjection =
        serde_json::from_slice(&fs::read(browser_record_path(pid, token).ok()?).ok()?).ok()?;
    (launch.identity.pid == pid
        && launch.identity.start_token == token
        && executable.is_some()
        && launch.identity.executable_path.as_deref() == executable)
        .then_some(launch)
}

/// An orphan PID alone never grants teardown authority. Require the exact
/// recorded managed launch whose disposable profile is the selected allocation.
pub(super) fn qualifies_disposable_launch(
    process: &crate::process_identity::ObservedProcessIdentity,
    allocation: &agent_browser_service_model::ManagedDisposableProfile,
) -> bool {
    process
        .start_token
        .as_deref()
        .and_then(|token| browser_launch(process.pid, token, process.executable_path.as_deref()))
        .is_some_and(|launch| {
            launch.disposable
                && launch.profile_directory == Path::new(&allocation.profile.user_data_dir)
        })
}

fn launch_record_directory() -> Result<std::path::PathBuf, String> {
    let state = super::service_store::default_service_state_path()?;
    Ok(state
        .parent()
        .ok_or("desktop_registry_directory_unavailable")?
        .join("desktop-launches"))
}

fn launch_record_path(pid: u32, start_token: &str) -> Result<std::path::PathBuf, String> {
    let birth = Sha256::digest(start_token.as_bytes());
    Ok(launch_record_directory()?.join(format!("{pid}-{birth:x}.json")))
}

pub(super) fn record_path_for_process(pid: u32) -> Option<std::path::PathBuf> {
    let crate::process_identity::ProcessObservation::Observed(process) =
        crate::process_identity::observe_process(pid)
    else {
        return None;
    };
    launch_record_path(pid, process.start_token.as_deref()?).ok()
}

pub(super) fn record_private_display(
    pid: u32,
    browser_pid: u32,
    display: &str,
    disposable_profile_directory: Option<&Path>,
) -> Result<(), String> {
    let identify = |pid| match crate::process_identity::observe_process(pid) {
        crate::process_identity::ProcessObservation::Observed(process) => Ok(process),
        _ => Err("desktop_launch_identity_unavailable"),
    };
    let desktop = identify(pid)?;
    let browser = identify(browser_pid)?;
    let launch = PrivateDisplayLaunch {
        pid,
        start_token: desktop
            .start_token
            .ok_or("desktop_launch_start_token_unavailable")?,
        display: display_number(display).ok_or("desktop_launch_display_invalid")?,
        browser_pid,
        browser_start_token: browser
            .start_token
            .ok_or("desktop_launch_start_token_unavailable")?,
        desktop_executable: desktop
            .executable_path
            .ok_or("desktop_launch_executable_unavailable")?,
        disposable_profile_directory: disposable_profile_directory.map(Path::to_path_buf),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    super::browser_session_store::write_private_json_atomic(
        &launch_record_path(pid, &launch.start_token)?,
        &launch,
    )
}

static CLOSING_DESKTOPS: Mutex<BTreeMap<std::path::PathBuf, Child>> = Mutex::new(BTreeMap::new());

pub(super) fn defer_private_desktop_shutdown(children: &mut Vec<Child>) {
    let mut closing = CLOSING_DESKTOPS
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    closing.extend(children.drain(..).filter_map(|mut child| {
        if child.try_wait().is_ok_and(|status| status.is_some()) {
            return None;
        }
        Some((record_path_for_process(child.id())?, child))
    }));
}

/// Called by disposable-profile cleanup after directory removal. Only a
/// registered process with the original executable and birth identity can
/// be stopped. State from before this registry cannot grant desktop custody.
pub(super) fn stop_private_desktops_after_profile_removal(profile: &Path) -> Result<(), String> {
    use crate::process_identity::{
        observe_process, ProcessObservation, VerifiedProcessSignal, VerifiedProcessTermination,
    };
    use agent_browser_service_model::RecordedProcessIdentity;

    match fs::symlink_metadata(profile) {
        Ok(_) => return Err("desktop_retirement_profile_still_present".into()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("desktop_retirement_profile_read_failed: {error}")),
    }
    let entries = match fs::read_dir(launch_record_directory()?) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("desktop_registry_read_failed: {error}")),
    };
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        if entry
            .path()
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("json")
        {
            continue;
        }
        let raw = match fs::read(entry.path()) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("desktop_registry_read_failed: {error}")),
        };
        let launch: PrivateDisplayLaunch =
            serde_json::from_slice(&raw).map_err(|error| error.to_string())?;
        if launch.disposable_profile_directory.as_deref() != Some(profile)
            || entry.path() != launch_record_path(launch.pid, &launch.start_token)?
        {
            continue;
        }
        match observe_process(launch.browser_pid) {
            ProcessObservation::Missing => {}
            ProcessObservation::Observed(process)
                if process
                    .start_token
                    .as_deref()
                    .is_some_and(|token| token != launch.browser_start_token) => {}
            _ => return Err("desktop_retirement_browser_exit_unproven".into()),
        }
        let identity = RecordedProcessIdentity {
            pid: launch.pid,
            start_token: launch.start_token,
            executable_path: Some(launch.desktop_executable),
            browser_family: None,
        };
        let desktop_reused = matches!(
            observe_process(launch.pid),
            ProcessObservation::Observed(ref process)
                if process.start_token.as_deref().is_some_and(|token| token != identity.start_token)
        );
        let process = if desktop_reused {
            None
        } else {
            VerifiedProcessTermination::open(&identity)?
        };
        if let Some(process) = process {
            process.signal(VerifiedProcessSignal::Terminate)?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while process.is_running()? {
                if std::time::Instant::now() >= deadline {
                    return Err("desktop_retirement_exit_unproven".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
        if let Some(mut child) = CLOSING_DESKTOPS
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&entry.path())
        {
            child.wait().map_err(|error| error.to_string())?;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("desktop_registry_remove_failed: {error}")),
        }
    }
    Ok(())
}

fn private_launch(
    process: &DisplayProcess,
    sample: Option<&ProcessSample>,
) -> Option<PrivateDisplayLaunch> {
    let token = sample?.start_token.as_deref()?;
    let launch: PrivateDisplayLaunch =
        serde_json::from_slice(&fs::read(launch_record_path(process.pid, token).ok()?).ok()?)
            .ok()?;
    (launch.pid == process.pid && launch.display == process.display && launch.start_token == token)
        .then_some(launch)
}

/// Serialize census plus private Xvfb launch across Agent Browser daemons for
/// the current UID. Remote View remains an independent launcher in Slice A.
pub(super) fn lock_private_display_admission() -> Result<fs::File, String> {
    lock_admission("desktop").map_err(|error| format!("desktop_inventory_unavailable: {error}"))
}

fn lock_admission(resource: &str) -> Result<fs::File, String> {
    let uid = unsafe { libc::geteuid() };
    let path = format!("/tmp/agent-browser-{resource}-admission-{uid}.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| "admission lock unavailable")?;
    let metadata = file.metadata().map_err(|_| "admission lock metadata")?;
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("admission lock ownership".into());
    }
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err("admission lock busy".into());
    }
    Ok(file)
}

fn display_number(value: &str) -> Option<u16> {
    let value = value.strip_prefix(':')?;
    let (number, screen) = value.split_once('.').unwrap_or((value, "0"));
    screen.parse::<u16>().ok()?;
    number.parse().ok()
}

fn observed_displays(proc_root: &Path, uid: u32) -> io::Result<Vec<DisplayProcess>> {
    let mut displays = Vec::new();
    for entry in fs::read_dir(proc_root)? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let status = match fs::read_to_string(entry.path().join("status")) {
            Ok(status) => status,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let effective_uid = status
            .lines()
            .find_map(|line| {
                line.strip_prefix("Uid:")?
                    .split_whitespace()
                    .nth(1)?
                    .parse::<u32>()
                    .ok()
            })
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "process UID unknown"))?;
        if effective_uid != uid {
            continue;
        }
        let argv = match fs::read(entry.path().join("cmdline")) {
            Ok(argv) => argv,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut argv = argv.split(|byte| *byte == 0).filter(|arg| !arg.is_empty());
        let Some(program) = argv.next() else {
            continue;
        };
        let program = String::from_utf8_lossy(program);
        let executable = Path::new(program.as_ref())
            .file_name()
            .and_then(|name| name.to_str());
        if matches!(executable, Some("Xvfb" | "Xorg")) {
            let display = argv
                .filter_map(|arg| std::str::from_utf8(arg).ok())
                .find_map(display_number)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "display unknown"))?;
            displays.push(DisplayProcess { pid, display });
        }
    }
    displays.sort_unstable_by_key(|process| (process.display, process.pid));
    Ok(displays)
}

fn require_capacity(
    proc_root: &Path,
    uid: u32,
    retained_display: Option<u16>,
) -> Result<(), String> {
    let current = observed_displays(proc_root, uid)
        .map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    let occupied: BTreeSet<_> = current
        .iter()
        .map(|process| process.display)
        .filter(|display| Some(*display) != retained_display)
        .collect();
    if occupied.len() >= DESKTOP_LIMIT {
        return Err(format!(
            "desktop_cap_reached: active displays {}",
            occupied
                .iter()
                .map(|display| format!(":{display}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

pub(super) fn require_private_display_capacity() -> Result<(), String> {
    let state = super::service_store::load_default_service_state_snapshot()
        .map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    let (managed, identities) =
        managed_inventory().map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    let retained = retained_display(&state, &managed, &identities)
        .map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    require_capacity(Path::new("/proc"), unsafe { libc::geteuid() }, retained)
}

fn managed_inventory(
) -> Result<(BrowserSessionState, BTreeMap<u32, RecordedProcessIdentity>), String> {
    let path = BrowserSessionSqliteStore::default_sqlite_path()?;
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(_) => return Err("browser_runtime_inventory_readback_required".into()),
    }
    let store = BrowserSessionSqliteStore::open_read_only(&path)?;
    let state = store.load_session_state()?;
    let identities = state
        .browsers
        .values()
        .filter_map(|browser| {
            super::browser_launch_custody_store::published_process_identity(
                store.remote_view_read_connection(),
                browser,
            )
            .ok()
            .flatten()
            .map(|identity| (browser.pid, identity))
        })
        .collect();
    Ok((state, identities))
}

fn display_from_environment(bytes: &[u8]) -> Option<u16> {
    let mut values = bytes
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.strip_prefix(b"DISPLAY="));
    let display = display_number(std::str::from_utf8(values.next()?).ok()?)?;
    values.next().is_none().then_some(display)
}

/// A native launch record binds the retained owner to an exact browser PID
/// but older rows omit display. Read only DISPLAY from that process and
/// re-check its birth identity before accepting the exclusion.
fn retained_display(
    state: &super::service_model::ServiceState,
    managed: &BrowserSessionState,
    identities: &BTreeMap<u32, RecordedProcessIdentity>,
) -> Result<Option<u16>, String> {
    use super::remote_view::open::chromiumq::PROFILE;
    use crate::process_identity::{
        observe_process, recorded_process_is_running, ProcessObservation,
    };
    let boot = crate::process_identity::current_boot_epoch();
    let mut retained = BTreeSet::new();
    for browser in state.browsers.values().filter(|browser| {
        boot.is_some()
            && browser.boot_epoch == boot
            && browser.profile_id.as_deref() == Some(PROFILE)
    }) {
        let Some(identity) = state.browser_process_identities.get(&browser.id) else {
            continue;
        };
        if browser.pid == Some(identity.process_identity.pid)
            && recorded_process_is_running(&identity.process_identity).unwrap_or(false)
        {
            retained.insert(
                browser
                    .display_name
                    .as_deref()
                    .and_then(display_number)
                    .ok_or("retained_display_missing")?,
            );
        }
    }
    for browser in managed.browsers.values().filter(|browser| {
        browser.profile_id == PROFILE && !managed.idle_closed_browsers.contains_key(&browser.id)
    }) {
        if matches!(observe_process(browser.pid), ProcessObservation::Missing) {
            continue;
        }
        let identity = identities
            .get(&browser.pid)
            .ok_or("retained_browser_identity_unavailable")?;
        if !recorded_process_is_running(identity)? {
            continue;
        }
        if let Some(display) = browser_launch(
            identity.pid,
            &identity.start_token,
            identity.executable_path.as_deref(),
        )
        .and_then(|launch| launch.display)
        {
            retained.insert(display);
            continue;
        }
        let mut environment = Vec::new();
        fs::File::open(format!("/proc/{}/environ", browser.pid))
            .and_then(|file| file.take(1_048_577).read_to_end(&mut environment))
            .map_err(|_| "retained_display_unavailable")?;
        if environment.len() > 1_048_576 || !recorded_process_is_running(identity)? {
            return Err("retained_display_identity_changed".into());
        }
        retained.insert(display_from_environment(&environment).ok_or("retained_display_missing")?);
    }
    match retained.len() {
        0 => Ok(None),
        1 => Ok(retained.first().copied()),
        _ => Err("ambiguous retained display".into()),
    }
}

pub(crate) fn status() -> Result<Value, String> {
    let (processes, mut warnings) = collect_process_samples();
    let state =
        super::service_store::load_default_service_state_snapshot().unwrap_or_else(|error| {
            warnings.push(format!("service_inventory_unavailable: {error}"));
            Default::default()
        });
    let (managed, identities) = managed_inventory().unwrap_or_else(|error| {
        warnings.push(format!("browser_inventory_unavailable: {error}"));
        Default::default()
    });
    let displays = observed_displays(Path::new("/proc"), unsafe { libc::geteuid() })
        .map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    let retained = retained_display(&state, &managed, &identities).unwrap_or_else(|error| {
        warnings.push(format!("retained_display_unavailable: {error}"));
        None
    });
    let desktop_rows: Vec<_> = displays
        .iter()
        .map(|display| {
            let sample = processes.iter().find(|sample| sample.pid == display.pid);
            let display_name = format!(":{}", display.display);
            let launch = private_launch(display, sample);
            let retained = retained == Some(display.display);
            let browser = if retained {
                managed.browsers.values().find(|browser| {
                    browser.profile_id == super::remote_view::open::chromiumq::PROFILE
                        && identities.contains_key(&browser.pid)
                })
            } else {
                launch.as_ref().and_then(|launch| managed.browsers.values().find(|browser| {
                    browser.pid == launch.browser_pid
                        && processes.iter().any(|sample| sample.pid == browser.pid
                            && sample.start_token.as_deref() == Some(&launch.browser_start_token))
                }))
            };
            let session = browser.and_then(|browser| browser.active_session_ids.iter()
                .filter_map(|id| managed.sessions.get(id))
                .max_by_key(|session| session.last_activity_at_ms));
            let purpose = session.and_then(|row| row.current_tab_id.as_ref())
                .and_then(|tab| managed.tab_metadata.get(tab))
                .and_then(|metadata| metadata.purpose.as_deref().or(metadata.task_name.as_deref()));
            json!({
                "pid": display.pid,
                "display": display_name,
                "purpose": purpose,
                "kind": if retained { "retained" }
                    else if browser.is_some_and(|row| managed.disposable_profiles.contains_key(&row.profile_id)) { "disposable" }
                    else if launch.is_some() { "service" } else { "external" },
                "ownerSession": session.map(|row| row.id.as_str()),
                "createdAt": launch.as_ref().map(|row| row.created_at.as_str()),
                "lastActivityAtMs": session.map(|row| row.last_activity_at_ms),
                "ageSeconds": sample.and_then(|row| row.age_seconds),
                "rssBytes": sample.and_then(|row| row.rss_bytes),
            })
        })
        .collect();
    let browser_rows: Vec<_> = processes
        .iter()
        .filter(|sample| chrome_process(sample))
        .map(|sample| {
            let matches = |identity: &RecordedProcessIdentity| {
                identity.pid == sample.pid
                    && sample.start_token.as_deref() == Some(identity.start_token.as_str())
                    && sample.executable == identity.executable_path
            };
            let launch = sample.start_token.as_deref().and_then(|token| {
                browser_launch(sample.pid, token, sample.executable.as_deref())
            });
            let browser = (launch.is_some() || identities.get(&sample.pid).is_some_and(matches))
                .then(|| managed.browsers.values().find(|browser| browser.pid == sample.pid))
                .flatten();
            let projected = state.browsers.values().find(|browser| {
                state.browser_process_identities.get(&browser.id)
                    .is_some_and(|identity| matches(&identity.process_identity))
            });
            let session = browser.and_then(|browser| browser.active_session_ids.iter()
                .filter_map(|id| managed.sessions.get(id))
                .max_by_key(|session| session.last_activity_at_ms));
            let service_session = projected.and_then(|browser| browser.active_session_ids.iter()
                .find_map(|id| state.sessions.get(id)));
            let disposable = browser.is_some_and(|row| managed.disposable_profiles.contains_key(&row.profile_id))
                || launch.as_ref().is_some_and(|row| row.disposable);
            let retained_browser = browser.is_some_and(|row| row.profile_id == super::remote_view::open::chromiumq::PROFILE)
                || projected.is_some_and(|row| row.profile_id.as_deref() == Some(super::remote_view::open::chromiumq::PROFILE));
            let kind = if disposable { "disposable" } else if retained_browser { "retained" }
                else if launch.is_some() || browser.is_some() || projected.is_some() { "service" } else { "unowned" };
            let projected_display = projected.and_then(|row| row.display_name.as_deref()).and_then(display_number);
            let display = if retained_browser { retained } else { projected_display }
                .or_else(|| launch.as_ref().and_then(|row| row.display))
                .or_else(|| sample.command.iter().find_map(|arg| display_number(arg.strip_prefix("--display=")?)));
            let viewer_activity = projected.and_then(|browser| state.viewer_leases.values()
                .filter(|lease| lease.browser_id.as_deref() == Some(browser.id.as_str()))
                .filter_map(|lease| lease.last_heartbeat_at.as_deref().or(lease.created_at.as_deref()))
                .max());
            json!({
                "pid": sample.pid,
                "kind": kind,
                "ownerSession": session.map(|row| row.id.as_str()).or_else(|| service_session.map(|row| row.id.as_str())),
                "orphan": disposable && session.is_none(),
                "display": display.map(|display| format!(":{display}")),
                "createdAt": launch.as_ref().map(|row| row.created_at.as_str())
                    .or_else(|| service_session.and_then(|row| row.created_at.as_deref())),
                "createdAtMs": session.map(|row| row.created_at_ms),
                "lastViewerActivityAt": viewer_activity,
                "lastActivityAtMs": session.map(|row| row.last_activity_at_ms),
                "ageSeconds": sample.age_seconds,
                "rssBytes": sample.rss_bytes,
            })
        })
        .collect();
    Ok(json!({"desktops": desktop_rows, "browsers": browser_rows, "warnings": warnings}))
}

fn chrome_process(sample: &ProcessSample) -> bool {
    sample
        .executable
        .as_deref()
        .or_else(|| sample.command.first().map(String::as_str))
        .and_then(|program| Path::new(program).file_name())
        .and_then(|program| program.to_str())
        .is_some_and(|program| {
            let program = program.to_ascii_lowercase();
            (program.starts_with("chrome")
                || program.starts_with("chromium")
                || program == "google-chrome")
                && !program.contains("crashpad")
        })
}

fn meminfo_available_percent(meminfo: &str) -> Option<f64> {
    let kib = |field: &str| {
        meminfo.lines().find_map(|line| {
            let mut fields = line.strip_prefix(field)?.split_whitespace();
            let value = fields.next()?.parse::<u64>().ok()?;
            (fields.next()? == "kB").then_some(value)
        })
    };
    let total = kib("MemTotal:")?;
    let available = kib("MemAvailable:")?;
    (total > 0 && available <= total).then_some(available as f64 * 100.0 / total as f64)
}

fn ram_pressure(
    processes: &[ProcessSample],
    meminfo: &str,
    rss_limit: u64,
    available_limit: u64,
) -> Result<(u64, f64, bool), String> {
    let browser_rss = processes
        .iter()
        .filter(|row| chrome_process(row))
        .filter_map(|row| row.rss_bytes)
        .fold(0_u64, u64::saturating_add);
    let available = meminfo_available_percent(meminfo).ok_or("ram_guard_meminfo_unavailable")?;
    Ok((
        browser_rss,
        available,
        browser_rss > rss_limit || available < available_limit as f64,
    ))
}

fn threshold(key: &str, default: u64, maximum: u64) -> Result<u64, String> {
    match std::env::var(key) {
        Ok(value) => value
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0 && *n <= maximum)
            .ok_or_else(|| format!("ram_guard_invalid_threshold: {key}")),
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(_) => Err(format!("ram_guard_invalid_threshold: {key}")),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum AlertTransition {
    Warn,
    Clear,
    NoChange,
}

fn alert_transition(
    previous: Option<chrono::DateTime<chrono::Utc>>,
    pressure: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> AlertTransition {
    match (previous, pressure) {
        (Some(last), true) if now.signed_duration_since(last) < chrono::Duration::minutes(30) => {
            AlertTransition::NoChange
        }
        (_, true) => AlertTransition::Warn,
        (Some(_), false) => AlertTransition::Clear,
        (None, false) => AlertTransition::NoChange,
    }
}

pub(super) fn check_ram_pressure(
    owner: super::browser_session_host::SharedBrowserSessionHost,
) -> Result<(), String> {
    let rss_limit = threshold(
        "AGENT_BROWSER_RAM_BROWSER_RSS_BYTES",
        8_000_000_000,
        u64::MAX,
    )?;
    let available_limit = threshold("AGENT_BROWSER_RAM_AVAILABLE_PERCENT", 15, 100)?;
    let (processes, warnings) = collect_process_samples();
    if !warnings.is_empty() {
        return Err("ram_guard_process_inventory_unavailable".into());
    }
    let meminfo = fs::read_to_string("/proc/meminfo").map_err(|error| error.to_string())?;
    let (browser_rss, available, pressure) =
        ram_pressure(&processes, &meminfo, rss_limit, available_limit)?;
    let reaped =
        pressure.then(|| super::browser_session_host::reap_shared_disposables(owner, false));
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute());
    let Some(runtime) = runtime else {
        if pressure {
            return Err("ram_guard_runtime_directory_unavailable".into());
        }
        return Ok(());
    };
    let path = runtime.join("agent-browser/ram-alert.json");
    let previous = match fs::read(&path) {
        Ok(bytes) => {
            let file: Value = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
            if file["state"] == "pressure" {
                let timestamp = file["timestamp"]
                    .as_str()
                    .ok_or("ram_guard_alert_timestamp_invalid")?;
                Some(
                    chrono::DateTime::parse_from_rfc3339(timestamp)
                        .map_err(|_| "ram_guard_alert_timestamp_invalid")?
                        .to_utc(),
                )
            } else {
                None
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(format!("ram_guard_alert_read_failed: {error}")),
    };
    let now = chrono::Utc::now();
    match alert_transition(previous, pressure, now) {
        AlertTransition::Warn => {
            let result = reaped.as_ref().and_then(|row| row.as_ref().ok());
            let report = json!({
                "state": "pressure",
                "timestamp": now.to_rfc3339(),
                "rssLimitBytes": rss_limit,
                "availableLimitPercent": available_limit,
                "browserRssBytes": browser_rss,
                "availablePercent": available,
                "inventory": status().unwrap_or_else(|error| {
                    let rows: Vec<_> = processes.iter().filter(|row| chrome_process(row))
                        .map(|row| json!({"pid":row.pid, "rssBytes":row.rss_bytes, "ageSeconds":row.age_seconds}))
                        .collect();
                    json!({"error": error, "browserProcessSamples": rows})
                }),
                "reapedBrowsers": result.map(|row| &row.closed_browser_ids),
                "reapedProfiles": result.map(|row| &row.deleted_disposable_profile_ids),
                "reapError": reaped.as_ref().and_then(|row| row.as_ref().err()),
            });
            super::browser_session_store::write_private_json_atomic(&path, &report)?;
            eprintln!("<4>Agent Browser RAM pressure: browser RSS {browser_rss} bytes, {available:.1}% memory available");
        }
        AlertTransition::Clear => {
            super::browser_session_store::write_private_json_atomic(
                &path,
                &json!({"state":"cleared", "timestamp":now.to_rfc3339()}),
            )?;
            eprintln!("<6>Agent Browser RAM pressure cleared");
        }
        AlertTransition::NoChange => {}
    }
    reaped.transpose().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct TestChild(Child);

    impl TestChild {
        fn spawn() -> Self {
            Self(
                std::process::Command::new("/bin/sleep")
                    .arg("30")
                    .spawn()
                    .unwrap(),
            )
        }
    }

    impl Drop for TestChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn disposable_process_census_counts_live_unpublished_owned_launches() {
        let fixture = Fixture::new();
        let mut first = TestChild::spawn();
        let second = TestChild::spawn();
        for child in [&first, &second] {
            record_browser_launch(child.0.id(), None, &fixture.0, true).unwrap();
        }
        assert_eq!(disposable_process_occupancy(None).unwrap(), 2);

        first.0.kill().unwrap();
        first.0.wait().unwrap();
        assert_eq!(disposable_process_occupancy(None).unwrap(), 1);
    }

    #[test]
    fn owned_desktop_shutdown_requires_profile_removal_and_original_browser_exit() {
        let fixture = Fixture::new();
        let profile = fixture.0.join("disposable-profile");
        fs::create_dir(&profile).unwrap();
        let mut desktop = TestChild::spawn();
        let mut browser = TestChild::spawn();
        record_private_display(desktop.0.id(), browser.0.id(), ":99", Some(&profile)).unwrap();
        assert_eq!(
            stop_private_desktops_after_profile_removal(&profile).unwrap_err(),
            "desktop_retirement_profile_still_present",
        );
        fs::remove_dir(&profile).unwrap();
        assert_eq!(
            stop_private_desktops_after_profile_removal(&profile).unwrap_err(),
            "desktop_retirement_browser_exit_unproven",
        );
        assert!(desktop.0.try_wait().unwrap().is_none());
        browser.0.kill().unwrap();
        browser.0.wait().unwrap();
        stop_private_desktops_after_profile_removal(&profile).unwrap();
        assert!(desktop.0.try_wait().unwrap().is_some());
        stop_private_desktops_after_profile_removal(&profile).unwrap();
    }

    #[test]
    fn ram_alert_transition_warns_at_thirty_minutes_and_clears_once() {
        let time = chrono::DateTime::from_timestamp(1_000_000, 0).unwrap();
        assert_eq!(alert_transition(None, true, time), AlertTransition::Warn);
        assert_eq!(
            alert_transition(Some(time), true, time + chrono::Duration::seconds(1_799)),
            AlertTransition::NoChange,
        );
        assert_eq!(
            alert_transition(Some(time), true, time + chrono::Duration::minutes(30)),
            AlertTransition::Warn,
        );
        assert_eq!(
            alert_transition(Some(time), false, time),
            AlertTransition::Clear
        );
        assert_eq!(
            alert_transition(None, false, time),
            AlertTransition::NoChange
        );
    }

    #[test]
    fn retained_display_parser_requires_a_single_local_display() {
        assert_eq!(
            display_from_environment(b"USER=test\0DISPLAY=:190.0\0"),
            Some(190)
        );
        assert_eq!(display_from_environment(b"OTHER_DISPLAY=:190\0"), None);
        assert_eq!(
            display_from_environment(b"DISPLAY=:190\0DISPLAY=:191\0"),
            None
        );
        assert_eq!(display_from_environment(b"DISPLAY=localhost:190\0"), None);
    }

    #[test]
    fn ram_pressure_counts_owned_and_unowned_chrome_and_checks_available_memory() {
        let process = |program: &str, rss| ProcessSample {
            executable: Some(program.into()),
            rss_bytes: Some(rss),
            ..ProcessSample::default()
        };
        let processes = [
            process("/owned/chromium-stealthcdp", 4_000_000_000),
            process("/external/chrome", 4_000_000_001),
            process("/usr/bin/Xvfb", 1_000_000_000),
        ];
        let above = "MemAvailable: 1500 kB\nMemTotal: 10000 kB\n";
        let below = "MemAvailable: 1499 kB\nMemTotal: 10000 kB\n";
        assert_eq!(
            ram_pressure(&processes, above, 8_000_000_000, 15).unwrap(),
            (8_000_000_001, 15.0, true)
        );
        assert!(
            !ram_pressure(&processes, above, 8_000_000_001, 15)
                .unwrap()
                .2
        );
        assert!(ram_pressure(&processes, below, u64::MAX, 15).unwrap().2);
        assert!(ram_pressure(&processes, "MemFree: 5000 kB", u64::MAX, 15).is_err());
    }

    #[test]
    fn private_display_cap_excludes_only_the_recorded_retained_display() {
        let proc_root = Fixture::new();
        let proc_root = &proc_root.0;
        let uid = fs::metadata(proc_root).unwrap().uid();
        for (pid, command) in [
            ("100", "/usr/bin/Xvfb\0:190\0"),
            ("101", "/usr/bin/Xvfb\0:99\0"),
            ("102", "/usr/lib/xorg/Xorg\0:181.0\0"),
            ("103", "/usr/bin/chromium\0:15\0"),
        ] {
            let process = proc_root.join(pid);
            fs::create_dir(&process).unwrap();
            fs::write(
                process.join("status"),
                format!("Uid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
            )
            .unwrap();
            fs::write(process.join("cmdline"), command).unwrap();
        }
        assert!(require_capacity(proc_root, uid, Some(190)).is_ok());
        assert_eq!(
            require_capacity(proc_root, uid, None).unwrap_err(),
            "desktop_cap_reached: active displays :99, :181, :190",
        );
        fs::write(proc_root.join("102/cmdline"), "Xorg\0-displayfd\0").unwrap();
        assert!(require_capacity(proc_root, uid, Some(190))
            .unwrap_err()
            .starts_with("desktop_inventory_unavailable:"));
    }
}
