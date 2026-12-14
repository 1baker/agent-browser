//! Shared redaction and local verification for browser observation exports.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashSet,
    io,
    ops::Range,
    path::Path,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

mod literals;
mod ocr;

pub const FAILED: &str = "sanitize_failed";

/// Remove whitespace runs that contain a line break and sit directly next to
/// '@' or '.'. Spaces alone are kept: "Price @ 5.00" must not become an email.
fn join_split_lines(text: &str) -> String {
    static JOINS: OnceLock<[Regex; 2]> = OnceLock::new();
    let [before, after] = JOINS.get_or_init(|| {
        [
            Regex::new(r"\s*\n\s*([@.])").unwrap(),
            Regex::new(r"([@.])\s*\n\s*").unwrap(),
        ]
    });
    let text = before.replace_all(text, "$1");
    after.replace_all(&text, "$1").into_owned()
}
pub const INCONCLUSIVE: &str = "sanitize_inconclusive";
const DEFAULT_CONFIG: &str = include_str!("../sanitizer.json");
static DEFAULT_SANITIZER: OnceLock<Result<Arc<Sanitizer>, &'static str>> = OnceLock::new();
const PLACEHOLDERS: [&str; 4] = ["[token]", "[email]", "[host]", "[publication site]"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    minimum_ocr_confidence: f64,
    rules: Vec<RuleConfig>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleConfig {
    replacement: String,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    domains: Vec<String>,
}

struct Rule {
    replacement: String,
    patterns: Vec<Regex>,
    domains: Vec<Regex>,
    dom_patterns: Vec<(String, bool)>,
}

pub struct Sanitizer {
    rules: Vec<Rule>,
    original_tokens: HashSet<Vec<char>>,
    minimum_ocr_confidence: f64,
}

/// Public rule metadata. Patterns and domains never appear in this projection.
#[derive(Serialize)]
pub struct RuleSummary {
    index: usize,
    placeholder: String,
    pattern_count: usize,
    scope: String,
}

/// A replacement reported against the original text, with one-based line and
/// column and a length measured in Unicode scalar values.
#[derive(Debug, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub column: usize,
    pub rule: String,
    pub length: usize,
}

struct TextAudit {
    // One source character range per byte of the working text. Bytes inserted by
    // a replacement inherit its source range, even if a later rule matches them.
    origins: Vec<Range<usize>>,
    next_origins: Vec<Range<usize>>,
    copied_through: usize,
    line_starts: Vec<usize>,
    char_count: usize,
    findings: Vec<Finding>,
}

impl TextAudit {
    fn new(text: &str) -> Self {
        let mut origins = Vec::with_capacity(text.len());
        let mut line_starts = vec![0];
        let mut char_count = 0;
        for (index, ch) in text.chars().enumerate() {
            char_count = index + 1;
            origins.extend(std::iter::repeat_n(index..char_count, ch.len_utf8()));
            if ch == '\n' {
                line_starts.push(char_count);
            }
        }
        Self {
            origins,
            next_origins: Vec::new(),
            copied_through: 0,
            line_starts,
            char_count,
            findings: Vec::new(),
        }
    }

    fn record(&mut self, range: Range<usize>, rule: &str) -> Range<usize> {
        let start = self
            .origins
            .get(range.start)
            .map_or(self.char_count, |origin| origin.start);
        let end = if range.is_empty() {
            start
        } else {
            self.origins[range.end - 1].end
        };
        let line = self.line_starts.partition_point(|offset| *offset <= start);
        self.findings.push(Finding {
            line,
            column: start - self.line_starts[line - 1] + 1,
            rule: rule.to_owned(),
            length: end - start,
        });
        start..end
    }

    fn record_pattern(&mut self, range: Range<usize>, rule: &str) {
        let origin = self.record(range.clone(), rule);
        self.next_origins
            .extend_from_slice(&self.origins[self.copied_through..range.start]);
        self.next_origins
            .extend(std::iter::repeat_n(origin, rule.len()));
        self.copied_through = range.end;
    }

    fn finish_pattern(&mut self) {
        if self.next_origins.is_empty() {
            return;
        }
        self.next_origins
            .extend_from_slice(&self.origins[self.copied_through..]);
        std::mem::swap(&mut self.origins, &mut self.next_origins);
        self.next_origins.clear();
        self.copied_through = 0;
    }
}

