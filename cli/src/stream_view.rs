//! Human-only terminal viewers for an existing session stream or local X display.

use std::io::{self, IsTerminal};
use std::process::exit;
use std::time::Duration;

const BLOCKED: &str = "terminal output blocked";

/// The terminal lookup reports only these codes across the daemon boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LookupFailure {
    LaneAbsent,
    StreamAbsent,
    StreamShuttingDown,
    LookupUnavailable,
    RetainedOwnerUnavailable,
    RetainedLaneMismatch,
    RetainedTargetUnavailable,
    RetainedTargetChanged,
    RetainedStoreUnavailable,
    GuardUnavailable,
    Transport,
    Auth,
    TicketInvalid,
    ResponseInvalid,
}

impl LookupFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::LaneAbsent => "lane_absent",
            Self::StreamAbsent => "stream_absent",
            Self::StreamShuttingDown => "stream_shutting_down",
            Self::LookupUnavailable => "lookup_unavailable",
            Self::RetainedOwnerUnavailable => "retained_owner_unavailable",
            Self::RetainedLaneMismatch => "retained_lane_mismatch",
            Self::RetainedTargetUnavailable => "retained_target_unavailable",
            Self::RetainedTargetChanged => "retained_target_changed",
            Self::RetainedStoreUnavailable => "retained_store_unavailable",
            Self::GuardUnavailable => "guard_unavailable",
            Self::Transport => "transport",
            Self::Auth => "auth",
            Self::TicketInvalid => "ticket_invalid",
            Self::ResponseInvalid => "response_invalid",
        }
    }

    #[cfg(unix)]
    fn from_peer(code: &str) -> Self {
        use serde::de::value::{Error, StrDeserializer};

        <Self as serde::Deserialize>::deserialize(StrDeserializer::<Error>::new(code))
            .unwrap_or(Self::ResponseInvalid)
    }
}

#[cfg(unix)]
impl std::fmt::Display for LookupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "stream view: {}", self.code())
    }
}

struct Options {
    fps: u64,
    // Only desktop capture expires displayed frames. Stream accepts the flag for compatibility.
    stale: Duration,
    cell: (u16, u16),
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, &'static str> {
        fn number(input: &str, min: u64, max: u64) -> Option<u64> {
            input
                .parse::<u64>()
                .ok()
                .filter(|n| (min..=max).contains(n))
        }

        let mut options = Self {
            fps: 5,
            stale: Duration::from_millis(1500),
            cell: (10, 20),
        };
        let mut pairs = args.chunks_exact(2);
        for pair in &mut pairs {
            let value = pair[1].as_str();
            match pair[0].as_str() {
                "--fps" => options.fps = number(value, 1, 15).ok_or("--fps must be 1–15")?,
                "--stale-ms" => {
                    options.stale = Duration::from_millis(
                        number(value, 250, 5000).ok_or("--stale-ms must be 250–5000")?,
                    );
                }
                "--cell-px" => {
                    let dimensions = value.split_once('x').and_then(|(w, h)| {
                        Some((number(w, 4, 64)? as u16, number(h, 4, 64)? as u16))
                    });
                    options.cell = dimensions.ok_or("--cell-px must be WxH, each 4–64")?;
                }
                _ => return Err("unknown stream view option"),
            }
        }
        if !pairs.remainder().is_empty() {
            return Err("missing stream view option value");
        }
        Ok(options)
    }
}

pub(crate) fn run(args: &[String], options: &[String]) {
    run_view("stream view", options, Options::parse, |options| {
        platform_view(args, options)
    });
}

pub(crate) fn run_desktop(options: &[String]) {
    run_view(
        "desktop view",
        options,
        DesktopOptions::parse,
        |(desktop, options)| {
            #[cfg(unix)]
            {
                viewer_runtime("desktop view", unix::desktop_view(desktop, options))
            }
            #[cfg(not(unix))]
            {
                let _ = (desktop.display, desktop.authority, desktop.input, options);
                Err("desktop_view_requires_unix".into())
            }
        },
    );
}

fn run_view<T>(
    command: &str,
    args: &[String],
    parse: impl FnOnce(&[String]) -> Result<T, &'static str>,
    view: impl FnOnce(T) -> Result<(), String>,
) {
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        crate::output::print_command_help(command);
        return;
    }
    let options = parse(args).unwrap_or_else(|error| {
        eprintln!("{error}. Use agent-browser {command} --help.");
        exit(2);
    });
    if !io::stdout().is_terminal() {
        eprintln!("{command} needs an interactive terminal");
        exit(2);
    }
    if std::env::vars_os().any(|(name, _)| {
        let name = name.as_encoded_bytes();
        name.starts_with(b"CODEX_") || name.starts_with(b"CLAUDE_CODE")
    }) {
        eprintln!("{command} is human-only and refuses agent-marked environments");
        exit(2);
    }
    if let Err(error) = view(options) {
        // A stalled TTY can also own stderr. The Unix viewer reports a
        // blocked output through its bounded cleanup path.
        if error != BLOCKED {
            eprintln!("{error}");
        }
        exit(1);
    }
}

#[derive(Clone)]
struct DesktopOptions {
    display: u16,
    authority: std::path::PathBuf,
    input: bool,
}

