//! Settings of the web client, with the defaults the `[web]` config table starts from.

use std::path::PathBuf;
use std::time::Duration;

/// The product token: the name in the `User-Agent` header and of the cache directory.
pub const USER_AGENT_TOKEN: &str = "codeforme";
/// The whole fetch (every redirect hop and the body) must finish in this long.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Requests to one host start at least this far apart.
pub const DEFAULT_HOST_INTERVAL: Duration = Duration::from_secs(1);
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest response body read; the rest is dropped and the page marked truncated.
pub const DEFAULT_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_REDIRECTS: usize = 5;
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
pub const DEFAULT_CACHE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The `User-Agent` header: the product and its version, nothing about the user or machine.
pub fn user_agent() -> String {
    format!("{USER_AGENT_TOKEN}/{}", env!("CARGO_PKG_VERSION"))
}

/// The user's cache directory for fetched pages, when the platform has one.
pub fn default_cache_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", USER_AGENT_TOKEN).map(|d| d.cache_dir().join("web"))
}

#[derive(Debug, Clone)]
pub struct CacheConfig {
    pub enabled: bool,
    pub ttl: Duration,
    /// The cache is pruned (oldest first) to stay under this many bytes.
    pub max_bytes: u64,
    /// `None` uses [`default_cache_dir`].
    pub dir: Option<PathBuf>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        CacheConfig {
            enabled: true,
            ttl: DEFAULT_CACHE_TTL,
            max_bytes: DEFAULT_CACHE_MAX_BYTES,
            dir: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct WebConfig {
    pub timeout: Duration,
    pub connect_timeout: Duration,
    pub max_body_bytes: usize,
    pub max_redirects: usize,
    /// Least time between the starts of two requests to one host (redirect hops count);
    /// `Duration::ZERO` turns the spacing off. A host that answers 429 is left alone
    /// regardless.
    pub host_interval: Duration,
    /// Hosts, host patterns (`*.corp.example`), addresses and CIDR networks that may be
    /// reached even though they are private. See [`crate::AddressPolicy`].
    pub allow: Vec<String>,
    pub cache: CacheConfig,
}

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig {
            timeout: DEFAULT_TIMEOUT,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            host_interval: DEFAULT_HOST_INTERVAL,
            allow: Vec::new(),
            cache: CacheConfig::default(),
        }
    }
}

impl WebConfig {
    /// Check the settings without building a client: the `allow` list must parse.
    pub fn validate(&self) -> Result<(), String> {
        crate::addr::AddressPolicy::new(&self.allow)
            .map(drop)
            .map_err(|e| format!("invalid `allow` list in the [web] config: {e}"))
    }
}
