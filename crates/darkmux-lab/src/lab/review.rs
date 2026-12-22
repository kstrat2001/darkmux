//! (#2310) The recorded shape of a PR review run, and its mapping onto a [`RunOutcome`]. Nothing here dispatches:
//! past runs' envelopes must still parse for `darkmux-serve` to render them.

use super::bundle::BundleSkipReport;
use darkmux_crew::run_outcome::RunOutcome;
// The run emitter aliases keep their review-era names. Why: #1877.
pub use darkmux_crew::run_obs::{NullEmitter, RunEmitter as ReviewEmitter};
pub use darkmux_crew::run_record::{
    seat_identifier, staffing_snapshot, MemberRecord, SeatStaffingSnapshot, StaffingSnapshot, StepRecord,
};
use serde::{Deserialize, Serialize};



pub use darkmux_gestalt::ExecMode;


/// `anchor` is `None` as parsed; extraction needed the diff, so it happened at dedup.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeFlag {
    pub bundle_id: String,
    pub fact_family: String,
    /// The namespaced LM Studio identifier, so a mixed-model seat's flags stay attributable.
    pub member: String,
    pub draw: u32,
    pub charge_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<String>,
    /// Same-site duplicates this flag absorbed: aggregated, never discarded, so a false cut still shows. Why: #1299.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub also_flagged: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DedupStats {
    pub raw: usize,
    pub deduped: usize,
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JudgeRuling {
    Confirmed,
    NeedsCheck,
    FalsePositive,
    /// No recognizable ruling after one retry.
    Unparsed,
    /// One failed dispatch is recorded here rather than aborting the whole docket.
    Error,
    /// A newer darkmux's value; never written by this build. Why: #3035.
    #[serde(other)]
    Unknown,
}

/// `pass` is `1` or `2` (double-confirm). A retried pass keeps only the retry's record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgeRecord {
    pub ruling: JudgeRuling,
    pub decisive_evidence: String,
    pub note_for_author: String,
    pub pass: u8,
    pub seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    Confirmed,
    NeedsCheck,
    Archived,
    /// A newer darkmux's value; never written by this build. Why: #3035.
    #[serde(other)]
    Unknown,
}

/// Why: #1260.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyRuling {
    /// Posted without the manual-verification marker.
    Verified,
    /// Demoted to [`Tier::Archived`].
    Refuted,
    /// The deciding fact lies outside the evidence: stays confirmed, with the marker.
    Uncertain,
    /// No recognizable ruling after one retry.
    Unparsed,
    /// Before 4.0, also a call skipped because the token budget ran out. Why: #2902.
    Error,
    /// A newer darkmux's value; never written by this build. Why: #3035.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerifyRecord {
    pub ruling: VerifyRuling,
    pub decisive_evidence: String,
    pub note_for_author: String,
    pub seconds: f64,
    pub model: String,
}

/// Pass 2 is present only when pass 1 was `confirmed`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JudgedFlag {
    pub flag: ProbeFlag,
    pub pass1: JudgeRecord,
    pub pass2: Option<JudgeRecord>,
    pub tier: Tier,
    /// The judge itself was unsure: pass 2 disagreed with a `confirmed` pass 1.
    pub demoted_by_pass2: bool,
    /// Not serialized without a `review-verify` seat, so those envelopes keep their shape. Why: #1260.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<VerifyRecord>,
    /// The tier is then `Archived`. Why: #1260.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub demoted_by_verify: bool,
    /// Read-only, for old envelopes: `darkmux_crew::absence_backstop` does this check now. Why: #1748, #2310.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub absence_backstop: Option<AbsenceBackstopNote>,
}

/// Read-only, for old envelopes. Why: #1748, #2310.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbsenceBackstopNote {
    pub token: String,
    pub file: String,
    /// `None` when the token spans a line wrap: still a contradiction, with no one line to cite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}


/// A count, never a drop. Why: #1299.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NeedsCheckCluster {
    pub file: String,
    pub mechanism: String,
    pub count: usize,
}


