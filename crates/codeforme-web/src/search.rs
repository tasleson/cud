//! Web search behind a small trait: SearXNG (self-hosted, JSON API) and Brave Search.
//!
//! The endpoint is something the user configured, so unlike a fetched page it may be on a
//! private address (a SearXNG on the LAN or on localhost is the usual case).

use crate::body::read_capped;
use crate::error::error_chain;
use async_trait::async_trait;
use reqwest::header::{ACCEPT, HeaderValue, RETRY_AFTER};
use reqwest::{StatusCode, Url};
use serde::Deserialize;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// The Brave web search endpoint.
pub const BRAVE_DEFAULT_URL: &str = "https://api.search.brave.com/res/v1/web/search";
const BRAVE_KEY_HEADER: &str = "X-Subscription-Token";
/// Snippets are cut to this many characters.
const SNIPPET_CHARS: usize = 500;
/// How much of an error response is quoted back.
const ERROR_BODY_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

#[derive(Debug, thiserror::Error)]
pub enum SearchError {
    #[error("{0}")]
    Config(String),
    #[error(
        "the {backend} credentials were refused (HTTP {status}); check the API key in the [web.search] config"
    )]
    Credentials { backend: &'static str, status: u16 },
    #[error("{backend} is rate limiting requests (HTTP 429){retry}; wait before searching again")]
    RateLimited {
        backend: &'static str,
        retry: String,
    },
    #[error("{backend} answered HTTP {status}: {body}")]
    Status {
        backend: &'static str,
        status: u16,
        body: String,
    },
    #[error("{backend} redirected the request to {to}; set `url` in [web.search] to that address")]
    Redirected { backend: &'static str, to: String },
    #[error("{backend} could not be reached: {reason}")]
    Network {
        backend: &'static str,
        reason: String,
    },
    #[error("{backend} sent an answer that is not the expected JSON: {reason}")]
    BadResponse {
        backend: &'static str,
        reason: String,
    },
}

#[async_trait]
pub trait SearchBackend: Send + Sync {
    fn name(&self) -> &'static str;
    /// At most `count` results for `query`, best first.
    async fn search(&self, query: &str, count: usize) -> Result<Vec<SearchHit>, SearchError>;
}

/// Where an API key comes from. Its `Debug` output never shows the key.
#[derive(Clone, PartialEq, Eq)]
pub enum KeySource {
    /// Read from this environment variable when a search is made.
    Env(String),
    /// Written in the config file.
    Literal(String),
}

impl fmt::Debug for KeySource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KeySource::Env(name) => write!(f, "KeySource::Env({name})"),
            KeySource::Literal(_) => f.write_str("KeySource::Literal(<redacted>)"),
        }
    }
}

