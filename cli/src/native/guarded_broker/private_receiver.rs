//! Durable restriction mechanics. No transport, custody or action grant.
// Pure wire mechanics only; the production private carrier is not bound.
#[cfg_attr(
    not(test),
    allow(dead_code, reason = "private carrier remains unbound")
)]
mod channel;
#[cfg(target_os = "linux")]
thread_local! {
    static REJECT_GUARD_EFFECTS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Keep effectful guard syscalls behind a single adapter. Observation disables
/// this adapter before invoking any shared guard predicates.
pub(in crate::native) fn guard_effect<T>(effect: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "linux")]
    REJECT_GUARD_EFFECTS.with(|reject| assert!(!reject.get(), "guard effect during inspection"));
    effect()
}

#[cfg(target_os = "linux")]
fn without_guard_effects<T>(inspect: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            REJECT_GUARD_EFFECTS.with(|reject| reject.set(self.0));
        }
    }
    let _reset = Reset(REJECT_GUARD_EFFECTS.with(|reject| reject.replace(true)));
    inspect()
}

pub(super) mod journal;
#[cfg(test)]
mod massive_carrier;
#[cfg(target_os = "linux")]
pub(crate) mod massive_handoff;
#[cfg(test)]
mod massive_signup;
pub(crate) mod preflight;
#[cfg(test)]
mod tests;

#[cfg_attr(
    not(test),
    allow(dead_code, reason = "private semantic carrier remains unbound")
)]
mod semantics {
    use super::{
        channel::{self, Header, Held},
        journal::Phase,
    };
    use serde::Deserialize;

    const FACTOR_PERIOD_MS: u64 = 30_000;
    const FACTOR_USABLE_WINDOW_MS: u64 = FACTOR_PERIOD_MS - 5_000;
    const MAX_SAFE_JS_INTEGER: u64 = (1 << 53) - 1;

