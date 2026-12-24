use super::{
    site_detector::{Kind, PENDING},
    unix_ms,
};
use agent_browser_sanitizer::{Sanitizer, DEFAULT_CONFIG};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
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
const CONFIG_JOURNAL: &str = ".sanitizer-suggestions.config-pending";
const ROWS_NEXT: &str = ".sanitizer-suggestions.rows-next";
const PRIVATE_NEXT: &str = ".sanitizer-suggestions.private-next";
const REJECTED: &str = "sanitizer-suggestions.rejected";
const REJECTED_NEXT: &str = ".sanitizer-suggestions.rejected-next";
const CONFIG: &str = "sanitizer.json";
const BACKUP: &str = "sanitizer.json.bak";
const CONFIG_NEXT: &str = ".sanitizer-suggestions.config-next";
const BACKUP_NEXT: &str = ".sanitizer-suggestions.backup-next";
const CAPACITY: usize = 500;

#[derive(Clone, Copy)]
pub(crate) enum Decision {
    Approve,
    Reject,
}

#[derive(Debug)]
pub(crate) enum DecisionError {
    Unknown,
    StaleRule,
    Invalid,
    Storage,
}

impl From<io::Error> for DecisionError {
    fn from(_: io::Error) -> Self {
        Self::Storage
    }
}

#[derive(Clone, Copy)]
pub(crate) enum RuleAction {
    Disable,
    Enable,
    Delete,
}

#[derive(Serialize)]
pub(crate) struct ConfiguredRule {
    id: String,
    placeholder: String,
    pattern_count: usize,
    domain_count: usize,
    enabled: bool,
}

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
    let (mut rows, mut values) = read_pending(directory)?;
    let rejected = read_rejected(directory)?;
    let key = match read(directory, KEY)? {
        Some(bytes) if bytes.len() == 32 => bytes,
        None if rows.is_empty() && rejected.is_empty() => {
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
        if rejected.contains(&id) {
            continue;
        }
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
    commit(directory, &rows, &values)
}

/// Apply the decision while holding the same lock used by detection and reads.
pub(super) fn decide(
    directory: &Path,
    id: &str,
    decision: Decision,
) -> Result<usize, DecisionError> {
    if !directory.join(LOCK).try_exists()? {
        return Err(DecisionError::Unknown);
    }
    let _lock = lock(directory)?;
    recover(directory)?;
    let (mut rows, mut values) = read_pending(directory)?;
    let index = rows
        .iter()
        .position(|row| row.id == id)
        .ok_or(DecisionError::Unknown)?;
    let value = values.remove(id).ok_or(DecisionError::Storage)?;
    let row = rows.remove(index);

    let previous = read_config(directory)?;
    let contents = std::str::from_utf8(previous.as_deref().unwrap_or(DEFAULT_CONFIG.as_bytes()));
    let count = match decision {
        Decision::Approve => {
            let contents = contents.map_err(|_| DecisionError::Invalid)?;
            let replacement = match row.kind {
                Kind::Person => "[person]",
                Kind::Org => "[organization]",
                Kind::Place => "[place]",
                Kind::Other => "[publication site]",
            };
            let (candidate, count) = Sanitizer::approve_literal(contents, replacement, &value)
                .map_err(|_| DecisionError::Invalid)?;
            if let Some(candidate) = candidate {
                stage_config(directory, previous.as_deref(), &candidate)?;
            }
            count
        }
        Decision::Reject => {
            let mut rejected = read_rejected(directory)?;
            rejected.push(id.to_owned());
            if rejected.len() > CAPACITY {
                rejected.remove(0);
            }
            write_new(directory, REJECTED_NEXT, rejected.join("\n").as_bytes())?;
            // An invalid rule cannot prevent the operator from dismissing a suggestion.
            contents
                .ok()
                .and_then(|contents| Sanitizer::from_config(contents).ok())
                .map_or(0, |sanitizer| sanitizer.rule_summaries().len())
        }
    };
    commit(directory, &rows, &values)?;
    Ok(count)
}

/// Project only public metadata from the current, atomically replaced file.
pub(super) fn configured_rules(directory: &Path) -> Result<Vec<ConfiguredRule>, DecisionError> {
    let previous = read_config(directory)?;
    parse_rule_config(previous.as_deref()).map(|(_, summaries)| summaries)
}

pub(super) fn update_rule(
    directory: &Path,
    id: &str,
    action: RuleAction,
) -> Result<(), DecisionError> {
    if id.len() != 12
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(DecisionError::StaleRule);
    }

    fs::create_dir_all(directory)?;
    let _lock = lock(directory)?;
    recover(directory)?;
    let previous = read_config(directory)?;
    let (mut config, summaries) = parse_rule_config(previous.as_deref())?;
    let index = summaries
        .iter()
        .position(|rule| rule.id == id)
        .ok_or(DecisionError::StaleRule)?;
    let current = &summaries[index];
    let rules = config["rules"]
        .as_array_mut()
        .ok_or(DecisionError::Invalid)?;
    match action {
        RuleAction::Disable if current.enabled => rules[index]["enabled"] = Value::Bool(false),
        RuleAction::Enable if !current.enabled => {
            rules[index]
                .as_object_mut()
                .ok_or(DecisionError::Invalid)?
                .remove("enabled");
        }
        RuleAction::Delete => {
            rules.remove(index);
        }
        _ => return Ok(()),
    }
    let candidate = serde_json::to_string_pretty(&config).map_err(io::Error::other)?;
    Sanitizer::from_config(&candidate).map_err(|_| DecisionError::Invalid)?;
    stage_config(directory, previous.as_deref(), candidate.as_bytes())?;
    commit_staged(directory, CONFIG_JOURNAL).map_err(DecisionError::from)
}

