//! The run of compactions that leave the thread at or above their trigger: #2793, #2805.

#[derive(Debug, Default)]
pub struct UnproductiveCompactions {
    consecutive: u32,
    /// Prior streak saved when a compaction's local estimate fell below trigger, pending the next turn's real count (#3764).
    pending_prior: Option<u32>,
}

impl UnproductiveCompactions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the run length.
    pub fn record(&mut self, tokens_after: u32, trigger: u32) -> u32 {
        let had_pending = self.pending_prior.is_some();
        let base = match self.pending_prior.take() {
            // Another compaction ran before any real post-compaction usage landed (#3764).
            Some(prior) => prior.saturating_add(1),
            None => self.consecutive,
        };
        if tokens_after >= trigger {
            self.consecutive = base.saturating_add(1);
            self.consecutive
        } else {
            self.pending_prior = Some(base);
            self.consecutive = 0;
            if had_pending { base } else { 0 }
        }
    }

    /// Reconciles a below-trigger local estimate against the next turn's real prompt token count (#3764).
    pub fn observe_post_compaction_prompt(&mut self, prompt_tokens: u32, trigger: u32) -> Option<u32> {
        let prior = self.pending_prior.take()?;
        if prompt_tokens >= trigger {
            self.consecutive = prior.saturating_add(1);
            Some(self.consecutive)
        } else {
            self.consecutive = 0;
            None
        }
    }

    /// Why a turn with no compaction ends the episode: #2805.
    pub fn end_episode(&mut self) {
        self.consecutive = 0;
        self.pending_prior = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consecutive_unproductive_compactions_accumulate() {
        let mut u = UnproductiveCompactions::new();
        assert_eq!((u.record(900, 500), u.record(700, 500), u.record(500, 500)), (1, 2, 3));
    }

    #[test]
    fn a_productive_compaction_ends_the_episode() {
        let mut u = UnproductiveCompactions::new();
        u.record(900, 500);
        u.record(900, 500);
        assert_eq!(u.record(100, 500), 0);
    }

    #[test]
    fn an_uncompacted_turn_ends_the_episode() {
        let mut u = UnproductiveCompactions::new();
        for _ in 0..3 {
            u.record(900, 500);
        }
        u.end_episode();
        for expected in 1..=3 {
            assert_eq!(u.record(900, 500), expected, "the count restarts after the healthy turn");
        }
    }

    /// Why: #3764.
    #[test]
    fn optimistic_local_estimate_is_corrected_by_next_turns_real_prompt_count() {
        let mut u = UnproductiveCompactions::new();
        // Three compactions whose local estimate (1000) is below trigger (3000),
        // each followed by an endpoint report (9055) still above trigger.
        for expected in 1..=3 {
            assert_eq!(u.record(1000, 3000), 0);
            assert_eq!(u.observe_post_compaction_prompt(9055, 3000), Some(expected));
        }
        // A real prompt below trigger resets the streak even after an optimistic estimate.
        assert_eq!(u.record(1000, 3000), 0);
        assert_eq!(u.observe_post_compaction_prompt(1500, 3000), None);
        assert_eq!(u.record(1000, 3000), 0);
        assert_eq!(u.observe_post_compaction_prompt(9055, 3000), Some(1));
    }

    /// Why: #3764.
    #[test]
    fn omitted_usage_across_consecutive_compactions_preserves_streak() {
        let mut u = UnproductiveCompactions::new();
        // Turn 1 compacts (local < trigger); Turn 2 omits usage and compacts again -> counts as 1, 2, 3.
        assert_eq!(u.record(1000, 3000), 0);
        assert_eq!(u.record(1000, 3000), 1);
        assert_eq!(u.record(1000, 3000), 2);
        assert_eq!(u.record(1000, 3000), 3);
        // Mixed: a local >= trigger compaction after an unconfirmed optimistic one adds both.
        let mut mixed = UnproductiveCompactions::new();
        assert_eq!(mixed.record(3500, 3000), 1);
        assert_eq!(mixed.record(1000, 3000), 0);
        assert_eq!(mixed.record(3500, 3000), 3);
    }
}
