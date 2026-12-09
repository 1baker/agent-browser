//! Observation-only entry point for the operator-selected cold launch scenario.
use super::*;
use crate::runtime_adoption::{RuntimeAdmissionDrain, UpgradeTransaction, UpgradeTransactionState};
use serde_json::json;

const SCHEMA: &str = "ab.preflight.v1";

struct Request {
    id: String,
    revision: u64,
    profile: String,
}

impl Request {
    fn parse(args: impl Iterator<Item = String>) -> Option<Self> {
        let mut options = std::collections::BTreeMap::new();
        let mut json = false;
        let mut args = args;
        while let Some(flag) = args.next() {
            if flag == "--json" && !json {
                json = true;
                continue;
            }
            if !matches!(
                flag.as_str(),
                "--transaction"
                    | "--expected-revision"
                    | "--route-profile"
                    | "--session"
                    | "--scenario"
            ) {
                return None;
            }
            if options.insert(flag, args.next()?).is_some() {
                return None;
            }
        }
        if !json || options.remove("--scenario")?.as_str() != "cold-local" {
            return None;
        }
        let id = options.remove("--transaction")?;
        if !valid_id(&id) {
            return None;
        }
        let profile = options.remove("--route-profile")?;
        agent_browser_lease_authority::validate_runtime_profile_name(&profile).ok()?;
        if !crate::validation::is_valid_session_name(&options.remove("--session")?) {
            return None;
        }
        Some(Self {
            id,
            revision: options.remove("--expected-revision")?.parse().ok()?,
            profile,
        })
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("upgrade-")
        .and_then(|raw| uuid::Uuid::parse_str(raw).ok())
        .is_some_and(|uuid| id == format!("upgrade-{uuid}"))
}

pub(crate) fn run() -> ! {
    if !cfg!(target_os = "linux") {
        std::process::exit(64);
    }
    let args: Option<Vec<_>> = env::args_os()
        .skip(4)
        .map(|argument| argument.into_string().ok())
        .collect();
    let Some(request) = args.and_then(|args| Request::parse(args.into_iter())) else {
        std::process::exit(64);
    };
    let (status, value) = response(evaluate(&request));
    println!("{value}");
    std::process::exit(status);
}

fn response(result: Result<Value, (i32, &'static str)>) -> (i32, Value) {
    match result {
        Ok(value) => (0, value),
        Err((status, reason)) => (
            status,
            json!({
                "schema": SCHEMA,
                "error": if status == 2 { "state_mismatch" } else { "state_unstable" },
                "reason": reason,
            }),
        ),
    }
}

fn evaluate(request: &Request) -> Result<Value, (i32, &'static str)> {
    let root = workstation_root().map_err(|_| (2, "workstation_root_unavailable"))?;
    let proc_root = if cfg!(debug_assertions) {
        env::var_os("AGENT_BROWSER_PREFLIGHT_PROC_ROOT").map(PathBuf::from)
    } else {
        None
    }
    .unwrap_or_else(|| PathBuf::from("/proc"));
    evaluate_in(request, &root, &proc_root, |support_root| {
        crate::native::guarded_broker::private_receiver::preflight::observe(
            &request.profile,
            &proc_root,
            support_root,
        )
    })
}

fn evaluate_in(
    request: &Request,
    root: &Path,
    proc_root: &Path,
    observe: impl FnOnce(&Path) -> (Vec<Value>, Option<Value>, Option<String>),
) -> Result<Value, (i32, &'static str)> {
    let transaction_path = transaction_path(root, &request.id);
    let drain_path = root.join(".agent-browser/runtime-adoption/admission-drain.json");
    let transaction_bytes =
        snapshot(&transaction_path).map_err(|_| (2, "transaction_unreadable"))?;
    let drain_bytes = snapshot(&drain_path).map_err(|_| (2, "drain_unreadable"))?;
    let transaction: UpgradeTransaction = serde_json::from_slice(&transaction_bytes.contents)
        .map_err(|_| (2, "transaction_invalid"))?;
    let drain: RuntimeAdmissionDrain =
        serde_json::from_slice(&drain_bytes.contents).map_err(|_| (2, "drain_invalid"))?;

    if transaction.transaction_id != request.id {
        return Err((2, "transaction_id_mismatch"));
    }
    if transaction.revision != request.revision {
        return Err((2, "transaction_revision_mismatch"));
    }
    if transaction.state != UpgradeTransactionState::OperatorRecoveryRequired {
        return Err((2, "transaction_phase_mismatch"));
    }
    if drain.transaction_id != request.id
        || drain.candidate_generation_id != transaction.candidate_generation_id
        || drain.transaction_revision > transaction.revision
    {
        return Err((2, "drain_transaction_mismatch"));
    }

    let paths = install_paths(root);
    let (_, command_env, _) = resolve_workstation_reconcile_inputs(&paths, Some(&transaction))
        .map_err(|_| (2, "reconcile_inputs_unavailable"))?;
    let socket = command_env
        .iter()
        .find_map(|(key, value)| (key == "AGENT_BROWSER_SOCKET_DIR").then_some(value.as_str()));
    let (checks, first_refusal, umask) = observe(&paths.support_dir);
    let host = observe_runtime_host(proc_root, socket, &drain);
    if !still_matches(&transaction_path, &transaction_bytes)
        || !still_matches(&drain_path, &drain_bytes)
    {
        return Err((3, "observation_inputs_changed"));
    }
    Ok(json!({
        "schema": SCHEMA,
        "transactionId": request.id,
        "expectedRevision": request.revision,
        "drainRevision": drain.transaction_revision,
        "evaluates": {
            "source": format!("main@{}", option_env!("AGENT_BROWSER_BUILD_SOURCE_REVISION").unwrap_or("unknown")),
            "candidateSource": "1802319531c0",
            "parityBasis": option_env!("AGENT_BROWSER_PREFLIGHT_PARITY_BASIS").unwrap_or("unverified"),
        },
        "checks": checks,
        "firstRefusal": first_refusal,
        "runtimeHost": host.runtime,
        "scenario": {
            "name": "cold_unscoped_local_launch",
            "basis": "operator_selected",
            "hostEvidence": host.children,
        },
        "scenarioConsistentWithHost": host.scenario_consistency,
        "umask": umask,
        "consistency": "stable",
        "observation": "sequence_not_snapshot",
    }))
}

#[derive(PartialEq, Eq)]
struct InputSnapshot {
    contents: Vec<u8>,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn snapshot(path: &Path) -> io::Result<InputSnapshot> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected_regular_file",
        ));
    }
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    Ok(InputSnapshot {
        contents,
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        identity,
    })
}

