//! Private nonsecret epoch bookkeeping. A record is a restriction, never a grant.
use super::guard_effect;
use super::PrivateEpochHold;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{Read, Write},
    path::PathBuf,
};

const HELD: &str = "private_epoch_held";
const MAX_RECORD: u64 = 4096;
const MAX_EPOCHS: usize = 128;
const SCHEMA: &str = "agent-browser.private-epoch.v1";

#[derive(Clone)]
pub(crate) struct ResourceIdentity {
    profile: String,
    instance: String,
    generation: String,
}

impl ResourceIdentity {
    pub(super) fn captured(
        profile: String,
        instance: String,
        generation: String,
    ) -> Result<Self, String> {
        if ![&profile, &instance, &generation].iter().all(|v| digest(v)) {
            return Err(HELD.into());
        }
        Ok(Self {
            profile,
            instance,
            generation,
        })
    }
    #[cfg(test)]
    pub(super) fn public_fixture(profile: char, instance: char, generation: char) -> Self {
        Self::captured(
            profile.to_string().repeat(64),
            instance.to_string().repeat(64),
            generation.to_string().repeat(64),
        )
        .unwrap()
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    Reserved,
    PasswordIntent,
    PasswordAcknowledged,
    FactorIntent,
    FactorAcknowledged,
    PartialUnknown,
    RefusedBeforeInput,
    KnownSafeTerminal,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Record {
    schema: String,
    profile: String,
    instance: String,
    generation: String,
    original: String,
    phase: Phase,
    terminal_evidence: Option<String>,
}

fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) struct Journal {
    root: PathBuf,
    identity: Option<ResourceIdentity>,
    profile: String,
    #[cfg(target_os = "linux")]
    namespace: Option<(u64, u64)>,
}

/// Owned cross-process activity lock. Closing it changes no durable epoch.
pub(super) struct ScopeLease {
    directory: File,
    _lock: File,
}

pub(super) struct Epoch {
    lease: ScopeLease,
    record: Record,
    poisoned: bool,
}

impl Journal {
    /// Pure constructor. Actual owner methods below perform explicit store IO.
    pub(super) fn new(root: PathBuf, identity: ResourceIdentity) -> Self {
        Self {
            root,
            profile: identity.profile.clone(),
            identity: Some(identity),
            #[cfg(target_os = "linux")]
            namespace: None,
        }
    }

    pub(super) fn profile_only(root: PathBuf, profile: String) -> Result<Self, PrivateEpochHold> {
        if !digest(&profile) {
            return Err(PrivateEpochHold::ProfileKey);
        }
        Ok(Self {
            root,
            identity: None,
            #[cfg(target_os = "linux")]
            namespace: None,
            profile,
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn profile_in_namespace(
        root: PathBuf,
        profile: String,
        namespace: (u64, u64),
    ) -> Result<Self, PrivateEpochHold> {
        let mut journal = Self::profile_only(root, profile)?;
        journal.namespace = Some(namespace);
        Ok(journal)
    }

    pub(super) fn ordinary(&self) -> Result<ScopeLease, PrivateEpochHold> {
        let lease = self.lock(false)?;
        if has_active_epoch(&read_records(&lease.directory)?) {
            return Err(PrivateEpochHold::RecordActive);
        }
        Ok(lease)
    }

    pub(super) fn projection(&self) -> Result<ScopeLease, PrivateEpochHold> {
        let lease = self.lock(false)?;
        if !read_records(&lease.directory)?.is_empty() {
            return Err(PrivateEpochHold::RecordActive);
        }
        Ok(lease)
    }

    // Writer mechanics are qualified with public fixtures in this slice. Only
    // the later original private carrier may call them after actual admission.
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "original private carrier is not yet bound")
    )]
    pub(super) fn reserve(&self, original: &str) -> Result<Epoch, String> {
        if !digest(original) {
            return Err(HELD.into());
        }
        let identity = self.identity.as_ref().ok_or(HELD)?;
        let _registry = registry_lock(&self.root, true).map_err(|_| HELD)?;
        let lease = self.lock(true).map_err(|_| HELD)?;
        let records = read_records(&lease.directory).map_err(|_| HELD)?;
        if records.len() >= MAX_EPOCHS
            || records.iter().any(|r| {
                r.original == original
                    || !matches!(
                        r.phase,
                        Phase::KnownSafeTerminal | Phase::RefusedBeforeInput
                    )
            })
        {
            return Err(HELD.into());
        }
        let record = Record {
            schema: SCHEMA.into(),
            profile: identity.profile.clone(),
            instance: identity.instance.clone(),
            generation: identity.generation.clone(),
            original: original.into(),
            phase: Phase::Reserved,
            terminal_evidence: None,
        };
        let bytes = serde_json::to_vec(&record).map_err(|_| HELD)?;
        let mut file = open_record(&lease.directory, &format!("{original}.epoch"), true)?;
        // Failure leaves the consumed entry in place; no deletion or replay.
        guard_effect(|| file.write_all(&bytes)).map_err(|_| HELD)?;
        guard_effect(|| file.sync_all()).map_err(|_| HELD)?;
        guard_effect(|| lease.directory.sync_all()).map_err(|_| HELD)?;
        Ok(Epoch {
            lease,
            record,
            poisoned: false,
        })
    }

