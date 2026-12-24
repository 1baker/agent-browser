//! Shared redaction and local verification for browser observation exports.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    borrow::Cow,
    collections::HashSet,
    future::Future,
    io::{self, Write},
    ops::Range,
    path::Path,
    process::Stdio,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    task::spawn_blocking,
    time::{timeout, timeout_at, Instant},
};

mod literals;
mod numeric;
mod ocr;
mod scope;

pub use scope::PageContext;
use scope::{Scope, SetConfig};

use numeric::Validator;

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
/// A screenshot verification refusal with fixed, safe-to-display metadata.
#[derive(Debug)]
pub struct ScreenshotVerificationError {
    pub code: &'static str,
    pub reason: &'static str,
    pub placeholder: Option<&'static str>,
}

impl ScreenshotVerificationError {
    fn new(code: &'static str, reason: &'static str, placeholder: Option<&'static str>) -> Self {
        Self {
            code,
            reason,
            placeholder,
        }
    }
}

/// Return whether a string is one of the sanitizer's public placeholder labels.
pub fn is_placeholder(text: &str) -> bool {
    PLACEHOLDERS.contains(&text)
}

/// Shipped configuration used when the operator has no override.
pub const DEFAULT_CONFIG: &str = include_str!("../sanitizer.json");
static DEFAULT_SANITIZER: OnceLock<Result<Arc<Sanitizer>, &'static str>> = OnceLock::new();
const PLACEHOLDERS: [&str; 9] = [
    "[email]",
    "[token]",
    "[phone]",
    "[card]",
    "[host]",
    "[publication site]",
    "[person]",
    "[organization]",
    "[place]",
];
const BASELINE_RULES: [(&str, &[&str], Validator); 4] = [
    (
        "[email]",
        &[r#"[A-Za-z0-9.!#$%&'*+/=?^_`{|}~-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+"#],
        Validator::Text,
    ),
    (
        "[token]",
        &[
            r#"https?://[^\s<>"']*[?&](?:access_token|id_token|refresh_token|session_token|token|api[_-]?key|code|SAMLRequest|SAMLResponse|RelayState)=[^\s<>"']+"#,
            r#"\b(?:Bearer[ \t]+|(?:access[_-]?token|id[_-]?token|refresh[_-]?token|session[_-]?token|token|api[_-]?key)[\s"']*[:=][\s"']*)[A-Za-z0-9._~+/%=-]+"#,
            r#"\beyJ[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+"#,
            r#"\b(?:sk-[A-Za-z0-9_-]{12,}|gh[pousr]_[A-Za-z0-9]{16,})"#,
        ],
        Validator::Text,
    ),
    ("[phone]", &[numeric::CANDIDATE], Validator::Phone),
    ("[card]", &[numeric::CANDIDATE], Validator::Card),
];

// Keep token URLs whole and give valid card numbers priority over phones.
// Public rule indexes still follow BASELINE_RULES order.
const BASELINE_ORDER: [usize; 4] = [1, 0, 3, 2];

fn placeholder_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        let alternatives = PLACEHOLDERS.map(regex::escape).join("|");
        regex::RegexBuilder::new(&alternatives)
            .case_insensitive(true)
            .build()
            .expect("escaped placeholders")
    })
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    minimum_ocr_confidence: f64,
    rules: Vec<RuleConfig>,
    #[serde(
        default,
        skip_serializing,
        deserialize_with = "scope::deserialize_sets"
    )]
    sets: Option<Vec<SetConfig>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RuleConfig {
    replacement: String,
    #[serde(default)]
    patterns: Vec<String>,
    #[serde(default)]
    domains: Vec<String>,
    #[serde(default = "enabled_by_default", skip_serializing_if = "enabled")]
    enabled: bool,
}

fn enabled_by_default() -> bool {
    true
}

fn enabled(value: &bool) -> bool {
    *value
}

struct Rule {
    replacement: String,
    patterns: Vec<Regex>,
    domains: Vec<Regex>,
    dom_patterns: Vec<(String, bool)>,
    validator: Validator,
    original_tokens: HashSet<Vec<char>>,
    page_scoped: bool,
}

struct RuleSet {
    indexes: Range<usize>,
    scope: Scope,
}

