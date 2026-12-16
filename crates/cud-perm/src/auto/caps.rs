//! Counting blocked calls, and the limits that bring a person back into the loop.
//!
//! A classifier that blocks call after call is either right (the agent keeps trying
//! something it must not) or wrong (a policy that does not fit the task). Either way more
//! blocks do not help. After [`MAX_CONSECUTIVE`] blocks in a row or [`MAX_TOTAL`] in the
//! session, the classifier stops deciding: with a person present they decide the next call
//! themselves, otherwise the session ends.

/// Blocks in a row (no call allowed by the classifier in between) that hit the cap.
pub const MAX_CONSECUTIVE: u32 = 3;
/// Blocks in a session that hit the cap.
pub const MAX_TOTAL: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub consecutive: u32,
    pub total: u32,
}

impl Default for Caps {
    fn default() -> Caps {
        Caps {
            consecutive: MAX_CONSECUTIVE,
            total: MAX_TOTAL,
        }
    }
}

/// Which limit was reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapHit {
    Consecutive(u32),
    Total(u32),
}

impl CapHit {
    /// For the user and the log: what happened.
    pub fn describe(self) -> String {
        match self {
            CapHit::Consecutive(n) => format!("auto mode blocked {n} calls in a row"),
            CapHit::Total(n) => format!("auto mode blocked {n} calls in this session"),
        }
    }
}

/// Blocks so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Denials {
    consecutive: u32,
    total: u32,
}

impl Denials {
    pub fn blocked(&mut self) {
        self.consecutive += 1;
        self.total += 1;
    }

    /// The classifier let a call through: the run of blocks is over.
    pub fn allowed(&mut self) {
        self.consecutive = 0;
    }

    /// A person decided a call the classifier gave up on. The run starts again; the
    /// session total does not, so after enough blocks every such call is theirs.
    pub fn human_answered(&mut self) {
        self.consecutive = 0;
    }

    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }

    pub fn total(&self) -> u32 {
        self.total
    }

    /// The limit that is reached, if one is.
    pub fn cap(&self, caps: &Caps) -> Option<CapHit> {
        if self.consecutive >= caps.consecutive {
            Some(CapHit::Consecutive(self.consecutive))
        } else if self.total >= caps.total {
            Some(CapHit::Total(self.total))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_blocks_hit_the_cap_and_an_allow_resets_the_run() {
        let caps = Caps::default();
        let mut d = Denials::default();
        d.blocked();
        d.blocked();
        assert_eq!(d.cap(&caps), None);
        d.allowed();
        d.blocked();
        d.blocked();
        assert_eq!(d.cap(&caps), None, "the allow broke the run");
        d.blocked();
        assert_eq!(d.cap(&caps), Some(CapHit::Consecutive(3)));
        assert_eq!(d.total(), 5);
    }

    #[test]
    fn the_total_cap_survives_a_human_answer() {
        let caps = Caps {
            consecutive: 3,
            total: 5,
        };
        let mut d = Denials::default();
        for _ in 0..5 {
            d.blocked();
            d.allowed();
        }
        assert_eq!(d.cap(&caps), Some(CapHit::Total(5)));
        d.human_answered();
        assert_eq!(d.cap(&caps), Some(CapHit::Total(5)));
        // the consecutive run does start over
        let mut d = Denials::default();
        for _ in 0..3 {
            d.blocked();
        }
        assert!(d.cap(&caps).is_some());
        d.human_answered();
        assert_eq!((d.consecutive(), d.cap(&caps)), (0, None));
    }

    #[test]
    fn only_recorded_blocks_count_towards_a_cap() {
        let caps = Caps::default();
        let mut d = Denials::default();
        // any number of calls that were allowed, in one turn or over many
        for _ in 0..50 {
            d.allowed();
            assert_eq!(d.cap(&caps), None);
        }
        // blocks that land together may overshoot, and the cap then holds for later calls
        for _ in 0..5 {
            d.blocked();
        }
        assert_eq!(d.cap(&caps), Some(CapHit::Consecutive(5)));
    }

    #[test]
    fn the_defaults_are_three_in_a_row_or_twenty_in_all() {
        let c = Caps::default();
        assert_eq!((c.consecutive, c.total), (3, 20));
        assert!(
            CapHit::Consecutive(3)
                .describe()
                .contains("3 calls in a row")
        );
        assert!(
            CapHit::Total(20)
                .describe()
                .contains("20 calls in this session")
        );
    }
}
