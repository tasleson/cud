//! robots.txt: fetched once per origin, remembered for a while, applied to every URL.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use texting_robots::Robot;

/// How long an origin's robots.txt is trusted before it is read again.
pub const ROBOTS_TTL: Duration = Duration::from_secs(60 * 60);
/// How long a robots.txt that could not be read (a network error, a 5xx answer) closes the
/// origin. Short, so one flaky request does not lock a site for the hour.
pub const ROBOTS_ERROR_TTL: Duration = Duration::from_secs(60);
/// Larger robots.txt files are cut here; RFC 9309 asks crawlers to read at least 500 KiB.
pub const ROBOTS_MAX_BYTES: usize = 512 * 1024;

/// What an origin's robots.txt says about us.
pub enum Rules {
    /// No robots.txt (a 4xx answer): everything is allowed.
    AllowAll,
    /// robots.txt exists but could not be read (a 5xx answer, a network error): crawlers
    /// are to assume the whole site is closed.
    DenyAll(String),
    Listed(Robot),
}

impl Rules {
    /// The rules in robots.txt `body` as they apply to `agent`; a file that does not parse
    /// is the same as none.
    pub fn parse(agent: &str, body: &[u8]) -> Rules {
        Robot::new(agent, body).map_or(Rules::AllowAll, Rules::Listed)
    }
}

impl Rules {
    fn ttl(&self) -> Duration {
        match self {
            Rules::DenyAll(_) => ROBOTS_ERROR_TTL,
            Rules::AllowAll | Rules::Listed(_) => ROBOTS_TTL,
        }
    }
}

/// Per-origin cache of [`Rules`].
#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, (Instant, Arc<Rules>)>>,
}

impl RobotsCache {
    pub fn get(&self, origin: &str) -> Option<Arc<Rules>> {
        self.get_at(origin, Instant::now())
    }

    fn get_at(&self, origin: &str, now: Instant) -> Option<Arc<Rules>> {
        let entries = self.entries.lock().unwrap();
        entries
            .get(origin)
            .filter(|(at, rules)| now.saturating_duration_since(*at) < rules.ttl())
            .map(|(_, rules)| rules.clone())
    }

    pub fn insert(&self, origin: &str, rules: Rules) -> Arc<Rules> {
        let rules = Arc::new(rules);
        self.entries
            .lock()
            .unwrap()
            .insert(origin.to_string(), (Instant::now(), rules.clone()));
        rules
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_robots_txt_that_could_not_be_read_is_remembered_only_briefly() {
        let cache = RobotsCache::default();
        cache.insert("https://down.example", Rules::DenyAll("HTTP 503".into()));
        cache.insert("https://none.example", Rules::AllowAll);
        cache.insert(
            "https://some.example",
            Rules::parse("codeforme", b"User-agent: *\nDisallow: /x\n"),
        );
        let now = Instant::now();
        let just_before = now + ROBOTS_ERROR_TTL - Duration::from_secs(1);
        let just_after = now + ROBOTS_ERROR_TTL + Duration::from_secs(1);
        // (origin, still cached shortly before the error TTL, shortly after it)
        let cases = [
            ("https://down.example", true, false),
            ("https://none.example", true, true),
            ("https://some.example", true, true),
        ];
        for (origin, before, after) in cases {
            assert_eq!(
                cache.get_at(origin, just_before).is_some(),
                before,
                "{origin}"
            );
            assert_eq!(
                cache.get_at(origin, just_after).is_some(),
                after,
                "{origin}"
            );
        }
        let hour_later = now + ROBOTS_TTL + Duration::from_secs(1);
        assert!(cache.get_at("https://none.example", hour_later).is_none());
    }
}
