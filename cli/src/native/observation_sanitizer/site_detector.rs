use reqwest::{header::CONTENT_TYPE, Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    ops::Range,
    sync::{mpsc, LazyLock},
    time::Duration,
};

pub(super) const UNAVAILABLE: &str = "detector_unavailable";
pub(super) const UPSTREAM_TIMEOUT: &str = "upstream_timeout";
pub(super) const UNMASKABLE: &str = "detector_unmaskable";
pub(super) const BUDGET: &str = "detector_budget";
pub(super) const PENDING: &str = "[pending]";
pub(super) const CHUNK_CHARS: usize = 3_500;
pub(super) const CHUNK_LIMIT: usize = 24;
const CHUNK_OVERLAP: usize = 200;
const BODY_LIMIT: usize = 1024 * 1024;
// Allow the adapter to return its own 504 after its 4.5-second upstream limit.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Kind {
    Person,
    Org,
    Place,
    Other,
}

impl Kind {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Org => "org",
            Self::Place => "place",
            Self::Other => "other",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Span {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) kind: Kind,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    spans: Vec<Span>,
}

#[derive(Serialize)]
struct Request<'a> {
    site: &'a str,
    text: &'a str,
}

pub(super) trait SiteDetector: Sync {
    fn detect(&self, site: &str, text: &str) -> Result<Vec<Span>, &'static str>;
}

impl<F> SiteDetector for F
where
    F: Sync + Fn(&str, &str) -> Result<Vec<Span>, &'static str>,
{
    fn detect(&self, site: &str, text: &str) -> Result<Vec<Span>, &'static str> {
        self(site, text)
    }
}

pub(super) struct HttpDetector {
    url: Url,
    client: Client,
}

static RUNTIME: LazyLock<Result<tokio::runtime::Runtime, std::io::Error>> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
});

impl HttpDetector {
    pub(super) fn from_url(raw: &str) -> Result<Self, &'static str> {
        let url = Url::parse(raw).map_err(|_| UNAVAILABLE)?;
        let literal = raw
            .split_once("://")
            .map(|(_, uri)| uri.split(['/', '?', '#']).next().unwrap_or_default())
            .is_some_and(|authority| {
                authority == "127.0.0.1"
                    || authority.starts_with("127.0.0.1:")
                    || authority == "[::1]"
                    || authority.starts_with("[::1]:")
            });
        let loopback = matches!(url.host(),
            Some(url::Host::Ipv4(ip)) if ip == Ipv4Addr::LOCALHOST
        ) || matches!(url.host(),
            Some(url::Host::Ipv6(ip)) if ip == Ipv6Addr::LOCALHOST
        );
        if !literal
            || !loopback
            || !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(UNAVAILABLE);
        }
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| UNAVAILABLE)?;
        Ok(Self { url, client })
    }

    async fn request(
        client: Client,
        url: Url,
        site: String,
        text: String,
    ) -> Result<Vec<Span>, &'static str> {
        let mut response = client
            .post(url)
            .json(&Request {
                site: &site,
                text: &text,
            })
            .send()
            .await
            .map_err(|_| UNAVAILABLE)?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok());
        let detector_error = response
            .headers()
            .get("x-detector-error")
            .and_then(|value| value.to_str().ok());
        validate_envelope(
            response.status(),
            content_type,
            response.content_length(),
            detector_error,
        )?;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
            if chunk.len() > BODY_LIMIT - body.len() {
                return Err(UNAVAILABLE);
            }
            body.extend_from_slice(&chunk);
        }
        parse_reply(&text, &body)
    }
}

impl SiteDetector for HttpDetector {
    fn detect(&self, site: &str, text: &str) -> Result<Vec<Span>, &'static str> {
        if text.chars().take(CHUNK_CHARS + 1).count() > CHUNK_CHARS {
            return Err(BUDGET);
        }
        let runtime = RUNTIME.as_ref().map_err(|_| UNAVAILABLE)?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let task = Self::request(
            self.client.clone(),
            self.url.clone(),
            site.to_owned(),
            text.to_owned(),
        );
        let pending = runtime.spawn(async move {
            let _ = sender.send(task.await);
        });
        match receiver.recv_timeout(REQUEST_TIMEOUT) {
            Ok(result) => result,
            Err(_) => {
                pending.abort();
                Err(UNAVAILABLE)
            }
        }
    }
}

