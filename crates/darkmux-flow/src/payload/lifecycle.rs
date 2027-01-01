//! Payloads of the graph and run lifecycle records (`step.*`, `mission.*`, `run.*`,
//! `phase.review.verdict`, `radio.route`, `gh.verb.executed`, `budget.*`).

use super::dispatch::ResultClass;
use super::{Attribution, RecordContext};
use serde::{Deserialize, Serialize};

/// What a step consumes: the model seat it claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum SeatClass {
    /// A local model, placed and leased.
    LocalModel,
    /// A seat on an endpoint darkmux does not manage.
    UnmanagedEndpoint,
    /// No model at all.
    NoModel,
    /// A local model whose placement could not be resolved: it runs with no wave load and no
    /// residency lease.
    LocalModelUnresolved,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// A step began: the payload of `step.start`, stamped with what the step consumes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepStartPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub seat_class: Option<SeatClass>,
}

impl Attribution for StepStartPayload {}

/// A step completed: the payload of `step.complete`, written only when it carries the mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepCompletePayload {
    /// A later step of the same task is still planned, so the task's session is not over: the
    /// record does not close it (#3074). Absent on the task's last step, and on archives written
    /// before the mark existed, where the record closes as it always did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub later_step_planned: Option<bool>,
}

impl Attribution for StepCompletePayload {}

/// The widest cause a `step.error` record carries, in rendered columns.
const STEP_ERROR_CAUSE_COLUMNS: usize = 400;

/// A step errored: the payload of `step.error`. The full message stays in the
/// mission's step file and envelope; the record carries enough to say why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepErrorPayload {
    /// Why the step errored: the error's message on one line, control and
    /// invisible characters dropped, bounded to a few hundred columns.
    pub cause: String,
    /// The operator's stop that ended the step (`SIGINT`, `SIGTERM`, `SIGHUP`,
    /// `interrupted`, `darkmux mission abort`, or
    /// `darkmux mission abort --phase` when only its phase was aborted), named
    /// as on a `dispatch.error` and a `run.error`: present means a person stopped it, so the step is abandoned
    /// (aborted), not errored. Absent for a step that failed on its own, under
    /// the run's own wall-clock bound, and on every record written before this
    /// (flow schema 2.2.0, additive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub stop_reason: Option<String>,
}

/// The keys hidden outside a URL, whole and exact: `session=abc` or `signal=9` in an error is to be read.
const SECRET_KEYS: [&str; 10] = [
    "token", "access_token", "api_key", "x_api_key", "apikey", "key", "sig", "signature", "secret", "password",
];

/// The one place a step error's cause is cleaned; `redact_url_creds` keeps the username, which
/// for `https://token@host` is the secret: #3038 (finding F9).
fn redact_credentials(text: &str) -> String {
    let mut out = Vec::new();
    let mut redact_next = false;
    for word in text.split(' ') {
        let lower = word.to_ascii_lowercase();
        let is_scheme = matches!(lower.as_str(), "bearer" | "basic");
        if redact_next && !word.is_empty() && is_scheme {
            // `Authorization: Bearer <token>`: the scheme is kept, its value is not.
            out.push(word.to_string());
        } else if redact_next && !word.is_empty() {
            redact_next = false;
            out.push(darkmux_types::url_authority::REDACTED.to_string());
        } else {
            redact_next = redact_next || lower == "bearer" || lower == "authorization:";
            out.push(redact_word(word));
        }
    }
    out.join(" ")
}

fn redact_word(word: &str) -> String {
    use darkmux_types::url_authority::{redact_query, UrlAuthority};
    match UrlAuthority::parse(word) {
        Some(url) => redact_query(&format!("{}://{}", url.scheme, url.host_and_tail)),
        None => word.split_inclusive(['?', '&', '#']).map(redact_pair).collect(),
    }
}

fn redact_pair(piece: &str) -> String {
    let pair = piece.trim_end_matches(['?', '&', '#']);
    match pair.split_once('=') {
        Some((key, _)) if SECRET_KEYS.contains(&normalized_key(key).as_str()) => {
            format!("{key}={}{}", darkmux_types::url_authority::REDACTED, &piece[pair.len()..])
        }
        _ => piece.to_string(),
    }
}

