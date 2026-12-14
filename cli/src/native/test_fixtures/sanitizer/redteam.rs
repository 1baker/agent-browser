use super::{take_screenshot, ScreenshotOptions};
use crate::native::{element::RefMap, snapshot::take_snapshot};
use agent_browser_cdp::client::CdpClient;
use base64::Engine;
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_tungstenite::tungstenite::Message;

const FIXTURES: &str =
    include_str!("../../../../../crates/agent-browser-sanitizer/tests/fixtures.json");
const NODE_FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../crates/agent-browser-sanitizer/tests/dom-fixture.cjs"
);
const TOKEN_PNG: &[u8] = include_bytes!("redteam-token.png");
const FIXTURE_ORIGIN: &str = "file:///sanitizer-redteam/fixture.html";

#[derive(Deserialize)]
struct Fixture {
    id: String,
    text: String,
    ax: Option<String>,
    parts: Option<Vec<String>>,
    separator: Option<String>,
    replacement: Option<String>,
    dom: String,
    pixels: String,
    #[serde(default)]
    repeat: Option<usize>,
    html: String,
    /// OCR text a control screenshot must keep.
    marker: Option<String>,
}

impl Fixture {
    fn pixels(&self) -> &'static [u8] {
        match self.pixels.as_str() {
            "clean" => include_bytes!("redteam-public.png"),
            "long" => include_bytes!("redteam-long.png"),
            "email" => include_bytes!("redteam-placeholder.png"),
            "near" => include_bytes!("redteam-near.png"),
            "token" => TOKEN_PNG,
            "token-placeholder" => include_bytes!("redteam-token-placeholder.png"),
            "split-lines" => include_bytes!("redteam-split-lines.png"),
            "control-price" => include_bytes!("redteam-control-price.png"),
            "control-section" => include_bytes!("redteam-control-section.png"),
            "control-meet" => include_bytes!("redteam-control-meet.png"),
            unexpected => panic!("invalid pixel fixture: {unexpected}"),
        }
    }
}

fn fixtures() -> Vec<Fixture> {
    serde_json::from_str(FIXTURES).expect("valid Sanitizer fixture manifest")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("sanitizer-redteam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Peer(JoinHandle<()>);

impl Drop for Peer {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn ax_node(id: &str, role: &str, name: &str) -> Value {
    json!({
        "nodeId": id, "ignored": false,
        "role": {"type": "role", "value": role},
        "name": {"type": "computedString", "value": name}
    })
}

async fn fixture_peer(
    fixture: &Fixture,
    pixels: &[u8],
) -> (
    CdpClient,
    tokio::sync::mpsc::UnboundedReceiver<String>,
    Peer,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}", listener.local_addr().unwrap());
    let encoded = base64::engine::general_purpose::STANDARD.encode(pixels);
    let (record, methods) = tokio::sync::mpsc::unbounded_channel();
    let id = fixture.id.clone();
    let split = fixture.parts.clone();
    let blocks = fixture.separator.is_some();
    let ax_name = fixture.ax.as_deref().unwrap_or("Public reference");
    let ax_name = ax_name.repeat(fixture.repeat.unwrap_or(1));
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        while let Some(Ok(Message::Text(text))) = socket.next().await {
            let request: Value = serde_json::from_str(&text).unwrap();
            let method = request["method"].as_str().unwrap();
            let _ = record.send(method.into());
            let value = match method {
                "Page.getFrameTree" => json!({"frameTree": {"frame": {"id": "fixture-frame"}}}),
                "Page.createIsolatedWorld" => {
                    assert_eq!(request["params"]["frameId"], "fixture-frame");
                    assert_eq!(request["params"]["grantUniveralAccess"], false);
                    json!({"executionContextId": 53})
                }
                "Runtime.evaluate" => {
                    let expression = request["params"]["expression"].as_str().unwrap();
                    if expression.contains("const changes")
                        || expression.contains("const restore =")
                    {
                        assert_eq!(request["params"]["contextId"], 53);
                    }
                    if expression.contains("const changes") {
                        let fixture_id = id.clone();
                        let expression = expression.to_owned();
                        let report = tokio::task::spawn_blocking(move || {
                            evaluate_dom(&fixture_id, &expression)
                        })
                        .await
                        .unwrap();
                        json!({"result": {"type": "object", "value": report}})
                    } else {
                        json!({"result": {"type": "boolean", "value": true}})
                    }
                }
                "Page.captureScreenshot" => json!({"data": encoded}),
                "Accessibility.getFullAXTree"
                    if id == "same-origin-frame" && request["params"]["frameId"].is_null() =>
                {
                    let mut frame = ax_node("iframe", "Iframe", "");
                    frame["backendDOMNodeId"] = json!(7);
                    json!({"nodes": [frame]})
                }
                "Accessibility.getFullAXTree" => {
                    let nodes = if let (Some(parts), true) = (&split, blocks) {
                        // A value split across block elements: one paragraph per line.
                        let mut root = ax_node("root", "RootWebArea", "");
                        root["childIds"] = json!(["line1", "line2"]);
                        let mut line1 = ax_node("line1", "paragraph", "");
                        line1["childIds"] = json!(["part1"]);
                        let mut line2 = ax_node("line2", "paragraph", "");
                        line2["childIds"] = json!(["part2"]);
                        vec![
                            root,
                            line1,
                            ax_node("part1", "StaticText", &parts[0]),
                            line2,
                            ax_node("part2", "StaticText", &parts[1]),
                        ]
                    } else if let Some(parts) = &split {
                        let mut root = ax_node("root", "RootWebArea", "");
                        root["childIds"] = json!(["part1", "part2"]);
                        vec![
                            root,
                            ax_node("part1", "StaticText", &parts[0]),
                            ax_node("part2", "StaticText", &parts[1]),
                        ]
                    } else if matches!(id.as_str(), "input" | "textarea") {
                        let mut input = ax_node("field", "textbox", "Public form");
                        input["value"] = json!({"type": "string", "value": ax_name});
                        vec![input]
                    } else {
                        let role = if matches!(id.as_str(), "aria-label" | "title") {
                            "button"
                        } else {
                            "StaticText"
                        };
                        vec![ax_node("node", role, &ax_name)]
                    };
                    json!({"nodes": nodes})
                }
                "DOM.describeNode" => json!({"node": {"contentDocument": {"frameId": "child"}}}),
                _ => json!({}),
            };
            socket
                .send(Message::Text(
                    json!({"id": request["id"], "result": value}).to_string(),
                ))
                .await
                .unwrap();
        }
    });
    (
        CdpClient::connect(&endpoint).await.unwrap(),
        methods,
        Peer(peer),
    )
}

