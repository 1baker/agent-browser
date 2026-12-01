//! Durable restriction mechanics. No transport, custody or action grant.
mod journal;
#[cfg(all(test, unix))]
mod tests;

use agent_browser_cdp::client::DurableRestriction;
use journal::Journal;
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    sync::Arc,
};
const HELD: &str = "private_epoch_held";

fn root() -> PathBuf {
    std::env::var_os("AGENT_BROWSER_TASK_AUTHORITY_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".agent-browser/task-authority")))
        .unwrap_or_else(|| PathBuf::from(".agent-browser/task-authority"))
        .join("private-epochs")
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
fn profile_key(path: &Path) -> Result<String, String> {
    if !path.is_absolute()
        || path
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(HELD.into());
    }
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // canonicalize also reports NotFound for an existing dangling
            // symlink. It is ambiguous, not a new absent profile leaf.
            match path.symlink_metadata() {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(HELD.into()),
            }
            path.parent()
                .ok_or(HELD)?
                .canonicalize()
                .map_err(|_| HELD)?
                .join(path.file_name().ok_or(HELD)?)
        }
        _ => return Err(HELD.into()),
    };
    let text = canonical.to_str().filter(|v| v.len() <= 4096).ok_or(HELD)?;
    Ok(hash(&["native-private-profile/v1", text]))
}

pub(crate) fn default_fence() -> Arc<dyn DurableRestriction> {
    #[cfg(target_os = "linux")]
    {
        Arc::new(NativeFence {
            root: root(),
            profile: None,
        })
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
}
impl DurableRestriction for NativeFence {
    fn command(&self) -> Result<Box<dyn Send>, &'static str> {
        match &self.profile {
            Some(profile) => Journal::profile_only(self.root.clone(), profile.clone())
                .and_then(|j| j.ordinary())
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(|_| HELD),
            None => Journal::unscoped(self.root.clone(), false)
                .map(|lease| Box::new(lease) as Box<dyn Send>)
                .map_err(|_| HELD),
        }
    }
    fn projection(&self) -> Result<Box<dyn Send>, &'static str> {
        match &self.profile {
            Some(profile) => Journal::profile_only(self.root.clone(), profile.clone())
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
        Ok(Arc::new(NativeFence {
            root: root(),
            profile: profile.map(profile_key).transpose()?,
        }))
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
pub(crate) fn stream_projection_guard(
    client: Option<&agent_browser_cdp::client::CdpClient>,
) -> Result<Box<dyn Send>, String> {
    match client {
        Some(client) => client.public_projection_guard(),
        None => default_fence().projection().map_err(str::to_owned),
    }
}
