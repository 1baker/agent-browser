use agent_browser_cdp::{
    client::CdpClient,
    types::{EvaluateParams, EvaluateResult},
};
use agent_browser_sanitizer::{RuleSummary, Sanitizer, FAILED, INCONCLUSIVE};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    future::Future,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::timeout;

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
struct Generation {
    input: String,
    sanitizer: Sanitizer,
    rules: Vec<RuleSummary>,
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
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum RefusalReason {
    LoadFailed,
    Inconclusive,
    Failed,
}

impl SanitizerStats {
    fn refuse(&mut self, reason: RefusalReason) {
        if self.refusals.len() == 50 {
            self.refusals.pop_front();
        }
        self.refusals.push_back(Refusal {
            unix_ms: unix_ms(),
            reason,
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
        let mut state = self.0.lock().unwrap();
        let result = state.load(directory);
        if result.is_err() {
            state.stats.refuse(RefusalReason::LoadFailed);
        }
        result.map_err(str::to_owned)
    }

    fn finish<T>(
        &self,
        generation: &Arc<Generation>,
        result: Result<(T, Vec<u32>, usize), String>,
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
                Err(error) => stats.refuse(if error == INCONCLUSIVE {
                    RefusalReason::Inconclusive
                } else {
                    RefusalReason::Failed
                }),
            }
        }
        result.map(|(value, _, _)| value)
    }

    fn observe(
        &self,
        directory: Option<&Path>,
        redact: impl FnOnce(&Sanitizer) -> Result<(Value, Vec<u32>), &'static str>,
    ) -> Result<Value, String> {
        let generation = self.load(directory)?;
        let result = redact(&generation.sanitizer)
            .map(|(value, counts)| (value, counts, 0))
            .map_err(str::to_owned);
        self.finish(&generation, result)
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
        json!({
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

pub(crate) fn load() -> Result<Arc<Sanitizer>, String> {
    let directory = config_directory().ok_or(FAILED)?;
    Sanitizer::load(&directory).map_err(str::to_owned)
}

/// A counted output and all its verification share one sanitizer generation.
pub(super) fn observe_batch<T>(
    observe: impl FnOnce(&mut Observation<'_>) -> Result<T, &'static str>,
) -> Result<T, String> {
    let generation = STATS.load(config_directory().as_deref())?;
    let mut observation = Observation {
        sanitizer: &generation.sanitizer,
        counts: vec![0; generation.rules.len()],
    };
    let result = observe(&mut observation)
        .map(|value| (value, observation.counts, 0))
        .map_err(str::to_owned);
    STATS.finish(&generation, result)
}

pub(super) struct Observation<'a> {
    sanitizer: &'a Sanitizer,
    counts: Vec<u32>,
}

impl Observation<'_> {
    pub(super) fn text(&mut self, text: &str) -> Result<String, &'static str> {
        let (text, counts) = self.sanitizer.sanitize_text_counted(text);
        self.sanitizer.verify_text(&text, &[])?;
        self.add_counts(counts);
        Ok(text)
    }

    pub(super) fn verify_joined(&self, text: &str) -> Result<(), &'static str> {
        self.sanitizer.verify_joined(text)
    }

    pub(super) fn json(&mut self, value: Value) -> Result<Value, &'static str> {
        let (value, counts) = self.sanitizer.sanitize_json_counted(value)?;
        self.add_counts(counts);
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

pub(crate) fn sanitizer_stats() -> Value {
    STATS.response(config_directory().as_deref())
}

pub(crate) fn sanitize_json(value: Value) -> Result<Value, String> {
    STATS.observe(config_directory().as_deref(), |sanitizer| {
        sanitizer.sanitize_json_counted(value)
    })
}

/// Redact page HTML and refuse values that still match across markup boundaries.
pub(crate) fn sanitize_html(html: String, origin: String) -> Result<Value, String> {
    STATS.observe(config_directory().as_deref(), |sanitizer| {
        redact_html(sanitizer, html, origin)
    })
}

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

#[derive(Deserialize)]
struct DomObservation {
    ok: bool,
    expected: Vec<String>,
    originals: Vec<String>,
    text: String,
}

impl DomObservation {
    fn parse(value: Value) -> Result<Self, String> {
        let observation: Self = serde_json::from_value(value).map_err(|_| FAILED)?;
        if !observation.ok {
            return Err(FAILED.into());
        }
        Ok(observation)
    }
}

async fn evaluate(
    client: &CdpClient,
    session: Option<&str>,
    expression: String,
) -> Result<Value, String> {
    let result: EvaluateResult = client
        .send_command_typed(
            "Runtime.evaluate",
            &EvaluateParams {
                expression,
                return_by_value: Some(true),
                await_promise: Some(false),
            },
            session,
        )
        .await?;
    if result.exception_details.is_some() {
        return Err(FAILED.into());
    }
    result.result.value.ok_or_else(|| FAILED.into())
}

async fn verify_image(
    sanitizer: &Sanitizer,
    encoded: &str,
    observation: &DomObservation,
) -> Result<(), String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| agent_browser_sanitizer::INCONCLUSIVE)?;
    sanitizer
        .verify_with_originals(
            &bytes,
            &observation.text,
            &observation.expected,
            &observation.originals,
        )
        .await
        .map_err(str::to_owned)
}

/// Apply the same gate to CDP exports that return bytes without saving a file.
pub(crate) async fn capture_cdp(
    client: &CdpClient,
    session: Option<&str>,
    capture: impl Future<Output = Result<String, String>>,
) -> Result<String, String> {
    capture_with_dom(|expression| evaluate(client, session, expression), capture).await
}

pub(super) async fn capture_with_dom<F>(
    evaluate: impl Fn(String) -> F,
    capture: impl Future<Output = Result<String, String>>,
) -> Result<String, String>
where
    F: Future<Output = Result<Value, String>>,
{
    STATS
        .capture(config_directory().as_deref(), evaluate, capture)
        .await
}

impl StatsStore {
    async fn capture<F>(
        &self,
        directory: Option<&Path>,
        evaluate: impl Fn(String) -> F,
        capture: impl Future<Output = Result<String, String>>,
    ) -> Result<String, String>
    where
        F: Future<Output = Result<Value, String>>,
    {
        let generation = self.load(directory)?;
        let result = capture_verified(&generation.sanitizer, evaluate, capture)
            .await
            .map(|(encoded, originals)| (encoded, Vec::new(), originals));
        self.finish(&generation, result)
    }
}

async fn capture_verified<F>(
    sanitizer: &Sanitizer,
    evaluate: impl Fn(String) -> F,
    capture: impl Future<Output = Result<String, String>>,
) -> Result<(String, usize), String>
where
    F: Future<Output = Result<Value, String>>,
{
    let key = format!("__agent_browser_redact_{}", uuid::Uuid::new_v4().simple());
    let capture_lock = DOM_CAPTURE.lock().await;
    let observation = match evaluate(sanitizer.sanitize_dom(&key)).await {
        Ok(observed) => DomObservation::parse(observed),
        Err(error) if super::action_runtime::runtime::is_stale_page_session_error(&error) => {
            Err("No session with given id".into())
        }
        Err(_) => Err(FAILED.into()),
    };
    let observation = match observation {
        Ok(observation) => observation,
        Err(error) => {
            let _ = evaluate(Sanitizer::restore_dom(&key)).await;
            return Err(error);
        }
    };
    if let Err(error) = sanitizer.verify_text(&observation.text, &observation.expected) {
        let _ = evaluate(Sanitizer::restore_dom(&key)).await;
        return Err(error.into());
    }
    let captured = timeout(Duration::from_secs(20), capture).await;
    let restored = evaluate(Sanitizer::restore_dom(&key)).await;
    drop(capture_lock);
    let encoded = captured.map_err(|_| agent_browser_sanitizer::INCONCLUSIVE)??;
    if restored.ok() != Some(Value::Bool(true)) {
        return Err(FAILED.into());
    }
    verify_image(sanitizer, &encoded, &observation).await?;
    Ok((encoded, observation.originals.len()))
}

#[cfg(test)]
pub(super) use tests::test_override;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DEFAULT_CONFIG: &str =
        include_str!("../../../crates/agent-browser-sanitizer/sanitizer.json");