fn normalized_key(key: &str) -> String {
    key.to_ascii_lowercase().replace("%5f", "_").replace("%2d", "_").replace('-', "_")
}

impl StepErrorPayload {
    pub fn from_message(message: &str) -> Self {
        // Line breaks and tabs become spaces first: the sanitizer drops control
        // characters outright, which would glue the words either side together.
        let spaced: String = message.chars().map(|c| if c.is_whitespace() { ' ' } else { c }).collect();
        // Sanitize before redacting, so a zero-width character cannot rejoin a secret's key: #3038.
        let cause = redact_credentials(&crate::hooks::sanitize_reason_text(&spaced));
        Self { cause: crate::hooks::bound_reason_width(&cause, STEP_ERROR_CAUSE_COLUMNS), stop_reason: None }
    }
}

impl Attribution for StepErrorPayload {}

/// A local seat whose placement could not be resolved: the payload of `step.seat_unresolved`.
/// `Warn`, because it names a real lost guarantee: the dispatch meant to run a local model and has
/// no residency lease.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepSeatUnresolvedPayload {
    pub step_id: String,
    /// The step kind.
    pub kind: String,
    pub seat_class: SeatClass,
    /// The resolver's own reason, verbatim, so the operator fixes the actual cause.
    pub reason: String,
    /// What the step went without.
    pub lost: String,
}

impl Attribution for StepSeatUnresolvedPayload {
    fn step(&self) -> Option<&str> {
        Some(&self.step_id)
    }
}

/// One step's in/out counts and wall time: the payload of `step.timing`, and the very shape of the
/// scheduler's in-memory step summary, so there is exactly one such shape in the tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepTimingPayload {
    /// The step's own id; review's steps are `bundle`, `probe`, `dedup`, `judge-pass1`, `judge-
    /// pass2`.
    pub step_id: String,
    /// The step's kind: the full step-kind id (`dispatch.internal`, `procedural.shell`), or
    /// review's coarser `procedural` and `dispatch`.
    pub kind: String,
    /// How many items the step consumed, when its producer knows; absent means "not known to this
    /// producer", never a zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub items_in: Option<u64>,
    /// The output side of `items_in`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub items_out: Option<u64>,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub wall_ms: u64,
}

impl Attribution for StepTimingPayload {
    fn step(&self) -> Option<&str> {
        Some(&self.step_id)
    }
}

/// The rich, kind-specific result of a step: the payload of `step.result`, the companion to the
/// scheduler's generic step bookends. One type for every producer: a hosted single-shot (spend and
/// caps), a `dispatch.map` (per item, per aggregate, or the empty-collection short circuit), a
/// verifier check, and the coder-phase steps (worktree, coder, verify). `step_id` and `kind` are
/// always there; the rest belongs to the kind that wrote it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct StepResultPayload {
    pub step_id: String,
    /// The step kind, or the coder-phase step (`mission.worktree`, `mission.coder`,
    /// `mission.verify`).
    pub kind: String,
    /// A hosted single-shot's per-dispatch cap (`limits.tokens_per_dispatch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub tokens_per_dispatch: Option<u64>,
    /// What the step asked the endpoint for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub max_tokens_requested: Option<u64>,
    /// What it sent after capping.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub max_tokens_sent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub completion_tokens: Option<u64>,
    /// A hosted step's spend, an item's, an aggregate's sum, or a coder-phase step's total.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub cached_tokens: Option<u64>,
    /// On a `dispatch.map` item: its position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub index: Option<u64>,
    /// On a `dispatch.map` item: whether it produced a reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub ok: Option<bool>,
    /// On a `dispatch.map` item or aggregate: whether it ran on an unmanaged endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub unmanaged: Option<bool>,
    /// On a hosted `dispatch.map` item: the endpoint-reported served model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub served_model: Option<String>,
    /// On a `dispatch.map` item: its cumulative dispatch wall-clock across every attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub wall_ms: Option<u64>,
    /// On a failed item or coder-phase step: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub error: Option<String>,
    /// On a `dispatch.map` aggregate or short circuit: how many items came in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub items_in: Option<u64>,
    /// On a short circuit: how many went out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub items_out: Option<u64>,
    /// On a `dispatch.map` aggregate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub ok_count: Option<u64>,
    /// On a `dispatch.map` aggregate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub failed_count: Option<u64>,
    /// On a `dispatch.map` aggregate: the summed per-item dispatch wall-clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub total_wall_ms: Option<u64>,
    /// On a short circuit: why the map did not dispatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub short_circuit: Option<String>,
    /// Verifier commands that failed to run: a soft signal for the adjudicator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub failed_verifiers: Option<Vec<darkmux_trajectory::FailedExec>>,
    /// How many `failed_verifiers`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub count: Option<u64>,
    /// On a coder-phase worktree step: the role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub role: Option<String>,
    /// On a coder-phase worktree step: the base branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub base: Option<String>,
    /// On a coder-phase worktree step: the branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub branch: Option<String>,
    /// On a coder-phase worktree step: the worktree path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub worktree: Option<String>,
    /// On a coder-phase coder step: the dispatch's exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub exit_code: Option<i64>,
    /// On a coder-phase verify step: the review verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub verdict: Option<String>,
    /// On a coder-phase verify step: blocker findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub blockers: Option<u64>,
    /// On a coder-phase verify step: flag findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub flags: Option<u64>,
    /// On a coder-phase verify step: nit findings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub nits: Option<u64>,
}

