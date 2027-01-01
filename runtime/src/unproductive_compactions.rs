//! The run of compactions that leave the thread at or above their trigger: #2793, #2805.

use std::collections::BTreeSet;

use crate::cycle_detector::same_call_args;
use crate::lmstudio::ToolCall;

/// The thread a compaction left, by the runtime's estimate.
pub struct Compacted<'a> {
    pub tokens: u32,
    /// Without the turn the model has not answered.
    pub answered_tokens: u32,
    /// The turn the model has not answered, at the ruler for text the endpoint has not counted.
    pub unanswered_tokens: u32,
    /// The calls of the turn the model has not answered.
    pub unanswered_calls: &'a [ToolCall],
}

/// A compaction that is not unproductive by the estimate, until the endpoint counts it: #3764.
#[derive(Debug, Clone, Copy)]
struct Uncounted {
    tokens: u32,
    unanswered_tokens: u32,
    only_repeats: bool,
}

#[derive(Debug, Default)]
pub struct UnproductiveCompactions {
    consecutive: u32,
    /// What the latest unproductive compaction left.
    left_tokens: u32,
    uncounted: Option<Uncounted>,
    made: BTreeSet<(String, String)>,
}

impl UnproductiveCompactions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }

    pub fn left_tokens(&self) -> u32 {
        self.left_tokens
    }

    /// Returns the run length. A large turn that made a new call is progress: #2805.
    pub fn record(&mut self, left: Compacted, trigger: u32) -> u32 {
        // The thread before this one was never counted, so its estimate stands.
        self.settle(trigger);
        let only_repeats = self.only_repeats(left.unanswered_calls);
        if is_unproductive(left.tokens, left.answered_tokens, only_repeats, trigger) {
            return self.count(left.tokens);
        }
        let Compacted { tokens, unanswered_tokens, .. } = left;
        self.uncounted = Some(Uncounted { tokens, unanswered_tokens, only_repeats });
        0
    }

    /// The first call after a compaction returned, with the endpoint's count of the prompt when
    /// it gave one. The next trigger reads that count, so it overrules the estimate: #3764.
    pub fn first_reply(&mut self, counted: Option<u32>, trigger: u32) {
        let Some(left) = self.uncounted else { return };
        let tokens = counted.unwrap_or(0);
        let answered = tokens.saturating_sub(left.unanswered_tokens);
        if is_unproductive(tokens, answered, left.only_repeats, trigger) {
            self.uncounted = None;
            self.count(tokens);
        } else {
            self.uncounted = Some(Uncounted { tokens: left.tokens.max(tokens), ..left });
            self.settle(trigger);
        }
    }

    fn count(&mut self, tokens: u32) -> u32 {
        self.consecutive = self.consecutive.saturating_add(1);
        self.left_tokens = tokens;
        self.consecutive
    }

    /// The latest compaction was not unproductive: the run ends, and the calls are forgotten
    /// once the thread is under the trigger.
    fn settle(&mut self, trigger: u32) {
        match self.uncounted.take() {
            Some(left) if left.tokens < trigger => self.end_episode(),
            Some(_) => self.consecutive = 0,
            None => {}
        }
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

fn is_unproductive(tokens: u32, answered_tokens: u32, only_repeats: bool, trigger: u32) -> bool {
    tokens >= trigger && (answered_tokens >= trigger || only_repeats)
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
        u.record(Compacted { tokens, answered_tokens: tokens, unanswered_tokens: 0, unanswered_calls: &[read("a")] }, 500)
    }

    /// Only the unanswered turn is over the trigger, so its calls decide.
    fn large_turn(u: &mut UnproductiveCompactions, calls: &[ToolCall]) -> u32 {
        u.record(Compacted { tokens: 900, answered_tokens: 100, unanswered_tokens: 800, unanswered_calls: calls }, 500)
    }

    #[test]
    fn consecutive_unproductive_compactions_accumulate() {
        let mut u = UnproductiveCompactions::new();
        assert_eq!([900, 700, 500].map(|tokens| still_large(&mut u, tokens)), [1, 2, 3]);
        let new_call = Compacted { tokens: 500, answered_tokens: 500, unanswered_tokens: 0, unanswered_calls: &[read("new")] };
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

    /// One compaction the estimate puts at 300 of a 500 trigger, 100 of it an unanswered turn.
    fn counted(u: &mut UnproductiveCompactions, calls: &[ToolCall], count: Option<u32>) -> u32 {
        let left = Compacted { tokens: 300, answered_tokens: 200, unanswered_tokens: 100, unanswered_calls: calls };
        assert_eq!(u.record(left, 500), 0, "the estimate alone never counts it");
        u.first_reply(count, 500);
        u.consecutive()
    }

    #[test]
    fn the_endpoints_count_overrules_an_estimate_under_the_trigger() {
        let rows = [
            ("still over without the unanswered turn", Some(600), [1, 2, 3]),
            ("over only with a new unanswered turn", Some(599), [0, 0, 0]),
            ("under the trigger", Some(499), [0, 0, 0]),
            ("no count", None, [0, 0, 0]),
        ];
        for (name, count, expected) in rows {
            let mut u = UnproductiveCompactions::new();
            let runs = ["a", "b", "c"].map(|path| counted(&mut u, &[read(path)], count));
            assert_eq!(runs, expected, "{name}");
        }
        let mut u = UnproductiveCompactions::new();
        let repeats = [(); 3].map(|()| counted(&mut u, &[read("a")], Some(599)));
        assert_eq!(repeats, [0, 1, 2], "an unanswered turn that only repeats is not progress");
    }

    #[test]
    fn only_the_first_count_after_a_compaction_judges_it_and_once() {
        let mut u = UnproductiveCompactions::new();
        assert_eq!(still_large(&mut u, 900), 1);
        u.first_reply(Some(900), 500);
        assert_eq!(u.consecutive(), 1, "the estimate had already counted it");
        assert_eq!(counted(&mut u, &[read("b")], Some(700)), 2);
        assert_eq!(u.left_tokens(), 700);
        u.first_reply(Some(800), 500);
        assert_eq!((u.consecutive(), u.left_tokens()), (2, 700), "a later call in the turn changes nothing");
        assert_eq!(counted(&mut u, &[read("c")], Some(499)), 0, "a healthy count ends the run");
        assert_eq!(counted(&mut u, &[read("c")], Some(599)), 0, "and forgets its calls");
    }
}