impl Sanitizer {
    /// Load the operator's single config, or use the shipped table when absent.
    pub fn load(config_dir: &Path) -> Result<Arc<Self>, &'static str> {
        match Self::read_config(config_dir)? {
            Cow::Owned(contents) => Self::from_config(&contents).map(Arc::new),
            Cow::Borrowed(contents) => DEFAULT_SANITIZER
                .get_or_init(|| Self::from_config(contents).map(Arc::new))
                .clone(),
        }
    }

    /// Fetch the exact effective input, including the shipped default.
    pub fn read_config(config_dir: &Path) -> Result<Cow<'static, str>, &'static str> {
        match std::fs::read_to_string(config_dir.join("sanitizer.json")) {
            Ok(contents) => Ok(Cow::Owned(contents)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(Cow::Borrowed(DEFAULT_CONFIG))
            }
            Err(_) => Err(FAILED),
        }
    }

    pub fn rule_summaries(&self) -> Vec<RuleSummary> {
        self.rules
            .iter()
            .enumerate()
            .map(|(index, rule)| RuleSummary {
                index,
                placeholder: rule.replacement.clone(),
                pattern_count: rule.patterns.len(),
                scope: if rule.domains.is_empty() {
                    "all sites".into()
                } else {
                    format!("{} domains", rule.domains.len())
                },
            })
            .collect()
    }

    pub fn from_config(contents: &str) -> Result<Self, &'static str> {
        let config: Config = serde_json::from_str(contents).map_err(|_| FAILED)?;
        if !(0.0..=100.0).contains(&config.minimum_ocr_confidence)
            || config.rules.len() != PLACEHOLDERS.len()
        {
            return Err(FAILED);
        }
        let mut rules = Vec::new();
        let mut original_tokens = HashSet::new();
        for (rule, placeholder) in config.rules.into_iter().zip(PLACEHOLDERS) {
            if rule.replacement != placeholder
                // Host and publication-site rules opt in through the local config.
                || (!matches!(placeholder, "[host]" | "[publication site]") && rule.patterns.is_empty() && rule.domains.is_empty())
            {
                return Err(FAILED);
            }
            for domain in &rule.domains {
                original_tokens.extend(ocr::tokens(domain));
                original_tokens.extend(domain.split('.').flat_map(ocr::tokens));
            }
            for pattern in &rule.patterns {
                for literal in literals::pattern_literals(pattern) {
                    original_tokens.extend(ocr::tokens(&literal));
                }
            }
            let mut dom_patterns: Vec<_> = rule
                .patterns
                .iter()
                .map(|pattern| (pattern.clone(), false))
                .collect();
            let patterns = rule
                .patterns
                .into_iter()
                .map(|pattern| {
                    let compiled = Regex::new(&format!("(?i:{pattern})")).map_err(|_| FAILED)?;
                    if compiled.is_match("")
                        || PLACEHOLDERS.iter().any(|value| compiled.is_match(value))
                    {
                        return Err(FAILED);
                    }
                    Ok(compiled)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let domains = rule.domains.into_iter().map(|domain| {
                if domain.is_empty() || !domain.split('.').all(|label| {
                    !label.is_empty() && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                }) {
                    return Err(FAILED);
                }
                dom_patterns.push((format!(
                    r"(^|[^a-z0-9.-])(?:[a-z0-9-]+\.)*{}(?=$|[^a-z0-9.-]|\.+(?:$|[^a-z0-9.]))",
                    regex::escape(&domain)
                ), true));
                Regex::new(&format!(
                    r"(?i)(?:^|[^a-z0-9.-])((?:[a-z0-9-]+\.)*{})(?:$|[^a-z0-9.-]|\.+(?:$|[^a-z0-9.]))",
                    regex::escape(&domain)
                )).map_err(|_| FAILED)
            }).collect::<Result<Vec<_>, _>>()?;
            rules.push(Rule {
                replacement: rule.replacement,
                patterns,
                domains,
                dom_patterns,
            });
        }
        Ok(Self {
            rules,
            original_tokens,
            minimum_ocr_confidence: config.minimum_ocr_confidence,
        })
    }

    /// Build a page script that redacts visible DOM text and installs a restore callback.
    pub fn sanitize_dom(&self, restore_key: &str) -> String {
        let patterns: Vec<_> = self
            .rules
            .iter()
            .flat_map(|rule| {
                rule.dom_patterns
                    .iter()
                    .map(|(source, domain)| (&rule.replacement, source, domain))
            })
            .collect();
        format!(
            "{}({}, {})",
            include_str!("dom.js").trim(),
            serde_json::json!(patterns),
            serde_json::json!(restore_key)
        )
    }

    pub fn restore_dom(restore_key: &str) -> String {
        format!("(() => {{ const restore = globalThis[{}]; if (typeof restore !== 'function') return false; restore(); return true; }})()", serde_json::json!(restore_key))
    }

    /// Redact a single browser string, with token URLs handled before emails and hosts.
    pub fn sanitize_text(&self, text: &str) -> String {
        self.redact_text(text, |_, _| {}, None)
    }

    /// Retain matched originals locally when a caller will verify the same
    /// observation's pixels. These values must never be exported or logged.
    pub fn sanitize_text_with_originals(&self, text: &str) -> (String, Vec<String>) {
        let mut originals = Vec::new();
        let redacted = self.redact_text(
            text,
            |_, original| originals.push(original.to_owned()),
            None,
        );
        (redacted, originals)
    }

    /// Report each replacement made by the text rules without returning the match.
    pub fn audit_text(&self, text: &str) -> Vec<Finding> {
        let mut audit = TextAudit::new(text);
        self.redact_text(text, |_, _| {}, Some(&mut audit));
        audit
            .findings
            .sort_by_key(|finding| (finding.line, finding.column));
        audit.findings
    }

    fn redact_text(
        &self,
        text: &str,
        mut replaced: impl FnMut(usize, &str),
        mut audit: Option<&mut TextAudit>,
    ) -> String {
        let mut output = text.to_owned();
        for (index, rule) in self.rules.iter().enumerate() {
            for pattern in &rule.patterns {
                output = pattern
                    .replace_all(&output, |captures: &regex::Captures<'_>| {
                        let found = captures.get(0).expect("whole regex match");
                        replaced(index, found.as_str());
                        if let Some(audit) = audit.as_deref_mut() {
                            audit.record_pattern(found.range(), &rule.replacement);
                        }
                        rule.replacement.as_str()
                    })
                    .into_owned();
                if let Some(audit) = audit.as_deref_mut() {
                    audit.finish_pattern();
                }
            }
            for domain in &rule.domains {
                // The whole match includes delimiters. Re-scan from immediately
                // after each host so the delimiter can be shared by adjacent hosts.
                let mut offset = 0;
                while let Some(found) = domain
                    .captures_at(&output, offset)
                    .and_then(|captures| captures.get(1))
                {
                    let start = found.start();
                    replaced(index, found.as_str());
                    if let Some(audit) = audit.as_deref_mut() {
                        // Translate the current match back to the start of this
                        // pass. Earlier replacements only shifted its offset.
                        let source_start = audit.copied_through + (start - offset);
                        let source_end = source_start + found.as_str().len();
                        audit.record_pattern(source_start..source_end, &rule.replacement);
                    }
                    output.replace_range(found.range(), &rule.replacement);
                    offset = start + rule.replacement.len();
                }
                if let Some(audit) = audit.as_deref_mut() {
                    audit.finish_pattern();
                }
            }
        }
        output
    }

    /// Fail closed when a value split across lines next to '@' or '.' forms a
    /// rule match once the line break is removed. Never redacts.
    pub fn verify_joined(&self, text: &str) -> Result<(), &'static str> {
        let joined = join_split_lines(&self.sanitize_text(text));
        if self.sanitize_text(&joined) != joined {
            return Err(FAILED);
        }
        Ok(())
    }

    /// Fail closed when HTML text split across elements or lines matches a
    /// rule once the markup is stripped. Expects already-redacted HTML.
    pub fn verify_markup(&self, html: &str) -> Result<(), &'static str> {
        let mut text = String::with_capacity(html.len());
        let mut in_tag = false;
        for character in html.chars() {
            match character {
                '<' => in_tag = true,
                '>' => in_tag = false,
                character if !in_tag => text.push(character),
                _ => {}
            }
        }
        if self.sanitize_text(&text) != text {
            return Err(FAILED);
        }
        self.verify_joined(&text)
    }

    pub fn verify_text(&self, text: &str, expected: &[String]) -> Result<(), &'static str> {
        if self.sanitize_text(text) != text {
            return Err(FAILED);
        }
        Self::verify_expected(text, expected)
    }

    fn verify_expected(text: &str, expected: &[String]) -> Result<(), &'static str> {
        let text = text.to_ascii_lowercase();
        if expected.iter().any(|placeholder| {
            !PLACEHOLDERS.contains(&placeholder.as_str()) || !text.contains(placeholder)
        }) {
            return Err(INCONCLUSIVE);
        }
        Ok(())
    }

    /// Preserve JSON types and enforce the same policy on keys and values.
    pub fn sanitize_json(&self, value: Value) -> Result<Value, &'static str> {
        self.sanitize_json_counted(value).map(|(value, _)| value)
    }

    /// Redact JSON and count replacements by rule index in the same pass.
    pub fn sanitize_json_counted(&self, value: Value) -> Result<(Value, Vec<u32>), &'static str> {
        let mut counts = vec![0u32; self.rules.len()];
        let value = self.sanitize_json_inner(value, &mut counts)?;
        Ok((value, counts))
    }

    fn sanitize_json_inner(&self, value: Value, counts: &mut [u32]) -> Result<Value, &'static str> {
        match value {
            Value::String(text) => {
                let text = self.redact_text(
                    &text,
                    |index, _| {
                        counts[index] = counts[index].saturating_add(1);
                    },
                    None,
                );
                self.verify_text(&text, &[])?;
                Ok(Value::String(text))
            }
            Value::Array(values) => values
                .into_iter()
                .map(|value| self.sanitize_json_inner(value, counts))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            Value::Object(values) => {
                let mut sanitized = serde_json::Map::new();
                for (key, value) in values {
                    let key = self.redact_text(
                        &key,
                        |index, _| {
                            counts[index] = counts[index].saturating_add(1);
                        },
                        None,
                    );
                    self.verify_text(&key, &[])?;
                    if sanitized
                        .insert(key, self.sanitize_json_inner(value, counts)?)
                        .is_some()
                    {
                        return Err(FAILED);
                    }
                }
                Ok(Value::Object(sanitized))
            }
            value => Ok(value),
        }
    }

    /// Check the full screenshot with local OCR, and check serialized text separately.
    pub async fn verify(
        &self,
        screenshot: &[u8],
        text: &str,
        expected: &[String],
    ) -> Result<(), &'static str> {
        self.verify_with_originals(screenshot, text, expected, &[])
            .await
    }

    /// Use the originals collected during redaction to recognize uncertain OCR
    /// that resembles a protected value from this particular capture.
    pub async fn verify_with_originals(
        &self,
        screenshot: &[u8],
        text: &str,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), &'static str> {
        self.verify_text(text, expected)?;
        Self::verify_originals_absent(text, originals)?;
        let tsv = timeout(Duration::from_secs(15), local_ocr(screenshot))
            .await
            .map_err(|_| INCONCLUSIVE)??;
        self.verify_ocr(&tsv, expected, originals)
    }

    fn verify_originals_absent(text: &str, originals: &[String]) -> Result<(), &'static str> {
        if originals.is_empty() {
            return Ok(());
        }
        let text = text.to_lowercase();
        for original in originals {
            let original = original.to_lowercase();
            if !original.is_empty()
                && text.match_indices(&original).any(|(index, matched)| {
                    let left = text[..index].chars().next_back();
                    let right = text[index + matched.len()..].chars().next();
                    !left.is_some_and(char::is_alphanumeric)
                        && !right.is_some_and(char::is_alphanumeric)
                })
            {
                return Err(FAILED);
            }
        }
        Ok(())
    }

    fn verify_ocr(
        &self,
        tsv: &str,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), &'static str> {
        let words = ocr::parse_tsv(tsv)?;
        if words.is_empty() {
            return Ok(());
        }
        let recognized = words
            .iter()
            .map(|word| word.text)
            .collect::<Vec<_>>()
            .join(" ");
        self.verify_text(&recognized, &[])?;
        let mut lines = String::new();
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                lines.push(if words[index - 1].line == word.line {
                    ' '
                } else {
                    '\n'
                });
            }
            lines.push_str(word.text);
        }
        self.verify_joined(&lines)?;
        Self::verify_originals_absent(&recognized, originals)?;
        Self::verify_expected(&recognized, expected)?;

        let capture_tokens: HashSet<_> = originals
            .iter()
            .flat_map(|original| ocr::tokens(original))
            .collect();
        let uncertain = words
            .iter()
            .filter(|word| word.confidence < self.minimum_ocr_confidence)
            .flat_map(|word| ocr::tokens(word.text))
            .any(|token| {
                self.original_tokens
                    .iter()
                    .chain(&capture_tokens)
                    .any(|original| ocr::within_two_edits(&token, original))
            });
        if uncertain {
            return Err(INCONCLUSIVE);
        }
        Ok(())
    }
}