impl Attribution for StepResultPayload {
    fn step(&self) -> Option<&str> {
        Some(&self.step_id)
    }
}


impl StepResultPayload {
    pub fn new(step_id: &str, kind: &str) -> Self {
        Self {
            step_id: step_id.to_string(),
            kind: kind.to_string(),
            tokens_per_dispatch: None,
            max_tokens_requested: None,
            max_tokens_sent: None,
            prompt_tokens: None,
            completion_tokens: None,
            total_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            index: None,
            ok: None,
            unmanaged: None,
            served_model: None,
            wall_ms: None,
            error: None,
            items_in: None,
            items_out: None,
            ok_count: None,
            failed_count: None,
            total_wall_ms: None,
            short_circuit: None,
            failed_verifiers: None,
            count: None,
            role: None,
            base: None,
            branch: None,
            worktree: None,
            exit_code: None,
            verdict: None,
            blockers: None,
            flags: None,
            nits: None,
        }
    }
}

/// A whole-mission teardown of one phase's worktree: the payload of `mission.run.finalize` and
/// `mission.run.abort`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct MissionRunTerminalPayload {
    /// The branch the worktree carried.
    pub branch: Option<String>,
    /// The worktree that was torn down; `null` when there was none.
    pub worktree: Option<String>,
}

impl Attribution for MissionRunTerminalPayload {}

/// Why a `grow` minted nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum GrowReason {
    /// The producing step errored: distinct from a producer that legitimately found zero items.
    ProducerErrored,
    /// (#4039, flow 2.11.0) The operator aborted the producer's phase, so its work is not used: not
    /// a failure. `producer_status` is how the step itself ended.
    ProducerAborted,
    /// The producer found zero items.
    GrewNothing,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// A mission graph grew: the payload of `mission.grow`, the provenance of every task a `grow`
/// template minted from an earlier phase's output. A plan that planned nothing is still a recorded
/// outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct MissionGrowPayload {
    /// The phase the tasks were minted into.
    pub phase: String,
    pub task_template: String,
    /// The producing task.
    pub from: String,
    /// The producing step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub source: Option<String>,
    /// How many items the producer's output held.
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub items: u64,
    /// The tasks minted.
    pub minted: Vec<String>,
    /// Present when the growth minted nothing; omitted, never `null`, otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reason: Option<GrowReason>,
    /// On a producer error or abort: the producing step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub producer_step: Option<String>,
    /// On a producer error or abort: its status, as `NodeStatus` spells it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub producer_status: Option<String>,
}