    // These carry private values and deliberately lack Debug and Serialize.
    pub(super) enum UseBody {
        Password(PasswordBody),
        Factor(FactorBody),
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct PasswordBody {
        pub(super) username: String,
        pub(super) password: String,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub(super) struct FactorBody {
        pub(super) code: String,
        pub(super) valid_from: u64,
        pub(super) valid_until: u64,
    }

    /// The owner supplies the outstanding header and current durable phase.
    /// Decoding does not reserve, transition, authorize input, or prove time.
    pub(super) fn decode_use(
        wire: &[u8],
        expected: &Header,
        phase: Phase,
    ) -> Result<UseBody, Held> {
        if expected.direction != "host-to-native" {
            return Err(Held);
        }
        let mut payload = channel::decode(wire, expected)?.payload;
        let result = decode_body(&payload, &expected.operation, phase);
        payload.fill(0);
        result
    }

    fn decode_body(payload: &[u8], operation: &str, phase: Phase) -> Result<UseBody, Held> {
        // Serde's struct decoder also accepts positional arrays; this ABI only
        // accepts objects. Allow just the four JSON whitespace bytes.
        if payload
            .iter()
            .copied()
            .find(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
            != Some(b'{')
        {
            return Err(Held);
        }
        match (operation, phase) {
            ("PASSWORD_USE", Phase::Reserved) => {
                let body: PasswordBody = serde_json::from_slice(payload).map_err(|_| Held)?;
                if body.username.is_empty()
                    || body.username.encode_utf16().count() > 512
                    || body
                        .username
                        .chars()
                        .any(|c| matches!(c, '\u{0}'..='\u{1f}' | '\u{7f}'))
                    || body.password.is_empty()
                    || body.password.encode_utf16().count() > 4096
                {
                    return Err(Held);
                }
                Ok(UseBody::Password(body))
            }
            ("FACTOR_USE", Phase::PasswordAcknowledged) => {
                let body: FactorBody = serde_json::from_slice(payload).map_err(|_| Held)?;
                if body.code.len() != 6
                    || !body.code.bytes().all(|byte| byte.is_ascii_digit())
                    || !body.valid_from.is_multiple_of(FACTOR_PERIOD_MS)
                    || body.valid_until > MAX_SAFE_JS_INTEGER
                    || body.valid_from.checked_add(FACTOR_USABLE_WINDOW_MS)
                        != Some(body.valid_until)
                {
                    return Err(Held);
                }
                Ok(UseBody::Factor(body))
            }
            _ => Err(Held),
        }
    }

    /// The owner binds this body to the outstanding reply and obtains the
    /// phase from trusted bookkeeping. A request cannot supply a phase or ACK.
    pub(super) fn reply_body(operation: &str, phase: Phase) -> Result<&'static [u8], Held> {
        match (operation, phase) {
            ("PASSWORD_USE", Phase::PasswordAcknowledged) => {
                Ok(br#"{"released":true,"authenticated":false}"#)
            }
            ("FACTOR_USE", Phase::FactorAcknowledged) => {
                Ok(br#"{"private_input_ack":true,"private_submit_ack":true}"#)
            }
            // A safe journal terminal alone cannot prove B3 authentication.
            ("TERMINAL_READ" | "RECONCILE_READ", _) => {
                Ok(br#"{"terminal":false,"authenticated":false,"released":false}"#)
            }
            _ => Err(Held),
        }
    }
}

use agent_browser_cdp::client::DurableRestriction;
use journal::{Journal, ResourceIdentity};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
const HELD: &str = "private_epoch_held";

// Closed diagnostic vocabulary. Never include filesystem or profile metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrivateEpochHold {
    DispatchRegistryOpen,
    NamespaceTraverse,
    NamespaceOwnerMode,
    ScopeLock,
    RecordRead,
    RecordActive,
    ProfileKey,
    ProfileBindingPath,
    ProfileBindingIdentity,
    LaunchFence,
}

impl PrivateEpochHold {
    fn token(self) -> &'static str {
        match self {
            Self::DispatchRegistryOpen => "private_epoch_held:dispatch_registry_open",
            Self::NamespaceTraverse => "private_epoch_held:namespace_traverse",
            Self::NamespaceOwnerMode => "private_epoch_held:namespace_owner_mode",
            Self::ScopeLock => "private_epoch_held:scope_lock",
            Self::RecordRead => "private_epoch_held:record_read",
            Self::RecordActive => "private_epoch_held:record_active",
            Self::ProfileKey => "private_epoch_held:profile_key",
            Self::ProfileBindingPath => "private_epoch_held:profile_binding_path",
            Self::ProfileBindingIdentity => "private_epoch_held:profile_binding_identity",
            Self::LaunchFence => "private_epoch_held:launch_fence",
        }
    }
}

// Reasons describe failed checks only. They never carry a selector or OS error.
#[derive(Clone, Copy)]
enum ProfileBindingPathFailure {
    RelativePath,
    LeafInvalid,
    LeafUnresolved,
    LeafSymlink,
    LeafNotDir,
    ParentMissing,
    ParentNotDir,
    PathNotDir,
    PathResolution,
    AnchorOpen,
    AnchorResolve,
    AnchorHandleMetadata,
    AnchorPathMetadata,
    LeafOpen,
    IoError,
}

impl ProfileBindingPathFailure {
    const ALL: &[Self] = &[
        Self::RelativePath,
        Self::LeafInvalid,
        Self::LeafUnresolved,
        Self::LeafSymlink,
        Self::LeafNotDir,
        Self::ParentMissing,
        Self::ParentNotDir,
        Self::PathNotDir,
        Self::PathResolution,
        Self::AnchorOpen,
        Self::AnchorResolve,
        Self::AnchorHandleMetadata,
        Self::AnchorPathMetadata,
        Self::LeafOpen,
        Self::IoError,
    ];

    fn token(self) -> &'static str {
        match self {
            Self::RelativePath => "private_epoch_held:profile_binding_path:relative_path",
            Self::LeafInvalid => "private_epoch_held:profile_binding_path:leaf_invalid",
            Self::LeafUnresolved => "private_epoch_held:profile_binding_path:leaf_unresolved",
            Self::LeafSymlink => "private_epoch_held:profile_binding_path:leaf_symlink",
            Self::LeafNotDir => "private_epoch_held:profile_binding_path:leaf_not_dir",
            Self::ParentMissing => "private_epoch_held:profile_binding_path:parent_missing",
            Self::ParentNotDir => "private_epoch_held:profile_binding_path:parent_not_dir",
            Self::PathNotDir => "private_epoch_held:profile_binding_path:path_not_dir",
            Self::PathResolution => "private_epoch_held:profile_binding_path:path_resolution",
            Self::AnchorOpen => "private_epoch_held:profile_binding_path:anchor_open",
            Self::AnchorResolve => "private_epoch_held:profile_binding_path:anchor_resolve",
            Self::AnchorHandleMetadata => {
                "private_epoch_held:profile_binding_path:anchor_handle_metadata"
            }
            Self::AnchorPathMetadata => {
                "private_epoch_held:profile_binding_path:anchor_path_metadata"
            }
            Self::LeafOpen => "private_epoch_held:profile_binding_path:leaf_open",
            Self::IoError => "private_epoch_held:profile_binding_path:io_error",
        }
    }

    fn from_path_error(error: std::io::Error) -> Self {
        use std::io::ErrorKind;

        if error.kind() == ErrorKind::NotADirectory {
            Self::PathNotDir
        } else if managed_path_error(error) == MANAGED_PARENT_IDENTITY {
            Self::PathResolution
        } else {
            Self::IoError
        }
    }

    fn managed_error(self) -> &'static str {
        match self {
            Self::IoError => MANAGED_PARENT_IO,
            _ => MANAGED_PARENT_IDENTITY,
        }
    }
}

/// Recognize only complete diagnostics that can pass through launch wrappers.
pub(in crate::native) fn is_private_epoch_hold_token(error: &str) -> bool {
    use PrivateEpochHold::*;

    [
        DispatchRegistryOpen,
        NamespaceTraverse,
        NamespaceOwnerMode,
        ScopeLock,
        RecordRead,
        RecordActive,
        ProfileKey,
        ProfileBindingPath,
        ProfileBindingIdentity,
        LaunchFence,
    ]
    .iter()
    .any(|site| site.token() == error)
        || ProfileBindingPathFailure::ALL
            .iter()
            .any(|reason| reason.token() == error)
}

fn root() -> PathBuf {
    super::authority::task_authority_ledger_root().join("private-epochs")
}

fn hash(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for value in parts {
        hash.update((value.len() as u64).to_be_bytes());
        hash.update(value.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// Explicit Native profile observation, not a pure factory or caller proof.
/// Existing symlink aliases resolve to the same physical profile key. Missing
/// leaf paths retain the same key instead of clearing a prior durable record.
fn profile_key(path: &Path) -> Result<String, PrivateEpochHold> {
    // The journal accepts an observed directory, never a selector.
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return Err(PrivateEpochHold::ProfileKey);
    }
    let (canonical, _) = canonical_profile_path(path).map_err(|_| PrivateEpochHold::ProfileKey)?;
    profile_key_for_canonical_path(&canonical)
}

fn profile_key_for_canonical_path(canonical: &Path) -> Result<String, PrivateEpochHold> {
    let text = canonical
        .to_str()
        .filter(|v| v.len() <= 4096)
        .ok_or(PrivateEpochHold::ProfileKey)?;
    Ok(hash(&["native-private-profile/v1", text]))
}

fn canonical_profile_path(path: &Path) -> Result<(PathBuf, PathBuf), ProfileBindingPathFailure> {
    use std::io::ErrorKind;
    use ProfileBindingPathFailure::*;

    if !path.is_absolute() {
        return Err(RelativePath);
    }
    match path.canonicalize() {
        Ok(path) => {
            require_profile_directory(&path, LeafNotDir)?;
            Ok((path.clone(), path))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // An existing dangling symlink is not an absent leaf.
            match path.symlink_metadata() {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(ProfileBindingPathFailure::from_path_error(error)),
                Ok(metadata) if metadata.is_symlink() => return Err(LeafSymlink),
                Ok(_) => return Err(LeafUnresolved),
            }
            let leaf = path.file_name().ok_or(LeafInvalid)?;
            if !matches!(
                Path::new(leaf).components().next(),
                Some(Component::Normal(_))
            ) {
                return Err(LeafInvalid);
            }
            // Only the final leaf may be absent.
            let parent = path
                .parent()
                .ok_or(LeafInvalid)?
                .canonicalize()
                .map_err(|error| match error.kind() {
                    ErrorKind::NotFound => ParentMissing,
                    ErrorKind::NotADirectory => ParentNotDir,
                    _ => ProfileBindingPathFailure::from_path_error(error),
                })?;
            require_profile_directory(&parent, ParentNotDir)?;
            Ok((parent.join(leaf), parent))
        }
        Err(error) => Err(ProfileBindingPathFailure::from_path_error(error)),
    }
}

fn require_profile_directory(
    path: &Path,
    not_directory: ProfileBindingPathFailure,
) -> Result<(), ProfileBindingPathFailure> {
    let metadata = path
        .metadata()
        .map_err(ProfileBindingPathFailure::from_path_error)?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(not_directory)
    }
}

pub(crate) fn managed_path_error(error: std::io::Error) -> &'static str {
    use std::io::ErrorKind;

    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
        return MANAGED_PARENT_IDENTITY;
    }
    match error.kind() {
        ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::InvalidInput => {
            MANAGED_PARENT_IDENTITY
        }
        _ => MANAGED_PARENT_IO,
    }
}

