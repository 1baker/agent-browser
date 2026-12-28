mod html_detector;
mod site_detector;
mod suggestion_queue;

use site_detector::site_for_url;
use site_detector::{
    chunk_count, detect_chunks, plan_chunks, HttpDetector, SiteDetector, BUDGET, CHUNK_CHARS,
    CHUNK_LIMIT, PENDING, UNAVAILABLE, UNMASKABLE, UPSTREAM_TIMEOUT,
};
pub(crate) use suggestion_queue::{ConfiguredRule, Decision, DecisionError, RuleAction};
use suggestion_queue::{Finding, QUEUE_ERROR};

use agent_browser_cdp::{client::CdpClient, types::EvaluateResult};
use agent_browser_sanitizer::{PageContext, RuleSummary, Sanitizer, FAILED, INCONCLUSIVE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

const ISOLATED_WORLD_UNAVAILABLE: &str = "isolated_world_unavailable";

static DOM_CAPTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static STATS: std::sync::LazyLock<StatsStore> = std::sync::LazyLock::new(StatsStore::default);

#[derive(Default)]
struct StatsStore(Mutex<StatsState>);

#[derive(Default)]
struct StatsState {
    generation: Option<Arc<Generation>>,
    stats: SanitizerStats,
}

// The exact compile input is used internally for generation identity only.
pub(super) struct Generation {
    input: String,
    sanitizer: Sanitizer,
    rules: Vec<RuleSummary>,
}

impl Generation {
    pub(super) fn has_sets(&self) -> bool {
        self.sanitizer.has_sets()
    }
}

#[derive(Default)]
struct SanitizerStats {
    since_unix_ms: u64,
    counts: Vec<u64>,
    unattributed: u64,
    refusals: VecDeque<Refusal>,
}

#[derive(Serialize)]
struct Refusal {
    unix_ms: u64,
    reason: RefusalReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RefusalReason {
    LoadFailed,
    Inconclusive,
    Failed,
    DetectorUnavailable,
    DetectorUnmaskable,
    SuggestionQueueError,
}

impl SanitizerStats {
    fn refuse(&mut self, reason: RefusalReason, detail: Option<&str>) {
        if self.refusals.len() == 50 {
            self.refusals.pop_front();
        }
        self.refusals.push_back(Refusal {
            unix_ms: unix_ms(),
            reason,
            detail: detail.map(str::to_owned),
        });
    }
}

impl StatsState {
    fn load(&mut self, directory: Option<&Path>) -> Result<Arc<Generation>, &'static str> {
        let input = Sanitizer::read_config(directory.ok_or(FAILED)?)?;
        if let Some(current) = &self.generation {
            if current.input == input {
                return Ok(Arc::clone(current));
            }
        }
        let sanitizer = Sanitizer::from_config(&input)?;
        let rules = sanitizer.rule_summaries();
        self.stats = SanitizerStats {
            since_unix_ms: unix_ms(),
            counts: vec![0; rules.len()],
            ..SanitizerStats::default()
        };
        let generation = Arc::new(Generation {
            input: input.into_owned(),
            sanitizer,
            rules,
        });
        self.generation = Some(Arc::clone(&generation));
        Ok(generation)
    }
}

impl StatsStore {
    fn load(&self, directory: Option<&Path>) -> Result<Arc<Generation>, String> {
        self.load_with_detail(directory, None)
    }

    fn load_with_detail(
        &self,
        directory: Option<&Path>,
        detail: Option<&str>,
    ) -> Result<Arc<Generation>, String> {
        let mut state = self.0.lock().unwrap();
        let result = state.load(directory);
        if result.is_err() {
            state.stats.refuse(RefusalReason::LoadFailed, detail);
        }
        result.map_err(str::to_owned)
    }

    fn finish<T>(
        &self,
        generation: &Arc<Generation>,
        result: Result<(T, Vec<u32>, usize), String>,
        detail: Option<&str>,
    ) -> Result<T, String> {
        let mut state = self.0.lock().unwrap();
        if state
            .generation
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, generation))
        {
            let stats = &mut state.stats;
            match &result {
                Ok((_, counts, unattributed)) => {
                    for (total, count) in stats.counts.iter_mut().zip(counts) {
                        *total = total.saturating_add(u64::from(*count));
                    }
                    stats.unattributed = stats.unattributed.saturating_add(*unattributed as u64);
                }
                Err(error) => stats.refuse(
                    match error.as_str() {
                        INCONCLUSIVE => RefusalReason::Inconclusive,
                        UNAVAILABLE => RefusalReason::DetectorUnavailable,
                        UNMASKABLE => RefusalReason::DetectorUnmaskable,
                        QUEUE_ERROR => RefusalReason::SuggestionQueueError,
                        _ => RefusalReason::Failed,
                    },
                    detail,
                ),
            }
        }
        result.map(|(value, _, _)| value)
    }

    #[cfg(test)]
    fn observe(
        &self,
        directory: Option<&Path>,
        redact: impl FnOnce(&Sanitizer) -> Result<(Value, Vec<u32>), &'static str>,
    ) -> Result<Value, String> {
        let generation = self.load(directory)?;
        let result = redact(&generation.sanitizer)
            .map(|(value, counts)| (value, counts, 0))
            .map_err(str::to_owned);
        self.finish(&generation, result, None)
    }

    fn observe_batch<T>(
        &self,
        directory: Option<&Path>,
        site: String,
        detector: Result<Option<&dyn SiteDetector>, &'static str>,
        observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
    ) -> Result<T, String> {
        let generation = self.load(directory)?;
        self.observe_generation(
            directory,
            &generation,
            PageContext::default(),
            site,
            detector,
            observe,
        )
    }

    fn observe_generation<T>(
        &self,
        directory: Option<&Path>,
        generation: &Arc<Generation>,
        page: PageContext<'_>,
        site: String,
        detector: Result<Option<&dyn SiteDetector>, &'static str>,
        observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
    ) -> Result<T, String> {
        let sanitizer = generation.sanitizer.for_page(page);
        let result = (|| {
            let mut observation = Observation {
                sanitizer: &sanitizer,
                counts: vec![0; generation.rules.len()],
                detector: detector?,
                site,
                findings: Vec::new(),
            };
            let value = observe(&mut observation)?;
            if !observation.findings.is_empty() {
                suggestion_queue::record(
                    directory.ok_or(QUEUE_ERROR)?,
                    &observation.site,
                    &observation.findings,
                )?;
            }
            Ok((value, observation.counts, 0))
        })();
        self.finish(generation, result.map_err(str::to_owned), None)
    }

    fn response(&self, directory: Option<&Path>) -> Value {
        let mut state = self.0.lock().unwrap();
        if state.generation.is_none() && state.stats.refusals.is_empty() {
            // Bootstrap the effective snapshot before the first observation.
            // Dashboard reads never replace a populated snapshot or count refusals.
            let _ = state.load(directory);
        }
        let rules = state
            .generation
            .as_ref()
            .map_or(&[][..], |current| current.rules.as_slice());
        let stats = &state.stats;
        let suggestions = directory
            .and_then(|directory| suggestion_queue::rows(directory).ok())
            .unwrap_or_default();
        json!({
            "suggestions": suggestions,
            "since_unix_ms": stats.since_unix_ms,
            "rules": rules,
            "counts": stats.counts,
            "unattributed": stats.unattributed,
            "refusals": stats.refusals,
        })
    }
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn config_directory() -> Option<PathBuf> {
    std::env::var_os("AGENT_BROWSER_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".agent-browser")))
}

/// Use the same rule source as normal observations and reject a broken file link.
pub(crate) fn restricted_rule_input() -> Result<std::borrow::Cow<'static, str>, String> {
    let directory = config_directory().ok_or(FAILED)?;
    let input = Sanitizer::read_config(&directory)?;
    if matches!(input, std::borrow::Cow::Borrowed(_)) {
        match std::fs::symlink_metadata(directory.join("sanitizer.json")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(FAILED.into()),
        }
    }
    Ok(input)
}

pub(crate) fn load() -> Result<Arc<Sanitizer>, String> {
    let directory = config_directory().ok_or(FAILED)?;
    Sanitizer::load(&directory).map_err(str::to_owned)
}

pub(super) fn detector_configured() -> bool {
    std::env::var_os("AGENT_BROWSER_DETECTOR_URL").is_some()
}

pub(super) async fn document_origin(client: &CdpClient, session: &str) -> Option<String> {
    if !detector_configured() {
        return None;
    }
    let tree = client
        .send_command_no_params("Page.getFrameTree", Some(session))
        .await;
    Some(
        tree.ok()
            .and_then(|tree| {
                tree.pointer("/frameTree/frame/url")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default(),
    )
}

fn configured_detector() -> Result<Option<&'static HttpDetector>, &'static str> {
    static DETECTOR: std::sync::LazyLock<Result<Option<HttpDetector>, &'static str>> =
        std::sync::LazyLock::new(|| {
            std::env::var_os("AGENT_BROWSER_DETECTOR_URL")
                .map(|raw| HttpDetector::from_url(raw.to_str().ok_or(UNAVAILABLE)?))
                .transpose()
        });
    DETECTOR
        .as_ref()
        .map(Option::as_ref)
        .map_err(|error| *error)
}

fn mask_text(
    detector: &dyn SiteDetector,
    site: &str,
    text: &str,
    findings: &mut Vec<Finding>,
) -> Result<String, &'static str> {
    let spans = site_detector::detect_chunked(detector, site, text)?;
    Ok(mask_spans(text, spans, findings))
}

fn mask_spans(
    text: &str,
    spans: impl AsRef<[site_detector::Span]>,
    findings: &mut Vec<Finding>,
) -> String {
    let mut masked = text.to_owned();
    for span in spans.as_ref().iter().rev() {
        findings.push(Finding {
            kind: span.kind,
            value: text[span.start..span.end].to_owned(),
        });
        masked.replace_range(span.start..span.end, PENDING);
    }
    masked
}

fn mask_json(
    detector: &dyn SiteDetector,
    site: &str,
    value: &mut Value,
    findings: &mut Vec<Finding>,
) -> Result<(), &'static str> {
    match value {
        Value::String(text) => *text = mask_text(detector, site, text, findings)?,
        Value::Array(entries) => {
            for entry in entries {
                mask_json(detector, site, entry, findings)?;
            }
        }
        Value::Object(entries) => {
            for entry in entries.values_mut() {
                mask_json(detector, site, entry, findings)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// A counted output and all its verification share one sanitizer generation.
pub(super) fn observe_batch<T>(
    observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
) -> Result<T, String> {
    observe_batch_at(None, observe)
}

pub(super) fn observe_batch_at<T>(
    origin: Option<&str>,
    observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
) -> Result<T, String> {
    let detector =
        configured_detector().map(|detector| detector.map(|client| client as &dyn SiteDetector));
    STATS.observe_batch(
        config_directory().as_deref(),
        site_for_url(origin),
        detector,
        observe,
    )
}

pub(super) fn observation_generation() -> Result<Arc<Generation>, String> {
    STATS.load(config_directory().as_deref())
}

#[cfg(test)]
pub(super) fn test_generation(config: &str) -> Arc<Generation> {
    let sanitizer = Sanitizer::from_config(config).unwrap();
    Arc::new(Generation {
        rules: sanitizer.rule_summaries(),
        sanitizer,
        input: config.to_owned(),
    })
}

pub(super) fn observe_generation_at<T>(
    generation: &Arc<Generation>,
    page: PageContext<'_>,
    origin: Option<&str>,
    observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
) -> Result<T, String> {
    let detector =
        configured_detector().map(|detector| detector.map(|client| client as &dyn SiteDetector));
    STATS.observe_generation(
        config_directory().as_deref(),
        generation,
        page,
        site_for_url(origin),
        detector,
        observe,
    )
}

pub(super) struct Observation<'a> {
    sanitizer: &'a Sanitizer,
    counts: Vec<u32>,
    detector: Option<&'a dyn SiteDetector>,
    site: String,
    findings: Vec<Finding>,
}

impl Observation<'_> {
    pub(super) fn text(&mut self, text: &str) -> Result<String, &'static str> {
        let (text, counts) = self.sanitizer.sanitize_text_counted(text);
        self.sanitizer.verify_text(&text, &[])?;
        self.add_counts(counts);
        match self.detector {
            Some(detector) => mask_text(detector, &self.site, &text, &mut self.findings),
            None => Ok(text),
        }
    }

    pub(super) fn verify_joined(&self, text: &str) -> Result<(), &'static str> {
        self.sanitizer.verify_joined(text)?;
        if let Some(detector) = self.detector {
            let post_rule = self.sanitizer.sanitize_text(text);
            confirm_joined_is_masked(detector, &self.site, &post_rule, &self.findings)?;
        }
        Ok(())
    }

    pub(super) fn json(&mut self, value: Value) -> Result<Value, &'static str> {
        let (mut value, counts) = self.sanitizer.sanitize_json_counted(value)?;
        self.add_counts(counts);
        if let Some(detector) = self.detector {
            mask_json(detector, &self.site, &mut value, &mut self.findings)?;
        }
        Ok(value)
    }

    fn add_counts(&mut self, counts: Vec<u32>) {
        for (total, count) in self.counts.iter_mut().zip(counts) {
            *total = total.saturating_add(count);
        }
    }
}

/// Record load failures for guards that have no output to redact.
pub(super) fn check_config() -> Result<(), String> {
    STATS.load(config_directory().as_deref()).map(|_| ())
}

pub(crate) fn decide_sanitizer_suggestion(
    id: &str,
    decision: Decision,
) -> Result<usize, DecisionError> {
    if !suggestion_queue::valid_id(id) {
        return Err(DecisionError::Unknown);
    }
    let directory = config_directory().ok_or(DecisionError::Storage)?;
    suggestion_queue::decide(&directory, id, decision)
}

pub(crate) fn configured_sanitizer_rules() -> Result<Vec<ConfiguredRule>, DecisionError> {
    let directory = config_directory().ok_or(DecisionError::Storage)?;
    suggestion_queue::configured_rules(&directory)
}

pub(crate) fn update_sanitizer_rule(id: &str, action: RuleAction) -> Result<(), DecisionError> {
    let directory = config_directory().ok_or(DecisionError::Storage)?;
    suggestion_queue::update_rule(&directory, id, action)
}

pub(crate) fn sanitizer_stats() -> Value {
    STATS.response(config_directory().as_deref())
}

pub(crate) fn sanitize_json(value: Value) -> Result<Value, String> {
    sanitize_json_at(None, value)
}

pub(crate) fn sanitize_json_at(origin: Option<&str>, value: Value) -> Result<Value, String> {
    observe_batch_at(origin, |observation| observation.json(value))
}

/// Redact page HTML and refuse values that still match across markup boundaries.
pub(crate) fn sanitize_html(html: String, origin: String) -> Result<Value, String> {
    let context = origin.clone();
    observe_batch_at(Some(&context), |observation| {
        let (mut value, counts) = observation
            .sanitizer
            .sanitize_json_counted(json!({ "html": html, "origin": origin }))?;
        if let Some(detector) = observation.detector {
            let html = value["html"].as_str().ok_or(UNMASKABLE)?;
            value["html"] = Value::String(html_detector::mask_html(
                detector,
                &observation.site,
                html,
                &mut observation.findings,
            )?);
            mask_json(
                detector,
                &observation.site,
                &mut value["origin"],
                &mut observation.findings,
            )?;
        }
        observation
            .sanitizer
            .verify_markup(value["html"].as_str().ok_or(UNMASKABLE)?)?;
        observation.add_counts(counts);
        Ok(value)
    })
}

#[cfg(test)]
fn redact_html(
    sanitizer: &Sanitizer,
    html: String,
    origin: String,
) -> Result<(Value, Vec<u32>), &'static str> {
    let (value, counts) =
        sanitizer.sanitize_json_counted(json!({ "html": html, "origin": origin }))?;
    sanitizer.verify_markup(value["html"].as_str().unwrap_or_default())?;
    Ok((value, counts))
}

/// Add fixed human-handoff metadata after sanitizing the payload.
/// A missing check result is serialized as null with the reason "check_unavailable".
pub(super) fn with_human_needed(mut data: Value, human_needed: impl Into<Option<bool>>) -> Value {
    let human_needed = human_needed.into();
    let reason = match human_needed {
        Some(true) => Some("challenge"),
        Some(false) => None,
        None => Some("check_unavailable"),
    };
    data["human_needed"] = json!(human_needed);
    data["human_needed_reason"] = json!(reason);
    data
}

pub(super) async fn human_needed_cdp(client: &CdpClient, session: &str) -> Option<bool> {
    // Create a fresh read-only world for each handoff check.
    let name = format!("agent-browser-human-handoff-{}", uuid::Uuid::new_v4());
    let context = create_isolated_world(client, Some(session), &name)
        .await
        .ok()?;
    evaluate(
        client,
        Some(session),
        context,
        Sanitizer::human_handoff_dom(),
    )
    .await
    .ok()
    .map(|data| data["human_needed"] == Value::Bool(true))
}