fn still_matches(path: &Path, expected: &InputSnapshot) -> bool {
    snapshot(path).is_ok_and(|actual| &actual == expected)
}

struct HostObservation {
    runtime: Value,
    children: Value,
    scenario_consistency: &'static str,
}

fn observe_runtime_host(
    root: &Path,
    socket: Option<&str>,
    drain: &RuntimeAdmissionDrain,
) -> HostObservation {
    #[cfg(target_os = "linux")]
    {
        use crate::runtime_adoption::{
            RUNTIME_ADMISSION_TRANSACTION_ID_ENV, RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV,
        };
        use std::os::unix::fs::MetadataExt;
        let mut uncertain = false;
        let mut matches = Vec::new();
        if let (Some(socket), Ok(entries)) = (socket, fs::read_dir(root)) {
            for entry in entries {
                let Ok(entry) = entry else {
                    uncertain = true;
                    continue;
                };
                if entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                    .is_none()
                {
                    continue;
                }
                let dir = entry.path();
                match fs::symlink_metadata(&dir) {
                    Ok(metadata)
                        if metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() } => {}
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(_) => {
                        uncertain = true;
                        continue;
                    }
                }
                let Ok(bytes) = fs::read(dir.join("environ")) else {
                    uncertain = true;
                    continue;
                };
                let env_value = |key: &str| {
                    bytes
                        .split(|byte| *byte == 0)
                        .find_map(|part| part.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
                };
                if env_value("AGENT_BROWSER_SOCKET_DIR") != Some(socket.as_bytes()) {
                    continue;
                }
                let id_matches = env_value(RUNTIME_ADMISSION_TRANSACTION_ID_ENV)
                    .and_then(|value| std::str::from_utf8(value).ok())
                    .filter(|value| valid_id(value))
                    .map(|id| id == drain.transaction_id);
                let revision = env_value(RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV)
                    .and_then(|value| std::str::from_utf8(value).ok())
                    .and_then(|value| value.parse::<u64>().ok());
                matches.push((dir, id_matches, revision));
            }
            if let [(dir, id_matches, revision)] = matches.as_slice() {
                let (count, browser) = observe_children(root, dir);
                return host_observation(
                    "env_match_unverified",
                    *id_matches,
                    *revision,
                    id_matches
                        .zip(*revision)
                        .map(|(id, rev)| id && rev == drain.transaction_revision),
                    count,
                    browser,
                );
            }
            let correlation = if matches.len() > 1 {
                "ambiguous"
            } else if uncertain {
                "unknown"
            } else {
                "none"
            };
            return host_observation(correlation, None, None, None, None, None);
        }
    }
    let _ = (root, socket, drain);
    host_observation("unknown", None, None, None, None, None)
}

fn evidence(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "true",
        Some(false) => "false",
        None => "unknown",
    }
}

fn host_observation(
    correlation: &str,
    id: Option<bool>,
    revision: Option<u64>,
    drain: Option<bool>,
    count: Option<usize>,
    browser: Option<bool>,
) -> HostObservation {
    HostObservation {
        runtime: json!({
            "correlation": correlation,
            "envTransactionIdMatches": evidence(id),
            "envRevision": revision,
            "matchesDrain": evidence(drain),
        }),
        children: json!({
            "childProcessCount": count,
            "browserChildPresent": browser.map(Value::Bool).unwrap_or(json!("unknown")),
        }),
        scenario_consistency: evidence(browser.map(|present| !present)),
    }
}

