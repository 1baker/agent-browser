//! Rollback evidence for regular unit files replaced by generation links.

use super::{
    create_generation_symlink, display_io, stable_symlink_targets_equivalent,
    valid_upgrade_transaction_id, workstation_bytes_sha256, write_private_json_atomic,
    InstallPaths, WORKSTATION_GENERATION_UNITS,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
struct OriginalUnit {
    sha256: String,
    mode: u32,
}

pub(super) struct UnitAdoptions {
    directory: PathBuf,
}

impl UnitAdoptions {
    pub(super) fn new(paths: &InstallPaths, transaction_id: &str) -> Result<Self, String> {
        if !valid_upgrade_transaction_id(transaction_id) {
            return Err("unit_adoption_transaction_id_invalid".into());
        }
        Ok(Self {
            // Keep the original inode on the unit filesystem, even when
            // the generation store is mounted separately.
            directory: paths
                .unit_dir
                .join(format!(".agent-browser-units-{transaction_id}")),
        })
    }

    pub(super) fn prepare(
        &self,
        paths: &InstallPaths,
        name: &str,
        old_generation: Option<&str>,
        dashboard_port: u16,
    ) -> Result<bool, String> {
        let link = paths.unit_dir.join(name);
        let target = stable_unit_target(name);
        let backup = self.directory.join(name);
        let record_path = self.directory.join(format!("{name}.json"));

        let original = match self.read_record(&record_path)? {
            Some(original) => original,
            None => {
                let Some(metadata) = entry_metadata(&link)?.filter(|metadata| metadata.is_file())
                else {
                    return Ok(false);
                };
                let Ok(bytes) = fs::read(&link) else {
                    return Ok(false);
                };
                let recognized = matches_old_unit(paths, name, old_generation, &bytes)
                    || (name == "agent-browser-dashboard.service"
                        && bytes
                            == legacy_dashboard_unit(&paths.binary, dashboard_port).as_bytes());
                if !recognized {
                    return Ok(false);
                }
                if entry_metadata(&backup)?.is_some() {
                    return Err(format!(
                        "unit adoption backup has no record: {}",
                        backup.display()
                    ));
                }
                let original = OriginalUnit {
                    sha256: workstation_bytes_sha256(&bytes),
                    mode: mode(&metadata)?,
                };
                create_private_directory(&self.directory)?;
                // Publish the evidence first so a retry can distinguish every
                // interrupted state of the move and link creation.
                write_private_json_atomic(&record_path, &original)?;
                original
            }
        };

        if entry_metadata(&backup)?.is_none() {
            verify_original(&link, &original)?;
            fs::rename(&link, &backup).map_err(display_io("back up regular unit", &link))?;
        }
        verify_original(&backup, &original)?;

        if !expected_link_present(&link, &target)? {
            create_generation_symlink(&target, &link)
                .map_err(display_io("link adopted generation unit", &link))?;
        }
        Ok(true)
    }

    pub(super) fn remove_backup(&self) -> Result<(), String> {
        if let Some(metadata) = entry_metadata(&self.directory)? {
            verify_private_directory(&self.directory, &metadata)?;
            fs::remove_dir_all(&self.directory).map_err(display_io(
                "remove accepted unit adoption backup",
                &self.directory,
            ))?;
        }
        Ok(())
    }

    pub(super) fn restore(&self, paths: &InstallPaths) -> Result<(), String> {
        let errors: Vec<_> = WORKSTATION_GENERATION_UNITS
            .into_iter()
            .rev()
            .filter_map(|name| self.restore_unit(paths, name).err())
            .collect();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn restore_unit(&self, paths: &InstallPaths, name: &str) -> Result<(), String> {
        let backup = self.directory.join(name);
        let record_path = self.directory.join(format!("{name}.json"));
        let Some(original) = self.read_record(&record_path)? else {
            return Ok(());
        };
        let link = paths.unit_dir.join(name);
        if entry_metadata(&backup)?.is_none() {
            // The move was never made, or rollback was already completed.
            return verify_original(&link, &original);
        }

        verify_original(&backup, &original)?;
        expected_link_present(&link, &stable_unit_target(name))?;
        fs::rename(&backup, &link).map_err(display_io("restore original unit", &link))
    }

    fn read_record(&self, path: &Path) -> Result<Option<OriginalUnit>, String> {
        let Some(directory) = entry_metadata(&self.directory)? else {
            return Ok(None);
        };
        verify_private_directory(&self.directory, &directory)?;
        let Some(metadata) = entry_metadata(path)? else {
            return Ok(None);
        };
        if !metadata.is_file() {
            return Err(format!("invalid unit adoption record: {}", path.display()));
        }
        let body = fs::read(path).map_err(display_io("read unit adoption record", path))?;
        serde_json::from_slice(&body)
            .map(Some)
            .map_err(|error| format!("invalid unit adoption record {}: {error}", path.display()))
    }
}

pub(super) fn stable_unit_target(name: &str) -> PathBuf {
    Path::new("../../../.local/lib/agent-browser/current/units").join(name)
}

fn entry_metadata(path: &Path) -> Result<Option<fs::Metadata>, String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(display_io("inspect unit adoption entry", path)(error)),
    }
}

fn verify_original(path: &Path, original: &OriginalUnit) -> Result<(), String> {
    if let Some(metadata) = entry_metadata(path)?.filter(|metadata| metadata.is_file()) {
        let bytes = fs::read(path).map_err(display_io("read backed-up unit", path))?;
        if mode(&metadata)? == original.mode && workstation_bytes_sha256(&bytes) == original.sha256
        {
            return Ok(());
        }
    }
    Err(format!(
        "original unit bytes or mode changed: {}",
        path.display()
    ))
}

fn expected_link_present(path: &Path, target: &Path) -> Result<bool, String> {
    match entry_metadata(path)? {
        None => Ok(false),
        Some(metadata) if metadata.file_type().is_symlink() => {
            let existing =
                fs::read_link(path).map_err(display_io("read adopted unit link", path))?;
            if existing == target || stable_symlink_targets_equivalent(path, &existing, target) {
                Ok(true)
            } else {
                Err(format!(
                    "adopted unit link target changed: {}",
                    path.display()
                ))
            }
        }
        Some(_) => Err(format!("adopted unit path is occupied: {}", path.display())),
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
            "unit adoption backup directory is not private: {}",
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
                .map_err(display_io("inspect unit adoption backup directory", path))?;
            verify_private_directory(path, &metadata)
        }
        Err(error) => Err(display_io("create unit adoption backup directory", path)(
            error,
        )),
    }
}

#[cfg(not(unix))]
fn create_private_directory(_: &Path) -> Result<(), String> {
    Err("regular unit adoption is only supported on Unix".into())
}
