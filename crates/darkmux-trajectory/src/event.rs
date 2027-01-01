//! Every event in `trajectory.jsonl`. One type for writer and reader: an event's name is its serde rename only.
//! Archives are append-only, so reading is lenient: a missing field defaults, a new type is `Unknown`.

use serde::{Deserialize, Serialize};

use crate::usage::Usage;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum TrajectoryEvent {
    /// The first line, not an execution event: the fold counts nothing for it. Why: #3035.
    #[serde(rename = "trajectory.header")]
    Header(Header),
    #[serde(rename = "dispatch.start")]
    DispatchStart(DispatchStart),
    #[serde(rename = "dispatch.complete")]
    DispatchComplete(DispatchComplete),
    #[serde(rename = "model.streaming.start")]
    StreamingStart(StreamingStart),
    #[serde(rename = "model.partial")]
    Partial(Partial),
    #[serde(rename = "model.tool_call.writing")]
    ToolCallWriting(ToolCallWriting),
    #[serde(rename = "model.prompt.progress")]
    PromptProgress(PromptProgress),
    #[serde(rename = "model.streaming.end")]
    StreamingEnd(StreamingEnd),
    #[serde(rename = "model.completed")]
    ModelCompleted(ModelCompleted),
    #[serde(rename = "model.reasoning")]
    Reasoning(Reasoning),
    #[serde(rename = "tool.completed")]
    ToolCompleted(ToolCompleted),
    #[serde(rename = "tool_call.promoted")]
    ToolCallPromoted(ToolCallPromoted),
    #[serde(rename = "tool_call.promotion_suppressed")]
    PromotionSuppressed(PromotionSuppressed),
    #[serde(rename = "runtime.rest")]
    Rest(Rest),
    #[serde(rename = "compaction.start")]
    CompactionStart(CompactionStart),
    #[serde(rename = "compaction.call")]
    CompactionCall(CompactionCall),
    #[serde(rename = "compaction")]
    Compaction(Compaction),
    #[serde(rename = "compaction.skipped")]
    CompactionSkipped(CompactionSkipped),
    #[serde(rename = "compaction.unproductive")]
    CompactionUnproductive(CompactionUnproductive),
    #[serde(rename = "dispatch.context")]
    Context(Context),
    #[serde(rename = "dispatch.context.stale_tokens")]
    StaleContextTokens(StaleContextTokens),
    #[serde(rename = "dispatch.pre_send_bound")]
    PreSendBound(PreSendBound),
    #[serde(rename = "dispatch.checkpoint")]
    Checkpoint(Checkpoint),
    #[serde(rename = "dispatch.gate.observation")]
    GateObservation(GateObservation),
    #[serde(rename = "dispatch.gate.abort")]
    GateAbort(GateAbort),
    #[serde(rename = "dispatch.cycle.suspected")]
    CycleSuspected(CycleSuspected),
    #[serde(rename = "dispatch.reasoning_loop.suspected")]
    ReasoningLoopSuspected(ReasoningLoopSuspected),
    #[serde(rename = "dispatch.reasoning_bound.not_applied")]
    ReasoningBoundNotApplied(ReasoningBoundNotApplied),
    #[serde(rename = "dispatch.tool.repeated_failure")]
    RepeatedToolFailure(RepeatedToolFailure),
    #[serde(rename = "dispatch.intra_turn_stall.recovered")]
    IntraTurnStallRecovered(StallRecovered),
    #[serde(rename = "dispatch.empty_tool_calls.recovered")]
    EmptyToolCallsRecovered(StallRecovered),
    #[serde(rename = "dispatch.per_turn_cap.salvaged")]
    PerTurnCapSalvaged(PerTurnCapSalvaged),
    #[serde(rename = "dispatch.tool_call.discarded")]
    ToolCallDiscarded(ToolCallDiscarded),
    #[serde(rename = "dispatch.tool.malformed_names")]
    MalformedToolNames(MalformedToolNames),
    #[serde(rename = "dispatch.escalation.triggered")]
    EscalationTriggered(EscalationTriggered),
    #[serde(rename = "dispatch.feedback.injected")]
    FeedbackInjected(FeedbackInjected),
    #[serde(rename = "dispatch.endpoint.tool_call_refused")]
    EndpointToolCallRefused(EndpointToolCallRefused),
    /// From a newer build; never written.
    #[serde(other)]
    Unknown,
}

