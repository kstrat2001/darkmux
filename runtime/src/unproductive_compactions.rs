//! The run of compactions that leave the thread at or above their trigger: #2793, #2805.

#[derive(Debug, Default)]
pub struct UnproductiveCompactions {
    consecutive: u32,
}

impl UnproductiveCompactions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the run length.
    pub fn record(&mut self, tokens_after: u32, trigger: u32) -> u32 {
        self.consecutive = if tokens_after >= trigger { self.consecutive.saturating_add(1) } else { 0 };
        self.consecutive
    }

    /// Why a turn with no compaction ends the episode: #2805.
    pub fn end_episode(&mut self) {
        self.consecutive = 0;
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
}
