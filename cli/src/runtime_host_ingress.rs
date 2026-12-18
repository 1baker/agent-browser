//! Atomic selection of the runtime host socket directory across upgrades.
//!
//! Candidate hosts use an explicit socket directory while they are observed.
//! Once their exact identity is proven, the upgrade transaction stages and
//! commits that backend here. Normal clients then resolve the selected backend
//! without requiring the old and candidate hosts to share mutable socket files.

use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub(crate) const RUNTIME_HOST_INGRESS_SCHEMA_VERSION: &str =
    "agent-browser.runtime-host-ingress.v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RuntimeHostTopology {
    SingleHost,
    LegacyPerSession,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeHostBackend {
    pub(crate) topology: RuntimeHostTopology,
    pub(crate) generation_id: String,
    pub(crate) socket_dir: PathBuf,
    pub(crate) binary_sha256: String,
    pub(crate) host_id: String,
    pub(crate) pid: u32,
    pub(crate) socket_identity: String,
}

impl RuntimeHostBackend {
    fn validate(&self) -> Result<(), String> {
        if self.generation_id.trim().is_empty()
            || !self.socket_dir.is_absolute()
            || self.binary_sha256.trim().is_empty()
            || self.host_id.trim().is_empty()
            || self.socket_identity.trim().is_empty()
        {
            return Err("runtime host backend identity is incomplete".to_string());
        }
        if self.topology == RuntimeHostTopology::SingleHost && self.pid == 0 {
            return Err("runtime host backend identity is incomplete".to_string());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct RuntimeHostIngressRegistry {
    pub(crate) schema_version: String,
    pub(crate) revision: u64,
    /// Host boot that authenticated the selected PID and socket identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) boot_epoch: Option<String>,
    pub(crate) active_transaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    selected_transaction_id: Option<String>,
    selected_backend: RuntimeHostBackend,
    candidate_backend: Option<RuntimeHostBackend>,
    fallback_backend: Option<RuntimeHostBackend>,
}

impl RuntimeHostIngressRegistry {
    pub(crate) fn new(selected_backend: RuntimeHostBackend) -> Result<Self, String> {
        selected_backend.validate()?;
        Ok(Self {
            schema_version: RUNTIME_HOST_INGRESS_SCHEMA_VERSION.to_string(),
            revision: 1,
            boot_epoch: crate::process_identity::current_boot_epoch(),
            active_transaction_id: None,
            selected_transaction_id: None,
            selected_backend,
            candidate_backend: None,
            fallback_backend: None,
        })
    }

    /// Check that a readback is the exact first ordinary-host selection.
    ///
    /// The owner must independently qualify the expected host, namespace and
    /// current boot. A registry match does not establish process readiness.
    pub(crate) fn verify_ordinary_first_publication(
        &self,
        expected_backend: &RuntimeHostBackend,
        current_boot: &str,
    ) -> Result<(), String> {
        if current_boot.is_empty() || self.boot_epoch.as_deref() != Some(current_boot) {
            return Err("ordinary first-ingress boot does not match".to_string());
        }
        if self.revision != 1
            || self.active_transaction_id.is_some()
            || self.selected_transaction_id.is_some()
            || self.candidate_backend.is_some()
            || self.fallback_backend.is_some()
        {
            return Err("ordinary first-ingress record is not an initial selection".to_string());
        }
        if expected_backend.topology != RuntimeHostTopology::SingleHost
            || self.selected_backend != *expected_backend
        {
            return Err("ordinary first-ingress backend does not match".to_string());
        }
        Ok(())
    }

    pub(crate) fn selected_transaction_id(&self) -> Option<&str> {
        self.selected_transaction_id.as_deref()
    }

    pub(crate) fn selected_backend(&self) -> &RuntimeHostBackend {
        &self.selected_backend
    }

    pub(crate) fn boot_epoch_status(&self) -> crate::process_identity::BootEpochStatus {
        crate::process_identity::boot_epoch_status(
            self.boot_epoch.as_deref(),
            crate::process_identity::current_boot_epoch().as_deref(),
        )
    }

    pub(crate) fn candidate_backend(&self) -> Option<&RuntimeHostBackend> {
        self.candidate_backend.as_ref()
    }

    pub(crate) fn fallback_backend(&self) -> Option<&RuntimeHostBackend> {
        self.fallback_backend.as_ref()
    }

    fn stage_candidate(
        &mut self,
        transaction_id: &str,
        candidate: RuntimeHostBackend,
    ) -> Result<(), String> {
        self.require_current_boot_epoch()?;
        self.stage_candidate_with_dead_selection(transaction_id, candidate, false)
    }

    fn stage_candidate_with_dead_selection(
        &mut self,
        transaction_id: &str,
        candidate: RuntimeHostBackend,
        allow_same_generation: bool,
    ) -> Result<(), String> {
        candidate.validate()?;
        if transaction_id.trim().is_empty() {
            return Err("runtime host ingress transaction ID is missing".to_string());
        }
        if self
            .active_transaction_id
            .as_deref()
            .is_some_and(|active| active != transaction_id)
        {
            return Err("another runtime host ingress transaction is active".to_string());
        }
        if candidate.topology != RuntimeHostTopology::SingleHost {
            return Err("runtime host candidate must use the single-host topology".to_string());
        }
        if !allow_same_generation && candidate.generation_id == self.selected_backend.generation_id
        {
            return Err("runtime host candidate generation is already selected".to_string());
        }
        self.active_transaction_id = Some(transaction_id.to_string());
        self.candidate_backend = Some(candidate);
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn commit_candidate(
        &mut self,
        transaction_id: &str,
        expected_generation: &str,
    ) -> Result<(), String> {
        self.require_current_boot_epoch()?;
        self.require_transaction(transaction_id)?;
        let candidate = self
            .candidate_backend
            .take()
            .ok_or_else(|| "runtime host candidate is not staged".to_string())?;
        if candidate.generation_id != expected_generation {
            self.candidate_backend = Some(candidate);
            return Err("runtime host candidate generation changed before commit".to_string());
        }
        let prior = std::mem::replace(&mut self.selected_backend, candidate);
        self.fallback_backend = Some(prior);
        self.active_transaction_id = None;
        self.selected_transaction_id = Some(transaction_id.to_string());
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn rollback(&mut self, transaction_id: &str, expected_generation: &str) -> Result<(), String> {
        self.require_current_boot_epoch()?;
        if self.active_transaction_id.as_deref() == Some(transaction_id) {
            let candidate = self
                .candidate_backend
                .as_ref()
                .ok_or_else(|| "runtime host candidate is not staged".to_string())?;
            if candidate.generation_id != expected_generation {
                return Err("runtime host candidate generation changed before rollback".to_string());
            }
            self.candidate_backend = None;
            self.active_transaction_id = None;
            self.revision = self.revision.saturating_add(1);
            return Ok(());
        }
        if self.active_transaction_id.is_some() {
            return Err("runtime host ingress transaction changed before rollback".to_string());
        }
        if self.selected_transaction_id.as_deref() != Some(transaction_id) {
            return Err("runtime host ingress transaction changed before rollback".to_string());
        }
        if self.selected_backend.generation_id != expected_generation {
            return Err("runtime host selected generation changed before rollback".to_string());
        }
        let fallback = self
            .fallback_backend
            .take()
            .ok_or_else(|| "runtime host rollback backend is missing".to_string())?;
        let failed = std::mem::replace(&mut self.selected_backend, fallback);
        self.fallback_backend = Some(failed);
        self.selected_transaction_id = None;
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn recover_dead_selected_backend(
        &mut self,
        expected_selected_generation: &str,
        expected_selected_pid: u32,
        expected_fallback_generation: &str,
    ) -> Result<(), String> {
        self.require_current_boot_epoch()?;
        if self.active_transaction_id.is_some() || self.candidate_backend.is_some() {
            return Err("runtime host ingress transaction changed before recovery".to_string());
        }
        if self.selected_backend.generation_id != expected_selected_generation
            || self.selected_backend.pid != expected_selected_pid
        {
            return Err("runtime host selected backend changed before recovery".to_string());
        }
        let fallback = self
            .fallback_backend
            .take()
            .ok_or_else(|| "runtime host recovery backend is missing".to_string())?;
        if fallback.generation_id != expected_fallback_generation {
            self.fallback_backend = Some(fallback);
            return Err("runtime host recovery backend changed".to_string());
        }
        let failed = std::mem::replace(&mut self.selected_backend, fallback);
        self.fallback_backend = Some(failed);
        self.selected_transaction_id = None;
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn refresh_selected_backend_identity(
        &mut self,
        expected_selected: &RuntimeHostBackend,
        replacement: RuntimeHostBackend,
    ) -> Result<(), String> {
        if self.active_transaction_id.is_some() || self.candidate_backend.is_some() {
            return Err(
                "runtime host ingress transaction changed before identity refresh".to_string(),
            );
        }
        if &self.selected_backend != expected_selected {
            return Err(
                "runtime host selected backend changed before identity refresh".to_string(),
            );
        }
        replacement.validate()?;
        if replacement.topology != RuntimeHostTopology::SingleHost
            || replacement.generation_id != expected_selected.generation_id
            || replacement.socket_dir != expected_selected.socket_dir
            || replacement.binary_sha256 != expected_selected.binary_sha256
        {
            return Err("runtime host replacement identity changed selected scope".to_string());
        }
        self.selected_backend = replacement;
        self.boot_epoch = crate::process_identity::current_boot_epoch();
        self.selected_transaction_id = None;
        self.revision = self.revision.saturating_add(1);
        Ok(())
    }

    fn require_transaction(&self, transaction_id: &str) -> Result<(), String> {
        if self.active_transaction_id.as_deref() != Some(transaction_id) {
            return Err("runtime host ingress transaction changed".to_string());
        }
        Ok(())
    }

    fn require_current_boot_epoch(&self) -> Result<(), String> {
        match self.boot_epoch_status() {
            crate::process_identity::BootEpochStatus::Current => Ok(()),
            crate::process_identity::BootEpochStatus::Prior => {
                Err("runtime_host_boot_epoch_prior:rediscover_current_evidence".to_string())
            }
            crate::process_identity::BootEpochStatus::Missing => {
                Err("runtime_host_boot_epoch_missing:rediscover_current_evidence".to_string())
            }
            crate::process_identity::BootEpochStatus::Unavailable => {
                Err("runtime_host_boot_epoch_unavailable:rediscover_current_evidence".to_string())
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn read_existing_ordinary(
    path: &Path,
    uid: u32,
) -> Result<Option<RuntimeHostIngressRegistry>, &'static str> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    const MAX_BYTES: u64 = 64 * 1024;
    const UNCERTAIN: &str = "ordinary_ingress_existing_uncertain";
    let private = |meta: &fs::Metadata| {
        meta.is_file() && meta.uid() == uid && meta.mode() & 0o7777 == 0o600 && meta.nlink() == 1
    };
    let named = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(UNCERTAIN),
        Ok(meta) if private(&meta) && (1..=MAX_BYTES).contains(&meta.len()) => meta,
        Ok(_) => return Err(UNCERTAIN),
    };
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| UNCERTAIN)?;
    let before = file.metadata().map_err(|_| UNCERTAIN)?;
    if !private(&before)
        || (before.dev(), before.ino(), before.len()) != (named.dev(), named.ino(), named.len())
    {
        return Err(UNCERTAIN);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNCERTAIN)?;
    let same = |meta: &fs::Metadata| {
        private(meta)
            && (meta.dev(), meta.ino(), meta.len()) == (before.dev(), before.ino(), before.len())
            && (
                meta.mtime(),
                meta.mtime_nsec(),
                meta.ctime(),
                meta.ctime_nsec(),
            ) == (
                before.mtime(),
                before.mtime_nsec(),
                before.ctime(),
                before.ctime_nsec(),
            )
    };
    if bytes.len() as u64 != before.len()
        || !file.metadata().is_ok_and(|meta| same(&meta))
        || !fs::symlink_metadata(path).is_ok_and(|meta| same(&meta))
    {
        return Err(UNCERTAIN);
    }
    let record: RuntimeHostIngressRegistry =
        serde_json::from_slice(&bytes).map_err(|_| UNCERTAIN)?;
    if record.schema_version != RUNTIME_HOST_INGRESS_SCHEMA_VERSION
        || record.selected_backend.validate().is_err()
    {
        return Err(UNCERTAIN);
    }
    Ok(Some(record))
}

#[cfg(target_os = "linux")]
fn existing_ordinary_disposition(
    record: &RuntimeHostIngressRegistry,
    boot: &str,
    socket_dir: &Path,
    generation: &str,
    binary_sha256: &str,
    verified_owner: Option<&RuntimeHostBackend>,
) -> &'static str {
    match record.boot_epoch.as_deref() {
        None | Some("") => return "ordinary_ingress_existing_uncertain",
        Some(record_boot) if record_boot != boot => return "ordinary_ingress_existing_stale",
        _ => {}
    }
    let backend = record.selected_backend();
    if backend.topology != RuntimeHostTopology::SingleHost
        || backend.socket_dir != socket_dir
        || backend.generation_id != generation
        || backend.binary_sha256 != binary_sha256
    {
        return "ordinary_ingress_existing_foreign";
    }
    match verified_owner {
        Some(expected) if expected != backend => "ordinary_ingress_existing_foreign",
        Some(expected)
            if record
                .verify_ordinary_first_publication(expected, boot)
                .is_ok() =>
        {
            "ordinary_ingress_existing_exact_held"
        }
        _ => "ordinary_ingress_existing_uncertain",
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RuntimeHostIngressRepository {
    path: PathBuf,
}

impl RuntimeHostIngressRepository {
    pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub(crate) fn default_path() -> PathBuf {
        std::env::var_os("AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE")
            .map(PathBuf::from)
            .or_else(|| {
                dirs::home_dir().map(|home| {
                    home.join(".agent-browser")
                        .join("runtime-host-ingress.json")
                })
            })
            .unwrap_or_else(|| std::env::temp_dir().join("agent-browser-runtime-host-ingress.json"))
    }

    pub(crate) fn load(&self) -> Result<RuntimeHostIngressRegistry, String> {
        let _lock = acquire_lock(&self.path)?;
        load_registry(&self.path)
    }

    pub(crate) fn observe(&self) -> Result<RuntimeHostIngressRegistry, String> {
        load_registry(&self.path)
    }

    pub(crate) fn initialize(
        &self,
        selected_backend: RuntimeHostBackend,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        let _lock = acquire_lock(&self.path)?;
        if self.path.exists() {
            return load_registry(&self.path);
        }
        let registry = RuntimeHostIngressRegistry::new(selected_backend)?;
        write_registry_atomic(&self.path, &registry)?;
        Ok(registry)
    }

    /// Classify an occupied slot before startup writes. Matching static pins
    /// cannot establish a prior owner, so a matching record stays uncertain.
    #[cfg(target_os = "linux")]
    pub(crate) fn ensure_ordinary_slot_absent(
        &self,
        boot: &str,
        socket_dir: &Path,
        generation: &str,
        binary_sha256: &str,
    ) -> Result<(), &'static str> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        const UNCERTAIN: &str = "ordinary_ingress_existing_uncertain";
        let parent = self.path.parent().ok_or(UNCERTAIN)?;
        let leaf = self.path.file_name().ok_or(UNCERTAIN)?;
        if !self.path.is_absolute() || parent.canonicalize().ok().as_deref() != Some(parent) {
            return Err(UNCERTAIN);
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)
            .map_err(|_| UNCERTAIN)?;
        let uid = unsafe { libc::geteuid() };
        let held = directory.metadata().map_err(|_| UNCERTAIN)?;
        if held.uid() != uid || held.mode() & 0o7777 != 0o700 {
            return Err(UNCERTAIN);
        }
        let root = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let record = read_existing_ordinary(&root.join(leaf), uid)?;
        if !fs::symlink_metadata(parent).is_ok_and(|meta| {
            meta.is_dir()
                && meta.uid() == uid
                && meta.mode() & 0o7777 == 0o700
                && (meta.dev(), meta.ino()) == (held.dev(), held.ino())
        }) {
            return Err(UNCERTAIN);
        }
        match record {
            Some(record) => Err(existing_ordinary_disposition(
                &record,
                boot,
                socket_dir,
                generation,
                binary_sha256,
                None,
            )),
            None => Ok(()),
        }
    }

    /// Commit the exact first ordinary selection in its reviewed private directory.
    ///
    /// The caller supplies the trusted readiness check again immediately before
    /// publication. A successful link with uncertain cleanup or readback does
    /// not permit a second publication or dispatch.
    #[cfg(target_os = "linux")]
    pub(crate) fn publish_ordinary_first<CommitGuard>(
        &self,
        expected: RuntimeHostBackend,
        boot: &str,
        deadline: Instant,
        verify_ready_unlocked: impl FnOnce() -> Result<(), String>,
        verify_local_at_commit: impl FnOnce() -> Result<CommitGuard, String>,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        use std::ffi::CString;
        use std::io::Read;
        use std::os::fd::{AsRawFd, FromRawFd};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

        fn identity(metadata: &fs::Metadata) -> (u64, u64) {
            (metadata.dev(), metadata.ino())
        }

        let ensure_time = || {
            if Instant::now() >= deadline {
                Err("ordinary_ingress_deadline_expired".to_string())
            } else {
                Ok(())
            }
        };
        ensure_time()?;
        let registry = RuntimeHostIngressRegistry::new(expected.clone())?;
        registry.verify_ordinary_first_publication(&expected, boot)?;
        let parent = self
            .path
            .parent()
            .ok_or("ordinary_ingress_parent_missing")?;
        let leaf = self
            .path
            .file_name()
            .ok_or("ordinary_ingress_leaf_missing")?;
        if !self.path.is_absolute() || parent.canonicalize().ok().as_deref() != Some(parent) {
            return Err("ordinary_ingress_parent_not_canonical".into());
        }
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(parent)
            .map_err(|_| "ordinary_ingress_parent_unavailable")?;
        let owner = unsafe { libc::geteuid() };
        let opened = directory
            .metadata()
            .map_err(|_| "ordinary_ingress_parent_metadata")?;
        let current_directory = || {
            let named =
                fs::symlink_metadata(parent).map_err(|_| "ordinary_ingress_parent_changed")?;
            if named.is_dir()
                && named.uid() == owner
                && named.mode() & 0o7777 == 0o700
                && identity(&named) == identity(&opened)
            {
                Ok(())
            } else {
                Err("ordinary_ingress_parent_changed")
            }
        };
        current_directory()?;
        let root = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
        let destination = root.join(leaf);
        let flags = libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let lock_path = destination.with_extension("json.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(flags)
            .open(&lock_path)
            .map_err(|_| "ordinary_ingress_lock_unavailable")?;
        let private_file = |fd: &File, links| {
            let meta = fd
                .metadata()
                .map_err(|_| "ordinary_ingress_file_metadata")?;
            if meta.is_file()
                && meta.uid() == owner
                && meta.mode() & 0o7777 == 0o600
                && meta.nlink() == links
            {
                Ok(meta)
            } else {
                Err("ordinary_ingress_file_not_private")
            }
        };
        let lock_id = identity(&private_file(&lock, 1)?);
        ensure_time()?;
        let leaf_c = CString::new(leaf.as_bytes()).map_err(|_| "ordinary_ingress_leaf_invalid")?;
        // The staging object has no name to replace or later remove. Lack of
        // O_TMPFILE support must refuse before any selected record is created.
        let output_fd = unsafe {
            libc::openat(
                directory.as_raw_fd(),
                c".".as_ptr(),
                libc::O_WRONLY | libc::O_TMPFILE | libc::O_CLOEXEC,
                0o600 as libc::mode_t,
            )
        };
        if output_fd < 0 {
            return Err("ordinary_ingress_private_stage_unavailable".into());
        }
        let mut file = unsafe { File::from_raw_fd(output_fd) };
        let staged_id = identity(&private_file(&file, 0)?);
        let body =
            serde_json::to_vec_pretty(&registry).map_err(|_| "ordinary_ingress_serialize")?;
        file.write_all(&body)
            .and_then(|_| file.sync_all())
            .map_err(|_| "ordinary_ingress_stage_failed")?;
        let source = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|_| "ordinary_ingress_stage_reference")?;
        // Readiness can wait on the manager and control loop. Stage and
        // qualify before taking the lock used for the local commit.
        current_directory()?;
        ensure_time()?;
        verify_ready_unlocked()?;
        ensure_time()?;
        let _lock = lock_until(lock, deadline)?;
        let named_lock =
            fs::symlink_metadata(&lock_path).map_err(|_| "ordinary_ingress_lock_changed")?;
        if !named_lock.is_file()
            || identity(&named_lock) != lock_id
            || named_lock.uid() != owner
            || named_lock.mode() & 0o7777 != 0o600
            || named_lock.nlink() != 1
        {
            return Err("ordinary_ingress_lock_changed".into());
        }
        current_directory()?;
        let existing = read_existing_ordinary(&destination, owner)?;
        ensure_time()?;
        let _commit = verify_local_at_commit()?;
        let classify_occupied = |record: &RuntimeHostIngressRegistry| -> Result<&str, String> {
            if read_existing_ordinary(&destination, owner)?.as_ref() != Some(record) {
                return Err("ordinary_ingress_existing_uncertain".into());
            }
            current_directory()?;
            ensure_time()?;
            Ok(existing_ordinary_disposition(
                record,
                boot,
                &expected.socket_dir,
                &expected.generation_id,
                &expected.binary_sha256,
                Some(&expected),
            ))
        };
        if let Some(record) = existing {
            return Err(classify_occupied(&record)?.into());
        }
        current_directory()?;
        ensure_time()?;
        // Link the held object into the held directory without replacing any
        // existing leaf, including a file created during the readiness check.
        let linked = unsafe {
            libc::linkat(
                libc::AT_FDCWD,
                source.as_ptr(),
                directory.as_raw_fd(),
                leaf_c.as_ptr(),
                libc::AT_SYMLINK_FOLLOW,
            )
        };
        if linked != 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
                let record = read_existing_ordinary(&destination, owner)?
                    .ok_or("ordinary_ingress_existing_uncertain")?;
                return Err(classify_occupied(&record)?.into());
            }
            return Err("ordinary_ingress_link_refused".into());
        }
        directory
            .sync_all()
            .map_err(|_| "ordinary_ingress_publication_uncertain")?;
        let readback = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(&destination)
            .map_err(|_| "ordinary_ingress_publication_uncertain")?;
        let meta = private_file(&readback, 1)?;
        if identity(&meta) != staged_id || meta.len() != body.len() as u64 {
            return Err("ordinary_ingress_readback_changed".into());
        }
        let mut bytes = Vec::new();
        readback
            .take(body.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| "ordinary_ingress_publication_uncertain")?;
        if bytes != body {
            return Err("ordinary_ingress_readback_changed".into());
        }
        let named =
            fs::symlink_metadata(&destination).map_err(|_| "ordinary_ingress_readback_changed")?;
        if !named.is_file() || identity(&named) != staged_id || named.nlink() != 1 {
            return Err("ordinary_ingress_readback_changed".into());
        }
        current_directory()?;
        if Instant::now() >= deadline {
            return Err("ordinary_ingress_publication_uncertain".into());
        }
        Ok(registry)
    }

    pub(crate) fn stage_candidate(
        &self,
        expected_revision: u64,
        transaction_id: &str,
        candidate: RuntimeHostBackend,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected_revision, |registry| {
            registry.stage_candidate(transaction_id, candidate)
        })
    }

    pub(crate) fn commit_candidate(
        &self,
        expected_revision: u64,
        transaction_id: &str,
        expected_generation: &str,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected_revision, |registry| {
            registry.commit_candidate(transaction_id, expected_generation)
        })
    }

    /// Publish the two exact hosts together so recovery cannot leave staged
    /// ingress behind between its compare-and-swap and commit.
    #[cfg(target_os = "linux")]
    pub(crate) fn commit_forward_recovery(
        &self,
        expected: &RuntimeHostIngressRegistry,
        transaction_id: &str,
        candidate: RuntimeHostBackend,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected.revision, |registry| {
            if registry != expected
                || registry.active_transaction_id.is_some()
                || registry.candidate_backend().is_some()
                || registry.fallback_backend().is_some()
            {
                return Err("forward_recovery_ingress_changed".into());
            }
            let generation = candidate.generation_id.clone();
            registry.stage_candidate(transaction_id, candidate)?;
            registry.commit_candidate(transaction_id, &generation)
        })
    }

    /// Fence the older supervisor's automatic self-publication while the
    /// workstation controller verifies the newly started unit.
    #[cfg(target_os = "linux")]
    pub(crate) fn fence_cold_start(
        &self,
        expected: &RuntimeHostIngressRegistry,
        transaction_id: &str,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected.revision, |registry| {
            if registry != expected
                || registry.active_transaction_id.is_some()
                || registry.candidate_backend().is_some()
                || registry.fallback_backend().is_some()
            {
                return Err("exited_cold_ingress_changed_before_fence".into());
            }
            registry.require_current_boot_epoch()?;
            registry.active_transaction_id = Some(transaction_id.to_string());
            registry.revision = registry
                .revision
                .checked_add(1)
                .ok_or("exited_cold_ingress_revision_exhausted")?;
            Ok(())
        })
    }

    /// Stage and commit in one CAS after the workstation controller proves the
    /// exact selected host is dead. Publish only the final current-boot record.
    pub(crate) fn commit_cold_replacement(
        &self,
        expected: &RuntimeHostIngressRegistry,
        transaction_id: &str,
        candidate: RuntimeHostBackend,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected.revision, |registry| {
            if registry != expected {
                return Err("cold_forward_ingress_changed".into());
            }
            use crate::process_identity::BootEpochStatus;
            if !matches!(
                registry.boot_epoch_status(),
                BootEpochStatus::Current | BootEpochStatus::Prior
            ) {
                return Err("cold_forward_ingress_boot_unproven".into());
            }
            let generation = candidate.generation_id.clone();
            registry.boot_epoch = crate::process_identity::current_boot_epoch();
            registry.stage_candidate_with_dead_selection(transaction_id, candidate, true)?;
            registry.commit_candidate(transaction_id, &generation)?;
            // The previous selection was proven dead. Never make it a live
            // rollback target under the newly published boot epoch.
            registry.fallback_backend = None;
            Ok(())
        })
    }

    pub(crate) fn rollback(
        &self,
        expected_revision: u64,
        transaction_id: &str,
        expected_generation: &str,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected_revision, |registry| {
            registry.rollback(transaction_id, expected_generation)
        })
    }

