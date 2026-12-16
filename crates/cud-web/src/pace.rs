//! Politeness towards each host: requests are spaced out, and a host that asked us to slow
//! down (HTTP 429, or 503 with `Retry-After`) is left alone until it said we may come back.

use crate::error::WebError;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// How long a 429 without a usable `Retry-After` closes the host.
pub const DEFAULT_BACKOFF: Duration = Duration::from_secs(60);
/// The longest a host is left alone, whatever `Retry-After` asks for.
pub const MAX_BACKOFF: Duration = Duration::from_secs(10 * 60);

/// What is known about one host.
#[derive(Debug, Default, Clone, Copy)]
struct Slot {
    /// The earliest start of the next request.
    next_free: Option<Instant>,
    /// No request is sent before this.
    backed_off_until: Option<Instant>,
}

impl Slot {
    /// Nothing left to remember: the spacing and the back-off are both over.
    fn expired(&self, now: Instant) -> bool {
        self.next_free.is_none_or(|t| t <= now) && self.backed_off_until.is_none_or(|t| t <= now)
    }
}

/// Per-host request spacing and back-off. Holds one entry per recently used host.
pub struct Pacer {
    interval: Duration,
    hosts: Mutex<HashMap<String, Slot>>,
}

impl Pacer {
    /// Requests to one host start at least `interval` apart; `Duration::ZERO` turns the
    /// spacing off (a back-off is still honoured).
    pub fn new(interval: Duration) -> Pacer {
        Pacer {
            interval,
            hosts: Mutex::default(),
        }
    }

    /// Wait until a request to `host` may start. Fails at once, without waiting, while the
    /// host is backed off. The slot is reserved before the sleep, so a fetch cancelled while
    /// it waits still delays the next one by an interval.
    pub async fn wait(&self, host: &str) -> Result<(), WebError> {
        self.check_backoff(host, Instant::now())?;
        let start = self.reserve(host, Instant::now());
        tokio::time::sleep_until(start).await;
        // another fetch may have been told to back off while this one was queued
        self.check_backoff(host, Instant::now())
    }

    /// Leave `host` alone for `wait` (at most [`MAX_BACKOFF`]). Returns the error to give
    /// the fetch that was told so.
    pub fn back_off(&self, host: &str, wait: Duration) -> WebError {
        let now = Instant::now();
        self.back_off_at(host, wait, now);
        self.check_backoff(host, now)
            .err()
            .unwrap_or_else(|| WebError::RateLimited {
                host: host.to_string(),
                retry_after_secs: 0,
            })
    }

    fn back_off_at(&self, host: &str, wait: Duration, now: Instant) {
        let until = now + wait.min(MAX_BACKOFF);
        let mut hosts = self.lock();
        Self::prune(&mut hosts, now);
        let slot = hosts.entry(host.to_string()).or_default();
        slot.backed_off_until = Some(slot.backed_off_until.map_or(until, |t| t.max(until)));
    }

    fn check_backoff(&self, host: &str, now: Instant) -> Result<(), WebError> {
        let until = self.lock().get(host).and_then(|s| s.backed_off_until);
        match until.filter(|t| *t > now) {
            Some(t) => Err(WebError::RateLimited {
                host: host.to_string(),
                retry_after_secs: (t - now).as_secs_f64().ceil() as u64,
            }),
            None => Ok(()),
        }
    }

    /// Claim the next free start time for `host`.
    fn reserve(&self, host: &str, now: Instant) -> Instant {
        if self.interval.is_zero() {
            return now;
        }
        let mut hosts = self.lock();
        Self::prune(&mut hosts, now);
        let slot = hosts.entry(host.to_string()).or_default();
        let start = slot.next_free.map_or(now, |t| t.max(now));
        slot.next_free = Some(start + self.interval);
        start
    }

    /// Forget hosts that need no memory any more, so the map stays as small as the set of
    /// hosts used in the last few minutes.
    fn prune(hosts: &mut HashMap<String, Slot>, now: Instant) {
        hosts.retain(|_, slot| !slot.expired(now));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        // the data stays valid whatever panicked while it was held
        self.hosts.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// How long to leave a host alone after `status` and `headers`, if at all: a 429, or a 503
/// that carries a `Retry-After`. A 429 without a usable header is [`DEFAULT_BACKOFF`].
pub fn backoff_for(status: StatusCode, headers: &HeaderMap, now: SystemTime) -> Option<Duration> {
    let asked = headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| parse_retry_after(v, now));
    let wait = match (status, asked) {
        (StatusCode::TOO_MANY_REQUESTS, asked) => asked.unwrap_or(DEFAULT_BACKOFF),
        (StatusCode::SERVICE_UNAVAILABLE, Some(asked)) => asked,
        _ => return None,
    };
    Some(wait.min(MAX_BACKOFF)).filter(|w| !w.is_zero())
}

/// A `Retry-After` value: a number of seconds or an HTTP date (a date in the past is zero).
fn parse_retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        // too many digits for a u64 is as good as forever, which the cap shortens
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::HeaderValue;