/// `None` for a torn line, or a known event whose `type`, `seq`, number or flag has the wrong JSON type: every
/// count is built from those. A mistyped text field reads as absent and keeps the event. Why: #2992.
pub fn parse_line(line: &str) -> Option<TrajectoryEvent> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    serde_json::from_str(line).ok().or_else(|| parse_tolerant(line))
}

/// Never dropped to rescue the event.
const IDENTIFYING_FIELDS: [&str; 2] = ["type", "seq"];

/// Keeps each field that reads; drops one that does not only when the event accepts text there. Why: #2992.
fn parse_tolerant(line: &str) -> Option<TrajectoryEvent> {
    let serde_json::Value::Object(obj) = serde_json::from_str::<serde_json::Value>(line).ok()? else {
        return None;
    };
    let identity: serde_json::Map<String, serde_json::Value> =
        obj.iter().filter(|(k, _)| IDENTIFYING_FIELDS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let reads = |k: &str, v: serde_json::Value| {
        let mut probe = identity.clone();
        probe.insert(k.to_string(), v);
        serde_json::from_value::<TrajectoryEvent>(serde_json::Value::Object(probe)).is_ok()
    };
    let mut kept = identity.clone();
    for (k, v) in obj.iter().filter(|(k, _)| !IDENTIFYING_FIELDS.contains(&k.as_str())) {
        if reads(k, v.clone()) {
            kept.insert(k.clone(), v.clone());
        } else if !reads(k, serde_json::Value::String(String::new())) {
            return None;
        }
    }
    serde_json::from_value(serde_json::Value::Object(kept)).ok()
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Header {
    pub schema_version: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DispatchStart {
    pub ts: u64,
    pub model: String,
    pub system_chars: u64,
    pub prompt_chars: u64,
    /// What the model was offered after the allow-list, not what the host requested.
    pub tools: Vec<String>,
    /// `None` from an older runtime.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<RequestSettings>,
}

/// What every call of the execution asks for, the runtime's own defaults applied. Why: #3395.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RequestSettings {
    /// `0` is no limit.
    pub max_tokens_per_call: u64,
    pub reasoning_checkpoint_interval: u64,
    pub generation_checkpoint_interval: u64,
    /// `None` when the dialect sends none: the endpoint then decides.
    pub temperature: Option<f32>,
    pub max_stall_recoveries: Option<u64>,
    /// How a cut-off turn is handed back: `continues` or `restarts`. `None` where the dialect decides. Why: #3833.
    pub assistant_prefill: Option<String>,
}

/// A signal ended the execution: never a reason the loop chose. Why: #3014.
pub const RESULT_INTERRUPTED: &str = "interrupted";

const ESCALATION_PREFIX: &str = "escalation";

/// The one parse of `result`, so a deliberate escalation never reads as an error. Why: #3039.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalResult {
    Stop,
    MaxTurns,
    /// Stopped on purpose, at a configured bound or a detected loop: not a failure.
    Escalated,
    Interrupted,
    Error,
    /// From a newer runtime.
    Other,
}

impl TerminalResult {
    pub fn parse(result: &str) -> Self {
        match result {
            "stop" => Self::Stop,
            "max_turns" => Self::MaxTurns,
            RESULT_INTERRUPTED => Self::Interrupted,
            "error" => Self::Error,
            r if r.starts_with(ESCALATION_PREFIX) => Self::Escalated,
            _ => Self::Other,
        }
    }
}

/// Written on every exit the runtime reaches; SIGKILL cannot be caught and writes none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DispatchComplete {
    pub ts: u64,
    /// `stop`, `max_turns`, an `escalation_*` reason, `error` or [`RESULT_INTERRUPTED`].
    pub result: String,
    /// Rests included.
    pub wall_ms: u64,
    /// After clamping. `None` when the loop returned an error, or from an older runtime.
    pub turn_delay_effective_ms: Option<u64>,
}

