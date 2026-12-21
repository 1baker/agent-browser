//! Human-only terminal viewer for an already-running session stream.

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
    if options.iter().any(|arg| arg == "-h" || arg == "--help") {
        crate::output::print_command_help("stream view");
        return;
    }
    let options = Options::parse(options).unwrap_or_else(|error| {
        eprintln!("{error}. Use agent-browser stream view --help.");
        exit(2);
    });
    if !io::stdout().is_terminal() {
        eprintln!("stream view needs an interactive terminal");
        exit(2);
    }
    if std::env::vars_os().any(|(name, _)| {
        let name = name.as_encoded_bytes();
        name.starts_with(b"CODEX_") || name.starts_with(b"CLAUDE_CODE")
    }) {
        eprintln!("stream view is human-only and refuses agent-marked environments");
        exit(2);
    }
    if let Err(error) = platform_view(args, options) {
        // A stalled TTY can also own stderr. The Unix viewer reports a
        // blocked output through its bounded cleanup path.
        if error != BLOCKED {
            eprintln!("{error}");
        }
        exit(1);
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
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "stream view: could not start viewer".to_string())?;
    let result = runtime.block_on(unix::view(session, options));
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