impl KeySource {
    fn resolve(&self) -> Result<String, SearchError> {
        let key = match self {
            KeySource::Literal(key) => key.clone(),
            KeySource::Env(name) => std::env::var(name).map_err(|_| {
                SearchError::Config(format!(
                    "the Brave Search API key is not available: set the environment variable {name}"
                ))
            })?,
        };
        if key.trim().is_empty() {
            return Err(SearchError::Config(
                "the Brave Search API key is empty".into(),
            ));
        }
        Ok(key.trim().to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendConfig {
    SearxNg { url: String },
    Brave { url: Option<String>, key: KeySource },
}

/// A search endpoint: an http or https URL.
fn endpoint(raw: &str) -> Result<Url, SearchError> {
    let url = Url::parse(raw)
        .map_err(|e| SearchError::Config(format!("search `url` `{raw}` is not valid: {e}")))?;
    if matches!(url.scheme(), "http" | "https") && url.host().is_some() {
        Ok(url)
    } else {
        Err(SearchError::Config(format!(
            "search `url` `{raw}` must be an http or https URL"
        )))
    }
}

fn is_loopback(host: url::Host<&str>) -> bool {
    match host {
        // one trailing dot is the same name; `localhost..` is not
        url::Host::Domain(name) => name
            .strip_suffix('.')
            .unwrap_or(name)
            .eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => {
            ip.is_loopback() || ip.to_ipv4_mapped().is_some_and(|v| v.is_loopback())
        }
    }
}

/// The Brave endpoint. The API key travels with every request, so plain http is accepted
/// only to the local machine (a test server or a local proxy).
fn brave_endpoint(raw: Option<&str>) -> Result<Url, SearchError> {
    let raw = raw.unwrap_or(BRAVE_DEFAULT_URL);
    let url = endpoint(raw)?;
    if url.scheme() == "http" && !url.host().is_some_and(is_loopback) {
        return Err(SearchError::Config(format!(
            "search `url` `{raw}` is plain http, which would send the Brave API key in clear text; use https"
        )));
    }
    Ok(url)
}

/// The URL a SearXNG instance at `raw` is searched at.
fn searxng_url(raw: &str) -> Result<Url, SearchError> {
    let mut base = endpoint(raw)?;
    if !base.path().ends_with('/') {
        let path = format!("{}/", base.path());
        base.set_path(&path);
    }
    base.join("search")
        .map_err(|e| SearchError::Config(format!("search `url` `{raw}` is not valid: {e}")))
}

impl BackendConfig {
    /// Check the settings (the URL, and for Brave the transport) without building a client,
    /// so a bad config is refused when it is loaded.
    pub fn validate(&self) -> Result<(), SearchError> {
        match self {
            BackendConfig::SearxNg { url } => searxng_url(url).map(drop),
            BackendConfig::Brave { url, key } => {
                brave_endpoint(url.as_deref())?;
                // a key written in the config is checked now; one from the environment can
                // only be checked when it is read
                match key {
                    KeySource::Literal(key) => key_header(key.trim()).map(drop),
                    KeySource::Env(_) => Ok(()),
                }
            }
        }
    }
}

/// The key as a request header, marked sensitive so it is kept out of debug output.
fn key_header(key: &str) -> Result<HeaderValue, SearchError> {
    let mut value = HeaderValue::from_str(key).map_err(|_| {
        SearchError::Config(
            "the Brave Search API key has characters not allowed in a header".into(),
        )
    })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Whether requests to `url` may go through the system's proxy settings. Not when the
/// endpoint is on this machine: reqwest does not bypass proxies for loopback by itself, so
/// the request, with its API key, would go to the proxy in clear instead.
fn uses_system_proxy(url: &Url) -> bool {
    !url.host().is_some_and(is_loopback)
}

/// Build the backend `config` describes, with the limits every request gets.
pub fn build_backend(
    config: &BackendConfig,
    timeout: Duration,
    max_body_bytes: usize,
) -> Result<Arc<dyn SearchBackend>, SearchError> {
    // No redirects: a key or query must not follow one to another host. System proxies are
    // honoured, unlike for page fetches: the endpoint is one the user chose (often on the
    // LAN, where a proxy setting may be needed to reach it), not something a page names.
    // Except for an endpoint on this machine, which is never sent through a proxy.
    let endpoint_url = match config {
        BackendConfig::SearxNg { url } => searxng_url(url)?,
        BackendConfig::Brave { url, .. } => brave_endpoint(url.as_deref())?,
    };
    let mut builder = reqwest::Client::builder()
        .user_agent(crate::config::user_agent())
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout);
    if !uses_system_proxy(&endpoint_url) {
        builder = builder.no_proxy();
    }
    let http = builder.build().map_err(|e| {
        SearchError::Config(format!(
            "cannot set up the HTTP client: {}",
            error_chain(&e)
        ))
    })?;
    Ok(match config {
        BackendConfig::SearxNg { .. } => {
            let url = endpoint_url;
            Arc::new(SearxNg {
                http,
                url,
                max_body_bytes,
            })
        }
        BackendConfig::Brave { key, .. } => Arc::new(Brave {
            http,
            url: endpoint_url,
            key: key.clone(),
            max_body_bytes,
        }),
    })
}

/// Send `request`, check its status and parse the JSON answer.
async fn get_json<T: for<'de> Deserialize<'de>>(
    backend: &'static str,
    request: reqwest::RequestBuilder,
    max_body_bytes: usize,
) -> Result<T, SearchError> {
    let network = |e: &reqwest::Error| SearchError::Network {
        backend,
        reason: error_chain(e),
    };
    let response = request.send().await.map_err(|e| network(&e))?;
    let status = response.status();
    if status.is_redirection() {
        let to = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("another address")
            .to_string();
        return Err(SearchError::Redirected { backend, to });
    }
    let retry = response
        .headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .map(|s| format!(" (retry after {s})"))
        .unwrap_or_default();
    let (body, truncated) = read_capped(response, max_body_bytes)
        .await
        .map_err(|reason| SearchError::Network { backend, reason })?;
    match status {
        s if s.is_success() => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::PAYMENT_REQUIRED => {
            return Err(SearchError::Credentials {
                backend,
                status: status.as_u16(),
            });
        }
        StatusCode::TOO_MANY_REQUESTS => return Err(SearchError::RateLimited { backend, retry }),
        s => {
            return Err(SearchError::Status {
                backend,
                status: s.as_u16(),
                body: compact(&String::from_utf8_lossy(&body)),
            });
        }
    }
    if truncated {
        return Err(SearchError::BadResponse {
            backend,
            reason: format!("the answer is longer than {max_body_bytes} bytes"),
        });
    }
    serde_json::from_slice(&body).map_err(|e| SearchError::BadResponse {
        backend,
        reason: e.to_string(),
    })
}

fn compact(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    codeforme_core::clip(&text, ERROR_BODY_CHARS)
}

/// `text` without HTML tags and with the common entities decoded (Brave marks matches
/// with `<strong>`).
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            c if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .replace("&amp;", "&");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A result worth showing: a web address with something to say about it.
fn hit(title: Option<String>, url: Option<String>, snippet: Option<String>) -> Option<SearchHit> {
    let url = url?;
    let parsed = Url::parse(url.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))?;
    let title = plain(&title.unwrap_or_default());
    Some(SearchHit {
        title: if title.is_empty() {
            parsed.to_string()
        } else {
            title
        },
        url: parsed.to_string(),
        snippet: codeforme_core::clip(&plain(&snippet.unwrap_or_default()), SNIPPET_CHARS),
    })
}

struct SearxNg {
    http: reqwest::Client,
    url: Url,
    max_body_bytes: usize,
}

#[derive(Deserialize)]
struct SearxAnswer {
    #[serde(default)]
    results: Vec<SearxResult>,
}

#[derive(Deserialize)]
struct SearxResult {
    title: Option<String>,
    url: Option<String>,
    content: Option<String>,
}

#[async_trait]
impl SearchBackend for SearxNg {
    fn name(&self) -> &'static str {
        "SearXNG"
    }

    async fn search(&self, query: &str, count: usize) -> Result<Vec<SearchHit>, SearchError> {
        let mut url = self.url.clone();
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "json");
        let request = self.http.get(url).header(ACCEPT, "application/json");
        let answer: SearxAnswer = get_json(self.name(), request, self.max_body_bytes)
            .await
            .map_err(|e| match e {
                // an instance with the JSON format off answers 403
                SearchError::Credentials { status: status @ 403, .. } => SearchError::Status {
                    backend: self.name(),
                    status,
                    body: "access refused; the instance may have the json format disabled (add `json` to `search.formats` in its settings.yml)".into(),
                },
                other => other,
            })?;
        Ok(answer
            .results
            .into_iter()
            .filter_map(|r| hit(r.title, r.url, r.content))
            .take(count)
            .collect())
    }
}