/// Written before any chunk.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamingStart {
    pub seq: u64,
    pub ts: u64,
    pub system_chars: u64,
    /// Every message but the system ones.
    pub prompt_chars: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamPhase {
    /// The viewer matches this spelling (`ui/src/lib/tokenRate.ts`).
    WritingToolCall,
    /// From a newer darkmux; never written: #3035.
    #[serde(other)]
    Unknown,
}

/// Stats only, never the chunk text.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Partial {
    pub seq: u64,
    pub ts: u64,
    pub partial_index: u64,
    pub delta_chars: u64,
    /// Answer text in this stream, reasoning excluded.
    pub cumulative_chars: u64,
    pub tool_calls_present: bool,
    /// Reasoning and tool-call arguments included: #2877.
    pub generated_chars: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<StreamPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

/// A tick while the endpoint is silent mid tool call: its counts are the last chunk's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallWriting {
    pub seq: u64,
    pub ts: u64,
    pub partial_index: u64,
    pub cumulative_chars: u64,
    pub generated_chars: Option<u64>,
    pub phase: StreamPhase,
    pub tool_name: String,
}

impl Default for ToolCallWriting {
    fn default() -> Self {
        Self {
            seq: 0,
            ts: 0,
            partial_index: 0,
            cumulative_chars: 0,
            generated_chars: None,
            phase: StreamPhase::WritingToolCall,
            tool_name: String::new(),
        }
    }
}

/// Prefill progress before the first output; not a chunk. Why: #3210.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptProgress {
    pub seq: u64,
    pub ts: u64,
    pub processed: u64,
    /// The uncached prompt: what the prompt cache held is not in it.
    pub total: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamingEnd {
    pub seq: u64,
    pub ts: u64,
    pub partial_count: u64,
    pub total_content_chars: u64,
    pub tool_calls_count: u64,
    /// How many times the runtime looked at this call's output mid-stream.
    pub observations: Option<u64>,
    /// `None` when the endpoint reported no usage.
    pub chars_per_token: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallEntry {
    pub id: String,
    pub name: String,
    pub arguments_chars: u64,
    /// The call's `path` argument, never its content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// `Some(false)` on a call that will not run; absent on one that will.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runs: Option<bool>,
}

/// A checkpoint continuation writes its own, under the `seq` of the turn it resumes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCompleted {
    pub seq: u64,
    pub ts: u64,
    pub finish_reason: String,
    /// `None` when the reply carried none: a cut stream is never billed.
    pub usage: Option<Usage>,
    pub tool_calls: Option<Vec<ToolCallEntry>>,
    /// As the server names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
    /// True when `tool_calls` carry their `runs` marks.
    #[serde(default, skip_serializing_if = "is_false")]
    pub calls_planned: bool,
    /// The runtime's estimate for a call it cut itself, which has no `usage`. Why: #3018.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub completion_estimate: Option<u64>,
    /// Absent when the server ended the reply itself, and below trajectory 1.3. Why: #3999, #3746.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_fault: Option<StreamFault>,
}

/// How a streamed reply broke off on the server's side. The loop reads it no differently. Why: #3746.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFault {
    /// The connection ended with neither a finish reason nor the stream's own end mark.
    ClosedEarly,
    /// No output for the whole read timeout.
    WentSilent,
    /// From a newer darkmux; never written.
    #[serde(other)]
    Unknown,
}

