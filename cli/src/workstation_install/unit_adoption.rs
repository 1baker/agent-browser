//! Transaction backups for regular files replaced by stable generation links.

use super::{
    create_generation_symlink, display_io, regular_stable_binary_fingerprint,
    stable_symlink_targets_equivalent, valid_upgrade_transaction_id, workstation_bytes_sha256,
    write_private_json_atomic, InstallPaths, WORKSTATION_GENERATION_UNITS,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub(super) const STABLE_BINARY_TARGET: &str = "../lib/agent-browser/current/bin/agent-browser";

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
struct OriginalFile {
    sha256: String,
    mode: u32,
}

type InspectOriginal = fn(&Path) -> Result<Option<OriginalFile>, String>;

pub(super) struct StablePathAdoptions {
    unit_directory: PathBuf,
    binary_directory: PathBuf,
}

impl StablePathAdoptions {
    pub(super) fn new(paths: &InstallPaths, transaction_id: &str) -> Result<Self, String> {
        if !valid_upgrade_transaction_id(transaction_id) {
            return Err("unit_adoption_transaction_id_invalid".into());
        }
        Ok(Self {
            // Keep each original inode on its own filesystem, even when the
            // generation store, user unit directory and bin are mounted separately.
            unit_directory: paths
                .unit_dir
                .join(format!(".agent-browser-units-{transaction_id}")),
            binary_directory: paths
                .binary
                .with_file_name(format!(".agent-browser-binary-{transaction_id}")),
        })
    }

    pub(super) fn prepare(
        &self,
        paths: &InstallPaths,
        name: &str,
        old_generation: Option<&str>,
        dashboard_port: u16,
    ) -> Result<bool, String> {
        let entry = self.unit(paths, name);
        entry.prepare(
            || recognized_regular_unit(paths, name, old_generation, dashboard_port),
            |_| true,
        )
    }

    pub(super) fn prepare_binary(
        &self,
        paths: &InstallPaths,
        expected_digest: Option<&str>,
    ) -> Result<bool, String> {
        self.binary(paths).prepare(
            || {
                if expected_digest.is_none() {
                    return Ok(None);
                }
                inspect_binary(&paths.binary)
            },
            |original| expected_digest == Some(original.sha256.as_str()),
        )
    }

    pub(super) fn remove_backup(&self) -> Result<(), String> {
        finish_all(
            [&self.unit_directory, &self.binary_directory].map(|directory| {
                if let Some(metadata) = entry_metadata(directory)? {
                    verify_private_directory(directory, &metadata)?;
                    fs::remove_dir_all(directory)
                        .map_err(display_io("remove accepted adoption backup", directory))?;
                }
                Ok(())
            }),
        )
    }

    pub(super) fn restore(&self, paths: &InstallPaths) -> Result<(), String> {
        finish_all(
            WORKSTATION_GENERATION_UNITS
                .into_iter()
                .rev()
                .map(|name| self.unit(paths, name).restore())
                .chain(std::iter::once_with(|| self.binary(paths).restore())),
        )
    }

    fn unit<'a>(&'a self, paths: &InstallPaths, name: &str) -> AdoptionEntry<'a> {
        AdoptionEntry {
            directory: &self.unit_directory,
            link: paths.unit_dir.join(name),
            target: stable_unit_target(name),
            backup: self.unit_directory.join(name),
            record: self.unit_directory.join(format!("{name}.json")),
            inspect: inspect_unit,
        }
    }

    fn binary<'a>(&'a self, paths: &InstallPaths) -> AdoptionEntry<'a> {
        AdoptionEntry {
            directory: &self.binary_directory,
            link: paths.binary.clone(),
            target: PathBuf::from(STABLE_BINARY_TARGET),
            backup: self.binary_directory.join("agent-browser"),
            record: self.binary_directory.join("agent-browser.json"),
            inspect: inspect_binary,
        }
    }
}

struct AdoptionEntry<'a> {
    directory: &'a Path,
    link: PathBuf,
    target: PathBuf,
    backup: PathBuf,
    record: PathBuf,
    inspect: InspectOriginal,
}

