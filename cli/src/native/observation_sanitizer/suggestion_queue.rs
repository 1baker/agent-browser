use super::{
    site_detector::{Kind, PENDING},
    unix_ms,
};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
};
use unicode_casefold::UnicodeCaseFold;
use unicode_normalization::UnicodeNormalization;

pub(super) const QUEUE_ERROR: &str = "suggestion_queue_error";
const ROWS: &str = "sanitizer-suggestions.jsonl";
const PRIVATE: &str = "sanitizer-suggestions.private.json";
const KEY: &str = "sanitizer-suggestions.key";
const LOCK: &str = ".sanitizer-suggestions.lock";
const JOURNAL: &str = ".sanitizer-suggestions.pending";
const ROWS_NEXT: &str = ".sanitizer-suggestions.rows-next";
const PRIVATE_NEXT: &str = ".sanitizer-suggestions.private-next";
const CAPACITY: usize = 500;

pub(super) struct Finding {
    pub(super) kind: Kind,
    pub(super) value: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    id: String,
    first_ts: u64,
    last_ts: u64,
    site: String,
    kind: Kind,
    placeholder: String,
    count: u64,
}

pub(super) fn record(
    directory: &Path,
    site: &str,
    findings: &[Finding],
) -> Result<(), &'static str> {
    if findings.is_empty() {
        return Ok(());
    }
    update(directory, site, findings).map_err(|_| QUEUE_ERROR)
}

pub(super) fn rows(directory: &Path) -> Result<Vec<Row>, &'static str> {
    if !directory.join(LOCK).try_exists().map_err(|_| QUEUE_ERROR)? {
        return Ok(Vec::new());
    }
    let read = || -> io::Result<Vec<Row>> {
        let _lock = lock(directory)?;
        recover(directory)?;
        read_rows(directory)
    };
    read().map_err(|_| QUEUE_ERROR)
}

fn update(directory: &Path, site: &str, findings: &[Finding]) -> io::Result<()> {
    let _lock = lock(directory)?;
    recover(directory)?;
    let mut rows = read_rows(directory)?;
    let mut values: BTreeMap<String, String> = read(directory, PRIVATE)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_default();
    if rows.len() != values.len() || rows.iter().any(|row| !values.contains_key(&row.id)) {
        return Err(io::Error::other("inconsistent suggestion store"));
    }
    let key = match read(directory, KEY)? {
        Some(bytes) if bytes.len() == 32 => bytes,
        None if rows.is_empty() => {
            let mut key = vec![0; 32];
            getrandom::getrandom(&mut key)
                .map_err(|_| io::Error::other("random key unavailable"))?;
            write_new(directory, ".sanitizer-suggestions.key-next", &key)?;
            fs::rename(
                directory.join(".sanitizer-suggestions.key-next"),
                directory.join(KEY),
            )?;
            sync_dir(directory)?;
            key
        }
        _ => return Err(io::Error::other("invalid suggestion key")),
    };

    let now = unix_ms();
    for finding in findings {
        let canonical: String = finding.value.nfc().case_fold().nfc().collect();
        let mut mac = Hmac::<Sha256>::new_from_slice(&key)
            .map_err(|_| io::Error::other("invalid suggestion key"))?;
        for part in [site, finding.kind.as_str(), &canonical] {
            mac.update(&(part.len() as u64).to_be_bytes());
            mac.update(part.as_bytes());
        }
        let id = hex::encode(mac.finalize().into_bytes());
        if let Some(row) = rows.iter_mut().find(|row| row.id == id) {
            row.last_ts = now;
            row.count = row.count.saturating_add(1);
        } else {
            values.insert(id.clone(), finding.value.clone());
            rows.push(Row {
                id,
                first_ts: now,
                last_ts: now,
                site: site.into(),
                kind: finding.kind,
                placeholder: PENDING.into(),
                count: 1,
            });
        }
    }
    rows.sort_by_key(|row| row.last_ts);
    let excess = rows.len().saturating_sub(CAPACITY);
    for row in rows.drain(..excess) {
        values.remove(&row.id);
    }
    let mut lines = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut lines, &row)?;
        lines.push(b'\n');
    }
    write_new(directory, ROWS_NEXT, &lines)?;
    write_new(directory, PRIVATE_NEXT, &serde_json::to_vec(&values)?)?;
    sync_dir(directory)?;
    write_new(directory, JOURNAL, b"")?;
    sync_dir(directory)?;
    recover(directory)
}

