use agent_browser_sanitizer::Sanitizer;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const MAX_TEXT_BYTES: u64 = 1024 * 1024;

#[derive(Default)]
struct Options {
    rules: Option<PathBuf>,
    json: bool,
    paths: Vec<PathBuf>,
}

impl Options {
    fn parse(args: impl Iterator<Item = OsString>) -> Result<Option<Self>, &'static str> {
        let mut args = args.peekable();
        let command = args.next();
        if command.as_deref().is_some_and(is_help) {
            return Ok(None);
        }
        if command.as_deref() != Some(OsStr::new("audit")) {
            return Err("expected sanitize audit");
        }
        let mut options = Self::default();
        while let Some(arg) = args.next() {
            match arg.to_str() {
                Some("-h" | "--help") => return Ok(None),
                Some("--rules") => {
                    if options.rules.is_some()
                        || args
                            .peek()
                            .is_none_or(|value| value.to_string_lossy().starts_with('-'))
                    {
                        return Err("--rules requires one file");
                    }
                    options.rules = args.next().map(PathBuf::from);
                }
                Some("--json") => options.json = true,
                Some("--") => {
                    options.paths.extend(args.map(PathBuf::from));
                    break;
                }
                _ if arg.to_string_lossy().starts_with('-') => return Err("unknown audit option"),
                _ => options.paths.push(PathBuf::from(arg)),
            }
        }
        if options.paths.is_empty() {
            return Err("provide at least one file or directory");
        }
        Ok(Some(options))
    }
}

fn is_help(arg: &OsStr) -> bool {
    arg == "-h" || arg == "--help"
}

/// Run a local, read-only command without initializing a browser session.
pub(crate) fn run(args: impl Iterator<Item = OsString>) -> i32 {
    let options = match Options::parse(args) {
        Ok(Some(options)) => options,
        Ok(None) => {
            crate::output::print_command_help("sanitize");
            return 0;
        }
        Err(error) => {
            eprintln!("sanitize audit: {error}");
            return 2;
        }
    };
    let sanitizer = match options.rules {
        Some(path) => read_rules(&path)
            .map_err(|_| "cannot read sanitizer rules")
            .and_then(|contents| {
                Sanitizer::from_config(&contents).map_err(|_| "invalid sanitizer rules")
            })
            .map(std::sync::Arc::new),
        None => {
            crate::native::observation_sanitizer::load().map_err(|_| "cannot load sanitizer rules")
        }
    };
    let sanitizer = match sanitizer {
        Ok(sanitizer) => sanitizer,
        Err(error) => {
            eprintln!("sanitize audit: {error}");
            return 2;
        }
    };
    let mut audit = Audit {
        sanitizer: &sanitizer,
        json: options.json,
        counts: BTreeMap::new(),
        had_error: false,
    };
    let mut stdout = io::stdout().lock();
    for path in options.paths {
        // Components remove trailing separators, which can otherwise cause
        // symlink_metadata to resolve a directory link.
        let path: PathBuf = path.components().collect();
        if let Err(error) = audit.walk(&path, &mut stdout) {
            audit.error(&path, &error);
        }
    }
    if stdout.flush().is_err() {
        audit.had_error = true;
        eprintln!("sanitize audit: cannot write findings");
    }
    audit.summarize()
}

struct Audit<'a> {
    sanitizer: &'a Sanitizer,
    json: bool,
    counts: BTreeMap<String, usize>,
    had_error: bool,
}