impl AdoptionEntry<'_> {
    fn prepare(
        &self,
        recognize: impl FnOnce() -> Result<Option<OriginalFile>, String>,
        authorized: impl Fn(&OriginalFile) -> bool,
    ) -> Result<bool, String> {
        let original = match self.read_record()? {
            Some(original) if authorized(&original) => original,
            Some(_) => {
                return Err(format!(
                    "adoption record has no matching transaction proof: {}",
                    self.link.display()
                ))
            }
            None => {
                let Some(original) = recognize()?.filter(&authorized) else {
                    return Ok(false);
                };
                if entry_metadata(&self.backup)?.is_some() {
                    return Err(format!(
                        "adoption backup has no record: {}",
                        self.backup.display()
                    ));
                }
                create_private_directory(self.directory)?;
                // Record the original before moving it so a retry can
                // distinguish an interrupted move from an interrupted link.
                write_private_json_atomic(&self.record, &original)?;
                original
            }
        };

        if entry_metadata(&self.backup)?.is_none() {
            self.verify_original(&self.link, &original)?;
            fs::rename(&self.link, &self.backup)
                .map_err(display_io("back up regular stable file", &self.link))?;
        }
        self.verify_original(&self.backup, &original)?;

        if !expected_link_present(&self.link, &self.target)? {
            create_generation_symlink(&self.target, &self.link)
                .map_err(display_io("link adopted generation file", &self.link))?;
        }
        Ok(true)
    }

    fn restore(&self) -> Result<(), String> {
        let Some(original) = self.read_record()? else {
            return Ok(());
        };
        if entry_metadata(&self.backup)?.is_none() {
            // The move was never made, or rollback was already completed.
            return self.verify_original(&self.link, &original);
        }

        self.verify_original(&self.backup, &original)?;
        expected_link_present(&self.link, &self.target)?;
        fs::rename(&self.backup, &self.link)
            .map_err(display_io("restore original stable file", &self.link))
    }

    fn read_record(&self) -> Result<Option<OriginalFile>, String> {
        let Some(directory) = entry_metadata(self.directory)? else {
            return Ok(None);
        };
        verify_private_directory(self.directory, &directory)?;
        let Some(metadata) = entry_metadata(&self.record)? else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Err(format!(
                "invalid adoption record: {}",
                self.record.display()
            ));
        }
        let body =
            fs::read(&self.record).map_err(display_io("read adoption record", &self.record))?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|error| format!("invalid adoption record {}: {error}", self.record.display()))
    }

    fn verify_original(&self, path: &Path, original: &OriginalFile) -> Result<(), String> {
        if (self.inspect)(path)?.as_ref() == Some(original) {
            return Ok(());
        }
        Err(format!(
            "original file bytes or mode changed: {}",
            path.display()
        ))
    }
}

fn finish_all(results: impl IntoIterator<Item = Result<(), String>>) -> Result<(), String> {
    let errors: Vec<_> = results.into_iter().filter_map(Result::err).collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub(super) fn stable_unit_target(name: &str) -> PathBuf {
    Path::new("../../../.local/lib/agent-browser/current/units").join(name)
}

fn entry_metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(display_io("inspect adoption entry", path)(error)),
    }
}

fn inspect_binary(path: &Path) -> Result<Option<OriginalFile>, String> {
    regular_stable_binary_fingerprint(path)?
        .map(|(sha256, metadata)| {
            Ok(OriginalFile {
                sha256,
                mode: mode(&metadata)?,
            })
        })
        .transpose()
}

fn inspect_unit(path: &Path) -> Result<Option<OriginalFile>, String> {
    let Some(metadata) = entry_metadata(path)?.filter(|metadata| metadata.is_file()) else {
        return Ok(None);
    };
    let bytes = fs::read(path).map_err(display_io("read backed-up unit", path))?;
    Ok(Some(OriginalFile {
        sha256: workstation_bytes_sha256(&bytes),
        mode: mode(&metadata)?,
    }))
}