#[derive(Deserialize)]
struct DomObservation {
    #[serde(default)]
    human_needed: bool,
    expected: Vec<String>,
    #[serde(rename = "viewportExpected")]
    viewport_expected: Option<Vec<String>>,
    originals: Vec<String>,
    text: String,
    nodes: Option<Vec<String>>,
    positions: Option<Vec<(usize, usize)>>,
    rendered: Option<String>,
    origin: Option<String>,
}

impl DomObservation {
    fn parse(value: Value) -> Result<Self, CaptureFailure> {
        match value["ok"].as_bool() {
            Some(true) => serde_json::from_value(value)
                .map_err(|_| CaptureFailure::dom("observation_invalid")),
            Some(false) => {
                // The page can return arbitrary strings. Only closed DOM reasons
                // may reach the response or the blocked-output record.
                let reason = value["reason"]
                    .as_str()
                    .filter(|reason| is_script_dom_reason(reason))
                    .unwrap_or("observation_invalid");
                Err(CaptureFailure::dom(reason))
            }
            None => Err(CaptureFailure::dom("observation_invalid")),
        }
    }
}

async fn create_isolated_world(
    client: &CdpClient,
    session: Option<&str>,
    world_name: &str,
) -> Result<i64, &'static str> {
    let tree = client
        .send_command_no_params("Page.getFrameTree", session)
        .await
        .map_err(|_| ISOLATED_WORLD_UNAVAILABLE)?;
    let frame_id = tree
        .pointer("/frameTree/frame/id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or(ISOLATED_WORLD_UNAVAILABLE)?;
    let world = client
        .send_command(
            "Page.createIsolatedWorld",
            Some(json!({
                "frameId": frame_id,
                "worldName": world_name,
                "grantUniveralAccess": false,
            })),
            session,
        )
        .await
        .map_err(|_| ISOLATED_WORLD_UNAVAILABLE)?;
    world["executionContextId"]
        .as_i64()
        .filter(|id| *id > 0)
        .ok_or(ISOLATED_WORLD_UNAVAILABLE)
}

async fn evaluate(
    client: &CdpClient,
    session: Option<&str>,
    context_id: i64,
    expression: String,
) -> Result<Value, String> {
    let result = client
        .send_command(
            "Runtime.evaluate",
            Some(json!({
                "expression": expression,
                "contextId": context_id,
                "returnByValue": true,
                "awaitPromise": false,
            })),
            session,
        )
        .await
        .map_err(|_| ISOLATED_WORLD_UNAVAILABLE)?;
    let result: EvaluateResult =
        serde_json::from_value(result).map_err(|_| ISOLATED_WORLD_UNAVAILABLE)?;
    if result.exception_details.is_some() {
        return Err(ISOLATED_WORLD_UNAVAILABLE.into());
    }
    result
        .result
        .value
        .ok_or_else(|| ISOLATED_WORLD_UNAVAILABLE.into())
}

#[derive(Debug)]
struct CaptureFailure {
    error: String,
    detail: String,
    retry_capture: CaptureRetry,
}

#[derive(Debug, PartialEq, Eq)]
enum CaptureRetry {
    None,
    PreEdit,
    FocusedEditor,
    ViewportProjection,
}

impl CaptureFailure {
    fn new(error: impl Into<String>, stage: &str) -> Self {
        Self {
            error: error.into(),
            detail: stage.into(),
            retry_capture: CaptureRetry::None,
        }
    }

    fn dom(reason: &str) -> Self {
        Self::new(FAILED, &format!("dom_redaction:{reason}"))
    }

    fn response_error(self, include_detail: bool) -> String {
        if include_detail
            && (matches!(self.error.as_str(), FAILED | INCONCLUSIVE)
                || known_detector_detail(&self.error, &self.detail))
        {
            format!("{}:{}", self.error, self.detail)
        } else {
            self.error
        }
    }
}

pub(super) fn isolated_world_unavailable_error() -> String {
    CaptureFailure::dom(ISOLATED_WORLD_UNAVAILABLE).response_error(true)
}

impl From<agent_browser_sanitizer::ScreenshotVerificationError> for CaptureFailure {
    fn from(error: agent_browser_sanitizer::ScreenshotVerificationError) -> Self {
        let mut failure = Self::new(error.code, error.reason);
        if let Some(placeholder) = error.placeholder {
            failure.detail.push(':');
            failure.detail.push_str(placeholder);
        }
        failure
    }
}

fn is_script_dom_reason(reason: &str) -> bool {
    match reason.split_once(':') {
        None => matches!(
            reason,
            "document_without_body"
                | "key_unset"
                | "rendered_text_match"
                | "text_apply_error"
                | "text_check_failed"
                | "viewport_check_failed"
        ),
        Some(("mask_apply_error" | "mask_check_failed", kind)) => {
            matches!(
                kind,
                "media" | "frame" | "css_image" | "pseudo" | "control" | "detector_text"
            )
        }
        Some(("traversal_error", location)) => {
            let Some((phase, class)) = location.split_once(':') else {
                return false;
            };
            matches!(
                phase,
                "walk_text"
                    | "walk_next"
                    | "walk_visible"
                    | "walk_control"
                    | "walk_frame"
                    | "walk_shadow"
                    | "walk_style"
                    | "rendered_recheck"
            ) && matches!(
                class,
                "TypeError"
                    | "SecurityError"
                    | "InvalidStateError"
                    | "NotSupportedError"
                    | "RangeError"
                    | "other"
            )
        }
        _ => false,
    }
}

const DETECTOR_APPLY_REFUSED: &str = "detector_apply_refused";
const DETECTOR_SCOPE_CHANGED: &str = "detector_scope_changed";
const DETECTOR_CONFIRM_UNMATCHED: &str = "detector_confirm_unmatched";
const DETECTOR_FINAL_RESIDUAL: &str = "detector_final_residual";

fn known_detector_detail(code: &str, detail: &str) -> bool {
    match detail {
        DETECTOR_APPLY_REFUSED
        | DETECTOR_SCOPE_CHANGED
        | DETECTOR_CONFIRM_UNMATCHED
        | DETECTOR_FINAL_RESIDUAL => code == UNMASKABLE,
        BUDGET => matches!(code, BUDGET | UNMASKABLE),
        UNAVAILABLE => matches!(code, UNAVAILABLE | QUEUE_ERROR),
        _ => false,
    }
}

pub(super) fn screenshot_error_detail(error: &str) -> Option<(&str, &str)> {
    let (code, detail) = error.split_once(':')?;
    if known_detector_detail(code, detail) {
        return Some((code, detail));
    }
    if !matches!(code, FAILED | INCONCLUSIVE) {
        return None;
    }
    if let Some(reason) = detail.strip_prefix("dom_redaction:") {
        return (code == FAILED
            && (matches!(
                reason,
                "evaluate_error"
                    | "observation_invalid"
                    | "restore_failed"
                    | ISOLATED_WORLD_UNAVAILABLE
            ) || is_script_dom_reason(reason)))
        .then_some((code, detail));
    }
    if let Some(cause) = detail.strip_prefix("ocr_inconclusive:") {
        return (code == INCONCLUSIVE
            && matches!(
                cause,
                "timeout"
                    | "ocr_error"
                    | "parse"
                    | "expected_unseen"
                    | "low_confidence_near_original"
            ))
        .then_some((code, detail));
    }
    let (stage, placeholder) = detail
        .split_once(':')
        .map_or((detail, None), |(stage, label)| (stage, Some(label)));
    if !matches!(stage, "ocr_original_visible" | "verify_error")
        || placeholder.is_some_and(|label| !agent_browser_sanitizer::is_placeholder(label))
    {
        return None;
    }
    Some((code, detail))
}

async fn verify_image(
    sanitizer: &Sanitizer,
    encoded: &str,
    observation: &DomObservation,
    viewport_only: bool,
) -> Result<(), CaptureFailure> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| CaptureFailure::new(INCONCLUSIVE, "verify_error"))?;
    let expected = if viewport_only {
        observation
            .viewport_expected
            .as_deref()
            .unwrap_or(&observation.expected)
    } else {
        &observation.expected
    };
    sanitizer
        .verify_screenshot(&bytes, &observation.text, expected, &observation.originals)
        .await
        .map_err(CaptureFailure::from)
}

/// Apply the same gate to CDP exports that return bytes without saving a file.
pub(crate) async fn capture_cdp<C>(
    client: &CdpClient,
    session: Option<&str>,
    capture: impl Fn() -> C,
    include_detail: bool,
) -> Result<String, String>
where
    C: Future<Output = Result<String, String>>,
{
    capture_cdp_with_viewport(client, session, capture, include_detail, false)
        .await
        .map(|(encoded, _)| encoded)
}

fn uses_viewport_expectations(options: &super::screenshot::ScreenshotOptions) -> bool {
    !options.full_page && options.selector.is_none()
}

pub(super) async fn capture_screenshot_cdp<C>(
    client: &CdpClient,
    session: Option<&str>,
    capture: impl Fn() -> C,
    options: &super::screenshot::ScreenshotOptions,
) -> Result<(String, bool), String>
where
    C: Future<Output = Result<String, String>>,
{
    capture_cdp_with_viewport(
        client,
        session,
        capture,
        options.include_sanitizer_detail,
        uses_viewport_expectations(options),
    )
    .await
}

async fn capture_cdp_with_viewport<C>(
    client: &CdpClient,
    session: Option<&str>,
    capture: impl Fn() -> C,
    include_detail: bool,
    viewport_only: bool,
) -> Result<(String, bool), String>
where
    C: Future<Output = Result<String, String>>,
{
    // Keep edits, checks and restoration in the same per-capture realm.
    // Cache creation failure too, so cleanup cannot create a different world.
    let world = tokio::sync::OnceCell::new();
    capture_with_dom_scope(
        |expression| async {
            let context = world
                .get_or_init(|| async {
                    let name = format!("agent-browser-sanitizer-{}", uuid::Uuid::new_v4());
                    create_isolated_world(client, session, &name).await
                })
                .await;
            match context {
                Ok(id) => evaluate(client, session, *id, expression).await,
                Err(reason) => Err((*reason).into()),
            }
        },
        capture,
        include_detail,
        None,
        viewport_only,
    )
    .await
}

#[cfg(test)]
pub(super) async fn capture_with_dom<F, C>(
    evaluate: impl Fn(String) -> F,
    capture: impl Fn() -> C,
    include_detail: bool,
    origin: Option<&str>,
) -> Result<(String, bool), String>
where
    F: Future<Output = Result<Value, String>>,
    C: Future<Output = Result<String, String>>,
{
    capture_with_dom_scope(evaluate, capture, include_detail, origin, false).await
}

async fn capture_with_dom_scope<F, C>(
    evaluate: impl Fn(String) -> F,
    capture: impl Fn() -> C,
    include_detail: bool,
    origin: Option<&str>,
    viewport_only: bool,
) -> Result<(String, bool), String>
where
    F: Future<Output = Result<Value, String>>,
    C: Future<Output = Result<String, String>>,
{
    STATS
        .capture_at(
            config_directory().as_deref(),
            evaluate,
            capture,
            origin,
            viewport_only,
        )
        .await
        .map_err(|failure| failure.response_error(include_detail))
}

impl StatsStore {
    #[cfg(test)]
    async fn capture<F, C>(
        &self,
        directory: Option<&Path>,
        evaluate: impl Fn(String) -> F,
        capture: impl Fn() -> C,
    ) -> Result<String, CaptureFailure>
    where
        F: Future<Output = Result<Value, String>>,
        C: Future<Output = Result<String, String>>,
    {
        self.capture_at(directory, evaluate, capture, None, false)
            .await
            .map(|(encoded, _)| encoded)
    }

    async fn capture_at<F, C>(
        &self,
        directory: Option<&Path>,
        evaluate: impl Fn(String) -> F,
        capture: impl Fn() -> C,
        origin: Option<&str>,
        viewport_only: bool,
    ) -> Result<(String, bool), CaptureFailure>
    where
        F: Future<Output = Result<Value, String>>,
        C: Future<Output = Result<String, String>>,
    {
        let generation = self
            .load_with_detail(directory, Some("verify_error"))
            .map_err(|error| CaptureFailure::new(error, "verify_error"))?;
        match capture_verified(
            &generation.sanitizer,
            directory,
            &evaluate,
            capture,
            origin,
            viewport_only,
        )
        .await
        {
            Ok((encoded, originals, human_needed)) => self
                .finish(
                    &generation,
                    Ok(((encoded, human_needed), Vec::new(), originals)),
                    None,
                )
                .map_err(|error| CaptureFailure::new(error, "verify_error")),
            Err(failure) => {
                let _ = self.finish::<()>(
                    &generation,
                    Err(failure.error.clone()),
                    Some(&failure.detail),
                );
                Err(failure)
            }
        }
    }
}

async fn capture_verified<F, C>(
    sanitizer: &Sanitizer,
    directory: Option<&Path>,
    evaluate: &impl Fn(String) -> F,
    capture: impl Fn() -> C,
    origin: Option<&str>,
    viewport_only: bool,
) -> Result<(String, usize, bool), CaptureFailure>
where
    F: Future<Output = Result<Value, String>>,
    C: Future<Output = Result<String, String>>,
{
    let detector = configured_detector()
        .map_err(|error| CaptureFailure::new(error, UNAVAILABLE))?
        .map(|detector| detector as &dyn SiteDetector);
    capture_with_detector(
        sanitizer,
        directory,
        evaluate,
        capture,
        origin,
        viewport_only,
        detector,
    )
    .await
}