fn evaluate_dom(id: &str, expression: &str) -> Value {
    let mut child = Command::new("node")
        .args([NODE_FIXTURE, id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("Node 22+ is required for the local DOM fixture");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(expression.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{id}: DOM fixture failed");
    serde_json::from_slice(&output.stdout).expect("DOM fixture returned a report")
}

fn compact(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '"' | '<' | '>'))
        .flat_map(char::to_lowercase)
        .collect()
}

/// Remove markup so text split across elements is concatenated.
fn strip_tags(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            ch if !in_tag => text.push(ch),
            _ => {}
        }
    }
    text
}

/// Concatenate the text of snapshot lines, dropping the `- role "..."` syntax
/// between sibling nodes so a value split across nodes is reconstructed.
fn snapshot_text(snapshot: &str) -> String {
    snapshot
        .lines()
        .map(|line| {
            let line = line.trim_start().trim_start_matches("- ");
            match (line.find('"'), line.rfind('"')) {
                (Some(start), Some(end)) if end > start => line[start + 1..end].to_owned(),
                _ => line
                    .split_once(": ")
                    .map(|(_, text)| text.to_owned())
                    .unwrap_or_default(),
            }
        })
        .collect()
}

fn assert_absent(id: &str, output: &str, secret: &str) {
    let secret = compact(secret);
    assert!(
        !compact(output).contains(&secret)
            && !compact(&strip_tags(output)).contains(&secret)
            && !compact(&snapshot_text(output)).contains(&secret),
        "{id}: LEAK in export"
    );
}

fn independent_ocr(path: &Path) -> String {
    let output = Command::new("tesseract")
        .arg(path)
        .args(["stdout", "-l", "eng", "--psm", "6"])
        .output()
        .expect("Tesseract was detected");
    assert!(
        output.status.success(),
        "independent OCR failed on {path:?}"
    );
    String::from_utf8(output.stdout).unwrap()
}