fn parse_rule_config(
    previous: Option<&[u8]>,
) -> Result<(Value, Vec<ConfiguredRule>), DecisionError> {
    let contents = std::str::from_utf8(previous.unwrap_or(DEFAULT_CONFIG.as_bytes()))
        .map_err(|_| DecisionError::Invalid)?;
    Sanitizer::from_config(contents).map_err(|_| DecisionError::Invalid)?;
    let config: Value = serde_json::from_str(contents).map_err(|_| DecisionError::Invalid)?;
    let rules = config["rules"].as_array().ok_or(DecisionError::Invalid)?;
    let summaries = rules
        .iter()
        .map(|rule| {
            let placeholder = rule["replacement"]
                .as_str()
                .filter(|label| agent_browser_sanitizer::is_placeholder(label))
                .ok_or(DecisionError::Invalid)?;
            let mut canonical = rule.clone();
            canonical.sort_all_objects();
            let digest = Sha256::digest(serde_json::to_vec(&canonical).map_err(io::Error::other)?);
            Ok(ConfiguredRule {
                id: format!("{:x}", digest)[..12].to_owned(),
                placeholder: placeholder.to_owned(),
                pattern_count: rule["patterns"].as_array().map_or(0, Vec::len),
                domain_count: rule["domains"].as_array().map_or(0, Vec::len),
                enabled: rule["enabled"].as_bool().unwrap_or(true),
            })
        })
        .collect::<Result<_, DecisionError>>()?;
    Ok((config, summaries))
}

fn stage_config(directory: &Path, previous: Option<&[u8]>, candidate: &[u8]) -> io::Result<()> {
    if let Some(previous) = previous {
        write_new(directory, BACKUP_NEXT, previous)?;
    }
    write_new(directory, CONFIG_NEXT, candidate)
}

type PrivateValues = BTreeMap<String, String>;

fn read_pending(directory: &Path) -> io::Result<(Vec<Row>, PrivateValues)> {
    let rows = read_rows(directory)?;
    let values: PrivateValues = read(directory, PRIVATE)?
        .map(|bytes| serde_json::from_slice(&bytes))
        .transpose()?
        .unwrap_or_default();
    if rows.len() != values.len() || rows.iter().any(|row| !values.contains_key(&row.id)) {
        return Err(io::Error::other("inconsistent suggestion store"));
    }
    Ok((rows, values))
}

