//! The page fetcher: address rules, robots.txt, redirects, limits, extraction, cache.

use crate::addr::AddressPolicy;
use crate::body::read_capped;
use crate::cache::{DiskCache, Entry};
use crate::config::{USER_AGENT_TOKEN, WebConfig, default_cache_dir, user_agent};
use crate::content::{self, Kind};
use crate::error::{WebError, error_chain};
use crate::extract::{Method, convert};
use crate::pace::{Pacer, backoff_for};
use crate::resolver::GuardedResolver;
use crate::robots::{ROBOTS_MAX_BYTES, RobotsCache, Rules};
use reqwest::header::{ACCEPT, CONTENT_TYPE, LOCATION};
use reqwest::{Response, Url};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

const ACCEPT_VALUE: &str = "text/html, application/xhtml+xml, text/plain, text/markdown, application/json;q=0.9, */*;q=0.1";
/// `Content-Type` shown when the server sent none.
const UNKNOWN_TYPE: &str = "unknown type";
const MODE_ARTICLE: &str = "article";
const MODE_FULL_PAGE: &str = "full";
const ROBOTS_PATH: &str = "/robots.txt";

/// What to fetch and how.
pub struct FetchRequest<'a> {
    pub url: &'a str,
    /// Convert the whole page instead of looking for its main article.
    pub full_page: bool,
    /// Whether a `deny` rule names this host. Asked for the first URL, for every host a
    /// redirect leads to, and for the final host of a cached answer (a cached page is
    /// served only if the host it ended at is still allowed), so neither a redirect nor
    /// the cache can reach what the rules forbid.
    pub host_denied: &'a (dyn Fn(&str) -> bool + Send + Sync),
    pub cancel: &'a CancellationToken,
}

/// A fetched page, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// The URL after redirects.
    pub final_url: String,
    pub title: Option<String>,
    pub content_type: String,
    /// `None` for text that was returned as it came.
    pub method: Option<Method>,
    pub text: String,
    /// The body was longer than the size limit and `text` is made from its beginning.
    pub body_truncated: bool,
    /// How old the answer is when it came from the cache.
    pub cached_age: Option<Duration>,
}

pub struct WebClient {
    http: reqwest::Client,
    policy: Arc<AddressPolicy>,
    config: WebConfig,
    cache: Option<DiskCache>,
    robots: RobotsCache,
    pacer: Pacer,
}

