//! Serialize the genuine authority ledger across threads and host processes.
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

pub(super) struct Ledger {
    root: PathBuf,
    serial: Mutex<()>,
}

pub(super) struct Guard<'a> {
    _serial: MutexGuard<'a, ()>,
    _file: File,
    _directory: File,
}

impl Ledger {
    pub(super) fn new(root: PathBuf) -> Self {
        Self {
            root,
            serial: Mutex::new(()),
        }
    }

    pub(super) fn lock(&self) -> Result<Guard<'_>, String> {
        if !self.root.is_absolute() {
            return Err("broker_ledger_root_not_absolute".into());
        }
        #[cfg(unix)]
        {
            use std::os::{
                fd::AsRawFd,
                unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            };
            let serial = self
                .serial
                .try_lock()
                .map_err(|_| "broker_ledger_busy_or_poisoned")?;
            let mut create = std::fs::DirBuilder::new();
            create.recursive(true).mode(0o700);
            create
                .create(&self.root)
                .map_err(|_| "broker_ledger_directory_unavailable")?;
            let directory = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&self.root)
                .map_err(|_| "broker_ledger_directory_unavailable")?;
            let metadata = directory
                .metadata()
                .map_err(|_| "broker_ledger_directory_unavailable")?;
            if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o077 != 0 {
                return Err("broker_ledger_directory_not_private".into());
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(self.root.join(".broker-ledger.lock"))
                .map_err(|_| "broker_ledger_lock_unavailable")?;
            let metadata = file
                .metadata()
                .map_err(|_| "broker_ledger_lock_unavailable")?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || metadata.uid() != unsafe { libc::geteuid() }
                || metadata.mode() & 0o077 != 0
            {
                return Err("broker_ledger_lock_not_private".into());
            }
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err("broker_ledger_busy".into());
            }
            Ok(Guard {
                _serial: serial,
                _file: file,
                _directory: directory,
            })
        }
        #[cfg(not(unix))]
        Err("broker_ledger_process_lock_unsupported".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_broker_ledger_independent_owners_cannot_mutate_concurrently() {
        let temp = std::env::temp_dir().join(format!(
            "native-broker-ledger-fixture-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir(&temp).unwrap();
        let root = temp.join("private-ledger");
        let first = Ledger::new(root.clone());
        let second = Ledger::new(root);
        let held = first.lock().unwrap();
        assert!(first.lock().is_err());
        assert!(second.lock().is_err());
        drop(held);
        assert!(second.lock().is_ok());
        std::fs::remove_dir_all(temp).unwrap();
    }
}
