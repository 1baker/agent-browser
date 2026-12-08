//! Read-only classification of the workstation paths used at generation commit.

use super::{
    install_paths, parse_port, regular_stable_binary_sha256, stable_symlink_targets_equivalent,
    unit_adoption, workstation_root, InstallPaths, DEFAULT_DASHBOARD_PORT,
    WORKSTATION_GENERATION_UNITS,
};
use serde::Serialize;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

const EXPECTED_DIGEST_FLAG: &str = "--expected-stable-binary-sha256";

/// Dispatch the filesystem-only doctor before environment loading or any runtime dispatch.
pub(crate) fn run_if_requested(args: &[String]) -> bool {
    if !matches!(args, [install, doctor, ..] if install == "install" && doctor == "doctor")
        || !args[2..].iter().any(|arg| {
            arg == "--preflight"
                || arg == EXPECTED_DIGEST_FLAG
                || arg.starts_with("--expected-stable-binary-sha256=")
        })
    {
        return false;
    }
    if args[2..].iter().any(|arg| arg == "--help" || arg == "-h") {
        crate::output::print_command_help("install");
        return true;
    }

    let report = match parse_args(&args[2..]).and_then(|args| {
        Ok(report_stable_paths(
            &install_paths(&workstation_root()?),
            args.expected_digest.as_deref(),
            args.dashboard_port,
        ))
    }) {
        Ok(report) => serde_json::json!({
            "success": report.ready,
            "data": { "stablePathPreflight": report }
        }),
        Err(error) => serde_json::json!({"success": false, "error": error}),
    };
    println!("{report}");
    if report["success"] != true {
        std::process::exit(1);
    }
    true
}

#[derive(Debug)]
struct PreflightArgs {
    expected_digest: Option<String>,
    dashboard_port: u16,
}

fn parse_args(args: &[String]) -> Result<PreflightArgs, String> {
    let mut args = args.iter();
    let mut expected_digest = None;
    let mut dashboard_port = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--preflight" => {}
            "--json" => json = true,
            EXPECTED_DIGEST_FLAG if expected_digest.is_none() => {
                let digest = args
                    .next()
                    .ok_or_else(|| format!("{EXPECTED_DIGEST_FLAG} requires a SHA-256 digest"))?;
                if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    return Err(format!(
                        "{EXPECTED_DIGEST_FLAG} must be a 64-character SHA-256 digest"
                    ));
                }
                expected_digest = Some(digest.to_ascii_lowercase());
            }
            "--dashboard-port" if dashboard_port.is_none() => {
                dashboard_port = Some(parse_port(args.next(), "--dashboard-port")?);
            }
            _ => {
                return Err(format!(
                    "Unexpected or duplicate stable-path preflight argument: {arg}"
                ))
            }
        }
    }
    if !json {
        return Err("Stable-path preflight requires --json".into());
    }
    Ok(PreflightArgs {
        expected_digest,
        dashboard_port: dashboard_port.unwrap_or(DEFAULT_DASHBOARD_PORT),
    })
}

#[derive(Serialize)]
struct StablePathPreflight {
    ready: bool,
    paths: Vec<StablePathEntry>,
}

#[derive(Serialize)]
struct StablePathEntry {
    name: &'static str,
    path: PathBuf,
    #[serde(flatten)]
    classification: Classification,
}

#[derive(PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Classification {
    OkLink,
    AbsentWillLink,
    AdoptableRegular { sha256: String },
    Blocking { reason: &'static str },
}

fn report_stable_paths(
    paths: &InstallPaths,
    expected_binary_digest: Option<&str>,
    dashboard_port: u16,
) -> StablePathPreflight {
    let current = inspect_selector(paths);
    let selected = current.as_deref().ok();
    let mut entries = Vec::with_capacity(WORKSTATION_GENERATION_UNITS.len() + 2);
    entries.push(StablePathEntry {
        name: "binary",
        path: paths.binary.clone(),
        classification: classify_payload(
            &paths.binary,
            Path::new(unit_adoption::STABLE_BINARY_TARGET),
            selected.map(|id| paths.generations_dir.join(id).join("bin/agent-browser")),
            || {
                let Some(expected) = expected_binary_digest else {
                    return Ok(None);
                };
                Ok(regular_stable_binary_sha256(&paths.binary)?
                    .filter(|observed| observed == expected))
            },
        ),
    });
    for name in WORKSTATION_GENERATION_UNITS {
        let unit = paths.unit_dir.join(name);
        entries.push(StablePathEntry {
            name,
            classification: classify_payload(
                &unit,
                &unit_adoption::stable_unit_target(name),
                selected.map(|id| paths.generations_dir.join(id).join("units").join(name)),
                || {
                    unit_adoption::recognized_regular_unit_sha256(
                        paths,
                        name,
                        selected,
                        dashboard_port,
                    )
                },
            ),
            path: unit,
        });
    }
    entries.push(StablePathEntry {
        name: "current",
        path: paths.current_selector.clone(),
        classification: match current {
            Ok(_) => Classification::OkLink,
            Err(reason) => Classification::Blocking { reason },
        },
    });

    StablePathPreflight {
        ready: entries
            .iter()
            .all(|entry| !matches!(entry.classification, Classification::Blocking { .. })),
        paths: entries,
    }
}

fn inspect_selector(paths: &InstallPaths) -> Result<String, &'static str> {
    let metadata = metadata(&paths.current_selector)?.ok_or("missing")?;
    if !metadata.is_symlink() {
        return Err("selector_not_symlink");
    }
    let target = fs::read_link(&paths.current_selector).map_err(|_| "link_unreadable")?;
    let mut components = target.components();
    let (Some(Component::Normal(prefix)), Some(Component::Normal(id)), None) =
        (components.next(), components.next(), components.next())
    else {
        return Err("unexpected_target");
    };
    let Some(id) = id.to_str().filter(|_| prefix == "generations") else {
        return Err("unexpected_target");
    };
    if !fs::symlink_metadata(&paths.generations_dir).is_ok_and(|metadata| metadata.is_dir())
        || !fs::symlink_metadata(paths.generations_dir.join(id))
            .is_ok_and(|metadata| metadata.is_dir())
    {
        return Err("generation_target_unavailable");
    }
    Ok(id.to_owned())
}

fn classify_payload(
    path: &Path,
    expected_target: &Path,
    selected_payload: Option<PathBuf>,
    regular_proof: impl FnOnce() -> Result<Option<String>, String>,
) -> Classification {
    let state = metadata(path).and_then(|metadata| {
        let Some(metadata) = metadata else {
            return Ok(Classification::AbsentWillLink);
        };
        if metadata.is_symlink() {
            let target = fs::read_link(path).map_err(|_| "link_unreadable")?;
            if target != expected_target
                && !stable_symlink_targets_equivalent(path, &target, expected_target)
            {
                return Err("unexpected_target");
            }
            let selected_payload = selected_payload.ok_or("selector_unavailable")?;
            if !fs::symlink_metadata(selected_payload).is_ok_and(|metadata| metadata.is_file()) {
                return Err("link_target_unavailable");
            }
            return Ok(Classification::OkLink);
        }
        if metadata.is_file() {
            return match regular_proof() {
                Ok(Some(sha256)) => Ok(Classification::AdoptableRegular { sha256 }),
                Ok(None) => Err("regular_unverified"),
                Err(_) => Err("regular_unreadable"),
            };
        }
        Err("unsupported_file_type")
    });
    state.unwrap_or_else(|reason| Classification::Blocking { reason })
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("metadata_unreadable"),
    }
}
