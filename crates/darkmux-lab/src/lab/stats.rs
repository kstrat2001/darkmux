//! (#2855) A run's derived metrics, and the checks that say whether each may be quoted. The naive reading of these
//! artifacts is often wrong; each rule here answers a wrong number once published. Why: #2859.

use anyhow::Result;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub const RUN_STATS_SCHEMA_VERSION: &str = "2.6.0";

use darkmux_trajectory::DEGENERATE_TAIL_RATIO;

/// Measured busy samples read 96-97% and idle ones 0-2%; the line only separates the two (#3953).
pub const BUSY_GPU_PCT: u64 = 20;

/// (#3402) At or under this the GPU drew only background work. Measured on an M5 Max only; a smaller GPU may
/// generate below it. Why: #3613.
pub const IDLE_GPU_W: f64 = 2.5;

/// Four places print 0.2499837 as the threshold itself. Why: #2859.
pub const TAIL_RATIO_DISPLAY_DP: usize = 6;

/// Outside this band, one of the two counters is not measuring what its name says (#3953).
pub const PLAUSIBLE_CHARS_PER_TOKEN: (f64, f64) = (2.0, 8.0);

fn round(v: f64, dp: i32) -> f64 {
    let f = 10f64.powi(dp);
    (v * f).round() / f
}

fn mean(xs: impl Iterator<Item = f64>) -> Option<f64> {
    let (sum, n) = xs.fold((0.0, 0usize), |(s, n), x| (s + x, n + 1));
    if n == 0 { None } else { Some(sum / n as f64) }
}


/// The mid-call gate (`dispatch.gate.*`). `degenerate_turns` is its judgment, recorded even when the policy did
/// not let it act. Why: #2859.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct StreamGate {
    pub observations: usize,
    pub degenerate_turns: Vec<u64>,
    pub aborts: usize,
    pub min_tail_ratio: Option<f64>,
}

/// The per-call-cap gate (`dispatch.checkpoint`). Why: #2859.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct CheckpointGate {
    pub observations: usize,
    /// Judged degenerate (`would_conclude`), whatever the policy then did (#2859).
    pub degenerate_turns: Vec<u64>,
    /// Actually cut (`verdict: conclude`); empty under `record` and `warn` (#2947).
    pub concluded_turns: Vec<u64>,
    /// Re-derived from [`DEGENERATE_TAIL_RATIO`], for the cross-check only.
    pub degenerate_turns_by_ratio: Vec<u64>,
    pub min_tail_ratio: Option<f64>,
    /// From the checkpoint records, else the policy the host resolved, so a clean run and an `off` run differ (#3953).
    /// Passed through as recorded, older spellings included (#2947).
    pub policy: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct Gates {
    pub stream: StreamGate,
    pub checkpoint: CheckpointGate,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct SuspectTurn {
    pub seq: u64,
    pub reasoning_chars_per_token: f64,
}

/// A figure whose check fails still prints, with its caveat. Why: #2859.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct RunChecks {
    pub telemetry_covers_run: bool,
    /// The policy that ran against the one the host resolved: the runtime reads its own environment (#3953).
    /// `None` when only one source exists.
    pub policy_consistent: Option<bool>,
    pub rest_within_wall: bool,
    /// False means no power data, not no power drawn (#2859).
    pub have_telemetry_samples: bool,
    pub have_flow_records: bool,
    /// False: the build that recorded the run judged with another threshold than [`DEGENERATE_TAIL_RATIO`].
    /// Only a clean verdict under the threshold shows that: the character fallback condemns at any ratio (#3766).
    pub verdict_matches_ratio: bool,
    /// False: `tok_per_s` covers the billed streams only; quote [`RunStats::billed_gen_fraction`] with it (#2859).
    pub all_streams_billed: bool,
    /// False: unbilled streams are known from gate aborts alone, so the timing split is weaker (#3953).
    pub frames_match_streams: bool,
    /// False: the run died mid-call, and that stream's generation time is unknown, not zero.
    pub streams_terminated: bool,
}