    pub(in crate::native) struct TestConfig(PathBuf);

    pub(in crate::native) fn test_override(env: &crate::test_utils::EnvGuard) -> TestConfig {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static TEST_GENERATION: AtomicUsize = AtomicUsize::new(1);
        let home = TestConfig::new();
        let padding = " ".repeat(TEST_GENERATION.fetch_add(1, Ordering::Relaxed));
        home.write(&format!("{DEFAULT_CONFIG}{padding}"));
        env.set("AGENT_BROWSER_HOME", home.path().to_str().unwrap());
        sanitize_json(Value::Null).unwrap();
        home
    }

    impl TestConfig {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("s1-{}", uuid::Uuid::new_v4().simple()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        pub(in crate::native) fn path(&self) -> &Path {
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
                "index": 4, "placeholder": "[host]", "pattern_count": 1, "scope": "1 domains"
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
    async fn sanitizer_stats_count_dom_originals_and_drop_a_capture_on_config_change() {
        use base64::Engine;
        let config = TestConfig::new();
        let stats = StatsStore::default();
        let pixels = base64::engine::general_purpose::STANDARD
            .encode(include_bytes!("test_fixtures/sanitizer/blank.png"));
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
            .capture(config.directory(), evaluate, async { Ok(pixels.clone()) })
            .await
            .unwrap();
        assert_eq!(stats.response(config.directory())["unattributed"], 1);

        let result = stats
            .capture(config.directory(), evaluate, async {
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