#[derive(Clone)]
pub struct Sanitizer {
    rules: Arc<[Rule]>,
    sets: Option<Arc<[RuleSet]>>,
    skipped: Vec<Range<usize>>,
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
    source: &'static str,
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
                source: if index < BASELINE_RULES.len() {
                    "baseline"
                } else {
                    "operator"
                },
                scope: if rule.page_scoped {
                    "page-scoped".into()
                } else if rule.domains.is_empty() {
                    "all sites".into()
                } else {
                    format!("{} domains", rule.domains.len())
                },
            })
            .collect()
    }

    /// Validate an approval candidate and return its replacement bytes if the rule changes.
    /// Existing rules that redact hostnames retain their own domain lists.
    pub fn approve_literal(
        contents: &str,
        replacement: &str,
        value: &str,
    ) -> Result<(Option<Vec<u8>>, usize), &'static str> {
        let mut config: Config = serde_json::from_str(contents).map_err(|_| FAILED)?;
        let pattern = format!("(?i){}", regex::escape(value));
        let changed =
            match config.rules.iter_mut().find(|rule| {
                rule.enabled && rule.replacement == replacement && rule.domains.is_empty()
            }) {
                Some(rule) if rule.patterns.contains(&pattern) => false,
                Some(rule) => {
                    rule.patterns.push(pattern);
                    true
                }
                None => {
                    config.rules.push(RuleConfig {
                        replacement: replacement.to_owned(),
                        patterns: vec![pattern],
                        domains: Vec::new(),
                        enabled: true,
                    });
                    true
                }
            };
        if !changed {
            let count = Self::from_config(contents)?.rules.len();
            return Ok((None, count));
        }
        let candidate = if config.sets.is_some() {
            let mut candidate = serde_json::to_value(&config).map_err(|_| FAILED)?;
            let original: Value = serde_json::from_str(contents).map_err(|_| FAILED)?;
            candidate["sets"] = original["sets"].clone();
            serde_json::to_string_pretty(&candidate).map_err(|_| FAILED)?
        } else {
            serde_json::to_string_pretty(&config).map_err(|_| FAILED)?
        };
        let count = Self::from_config(&candidate)?.rules.len();
        Ok((Some(candidate.into_bytes()), count))
    }

    /// Compile the built-in baseline, then append rules from the selected config.
    pub fn from_config(contents: &str) -> Result<Self, &'static str> {
        let config: Config = serde_json::from_str(contents).map_err(|_| FAILED)?;
        if !(0.0..=100.0).contains(&config.minimum_ocr_confidence) {
            return Err(FAILED);
        }
        let mut rules = Vec::new();
        let baseline = BASELINE_RULES
            .into_iter()
            .map(|(replacement, patterns, validator)| {
                (
                    RuleConfig {
                        replacement: replacement.into(),
                        patterns: patterns.iter().map(|pattern| (*pattern).into()).collect(),
                        domains: Vec::new(),
                        enabled: true,
                    },
                    validator,
                )
            });
        let operator = config
            .rules
            .into_iter()
            .filter(|rule| rule.enabled)
            .map(|rule| (rule, Validator::Text));
        for (rule, validator) in baseline.chain(operator) {
            rules.push(Self::compile_rule(rule, validator, false)?);
        }
        let sets = config
            .sets
            .map(|configured| {
                let mut names = HashSet::new();
                let mut sets = Vec::new();
                for set in configured {
                    if !(1..=40).contains(&set.name.len())
                        || !set.name.bytes().all(|byte| {
                            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'
                        })
                        || !names.insert(set.name)
                    {
                        return Err(FAILED);
                    }
                    let scope = Scope::compile(set.scope)?;
                    let start = rules.len();
                    for rule in set.rules.into_iter().filter(|rule| rule.enabled) {
                        let compiled =
                            Self::compile_rule(rule, Validator::Text, scope.is_scoped())?;
                        if set.enabled {
                            rules.push(compiled);
                        }
                    }
                    if set.enabled && scope.is_scoped() {
                        sets.push(RuleSet {
                            indexes: start..rules.len(),
                            scope,
                        });
                    }
                }
                Ok::<Arc<[RuleSet]>, &'static str>(sets.into())
            })
            .transpose()?;
        let original_tokens = rules
            .iter()
            .flat_map(|rule| rule.original_tokens.iter().cloned())
            .collect();
        Ok(Self {
            rules: rules.into(),
            sets,
            skipped: Vec::new(),
            original_tokens,
            minimum_ocr_confidence: config.minimum_ocr_confidence,
        })
    }

    /// Report whether the configuration uses the named sets field.
    pub fn has_sets(&self) -> bool {
        self.sets.is_some()
    }

    /// Select once for an observation, preserving the original rule indexes.
    pub fn for_page(&self, page: PageContext<'_>) -> Cow<'_, Self> {
        let Some(sets) = &self.sets else {
            return Cow::Borrowed(self);
        };
        let skipped: Vec<_> = sets
            .iter()
            .filter(|set| !set.scope.applies(page))
            .map(|set| set.indexes.clone())
            .collect();
        if skipped.is_empty() && self.skipped.is_empty() {
            return Cow::Borrowed(self);
        }
        let mut selected = Self {
            rules: Arc::clone(&self.rules),
            sets: self.sets.clone(),
            skipped,
            original_tokens: HashSet::new(),
            minimum_ocr_confidence: self.minimum_ocr_confidence,
        };
        selected.original_tokens = selected
            .redaction_order()
            .flat_map(|(_, rule)| rule.original_tokens.iter().cloned())
            .collect();
        Cow::Owned(selected)
    }

    fn compile_rule(
        rule: RuleConfig,
        validator: Validator,
        page_scoped: bool,
    ) -> Result<Rule, &'static str> {
        let mut original_tokens = HashSet::new();
        let placeholder = rule.replacement.as_str();
        if !PLACEHOLDERS.contains(&placeholder)
            || (!matches!(placeholder, "[host]" | "[publication site]")
                && rule.patterns.is_empty()
                && rule.domains.is_empty())
        {
            return Err(FAILED);
        }
        for domain in &rule.domains {
            let distinctive = |label: &str| {
                ![
                    "test", "com", "org", "net", "invalid", "example", "local", "internal", "www",
                ]
                .iter()
                .any(|generic| label.eq_ignore_ascii_case(generic))
            };
            if distinctive(domain) {
                original_tokens.extend(ocr::tokens(domain));
            }
            // A suffix carries meaning in the whole hostname. As a standalone
            // fuzzy token it can reject unrelated words such as "best".
            if let Some((host, _suffix)) = domain.rsplit_once('.') {
                original_tokens.extend(
                    host.split('.')
                        .filter(|label| distinctive(label))
                        .flat_map(ocr::tokens),
                );
            }
        }
        if validator == Validator::Text {
            for pattern in &rule.patterns {
                for literal in literals::pattern_literals(pattern) {
                    original_tokens.extend(ocr::tokens(&literal));
                }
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
                if compiled.is_match("") {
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
        Ok(Rule {
            replacement: rule.replacement,
            patterns,
            domains,
            dom_patterns,
            validator,
            original_tokens,
            page_scoped,
        })
    }

    /// Build a page script that redacts visible DOM text and installs a restore callback.
    pub fn sanitize_dom(&self, restore_key: &str) -> String {
        self.sanitize_dom_with_detector(restore_key, false)
    }

    pub fn sanitize_dom_with_detector(&self, restore_key: &str, detect: bool) -> String {
        self.sanitize_screenshot_dom(restore_key, detect, false)
    }

    pub fn sanitize_screenshot_dom(
        &self,
        restore_key: &str,
        detect: bool,
        viewport_only: bool,
    ) -> String {
        self.sanitize_screenshot_dom_with_text_mask(restore_key, detect, viewport_only, false)
    }

    /// Build a fresh DOM pass, optionally overlaying eligible text leaves after a text reset.
    pub fn sanitize_screenshot_dom_with_text_mask(
        &self,
        restore_key: &str,
        detect: bool,
        viewport_only: bool,
        mask_reset_text: bool,
    ) -> String {
        let patterns: Vec<_> = self
            .redaction_order()
            .flat_map(|(index, rule)| {
                rule.dom_patterns.iter().map(move |(source, domain)| {
                    (
                        &rule.replacement,
                        source,
                        domain,
                        rule.validator,
                        index >= BASELINE_RULES.len(),
                    )
                })
            })
            .collect();
        format!(
            "{}({}, {}, {}, {}, {}, {}, {})",
            include_str!("dom.js").trim(),
            serde_json::json!(patterns),
            serde_json::json!(restore_key),
            serde_json::json!(placeholder_pattern().as_str()),
            serde_json::json!(numeric::PHONE_FORMAT),
            detect,
            viewport_only,
            mask_reset_text,
        )
    }

    /// Build a read-only structural check for observations without a screenshot DOM pass.
    pub fn human_handoff_dom() -> String {
        format!("{}(null)", include_str!("dom.js").trim())
    }

    fn redaction_order(&self) -> impl Iterator<Item = (usize, &Rule)> {
        BASELINE_ORDER
            .into_iter()
            .chain(BASELINE_RULES.len()..self.rules.len())
            .filter(|index| !self.skipped.iter().any(|range| range.contains(index)))
            .map(|index| (index, &self.rules[index]))
    }

    pub fn restore_dom(restore_key: &str) -> String {
        Self::restore_capture_dom(restore_key, &[])
    }

    pub fn restore_capture_dom(restore_key: &str, detector_originals: &[String]) -> String {
        format!("(() => {{ const restore = globalThis[{}]; if (typeof restore !== 'function') return {{ reason: 'missing', undo: false }}; const result = restore.outcome?.({}); return result?.reason === 'ok' && result.undo === true ? true : result; }})()", serde_json::json!(restore_key), serde_json::json!(detector_originals))
    }

    /// Redact a single browser string, with token URLs handled before emails and hosts.
    pub fn sanitize_text(&self, text: &str) -> String {
        self.redact_text(text, |_, _| {}, None)
    }

    /// Redact a browser string and count replacements by rule index in the same pass.
    pub fn sanitize_text_counted(&self, text: &str) -> (String, Vec<u32>) {
        let mut counts = vec![0u32; self.rules.len()];
        let text = self.redact_text(
            text,
            |index, _| counts[index] = counts[index].saturating_add(1),
            None,
        );
        (text, counts)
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
        for (index, rule) in self.redaction_order() {
            let operator = index >= BASELINE_RULES.len();
            for pattern in &rule.patterns {
                let matches = pattern
                    .find_iter(&output)
                    .filter(|found| rule.validator.accepts(&output, found.range()));
                if let Some(next) = replace_matches(
                    &output,
                    matches,
                    &rule.replacement,
                    operator,
                    |original| replaced(index, original),
                    audit.as_deref_mut(),
                ) {
                    output = next;
                }
            }
            for domain in &rule.domains {
                // The whole match includes delimiters. Re-scan from immediately
                // after each host so the delimiter can be shared by adjacent hosts.
                let mut offset = 0;
                let matches = std::iter::from_fn(|| {
                    let found = domain.captures_at(&output, offset)?.get(1)?;
                    offset = found.end();
                    Some(found)
                });
                if let Some(next) = replace_matches(
                    &output,
                    matches,
                    &rule.replacement,
                    operator,
                    |original| replaced(index, original),
                    audit.as_deref_mut(),
                ) {
                    output = next;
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
        self.verify_screenshot(screenshot, text, expected, originals)
            .await
            .map_err(|error| error.code)
    }

    /// Verify the capture with the same gate and return only redacted error metadata.
    pub async fn verify_screenshot(
        &self,
        screenshot: &[u8],
        text: &str,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), ScreenshotVerificationError> {
        self.verify_screenshot_text(text, expected)?;
        if let Some(original) = Self::visible_original(text, originals) {
            return Err(ScreenshotVerificationError::new(
                FAILED,
                "verify_error",
                self.matched_placeholder(original),
            ));
        }
        self.verify_pixels(
            local_ocr(screenshot, false),
            Duration::from_secs(15),
            screenshot,
            |crop| async move { local_ocr(&crop, true).await },
            expected,
            originals,
        )
        .await
    }

    async fn verify_pixels<RereadFuture: Future<Output = Result<String, &'static str>>>(
        &self,
        ocr: impl Future<Output = Result<String, &'static str>>,
        deadline: Duration,
        screenshot: &[u8],
        mut reread: impl FnMut(Vec<u8>) -> RereadFuture,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), ScreenshotVerificationError> {
        let tsv = timeout(deadline, ocr)
            .await
            .map_err(|_| {
                ScreenshotVerificationError::new(INCONCLUSIVE, "ocr_inconclusive:timeout", None)
            })?
            .map_err(|code| {
                ScreenshotVerificationError::new(code, "ocr_inconclusive:ocr_error", None)
            })?;
        let words = Self::parse_ocr(&tsv)?;
        self.verify_ocr_text(&words, expected, originals)?;
        let capture_tokens: HashSet<_> = originals
            .iter()
            .flat_map(|original| ocr::tokens(original))
            .collect();
        let is_near_original = |token: &[char]| {
            self.original_tokens
                .iter()
                .chain(&capture_tokens)
                .any(|original| ocr::within_two_edits(token, original))
        };
        let uncertain = self.uncertain_ocr_words(&words, is_near_original);
        if uncertain.is_empty() {
            return Ok(());
        }
        let reread_deadline = Instant::now() + Duration::from_secs(5);
        let mut token_lengths = [0; 3];
        for word in &uncertain {
            for token in ocr::tokens(word.text) {
                token_lengths[match token.len() {
                    4..=7 => 0,
                    8..=15 => 1,
                    _ => 2,
                }] += 1;
            }
        }
        let _ = writeln!(
            io::stderr(),
            "sanitizer_ocr_reread uncertain_words={} token_lengths_4_to_7={} token_lengths_8_to_15={} token_lengths_16_and_up={}",
            uncertain.len(),
            token_lengths[0],
            token_lengths[1],
            token_lengths[2],
        );
        if uncertain.len() > 200 || Instant::now() >= reread_deadline {
            return Err(Self::uncertain_ocr_error());
        }

        let result = timeout_at(reread_deadline, async {
            let bytes = screenshot.to_vec();
            let image = spawn_blocking(move || image::load_from_memory(&bytes).map(Arc::new))
                .await
                .ok()?
                .ok()?;
            for word in uncertain {
                if Instant::now() >= reread_deadline {
                    return None;
                }
                let image = Arc::clone(&image);
                let bounds = word.bounds;
                let crop = spawn_blocking(move || bounds.enlarged_png(&image))
                    .await
                    .ok()?
                    .ok()?;
                if Instant::now() >= reread_deadline {
                    return None;
                }
                let tsv = reread(crop).await.ok()?;
                let words = Self::parse_ocr(&tsv).ok()?;
                self.verify_ocr_text(&words, &[], originals).ok()?;
                if words.is_empty()
                    || words.iter().any(|word| {
                        let mut tokens = ocr::all_tokens(word.text).peekable();
                        word.confidence < self.minimum_ocr_confidence
                            || tokens.peek().is_none()
                            || tokens.any(|token| is_near_original(&token))
                    })
                {
                    return None;
                }
            }
            Some(())
        })
        .await;
        if Instant::now() >= reread_deadline || !matches!(result, Ok(Some(()))) {
            return Err(Self::uncertain_ocr_error());
        }
        Ok(())
    }

    fn uncertain_ocr_error() -> ScreenshotVerificationError {
        ScreenshotVerificationError::new(
            INCONCLUSIVE,
            "ocr_inconclusive:low_confidence_near_original",
            None,
        )
    }

    fn uncertain_ocr_words<'a, 'text>(
        &self,
        words: &'a [ocr::Word<'text>],
        is_near_original: impl Fn(&[char]) -> bool,
    ) -> Vec<&'a ocr::Word<'text>> {
        words
            .iter()
            .filter(|word| {
                word.confidence < self.minimum_ocr_confidence
                    && ocr::tokens(word.text).any(|token| is_near_original(&token))
            })
            .collect()
    }

    /// Check screenshot text before pixel capture and report only a matched label.
    pub fn verify_screenshot_text(
        &self,
        text: &str,
        expected: &[String],
    ) -> Result<(), ScreenshotVerificationError> {
        self.verify_text(text, expected).map_err(|code| {
            ScreenshotVerificationError::new(code, "verify_error", self.matched_placeholder(text))
        })
    }

    fn visible_original<'a>(text: &str, originals: &'a [String]) -> Option<&'a str> {
        if originals.is_empty() {
            return None;
        }
        let text = text.to_lowercase();
        originals.iter().map(String::as_str).find(|original| {
            let original = original.to_lowercase();
            !original.is_empty()
                && text.match_indices(&original).any(|(index, matched)| {
                    let left = text[..index].chars().next_back();
                    let right = text[index + matched.len()..].chars().next();
                    !left.is_some_and(char::is_alphanumeric)
                        && !right.is_some_and(char::is_alphanumeric)
                })
        })
    }

    fn matched_placeholder(&self, text: &str) -> Option<&'static str> {
        let mut placeholder = None;
        self.redact_text(
            text,
            |index, _| {
                let replacement = self.rules[index].replacement.as_str();
                if placeholder.is_none() {
                    placeholder = PLACEHOLDERS.into_iter().find(|label| *label == replacement);
                }
            },
            None,
        );
        placeholder
    }

    #[cfg(test)]
    fn verify_ocr(
        &self,
        tsv: &str,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), &'static str> {
        self.verify_ocr_detailed(tsv, expected, originals)
            .map_err(|error| error.code)
    }

    #[cfg(test)]
    fn verify_ocr_detailed(
        &self,
        tsv: &str,
        expected: &[String],
        originals: &[String],
    ) -> Result<(), ScreenshotVerificationError> {
        let words = Self::parse_ocr(tsv)?;
        self.verify_ocr_text(&words, expected, originals)?;
        let capture_tokens: HashSet<_> = originals
            .iter()
            .flat_map(|original| ocr::tokens(original))
            .collect();
        let uncertain = self.uncertain_ocr_words(&words, |token| {
            self.original_tokens
                .iter()
                .chain(&capture_tokens)
                .any(|original| ocr::within_two_edits(token, original))
        });
        if !uncertain.is_empty() {
            return Err(Self::uncertain_ocr_error());
        }
        Ok(())
    }

    fn parse_ocr(tsv: &str) -> Result<Vec<ocr::Word<'_>>, ScreenshotVerificationError> {
        ocr::parse_tsv(tsv)
            .map_err(|code| ScreenshotVerificationError::new(code, "ocr_inconclusive:parse", None))
    }

    fn verify_ocr_text(
        &self,
        words: &[ocr::Word<'_>],
        expected: &[String],
        originals: &[String],
    ) -> Result<(), ScreenshotVerificationError> {
        let visible = |code, text: &str| {
            ScreenshotVerificationError::new(
                code,
                "ocr_original_visible",
                self.matched_placeholder(text),
            )
        };
        let recognized = words
            .iter()
            .map(|word| word.text)
            .collect::<Vec<_>>()
            .join(" ");
        self.verify_text(&recognized, &[])
            .map_err(|code| visible(code, &recognized))?;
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
        self.verify_joined(&lines)
            .map_err(|code| visible(code, &join_split_lines(&self.sanitize_text(&lines))))?;
        if let Some(original) = Self::visible_original(&recognized, originals) {
            return Err(visible(FAILED, original));
        }
        Self::verify_expected(&recognized, expected).map_err(|code| {
            ScreenshotVerificationError::new(code, "ocr_inconclusive:expected_unseen", None)
        })
    }
}

