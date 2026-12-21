//! The `FlowRecord` shape and its enums, the time helpers and machine-id provenance.
//! Read records back through [`crate::reader`], never by deserializing `FlowRecord`: #3035.

use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FLOW_SCHEMA_VERSION: &str = "2.10.0";
// Version history: each bump's issue and CHANGELOG.md. The full per-version log is
// `git show 61e9072f1:crates/darkmux-flow/src/schema.rs`, lines 22-2332 (cut in #3883).


#[derive(Debug, Clone, Copy, Deserialize, Serialize, ValueEnum)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
    /// Lenient-on-read catch-all: an unknown spelling reads as `Unknown` instead of failing the
    /// whole record, and nothing writes it: #1611. The audit chain hashes raw bytes: #1769.
    #[serde(other)]
    #[value(skip)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ValueEnum)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Work,
    Machinery,
    Audit,
    Review,
    /// Telemetry as a first-class flow-event family: per-dispatch
    /// instrument samples (context-fill, detector firings, compaction, lms
    /// load/unload, container CPU), emitted into the one stream, always-on.
    /// Replaces the retired instruments.jsonl sidecar.
    Telemetry,
    /// See [`Level::Unknown`] — same lenient-on-read contract.
    #[serde(other)]
    #[value(skip)]
    Unknown,
}

/// Who acted: the party that wrote the record. Not where the model ran (a
/// hosted endpoint's execution is still darkmux's record), so it names no
/// topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, ValueEnum)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// The operator, at the CLI.
    Operator,
    /// The frontier orchestrator, through the CLI.
    Frontier,
    /// darkmux's own code: every record a dispatch, the scheduler, a sampler
    /// or the hook sink writes.
    Darkmux,
    /// See [`Level::Unknown`] — same lenient-on-read contract.
    #[serde(other)]
    #[value(skip)]
    Unknown,
}

/// The component that wrote a record: one spelling each, `snake_case`. The
/// set is closed; a spelling this build does not know reads as
/// [`FlowSource::Unknown`] (see [`Level::Unknown`]) and is never written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum FlowSource {
    /// A dispatch's own work records (`dispatch.*`, and the run bookends).
    CrewDispatch,
    /// The mission scheduler's step records.
    Scheduler,
    PhaseLifecycle,
    MissionLifecycle,
    PhaseReview,
    MissionDebrief,
    /// The daemon's machine sampler (`machine.*`).
    HostSampler,
    PresenceReconciler,
    /// The ACP panel's command gate.
    CmdGateAudit,
    /// The hook sink's own delivery records.
    Hook,
    /// The machine-scoped host probe.
    Host,
    Detector,
    Runtime,
    Tokens,
    Context,
    Compaction,
    Lms,
    Thermal,
    Battery,
    Budget,
    /// A utility job's usage record.
    Utility,
    /// Written by the operator at the CLI (`flow note|catch|record --source`).
    Orchestrator,
    Adjudication,
    Manual,
    Frontier,
    /// See [`Level::Unknown`] — same lenient-on-read contract.
    #[serde(other)]
    Unknown,
}

/// The [`FlowSource`]s an operator may name at the CLI (`flow note|catch|
/// tier-decision|record --source`). Every other source is written by darkmux
/// itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OperatorSource {
    Orchestrator,
    Adjudication,
    Manual,
    Frontier,
}

impl From<OperatorSource> for FlowSource {
    fn from(s: OperatorSource) -> Self {
        match s {
            OperatorSource::Orchestrator => FlowSource::Orchestrator,
            OperatorSource::Adjudication => FlowSource::Adjudication,
            OperatorSource::Manual => FlowSource::Manual,
            OperatorSource::Frontier => FlowSource::Frontier,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, ValueEnum)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "kebab-case")]
