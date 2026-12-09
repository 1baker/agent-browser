//! Private epoch checks under an explicitly selected cold launch scenario.
use serde_json::{json, Value};
use std::path::Path;

pub(crate) fn observe(
    profile: &str,
    proc_root: &Path,
    support_root: &Path,
) -> (Vec<Value>, Option<Value>, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        super::without_guard_effects(|| {
            linux::observe(profile, proc_root, &super::root(), support_root)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (profile, proc_root, support_root);
        (Vec::new(), None, None)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use crate::native::guarded_broker::private_receiver::{
        journal, profile_key, profile_key_for_canonical_path, ProfileBindingPathFailure,
    };
    use std::{
        fs::{self, File, OpenOptions},
        io,
        os::fd::AsRawFd,
        os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        time::{SystemTime, UNIX_EPOCH},
    };

    #[derive(Clone, Copy)]
    struct Step {
        site: &'static str,
        step: &'static str,
        role: &'static str,
    }

    const fn step(site: &'static str, step: &'static str, role: &'static str) -> Step {
        Step { site, step, role }
    }

    const NAMESPACE_OPEN: Step = step("namespace_traverse", "namespace_open", "epoch_namespace");
    const NAMESPACE_REOPEN: Step =
        step("namespace_traverse", "namespace_reopen", "epoch_namespace");
    const NAMESPACE_MODE: Step = step("namespace_owner_mode", "namespace_mode", "epoch_namespace");
    const REGISTRY_OPEN: Step = step(
        "dispatch_registry_open",
        "registry_lock_open",
        "dispatch_registry",
    );
    const REGISTRY_FLOCK: Step = step(
        "dispatch_registry_open",
        "registry_flock",
        "dispatch_registry",
    );
    const ENUMERATE: Step = step("dispatch_registry_open", "enumerate", "dispatch_registry");
    const VALIDATE_ENTRY: Step = step("dispatch_registry_open", "validate_entry", "scope_dir");
    const BIND_PATH: Step = step(
        "profile_binding_path",
        "profile_binding_path",
        "profile_binding",
    );
    const BIND_ID: Step = step(
        "profile_binding_identity",
        "profile_binding_identity",
        "profile_binding",
    );
    const PROFILE_KEY: Step = step("profile_key", "profile_key", "profile_binding");
    const FENCE: Step = step("launch_fence", "launch_fence", "epoch_namespace");
    const SCOPE: Step = step("scope_lock", "scope_dir", "scope_dir");
    const SCOPE_MODE: Step = step("namespace_owner_mode", "scope_mode", "scope_dir");
    const SCOPE_OPEN: Step = step("scope_lock", "scope_lock_open", "scope_lock_file");
    const SCOPE_FLOCK: Step = step("scope_lock", "scope_flock", "scope_lock_file");
    const RECORD_READ: Step = step("record_read", "record_read", "scope_record");
    const RECORD_ACTIVE: Step = step("record_active", "record_active", "scope_record");

    const SCOPED: &[Step] = &[
        BIND_PATH,
        BIND_ID,
        PROFILE_KEY,
        NAMESPACE_OPEN,
        NAMESPACE_MODE,
        NAMESPACE_REOPEN,
        NAMESPACE_MODE,
        FENCE,
        SCOPE,
        SCOPE_MODE,
        SCOPE_OPEN,
        SCOPE_FLOCK,
        RECORD_READ,
        RECORD_ACTIVE,
    ];

    struct Trace<'a> {
        checks: Vec<Value>,
        first_refusal: Option<Value>,
        proc_root: &'a Path,
        umask: Option<u32>,
        simulated: bool,
        scoped: bool,
        stopped: bool,
        scope: Option<usize>,
        namespace_created: bool,
    }

    impl Trace<'_> {
        fn record(&mut self, check: Step, verdict: &'static str, reason: Option<&'static str>) {
            let seq = self.checks.len() + 1;
            let stage = if self.scoped {
                "scoped_launch"
            } else {
                "dispatch"
            };
            let site = (!check.site.is_empty()).then_some(check.site);
            self.checks.push(json!({
                "seq": seq, "stage": stage, "site": site, "step": check.step, "role": check.role,
                "scopeIndex": self.scope, "verdict": verdict, "simulated": self.simulated,
                "reason": reason,
                "observedAtMs": SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            }));
            if verdict == "would_refuse" {
                self.first_refusal = Some(json!({
                    "seq": seq, "stage": stage, "site": site, "conditional": self.simulated,
                    "scenarioDependent": true,
                }));
            }
            self.stopped |= matches!(verdict, "would_refuse" | "unknown");
            self.simulated |= matches!(verdict, "would_create" | "lock_not_acquired");
        }

        fn pass(&mut self, check: Step) {
            self.record(check, "pass", None);
        }

        fn refuse(&mut self, check: Step, reason: &'static str) {
            self.record(check, "would_refuse", Some(reason));
        }

        fn io_failure(&mut self, check: Step, error: &io::Error) {
            if matches!(
                error.raw_os_error(),
                Some(libc::ELOOP | libc::ENOTDIR | libc::ENOENT)
            ) {
                self.refuse(check, "invalid_component");
            } else {
                self.record(check, "unknown", Some("metadata_unreadable"));
            }
        }

        fn rest(&mut self, steps: &[Step]) {
            for check in steps {
                self.record(*check, "unreached", None);
            }
        }

        fn created(&mut self, check: Step, requested_mode: u32) -> Option<u32> {
            match self.umask {
                Some(mask) => {
                    self.record(check, "would_create", None);
                    Some(requested_mode & !mask)
                }
                None => {
                    self.record(check, "unknown", Some("creation_mode_unverified"));
                    None
                }
            }
        }
    }

    enum Directory {
        Existing(File),
        Fresh,
    }

    impl Directory {
        fn identity(&self) -> Result<Option<(u64, u64)>, super::super::PrivateEpochHold> {
            match self {
                Self::Existing(file) => super::super::namespace_identity(file).map(Some),
                Self::Fresh => Ok(None),
            }
        }
    }

    pub(super) fn observe(
        profile: &str,
        proc_root: &Path,
        namespace: &Path,
        support_root: &Path,
    ) -> (Vec<Value>, Option<Value>, Option<String>) {
        let umask = fs::read_to_string(proc_root.join("self/status"))
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    let value = line.strip_prefix("Umask:")?;
                    u32::from_str_radix(value.trim(), 8).ok()
                })
            });
        let mut trace = Trace {
            checks: Vec::new(),
            first_refusal: None,
            proc_root,
            umask,
            simulated: false,
            scoped: false,
            stopped: false,
            scope: None,
            namespace_created: false,
        };
        dispatch(namespace, &mut trace);
        trace.scoped = true;
        trace.scope = None;
        if trace.stopped {
            trace.rest(SCOPED);
        } else {
            scoped_launch(namespace, profile, support_root, &mut trace);
        }
        (
            trace.checks,
            trace.first_refusal,
            umask.map(|mask| format!("{mask:04o}")),
        )
    }

    fn open_directory(path: &Path) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path)
    }

    fn open_namespace(
        path: &Path,
        check: Step,
        create: bool,
        trace: &mut Trace<'_>,
    ) -> Option<Directory> {
        if !journal::valid_namespace_path(path) {
            trace.refuse(check, "invalid_namespace_path");
            trace.rest(&[NAMESPACE_MODE]);
            return None;
        }
        if trace.namespace_created {
            trace.pass(check);
            trace.pass(NAMESPACE_MODE);
            return Some(Directory::Fresh);
        }
        let mut directory = match open_directory(Path::new("/")) {
            Ok(directory) => directory,
            Err(error) => {
                trace.io_failure(check, &error);
                trace.rest(&[NAMESPACE_MODE]);
                return None;
            }
        };
        let mut parts = path.components().skip(1).peekable();
        while let Some(part) = parts.next() {
            let next = std::ffi::CString::new(part.as_os_str().as_bytes())
                .map_err(|_| io::Error::from_raw_os_error(libc::ENOTDIR))
                .and_then(|name| journal::open_directory_at(&directory, &name));
            match next {
                Ok(file) if parts.peek().is_none() => {
                    trace.pass(check);
                    if journal::check_directory(&file).is_ok() {
                        trace.pass(NAMESPACE_MODE);
                        return Some(Directory::Existing(file));
                    }
                    trace.refuse(NAMESPACE_MODE, "invalid_directory_metadata");
                    return None;
                }
                Ok(file) => directory = file,
                Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
                    match trace.created(check, 0o700) {
                        Some(0o700) => {
                            trace.namespace_created = true;
                            trace.pass(NAMESPACE_MODE);
                            return Some(Directory::Fresh);
                        }
                        Some(_) => trace.refuse(NAMESPACE_MODE, "invalid_directory_metadata"),
                        None => trace.rest(&[NAMESPACE_MODE]),
                    }
                    return None;
                }
                Err(error) => {
                    trace.io_failure(check, &error);
                    trace.rest(&[NAMESPACE_MODE]);
                    return None;
                }
            }
        }
        trace.refuse(check, "invalid_namespace_path");
        trace.rest(&[NAMESPACE_MODE]);
        None
    }

    fn stat_at(directory: &File, name: &std::ffi::CStr) -> io::Result<libc::stat> {
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        let status = unsafe {
            libc::fstatat(
                directory.as_raw_fd(),
                name.as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status == 0 {
            Ok(unsafe { metadata.assume_init() })
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn lock(
        directory: &Directory,
        name: &std::ffi::CStr,
        open: Step,
        flock: Step,
        trace: &mut Trace<'_>,
    ) {
        let metadata = match directory {
            Directory::Fresh => None,
            Directory::Existing(directory) => match stat_at(directory, name) {
                Ok(metadata)
                    if journal::file_metadata_valid(
                        metadata.st_mode,
                        metadata.st_uid,
                        metadata.st_nlink == 1,
                    ) =>
                {
                    trace.pass(open);
                    Some(metadata)
                }
                Ok(_) => {
                    trace.refuse(open, "invalid_lock_metadata");
                    trace.rest(&[flock]);
                    return;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    trace.io_failure(open, &error);
                    trace.rest(&[flock]);
                    return;
                }
            },
        };
        if metadata.is_none() {
            match trace.created(open, 0o600) {
                Some(0o600) => {}
                Some(_) => {
                    trace.refuse(open, "invalid_lock_metadata");
                    trace.rest(&[flock]);
                    return;
                }
                None => {
                    trace.rest(&[flock]);
                    return;
                }
            }
        }
        let held = match metadata {
            None => Some(false),
            Some(metadata) => lock_held(trace.proc_root, &metadata),
        };
        match held {
            Some(held) => trace.record(
                flock,
                "lock_not_acquired",
                Some(if held { "held_by_other" } else { "not_held" }),
            ),
            None => trace.record(flock, "unknown", Some("proc_locks_unreadable")),
        }
    }

    fn lock_held(proc_root: &Path, metadata: &libc::stat) -> Option<bool> {
        let locks = fs::read_to_string(proc_root.join("locks")).ok()?;
        let dev = metadata.st_dev;
        Some(
            locks
                .lines()
                .filter(|line| !line.contains("->"))
                .any(|line| {
                    let mut parts = line.split_whitespace().nth(5).unwrap_or("").split(':');
                    parts.next().and_then(|v| u64::from_str_radix(v, 16).ok())
                        == Some(u64::from(libc::major(dev)))
                        && parts.next().and_then(|v| u64::from_str_radix(v, 16).ok())
                            == Some(u64::from(libc::minor(dev)))
                        && parts.next().and_then(|v| v.parse::<u64>().ok()) == Some(metadata.st_ino)
                }),
        )
    }

    fn dispatch(path: &Path, trace: &mut Trace<'_>) {
        let Some(root) = open_namespace(path, NAMESPACE_OPEN, true, trace) else {
            trace.rest(&[REGISTRY_OPEN, REGISTRY_FLOCK, ENUMERATE]);
            return;
        };
        lock(
            &root,
            c".registry.lock",
            REGISTRY_OPEN,
            REGISTRY_FLOCK,
            trace,
        );
        if trace.stopped {
            trace.rest(&[ENUMERATE]);
            return;
        }
        let names = match root {
            Directory::Existing(file) => journal::directory_names(&file),
            Directory::Fresh => Ok(Vec::new()),
        };
        let Ok(names) = names else {
            trace.refuse(ENUMERATE, "registry_unreadable");
            return;
        };
        let mut entries = names
            .iter()
            .filter(|name| !matches!(name.as_str(), "." | ".." | ".registry.lock"))
            .peekable();
        trace.record(
            ENUMERATE,
            "pass",
            entries.peek().is_none().then_some("zero_scopes"),
        );
        for (index, name) in entries.enumerate() {
            trace.scope = Some(index);
            let scope_steps = [
                NAMESPACE_REOPEN,
                NAMESPACE_MODE,
                SCOPE,
                SCOPE_MODE,
                SCOPE_OPEN,
                SCOPE_FLOCK,
                RECORD_READ,
                RECORD_ACTIVE,
            ];
            if trace.stopped {
                trace.rest(&[VALIDATE_ENTRY]);
                trace.rest(&scope_steps);
                continue;
            }
            if !journal::registry_entry_valid(name, index) {
                trace.refuse(VALIDATE_ENTRY, "invalid_registry_entry");
                trace.rest(&scope_steps);
                continue;
            }
            trace.pass(VALIDATE_ENTRY);
            let Some(root) = open_namespace(path, NAMESPACE_REOPEN, true, trace) else {
                trace.rest(&scope_steps[2..]);
                continue;
            };
            scope(name, &root, trace);
        }
    }

    fn scope(key: &str, root: &Directory, trace: &mut Trace<'_>) {
        let remaining = [
            SCOPE_MODE,
            SCOPE_OPEN,
            SCOPE_FLOCK,
            RECORD_READ,
            RECORD_ACTIVE,
        ];
        let opened = match root {
            Directory::Fresh => Ok(None),
            Directory::Existing(root) => std::ffi::CString::new(key)
                .map_err(|_| io::Error::from_raw_os_error(libc::ENOTDIR))
                .and_then(|name| journal::open_directory_at(root, &name))
                .map(Some)
                .or_else(|error| {
                    if error.kind() == io::ErrorKind::NotFound {
                        Ok(None)
                    } else {
                        Err(error)
                    }
                }),
        };
        let directory = match opened {
            Ok(Some(file)) => {
                trace.pass(SCOPE);
                if journal::check_directory(&file).is_err() {
                    trace.refuse(SCOPE_MODE, "invalid_directory_metadata");
                    trace.rest(&remaining[1..]);
                    return;
                }
                Directory::Existing(file)
            }
            Ok(None) => match trace.created(SCOPE, 0o700) {
                Some(0o700) => Directory::Fresh,
                Some(_) => {
                    trace.refuse(SCOPE_MODE, "invalid_directory_metadata");
                    trace.rest(&remaining[1..]);
                    return;
                }
                None => {
                    trace.rest(&remaining);
                    return;
                }
            },
            Err(error) => {
                trace.io_failure(SCOPE, &error);
                trace.rest(&remaining);
                return;
            }
        };
        trace.pass(SCOPE_MODE);
        lock(&directory, c".scope.lock", SCOPE_OPEN, SCOPE_FLOCK, trace);
        if trace.stopped {
            trace.rest(&[RECORD_READ, RECORD_ACTIVE]);
            return;
        }
        let active = match directory {
            Directory::Fresh => Ok(false),
            Directory::Existing(file) => journal::inspect_scope_records(&file, key),
        };
        match active {
            Ok(active) => {
                trace.pass(RECORD_READ);
                if active {
                    trace.refuse(RECORD_ACTIVE, "active_record");
                } else {
                    trace.pass(RECORD_ACTIVE);
                }
            }
            Err(_) => {
                trace.refuse(RECORD_READ, "record_unreadable_or_invalid");
                trace.rest(&[RECORD_ACTIVE]);
            }
        }
    }

    #[cfg(test)]
    thread_local! {
        static BEFORE_NAMESPACE_REOPEN: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
    }

    fn scoped_launch(path: &Path, profile: &str, support_root: &Path, trace: &mut Trace<'_>) {
        use crate::native::cdp::chrome::{inspect_cold_launch_binding, InspectedLaunchBinding};
        let key = match inspect_cold_launch_binding(profile, support_root) {
            Ok(InspectedLaunchBinding::Existing(binding)) => {
                trace.pass(BIND_PATH);
                trace.pass(BIND_ID);
                profile_key(binding.path())
            }
            Ok(InspectedLaunchBinding::WouldPrepare(path)) => {
                match trace.created(BIND_PATH, 0o700) {
                    Some(0o700) => {}
                    Some(_) => {
                        trace.record(
                            BIND_ID,
                            "unknown",
                            Some("simulated_parent_access_unverified"),
                        );
                        trace.rest(&SCOPED[2..]);
                        return;
                    }
                    None => {
                        trace.rest(&SCOPED[1..]);
                        return;
                    }
                }
                trace.pass(BIND_ID);
                profile_key_for_canonical_path(&path)
            }
            Err(error) => {
                if error == super::super::PrivateEpochHold::ProfileBindingIdentity.token() {
                    trace.pass(BIND_PATH);
                    trace.refuse(BIND_ID, "binding_identity_mismatch");
                    trace.rest(&SCOPED[2..]);
                } else if let Some(failure) = ProfileBindingPathFailure::ALL
                    .iter()
                    .find(|failure| failure.token() == error)
                {
                    let (_, reason) = failure
                        .token()
                        .rsplit_once(':')
                        .expect("binding path reason");
                    trace.refuse(BIND_PATH, reason);
                    trace.rest(&SCOPED[1..]);
                } else {
                    let (site, reason) = match error.split_once(':').map(|(token, _)| token) {
                        Some("managed_profile_parent_identity") => {
                            ("managed_profile_parent_identity", "binding_path_invalid")
                        }
                        Some("managed_profile_parent_ownership") => (
                            "managed_profile_parent_ownership",
                            "invalid_directory_metadata",
                        ),
                        Some("managed_profile_parent_io") => {
                            ("managed_profile_parent_io", "metadata_unreadable")
                        }
                        _ if error
                            == super::super::PrivateEpochHold::ProfileBindingPath.token() =>
                        {
                            (BIND_PATH.site, "binding_path_invalid")
                        }
                        _ => ("", "managed_untyped"),
                    };
                    trace.refuse(step(site, BIND_PATH.step, BIND_PATH.role), reason);
                    trace.rest(&SCOPED[1..]);
                }
                return;
            }
        };
        let Ok(key) = key else {
            trace.refuse(PROFILE_KEY, "invalid_profile_key");
            trace.rest(&SCOPED[3..]);
            return;
        };
        trace.pass(PROFILE_KEY);
        let Some(root) = open_namespace(path, NAMESPACE_OPEN, true, trace) else {
            trace.rest(&SCOPED[5..]);
            return;
        };
        #[cfg(test)]
        BEFORE_NAMESPACE_REOPEN.with(|hook| {
            if let Some(hook) = hook.take() {
                hook(path);
            }
        });
        let reopened = if matches!(root, Directory::Fresh) {
            trace.pass(NAMESPACE_REOPEN);
            trace.pass(NAMESPACE_MODE);
            Directory::Fresh
        } else {
            let Some(reopened) = open_namespace(path, NAMESPACE_REOPEN, false, trace) else {
                trace.rest(&SCOPED[7..]);
                return;
            };
            reopened
        };
        match (root.identity(), reopened.identity()) {
            (Ok(a), Ok(b)) if a == b => trace.pass(FENCE),
            _ => {
                trace.refuse(FENCE, "namespace_identity_mismatch");
                trace.rest(&SCOPED[8..]);
                return;
            }
        }
        scope(&key, &reopened, trace);
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::native::guarded_broker::private_receiver::{
            without_guard_effects, BEFORE_BINDING_VERIFY,
        };
        use std::os::unix::fs::PermissionsExt;

        #[test]
        #[should_panic(expected = "guard effect during inspection")]
        fn preflight_effect_adapter_refuses_before_calling_primitive() {
            without_guard_effects(|| {
                crate::native::guarded_broker::private_receiver::guard_effect(|| {
                    panic!("effectful primitive called");
                });
            });
        }

        #[test]
        fn preflight_reports_external_missing_parent_and_simulates_managed_creation() {
            use crate::native::cdp::chrome::{resolve_launch_profile, LaunchOptions};

            let root = std::env::temp_dir().join(format!("ab-preflight-{}", uuid::Uuid::new_v4()));
            let proc_root = root.join("proc");
            fs::create_dir_all(proc_root.join("self")).unwrap();
            fs::write(proc_root.join("self/status"), "Umask:\t0077\n").unwrap();
            fs::write(proc_root.join("locks"), "").unwrap();
            let namespace = root.join("namespace");
            let managed = format!("preflight-{}", uuid::Uuid::new_v4());
            let external = root.join("missing/user-data");
            let config = root.join("agent-browser.json");
            fs::write(&config, json!({"profile": external}).to_string()).unwrap();

            let options = LaunchOptions {
                profile: Some(external.to_string_lossy().into_owned()),
                runtime_profile: Some(managed.clone()),
                ..LaunchOptions::default()
            };
            let error = resolve_launch_profile(&options).err().unwrap();
            let (checks, refusal, _) =
                without_guard_effects(|| observe(&managed, &proc_root, &namespace, &root));
            let refusal = refusal.unwrap();
            assert_eq!(refusal["site"], "profile_binding_path");
            assert!(checks
                .iter()
                .any(|check| check["site"] == "profile_binding_path"
                    && check["verdict"] == "would_refuse"
                    && check["reason"] == "parent_missing"));
            assert_eq!(
                error,
                "private_epoch_held:profile_binding_path:parent_missing"
            );

            fs::remove_file(config).unwrap();
            let (checks, refusal, _) =
                without_guard_effects(|| observe(&managed, &proc_root, &namespace, &root));
            assert!(refusal.is_none(), "{refusal:?}");
            assert!(checks
                .iter()
                .any(|check| check["site"] == "profile_binding_path"
                    && check["verdict"] == "would_create"
                    && check["simulated"] == true));
            assert!(!crate::runtime_profile::runtime_profile_root(&managed)
                .unwrap()
                .exists());
            assert!(!external.parent().unwrap().exists());
            fs::remove_dir_all(root).unwrap();
        }

        fn replace_directory(path: &Path) {
            fs::rename(path, path.with_extension("previous")).unwrap();
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }

        #[test]
        fn preflight_names_binding_identity_and_namespace_fence_races() {
            let root =
                std::env::temp_dir().join(format!("ab-preflight-race-{}", uuid::Uuid::new_v4()));
            let proc_root = root.join("proc");
            fs::create_dir_all(proc_root.join("self")).unwrap();
            fs::write(proc_root.join("self/status"), "Umask:\t0077\n").unwrap();
            fs::write(proc_root.join("locks"), "").unwrap();
            let namespace = root.join("namespace");
            fs::create_dir(&namespace).unwrap();
            fs::set_permissions(&namespace, fs::Permissions::from_mode(0o700)).unwrap();
            let target = root.join("profile-path");
            fs::create_dir(&target).unwrap();
            fs::write(
                root.join("agent-browser.json"),
                serde_json::to_vec(&json!({
                    "runtimeProfiles": { "fixture": {"userDataDir":target} }
                }))
                .unwrap(),
            )
            .unwrap();

            BEFORE_BINDING_VERIFY.with(|hook| hook.set(Some(replace_directory)));
            let (_, first, _) =
                without_guard_effects(|| observe("fixture", &proc_root, &namespace, &root));
            assert_eq!(first.unwrap()["site"], "profile_binding_identity");

            BEFORE_NAMESPACE_REOPEN.with(|hook| hook.set(Some(replace_directory)));
            let (_, first, _) =
                without_guard_effects(|| observe("fixture", &proc_root, &namespace, &root));
            assert_eq!(first.unwrap()["site"], "launch_fence");
            fs::remove_dir_all(root).unwrap();
        }

        #[test]
        fn preflight_uses_guard_predicates_with_effects_disabled() {
            let root =
                std::env::temp_dir().join(format!("ab-preflight-effect-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            let proc_root = root.join("proc");
            fs::create_dir_all(proc_root.join("self")).unwrap();
            fs::write(proc_root.join("self/status"), "Umask:\t0077\n").unwrap();
            fs::write(proc_root.join("locks"), "").unwrap();
            let namespace = root.join("namespace");
            fs::create_dir(&namespace).unwrap();
            fs::set_permissions(&namespace, fs::Permissions::from_mode(0o700)).unwrap();
            let profile = "a".repeat(64);
            let directory = namespace.join(&profile);
            fs::create_dir(&directory).unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let original = "b".repeat(64);
            let record = directory.join(format!("{original}.epoch"));
            fs::write(
                &record,
                serde_json::to_vec(&json!({
                    "schema": "agent-browser.private-epoch.v1",
                    "profile": profile,
                    "instance": "c".repeat(64),
                    "generation": "d".repeat(64),
                    "original": original,
                    "phase": "reserved",
                    "terminalEvidence": null
                }))
                .unwrap(),
            )
            .unwrap();
            fs::set_permissions(&record, fs::Permissions::from_mode(0o600)).unwrap();

            let live_error = journal::Journal::unscoped(namespace.clone(), false)
                .err()
                .unwrap();
            assert_eq!(live_error.token(), "private_epoch_held:record_active");
            let predicate_calls = journal::ACTIVE_RECORD_PREDICATE_CALLS.with(|calls| calls.get());
            let (checks, refusal, _) =
                without_guard_effects(|| observe("fixture", &proc_root, &namespace, &root));
            assert_eq!(
                journal::ACTIVE_RECORD_PREDICATE_CALLS.with(|calls| calls.get()),
                predicate_calls + 1
            );
            assert_eq!(refusal.unwrap()["site"], "record_active");
            assert!(checks
                .iter()
                .any(|check| check["step"] == "scope_flock"
                    && check["verdict"] == "lock_not_acquired"));

            fs::write(&record, br#"{"invalid":true}"#).unwrap();
            let live_error = journal::Journal::unscoped(namespace.clone(), false)
                .err()
                .unwrap();
            assert_eq!(live_error.token(), "private_epoch_held:record_read");
            let (_, refusal, _) =
                without_guard_effects(|| observe("fixture", &proc_root, &namespace, &root));
            assert_eq!(refusal.unwrap()["site"], "record_read");
            fs::remove_dir_all(root).unwrap();
        }
    }
}
