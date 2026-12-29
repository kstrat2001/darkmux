//! The run of compactions that leave the thread at or above their trigger: #2793, #2805.

use std::collections::BTreeSet;

use crate::cycle_detector::same_call_args;
use crate::lmstudio::ToolCall;

/// The thread a compaction left.
pub struct Compacted<'a> {
    pub tokens: u32,
    /// Without the turn the model has not answered.
    pub answered_tokens: u32,
    /// The calls of the turn the model has not answered.
    pub unanswered_calls: &'a [ToolCall],
}

#[derive(Debug, Default)]
pub struct UnproductiveCompactions {
    consecutive: u32,
    made: BTreeSet<(String, String)>,
}

impl UnproductiveCompactions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the run length. A large turn that made a new call is progress: #2805.
    pub fn record(&mut self, left: Compacted, trigger: u32) -> u32 {
        if left.tokens < trigger {
            self.end_episode();
            return 0;
        }
        let only_repeats = self.only_repeats(left.unanswered_calls);
        let unproductive = left.answered_tokens >= trigger || only_repeats;
        self.consecutive = if unproductive { self.consecutive.saturating_add(1) } else { 0 };
        self.consecutive
    }

    /// Whether this episode already made every one of `calls`; remembers them.
    fn only_repeats(&mut self, calls: &[ToolCall]) -> bool {
        let calls: BTreeSet<(String, String)> = calls
            .iter()
            .map(|c| (c.function.name.clone(), same_call_args(&c.function.name, &c.function.arguments)))
            .collect();
        let repeats = calls.is_subset(&self.made);
        self.made.extend(calls);
        repeats
    }

    /// Why a turn with no compaction ends the episode: #2805.
    pub fn end_episode(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(name: &str, args: &str) -> ToolCall {
        serde_json::from_value(serde_json::json!({
            "id": "c", "type": "function", "function": {"name": name, "arguments": args}
        }))
        .unwrap()
    }

    fn read(path: &str) -> ToolCall {
        call("read", &format!(r#"{{"path":"{path}"}}"#))
    }

    /// The answered part alone is `tokens`, so the calls decide nothing.
    fn still_large(u: &mut UnproductiveCompactions, tokens: u32) -> u32 {
        u.record(Compacted { tokens, answered_tokens: tokens, unanswered_calls: &[read("a")] }, 500)
    }

    /// Only the unanswered turn is over the trigger, so its calls decide.
    fn large_turn(u: &mut UnproductiveCompactions, calls: &[ToolCall]) -> u32 {
        u.record(Compacted { tokens: 900, answered_tokens: 100, unanswered_calls: calls }, 500)
    }

    #[test]
    fn consecutive_unproductive_compactions_accumulate() {
        let mut u = UnproductiveCompactions::new();
        assert_eq!([900, 700, 500].map(|tokens| still_large(&mut u, tokens)), [1, 2, 3]);
        let new_call = Compacted { tokens: 500, answered_tokens: 500, unanswered_calls: &[read("new")] };
        assert_eq!(u.record(new_call, 500), 4, "a new call does not excuse an answered part over the trigger");
    }

    #[test]
    fn a_productive_compaction_ends_the_episode() {
        let mut u = UnproductiveCompactions::new();
        still_large(&mut u, 900);
        still_large(&mut u, 900);
        assert_eq!(still_large(&mut u, 499), 0);
        assert_eq!(large_turn(&mut u, &[read("a")]), 0, "the calls of the ended episode are forgotten");
    }

    #[test]
    fn an_uncompacted_turn_ends_the_episode() {
        let mut u = UnproductiveCompactions::new();
        for _ in 0..3 {
            still_large(&mut u, 900);
        }
        u.end_episode();
        assert_eq!(large_turn(&mut u, &[read("a")]), 0, "the calls of the ended episode are forgotten");
        for expected in 1..=3 {
            assert_eq!(still_large(&mut u, 900), expected, "the count restarts after the healthy turn");
        }
    }

    #[test]
    fn a_large_turn_counts_only_when_it_repeats_every_call() {
        let mut u = UnproductiveCompactions::new();
        let (p, q) = ([read("a"), read("b")], [read("c"), read("d")]);
        assert_eq!([&p, &q, &p, &q].map(|turn| large_turn(&mut u, turn)), [0, 0, 1, 2]);
        assert_eq!(large_turn(&mut u, &[read("b"), read("c")]), 3, "calls from two earlier turns");
        assert_eq!(large_turn(&mut u, &[read("a"), read("e")]), 0, "one new call is progress");
        assert_eq!(large_turn(&mut u, &[read("e")]), 1);
    }

    #[test]
    fn another_edit_of_one_file_is_a_new_call() {
        let edit = |new: &str| [call("edit", &format!(r#"{{"path":"a","new_string":"{new}"}}"#))];
        let mut u = UnproductiveCompactions::new();
        assert_eq!([edit("1"), edit("2"), edit("2")].map(|turn| large_turn(&mut u, &turn)), [0, 0, 1]);
    }
}