pub(crate) const MANAGED_PARENT_IDENTITY: &str =
    "managed_profile_parent_identity: Chrome launch is blocked because the required managed path is missing, is not a directory, or differs from the verified directory. Ask the browser owner to verify the managed directory and resolve unexpected aliases or replacements.";
#[cfg(unix)]
pub(crate) const MANAGED_PARENT_NOT_DIRECTORY: &str =
    "managed_profile_parent_identity: Chrome launch is blocked because a component of the managed directory path is not a directory. Ask the browser owner to remove the obstructing non-directory entry from the managed path and prepare the required directory.";
#[cfg(unix)]
pub(crate) const MANAGED_PARENT_SYMLINK: &str =
    "managed_profile_parent_identity: Chrome launch is blocked because the managed directory walk found a symlink. Ask the browser owner to verify the symlink and provide the intended directory at the managed path.";
#[cfg(unix)]
pub(crate) const MANAGED_PARENT_OWNERSHIP: &str =
    "managed_profile_parent_ownership: Chrome launch is blocked because the managed directory has an unexpected owner or permits group or other writes. Ask the browser owner to verify ownership and remove group or other write access.";
pub(crate) const MANAGED_PARENT_IO: &str =
    "managed_profile_parent_io: Chrome launch is blocked because the filesystem could not complete a required managed directory operation. Ask the browser owner to check access, writability, and free space on the home filesystem.";