pub enum Stage {
    Scope,
    Dispatch,
    Review,
    /// Delivery of records outward: the hook sink's own `hook.*` records
    /// (delivery, dry run, dropped, busy). No work-lifecycle record carries
    /// it.
    Ship,
    /// Post-mission review stage (Mission · Crew · Debrief · Lessons). The
    /// mission debrief ceremony distills the
    /// mission's cautions + corrections into durable lessons; records of that
    /// review carry this stage. Serialized as `"debrief"`. Renamed from the
    /// unemitted `Retrospect` placeholder in FLOW_SCHEMA 1.14.0.
    Debrief,
    /// Tier-decision record: the frontier orchestrator's reasoning
    /// for routing this piece of work to local vs. holding in frontier.
    /// Emitted via `darkmux flow tier-decision`. Category typically
    /// `audit`; the `reasoning` field carries the operator-visible
    /// rationale. Serialized as `"tier-decision"`.
    TierDecision,
    /// See [`Level::Unknown`] — same lenient-on-read contract.
    #[serde(other)]
    #[value(skip)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct FlowRecord {
    pub ts: String,
    pub level: Level,
    pub category: Category,
    pub tier: Tier,
    pub stage: Stage,
    pub action: crate::FlowAction,
    pub handle: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub phase_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub session_id: Option<String>,
    /// The role execution this record is about: set on every record whose
    /// action is execution-grain (`FlowAction::grain`), never on any other.
    /// A session names the run; this names which execution inside it (a
    /// task session holds one per `dispatch.map` item). Schema 2.0 addition.
    /// A pre-4.0 record carries none, and the reader gives it none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(type = "string", optional))]
    pub execution_id: Option<darkmux_types::execution_id::ExecutionId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub source: Option<FlowSource>,
    /// LMStudio model id that handled this work, when known. Set on
    /// dispatch records (`tier=local, stage=dispatch`) so the viewer
    /// can render which model ran the work without cross-referencing
    /// the model-status pill's timestamp. Resolved at dispatch entry
    /// from the active profile (`crew::select::select_model`). None for
    /// non-dispatch records (lifecycle transitions, phase review
    /// verdicts) and for dispatches where the model can't be resolved.
    /// Schema 1.2 addition (#106).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub model: Option<String>,
    /// Operator-facing reasoning for this record. Used primarily by
    /// tier-decision records (#136) where the frontier orchestrator
    /// explains WHY work was routed to local vs. held in frontier. The
    /// audit substrate's "why" layer. Schema 1.3 addition.
    ///
    /// Non-tier-decision records typically leave this `None`. When set
    /// on any record, it's free-form prose intended for human review
    /// (debrief, compliance audit, post-mortem).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub reasoning: Option<String>,
    /// Parent mission id. Optional because some flow records aren't
    /// scoped to a mission (operator-initiated dispatches without an
    /// active mission, machinery events). Schema 1.3 addition (#136).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub mission_id: Option<String>,
    /// Machine that emitted this record. Auto-populated at write time
    /// from `DARKMUX_MACHINE_ID` env (operator-named — e.g. `"studio"`,
    /// `"mini-1"`) or hostname (default). Older records (pre-1.4.0) lack
    /// the field; viewer treats absence as `unknown`. Schema 1.4 addition
    /// (#167; substrate for fleet UI).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub machine_id: Option<String>,
    /// Stable hardware identity of the machine that emitted this record
    /// (`IOPlatformUUID` on macOS, the machine-id on Linux; #640, #3275) —
    /// the canonical machine identity, distinct from the mutable `machine_id`
    /// label above. Auto-populated at write time from
    /// `darkmux_hardware::machine_uid()`. `None` where the platform has none, or on records
    /// written before 1.11.0; the viewer treats absence as *unknown identity*
    /// and groups such records under one "unknown" machine — never falling
    /// back to the (unprovable) name. Schema 1.11 addition.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub machine_uid: Option<String>,
    /// BLAKE3 hash of the previous record in this audit file's chain.
    /// `None` on records written through LocalFileSink (the casual sink);
    /// AuditFileSink (the detection-substrate sibling) populates this
    /// with the prior LINE's hash so tampering with any single record is
    /// detectable via a linear walk. The first record in a file points to
    /// the hash of the schema-header line. Schema 1.5 addition (#163).
    /// This is the ONE hash-chain field that still lives inside the JSON
    /// body under the byte-hash format (#1769) — it's covered by the
    /// content hash the same way every other field is.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub prev_hash: Option<String>,
    /// Legacy field (pre-2.6.0): under the OLD struct-hash audit format
    /// this carried THIS record's own content hash, embedded inside the
    /// JSON body. #1769's byte-hash format moved that hash OUTSIDE the
    /// JSON — it's now a `<hash-hex><SP>` prefix on the line itself (see
    /// `crates/darkmux-flow/src/integrity.rs`'s module doc), so current
    /// AuditFileSink writes never populate this field; it stays `None` on
    /// every newly-written record and exists only so a pre-2.6.0 line
    /// (which DID embed `hash` here) still deserializes. Schema 1.5
    /// addition (#163).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub hash: Option<String>,
    /// The event-specific fields, typed per action (see [`crate::payload`]).
    /// A record carries the payload of its own action: build it with
    /// [`FlowRecord::for_session_with`] / [`FlowRecord::for_execution_with`],
    /// which take the action from the payload. A payload read from an archive
    /// is settled into its action's type by [`crate::reader`]; a
    /// `FlowRecord` deserialized directly holds [`Payload::Unread`] until
    /// [`FlowRecord::settled`] runs.
    ///
    /// Older records (pre-1.6) lack the field, and an action with no payload
    /// never carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub payload: Option<crate::payload::Payload>,
}