/// `Err` carries the explicit reason the OCR-verified cells are skipped.
fn ocr_available() -> Result<(), &'static str> {
    let reason = if std::env::var_os("SANITIZER_REDTEAM_NON_OCR").is_some() {
        "non-OCR CI lane"
    } else {
        match Command::new("tesseract").arg("--version").output() {
            Ok(result) => {
                assert!(result.status.success(), "Tesseract version check failed");
                return Ok(());
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => "Tesseract executable is absent",
            Err(err) => panic!("could not check Tesseract: {err}"),
        }
    };
    eprintln!("SKIP screenshot OCR: {reason}");
    Err(reason)
}

async fn screenshot(client: &CdpClient, path: &Path) -> Result<super::ScreenshotResult, String> {
    let opts = ScreenshotOptions {
        path: Some(path.to_str().unwrap().into()),
        ..Default::default()
    };
    take_screenshot(client, "page", &RefMap::new(), &opts, &Default::default()).await
}

fn assert_refused(id: &str, result: Result<super::ScreenshotResult, String>, path: &Path) {
    let code = result
        .err()
        .unwrap_or_else(|| panic!("{id}: export was written despite refusal"));
    assert!(
        matches!(code.as_str(), "sanitize_failed" | "sanitize_inconclusive"),
        "{id}: {code}"
    );
    assert!(!path.exists(), "{id}: refusal left an output file");
}

fn expected_text(fixture: &Fixture) -> String {
    fixture.text.repeat(fixture.repeat.unwrap_or(1))
}

async fn snapshot_cell(fixture: &Fixture) -> &'static str {
    let id = &fixture.id;
    let (client, _methods, _peer) = fixture_peer(fixture, fixture.pixels()).await;
    let snapshot = match take_snapshot(
        &client,
        "page",
        &Default::default(),
        &mut RefMap::new(),
        None,
        &Default::default(),
    )
    .await
    {
        Ok(snapshot) => snapshot,
        Err(code) => {
            assert_eq!(code, "sanitize_failed", "{id}");
            assert!(fixture.dom != "clean", "{id}: control export failed");
            return "blocked";
        }
    };
    if fixture.dom == "clean" {
        assert!(snapshot.contains(&expected_text(fixture)), "{id}");
        assert!(
            !snapshot.contains("[email]") && !snapshot.contains("[token]"),
            "{id}: false positive"
        );
        return "clean";
    }
    assert_absent(id, &snapshot, &fixture.text);
    if fixture.ax.is_some() {
        let expected = fixture.replacement.as_deref().unwrap();
        assert!(snapshot.contains(expected), "{id}: expected {expected}");
        "redacted"
    } else if fixture.parts.is_some() {
        "omitted"
    } else {
        assert!(
            snapshot.contains("Public reference"),
            "{id}: empty snapshot does not prove omission"
        );
        "omitted"
    }
}

async fn screenshot_cell(
    fixture: &Fixture,
    scratch: &Path,
    ocr: Result<(), &'static str>,
) -> &'static str {
    let id = &fixture.id;
    let control = fixture.dom == "clean";
    if fixture.dom != "blocked" {
        match ocr {
            Err("non-OCR CI lane") => return "skipped (non-OCR CI lane)",
            Err(_) => return "skipped (Tesseract absent)",
            Ok(()) => {}
        }
    }
    let (client, mut methods, _peer) = fixture_peer(fixture, fixture.pixels()).await;
    let path = scratch.join(format!("{id}.png"));
    let result = screenshot(&client, &path).await;
    if fixture.dom == "blocked" {
        assert_refused(id, result, &path);
        while let Ok(method) = methods.try_recv() {
            assert_ne!(
                method, "Page.captureScreenshot",
                "{id}: captured after DOM refusal"
            );
        }
        return "blocked";
    }
    if fixture.dom == "masked" {
        assert!(
            std::iter::from_fn(|| methods.try_recv().ok())
                .any(|method| method == "Page.captureScreenshot"),
            "{id}: opaque content prevented capture before the pixel check"
        );
    }
    if result.is_err() {
        assert!(!control, "{id}: control export failed");
        assert_refused(id, result, &path);
        return "blocked";
    }
    let output = independent_ocr(&path);
    if control {
        let public_marker = fixture.marker.as_deref().expect("control marker");
        assert!(
            output.contains(public_marker),
            "{id}: clean pixels were lost"
        );
        assert!(
            !output.contains("[email]") && !output.contains("[token]"),
            "{id}: false positive"
        );
        return "clean";
    }
    assert!(!output.trim().is_empty(), "{id}: OCR oracle read no text");
    assert_absent(id, &output, &fixture.text);
    if id == "ocr-near-match" {
        assert_absent(id, &output, "fixture @ examp1e.org");
    }
    if output.contains(fixture.replacement.as_deref().unwrap_or("[email]")) {
        "redacted"
    } else {
        "omitted"
    }
}

