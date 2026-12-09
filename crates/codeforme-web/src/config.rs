//! Settings of the web client, with the defaults the `[web]` config table starts from.

use std::path::PathBuf;
use std::time::Duration;

/// The product token: the name in `codeforme`'s own `User-Agent` and of the cache directory.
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

/// Firefox major version named in the page fetcher's `User-Agent`. Bumped by hand now and
/// then: an outdated browser version is itself a sign of a bot.
const FIREFOX_VERSION: u32 = 161;
/// Safari version named in the page fetcher's `User-Agent` on macOS. Bumped by hand with
/// [`FIREFOX_VERSION`].
const SAFARI_VERSION: &str = "27.2";

/// The `User-Agent` of the page fetcher, so that sites serve the page a person would see:
/// Firefox on every platform but macOS, which gets Safari. Only API calls to services the
/// user configured (the search backends) use [`user_agent`].
pub fn browser_user_agent() -> String {
    browser_agent(std::env::consts::OS, std::env::consts::ARCH)
}

/// The browser `User-Agent` for operating system `os` and CPU `arch` (the names of
/// [`std::env::consts`]). Safari freezes the OS and WebKit parts, even on Apple silicon;
/// anything but Windows and macOS is given the Linux form.
fn browser_agent(os: &str, arch: &str) -> String {
    let ff = FIREFOX_VERSION;
    match os {
        "windows" => format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"
        ),
        "macos" => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{SAFARI_VERSION} Safari/605.1.15"
        ),
        _ => format!("Mozilla/5.0 (X11; Linux {arch}; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_browser_agent_follows_the_platform() {
        let ff = FIREFOX_VERSION;
        for (os, arch, want) in [
            (
                "windows",
                "x86_64",
                format!(
                    "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"
                ),
            ),
            (
                "macos",
                "aarch64",
                format!(
                    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{SAFARI_VERSION} Safari/605.1.15"
                ),
            ),
            (
                "linux",
                "aarch64",
                format!(
                    "Mozilla/5.0 (X11; Linux aarch64; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"
                ),
            ),
            (
                "freebsd",
                "x86_64",
                format!("Mozilla/5.0 (X11; Linux x86_64; rv:{ff}.0) Gecko/20100101 Firefox/{ff}.0"),
            ),
        ] {
            assert_eq!(browser_agent(os, arch), want, "{os} {arch}");
        }
    }

    #[test]
    fn the_browser_agent_of_this_build_names_a_browser_not_the_product() {
        let agent = browser_user_agent();
        let (family, token) = if cfg!(target_os = "macos") {
            ("Safari/", "Macintosh")
        } else if cfg!(target_os = "windows") {
            ("Firefox/", "Windows NT")
        } else {
            ("Firefox/", std::env::consts::ARCH)
        };
        assert!(agent.starts_with("Mozilla/5.0 ("), "{agent}");
        assert!(agent.contains(family) && agent.contains(token), "{agent}");
        assert!(!agent.contains(USER_AGENT_TOKEN), "{agent}");
    }
}