impl FlowRecord {
    /// The only place a session is put on a record: #3895.
    pub fn for_session(
        session: &darkmux_types::session_id::SessionId,
        level: Level,
        category: Category,
        stage: Stage,
        action: crate::FlowAction,
        handle: impl Into<String>,
    ) -> Self {
        FlowRecord {
            ts: crate::ts_utc_now(),
            level,
            category,
            tier: Tier::Darkmux,
            stage,
            action,
            handle: handle.into(),
            phase_id: None,
            session_id: Some(session.wire()),
            execution_id: None,
            source: None,
            model: None,
            reasoning: None,
            mission_id: session.mission_id().map(str::to_string),
            machine_id: None,
            machine_uid: None,
            prev_hash: None,
            hash: None,
            payload: None,
        }
    }

    pub fn for_session_with(
        session: &darkmux_types::session_id::SessionId,
        level: Level,
        category: Category,
        stage: Stage,
        payload: crate::payload::Payload,
        handle: impl Into<String>,
    ) -> Self {
        let action = payload.action();
        FlowRecord { payload: Some(payload), ..FlowRecord::for_session(session, level, category, stage, action, handle) }
            .naming_operator_stop()
    }

    pub fn payload_json(&self) -> serde_json::Value {
        self.payload.as_ref().map(|p| serde_json::to_value(p).unwrap_or_default()).unwrap_or_default()
    }

    pub fn settled(mut self) -> Self {
        if let Some(crate::payload::Payload::Unread(u)) = self.payload.take() {
            self.payload = Some(crate::payload::Payload::settle(&self.action, u.into_raw()));
        }
        self
    }
}

impl FlowRecord {
    /// The only place an execution id is put on a record that has a session: #3895.
    pub fn for_execution(
        session: &darkmux_types::session_id::SessionId,
        execution: &darkmux_types::execution_id::ExecutionId,
        level: Level,
        category: Category,
        stage: Stage,
        action: crate::FlowAction,
        handle: impl Into<String>,
    ) -> Self {
        FlowRecord {
            execution_id: Some(execution.clone()),
            ..FlowRecord::for_session(session, level, category, stage, action, handle)
        }
    }

    pub fn for_execution_with(
        session: &darkmux_types::session_id::SessionId,
        execution: &darkmux_types::execution_id::ExecutionId,
        level: Level,
        category: Category,
        stage: Stage,
        payload: crate::payload::Payload,
        handle: impl Into<String>,
    ) -> Self {
        let action = payload.action();
        FlowRecord { payload: Some(payload), ..FlowRecord::for_execution(session, execution, level, category, stage, action, handle) }
            .naming_operator_stop()
    }

    /// Why every session and execution terminal names the operator's stop (never the run's
    /// own bound), and a terminal built before the stop names it again when written: #3158.
    pub fn naming_operator_stop(mut self) -> Self {
        let stop = match self.payload.as_mut() {
            Some(crate::payload::Payload::DispatchError(p)) => &mut p.stop_reason,
            Some(crate::payload::Payload::RunError(p)) => &mut p.stop_reason,
            _ => return self,
        };
        if stop.is_none() {
            *stop = darkmux_types::interrupt::stop_reason().map(str::to_string);
        }
        self
    }
}