struct Brave {
    http: reqwest::Client,
    url: Url,
    key: KeySource,
    max_body_bytes: usize,
}

#[derive(Deserialize)]
struct BraveAnswer {
    web: Option<BraveWeb>,
}

#[derive(Deserialize)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveResult>,
}

#[derive(Deserialize)]
struct BraveResult {
    title: Option<String>,
    url: Option<String>,
    description: Option<String>,
}

#[async_trait]
impl SearchBackend for Brave {
    fn name(&self) -> &'static str {
        "Brave Search"
    }

    async fn search(&self, query: &str, count: usize) -> Result<Vec<SearchHit>, SearchError> {
        let key = self.key.resolve()?;
        let mut url = self.url.clone();
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("count", &count.to_string());
        let request = self
            .http
            .get(url)
            .header(ACCEPT, "application/json")
            .header(BRAVE_KEY_HEADER, key_header(&key)?);
        let answer: BraveAnswer = get_json(self.name(), request, self.max_body_bytes).await?;
        Ok(answer
            .web
            .map(|w| w.results)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|r| hit(r.title, r.url, r.description))
            .take(count)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_http_brave_endpoints_must_be_local() {
        let cases = [
            (None, true),
            (Some("https://search.example/res"), true),
            (Some("http://127.0.0.1:8080/res"), true),
            (Some("http://localhost:8080/res"), true),
            (Some("http://LOCALHOST./res"), true),
            (Some("http://[::1]:8080/res"), true),
            (Some("http://[::ffff:127.0.0.1]:8080/res"), true),
            (Some("http://[::ffff:192.168.1.5]/res"), false),
            (Some("http://localhost../res"), false),
            (Some("http://search.example/res"), false),
            (Some("http://192.168.1.5/res"), false),
            (Some("http://localhost.example/res"), false),
            (Some("ftp://search.example/res"), false),
        ];
        for (url, ok) in cases {
            let got = brave_endpoint(url);
            assert_eq!(got.is_ok(), ok, "{url:?}: {got:?}");
            if let (false, Err(e)) = (ok, &got)
                && url.is_some_and(|u| u.starts_with("http:"))
            {
                assert!(e.to_string().contains("clear text"), "{e}");
            }
        }
        let config = BackendConfig::Brave {
            url: Some("http://search.example/res".into()),
            key: KeySource::Literal("k".into()),
        };
        assert!(build_backend(&config, Duration::from_secs(1), 1024).is_err());
    }

    #[test]
    fn loopback_endpoints_skip_the_proxy() {
        let cases = [
            ("http://127.0.0.1:8080/res", false),
            ("http://localhost/res", false),
            ("http://[::1]:8080/res", false),
            ("http://[::ffff:127.0.0.1]:8080/res", false),
            ("http://localhost../res", true),
            ("https://api.search.brave.com/res", true),
            ("http://192.168.1.5/res", true),
        ];
        for (url, proxied) in cases {
            assert_eq!(
                uses_system_proxy(&Url::parse(url).unwrap()),
                proxied,
                "{url}"
            );
        }
    }

    #[test]
    fn a_literal_key_that_cannot_be_a_header_is_refused_at_load() {
        let brave = |key: KeySource| BackendConfig::Brave { url: None, key };
        let bad = brave(KeySource::Literal("sec\nret-key".into()));
        let err = bad.validate().unwrap_err().to_string();
        assert!(err.contains("header"), "{err}");
        assert!(!err.contains("ret-key"), "the key is not echoed: {err}");
        assert!(
            brave(KeySource::Literal(" fine-key\n".into()))
                .validate()
                .is_ok()
        );
        assert!(brave(KeySource::Env("BRAVE_KEY".into())).validate().is_ok());
    }

    #[test]
    fn the_key_header_is_sensitive() {
        assert!(key_header("secret").unwrap().is_sensitive());
        assert!(key_header("bad\nkey").is_err());
    }
}
