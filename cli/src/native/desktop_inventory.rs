//! Desktop inventory, private-display admission and owned cleanup, and RAM alerts.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::browser_session_store::BrowserSessionSqliteStore;
use super::service_resources::{collect_process_samples, ProcessSample};
use agent_browser_service_model::{BrowserSessionState, RecordedProcessIdentity};

const DESKTOP_LIMIT: usize = 3;

/// Local inventory labels also veto disposable actions if a managed record
/// happens to overlap a configured profile. They never grant custody.
#[derive(Default)]
pub(super) struct ServiceProfiles(BTreeMap<String, String>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceProfile {
    owner: String,
    profile_dir: String,
}

fn service_profiles_path() -> Option<PathBuf> {
    Some(
        crate::flags::user_config_path()
            .ok()?
            .with_file_name("services.json"),
    )
}

impl ServiceProfiles {
    pub(super) fn current() -> Self {
        Self::load(service_profiles_path().as_deref()).unwrap_or_default()
    }

    fn load(path: Option<&Path>) -> Result<Self, &'static str> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err("service_profiles_unreadable"),
        };
        let entries: Vec<ServiceProfile> =
            serde_json::from_slice(&bytes).map_err(|_| "service_profiles_invalid")?;
        let mut profiles = BTreeMap::new();
        for entry in entries {
            if !Path::new(&entry.profile_dir).is_absolute()
                || entry.owner.trim().is_empty()
                || profiles.insert(entry.profile_dir, entry.owner).is_some()
            {
                return Err("service_profiles_invalid");
            }
        }
        Ok(Self(profiles))
    }

    pub(super) fn contains(&self, profile: &str) -> bool {
        self.0.contains_key(profile)
    }

    fn contains_path(&self, profile: &Path) -> bool {
        profile
            .to_str()
            .is_some_and(|profile| self.contains(profile))
    }

    fn owner(&self, command: &[String]) -> Option<&str> {
        if let [flattened] = command {
            return self.flattened_owner(flattened);
        }
        let mut args = command
            .iter()
            .skip(1)
            .take_while(|arg| arg.as_str() != "--");
        let mut profile = None;
        while let Some(arg) = args.next() {
            if let Some(path) = arg.strip_prefix("--user-data-dir=") {
                profile = Some(path);
            } else if arg == "--user-data-dir" {
                profile = args.next().map(String::as_str);
            }
        }
        self.0.get(profile?).map(String::as_str)
    }

    fn flattened_owner(&self, command: &str) -> Option<&str> {
        if self.0.is_empty() {
            return None;
        }
        let words = split_flattened_argv(command)?;
        let mut args = words.iter().skip(1).take_while(|arg| arg.as_str() != "--");
        let mut profile = None;
        while let Some(arg) = args.next() {
            let path = if let Some(path) = arg.strip_prefix("--user-data-dir=") {
                path
            } else if arg == "--user-data-dir" {
                args.next()?.as_str()
            } else {
                continue;
            };
            let path = Path::new(path);
            if profile.is_some() || !path.is_absolute() {
                return None;
            }
            profile = Some(path);
        }

        let profile = profile?.canonicalize().ok()?;
        let mut owners = self.0.iter().filter_map(|(registered, owner)| {
            (Path::new(registered).canonicalize().ok()? == profile).then_some(owner.as_str())
        });
        let owner = owners.next()?;
        owners.next().is_none().then_some(owner)
    }

    pub(super) fn matches_process(&self, pid: u32) -> bool {
        use crate::process_identity::{observe_process, ProcessObservation};
        if self.0.is_empty() {
            return false;
        }
        matches!(
            observe_process(pid),
            ProcessObservation::Observed(process)
                if process.command_line.as_deref().and_then(|args| self.owner(args)).is_some()
        )
    }

    fn observed<'a>(
        &'a self,
        processes: &'a [ProcessSample],
    ) -> impl Iterator<Item = (&'a ProcessSample, &'a str)> {
        processes.iter().filter_map(|sample| {
            if !chrome_process(sample) {
                return None;
            }
            Some((sample, self.owner(&sample.command)?))
        })
    }
}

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

