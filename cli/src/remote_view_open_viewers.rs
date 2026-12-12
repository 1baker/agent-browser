//! Opens the existing public Remote View routes in an explicit loopback CDP instance.

use std::{collections::BTreeSet, time::Duration};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use url::Url;

use crate::{
    native::{remote_view::readiness_state, service_model::RoutePoolEntry},
    remote_view_doctor::read_persisted_service_state,
};

#[derive(Deserialize)]
struct CdpTab {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    url: String,
}

#[derive(Serialize)]
struct Viewer<'a> {
    route_id: &'a str,
    tab_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    needs_human_signin: Option<&'static str>,
}

/// Print the viewer verdict without route URLs or browser-provided text.
pub(crate) fn run(cdp: Option<&str>) -> Result<(), &'static str> {
    let endpoint = cdp
        .and_then(|value| Url::parse(value).ok())
        .filter(|url| {
            url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1")
                && url.port().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .ok_or("open-viewers requires --cdp http://127.0.0.1:<port>")?;
    let routes = ready_routes()?;
    // This runtime setting identifies the trusted HTTPS sign-in redirect host.
    let authelia_host = std::env::var("AGENT_BROWSER_AUTHELIA_HOST")
        .map_err(|_| "open-viewers requires AGENT_BROWSER_AUTHELIA_HOST")?;
    let authelia_host = authelia_host.trim();
    if authelia_host.is_empty() {
        return Err("open-viewers requires AGENT_BROWSER_AUTHELIA_HOST");
    }
    let authelia_host = match url::Host::parse(authelia_host) {
        Ok(url::Host::Domain(domain))
            if domain.eq_ignore_ascii_case(authelia_host)
                && domain.split('.').all(|label| safe_identifier(label, "")) =>
        {
            domain
        }
        _ => return Err("AGENT_BROWSER_AUTHELIA_HOST must be a hostname"),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "could not initialize the CDP client")?;
    let viewers = runtime.block_on(open_viewers(
        endpoint.as_str().trim_end_matches('/'),
        &routes,
        &authelia_host,
    ))?;
    println!("{}", serde_json::json!({ "viewers": viewers }));
    Ok(())
}

fn ready_routes() -> Result<Vec<(String, Url)>, &'static str> {
    let entries: Vec<RoutePoolEntry> = match std::env::var("AGENT_BROWSER_RDP_ROUTE_POOL_JSON") {
        Ok(raw) => serde_json::from_str(&raw).map_err(|_| "invalid Remote View route inventory")?,
        Err(std::env::VarError::NotPresent) => read_persisted_service_state()
            .map_err(|_| "could not load Remote View route inventory")?
            .route_pool
            .into_values()
            .collect(),
        Err(_) => return Err("invalid Remote View route inventory"),
    };

    let mut urls = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut routes = Vec::new();
    for entry in entries {
        let ready = entry.readiness.as_ref().and_then(readiness_state);
        if ready.as_deref().unwrap_or(&entry.state) != "ready" {
            continue;
        }
        let Some(raw_url) = entry
            .route_descriptor
            .as_ref()
            .and_then(|descriptor| descriptor.get("publicOperatorUrl"))
            .and_then(serde_json::Value::as_str)
        else {
            continue;
        };
        let url = Url::parse(raw_url)
            .ok()
            .filter(|url| {
                url.scheme() == "https"
                    && matches!(url.host(), Some(url::Host::Domain(host)) if host.contains('.') && !host.ends_with(".localhost"))
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.path() == "/guacamole/"
                    && url.fragment().and_then(|value| value.strip_prefix("/client/"))
                        .is_some_and(|id| safe_identifier(id, "+/="))
            })
            .ok_or("invalid Remote View public operator URL")?;
        if !safe_identifier(&entry.route_id, ":")
            || !ids.insert(entry.route_id.clone())
            || !urls.insert(url.to_string())
        {
            return Err("invalid or duplicate Remote View route identity");
        }
        routes.push((entry.route_id, url));
    }
    if routes.is_empty() {
        return Err("no ready Remote View routes have a public operator URL");
    }
    Ok(routes)
}

fn safe_identifier(value: &str, extra: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_.".contains(ch) || extra.contains(ch))
}