async fn local_ocr(screenshot: &[u8]) -> Result<String, &'static str> {
    let mut child = Command::new("tesseract")
        .args(["stdin", "stdout", "-l", "eng", "tsv"])
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| INCONCLUSIVE)?;
    let mut input = child.stdin.take().ok_or(INCONCLUSIVE)?;
    let (_, output) = tokio::try_join!(
        async move { input.write_all(screenshot).await },
        child.wait_with_output()
    )
    .map_err(|_| INCONCLUSIVE)?;
    if !output.status.success() {
        return Err(INCONCLUSIVE);
    }
    String::from_utf8(output.stdout).map_err(|_| INCONCLUSIVE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tsv(words: &[(&str, f64)]) -> String {
        let mut result = format!("{}\n", ocr::HEADER);
        for (word, confidence) in words {
            result.push_str(&format!(
                "5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t{confidence}\t{word}\n"
            ));
        }
        result
    }

    #[test]
    fn counted_json_tracks_decoded_keys_and_values() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let input =
            serde_json::from_str(r#"{"key a@b.example":["c@d.example","e\u0040f.example",42]}"#)
                .unwrap();
        let (output, counts) = sanitizer.sanitize_json_counted(input).unwrap();
        assert_eq!(
            output,
            serde_json::json!({"key [email]": ["[email]", "[email]", 42]})
        );
        assert_eq!(counts, vec![0, 3, 0, 0]);
    }

    #[test]
    fn ocr_refuses_an_email_split_across_lines_but_not_spaced_controls() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let line = |number: u32, word: &str| {
            format!("5\t1\t1\t1\t{number}\t1\t0\t0\t10\t10\t95\t{word}\n")
        };
        let split = format!(
            "{}\n{}{}",
            ocr::HEADER,
            line(1, "lines@"),
            line(2, "example.org")
        );
        assert_eq!(sanitizer.verify_ocr(&split, &[], &[]), Err(FAILED));
        for control in [
            &["Price", "@", "5.00"][..],
            &["see", "section", "3", ".", "Next"],
            &["meet", "@", "the", "office"],
        ] {
            let words: Vec<_> = control.iter().map(|word| (*word, 95.0)).collect();
            assert_eq!(
                sanitizer.verify_ocr(&tsv(&words), &[], &[]),
                Ok(()),
                "{control:?}"
            );
        }
    }

    #[test]
    fn markup_and_line_checks_refuse_split_values_only() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        assert_eq!(
            sanitizer.verify_markup("<p><span>split@</span><span>example.org</span></p>"),
            Err(FAILED)
        );
        assert_eq!(
            sanitizer.verify_markup("<p>lines@</p>\n<p>example.org</p>"),
            Err(FAILED)
        );
        assert_eq!(sanitizer.verify_joined("lines@\nexample.org"), Err(FAILED));
        for control in ["Price @ 5.00", "see section 3 . Next", "meet @ the office"] {
            assert_eq!(
                sanitizer.verify_markup(&format!("<p>{control}</p>")),
                Ok(())
            );
            assert_eq!(sanitizer.verify_joined(control), Ok(()));
        }
    }

    #[test]
    fn audit_text_reports_the_replacements_redaction_makes() {
        let mut config: Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        config["rules"][3]["domains"] = serde_json::json!(["publication.example.test"]);
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();

        for text in [
            "ordinary text",
            "é fixture@example.test and second@example.test",
            "key ghp_SyntheticAuditOnly1234567890",
            "publication.example.test,publication.example.test",
            "https://example.test/?token=fixture@example.test",
            "fixture@publication.example.test",
            "fixture@example.test\n(α publication.example.test)",
        ] {
            let (redacted, originals) = sanitizer.sanitize_text_with_originals(text);
            assert_eq!(sanitizer.audit_text(text).len(), originals.len());
            assert_eq!(sanitizer.sanitize_text(text), redacted);
        }

        assert_eq!(
            sanitizer.audit_text(
                "é fixture@example.test publication.example.test,publication.example.test"
            ),
            [
                Finding {
                    line: 1,
                    column: 3,
                    rule: "[email]".into(),
                    length: 20
                },
                Finding {
                    line: 1,
                    column: 24,
                    rule: "[publication site]".into(),
                    length: 24
                },
                Finding {
                    line: 1,
                    column: 49,
                    rule: "[publication site]".into(),
                    length: 24
                },
            ]
        );
    }

    #[test]
    fn low_confidence_requires_a_near_match_to_an_original() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let (text, originals) = sanitizer.sanitize_text_with_originals("fixture@example.test");
        assert_eq!(text, "[email]");
        assert_eq!(originals, ["fixture@example.test"]);
        let recognized = tsv(&[("[email]", 95.0), ("F1xtureExample.test", 79.9)]);
        assert_eq!(
            sanitizer.verify_ocr(&recognized, &["[email]".into()], &originals),
            Err(INCONCLUSIVE)
        );
        assert_eq!(
            sanitizer.verify_ocr(&tsv(&[("Public", 22.0), ("Reference", 42.0)]), &[], &[]),
            Ok(())
        );
        assert_eq!(
            sanitizer.verify_ocr(
                &tsv(&[("fixture@example.test", 95.0)]),
                &["[email]".into()],
                &originals
            ),
            Err(FAILED)
        );
        assert_eq!(
            sanitizer.verify_ocr(&tsv(&[]), &["[email]".into()], &originals),
            Ok(())
        );
        assert_eq!(
            sanitizer.verify_ocr(&tsv(&[("word", f64::NAN)]), &[], &[]),
            Err(INCONCLUSIVE)
        );
        assert_eq!(
            sanitizer.verify_ocr("not a TSV response", &[], &[]),
            Err(INCONCLUSIVE)
        );
    }

    #[test]
    fn local_publication_site_rules_are_opt_in() {
        let config_dir = std::env::temp_dir().join(format!(
            "sanitizer-publication-override-{}",
            std::process::id()
        ));
        std::fs::create_dir(&config_dir).unwrap();
        let fallback = Sanitizer::load(&config_dir).unwrap();
        let mut config: Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        config["rules"][3]["domains"] = serde_json::json!(["example-library.test"]);
        config["rules"][3]["patterns"] = serde_json::json!([r"\bExample Archive\b"]);
        std::fs::write(config_dir.join("sanitizer.json"), config.to_string()).unwrap();
        let configured = Sanitizer::load(&config_dir).unwrap();
        std::fs::remove_dir_all(config_dir).unwrap();

        let input = "cdn.example-library.test and Example Archive";
        assert_eq!(fallback.sanitize_text(input), input);
        assert_eq!(
            configured.sanitize_text(input),
            "[publication site] and [publication site]"
        );
        for (word, confidence, expected) in [
            ("examp1e-library.test", 79.9, Err(INCONCLUSIVE)),
            ("examp1e-library.test", 80.0, Ok(())),
            ("example-library.test", 5.0, Err(FAILED)),
        ] {
            assert_eq!(
                configured.verify_ocr(&tsv(&[(word, confidence)]), &[], &[]),
                expected
            );
        }
        assert_eq!(
            serde_json::from_str::<Value>(DEFAULT_CONFIG).unwrap()["rules"][3],
            serde_json::json!({"replacement": "[publication site]"})
        );
    }

    #[test]
    fn local_host_rules_redact_only_matching_domains() {
        let config_dir =
            std::env::temp_dir().join(format!("sanitizer-override-{}", std::process::id()));
        std::fs::create_dir(&config_dir).unwrap();
        let fallback = Sanitizer::load(&config_dir).unwrap();
        let mut config: Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        config["rules"][2]["domains"] = serde_json::json!(["example.internal"]);
        std::fs::write(config_dir.join("sanitizer.json"), config.to_string()).unwrap();
        let configured = Sanitizer::load(&config_dir).unwrap();
        std::fs::remove_dir_all(config_dir).unwrap();

        let input = "EXAMPLE.INTERNAL,cdn.example.internal;example.internal.example.org https://example.org/redirect?code=Synthetic123";
        assert_eq!(
            fallback.sanitize_text(input),
            "EXAMPLE.INTERNAL,cdn.example.internal;example.internal.example.org [token]"
        );
        assert_eq!(
            configured.sanitize_text(input),
            "[host],[host];example.internal.example.org [token]"
        );
        assert_eq!(
            configured.verify_text("cdn.example.internal", &[]),
            Err(FAILED)
        );
        assert_eq!(
            configured.verify_ocr(&tsv(&[("examp1e.internal", 79.9)]), &[], &[]),
            Err(INCONCLUSIVE)
        );
    }
}