#[cfg(unix)]
pub(crate) struct PreparedLaunchParent {
    path: PathBuf,
    handle: std::fs::File,
}

#[cfg(unix)]
impl PreparedLaunchParent {
    pub(crate) fn new(path: PathBuf, handle: std::fs::File) -> Result<Self, String> {
        let prepared = Self { path, handle };
        prepared.verify()?;
        Ok(prepared)
    }

    pub(crate) fn verify_owner(directory: &std::fs::File) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;

        let metadata = directory.metadata().map_err(|_| MANAGED_PARENT_IO)?;
        if !metadata.is_dir() {
            return Err(MANAGED_PARENT_IDENTITY.into());
        }
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o022 != 0 {
            return Err(MANAGED_PARENT_OWNERSHIP.into());
        }
        Ok(())
    }

    fn verify(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;

        Self::verify_owner(&self.handle)?;
        let opened = self.handle.metadata().map_err(|_| MANAGED_PARENT_IO)?;
        let named = self.path.symlink_metadata().map_err(managed_path_error)?;
        if !named.is_dir() || (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err(MANAGED_PARENT_IDENTITY.into());
        }
        Ok(())
    }
}

/// Bind the resolved Chrome directory to the same observation as the fence.
/// Keep the original selector for drift checks, but launch with the canonical
/// path so a retargeted selector cannot redirect the spawned process.
pub(crate) struct LaunchProfileBinding {
    requested: PathBuf,
    canonical: PathBuf,
    anchor: PathBuf,
    managed_diagnostics: bool,
    #[cfg(unix)]
    directory: std::fs::File,
    #[cfg(unix)]
    prepared_parent: Option<PreparedLaunchParent>,
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static BEFORE_BINDING_VERIFY: std::cell::Cell<Option<fn(&Path)>> = const { std::cell::Cell::new(None) };
}

impl LaunchProfileBinding {
    pub(crate) fn capture(requested: PathBuf) -> Result<Self, String> {
        Self::capture_with_diagnostics(requested, false)
    }