    #[cfg(target_os = "linux")]
    fn lock(&self, exclusive: bool) -> Result<ScopeLease, PrivateEpochHold> {
        use std::os::fd::AsRawFd;
        if !self.root.is_absolute() || !digest(&self.profile) {
            return Err(PrivateEpochHold::ScopeLock);
        }
        let root = open_root(&self.root, self.namespace.is_none())?;
        if let Some(expected) = self.namespace {
            if super::namespace_identity(&root)? != expected {
                return Err(PrivateEpochHold::LaunchFence);
            }
        }
        let name = std::ffi::CString::new(self.profile.as_str())
            .map_err(|_| PrivateEpochHold::ScopeLock)?;
        let created =
            guard_effect(|| unsafe { libc::mkdirat(root.as_raw_fd(), name.as_ptr(), 0o700) });
        if created != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return Err(PrivateEpochHold::ScopeLock);
        }
        let directory = open_directory_at(&root, &name).map_err(|_| PrivateEpochHold::ScopeLock)?;
        check_directory(&directory)?;
        if created == 0 {
            guard_effect(|| root.sync_all()).map_err(|_| PrivateEpochHold::ScopeLock)?;
        }
        let lock = open_lock(&directory).map_err(|_| PrivateEpochHold::ScopeLock)?;
        let mode = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        if guard_effect(|| unsafe { libc::flock(lock.as_raw_fd(), mode | libc::LOCK_NB) }) != 0 {
            return Err(PrivateEpochHold::ScopeLock);
        }
        let lease = ScopeLease {
            directory,
            _lock: lock,
        };
        validate_scope_records(&lease.directory, &self.profile)?;
        Ok(lease)
    }
    #[cfg(not(target_os = "linux"))]
    fn lock(&self, _exclusive: bool) -> Result<ScopeLease, PrivateEpochHold> {
        Err(PrivateEpochHold::ScopeLock)
    }
}

impl Epoch {
    /// Only trusted native effect/terminal collectors call this bookkeeping.
    /// Decoding a requested phase or evidence digest never supplies its proof.
    #[cfg_attr(
        not(test),
        allow(
            dead_code,
            reason = "original private terminal collector is not yet bound"
        )
    )]
    pub(super) fn transition(&mut self, next: Phase, evidence: Option<&str>) -> Result<(), String> {
        if self.poisoned {
            return Err(HELD.into());
        }
        let allowed = matches!(
            (self.record.phase, next),
            (
                Phase::Reserved,
                Phase::PasswordIntent | Phase::RefusedBeforeInput
            ) | (Phase::PasswordIntent, Phase::PasswordAcknowledged)
                | (
                    Phase::PasswordAcknowledged,
                    Phase::FactorIntent | Phase::KnownSafeTerminal
                )
                | (Phase::FactorIntent, Phase::FactorAcknowledged)
                | (Phase::FactorAcknowledged, Phase::KnownSafeTerminal)
        );
        let unknown = next == Phase::PartialUnknown
            && !matches!(
                self.record.phase,
                Phase::KnownSafeTerminal | Phase::RefusedBeforeInput | Phase::PartialUnknown
            );
        if (!allowed && !unknown)
            || (next == Phase::KnownSafeTerminal) != evidence.is_some()
            || evidence.is_some_and(|v| !digest(v))
        {
            return Err(HELD.into());
        }
        // A partial/orphan transition anywhere in this scope is HOLD, not a
        // reason to keep writing around it. Failed store observations/writes
        // poison this live writer even if an artifact later disappears.
        let result = read_records(&self.lease.directory)
            .map_err(|_| HELD.to_owned())
            .and_then(|records| {
                if !records.iter().any(|record| record == &self.record) {
                    return Err(HELD.into());
                }
                let mut updated = self.record.clone();
                updated.phase = next;
                updated.terminal_evidence = evidence.map(str::to_owned);
                replace_record(&self.lease, &updated)?;
                Ok(updated)
            });
        let updated = match result {
            Ok(updated) => updated,
            Err(error) => {
                self.poisoned = true;
                return Err(error);
            }
        };
        self.record = updated;
        Ok(())
    }
}