    pub(crate) fn recover_dead_selected_backend(
        &self,
        expected_revision: u64,
        expected_selected_generation: &str,
        expected_selected_pid: u32,
        expected_fallback_generation: &str,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected_revision, |registry| {
            registry.recover_dead_selected_backend(
                expected_selected_generation,
                expected_selected_pid,
                expected_fallback_generation,
            )
        })
    }

    /// Drop an already-exited fallback only after the caller requalifies the
    /// unchanged selected backend and fallback under the ingress lock.
    #[cfg(target_os = "linux")]
    pub(crate) fn retire_exited_fallback(
        &self,
        expected: &RuntimeHostIngressRegistry,
        verify: impl FnOnce() -> Result<(), String>,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected.revision, |registry| {
            if registry != expected
                || registry.active_transaction_id.is_some()
                || registry.candidate_backend.is_some()
                || registry.fallback_backend.is_none()
            {
                return Err("runtime_host_takeover_recovery_ingress_changed".into());
            }
            registry.require_current_boot_epoch()?;
            verify()?;
            registry.fallback_backend = None;
            registry.revision = registry
                .revision
                .checked_add(1)
                .ok_or("runtime_host_ingress_revision_exhausted")?;
            Ok(())
        })
    }

    pub(crate) fn refresh_selected_backend_identity(
        &self,
        expected_revision: u64,
        expected_selected: &RuntimeHostBackend,
        replacement: RuntimeHostBackend,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        self.mutate(expected_revision, |registry| {
            registry.refresh_selected_backend_identity(expected_selected, replacement)
        })
    }

    /// Atomically selects the calling runtime host when it is an exact
    /// same-generation replacement for a selected process proven absent.
    /// This is the bounded recovery path used by a supervised host restart;
    /// it never crosses an active upgrade transaction or a binary boundary.
    pub(crate) fn adopt_current_process_replacement(
        &self,
        socket_dir: PathBuf,
        binary_sha256: String,
        host_id: String,
        socket_identity: String,
    ) -> Result<Option<RuntimeHostIngressRegistry>, String> {
        let _lock = acquire_lock(&self.path)?;
        let mut registry = load_registry(&self.path)?;
        let selected = registry.selected_backend.clone();
        if registry.active_transaction_id.is_some()
            || registry.candidate_backend.is_some()
            || selected.topology != RuntimeHostTopology::SingleHost
            || selected.binary_sha256 != binary_sha256
        {
            return Ok(None);
        }

        match registry.boot_epoch_status() {
            crate::process_identity::BootEpochStatus::Current => {
                if selected.pid == std::process::id() {
                    return Ok(None);
                }
                match crate::process_identity::observe_process(selected.pid) {
                    crate::process_identity::ProcessObservation::Missing => {}
                    crate::process_identity::ProcessObservation::Observed(_) => return Ok(None),
                    crate::process_identity::ProcessObservation::Failed { reason } => {
                        return Err(format!(
                            "runtime_host_ingress_selected_process_observation_failed: {reason}"
                        ))
                    }
                }
            }
            // A PID from a prior boot has no current process authority, even if
            // the numeric PID has been reused. This method is called by the
            // replacement host itself only after its control socket and stream
            // surface are ready, and the scope fences above still require the
            // selected single-host generation and exact binary digest.
            crate::process_identity::BootEpochStatus::Prior => {}
            crate::process_identity::BootEpochStatus::Missing => {
                return Err(
                    "runtime_host_boot_epoch_missing:rediscover_current_evidence".to_string(),
                )
            }
            crate::process_identity::BootEpochStatus::Unavailable => {
                return Err(
                    "runtime_host_boot_epoch_unavailable:rediscover_current_evidence".to_string(),
                )
            }
        }
        let replacement = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: selected.generation_id,
            socket_dir,
            binary_sha256,
            host_id,
            pid: std::process::id(),
            socket_identity,
        };
        replacement.validate()?;
        registry.selected_backend = replacement;
        registry.boot_epoch = crate::process_identity::current_boot_epoch();
        registry.selected_transaction_id = None;
        registry.fallback_backend = None;
        registry.revision = registry.revision.saturating_add(1);
        write_registry_atomic(&self.path, &registry)?;
        Ok(Some(registry))
    }

    /// CAS-adopt a separately observed replacement during installer preflight.
    /// The caller supplies the exact selected snapshot and replacement process
    /// start token captured from the replacement host's own control metadata.
    pub(crate) fn adopt_observed_process_replacement(
        &self,
        expected_revision: u64,
        expected_selected: &RuntimeHostBackend,
        replacement: RuntimeHostBackend,
        replacement_start_token: &str,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        let _lock = acquire_lock(&self.path)?;
        let mut registry = load_registry(&self.path)?;
        require_revision(&registry, expected_revision)?;
        if registry.selected_backend() != expected_selected {
            return Err(
                "runtime host selected backend changed before replacement adoption".to_string(),
            );
        }
        if registry.active_transaction_id.is_some() || registry.candidate_backend.is_some() {
            return Err(
                "runtime host ingress transaction changed before replacement adoption".to_string(),
            );
        }
        registry.require_current_boot_epoch()?;
        replacement.validate()?;
        if replacement.topology != RuntimeHostTopology::SingleHost
            || replacement.generation_id != expected_selected.generation_id
            || replacement.binary_sha256 != expected_selected.binary_sha256
            || replacement.pid == expected_selected.pid
            || replacement_start_token.trim().is_empty()
        {
            return Err("runtime host replacement identity changed selected scope".to_string());
        }
        match crate::process_identity::observe_process(expected_selected.pid) {
            crate::process_identity::ProcessObservation::Missing => {}
            crate::process_identity::ProcessObservation::Observed(_) => {
                return Err("runtime host selected process remains live".to_string())
            }
            crate::process_identity::ProcessObservation::Failed { reason } => {
                return Err(format!(
                    "runtime_host_ingress_selected_process_observation_failed: {reason}"
                ))
            }
        }
        match crate::process_identity::observe_process(replacement.pid) {
            crate::process_identity::ProcessObservation::Observed(observed)
                if observed.start_token.as_deref() == Some(replacement_start_token) => {}
            crate::process_identity::ProcessObservation::Observed(_) => {
                return Err("runtime host replacement process identity changed".to_string())
            }
            crate::process_identity::ProcessObservation::Missing => {
                return Err("runtime host replacement process is absent".to_string())
            }
            crate::process_identity::ProcessObservation::Failed { reason } => {
                return Err(format!(
                    "runtime_host_ingress_replacement_process_observation_failed: {reason}"
                ))
            }
        }
        registry.selected_backend = replacement;
        registry.boot_epoch = crate::process_identity::current_boot_epoch();
        registry.selected_transaction_id = None;
        registry.fallback_backend = None;
        registry.revision = registry.revision.saturating_add(1);
        write_registry_atomic(&self.path, &registry)?;
        Ok(registry)
    }

    fn mutate(
        &self,
        expected_revision: u64,
        mutator: impl FnOnce(&mut RuntimeHostIngressRegistry) -> Result<(), String>,
    ) -> Result<RuntimeHostIngressRegistry, String> {
        let _lock = acquire_lock(&self.path)?;
        let mut registry = load_registry(&self.path)?;
        require_revision(&registry, expected_revision)?;
        mutator(&mut registry)?;
        write_registry_atomic(&self.path, &registry)?;
        Ok(registry)
    }
}