    pub(crate) fn capture_managed(requested: PathBuf) -> Result<Self, String> {
        Self::capture_with_diagnostics(requested, true)
    }

    fn capture_with_diagnostics(
        requested: PathBuf,
        managed_diagnostics: bool,
    ) -> Result<Self, String> {
        let reason = |managed_error, failure: ProfileBindingPathFailure| {
            if managed_diagnostics {
                managed_error
            } else {
                failure.token()
            }
        };
        let (canonical, anchor) = canonical_profile_path(&requested)
            .map_err(|failure| reason(failure.managed_error(), failure))?;
        #[cfg(unix)]
        let directory = Self::open_directory(&anchor).map_err(|error| {
            reason(
                managed_path_error(error),
                ProfileBindingPathFailure::AnchorOpen,
            )
        })?;
        let binding = Self {
            requested,
            canonical,
            anchor,
            managed_diagnostics,
            #[cfg(unix)]
            directory,
            #[cfg(unix)]
            prepared_parent: None,
        };
        #[cfg(all(test, target_os = "linux"))]
        BEFORE_BINDING_VERIFY.with(|hook| {
            if let Some(hook) = hook.take() {
                hook(&binding.requested);
            }
        });
        binding.verify()?;
        Ok(binding)
    }

    #[cfg(unix)]
    pub(crate) fn capture_prepared(
        requested: PathBuf,
        parent: PreparedLaunchParent,
    ) -> Result<Self, String> {
        let leaf = requested.file_name().ok_or(MANAGED_PARENT_IDENTITY)?;
        let canonical = parent.path.join(leaf);
        // Use the descriptor that was verified during preparation. Keep it
        // even after the newly created leaf has a pinned descriptor of its own.
        let binding = Self {
            requested,
            canonical,
            anchor: parent.path.clone(),
            managed_diagnostics: true,
            directory: parent.handle.try_clone().map_err(|_| MANAGED_PARENT_IO)?,
            prepared_parent: Some(parent),
        };
        binding.verify()?;
        Ok(binding)
    }

    #[cfg(unix)]
    fn open_directory(path: &Path) -> std::io::Result<std::fs::File> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.canonical
    }

    fn binding_identity_reason(&self) -> &'static str {
        if self.managed_diagnostics {
            MANAGED_PARENT_IDENTITY
        } else {
            PrivateEpochHold::ProfileBindingIdentity.token()
        }
    }

    fn path_reason(&self, error: &'static str, failure: ProfileBindingPathFailure) -> &'static str {
        if error == MANAGED_PARENT_IDENTITY {
            self.binding_identity_reason()
        } else if self.managed_diagnostics {
            error
        } else {
            failure.token()
        }
    }

    pub(crate) fn verify(&self) -> Result<(), String> {
        #[cfg(unix)]
        if let Some(parent) = &self.prepared_parent {
            parent.verify()?;
        }
        let reason =
            |failure: ProfileBindingPathFailure| self.path_reason(failure.managed_error(), failure);
        if canonical_profile_path(&self.requested).map_err(reason)?.0 != self.canonical
            || canonical_profile_path(&self.canonical).map_err(reason)?.0 != self.canonical
            || self.anchor.canonicalize().map_err(|error| {
                self.path_reason(
                    managed_path_error(error),
                    ProfileBindingPathFailure::AnchorResolve,
                )
            })? != self.anchor
        {
            return Err(self.binding_identity_reason().into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            let pinned = self.directory.metadata().map_err(|error| {
                self.path_reason(
                    managed_path_error(error),
                    ProfileBindingPathFailure::AnchorHandleMetadata,
                )
            })?;
            let current = self.anchor.metadata().map_err(|error| {
                self.path_reason(
                    managed_path_error(error),
                    ProfileBindingPathFailure::AnchorPathMetadata,
                )
            })?;
            if (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
                return Err(self.binding_identity_reason().into());
            }
        }
        Ok(())
    }

    /// Once Chrome's directory exists, pin it instead of its former ancestor.
    pub(crate) fn pin_created_directory(&mut self) -> Result<(), String> {
        self.verify()?;
        if self.anchor == self.canonical {
            return Ok(());
        }
        #[cfg(unix)]
        {
            self.directory = Self::open_directory(&self.canonical)
                .map_err(managed_path_error)
                .map_err(|error| self.path_reason(error, ProfileBindingPathFailure::LeafOpen))?;
        }
        self.anchor = self.canonical.clone();
        self.verify()
    }
}

pub(crate) fn default_fence() -> Arc<dyn DurableRestriction> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(NativeFence::new(root(), None))
    }
    #[cfg(not(target_os = "linux"))]
    {
        Arc::new(UnsupportedPrivateEpoch)
    }
}