/// Precedence lives in `darkmux_types::config_access`: #661, #2359.
pub fn flows_dir() -> PathBuf {
    darkmux_types::config_access::flows_dir()
}

pub fn day_utc_now() -> String {
    day_utc_at(current_epoch_secs())
}

pub fn day_utc_at(secs: i64) -> String {
    let (y, m, d) = epoch_to_yyyymmdd(secs);
    format!("{:04}-{:02}-{:02}", y, m, d)
}

pub fn ts_utc_now() -> String {
    ts_utc_at(current_epoch_secs())
}

pub fn ts_utc_at(secs: i64) -> String {
    let (y, mo, d) = epoch_to_yyyymmdd(secs);
    let (h, mi, s) = epoch_to_hhmmss(secs);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, mo, d, h, mi, s)
}

/// Howard Hinnant's civil-date algorithm (public domain).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y / 400 } else { (y - 399) / 400 };
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn has_ts_punctuation(b: &[u8]) -> bool {
    b.len() == 20 && [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':'), (19, b'Z')].iter().all(|&(i, c)| b[i] == c)
}

pub fn parse_ts_utc(ts: &str) -> Option<i64> {
    if !has_ts_punctuation(ts.as_bytes()) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| -> Option<i64> { ts.get(range)?.parse().ok() };
    let (y, mo, d) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (h, mi, s) = (field(11..13)?, field(14..16)?, field(17..19)?);
    let in_range = (1..=12).contains(&mo) && (1..=31).contains(&d) && h <= 23 && mi <= 59 && s <= 60;
    in_range.then(|| days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

pub(crate) fn current_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Howard Hinnant's civil-date algorithm (public domain).
pub(crate) fn epoch_to_yyyymmdd(epochs: i64) -> (i32, u8, u8) {
    let days = epochs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z / 146_097 } else { (z - 146_096) / 146_097 };
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i32 + era as i32 * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp as i32 + 3 } else { mp as i32 - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u8, d as u8)
}

pub(crate) fn epoch_to_hhmmss(epochs: i64) -> (u8, u8, u8) {
    let secs_of_day = epochs.rem_euclid(86_400);
    let h = (secs_of_day / 3600) as u8;
    let mi = ((secs_of_day % 3600) / 60) as u8;
    let s = (secs_of_day % 60) as u8;
    (h, mi, s)
}

/// Why the env tier is re-read per call and `hostname(1)` is cached once: #167, #3895.
pub fn resolve_machine_id() -> Option<String> {
    resolve_machine_id_with_source().map(|(id, _)| id)
}

/// Operator-facing: `darkmux doctor` prints which tier won: #2924.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineIdSource {
    Env,
    Config,
    Hostname,
}

pub fn resolve_machine_id_with_source() -> Option<(String, MachineIdSource)> {
    // `config_access` reads the env live per call; tests and shells rely on it: #661.
    use darkmux_types::config_access::{machine_id_with_source, Source};
    match machine_id_with_source() {
        (Some(id), Source::Env) => return Some((id, MachineIdSource::Env)),
        (Some(id), _) => return Some((id, MachineIdSource::Config)),
        (None, _) => {}
    }
    static HOSTNAME: OnceLock<Option<String>> = OnceLock::new();
    HOSTNAME
        .get_or_init(|| {
            std::process::Command::new("hostname").output().ok().and_then(|out| {
                if !out.status.success() {
                    return None;
                }
                let h = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if h.is_empty() { None } else { Some(h) }
            })
        })
        .clone()
        .map(|h| (h, MachineIdSource::Hostname))
}


#[cfg(test)]
mod for_session_tests {
    use super::*;
    use darkmux_types::session_id::{RunId, SessionId};

    #[test]
    fn a_record_carries_its_sessions_run_and_nothing_else() {
        let rec = |s: &SessionId| FlowRecord::for_session(s, Level::Info, Category::Work, Stage::Dispatch, crate::FlowAction::StepStart, "h");
        let m = rec(&SessionId::task(RunId::mission("m-1").unwrap(), "t1"));
        assert_eq!((m.session_id.as_deref(), m.mission_id.as_deref()), (Some("m-1.task.t1"), Some("m-1")));
        let lab = rec(&SessionId::adhoc(RunId::lab("l-1").unwrap(), "coder", "n"));
        assert_eq!((lab.session_id.as_deref(), lab.mission_id), (Some("l-1.lab.adhoc.coder.n"), None));
    }
}