impl ModelCompleted {
    /// A `length` finish continues the same turn. The loop's terminal fold runs on this same test.
    pub fn ends_turn(&self) -> bool {
        self.finish_reason != "length"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Reasoning {
    pub seq: u64,
    pub ts: u64,
    pub reasoning_text: String,
    pub reasoning_chars: u64,
    /// `inline-think-tags` or `separate-field`; absent on the oldest runtimes.
    pub reasoning_format: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutcomeKind {
    Ok,
    /// Ran with a non-zero result: a red test is work.
    Reported,
    /// Did not run, or could not complete.
    Failed,
    /// From a newer darkmux; never written: #3035.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCompleted {
    pub seq: u64,
    pub ts: u64,
    pub tool_seq: u64,
    pub tool_name: String,
    /// A preview, capped by the runtime.
    pub args: String,
    pub args_chars: u64,
    /// An accepted `create_finding`'s arguments, free-form because the model wrote them: #3035.
    pub emitted: Option<serde_json::Value>,
    /// 1-based within the execution.
    pub emit_seq: Option<u64>,
    /// Before any cap, so truncation is visible.
    pub result_chars: u64,
    pub result: String,
    pub outcome: Option<ToolOutcomeKind>,
    pub exit_code: Option<i64>,
    pub failure_reason: Option<String>,
    /// True for a red test. Absent before #469, when every call counted as a success.
    pub ok: bool,
}

impl Default for ToolCompleted {
    fn default() -> Self {
        Self {
            seq: 0,
            ts: 0,
            tool_seq: 0,
            tool_name: String::new(),
            args: String::new(),
            args_chars: 0,
            emitted: None,
            emit_seq: None,
            result_chars: 0,
            result: String::new(),
            outcome: None,
            exit_code: None,
            failure_reason: None,
            ok: true,
        }
    }
}

/// Plain-text markup turned back into structured calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallPromoted {
    pub seq: u64,
    pub ts: u64,
    /// `content` or `reasoning`.
    pub source: String,
    /// `bracket`, `harmony` or `xml`.
    pub format: String,
    pub promoted_call_count: u64,
    pub xml_openers_skipped_as_fenced: u64,
}

impl Default for ToolCallPromoted {
    fn default() -> Self {
        Self {
            seq: 0,
            ts: 0,
            source: String::new(),
            format: String::new(),
            // A record older than the count promoted one call.
            promoted_call_count: 1,
            xml_openers_skipped_as_fenced: 0,
        }
    }
}

/// Every opener sat inside a markdown fence.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromotionSuppressed {
    pub seq: u64,
    pub ts: u64,
    pub xml_openers_skipped_as_fenced: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum RestReason {
    /// Also the reading of a rest recorded before reasons existed.
    #[default]
    TurnDelay,
    /// The pace file's own reason: a manual pause, or `thermal-duty-cycle`.
    Paced(String),
}

const TURN_DELAY: &str = "turn_delay";

impl From<String> for RestReason {
    fn from(s: String) -> Self {
        if s == TURN_DELAY {
            Self::TurnDelay
        } else {
            Self::Paced(s)
        }
    }
}

impl From<RestReason> for String {
    fn from(r: RestReason) -> Self {
        match r {
            RestReason::TurnDelay => TURN_DELAY.to_string(),
            RestReason::Paced(s) => s,
        }
    }
}

/// `ms` is what was actually slept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rest {
    pub seq: u64,
    pub ts: u64,
    pub ms: u64,
    pub reason: RestReason,
    /// The pace file's `state`.
    pub state: Option<String>,
}

/// Written before the compactor is called.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionStart {
    pub generation: u64,
    pub ts: u64,
    /// Absent when the runtime was given none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
}

/// A compactor call that got a reply: a sub-execution of the utility role, never a turn.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionCall {
    pub generation: u64,
    pub ts: u64,
    pub requested_model: String,
    pub usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_model: Option<String>,
}

/// Written once the compaction is installed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Compaction {
    pub generation: u64,
    pub ts: u64,
    pub before_messages: u64,
    pub after_messages: u64,
    pub summary_chars: u64,
    /// The exact count that triggered it.
    pub tokens_before: Option<u64>,
    /// A chars/4 estimate of the compacted buffer.
    pub tokens_after: Option<u64>,
    /// The reply was cut off and repaired before it parsed, so the summary is lossy. Why: #3074.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lexically_repaired: bool,
}

/// Triggered and refused: nothing was installed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionSkipped {
    pub turn: u64,
    pub attempted_generation: u64,
    pub ts: u64,
    pub messages: u64,
    pub reason: String,
}