fn read_rejected(directory: &Path) -> io::Result<Vec<String>> {
    let bytes = read(directory, REJECTED)?.unwrap_or_default();
    let text = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
    let ids: Vec<_> = text.lines().map(str::to_owned).collect();
    if ids.len() > CAPACITY || ids.iter().any(|id| !valid_id(id)) {
        return Err(io::Error::other("invalid rejected suggestion IDs"));
    }
    Ok(ids)
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn read_config(directory: &Path) -> io::Result<Option<Vec<u8>>> {
    match secure_options().read(true).open(directory.join(CONFIG)) {
        Ok(mut file) => {
            if !file.metadata()?.is_file() {
                return Err(io::Error::other("invalid sanitizer config file"));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn commit(directory: &Path, rows: &[Row], values: &PrivateValues) -> io::Result<()> {
    let mut lines = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut lines, row)?;
        lines.push(b'\n');
    }
    write_new(directory, ROWS_NEXT, &lines)?;
    write_new(directory, PRIVATE_NEXT, &serde_json::to_vec(values)?)?;
    commit_staged(directory, JOURNAL)
}

fn commit_staged(directory: &Path, journal: &str) -> io::Result<()> {
    sync_dir(directory)?;
    write_new(directory, journal, b"")?;
    sync_dir(directory)?;
    recover(directory)
}

// Every queue reader and writer holds the same file lock. The marker commits
// staging. Decisions make the backup, config or rejection durable before the
// queue forgets the value, including when recovering interrupted renames.
fn recover(directory: &Path) -> io::Result<()> {
    let queue_pending = secure_file(directory, JOURNAL)?.is_some();
    let config_pending = secure_file(directory, CONFIG_JOURNAL)?.is_some();
    if queue_pending || config_pending {
        for (next, current) in [
            (BACKUP_NEXT, BACKUP),
            (CONFIG_NEXT, CONFIG),
            (REJECTED_NEXT, REJECTED),
        ] {
            if secure_file(directory, next)?.is_some() {
                fs::rename(directory.join(next), directory.join(current))?;
                sync_dir(directory)?;
            }
        }
        if queue_pending {
            for (next, current) in [(PRIVATE_NEXT, PRIVATE), (ROWS_NEXT, ROWS)] {
                if secure_file(directory, next)?.is_some() {
                    fs::rename(directory.join(next), directory.join(current))?;
                } else if secure_file(directory, current)?.is_none() {
                    return Err(io::Error::other("missing committed suggestion file"));
                }
            }
        }
        sync_dir(directory)?;
        fs::remove_file(directory.join(if queue_pending {
            JOURNAL
        } else {
            CONFIG_JOURNAL
        }))?;
        sync_dir(directory)
    } else {
        for name in [
            PRIVATE_NEXT,
            ROWS_NEXT,
            BACKUP_NEXT,
            CONFIG_NEXT,
            REJECTED_NEXT,
            ".sanitizer-suggestions.key-next",
        ] {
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
    fn sanitizer_suggestion_queue_approves_with_defaults_when_config_is_missing() {
        let directory = temp_dir();
        let directory = directory.as_ref();
        let findings = [Finding {
            kind: Kind::Person,
            value: "Example (Person)+".into(),
        }];
        record(directory, "example.test", &findings).unwrap();
        let id = rows(directory).unwrap().pop().unwrap().id;
        let count = decide(directory, &id, Decision::Approve).unwrap();
        assert!(rows(directory).unwrap().is_empty());
        assert!(!directory.join(BACKUP).exists());

        let config = read(directory, CONFIG).unwrap().unwrap();
        let config: serde_json::Value = serde_json::from_slice(&config).unwrap();
        let mut defaults: serde_json::Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        defaults["minimum_ocr_confidence"] =
            serde_json::json!(defaults["minimum_ocr_confidence"].as_f64().unwrap());
        let default_rules = defaults["rules"].as_array_mut().unwrap();
        for rule in default_rules.iter_mut() {
            let fields = rule.as_object_mut().unwrap();
            fields.entry("patterns").or_insert(serde_json::json!([]));
            fields.entry("domains").or_insert(serde_json::json!([]));
        }
        default_rules.push(serde_json::json!({
            "replacement": "[person]", "patterns": [r"(?i)Example \(Person\)\+"], "domains": [],
        }));
        assert_eq!(config, defaults);
        assert_eq!(
            Sanitizer::load(directory).unwrap().rule_summaries().len(),
            count
        );

        // A repeated approval consumes its row without rewriting identical rules.
        record(directory, "other.test", &findings).unwrap();
        let repeat_id = rows(directory).unwrap().pop().unwrap().id;
        assert_eq!(
            decide(directory, &repeat_id, Decision::Approve).unwrap(),
            count
        );
        assert!(!directory.join(BACKUP).exists());
        assert!(rows(directory).unwrap().is_empty());

        let previous = read(directory, CONFIG).unwrap().unwrap();
        let additional = [Finding {
            kind: Kind::Person,
            value: "Another Example".into(),
        }];
        record(directory, "other.test", &additional).unwrap();
        let additional_id = rows(directory).unwrap().pop().unwrap().id;
        assert_eq!(
            decide(directory, &additional_id, Decision::Approve).unwrap(),
            count
        );
        assert_eq!(read(directory, BACKUP).unwrap().unwrap(), previous);
        defaults["rules"]
            .as_array_mut()
            .unwrap()
            .last_mut()
            .unwrap()["patterns"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!("(?i)Another Example"));
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&read(directory, CONFIG).unwrap().unwrap())
                .unwrap(),
            defaults,
        );
    }

    #[test]
    fn sanitizer_rule_edits_preserve_named_sets_without_dashboard_rows() {
        let directory = temp_dir();
        let directory = directory.as_ref();
        let config = serde_json::json!({
            "minimum_ocr_confidence": 80,
            "rules": [{"replacement": "[place]", "patterns": ["Fixture Place"]}],
            "sets": [{
                "name": "private-fixture",
                "scope": {"title": {"value": "Fixture Notebook"}},
                "rules": [{"replacement": "[person]", "patterns": ["Synthetic Person"]}]
            }]
        });
        fs::write(directory.join(CONFIG), serde_json::to_vec(&config).unwrap()).unwrap();
        record(
            directory,
            "example.test",
            &[Finding {
                kind: Kind::Person,
                value: "Approved Fixture".into(),
            }],
        )
        .unwrap();
        let suggestion = rows(directory).unwrap().pop().unwrap();
        decide(directory, &suggestion.id, Decision::Approve).unwrap();
        let check_sets = || {
            let saved: Value =
                serde_json::from_slice(&fs::read(directory.join(CONFIG)).unwrap()).unwrap();
            assert_eq!(saved["sets"], config["sets"]);
        };
        check_sets();
        assert_eq!(configured_rules(directory).unwrap().len(), 2);
        for action in [RuleAction::Disable, RuleAction::Enable, RuleAction::Delete] {
            let rule = configured_rules(directory)
                .unwrap()
                .into_iter()
                .find(|rule| rule.placeholder == "[place]")
                .unwrap();
            update_rule(directory, &rule.id, action).unwrap();
            check_sets();
        }
        assert_eq!(configured_rules(directory).unwrap().len(), 1);
    }

    #[test]
    fn sanitizer_suggestion_queue_never_repeats_a_retained_rejection() {
        let directory = temp_dir();
        let directory = directory.as_ref();
        let findings = [Finding {
            kind: Kind::Person,
            value: "Example Person".into(),
        }];
        record(directory, "example.test", &findings).unwrap();
        let id = rows(directory).unwrap().pop().unwrap().id;
        decide(directory, &id, Decision::Reject).unwrap();
        assert!(rows(directory).unwrap().is_empty());
        assert_eq!(read(directory, PRIVATE).unwrap().unwrap(), b"{}");
        assert_eq!(read_rejected(directory).unwrap(), vec![id]);
        record(directory, "example.test", &findings).unwrap();
        assert!(rows(directory).unwrap().is_empty());
        record(directory, "other.test", &findings).unwrap();
        assert_eq!(rows(directory).unwrap().len(), 1);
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
