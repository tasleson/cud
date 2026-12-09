//! The `[web]` and `[web.search]` tables of the config file.

use anyhow::{Result, bail};
use codeforme_tools::{BackendConfig, CacheConfig, KeySource, WebConfig, WebSettings};
use serde::Deserialize;
use std::time::Duration;

/// The variable Brave's key is read from unless the config names another.
pub const DEFAULT_BRAVE_KEY_ENV: &str = "BRAVE_API_KEY";
const BYTES_PER_KIB: usize = 1024;
const BYTES_PER_MIB: u64 = 1024 * 1024;
/// The longest `host_interval_ms` accepted (one hour); more would only overflow the clock.
const MAX_HOST_INTERVAL_MS: u64 = 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchBackendKind {
    Searxng,
    Brave,
}

/// `[web.search]`: which search service `web_search` uses. Without it the tool is not offered.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchSection {
    pub backend: SearchBackendKind,
    /// SearXNG: the instance's base URL (required). Brave: the endpoint, only to point at a
    /// proxy or a test server.
    pub url: Option<String>,
    /// Brave: the environment variable holding the key (default `BRAVE_API_KEY`).
    pub api_key_env: Option<String>,
    /// Brave: the key itself. Prefer `api_key_env`; a key in this file is as private as the file.
    pub api_key: Option<String>,
}

/// `[web]`: limits, the address allowlist and the page cache of `web_fetch`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebSection {
    /// Time allowed for a whole fetch or search, redirects and robots.txt included.
    pub timeout_secs: Option<u64>,
    /// Largest response body read, in KiB.
    pub max_body_kib: Option<usize>,
    pub max_redirects: Option<usize>,
    /// Least time between two requests to one host, in milliseconds (default 1000; 0 turns
    /// the spacing off). A host that answers HTTP 429 is left alone however this is set.
    pub host_interval_ms: Option<u64>,
    /// Hosts (`localhost`, `*.corp.example`), addresses and CIDR networks that may be fetched
    /// although they are private, loopback or link-local.
    #[serde(default)]
    pub allow: Vec<String>,
    /// Keep fetched pages on disk (default true).
    pub cache: Option<bool>,
    pub cache_ttl_secs: Option<u64>,
    /// The cache is pruned to this size, in MiB.
    pub cache_max_mib: Option<u64>,
    pub search: Option<SearchSection>,
}

fn at_least_one<T: Default + PartialEq>(name: &str, v: Option<T>) -> Result<Option<T>> {
    if v.as_ref().is_some_and(|v| *v == T::default()) {
        bail!("[web] {name} must be at least 1");
    }
    Ok(v)
}

fn host_interval(ms: Option<u64>) -> Result<Option<Duration>> {
    if ms.is_some_and(|ms| ms > MAX_HOST_INTERVAL_MS) {
        bail!("[web] host_interval_ms must be at most {MAX_HOST_INTERVAL_MS}");
    }
    Ok(ms.map(Duration::from_millis))
}

impl SearchSection {
    fn backend_config(&self) -> Result<BackendConfig> {
        let misplaced = |what: &str| {
            bail!(
                "[web.search] {what} does not apply to {:?}",
                format!("{:?}", self.backend).to_lowercase()
            )
        };
        match self.backend {
            SearchBackendKind::Searxng => {
                if self.api_key.is_some() || self.api_key_env.is_some() {
                    return misplaced("api_key and api_key_env");
                }
                match &self.url {
                    Some(url) => Ok(BackendConfig::SearxNg { url: url.clone() }),
                    None => bail!(
                        "[web.search] backend \"searxng\" needs `url`, the base address of your instance (for example \"http://localhost:8080\")"
                    ),
                }
            }
            SearchBackendKind::Brave => {
                let key = match (&self.api_key, &self.api_key_env) {
                    (Some(_), Some(_)) => {
                        bail!("[web.search] set either api_key or api_key_env, not both")
                    }
                    (Some(key), None) => KeySource::Literal(key.clone()),
                    (None, env) => KeySource::Env(
                        env.clone()
                            .unwrap_or_else(|| DEFAULT_BRAVE_KEY_ENV.to_string()),
                    ),
                };
                Ok(BackendConfig::Brave {
                    url: self.url.clone(),
                    key,
                })
            }
        }
    }
}