pub(crate) fn selected_socket_dir() -> Option<PathBuf> {
    let repository =
        RuntimeHostIngressRepository::new(RuntimeHostIngressRepository::default_path());
    repository.load().ok().and_then(|registry| {
        (registry.boot_epoch_status() == crate::process_identity::BootEpochStatus::Current
            && registry.selected_backend().topology == RuntimeHostTopology::SingleHost)
            .then(|| registry.selected_backend().socket_dir.clone())
    })
}

fn require_revision(
    registry: &RuntimeHostIngressRegistry,
    expected_revision: u64,
) -> Result<(), String> {
    if registry.revision != expected_revision {
        return Err(format!(
            "runtime host ingress revision changed: expected {expected_revision}, current {}",
            registry.revision
        ));
    }
    Ok(())
}

fn load_registry(path: &Path) -> Result<RuntimeHostIngressRegistry, String> {
    let body = fs::read(path).map_err(|error| {
        format!(
            "Unable to read runtime host ingress state {}: {error}",
            path.display()
        )
    })?;
    let registry: RuntimeHostIngressRegistry = serde_json::from_slice(&body).map_err(|error| {
        format!(
            "Unable to parse runtime host ingress state {}: {error}",
            path.display()
        )
    })?;
    if registry.schema_version != RUNTIME_HOST_INGRESS_SCHEMA_VERSION {
        return Err(format!(
            "Unsupported runtime host ingress schema: {}",
            registry.schema_version
        ));
    }
    registry.selected_backend.validate()?;
    if let Some(candidate) = registry.candidate_backend.as_ref() {
        candidate.validate()?;
    }
    if let Some(fallback) = registry.fallback_backend.as_ref() {
        fallback.validate()?;
    }
    Ok(registry)
}