impl CdpTab {
    fn is_authelia(url: &Url, authelia_host: &str) -> bool {
        url.scheme() == "https" && url.host_str() == Some(authelia_host)
    }

    fn matches(&self, route: &Url, authelia_host: &str) -> bool {
        if self.kind != "page" {
            return false;
        }
        let Ok(url) = Url::parse(&self.url) else {
            return false;
        };
        if &url == route {
            return true;
        }

        // Authelia's return URL identifies the route when a viewer is at sign-in.
        // HTTP redirects can inherit the original fragment on the outer URL.
        Self::is_authelia(&url, authelia_host)
            && url.query_pairs().any(|(name, value)| {
                if name != "rd" {
                    return false;
                }
                let Ok(mut destination) = Url::parse(&value) else {
                    return false;
                };
                if destination.fragment().is_none() {
                    destination.set_fragment(url.fragment());
                }
                &destination == route
            })
    }

    fn needs_human_signin(&self, authelia_host: &str) -> Option<&'static str> {
        Url::parse(&self.url)
            .ok()
            .filter(|url| Self::is_authelia(url, authelia_host))
            .map(|_| "authelia")
    }
}

async fn open_viewers<'a>(
    endpoint: &str,
    routes: &'a [(String, Url)],
    authelia_host: &str,
) -> Result<Vec<Viewer<'a>>, &'static str> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|_| "could not initialize the CDP client")?;
    let list_url = format!("{endpoint}/json/list");
    let tabs: Vec<CdpTab> = cdp_json(client.get(&list_url)).await?;

    let mut viewers = Vec::new();
    for (route_id, url) in routes {
        let mut existing = tabs.iter().filter(|tab| tab.matches(url, authelia_host));
        let tab_id = if let Some(tab) = existing.next() {
            if existing.next().is_some() || !safe_identifier(&tab.id, "") {
                return Err("ambiguous or invalid existing viewer tab");
            }
            let activate = format!("{endpoint}/json/activate/{}", tab.id);
            cdp_response(client.get(activate)).await?;
            tab.id.clone()
        } else {
            let encoded: String =
                url::form_urlencoded::byte_serialize(url.as_str().as_bytes()).collect();
            let tab: CdpTab =
                cdp_json(client.put(format!("{endpoint}/json/new?{encoded}"))).await?;
            if !safe_identifier(&tab.id, "") {
                return Err("invalid viewer tab identity");
            }
            tab.id
        };
        viewers.push(Viewer {
            route_id,
            tab_id,
            needs_human_signin: None,
        });
    }

    // A newly created tab can report its requested address before the redirect commits.
    // Sample the exact tab IDs during a bounded navigation observation window.
    for observation in 0..=10 {
        if observation > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let tabs: Vec<CdpTab> = cdp_json(client.get(&list_url)).await?;
        for viewer in &mut viewers {
            let tab = tabs
                .iter()
                .find(|tab| tab.id == viewer.tab_id && tab.kind == "page");
            viewer.needs_human_signin = tab.and_then(|tab| tab.needs_human_signin(authelia_host));
        }
        if viewers
            .iter()
            .all(|viewer| viewer.needs_human_signin.is_some())
        {
            break;
        }
    }
    Ok(viewers)
}

async fn cdp_response(request: reqwest::RequestBuilder) -> Result<reqwest::Response, &'static str> {
    let response = request
        .send()
        .await
        .map_err(|_| "could not reach loopback CDP")?;
    if !response.status().is_success() {
        return Err("loopback CDP rejected the viewer operation");
    }
    Ok(response)
}

async fn cdp_json<T: DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> Result<T, &'static str> {
    cdp_response(request)
        .await?
        .json()
        .await
        .map_err(|_| "invalid viewer response from loopback CDP")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authelia_redirect_requires_https_and_the_exact_configured_host() {
        for (url, expected) in [
            ("https://example.org/", true),
            ("https://sub.example.org/", false),
            ("https://example.org.example.internal/", false),
            ("http://example.org/", false),
        ] {
            assert_eq!(
                CdpTab::is_authelia(&Url::parse(url).unwrap(), "example.org"),
                expected,
                "{url}"
            );
        }
    }
}