fn recognized_regular_unit(
    paths: &InstallPaths,
    name: &str,
    old_generation: Option<&str>,
    dashboard_port: u16,
) -> Result<Option<OriginalFile>, String> {
    let link = paths.unit_dir.join(name);
    let Some(metadata) = entry_metadata(&link)?.filter(|metadata| metadata.is_file()) else {
        return Ok(None);
    };
    let Ok(bytes) = fs::read(&link) else {
        return Ok(None);
    };
    let recognized = matches_old_unit(paths, name, old_generation, &bytes)
        || (name == "agent-browser-dashboard.service"
            && bytes == legacy_dashboard_unit(&paths.binary, dashboard_port).as_bytes());
    if !recognized {
        return Ok(None);
    }
    Ok(Some(OriginalFile {
        sha256: workstation_bytes_sha256(&bytes),
        mode: mode(&metadata)?,
    }))
}

pub(super) fn recognized_regular_unit_sha256(
    paths: &InstallPaths,
    name: &str,
    old_generation: Option<&str>,
    dashboard_port: u16,
) -> Result<Option<String>, String> {
    Ok(
        recognized_regular_unit(paths, name, old_generation, dashboard_port)?
            .map(|original| original.sha256),
    )
}

fn expected_link_present(path: &Path, target: &Path) -> Result<bool, String> {
    match entry_metadata(path)? {
        None => Ok(false),
        Some(metadata) if metadata.file_type().is_symlink() => {
            let existing =
                fs::read_link(path).map_err(display_io("read adopted generation link", path))?;
            if existing == target || stable_symlink_targets_equivalent(path, &existing, target) {
                Ok(true)
            } else {
                Err(format!(
                    "adopted generation link target changed: {}",
                    path.display()
                ))
            }
        }
        Some(_) => Err(format!(
            "adopted generation path is occupied: {}",
            path.display()
        )),
    }
}

fn matches_old_unit(
    paths: &InstallPaths,
    name: &str,
    old_generation: Option<&str>,
    bytes: &[u8],
) -> bool {
    let Some(generation) = old_generation.filter(|generation| {
        let mut components = Path::new(generation).components();
        matches!(components.next(), Some(std::path::Component::Normal(_)))
            && components.next().is_none()
    }) else {
        return false;
    };
    let old = paths
        .generations_dir
        .join(generation)
        .join("units")
        .join(name);
    fs::symlink_metadata(&old)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() == bytes.len() as u64)
        && fs::read(old).is_ok_and(|rendered| rendered == bytes)
}

fn legacy_dashboard_unit(binary: &Path, dashboard_port: u16) -> String {
    // Pinned to the workstation renderer before stable dashboard ingress
    // (97953bbb28e8db2613815dd1c242f54842fe0988).
    format!(
        concat!(
            "[Unit]\nDescription=agent-browser dashboard\n",
            "After=network-online.target\nWants=network-online.target\n\n",
            "[Service]\nType=simple\nEnvironmentFile=-%h/.agent-browser/.env\n",
            "Environment=AGENT_BROWSER_DASHBOARD=1\n",
            "Environment=AGENT_BROWSER_DASHBOARD_PORT={}\nExecStart={}\n",
            "Restart=on-failure\nRestartSec=3\n\n[Install]\nWantedBy=default.target\n",
        ),
        dashboard_port,
        binary.display(),
    )
}

fn verify_private_directory(path: &Path, metadata: &fs::Metadata) -> Result<(), String> {
    if metadata.is_dir() && mode(metadata)? == 0o700 {
        Ok(())
    } else {
        Err(format!(
            "adoption backup directory is not private: {}",
            path.display()
        ))
    }
}

#[cfg(unix)]
fn mode(metadata: &fs::Metadata) -> Result<u32, String> {
    use std::os::unix::fs::PermissionsExt;
    Ok(metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode(_: &fs::Metadata) -> Result<u32, String> {
    Err("regular unit adoption is only supported on Unix".into())
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;

    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(path)
                .map_err(display_io("inspect adoption backup directory", path))?;
            verify_private_directory(path, &metadata)
        }
        Err(error) => Err(display_io("create adoption backup directory", path)(error)),
    }
}

#[cfg(not(unix))]
fn create_private_directory(_: &Path) -> Result<(), String> {
    Err("regular unit adoption is only supported on Unix".into())
}