fn validate_envelope(
    status: StatusCode,
    content_type: Option<&str>,
    content_length: Option<u64>,
    detector_error: Option<&str>,
) -> Result<(), &'static str> {
    if status == StatusCode::GATEWAY_TIMEOUT && detector_error == Some(UPSTREAM_TIMEOUT) {
        return Err(UPSTREAM_TIMEOUT);
    }
    let json = content_type.is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
    });
    if status != StatusCode::OK
        || !json
        || content_length.is_some_and(|length| length > BODY_LIMIT as u64)
    {
        return Err(UNAVAILABLE);
    }
    Ok(())
}

fn parse_reply(text: &str, body: &[u8]) -> Result<Vec<Span>, &'static str> {
    if body.len() > BODY_LIMIT {
        return Err(UNAVAILABLE);
    }
    let reply: Reply = serde_json::from_slice(body).map_err(|_| UNAVAILABLE)?;
    validate_spans(text, &reply.spans)?;
    Ok(reply.spans)
}

pub(super) fn validate_spans(text: &str, spans: &[Span]) -> Result<(), &'static str> {
    let mut previous_end = 0;
    for span in spans {
        if span.start < previous_end
            || span.start >= span.end
            || !text.is_char_boundary(span.start)
            || !text.is_char_boundary(span.end)
        {
            return Err(UNAVAILABLE);
        }
        previous_end = span.end;
    }
    Ok(())
}

pub(super) fn chunk_count(chars: usize) -> usize {
    if chars == 0 {
        return 0;
    }
    1 + chars
        .saturating_sub(CHUNK_CHARS)
        .div_ceil(CHUNK_CHARS - CHUNK_OVERLAP)
}

pub(super) fn plan_chunks(text: &str) -> Result<Vec<Range<usize>>, &'static str> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut start = 0;
    let mut chunks = Vec::new();
    loop {
        if chunks.len() == CHUNK_LIMIT {
            return Err(BUDGET);
        }
        let rest = &text[start..];
        let Some((end, _)) = rest.char_indices().nth(CHUNK_CHARS) else {
            chunks.push(start..text.len());
            return Ok(chunks);
        };
        chunks.push(start..start + end);
        let (step, _) = rest
            .char_indices()
            .nth(CHUNK_CHARS - CHUNK_OVERLAP)
            .ok_or(UNMASKABLE)?;
        start += step;
    }
}

pub(super) fn detect_chunked(
    detector: &dyn SiteDetector,
    site: &str,
    text: &str,
) -> Result<Vec<Span>, &'static str> {
    detect_chunks(detector, site, text, &plan_chunks(text)?)
}

pub(super) fn detect_chunks(
    detector: &dyn SiteDetector,
    site: &str,
    text: &str,
    chunks: &[Range<usize>],
) -> Result<Vec<Span>, &'static str> {
    let mut found = Vec::new();
    for chunk in chunks {
        let input = &text[chunk.clone()];
        let spans = detector.detect(site, input).map_err(|error| {
            // Keep the existing public refusal while letting request diagnostics
            // observe the allowlisted adapter response.
            if error == UPSTREAM_TIMEOUT {
                UNAVAILABLE
            } else {
                error
            }
        })?;
        validate_spans(input, &spans)?;
        found.extend(spans.into_iter().map(|mut span| {
            span.start += chunk.start;
            span.end += chunk.start;
            span
        }));
    }
    found.sort_by_key(|span| (span.start, span.end, span.kind.as_str()));
    found.dedup_by_key(|span| (span.start, span.end));
    validate_spans(text, &found).map_err(|_| UNMASKABLE)?;
    Ok(found)
}