fn valid_record(record: &Record) -> bool {
    record.schema == SCHEMA
        && [
            &record.profile,
            &record.instance,
            &record.generation,
            &record.original,
        ]
        .iter()
        .all(|v| digest(v))
        && (record.phase == Phase::KnownSafeTerminal) == record.terminal_evidence.is_some()
        && record.terminal_evidence.as_deref().is_none_or(digest)
}

fn read_named(directory: &File, name: &str) -> Result<Record, PrivateEpochHold> {
    let file = open_record(directory, name, false).map_err(|_| PrivateEpochHold::RecordRead)?;
    if file
        .metadata()
        .map_err(|_| PrivateEpochHold::RecordRead)?
        .len()
        > MAX_RECORD
    {
        return Err(PrivateEpochHold::RecordRead);
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PrivateEpochHold::RecordRead)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(PrivateEpochHold::RecordRead);
    }
    let record: Record =
        serde_json::from_slice(&bytes).map_err(|_| PrivateEpochHold::RecordRead)?;
    if !valid_record(&record) || name != format!("{}.epoch", record.original) {
        return Err(PrivateEpochHold::RecordRead);
    }
    Ok(record)
}

#[cfg(target_os = "linux")]
pub(super) fn directory_names(anchor: &File) -> Result<Vec<String>, String> {
    use std::os::fd::AsRawFd;
    struct Directory(*mut libc::DIR);
    impl Drop for Directory {
        fn drop(&mut self) {
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    // A duplicate descriptor shares its directory offset: a second scan could
    // otherwise miss the durable record. Open a new description anchored here.
    let current = std::ffi::CString::new(".").map_err(|_| HELD)?;
    let fd = unsafe {
        libc::openat(
            anchor.as_raw_fd(),
            current.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(HELD.into());
    }
    let raw = unsafe { libc::fdopendir(fd) };
    if raw.is_null() {
        unsafe {
            libc::close(fd);
        }
        return Err(HELD.into());
    }
    let directory = Directory(raw);
    let mut names = Vec::new();
    loop {
        // errno distinguishes a complete scan from an IO failure.
        #[cfg(target_os = "linux")]
        unsafe {
            *libc::__errno_location() = 0;
        }
        let entry = unsafe { libc::readdir(directory.0) };
        if entry.is_null() {
            #[cfg(target_os = "linux")]
            if std::io::Error::last_os_error().raw_os_error().unwrap_or(0) != 0 {
                return Err(HELD.into());
            }
            break;
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }
            .to_str()
            .map_err(|_| HELD)?;
        if names.len() >= MAX_EPOCHS + 3 {
            return Err(HELD.into());
        }
        names.push(name.to_owned());
    }
    Ok(names)
}

#[cfg(target_os = "linux")]
fn read_records(directory: &File) -> Result<Vec<Record>, PrivateEpochHold> {
    let mut records = Vec::new();
    for name in directory_names(directory).map_err(|_| PrivateEpochHold::RecordRead)? {
        if matches!(name.as_str(), "." | ".." | ".scope.lock") {
            continue;
        }
        if records.len() >= MAX_EPOCHS || name.strip_suffix(".epoch").is_none_or(|v| !digest(v)) {
            return Err(PrivateEpochHold::RecordRead);
        }
        records.push(read_named(directory, &name)?);
    }
    Ok(records)
}

#[cfg(not(target_os = "linux"))]
fn read_records(_directory: &File) -> Result<Vec<Record>, PrivateEpochHold> {
    Err(PrivateEpochHold::RecordRead)
}

#[cfg(test)]
thread_local! {
    pub(super) static ACTIVE_RECORD_PREDICATE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn has_active_epoch(records: &[Record]) -> bool {
    #[cfg(test)]
    ACTIVE_RECORD_PREDICATE_CALLS.with(|calls| calls.set(calls.get() + 1));
    records.iter().any(|record| {
        !matches!(
            record.phase,
            Phase::KnownSafeTerminal | Phase::RefusedBeforeInput
        )
    })
}

fn validate_scope_records(directory: &File, profile: &str) -> Result<(), PrivateEpochHold> {
    if read_records(directory)?
        .iter()
        .any(|record| record.profile != profile)
    {
        return Err(PrivateEpochHold::RecordRead);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn inspect_scope_records(
    directory: &File,
    profile: &str,
) -> Result<bool, PrivateEpochHold> {
    validate_scope_records(directory, profile)?;
    Ok(has_active_epoch(&read_records(directory)?))
}

#[cfg(target_os = "linux")]
pub(super) fn check_directory(file: &File) -> Result<(), PrivateEpochHold> {
    let m = file
        .metadata()
        .map_err(|_| PrivateEpochHold::NamespaceOwnerMode)?;
    if !directory_metadata_valid(&m, unsafe { libc::geteuid() }) {
        return Err(PrivateEpochHold::NamespaceOwnerMode);
    }
    Ok(())
}
#[cfg(target_os = "linux")]
pub(super) fn directory_metadata_valid(
    metadata: &std::fs::Metadata,
    expected_uid: libc::uid_t,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.is_dir() && metadata.uid() == expected_uid && metadata.mode() & 0o7777 == 0o700
}

#[cfg(target_os = "linux")]
fn check_file(file: &File) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().map_err(|_| HELD)?;
    if !file_metadata_valid(metadata.mode(), metadata.uid(), metadata.nlink() == 1) {
        return Err(HELD.into());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn file_metadata_valid(mode: libc::mode_t, uid: libc::uid_t, single_link: bool) -> bool {
    mode & libc::S_IFMT == libc::S_IFREG
        && single_link
        && uid == unsafe { libc::geteuid() }
        && mode & 0o7777 == 0o600
}

#[cfg(target_os = "linux")]
fn open_lock(directory: &File) -> Result<File, String> {
    open_at(directory, ".scope.lock", libc::O_RDWR | libc::O_CREAT)
}
#[cfg(target_os = "linux")]
fn open_at(directory: &File, name: &str, flags: i32) -> Result<File, String> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let name = std::ffi::CString::new(name).map_err(|_| HELD)?;
    let open = || unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600,
        )
    };
    let fd = if flags & libc::O_CREAT != 0 {
        guard_effect(open)
    } else {
        open()
    };
    if fd < 0 {
        return Err(HELD.into());
    }
    let file = unsafe { File::from_raw_fd(fd) };
    check_file(&file)?;
    Ok(file)
}
#[cfg(target_os = "linux")]
fn open_record(directory: &File, name: &str, create: bool) -> Result<File, String> {
    open_at(
        directory,
        name,
        if create {
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL
        } else {
            libc::O_RDONLY
        },
    )
}
#[cfg(not(target_os = "linux"))]
fn open_record(_directory: &File, _name: &str, _create: bool) -> Result<File, String> {
    Err(HELD.into())
}

#[cfg(target_os = "linux")]
fn replace_record(lease: &ScopeLease, record: &Record) -> Result<(), String> {
    use std::os::fd::AsRawFd;
    let name = format!(".stage-{}", uuid::Uuid::new_v4());
    let mut temp = open_record(&lease.directory, &name, true)?;
    let bytes = serde_json::to_vec(record).map_err(|_| HELD)?;
    guard_effect(|| temp.write_all(&bytes)).map_err(|_| HELD)?;
    guard_effect(|| temp.sync_all()).map_err(|_| HELD)?;
    let from = std::ffi::CString::new(name).map_err(|_| HELD)?;
    let to = std::ffi::CString::new(format!("{}.epoch", record.original)).map_err(|_| HELD)?;
    if guard_effect(|| unsafe {
        libc::renameat(
            lease.directory.as_raw_fd(),
            from.as_ptr(),
            lease.directory.as_raw_fd(),
            to.as_ptr(),
        )
    }) != 0
    {
        return Err(HELD.into());
    }
    guard_effect(|| lease.directory.sync_all()).map_err(|_| HELD)?;
    Ok(())
}
#[cfg(not(target_os = "linux"))]
fn replace_record(_lease: &ScopeLease, _record: &Record) -> Result<(), String> {
    Err(HELD.into())
}

/// An unqualified legacy endpoint must not borrow another resource's clearance.
/// Known profiled clients use their own scope, so other qualified profiles run.
pub(super) struct RegistryLease {
    _root: File,
    _lock: File,
    _profiles: Vec<ScopeLease>,
}

#[cfg(target_os = "linux")]
pub(super) fn open_namespace(path: &std::path::Path) -> Result<File, PrivateEpochHold> {
    open_root(path, true)
}

#[cfg(target_os = "linux")]
pub(super) fn valid_namespace_path(path: &std::path::Path) -> bool {
    use std::path::Component;
    path.is_absolute()
        && path != std::path::Path::new("/")
        && path
            .components()
            .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
}

#[cfg(target_os = "linux")]
pub(super) fn open_directory_at(directory: &File, name: &std::ffi::CStr) -> std::io::Result<File> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
fn open_root(path: &std::path::Path, create: bool) -> Result<File, PrivateEpochHold> {
    use std::{
        os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        },
        path::Component,
    };
    if !valid_namespace_path(path) {
        return Err(PrivateEpochHold::NamespaceTraverse);
    }
    let mut directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open("/")
        .map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
    let mut components = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .peekable();
    if components.peek().is_none() {
        return Err(PrivateEpochHold::NamespaceTraverse);
    }
    while let Some(component) = components.next() {
        let name = std::ffi::CString::new(component.as_bytes())
            .map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
        let next = open_directory_at(&directory, &name);
        let next = if create
            && next
                .as_ref()
                .is_err_and(|error| error.raw_os_error() == Some(libc::ENOENT))
        {
            #[cfg(test)]
            super::tests::before_namespace_mkdir(&name);
            // Capture errno inside the effect so nothing can clobber it.
            let created = match guard_effect(|| {
                if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o700) } == 0 {
                    Ok(())
                } else {
                    Err(std::io::Error::last_os_error())
                }
            }) {
                Ok(()) => true,
                // Lost a creation race: reopen and check it as if created here.
                Err(error) if error.raw_os_error() == Some(libc::EEXIST) => false,
                Err(_) => return Err(PrivateEpochHold::NamespaceTraverse),
            };
            let next = open_directory_at(&directory, &name)
                .map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
            check_directory(&next).map_err(|error| {
                if created {
                    error
                } else {
                    PrivateEpochHold::NamespaceTraverse
                }
            })?;
            // Sync the component and its entry in the already-anchored parent,
            // including when another caller won the mkdir race.
            guard_effect(|| next.sync_all()).map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
            guard_effect(|| directory.sync_all())
                .map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
            next
        } else {
            let next = next.map_err(|_| PrivateEpochHold::NamespaceTraverse)?;
            if components.peek().is_none() {
                check_directory(&next)?;
            }
            next
        };
        directory = next;
    }
    Ok(directory)
}

#[cfg(target_os = "linux")]
fn registry_lock(
    path: &std::path::Path,
    exclusive: bool,
) -> Result<RegistryLease, PrivateEpochHold> {
    use std::os::fd::AsRawFd;
    let root = open_root(path, true)?;
    let lock = open_at(&root, ".registry.lock", libc::O_RDWR | libc::O_CREAT)
        .map_err(|_| PrivateEpochHold::DispatchRegistryOpen)?;
    let mode = if exclusive {
        libc::LOCK_EX
    } else {
        libc::LOCK_SH
    };
    if guard_effect(|| unsafe { libc::flock(lock.as_raw_fd(), mode | libc::LOCK_NB) }) != 0 {
        return Err(PrivateEpochHold::DispatchRegistryOpen);
    }
    Ok(RegistryLease {
        _root: root,
        _lock: lock,
        _profiles: Vec::new(),
    })
}
#[cfg(not(target_os = "linux"))]
fn registry_lock(
    _path: &std::path::Path,
    _exclusive: bool,
) -> Result<RegistryLease, PrivateEpochHold> {
    Err(PrivateEpochHold::DispatchRegistryOpen)
}

#[cfg(target_os = "linux")]
pub(super) fn registry_entry_valid(name: &str, count: usize) -> bool {
    digest(name) && count < MAX_EPOCHS
}

impl Journal {
    #[cfg(target_os = "linux")]
    pub(super) fn unscoped(
        root: PathBuf,
        projection: bool,
    ) -> Result<RegistryLease, PrivateEpochHold> {
        let mut registry = registry_lock(&root, false)?;
        for name in
            directory_names(&registry._root).map_err(|_| PrivateEpochHold::DispatchRegistryOpen)?
        {
            if matches!(name.as_str(), "." | ".." | ".registry.lock") {
                continue;
            }
            if !registry_entry_valid(&name, registry._profiles.len()) {
                return Err(PrivateEpochHold::DispatchRegistryOpen);
            }
            let journal = Journal::profile_only(root.clone(), name)?;
            registry._profiles.push(if projection {
                journal.projection()?
            } else {
                journal.ordinary()?
            });
        }
        Ok(registry)
    }
    #[cfg(not(target_os = "linux"))]
    pub(super) fn unscoped(
        _root: PathBuf,
        _projection: bool,
    ) -> Result<RegistryLease, PrivateEpochHold> {
        Err(PrivateEpochHold::DispatchRegistryOpen)
    }
}
