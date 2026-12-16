//! Fetching web pages and searching the web for the agent's `web_fetch` and `web_search`
//! tools.
//!
//! A page fetch is a request the model chose, so everything here is about limiting it: only
//! http and https, no private or loopback addresses unless the user allowed them (checked on
//! the addresses a connection really uses), paced requests to each host, bounded time, size and
//! redirects, and a bounded cache on disk. What comes back is text to be shown to the model
//! as untrusted data; fencing it is the tool's job.

mod addr;
mod body;
mod cache;
mod client;
mod config;
mod content;
mod error;
mod extract;
mod pace;
mod resolver;
mod search;
mod tree;

pub use addr::{AddressPolicy, Blocked, blocked_reason};
pub use client::{FetchRequest, Page, WebClient, host_key};
pub use config::{
    CacheConfig, DEFAULT_CACHE_MAX_BYTES, DEFAULT_CACHE_TTL, DEFAULT_CONNECT_TIMEOUT,
    DEFAULT_HOST_INTERVAL, DEFAULT_MAX_BODY_BYTES, DEFAULT_MAX_REDIRECTS, DEFAULT_TIMEOUT,
    USER_AGENT_TOKEN, WebConfig, browser_user_agent, default_cache_dir, user_agent,
};
pub use error::WebError;
pub use extract::Method;
pub use search::{
    BRAVE_DEFAULT_URL, BackendConfig, KeySource, SearchBackend, SearchError, SearchHit,
    build_backend,
};