    const SECOND: Duration = Duration::from_secs(1);

    fn pacer() -> Pacer {
        Pacer::new(SECOND)
    }

    #[test]
    fn requests_to_one_host_are_spaced_by_the_interval() {
        let p = pacer();
        let now = Instant::now();
        assert_eq!(p.reserve("a.test", now), now);
        assert_eq!(p.reserve("a.test", now), now + SECOND);
        assert_eq!(p.reserve("a.test", now), now + 2 * SECOND);
        // a request after the queue has drained starts at once
        let later = now + 10 * SECOND;
        assert_eq!(p.reserve("a.test", later), later);
    }

    #[test]
    fn hosts_are_paced_independently() {
        let p = pacer();
        let now = Instant::now();
        assert_eq!(p.reserve("a.test", now), now);
        assert_eq!(p.reserve("b.test", now), now);
        assert_eq!(p.reserve("a.test", now), now + SECOND);
    }

    #[test]
    fn a_zero_interval_does_not_space_or_remember_anything() {
        let p = Pacer::new(Duration::ZERO);
        let now = Instant::now();
        assert_eq!(p.reserve("a.test", now), now);
        assert_eq!(p.reserve("a.test", now), now);
        assert_eq!(p.len(), 0);
    }

    #[test]
    fn a_backed_off_host_is_refused_until_the_time_is_up() {
        let p = pacer();
        let now = Instant::now();
        p.back_off_at("a.test", Duration::from_secs(30), now);
        let err = p.check_backoff("a.test", now + Duration::from_millis(500));
        assert!(
            matches!(
                err,
                Err(WebError::RateLimited {
                    retry_after_secs: 30,
                    ..
                })
            ),
            "{err:?}"
        );
        assert!(p.check_backoff("b.test", now).is_ok());
        assert!(
            p.check_backoff("a.test", now + Duration::from_secs(30))
                .is_ok()
        );
    }

    #[test]
    fn a_back_off_is_capped_and_never_shortened() {
        let p = pacer();
        let now = Instant::now();
        p.back_off_at("a.test", Duration::from_secs(24 * 3600), now);
        p.back_off_at("a.test", Duration::from_secs(5), now);
        let err = p.check_backoff("a.test", now).unwrap_err();
        assert!(
            matches!(err, WebError::RateLimited { retry_after_secs, .. } if retry_after_secs == MAX_BACKOFF.as_secs()),
            "{err:?}"
        );
    }

    #[test]
    fn finished_hosts_are_pruned_when_another_is_added() {
        let p = pacer();
        let now = Instant::now();
        p.reserve("a.test", now);
        p.back_off_at("b.test", Duration::from_secs(120), now);
        p.reserve("c.test", now);
        assert_eq!(p.len(), 3);
        // the spacing of a and c is over, b is still backed off
        p.reserve("d.test", now + Duration::from_secs(60));
        assert_eq!(p.len(), 2);
        // everything is over
        p.reserve("e.test", now + Duration::from_secs(3600));
        assert_eq!(p.len(), 1);
    }

    #[test]
    fn retry_after_is_seconds_or_an_http_date() {
        let now = httpdate::parse_http_date("Wed, 21 Oct 2015 07:28:00 GMT").unwrap();
        let at = |s: &str| parse_retry_after(s, now);
        let secs = Duration::from_secs;
        for (value, want) in [
            ("120", Some(secs(120))),
            (" 7 ", Some(secs(7))),
            ("0", Some(Duration::ZERO)),
            ("Wed, 21 Oct 2015 07:28:20 GMT", Some(secs(20))),
            ("Wed, 21 Oct 2015 07:27:00 GMT", Some(Duration::ZERO)),
            ("99999999999999999999999", Some(secs(u64::MAX))),
            ("", None),
            ("-5", None),
            ("1.5", None),
            ("soon", None),
        ] {
            assert_eq!(at(value), want, "{value:?}");
        }
    }

    fn headers(retry_after: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(v) = retry_after {
            h.insert(RETRY_AFTER, HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn only_429_and_503_with_retry_after_back_off() {
        let now = SystemTime::now();
        let secs = Duration::from_secs;
        for (status, header, want) in [
            (429, Some("10"), Some(secs(10))),
            (429, None, Some(DEFAULT_BACKOFF)),
            (429, Some("later"), Some(DEFAULT_BACKOFF)),
            (429, Some("0"), None),
            (429, Some("86400"), Some(MAX_BACKOFF)),
            (503, Some("5"), Some(secs(5))),
            (503, None, None),
            (503, Some("later"), None),
            (500, Some("5"), None),
            (200, Some("5"), None),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            assert_eq!(
                backoff_for(status, &headers(header), now),
                want,
                "{status} {header:?}"
            );
        }
    }
}
