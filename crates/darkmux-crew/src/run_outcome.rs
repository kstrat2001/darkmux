//! A three-state summary of how completely a run covered its docket, so a mostly finished run is
//! `Partial`, not `Empty`. Why: #1876, #1877.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunOutcome {
    Complete,
    /// `reasons` names each shortfall with real numbers from the run's own data, never a fixed string.
    Partial { reasons: Vec<String> },
    Empty { reason: String },
    /// (#1881) Read-only fallback for a newer darkmux's `state`. It re-serializes as `unknown`, so saving a
    /// loaded envelope back would lose the original value.
    #[serde(other)]
    Unknown,
}

impl RunOutcome {
    pub fn is_complete(&self) -> bool {
        matches!(self, RunOutcome::Complete)
    }

    pub fn is_partial(&self) -> bool {
        matches!(self, RunOutcome::Partial { .. })
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, RunOutcome::Unknown)
    }

    pub fn is_empty(&self) -> bool {
        matches!(self, RunOutcome::Empty { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_helpers_match_their_own_variant_only() {
        let complete = RunOutcome::Complete;
        assert!(complete.is_complete());
        assert!(!complete.is_partial());
        assert!(!complete.is_empty());

        let partial = RunOutcome::Partial { reasons: vec!["11 of 134 flags went unjudged".to_string()] };
        assert!(!partial.is_complete());
        assert!(partial.is_partial());
        assert!(!partial.is_empty());

        let empty = RunOutcome::Empty { reason: "no usable ruling on any flag".to_string() };
        assert!(!empty.is_complete());
        assert!(!empty.is_partial());
        assert!(empty.is_empty());

        let unknown = RunOutcome::Unknown;
        assert!(!unknown.is_complete());
        assert!(!unknown.is_partial());
        assert!(!unknown.is_empty());
        assert!(unknown.is_unknown());
        assert!(!complete.is_unknown());
    }

    /// Works even though `Partial` and `Empty` carry data: serde buffers the tagged value first.
    #[test]
    fn an_unrecognized_state_degrades_to_unknown_instead_of_failing_to_parse() {
        let json = r#"{"state":"throttled","some_future_field":123}"#;
        let outcome: RunOutcome = serde_json::from_str(json).expect("must degrade, not error");
        assert_eq!(outcome, RunOutcome::Unknown);
    }

    #[test]
    fn serde_round_trips_every_variant_with_the_tagged_shape() {
        for outcome in [
            RunOutcome::Complete,
            RunOutcome::Partial { reasons: vec!["a".to_string(), "b".to_string()] },
            RunOutcome::Empty { reason: "dead run".to_string() },
        ] {
            let json = serde_json::to_string(&outcome).unwrap();
            let back: RunOutcome = serde_json::from_str(&json).unwrap();
            assert_eq!(back, outcome);
        }
        let json = serde_json::to_string(&RunOutcome::Complete).unwrap();
        assert_eq!(json, r#"{"state":"complete"}"#);
        let json = serde_json::to_string(&RunOutcome::Partial { reasons: vec!["x".to_string()] }).unwrap();
        assert_eq!(json, r#"{"state":"partial","reasons":["x"]}"#);
        let json = serde_json::to_string(&RunOutcome::Empty { reason: "y".to_string() }).unwrap();
        assert_eq!(json, r#"{"state":"empty","reason":"y"}"#);
    }
}