#[cfg(target_os = "linux")]
fn observe_children(root: &Path, host: &Path) -> (Option<usize>, Option<bool>) {
    let children = (|| {
        let mut children = std::collections::BTreeSet::new();
        for thread in fs::read_dir(host.join("task")).ok()? {
            let children_file = thread.ok()?.path().join("children");
            let list = fs::read_to_string(children_file).ok()?;
            for pid in list.split_whitespace() {
                children.insert(pid.parse::<u32>().ok()?);
            }
        }
        Some(children)
    })();
    let Some(children) = children else {
        return (None, None);
    };
    let mut uncertain = false;
    for pid in &children {
        let process = root.join(pid.to_string());
        let comm = fs::read_to_string(process.join("comm")).ok();
        let executable = fs::read_link(process.join("exe")).ok();
        let browser = |name: &str| {
            matches!(
                name,
                "chrome"
                    | "google-chrome"
                    | "google-chrome-stable"
                    | "chromium"
                    | "chromium-browser"
                    | "brave-browser"
                    | "brave-browser-stable"
            )
        };
        if comm.as_deref().is_some_and(|name| browser(name.trim()))
            || executable
                .as_deref()
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .is_some_and(browser)
        {
            return (Some(children.len()), Some(true));
        }
        uncertain |= comm.is_none() && executable.is_none();
    }
    (Some(children.len()), (!uncertain).then_some(false))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const ID: &str = "upgrade-00000000-0000-4000-8000-000000000001";

    #[test]
    fn preflight_input_change_discards_observations() {
        let root =
            std::env::temp_dir().join(format!("ab-preflight-stability-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let path = super::transaction_path(&root, ID);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let transaction: UpgradeTransaction = serde_json::from_value(json!({
            "schemaVersion": "agent-browser.upgrade-transaction.v1",
            "transactionId": ID,
            "requestedBy": "fixture",
            "candidateGenerationId": "fixture",
            "candidateBinarySha256": "fixture",
            "candidateSupportManifestSha256": "fixture",
            "runtimeMigrations": [],
            "state": "operator_recovery_required",
            "revision": 13,
            "checkpoints": []
        }))
        .unwrap();
        fs::write(&path, serde_json::to_vec(&transaction).unwrap()).unwrap();
        fs::write(
            root.join(".agent-browser/runtime-adoption/admission-drain.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": "agent-browser.runtime-admission-drain.v1",
                "transactionId": ID,
                "candidateGenerationId": "fixture",
                "transactionRevision": 13,
                "recordedAt": "2026-12-08T00:00:00Z",
            }))
            .unwrap(),
        )
        .unwrap();
        let request = Request {
            id: ID.to_owned(),
            revision: 13,
            profile: "fixture".to_owned(),
        };
        let (socket, reconcile_env, _) =
            resolve_workstation_reconcile_inputs(&install_paths(&root), Some(&transaction))
                .unwrap();
        let socket = socket.unwrap();
        assert!(reconcile_env.contains(&(
            "AGENT_BROWSER_SOCKET_DIR".to_owned(),
            socket.display().to_string()
        )));
        assert!(reconcile_env.contains(&(
            crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_ID_ENV.to_owned(),
            ID.to_owned()
        )));
        assert!(reconcile_env.contains(&(
            crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV.to_owned(),
            "13".to_owned()
        )));
        let host = root.join("proc/200");
        fs::create_dir_all(host.join("task/200")).unwrap();
        fs::write(host.join("task/200/children"), "").unwrap();
        fs::write(
            host.join("environ"),
            format!(
                "AGENT_BROWSER_SOCKET_DIR={}\0{}={ID}\0{}=13\0",
                socket.display(),
                crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_ID_ENV,
                crate::runtime_adoption::RUNTIME_ADMISSION_TRANSACTION_REVISION_ENV,
            ),
        )
        .unwrap();
        let stable = evaluate_in(&request, &root, &root.join("proc"), |_| {
            (Vec::new(), None, None)
        })
        .unwrap();
        assert_eq!(stable["runtimeHost"]["matchesDrain"], "true");
        assert_eq!(stable["scenarioConsistentWithHost"], "true");
        let result = evaluate_in(&request, &root, &root.join("proc"), |_| {
            let mut changed = transaction;
            changed.revision += 1;
            fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
            (
                vec![json!({"privateFixtureCheck":true})],
                None,
                Some("0077".to_owned()),
            )
        });
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            response(result),
            (
                3,
                json!({
                    "schema": SCHEMA, "error": "state_unstable", "reason": "observation_inputs_changed"
                })
            )
        );
    }
}