#[cfg(test)]
mod ts_parse_tests {
    use super::*;

    #[test]
    fn parse_ts_utc_inverts_ts_utc_at_and_rejects_other_shapes() {
        assert_eq!(parse_ts_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_ts_utc("2000-01-01T00:00:00Z"), Some(946_684_800));
        for secs in [0_i64, 951_782_400, 1_700_000_000, 4_102_444_799] {
            assert_eq!(parse_ts_utc(&ts_utc_at(secs)), Some(secs));
        }
        for bad in ["", "not-a-timestamp", "2026-07-24T12:34:56", "2026-13-01T00:00:00Z", "2026-07-24 12:34:56Z"] {
            assert_eq!(parse_ts_utc(bad), None, "{bad:?}");
        }
    }
}

#[cfg(test)]
mod forward_compat_tests {
    use super::*;

    /// Why: #1611. Struct round-trip lossiness is no longer an audit concern: #1769.
    #[test]
    fn a_record_from_a_newer_peer_parses_instead_of_failing_the_whole_record() {
        let wire = r#"{
            "ts": "2026-08-03T12:00:00Z",
            "level": "catastrophe",
            "category": "quantum",
            "tier": "orbital",
            "stage": "teleport",
            "action": "dispatch.start",
            "handle": "seat-1",
            "session_id": "task-t1",
            "model": "gpt-4o"
        }"#;
        let rec: FlowRecord =
            serde_json::from_str(wire).expect("an unknown enum variant must not fail the record");

        assert!(matches!(rec.level, Level::Unknown));
        assert!(matches!(rec.category, Category::Unknown));
        assert!(matches!(rec.tier, Tier::Unknown));
        assert!(matches!(rec.stage, Stage::Unknown));
        assert_eq!(rec.action, crate::FlowAction::DispatchStart);
        assert_eq!(rec.session_id.as_deref(), Some("task-t1"));
        assert_eq!(rec.model.as_deref(), Some("gpt-4o"));
    }

    #[test]
    fn known_variants_still_round_trip_exactly() {
        let wire = r#"{
            "ts": "2026-08-03T12:00:00Z",
            "level": "info",
            "category": "telemetry",
            "tier": "darkmux",
            "stage": "dispatch",
            "action": "telemetry.tokens",
            "handle": "seat-1"
        }"#;
        let rec: FlowRecord = serde_json::from_str(wire).unwrap();
        assert!(matches!(rec.level, Level::Info));
        assert!(matches!(rec.category, Category::Telemetry));
        assert!(matches!(rec.tier, Tier::Darkmux));
        assert!(matches!(rec.stage, Stage::Dispatch));
        let out = serde_json::to_value(&rec).unwrap();
        assert_eq!(out["category"], "telemetry");
        assert_eq!(out["stage"], "dispatch");
    }

    /// Pins the struct-level lossiness; the audit chain hashes raw bytes and never
    /// round-trips a record through `FlowRecord`: #1769.
    #[test]
    fn unknown_variants_are_lossy_on_write_at_the_struct_level() {
        let wire = r#"{
            "ts": "2026-08-03T12:00:00Z",
            "level": "catastrophe",
            "category": "audit",
            "tier": "local",
            "stage": "dispatch",
            "action": "dispatch.start",
            "handle": "seat-1"
        }"#;
        let rec: FlowRecord = serde_json::from_str(wire).unwrap();
        let out = serde_json::to_value(&rec).unwrap();

        assert_eq!(
            out["level"], "unknown",
            "the writer's spelling is GONE on re-serialize through this struct — true, and no \
             longer load-bearing for the audit chain (#1769)"
        );
        assert_ne!(out["level"], "catastrophe");
    }

    /// Pins that `FlowRecord` has no `deny_unknown_fields`: #1758.
    #[test]
    fn a_pre_1_19_record_carrying_the_removed_orchestrator_key_still_parses() {
        let old = r#"{
            "ts": "2026-08-01T00:00:00Z",
            "level": "info",
            "category": "dispatch",
            "tier": "local",
            "stage": "run",
            "action": "dispatch.start",
            "handle": "h1",
            "orchestrator": "claude-code",
            "machine_id": "studio"
        }"#;
        let rec: FlowRecord = serde_json::from_str(old)
            .expect("a record with the removed `orchestrator` key must still deserialize");
        assert_eq!(rec.handle, "h1");
        assert_eq!(rec.machine_id.as_deref(), Some("studio"));
    }
}