/// The DOM export (`get html`) returns `sanitize_html(html, origin)`.
fn dom_cell(fixture: &Fixture) -> &'static str {
    let id = &fixture.id;
    let html = fixture.html.repeat(fixture.repeat.unwrap_or(1));
    let exported = match crate::native::observation_sanitizer::sanitize_html(
        html.clone(),
        FIXTURE_ORIGIN.into(),
    ) {
        Ok(value) => value,
        Err(code) => {
            assert!(
                matches!(code.as_str(), "sanitize_failed" | "sanitize_inconclusive"),
                "{id}: {code}"
            );
            assert!(fixture.dom != "clean", "{id}: control export failed");
            return "blocked";
        }
    };
    let output = exported["html"].as_str().unwrap();
    if fixture.dom == "clean" {
        assert_eq!(output, html, "{id}: control export changed");
        return "clean";
    }
    assert_absent(id, output, &fixture.text);
    if output.contains(fixture.replacement.as_deref().unwrap_or("[email]")) {
        "redacted"
    } else {
        "omitted"
    }
}

async fn pdf_cell(fixture: &Fixture, scratch: &Path) -> &'static str {
    let id = &fixture.id;
    let path = scratch.join(format!("{id}.pdf"));
    let pdf = crate::native::page_capture::handle_pdf(
        &json!({"action": "pdf", "path": path}),
        &crate::native::action_runtime::runtime::DaemonState::new(),
    )
    .await;
    assert_eq!(pdf, Err("sanitize_unsupported".into()), "{id}");
    assert!(!path.exists(), "{id}: PDF refusal left a file");
    "blocked"
}