async fn capture_with_detector<F, C>(
    sanitizer: &Sanitizer,
    directory: Option<&Path>,
    evaluate: &impl Fn(String) -> F,
    capture: impl Fn() -> C,
    origin: Option<&str>,
    viewport_only: bool,
    detector: Option<&dyn SiteDetector>,
) -> Result<(String, usize, bool), CaptureFailure>
where
    F: Future<Output = Result<Value, String>>,
    C: Future<Output = Result<String, String>>,
{
    let capture_lock = DOM_CAPTURE.lock().await;
    let started = std::time::Instant::now();
    let mut retries = 0;
    let mut retried_focused_editor = false;
    let mut recaptured = false;
    let mut mask_reset_text = false;
    loop {
        let key = format!("__agent_browser_redact_{}", uuid::Uuid::new_v4().simple());
        let expression = sanitizer.sanitize_screenshot_dom_with_text_mask(
            &key,
            detector.is_some(),
            viewport_only,
            mask_reset_text,
        );
        let observation = match evaluate(expression).await {
            Ok(observed) => DomObservation::parse(observed),
            Err(error) if super::action_runtime::runtime::is_stale_page_session_error(&error) => {
                Err(CaptureFailure::new(
                    "No session with given id",
                    "dom_redaction:evaluate_error",
                ))
            }
            Err(error) if error == ISOLATED_WORLD_UNAVAILABLE => {
                Err(CaptureFailure::dom(ISOLATED_WORLD_UNAVAILABLE))
            }
            Err(_) => Err(CaptureFailure::dom("evaluate_error")),
        };
        let mut observation = match observation {
            Ok(observation) => observation,
            Err(error) => {
                let _ = evaluate(Sanitizer::restore_dom(&key)).await;
                return Err(error);
            }
        };
        if let Err(error) =
            sanitizer.verify_screenshot_text(&observation.text, &observation.expected)
        {
            let _ = evaluate(Sanitizer::restore_dom(&key)).await;
            return Err(error.into());
        }
        let detector_originals = if let Some(detector) = detector {
            let site = site_for_url(Some(
                origin.or(observation.origin.as_deref()).unwrap_or_default(),
            ));
            apply_dom_detector(
                detector,
                directory,
                DetectorCapture {
                    key: &key,
                    viewport_only,
                    started,
                    report: &report_detector_request,
                },
                &observation,
                evaluate,
                &site,
            )
            .await
        } else {
            Ok(Vec::new())
        };
        let can_retry = || {
            !recaptured
                && !retried_focused_editor
                && retries < DETECTOR_CAPTURE_RETRIES
                && started.elapsed() < DETECTOR_NODE_BUDGET
        };
        let can_recapture = || retries == 0 && can_retry();
        let detector_originals = match detector_originals {
            Ok(originals) => originals,
            Err(error) => {
                let viewport_projection = error.retry_capture == CaptureRetry::ViewportProjection;
                let retry_allowed = match error.retry_capture {
                    CaptureRetry::None => false,
                    CaptureRetry::ViewportProjection => can_recapture(),
                    CaptureRetry::PreEdit | CaptureRetry::FocusedEditor => can_retry(),
                };
                if !retry_allowed {
                    let _ = evaluate(Sanitizer::restore_dom(&key)).await;
                    return Err(error);
                }
                let cleanup = format!(
                "(() => {{ const restore = globalThis[{}]; return restore?.beforeDetectorRetry?.() === true; }})()",
                json!(key),
            );
                if evaluate(cleanup).await.ok() != Some(Value::Bool(true))
                    || started.elapsed() >= DETECTOR_NODE_BUDGET
                {
                    return Err(error);
                }
                if viewport_projection {
                    log_recapture(&key, "viewport_projection");
                    recaptured = true;
                }
                retries += 1;
                retried_focused_editor = error.retry_capture == CaptureRetry::FocusedEditor;
                continue;
            }
        };
        if detector.is_some() {
            let checked = evaluate(format!(
                "globalThis[{}]?.checkDetector?.(\"pre_capture\")",
                json!(key),
            ))
            .await;
            if let Some(failure) = detector_capture_check(&key, "pre_capture", &checked) {
                let restored = evaluate(Sanitizer::restore_dom(&key)).await;
                let reason = checked.as_ref().ok().and_then(Value::as_str);
                let cleanup_verified = match reason {
                    Some("viewport_projection") => restore_allows_recapture(&restored),
                    Some("disconnected") => restored.as_ref().ok() == Some(&Value::Bool(true)),
                    _ => false,
                };
                if let Some(reason) = reason.filter(|_| can_recapture() && cleanup_verified) {
                    log_recapture(&key, reason);
                    recaptured = true;
                    retries += 1;
                    continue;
                }
                return Err(failure);
            }
        }
        let capture_budget = if recaptured {
            DETECTOR_TOTAL_BUDGET
                .saturating_sub(started.elapsed())
                .min(Duration::from_secs(20))
        } else {
            Duration::from_secs(20)
        };
        if capture_budget.is_zero() {
            let _ = evaluate(Sanitizer::restore_dom(&key)).await;
            return Err(CaptureFailure::dom("restore_failed"));
        }
        let captured = timeout(capture_budget, capture()).await;
        let checked = if detector.is_some() {
            evaluate(format!("globalThis[{}]?.checkDetector?.()", json!(key),)).await
        } else {
            Ok(Value::Bool(true))
        };
        let restored = evaluate(Sanitizer::restore_capture_dom(&key, &detector_originals)).await;
        if restored.as_ref().err().map(String::as_str) == Some(ISOLATED_WORLD_UNAVAILABLE) {
            return Err(CaptureFailure::dom(ISOLATED_WORLD_UNAVAILABLE));
        }
        let outcome = restored.as_ref().ok().and_then(restore_failure);
        if let Some(outcome) = &outcome {
            if let Ok(restored) = &restored {
                log_restore_details(&key, restored);
                if let Some(record) = scope_detail_record(&key, &restored["scopeDetail"]) {
                    write_detector_diagnostic(&format!("sanitizer_dom_scope_detail {record}"));
                }
            }
            write_detector_diagnostic(&format!(
                "sanitizer_dom_restore restore_failed:{}",
                outcome.reason
            ));
        }
        let guard_failure = detector_capture_check(&key, "post_capture", &checked);
        let post_edit_mismatch =
            checked.as_ref().ok().and_then(Value::as_str) == Some("post_apply_edit_mismatch");
        let retry_restore = outcome.as_ref().filter(|outcome| {
            outcome.retry && (guard_failure.is_none() || outcome.mask_text && post_edit_mismatch)
        });
        // Every refused capture is discarded. A fresh attempt must pass the
        // normal detector, restoration, and image checks on its own pixels.
        if can_recapture() && matches!(&captured, Ok(Ok(_))) {
            let reason = if post_edit_mismatch && restore_allows_recapture(&restored) {
                Some("post_apply_edit_mismatch")
            } else {
                retry_restore.map(|outcome| outcome.reason)
            };
            if let Some(reason) = reason {
                log_recapture(&key, reason);
                recaptured = true;
                mask_reset_text = retry_restore.is_some_and(|outcome| outcome.mask_text);
                retries += 1;
                continue;
            }
        }
        if let Some(failure) = guard_failure {
            return Err(failure);
        }
        if restored.as_ref().ok() != Some(&Value::Bool(true)) {
            if !outcome.is_some_and(|outcome| outcome.scope_verified) {
                return Err(CaptureFailure::dom("restore_failed"));
            }
            observation.originals.extend(detector_originals);
        }
        drop(capture_lock);
        let encoded = captured
            .map_err(|_| CaptureFailure::new(INCONCLUSIVE, "verify_error"))?
            .map_err(|error| CaptureFailure::new(error, "verify_error"))?;
        verify_image(sanitizer, &encoded, &observation, viewport_only).await?;
        return Ok((
            encoded,
            observation.originals.len(),
            observation.human_needed,
        ));
    }
}

struct RestoreFailure<'a> {
    reason: &'a str,
    retry: bool,
    mask_text: bool,
    scope_verified: bool,
}

fn is_restore_check_reason(check: &str) -> bool {
    matches!(check, "text_check_failed" | "viewport_check_failed")
        || check.starts_with("mask_check_failed:") && is_script_dom_reason(check)
}

fn restore_failure(outcome: &Value) -> Option<RestoreFailure<'_>> {
    let reason = outcome.get("reason")?.as_str()?;
    let undo = outcome.get("undo")?.as_bool()?;
    let integrity = if undo {
        let check = reason.strip_prefix("integrity:")?;
        if !is_restore_check_reason(check) {
            return None;
        }
        true
    } else {
        if !matches!(
            reason,
            "missing" | "undo:disconnected" | "undo:page_rewrote" | "undo:failed"
        ) {
            return None;
        }
        false
    };
    let ownership_undo = matches!(reason, "undo:disconnected" | "undo:page_rewrote");
    Some(RestoreFailure {
        reason,
        retry: (integrity || ownership_undo) && outcome["retry"] == Value::Bool(true),
        mask_text: reason == "integrity:text_check_failed"
            || ownership_undo
                && outcome["scopeDetail"]["textResetToOriginal"]
                    .as_u64()
                    .is_some_and(|count| (1..=16).contains(&count)),
        scope_verified: ownership_undo && outcome["scopeVerified"] == Value::Bool(true),
    })
}

fn restore_allows_recapture(restored: &Result<Value, String>) -> bool {
    restored.as_ref().ok().is_some_and(|value| {
        value == &Value::Bool(true)
            || restore_failure(value)
                .is_some_and(|failure| !matches!(failure.reason, "missing" | "undo:failed"))
    })
}

fn log_recapture(key: &str, reason: &str) {
    write_detector_diagnostic(&format!(
        "sanitizer_dom_restore recapture_started:{reason} captureId={key}"
    ));
}

fn scope_detail_record(key: &str, detail: &Value) -> Option<Value> {
    let fields = detail.as_object()?;
    let failed_checks = detail["failedChecks"].as_array()?;
    let scope_failure = detail["scopeFailure"].as_str()?;
    // Validate the entire record before logging. No arbitrary page fields or
    // arbitrary strings may survive, even alongside otherwise valid fields.
    if fields.len() != 12
        || [
            "rescannable",
            "textOwnershipLoss",
            "styleOwnershipLoss",
            "replacementScopeClean",
            "retry",
        ]
        .iter()
        .any(|field| !detail[*field].is_boolean())
        || [
            "textResetToOriginal",
            "parentStyleRewritten",
            "scopeUnderRewrittenStyle",
            "supersededChecks",
            "duplicateStyleRegistrations",
        ]
        .iter()
        .any(|field| detail[*field].as_u64().is_none_or(|count| count > 16))
        || detail["supersededChecks"].as_u64()? > failed_checks.len() as u64
        || failed_checks.len() > 16
        || failed_checks
            .iter()
            .any(|check| !check.as_str().is_some_and(is_restore_check_reason))
        || !matches!(
            scope_failure,
            "none"
                | "not_run"
                | "scan_error"
                | "frame"
                | "body_text"
                | "text_node"
                | "textarea"
                | "input"
                | "media"
                | "css_image"
                | "pseudo"
                | "shadow"
                | "accumulated_text"
        )
    {
        return None;
    }
    let mut record = fields.clone();
    record.insert("captureId".to_owned(), json!(key));
    Some(Value::Object(record))
}

fn log_restore_details(key: &str, outcome: &Value) {
    let Some(details) = outcome["undoDetails"].as_array() else {
        return;
    };
    for detail in details.iter().take(16) {
        let (Some(kind), Some(error), Some(connected), Some(tag), Some(ordinal)) = (
            detail["kind"].as_str(),
            detail["error"].as_str(),
            detail["connected"].as_bool(),
            detail["tag"].as_str(),
            detail["ordinal"].as_u64(),
        ) else {
            continue;
        };
        // The page outcome is untrusted. Only log closed names and typed fields
        // also accepted by the producer in dom.js.
        if !matches!(
            kind,
            "text" | "attribute" | "style" | "mask_remove" | "value" | "other"
        ) || !matches!(
            error,
            "returned_false"
                | "undo:page_rewrote"
                | "undo:style_mismatch"
                | "undo:disconnected"
                | "other_exception"
                | "Error"
                | "TypeError"
                | "RangeError"
                | "ReferenceError"
                | "SyntaxError"
                | "DOMException"
                | "DOMException:NotSupportedError"
                | "DOMException:InvalidStateError"
                | "DOMException:NoModificationAllowedError"
                | "DOMException:NotFoundError"
                | "DOMException:SecurityError"
                | "DOMException:HierarchyRequestError"
        ) || !matches!(
            tag,
            "a" | "article"
                | "body"
                | "button"
                | "canvas"
                | "div"
                | "em"
                | "form"
                | "html"
                | "iframe"
                | "img"
                | "input"
                | "label"
                | "li"
                | "main"
                | "p"
                | "section"
                | "span"
                | "strong"
                | "style"
                | "svg"
                | "textarea"
                | "video"
                | "other"
        ) {
            continue;
        }
        let record = json!({
            "captureId": key, "kind": kind, "error": error, "connected": connected,
            "tag": tag, "ordinal": ordinal,
        });
        write_detector_diagnostic(&format!("sanitizer_dom_restore_detail {record}"));
    }
}

const DETECTOR_CAPTURE_RETRIES: usize = 2;
const DETECTOR_NODE_BUDGET: Duration = Duration::from_secs(17);
const DETECTOR_TOTAL_BUDGET: Duration = Duration::from_secs(22);
const DETECTOR_EXTRA_ROUNDS: usize = 2;
const FINAL_GROWTH_PER_SPAN: usize = 16;

#[derive(Deserialize)]
struct DetectorProjection {
    rendered: String,
    positions: Option<Vec<(usize, usize)>>,
    #[serde(default)]
    masked: Vec<usize>,
}

fn detector_dom_detail(reason: Option<&str>) -> &'static str {
    match reason {
        Some(DETECTOR_SCOPE_CHANGED) => DETECTOR_SCOPE_CHANGED,
        _ => DETECTOR_APPLY_REFUSED,
    }
}

fn detector_apply_guard(result: &Value) -> Option<&'static str> {
    if result.get("reason")?.as_str()? != DETECTOR_APPLY_REFUSED {
        return None;
    }
    detector_guard(result.get("guard")?.as_str()?)
}

const MASK_DRIFT_GUARDS: [&str; 5] = [
    "multi_child",
    "tag",
    "disconnected",
    "zero_rect",
    "viewport_projection",
];

fn detector_guard(guard: &str) -> Option<&'static str> {
    // These are the literal check names emitted by dom.js. Page-provided
    // strings cannot enter the diagnostic log or grant a new capture.
    [
        "edits_length",
        "edits_not_intact",
        "post_apply_edit_mismatch",
        "post_apply_node_disconnected",
        "post_apply_rendered_text_changed",
        "post_apply_check_failed",
        "post_apply_check_failed:viewport_check_failed",
        "post_apply_check_failed:mask_check_failed:media",
        "post_apply_check_failed:mask_check_failed:frame",
        "post_apply_check_failed:mask_check_failed:css_image",
        "post_apply_check_failed:mask_check_failed:pseudo",
        "post_apply_check_failed:mask_check_failed:control",
        "post_apply_check_failed:mask_check_failed:detector_text",
        "check:text_check_failed",
        "check:viewport_check_failed",
        "check:mask_check_failed:media",
        "check:mask_check_failed:frame",
        "check:mask_check_failed:css_image",
        "check:mask_check_failed:pseudo",
        "check:mask_check_failed:control",
        DETECTOR_SCOPE_CHANGED,
    ]
    .into_iter()
    .chain(MASK_DRIFT_GUARDS)
    .find(|name| *name == guard)
}

fn log_detector_guard(key: &str, phase: &str, guard: &'static str) {
    let record = json!({ "captureId": key, "phase": phase, "guard": guard });
    write_detector_diagnostic(&format!("sanitizer_detector_guard {record}"));
}

fn detector_capture_check(
    key: &str,
    phase: &str,
    checked: &Result<Value, String>,
) -> Option<CaptureFailure> {
    if checked.as_ref().err().map(String::as_str) == Some(ISOLATED_WORLD_UNAVAILABLE) {
        return Some(CaptureFailure::dom(ISOLATED_WORLD_UNAVAILABLE));
    }
    if checked.as_ref().ok() == Some(&Value::Bool(true)) {
        return None;
    }
    let reason = checked.as_ref().ok().and_then(Value::as_str);
    if let Some(guard) = reason.and_then(detector_guard) {
        log_detector_guard(key, phase, guard);
    }
    Some(detector_failure(UNMASKABLE, detector_dom_detail(reason)))
}

fn detector_failure(code: &'static str, stage: &'static str) -> CaptureFailure {
    match code {
        BUDGET => CaptureFailure::new(BUDGET, BUDGET),
        UNAVAILABLE | QUEUE_ERROR => CaptureFailure::new(code, UNAVAILABLE),
        ISOLATED_WORLD_UNAVAILABLE => CaptureFailure::dom(ISOLATED_WORLD_UNAVAILABLE),
        _ => CaptureFailure::new(UNMASKABLE, stage),
    }
}

/// Map rendered byte ranges to the original scan's node indexes.
/// DOM offsets are UTF-16 units. For full captures, innerText has no DOM
/// offsets, so accept a mapping only when the entire projection aligns.
fn projection_ranges(
    rendered: &str,
    positions: Option<&[(usize, usize)]>,
    nodes: &[String],
) -> Vec<(Range<usize>, usize)> {
    if let Some(positions) = positions {
        let mut chars = rendered.char_indices().peekable();
        let mut units = 0;
        let mut previous_end = 0;
        return positions
            .iter()
            .map(|&(index, start)| {
                while units < start {
                    units += chars.next()?.1.len_utf16();
                }
                let byte = chars.peek().map_or(rendered.len(), |&(byte, _)| byte);
                let node = nodes.get(index)?;
                if units != start || byte < previous_end || !rendered.get(byte..)?.starts_with(node)
                {
                    return None;
                }
                previous_end = byte + node.len();
                Some((byte..previous_end, index))
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default();
    }

    let mut remaining = rendered;
    let mut ranges = Vec::new();
    for (index, node) in nodes.iter().enumerate() {
        while !remaining.starts_with(node) {
            let Some(first) = remaining.chars().next().filter(|ch| ch.is_whitespace()) else {
                return Vec::new();
            };
            remaining = &remaining[first.len_utf8()..];
        }
        let start = rendered.len() - remaining.len();
        remaining = &remaining[node.len()..];
        ranges.push((start..start + node.len(), index));
    }
    if remaining.trim().is_empty() {
        ranges
    } else {
        Vec::new()
    }
}

fn map_detector_spans(
    spans: Vec<site_detector::Span>,
    ranges: &[(Range<usize>, usize)],
    edits: &mut [Vec<site_detector::Span>],
) -> Result<(), &'static str> {
    let mut ranges = ranges.iter().peekable();
    for span in spans {
        while ranges
            .peek()
            .is_some_and(|(range, _)| range.end <= span.start)
        {
            ranges.next();
        }
        let (range, index) = ranges.peek().ok_or(UNMASKABLE)?;
        if span.start < range.start || span.end > range.end {
            return Err(UNMASKABLE);
        }
        edits[*index].push(site_detector::Span {
            start: span.start - range.start,
            end: span.end - range.start,
            kind: span.kind,
        });
    }
    Ok(())
}

fn apply_span_edits(
    nodes: &mut [String],
    spans: Vec<Vec<site_detector::Span>>,
    findings: &mut Vec<Finding>,
) -> Vec<Option<String>> {
    nodes
        .iter_mut()
        .zip(spans)
        .map(|(node, mut spans)| {
            spans.sort_by_key(|span| (span.start, span.end));
            let mut merged: Vec<site_detector::Span> = Vec::new();
            for span in spans {
                if let Some(previous) = merged.last_mut().filter(|last| last.end > span.start) {
                    previous.end = previous.end.max(span.end);
                } else {
                    merged.push(span);
                }
            }
            if merged.is_empty() {
                return None;
            }
            let masked = mask_spans(node, &merged, findings);
            *node = masked.clone();
            Some(masked)
        })
        .collect()
}

#[derive(Default)]
struct DetectorChunk {
    text: String,
    nodes: Vec<Range<usize>>,
}

fn plan_detector_chunks(nodes: &[String]) -> Result<Vec<DetectorChunk>, &'static str> {
    let separator = ['\n', '\u{2028}', '\u{2029}']
        .into_iter()
        .find(|&candidate| nodes.iter().all(|node| !node.contains(candidate)))
        .ok_or(UNMASKABLE)?;
    let mut seen = HashSet::new();
    let mut chunks = Vec::new();
    let mut chunk = DetectorChunk::default();
    let mut chunk_chars = 0;
    for node in nodes
        .iter()
        .map(String::as_str)
        .filter(|node| seen.insert(*node))
    {
        let node_chars = node.chars().count();
        if chunk_count(node_chars) > CHUNK_LIMIT {
            return Err(BUDGET);
        }
        // Isolate oversized nodes, then apply the same overlapping plan used for joined text.
        if !chunk.nodes.is_empty() && chunk_chars + 1 + node_chars > CHUNK_CHARS {
            chunks.push(std::mem::take(&mut chunk));
            if chunks.len() == CHUNK_LIMIT {
                return Err(BUDGET);
            }
            chunk_chars = 0;
        }
        if !chunk.nodes.is_empty() {
            chunk.text.push(separator);
            chunk_chars += 1;
        }
        let start = chunk.text.len();
        chunk.text.push_str(node);
        chunk.nodes.push(start..chunk.text.len());
        chunk_chars += node_chars;
    }
    if !chunk.nodes.is_empty() {
        chunks.push(chunk);
    }
    Ok(chunks)
}