impl Attribution for MissionGrowPayload {}

/// A run's liveness bookend: the payload of `run.start` (empty), `run.complete` and `run.error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RunPayload {
    /// How the run ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub result_class: Option<ResultClass>,
    /// Why a run that errored did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub error: Option<String>,
    /// The graph's final status, as it renders (`Clean`, `Degraded`, ...).
    /// The lifecycle rule reads a `run.complete` whose status is
    /// [`RunPayload::DEGRADED_STATUS`] as degraded, as the run's row does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub status: Option<String>,
    /// The gate the run ended at (`coder-phase`), when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub gate: Option<String>,
    /// On a `run.error` only: the operator's stop that ended the run, named
    /// (`SIGINT`, `SIGTERM`, `SIGHUP`, `darkmux mission abort`,
    /// `darkmux mission abort --phase` when the aborted phase was a coder run's
    /// own, or `interrupted` when a host raised its own interrupt), the same fact and spelling a `dispatch.error`'s
    /// `stop_reason` carries. Present means the operator stopped it: the
    /// lifecycle rule reads it as abandoned, aborted, never as an error.
    /// Absent (every terminal written before flow schema 2.2.0) means darkmux
    /// did not record a stop, never that there was none. A run's own
    /// wall-clock bound is never named here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub stop_reason: Option<String>,
    /// (#3125, flow schema 2.2.0) On a `run.start` only: the launcher beats
    /// the run's session presence key for the whole run, and its first beat
    /// landed (`mission launch`). A reader may then read the beat gone, on a
    /// machine still reporting, as the run having ended. Absent on a run
    /// whose launcher beats nothing (an ACP panel run) and on every record
    /// before 2.2.0: it promises nothing.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<bool>", optional))]
    pub beats: bool,
}

impl Attribution for RunPayload {}


impl RunPayload {
    /// The status a run that completed but not cleanly writes.
    pub const DEGRADED_STATUS: &'static str = "Degraded";

    pub fn is_degraded(&self) -> bool {
        self.status.as_deref() == Some(Self::DEGRADED_STATUS)
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self { result_class: Some(ResultClass::Error), error: Some(error.into()), ..Self::default() }
    }

    pub fn ended(ok: bool) -> Self {
        Self { result_class: Some(if ok { ResultClass::Ok } else { ResultClass::Error }), ..Self::default() }
    }
}

/// A code review's verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum ReviewVerdict {
    /// At least one blocking finding.
    Blockers,
    /// Flags or nits, nothing blocking.
    #[serde(rename = "flags-only")]
    FlagsOnly,
    /// No findings and the reviewer said so.
    Clean,
    /// No findings and no clean marker: the reviewer may not have engaged with the format, so
    /// inspect manually.
    Indeterminate,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}


impl ReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            ReviewVerdict::Blockers => "blockers",
            ReviewVerdict::FlagsOnly => "flags-only",
            ReviewVerdict::Clean => "clean",
            ReviewVerdict::Indeterminate => "indeterminate",
            ReviewVerdict::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for ReviewVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The review's verdict terminal: the payload of `phase.review.verdict`, with the finding counts in
/// the record's `handle`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PhaseReviewVerdictPayload {
    pub verdict: ReviewVerdict,
}

impl Attribution for PhaseReviewVerdictPayload {}

/// Where a radio request came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum RadioSurface {
    /// The command line.
    Cli,
    /// The editor panel.
    Panel,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// What the radio's routing seat decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum RadioDecision {
    /// A catalog command.
    Route,
    /// The model declined, or its output was not a catalog command.
    Refuse,
    /// The routing call could not run.
    Unavailable,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// One routed invocation of the radio: the payload of `radio.route`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RadioRoutePayload {
    pub surface: RadioSurface,
    /// The raw request, bounded.
    pub source_text: String,
    pub decision: RadioDecision,
    /// On a route: the catalog command chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub command: Option<String>,
    /// On a route: its arguments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub args: Option<String>,
    /// On a refusal: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reason: Option<String>,
    /// When unavailable: the failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub error: Option<String>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
}

impl Attribution for RadioRoutePayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
}

