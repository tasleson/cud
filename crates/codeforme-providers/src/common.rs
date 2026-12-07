//! Construction helpers shared by the HTTP providers.

use codeforme_core::ProviderError;
use reqwest::header::HeaderValue;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Shown instead of a secret in `Debug` output.
pub(crate) const REDACTED: &str = "<redacted>";

pub(crate) fn redact(secret: &Option<String>) -> Option<&'static str> {
    secret.as_ref().map(|_| REDACTED)
}

/// HTTP client with sane timeouts for streaming responses (no overall deadline).
pub(crate) fn build_client(read_timeout: Duration) -> Result<reqwest::Client, ProviderError> {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(read_timeout)
        .build()
        .map_err(|e| ProviderError::Http(e.to_string()))
}

/// Resolve an API key: an explicit key wins, else the env var. When `env` is `Some`
/// the key is mandatory and a missing one names the variable; with `None` the
/// provider is keyless.
pub(crate) fn resolve_api_key(
    explicit: &Option<String>,
    env: Option<&str>,
) -> Result<Option<String>, ProviderError> {
    if let Some(k) = explicit {
        return Ok(Some(k.clone()));
    }
    let Some(env) = env else { return Ok(None) };
    match std::env::var(env) {
        Ok(k) if !k.trim().is_empty() => Ok(Some(k)),
        _ => Err(ProviderError::MissingApiKey {
            env: env.to_string(),
        }),
    }
}

/// `base` + `path` with exactly one slash between them.
pub(crate) fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// Header value marked sensitive so it is never printed by `Debug` or logged by hyper.
pub(crate) fn sensitive_header(value: &str) -> Result<HeaderValue, ProviderError> {
    let mut v = HeaderValue::from_str(value).map_err(|_| {
        ProviderError::Http("API key contains characters not allowed in an HTTP header".into())
    })?;
    v.set_sensitive(true);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_url_table() {
        for (base, path, want) in [
            ("http://h", "/v1/x", "http://h/v1/x"),
            ("http://h/", "/v1/x", "http://h/v1/x"),
            ("http://h/v1/", "chat", "http://h/v1/chat"),
        ] {
            assert_eq!(join_url(base, path), want);
        }
    }

    #[test]
    fn api_key_resolution() {
        let unset = "CODEFORME_TEST_SURELY_UNSET_KEY";
        assert_eq!(
            resolve_api_key(&Some("k".into()), Some(unset))
                .unwrap()
                .as_deref(),
            Some("k")
        );
        assert_eq!(resolve_api_key(&None, None).unwrap(), None);
        let err = resolve_api_key(&None, Some(unset)).unwrap_err().to_string();
        assert!(err.contains(unset));
    }

    #[test]
    fn sensitive_header_is_flagged_and_rejects_newlines() {
        assert!(sensitive_header("abc").unwrap().is_sensitive());
        assert!(sensitive_header("a\nb").is_err());
    }
}
