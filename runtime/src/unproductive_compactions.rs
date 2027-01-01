//! The run of compactions that leave the thread at or above their trigger: #2793, #2805.

use std::collections::BTreeSet;

use crate::cycle_detector::same_call_args;
use crate::lmstudio::ToolCall;
use crate::loop_runner::PromptAnchor;

/// Requests closer in size than this can honestly have the same count: #3764.
const SAME_SIZE_CHARS: usize = 16;

/// The thread a compaction left, by the runtime's estimate.
pub struct Compacted<'a> {
    pub tokens: u32,
    /// Without the turn the model has not answered.
    pub answered_chars: usize,
    /// The calls of the turn the model has not answered.
    pub unanswered_calls: &'a [ToolCall],
}

/// A compaction that is not unproductive by the estimate, until the endpoint counts it: #3764.
#[derive(Debug, Clone, Copy)]
struct Uncounted {
    tokens: u32,
    answered_chars: usize,
    only_repeats: bool,
}

#[derive(Debug, Default)]
pub struct UnproductiveCompactions {
    consecutive: u32,
    /// What the latest unproductive compaction left.
    left_tokens: u32,
    uncounted: Option<Uncounted>,
    tool_schema_chars: usize,
    latest: Option<PromptAnchor>,
    /// The smallest request the endpoint counted, where its text weighs the least beside the
    /// tool schemas.
    smallest: Option<PromptAnchor>,
    made: BTreeSet<(String, String)>,
}

impl UnproductiveCompactions {
    pub fn new(tool_schema_chars: usize) -> Self {
        Self { tool_schema_chars, ..Self::default() }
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
        if is_unproductive(left.tokens, at_four_chars(left.answered_chars), only_repeats, trigger) {
            return self.count(left.tokens);
        }
        let Compacted { tokens, answered_chars, .. } = left;
        self.uncounted = Some(Uncounted { tokens, answered_chars, only_repeats });
        0
    }

    /// A call returned, with the endpoint's count of its request when it gave one. The next
    /// trigger reads the first count after a compaction, so it overrules the estimate: #3764.
    pub fn replied(&mut self, counted: Option<PromptAnchor>, trigger: u32) {
        let fresh = self.fresh(counted);
        let Some(left) = self.uncounted else { return };
        let tokens = fresh.map_or(0, |c| c.tokens);
        let answered = self.at_least(left.answered_chars);
        if is_unproductive(tokens, answered, left.only_repeats, trigger) {
            self.uncounted = None;
            self.count(tokens);
        } else {
            self.uncounted = Some(Uncounted { tokens: left.tokens.max(tokens), ..left });
            self.settle(trigger);
        }
    }

    /// Why a count that did not move with its request says nothing: #854.
    fn fresh(&mut self, counted: Option<PromptAnchor>) -> Option<PromptAnchor> {
        let frozen = |c: &PromptAnchor, last: PromptAnchor| {
            c.tokens == last.tokens && c.chars.abs_diff(last.chars) >= SAME_SIZE_CHARS
        };
        let fresh = counted.filter(|c| !self.latest.is_some_and(|last| frozen(c, last)));
        self.latest = fresh.or(self.latest);
        self.smallest = self.smallest.into_iter().chain(fresh).min_by_key(|c| c.chars);
        fresh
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
        *self = Self { latest: self.latest, smallest: self.smallest, ..Self::new(self.tool_schema_chars) };
    }

    /// What a thread of `chars` is at least, going by a smaller request the endpoint counted. Low
    /// on purpose: only a thread surely over its trigger may end a run, #3764.
    fn at_least(&self, chars: usize) -> u32 {
        let estimate = at_four_chars(chars + self.tool_schema_chars);
        match self.smallest {
            Some(s) if s.chars <= chars => estimate.max(s.tokens.saturating_add(at_four_chars(chars - s.chars))),
            _ => estimate,
        }
    }
}