struct DetectorCapture<'a> {
    key: &'a str,
    viewport_only: bool,
    started: Instant,
    report: &'a (dyn Fn(DetectorRequestDiagnostic<'_>) + Sync),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DetectorRequestDiagnostic<'a> {
    capture_id: &'a str,
    scope: &'static str,
    phase: &'static str,
    chunk_ordinal: usize,
    utf8_bytes: usize,
    unicode_scalars: usize,
    scoped_nodes: usize,
    unique_nodes: usize,
    latency_ms: u64,
    response_class: &'static str,
    span_count: usize,
}

fn report_detector_request(diagnostic: DetectorRequestDiagnostic<'_>) {
    if let Ok(record) = serde_json::to_string(&diagnostic) {
        write_detector_diagnostic(&format!("sanitizer_detector_request {record}"));
    }
}

fn write_detector_diagnostic(line: &str) {
    #[cfg(unix)]
    if append_detector_diagnostic(line).is_ok() {
        return;
    }
    eprintln!("{line}");
}

#[cfg(unix)]
fn append_detector_diagnostic(line: &str) -> std::io::Result<()> {
    use std::{
        fs::{self, OpenOptions},
        io::{self, Write},
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
    };

    // Session supervisors can discard stderr. Keep only the serialized
    // request metadata in a private, append-only file shared by the workers.
    let directory = dirs::home_dir()
        .ok_or_else(|| io::Error::other("detector diagnostic home unavailable"))?
        .join(".local/state/agent-browser");
    fs::create_dir_all(&directory)?;
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(directory.join("sanitizer-detector.log"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o777 != 0o600 {
        return Err(io::Error::other("unsafe detector diagnostic file"));
    }

    file.lock()?;
    writeln!(file, "{line}")
}

async fn apply_dom_detector<F>(
    detector: &dyn SiteDetector,
    directory: Option<&Path>,
    capture: DetectorCapture<'_>,
    observation: &DomObservation,
    evaluate: &impl Fn(String) -> F,
    site: &str,
) -> Result<Vec<String>, CaptureFailure>
where
    F: Future<Output = Result<Value, String>>,
{
    let confirm_error = |code| detector_failure(code, DETECTOR_CONFIRM_UNMATCHED);
    let nodes = observation
        .nodes
        .as_ref()
        .ok_or_else(|| confirm_error(UNMASKABLE))?;
    let original_rendered = observation
        .rendered
        .as_deref()
        .ok_or_else(|| confirm_error(UNMASKABLE))?;
    let chunks = plan_detector_chunks(nodes).map_err(confirm_error)?;
    let node_plans = chunks
        .iter()
        .map(|chunk| plan_chunks(&chunk.text))
        .collect::<Result<Vec<_>, _>>()
        .map_err(confirm_error)?;
    let confirm_plan = plan_chunks(original_rendered).map_err(confirm_error)?;
    let mut used = node_plans.iter().map(Vec::len).sum::<usize>() + confirm_plan.len();
    let final_base_chars = original_rendered.chars().count().saturating_add(
        nodes
            .iter()
            .map(|node| node.chars().count() + 1)
            .sum::<usize>(),
    );
    if used + chunk_count(final_base_chars) > CHUNK_LIMIT {
        return Err(detector_failure(BUDGET, BUDGET));
    }

    let ordinal = AtomicUsize::new(0);
    let unique_nodes = chunks.iter().map(|chunk| chunk.nodes.len()).sum();
    let scope = if capture.viewport_only {
        "viewport"
    } else {
        "full"
    };
    let detect_before = |limit, phase, site: &str, text: &str| {
        if capture.started.elapsed() >= limit {
            return Err(UNAVAILABLE);
        }
        let chunk_ordinal = ordinal.fetch_add(1, Ordering::Relaxed) + 1;
        let started = Instant::now();
        let result = detector.detect(site, text);
        let (response_class, span_count) = match &result {
            Ok(spans) if spans.is_empty() => ("empty", 0),
            Ok(spans) => ("spans", spans.len()),
            Err(error) if *error == BUDGET => ("budget", 0),
            Err(error) if *error == UNMASKABLE => ("unmaskable", 0),
            Err(error) if *error == UPSTREAM_TIMEOUT => (UPSTREAM_TIMEOUT, 0),
            Err(_) => ("unavailable", 0),
        };
        (capture.report)(DetectorRequestDiagnostic {
            capture_id: capture.key,
            scope,
            phase,
            chunk_ordinal,
            utf8_bytes: text.len(),
            unicode_scalars: text.chars().count(),
            scoped_nodes: nodes.len(),
            unique_nodes,
            latency_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            response_class,
            span_count,
        });
        result
    };
    let node_detector =
        |site: &str, text: &str| detect_before(DETECTOR_NODE_BUDGET, "node", site, text);
    let confirm_detector =
        |site: &str, text: &str| detect_before(DETECTOR_TOTAL_BUDGET, "confirm", site, text);
    let final_detector =
        |site: &str, text: &str| detect_before(DETECTOR_TOTAL_BUDGET, "final", site, text);
    let mut by_node = HashMap::new();
    for (chunk, plan) in chunks.iter().zip(&node_plans) {
        let spans =
            detect_chunks(&node_detector, site, &chunk.text, plan).map_err(confirm_error)?;
        let mut spans = spans.into_iter().peekable();
        for range in &chunk.nodes {
            let mut node_spans = Vec::new();
            while let Some(mut span) = spans.next_if(|span| span.start < range.end) {
                if span.start < range.start || span.end > range.end {
                    return Err(confirm_error(UNMASKABLE));
                }
                span.start -= range.start;
                span.end -= range.start;
                node_spans.push(span);
            }
            if !node_spans.is_empty() {
                by_node.insert(&chunk.text[range.clone()], node_spans);
            }
        }
        if spans.peek().is_some() {
            return Err(confirm_error(UNMASKABLE));
        }
    }
    let mut node_spans: Vec<_> = nodes
        .iter()
        .map(|node| {
            by_node
                .get(node.as_str())
                .into_iter()
                .flatten()
                .map(|span| site_detector::Span {
                    start: span.start,
                    end: span.end,
                    kind: span.kind,
                })
                .collect()
        })
        .collect();
    let spans = detect_chunks(&confirm_detector, site, original_rendered, &confirm_plan)
        .map_err(confirm_error)?;
    let ranges = projection_ranges(original_rendered, observation.positions.as_deref(), nodes);
    map_detector_spans(spans, &ranges, &mut node_spans).map_err(confirm_error)?;

    let final_error = |code| detector_failure(code, DETECTOR_FINAL_RESIDUAL);
    let mut current = nodes.clone();
    let mut findings = Vec::new();
    let mut prior_chars = final_base_chars;
    for round in 0..=DETECTOR_EXTRA_ROUNDS {
        let previous_findings = findings.len();
        let edits = apply_span_edits(&mut current, node_spans, &mut findings);
        // Each replacement can grow both copies in the final detector input.
        let reserved = chunk_count(prior_chars.saturating_add(
            (findings.len() - previous_findings).saturating_mul(FINAL_GROWTH_PER_SPAN),
        ));
        if used + reserved > CHUNK_LIMIT {
            return Err(detector_failure(BUDGET, BUDGET));
        }
        let checked = evaluate(format!(
            "globalThis[{}]?.applyDetector?.({})",
            json!(capture.key),
            json!(edits),
        ))
        .await
        .map_err(|error| {
            let code = if error == ISOLATED_WORLD_UNAVAILABLE {
                ISOLATED_WORLD_UNAVAILABLE
            } else {
                UNMASKABLE
            };
            detector_failure(code, DETECTOR_APPLY_REFUSED)
        })?;
        let detail = detector_dom_detail(checked.get("reason").and_then(Value::as_str));
        if let Some(guard) = detector_apply_guard(&checked) {
            log_detector_guard(capture.key, "apply", guard);
            let mut failure = detector_failure(UNMASKABLE, detail);
            failure.retry_capture = if round == 0 && guard == "viewport_projection" {
                CaptureRetry::ViewportProjection
            } else if round == 0
                && (guard.starts_with("check:")
                    || guard == "edits_not_intact"
                    || MASK_DRIFT_GUARDS.contains(&guard))
            {
                CaptureRetry::PreEdit
            } else if round == 0
                && guard == "post_apply_edit_mismatch"
                && checked.get("focusedEditorMismatch") == Some(&Value::Bool(true))
            {
                CaptureRetry::FocusedEditor
            } else {
                CaptureRetry::None
            };
            return Err(failure);
        }
        let projection: DetectorProjection =
            serde_json::from_value(checked).map_err(|_| detector_failure(UNMASKABLE, detail))?;
        // Fully covered leaves stay in the edit index space but contribute
        // no text to the residual detector input.
        for &index in &projection.masked {
            current
                .get_mut(index)
                .ok_or_else(|| final_error(UNMASKABLE))?
                .clear();
        }
        let mut ranges = projection_ranges(
            &projection.rendered,
            projection.positions.as_deref(),
            &current,
        );
        let mut joined = projection.rendered;
        for (index, node) in current.iter().enumerate() {
            joined.push('\n');
            let start = joined.len();
            joined.push_str(node);
            ranges.push((start..joined.len(), index));
        }
        let plan = plan_chunks(&joined).map_err(final_error)?;
        if plan.len() > reserved {
            return Err(CaptureFailure::new(UNMASKABLE, BUDGET));
        }
        used += plan.len();
        prior_chars = joined.chars().count();
        let spans = detect_chunks(&final_detector, site, &joined, &plan).map_err(final_error)?;
        if capture.started.elapsed() >= DETECTOR_TOTAL_BUDGET {
            return Err(detector_failure(UNAVAILABLE, UNAVAILABLE));
        }
        if spans.is_empty() {
            if !findings.is_empty() {
                let directory = directory.ok_or_else(|| final_error(QUEUE_ERROR))?;
                suggestion_queue::record(directory, site, &findings).map_err(final_error)?;
            }
            if capture.started.elapsed() >= DETECTOR_TOTAL_BUDGET {
                return Err(detector_failure(UNAVAILABLE, UNAVAILABLE));
            }
            return Ok(findings.into_iter().map(|finding| finding.value).collect());
        }
        if round == DETECTOR_EXTRA_ROUNDS {
            return Err(final_error(UNMASKABLE));
        }
        node_spans = (0..nodes.len()).map(|_| Vec::new()).collect();
        map_detector_spans(spans, &ranges, &mut node_spans).map_err(final_error)?;
    }
    Err(final_error(UNMASKABLE))
}

// A span in joined text must match a whole-node edit. A partial edit can
// otherwise keep the model from recognizing a split value in the final view.
fn confirm_joined_is_masked(
    detector: &dyn SiteDetector,
    site: &str,
    text: &str,
    findings: &[Finding],
) -> Result<(), &'static str> {
    let spans = site_detector::detect_chunked(detector, site, text)?;
    confirm_spans_are_masked(text, &spans, findings)
}

fn confirm_spans_are_masked(
    text: &str,
    spans: &[site_detector::Span],
    findings: &[Finding],
) -> Result<(), &'static str> {
    let mut remaining: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for finding in findings {
        *remaining.entry(finding.value.as_str()).or_default() += 1;
    }
    for span in spans {
        let hits = remaining
            .get_mut(&text[span.start..span.end])
            .filter(|hits| **hits > 0)
            .ok_or(UNMASKABLE)?;
        *hits -= 1;
    }
    Ok(())
}

