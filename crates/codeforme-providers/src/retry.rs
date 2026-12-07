//! HTTP send with retry/backoff for 408, 429, 529 and 5xx, and for transient
//! connection failures that happen before any response.

use codeforme_core::ProviderError;
use reqwest::{RequestBuilder, Response, StatusCode, header::RETRY_AFTER};
use std::time::{Duration, SystemTime};

/// Anthropic "overloaded" status.
const STATUS_OVERLOADED: u16 = 529;
const ERROR_BODY_PREVIEW: usize = 500;
/// Never sleep longer than this on a server-provided `retry-after`.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 4,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    fn backoff(&self, attempt: u32) -> Duration {
        self.base_delay
            .saturating_mul(1u32 << attempt.min(16))
            .min(self.max_delay)
    }

    /// Delay before the next attempt. A server-provided `retry-after` is honored
    /// (capped); otherwise jittered exponential backoff.
    fn delay(&self, attempt: u32, retry_after: Option<Duration>) -> Duration {
        match retry_after {
            Some(ra) if ra > MAX_RETRY_AFTER => {
                tracing::warn!(
                    "server asked to wait {ra:?}; capping retry-after at {MAX_RETRY_AFTER:?}"
                );
                MAX_RETRY_AFTER
            }
            Some(ra) => ra,
            None => jitter(self.backoff(attempt)),
        }
    }
}

pub fn is_retryable(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::REQUEST_TIMEOUT
        || status.as_u16() == STATUS_OVERLOADED
        || status.is_server_error()
}