fn replace_matches<'text>(
    text: &'text str,
    matches: impl Iterator<Item = regex::Match<'text>>,
    replacement: &str,
    operator: bool,
    mut replaced: impl FnMut(&str),
    mut audit: Option<&mut TextAudit>,
) -> Option<String> {
    let mut next = String::new();
    let mut copied = 0;
    let mut protected =
        (operator && text.contains('[')).then(|| placeholder_pattern().find_iter(text).peekable());
    let mut emit = |start, end| {
        if start < end {
            replaced(&text[start..end]);
            if let Some(audit) = audit.as_deref_mut() {
                audit.record_pattern(start..end, replacement);
            }
            next.push_str(&text[copied..start]);
            next.push_str(replacement);
            copied = end;
        }
    };
    for found in matches {
        let mut start = found.start();
        if let Some(protected) = protected.as_mut() {
            while let Some(item) = protected.peek() {
                if item.start() >= found.end() {
                    break;
                }
                if item.end() > start {
                    emit(start, item.start());
                    start = item.end();
                }
                if item.end() > found.end() {
                    break;
                }
                protected.next();
            }
        }
        emit(start, found.end());
    }
    if copied == 0 {
        return None;
    }
    if let Some(audit) = audit {
        audit.finish_pattern();
    }
    next.push_str(&text[copied..]);
    Some(next)
}

