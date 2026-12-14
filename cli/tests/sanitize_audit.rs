use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const EMAIL: &str = "fixture@example.test";
const TOKEN: &str = concat!("ghp_", "SyntheticAuditOnly1234567890");
const SITE: &str = "publications.example.test";

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("ab-audit-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn audit(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_agent-browser"))
            .env_clear()
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("AGENT_BROWSER_HOME", self.0.join("config"))
            .current_dir(&self.0)
            .args(["sanitize", "audit"])
            .args(args)
            .output()
            .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn sanitize_audit_directory_reports_positions_and_skips_without_leaking() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.0.join("inputs/nested")).unwrap();
    let rules = include_str!("../../crates/agent-browser-sanitizer/sanitizer.json");
    let mut rules: Value = serde_json::from_str(rules).unwrap();
    rules["rules"][1]["domains"] = serde_json::json!([SITE]);
    fs::write(fixture.0.join("rules.json"), rules.to_string()).unwrap();
    let markdown = format!("é {EMAIL}\nkey {TOKEN}\nsite ({SITE})\nclean line\n");
    let files = [
        ("inputs/nested/notes.md", markdown.into_bytes()),
        ("inputs/binary", vec![0, 255]),
        ("inputs/large", vec![b'x'; 2 * 1024 * 1024]),
    ];
    for (name, contents) in &files {
        fs::write(fixture.0.join(name), contents).unwrap();
    }

    let output = fixture.audit(&["--rules", "rules.json", "inputs"]);
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    for original in [EMAIL, TOKEN, SITE] {
        assert!(
            !stdout.contains(original) && !stderr.contains(original),
            "audit leaked a match"
        );
    }
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    let expected: Vec<_> = [
        (1, 3, "[email]", EMAIL),
        (2, 5, "[token]", TOKEN),
        (3, 7, "[publication site]", SITE),
    ]
    .into_iter()
    .map(|(line, col, rule, matched)| {
        format!(
            "{}:{line}:{col}  {rule}  ({} chars)",
            PathBuf::from("inputs")
                .join("nested")
                .join("notes.md")
                .display(),
            matched.chars().count()
        )
    })
    .collect();
    assert_eq!(stdout.lines().collect::<Vec<_>>(), expected);
    assert!(
        stderr.contains("binary") && stderr.contains("large"),
        "{stderr}"
    );
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("skip "))
            .count(),
        2
    );
    for rule in ["[email]", "[token]", "[publication site]"] {
        assert!(stderr
            .lines()
            .any(|line| line == format!("summary: {rule} 1")));
    }
    for (name, contents) in &files {
        assert_eq!(&fs::read(fixture.0.join(name)).unwrap(), contents);
    }
}

#[test]
fn sanitize_audit_clean_and_errors_have_distinct_statuses() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("clean.md"), "ordinary text").unwrap();
    let clean = fixture.audit(&["clean.md"]);
    assert_eq!(clean.status.code(), Some(0));
    assert!(clean.stdout.is_empty());

    let missing = fixture.audit(&["missing.md"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8(missing.stderr)
        .unwrap()
        .contains("missing.md"));

    let invalid_rules = format!("{{invalid: {EMAIL}");
    fs::write(fixture.0.join("invalid.json"), invalid_rules).unwrap();
    let invalid = fixture.audit(&["--rules", "invalid.json", "clean.md"]);
    assert_eq!(invalid.status.code(), Some(2));
    assert!(invalid.stdout.is_empty());
    assert!(!String::from_utf8(invalid.stderr).unwrap().contains(EMAIL));
    assert!(!fixture.0.join("config").exists());
}

#[test]
fn sanitize_audit_jsonl_uses_default_rules_and_redacts_report_paths() {
    let fixture = Fixture::new();
    let filename = format!("{EMAIL}.md");
    fs::write(fixture.0.join(&filename), format!("notes {EMAIL}\r\n")).unwrap();
    let output = fixture.audit(&["--json", &filename]);
    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains(EMAIL) && !stderr.contains(EMAIL));
    let json: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        json,
        [serde_json::json!({
            "path": "[email]",
            "line": 1,
            "column": 7,
            "rule": "[email]",
            "length": EMAIL.len(),
        })],
    );
    assert!(stderr.contains("summary: [email] 1"));
}

#[cfg(unix)]
#[test]
fn sanitize_audit_skips_directory_links_and_paths_through_them() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.0.join("real")).unwrap();
    fs::create_dir(fixture.0.join("inputs")).unwrap();
    fs::write(fixture.0.join("real/file"), EMAIL).unwrap();
    std::os::unix::fs::symlink("../real", fixture.0.join("inputs/link")).unwrap();
    let output = fixture.audit(&["inputs", "inputs/link/file", "inputs/link/"]);
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr.matches("symbolic link").count(), 3);
}

#[test]
fn sanitize_audit_loads_configured_default_rules() {
    let fixture = Fixture::new();
    let rules = include_str!("../../crates/agent-browser-sanitizer/sanitizer.json");
    let mut rules: Value = serde_json::from_str(rules).unwrap();
    rules["rules"][1]["domains"] = serde_json::json!([SITE]);
    fs::create_dir(fixture.0.join("config")).unwrap();
    fs::write(fixture.0.join("config/sanitizer.json"), rules.to_string()).unwrap();
    fs::write(fixture.0.join("notes.md"), SITE).unwrap();

    let output = fixture.audit(&["notes.md"]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("notes.md:1:1  [publication site]  ({} chars)\n", SITE.len()),
    );
}