#[cfg(test)]
pub(super) use tests::isolated_test_home;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEFAULT_CONFIG: &str =
        include_str!("../../../crates/agent-browser-sanitizer/sanitizer.json");

    #[tokio::test]
    async fn empty_viewport_sends_no_detector_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let detector = |_: &str, _: &str| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        };
        let observation = detector_dom_fixture(Vec::new());

        apply_dom_detector(
            &detector,
            None,
            detector_capture_fixture(),
            &observation,
            &|_| std::future::ready(Ok(json!({"rendered": ""}))),
            "fixture.example",
        )
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn viewport_detector_reports_only_request_metadata() {
        let records = Mutex::new(Vec::new());
        let report =
            |record: DetectorRequestDiagnostic<'_>| records.lock().unwrap().push(json!(record));
        let capture = DetectorCapture {
            report: &report,
            ..detector_capture_fixture()
        };
        let observation = detector_dom_fixture(vec!["é".into(), "é".into()]);
        let detector = |_: &str, _: &str| Ok(Vec::new());

        apply_dom_detector(
            &detector,
            None,
            capture,
            &observation,
            &|_| std::future::ready(Ok(json!({"rendered": observation.rendered}))),
            "private-fixture.example",
        )
        .await
        .unwrap();

        let records = records.into_inner().unwrap();
        assert_eq!(records.len(), 3);
        for (index, (mut record, (phase, bytes, scalars))) in records
            .into_iter()
            .zip([("node", 2, 1), ("confirm", 5, 3), ("final", 11, 7)])
            .enumerate()
        {
            assert!(record
                .as_object_mut()
                .unwrap()
                .remove("latencyMs")
                .unwrap()
                .is_u64());
            assert_eq!(
                record,
                json!({
                    "captureId": "fixture",
                    "scope": "viewport",
                    "phase": phase,
                    "chunkOrdinal": index + 1,
                    "utf8Bytes": bytes,
                    "unicodeScalars": scalars,
                    "scopedNodes": 2,
                    "uniqueNodes": 1,
                    "responseClass": "empty",
                    "spanCount": 0,
                }),
            );
        }
    }

    #[tokio::test]
    async fn viewport_detector_logs_upstream_timeout_and_preserves_refusal() {
        let records = Mutex::new(Vec::new());
        let report = |record: DetectorRequestDiagnostic<'_>| {
            records.lock().unwrap().push(json!(record));
        };
        let capture = DetectorCapture {
            report: &report,
            ..detector_capture_fixture()
        };
        let detector = |_: &str, _: &str| Err(UPSTREAM_TIMEOUT);
        let result = apply_dom_detector(
            &detector,
            None,
            capture,
            &detector_dom_fixture(vec!["synthetic fixture".into()]),
            &|_| std::future::ready(Ok(json!({"rendered": "synthetic fixture"}))),
            "fixture.example",
        )
        .await;

        assert_eq!(result.unwrap_err().error, UNAVAILABLE);
        let records = records.into_inner().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["phase"], "node");
        assert_eq!(records[0]["responseClass"], UPSTREAM_TIMEOUT);
        assert_eq!(records[0]["spanCount"], 0);
        assert!(records[0]["latencyMs"].is_u64());
    }

    #[tokio::test]
    async fn dom_detector_bounds_both_joined_checks() {
        let joined = "x".repeat(20_000);
        let mut observation = detector_dom_fixture(vec!["fixture".into()]);
        observation.rendered = Some(joined.clone());
        let detector = |_: &str, text: &str| {
            assert!(text.chars().count() <= 3_500, "oversize detector request");
            Ok(Vec::new())
        };
        apply_dom_detector(
            &detector,
            None,
            detector_capture_fixture(),
            &observation,
            &|_| std::future::ready(Ok(json!({"rendered": joined}))),
            "fixture.example",
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dom_detector_batches_500_short_nodes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = AtomicUsize::new(0);
        let detector = |_: &str, _: &str| {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        };
        let observation =
            detector_dom_fixture((0..500).map(|index| format!("fixture {index}")).collect());

        apply_dom_detector(
            &detector,
            None,
            detector_capture_fixture(),
            &observation,
            &|_| std::future::ready(Ok(json!({"rendered": observation.rendered}))),
            "fixture.example",
        )
        .await
        .unwrap();

        let calls = calls.load(Ordering::Relaxed);
        assert!(
            calls <= 18,
            "expected at most 18 detector calls, got {calls}"
        );
    }

    fn detector_capture_fixture() -> DetectorCapture<'static> {
        DetectorCapture {
            key: "fixture",
            viewport_only: true,
            started: Instant::now(),
            report: &|_| {},
        }
    }

    fn detector_dom_fixture(nodes: Vec<String>) -> DomObservation {
        DomObservation {
            human_needed: false,
            rendered: Some(nodes.join("\n")),
            nodes: Some(nodes),
            positions: None,
            expected: Vec::new(),
            viewport_expected: None,
            originals: Vec::new(),
            text: String::new(),
            origin: None,
        }
    }

    async fn assert_dom_detector_edits(
        nodes: Vec<String>,
        chunks: Vec<String>,
        expected_edits: Vec<Option<String>>,
    ) {
        let config = TestConfig::new();
        let observation = detector_dom_fixture(nodes);
        let calls = Mutex::new(Vec::new());
        let detector = |_: &str, text: &str| {
            calls.lock().unwrap().push(text.to_owned());
            Ok(text
                .match_indices("Fixture Person")
                .map(|(start, name)| site_detector::Span {
                    start,
                    end: start + name.len(),
                    kind: site_detector::Kind::Person,
                })
                .collect())
        };
        let evaluate = |script: String| {
            let (_, edits) = script.split_once("?.applyDetector?.(").unwrap();
            let edits: Vec<Option<String>> =
                serde_json::from_str(edits.strip_suffix(')').unwrap()).unwrap();
            assert_eq!(edits, expected_edits);
            std::future::ready(Ok(json!({"rendered": "masked fixture"})))
        };
        apply_dom_detector(
            &detector,
            config.directory(),
            detector_capture_fixture(),
            &observation,
            &evaluate,
            "fixture.example",
        )
        .await
        .unwrap();
        let mut expected_calls = chunks;
        let rendered = observation.rendered.unwrap();
        expected_calls.extend(
            plan_chunks(&rendered)
                .unwrap()
                .into_iter()
                .map(|range| rendered[range].to_owned()),
        );
        let effective = observation
            .nodes
            .unwrap()
            .into_iter()
            .zip(expected_edits)
            .map(|(node, edit)| edit.unwrap_or(node))
            .collect::<Vec<_>>()
            .join("\n");
        let joined = format!("masked fixture\n{effective}");
        expected_calls.extend(
            plan_chunks(&joined)
                .unwrap()
                .into_iter()
                .map(|range| joined[range].to_owned()),
        );
        assert_eq!(calls.into_inner().unwrap(), expected_calls);
    }

    #[tokio::test]
    async fn dom_detector_maps_third_node_and_reuses_duplicate_spans() {
        assert_dom_detector_edits(
            [
                "first\nline",
                "second",
                "é Fixture Person",
                "é Fixture Person",
                "last",
            ]
            .map(String::from)
            .to_vec(),
            vec!["first\nline\u{2028}second\u{2028}é Fixture Person\u{2028}last".into()],
            vec![
                None,
                None,
                Some("é [pending]".into()),
                Some("é [pending]".into()),
                None,
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn dom_detector_chunks_an_oversized_node_without_missing_a_boundary_span() {
        let prefix = "é".repeat(3494);
        let suffix = "é".repeat(1000);
        assert_dom_detector_edits(
            vec![
                "first".into(),
                "second".into(),
                format!("{prefix}Fixture Person{suffix}"),
            ],
            vec![
                "first\nsecond".into(),
                format!("{prefix}Fixtur"),
                format!("{}Fixture Person{suffix}", "é".repeat(194)),
            ],
            vec![None, None, Some(format!("{prefix}[pending]{suffix}"))],
        )
        .await;
    }

    #[test]
    fn overlapping_chunks_keep_distinct_positions_and_dedupe_repeated_hits() {
        let text = format!(
            "{}[publication site] [publication site]{}",
            "é".repeat(3310),
            "x".repeat(300)
        );
        let detector = |_: &str, text: &str| {
            Ok(text
                .match_indices("[publication site]")
                .map(|(start, label)| site_detector::Span {
                    start,
                    end: start + label.len(),
                    kind: site_detector::Kind::Other,
                })
                .collect())
        };
        let spans = site_detector::detect_chunked(&detector, "fixture.example", &text).unwrap();
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].start, 6620);
        assert_eq!(spans[1].start, 6639);
    }

    #[tokio::test]
    async fn dom_detector_refuses_final_text_outside_the_reserved_budget() {
        let observation = detector_dom_fixture(vec!["fixture".into()]);
        let detector = |_: &str, text: &str| {
            assert_eq!(text, "fixture", "final text exceeded its reservation");
            Ok(Vec::new())
        };
        assert_eq!(
            apply_dom_detector(
                &detector,
                None,
                detector_capture_fixture(),
                &observation,
                &|_| std::future::ready(Ok(json!({"rendered": "x".repeat(CHUNK_CHARS + 1)}))),
                "fixture.example",
            )
            .await
            .unwrap_err()
            .detail,
            BUDGET
        );
    }

    #[tokio::test]
    async fn dom_detector_rejects_a_span_crossing_a_chunk_separator() {
        let observation = detector_dom_fixture(vec!["Fixture".into(), "Person".into()]);
        let detector = |_: &str, text: &str| {
            assert_eq!(text, "Fixture\nPerson");
            Ok(vec![site_detector::Span {
                start: 0,
                end: text.len(),
                kind: site_detector::Kind::Person,
            }])
        };
        let evaluate = |_: String| async { panic!("cross-separator span must not reach DOM edit") };
        assert_eq!(
            apply_dom_detector(
                &detector,
                None,
                detector_capture_fixture(),
                &observation,
                &evaluate,
                "fixture.example",
            )
            .await
            .unwrap_err()
            .error,
            UNMASKABLE
        );
    }

    #[tokio::test]
    async fn dom_detector_rejects_plans_over_budget_before_any_detector_call() {
        // Seven node calls and seven confirmation calls fit separately, but
        // the additional final pass over both copies takes the total past 24.
        let over_total_limit = (0..7)
            .map(|index| format!("{index:02}{}", "x".repeat(3498)))
            .collect();
        let over_body_limit = vec!["\n".repeat(512 * 1024)];
        let detector = |_: &str, _: &str| panic!("over-budget observation must not call detector");
        let evaluate =
            |_: String| async { panic!("over-budget observation must not reach DOM edit") };
        for nodes in [over_total_limit, over_body_limit] {
            assert_eq!(
                apply_dom_detector(
                    &detector,
                    None,
                    detector_capture_fixture(),
                    &detector_dom_fixture(nodes),
                    &evaluate,
                    "fixture.example",
                )
                .await
                .unwrap_err()
                .error,
                BUDGET
            );
        }
    }

    struct TestConfig(PathBuf);

    /// The child alone owns the effective config and process-wide statistics.
    /// The parent keeps the scratch directory alive until the child exits.
    pub(in crate::native) fn isolated_test_home(
        test_name: &str,
        config: Option<&str>,
    ) -> Option<PathBuf> {
        const CHILD_TEST: &str = "AGENT_BROWSER_SANITIZER_CHILD_TEST";
        if std::env::var(CHILD_TEST).as_deref() == Ok(test_name) {
            return Some(PathBuf::from(
                std::env::var_os("AGENT_BROWSER_HOME").expect("child sanitizer home"),
            ));
        }

        let home = TestConfig::new();
        if let Some(config) = config {
            home.write(config);
        }
        let (_, harness_name) = test_name.split_once("::").expect("qualified test name");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", harness_name])
            .env_clear()
            .env(CHILD_TEST, test_name)
            .env("AGENT_BROWSER_HOME", home.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("XDG_RUNTIME_DIR", home.path());
        for name in ["PATH", "SystemRoot", "RUST_MIN_STACK"] {
            if let Some(value) = std::env::var_os(name) {
                child.env(name, value);
            }
        }
        let output = child.output().expect("run isolated sanitizer fixture");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "isolated sanitizer fixture {test_name} exited with {}\n{stdout}{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        None
    }

    impl TestConfig {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("s1-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn directory(&self) -> Option<&Path> {
            Some(&self.0)
        }

        fn write(&self, config: &str) {
            std::fs::write(self.0.join("sanitizer.json"), config).unwrap();
        }
    }

    impl Drop for TestConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sanitizer_detector_masks_json_before_export() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let detector = |_: &str, text: &str| {
            assert_eq!(text, "Editorial Fixture");
            Ok(vec![site_detector::Span {
                start: 0,
                end: text.len(),
                kind: site_detector::Kind::Person,
            }])
        };
        let value = stats
            .observe_batch(
                config.directory(),
                "fixture.example".into(),
                Ok(Some(&detector)),
                |observation| observation.json(json!({"text": "Editorial Fixture"})),
            )
            .unwrap();
        assert_eq!(value, json!({"text": "[pending]"}));
        stats
            .observe_batch(
                config.directory(),
                "fixture.example".into(),
                Ok(Some(&detector)),
                |observation| observation.json(json!({"text": "Editorial Fixture"})),
            )
            .unwrap();
        let rows =
            std::fs::read_to_string(config.path().join("sanitizer-suggestions.jsonl")).unwrap();
        assert!(!rows.contains("Editorial Fixture"));
        let row: Value = serde_json::from_str(&rows).unwrap();
        assert_eq!(row["count"], 2);
    }

    #[test]
    fn sanitizer_detector_errors_and_queue_errors_refuse_json() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let redact = |observation: &mut Observation<'_>| {
            observation.json(json!({"text": "Editorial Fixture"}))
        };
        let timeout = |_: &str, _: &str| Err(UNAVAILABLE);
        assert_eq!(
            stats.observe_batch(
                config.directory(),
                "(none)".into(),
                Ok(Some(&timeout)),
                redact
            ),
            Err(UNAVAILABLE.into()),
        );

        std::fs::create_dir(config.path().join(".sanitizer-suggestions.lock")).unwrap();
        let flagged = |_: &str, text: &str| {
            Ok(vec![site_detector::Span {
                start: 0,
                end: text.len(),
                kind: site_detector::Kind::Person,
            }])
        };
        assert_eq!(
            stats.observe_batch(
                config.directory(),
                "(none)".into(),
                Ok(Some(&flagged)),
                redact
            ),
            Err(QUEUE_ERROR.into()),
        );
        let snapshot = stats.response(config.directory());
        assert_eq!(snapshot["refusals"][0]["reason"], UNAVAILABLE);
        assert_eq!(snapshot["refusals"][1]["reason"], QUEUE_ERROR);
    }

    #[test]
    fn sanitizer_detector_masks_html_text_and_refuses_split_values() {
        let detector = |site: &str, text: &str| {
            assert_eq!(site, "archive-fixture.example");
            Ok(text
                .find("Editorial Fixture")
                .map(|start| site_detector::Span {
                    start,
                    end: start + "Editorial Fixture".len(),
                    kind: site_detector::Kind::Person,
                })
                .into_iter()
                .collect())
        };
        let mut findings = Vec::new();
        let html = html_detector::mask_html(
            &detector,
            "archive-fixture.example",
            "<p>Editorial&#32;Fixture</p>",
            &mut findings,
        )
        .unwrap();
        assert_eq!(html, "<p>[pending]</p>");
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].value, "Editorial Fixture");
        assert_eq!(
            html_detector::mask_html(
                &detector,
                "archive-fixture.example",
                "<p>Editorial <b>Fixture</b></p>",
                &mut Vec::new(),
            ),
            Err(UNMASKABLE),
        );
    }

    #[test]
    fn detector_screenshot_details_expose_only_closed_reasons() {
        for (code, detail) in [
            (UNMASKABLE, DETECTOR_APPLY_REFUSED),
            (UNMASKABLE, DETECTOR_SCOPE_CHANGED),
            (UNMASKABLE, DETECTOR_CONFIRM_UNMATCHED),
            (UNMASKABLE, DETECTOR_FINAL_RESIDUAL),
            (BUDGET, BUDGET),
            (UNAVAILABLE, UNAVAILABLE),
        ] {
            let error = CaptureFailure::new(code, detail).response_error(true);
            let response = super::super::actions::error_response("synthetic", &error);
            assert_eq!(response["error"], code);
            assert_eq!(response["failure"]["sanitizerReason"], detail);
            assert_eq!(screenshot_error_detail(&format!("{error}:payload")), None);
        }
    }

    #[test]
    fn detector_projection_maps_utf16_to_utf8_and_rejects_cross_node_spans() {
        let nodes = vec!["🙂".into(), "Tiv".into()];
        let ranges = projection_ranges("🙂Tiv", Some(&[(0, 0), (1, 2)]), &nodes);
        assert_eq!(ranges, vec![(0..4, 0), (4..7, 1)]);
        let mut edits = [Vec::new(), Vec::new()];
        let span = |start, end| site_detector::Span {
            start,
            end,
            kind: site_detector::Kind::Person,
        };
        map_detector_spans(vec![span(4, 7)], &ranges, &mut edits).unwrap();
        assert_eq!((edits[1][0].start, edits[1][0].end), (0, 3));
        assert_eq!(
            map_detector_spans(vec![span(0, 7)], &ranges, &mut edits),
            Err(UNMASKABLE)
        );
    }

    #[tokio::test]
    async fn sanitizer_detector_masks_a_confirm_only_span_through_capture() {
        use base64::Engine;
        use std::cell::Cell;

        let Some(config_home) = isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_detector_masks_a_confirm_only_span_through_capture"
            ),
            None,
        ) else {
            return;
        };
        let config = TestConfig::new();
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let applied = Cell::new(false);
        let restored = Cell::new(false);
        let detector = |_: &str, text: &str| {
            Ok((text == "Tiv Fixture")
                .then_some(site_detector::Span {
                    start: 0,
                    end: 3,
                    kind: site_detector::Kind::Person,
                })
                .into_iter()
                .collect())
        };
        let evaluate = |expression: String| {
            let value = if expression.starts_with("(() => { const restore =") {
                restored.set(true);
                json!(true)
            } else if expression.ends_with("?.checkDetector?.()")
                || expression.ends_with(r#"?.checkDetector?.("pre_capture")"#)
            {
                json!(applied.get())
            } else if expression.contains("?.applyDetector?.(") {
                assert!(expression.ends_with(r#"?.applyDetector?.(["[pending]",null])"#));
                applied.set(true);
                json!({"rendered": "[pending] Fixture", "positions": [[0, 0], [1, 10]]})
            } else {
                json!({
                    "ok": true, "expected": [], "originals": [], "text": "Tiv Fixture",
                    "rendered": "Tiv Fixture", "nodes": ["Tiv", "Fixture"],
                    "positions": [[0, 0], [1, 4]],
                })
            };
            std::future::ready(Ok(value))
        };
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let result = capture_with_detector(
            &sanitizer,
            config.directory(),
            &evaluate,
            || async {
                assert!(applied.get());
                Ok(pixels.clone())
            },
            None,
            true,
            Some(&detector),
        )
        .await;
        assert_eq!(result.unwrap().0, pixels);
        assert!(restored.get());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = config_home.join(".local/state/agent-browser/sanitizer-detector.log");
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let log = std::fs::read_to_string(path).unwrap();
            let entries: Vec<Value> = log
                .lines()
                .map(|line| {
                    serde_json::from_str(line.strip_prefix("sanitizer_detector_request ").unwrap())
                        .unwrap()
                })
                .collect();
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[1]["phase"], "confirm");
            assert_eq!(entries[1]["spanCount"], 1);
            assert!(!log.contains("Tiv Fixture"));
        }
        #[cfg(not(unix))]
        let _ = config_home;
    }

    #[tokio::test]
    async fn sanitizer_detector_recaptures_after_verified_drift() {
        for (guard, focused) in [
            ("check:text_check_failed", false),
            ("post_apply_edit_mismatch", true),
        ] {
            assert_recapture_after_verified_drift(guard, focused).await;
        }
    }

    async fn assert_recapture_after_verified_drift(guard: &str, focused: bool) {
        use base64::Engine;
        use std::cell::{Cell, RefCell};

        if isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_detector_recaptures_after_verified_drift"
            ),
            None,
        )
        .is_none()
        {
            return;
        }
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let collected = RefCell::new(Vec::new());
        let restored = Cell::new(0);
        let requests = Mutex::new(Vec::new());
        let detector = |_: &str, text: &str| {
            requests.lock().unwrap().push(text.to_owned());
            Ok(Vec::new())
        };
        let evaluate = |expression: String| {
            let attempt = collected.borrow().len();
            let value = if expression.starts_with("(() => { const restore =") {
                assert_eq!(
                    expression.contains("?.beforeDetectorRetry?.()"),
                    attempt == 1
                );
                restored.set(restored.get() + 1);
                json!(true)
            } else if expression.ends_with("?.checkDetector?.()")
                || expression.ends_with(r#"?.checkDetector?.("pre_capture")"#)
            {
                json!(true)
            } else if expression.contains("?.applyDetector?.(") {
                if attempt == 1 {
                    json!({
                        "reason": DETECTOR_APPLY_REFUSED,
                        "guard": guard,
                        "focusedEditorMismatch": focused,
                    })
                } else {
                    json!({"rendered": "Updated fixture", "positions": [[0, 0]]})
                }
            } else {
                assert_eq!(restored.get(), attempt);
                collected.borrow_mut().push(expression);
                let text = if attempt == 0 {
                    "Initial fixture"
                } else {
                    "Updated fixture"
                };
                json!({
                    "ok": true, "expected": [], "originals": [], "text": text,
                    "rendered": text, "nodes": [text], "positions": [[0, 0]],
                })
            };
            std::future::ready(Ok(value))
        };
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let result = capture_with_detector(
            &sanitizer,
            None,
            &evaluate,
            || async { Ok(pixels.clone()) },
            None,
            true,
            Some(&detector),
        )
        .await;
        assert_eq!(result.unwrap().0, pixels);
        assert_eq!(restored.get(), 2);
        let collected = collected.into_inner();
        assert_eq!(collected.len(), 2);
        assert_ne!(collected[0], collected[1]);
        let requests = requests.into_inner().unwrap();
        assert_eq!(requests.len(), 5);
        assert!(requests[..2]
            .iter()
            .all(|text| text.contains("Initial fixture")));
        assert!(requests[2..]
            .iter()
            .all(|text| text.contains("Updated fixture")));
    }

    #[tokio::test]
    async fn sanitizer_detector_recapture_limits_and_diagnostics() {
        use std::cell::Cell;

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_detector_recapture_limits_and_diagnostics"
            ),
            None,
        ) else {
            return;
        };
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let diagnostic = home.join(".local/state/agent-browser/sanitizer-detector.log");
        for (guard, focused, cleanup_ok, attempts, retry_cleanups, logged) in [
            ("check:text_check_failed", false, true, 3, 2, true),
            ("edits_not_intact", false, false, 1, 1, true),
            ("edits_length", false, true, 1, 0, true),
            ("post_apply_edit_mismatch", false, true, 1, 0, true),
            ("post_apply_edit_mismatch", true, true, 2, 1, true),
            ("post_apply_edit_mismatch", true, false, 1, 1, true),
            ("post_apply_node_disconnected", true, true, 1, 0, true),
            ("post_apply_rendered_text_changed", false, true, 1, 0, true),
            ("post_apply_check_failed", false, true, 1, 0, true),
            (
                "post_apply_check_failed:viewport_check_failed",
                false,
                true,
                1,
                0,
                true,
            ),
            (
                "post_apply_check_failed:mask_check_failed:media",
                false,
                true,
                1,
                0,
                true,
            ),
            (
                "post_apply_check_failed:mask_check_failed:detector_text",
                false,
                true,
                1,
                0,
                true,
            ),
            (
                "post_apply_check_failed:unexpected_fixture_value",
                false,
                true,
                1,
                0,
                false,
            ),
            ("check:unexpected_fixture_value", false, true, 1, 0, false),
        ] {
            let collections = Cell::new(0);
            let cleanups = Cell::new(0);
            let strict_restores = Cell::new(0);
            let evaluate = |expression: String| {
                let result = if expression.contains("?.beforeDetectorRetry?.()") {
                    cleanups.set(cleanups.get() + 1);
                    json!(cleanup_ok)
                } else if expression.starts_with("(() => { const restore =") {
                    strict_restores.set(strict_restores.get() + 1);
                    json!(true)
                } else if expression.contains("?.applyDetector?.(") {
                    json!({
                        "reason": DETECTOR_APPLY_REFUSED,
                        "guard": guard,
                        "focusedEditorMismatch": focused,
                    })
                } else {
                    collections.set(collections.get() + 1);
                    let text = format!("Unstable fixture {}", collections.get());
                    json!({
                        "ok": true, "expected": [], "originals": [], "text": text,
                        "rendered": text, "nodes": [text], "positions": [[0, 0]],
                    })
                };
                std::future::ready(Ok(result))
            };
            let error = capture_with_detector(
                &sanitizer,
                None,
                &evaluate,
                || async { panic!("refused DOM must never be captured") },
                None,
                true,
                Some(&|_: &str, _: &str| Ok(Vec::new())),
            )
            .await
            .unwrap_err();
            assert_eq!(error.error, UNMASKABLE);
            assert_eq!(error.detail, DETECTOR_APPLY_REFUSED);
            assert_eq!(collections.get(), attempts, "{guard}");
            assert_eq!(cleanups.get(), retry_cleanups, "{guard}");
            assert_eq!(strict_restores.get(), usize::from(cleanup_ok), "{guard}");
            #[cfg(unix)]
            {
                let log = std::fs::read_to_string(&diagnostic).unwrap();
                let refusals = log
                    .lines()
                    .filter_map(|line| line.strip_prefix("sanitizer_detector_guard "))
                    .map(|record| serde_json::from_str::<Value>(record).unwrap())
                    .collect::<Vec<_>>();
                assert_eq!(refusals.len(), if logged { attempts } else { 0 });
                assert!(refusals
                    .iter()
                    .all(|row| row["guard"] == guard && row["phase"] == "apply"));
                assert!(!log.contains("Unstable fixture"));
                assert!(!log.contains("unexpected_fixture_value"));
                std::fs::remove_file(&diagnostic).unwrap();
            }
            #[cfg(not(unix))]
            let _ = (&diagnostic, logged);
        }
    }

    #[tokio::test]
    async fn sanitizer_detector_checks_opaque_coverage_before_capture_and_restores_on_error() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let config = TestConfig::new();
        for outside_drift in [false, true] {
            let checks = Cell::new(0);
            let restores = Cell::new(0);
            let captures = Cell::new(0);
            let detector_calls = AtomicUsize::new(0);
            let detector = |_: &str, text: &str| {
                if detector_calls.fetch_add(1, Ordering::Relaxed) < 2 {
                    assert!(text.contains("Synthetic timer text"));
                } else {
                    assert_eq!(
                        text.split_whitespace().collect::<Vec<_>>(),
                        ["Stable", "Stable"]
                    );
                }
                Ok(Vec::new())
            };
            let evaluate = |expression: String| {
                let value = if expression.starts_with("(() => { const restore =") {
                    restores.set(restores.get() + 1);
                    json!(true)
                } else if expression.ends_with("?.checkDetector?.()")
                    || expression.ends_with(r#"?.checkDetector?.("pre_capture")"#)
                {
                    checks.set(checks.get() + 1);
                    if outside_drift {
                        json!(DETECTOR_SCOPE_CHANGED)
                    } else {
                        json!(true)
                    }
                } else if expression.ends_with("?.applyDetector?.([null,null])") {
                    json!({"rendered": "Stable", "positions": [[1, 0]], "masked": [0]})
                } else {
                    json!({
                        "ok": true, "expected": [], "originals": [], "text": "Synthetic timer text Stable",
                        "rendered": "Synthetic timer text Stable", "nodes": ["Synthetic timer text", "Stable"],
                        "positions": [[0, 0], [1, 21]],
                    })
                };
                std::future::ready(Ok(value))
            };
            let failure = capture_with_detector(
                &sanitizer,
                config.directory(),
                &evaluate,
                || async {
                    captures.set(captures.get() + 1);
                    assert_eq!(checks.get(), 1);
                    Err("synthetic_capture_error".into())
                },
                None,
                true,
                Some(&detector),
            )
            .await
            .unwrap_err();
            assert_eq!(restores.get(), 1);
            assert_eq!(detector_calls.load(Ordering::Relaxed), 3);
            if outside_drift {
                assert_eq!(failure.detail, DETECTOR_SCOPE_CHANGED);
                assert_eq!(captures.get(), 0);
                assert_eq!(checks.get(), 1);
            } else {
                assert_eq!(failure.error, "synthetic_capture_error");
                assert_eq!(captures.get(), 1);
                assert_eq!(checks.get(), 2);
            }
        }
    }

    #[tokio::test]
    async fn transient_detector_guards_share_one_recapture() {
        use base64::Engine;
        use std::cell::{Cell, RefCell};

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::transient_detector_guards_share_one_recapture"
            ),
            None,
        ) else {
            return;
        };
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let diagnostic = home.join(".local/state/agent-browser/sanitizer-detector.log");
        for (first, second, expected_captures) in [
            ("pre_capture", "", 1),
            ("disconnected", "", 1),
            ("disconnected", "disconnected", 0),
            ("disconnected_unclean", "disconnected", 0),
            ("apply", "disconnected", 0),
            ("apply", "", 1),
            ("post_capture", "", 2),
            ("pre_capture", "pre_capture", 0),
            ("apply", "apply", 0),
            ("post_capture", "post_capture", 2),
            ("apply", "post_capture", 1),
            ("post_capture", "apply", 1),
            ("pre_capture", "restore", 1),
            ("restore", "pre_capture", 1),
            ("restore", "restore", 2),
            ("legacy_apply", "post_capture", 1),
            ("post_capture", "legacy_apply", 1),
        ] {
            let attempts = Cell::new(0);
            let capture_keys = RefCell::new(Vec::<String>::new());
            let cleanups = Cell::new(0);
            let captures = Cell::new(0);
            let stage = || if attempts.get() == 1 { first } else { second };
            let evaluate = |expression: String| {
                let value = if expression.ends_with(r#"?.checkDetector?.("pre_capture")"#) {
                    match stage() {
                        "pre_capture" => json!("viewport_projection"),
                        "disconnected" | "disconnected_unclean" => json!("disconnected"),
                        _ => json!(true),
                    }
                } else if expression.ends_with("?.checkDetector?.()") {
                    if stage() == "post_capture" {
                        json!("post_apply_edit_mismatch")
                    } else {
                        json!(true)
                    }
                } else if expression.starts_with("(() => { const restore =") {
                    cleanups.set(cleanups.get() + 1);
                    let keys = capture_keys.borrow();
                    assert!(expression.contains(keys.last().unwrap()));
                    if stage() == "disconnected_unclean" {
                        json!({"reason": "undo:disconnected", "undo": false, "scopeVerified": false})
                    } else if stage() == "restore" {
                        json!({"reason": "undo:page_rewrote", "undo": false, "retry": true,
                            "scopeVerified": false, "scopeDetail": {"scopeFailure": "text_node"}})
                    } else {
                        json!(true)
                    }
                } else if expression.contains("?.applyDetector?.(") {
                    match stage() {
                        "apply" => {
                            json!({"reason": DETECTOR_APPLY_REFUSED, "guard": "viewport_projection"})
                        }
                        "legacy_apply" => {
                            json!({"reason": DETECTOR_APPLY_REFUSED, "guard": "edits_not_intact"})
                        }
                        _ => json!({"rendered": "Stable fixture", "positions": [[0, 0]]}),
                    }
                } else {
                    assert_eq!(cleanups.get(), attempts.get());
                    let (_, key) = expression.rsplit_once("\"__agent_browser_redact_").unwrap();
                    let (key, _) = key.split_once('"').unwrap();
                    let mut keys = capture_keys.borrow_mut();
                    let key = format!("__agent_browser_redact_{key}");
                    assert!(!keys.contains(&key));
                    keys.push(key);
                    attempts.set(attempts.get() + 1);
                    json!({
                        "ok": true, "expected": [], "originals": [], "text": "Stable fixture",
                        "rendered": "Stable fixture", "nodes": ["Stable fixture"], "positions": [[0, 0]],
                    })
                };
                std::future::ready(Ok(value))
            };
            let result = capture_with_detector(
                &sanitizer,
                None,
                &evaluate,
                || async {
                    captures.set(captures.get() + 1);
                    Ok(if stage().is_empty() {
                        pixels.clone()
                    } else {
                        "refused pixels".into()
                    })
                },
                None,
                true,
                Some(&|_: &str, _: &str| Ok(Vec::new())),
            )
            .await;
            if second.is_empty() {
                assert_eq!(
                    result
                        .unwrap_or_else(|error| panic!("{first}: {error:?}"))
                        .0,
                    pixels
                );
            } else {
                assert!(result.is_err(), "{first} followed by {second}");
            }
            let expected_attempts = if first == "disconnected_unclean" {
                1
            } else {
                2
            };
            assert_eq!(
                attempts.get(),
                expected_attempts,
                "{first} followed by {second}"
            );
            assert_eq!(cleanups.get(), expected_attempts);
            assert_eq!(captures.get(), expected_captures);
            #[cfg(unix)]
            {
                let log = std::fs::read_to_string(&diagnostic).unwrap();
                let reason = match first {
                    "pre_capture" | "apply" => "viewport_projection",
                    "post_capture" => "post_apply_edit_mismatch",
                    "restore" => "undo:page_rewrote",
                    "disconnected" => "disconnected",
                    "disconnected_unclean" | "legacy_apply" => "",
                    _ => unreachable!(),
                };
                assert_eq!(
                    log.matches("recapture_started:").count(),
                    usize::from(!reason.is_empty())
                );
                if !reason.is_empty() {
                    assert!(log.contains(&format!("recapture_started:{reason} ")));
                }
                assert!(!log.contains("Stable fixture"));
                assert!(!log.contains("refused pixels"));
                std::fs::remove_file(&diagnostic).unwrap();
            }
            #[cfg(not(unix))]
            let _ = &diagnostic;
        }
    }

    #[tokio::test]
    async fn sanitizer_detector_capture_guard_logs_phase_without_page_text() {
        use std::cell::Cell;

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::sanitizer_detector_capture_guard_logs_phase_without_page_text"
            ),
            None,
        ) else {
            return;
        };
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let diagnostic = home.join(".local/state/agent-browser/sanitizer-detector.log");
        let fixture = "Unlogged fixture content";
        for (phase, guard, logged) in [
            ("pre_capture", "multi_child", true),
            ("post_capture", "post_apply_edit_mismatch", true),
            ("pre_capture", fixture, false),
        ] {
            let captured = Cell::new(false);
            let restored = Cell::new(false);
            let evaluate = |expression: String| {
                let result = if expression.ends_with(r#"?.checkDetector?.("pre_capture")"#) {
                    assert!(!captured.get() || restored.get());
                    if phase == "pre_capture" {
                        json!(guard)
                    } else {
                        json!(true)
                    }
                } else if expression.ends_with("?.checkDetector?.()") {
                    assert!(captured.get());
                    json!(guard)
                } else if expression.starts_with("(() => { const restore =") {
                    restored.set(true);
                    json!(true)
                } else if expression.contains("?.applyDetector?.(") {
                    json!({"rendered": fixture, "positions": [[0, 0]]})
                } else {
                    json!({
                        "ok": true, "expected": [], "originals": [], "text": fixture,
                        "rendered": fixture, "nodes": [fixture], "positions": [[0, 0]],
                    })
                };
                std::future::ready(Ok(result))
            };
            let error = capture_with_detector(
                &sanitizer,
                None,
                &evaluate,
                || async {
                    captured.set(true);
                    Ok(String::new())
                },
                None,
                true,
                Some(&|_: &str, _: &str| Ok(Vec::new())),
            )
            .await
            .unwrap_err();
            assert_eq!(error.error, UNMASKABLE);
            assert_eq!(error.detail, DETECTOR_APPLY_REFUSED);
            assert_eq!(captured.get(), phase == "post_capture");
            assert!(restored.get());
            #[cfg(unix)]
            {
                let log = std::fs::read_to_string(&diagnostic).unwrap();
                let rows = log
                    .lines()
                    .filter_map(|line| line.strip_prefix("sanitizer_detector_guard "))
                    .map(|record| serde_json::from_str::<Value>(record).unwrap())
                    .collect::<Vec<_>>();
                let expected = if phase == "post_capture" {
                    2
                } else {
                    usize::from(logged)
                };
                assert_eq!(rows.len(), expected);
                if logged {
                    assert_eq!(rows[0]["phase"], phase);
                    assert_eq!(rows[0]["guard"], guard);
                }
                assert!(!log.contains(fixture));
                std::fs::remove_file(&diagnostic).unwrap();
            }
            #[cfg(not(unix))]
            let _ = (&diagnostic, logged);
        }
    }

    #[tokio::test]
    async fn sanitizer_detector_reports_residual_after_two_extra_rounds() {
        use std::cell::{Cell, RefCell};

        let config = TestConfig::new();
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let applied = Cell::new(0);
        let restored = Cell::new(false);
        let current = RefCell::new("é Tiv Nel Sol".to_owned());
        let detector = |_: &str, text: &str| {
            let name = match text.matches("[pending]").count() {
                0 if text == "é Tiv Nel Sol" => "é",
                2 => "Tiv",
                4 => "Nel",
                6 => "Sol",
                _ => return Ok(Vec::new()),
            };
            Ok(text
                .match_indices(name)
                .map(|(start, matched)| site_detector::Span {
                    start,
                    end: start + matched.len(),
                    kind: site_detector::Kind::Person,
                })
                .collect())
        };
        let evaluate = |expression: String| {
            let value = if expression.starts_with("(() => { const restore =") {
                restored.set(true);
                json!(true)
            } else if let Some((_, edits)) = expression.split_once("?.applyDetector?.(") {
                applied.set(applied.get() + 1);
                let edits: Vec<Option<String>> =
                    serde_json::from_str(edits.strip_suffix(')').unwrap()).unwrap();
                *current.borrow_mut() = edits.into_iter().next().unwrap().unwrap();
                json!({"rendered": *current.borrow(), "positions": [[0, 0]]})
            } else {
                json!({
                    "ok": true, "expected": [], "originals": [], "text": *current.borrow(),
                    "nodes": [*current.borrow()], "rendered": *current.borrow(),
                    "positions": [[0, 0]],
                })
            };
            std::future::ready(Ok(value))
        };
        let error = capture_with_detector(
            &sanitizer,
            config.directory(),
            &evaluate,
            || async { panic!("residual detector spans must prevent capture") },
            None,
            true,
            Some(&detector),
        )
        .await
        .unwrap_err();
        let response =
            super::super::actions::error_response("synthetic", &error.response_error(true));
        assert_eq!(response["error"], UNMASKABLE);
        assert_eq!(
            response["failure"]["sanitizerReason"],
            DETECTOR_FINAL_RESIDUAL
        );
        assert!(restored.get());
        assert_eq!(applied.get(), 3);
        assert_eq!(*current.borrow(), "[pending] [pending] [pending] Sol");
    }

    #[tokio::test]
    async fn sanitizer_detector_refuses_a_screenshot_span_split_across_nodes() {
        let config = TestConfig::new();
        let observation = DomObservation {
            human_needed: false,
            expected: Vec::new(),
            viewport_expected: None,
            originals: Vec::new(),
            text: "Editorial Fixture".into(),
            nodes: Some(vec!["Editorial ".into(), "Fixture".into()]),
            positions: None,
            rendered: Some("Editorial Fixture".into()),
            origin: Some("https://archive-fixture.example".into()),
        };
        let detector = |_: &str, text: &str| {
            Ok((text == "Editorial Fixture")
                .then_some(site_detector::Span {
                    start: 0,
                    end: text.len(),
                    kind: site_detector::Kind::Person,
                })
                .into_iter()
                .collect())
        };
        let evaluate = |_: String| async { panic!("split observation must not reach DOM edit") };
        let result = apply_dom_detector(
            &detector,
            config.directory(),
            detector_capture_fixture(),
            &observation,
            &evaluate,
            "archive-fixture.example",
        )
        .await;
        assert_eq!(result.unwrap_err().error, UNMASKABLE);
        assert!(!config.path().join("sanitizer-suggestions.jsonl").exists());
    }

    #[test]
    fn sanitizer_detector_unset_preserves_json_observation_bytes() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let fixture = json!({"nested": ["Editorial Fixture", "fixture@example.test"], "id": 7});
        let baseline = stats
            .observe(config.directory(), |sanitizer| {
                sanitizer.sanitize_json_counted(fixture.clone())
            })
            .unwrap();

        let generation = stats.load(config.directory()).unwrap();
        let mut observation = Observation {
            sanitizer: &generation.sanitizer,
            counts: vec![0; generation.rules.len()],
            detector: None,
            site: "(none)".into(),
            findings: Vec::new(),
        };
        assert_eq!(
            serde_json::to_vec(&observation.json(fixture).unwrap()).unwrap(),
            serde_json::to_vec(&baseline).unwrap(),
        );
        assert!(observation.findings.is_empty());
        assert!(!config.path().join("sanitizer-suggestions.jsonl").exists());
    }

    #[test]
    fn sanitizer_stats_count_allowed_json_and_refuse_split_markup() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let directory = || config.directory();
        let allowed = stats.observe(directory(), |sanitizer| {
            sanitizer.sanitize_json_counted(json!({"title": "a@b.example"}))
        });
        assert_eq!(allowed.unwrap(), json!({"title": "[email]"}));

        let refused = stats.observe(directory(), |sanitizer| {
            redact_html(sanitizer, "<p>a@<b>b.example</b></p>".into(), String::new())
        });
        assert_eq!(refused.unwrap_err(), FAILED);
        let snapshot = stats.response(directory());
        assert_eq!(snapshot["counts"], json!([1, 0, 0, 0, 0, 0]));
        assert_eq!(snapshot["refusals"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["refusals"][0]["reason"], "failed");
    }
    #[test]
    fn sanitizer_stats_reset_on_exact_config_change_and_project_only_public_metadata() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let initial = stats.response(config.directory());
        let rules = initial["rules"].as_array().unwrap();
        assert_eq!(rules.len(), 6);
        for (index, placeholder) in ["[email]", "[token]", "[phone]", "[card]"]
            .into_iter()
            .enumerate()
        {
            assert_eq!(rules[index]["index"], index);
            assert_eq!(rules[index]["placeholder"], placeholder);
            assert_eq!(rules[index]["scope"], "all sites");
        }
        assert_eq!(initial["counts"], json!([0, 0, 0, 0, 0, 0]));

        let mut rules: Value = serde_json::from_str(DEFAULT_CONFIG).unwrap();
        rules["rules"][0]["domains"] = json!(["archive-fixture.example"]);
        rules["rules"][0]["patterns"] = json!([r"\bEditorial Fixture\b"]);
        config.write(&rules.to_string());
        let output = stats
            .observe(config.directory(), |sanitizer| {
                sanitizer
                    .sanitize_json_counted(json!("cdn.archive-fixture.example Editorial Fixture"))
            })
            .unwrap();
        assert_eq!(output, "[host] [host]");

        let snapshot = stats.response(config.directory());
        assert_eq!(snapshot["counts"], json!([0, 0, 0, 0, 2, 0]));
        assert_eq!(
            snapshot["rules"][4],
            json!({
                "index": 4, "placeholder": "[host]", "pattern_count": 1, "scope": "1 domains", "source": "operator"
            })
        );
        let response = snapshot.to_string();
        for private in [
            "archive-fixture.example",
            "cdn.archive-fixture.example",
            "Editorial Fixture",
        ] {
            assert!(!response.contains(private));
        }

        config.write("invalid config");
        let failed = stats.observe(config.directory(), |_| {
            panic!("invalid config reached redaction")
        });
        assert_eq!(failed.unwrap_err(), FAILED);
        let with_refusal = stats.response(config.directory());
        assert_eq!(with_refusal["since_unix_ms"], snapshot["since_unix_ms"]);
        assert_eq!(with_refusal["rules"], snapshot["rules"]);
        assert_eq!(with_refusal["counts"], snapshot["counts"]);
        assert_eq!(with_refusal["refusals"][0]["reason"], "load_failed");

        config.write(&serde_json::to_string_pretty(&rules).unwrap());
        stats
            .observe(config.directory(), |sanitizer| {
                sanitizer.sanitize_json_counted(json!("public"))
            })
            .unwrap();
        let reset = stats.response(config.directory());
        assert_eq!(reset["counts"], json!([0, 0, 0, 0, 0, 0]));
        assert_eq!(reset["refusals"], json!([]));
        assert!(reset["since_unix_ms"].as_u64() >= snapshot["since_unix_ms"].as_u64());
    }

    #[test]
    fn sanitizer_stats_keep_named_set_indexes_and_scope_inputs_private() {
        let config = TestConfig::new();
        config.write(
            r#"{
            "minimum_ocr_confidence":80,"rules":[],
            "sets":[{"name":"private-set-name","scope":{"title":{"value":"Fixture Notebook"}},
                "rules":[{"replacement":"[person]","patterns":["Synthetic Person"]}]}]
        }"#,
        );
        let directory = config.directory();
        let store = StatsStore::default();
        let generation = store.load(directory).unwrap();
        for title in ["Fixture Notebook", "Other Fixture"] {
            store
                .observe_generation(
                    directory,
                    &generation,
                    PageContext {
                        url: Some("https://private-context.example/"),
                        title: Some(title),
                    },
                    "(none)".into(),
                    Ok(None),
                    |observation| observation.json(json!("Synthetic Person fixture@example.test")),
                )
                .unwrap();
        }
        let stats = store.response(directory);
        assert_eq!(stats["counts"], json!([2, 0, 0, 0, 1]));
        assert_eq!(stats["rules"][4]["scope"], "page-scoped");
        for private in [
            "private-set-name",
            "Fixture Notebook",
            "Other Fixture",
            "private-context.example",
        ] {
            assert!(!stats.to_string().contains(private));
        }
    }

    #[test]
    fn sanitizer_stats_keep_the_latest_fifty_refusals() {
        let config = TestConfig::new();
        let stats = StatsStore::default();
        for _ in 0..50 {
            stats
                .observe(config.directory(), |_| Err(FAILED))
                .unwrap_err();
        }
        stats
            .observe(config.directory(), |_| Err(INCONCLUSIVE))
            .unwrap_err();
        let snapshot = stats.response(config.directory());
        let refusals = snapshot["refusals"].as_array().unwrap();
        assert_eq!(refusals.len(), 50);
        assert!(refusals[..49]
            .iter()
            .all(|entry| entry["reason"] == "failed"));
        assert_eq!(refusals[49]["reason"], "inconclusive");
        assert_eq!(snapshot["counts"], json!([0, 0, 0, 0, 0, 0]));
    }

    #[tokio::test]
    async fn screenshot_reports_visible_phone_without_disclosing_it() {
        use base64::Engine;
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/residual-phone.png"));
        let evaluate = |expression: String| async move {
            if expression.starts_with("(() => { const restore =") {
                Ok(json!(true))
            } else {
                Ok(json!({
                    "ok": true, "expected": ["[phone]"], "originals": ["+1 202-555-0142"], "text": "[phone]"
                }))
            }
        };
        let error = stats
            .capture(config.directory(), evaluate, || async {
                Ok(pixels.clone())
            })
            .await
            .unwrap_err();
        let response =
            super::super::actions::error_response("synthetic", &error.response_error(true));
        assert_eq!(response["success"], false);
        assert_eq!(response["error"], "sanitize_failed");
        assert_eq!(
            response["failure"]["sanitizerReason"],
            "ocr_original_visible:[phone]"
        );
        let refusals = stats.response(config.directory());
        assert_eq!(
            refusals["refusals"][0]["detail"],
            "ocr_original_visible:[phone]"
        );
        assert!(!response.to_string().contains("555-0142"));
        assert!(!refusals.to_string().contains("555-0142"));
    }

    #[test]
    fn scope_detail_rejects_malformed_and_payload_bearing_records() {
        let valid = json!({
            "rescannable": true, "textOwnershipLoss": false, "styleOwnershipLoss": true,
            "replacementScopeClean": false, "failedChecks": ["text_check_failed"],
            "scopeFailure": "not_run", "scopeUnderRewrittenStyle": 0,
            "retry": false, "textResetToOriginal": 0, "parentStyleRewritten": 0,
            "supersededChecks": 1, "duplicateStyleRegistrations": 4,
        });
        let mut expected = valid.clone();
        expected["captureId"] = json!("fixture-capture");
        assert_eq!(
            scope_detail_record("fixture-capture", &valid),
            Some(expected)
        );

        for (field, malformed) in [
            ("attribute", json!("fixture private attribute")),
            ("url", json!("https://fixture-private.example/")),
            ("scopeFailure", json!("fixture private text")),
            ("scopeFailure", json!(null)),
            ("scopeUnderRewrittenStyle", json!("fixture private text")),
            ("scopeUnderRewrittenStyle", json!(17)),
            (
                "failedChecks",
                json!(["mask_check_failed:detector_text:fixture private text"]),
            ),
            ("failedChecks", json!(vec!["text_check_failed"; 17])),
            ("failedChecks", json!([true])),
            ("replacementScopeClean", json!("false")),
            ("retry", json!("true")),
            ("textResetToOriginal", json!(17)),
            ("textResetToOriginal", json!(1.5)),
            ("parentStyleRewritten", json!(-1)),
            ("supersededChecks", json!(2)),
            ("supersededChecks", json!("fixture private text")),
            ("duplicateStyleRegistrations", json!(17)),
            ("duplicateStyleRegistrations", json!(1.5)),
            ("parentStyleRewritten", json!("fixture private text")),
        ] {
            let mut detail = valid.clone();
            detail[field] = malformed;
            assert_eq!(
                scope_detail_record("fixture-capture", &detail),
                None,
                "{field}"
            );
        }
        let mut missing = valid;
        missing.as_object_mut().unwrap().remove("rescannable");
        assert_eq!(scope_detail_record("fixture-capture", &missing), None);
    }

    #[tokio::test]
    async fn replacement_restore_returns_only_scope_verified_ocr_clean_pixels() {
        use std::cell::Cell;

        use base64::Engine;

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::replacement_restore_returns_only_scope_verified_ocr_clean_pixels"
            ),
            None,
        ) else {
            return;
        };
        let config = TestConfig::new();
        let original = "+1 202-555-0142";
        let detector = |_: &str, text: &str| {
            Ok(text
                .find(original)
                .map(|start| site_detector::Span {
                    start,
                    end: start + original.len(),
                    kind: site_detector::Kind::Person,
                })
                .into_iter()
                .collect())
        };
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let blank = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let residual = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/residual-phone.png"));
        let disconnect =
            json!({"reason": "undo:disconnected", "undo": false, "scopeVerified": true});
        let scope_detail = json!({
            "rescannable": true, "textOwnershipLoss": false, "styleOwnershipLoss": true,
            "replacementScopeClean": false, "failedChecks": [],
            "scopeFailure": "body_text", "scopeUnderRewrittenStyle": 0,
            "retry": false, "textResetToOriginal": 0, "parentStyleRewritten": 0,
            "supersededChecks": 0, "duplicateStyleRegistrations": 0,
        });
        let style_rewrite = |scope_verified| {
            let detail = if scope_verified {
                // Invalid diagnostics must have no effect on the release decision.
                json!({"scopeFailure": "fixture private text"})
            } else {
                scope_detail.clone()
            };
            json!({
                "scopeDetail": detail,
                "reason": "undo:page_rewrote", "undo": false, "scopeVerified": scope_verified,
                "undoDetails": [
                    {"kind": "style", "error": "undo:page_rewrote", "connected": true, "tag": "div", "ordinal": 0}
                ],
            })
        };
        for (outcome, pixels, expected) in [
            (disconnect.clone(), &blank, Ok(())),
            (disconnect, &residual, Err("ocr_original_visible:[phone]")),
            (style_rewrite(true), &blank, Ok(())),
            (
                style_rewrite(true),
                &residual,
                Err("ocr_original_visible:[phone]"),
            ),
            (
                style_rewrite(false),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
            (
                json!({
                    "reason": "undo:failed", "undo": false,
                    "undoDetails": [
                        {"kind": "style", "error": "undo:style_mismatch", "connected": true, "tag": "div", "ordinal": 0}
                    ],
                }),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
            (
                json!({"reason": "undo:disconnected", "undo": false, "scopeVerified": false}),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
            (
                json!({"reason": "undo:disconnected", "undo": false}),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
            (
                json!({
                    "reason": "undo:failed", "undo": false, "scopeVerified": true, "retry": true,
                    "undoDetails": [
                        {"kind": "text", "error": "TypeError", "connected": true, "tag": "span",
                         "ordinal": 2, "text": "fixture private text", "attribute": "fixture private attribute",
                         "url": "https://fixture-private.example/"},
                        {"kind": "text", "error": "fixture private text", "connected": true, "tag": "span", "ordinal": 1},
                        {"kind": "attribute", "error": "returned_false", "connected": true, "tag": "fixture-private-attribute", "ordinal": 0}
                    ],
                    "truncated": 0,
                }),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
            (
                json!({"reason": "undo:fixture_payload", "undo": false, "scopeVerified": true}),
                &blank,
                Err("dom_redaction:restore_failed"),
            ),
        ] {
            let captures = Cell::new(0);
            let result = capture_with_detector(
                &sanitizer,
                config.directory(),
                &|expression| {
                    let value = if expression.starts_with("(() => { const restore =") {
                        assert!(expression.contains(original));
                        outcome.clone()
                    } else if expression.ends_with("?.checkDetector?.()")
                        || expression.ends_with(r#"?.checkDetector?.("pre_capture")"#)
                    {
                        json!(true)
                    } else if expression.contains("?.applyDetector?.(") {
                        assert!(expression.ends_with(r#"?.applyDetector?.(["[pending]"])"#));
                        json!({"rendered": "[pending]", "positions": [[0, 0]]})
                    } else {
                        json!({
                            "ok": true, "expected": [], "originals": [], "text": "",
                            "rendered": original, "nodes": [original], "positions": [[0, 0]],
                        })
                    };
                    std::future::ready(Ok(value))
                },
                || async {
                    captures.set(captures.get() + 1);
                    Ok(pixels.clone())
                },
                None,
                false,
                Some(&detector),
            )
            .await;
            assert_eq!(captures.get(), 1);
            match expected {
                Ok(()) => assert_eq!(result.unwrap(), (pixels.clone(), 1, false)),
                Err(detail) => assert_eq!(result.unwrap_err().detail, detail),
            }
        }
        #[cfg(unix)]
        {
            let diagnostics = std::fs::read_to_string(
                home.join(".local/state/agent-browser/sanitizer-detector.log"),
            )
            .unwrap();
            let reasons: Vec<_> = diagnostics
                .lines()
                .filter_map(|line| line.strip_prefix("sanitizer_dom_restore restore_failed:"))
                .collect();
            assert_eq!(
                reasons,
                [
                    "undo:disconnected",
                    "undo:disconnected",
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "undo:failed",
                    "undo:disconnected",
                    "undo:disconnected",
                    "undo:failed",
                ]
            );
            let scope_records: Vec<Value> = diagnostics
                .lines()
                .filter_map(|line| line.strip_prefix("sanitizer_dom_scope_detail "))
                .map(|record| serde_json::from_str(record).unwrap())
                .collect();
            assert_eq!(scope_records.len(), 1);
            let capture_id = scope_records[0]["captureId"].as_str().unwrap();
            assert!(!capture_id.is_empty());
            let mut expected_scope = scope_detail;
            expected_scope["captureId"] = json!(capture_id);
            assert_eq!(scope_records[0], expected_scope);
            assert!(!diagnostics.contains("fixture private text"));
            let details: Vec<Value> = diagnostics
                .lines()
                .filter_map(|line| line.strip_prefix("sanitizer_dom_restore_detail "))
                .map(|record| serde_json::from_str(record).unwrap())
                .collect();
            assert_eq!(
                details
                    .iter()
                    .map(|detail| detail["error"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                [
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "undo:style_mismatch",
                    "TypeError"
                ]
            );
            let mut detail = details.into_iter().last().unwrap();
            let capture_id = detail.as_object_mut().unwrap().remove("captureId").unwrap();
            assert!(capture_id.as_str().is_some_and(|id| !id.is_empty()));
            assert_eq!(
                detail,
                json!({
                    "kind": "text", "error": "TypeError", "connected": true, "tag": "span", "ordinal": 2,
                })
            );
            for payload in [
                "fixture private text",
                "fixture private attribute",
                "fixture-private-attribute",
                "https://fixture-private.example/",
            ] {
                assert!(!diagnostics.contains(payload));
            }
            assert!(!diagnostics.contains("fixture_payload"));
            assert!(!diagnostics.contains("555-0142"));
        }
        #[cfg(not(unix))]
        let _ = home;
    }

    #[tokio::test]
    async fn replacement_scope_does_not_override_failed_post_capture_detector_check() {
        if isolated_test_home(
            concat!(
                module_path!(),
                "::replacement_scope_does_not_override_failed_post_capture_detector_check"
            ),
            None,
        )
        .is_none()
        {
            return;
        }
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let detector = |_: &str, _: &str| Ok(Vec::new());
        for reason in ["undo:disconnected", "undo:page_rewrote"] {
            let failure = capture_with_detector(
                &sanitizer,
                None,
                &|expression| {
                    std::future::ready(Ok(
                        if expression.ends_with(r#"?.checkDetector?.("pre_capture")"#) {
                            json!(true)
                        } else if expression.ends_with("?.checkDetector?.()") {
                            json!("post_apply_rendered_text_changed")
                        } else if expression.contains("?.applyDetector?.(") {
                            json!({"rendered": ""})
                        } else if expression.starts_with("(() => { const restore =") {
                            json!({"reason": reason, "undo": false, "scopeVerified": true})
                        } else {
                            json!({
                                "ok": true, "expected": [], "originals": [], "text": "",
                                "nodes": [], "rendered": ""
                            })
                        },
                    ))
                },
                || async { Ok("must refuse before decoding".into()) },
                None,
                false,
                Some(&detector),
            )
            .await
            .unwrap_err();
            assert_eq!(failure.error, UNMASKABLE);
            assert_eq!(failure.detail, DETECTOR_APPLY_REFUSED);
        }
    }

    #[tokio::test]
    async fn restore_integrity_recaptures_once_and_discards_failed_pixels() {
        use std::cell::{Cell, RefCell};

        use base64::Engine;

        let Some(home) = isolated_test_home(
            concat!(
                module_path!(),
                "::restore_integrity_recaptures_once_and_discards_failed_pixels"
            ),
            None,
        ) else {
            return;
        };
        let config = TestConfig::new();
        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let drift = json!({"reason": "integrity:text_check_failed", "undo": true, "retry": true});
        let style_rewrite = json!({
            "reason": "undo:page_rewrote", "undo": false, "retry": true, "scopeVerified": false,
            "scopeDetail": {
                "rescannable": false, "textOwnershipLoss": false, "styleOwnershipLoss": true,
                "replacementScopeClean": false, "failedChecks": vec!["text_check_failed"; 4],
                "scopeFailure": "not_run", "scopeUnderRewrittenStyle": 0, "retry": true,
                "textResetToOriginal": 4, "parentStyleRewritten": 4,
                "supersededChecks": 0, "duplicateStyleRegistrations": 0,
            },
        });
        for (first_restore, second_restore, expected_captures, success, mask_text) in [
            (drift.clone(), json!(true), 2, true, true),
            (drift.clone(), drift.clone(), 2, false, true),
            (style_rewrite.clone(), json!(true), 2, true, true),
            (style_rewrite.clone(), style_rewrite, 2, false, true),
            (
                json!({"reason": "integrity:mask_check_failed:media", "undo": true, "retry": true}),
                json!(true),
                2,
                true,
                false,
            ),
            (
                json!({"reason": "missing", "undo": false}),
                json!(true),
                1,
                false,
                false,
            ),
            (
                json!({"reason": "undo:failed", "undo": false, "retry": true}),
                json!(true),
                1,
                false,
                false,
            ),
            (
                json!({"reason": "integrity:text_check_failed", "undo": true, "retry": false}),
                json!(true),
                1,
                false,
                false,
            ),
            (
                json!({"reason": "integrity:fixture_payload", "undo": true, "retry": true}),
                json!(true),
                1,
                false,
                false,
            ),
        ] {
            let captures = Cell::new(0);
            let restores = Cell::new(0);
            let collections = RefCell::new(Vec::new());
            let evaluate = |expression: String| {
                let result = if expression.starts_with("(() => { const restore =") {
                    restores.set(restores.get() + 1);
                    if restores.get() == 1 {
                        first_restore.clone()
                    } else {
                        second_restore.clone()
                    }
                } else {
                    collections.borrow_mut().push(expression);
                    json!({"ok": true, "expected": [], "originals": [], "text": ""})
                };
                std::future::ready(Ok(result))
            };

            let result = capture_with_detector(
                &sanitizer,
                config.directory(),
                &evaluate,
                || async {
                    captures.set(captures.get() + 1);
                    Ok(if captures.get() == 1 {
                        // Invalid image data would fail verification if it ever reached that gate.
                        "discard this failed capture".to_string()
                    } else {
                        pixels.clone()
                    })
                },
                None,
                false,
                None,
            )
            .await;
            assert_eq!(captures.get(), expected_captures);
            assert_eq!(restores.get(), expected_captures);
            let collections = collections.into_inner();
            assert_eq!(collections.len(), expected_captures);
            assert!(collections[0].ends_with(", false, false, false)"));
            if expected_captures == 2 {
                assert!(collections[1].ends_with(&format!(", false, false, {mask_text})")));
                assert_ne!(collections[0], collections[1]);
            }
            if success {
                assert_eq!(result.unwrap().0, pixels);
            } else {
                assert_eq!(
                    result.unwrap_err().response_error(true),
                    "sanitize_failed:dom_redaction:restore_failed"
                );
            }
        }
        #[cfg(unix)]
        {
            let diagnostics = std::fs::read_to_string(
                home.join(".local/state/agent-browser/sanitizer-detector.log"),
            )
            .unwrap();
            let reasons: Vec<_> = diagnostics
                .lines()
                .filter_map(|line| line.strip_prefix("sanitizer_dom_restore restore_failed:"))
                .collect();
            assert_eq!(
                reasons,
                [
                    "integrity:text_check_failed",
                    "integrity:text_check_failed",
                    "integrity:text_check_failed",
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "undo:page_rewrote",
                    "integrity:mask_check_failed:media",
                    "missing",
                    "undo:failed",
                    "integrity:text_check_failed",
                ]
            );
            assert_eq!(
                diagnostics
                    .matches("sanitizer_dom_restore recapture_started:")
                    .count(),
                5
            );
            assert_eq!(
                diagnostics.matches("\"scopeFailure\":\"not_run\"").count(),
                3
            );
            assert!(!diagnostics.contains("fixture_payload"));
            assert!(!diagnostics.contains("discard this failed capture"));
        }
        #[cfg(not(unix))]
        let _ = home;
    }

    #[tokio::test]
    async fn screenshot_reports_only_enum_dom_refusals() {
        use std::cell::Cell;

        let mut cases = vec![
            ("evaluate_error", Err("synthetic transport payload".into())),
            (
                ISOLATED_WORLD_UNAVAILABLE,
                Err(ISOLATED_WORLD_UNAVAILABLE.into()),
            ),
            (
                "observation_invalid",
                Ok(json!({"ok": false, "reason": ISOLATED_WORLD_UNAVAILABLE})),
            ),
            (
                "observation_invalid",
                Ok(json!({"ok": true, "text": "synthetic payload"})),
            ),
            (
                "observation_invalid",
                Ok(json!({"ok": false, "reason": "restore_failed"})),
            ),
            (
                "observation_invalid",
                Ok(json!({"ok": false, "reason": "mask_check_failed:frame:payload"})),
            ),
            (
                "restore_failed",
                Ok(json!({"ok": true, "expected": [], "originals": [], "text": "fixture"})),
            ),
        ];
        let script_reasons = [
            "document_without_body",
            "key_unset",
            "rendered_text_match",
            "text_apply_error",
            "text_check_failed",
            "viewport_check_failed",
            "mask_apply_error:detector_text",
            "mask_apply_error:media",
            "mask_apply_error:frame",
            "mask_apply_error:css_image",
            "mask_apply_error:pseudo",
            "mask_apply_error:control",
            "mask_check_failed:detector_text",
            "mask_check_failed:media",
            "mask_check_failed:frame",
            "mask_check_failed:css_image",
            "mask_check_failed:pseudo",
            "mask_check_failed:control",
        ];
        cases.extend(
            script_reasons.map(|reason| (reason, Ok(json!({"ok": false, "reason": reason})))),
        );
        let mut cases: Vec<_> = cases
            .into_iter()
            .map(|(reason, observation)| (reason.to_owned(), observation))
            .collect();
        for phase in [
            "walk_text",
            "walk_next",
            "walk_visible",
            "walk_control",
            "walk_frame",
            "walk_shadow",
            "walk_style",
            "rendered_recheck",
        ] {
            for class in [
                "TypeError",
                "SecurityError",
                "InvalidStateError",
                "NotSupportedError",
                "RangeError",
                "other",
            ] {
                let reason = format!("traversal_error:{phase}:{class}");
                let report = json!({"ok": false, "reason": reason});
                cases.push((reason, Ok(report)));
            }
        }
        for reason in [
            "traversal_error",
            "traversal_error:walk_text",
            "traversal_error:walk_text:",
            "traversal_error:synthetic:TypeError",
            "traversal_error:walk_element:TypeError",
            "traversal_error:walk_text:Error",
            "traversal_error:walk_text:TypeError:payload",
        ] {
            cases.push((
                "observation_invalid".to_owned(),
                Ok(json!({"ok": false, "reason": reason})),
            ));
        }
        let mut actual = Vec::new();
        let mut expected = Vec::new();
        for (reason, observation) in cases {
            let config = TestConfig::new();
            let stats = StatsStore::default();
            let capture_started = Cell::new(false);
            let restore_attempted = Cell::new(false);
            let evaluate = |expression: String| {
                std::future::ready(if expression.starts_with("(() => { const restore =") {
                    restore_attempted.set(true);
                    Ok(json!(false))
                } else {
                    observation.clone()
                })
            };
            let error = stats
                .capture(config.directory(), evaluate, || async {
                    capture_started.set(true);
                    // Restore failure wins even when capture also failed.
                    Err("synthetic capture payload".into())
                })
                .await
                .unwrap_err();
            assert!(restore_attempted.get(), "{reason}");
            assert_eq!(
                capture_started.get(),
                reason == "restore_failed",
                "{reason}"
            );
            let response =
                super::super::actions::error_response("synthetic", &error.response_error(true));
            assert_eq!(response["success"], false);
            let record = stats.response(config.directory());
            actual.push((
                response["error"].clone(),
                response["failure"]["sanitizerReason"].clone(),
                record["refusals"][0]["detail"].clone(),
            ));
            let detail = format!("dom_redaction:{reason}");
            expected.push((json!(FAILED), json!(detail), json!(detail)));
        }
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn screenshot_ocr_requirements_follow_capture_mode() {
        use super::super::screenshot::ScreenshotOptions;
        use base64::Engine;

        let sanitizer = Sanitizer::from_config(DEFAULT_CONFIG).unwrap();
        let missing_label = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
        let below_fold = DomObservation::parse(json!({
            "ok": true,
            "expected": ["[publication site]"],
            "viewportExpected": [],
            "originals": ["fixture-archive.example"],
            "text": "[publication site]"
        }))
        .unwrap();
        for (mode, options, should_pass) in [
            ("viewport below fold", ScreenshotOptions::default(), true),
            (
                "full page containing the below-fold label",
                ScreenshotOptions {
                    full_page: true,
                    ..Default::default()
                },
                false,
            ),
            (
                "selector containing the below-fold label",
                ScreenshotOptions {
                    selector: Some("#fixture".into()),
                    ..Default::default()
                },
                false,
            ),
        ] {
            let result = verify_image(
                &sanitizer,
                &missing_label,
                &below_fold,
                uses_viewport_expectations(&options),
            )
            .await;
            if should_pass {
                assert!(result.is_ok(), "{mode}");
            } else {
                assert_eq!(
                    result.unwrap_err().response_error(true),
                    "sanitize_inconclusive:ocr_inconclusive:expected_unseen",
                    "{mode}"
                );
            }
        }

        let tiny = DomObservation {
            viewport_expected: Some(below_fold.expected.clone()),
            ..below_fold
        };
        let refusal = verify_image(&sanitizer, &missing_label, &tiny, true)
            .await
            .unwrap_err();
        assert_eq!(
            refusal.response_error(true),
            "sanitize_inconclusive:ocr_inconclusive:expected_unseen"
        );
    }

    #[test]
    fn screenshot_ocr_detail_only_exposes_closed_causes() {
        for cause in [
            "timeout",
            "ocr_error",
            "parse",
            "expected_unseen",
            "low_confidence_near_original",
        ] {
            let detail = format!("ocr_inconclusive:{cause}");
            assert_eq!(
                screenshot_error_detail(&format!("{INCONCLUSIVE}:{detail}")),
                Some((INCONCLUSIVE, detail.as_str()))
            );
        }
        for detail in [
            "ocr_inconclusive",
            "ocr_inconclusive:unknown",
            "ocr_inconclusive:timeout:payload",
            "ocr_inconclusive:[email]",
        ] {
            assert_eq!(
                screenshot_error_detail(&format!("{INCONCLUSIVE}:{detail}")),
                None
            );
        }
    }

    #[test]
    fn screenshot_dom_detail_rejects_unlisted_values() {
        for error in [
            "sanitize_failed:dom_redaction:rendered_text_match:payload",
            "sanitize_failed:dom_redaction:traversal_error:walk_text:TypeError:payload",
            "sanitize_failed:dom_redaction:mask_apply_error:unknown",
            "sanitize_failed:dom_redaction:mask_apply_error",
            "sanitize_failed:dom_redaction:[email]",
            "sanitize_failed:dom_redaction",
            "sanitize_inconclusive:dom_redaction:restore_failed",
        ] {
            assert_eq!(screenshot_error_detail(error), None, "{error}");
        }
    }

    #[tokio::test]
    async fn sanitizer_stats_count_dom_originals_and_drop_a_capture_on_config_change() {
        use base64::Engine;
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/redacted.png"));
        let evaluate = |expression: String| async move {
            if expression.starts_with("(() => { const restore =") {
                Ok(json!(true))
            } else {
                Ok(json!({
                    "ok": true, "expected": ["[email]"], "originals": ["a@b.example"], "text": "[email]"
                }))
            }
        };
        stats
            .capture(config.directory(), evaluate, || async {
                Ok(pixels.clone())
            })
            .await
            .unwrap();
        assert_eq!(stats.response(config.directory())["unattributed"], 1);

        let result = stats
            .capture(config.directory(), evaluate, || async {
                config.write(&format!("{DEFAULT_CONFIG}\n"));
                stats
                    .observe(config.directory(), |sanitizer| {
                        sanitizer.sanitize_json_counted(json!("c@d.example"))
                    })
                    .unwrap();
                Ok(pixels.clone())
            })
            .await;
        assert_eq!(result.unwrap(), pixels);
        let current = stats.response(config.directory());
        assert_eq!(current["counts"], json!([1, 0, 0, 0, 0, 0]));
        assert_eq!(current["unattributed"], 0);
        assert_eq!(current["refusals"], json!([]));
    }
}