/// A gated command ran: the payload of `gh.verb.executed`, ONE record per executed gated command
/// regardless of outcome, so a blocked or failed attempt is still on the trail. `pr` is a best-
/// effort extraction: the first token of the raw args, verbatim.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct GhVerbExecutedPayload {
    pub verb: String,
    /// The first whitespace-delimited token of the args; `null` when there were none.
    pub pr: Option<String>,
    pub worktree: String,
    /// Whether an operator sign-off gate was confirmed during the run; `null` when no gate ran.
    pub confirmed: Option<bool>,
    pub success: bool,
}

impl Attribution for GhVerbExecutedPayload {}

/// What a budget record is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum BudgetScope {
    /// An endpoint's rolling-window budget.
    Endpoint,
    /// A dispatch's token cap (`limits.tokens_per_dispatch`).
    Dispatch,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// What a budget does on a breach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum BudgetPolicyKind {
    /// Nothing is counted.
    Off,
    /// A breach is surfaced and the work keeps going.
    Warn,
    /// Calls pause until the budget has room again.
    Wait,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// What a breach was measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum BudgetMetric {
    /// Tokens.
    Tokens,
    /// Calls.
    Calls,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// How far into a budget the known spend is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum BreachLevel {
    /// At or past `warn_at` of the budget, still under it.
    Early,
    /// At or past the budget.
    AtLimit,
    /// A value this build does not name, read from an archive written by another version.
    /// Never written.
    #[serde(other)]
    Unknown,
}

/// An endpoint budget or a dispatch's token cap acted: the payload of `budget.warn`, `budget.wait`,
/// `budget.resume` and `budget.stop`. One type for the four: `scope` and `message` are always
/// there; the rest belongs to the action and the scope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct BudgetPayload {
    pub scope: BudgetScope,
    /// What the operator was told, verbatim.
    pub message: String,
    /// On an endpoint budget: the `endpoints` id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub endpoint_id: Option<String>,
    /// On a dispatch's token cap: the dispatch (a role id, or a step id for a step's own call).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub dispatch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub policy: Option<BudgetPolicyKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub level: Option<BreachLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub metric: Option<BudgetMetric>,
    /// The known spend; a floor when some calls reported no complete count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub spent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub limit: Option<u64>,
    /// Calls that reported no complete token count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub unmetered_calls: Option<u64>,
    /// The window as the operator wrote it (`1d`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub period: Option<String>,
    /// The fraction of the budget at which the early warning fires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub warn_at: Option<f64>,
    /// On a wait: when the window has room, epoch milliseconds, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub resume_at_ms: Option<u64>,
    /// On a wait: how long it will wait, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub wait_ms: Option<u64>,
    /// On a resume or a stop: how long it waited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "number", optional))]
    pub waited_ms: Option<u64>,
    /// On a stop: why the run was stopped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reason: Option<String>,
    /// On a wait, resume or stop: the waiting process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub pid: Option<u32>,
    /// The graph step the record belongs to, when its session is a step's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub step_id: Option<String>,
    /// The provenance a dispatch caller supplied, a [`RecordContext`].
    #[serde(default, deserialize_with = "super::context::lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub context: Option<RecordContext>,
}

impl Attribution for BudgetPayload {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        Some(&mut self.step_id)
    }
    fn step(&self) -> Option<&str> {
        self.step_id.as_deref()
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        Some(&mut self.context)
    }
}

#[cfg(test)]
mod step_error_tests {
    use super::*;

    /// Why: #3038 (finding F9).
    #[test]
    fn step_error_cause_redacts_url_credentials() {
        let p = StepErrorPayload::from_message(
            "clone failed: https://bob:s3cret@github.com/x.git and GET https://h/v1?api_key=abc&x=1 (also git@github.com:o/r.git, ?Access_Token=zzz)",
        );
        for secret in ["bob", "s3cret", "abc", "zzz"] {
            assert!(!p.cause.contains(secret), "{secret} leaked: {}", p.cause);
        }
        assert!(p.cause.contains("https://github.com/x.git"), "{}", p.cause);
        assert!(p.cause.contains("api_key=redacted-by-darkmux&x=1"), "{}", p.cause);
        assert!(p.cause.contains("git@github.com:o/r.git"), "ssh form untouched: {}", p.cause);
    }