/// Parse a `retry-after` value: delay-seconds (possibly fractional) or an HTTP date.
pub(crate) fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<f64>() {
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        // Absurdly large values do not fit a Duration; treat them as "very long" and
        // let the caller cap them.
        return Some(Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    // A date in the past means "retry now".
    Some(when.duration_since(now).unwrap_or(Duration::ZERO))
}

fn retry_after(resp: &Response) -> Option<Duration> {
    let value = resp.headers().get(RETRY_AFTER)?.to_str().ok()?;
    parse_retry_after(value, SystemTime::now())
}

/// Equal jitter: a uniformly random delay in `[d/2, d]`, so concurrent clients that
/// failed together do not retry in lockstep.
fn jitter(d: Duration) -> Duration {
    d.mul_f64(0.5 + fastrand::f64() * 0.5)
}

/// Whether an error from `send()` is a transient network failure worth replaying.
///
/// Nothing has been streamed to the caller yet, so replaying is safe. Deliberately
/// narrow: reqwest's `is_connect()`/`is_request()` also cover TLS and certificate
/// failures and DNS errors, which will not succeed on retry. Instead we walk the
/// source chain and accept only: timeouts, transient `io::Error` kinds (resets etc.),
/// hyper "connection closed before message completed" and cancelled requests (a stale
/// pooled keep-alive connection, which has no io source), and HTTP/2 GOAWAY or
/// REFUSED_STREAM (the server asks us to retry on a new connection).
fn is_transient_send_error(e: &reqwest::Error) -> bool {
    e.is_timeout() || is_transient_chain(e)
}

fn is_transient_chain(e: &(dyn std::error::Error + 'static)) -> bool {
    use std::io::ErrorKind::*;
    let mut cur = Some(e);
    while let Some(err) = cur {
        let io_transient = err.downcast_ref::<std::io::Error>().is_some_and(|io| {
            matches!(
                io.kind(),
                ConnectionReset
                    | ConnectionAborted
                    | ConnectionRefused
                    | BrokenPipe
                    | TimedOut
                    | UnexpectedEof
                    | NotConnected
            )
        });
        let hyper_transient = err
            .downcast_ref::<hyper::Error>()
            .is_some_and(|h| h.is_incomplete_message() || h.is_canceled());
        let h2_transient = err
            .downcast_ref::<h2::Error>()
            .is_some_and(|h| h.is_go_away() || h.reason() == Some(h2::Reason::REFUSED_STREAM));
        if io_transient || hyper_transient || h2_transient {
            return true;
        }
        cur = err.source();
    }
    false
}

/// Extract `error.message` from a JSON error body, else a trimmed preview.
pub fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(|m| m.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.chars().take(ERROR_BODY_PREVIEW).collect())
}

/// Send a request, retrying transient failures. `make` must build a fresh request each call.
pub async fn send_with_retry(
    policy: &RetryPolicy,
    make: impl Fn() -> RequestBuilder,
) -> Result<Response, ProviderError> {
    let mut attempt = 0;
    loop {
        let result = make().send().await;
        let (delay, err) = match result {
            Ok(resp) if resp.status().is_success() => return Ok(resp),
            Ok(resp) => {
                let status = resp.status();
                let ra = retry_after(&resp);
                let body = resp.text().await.unwrap_or_default();
                let err = ProviderError::Api {
                    status: status.as_u16(),
                    message: error_message(&body),
                };
                if !is_retryable(status) || attempt >= policy.max_retries {
                    return Err(err);
                }
                (policy.delay(attempt, ra), err)
            }
            Err(e) => {
                let err = ProviderError::Http(e.to_string());
                if !is_transient_send_error(&e) || attempt >= policy.max_retries {
                    return Err(err);
                }
                (policy.delay(attempt, None), err)
            }
        };
        tracing::warn!(
            "request failed ({err}); retrying in {delay:?} (attempt {})",
            attempt + 1
        );
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_table() {
        for (code, want) in [
            (200, false),
            (400, false),
            (401, false),
            (404, false),
            (408, true),
            (429, true),
            (500, true),
            (503, true),
            (529, true),
        ] {
            assert_eq!(
                is_retryable(StatusCode::from_u16(code).unwrap()),
                want,
                "{code}"
            );
        }
    }

    #[test]
    fn delay_honors_retry_after_and_jitters_backoff() {
        let p = RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(4),
        };
        for (attempt, upper) in [(0, 1), (1, 2), (5, 4)] {
            for _ in 0..50 {
                let d = p.delay(attempt, None);
                let upper = Duration::from_secs(upper);
                assert!(d >= upper / 2 && d <= upper, "{attempt}: {d:?}");
            }
        }
        assert_eq!(
            p.delay(0, Some(Duration::from_secs(10))),
            Duration::from_secs(10)
        );
        assert_eq!(p.delay(0, Some(Duration::from_secs(9999))), MAX_RETRY_AFTER);
    }

    #[test]
    fn transient_error_classification() {
        use std::io::{Error, ErrorKind};
        #[derive(Debug)]
        struct Wrapper(Box<dyn std::error::Error + 'static>);
        impl std::fmt::Display for Wrapper {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "wrapper")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&*self.0)
            }
        }
        for (kind, msg, want) in [
            (ErrorKind::ConnectionReset, "reset by peer", true),
            (ErrorKind::UnexpectedEof, "eof", true),
            (ErrorKind::TimedOut, "timed out", true),
            // How rustls certificate failures surface through hyper/reqwest.
            (
                ErrorKind::InvalidData,
                "invalid peer certificate: UnknownIssuer",
                false,
            ),
            (ErrorKind::Other, "dns error", false),
        ] {
            let nested = Wrapper(Box::new(Wrapper(Box::new(Error::new(kind, msg)))));
            assert_eq!(is_transient_chain(&nested), want, "{kind:?}");
        }
        // h2 errors can be constructed from a reason. (hyper::Error and GOAWAY cannot be
        // built outside their crates; the incomplete-message case is covered end to end
        // in tests/http.rs.)
        for (reason, want) in [
            (h2::Reason::REFUSED_STREAM, true),
            (h2::Reason::PROTOCOL_ERROR, false),
            (h2::Reason::CANCEL, false),
        ] {
            let nested = Wrapper(Box::new(h2::Error::from(reason)));
            assert_eq!(is_transient_chain(&nested), want, "{reason:?}");
        }
    }

    #[test]
    fn retry_after_parse_table() {
        let now = httpdate::parse_http_date("Sun, 06 Nov 1994 08:49:00 GMT").unwrap();
        for (value, want) in [
            ("5", Some(Duration::from_secs(5))),
            ("0", Some(Duration::ZERO)),
            ("1.5", Some(Duration::from_millis(1500))),
            ("-3", None),
            ("-1", None),
            ("1e30", Some(Duration::MAX)),
            ("inf", None),
            ("NaN", None),
            ("1e-400", Some(Duration::ZERO)),
            (
                "Sun, 06 Nov 1994 08:49:37 GMT",
                Some(Duration::from_secs(37)),
            ),
            ("Sun, 06 Nov 1994 08:00:00 GMT", Some(Duration::ZERO)),
            ("soon", None),
        ] {
            assert_eq!(parse_retry_after(value, now), want, "{value}");
        }
    }

    #[test]
    fn error_message_table() {
        assert_eq!(
            error_message(r#"{"error":{"message":"bad","type":"x"}}"#),
            "bad"
        );
        assert_eq!(error_message("plain"), "plain");
    }
}
