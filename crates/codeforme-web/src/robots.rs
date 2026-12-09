//! robots.txt: fetched once per origin, remembered for a while, applied to every URL.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use texting_robots::Robot;

/// How long an origin's robots.txt is trusted before it is read again.
pub const ROBOTS_TTL: Duration = Duration::from_secs(60 * 60);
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

/// Per-origin cache of [`Rules`].
#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, (Instant, Arc<Rules>)>>,
}

impl RobotsCache {
    pub fn get(&self, origin: &str) -> Option<Arc<Rules>> {
        let entries = self.entries.lock().unwrap();
        entries
            .get(origin)
            .filter(|(at, _)| at.elapsed() < ROBOTS_TTL)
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