    #[test]
    fn step_error_cause_hides_the_names_it_always_did_in_free_text_and_no_other() {
        let kept = "refused (max_tokens=4096, tokens=abc) session=abc signal=9 author=k design=x my-key=1 code=5 a#session=b";
        assert_eq!(StepErrorPayload::from_message(kept).cause, kept);
        let p = StepErrorPayload::from_message("token=77, PassWord=a X-Api-Key=b&n=1 ?a=1&api%5Fkey=c#sig=d");
        const R: &str = "redacted-by-darkmux";
        assert_eq!(p.cause, format!("token={R} PassWord={R} X-Api-Key={R}&n=1 ?a=1&api%5Fkey={R}#sig={R}"));
        let p = StepErrorPayload::from_message("GET http://h/e?session=abc&signal=9");
        assert_eq!(p.cause, format!("GET http://h/e?session={R}&signal=9"));
    }

    /// Why: #3074.
    #[test]
    fn step_error_cause_redacts_a_password_holding_url_delimiters() {
        for pw in ["pa/ss", "pa?ss", "pa#ss", "a#b/c?d"] {
            let p = StepErrorPayload::from_message(&format!("hub failed: redis://kain:{pw}@hub.example:6379/0 refused"));
            assert!(!p.cause.contains("kain") && !p.cause.contains(pw) && !p.cause.contains("ss@"), "{pw} leaked: {}", p.cause);
            assert!(p.cause.contains("redis://hub.example:6379/0"), "{pw}: {}", p.cause);
        }
    }

    /// Why: #3038 (finding F9).
    #[test]
    fn step_error_cause_is_one_clean_bounded_line() {
        let p = StepErrorPayload::from_message("bad\u{202e}\nspec\t\u{1b}[31m  here");
        assert!(!p.cause.contains(['\n', '\t', '\u{202e}', '\u{1b}']), "{:?}", p.cause);
        assert_eq!(p.cause, "bad spec [31m here");
        let long = StepErrorPayload::from_message(&"x".repeat(10_000));
        assert!(long.cause.chars().count() <= STEP_ERROR_CAUSE_COLUMNS + 10, "{}", long.cause.chars().count());
    }

    /// Why: #3038 (finding F9).
    #[test]
    fn step_error_cause_redacts_a_key_split_by_a_zero_width_char() {
        let p = StepErrorPayload::from_message("GET https://h/v1?to\u{200b}ken=SECRET&x=1");
        assert!(!p.cause.contains("SECRET"), "{}", p.cause);
        assert!(p.cause.contains("token=redacted-by-darkmux&x=1"), "{}", p.cause);
    }

    /// Why: #3038 (finding F9).
    #[test]
    fn step_error_cause_redacts_hyphenated_and_encoded_keys() {
        let p = StepErrorPayload::from_message(
            "https://h/?api-key=A1&x=1 https://h/?x-api-key=B2 https://h/?api%5Fkey=C3 https://h/?API%2dKEY=D4 https://h/?x=ok",
        );
        for secret in ["A1", "B2", "C3", "D4"] {
            assert!(!p.cause.contains(secret), "{secret} leaked: {}", p.cause);
        }
        assert!(p.cause.contains("x=ok"), "{}", p.cause);
    }

    /// Why: #3038 (finding F9).
    #[test]
    fn step_error_cause_redacts_bearer_and_authorization_values() {
        let p = StepErrorPayload::from_message(
            "401 with Authorization: Bearer tok123 then BEARER tok456 and Authorization: Basic dXNlcjpwdw== and Authorization: raw789 done",
        );
        for secret in ["tok123", "tok456", "dXNlcjpwdw==", "raw789"] {
            assert!(!p.cause.contains(secret), "{secret} leaked: {}", p.cause);
        }
        assert!(p.cause.contains("done"), "{}", p.cause);
        assert!(p.cause.contains("401 with"), "{}", p.cause);
    }
}