#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct RunStats {
    pub schema_version: &'static str,
    /// Each distinct role its dispatches recorded, for `lab submit` alone. Why: #3775.
    #[serde(skip)]
    pub roles: Vec<darkmux_flow::payload::DispatchRoleInputs>,
    pub run: String,
    pub model: Option<String>,
    pub result: Option<String>,
    /// The denominator of cost per success. Why: #2855.
    pub verify: Option<String>,
    /// (#2833) The fixture declares a test baseline but the run predates the work gate, so `verify` only means
    /// "exited 0".
    pub verify_ungated: bool,
    pub ok: Option<bool>,

    /// Lets a set detect runs whose windows overlap (#2870). Absent when the trajectory has no start.
    pub started_at_unix_ms: Option<u64>,
    /// For a run killed before its end, the span its events cover.
    pub wall_ms: u64,
    pub rest_ms: u64,
    /// Compare engines on this one: rest is charged per turn. Why: #2848.
    pub active_ms: u64,
    pub rest_events: usize,
    /// For display; the ratchet signal is [`RunStats::thermal_ratchet_fired`] (#2870).
    pub rest_delays_ms: Vec<u64>,
    pub rest_reasons: Vec<String>,
    pub rest_states: Vec<String>,
    /// The `thermal-duty-cycle` delays never shrank and grew at least once. Why: #2870.
    pub thermal_ratchet_fired: bool,
    pub rest_ms_per_turn: Option<f64>,

    pub turns: u64,
    pub compactions: u64,
    pub reasoning_chars: u64,
    pub content_chars: u64,
    pub completion_tokens: u64,
    pub reasoning_tokens: u64,
    /// (#3017) A call with no reported usage adds 0, so above zero every token figure here is a lower bound.
    pub calls_unreported: usize,
    pub suspect_turns: Vec<SuspectTurn>,
    pub tool_calls: BTreeMap<String, usize>,
    pub tool_calls_total: usize,
    pub tool_calls_failed: usize,

    pub streams: usize,
    pub streams_unbilled: usize,
    pub streams_unterminated: usize,
    pub turns_with_stream_abort: Vec<u64>,
    pub gen_ms_billed: u64,
    pub gen_ms_all: u64,
    pub unbilled_gen_ms: u64,
    /// Low means `tok_per_s` rests on a small sample (#2859).
    pub billed_gen_fraction: Option<f64>,
    /// Over stream bookends, never wall clock, which includes tools and rest. Why: #2855.
    pub tok_per_s: Option<f64>,
    /// (#3352) `tok_per_s` without prefill. `None` when the split is unknown for a billed stream, never a guess.
    pub decode_tok_per_s: Option<f64>,
    /// (#3352) The wait `decode_tok_per_s` leaves out; `None` exactly when it is.
    pub prefill_ms_billed: Option<u64>,
    /// (#3352) Includes transport: a stream opens before its request is sent.
    pub first_token_ms_median: Option<u64>,
    pub first_token_ms_max: Option<u64>,
    /// (#3352) The largest prompt any one call sent, in tokens.
    pub context_peak_tokens: Option<u64>,
    /// The thinking channel, over every stream; not a measure of answer output (#2859).
    pub reasoning_chars_per_s: Option<f64>,

    pub gates: Gates,
    /// Read from the run's own `dispatch.start`, so an arm's settings are not assumed (#2855).
    pub bounds: BTreeMap<String, darkmux_flow::payload::Knob>,
    /// (#3236) `None` on a run from before flow 2.10.0 does not mean "no changes".
    pub workspace_changes: Option<darkmux_flow::payload::WorkspaceChanges>,

    pub gpu_w_busy: Option<f64>,
    /// (#3402) Over every sample in the window, busy or not.
    pub gpu_w_max: Option<f64>,
    pub cpu_w_busy: Option<f64>,
    pub pkg_w_busy: Option<f64>,
    /// (#3331) `None` where the host reads no GPU utilization: a duty from stream bookends is not a GPU figure.
    pub gpu_duty_pct: Option<f64>,
    pub busy_basis: Option<BusyBasis>,
    /// (#3331) Why each absent host figure is absent: "this host does not read it" is not "never measured".
    pub host_unmeasured: BTreeMap<String, String>,
    /// (#3331) In °C. A temperature, not a thermal pressure state.
    pub board_temp_c_max_busy: Option<f64>,
    pub fan_rpm_max_busy: Option<u32>,
    pub samples_busy: usize,
    pub samples_idle: usize,
    /// Extrapolated from the duty cycle, so absent when telemetry does not cover the run (#2859).
    pub busy_ms: Option<u64>,
    /// Energy while busy, not the run's total draw: label it that way. Why: #2870.
    pub pkg_j_busy: Option<f64>,
    /// Billed seconds against billed tokens. Why: #2855.
    pub pkg_j_per_1k_tokens: Option<f64>,
    pub pkg_j_per_1k_reasoning_chars: Option<f64>,
    pub thermal_states_busy: BTreeMap<String, usize>,
    /// The evidence of real slowing: a `fair` thermal state is not throttling (#3953).
    pub cpu_speed_limit_min: Option<u64>,
    pub throttled_samples: usize,
    /// Machine-wide, not this run's footprint.
    pub mem_pct_busy_max: Option<u64>,
    pub telemetry_max_gap_ms: Option<u64>,
    /// (#3644) Which machine served the model, from the run's own snapshot. `unknown` or `None` withholds every host
    /// figure, each listed in `host_unmeasured`.
    pub hardware: Option<darkmux_types::Hardware>,
    /// (#3644) This machine's own readings when it is not known to have served the run; never the run's figures.
    pub this_machine: Option<MachineReadings>,
    /// (#3644) Compactions this machine served, for a run it is not known to have served. `None` when one cannot be
    /// placed.
    pub compactor_calls_here: Option<u64>,

    pub flow_records_in_window: usize,
    pub flow_scan: FlowScan,
    pub checks: RunChecks,
}

impl RunStats {
    pub fn unreconciled(&self) -> Vec<&'static str> {
        let c = &self.checks;
        let mut out = Vec::new();
        if self.result.as_deref() == Some(darkmux_trajectory::RESULT_INTERRUPTED) {
            out.push("the run was interrupted: these figures cover only what completed");
        }
        if !c.rest_within_wall {
            out.push("rest exceeds wall");
        }
        if !c.verdict_matches_ratio {
            out.push("the recorded verdicts and the tail-ratio threshold disagree");
        }
        if !c.all_streams_billed {
            out.push("tok/s and energy per token cover only the billed streams");
        }
        if self.calls_unreported > 0 {
            out.push("some model calls reported no usage; the token totals are a lower bound");
        }
        if !c.frames_match_streams {
            out.push("usage frames and streams did not pair 1:1");
        }
        if !c.streams_terminated {
            out.push("a stream never ended");
        }
        self.host_caveats(&mut out);
        if c.policy_consistent == Some(false) {
            out.push("the detection policy that ran differs from the one the host resolved");
        }
        if self.flow_scan.files_read_errors > 0 {
            out.push("a flow file could not be read to the end; telemetry and flow records may be incomplete");
        }
        if !c.have_flow_records {
            out.push("no flow records for this session in the window; its dispatch bounds are unknown");
        }
        if !self.suspect_turns.is_empty() {
            out.push("a turn's reasoning chars per token is implausible; its reasoning counts may not measure what they say");
        }
        out
    }

    fn host_caveats(&self, out: &mut Vec<&'static str>) {
        let c = &self.checks;
        if !c.have_telemetry_samples {
            out.push("no host telemetry in the run window");
            return;
        }
        if !c.telemetry_covers_run {
            out.push("host telemetry does not cover the whole run; busy time and energy are withheld");
        }
    }
}

/// (#3644) No energy per token: this machine's watts against another machine's tokens measure nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, schemars::JsonSchema)]
pub struct MachineReadings {
    pub gpu_w_busy: Option<f64>,
    pub gpu_w_max: Option<f64>,
    pub cpu_w_busy: Option<f64>,
    pub pkg_w_busy: Option<f64>,
    pub gpu_duty_pct: Option<f64>,
    pub busy_ms: Option<u64>,
    pub thermal_states_busy: BTreeMap<String, usize>,
    pub cpu_speed_limit_min: Option<u64>,
    pub throttled_samples: usize,
    pub mem_pct_busy_max: Option<u64>,
    pub board_temp_c_max_busy: Option<f64>,
    pub fan_rpm_max_busy: Option<u32>,
}

/// (#3644) From the run's own snapshot, never today's registry. `None` when the entries disagree or declare nothing.
pub(crate) fn served_hardware(
    snapshot: Option<&[crate::lab::manifest::ModelHardware]>,
    model: Option<&str>,
) -> Option<darkmux_types::Hardware> {
    let snapshot = snapshot?;
    let matches = crate::lab::manifest::snapshot_matches(snapshot, model.unwrap_or_default());
    match matches.is_empty() {
        true => agreed(snapshot.iter().map(|e| e.hardware)),
        false => agreed(matches.into_iter().map(|e| e.hardware)),
    }
}