impl WebSection {
    /// The environment variable of the search key, so that child processes do not inherit it.
    pub fn secret_env_name(&self) -> Option<String> {
        let search = self.search.as_ref()?;
        match (search.backend, &search.api_key, &search.api_key_env) {
            (SearchBackendKind::Brave, None, env) => Some(
                env.clone()
                    .unwrap_or_else(|| DEFAULT_BRAVE_KEY_ENV.to_string()),
            ),
            _ => None,
        }
    }

    /// The settings the web tools are built from, checked: values must make sense, the
    /// allowlist must parse and a search backend must be complete.
    pub fn settings(&self) -> Result<WebSettings> {
        let defaults = WebConfig::default();
        let cache_defaults = CacheConfig::default();
        let secs = |name, v: Option<u64>| -> Result<Option<Duration>> {
            Ok(at_least_one(name, v)?.map(Duration::from_secs))
        };
        let fetch = WebConfig {
            timeout: secs("timeout_secs", self.timeout_secs)?.unwrap_or(defaults.timeout),
            max_body_bytes: at_least_one("max_body_kib", self.max_body_kib)?
                .map_or(defaults.max_body_bytes, |k| k.saturating_mul(BYTES_PER_KIB)),
            max_redirects: self.max_redirects.unwrap_or(defaults.max_redirects),
            host_interval: host_interval(self.host_interval_ms)?.unwrap_or(defaults.host_interval),
            allow: self.allow.clone(),
            cache: CacheConfig {
                enabled: self.cache.unwrap_or(cache_defaults.enabled),
                ttl: secs("cache_ttl_secs", self.cache_ttl_secs)?.unwrap_or(cache_defaults.ttl),
                max_bytes: at_least_one("cache_max_mib", self.cache_max_mib)?
                    .map_or(cache_defaults.max_bytes, |m| {
                        m.saturating_mul(BYTES_PER_MIB)
                    }),
                dir: None,
            },
            ..defaults
        };
        let search = self
            .search
            .as_ref()
            .map(SearchSection::backend_config)
            .transpose()?;
        let settings = WebSettings { fetch, search };
        // a bad allowlist or URL is refused when the config loads; the clients are built
        // once, where the tools are wired
        settings.validate().map_err(anyhow::Error::msg)?;
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn web(text: &str) -> Result<WebSettings> {
        Config::parse(text)?.web_settings()
    }

    #[test]
    fn defaults_fetch_with_the_web_crate_limits_and_no_search() {
        let s = web("").unwrap();
        let d = WebConfig::default();
        assert_eq!(s.fetch.timeout, d.timeout);
        assert_eq!(s.fetch.max_body_bytes, d.max_body_bytes);
        assert_eq!(s.fetch.host_interval, d.host_interval);
        assert!(s.fetch.allow.is_empty() && s.fetch.cache.enabled && s.search.is_none());
    }

    #[test]
    fn every_setting_is_read() {
        let s = web(r#"
            [web]
            timeout_secs = 10
            max_body_kib = 512
            max_redirects = 2
            host_interval_ms = 250
            allow = ["localhost", "10.0.0.0/8"]
            cache = false
            cache_ttl_secs = 60
            cache_max_mib = 8
            [web.search]
            backend = "brave"
            api_key_env = "MY_BRAVE"
            url = "http://127.0.0.1:9/search"
        "#)
        .unwrap();
        assert_eq!(s.fetch.timeout, Duration::from_secs(10));
        assert_eq!(s.fetch.max_body_bytes, 512 * 1024);
        assert_eq!(s.fetch.max_redirects, 2);
        assert_eq!(s.fetch.host_interval, Duration::from_millis(250));
        assert_eq!(s.fetch.allow, ["localhost", "10.0.0.0/8"]);
        assert!(!s.fetch.cache.enabled);
        assert_eq!(s.fetch.cache.ttl, Duration::from_secs(60));
        assert_eq!(s.fetch.cache.max_bytes, 8 * 1024 * 1024);
        assert_eq!(
            s.search,
            Some(BackendConfig::Brave {
                url: Some("http://127.0.0.1:9/search".into()),
                key: KeySource::Env("MY_BRAVE".into())
            })
        );
    }

    #[test]
    fn search_backends() {
        let s =
            web("[web.search]\nbackend = \"searxng\"\nurl = \"http://localhost:8080\"").unwrap();
        assert_eq!(
            s.search,
            Some(BackendConfig::SearxNg {
                url: "http://localhost:8080".into()
            })
        );
        let s = web("[web.search]\nbackend = \"brave\"").unwrap();
        assert_eq!(
            s.search,
            Some(BackendConfig::Brave {
                url: None,
                key: KeySource::Env(DEFAULT_BRAVE_KEY_ENV.into())
            })
        );
        let s = web("[web.search]\nbackend = \"brave\"\napi_key = \"k\"").unwrap();
        assert_eq!(
            s.search,
            Some(BackendConfig::Brave {
                url: None,
                key: KeySource::Literal("k".into())
            })
        );
    }

    #[test]
    fn bad_settings_are_refused_when_the_config_loads() {
        for (text, want) in [
            ("[web]\ntimeout_secs = 0", "timeout_secs must be at least 1"),
            ("[web]\nmax_body_kib = 0", "max_body_kib must be at least 1"),
            (
                "[web]\nhost_interval_ms = 18446744073709551615",
                "host_interval_ms must be at most",
            ),
            (
                "[web]\ncache_ttl_secs = 0",
                "cache_ttl_secs must be at least 1",
            ),
            (
                "[web]\ncache_max_mib = 0",
                "cache_max_mib must be at least 1",
            ),
            ("[web]\nallow = [\"10.0.0.0/40\"]", "allow"),
            ("[web]\nunknown = 1", "unknown field"),
            ("[web.search]\nbackend = \"searxng\"", "needs `url`"),
            ("[web.search]\nbackend = \"google\"", "unknown variant"),
            (
                "[web.search]\nbackend = \"searxng\"\nurl = \"http://x\"\napi_key = \"k\"",
                "does not apply",
            ),
            (
                "[web.search]\nbackend = \"brave\"\napi_key = \"k\"\napi_key_env = \"E\"",
                "not both",
            ),
            (
                "[web.search]\nbackend = \"searxng\"\nurl = \"ftp://x\"",
                "http or https",
            ),
            ("[web.search]\nurl = \"http://x\"", "backend"),
            (
                "[web.search]\nbackend = \"brave\"\napi_key = \"k\"\nurl = \"http://search.example/\"",
                "clear text",
            ),
        ] {
            let err = format!("{:#}", web(text).unwrap_err());
            assert!(err.contains(want), "{text}: {err}");
        }
    }

    #[test]
    fn the_key_variable_is_scrubbed_from_child_processes() {
        let name = |text: &str| Config::parse(text).unwrap().web.secret_env_name();
        assert_eq!(name(""), None);
        assert_eq!(
            name("[web.search]\nbackend = \"brave\""),
            Some("BRAVE_API_KEY".into())
        );
        assert_eq!(
            name("[web.search]\nbackend = \"brave\"\napi_key_env = \"X\""),
            Some("X".into())
        );
        assert_eq!(
            name("[web.search]\nbackend = \"brave\"\napi_key = \"k\""),
            None
        );
        assert_eq!(
            name("[web.search]\nbackend = \"searxng\"\nurl = \"http://x\""),
            None
        );
    }
}
