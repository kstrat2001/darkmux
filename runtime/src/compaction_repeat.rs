//! Counts compactions whose next turn inspects exactly what the turn before
//! them inspected: #3013.

use std::collections::BTreeSet;

use crate::lmstudio::ToolCall;
use crate::tools::Tool;
use crate::cycle_detector::canonical_args;

/// The cycle detector's canonical arguments, so two ranges of one file differ: #3013.
pub type Inspected = (&'static str, String);

/// Empty when the turn did anything but inspect; an empty set is never a repeat: #3013.
pub fn inspected_set(calls: &[ToolCall]) -> BTreeSet<Inspected> {
    let mut set = BTreeSet::new();
    for call in calls {
        let Some(tool) = Tool::from_name(&call.function.name).filter(|t| t.inspects_only()) else {
            return BTreeSet::new();
        };
        set.insert((tool.name(), canonical_args(tool.name(), &call.function.arguments)));
    }
    set
}

#[derive(Debug, Default)]
pub struct CompactionRepeat {
    last: BTreeSet<Inspected>,
    reference: Option<BTreeSet<Inspected>>,
    consecutive: u32,
}

impl CompactionRepeat {
    pub fn new() -> Self {
        Self::default()
    }

    /// A compaction after a turn that was not a pure inspection ends the run: #3013.
    pub fn compacted(&mut self) {
        if self.last.is_empty() {
            self.consecutive = 0;
            self.reference = None;
        } else {
            self.reference = Some(self.last.clone());
        }
    }

    /// Compared only when a compaction sits directly before this turn: #3013.
    pub fn record_turn(&mut self, set: BTreeSet<Inspected>) {
        if let Some(reference) = self.reference.take() {
            if !set.is_empty() && set == reference {
                self.consecutive = self.consecutive.saturating_add(1);
            } else {
                self.consecutive = 0;
            }
        }
        self.last = set;
    }

    pub fn consecutive(&self) -> u32 {
        self.consecutive
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(paths: &[&str]) -> BTreeSet<Inspected> {
        paths.iter().map(|p| ("read", (*p).to_string())).collect()
    }

    /// The #3013 shape: read the same files, compact, read them again.
    #[test]
    fn the_same_read_set_after_each_compaction_is_counted_across_compactions() {
        let mut d = CompactionRepeat::new();
        d.record_turn(set(&["a", "b", "c", "d"]));
        for expected in 1..=5 {
            d.compacted();
            d.record_turn(set(&["a", "b", "c", "d"]));
            assert_eq!(d.consecutive(), expected);
        }
    }

    #[test]
    fn a_post_compaction_turn_that_reads_something_else_ends_the_run() {
        let mut d = CompactionRepeat::new();
        d.record_turn(set(&["a"]));
        d.compacted();
        d.record_turn(set(&["a"]));
        assert_eq!(d.consecutive(), 1);
        d.compacted();
        d.record_turn(set(&["b"]));
        assert_eq!(d.consecutive(), 0, "a different read set is progress");
    }

    #[test]
    fn a_turn_that_did_not_only_inspect_is_never_a_repeat() {
        let mut d = CompactionRepeat::new();
        d.record_turn(BTreeSet::new());
        d.compacted();
        d.record_turn(BTreeSet::new());
        assert_eq!(d.consecutive(), 0, "an empty set matches nothing, not even itself");
    }

    #[test]
    fn a_turn_between_compactions_does_not_reset_the_count() {
        let mut d = CompactionRepeat::new();
        d.record_turn(set(&["a"]));
        d.compacted();
        d.record_turn(set(&["a"]));
        d.record_turn(set(&["a"]));
        assert_eq!(d.consecutive(), 1, "no compaction before it: compared to nothing");
        d.compacted();
        d.record_turn(set(&["a"]));
        assert_eq!(d.consecutive(), 2);
    }

    fn call(name: &str, args: &str) -> ToolCall {
        serde_json::from_value(serde_json::json!({
            "id": "c", "type": "function", "function": {"name": name, "arguments": args}
        }))
        .unwrap()
    }

    #[test]
    fn only_a_turn_of_pure_inspection_has_a_set() {
        let reads = [call("read", r#"{"path":"/w/a"}"#), call("read", r#"{"path":"/w/b"}"#)];
        assert_eq!(inspected_set(&reads).len(), 2);
        let mixed = [call("read", r#"{"path":"/w/a"}"#), call("bash", r#"{"command":"ls"}"#)];
        assert!(inspected_set(&mixed).is_empty(), "a command ran: not a re-read");
        let edit = [call("edit", r#"{"path":"/w/a"}"#)];
        assert!(inspected_set(&edit).is_empty(), "re-editing is progress");
        let ranges = [call("read", r#"{"path":"/w/a","offset":1,"limit":50}"#)];
        let later = [call("read", r#"{"path":"/w/a","offset":51,"limit":50}"#)];
        assert_ne!(inspected_set(&ranges), inspected_set(&later), "another range of one file is not a re-read");
    }
}