/// (#3644) Counts each `compaction.start`, answered or not: an unanswered call drew power here too.
pub(crate) fn compactor_calls_here(trajectory: &str, snapshot: Option<&[crate::lab::manifest::ModelHardware]>) -> Option<u64> {
    compactor_models(trajectory).iter().try_fold(0, |here, model| match placed(snapshot?, model.as_deref()?)? {
        darkmux_types::Hardware::SubmittingMachine => Some(here + 1),
        darkmux_types::Hardware::Unknown => Some(here),
    })
}

/// Falls back to `compaction.call` for a trajectory with no starts (#3644).
fn compactor_models(trajectory: &str) -> Vec<Option<String>> {
    use darkmux_trajectory::event::{parse_line, TrajectoryEvent};
    let (mut starts, mut replies) = (Vec::new(), Vec::new());
    for event in trajectory.lines().filter_map(parse_line) {
        match event {
            TrajectoryEvent::CompactionStart(s) => starts.push(s.requested_model),
            TrajectoryEvent::CompactionCall(c) => replies.push(Some(c.requested_model)),
            _ => {}
        }
    }
    if starts.is_empty() { replies } else { starts }
}

fn placed(snapshot: &[crate::lab::manifest::ModelHardware], model: &str) -> Option<darkmux_types::Hardware> {
    agreed(crate::lab::manifest::snapshot_matches(snapshot, model).into_iter().map(|e| e.hardware))
}

fn agreed(mut all: impl Iterator<Item = Option<darkmux_types::Hardware>>) -> Option<darkmux_types::Hardware> {
    let first = all.next()??;
    all.all(|h| h == Some(first)).then_some(first)
}

const SERVED_ELSEWHERE: &str = "another machine served the run's model (hardware: unknown), so this machine's telemetry does not describe it";

const NO_HARDWARE: &str = "this run recorded no hardware, so this machine's readings can't be attributed to it";

pub(crate) fn not_attributed(hardware: Option<darkmux_types::Hardware>) -> Option<&'static str> {
    match hardware {
        Some(darkmux_types::Hardware::SubmittingMachine) => None,
        Some(darkmux_types::Hardware::Unknown) => Some(SERVED_ELSEWHERE),
        None => Some(NO_HARDWARE),
    }
}

const WITHHELD_ELSEWHERE: [&str; 15] = [
    "gpu_w_busy",
    "gpu_w_max",
    "cpu_w_busy",
    "pkg_w_busy",
    "gpu_duty_pct",
    "busy_ms",
    "pkg_j_busy",
    "pkg_j_per_1k_tokens",
    "pkg_j_per_1k_reasoning_chars",
    "thermal_states_busy",
    "cpu_speed_limit_min",
    "throttled_samples",
    "mem_pct_busy_max",
    "board_temp_c_max_busy",
    "fan_rpm_max_busy",
];

fn attribute_host(stats: &mut RunStats, hardware: Option<darkmux_types::Hardware>) {
    stats.hardware = hardware;
    if let Some(why) = not_attributed(hardware).filter(|_| stats.checks.have_telemetry_samples) {
        stats.this_machine = Some(withhold_host(stats, why));
    }
}

fn withhold_host(s: &mut RunStats, why: &str) -> MachineReadings {
    let kept = MachineReadings {
        gpu_w_busy: s.gpu_w_busy.take(),
        gpu_w_max: s.gpu_w_max.take(),
        cpu_w_busy: s.cpu_w_busy.take(),
        pkg_w_busy: s.pkg_w_busy.take(),
        gpu_duty_pct: s.gpu_duty_pct.take(),
        busy_ms: s.busy_ms.take(),
        thermal_states_busy: std::mem::take(&mut s.thermal_states_busy),
        cpu_speed_limit_min: s.cpu_speed_limit_min.take(),
        throttled_samples: std::mem::take(&mut s.throttled_samples),
        mem_pct_busy_max: s.mem_pct_busy_max.take(),
        board_temp_c_max_busy: s.board_temp_c_max_busy.take(),
        fan_rpm_max_busy: s.fan_rpm_max_busy.take(),
    };
    (s.pkg_j_busy, s.pkg_j_per_1k_tokens, s.pkg_j_per_1k_reasoning_chars) = (None, None, None);
    for field in WITHHELD_ELSEWHERE {
        s.host_unmeasured.insert(field.to_string(), why.to_string());
    }
    kept
}


/// The governor's own rests; a rest for any other reason carries no ratchet evidence (#2870).
const THERMAL_DUTY_CYCLE_REASON: &str = "thermal-duty-cycle";

