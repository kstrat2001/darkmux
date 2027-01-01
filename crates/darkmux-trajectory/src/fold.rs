//! The one reading of a trajectory: the live tailer and the lab both count through [`TrajectoryFold::apply`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::event::{
    Checkpoint, DispatchComplete, DispatchStart, MalformedReason, ModelCompleted, RestReason, StreamFault,
    TrajectoryEvent, Verdict,
};
use crate::usage::{TokenSum, UsageCounts};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stream {
    pub seq: u64,
    pub start_ms: u64,
    /// `None` while open. A run that died mid-call leaves it open: its time is unknown, not zero.
    pub end_ms: Option<u64>,
    pub content_chars: u64,
    /// The first partial that grew `generated_chars`: the gap from the start is prefill plus transport. `None` on a
    /// runtime from before #2877, where a whole think would read as prefill.
    pub first_output_ms: Option<u64>,
    /// Partials that grew `generated_chars`. With one, the output came at once and there is no decode time.
    pub output_chunks: u32,
    generated_chars: u64,
}

impl Stream {
    /// Time to first token; `None` when there was no output.
    pub fn first_output_after_ms(&self) -> Option<u64> {
        self.first_output_ms.filter(|t| *t >= self.start_ms).map(|t| t - self.start_ms)
    }

    /// 0 while open.
    pub fn ms(&self) -> u64 {
        match self.end_ms {
            Some(end) if end >= self.start_ms => end - self.start_ms,
            _ => 0,
        }
    }
}