impl DesktopOptions {
    fn parse(args: &[String]) -> Result<(Self, Options), &'static str> {
        let mut display = None;
        let mut authority = None;
        let mut viewer = Vec::new();
        let mut input = false;
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            if flag == "--input" {
                if std::mem::replace(&mut input, true) {
                    return Err("desktop_view_duplicate_input");
                }
                continue;
            }
            let value = args.next().ok_or_else(|| match flag.as_str() {
                "--display" => "desktop_view_display_required",
                "--xauthority" => "desktop_view_xauthority_required",
                _ => "desktop_view_missing_option_value",
            })?;
            match flag.as_str() {
                "--display" if display.is_none() => display = Some(Self::parse_display(value)?),
                "--xauthority" if authority.is_none() && !value.is_empty() => {
                    authority = Some(value.into());
                }
                "--display" => return Err("desktop_view_duplicate_display"),
                "--xauthority" if value.is_empty() => {
                    return Err("desktop_view_xauthority_required")
                }
                "--xauthority" => return Err("desktop_view_duplicate_xauthority"),
                "--fps" | "--stale-ms" | "--cell-px" => {
                    viewer.extend([flag.clone(), value.clone()]);
                }
                _ => return Err("desktop_view_unknown_option"),
            }
        }
        let desktop = Self {
            display: display.ok_or("desktop_view_display_required")?,
            authority: authority.ok_or("desktop_view_xauthority_required")?,
            input,
        };
        Ok((desktop, Options::parse(&viewer)?))
    }

    fn parse_display(value: &str) -> Result<u16, &'static str> {
        const INVALID: &str = "desktop_view_invalid_display";
        let digits = value.strip_prefix(':').ok_or(INVALID)?;
        if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(INVALID);
        }
        digits
            .parse::<u16>()
            .ok()
            .filter(|n| *n <= 9999)
            .ok_or(INVALID)
    }
}

#[cfg(not(unix))]
fn platform_view(_: &[String], options: Options) -> Result<(), String> {
    let _ = (options.fps, options.stale, options.cell);
    Err("stream view requires a Unix Sixel terminal".into())
}

#[cfg(unix)]
fn platform_view(args: &[String], options: Options) -> Result<(), String> {
    // Resolve the same session defaults without loading the service state store.
    crate::agent_env::load_env_file()?;
    let config = crate::flags::load_config(args)?;
    let session = args
        .windows(2)
        .rfind(|pair| pair[0] == "--session")
        .map(|pair| pair[1].clone())
        .or_else(|| std::env::var("AGENT_BROWSER_SESSION").ok())
        .or(config.session)
        .unwrap_or_else(|| "default".into());
    if !crate::validation::is_valid_session_name(&session) {
        return Err("stream view: invalid session name".into());
    }
    viewer_runtime("stream view", unix::view(session, options))
}

#[cfg(unix)]
fn viewer_runtime(
    command: &str,
    view: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| format!("{command}: could not start viewer"))?;
    let result = runtime.block_on(view);
    runtime.shutdown_background();
    result
}

#[cfg(unix)]
mod unix;
#[cfg(all(unix, test))]
pub(crate) use unix::viewer_request;

#[cfg(test)]
mod tests {
    use super::Options;

    #[test]
    fn stream_view_flag_bounds() {
        for args in [
            ["--fps", "1", "--stale-ms", "250", "--cell-px", "4x4"],
            ["--fps", "15", "--stale-ms", "5000", "--cell-px", "64x64"],
        ] {
            assert!(Options::parse(&args.map(String::from)).is_ok());
        }
        for args in [
            ["--fps", "0"],
            ["--fps", "16"],
            ["--stale-ms", "249"],
            ["--stale-ms", "5001"],
            ["--cell-px", "3x20"],
            ["--cell-px", "10x65"],
        ] {
            assert!(Options::parse(&args.map(String::from)).is_err(), "{args:?}");
        }
    }
}

#[cfg(test)]
mod desktop_tests {
    use super::*;

    #[test]
    fn stream_view_desktop_input_flag_is_valueless_unique_and_desktop_only() {
        let required = ["--display", ":4", "--xauthority", "authority"];
        for index in [0, 2, 4] {
            let mut args: Vec<_> = required.iter().map(ToString::to_string).collect();
            args.insert(index, "--input".into());
            assert!(DesktopOptions::parse(&args).unwrap().0.input);
            args.push("--input".into());
            assert_eq!(
                DesktopOptions::parse(&args).err(),
                Some("desktop_view_duplicate_input")
            );
        }
        assert!(Options::parse(&["--input".into()]).is_err());
    }

    #[test]
    fn x11_desktop_view_display_and_options() {
        for (argument, number) in [(":0", 0), (":0042", 42), (":9999", 9999)] {
            assert_eq!(DesktopOptions::parse_display(argument), Ok(number));
        }
        for argument in [
            "",
            ":",
            ":10000",
            ":4.1",
            "localhost:4",
            "unix:4",
            "tcp/:4",
            " :4",
            ":4 ",
            ":+4",
            ":٤",
        ] {
            assert_eq!(
                DesktopOptions::parse_display(argument),
                Err("desktop_view_invalid_display"),
                "{argument:?}"
            );
        }
        let parse = |args: &[&str]| {
            DesktopOptions::parse(&args.iter().map(ToString::to_string).collect::<Vec<_>>())
        };
        assert_eq!(
            parse(&["--display", ":4"]).err(),
            Some("desktop_view_xauthority_required")
        );
        assert_eq!(
            parse(&[
                "--display",
                ":4",
                "--xauthority",
                "authority",
                "--fps",
                "16"
            ])
            .err(),
            Some("--fps must be 1–15")
        );
        let (desktop, options) = parse(&[
            "--display",
            ":4",
            "--xauthority",
            "authority",
            "--fps",
            "15",
            "--stale-ms",
            "250",
            "--cell-px",
            "4x64",
        ])
        .unwrap();
        assert_eq!(desktop.display, 4);
        assert_eq!(desktop.authority, std::path::Path::new("authority"));
        assert_eq!(
            (options.fps, options.stale, options.cell),
            (15, Duration::from_millis(250), (4, 64))
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/support/view_x11.rs"]
mod view_x11;