// No epoch writer is supported on these platforms: reserve always refuses.
// Preserve pre-existing ordinary browsing; this is never private readiness.
#[cfg(not(target_os = "linux"))]
struct UnsupportedPrivateEpoch;
#[cfg(not(target_os = "linux"))]
impl DurableRestriction for UnsupportedPrivateEpoch {
    fn command(&self) -> Result<Box<dyn Send>, &'static str> {
        Ok(Box::new(()))
    }
    fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
        Ok(Box::new(()))
    }
}

struct NativeFence {
    root: PathBuf,
    profile: Option<String>,
    #[cfg(target_os = "linux")]
    namespace: std::sync::OnceLock<std::fs::File>,
}

impl NativeFence {
    fn new(root: PathBuf, profile: Option<String>) -> Self {
        Self {
            root,
            profile,
            #[cfg(target_os = "linux")]
            namespace: std::sync::OnceLock::new(),
        }
    }

    // Keep the original directory alive across client and relay operations.
    #[cfg(target_os = "linux")]
    fn namespace(&self) -> Result<(u64, u64), PrivateEpochHold> {
        if self.namespace.get().is_none() {
            let directory = journal::open_namespace(&self.root)?;
            let _ = self.namespace.set(directory);
        }
        namespace_identity(self.namespace.get().ok_or(PrivateEpochHold::LaunchFence)?)
    }

    fn profile_journal(&self, profile: &str) -> Result<Journal, PrivateEpochHold> {
        #[cfg(target_os = "linux")]
        {
            Journal::profile_in_namespace(self.root.clone(), profile.to_owned(), self.namespace()?)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Journal::profile_only(self.root.clone(), profile.to_owned())
        }
    }
}

#[cfg(target_os = "linux")]
fn namespace_identity(directory: &std::fs::File) -> Result<(u64, u64), PrivateEpochHold> {
    use std::os::unix::fs::MetadataExt;

    let info = directory
        .metadata()
        .map_err(|_| PrivateEpochHold::LaunchFence)?;
    Ok((info.dev(), info.ino()))
}

impl DurableRestriction for NativeFence {
    #[cfg(target_os = "linux")]
    fn relay_scope(&self) -> Option<(&str, (u64, u64))> {
        Some((self.profile.as_deref()?, self.namespace().ok()?))
    }

    fn command(&self) -> Result<Box<dyn Send>, &'static str> {
        match &self.profile {
            Some(profile) => self
                .profile_journal(profile)
                .and_then(|j| j.ordinary())
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(PrivateEpochHold::token),
            None => Journal::unscoped(self.root.clone(), false)
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(PrivateEpochHold::token),
        }
    }
    fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
        match &self.profile {
            Some(profile) => self
                .profile_journal(profile)
                .and_then(|j| j.projection())
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(|_| HELD),
            None => Journal::unscoped(self.root.clone(), true)
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(|_| HELD),
        }
    }
}

/// Construct only from the Native-owned actual/verified profile, never URL
/// aliases, requested selector JSON, caller predicates or a fresh random ID.
pub(crate) fn fence_for_profile(
    profile: Option<&Path>,
) -> Result<Arc<dyn DurableRestriction>, String> {
    #[cfg(target_os = "linux")]
    {
        Ok(Arc::new(NativeFence::new(
            root(),
            profile
                .map(profile_key)
                .transpose()
                .map_err(PrivateEpochHold::token)?,
        )))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = profile;
        Ok(default_fence())
    }
}