/// The ratchet only multiplies the delay, so a decrease anywhere rules it out. Why: #2870.
fn thermal_delay_escalated(rests: &[darkmux_trajectory::RestTaken]) -> bool {
    let thermal: Vec<u64> = rests
        .iter()
        .filter(|r| matches!(&r.reason, darkmux_trajectory::RestReason::Paced(p) if p == THERMAL_DUTY_CYCLE_REASON))
        .map(|r| r.ms)
        .collect();
    thermal.windows(2).all(|w| w[1] >= w[0]) && thermal.windows(2).any(|w| w[1] > w[0])
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Sample {
    ts: u64,
    /// The time this sample stands for: milliseconds since the sampler's previous one (#3953).
    interval_ms: Option<u64>,
    /// (#3331) `None` where the host reads none (Omarchy).
    gpu_pct: Option<u64>,
    w_gpu: Option<f64>,
    w_cpu: Option<f64>,
    w_total: f64,
    thermal_state: Option<String>,
    /// (#3331) `None` where nothing read it, which is not "never capped".
    cpu_speed_limit_pct: Option<u64>,
    mem_pct: u64,
    board_temp_c_max: Option<f64>,
    fan_rpm: Option<u32>,
    /// Set by [`mark_in_stream`]; decides busy when there is no `gpu_pct` (#3331).
    in_stream: bool,
}

impl Sample {
    /// (#3331) With no GPU figure, a sample is busy when it was taken while a model stream was open.
    fn busy(&self) -> bool {
        match self.gpu_pct {
            Some(pct) => pct >= BUSY_GPU_PCT,
            None => self.in_stream,
        }
    }
}

/// (#3331) A stream still open at the end (the run died mid-call) is open until `run_to`.
fn mark_in_stream(samples: &mut [Sample], streams: &[darkmux_trajectory::Stream], run_to: u64) {
    for s in samples.iter_mut() {
        s.in_stream = streams.iter().any(|st| s.ts >= st.start_ms && s.ts <= st.end_ms.unwrap_or(run_to));
    }
}

/// The host writes a run's first record before its clock starts and its last after it ends. Telemetry never uses
/// this slack. Why: #3953.
pub const WINDOW_SLACK_MS: u64 = 5 * 60 * 1000;

/// The scan's own cost, so the data can show the observer was negligible (#2859).
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct FlowScan {
    pub files_total: usize,
    /// Last written before the run began (#2859).
    pub files_skipped: usize,
    pub files_read: usize,
    /// Skipped, read and unreadable always add up to `files_total`.
    pub files_unreadable: usize,
    /// A subset of `files_read`: what came before the error was used.
    pub files_read_errors: usize,
    /// Their own clock passed the window's end (#2859).
    pub files_stopped_early: usize,
    pub lines_scanned: usize,
    pub gather_ms: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FlowFacts {
    samples: Vec<Sample>,
    records_for_session: usize,
    bounds: BTreeMap<String, darkmux_flow::payload::Knob>,
    workspace_changes: Option<darkmux_flow::payload::WorkspaceChanges>,
    roles: Vec<darkmux_flow::payload::DispatchRoleInputs>,
    scan: FlowScan,
}

/// Stops once the file's clock passes the window plus slack: flow files are append-only (#3953). With no sampler
/// there is no clock, so it reads to the end. Returns `(lines_scanned, stopped_early, read_error)`.
pub(crate) fn scan_flow_lines(
    mut reader: impl std::io::BufRead,
    run_from: u64,
    run_to: u64,
    session_id: Option<&str>,
    facts: &mut FlowFacts,
) -> (usize, bool, bool) {
    let stop_after = run_to.saturating_add(WINDOW_SLACK_MS);
    let mut scanned = 0usize;
    let mut buf = Vec::new();
    loop {
        buf.clear();
        // By line and lossily: one bad byte costs one line, not the whole day's file (#3953).
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            // A directory named like a day file opens and then fails to read; the caller is told (#3953).
            Err(_) => return (scanned, false, true),
            Ok(_) => {}
        }
        scanned += 1;
        let text = String::from_utf8_lossy(&buf);
        let line = text.trim();
        if line.is_empty() {
            continue;
        }
        let Some(r) = darkmux_flow::reader::parse_value(line) else { continue };
        let action = darkmux_flow::reader::action_of(&r);
        let payload = payload_this_read_wants(action.as_ref(), &r);
        let sample = match &payload {
            Some(darkmux_flow::Payload::MachineTelemetry(p)) => Some(p),
            _ => None,
        };
        let clock = sample.map(|p| p.now.sampled_at_ms);
        if clock.is_some_and(|ts| ts > stop_after) {
            return (scanned, true, false);
        }

        if let Some(sid) = session_id {
            if r.get("session_id").and_then(|v| v.as_str()) == Some(sid) {
                facts.records_for_session += 1;
                note_session_record(facts, action.as_ref(), &r);
            }
        }

        let (Some(p), Some(ts)) = (sample, clock) else { continue };
        if ts < run_from || ts > run_to {
            continue;
        }
        facts.samples.extend(sample_of(p, ts));
    }
    (scanned, false, false)
}

fn payload_this_read_wants(action: Option<&darkmux_flow::FlowAction>, r: &serde_json::Value) -> Option<darkmux_flow::Payload> {
    match action {
        Some(darkmux_flow::FlowAction::MachineTelemetry) => darkmux_flow::reader::payload_of(r),
        _ => None,
    }
}

fn note_session_record(facts: &mut FlowFacts, action: Option<&darkmux_flow::FlowAction>, r: &serde_json::Value) {
    if action == Some(&darkmux_flow::FlowAction::DispatchStart) {
        merge_bounds(&mut facts.bounds, r);
        note_role(&mut facts.roles, r);
    }
    if let Some(w) = terminal_workspace_changes(action, r) {
        facts.workspace_changes = Some(w);
    }
}

fn note_role(into: &mut Vec<darkmux_flow::payload::DispatchRoleInputs>, record: &serde_json::Value) {
    let role = record.pointer("/payload/role").cloned().and_then(|r| serde_json::from_value(r).ok());
    into.extend(role.filter(|r| !into.contains(r)));
}

/// (#3236) A block this build cannot read is skipped, never the run.
fn terminal_workspace_changes(
    action: Option<&darkmux_flow::FlowAction>,
    record: &serde_json::Value,
) -> Option<darkmux_flow::payload::WorkspaceChanges> {
    use darkmux_flow::FlowAction::{DispatchComplete, DispatchError};
    if !matches!(action, Some(DispatchComplete | DispatchError)) {
        return None;
    }
    serde_json::from_value(record.pointer("/payload/workspace_changes")?.clone()).ok()
}

/// Read as a map, not `RuntimeBounds`, so a knob a newer writer adds is kept (#3953).
fn merge_bounds(into: &mut BTreeMap<String, darkmux_flow::payload::Knob>, record: &serde_json::Value) {
    let Some(serde_json::Value::Object(knobs)) = record.pointer("/payload/bounds") else { return };
    for (name, raw) in knobs {
        if let Ok(knob) = serde_json::from_value(raw.clone()) {
            into.entry(name.clone()).or_insert(knob);
        }
    }
}

fn sample_of(p: &darkmux_flow::payload::MachineTelemetryPayload, ts: u64) -> Option<Sample> {
    // (#3331) A host with no per-rail split writes only `package_power_mw`.
    let pw = p.now.power_mw.as_ref();
    let total_mw = pw.map(|pw| pw.total).or(p.now.package_power_mw)?;
    Some(Sample {
        ts,
        interval_ms: p.interval_ms,
        gpu_pct: p.now.gpu_pct,
        w_gpu: pw.map(|pw| pw.gpu as f64 / 1000.0),
        w_cpu: pw.map(|pw| pw.cpu as f64 / 1000.0),
        w_total: total_mw as f64 / 1000.0,
        thermal_state: p.now.thermal.as_ref().map(|t| t.state.clone()),
        cpu_speed_limit_pct: p.now.thermal.as_ref().map(|t| t.cpu_speed_limit_pct),
        mem_pct: p.now.mem_pct.unwrap_or(0),
        board_temp_c_max: p.now.sensors.as_ref().and_then(|b| b.temps_c.values().copied().reduce(f64::max)),
        fan_rpm: p.now.sensors.as_ref().and_then(|b| b.fan_rpm),
        in_stream: false,
    })
}

fn mtime_ms(path: &Path) -> Option<u64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64)
}

