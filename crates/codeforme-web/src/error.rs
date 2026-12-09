//! What can go wrong fetching or searching, in words the model and the user can act on.

use crate::addr::Blocked;

#[derive(Debug, thiserror::Error)]
pub enum WebError {
    #[error("`{0}` is not a valid URL: {1}")]
    InvalidUrl(String, String),
    #[error("only http and https URLs can be fetched, not `{0}`")]
    Scheme(String),
    #[error(
        "the URL for {0} has a user name or password in it; web_fetch does not send or keep credentials, so remove them from the URL"
    )]
    UserInfo(String),
    #[error("{0}")]
    Blocked(#[from] Blocked),
    /// A `deny` permission rule names the host (reached directly or by a redirect).
    #[error("a permissions rule denies {0}")]
    HostDenied(String),
    #[error("robots.txt of {origin} does not allow codeforme to fetch {url}")]
    RobotsDisallow { origin: String, url: String },
    #[error(
        "robots.txt of {origin} could not be read ({reason}), so the site is treated as closed to crawlers for now (it is tried again in a minute)"
    )]
    RobotsUnavailable { origin: String, reason: String },
    #[error(
        "{host} asked codeforme to slow down (HTTP 429 or 503 with Retry-After); do not fetch from it again for {retry_after_secs} seconds"
    )]
    RateLimited { host: String, retry_after_secs: u64 },
    #[error("more than {0} redirects")]
    TooManyRedirects(usize),
    #[error("redirect from {0} without a usable Location header")]
    BadRedirect(String),
    #[error("timed out after {0} seconds")]
    Timeout(u64),
    #[error("cancelled")]
    Cancelled,
    #[error(
        "{url} is {content_type}, which is not text; web_fetch returns only HTML, plain text, JSON, XML and Markdown"
    )]
    Binary { url: String, content_type: String },
    #[error("{url} answered HTTP {status}")]
    Status { url: String, status: u16 },
    #[error("request to {url} failed: {reason}")]
    Network { url: String, reason: String },
    #[error("{0}")]
    Setup(String),
}

/// The message of `err` with the messages of its causes, which is where reqwest keeps what
/// went wrong (DNS failure, refused connection, certificate problem).
pub fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut cause = err.source();
    while let Some(c) = cause {
        let msg = c.to_string();
        if !text.contains(&msg) {
            text.push_str(": ");
            text.push_str(&msg);
        }
        cause = c.source();
    }
    text
}

/// A [`Blocked`] address somewhere in the causes of `err`: the DNS resolver refused it.
pub fn find_blocked(err: &(dyn std::error::Error + 'static)) -> Option<Blocked> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if let Some(b) = e.downcast_ref::<Blocked>() {
            return Some(b.clone());
        }
        cur = e.source();
    }
    None
}

impl WebError {
    /// A transport error for `url`: a refused address keeps its own, more useful message.
    pub fn from_transport(url: &str, err: &reqwest::Error) -> WebError {
        match find_blocked(err) {
            Some(b) => WebError::Blocked(b),
            None => WebError::Network {
                url: url.to_string(),
                reason: error_chain(err),
            },
        }
    }
}