/// Compaction keeps leaving the thread above its own trigger.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CompactionUnproductive {
    pub turn: u64,
    pub ts: u64,
    pub consecutive: u64,
    /// The endpoint's count, or the estimate when that alone is at or over the trigger.
    pub tokens_after: u64,
    pub trigger_tokens: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Context {
    pub seq: u64,
    pub ts: u64,
    /// The count the endpoint reported.
    pub used: u64,
    /// `None` when unconfigured.
    pub max: Option<u64>,
}

/// The endpoint's prompt count froze while the thread grew.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StaleContextTokens {
    pub seq: u64,
    pub ts: u64,
    pub frozen_value: u64,
    pub frozen_turns: u64,
    pub estimate: u64,
    pub message_count: u64,
}

/// The assembled prompt exceeded the declared window, and this is what was trimmed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PreSendBound {
    pub turn: u64,
    pub ts: u64,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub declared_window: u64,
    pub results_trimmed: u64,
    pub fits: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    #[default]
    Continue,
    /// Close the thought and ask for the answer.
    Conclude,
    /// From a newer darkmux; never written: #3035.
    #[serde(other)]
    Unknown,
}

/// The harness checked in on a turn at the reasoning interval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Checkpoint {
    pub seq: u64,
    pub ts: u64,
    pub checkpoint: u64,
    /// `None` when the slice was too short to judge.
    pub slice_tokens: Option<u64>,
    /// `None` when too short to judge: 0.0 would read as maximally repetitive.
    pub tail_ratio: Option<f64>,
    pub verdict: Verdict,
    pub judged_chars: Option<u64>,
    /// `off`, `record`, `warn` or `conclude`; `enforce` or `observe` before 4.0.
    pub policy: Option<String>,
    /// What the detector found, even where the policy kept it from acting.
    pub would_conclude: Option<bool>,
    /// Opaque here: the host forwards it verbatim.
    pub bound: Option<serde_json::Value>,
}

impl Checkpoint {
    /// A record older than `would_conclude` only knows what it did, so a conclusion counts.
    pub fn judged_degenerate(&self) -> bool {
        self.would_conclude.unwrap_or(self.verdict == Verdict::Conclude)
    }

    /// Whether a ratio under [`crate::DEGENERATE_TAIL_RATIO`] was judged clean. Not the reverse: the
    /// character fallback condemns at any ratio. `off` gives no verdict: #3766.
    pub fn contradicts_its_ratio(&self) -> bool {
        let judged_clean = self.policy.as_deref() != Some("off") && !self.judged_degenerate();
        judged_clean && self.tail_ratio.is_some_and(|r| r < crate::DEGENERATE_TAIL_RATIO)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateObservation {
    pub seq: u64,
    pub ts: u64,
    pub observation: u64,
    pub slice_chars: u64,
    pub tail_ratio: Option<f64>,
    pub interval_tokens: u64,
    pub degenerate: bool,
    pub policy: Option<String>,
    /// Whether THIS verdict ended the call.
    pub acted: Option<bool>,
}

/// The in-stream observer ended the call itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateAbort {
    pub seq: u64,
    pub ts: u64,
    pub observation: u64,
    pub slice_chars: u64,
    pub generated_chars: u64,
    pub interval_tokens: u64,
    /// Always false for a degeneracy abort: a `true` is a bug.
    pub tool_call_in_flight: bool,
    pub policy: Option<String>,
    pub acted: bool,
}

/// The same tool call K times in a window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CycleSuspected {
    pub seq: u64,
    pub ts: u64,
    pub tool_name: String,
    pub canonical_args: String,
    /// The target file's hash at firing time; absent without a target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_hash: Option<String>,
    pub count: u64,
    pub window_size: u64,
}

/// The same reasoning K times in a window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReasoningLoopSuspected {
    pub seq: u64,
    pub ts: u64,
    pub count: u64,
    pub window_size: u64,
}

/// The model does not seem to reason, so fresh turns get no check-in interval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReasoningBoundNotApplied {
    pub seq: u64,
    pub ts: u64,
}