/// Bounded by the run, not the archive. Files are chosen by modification time, never by name: names are UTC dates,
/// and a run can cross midnight. Why: #2859.
fn read_flows(flows_dir: &Path, session_id: Option<&str>, run_from: u64, run_to: u64) -> FlowFacts {
    let started = std::time::Instant::now();
    let mut facts = FlowFacts::default();
    let Ok(entries) = std::fs::read_dir(flows_dir) else { return facts };
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect();
    paths.sort();
    let open_from = run_from.saturating_sub(WINDOW_SLACK_MS);
    for path in paths {
        facts.scan.files_total += 1;
        // An unreadable mtime is not evidence the file is old: read it.
        if mtime_ms(&path).is_some_and(|m| m < open_from) {
            facts.scan.files_skipped += 1;
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else {
            facts.scan.files_unreadable += 1;
            continue;
        };
        facts.scan.files_read += 1;
        let (lines, stopped, read_error) = scan_flow_lines(
            std::io::BufReader::new(file),
            run_from,
            run_to,
            session_id,
            &mut facts,
        );
        facts.scan.lines_scanned += lines;
        if stopped {
            facts.scan.files_stopped_early += 1;
        }
        if read_error {
            facts.scan.files_read_errors += 1;
        }
    }
    facts.scan.gather_ms = started.elapsed().as_millis() as u64;
    facts
}

struct Coverage {
    weight_busy: u64,
    weight_all: u64,
    max_gap_ms: Option<u64>,
    covers_run: bool,
}

/// A sample may land up to one interval late, but not this far (#3953).
const TELEMETRY_GAP_FLOOR_MS: u64 = 10_000;

/// A sample stands for its own interval; an unstamped one for at most the typical interval, never back to the
/// previous sample, which would hide every gap. Why: #3953.
fn telemetry_coverage(samples: &[Sample], from: u64, to: u64) -> Coverage {
    let mut sorted: Vec<&Sample> = samples.iter().collect();
    sorted.sort_by_key(|s| s.ts);
    let mut intervals: Vec<u64> = sorted.iter().filter_map(|s| s.interval_ms).collect();
    intervals.sort_unstable();
    let typical = intervals.get(intervals.len() / 2).copied();
    let unstamped_reach = typical.unwrap_or(TELEMETRY_GAP_FLOOR_MS);
    let (mut weight_busy, mut weight_all) = (0u64, 0u64);
    let mut covered_to = from;
    let mut max_gap = 0u64;
    for s in &sorted {
        let back = s.interval_ms.unwrap_or(unstamped_reach);
        let start = s.ts.saturating_sub(back).max(from);
        max_gap = max_gap.max(start.saturating_sub(covered_to));
        let w = s.ts.saturating_sub(start.max(covered_to.min(s.ts)));
        weight_all += w;
        if s.busy() {
            weight_busy += w;
        }
        covered_to = covered_to.max(s.ts);
    }
    if sorted.is_empty() {
        return Coverage { weight_busy: 0, weight_all: 0, max_gap_ms: None, covers_run: false };
    }
    // The tail is the only sign of a sampler that stopped partway through (#3953).
    max_gap = max_gap.max(to.saturating_sub(covered_to));
    let allowed = (2 * typical.unwrap_or(0)).max(TELEMETRY_GAP_FLOOR_MS);
    Coverage { weight_busy, weight_all, max_gap_ms: Some(max_gap), covers_run: max_gap <= allowed }
}


pub fn run_stats(run: &str) -> Result<RunStats> {
    let dir = crate::lab::inspect::resolve_run_dir(run);
    compute_from_dir(&dir, &darkmux_types::config_access::flows_dir())
}

/// Older runs wrote a bare word; both shapes normalize to one.
fn verify_word(m: &crate::lab::manifest::RunManifest) -> Option<String> {
    match m.verify.as_ref()?.as_ref()? {
        crate::lab::manifest::ManifestVerify::Legacy(word) => Some(word.clone()),
        crate::lab::manifest::ManifestVerify::Report(r) => Some(if r.passed { "pass" } else { "fail" }.to_string()),
        crate::lab::manifest::ManifestVerify::Unrecognized(_) => None,
    }
}

/// A missing or empty `flows_dir` is not an error: the checks report that there is no power data (#2859).
pub fn compute_from_dir(run_dir: &Path, flows_dir: &Path) -> Result<RunStats> {
    if !run_dir.is_dir() {
        anyhow::bail!(
            "no run directory at {}; pass a path, or a run id under {}",
            run_dir.display(),
            darkmux_types::config_access::lab_dir().display()
        );
    }
    let fold = crate::lab::inspect::checked_run_trajectory(run_dir)?;
    if fold.events == 0 {
        anyhow::bail!(
            "no trajectory events in {}: a run without a trajectory has no derivable numbers",
            run_dir.display()
        );
    }

    let side = |name: &str, key: &str| -> Option<serde_json::Value> {
        let raw = std::fs::read_to_string(run_dir.join(name)).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        v.get(key).cloned()
    };
    let manifest = crate::lab::manifest::RunManifest::read_lenient(run_dir);
    let session_id = side("lifecycle.json", "session_id")
        .and_then(|v| v.as_str().map(|s| s.to_string()))
        .or_else(|| manifest.as_ref().and_then(|m| m.session_id.clone()));
    let verify = manifest.as_ref().and_then(verify_word);
    let ok = manifest.as_ref().and_then(|m| m.ok);

    // (#2833) True when the fixture the run used declares a baseline and the run predates the gate. An unreadable
    // fixture stays `false` rather than guessing.
    let schema_version = manifest.as_ref().and_then(|m| m.schema_version);
    let fixture_source_path = manifest.as_ref().and_then(|m| m.fixture.as_ref()?.source_path.clone()?);
    let verify_ungated = verify.is_some()
        && schema_version.unwrap_or(0) < 6
        && fixture_source_path
            .as_deref()
            .map(|p| crate::lab::fixture::FixtureManifest::load_from_dir(Path::new(p))
                .ok()
                .and_then(|m| m.baseline.get("test_count").cloned())
                .is_some())
            .unwrap_or(false);

    let wall_ms = fold.wall_ms().unwrap_or(0);
    let started = fold.started_at_ms().unwrap_or(0);
    let flows = read_flows(flows_dir, session_id.as_deref(), started, started.saturating_add(wall_ms));

    let run_id = run_dir.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut stats = derive_stats(run_id, &fold, flows, verify, ok);
    stats.verify_ungated = verify_ungated;
    attribute_run(&mut stats, run_dir, manifest.as_ref().and_then(|m| m.model_hardware.as_deref()));
    Ok(stats)
}

fn attribute_run(stats: &mut RunStats, run_dir: &Path, snapshot: Option<&[crate::lab::manifest::ModelHardware]>) {
    let hardware = served_hardware(snapshot, stats.model.as_deref());
    attribute_host(stats, hardware);
    if not_attributed(hardware).is_some() {
        // Read again only for such a run: the fold keeps no compactor model names (#3644).
        let trajectory = std::fs::read_to_string(run_dir.join(darkmux_trajectory::TRAJECTORY_FILE)).unwrap_or_default();
        stats.compactor_calls_here = compactor_calls_here(&trajectory, snapshot);
    }
}

pub(crate) fn derive_stats(
    run: String,
    fold: &darkmux_trajectory::TrajectoryFold,
    mut flows: FlowFacts,
    verify: Option<String>,
    ok: Option<bool>,
) -> RunStats {
    let wall_ms = fold.wall_ms().unwrap_or(0);
    let run_from = fold.started_at_ms().unwrap_or(0);
    let run_to = run_from.saturating_add(wall_ms);
    let turns = u64::from(fold.turns());
    let rest_ms = fold.rest_ms();
    let billing = StreamBilling::of(fold);
    let decode = Decode::of(fold, &billing);
    let completion_tokens = fold.tokens.completion;
    let reasoning_chars: u64 = fold.turn_detail.values().map(|e| e.reasoning_chars).sum();
    let content_chars: u64 = fold.streams.iter().map(|s| s.content_chars).sum::<u64>()
        + fold.turn_detail.values().map(|e| e.content_chars).sum::<u64>();
    let bounds_policy = flows
        .bounds
        .get("detection_degeneracy_policy")
        .and_then(|k| k.value.as_ref())
        .and_then(|v| v.as_str())
        .map(|v| v.to_string());
    let checkpoint = checkpoint_gate(fold, bounds_policy.clone());
    let verdict_matches_ratio = !fold.checkpoints.iter().any(|c| c.contradicts_its_ratio);
    mark_in_stream(&mut flows.samples, &fold.streams, run_to);
    let host = HostFigures::of(&flows, run_from, run_to, wall_ms);
    let mut tool_calls: BTreeMap<String, usize> = BTreeMap::new();
    for t in &fold.tools {
        *tool_calls.entry(t.name.clone()).or_insert(0) += 1;
    }
    let rest_strings = |f: fn(&darkmux_trajectory::RestTaken) -> String| -> Vec<String> {
        fold.rests.iter().map(f).collect::<BTreeSet<_>>().into_iter().collect()
    };

    RunStats {
        schema_version: RUN_STATS_SCHEMA_VERSION,
        roles: std::mem::take(&mut flows.roles),
        run,
        model: fold.start.as_ref().map(|s| s.model.clone()).filter(|m| !m.is_empty()),
        result: fold.complete.as_ref().map(|c| c.result.clone()),
        verify,
        // Set by `compute_from_dir`, which knows the fixture path.
        verify_ungated: false,
        ok,
        started_at_unix_ms: fold.started_at_ms(),
        wall_ms,
        rest_ms,
        active_ms: wall_ms.saturating_sub(rest_ms),
        rest_events: fold.rests.len(),
        thermal_ratchet_fired: thermal_delay_escalated(&fold.rests),
        rest_delays_ms: fold.rests.iter().map(|r| r.ms).collect::<BTreeSet<_>>().into_iter().collect(),
        rest_reasons: rest_strings(|r| String::from(r.reason.clone())),
        rest_states: rest_strings(|r| r.state.clone().unwrap_or_else(|| "?".to_string())),
        rest_ms_per_turn: (turns > 0).then(|| round(rest_ms as f64 / turns as f64, 1)),
        turns,
        compactions: u64::from(fold.compactions()),
        reasoning_chars,
        content_chars,
        completion_tokens,
        reasoning_tokens: fold.tokens.reasoning.unwrap_or(0),
        calls_unreported: fold.frames.iter().filter(|f| f.is_none()).count(),
        suspect_turns: suspect_turns(fold),
        tool_calls,
        tool_calls_total: fold.tools.len(),
        tool_calls_failed: fold.tools.iter().filter(|t| !t.ok).count(),
        streams: fold.streams.len(),
        streams_unbilled: billing.unbilled.len(),
        streams_unterminated: billing.unterminated,
        turns_with_stream_abort: fold.gate.aborted_turns.iter().copied().collect(),
        gen_ms_billed: billing.gen_ms_billed,
        gen_ms_all: billing.gen_ms_all,
        unbilled_gen_ms: billing.gen_ms_all.saturating_sub(billing.gen_ms_billed),
        billed_gen_fraction: (billing.gen_ms_all > 0)
            .then(|| round(billing.gen_ms_billed as f64 / billing.gen_ms_all as f64, 2)),
        tok_per_s: rate(completion_tokens, billing.gen_ms_billed),
        decode_tok_per_s: decode.tok_per_s,
        prefill_ms_billed: decode.prefill_ms,
        first_token_ms_median: median_ms(&billing.first_token_ms),
        first_token_ms_max: billing.first_token_ms.iter().copied().max(),
        context_peak_tokens: fold.prompt_tokens_peak,
        reasoning_chars_per_s: rate(reasoning_chars, billing.gen_ms_all),
        gates: Gates {
            stream: StreamGate {
                observations: usize::try_from(fold.gate.observations).unwrap_or(usize::MAX),
                degenerate_turns: fold.gate.degenerate_turns.iter().copied().collect(),
                aborts: usize::try_from(fold.gate.abort_events).unwrap_or(usize::MAX),
                min_tail_ratio: fold.gate.min_tail_ratio,
            },
            checkpoint,
        },
        bounds: flows.bounds.clone(),
        workspace_changes: flows.workspace_changes.clone(),
        gpu_w_busy: host.gpu_w_busy,
        gpu_w_max: host.gpu_w_max,
        cpu_w_busy: host.cpu_w_busy,
        pkg_w_busy: host.pkg_w.map(|v| round(v, 1)),
        gpu_duty_pct: host.duty,
        busy_basis: host.busy_basis,
        host_unmeasured: host_unmeasured(&flows.samples, &host),
        board_temp_c_max_busy: host.board_temp_c_max_busy,
        fan_rpm_max_busy: host.fan_rpm_max_busy,
        samples_busy: host.samples_busy,
        samples_idle: flows.samples.len() - host.samples_busy,
        busy_ms: host.busy_ms,
        pkg_j_busy: host.pkg_w.zip(host.busy_ms).map(|(w, ms)| round(w * ms as f64 / 1000.0, 1)),
        pkg_j_per_1k_tokens: per_1k(host.pkg_w, billing.gen_ms_billed, completion_tokens),
        pkg_j_per_1k_reasoning_chars: per_1k(host.pkg_w, billing.gen_ms_all, reasoning_chars),
        thermal_states_busy: host.thermal_states_busy,
        cpu_speed_limit_min: host.cpu_speed_limit_min,
        throttled_samples: host.throttled_samples,
        mem_pct_busy_max: host.mem_pct_busy_max,
        telemetry_max_gap_ms: host.max_gap_ms,
        // Set by `compute_from_dir` from the run manifest.
        hardware: None,
        this_machine: None,
        compactor_calls_here: None,
        flow_records_in_window: flows.records_for_session,
        flow_scan: flows.scan.clone(),
        checks: RunChecks {
            telemetry_covers_run: host.covers_run,
            policy_consistent: match (&fold.checkpoint_policy, &bounds_policy) {
                (Some(ran), Some(resolved)) => Some(ran == resolved),
                _ => None,
            },
            rest_within_wall: rest_ms <= wall_ms,
            have_telemetry_samples: !flows.samples.is_empty(),
            have_flow_records: flows.records_for_session > 0,
            verdict_matches_ratio,
            all_streams_billed: billing.unbilled.is_empty(),
            frames_match_streams: billing.frames_match,
            streams_terminated: billing.unterminated == 0,
        },
    }
}

/// A first output after the stream's end is clock skew, not a wait (#3352).
fn wait(s: &darkmux_trajectory::Stream) -> Option<u64> {
    s.first_output_after_ms().map(|w| w.min(s.ms()))
}

struct Decode {
    tok_per_s: Option<f64>,
    prefill_ms: Option<u64>,
}

impl Decode {
    fn of(fold: &darkmux_trajectory::TrajectoryFold, billing: &StreamBilling) -> Self {
        let unknown = Self { tok_per_s: None, prefill_ms: None };
        // Per-stream tokens need frames paired with streams.
        if !billing.frames_match {
            return unknown;
        }
        let (mut tokens, mut decode_ms, mut wait_ms) = (0u64, 0u64, 0u64);
        for (i, s) in fold.streams.iter().enumerate() {
            let frame = fold.frames[i].unwrap_or(0);
            if billing.unbilled.contains(&i) || s.end_ms.is_none() {
                continue;
            }
            let Some(w) = wait(s) else {
                // Tokens but no mark: the runtime could not show when output began (#3352).
                if frame > 0 {
                    return unknown;
                }
                continue;
            };
            // Output that arrived in one chunk has no decode time of its own (#3953).
            if s.output_chunks < 2 || s.ms() == w {
                continue;
            }
            tokens += frame;
            decode_ms += s.ms() - w;
            wait_ms += w;
        }
        match rate(tokens, decode_ms) {
            Some(r) => Self { tok_per_s: Some(r), prefill_ms: Some(wait_ms) },
            None => unknown,
        }
    }
}

fn median_ms(ms: &[u64]) -> Option<u64> {
    let mut v = ms.to_vec();
    v.sort_unstable();
    let mid = v.len() / 2;
    match v.len() {
        0 => None,
        n if n % 2 == 1 => Some(v[mid]),
        _ => Some((v[mid - 1] + v[mid]) / 2),
    }
}

fn rate(n: u64, ms: u64) -> Option<f64> {
    (ms > 0 && n > 0).then(|| round(n as f64 / (ms as f64 / 1000.0), 1))
}

fn per_1k(watts: Option<f64>, ms: u64, n: u64) -> Option<f64> {
    let w = watts?;
    (ms > 0 && n > 0).then(|| round(w * (ms as f64 / 1000.0) / (n as f64 / 1000.0), 1))
}

struct StreamBilling {
    unbilled: BTreeSet<usize>,
    frames_match: bool,
    gen_ms_all: u64,
    gen_ms_billed: u64,
    unterminated: usize,
    first_token_ms: Vec<u64>,
}

impl StreamBilling {
    fn of(fold: &darkmux_trajectory::TrajectoryFold) -> Self {
        let streams = &fold.streams;
        // Frame i belongs to stream i only while the counts match; otherwise the gate's abort records decide (#3953).
        let frames_match = fold.frames.len() == streams.len();
        let mut unbilled: BTreeSet<usize> = if frames_match {
            fold.frames.iter().enumerate().filter(|(_, f)| f.is_none()).map(|(i, _)| i).collect()
        } else {
            BTreeSet::new()
        };
        // A guess, made only without an exact pairing: the aborted stream is taken as the longest on its turn. Nothing
        // in the producer guarantees that. Why: #3953.
        for seq in fold.gate.aborted_turns.iter().filter(|_| !frames_match) {
            if let Some((i, _)) = streams.iter().enumerate().filter(|(_, sp)| sp.seq == *seq).max_by_key(|(_, sp)| sp.ms()) {
                unbilled.insert(i);
            }
        }
        let gen_ms_all = streams.iter().map(|s| s.ms()).sum();
        let gen_ms_billed = streams.iter().enumerate().filter(|(i, _)| !unbilled.contains(i)).map(|(_, s)| s.ms()).sum();
        let unterminated = streams.iter().filter(|s| s.end_ms.is_none()).count();
        let first_token_ms = streams
            .iter()
            .enumerate()
            .filter(|(i, s)| !unbilled.contains(i) && s.end_ms.is_some())
            .filter_map(|(_, s)| wait(s))
            .collect();
        Self { unbilled, frames_match, gen_ms_all, gen_ms_billed, unterminated, first_token_ms }
    }
}

/// Against reasoning tokens, not total: large tool-call arguments made healthy turns look implausible (#3953).
fn suspect_turns(fold: &darkmux_trajectory::TrajectoryFold) -> Vec<SuspectTurn> {
    fold.turn_detail
        .iter()
        .filter(|(_, e)| e.reasoning_tokens > 0 && e.reasoning_chars > 0)
        .filter_map(|(seq, e)| {
            let cpt = e.reasoning_chars as f64 / e.reasoning_tokens as f64;
            (cpt < PLAUSIBLE_CHARS_PER_TOKEN.0 || cpt > PLAUSIBLE_CHARS_PER_TOKEN.1)
                .then(|| SuspectTurn { seq: *seq, reasoning_chars_per_token: round(cpt, 1) })
        })
        .collect()
}

fn checkpoint_gate(fold: &darkmux_trajectory::TrajectoryFold, bounds_policy: Option<String>) -> CheckpointGate {
    let mut worst: BTreeMap<u64, f64> = BTreeMap::new();
    let mut concluded: BTreeSet<u64> = BTreeSet::new();
    let mut judged: BTreeSet<u64> = BTreeSet::new();
    for c in &fold.checkpoints {
        // No ratio is no evidence; it must not count as a perfectly unique 1.0.
        if let Some(r) = c.tail_ratio {
            let e = worst.entry(c.seq).or_insert(r);
            *e = e.min(r);
        }
        if c.verdict == darkmux_trajectory::Verdict::Conclude {
            concluded.insert(c.seq);
        }
        if c.judged_degenerate {
            judged.insert(c.seq);
        }
    }
    CheckpointGate {
        observations: fold.checkpoints.len(),
        degenerate_turns: judged.into_iter().collect(),
        concluded_turns: concluded.into_iter().collect(),
        degenerate_turns_by_ratio: worst.iter().filter(|(_, r)| **r < DEGENERATE_TAIL_RATIO).map(|(s, _)| *s).collect(),
        min_tail_ratio: worst.values().copied().reduce(f64::min),
        policy: fold.checkpoint_policy.clone().or(bounds_policy),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BusyBasis {
    GpuUtilization,
    /// (#3331) No sample read GPU utilization, so busy means a model stream was open.
    ModelStreams,
    /// (#3331) Each sample was judged by the rule its own reading allows.
    Mixed,
}

/// (#3331) Empty without samples: `checks.have_telemetry_samples` says that.
fn host_unmeasured(samples: &[Sample], host: &HostFigures) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if samples.is_empty() {
        return out;
    }
    let none_read = |what: &str| format!("no telemetry sample in the run window reported {what}");
    let with_gpu = samples.iter().filter(|s| s.gpu_pct.is_some()).count();
    if with_gpu == 0 {
        out.insert("gpu_duty_pct".to_string(), none_read("GPU utilization"));
    } else if with_gpu < samples.len() {
        out.insert("gpu_duty_pct".to_string(), "some telemetry samples in the run window reported no GPU utilization".to_string());
    }
    let unread = [
        ("gpu_w_busy", host.gpu_w_busy.is_none() && samples.iter().all(|s| s.w_gpu.is_none()), "a GPU power rail"),
        ("gpu_w_max", host.gpu_w_max.is_none(), "a GPU power rail"),
        ("cpu_w_busy", host.cpu_w_busy.is_none() && samples.iter().all(|s| s.w_cpu.is_none()), "a CPU power rail"),
        ("thermal_states_busy", samples.iter().all(|s| s.thermal_state.is_none()), "a thermal pressure state"),
        ("cpu_speed_limit_min", samples.iter().all(|s| s.cpu_speed_limit_pct.is_none()), "a CPU speed limit"),
        ("board_temp_c_max_busy", samples.iter().all(|s| s.board_temp_c_max.is_none()), "board temperatures"),
    ];
    for (field, _, what) in unread.into_iter().filter(|(_, unread, _)| *unread) {
        out.insert(field.to_string(), none_read(what));
    }
    // A reading without package power is not a sample, so these are absent only when no sample was busy (#3331).
    if host.samples_busy == 0 {
        for field in ["pkg_w_busy", "pkg_j_busy", "pkg_j_per_1k_tokens"] {
            out.insert(field.to_string(), "no telemetry sample in the run window was busy".to_string());
        }
    }
    out
}

struct HostFigures {
    busy_basis: Option<BusyBasis>,
    board_temp_c_max_busy: Option<f64>,
    fan_rpm_max_busy: Option<u32>,
    samples_busy: usize,
    pkg_w: Option<f64>,
    gpu_w_busy: Option<f64>,
    gpu_w_max: Option<f64>,
    cpu_w_busy: Option<f64>,
    duty: Option<f64>,
    busy_ms: Option<u64>,
    thermal_states_busy: BTreeMap<String, usize>,
    cpu_speed_limit_min: Option<u64>,
    throttled_samples: usize,
    mem_pct_busy_max: Option<u64>,
    max_gap_ms: Option<u64>,
    covers_run: bool,
}

impl HostFigures {
    fn of(flows: &FlowFacts, run_from: u64, run_to: u64, wall_ms: u64) -> Self {
        let busy: Vec<&Sample> = flows.samples.iter().filter(|s| s.busy()).collect();
        let cover = telemetry_coverage(&flows.samples, run_from, run_to);
        // Weighted by time: the sampler runs at about 5 s busy and 51 s idle, so a count overweights busy time (#3953).
        let duty = (cover.weight_all > 0).then(|| round(100.0 * cover.weight_busy as f64 / cover.weight_all as f64, 1));
        // Extrapolated to the whole run, so reported only when the samples cover it (#2859).
        let busy_ms = duty.filter(|_| cover.covers_run).map(|d| (wall_ms as f64 * d / 100.0).round() as u64);
        let mut thermal_states_busy: BTreeMap<String, usize> = BTreeMap::new();
        for st in busy.iter().filter_map(|s| s.thermal_state.as_ref()) {
            *thermal_states_busy.entry(st.clone()).or_insert(0) += 1;
        }
        let with_gpu = flows.samples.iter().filter(|s| s.gpu_pct.is_some()).count();
        let busy_basis = match (with_gpu, flows.samples.len()) {
            (_, 0) => None,
            (g, n) if g == n => Some(BusyBasis::GpuUtilization),
            (0, _) => Some(BusyBasis::ModelStreams),
            _ => Some(BusyBasis::Mixed),
        };
        Self {
            busy_basis,
            board_temp_c_max_busy: busy.iter().filter_map(|s| s.board_temp_c_max).reduce(f64::max),
            fan_rpm_max_busy: busy.iter().filter_map(|s| s.fan_rpm).max(),
            samples_busy: busy.len(),
            pkg_w: mean(busy.iter().map(|s| s.w_total)),
            gpu_w_busy: mean(busy.iter().filter_map(|s| s.w_gpu)).map(|v| round(v, 1)),
            gpu_w_max: flows.samples.iter().filter_map(|s| s.w_gpu).reduce(f64::max).map(|v| round(v, 1)),
            cpu_w_busy: mean(busy.iter().filter_map(|s| s.w_cpu)).map(|v| round(v, 1)),
            // (#3331) A duty from stream bookends is not a GPU figure; `busy_ms` still carries it.
            duty: duty.filter(|_| busy_basis == Some(BusyBasis::GpuUtilization)),
            busy_ms,
            thermal_states_busy,
            cpu_speed_limit_min: busy.iter().filter_map(|s| s.cpu_speed_limit_pct).min(),
            throttled_samples: busy.iter().filter(|s| s.cpu_speed_limit_pct.is_some_and(|p| p < 100)).count(),
            mem_pct_busy_max: busy.iter().map(|s| s.mem_pct).max(),
            max_gap_ms: cover.max_gap_ms,
            covers_run: cover.covers_run,
        }
    }
}

#[cfg(test)]
#[path = "stats_tests.rs"]
mod tests;