fn write_registry_atomic(path: &Path, registry: &RuntimeHostIngressRegistry) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "runtime host ingress state path has no parent".to_string())?;
    fs::create_dir_all(parent).map_err(|error| {
        format!(
            "Unable to create runtime host ingress directory {}: {error}",
            parent.display()
        )
    })?;
    let staged = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
    let body = serde_json::to_vec_pretty(registry)
        .map_err(|error| format!("Unable to serialize runtime host ingress state: {error}"))?;
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)
            .map_err(|error| format!("Unable to stage runtime host ingress state: {error}"))?;
        file.write_all(&body)
            .and_then(|_| file.sync_all())
            .map_err(|error| format!("Unable to persist runtime host ingress state: {error}"))?;
        set_private_file(&staged)?;
        fs::rename(&staged, path)
            .map_err(|error| format!("Unable to commit runtime host ingress state: {error}"))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

fn acquire_lock(state_path: &Path) -> Result<File, String> {
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "Unable to create runtime host ingress directory {}: {error}",
                parent.display()
            )
        })?;
    }
    let lock_path = state_path.with_extension("json.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| format!("Unable to open runtime host ingress lock: {error}"))?;
    lock_until(lock, Instant::now() + Duration::from_secs(2))
}

fn lock_until(lock: File, deadline: Instant) -> Result<File, String> {
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err("runtime_host_ingress_lock_timeout".to_string());
            }
            Err(std::fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(2)),
            Err(error) => {
                return Err(format!(
                    "Unable to lock runtime host ingress state: {error}"
                ))
            }
        }
    }
}