/// The key a host is known by in permission rules and the address allowlist: lower case,
/// without a trailing dot. IPv6 literals keep their brackets.
pub fn host_key(url: &Url) -> Option<String> {
    url.host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

impl WebClient {
    pub fn new(config: WebConfig) -> Result<WebClient, WebError> {
        let policy = Arc::new(AddressPolicy::new(&config.allow).map_err(|e| {
            WebError::Setup(format!("invalid `allow` list in the [web] config: {e}"))
        })?);
        // No redirects (they are followed by hand so each hop is checked) and no proxy: a
        // proxy would do the name lookup itself and see past the address rules.
        let http = reqwest::Client::builder()
            .user_agent(user_agent())
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(config.connect_timeout)
            .dns_resolver(GuardedResolver::new(policy.clone()))
            .build()
            .map_err(|e| {
                WebError::Setup(format!(
                    "cannot set up the HTTP client: {}",
                    error_chain(&e)
                ))
            })?;
        let cache = config
            .cache
            .enabled
            .then(|| {
                config
                    .cache
                    .dir
                    .clone()
                    .or_else(default_cache_dir)
                    .map(|dir| DiskCache::new(dir, config.cache.ttl, config.cache.max_bytes))
            })
            .flatten();
        let pacer = Pacer::new(config.host_interval);
        Ok(WebClient {
            http,
            policy,
            config,
            cache,
            robots: RobotsCache::default(),
            pacer,
        })
    }

    pub fn config(&self) -> &WebConfig {
        &self.config
    }

    /// Fetch `request.url` and return it as text, within the configured time limit.
    pub async fn fetch(&self, request: FetchRequest<'_>) -> Result<Page, WebError> {
        let mut url = Url::parse(request.url.trim())
            .map_err(|e| WebError::InvalidUrl(request.url.to_string(), e.to_string()))?;
        url.set_fragment(None);
        self.vet(&url, &request)?;
        let mode = if request.full_page {
            MODE_FULL_PAGE
        } else {
            MODE_ARTICLE
        };
        if let Some((entry, age)) = self.cache_get(url.as_str(), mode).await
            && self.cached_target_allowed(&entry.final_url, &request)
        {
            return Ok(Page {
                final_url: entry.final_url,
                title: entry.title,
                content_type: entry.content_type,
                method: entry.method,
                text: entry.text,
                body_truncated: entry.body_truncated,
                cached_age: Some(age),
            });
        }
        let work = self.fetch_uncached(url, mode, &request);
        let page = tokio::select! {
            () = request.cancel.cancelled() => return Err(WebError::Cancelled),
            done = tokio::time::timeout(self.config.timeout, work) => {
                done.map_err(|_| WebError::Timeout(self.config.timeout.as_secs()))??
            }
        };
        Ok(page)
    }

    /// Whether a cached answer may still be served: the page it ended at (after redirects)
    /// must pass the checks a fresh hop would, so a `deny` rule added since it was cached
    /// also covers a host the request was redirected to. Needs no DNS. When it fails the
    /// entry is treated as a miss and the normal fetch path refuses with the proper error.
    fn cached_target_allowed(&self, final_url: &str, request: &FetchRequest<'_>) -> bool {
        Url::parse(final_url).is_ok_and(|url| self.vet(&url, request).is_ok())
    }

    /// Scheme, credentials in the URL, `deny` rules and, for a URL with an IP address in it (which no resolver sees),
    /// the address rules.
    fn vet(&self, url: &Url, request: &FetchRequest<'_>) -> Result<(), WebError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(WebError::Scheme(url.scheme().to_string()));
        }
        let host = host_key(url)
            .ok_or_else(|| WebError::InvalidUrl(url.to_string(), "it has no host".into()))?;
        // refused before anything is cached, logged or shown back, since the credentials
        // would be written to disk and echoed to the model
        if !url.username().is_empty() || url.password().is_some() {
            return Err(WebError::UserInfo(host));
        }
        if (request.host_denied)(&host) {
            return Err(WebError::HostDenied(host));
        }
        match url.host() {
            Some(url::Host::Ipv4(ip)) => self.policy.check(&host, ip.into())?,
            Some(url::Host::Ipv6(ip)) => self.policy.check(&host, ip.into())?,
            _ => {}
        }
        Ok(())
    }

    /// GET `url`, following redirects by hand: every hop is vetted and, for a page, checked
    /// against robots.txt before anything is sent to it. Returns the last URL and its response.
    async fn follow(
        &self,
        mut url: Url,
        request: &FetchRequest<'_>,
        robots: bool,
    ) -> Result<(Url, Response), WebError> {
        let max = self.config.max_redirects;
        for hop in 0..=max {
            self.vet(&url, request)?;
            if robots {
                self.check_robots(&url, request).await?;
            }
            let host = host_key(&url).unwrap_or_default();
            self.pacer.wait(&host).await?;
            let response = self
                .http
                .get(url.clone())
                .header(ACCEPT, ACCEPT_VALUE)
                .send()
                .await
                .map_err(|e| WebError::from_transport(url.as_str(), &e))?;
            if let Some(wait) =
                backoff_for(response.status(), response.headers(), SystemTime::now())
            {
                return Err(self.pacer.back_off(&host, wait));
            }
            let location = response
                .status()
                .is_redirection()
                .then(|| response.headers().get(LOCATION))
                .flatten();
            let Some(location) = location else {
                return Ok((url, response));
            };
            if hop == max {
                return Err(WebError::TooManyRedirects(max));
            }
            let next = location
                .to_str()
                .ok()
                .and_then(|l| url.join(l).ok())
                .ok_or_else(|| WebError::BadRedirect(url.to_string()))?;
            url = next;
            url.set_fragment(None);
        }
        Err(WebError::TooManyRedirects(max))
    }

    async fn check_robots(&self, url: &Url, request: &FetchRequest<'_>) -> Result<(), WebError> {
        let origin = url.origin().ascii_serialization();
        let rules = match self.robots.get(&origin) {
            Some(rules) => rules,
            None => {
                // boxed: reading robots.txt follows redirects, which is this function's caller
                let rules = Box::pin(self.read_robots(&origin, request)).await?;
                self.robots.insert(&origin, rules)
            }
        };
        let allowed = match &*rules {
            Rules::AllowAll => true,
            Rules::Listed(robot) => robot.allowed(url.as_str()),
            Rules::DenyAll(reason) => {
                return Err(WebError::RobotsUnavailable {
                    origin,
                    reason: reason.clone(),
                });
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(WebError::RobotsDisallow {
                origin,
                url: url.to_string(),
            })
        }
    }

    /// The rules of `origin`. An address the rules refuse is an error of the fetch itself
    /// (it is the page's own host); any other trouble reading robots.txt closes the site.
    async fn read_robots(
        &self,
        origin: &str,
        request: &FetchRequest<'_>,
    ) -> Result<Rules, WebError> {
        let Ok(url) = Url::parse(&format!("{origin}{ROBOTS_PATH}")) else {
            return Ok(Rules::AllowAll);
        };
        let response = match self.follow(url, request, false).await {
            Ok((_, response)) => response,
            Err(e @ (WebError::Blocked(_) | WebError::HostDenied(_))) => return Err(e),
            Err(e) => return Ok(Rules::DenyAll(e.to_string())),
        };
        let status = response.status();
        if status.is_client_error() {
            return Ok(Rules::AllowAll);
        }
        if !status.is_success() {
            return Ok(Rules::DenyAll(format!("HTTP {}", status.as_u16())));
        }
        Ok(match read_capped(response, ROBOTS_MAX_BYTES).await {
            Ok((body, _)) => Rules::parse(USER_AGENT_TOKEN, &body),
            Err(e) => Rules::DenyAll(e),
        })
    }

    async fn fetch_uncached(
        &self,
        url: Url,
        mode: &str,
        request: &FetchRequest<'_>,
    ) -> Result<Page, WebError> {
        let requested = url.to_string();
        let (final_url, response) = self.follow(url, request, true).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(WebError::Status {
                url: final_url.to_string(),
                status: status.as_u16(),
            });
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let shown_type = content_type.clone().unwrap_or_else(|| UNKNOWN_TYPE.into());
        let binary = || WebError::Binary {
            url: final_url.to_string(),
            content_type: shown_type.clone(),
        };
        let (mut kind, charset) = content::classify(content_type.as_deref());
        if kind == Kind::Binary {
            return Err(binary());
        }
        let (body, body_truncated) = read_capped(response, self.config.max_body_bytes)
            .await
            .map_err(|reason| WebError::Network {
                url: final_url.to_string(),
                reason,
            })?;
        if kind == Kind::Unknown {
            kind = if content::looks_binary(&body) {
                return Err(binary());
            } else if content::looks_like_html(&body) {
                Kind::Html
            } else {
                Kind::Text
            };
        }
        let is_html = kind == Kind::Html;
        let text = content::decode(&body, charset.as_deref(), is_html);
        let full_page = mode == MODE_FULL_PAGE;
        let (title, method, text) = if is_html {
            let extracted = convert(text, final_url.clone(), full_page)
                .await
                .map_err(WebError::Setup)?;
            (extracted.title, Some(extracted.method), extracted.markdown)
        } else {
            (None, None, text)
        };
        let page = Page {
            final_url: final_url.to_string(),
            title,
            content_type: shown_type,
            method,
            text,
            body_truncated,
            cached_age: None,
        };
        self.store(&requested, mode, &page).await;
        Ok(page)
    }

    /// The cached answer for `url`, read on a blocking thread.
    async fn cache_get(&self, url: &str, mode: &str) -> Option<(Entry, Duration)> {
        let cache = self.cache.clone()?;
        let (url, mode) = (url.to_string(), mode.to_string());
        tokio::task::spawn_blocking(move || cache.get(&url, &mode))
            .await
            .ok()
            .flatten()
    }

    async fn store(&self, url: &str, mode: &str, page: &Page) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        let entry = Entry {
            url: url.to_string(),
            mode: mode.to_string(),
            final_url: page.final_url.clone(),
            title: page.title.clone(),
            content_type: page.content_type.clone(),
            method: page.method,
            text: page.text.clone(),
            body_truncated: page.body_truncated,
            fetched_at: now_secs(),
        };
        match tokio::task::spawn_blocking(move || cache.put(&entry)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!("web cache write failed: {e}"),
            Err(e) => tracing::warn!("web cache write failed: {e}"),
        }
    }
}