pub(crate) fn command_guard(
    manager: &crate::native::browser::BrowserManager,
) -> Result<Box<dyn Send>, String> {
    fence_for_profile(manager.browser_user_data_dir())?
        .command()
        .map_err(str::to_owned)
}
pub(crate) fn unscoped_command_guard() -> Result<Box<dyn Send>, String> {
    default_fence().command().map_err(str::to_owned)
}
#[cfg(target_os = "linux")]
pub(in crate::native) fn relay_profile_projection(
    profile: &str,
    namespace: (u64, u64),
) -> Result<Box<dyn Send>, String> {
    Journal::profile_in_namespace(root(), profile.to_owned(), namespace)
        .and_then(|journal| journal.projection())
        .map(|lease| Box::new(lease) as Box<dyn Send>)
        .map_err(|_| HELD.to_owned())
}

pub(crate) fn stream_projection_guard(
    client: Option<&agent_browser_cdp::client::CdpClient>,
) -> Result<Box<dyn Send>, String> {
    match client {
        Some(client) => client.public_projection_guard(),
        None => default_fence().projection().map_err(str::to_owned),
    }
}

#[cfg(test)]
pub(in crate::native) mod projection_fixture {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub struct Restriction(pub AtomicBool);

    impl DurableRestriction for Restriction {
        fn command(&self) -> Result<Box<dyn Send>, &'static str> {
            Ok(Box::new(()))
        }

        fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
            if self.0.load(Ordering::Acquire) {
                Err("private_epoch_held")
            } else {
                Ok(Box::new(()))
            }
        }
    }

    #[cfg(target_os = "linux")]
    pub struct RelayJournal {
        root: PathBuf,
        original: String,
    }

    #[cfg(target_os = "linux")]
    impl RelayJournal {
        pub fn new() -> Self {
            use std::os::unix::fs::DirBuilderExt;

            let root = std::env::temp_dir().join(format!("public-relay-{}", uuid::Uuid::new_v4()));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .unwrap();
            let original = "d".repeat(64);
            let journal = Journal::new(
                root.clone(),
                journal::ResourceIdentity::public_fixture('a', 'b', 'c'),
            );
            drop(journal.reserve(&original).unwrap());
            Self { root, original }
        }

        pub fn guard(&self, profile: char) -> Result<Box<dyn Send>, String> {
            NativeFence::new(self.root.clone(), Some(profile.to_string().repeat(64)))
                .projection()
                .map_err(str::to_owned)
        }

        pub fn spent_record(&self) -> Vec<u8> {
            std::fs::read(
                self.root
                    .join("a".repeat(64))
                    .join(format!("{}.epoch", self.original)),
            )
            .unwrap()
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for RelayJournal {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[cfg(target_os = "linux")]
    pub fn spend_relay_epoch(profile: &Path) -> PathBuf {
        let key = profile_key(profile).unwrap();
        let original = "d".repeat(64);
        let journal = Journal::new(
            root(),
            journal::ResourceIdentity::captured(key.clone(), "b".repeat(64), "c".repeat(64))
                .unwrap(),
        );
        drop(journal.reserve(&original).unwrap());
        root().join(key).join(format!("{original}.epoch"))
    }

    pub async fn client(
        restriction: Arc<dyn DurableRestriction>,
    ) -> (
        Arc<agent_browser_cdp::client::CdpClient>,
        tokio::task::JoinHandle<()>,
    ) {
        use agent_browser_cdp::client::CdpClient;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let _peer = tokio_tungstenite::accept_async(socket).await.unwrap();
            std::future::pending::<()>().await;
        });
        let client =
            CdpClient::connect_with_restriction(&format!("ws://{address}"), None, restriction)
                .await
                .unwrap();
        (Arc::new(client), peer)
    }
}