fn at_four_chars(chars: usize) -> u32 {
    (chars / 4) as u32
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
        u.record(Compacted { tokens, answered_chars: tokens as usize * 4, unanswered_calls: &[read("a")] }, 500)
    }

    /// Only the unanswered turn is over the trigger, so its calls decide.
    fn large_turn(u: &mut UnproductiveCompactions, calls: &[ToolCall]) -> u32 {
        u.record(Compacted { tokens: 900, answered_chars: 400, unanswered_calls: calls }, 500)
    }

    #[test]
    fn consecutive_unproductive_compactions_accumulate() {
        let mut u = UnproductiveCompactions::new(0);
        assert_eq!([900, 700, 500].map(|tokens| still_large(&mut u, tokens)), [1, 2, 3]);
        let new_call = Compacted { tokens: 500, answered_chars: 2_000, unanswered_calls: &[read("new")] };
        assert_eq!(u.record(new_call, 500), 4, "a new call does not excuse an answered part over the trigger");
    }

    #[test]
    fn a_productive_compaction_ends_the_episode() {
        let mut u = UnproductiveCompactions::new(0);
        still_large(&mut u, 900);
        still_large(&mut u, 900);
        assert_eq!(still_large(&mut u, 499), 0);
        assert_eq!(large_turn(&mut u, &[read("a")]), 0, "the calls of the ended episode are forgotten");
    }

    #[test]
    fn an_uncompacted_turn_ends_the_episode() {
        let mut u = UnproductiveCompactions::new(0);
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
        let mut u = UnproductiveCompactions::new(0);
        let (p, q) = ([read("a"), read("b")], [read("c"), read("d")]);
        assert_eq!([&p, &q, &p, &q].map(|turn| large_turn(&mut u, turn)), [0, 0, 1, 2]);
        assert_eq!(large_turn(&mut u, &[read("b"), read("c")]), 3, "calls from two earlier turns");
        assert_eq!(large_turn(&mut u, &[read("a"), read("e")]), 0, "one new call is progress");
        assert_eq!(large_turn(&mut u, &[read("e")]), 1);
    }

    #[test]
    fn another_edit_of_one_file_is_a_new_call() {
        let edit = |new: &str| [call("edit", &format!(r#"{{"path":"a","new_string":"{new}"}}"#))];
        let mut u = UnproductiveCompactions::new(0);
        assert_eq!([edit("1"), edit("2"), edit("2")].map(|turn| large_turn(&mut u, &turn)), [0, 0, 1]);
    }

    /// One compaction the estimate puts at 300 of a 500 trigger, 100 of it an unanswered turn.
    fn counted(u: &mut UnproductiveCompactions, calls: &[ToolCall], count: Option<u32>) -> u32 {
        counted_at(u, 1_200, calls, count)
    }

    fn counted_at(u: &mut UnproductiveCompactions, chars: usize, calls: &[ToolCall], count: Option<u32>) -> u32 {
        let left = Compacted { tokens: 300, answered_chars: 800, unanswered_calls: calls };
        assert_eq!(u.record(left, 500), 0, "the estimate alone never counts it");
        u.replied(count.map(|tokens| PromptAnchor { chars, tokens }), 500);
        u.consecutive()
    }

    fn after_a_first_request(chars: usize, tokens: u32) -> UnproductiveCompactions {
        let mut u = UnproductiveCompactions::new(0);
        u.replied(Some(PromptAnchor { chars, tokens }), 500);
        u
    }

    #[test]
    fn the_endpoints_count_overrules_an_estimate_under_the_trigger() {
        // A first request of 100 tokens of text, so 200 tokens of answered thread add 100 to its count.
        let rows = [
            ("the answered part is surely over", 400, [700, 701, 702].map(Some), [1, 2, 3]),
            ("the answered part may be under", 399, [700, 701, 702].map(Some), [0, 0, 0]),
            ("the whole thread is under", 400, [499, 498, 497].map(Some), [0, 0, 0]),
            ("no count", 400, [None; 3], [0, 0, 0]),
            ("the count did not move", 400, [Some(400); 3], [0, 0, 0]),
        ];
        for (name, first, counts, expected) in rows {
            let mut u = after_a_first_request(400, first);
            let runs = [("a", counts[0]), ("b", counts[1]), ("c", counts[2])];
            assert_eq!(runs.map(|(path, count)| counted(&mut u, &[read(path)], count)), expected, "{name}");
        }
        let mut u = after_a_first_request(400, 100);
        let repeats = [700, 701, 702].map(|count| counted(&mut u, &[read("a")], Some(count)));
        assert_eq!(repeats, [0, 1, 2], "an unanswered turn that only repeats is not progress");
    }

    #[test]
    fn a_count_is_frozen_only_when_its_request_changed_size() {
        for (sizes, expected) in [([1_200, 1_216, 1_232], [1, 0, 0]), ([1_200, 1_300, 1_310], [1, 0, 0]), ([1_200, 1_215, 1_200], [1, 2, 3])] {
            let mut u = after_a_first_request(400, 400);
            let runs = [("a", sizes[0]), ("b", sizes[1]), ("c", sizes[2])];
            assert_eq!(runs.map(|(path, chars)| counted_at(&mut u, chars, &[read(path)], Some(700))), expected, "{sizes:?}");
        }
    }

    #[test]
    fn the_tool_schemas_count_where_no_small_request_measured_them() {
        for (schema_chars, expected) in [(1_200, 1), (1_199, 0)] {
            let mut u = UnproductiveCompactions::new(schema_chars);
            u.end_episode();
            assert_eq!(counted(&mut u, &[read("a")], Some(700)), expected, "{schema_chars}");
        }
    }

    #[test]
    fn the_smallest_request_measures_the_answered_part() {
        let mut u = after_a_first_request(400, 400);
        u.replied(Some(PromptAnchor { chars: 600, tokens: 9_000 }), 500);
        assert_eq!(counted(&mut u, &[read("a")], Some(700)), 1, "a later, larger request changes nothing");
        let mut u = after_a_first_request(900, 9_000);
        assert_eq!(counted(&mut u, &[read("a")], Some(700)), 0, "a request larger than the answered part says nothing of it");
        let mut u = after_a_first_request(400, 400);
        u.end_episode();
        assert_eq!(counted(&mut u, &[read("a")], Some(700)), 1, "the end of an episode keeps the measure");
    }

    #[test]
    fn only_the_first_count_after_a_compaction_judges_it_and_once() {
        let mut u = after_a_first_request(400, 400);
        let later = |u: &mut UnproductiveCompactions, tokens| u.replied(Some(PromptAnchor { chars: 1_200, tokens }), 500);
        assert_eq!(still_large(&mut u, 900), 1);
        later(&mut u, 900);
        assert_eq!(u.consecutive(), 1, "the estimate had already counted it");
        assert_eq!(counted(&mut u, &[read("b")], Some(700)), 2);
        assert_eq!(u.left_tokens(), 700);
        later(&mut u, 800);
        assert_eq!((u.consecutive(), u.left_tokens()), (2, 700), "a later call in the turn changes nothing");
        assert_eq!(counted(&mut u, &[read("c")], Some(499)), 0, "a healthy count ends the run");
        assert_eq!(large_turn(&mut u, &[read("c")]), 0, "and forgets its calls");
    }

    #[test]
    fn a_count_under_an_estimate_over_the_trigger_keeps_the_calls() {
        let mut u = UnproductiveCompactions::new(0);
        assert_eq!(large_turn(&mut u, &[read("a")]), 0);
        u.replied(Some(PromptAnchor { chars: 3_600, tokens: 400 }), 500);
        assert_eq!(large_turn(&mut u, &[read("a")]), 1, "the trigger still reads the larger estimate");
    }
}