/// Read the launch identities while retaining usable rows from a partial inventory.
pub(crate) fn observe_browser_launch_records(
    service_dir: &Path,
) -> (Vec<RecordedProcessIdentity>, bool) {
    let entries = match fs::read_dir(service_dir.join("browser-launches")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return (Vec::new(), false),
        Err(_) => return (Vec::new(), true),
    };
    let mut identities = Vec::new();
    let mut unreadable = false;
    for entry in entries {
        let Ok(entry) = entry else {
            unreadable = true;
            continue;
        };
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        match fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BrowserLaunchProjection>(&bytes).ok())
        {
            Some(record)
                if record.identity.pid != 0 && !record.identity.start_token.trim().is_empty() =>
            {
                identities.push(record.identity);
            }
            _ => unreadable = true,
        }
    }
    (identities, unreadable)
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
    let services = ServiceProfiles::current();
    let mut occupied = BTreeSet::new();
    if let Some(state) = stored {
        for browser in state.browsers.values().filter(|row| {
            state
                .disposable_profiles
                .get(&row.profile_id)
                .is_some_and(|allocation| !services.contains(&allocation.profile.user_data_dir))
        }) {
            if services.matches_process(browser.pid) {
                continue;
            }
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
            if !launch.disposable
                || occupied.contains(&launch.identity.pid)
                || services.contains_path(&launch.profile_directory)
                || services.matches_process(launch.identity.pid)
            {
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

    if ServiceProfiles::current().contains_path(profile) {
        return Ok(());
    }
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

fn effective_uid(process_dir: &Path) -> io::Result<u32> {
    fs::read_to_string(process_dir.join("status"))?
        .lines()
        .find_map(|line| {
            line.strip_prefix("Uid:")?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "process UID unknown"))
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
        let effective_uid = match effective_uid(&entry.path()) {
            Ok(uid) => uid,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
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
    service_displays: &BTreeSet<u16>,
) -> Result<(), String> {
    let current = observed_displays(proc_root, uid)
        .map_err(|error| format!("desktop_inventory_unavailable: {error}"))?;
    let occupied: BTreeSet<_> = current
        .iter()
        .map(|process| process.display)
        .filter(|display| Some(*display) != retained_display && !service_displays.contains(display))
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
    let services = ServiceProfiles::current();
    let mut service_displays = BTreeSet::new();
    if !services.0.is_empty() {
        let (processes, _) = collect_process_samples();
        service_displays.extend(
            services
                .observed(&processes)
                .filter_map(|(sample, _)| service_display_from_process(sample)),
        );
    }
    require_capacity(
        Path::new("/proc"),
        unsafe { libc::geteuid() },
        retained,
        &service_displays,
    )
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
    let (mut processes, mut warnings) = collect_process_samples();
    for process in processes.iter_mut().filter(|sample| chrome_process(sample)) {
        process.pss_bytes = process_pss_bytes(Path::new("/proc"), process);
    }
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
    let services_path = service_profiles_path();
    Ok(ownership_inventory(
        &processes,
        &displays,
        (&state, &managed, &identities),
        retained,
        warnings,
        services_path.as_deref(),
        service_display_from_process,
    ))
}

fn process_start_ticks(sample: &ProcessSample) -> Option<u64> {
    sample
        .start_token
        .as_deref()?
        .rsplit_once(':')?
        .1
        .parse()
        .ok()
}

/// smaps_rollup is optional and may be unreadable. Check birth time and parent
/// before and after the read so a recycled or reparented PID yields no PSS.
fn process_pss_bytes(proc_root: &Path, sample: &ProcessSample) -> Option<u64> {
    let expected_ticks = process_start_ticks(sample)?;
    let directory = proc_root.join(sample.pid.to_string());
    let still_sampled = || {
        let stat = fs::read_to_string(directory.join("stat")).ok()?;
        let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
        let parent = fields.nth(1)?.parse::<u32>().ok()?;
        let ticks = fields.nth(17)?.parse::<u64>().ok()?;
        Some(ticks == expected_ticks && Some(parent) == sample.ppid)
    };
    if still_sampled() != Some(true) {
        return None;
    }
    let rollup = fs::read_to_string(directory.join("smaps_rollup")).ok()?;
    let pss = rollup.lines().find_map(|line| {
        let mut fields = line.strip_prefix("Pss:")?.split_whitespace();
        let kib = fields.next()?.parse::<u64>().ok()?;
        if fields.next()? != "kB" || fields.next().is_some() {
            return None;
        }
        kib.checked_mul(1024)
    })?;
    (still_sampled() == Some(true)).then_some(pss)
}

/// Only called for a matched profile. Tie the DISPLAY read to a current-UID
/// process with the sampled birth token, executable and argument vector.
fn service_display_from_process(sample: &ProcessSample) -> Option<u16> {
    use crate::process_identity::{observe_process, ProcessObservation};

    let directory = PathBuf::from(format!("/proc/{}", sample.pid));
    let uid = unsafe { libc::geteuid() };
    if effective_uid(&directory).ok()? != uid {
        return None;
    }
    let before = observe_process(sample.pid);
    let ProcessObservation::Observed(process) = &before else {
        return None;
    };
    if process.start_token.as_deref()? != sample.start_token.as_deref()?
        || process.executable_path.as_deref()? != sample.executable.as_deref()?
        || process.command_line.as_deref()? != sample.command
    {
        return None;
    }
    if let Some(display) = display_from_command(&sample.command) {
        return Some(display);
    }
    if effective_uid(&directory).ok()? != uid {
        return None;
    }
    const ENV_LIMIT: u64 = 1_048_576;
    let mut environment = Vec::new();
    fs::File::open(directory.join("environ"))
        .ok()?
        .take(ENV_LIMIT + 1)
        .read_to_end(&mut environment)
        .ok()?;
    if environment.len() as u64 > ENV_LIMIT
        || observe_process(sample.pid) != before
        || effective_uid(&directory).ok()? != uid
    {
        return None;
    }
    display_from_environment(&environment)
}

fn display_from_command(command: &[String]) -> Option<u16> {
    command
        .iter()
        .find_map(|arg| display_number(arg.strip_prefix("--display=")?))
}

fn ownership_inventory(
    processes: &[ProcessSample],
    displays: &[DisplayProcess],
    (state, managed, identities): (
        &super::service_model::ServiceState,
        &BrowserSessionState,
        &BTreeMap<u32, RecordedProcessIdentity>,
    ),
    retained: Option<u16>,
    mut warnings: Vec<String>,
    services_path: Option<&Path>,
    process_display: impl Fn(&ProcessSample) -> Option<u16>,
) -> Value {
    let services = ServiceProfiles::load(services_path).unwrap_or_else(|warning| {
        warnings.push(warning.to_string());
        ServiceProfiles::default()
    });
    let service_browsers: BTreeMap<_, _> = services
        .observed(processes)
        .filter(|(sample, _)| !chrome_subprocess(sample))
        .map(|(sample, owner)| (sample.pid, (owner, process_display(sample))))
        .collect();
    let mut service_displays = BTreeMap::new();
    for &(owner, display) in service_browsers.values() {
        if let Some(display) = display {
            service_displays
                .entry(display)
                .and_modify(|current| {
                    if *current != Some(owner) {
                        *current = None;
                    }
                })
                .or_insert(Some(owner));
        }
    }
    let desktop_rows: Vec<_> = displays
        .iter()
        .map(|display| {
            let sample = processes.iter().find(|sample| sample.pid == display.pid);
            let service_owner = service_displays.get(&display.display);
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
                "kind": if service_owner.is_some() { "service" } else if retained { "retained" }
                    else if browser.is_some_and(|row| managed.disposable_profiles.contains_key(&row.profile_id)) { "disposable" }
                    else if launch.is_some() { "service" } else { "external" },
                "ownerSession": service_owner.copied().unwrap_or_else(|| session.map(|row| row.id.as_str())),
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
            let launch = sample
                .start_token
                .as_deref()
                .and_then(|token| browser_launch(sample.pid, token, sample.executable.as_deref()));
            let browser = (launch.is_some() || identities.get(&sample.pid).is_some_and(matches))
                .then(|| {
                    managed
                        .browsers
                        .values()
                        .find(|browser| browser.pid == sample.pid)
                })
                .flatten();
            let projected = state.browsers.values().find(|browser| {
                state
                    .browser_process_identities
                    .get(&browser.id)
                    .is_some_and(|identity| matches(&identity.process_identity))
            });
            let session = browser.and_then(|browser| {
                browser
                    .active_session_ids
                    .iter()
                    .filter_map(|id| managed.sessions.get(id))
                    .max_by_key(|session| session.last_activity_at_ms)
            });
            let service_session = projected.and_then(|browser| {
                browser
                    .active_session_ids
                    .iter()
                    .find_map(|id| state.sessions.get(id))
            });
            let disposable = browser
                .is_some_and(|row| managed.disposable_profiles.contains_key(&row.profile_id))
                || launch.as_ref().is_some_and(|row| row.disposable);
            let retained_browser = browser
                .is_some_and(|row| row.profile_id == super::remote_view::open::chromiumq::PROFILE)
                || projected.is_some_and(|row| {
                    row.profile_id.as_deref() == Some(super::remote_view::open::chromiumq::PROFILE)
                });
            let service = service_browsers.get(&sample.pid);
            let kind = if service.is_some() {
                "service"
            } else if disposable {
                "disposable"
            } else if retained_browser {
                "retained"
            } else if launch.is_some() || browser.is_some() || projected.is_some() {
                "service"
            } else {
                "unowned"
            };
            let projected_display = projected
                .and_then(|row| row.display_name.as_deref())
                .and_then(display_number);
            let display = service
                .and_then(|&(_, display)| display)
                .or(if retained_browser {
                    retained
                } else {
                    projected_display
                })
                .or_else(|| launch.as_ref().and_then(|row| row.display))
                .or_else(|| display_from_command(&sample.command));
            let viewer_activity = projected.and_then(|browser| {
                state
                    .viewer_leases
                    .values()
                    .filter(|lease| lease.browser_id.as_deref() == Some(browser.id.as_str()))
                    .filter_map(|lease| {
                        lease
                            .last_heartbeat_at
                            .as_deref()
                            .or(lease.created_at.as_deref())
                    })
                    .max()
            });
            let row = json!({
                "pid": sample.pid,
                "kind": kind,
                "ownerSession": service.map(|&(owner, _)| owner)
                    .or_else(|| session.map(|row| row.id.as_str()))
                    .or_else(|| service_session.map(|row| row.id.as_str())),
                "orphan": service.is_none() && disposable && session.is_none(),
                "display": display.map(|display| format!(":{display}")),
                "createdAt": launch.as_ref().map(|row| row.created_at.as_str())
                    .or_else(|| service_session.and_then(|row| row.created_at.as_deref())),
                "createdAtMs": session.map(|row| row.created_at_ms),
                "lastViewerActivityAt": viewer_activity,
                "lastActivityAtMs": session.map(|row| row.last_activity_at_ms),
                "ageSeconds": sample.age_seconds,
                "rssBytes": sample.rss_bytes,
                "pssBytes": sample.pss_bytes,
            });
            (sample, kind != "unowned", row)
        })
        .collect();
    let browser_rows = roll_up_owned_browser_memory(browser_rows, processes);
    json!({"desktops": desktop_rows, "browsers": browser_rows, "warnings": warnings})
}

struct BrowserMemory {
    rss_bytes: Option<u64>,
    pss_bytes: Option<u64>,
}

impl BrowserMemory {
    fn from_sample(sample: &ProcessSample) -> Self {
        Self {
            rss_bytes: sample.rss_bytes,
            pss_bytes: sample.pss_bytes,
        }
    }

    fn add_sample(&mut self, sample: &ProcessSample) {
        let sum = |total: Option<u64>, next: Option<u64>| {
            total
                .zip(next)
                .and_then(|(total, next)| total.checked_add(next))
        };
        self.rss_bytes = sum(self.rss_bytes, sample.rss_bytes);
        self.pss_bytes = sum(self.pss_bytes, sample.pss_bytes);
    }
}

fn roll_up_owned_browser_memory(
    rows: Vec<(&ProcessSample, bool, Value)>,
    processes: &[ProcessSample],
) -> Vec<Value> {
    let by_pid: BTreeMap<_, _> = processes
        .iter()
        .map(|sample| (sample.pid, sample))
        .collect();
    let mut owned_memory: BTreeMap<_, _> = rows
        .iter()
        .filter(|(_, owned, _)| *owned)
        .map(|(sample, _, _)| (sample.pid, BrowserMemory::from_sample(sample)))
        .collect();
    let mut visible = Vec::new();
    for (sample, owned, row) in rows {
        // An independently owned browser starts its own group, even when it
        // happens to descend from another owned browser.
        if !owned {
            let owner =
                nearest_browser_owner(sample, &by_pid, |pid| owned_memory.contains_key(&pid))
                    .and_then(|pid| owned_memory.get_mut(&pid));
            if let Some(total) = owner {
                total.add_sample(sample);
                continue;
            }
        }
        visible.push((sample.pid, row));
    }
    visible
        .into_iter()
        .map(|(pid, mut row)| {
            if let Some(total) = owned_memory.get(&pid) {
                row["rssBytes"] = json!(total.rss_bytes);
                row["pssBytes"] = json!(total.pss_bytes);
            }
            row
        })
        .collect()
}

fn nearest_browser_owner<'a>(
    mut sample: &'a ProcessSample,
    by_pid: &BTreeMap<u32, &'a ProcessSample>,
    is_owner: impl Fn(u32) -> bool,
) -> Option<u32> {
    let mut seen = BTreeSet::new();
    while seen.insert(sample.pid) {
        let parent = *by_pid.get(&sample.ppid?)?;
        if process_start_ticks(parent)
            .zip(process_start_ticks(sample))
            .is_some_and(|(parent, child)| parent > child)
        {
            return None;
        }
        if is_owner(parent.pid) {
            return Some(parent.pid);
        }
        sample = parent;
    }
    None
}

// Chromium subprocesses can carry an inherited profile argument. The service
// declaration identifies a browser root, so apply it only to browser processes.
fn chrome_subprocess(sample: &ProcessSample) -> bool {
    sample
        .command
        .iter()
        .skip(1)
        .take_while(|arg| arg.as_str() != "--")
        .any(|arg| {
            arg == "--type"
                || arg
                    .strip_prefix("--type=")
                    .is_some_and(|kind| !kind.is_empty())
        })
}

// Parse quoting and escapes without shell expansion. Preserve empty arguments
// and reject incomplete quoting so a malformed option cannot acquire an owner.
fn split_flattened_argv(command: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut word = None;
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            Some(delimiter) if ch == delimiter => quote = None,
            None if matches!(ch, '\'' | '"') => {
                quote = Some(ch);
                word.get_or_insert_with(String::new);
            }
            None if ch.is_ascii_whitespace() => {
                if let Some(word) = word.take() {
                    args.push(word);
                }
            }
            _ => {
                let escape = ch == '\\'
                    && (quote.is_none()
                        || (quote == Some('"')
                            && chars.peek().is_some_and(|&next| {
                                matches!(next, '"' | '\\' | '$' | '\x60' | '\n')
                            })));
                let ch = if escape { chars.next()? } else { ch };
                if !escape || ch != '\n' {
                    word.get_or_insert_with(String::new).push(ch);
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    args.extend(word);
    Some(args)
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

/// The guard refreshes ongoing pressure alerts every 30 minutes. Allow five
/// minutes for scheduling delays before treating an unrefreshed alert as stale.
const RAM_ALERT_MAX_AGE: chrono::Duration = chrono::Duration::minutes(35);
const RAM_GUARD_ALERT_UNREADABLE: &str = "ram_guard_alert_unreadable";

/// A current RAM alert refuses new disposable profiles with `ram_pressure`.
/// Retained and service browsers are unaffected.
fn ram_alert_admission(
    bytes: Option<&[u8]>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let Some(bytes) = bytes else {
        return Ok(());
    };
    let alert: Value = serde_json::from_slice(bytes).map_err(|_| RAM_GUARD_ALERT_UNREADABLE)?;
    if alert["state"] != "pressure" {
        return Ok(());
    }
    let timestamp = alert["timestamp"]
        .as_str()
        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
        .ok_or(RAM_GUARD_ALERT_UNREADABLE)?;
    if now.signed_duration_since(timestamp.to_utc()) >= RAM_ALERT_MAX_AGE {
        return Ok(());
    }
    match (
        alert["availablePercent"].as_f64(),
        alert["browserRssBytes"].as_u64(),
    ) {
        (Some(available), Some(rss)) => Err(format!(
            "ram_pressure: {available}% memory available, browser RSS {rss} bytes; retry after the alert clears"
        )),
        _ => Err("ram_pressure".into()),
    }
}

pub(super) fn check_disposable_ram_alert() -> Result<(), String> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute());
    let Some(runtime) = runtime else {
        return Ok(());
    };
    let bytes = match fs::read(runtime.join("agent-browser/ram-alert.json")) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Err(RAM_GUARD_ALERT_UNREADABLE.into()),
    };
    ram_alert_admission(bytes.as_deref(), chrono::Utc::now())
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

    #[test]
    fn scrapaper_isu_registration_rolls_up_children_and_leaves_sibling_unowned() {
        let fixture = Fixture::new();
        let config = fixture.0.join("services.json");
        fs::write(
            &config,
            r#"[{"owner":"scrapaper-isu","profileDir":"/fixture/home/.local/state/scrapaper/runtime/browser/profile"}]"#,
        )
        .unwrap();
        let profile = "/fixture/home/.local/state/scrapaper/runtime/browser/profile";
        let browser = |pid, ppid, argument: &str, rss| ProcessSample {
            pid,
            ppid,
            command: vec!["/usr/bin/chrome".into(), argument.into()],
            rss_bytes: Some(rss),
            ..Default::default()
        };
        let processes = [
            browser(40, None, &format!("--user-data-dir={profile}"), 900),
            browser(41, Some(40), "--type=zygote", 100),
            browser(42, Some(41), "--type=renderer", 200),
            browser(43, None, &format!("--user-data-dir={profile}-other"), 300),
        ];
        let report = ownership_inventory(
            &processes,
            &[],
            (&Default::default(), &Default::default(), &BTreeMap::new()),
            None,
            vec![],
            Some(&config),
            |_| None,
        );
        let browsers = report["browsers"].as_array().unwrap();
        assert_eq!(browsers[0]["pid"], 40);
        assert_eq!(browsers[0]["kind"], "service");
        assert_eq!(browsers[0]["ownerSession"], "scrapaper-isu");
        assert_eq!(browsers.len(), 2);
        assert_eq!(browsers[0]["rssBytes"], 1200);
        assert_eq!(browsers[1]["pid"], 43);
        assert_eq!(browsers[1]["kind"], "unowned");
    }

    #[test]
    fn flattened_service_profile_classifies_only_an_exact_unique_match() {
        let fixture = Fixture::new();
        let profile = fixture.0.join("registered profile");
        let other = fixture.0.join("other");
        fs::create_dir(&profile).unwrap();
        fs::create_dir(&other).unwrap();
        let command = format!(
            "/usr/bin/chrome --headless --user-data-dir='{}'",
            profile.display()
        );
        let sample = ProcessSample {
            pid: 40,
            executable: Some("/usr/bin/chrome".into()),
            command: vec![command.clone()],
            ..Default::default()
        };
        let services = ServiceProfiles(BTreeMap::from([(
            profile.to_str().unwrap().into(),
            "fixture-service".into(),
        )]));
        assert_eq!(
            services
                .observed(std::slice::from_ref(&sample))
                .next()
                .map(|(_, owner)| owner),
            Some("fixture-service")
        );
        assert_eq!(
            services.owner(&[format!(
                "/usr/bin/chrome --user-data-dir '{}'",
                profile.display()
            )]),
            Some("fixture-service")
        );
        for rejected in [
            "/usr/bin/chrome --headless".to_owned(),
            format!("{command} --user-data-dir='{}'", profile.display()),
            format!("{command} --user-data-dir"),
            format!("/usr/bin/chrome --user-data-dir '' '{}'", profile.display()),
            format!("/usr/bin/chrome --user-data-dir='{}", profile.display()),
            format!("/usr/bin/chrome --user-data-dir={}", other.display()),
        ] {
            assert_eq!(services.owner(&[rejected]), None);
        }

        let mut ambiguous = services;
        ambiguous.0.insert(
            profile.join(".").to_str().unwrap().into(),
            "second-service".into(),
        );
        assert_eq!(ambiguous.owner(&[command]), None);
    }

    #[test]
    fn nested_owned_browsers_report_complete_pss_separately() {
        let fixture = Fixture::new();
        let config = fixture.0.join("services.json");
        fs::write(
            &config,
            r#"[
                {"owner":"outer","profileDir":"/fixture/outer"},
                {"owner":"inner","profileDir":"/fixture/inner"}
            ]"#,
        )
        .unwrap();
        let browser = |pid, ppid, rss_bytes: u64, arguments: &[&str]| ProcessSample {
            pid,
            ppid: Some(ppid),
            start_token: Some(format!("linux:fixture:{pid}")),
            command: std::iter::once("/usr/bin/chrome")
                .chain(arguments.iter().copied())
                .map(str::to_string)
                .collect(),
            rss_bytes: Some(rss_bytes * 1024),
            ..Default::default()
        };
        let mut processes = [
            browser(40, 1, 900, &["--user-data-dir=/fixture/outer"]),
            browser(
                41,
                40,
                100,
                &["--type=renderer", "--user-data-dir=/fixture/outer"],
            ),
            browser(42, 40, 800, &["--user-data-dir=/fixture/inner"]),
            browser(43, 42, 200, &["--type=gpu-process"]),
            // The sampled parent started after this row. Keep the row unowned.
            browser(39, 42, 300, &["--type=renderer"]),
        ];
        for (pid, parent, pss_kib) in [(40, 1, 9), (41, 40, 1), (42, 40, 8), (43, 42, 4)] {
            let process_dir = fixture.0.join(pid.to_string());
            fs::create_dir(&process_dir).unwrap();
            fs::write(
                process_dir.join("stat"),
                format!(
                    "{pid} (name with ) and spaces) S {parent} {}{pid}",
                    "0 ".repeat(17)
                ),
            )
            .unwrap();
            fs::write(
                process_dir.join("smaps_rollup"),
                format!("Rss: 100 kB\nPss: {pss_kib} kB\nPss_Anon: 5 kB\n"),
            )
            .unwrap();
        }
        let inventory = |samples: &mut [ProcessSample]| {
            for sample in samples.iter_mut() {
                sample.pss_bytes = process_pss_bytes(&fixture.0, sample);
            }
            ownership_inventory(
                samples,
                &[],
                (&Default::default(), &Default::default(), &BTreeMap::new()),
                None,
                vec![],
                Some(&config),
                |_| None,
            )
        };
        let report = inventory(&mut processes);
        let browsers = report["browsers"].as_array().unwrap();
        assert_eq!(browsers.len(), 3);
        for (row, (pid, pss_kib)) in browsers.iter().zip([(40, 10), (42, 12)]) {
            assert_eq!(row["pid"], pid);
            assert_eq!(row["rssBytes"], 1000 * 1024);
            assert_eq!(row["pssBytes"], pss_kib * 1024);
        }
        assert_eq!(browsers[2]["pid"], 39);
        assert_eq!(browsers[2]["kind"], "unowned");
        assert!(browsers[2]["pssBytes"].is_null());

        fs::remove_file(fixture.0.join("41/smaps_rollup")).unwrap();
        let missing = inventory(&mut processes);
        assert!(missing["browsers"][0]["pssBytes"].is_null());
        assert_eq!(missing["browsers"][0]["rssBytes"], 1000 * 1024);
        assert_eq!(missing["browsers"][1]["pssBytes"], 12 * 1024);

        processes[3].start_token = Some("linux:fixture:44".into());
        let recycled = inventory(&mut processes);
        assert!(recycled["browsers"][1]["pssBytes"].is_null());
        assert_eq!(recycled["browsers"][1]["rssBytes"], 1000 * 1024);
    }

    #[test]
    fn registered_service_owns_its_browser_and_display() {
        let fixture = Fixture::new();
        let config = fixture.0.join("services.json");
        fs::write(
            &config,
            r#"[{"owner":"scrapaper-isu","profileDir":"/fixture/service"}]"#,
        )
        .unwrap();
        let browser = |pid, profile, rss_bytes| ProcessSample {
            pid,
            rss_bytes: Some(rss_bytes),
            command: vec![
                "/usr/bin/chrome".into(),
                format!("--user-data-dir={profile}"),
            ],
            ..ProcessSample::default()
        };
        let processes = [
            browser(40, "/fixture/service", 900),
            browser(41, "/fixture/other", 100),
        ];
        let displays = [DisplayProcess {
            pid: 42,
            display: 293,
        }];
        let snapshot = (&Default::default(), &Default::default(), &BTreeMap::new());
        let inventory = |path| {
            ownership_inventory(
                &processes,
                &displays,
                snapshot,
                None,
                vec![],
                path,
                |sample| {
                    assert_eq!(sample.pid, 40);
                    Some(293)
                },
            )
        };
        let listed = inventory(Some(&config));
        assert_eq!(listed["browsers"][0]["kind"], "service");
        assert_eq!(listed["browsers"][0]["ownerSession"], "scrapaper-isu");
        assert_eq!(listed["browsers"][0]["display"], ":293");
        assert_eq!(listed["browsers"][1]["kind"], "unowned");
        assert_eq!(listed["desktops"][0]["kind"], "service");
        assert_eq!(listed["desktops"][0]["ownerSession"], "scrapaper-isu");
        assert_eq!(
            ram_pressure(
                &processes,
                "MemAvailable: 1500 kB\nMemTotal: 10000 kB\n",
                999,
                15,
            )
            .unwrap(),
            (1000, 15.0, true),
        );

        let missing = fixture.0.join("missing.json");
        let absent = inventory(Some(&missing));
        assert_eq!(absent, inventory(None));
        assert_eq!(absent["browsers"][0]["kind"], "unowned");
        assert_eq!(absent["desktops"][0]["kind"], "external");
        fs::write(&config, "{").unwrap();
        let malformed = inventory(Some(&config));
        assert_eq!(malformed["browsers"], absent["browsers"]);
        assert_eq!(malformed["desktops"], absent["desktops"]);
        assert_eq!(malformed["warnings"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn browser_session_reaper_retires_only_owned_disposables_with_service_registration() {
        use super::super::browser_session_host::{
            reap_shared_browser_sessions, reap_shared_disposables, SharedBrowserSessionHost,
        };
        use agent_browser_service_model::{
            BrowserProfileCatalogEntry, BrowserProfileKind, ManagedBrowserInstance,
            ManagedDisposableProfile,
        };
        use std::sync::Arc;

        const CHILD: &str = "AGENT_BROWSER_TEST_SERVICE_REAPER_CHILD";
        let fixture = Fixture::new();
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "native::desktop_inventory::tests::browser_session_reaper_retires_only_owned_disposables_with_service_registration",
                    "--nocapture",
                ])
                .env_clear()
                .env(CHILD, "1")
                .env("HOME", &fixture.0)
                .env("XDG_CONFIG_HOME", fixture.0.join("config"))
                .env("XDG_DATA_HOME", fixture.0.join("data"))
                .env("XDG_STATE_HOME", fixture.0.join("state"))
                .env("XDG_RUNTIME_DIR", fixture.0.join("run"))
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let config = service_profiles_path().unwrap();
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        assert!(!config.exists(), "test requires a throwaway HOME");
        let service_profile = fixture.0.join("service");
        fs::create_dir(&service_profile).unwrap();
        fs::write(
            &config,
            json!([{
                "owner": "synthetic-service",
                "profileDir": service_profile,
            }])
            .to_string(),
        )
        .unwrap();
        struct RemoveConfig(PathBuf);
        impl Drop for RemoveConfig {
            fn drop(&mut self) {
                let _ = fs::remove_file(&self.0);
            }
        }
        let _config = RemoveConfig(config);

        let mut service_process = TestChild::spawn();
        let disposable = TestChild::spawn();
        record_browser_launch(service_process.0.id(), None, &service_profile, true).unwrap();
        record_browser_launch(disposable.0.id(), None, &fixture.0, true).unwrap();
        assert_eq!(disposable_process_occupancy(None).unwrap(), 1);

        // Deliberately overlap a stale disposable allocation. The external
        // service registration must not delegate teardown to that allocation.
        let mut store = BrowserSessionSqliteStore::default_sqlite().unwrap();
        let before = store.load_session_state().unwrap();
        let mut seeded = before.clone();
        let profile_id = "service-overlap";
        let browser_id = "service-overlap-browser";
        seeded.disposable_profiles.insert(
            profile_id.into(),
            ManagedDisposableProfile {
                profile: BrowserProfileCatalogEntry {
                    id: profile_id.into(),
                    name: "Fixture".into(),
                    user_data_dir: service_profile.to_str().unwrap().into(),
                    kind: BrowserProfileKind::Disposable,
                },
                policy_id: "default".into(),
                session_name: "fixture".into(),
                user_data_root: fixture.0.to_str().unwrap().into(),
                created_at_ms: 0,
                cleanup_delay_ms: 0,
                cleanup_eligible_at_ms: Some(0),
            },
        );
        seeded.browsers.insert(
            browser_id.into(),
            ManagedBrowserInstance {
                id: browser_id.into(),
                profile_id: profile_id.into(),
                pid: 2_000_000_000,
                cdp_endpoint: "synthetic-no-endpoint".into(),
                desktop: None,
                active_session_ids: vec![],
            },
        );
        let retained_id = super::super::remote_view::open::chromiumq::PROFILE;
        let retained_profile = fixture.0.join("retained");
        let unowned_root = fixture.0.join("unowned");
        let owned_profile = fixture.0.join("owned");
        for path in [&retained_profile, &unowned_root, &owned_profile] {
            fs::create_dir(path).unwrap();
        }
        for (id, path) in [
            (retained_id, &retained_profile),
            ("unowned", &unowned_root),
            ("owned", &owned_profile),
        ] {
            let mut allocation = seeded.disposable_profiles[profile_id].clone();
            allocation.profile.id = id.into();
            allocation.profile.user_data_dir = path.to_str().unwrap().into();
            seeded.disposable_profiles.insert(id.into(), allocation);
        }
        let mut retained_process = TestChild::spawn();
        let mut unowned_process = TestChild::spawn();
        record_browser_launch(retained_process.0.id(), None, &retained_profile, false).unwrap();
        for (id, pid) in [
            (retained_id, retained_process.0.id()),
            ("unowned", unowned_process.0.id()),
            // The owned allocation's original browser has already exited.
            ("owned", 2_000_000_001),
        ] {
            seeded.browsers.insert(
                id.into(),
                ManagedBrowserInstance {
                    id: id.into(),
                    profile_id: id.into(),
                    pid,
                    cdp_endpoint: "synthetic-no-endpoint".into(),
                    desktop: None,
                    active_session_ids: vec![],
                },
            );
        }
        store
            .compare_and_save_session_state(&before, &seeded)
            .unwrap();

        let host: SharedBrowserSessionHost = Arc::new(Mutex::new(None));
        let startup = reap_shared_disposables(Arc::clone(&host), true).unwrap();
        let receipt_path = super::super::service_store::default_service_state_path()
            .unwrap()
            .with_file_name("browser-session-reaper.json");
        let receipt: serde_json::Value = serde_json::from_slice(
            &fs::read(receipt_path).expect("startup pass must publish a receipt"),
        )
        .unwrap();
        assert_eq!(receipt["outcome"], "completed");
        assert_eq!(receipt["deletedDisposableProfileCount"], 1);
        assert_eq!(startup.deleted_disposable_profile_ids, ["owned"]);
        assert_eq!(receipt["closedBrowserCount"], 1);
        assert_eq!(startup.closed_browser_ids, ["owned"]);
        let pressure = reap_shared_disposables(host, false).unwrap();
        assert!(pressure.closed_browser_ids.is_empty());
        assert!(pressure.deleted_disposable_profile_ids.is_empty());
        assert!(!owned_profile.exists());
        assert!(retained_profile.is_dir());
        assert!(unowned_root.is_dir());
        let after_startup = store.load_session_state().unwrap();
        assert!(retained_process.0.try_wait().unwrap().is_none());
        assert!(unowned_process.0.try_wait().unwrap().is_none());
        assert!(service_process.0.try_wait().unwrap().is_none());
        for id in [retained_id, "unowned", profile_id] {
            assert_eq!(
                after_startup.disposable_profiles.get(id),
                seeded.disposable_profiles.get(id)
            );
        }
        for id in [retained_id, "unowned", browser_id] {
            assert_eq!(after_startup.browsers.get(id), seeded.browsers.get(id));
        }
        assert!(!after_startup.disposable_profiles.contains_key("owned"));
        assert!(!after_startup.browsers.contains_key("owned"));
        let mut regular_baseline = after_startup.clone();
        for id in [retained_id, "unowned"] {
            regular_baseline.disposable_profiles.remove(id);
            regular_baseline.browsers.remove(id);
        }
        store
            .compare_and_save_session_state(&after_startup, &regular_baseline)
            .unwrap();
        let regular_host: SharedBrowserSessionHost = Arc::new(Mutex::new(None));
        reap_shared_browser_sessions(regular_host).unwrap();
        let after = store.load_session_state().unwrap();
        assert_eq!(
            after.browsers.get(browser_id),
            seeded.browsers.get(browser_id)
        );
        assert_eq!(
            after.disposable_profiles.get(profile_id),
            seeded.disposable_profiles.get(profile_id)
        );
        assert!(service_profile.is_dir());
        store
            .compare_and_save_session_state(&after, &before)
            .unwrap();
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
    fn service_display_environment_rejects_a_stale_process_sample() {
        use crate::process_identity::{observe_process, ProcessObservation};

        let child = TestChild(
            std::process::Command::new("/bin/sleep")
                .arg("30")
                .env("DISPLAY", ":293")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        let ProcessObservation::Observed(identity) = observe_process(pid) else {
            panic!("fixture child identity unavailable");
        };
        let mut sample = ProcessSample {
            pid,
            start_token: identity.start_token,
            executable: identity.executable_path,
            command: identity.command_line.unwrap(),
            ..Default::default()
        };
        assert_eq!(service_display_from_process(&sample), Some(293));
        sample.start_token = Some("stale fixture identity".into());
        assert_eq!(service_display_from_process(&sample), None);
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
    fn ram_alert_admission_refuses_only_current_pressure() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T12:00:00Z")
            .unwrap()
            .to_utc();
        let pressure = |seconds_ago| {
            json!({
                "state": "pressure",
                "timestamp": (now - chrono::Duration::seconds(seconds_ago)).to_rfc3339(),
                "availablePercent": 12.5,
                "browserRssBytes": 9_000_000_000_u64,
            })
            .to_string()
        };
        for age in [0, 2099] {
            assert_eq!(
                ram_alert_admission(Some(pressure(age).as_bytes()), now).unwrap_err(),
                "ram_pressure: 12.5% memory available, browser RSS 9000000000 bytes; retry after the alert clears"
            );
        }
        assert_eq!(
            ram_alert_admission(Some(pressure(2100).as_bytes()), now),
            Ok(())
        );
        assert_eq!(
            ram_alert_admission(Some(br#"{"state":"cleared"}"#), now),
            Ok(())
        );
        assert_eq!(ram_alert_admission(None, now), Ok(()));

        let without_metrics = json!({"state": "pressure", "timestamp": now.to_rfc3339()});
        assert_eq!(
            ram_alert_admission(Some(without_metrics.to_string().as_bytes()), now).unwrap_err(),
            "ram_pressure"
        );
    }

    #[test]
    fn ram_alert_admission_refuses_unreadable_records() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-22T12:00:00Z")
            .unwrap()
            .to_utc();
        for bytes in [
            b"{".as_slice(),
            br#"{"state":"pressure","timestamp":"broken"}"#,
            br#"{"state":"pressure"}"#,
        ] {
            assert_eq!(
                ram_alert_admission(Some(bytes), now).unwrap_err(),
                "ram_guard_alert_unreadable"
            );
        }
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
    fn private_display_cap_excludes_retained_and_service_displays() {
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
        assert!(require_capacity(proc_root, uid, Some(190), &BTreeSet::new()).is_ok());
        assert_eq!(
            require_capacity(proc_root, uid, None, &BTreeSet::new()).unwrap_err(),
            "desktop_cap_reached: active displays :99, :181, :190",
        );
        assert!(require_capacity(proc_root, uid, None, &BTreeSet::from([99])).is_ok());
        fs::write(proc_root.join("102/cmdline"), "Xorg\0-displayfd\0").unwrap();
        assert!(
            require_capacity(proc_root, uid, Some(190), &BTreeSet::new())
                .unwrap_err()
                .starts_with("desktop_inventory_unavailable:")
        );
    }
}