impl Audit<'_> {
    fn walk(&mut self, root: &Path, stdout: &mut impl Write) -> io::Result<()> {
        if has_link_ancestor(root)? {
            self.skip(root, "symbolic link in path");
            return Ok(());
        }
        let mut paths = vec![root.to_owned()];
        while let Some(path) = paths.pop() {
            let result = self.visit(&path, &mut paths, stdout);
            if let Err(error) = result {
                self.error(&path, &error);
            }
        }
        Ok(())
    }

    fn visit(
        &mut self,
        path: &Path,
        paths: &mut Vec<PathBuf>,
        stdout: &mut impl Write,
    ) -> io::Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        if metadata.is_symlink() {
            self.skip(path, "symbolic link");
        } else if metadata.is_dir() {
            let mut children = fs::read_dir(path)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<Vec<_>>>()?;
            children.sort_unstable();
            paths.extend(children.into_iter().rev());
        } else if !metadata.is_file() {
            self.skip(path, "not a regular file");
        } else if metadata.len() > MAX_TEXT_BYTES {
            self.skip(path, "over 1 MiB");
        } else {
            self.audit_file(path, stdout)?;
        }
        Ok(())
    }

    fn audit_file(&mut self, path: &Path, stdout: &mut impl Write) -> io::Result<()> {
        let file = open_file(path)?;
        let mut bytes = Vec::new();
        file.take(MAX_TEXT_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_TEXT_BYTES {
            self.skip(path, "over 1 MiB");
            return Ok(());
        }
        let text = match std::str::from_utf8(&bytes) {
            Ok(text) if !bytes.contains(&0) => text,
            _ => {
                self.skip(path, "binary or non-UTF-8");
                return Ok(());
            }
        };
        let findings = self.sanitizer.audit_text(text);
        if findings.is_empty() {
            return Ok(());
        }
        let path = self.safe_path(path);
        for finding in findings {
            if self.json {
                let record = serde_json::json!({
                    "path": path,
                    "line": finding.line,
                    "column": finding.column,
                    "rule": finding.rule,
                    "length": finding.length,
                });
                writeln!(stdout, "{record}")?;
            } else {
                writeln!(
                    stdout,
                    "{}:{}:{}  {}  ({} chars)",
                    escape_controls(&path),
                    finding.line,
                    finding.column,
                    finding.rule,
                    finding.length
                )?;
            }
            *self.counts.entry(finding.rule).or_default() += 1;
        }
        Ok(())
    }

    fn safe_path(&self, path: &Path) -> String {
        self.sanitizer.sanitize_text(&path.to_string_lossy())
    }

    fn skip(&self, path: &Path, reason: &str) {
        eprintln!("skip {}: {reason}", escape_controls(&self.safe_path(path)));
    }

    fn error(&mut self, path: &Path, error: &io::Error) {
        self.had_error = true;
        eprintln!(
            "error {}: {}",
            escape_controls(&self.safe_path(path)),
            error.kind()
        );
    }

    fn summarize(self) -> i32 {
        if self.counts.is_empty() {
            eprintln!("summary: 0 findings");
        } else {
            for (rule, count) in &self.counts {
                eprintln!("summary: {rule} {count}");
            }
        }
        if self.had_error {
            2
        } else {
            i32::from(!self.counts.is_empty())
        }
    }
}

fn has_link_ancestor(path: &Path) -> io::Result<bool> {
    let ancestors: Vec<_> = path.ancestors().skip(1).collect();
    for parent in ancestors
        .into_iter()
        .rev()
        .filter(|path| !path.as_os_str().is_empty())
    {
        if fs::symlink_metadata(parent)?.is_symlink() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_rules(path: &Path) -> io::Result<String> {
    let path: PathBuf = path.components().collect();
    if has_link_ancestor(&path)? || !fs::symlink_metadata(&path)?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let mut contents = String::new();
    open_file(&path)?.read_to_string(&mut contents)?;
    Ok(contents)
}

fn open_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Re-check the final component at open and never block on a path that
        // was replaced by a FIFO after inspection.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    Ok(file)
}

fn escape_controls(path: &str) -> String {
    let mut output = String::new();
    for ch in path.chars() {
        if ch.is_control() {
            output.extend(ch.escape_default());
        } else {
            output.push(ch);
        }
    }
    output
}