#[cfg(all(test, unix))]
#[test]
fn profile_key_observes_the_effective_parent_relative_directory() {
    let root =
        std::env::temp_dir().join(format!("launch-profile-fixture-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(root.join("child")).unwrap();
    let selector = root.join("child/..");
    assert!(profile_key(&selector).is_err());
    let binding = LaunchProfileBinding::capture(selector).unwrap();
    binding.verify().unwrap();
    assert_eq!(
        profile_key(binding.path()).unwrap(),
        profile_key(&root).unwrap()
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn profile_binding_refuses_retargeted_alias_and_replaced_directory() {
    use std::{fs, os::unix::fs::symlink};

    let root = std::env::temp_dir().join(format!("launch-alias-fixture-{}", uuid::Uuid::new_v4()));
    let first = root.join("first");
    let second = root.join("second");
    let selector = root.join("select");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    symlink(&first, &selector).unwrap();
    let binding = LaunchProfileBinding::capture(selector.clone()).unwrap();
    assert_eq!(binding.path(), first.canonicalize().unwrap());
    binding.verify().unwrap();
    fs::remove_file(&selector).unwrap();
    symlink(&second, &selector).unwrap();
    assert!(binding
        .verify()
        .unwrap_err()
        .starts_with("private_epoch_held:"));

    let binding = LaunchProfileBinding::capture(first.clone()).unwrap();
    fs::rename(&first, root.join("retired-first")).unwrap();
    fs::create_dir(&first).unwrap();
    assert!(binding
        .verify()
        .unwrap_err()
        .starts_with("private_epoch_held:"));
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, unix))]
#[test]
fn parent_relative_creation_binds_only_an_absent_final_directory() {
    use std::fs;

    let root =
        std::env::temp_dir().join(format!("profile-create-fixture-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(root.join("prefix")).unwrap();
    let result = LaunchProfileBinding::capture(root.join("prefix/../new-profile"));
    let missing_parent = LaunchProfileBinding::capture(root.join("missing/new-profile"));
    let mut binding = result.unwrap();
    assert_eq!(
        binding.path(),
        root.canonicalize().unwrap().join("new-profile")
    );
    assert_eq!(
        profile_key(binding.path()).unwrap(),
        profile_key(&root.join("new-profile")).unwrap()
    );
    assert!(missing_parent.is_err());
    fs::create_dir(binding.path()).unwrap();
    binding.pin_created_directory().unwrap();
    binding.verify().unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn read_only_native_fence_cannot_mint_a_private_epoch() {
    use std::fs;
    let root =
        std::env::temp_dir().join(format!("profile-reader-fixture-{}", uuid::Uuid::new_v4()));
    let profile = root.join("ordinary-profile");
    let ledger = root.join("epochs");
    fs::create_dir_all(&profile).unwrap();
    let key = profile_key(&profile).unwrap();
    let fence = NativeFence::new(ledger.clone(), Some(key.clone()));
    // Exercise the real ordinary read-only guard, then try the genuine journal
    // writer using the same profile-only constructor. No fixture writer
    // identity can be obtained through that constructor.
    drop(fence.command().unwrap());
    let reader = Journal::profile_only(ledger.clone(), key.clone()).unwrap();
    assert!(reader.reserve(&"d".repeat(64)).is_err());
    drop(fence.projection().unwrap());
    assert!(fs::read_dir(ledger.join(key)).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".epoch")
    }));
    fs::remove_dir_all(root).unwrap();
}

/// CapturedClient is minted from actual retained tables, cache and process/boot
/// observations. This digest object is not deserialized and grants no authority.
pub(crate) fn identity_for_cached(
    client: &super::retained::CachedClient,
) -> Result<ResourceIdentity, String> {
    let (profile, process, boot) = client.private_epoch_observation();
    let profile = profile_key(profile).map_err(|_| HELD)?;
    let start = process
        .start_token
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or(HELD)?;
    let executable = process
        .executable_path
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or(HELD)?;
    if process.pid == 0 || boot.is_empty() {
        return Err(HELD.into());
    }
    let selection = client.selection();
    let instance = hash(&[
        "native-private-instance/v1",
        &profile,
        &process.pid.to_string(),
        start,
        boot,
        executable,
    ]);
    let generation = hash(&[
        "native-private-generation/v1",
        &instance,
        &selection.browser().id,
        &selection.tab().id,
        &selection.tab().target_id,
        &selection.tab().created_at_ms.to_string(),
        selection.session_id(),
    ]);
    ResourceIdentity::captured(profile, instance, generation)
}

fn journal_for_cached(client: &super::retained::CachedClient) -> Result<Journal, String> {
    Ok(Journal::new(root(), identity_for_cached(client)?))
}

pub(crate) fn cached_command_guard(
    client: &super::retained::CachedClient,
) -> Result<Box<dyn Send>, String> {
    journal_for_cached(client)?
        .ordinary()
        .map(|guard| Box::new(guard) as Box<dyn Send>)
        .map_err(|_| HELD.to_owned())
}