/// One call signature kept failing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RepeatedToolFailure {
    pub seq: u64,
    pub ts: u64,
    pub tool_name: String,
    pub canonical_args: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code_hash: Option<String>,
    pub failure_count: u64,
}

/// A useless turn was dropped and retried; two event types share this shape.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StallRecovered {
    pub seq: u64,
    pub ts: u64,
    /// `None` is unknown, not 0.
    pub completion_tokens: Option<u64>,
    pub recoveries_used: u64,
    pub recoveries_budget: u64,
    pub bound: Option<serde_json::Value>,
}

/// Well-formed tool calls dispatched from a turn cut at its cap.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerTurnCapSalvaged {
    pub seq: u64,
    pub ts: u64,
    pub completion_tokens: u64,
    pub cap: u64,
    pub salvaged_tool_calls: u64,
    pub bound: Option<serde_json::Value>,
}

/// The cut landed inside the call's arguments.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolCallDiscarded {
    pub seq: u64,
    pub ts: u64,
    pub name: String,
    pub arguments_chars: u64,
    /// Who ended the call (`server_length`, `runtime_abort:*`).
    pub cut: String,
}

/// Never one bucket: a model refused a real tool must not be told that tool does not exist. Why: #2169.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MalformedReason {
    /// No darkmux tool has this name. Also the reading of a record older than the field.
    #[default]
    NotATool,
    /// A real tool this role was not granted.
    RealToolNotGranted,
    /// From a newer darkmux; never written: #3035.
    #[serde(other)]
    Unknown,
}

/// One turn's refused calls, coalesced per reason.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MalformedToolNames {
    pub seq: u64,
    pub ts: u64,
    pub count: u64,
    pub model: String,
    /// Already sanitized by the runtime.
    pub sample_name_prefix: String,
    pub reason: MalformedReason,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EscalationTriggered {
    pub seq: u64,
    pub ts: u64,
    /// The same string as the envelope's `result`.
    pub reason: String,
    pub model: String,
    pub prompt_tokens: u64,
}

/// System messages delivered to the model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FeedbackInjected {
    pub seq: u64,
    pub ts: u64,
    pub message_count: u64,
    pub signal_kinds: Vec<String>,
}

/// The endpoint ended the stream over the model's tool call instead of returning it. The next turn is retried
/// with `message` quoted, unless `consecutive_malformed_turns` has reached `limit`. Why: #3839.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EndpointToolCallRefused {
    pub seq: u64,
    pub ts: u64,
    /// The server's own, capped by the runtime.
    pub message: String,
    /// Turns in a row, this one included, that ran no tool call.
    pub consecutive_malformed_turns: u64,
    pub limit: u64,
    /// What the runtime would have called the same name; absent for a call the endpoint could not parse: #3839.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<MalformedReason>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// An event's turn (`None` for the events outside any turn) and clock.
type Stamp = (Option<u64>, u64);

impl TrajectoryEvent {
    /// `None` for the events outside any turn.
    pub fn seq(&self) -> Option<u64> {
        self.stamp().and_then(|(seq, _)| seq)
    }

    /// Unix milliseconds; `None` for the events that carry no clock.
    pub fn ts(&self) -> Option<u64> {
        self.stamp().map(|(_, ts)| ts)
    }

    fn stamp(&self) -> Option<Stamp> {
        self.stream_stamp()
            .or_else(|| self.turn_stamp())
            .or_else(|| self.outside_turn_stamp())
            .or_else(|| self.detector_stamp())
            .or_else(|| self.recovery_stamp())
    }

    fn stream_stamp(&self) -> Option<Stamp> {
        use TrajectoryEvent as E;
        match self {
            E::StreamingStart(e) => Some((Some(e.seq), e.ts)),
            E::Partial(e) => Some((Some(e.seq), e.ts)),
            E::ToolCallWriting(e) => Some((Some(e.seq), e.ts)),
            E::PromptProgress(e) => Some((Some(e.seq), e.ts)),
            E::StreamingEnd(e) => Some((Some(e.seq), e.ts)),
            E::ModelCompleted(e) => Some((Some(e.seq), e.ts)),
            E::Reasoning(e) => Some((Some(e.seq), e.ts)),
            _ => None,
        }
    }