/// Read-only, for old envelopes. `stage` is the old pipeline's label (`probe`, `judge-pass1`). Why: #1260.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DispatchBudgetRecord {
    pub stage: String,
    pub max_tokens: u64,
    pub used_tokens: u64,
    pub exhausted: bool,
    /// Pre-4.0 only; always 0 now. Why: #2902.
    pub skipped_calls: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ReviewEnvelope {
    pub case_id: String,
    pub crew: String,
    pub mode: String,
    pub members: Vec<MemberRecord>,
    pub steps: Vec<StepRecord>,
    pub bundles: usize,
    pub raw_flags: usize,
    pub deduped_flags: usize,
    pub flags: Vec<ProbeFlag>,
    pub judged: Vec<JudgedFlag>,
    pub confirmed: usize,
    pub needs_check: usize,
    pub archived: usize,
    /// Not serialized when zero. Why: #1260.
    #[serde(default, skip_serializing_if = "usize_is_zero")]
    pub verified: usize,
    /// Why: #1260.
    #[serde(default, skip_serializing_if = "usize_is_zero")]
    pub refuted: usize,
    /// Set when no probe drew anything usable: a degenerate run is loud, never a silent pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degenerate: Option<String>,
    /// Two envelopes must share this before their tiers are comparable.
    pub fingerprint: serde_json::Value,
    /// The staffing as run, since `crew` is only a name whose definition can change. `None` before #1247, never
    /// an empty snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staffing: Option<StaffingSnapshot>,
    /// Non-fatal findings the operator should read. Not serialized when empty. Why: #1260.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Remote buckets only; not serialized on local runs. Skipped calls appear only before 4.0. Why: #1260, #2902.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dispatch_budgets: Vec<DispatchBudgetRecord>,
    /// Never a drop: the counts sum to `needs_check`. Empty when the tier was small enough to render raw.
    /// Why: #1299.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs_check_clusters: Vec<NeedsCheckCluster>,
    /// `None` when no decline accounting was available, as with an external bundler. Why: #1605.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_skip: Option<BundleSkipReport>,
    /// Set only when a pinned plugin declined the diff and the built-in bundler ran instead. Why: #2119.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundler_fallback: Option<String>,
    /// Typed, so a reader never matches on `degenerate`'s prose. Why: #1605.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degenerate_kind: Option<DegenerateKind>,
    /// Not serialized when zero. Why: #1605.
    #[serde(default, skip_serializing_if = "usize_is_zero")]
    pub probe_retries: usize,
}

/// Why: #1605.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegenerateKind {
    /// Nothing here to review: a neutral comment, never a failed run. Why: #1605.
    BenignEmpty,
    /// Real code in a language the built-in bundler does not parse: neutral, but the note names what went
    /// unreviewed. Why: #1762.
    UnsupportedLanguage,
    /// Anything else: loud, never a silent pass. Why: #1605.
    Error,
    /// A newer darkmux's value; never written by this build. Why: #3035.
    #[serde(other)]
    Unknown,
}

/// Keeps envelopes without a verify seat in their old shape. Why: #1260.
fn usize_is_zero(n: &usize) -> bool {
    *n == 0
}

/// Whether the run produced any signal. Never `Partial`: only an envelope from before 4.0 could be. Why: #1876.
pub fn review_outcome(env: &ReviewEnvelope) -> RunOutcome {
    if let Some(reason) = &env.degenerate {
        return RunOutcome::Empty { reason: reason.clone() };
    }
    RunOutcome::Complete
}

/// Whether the mission board should flag the run; not [`review_outcome`], which never reads `warnings`. A diff
/// with nothing to review stays healthy, any warning does not. Why: #1654, #1876.
pub fn review_mission_outcome(env: &ReviewEnvelope) -> RunOutcome {
    let neutral_zero_bundle = matches!(
        env.degenerate_kind,
        Some(DegenerateKind::BenignEmpty) | Some(DegenerateKind::UnsupportedLanguage)
    );
    if let Some(reason) = &env.degenerate {
        if !neutral_zero_bundle {
            return RunOutcome::Empty { reason: reason.clone() };
        }
    }
    if !env.warnings.is_empty() {
        return RunOutcome::Partial { reasons: env.warnings.clone() };
    }
    RunOutcome::Complete
}