/// One turn is one `seq`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnDetail {
    /// Over every call of the turn: each checkpoint continuation reports its own.
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    pub reasoning_chars: u64,
    /// Answer chars seen with no stream open, from a runtime that did not record streams.
    pub content_chars: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolTaken {
    pub seq: u64,
    pub name: String,
    pub ok: bool,
    /// The runtime's preview.
    pub args: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestTaken {
    pub ms: u64,
    pub reason: RestReason,
    pub state: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CheckpointRuling {
    pub seq: u64,
    pub tail_ratio: Option<f64>,
    pub verdict: Verdict,
    /// What the detector found, whatever the policy did about it.
    pub judged_degenerate: bool,
    pub contradicts_its_ratio: bool,
}

/// The newest reply, which is the one a run's end came after.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastReply {
    pub finish_reason: String,
    pub stream_fault: Option<StreamFault>,
    /// The tools it called that were to run.
    pub calls: Vec<String>,
}

impl LastReply {
    fn of(m: &ModelCompleted) -> Self {
        let runs = m.tool_calls.iter().flatten().filter(|c| c.runs != Some(false));
        LastReply {
            finish_reason: m.finish_reason.clone(),
            stream_fault: m.stream_fault,
            calls: runs.map(|c| c.name.clone()).collect(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamGateFold {
    pub observations: u64,
    /// By the gate's own flag, acted on or not.
    pub degenerate_turns: BTreeSet<u64>,
    pub aborted_turns: BTreeSet<u64>,
    /// Records, not turns: a retry under the same `seq` can be aborted too.
    pub abort_events: u64,
    pub min_tail_ratio: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct DetectorCounts {
    pub cycle: u32,
    pub reasoning_loop: u32,
    pub repeated_failure: u32,
    pub intra_turn_stall: u32,
    pub empty_tool_calls: u32,
    pub per_turn_cap: u32,
    pub feedback_injected: u32,
    /// Calls, not promotion events.
    pub promoted_calls: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrajectoryFold {
    /// Zero means the trajectory said nothing at all.
    pub events: u64,
    /// `None` on a trajectory older than the header: #3035.
    pub schema_version: Option<String>,
    pub start: Option<DispatchStart>,
    pub complete: Option<DispatchComplete>,
    pub last_ts: Option<u64>,
    turn_seqs: BTreeSet<u64>,
    /// API calls, not turns.
    pub model_calls: u32,
    pub tokens: TokenSum,
    /// Completion tokens per `model.completed`, in order; `None` for a call that returned no usage.
    pub frames: Vec<Option<u64>>,
    /// Calls that carried no usage: when above zero, `tokens` is a floor.
    pub unreported_calls: u32,
    pub last_reply: Option<LastReply>,
    /// Replies the server broke off. Why: #3999.
    pub stream_faults: u32,
    /// For the calls the runtime cut. Not in `tokens`, which holds only what an endpoint reported. Why: #3018.
    pub estimated_completion_tokens: u64,
    pub turn_detail: BTreeMap<u64, TurnDetail>,
    pub streams: Vec<Stream>,
    /// The largest prompt any one call reported: the context at its fullest.
    pub prompt_tokens_peak: Option<u64>,
    compaction_events: u32,
    pub rests: Vec<RestTaken>,
    pub tools: Vec<ToolTaken>,
    /// They named no darkmux tool and never ran.
    pub tool_calls_invalid_name: u32,
    /// They named a tool the role was not granted.
    pub tool_calls_ungranted: u32,
    /// Malformed for a reason only a newer runtime knows. In neither count above, which would claim a cause
    /// nobody read, and not forwarded to the flow payload. Why: #3035.
    pub tool_calls_unclassified: u32,
    /// The endpoint could not parse them; they never ran. Why: #3839.
    pub tool_calls_unparsed: u32,
    pub checkpoints: Vec<CheckpointRuling>,
    /// The latest checkpoint's.
    pub checkpoint_policy: Option<String>,
    pub gate: StreamGateFold,
    pub detectors: DetectorCounts,
}

impl TrajectoryFold {
    pub fn from_lines(raw: &str) -> Self {
        let mut f = Self::default();
        for e in raw.lines().filter_map(crate::parse_line) {
            f.apply(&e);
        }
        f
    }

    /// A missing file folds to empty, and a torn multibyte character drops only its own line. Why: #3074.
    pub fn from_path(path: &Path) -> Self {
        let Ok(bytes) = std::fs::read(path) else {
            return Self::default();
        };
        Self::from_lines(&String::from_utf8_lossy(&bytes))
    }

    pub fn apply(&mut self, e: &TrajectoryEvent) {
        use TrajectoryEvent as E;
        if let E::Header(h) = e {
            self.schema_version.get_or_insert_with(|| h.schema_version.clone());
            return;
        }
        self.count(e);
        match e {
            E::DispatchStart(s) => {
                if self.start.is_none() {
                    self.start = Some(s.clone());
                }
            }
            E::DispatchComplete(c) => self.complete = Some(c.clone()),
            E::ModelCompleted(m) => {
                self.model_completed(m.seq, UsageCounts::of(m.usage.as_ref()));
                self.stream_faults = self.stream_faults.saturating_add(u32::from(m.stream_fault.is_some()));
                self.last_reply = Some(LastReply::of(m));
                self.estimated_completion_tokens =
                    self.estimated_completion_tokens.saturating_add(m.completion_estimate.unwrap_or(0));
            }
            E::StreamingStart(s) => self.streams.push(Stream {
                seq: s.seq,
                start_ms: s.ts,
                end_ms: None,
                content_chars: 0,
                first_output_ms: None,
                output_chunks: 0,
                generated_chars: 0,
            }),
            E::StreamingEnd(s) => {
                // An aborted turn is retried under the same seq, so the end pairs with the latest open stream.
                if let Some(open) =
                    self.streams.iter_mut().rev().find(|st| st.seq == s.seq && st.end_ms.is_none())
                {
                    open.end_ms = Some(s.ts);
                }
            }
            E::Partial(p) => self.partial(p),
            E::Reasoning(r) => {
                let t = self.turn_detail.entry(r.seq).or_default();
                t.reasoning_chars = t.reasoning_chars.saturating_add(r.reasoning_chars);
            }
            E::ToolCompleted(t) => self.tools.push(ToolTaken {
                seq: t.seq,
                name: t.tool_name.clone(),
                ok: t.ok,
                args: t.args.clone(),
            }),
            E::MalformedToolNames(m) => self.malformed_names(m),
            E::EndpointToolCallRefused(r) => self.refused_turn(r),
            E::Compaction(_) => self.compaction_events = self.compaction_events.saturating_add(1),
            E::Rest(r) => self.rests.push(RestTaken {
                ms: r.ms,
                reason: r.reason.clone(),
                state: r.state.clone(),
            }),
            E::Checkpoint(c) => self.checkpoint(c),
            E::GateObservation(g) => self.gate_observation(g),
            E::GateAbort(g) => {
                self.gate.abort_events = self.gate.abort_events.saturating_add(1);
                self.gate.aborted_turns.insert(g.seq);
            }
            E::CycleSuspected(_) => bump(&mut self.detectors.cycle, 1),
            E::ReasoningLoopSuspected(_) => bump(&mut self.detectors.reasoning_loop, 1),
            E::RepeatedToolFailure(_) => bump(&mut self.detectors.repeated_failure, 1),
            E::IntraTurnStallRecovered(_) => bump(&mut self.detectors.intra_turn_stall, 1),
            E::EmptyToolCallsRecovered(_) => bump(&mut self.detectors.empty_tool_calls, 1),
            E::PerTurnCapSalvaged(_) => bump(&mut self.detectors.per_turn_cap, 1),
            E::FeedbackInjected(_) => bump(&mut self.detectors.feedback_injected, 1),
            E::ToolCallPromoted(p) => {
                bump(&mut self.detectors.promoted_calls, u32::try_from(p.promoted_call_count).unwrap_or(u32::MAX))
            }
            E::ToolCallWriting(_)
            | E::PromptProgress(_)
            | E::PromotionSuppressed(_)
            | E::CompactionStart(_)
            | E::CompactionCall(_)
            | E::CompactionSkipped(_)
            | E::CompactionUnproductive(_)
            | E::Context(_)
            | E::StaleContextTokens(_)
            | E::PreSendBound(_)
            | E::ReasoningBoundNotApplied(_)
            | E::ToolCallDiscarded(_)
            | E::EscalationTriggered(_)
            | E::Header(_)
            | E::Unknown => {}
        }
    }

    fn gate_observation(&mut self, g: &crate::event::GateObservation) {
        self.gate.observations = self.gate.observations.saturating_add(1);
        if g.degenerate {
            self.gate.degenerate_turns.insert(g.seq);
        }
        if let Some(r) = g.tail_ratio {
            self.gate.min_tail_ratio = Some(self.gate.min_tail_ratio.map_or(r, |m| m.min(r)));
        }
    }

    fn malformed_names(&mut self, m: &crate::event::MalformedToolNames) {
        let n = u32::try_from(m.count).unwrap_or(u32::MAX);
        let bucket = self.malformed_bucket(m.reason);
        *bucket = bucket.saturating_add(n);
    }

    fn malformed_bucket(&mut self, reason: MalformedReason) -> &mut u32 {
        match reason {
            MalformedReason::NotATool => &mut self.tool_calls_invalid_name,
            MalformedReason::RealToolNotGranted => &mut self.tool_calls_ungranted,
            MalformedReason::Unknown => &mut self.tool_calls_unclassified,
        }
    }

    /// Its one call goes in the bucket it would take on an endpoint that returns the call. Why: #3839.
    fn refused_turn(&mut self, r: &crate::event::EndpointToolCallRefused) {
        self.turn_seqs.insert(r.seq);
        let bucket = match r.reason {
            Some(reason) => self.malformed_bucket(reason),
            None => &mut self.tool_calls_unparsed,
        };
        *bucket = bucket.saturating_add(1);
    }

    fn count(&mut self, e: &TrajectoryEvent) {
        self.events = self.events.saturating_add(1);
        if let Some(ts) = e.ts() {
            self.last_ts = Some(self.last_ts.map_or(ts, |t| t.max(ts)));
        }
    }

    fn model_completed(&mut self, seq: u64, counts: UsageCounts) {
        self.turn_seqs.insert(seq);
        self.model_calls = self.model_calls.saturating_add(1);
        self.tokens.add(&counts);
        if let Some(p) = counts.prompt {
            self.prompt_tokens_peak = Some(self.prompt_tokens_peak.map_or(p, |m| m.max(p)));
        }
        if !counts.reported() {
            self.unreported_calls = self.unreported_calls.saturating_add(1);
        }
        self.frames.push(counts.completion);
        let t = self.turn_detail.entry(seq).or_default();
        t.completion_tokens = t.completion_tokens.saturating_add(counts.completion.unwrap_or(0));
        t.reasoning_tokens = t.reasoning_tokens.saturating_add(counts.reasoning.unwrap_or(0));
    }

    fn partial(&mut self, p: &crate::event::Partial) {
        let (seq, cumulative_chars) = (p.seq, p.cumulative_chars);
        // Cumulative within one stream, so it belongs to the latest stream on this seq.
        if let Some(s) = self.streams.iter_mut().rev().find(|s| s.seq == seq) {
            s.content_chars = s.content_chars.max(cumulative_chars);
            // Output timing needs an open stream, a clock and `generated_chars`.
            match p.generated_chars {
                Some(g) if s.end_ms.is_none() && p.ts >= s.start_ms && p.ts > 0 && g > s.generated_chars => {
                    s.generated_chars = g;
                    s.output_chunks = s.output_chunks.saturating_add(1);
                    s.first_output_ms.get_or_insert(p.ts);
                }
                _ => {}
            }
        } else {
            let t = self.turn_detail.entry(seq).or_default();
            t.content_chars = t.content_chars.max(cumulative_chars);
        }
    }

    fn checkpoint(&mut self, c: &Checkpoint) {
        if let Some(p) = &c.policy {
            self.checkpoint_policy = Some(p.clone());
        }
        self.checkpoints.push(CheckpointRuling {
            seq: c.seq,
            tail_ratio: c.tail_ratio,
            verdict: c.verdict,
            judged_degenerate: c.judged_degenerate(),
            contradicts_its_ratio: c.contradicts_its_ratio(),
        });
    }

    /// Distinct `seq`s: a checkpoint continuation shares its turn's. Refused turns, which return no call, count too:
    /// #3839.
    pub fn turns(&self) -> u32 {
        u32::try_from(self.turn_seqs.len()).unwrap_or(u32::MAX)
    }

    pub fn compactions(&self) -> u32 {
        self.compaction_events
    }

    pub fn tool_calls(&self) -> u32 {
        u32::try_from(self.tools.len()).unwrap_or(u32::MAX)
    }

    /// Dispatched, and came back `ok: false`.
    pub fn tool_calls_failed(&self) -> u32 {
        u32::try_from(self.tools.iter().filter(|t| !t.ok).count()).unwrap_or(u32::MAX)
    }

    pub fn rest_count(&self) -> u32 {
        u32::try_from(self.rests.len()).unwrap_or(u32::MAX)
    }

    pub fn rest_ms(&self) -> u64 {
        self.rests.iter().fold(0u64, |acc, r| acc.saturating_add(r.ms))
    }

    /// A pause or the thermal governor, never the routine cool-down.
    pub fn paced_rest_ms(&self) -> u64 {
        self.rests
            .iter()
            .filter(|r| matches!(r.reason, RestReason::Paced(_)))
            .fold(0u64, |acc, r| acc.saturating_add(r.ms))
    }

    /// Closed streams only.
    pub fn generation_ms(&self, seq: u64) -> Option<u64> {
        let mut closed = self.streams.iter().filter(|s| s.seq == seq && s.end_ms.is_some()).peekable();
        closed.peek()?;
        Some(closed.fold(0u64, |acc, s| acc.saturating_add(s.ms())))
    }

    /// The runtime's own clock, or the span of the events for a run killed before `dispatch.complete`.
    pub fn wall_ms(&self) -> Option<u64> {
        if let Some(c) = &self.complete {
            return Some(c.wall_ms);
        }
        Some(self.last_ts?.saturating_sub(self.start.as_ref()?.ts))
    }

    pub fn started_at_ms(&self) -> Option<u64> {
        self.start.as_ref().map(|s| s.ts)
    }

    pub fn checkpoints_concluded(&self) -> u32 {
        u32::try_from(self.checkpoints.iter().filter(|c| c.verdict == Verdict::Conclude).count())
            .unwrap_or(u32::MAX)
    }

    /// The worst and the mean. The last ratio alone ranked a run that decayed and recovered above a clean one.
    /// Why: #1963.
    pub fn checkpoint_tail_ratios(&self) -> (Option<f64>, Option<f64>) {
        let ratios: Vec<f64> = self.checkpoints.iter().filter_map(|c| c.tail_ratio).collect();
        if ratios.is_empty() {
            return (None, None);
        }
        let min = ratios.iter().copied().fold(f64::INFINITY, f64::min);
        (Some(min), Some(ratios.iter().sum::<f64>() / ratios.len() as f64))
    }
}

fn bump(counter: &mut u32, by: u32) {
    *counter = counter.saturating_add(by);
}