// Every reader and writer holds the same file lock. The marker commits both
// staged files, and recovery finishes interrupted renames before exposing rows.
fn recover(directory: &Path) -> io::Result<()> {
    if read(directory, JOURNAL)?.is_some() {
        for (next, current) in [(PRIVATE_NEXT, PRIVATE), (ROWS_NEXT, ROWS)] {
            if secure_file(directory, next)?.is_some() {
                fs::rename(directory.join(next), directory.join(current))?;
            } else if secure_file(directory, current)?.is_none() {
                return Err(io::Error::other("missing committed suggestion file"));
            }
        }
        sync_dir(directory)?;
        fs::remove_file(directory.join(JOURNAL))?;
        sync_dir(directory)
    } else {
        for name in [PRIVATE_NEXT, ROWS_NEXT, ".sanitizer-suggestions.key-next"] {
            match fs::remove_file(directory.join(name)) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => {}
            }
        }
        Ok(())
    }
}

fn read_rows(directory: &Path) -> io::Result<Vec<Row>> {
    let bytes = read(directory, ROWS)?.unwrap_or_default();
    let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    text.lines()
        .map(|line| serde_json::from_str(line).map_err(io::Error::other))
        .collect()
}

fn secure_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
}

fn check_mode(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o777 != 0o600 {
            return Err(io::Error::other("unsafe suggestion file mode"));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("invalid suggestion file"));
    }
    Ok(())
}

fn lock(directory: &Path) -> io::Result<File> {
    let file = secure_options()
        .create(true)
        .read(true)
        .write(true)
        .open(directory.join(LOCK))?;
    check_mode(&file)?;
    file.lock()?;
    Ok(file)
}

fn secure_file(directory: &Path, name: &str) -> io::Result<Option<File>> {
    match secure_options().read(true).open(directory.join(name)) {
        Ok(file) => {
            check_mode(&file)?;
            Ok(Some(file))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read(directory: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let Some(mut file) = secure_file(directory, name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}

fn write_new(directory: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut file = secure_options()
        .create_new(true)
        .write(true)
        .open(directory.join(name))?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn sync_dir(directory: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(directory)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = directory;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> impl AsRef<Path> {
        struct Directory(std::path::PathBuf);
        impl AsRef<Path> for Directory {
            fn as_ref(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for Directory {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!("s3-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        Directory(dir)
    }

    #[test]
    fn sanitizer_suggestion_queue_deduplicates_and_caps_both_files() {
        let dir = temp_dir();
        let dir = dir.as_ref();
        let site = "archive-fixture.example";
        let first = Finding {
            kind: Kind::Org,
            value: "Réunionstraße Fixture".into(),
        };
        record(dir, site, &[first]).unwrap();
        let equivalent = Finding {
            kind: Kind::Org,
            value: "RE\u{301}UNIONSTRASSE FIXTURE".into(),
        };
        record(dir, site, &[equivalent]).unwrap();
        let old = rows(dir).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].count, 2);
        assert!(!fs::read_to_string(dir.join(ROWS))
            .unwrap()
            .contains("Réunionstraße"));
        let id = old[0].id.clone();

        let additions: Vec<_> = (0..CAPACITY)
            .map(|index| Finding {
                kind: Kind::Person,
                value: format!("Synthetic Fixture {index}"),
            })
            .collect();
        record(dir, site, &additions).unwrap();
        let public = rows(dir).unwrap();
        let values: BTreeMap<String, String> =
            serde_json::from_slice(&read(dir, PRIVATE).unwrap().unwrap()).unwrap();
        assert_eq!(public.len(), CAPACITY);
        assert_eq!(values.len(), CAPACITY);
        assert!(!values.contains_key(&id));
        assert!(public.iter().all(|row| values.contains_key(&row.id)));
        for name in [KEY, ROWS, PRIVATE] {
            check_mode(&File::open(dir.join(name)).unwrap()).unwrap();
        }
    }

    #[test]
    fn sanitizer_suggestion_queue_recovers_between_renames() {
        let dir = temp_dir();
        let dir = dir.as_ref();
        let finding = Finding {
            kind: Kind::Other,
            value: "Synthetic Fixture".into(),
        };
        record(dir, "(none)", &[finding]).unwrap();
        let mut existing = read_rows(dir).unwrap();
        existing[0].count = 2;
        let public_next = format!("{}\n", serde_json::to_string(&existing[0]).unwrap());
        write_new(dir, ROWS_NEXT, public_next.as_bytes()).unwrap();
        write_new(dir, JOURNAL, b"").unwrap();
        assert_eq!(rows(dir).unwrap()[0].count, 2);
        assert!(!dir.join(JOURNAL).exists());
        assert!(!dir.join(ROWS_NEXT).exists());
    }
}