    fn turn_stamp(&self) -> Option<Stamp> {
        use TrajectoryEvent as E;
        match self {
            E::ToolCompleted(e) => Some((Some(e.seq), e.ts)),
            E::ToolCallPromoted(e) => Some((Some(e.seq), e.ts)),
            E::PromotionSuppressed(e) => Some((Some(e.seq), e.ts)),
            E::Rest(e) => Some((Some(e.seq), e.ts)),
            E::Context(e) => Some((Some(e.seq), e.ts)),
            E::StaleContextTokens(e) => Some((Some(e.seq), e.ts)),
            E::Checkpoint(e) => Some((Some(e.seq), e.ts)),
            E::PreSendBound(e) => Some((None, e.ts)),
            _ => None,
        }
    }

    /// The execution's bookends and compaction.
    fn outside_turn_stamp(&self) -> Option<Stamp> {
        use TrajectoryEvent as E;
        match self {
            E::DispatchStart(e) => Some((None, e.ts)),
            E::DispatchComplete(e) => Some((None, e.ts)),
            E::CompactionStart(e) => Some((None, e.ts)),
            E::CompactionCall(e) => Some((None, e.ts)),
            E::Compaction(e) => Some((None, e.ts)),
            E::CompactionSkipped(e) => Some((None, e.ts)),
            E::CompactionUnproductive(e) => Some((None, e.ts)),
            _ => None,
        }
    }

    fn detector_stamp(&self) -> Option<Stamp> {
        use TrajectoryEvent as E;
        match self {
            E::GateObservation(e) => Some((Some(e.seq), e.ts)),
            E::GateAbort(e) => Some((Some(e.seq), e.ts)),
            E::CycleSuspected(e) => Some((Some(e.seq), e.ts)),
            E::ReasoningLoopSuspected(e) => Some((Some(e.seq), e.ts)),
            E::ReasoningBoundNotApplied(e) => Some((Some(e.seq), e.ts)),
            E::RepeatedToolFailure(e) => Some((Some(e.seq), e.ts)),
            _ => None,
        }
    }

    /// Exhaustive: a new event type must be placed in a family before it compiles.
    fn recovery_stamp(&self) -> Option<Stamp> {
        use TrajectoryEvent as E;
        match self {
            E::IntraTurnStallRecovered(e) | E::EmptyToolCallsRecovered(e) => Some((Some(e.seq), e.ts)),
            E::PerTurnCapSalvaged(e) => Some((Some(e.seq), e.ts)),
            E::ToolCallDiscarded(e) => Some((Some(e.seq), e.ts)),
            E::MalformedToolNames(e) => Some((Some(e.seq), e.ts)),
            E::EscalationTriggered(e) => Some((Some(e.seq), e.ts)),
            E::FeedbackInjected(e) => Some((Some(e.seq), e.ts)),
            E::EndpointToolCallRefused(e) => Some((Some(e.seq), e.ts)),
            E::DispatchStart(_)
            | E::DispatchComplete(_)
            | E::StreamingStart(_)
            | E::Partial(_)
            | E::ToolCallWriting(_)
            | E::PromptProgress(_)
            | E::StreamingEnd(_)
            | E::ModelCompleted(_)
            | E::Reasoning(_)
            | E::ToolCompleted(_)
            | E::ToolCallPromoted(_)
            | E::PromotionSuppressed(_)
            | E::Rest(_)
            | E::Context(_)
            | E::StaleContextTokens(_)
            | E::Checkpoint(_)
            | E::PreSendBound(_)
            | E::CompactionStart(_)
            | E::CompactionCall(_)
            | E::Compaction(_)
            | E::CompactionSkipped(_)
            | E::CompactionUnproductive(_)
            | E::GateObservation(_)
            | E::GateAbort(_)
            | E::CycleSuspected(_)
            | E::ReasoningLoopSuspected(_)
            | E::ReasoningBoundNotApplied(_)
            | E::RepeatedToolFailure(_)
            | E::Header(_)
            | E::Unknown => None,
        }
    }
}