fn local_ocr_command(single_line: bool) -> Command {
    let mut command = Command::new("tesseract");
    command.args(["stdin", "stdout", "-l", "eng"]);
    if single_line {
        command.args(["--psm", "7"]);
    }
    command
        .arg("tsv")
        .env("OMP_THREAD_LIMIT", "1")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    command
}

async fn local_ocr(screenshot: &[u8], single_line: bool) -> Result<String, &'static str> {
    let mut child = local_ocr_command(single_line)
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

    #[test]
    fn local_ocr_command_limits_openmp_threads() {
        let command = local_ocr_command(false);
        assert_eq!(
            command
                .as_std()
                .get_envs()
                .find(|(key, _)| *key == "OMP_THREAD_LIMIT"),
            Some((
                std::ffi::OsStr::new("OMP_THREAD_LIMIT"),
                Some(std::ffi::OsStr::new("1")),
            ))
        );
    }

    fn tsv(words: &[(&str, f64)]) -> String {
        let mut result = format!("{}\n", ocr::HEADER);
        for (word, confidence) in words {
            result.push_str(&format!(
                "5\t1\t1\t1\t1\t1\t0\t0\t10\t10\t{confidence}\t{word}\n"
            ));
        }
        result
    }

    fn synthetic_ocr_screenshot() -> Vec<u8> {
        let source = image::GrayImage::from_fn(16, 16, |x, y| {
            image::Luma([if x < 12 && y < 12 { 40 } else { 200 }])
        });
        let mut encoded = io::Cursor::new(Vec::new());
        source
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        encoded.into_inner()
    }

    #[tokio::test]
    async fn screenshot_ocr_rereads_uncertain_word() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let screenshot = synthetic_ocr_screenshot();
        let initial = tsv(&[("fixture-arch1ve.example", 30.0), ("ordinary", 99.0)]);
        let originals = ["fixture-archive.example".into()];
        let mut calls = 0;
        sanitizer
            .verify_pixels(
                async { Ok(initial) },
                Duration::from_secs(1),
                &screenshot,
                |crop| {
                    calls += 1;
                    let enlarged = image::load_from_memory(&crop).unwrap().to_luma8();
                    assert_eq!(enlarged.dimensions(), (36, 36));
                    assert!(enlarged.pixels().all(|pixel| pixel[0] == 40));
                    async { Ok(tsv(&[("Quarterly", 95.0)])) }
                },
                &[],
                &originals,
            )
            .await
            .unwrap();
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn screenshot_ocr_refuses_an_unverified_reread() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let screenshot = synthetic_ocr_screenshot();
        let originals = ["fixture-archive.example".into()];
        for reread in [
            tsv(&[("Quarterly", 30.0)]),
            tsv(&[("fixture-arch1ve.example", 99.0)]),
            tsv(&[("Quarterly", 99.0), ("fixture-arch1ve.example", 99.0)]),
            tsv(&[]),
            "invalid TSV".into(),
            tsv(&[("...", 99.0)]),
        ] {
            let error = sanitizer
                .verify_pixels(
                    async { Ok(tsv(&[("fixture-arch1ve.example", 30.0)])) },
                    Duration::from_secs(1),
                    &screenshot,
                    |_| std::future::ready(Ok(reread.clone())),
                    &[],
                    &originals,
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, INCONCLUSIVE);
            assert_eq!(
                error.reason,
                "ocr_inconclusive:low_confidence_near_original"
            );
            assert_eq!(error.placeholder, None);
        }
    }

    #[tokio::test]
    async fn screenshot_ocr_refuses_invalid_uncertain_word_geometry() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let screenshot = synthetic_ocr_screenshot();
        let originals = ["fixture-archive.example".into()];
        let invalid = tsv(&[("fixture-arch1ve.example", 30.0)])
            .replace("\t0\t0\t10\t10\t", "\t12\t12\t10\t10\t");
        let error = sanitizer
            .verify_pixels(
                async { Ok(invalid) },
                Duration::from_secs(1),
                &screenshot,
                |_| -> std::future::Ready<_> { panic!("Invalid geometry must not reach OCR") },
                &[],
                &originals,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.reason,
            "ocr_inconclusive:low_confidence_near_original"
        );
    }

    #[tokio::test]
    async fn screenshot_ocr_refuses_more_than_200_uncertain_boxes() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let initial = tsv(&[("fixture-arch1ve.example", 30.0); 201]);
        let originals = ["fixture-archive.example".into()];
        let error = sanitizer
            .verify_pixels(
                async { Ok(initial) },
                Duration::from_secs(1),
                &synthetic_ocr_screenshot(),
                |_| -> std::future::Ready<_> { panic!("Box cap must apply before re-reading") },
                &[],
                &originals,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.reason,
            "ocr_inconclusive:low_confidence_near_original"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn screenshot_ocr_rereads_share_one_deadline() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let screenshot = synthetic_ocr_screenshot();
        let originals = ["fixture-archive.example".into()];
        let mut calls = 0;
        let error = sanitizer
            .verify_pixels(
                async { Ok(tsv(&[("fixture-arch1ve.example", 30.0); 2])) },
                Duration::from_secs(1),
                &screenshot,
                |_| {
                    calls += 1;
                    async {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        Ok(tsv(&[("Quarterly", 99.0)]))
                    }
                },
                &[],
                &originals,
            )
            .await
            .unwrap_err();
        assert_eq!(calls, 2);
        assert_eq!(
            error.reason,
            "ocr_inconclusive:low_confidence_near_original"
        );
    }

    #[tokio::test]
    async fn screenshot_ocr_timeout_reports_a_closed_reason() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let error = sanitizer
            .verify_pixels(
                std::future::pending(),
                Duration::ZERO,
                &[],
                |_| std::future::ready(Err(INCONCLUSIVE)),
                &[],
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(error.reason, "ocr_inconclusive:timeout");
        assert_eq!(error.code, INCONCLUSIVE);
        assert_eq!(error.placeholder, None);
    }

    #[tokio::test]
    async fn screenshot_ocr_engine_error_reports_a_closed_reason() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let error = sanitizer
            .verify_pixels(
                async { Err(INCONCLUSIVE) },
                Duration::ZERO,
                &[],
                |_| std::future::ready(Err(INCONCLUSIVE)),
                &[],
                &[],
            )
            .await
            .unwrap_err();
        assert_eq!(error.reason, "ocr_inconclusive:ocr_error");
        assert_eq!(error.code, INCONCLUSIVE);
        assert_eq!(error.placeholder, None);
    }

    #[test]
    fn screenshot_ocr_refusals_distinguish_parse_expected_and_confidence() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let placeholder = ["[publication site]".into()];
        let originals = ["fixture-archive.example".into()];
        for (input, expected, reason, code) in [
            (
                "invalid TSV".into(),
                &[][..],
                "ocr_inconclusive:parse",
                INCONCLUSIVE,
            ),
            (
                tsv(&[("ordinary", 99.0)]),
                &placeholder[..],
                "ocr_inconclusive:expected_unseen",
                INCONCLUSIVE,
            ),
            (
                tsv(&[]),
                &placeholder[..],
                "ocr_inconclusive:expected_unseen",
                INCONCLUSIVE,
            ),
            (
                tsv(&[("fixture-arch1ve.example", 79.9)]),
                &[][..],
                "ocr_inconclusive:low_confidence_near_original",
                INCONCLUSIVE,
            ),
            (
                tsv(&[("fixture-archive.example", 79.9)]),
                &[][..],
                "ocr_original_visible",
                FAILED,
            ),
        ] {
            let error = sanitizer
                .verify_ocr_detailed(&input, expected, &originals)
                .unwrap_err();
            assert_eq!(error.reason, reason);
            assert_eq!(error.code, code);
            assert_eq!(error.placeholder, None);
        }
        assert!(sanitizer
            .verify_ocr_detailed(&tsv(&[]), &[], &originals)
            .is_ok());
        assert!(sanitizer
            .verify_ocr_detailed(&tsv(&[("fixture-arch1ve.example", 80.0)]), &[], &originals)
            .is_ok());
    }

    #[test]
    fn baseline_survives_operator_only_config() {
        let config = serde_json::json!({
            "minimum_ocr_confidence": 80,
            "rules": [{"replacement": "[publication site]", "patterns": ["Fixture Archive"]}]
        });
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();
        assert_eq!(
            sanitizer.sanitize_text("home@example.test and Bearer fixture-only at Fixture Archive"),
            "[email] and [token] at [publication site]"
        );
    }

    #[test]
    fn legacy_operator_rows_follow_the_baseline() {
        let config = serde_json::json!({
            "minimum_ocr_confidence": 80,
            "rules": [
                {"replacement": "[token]", "patterns": ["FixtureSecret"]},
                {"replacement": "[email]", "patterns": ["FixtureMailbox"]},
                {"replacement": "[host]", "domains": ["private.example.test"]},
                {"replacement": "[publication site]", "patterns": ["Fixture Archive"]}
            ]
        });
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();
        let (output, counts) = sanitizer
            .sanitize_json_counted(serde_json::json!(
                "FixtureSecret FixtureMailbox private.example.test Fixture Archive user@example.test"
            ))
            .unwrap();
        assert_eq!(output, "[token] [email] [host] [publication site] [email]");
        assert_eq!(counts, [1, 0, 0, 0, 1, 1, 1, 1]);
        let placeholders: Vec<_> = sanitizer
            .rule_summaries()
            .into_iter()
            .map(|rule| rule.placeholder)
            .collect();
        assert_eq!(
            placeholders,
            [
                "[email]",
                "[token]",
                "[phone]",
                "[card]",
                "[token]",
                "[email]",
                "[host]",
                "[publication site]"
            ]
        );
    }

    #[test]
    fn operator_patterns_cannot_replace_baseline_placeholders() {
        let config = serde_json::json!({
            "minimum_ocr_confidence": 80,
            "rules": [{"replacement": "[host]", "patterns": [r"\[email\] FixtureSecret", r"\[email\]", "user@example.test"]}]
        });
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();
        let input = "user@example.test";
        assert_eq!(sanitizer.sanitize_text(input), "[email]");
        let combined = "user@example.test FixtureSecret";
        assert_eq!(sanitizer.sanitize_text(combined), "[email][host]");
        let report = dom_report(&sanitizer, &[input, combined]);
        assert_eq!(report[0]["rendered"], "[email]");
        assert_eq!(report[1]["rendered"], "[email][host]");
    }

    fn dom_report(sanitizer: &Sanitizer, inputs: &[&str]) -> Value {
        use std::io::Write;
        let mut child = std::process::Command::new("node")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/dom-fixture.cjs"
            ))
            .arg("--vectors")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("Node is required for the synthetic DOM fixture");
        let payload = serde_json::json!({
            "expression": sanitizer.sanitize_dom("restoreFixture"),
            "inputs": inputs
        });
        write!(child.stdin.take().unwrap(), "{payload}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    }

    #[test]
    fn numeric_baseline_agrees_in_rust_and_dom() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let vectors = [
            ("+1 (515) 555-0134", "[phone]"),
            ("(515) 555-0134", "[phone]"),
            ("Phone:515-555-0134", "Phone:[phone]"),
            ("515-555-0134", "[phone]"),
            ("515.555.0134", "[phone]"),
            ("+44 20 7946 0958", "[phone]"),
            ("+442079460958", "[phone]"),
            ("2026-12-14", "2026-12-14"),
            ("06:20:31", "06:20:31"),
            (
                "10.1021/acs.macromol.5b01234",
                "10.1021/acs.macromol.5b01234",
            ),
            ("978-0-306-40615-7", "978-0-306-40615-7"),
            ("2401.12345", "2401.12345"),
            ("0.28.0-58a3ca48", "0.28.0-58a3ca48"),
            ("41.5868, -93.6250", "41.5868, -93.6250"),
            ("$1,234,567.89", "$1,234,567.89"),
            ("62aff56c9906da4e", "62aff56c9906da4e"),
            ("4410293847", "4410293847"),
            ("a515-555-0134", "a515-555-0134"),
            ("é515-555-0134", "é515-555-0134"),
            ("515-555-0134/path", "515-555-0134/path"),
            ("4111 1111 1111 1111", "[card]"),
            ("4111 1111 1111 1112", "4111 1111 1111 1112"),
            ("4111111111111111", "[card]"),
            ("(4111111111111111)", "([card])"),
            ("4111-1111-1111-1111", "[card]"),
            ("3782-8224-6310-005", "[card]"),
            ("3782-8224-6310-006", "[phone]"),
            (
                "Phone 515-555-0134 and card 4111 1111 1111 1111.",
                "Phone [phone] and card [card].",
            ),
        ];
        let inputs: Vec<_> = vectors.iter().map(|&(input, _)| input).collect();
        let report = dom_report(&sanitizer, &inputs);
        for (index, (input, expected)) in vectors.into_iter().enumerate() {
            assert_eq!(sanitizer.sanitize_text(input), expected, "Rust: {input}");
            assert_eq!(report[index]["report"]["ok"], true, "DOM: {input}");
            assert_eq!(report[index]["rendered"], expected, "DOM: {input}");
            assert_eq!(report[index]["restored"], input, "restore: {input}");
        }
    }

    #[test]
    fn numeric_ocr_requires_expected_placeholders_and_refuses_residuals() {
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let expected = ["[phone]".into(), "[card]".into()];
        let clean = tsv(&[("[phone]", 95.0), ("[card]", 95.0)]);
        assert_eq!(sanitizer.verify_ocr(&clean, &expected, &[]), Ok(()));
        let incomplete = tsv(&[("[phone]", 95.0)]);
        assert_eq!(
            sanitizer.verify_ocr(&incomplete, &expected, &[]),
            Err(INCONCLUSIVE)
        );
        for words in [&["515-555-0134"][..], &["4111", "1111", "1111", "1111"]] {
            let words: Vec<_> = words.iter().map(|word| (*word, 95.0)).collect();
            assert_eq!(sanitizer.verify_ocr(&tsv(&words), &[], &[]), Err(FAILED));
        }
    }

    #[test]
    fn operator_rules_use_the_extended_placeholder_allowlist() {
        let mut config = serde_json::json!({
            "minimum_ocr_confidence": 80,
            "rules": [
                {"replacement": "[phone]", "patterns": ["FixtureLine"]},
                {"replacement": "[card]", "patterns": ["FixtureCard"]}
            ]
        });
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();
        assert_eq!(
            sanitizer.sanitize_text("FixtureLine FixtureCard"),
            "[phone] [card]"
        );
        config["rules"][1]["replacement"] = serde_json::json!("[other]");
        assert_eq!(
            Sanitizer::from_config(&config.to_string()).err(),
            Some(FAILED)
        );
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
        assert_eq!(counts, vec![3, 0, 0, 0, 0, 0]);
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
        config["rules"][1]["domains"] = serde_json::json!(["publication.example.test"]);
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
            Err(INCONCLUSIVE)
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

    #[tokio::test]
    async fn screenshot_ocr_ignores_generic_domain_suffixes() {
        let config = serde_json::json!({
            "minimum_ocr_confidence": 100,
            "rules": [{
                "replacement": "[publication site]",
                "domains": ["example-library.test", "example-other.com"]
            }]
        });
        let sanitizer = Sanitizer::from_config(&config.to_string()).unwrap();
        let image = include_bytes!("../tests/fixtures/ordinary-best.png");
        assert_eq!(
            sanitizer
                .verify(image, "[phone]", &["[phone]".into()])
                .await,
            Ok(())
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
        config["rules"][1]["domains"] = serde_json::json!(["example-library.test"]);
        config["rules"][1]["patterns"] = serde_json::json!([r"\bExample Archive\b"]);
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
            serde_json::from_str::<Value>(DEFAULT_CONFIG).unwrap()["rules"][1],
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
        config["rules"][0]["domains"] = serde_json::json!(["example.internal"]);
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

#[cfg(test)]
mod named_set_tests {
    use super::*;

    const CONFIG: &str = r#"{
        "minimum_ocr_confidence":80,
        "rules":[],
        "sets":[{
            "name":"lab-notes",
            "scope":{"url":{"value":"https://lab.example.test/notes?view=full#entries"},"title":{"value":"Notebook"}},
            "rules":[{"replacement":"[person]","patterns":["Synthetic Person"]}]
        }]
    }"#;

    #[test]
    fn named_scoped_set_loads_and_masks_without_page_context() {
        let sanitizer = Sanitizer::from_config(CONFIG).expect("named set config");
        assert_eq!(sanitizer.sanitize_text("Synthetic Person"), "[person]");
    }

    #[test]
    fn page_selection_shares_indexes_and_verification() {
        let sanitizer = Sanitizer::from_config(CONFIG).unwrap();
        let matching = "https://LAB.example.test/notes?view=full#entries";
        let other = "https://lab.example.test/notes?view=full#other";
        let input = "Synthetic Person fixture@example.test";
        let cases = [
            (Some(matching), Some("NOTEBOOK"), true),
            (Some(other), Some("Notebook"), false),
            (Some(matching), Some("Index"), false),
            (None, Some("Notebook"), true),
            (Some(matching), None, true),
            (None, None, true),
            (Some(other), None, false),
        ];
        for (url, title, applies) in cases {
            let selected = sanitizer.for_page(PageContext { url, title });
            let (text, counts) = selected.sanitize_text_counted(input);
            assert_eq!(counts, [1, 0, 0, 0, u32::from(applies)]);
            assert_eq!(
                text,
                if applies {
                    "[person] [email]"
                } else {
                    "Synthetic Person [email]"
                }
            );
            assert!(selected.verify_text(&text, &[]).is_ok());
            assert_eq!(
                selected
                    .sanitize_dom("fixture")
                    .contains("Synthetic Person"),
                applies
            );
            assert_eq!(
                selected
                    .original_tokens
                    .contains(&"synthetic".chars().collect::<Vec<_>>()),
                applies
            );
            let summaries = serde_json::to_value(selected.rule_summaries()).unwrap();
            assert_eq!(summaries[4]["index"], 4);
            assert_eq!(summaries[4]["scope"], "page-scoped");
            let output = summaries.to_string();
            for private in [
                "lab-notes",
                "lab.example.test",
                "Notebook",
                "Synthetic Person",
            ] {
                assert!(!output.contains(private));
            }
        }
    }

    #[test]
    fn invalid_sets_refuse_config() {
        let config: Value = serde_json::from_str(CONFIG).unwrap();
        let mut duplicate = config.clone();
        duplicate["sets"]
            .as_array_mut()
            .unwrap()
            .push(config["sets"][0].clone());
        for invalid in [
            duplicate.to_string(),
            r#"{"minimum_ocr_confidence":80,"rules":[],"sets":null}"#.to_owned(),
            CONFIG.replace("lab-notes", "UPPER"),
            CONFIG.replace("lab-notes", ""),
            CONFIG.replace(r#""value":"Notebook""#, r#""value":"[","mode":"regex""#),
            CONFIG.replace(
                r#""value":"Notebook""#,
                r#""value":"Notebook","mode":"literal""#,
            ),
            CONFIG.replace(
                r#""value":"Notebook""#,
                r#""value":"Notebook","extra":true"#,
            ),
            CONFIG.replace("[person]", "[custom]"),
        ] {
            assert_eq!(Sanitizer::from_config(&invalid).err(), Some(FAILED));
        }
    }

    #[test]
    fn top_level_rules_precede_sets_and_sets_keep_file_order() {
        let sanitizer = Sanitizer::from_config(r#"{
            "minimum_ocr_confidence": 80,
            "rules": [{"replacement":"[place]","patterns":["Top Fixture"]}],
            "sets": [
                {"name":"first","rules":[{"replacement":"[person]","patterns":["Top Fixture","Shared Fixture"]}]},
                {"name":"second","rules":[{"replacement":"[organization]","patterns":["Shared Fixture"]}]}
            ]
        }"#).unwrap();
        assert_eq!(
            sanitizer.sanitize_text("Top Fixture Shared Fixture fixture@example.test"),
            "[place] [person] [email]"
        );
    }

    #[test]
    fn regex_case_and_blank_fields_follow_config() {
        let config = CONFIG
            .replace(
                r#""value":"Notebook""#,
                r#""value":"^Notebook[0-9]+$","mode":"regex","match_case":true"#,
            )
            .replace("https://lab.example.test/notes?view=full#entries", "   ");
        let sanitizer = Sanitizer::from_config(&config).unwrap();
        for (title, expected) in [
            ("Notebook12", "[person]"),
            ("notebook12", "Synthetic Person"),
            ("Notebook", "Synthetic Person"),
        ] {
            let selected = sanitizer.for_page(PageContext {
                url: Some("https://other.test/"),
                title: Some(title),
            });
            assert_eq!(selected.sanitize_text("Synthetic Person"), expected);
        }
        let disabled = config.replace(
            r#""name":"lab-notes""#,
            r#""name":"lab-notes","enabled":false"#,
        );
        let sanitizer = Sanitizer::from_config(&disabled).unwrap();
        assert_eq!(
            sanitizer.sanitize_text("Synthetic Person"),
            "Synthetic Person"
        );
    }
}