#[cfg(test)]
mod operator_stop_tests {
    use super::*;
    use crate::payload::{DispatchEndPayload, Payload, RunPayload};
    use darkmux_types::execution_id::ExecutionId;
    use darkmux_types::interrupt;
    use darkmux_types::session_id::{RunId, SessionId};

    fn record(payload: Payload) -> FlowRecord {
        let session = SessionId::adhoc(RunId::lab("l-1").unwrap(), "coder", "n");
        FlowRecord::for_execution_with(&session, &ExecutionId::mint(), Level::Error, Category::Work, Stage::Dispatch, payload, "coder")
    }

    fn stop_of(r: &FlowRecord) -> Option<String> {
        match &r.payload {
            Some(Payload::DispatchError(p) | Payload::DispatchComplete(p)) => p.stop_reason.clone(),
            _ => None,
        }
    }

    /// Why: #3158.
    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    fn an_execution_error_built_after_an_operator_stop_names_the_stop() {
        // It raises the process-wide interrupt flag: #3100.
        darkmux_types::run_in_own_process!();
        interrupt::reset_for_test();
        let before = record(Payload::DispatchError(DispatchEndPayload::aborted(None)));
        interrupt::simulate_sigterm_for_test();
        let after = record(Payload::DispatchError(DispatchEndPayload::aborted(None)));
        let complete = record(Payload::DispatchComplete(DispatchEndPayload::new(1)));
        let own = record(Payload::DispatchError(DispatchEndPayload {
            stop_reason: Some("phase abandoned".to_string()),
            ..DispatchEndPayload::aborted(None)
        }));
        interrupt::reset_for_test();
        assert_eq!(stop_of(&before), None, "nothing stopped the process yet");
        assert_eq!(stop_of(&after).as_deref(), Some("SIGTERM"));
        assert_eq!(stop_of(&complete), None, "a clean end is never a stop");
        assert_eq!(stop_of(&own).as_deref(), Some("phase abandoned"), "a producer's own reason wins");
    }

    fn run_record(payload: Payload) -> FlowRecord {
        let session = SessionId::run(RunId::mission("m-1").unwrap());
        FlowRecord::for_session_with(&session, Level::Error, Category::Work, Stage::Dispatch, payload, "pepper")
    }

    fn run_stop_of(r: &FlowRecord) -> Option<String> {
        match &r.payload {
            Some(Payload::RunError(p) | Payload::RunComplete(p)) => p.stop_reason.clone(),
            _ => None,
        }
    }

    /// Why: #3158.
    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    fn a_run_error_built_after_an_operator_stop_names_the_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        interrupt::reset_for_test();
        let before = run_record(Payload::RunError(RunPayload::failed("boom")));
        interrupt::simulate_sigterm_for_test();
        let after = run_record(Payload::RunError(RunPayload::failed("interrupted by an operator signal")));
        let complete = run_record(Payload::RunComplete(RunPayload::ended(true)));
        interrupt::reset_for_test();
        assert_eq!(run_stop_of(&before), None, "nothing stopped the process yet");
        assert_eq!(run_stop_of(&after).as_deref(), Some("SIGTERM"));
        assert_eq!(run_stop_of(&complete), None, "a clean end is never a stop");
    }

    /// Why: #3158.
    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    fn a_terminal_built_after_the_runs_own_bound_names_no_stop() {
        // It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        interrupt::reset_for_test();
        interrupt::mark_bound_exceeded();
        let execution = record(Payload::DispatchError(DispatchEndPayload::aborted(None)));
        let run = run_record(Payload::RunError(RunPayload::failed("bound")));
        interrupt::reset_for_test();
        assert_eq!(stop_of(&execution), None);
        assert_eq!(run_stop_of(&run), None);
    }
}