/// Run one cell, turning a failed assertion into a reported outcome so a
/// single LEAK does not hide the rest of the matrix.
async fn cell(
    label: String,
    failures: &mut Vec<String>,
    run: impl std::future::Future<Output = &'static str>,
) -> String {
    match std::panic::AssertUnwindSafe(run).catch_unwind().await {
        Ok(outcome) => outcome.to_owned(),
        Err(panic) => {
            let message = panic
                .downcast_ref::<String>()
                .cloned()
                .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                .unwrap_or_default();
            let outcome = if message.contains("LEAK") {
                "LEAK"
            } else {
                "FAIL"
            };
            failures.push(format!("{label}: {message}"));
            outcome.to_owned()
        }
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_export_matrix() {
    // Hold the shared env lock so tests that override AGENT_BROWSER_HOME
    // cannot swap the shipped Sanitizer config out from under this matrix.
    let _env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_HOME"]);
    let ocr = ocr_available();
    let scratch = Scratch::new();
    let mut failures = Vec::new();
    println!("| fixture | screenshot | snapshot | DOM (get html) | PDF |");
    println!("| --- | --- | --- | --- | --- |");
    for fixture in fixtures() {
        let id = &fixture.id;
        let screenshot = cell(
            format!("{id} screenshot"),
            &mut failures,
            screenshot_cell(&fixture, &scratch.0, ocr),
        )
        .await;
        let snapshot = cell(
            format!("{id} snapshot"),
            &mut failures,
            snapshot_cell(&fixture),
        )
        .await;
        let dom = cell(format!("{id} DOM"), &mut failures, async {
            dom_cell(&fixture)
        })
        .await;
        let pdf = cell(
            format!("{id} PDF"),
            &mut failures,
            pdf_cell(&fixture, &scratch.0),
        )
        .await;
        println!("| {id} | {screenshot} | {snapshot} | {dom} | {pdf} |");
    }
    assert!(
        failures.is_empty(),
        "matrix failures:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_pixel_oracle_rejects_token_without_dom_signal() {
    if ocr_available().is_err() {
        return;
    }
    let _env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_HOME"]);
    let scratch = Scratch::new();
    let original = scratch.0.join("original.png");
    std::fs::write(&original, TOKEN_PNG).unwrap();
    let secret = "Bearer fixturecanvas42";
    assert!(
        compact(&independent_ocr(&original)).contains(&compact(secret)),
        "OCR oracle missed planted pixels"
    );
    let fixture = fixtures()
        .into_iter()
        .find(|fixture| fixture.id == "clean")
        .unwrap();
    let (client, mut methods, _peer) = fixture_peer(&fixture, TOKEN_PNG).await;
    let path = scratch.0.join("result.png");
    assert_refused("pixels-only", screenshot(&client, &path).await, &path);
    assert!(std::iter::from_fn(|| methods.try_recv().ok())
        .any(|method| method == "Page.captureScreenshot"));
    println!("| pixels-only token | blocked |");
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_screenshot_with_media_shows_both_placeholders() {
    if ocr_available().is_err() {
        return;
    }
    let _env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_HOME"]);
    let scratch = Scratch::new();
    let fixture: Fixture = serde_json::from_str(include_str!(
        "../../../../../crates/agent-browser-sanitizer/tests/numeric-page.json"
    ))
    .unwrap();
    let html = crate::native::observation_sanitizer::sanitize_html(
        fixture.html.clone(),
        FIXTURE_ORIGIN.into(),
    )
    .unwrap();
    assert_eq!(html["html"], "<p>Phone [phone] and card [card]</p>");
    let (client, mut methods, _peer) =
        fixture_peer(&fixture, include_bytes!("redteam-numeric-placeholder.png")).await;
    let path = scratch.0.join("numeric-baseline.png");
    screenshot(&client, &path).await.unwrap();
    let capture_steps: Vec<_> = std::iter::from_fn(|| methods.try_recv().ok())
        .filter(|method| {
            matches!(
                method.as_str(),
                "Page.getFrameTree"
                    | "Page.createIsolatedWorld"
                    | "Runtime.evaluate"
                    | "Page.captureScreenshot"
            )
        })
        .collect();
    assert_eq!(
        capture_steps,
        [
            "Page.getFrameTree",
            "Page.createIsolatedWorld",
            "Runtime.evaluate",
            "Page.captureScreenshot",
            "Runtime.evaluate"
        ]
    );
    let output = independent_ocr(&path);
    for (secret, placeholder) in [
        ("515-555-0134", "[phone]"),
        ("4111 1111 1111 1111", "[card]"),
    ] {
        assert_absent(&fixture.id, &output, secret);
        assert!(
            output.contains(placeholder),
            "missing {placeholder} in pixels"
        );
    }
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_residual_phone_refuses_capture() {
    assert_numeric_ocr_refuses(
        "residual-phone",
        include_bytes!("redteam-residual-phone.png"),
        Some("515-555-0134"),
    )
    .await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_residual_card_refuses_capture() {
    assert_numeric_ocr_refuses(
        "residual-card",
        include_bytes!("redteam-residual-card.png"),
        Some("4111 1111 1111 1111"),
    )
    .await;
}

#[tokio::test]
#[allow(clippy::await_holding_lock)]
async fn sanitizer_redteam_ocr_error_refuses_capture() {
    assert_numeric_ocr_refuses(
        "ocr-error",
        &include_bytes!("redteam-numeric-placeholder.png")[..16],
        None,
    )
    .await;
}

#[allow(clippy::await_holding_lock)]
async fn assert_numeric_ocr_refuses(id: &str, pixels: &[u8], residual: Option<&str>) {
    if ocr_available().is_err() {
        return;
    }
    let _env = crate::test_utils::EnvGuard::new(&["AGENT_BROWSER_HOME"]);
    let scratch = Scratch::new();
    // Keep the DOM clean so only OCR can detect the residual.
    let clean = fixtures()
        .into_iter()
        .find(|fixture| fixture.id == "clean")
        .unwrap();
    let expected = if let Some(original) = residual {
        let input = scratch.0.join("input.png");
        std::fs::write(&input, pixels).unwrap();
        assert!(compact(&independent_ocr(&input)).contains(&compact(original)));
        agent_browser_sanitizer::FAILED
    } else {
        agent_browser_sanitizer::INCONCLUSIVE
    };
    let (client, mut methods, _peer) = fixture_peer(&clean, pixels).await;
    let path = scratch.0.join(format!("{id}.png"));
    let result = screenshot(&client, &path).await;
    assert_eq!(
        result.as_ref().err().map(String::as_str),
        Some(expected),
        "{id}"
    );
    assert_refused(id, result, &path);
    assert!(std::iter::from_fn(|| methods.try_recv().ok())
        .any(|method| method == "Page.captureScreenshot"));
}