pub(crate) fn site_for_url(origin: Option<&str>) -> String {
    let Some(origin) = origin else {
        return "(none)".into();
    };
    let Ok(url) = Url::parse(origin) else {
        return "(opaque)".into();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return "(opaque)".into();
    }
    match url.host() {
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        Some(url::Host::Domain(host)) => {
            let host = host.trim_end_matches('.');
            if host == "localhost" {
                return host.into();
            }
            psl::domain_str(host).unwrap_or("(opaque)").into()
        }
        None => "(opaque)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizer_detector_accepts_only_literal_loopback() {
        for url in ["http://127.0.0.1:8080/detect", "http://[::1]/detect"] {
            assert!(HttpDetector::from_url(url).is_ok());
        }
        for url in [
            "http://localhost/detect",
            "http://127.1/detect",
            "http://127.0.0.2/detect",
            "http://127.0.0.1@fixture.example/detect",
            "http://fixture.example/detect",
            "file:///tmp/fixture",
        ] {
            assert!(
                matches!(HttpDetector::from_url(url), Err(UNAVAILABLE)),
                "{url}"
            );
        }
    }

    #[test]
    fn sanitizer_detector_requires_exact_status_json_and_body_limit() {
        for (status, mime, length) in [
            (StatusCode::NO_CONTENT, Some("application/json"), None),
            (StatusCode::FOUND, Some("application/json"), None),
            (StatusCode::OK, None, None),
            (StatusCode::OK, Some("text/plain"), None),
            (
                StatusCode::OK,
                Some("application/json"),
                Some(BODY_LIMIT as u64 + 1),
            ),
        ] {
            assert_eq!(
                validate_envelope(status, mime, length, None),
                Err(UNAVAILABLE)
            );
        }
        assert!(validate_envelope(
            StatusCode::OK,
            Some("application/json; charset=utf-8"),
            None,
            None,
        )
        .is_ok());
        assert!(matches!(
            parse_reply("", &vec![b' '; BODY_LIMIT + 1]),
            Err(UNAVAILABLE)
        ));
    }

    #[test]
    fn sanitizer_detector_waits_for_the_adapter_response() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            thread,
        };

        for (delay, response, expected) in [
            (
                Duration::from_secs(3),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 12\r\nConnection: close\r\n\r\n{\"spans\":[]}",
                Ok(0),
            ),
            (
                Duration::from_millis(4500),
                "HTTP/1.1 504 Gateway Timeout\r\nX-Detector-Error: upstream_timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                Err(UPSTREAM_TIMEOUT),
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let detector = HttpDetector::from_url(&format!(
                "http://{}/detect",
                listener.local_addr().unwrap()
            ))
            .unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = BufReader::new(&stream);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert_ne!(request.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse::<usize>().unwrap());
                        }
                    }
                }
                request.read_exact(&mut vec![0; length.unwrap()]).unwrap();
                thread::sleep(delay);
                let _ = stream.write_all(response.as_bytes());
            });
            let actual = detector.detect("fixture.example", "synthetic fixture").map(|spans| spans.len());
            server.join().unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn sanitizer_detector_recognizes_only_the_adapter_timeout_response() {
        assert_eq!(
            validate_envelope(
                StatusCode::GATEWAY_TIMEOUT,
                None,
                Some(0),
                Some(UPSTREAM_TIMEOUT)
            ),
            Err(UPSTREAM_TIMEOUT),
        );
        for (status, error) in [
            (
                StatusCode::GATEWAY_TIMEOUT,
                Some("arbitrary fixture response"),
            ),
            (StatusCode::BAD_GATEWAY, Some(UPSTREAM_TIMEOUT)),
            (StatusCode::GATEWAY_TIMEOUT, None),
        ] {
            assert_eq!(
                validate_envelope(status, None, Some(0), error),
                Err(UNAVAILABLE)
            );
        }
    }

    #[test]
    fn sanitizer_detector_rejects_malformed_or_invalid_spans_without_partial_results() {
        let valid =
            br#"{"spans":[{"start":0,"end":2,"kind":"person"},{"start":2,"end":3,"kind":"org"}]}"#;
        assert_eq!(parse_reply("éX", valid).unwrap().len(), 2);
        for body in [
            r"broken",
            r#"{"spans":[],"extra":true}"#,
            r#"{"spans":[{"start":0,"end":0,"kind":"person"}]}"#,
            r#"{"spans":[{"start":0,"end":1,"kind":"person"}]}"#,
            r#"{"spans":[{"start":1,"end":2,"kind":"person"}]}"#,
            r#"{"spans":[{"start":0,"end":4,"kind":"person"}]}"#,
            r#"{"spans":[{"start":-1,"end":2,"kind":"person"}]}"#,
            r#"{"spans":[{"start":0,"end":2,"kind":"unknown"}]}"#,
            r#"{"spans":[{"start":0,"end":2,"kind":"person","value":"fixture"}]}"#,
            r#"{"spans":[{"start":0,"end":2,"kind":"person"},{"start":0,"end":3,"kind":"org"}]}"#,
            r#"{"spans":[{"start":2,"end":3,"kind":"person"},{"start":0,"end":2,"kind":"org"}]}"#,
        ] {
            assert!(
                matches!(parse_reply("éX", body.as_bytes()), Err(UNAVAILABLE)),
                "{body}"
            );
        }
    }

    #[test]
    fn sanitizer_detector_uses_registrable_top_level_context() {
        for (url, site) in [
            (None, "(none)"),
            (Some("about:blank"), "(opaque)"),
            (Some("file:///tmp/fixture"), "(opaque)"),
            (
                Some("https://one.two.example.co.uk/fixture"),
                "example.co.uk",
            ),
            (Some("http://LOCALHOST:9000"), "localhost"),
            (Some("http://[::1]:9000"), "::1"),
            (Some("http://127.0.0.1:9000"), "127.0.0.1"),
        ] {
            assert_eq!(site_for_url(url), site);
        }
    }
}