#[cfg(test)]
mod tests {
    use super::*;

    /// `darkmux-serve` swallows a parse failure into an empty list, so a renamed field would silently hide every
    /// past review. This recording is the guard. Why: #2310.
    const RECORDED_ENVELOPE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/review-envelope/envelope.json"
    ));

    fn recorded() -> ReviewEnvelope {
        serde_json::from_str(RECORDED_ENVELOPE)
            .expect("a real recorded review envelope must still deserialize into ReviewEnvelope")
    }

    #[test]
    fn a_recorded_envelope_still_deserializes_with_its_counts_and_tiers_intact() {
        let env = recorded();
        assert_eq!(env.mode, "sequential");
        assert_eq!(env.bundles, 4);
        assert_eq!((env.raw_flags, env.deduped_flags), (5, 4));
        assert_eq!((env.confirmed, env.needs_check, env.archived), (1, 1, 2));
        assert_eq!(env.judged.len(), 4, "every judged flag survives the round trip");
        assert_eq!(env.members.len(), 5, "the per-seat member records survive");
        assert!(
            env.judged.iter().any(|j| j.tier == Tier::Confirmed),
            "the tier enum must still decode the recorded spelling"
        );
    }

    /// Catches a field that silently stopped being emitted.
    #[test]
    fn a_recorded_envelope_round_trips_through_the_types() {
        let env = recorded();
        let again: ReviewEnvelope =
            serde_json::from_str(&serde_json::to_string(&env).expect("re-serializes"))
                .expect("re-deserializes");
        assert_eq!(again.confirmed, env.confirmed);
        assert_eq!(again.judged.len(), env.judged.len());
        assert_eq!(again.members.len(), env.members.len());
    }

    /// Neither mapping has a production caller left, so only these tests exercise them.
    #[test]
    fn both_outcome_mappings_read_a_clean_recorded_envelope_as_complete() {
        let env = recorded();
        assert!(env.degenerate.is_none(), "fixture sanity: this recording is not degenerate");
        assert!(matches!(review_outcome(&env), RunOutcome::Complete), "{:?}", review_outcome(&env));
        assert!(
            matches!(review_mission_outcome(&env), RunOutcome::Complete),
            "{:?}",
            review_mission_outcome(&env)
        );
    }

    /// The neutral zero-bundle kinds are the exception: they stay Complete.
    #[test]
    fn a_degenerate_recorded_envelope_maps_to_empty_except_for_the_neutral_kinds() {
        let mut env = recorded();
        env.degenerate = Some("no bundles resolved".to_string());
        env.degenerate_kind = Some(DegenerateKind::Error);
        assert!(matches!(review_outcome(&env), RunOutcome::Empty { .. }));
        assert!(matches!(review_mission_outcome(&env), RunOutcome::Empty { .. }));

        env.degenerate_kind = Some(DegenerateKind::BenignEmpty);
        assert!(
            matches!(review_mission_outcome(&env), RunOutcome::Complete),
            "a benign zero-bundle run must not fail the mission mapping"
        );
    }

    /// Why: #3035.
    #[test]
    fn an_enum_value_from_a_newer_darkmux_reads_as_unknown() {
        fn read<T: serde::de::DeserializeOwned>() -> T {
            serde_json::from_str("\"from_the_future\"").unwrap()
        }
        assert_eq!(read::<Tier>(), Tier::Unknown);
        assert_eq!(read::<JudgeRuling>(), JudgeRuling::Unknown);
        assert_eq!(read::<VerifyRuling>(), VerifyRuling::Unknown);
        assert_eq!(read::<DegenerateKind>(), DegenerateKind::Unknown);
        assert_eq!(read::<crate::lab::bundle::SkipReason>(), crate::lab::bundle::SkipReason::Unknown);
    }
}