#[cfg(unix)]
fn set_private_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|error| format!("Unable to protect runtime host ingress state: {error}"))
}

#[cfg(not(unix))]
fn set_private_file(_path: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend(root: &Path, generation: &str, pid: u32) -> RuntimeHostBackend {
        RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: generation.to_string(),
            socket_dir: root.join(generation),
            binary_sha256: format!("sha-{generation}"),
            host_id: format!("host-{generation}"),
            pid,
            socket_identity: format!("socket-{generation}"),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn prior_boot_cold_replacement_does_not_publish_a_live_fallback() {
        let root = std::env::temp_dir().join(format!("ab-prior-ingress-{}", uuid::Uuid::new_v4()));
        let path = root.join("ingress.json");
        let repository = RuntimeHostIngressRepository::new(&path);
        let old = backend(&root, "old", std::process::id());
        let mut prior = repository.initialize(old).unwrap();
        prior.boot_epoch = Some("fixture:prior-boot".to_string());
        write_registry_atomic(&path, &prior).unwrap();
        let candidate = backend(&root, "candidate", 42);

        let selected = repository
            .commit_cold_replacement(&prior, "upgrade-fixture", candidate.clone())
            .unwrap();

        assert_eq!(selected.selected_backend(), &candidate);
        assert_eq!(
            selected.boot_epoch_status(),
            crate::process_identity::BootEpochStatus::Current
        );
        assert!(selected.fallback_backend().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    fn legacy_backend(root: &Path) -> RuntimeHostBackend {
        RuntimeHostBackend {
            topology: RuntimeHostTopology::LegacyPerSession,
            generation_id: "legacy".to_string(),
            socket_dir: root.join("legacy-sockets"),
            binary_sha256: "b".repeat(64),
            host_id: "legacy-runtime-set:census".to_string(),
            pid: 0,
            socket_identity: "legacy-per-session-endpoints".to_string(),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ordinary_ingress_publisher_never_overwrites_or_follows_a_destination() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

        let root =
            std::env::temp_dir().join(format!("ab-ordinary-ingress-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let root = root.canonicalize().unwrap();
        let path = root.join("selected.json");
        let repository = RuntimeHostIngressRepository::new(&path);
        let approved = backend(&root, "ordinary-socket", 101);
        let boot = crate::process_identity::current_boot_epoch().unwrap();
        let deadline = || Instant::now() + Duration::from_secs(2);

        assert!(repository
            .publish_ordinary_first(
                approved.clone(),
                &boot,
                Instant::now(),
                || Ok(()),
                || Ok(())
            )
            .is_err());
        assert!(!path.exists());
        assert!(repository
            .publish_ordinary_first(
                approved.clone(),
                &boot,
                deadline(),
                || Err("fixture_owner_changed".into()),
                || Ok(())
            )
            .is_err());
        assert!(!path.exists());
        let record = repository
            .publish_ordinary_first(
                approved.clone(),
                &boot,
                deadline(),
                || {
                    use std::os::fd::AsRawFd;
                    let probe = File::open(root.join("selected.json.lock"))
                        .map_err(|error| error.to_string())?;
                    if unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0
                    {
                        return Err("fixture_readiness_ran_under_ingress_lock".into());
                    }
                    Ok(())
                },
                || {
                    use std::os::fd::AsRawFd;
                    let probe = File::open(root.join("selected.json.lock"))
                        .map_err(|error| error.to_string())?;
                    if unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0
                    {
                        return Err("fixture_commit_ran_without_ingress_lock".into());
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(record.selected_backend(), &approved);
        let body = fs::read(&path).unwrap();
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.nlink(), 1);
        let startup_gate = |boot| {
            repository.ensure_ordinary_slot_absent(
                boot,
                &approved.socket_dir,
                &approved.generation_id,
                &approved.binary_sha256,
            )
        };
        assert_eq!(
            startup_gate(&boot),
            Err("ordinary_ingress_existing_uncertain")
        );
        assert_eq!(
            startup_gate("linux:different"),
            Err("ordinary_ingress_existing_stale")
        );
        let foreign = backend(&root, "foreign-socket", 202);
        assert_eq!(
            repository
                .publish_ordinary_first(foreign, &boot, deadline(), || Ok(()), || Ok(()))
                .unwrap_err(),
            "ordinary_ingress_existing_foreign"
        );
        assert_eq!(
            repository
                .publish_ordinary_first(approved.clone(), &boot, deadline(), || Ok(()), || Ok(()))
                .unwrap_err(),
            "ordinary_ingress_existing_exact_held"
        );
        assert_eq!(fs::read(&path).unwrap(), body);

        let alias = root.join("alias.json");
        symlink(&path, &alias).unwrap();
        let alias_repo = RuntimeHostIngressRepository::new(&alias);
        assert!(alias_repo
            .publish_ordinary_first(approved, &boot, deadline(), || Ok(()), || Ok(()))
            .is_err());
        assert!(fs::symlink_metadata(&alias).unwrap().is_symlink());
        assert_eq!(fs::read(&path).unwrap(), body);
        let raced = root.join("raced.json");
        let race_repo = RuntimeHostIngressRepository::new(&raced);
        let ready = backend(&root, "ordinary-socket", 101);
        assert_eq!(
            race_repo
                .publish_ordinary_first(
                    ready,
                    &boot,
                    deadline(),
                    || Ok(()),
                    || {
                        use std::io::Write;
                        use std::os::unix::fs::OpenOptionsExt;
                        OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&raced)
                            .unwrap()
                            .write_all(&body)
                            .unwrap();
                        Ok(())
                    }
                )
                .unwrap_err(),
            "ordinary_ingress_existing_exact_held"
        );
        assert_eq!(fs::read(&raced).unwrap(), body);
        fs::remove_file(&raced).unwrap();
        fs::remove_file(&alias).unwrap();
        fs::remove_file(&path).unwrap();
        for name in ["selected.json.lock", "alias.json.lock", "raced.json.lock"] {
            let lock = root.join(name);
            if lock.exists() {
                fs::remove_file(lock).unwrap();
            }
        }
        fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn ordinary_first_publication_requires_exact_single_host_and_boot() {
        let expected = backend(
            Path::new("/run/user/1000/ordinary-fixture"),
            "selected",
            101,
        );
        let mut registry = RuntimeHostIngressRegistry::new(expected.clone()).unwrap();
        registry.boot_epoch = Some("linux:fixture-boot".to_string());

        assert!(registry
            .verify_ordinary_first_publication(&expected, "linux:fixture-boot")
            .is_ok());
        assert!(registry
            .verify_ordinary_first_publication(&expected, "linux:other-boot")
            .is_err());

        let mut wrong_namespace = expected.clone();
        wrong_namespace.socket_dir = PathBuf::from("/run/user/1000/dashboard-fixture");
        assert!(registry
            .verify_ordinary_first_publication(&wrong_namespace, "linux:fixture-boot")
            .is_err());

        let mut replacement = expected.clone();
        replacement.pid += 1;
        assert!(registry
            .verify_ordinary_first_publication(&replacement, "linux:fixture-boot")
            .is_err());

        let mut wrong_socket = expected.clone();
        wrong_socket.socket_identity = "replaced-socket".to_string();
        assert!(registry
            .verify_ordinary_first_publication(&wrong_socket, "linux:fixture-boot")
            .is_err());
    }

    #[test]
    fn ordinary_first_publication_excludes_upgrade_and_legacy_records() {
        let root = Path::new("/run/user/1000/ordinary-fixture");
        let expected = backend(root, "selected", 101);
        let mut registry = RuntimeHostIngressRegistry::new(expected.clone()).unwrap();
        registry.boot_epoch = Some("linux:fixture-boot".to_string());
        registry.candidate_backend = Some(backend(root, "candidate", 202));
        assert!(registry
            .verify_ordinary_first_publication(&expected, "linux:fixture-boot")
            .is_err());
        registry.candidate_backend = None;
        registry.revision = 2;
        assert!(registry
            .verify_ordinary_first_publication(&expected, "linux:fixture-boot")
            .is_err());

        let legacy = legacy_backend(root);
        let mut legacy_registry = RuntimeHostIngressRegistry::new(legacy.clone()).unwrap();
        legacy_registry.boot_epoch = Some("linux:fixture-boot".to_string());
        assert!(legacy_registry
            .verify_ordinary_first_publication(&legacy, "linux:fixture-boot")
            .is_err());
    }

    #[test]
    fn candidate_commit_and_rollback_are_transaction_and_revision_fenced() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-{}",
            uuid::Uuid::new_v4()
        ));
        let path = root.join("ingress.json");
        let repository = RuntimeHostIngressRepository::new(&path);
        let old = backend(&root, "old", 101);
        let candidate = backend(&root, "candidate", 202);

        let initial = repository.initialize(old.clone()).unwrap();
        let staged = repository
            .stage_candidate(initial.revision, "tx-1", candidate.clone())
            .unwrap();
        assert_eq!(staged.selected_backend(), &old);
        assert_eq!(staged.candidate_backend(), Some(&candidate));
        assert!(repository
            .commit_candidate(initial.revision, "tx-1", "candidate")
            .unwrap_err()
            .contains("revision changed"));
        assert!(repository
            .commit_candidate(staged.revision, "tx-2", "candidate")
            .unwrap_err()
            .contains("transaction changed"));

        let committed = repository
            .commit_candidate(staged.revision, "tx-1", "candidate")
            .unwrap();
        assert_eq!(committed.selected_backend(), &candidate);
        assert_eq!(committed.fallback_backend(), Some(&old));

        let rolled_back = repository
            .rollback(committed.revision, "tx-1", "candidate")
            .unwrap();
        assert_eq!(rolled_back.selected_backend(), &old);
        assert_eq!(rolled_back.fallback_backend(), Some(&candidate));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn stale_committed_transaction_cannot_roll_back_a_newer_same_generation_commit() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-stale-rollback-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let old = backend(&root, "old", 101);
        let candidate = backend(&root, "candidate", 202);

        let initial = repository.initialize(old.clone()).unwrap();
        let first_staged = repository
            .stage_candidate(initial.revision, "tx-1", candidate.clone())
            .unwrap();
        let first_committed = repository
            .commit_candidate(first_staged.revision, "tx-1", "candidate")
            .unwrap();
        let first_rolled_back = repository
            .rollback(first_committed.revision, "tx-1", "candidate")
            .unwrap();

        let second_staged = repository
            .stage_candidate(first_rolled_back.revision, "tx-2", candidate.clone())
            .unwrap();
        let second_committed = repository
            .commit_candidate(second_staged.revision, "tx-2", "candidate")
            .unwrap();
        let error = repository
            .rollback(second_committed.revision, "tx-1", "candidate")
            .unwrap_err();

        assert!(error.contains("transaction changed before rollback"));
        let current = repository.load().unwrap();
        assert_eq!(current.selected_backend(), &candidate);
        assert_eq!(current.fallback_backend(), Some(&old));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dead_selected_backend_can_restore_the_exact_fallback_before_restaging() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-dead-selected-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let old = backend(&root, "old", 101);
        let candidate = backend(&root, "candidate", 202);

        let initial = repository.initialize(old.clone()).unwrap();
        let staged = repository
            .stage_candidate(initial.revision, "tx-1", candidate.clone())
            .unwrap();
        let committed = repository
            .commit_candidate(staged.revision, "tx-1", "candidate")
            .unwrap();
        let recovered = repository
            .recover_dead_selected_backend(committed.revision, "candidate", 202, "old")
            .unwrap();

        assert_eq!(recovered.selected_backend(), &old);
        assert_eq!(recovered.fallback_backend(), Some(&candidate));
        let restaged = repository
            .stage_candidate(recovered.revision, "tx-2", candidate.clone())
            .unwrap();
        assert_eq!(restaged.selected_backend(), &old);
        assert_eq!(restaged.candidate_backend(), Some(&candidate));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn selected_backend_identity_refresh_is_revision_and_scope_fenced() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-refresh-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let selected = backend(&root, "old", 101);
        let initial = repository.initialize(selected.clone()).unwrap();
        let mut replacement = selected.clone();
        replacement.pid = 303;
        replacement.host_id = "host-old-restarted".to_string();
        replacement.socket_identity = "socket-old-restarted".to_string();

        let refreshed = repository
            .refresh_selected_backend_identity(initial.revision, &selected, replacement.clone())
            .unwrap();
        assert_eq!(refreshed.selected_backend(), &replacement);
        assert_eq!(refreshed.revision, initial.revision + 1);

        let mut wrong_scope = replacement.clone();
        wrong_scope.generation_id = "other-generation".to_string();
        assert!(repository
            .refresh_selected_backend_identity(refreshed.revision, &replacement, wrong_scope,)
            .unwrap_err()
            .contains("changed selected scope"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn dead_selected_backend_can_adopt_current_same_generation_host_on_a_new_socket() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-supervisor-restart-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let selected = backend(&root, "selected", u32::MAX);
        let initial = repository.initialize(selected.clone()).unwrap();
        let replacement_socket_dir = root.join("replacement");
        let replacement_host_id = "host-selected-restarted".to_string();
        let replacement_socket_identity = "socket-selected-restarted".to_string();

        let adopted = repository
            .adopt_current_process_replacement(
                replacement_socket_dir.clone(),
                selected.binary_sha256.clone(),
                replacement_host_id.clone(),
                replacement_socket_identity.clone(),
            )
            .unwrap();

        let replacement = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: selected.generation_id.clone(),
            socket_dir: replacement_socket_dir,
            binary_sha256: selected.binary_sha256.clone(),
            host_id: replacement_host_id,
            pid: std::process::id(),
            socket_identity: replacement_socket_identity,
        };

        assert_eq!(
            adopted.as_ref().map(|registry| registry.revision),
            Some(initial.revision + 1)
        );
        assert_eq!(
            adopted
                .as_ref()
                .map(RuntimeHostIngressRegistry::selected_backend),
            Some(&replacement)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prior_boot_selected_backend_adopts_current_same_generation_supervised_host() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-prior-boot-supervisor-restart-{}",
            uuid::Uuid::new_v4()
        ));
        let state_path = root.join("ingress.json");
        let repository = RuntimeHostIngressRepository::new(&state_path);
        let env_guard =
            crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE"]);
        env_guard.set(
            "AGENT_BROWSER_RUNTIME_HOST_INGRESS_STATE",
            state_path.to_str().unwrap(),
        );
        // Numeric PIDs can be reused across boots. The prior epoch, rather than
        // the number alone, proves this retained owner has no current authority.
        let selected = backend(&root, "selected", std::process::id());
        let mut initial = repository.initialize(selected.clone()).unwrap();
        initial.boot_epoch = Some("boot:synthetic-previous".to_string());
        write_registry_atomic(&state_path, &initial).unwrap();
        let replacement_socket_dir = root.join("replacement");

        let adopted = repository
            .adopt_current_process_replacement(
                replacement_socket_dir.clone(),
                selected.binary_sha256.clone(),
                "host-selected-restarted".to_string(),
                "socket-selected-restarted".to_string(),
            )
            .unwrap()
            .expect("a prior-boot owner cannot still hold current process authority");

        assert_eq!(
            adopted.boot_epoch_status(),
            crate::process_identity::BootEpochStatus::Current
        );
        assert_eq!(adopted.selected_backend().pid, std::process::id());
        assert_eq!(
            adopted.selected_backend().generation_id,
            selected.generation_id
        );
        assert_eq!(
            adopted.selected_backend().socket_dir,
            replacement_socket_dir
        );
        assert_eq!(selected_socket_dir(), Some(replacement_socket_dir));
        assert!(adopted.fallback_backend().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supervised_replacement_adoption_rejects_missing_boot_epoch() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-missing-boot-supervisor-restart-{}",
            uuid::Uuid::new_v4()
        ));
        let state_path = root.join("ingress.json");
        let repository = RuntimeHostIngressRepository::new(&state_path);
        let selected = backend(&root, "selected", u32::MAX);
        let mut initial = repository.initialize(selected.clone()).unwrap();
        initial.boot_epoch = None;
        write_registry_atomic(&state_path, &initial).unwrap();

        let error = repository
            .adopt_current_process_replacement(
                root.join("replacement"),
                selected.binary_sha256,
                "host-selected-restarted".to_string(),
                "socket-selected-restarted".to_string(),
            )
            .unwrap_err();

        assert_eq!(
            error,
            "runtime_host_boot_epoch_missing:rediscover_current_evidence"
        );
        assert_eq!(repository.load().unwrap(), initial);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn current_selected_process_does_not_readopt_itself() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-current-host-noop-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let selected = backend(&root, "selected", std::process::id());
        let initial = repository.initialize(selected.clone()).unwrap();

        let adopted = repository
            .adopt_current_process_replacement(
                root.join("replacement"),
                selected.binary_sha256,
                "host-selected-restarted".to_string(),
                "socket-selected-restarted".to_string(),
            )
            .unwrap();

        assert!(adopted.is_none());
        assert_eq!(repository.load().unwrap(), initial);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn supervised_replacement_adoption_preserves_live_and_transaction_fences() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-supervisor-fences-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let selected = backend(&root, "selected", u32::MAX);
        let initial = repository.initialize(selected.clone()).unwrap();

        let mismatch = repository
            .adopt_current_process_replacement(
                root.join("replacement"),
                "different-binary".to_string(),
                "host-replacement".to_string(),
                "socket-replacement".to_string(),
            )
            .unwrap();
        assert!(mismatch.is_none());
        assert_eq!(repository.load().unwrap(), initial);

        let staged = repository
            .stage_candidate(
                initial.revision,
                "tx-active",
                backend(&root, "candidate", 202),
            )
            .unwrap();
        let transaction_blocked = repository
            .adopt_current_process_replacement(
                root.join("replacement"),
                selected.binary_sha256,
                "host-replacement".to_string(),
                "socket-replacement".to_string(),
            )
            .unwrap();
        assert!(transaction_blocked.is_none());
        assert_eq!(repository.load().unwrap(), staged);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn installer_can_cas_adopt_an_exact_observed_same_generation_replacement() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-installer-adoption-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let selected = backend(&root, "selected", u32::MAX);
        let initial = repository.initialize(selected.clone()).unwrap();
        let identity = crate::process_identity::capture_process_identity(
            std::process::id(),
            std::env::current_exe().ok().as_deref(),
            None,
        )
        .unwrap();
        let replacement = RuntimeHostBackend {
            topology: RuntimeHostTopology::SingleHost,
            generation_id: selected.generation_id.clone(),
            socket_dir: root.join("replacement"),
            binary_sha256: selected.binary_sha256.clone(),
            host_id: "host-selected-restarted".to_string(),
            pid: identity.pid,
            socket_identity: "socket-selected-restarted".to_string(),
        };

        let adopted = repository
            .adopt_observed_process_replacement(
                initial.revision,
                &selected,
                replacement.clone(),
                &identity.start_token,
            )
            .unwrap();

        assert_eq!(adopted.selected_backend(), &replacement);
        assert_eq!(adopted.revision, initial.revision + 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn failed_staged_candidate_rollback_never_changes_selected_backend() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-stage-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let old = backend(&root, "old", 101);
        let initial = repository.initialize(old.clone()).unwrap();
        let staged = repository
            .stage_candidate(initial.revision, "tx-1", backend(&root, "candidate", 202))
            .unwrap();
        let rolled_back = repository
            .rollback(staged.revision, "tx-1", "candidate")
            .unwrap();
        assert_eq!(rolled_back.selected_backend(), &old);
        assert!(rolled_back.candidate_backend().is_none());
        assert!(rolled_back.fallback_backend().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn first_single_host_upgrade_can_commit_and_rollback_to_legacy_routing() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-legacy-{}",
            uuid::Uuid::new_v4()
        ));
        let repository = RuntimeHostIngressRepository::new(root.join("ingress.json"));
        let legacy = legacy_backend(&root);
        let candidate = backend(&root, "candidate", 202);
        let initial = repository.initialize(legacy.clone()).unwrap();
        let staged = repository
            .stage_candidate(initial.revision, "tx-legacy", candidate.clone())
            .unwrap();
        let committed = repository
            .commit_candidate(staged.revision, "tx-legacy", "candidate")
            .unwrap();
        assert_eq!(committed.selected_backend(), &candidate);
        assert_eq!(committed.fallback_backend(), Some(&legacy));
        let rolled_back = repository
            .rollback(committed.revision, "tx-legacy", "candidate")
            .unwrap();
        assert_eq!(rolled_back.selected_backend(), &legacy);
        assert_eq!(
            rolled_back.selected_backend().topology,
            RuntimeHostTopology::LegacyPerSession
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn prior_boot_pid_and_socket_are_not_selected_until_exact_identity_refresh() {
        let root = std::env::temp_dir().join(format!(
            "agent-browser-runtime-host-ingress-prior-boot-{}",
            uuid::Uuid::new_v4()
        ));
        let selected = backend(&root, "stable-generation", 41001);
        let mut registry = RuntimeHostIngressRegistry::new(selected.clone()).unwrap();
        registry.boot_epoch = Some("boot:synthetic-previous".to_string());

        let error = registry
            .stage_candidate("tx-prior", backend(&root, "candidate", 41002))
            .unwrap_err();
        assert_eq!(
            error,
            "runtime_host_boot_epoch_prior:rediscover_current_evidence"
        );
        assert_eq!(registry.selected_backend(), &selected);
        assert!(registry.candidate_backend().is_none());

        let mut replacement = selected.clone();
        replacement.pid = 42001;
        replacement.host_id = "host-stable-generation-rediscovered".to_string();
        replacement.socket_identity = "socket-stable-generation-rediscovered".to_string();
        registry
            .refresh_selected_backend_identity(&selected, replacement.clone())
            .unwrap();
        assert_eq!(
            registry.boot_epoch_status(),
            crate::process_identity::BootEpochStatus::Current
        );
        assert_eq!(registry.selected_backend(), &replacement);
    }
}
