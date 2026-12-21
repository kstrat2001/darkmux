//! (#2110 governor, #2109 breaker, #2774 ladder) Host-side thermal pacing: rest the dispatch through the pace file, and at
//! `critical` write a crawl `STOP` file; never kill the container. Each soft tier runs only on a proper band (`thermal_bands`).

use crate::host_probe::ThermalSample;
use crate::thermal_bands::{SoftReading, ThermalBands};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

// (#2774) No raw severity rank here: soft tiers read [`ThermalBands`], and the breaker's numeric thresholds are
// handled at their degenerate ends by `pause_episode_exhausted`, doctor, and the boundary sweep below.

/// Re-exported so `thermal_governor::pace_file_path` keeps resolving and the conformance test still checks the runtime's literal.
pub use crate::pace_file::path as pace_file_path;


fn write_pace_file(host_out: &Path, pause: bool, reason: &'static str, state: &str) {
    crate::pace_file::write(host_out, pause, reason, state)
}

fn write_pace_file_with_delay(host_out: &Path, reason: &'static str, state: &str, turn_delay_ms: u64) {
    crate::pace_file::write_with_turn_delay(host_out, false, reason, state, Some(turn_delay_ms))
}

/// (#2109) The crawl launcher's default `<darkmux root>/crawl/<manifest>/STOP`, duplicated so this module never depends on the crawl's.
/// Known gap: a `root:` override is not derivable from `record_context`; fires only with both `workspace` and `unit`.
pub fn stop_file_path_from_record_context(
    record_context: Option<&darkmux_flow::payload::RecordContext>,
) -> Option<PathBuf> {
    Some(crawl_root_from_record_context(record_context)?.join("STOP"))
}

/// (#2774 F5) The mission-scoped ladder state a new dispatch's governor seeds from; same `root:` gap as the STOP path.
pub fn ladder_state_file_path_from_record_context(
    record_context: Option<&darkmux_flow::payload::RecordContext>,
) -> Option<PathBuf> {
    Some(crawl_root_from_record_context(record_context)?.join("thermal-ladder.json"))
}

fn crawl_root_from_record_context(record_context: Option<&darkmux_flow::payload::RecordContext>) -> Option<PathBuf> {
    let ctx = record_context?;
    ctx.unit.as_ref()?;
    let manifest_name = ctx.workspace.as_deref()?;
    if !valid_crawl_manifest_name(manifest_name) {
        return None;
    }
    let root = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root;
    Some(root.join("crawl").join(manifest_name))
}

/// (#2157) A reject, not a sanitize: one path component that cannot carry an absolute path or `..` into the join.
/// Kept apart from `WorkspaceSpec`'s validator; a struct-literal spec named `.github` is still refused here (#2455).
fn valid_crawl_manifest_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// (#2110/#2109 finding 5) `Some(reason)` only for a crawl-shaped dispatch whose STOP path could not be derived;
/// the `root:` override gap is undetectable here.
pub fn stop_file_unresolved_reason(record_context: Option<&darkmux_flow::payload::RecordContext>) -> Option<&'static str> {
    let ctx = record_context?;
    ctx.unit.as_ref()?;
    match ctx.workspace.as_deref() {
        Some(name) if valid_crawl_manifest_name(name) => None,
        Some(name) if name.trim().is_empty() => Some("record_context.workspace is present but empty"),
        // (#2157) A rejected traversal is a distinct reason from an empty value.
        Some(_) => Some(
            "record_context.workspace is not a valid manifest name (must be a single path \
             segment: alphanumeric, `.`, `_`, `-` only — no `/`, no `..`)",
        ),
        None => Some("record_context.workspace is missing"),
    }
}

/// (#2456) Same warning, different remedies, so the record names which.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopUnresolvedCause {
    PathUnderivable,
    WriteRefused,
}

impl StopUnresolvedCause {
    /// Stable: a downstream reader keys on it (`thermal.stop_unresolved` in `darkmux-flow`'s schema history).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PathUnderivable => "path_underivable",
            Self::WriteRefused => "write_refused",
        }
    }
}

/// (#2456) Pure so it is testable: the sampler runs on its own thread no unit test reaches.
pub fn stop_unresolved_cause<'a>(
    stop_path: Option<&Path>,
    derivation_reason: Option<&'a str>,
    write_error: Option<&'a str>,
) -> Option<(StopUnresolvedCause, &'a str)> {
    match stop_path {
        None => derivation_reason.map(|r| (StopUnresolvedCause::PathUnderivable, r)),
        Some(_) => write_error.map(|e| (StopUnresolvedCause::WriteRefused, e)),
    }
}

/// (#2456) Refuses a symlink at the final path, since a later trip legitimately re-stamps an existing STOP file.
/// Never panics or blocks; a refusal is returned for a `thermal.stop_unresolved` warning. `reason` matches the pace file (#2774).
fn write_stop_file(stop_file: &Path, owner: Option<&str>, reason: &str) -> Result<(), String> {
    crate::exclusive_fs::write_file_refusing_symlinks_0600(
        stop_file,
        stop_file_body(owner, reason).as_bytes(),
    )
}

/// (#2454) The owner scopes a breaker-written STOP file to its run, since nothing ever removes the file; an
/// unattributed one is honored by everyone. See [`stop_hold_for_mission`].
fn stop_file_body(owner: Option<&str>, reason: &str) -> String {
    match owner.map(str::trim).filter(|m| !m.is_empty()) {
        // One greppable line, not JSON, so `cat` answers what it is and who left it.
        Some(mission) => format!("{reason} mission={mission}\n"),
        None => format!("{reason}\n"),
    }
}

pub const STOP_FILE_REASON: &str = "thermal-critical";

/// (#2774) A count-based escalation, not a hardware-critical one: the STOP file must not say `thermal-critical`.
pub const STOP_FILE_REASON_EPISODE_LIMIT: &str = "thermal-episode-limit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopHold {
    ThisMission,
    /// A human's `touch` or a pre-#2454 breaker: honored by every mission; only a human removes it.
    Unattributed,
}

/// (#2774 C2) The reader keeps the writer's reason, so a tier-4 hold is never described as a breaker trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopFileHold {
    pub scope: StopHold,
    /// `None` for a bare `touch`, or a token this reader will not render (see [`stop_file_reason`]).
    pub reason: Option<String>,
}

impl StopFileHold {
    /// The one place a reason word becomes operator-facing prose. Why: #2774.
    pub fn what_happened(&self) -> String {
        match self.reason.as_deref() {
            Some(STOP_FILE_REASON) => "the thermal breaker tripped (#2109)".to_string(),
            Some(STOP_FILE_REASON_EPISODE_LIMIT) => {
                "the thermal ladder's episode-count hold escalated (#2774 tier 4)".to_string()
            }
            Some(other) => format!("a thermal stop was recorded with reason `{other}`"),
            None => "a stop was recorded with no reason".to_string(),
        }
    }
}

/// (#2454) A file naming another mission is a previous run's event and does not hold this one; an unreadable file
/// reads as absent, so a truncated write cannot brick the workspace.
pub fn stop_hold_for_mission(stop_file: &Path, mission_id: &str) -> Option<StopFileHold> {
    let body = std::fs::read_to_string(stop_file).ok()?;
    let scope = match stop_file_owner(&body) {
        None => StopHold::Unattributed,
        Some(owner) if owner == mission_id.trim() => StopHold::ThisMission,
        Some(_) => return None,
    };
    Some(StopFileHold { scope, reason: stop_file_reason(&body).map(str::to_string) })
}

/// (#2774 C2) Bounded and charset-restricted: a long token off disk could forge a terminal line, so it reads as `None`.
fn stop_file_reason(body: &str) -> Option<&str> {
    body.split_whitespace()
        .find(|tok| !tok.starts_with("mission="))
        .filter(|tok| {
            tok.len() <= 32 && tok.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

fn stop_file_owner(body: &str) -> Option<&str> {
    body.split_whitespace()
        .find_map(|tok| tok.strip_prefix("mission="))
        .map(str::trim)
        .filter(|m| !m.is_empty())
}

/// The heartbeat re-stamp is not an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThermalEvent {
    Paused { state: String },
    Resumed { state: String },
    Breaker { state: String },
    /// (#2774 tier 2) `delay_ms` is the current, possibly ratcheted, duty delay.
    DutyCycleEntered { state: String, delay_ms: u64 },
    DutyCycleExited { state: String },
    /// (#2774 tier 4) `episode` is the 1-based count that triggered this.
    OperatorHold { state: String, episode: u32 },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThermalLadderSummary {
    pub serious_episodes: u32,
    pub current_duty_delay_ms: u64,
}

/// (#2774 F5) Keyed on the manifest name like the STOP file, so the owner is compared before seeding (#2454).
/// The reader is lenient; `schema_version` exists for a future breaking change.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedLadderState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema_version: Option<u32>,
    #[serde(default)]
    owner: Option<String>,
    #[serde(default)]
    serious_episodes: u32,
    #[serde(default)]
    current_duty_delay_ms: u64,
}

/// Bump only on a breaking change; an additive optional field needs none. Why: #2774.
const LADDER_STATE_SCHEMA_VERSION: u32 = 1;

/// (#2774 C12) Refuses a symlink at the final component, matching the STOP file beside it (#2456).
fn read_ladder_state_refusing_symlinks(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

#[derive(Debug, Clone)]
pub struct ThermalGovernorConfig {
    pub enabled: bool,
    pub pause_at: String,
    pub resume_at: String,
    pub resume_hold_ms: u64,
    pub max_pause_ms: u64,
    pub min_cpu_speed_limit_pct: u64,
    /// Does not apply to the `critical` state check. Why: #2110.
    pub speed_limit_hold_samples: u32,
    /// (#2774 tier 2) Never mutated; the governor tracks the live, ratcheted value separately.
    pub duty_delay_ms: u64,
    /// `.max(1)` at the call site: a `0` would zero the delay on first escalation.
    pub ratchet_factor: u32,
    /// `0` means unbounded.
    pub episode_threshold: u32,
    pub tier4_enabled: bool,
}

impl ThermalGovernorConfig {
    /// (#2947) Fallible: an unrecognized `pause_at`/`resume_at` is an error, never passed through for the bands to disarm on.
    pub fn from_env() -> Result<Self, darkmux_types::config_enum::BadEnumValue> {
        Ok(Self {
            enabled: darkmux_types::config_access::thermal_enabled(),
            pause_at: darkmux_types::config_access::thermal_pause_at()?.as_str().to_string(),
            resume_at: darkmux_types::config_access::thermal_resume_at()?.as_str().to_string(),
            resume_hold_ms: darkmux_types::config_access::thermal_resume_hold_ms(),
            max_pause_ms: darkmux_types::config_access::thermal_max_pause_ms(),
            min_cpu_speed_limit_pct: darkmux_types::config_access::thermal_min_cpu_speed_limit_pct(),
            speed_limit_hold_samples: darkmux_types::config_access::thermal_speed_limit_hold_samples(),
            duty_delay_ms: darkmux_types::config_access::thermal_duty_delay_ms(),
            ratchet_factor: darkmux_types::config_access::thermal_ratchet_factor(),
            episode_threshold: darkmux_types::config_access::thermal_episode_threshold(),
            tier4_enabled: darkmux_types::config_access::thermal_tier4_enabled(),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    DutyCycle,
    Paused,
    /// (#2774 tier 4) Terminal like `Broken`, with its own reason so a reader can tell a count from a hardware event.
    OperatorHold,
    /// Terminal for decisions only: it keeps re-stamping the pace file, and resume is the operator's `--resume-from`.
    Broken,
}

pub struct ThermalGovernor {
    config: ThermalGovernorConfig,
    state: State,
    pause_episode_ms: u64,
    resume_hold_accum_ms: u64,
    /// Set only from a `Some` sample, so `state` stays meaningful on a tick whose reading is `None`.
    last_known_state: String,
    /// (#2774 tier 2) ms held in the opposite band from the current `Idle`/`DutyCycle` state.
    duty_hold_accum_ms: u64,
    /// (#2774 tier 3) One-way for this governor's life: never reset by a return to nominal.
    current_duty_delay_ms: u64,
    /// Once per transition into a pause, never per sample at `serious`.
    serious_episodes: u32,
    /// Reset on every write, so the next periodic re-stamp is due a full interval later.
    ms_since_stamp: u64,
    /// A `None` reading resets the streak too: a missing reading is not evidence of throttling. Why: #2110.
    speed_limit_low_streak: u32,
    /// (#2110 N1) Wall-clock backstop to `ms_since_stamp`: `Instant` catches a blocking tick, `SystemTime` a sleep/wake jump.
    last_stamp_instant: Instant,
    last_stamp_wall: SystemTime,
    /// (#2454) Stamped into the STOP file, so a later mission can tell its own breaker from a previous run's.
    stop_owner: Option<String>,
    /// (#2456) Polled by the caller after a `Breaker` event, so a refused STOP write is never silent.
    last_stop_write_error: Option<String>,
    /// (#2774 F5) `None` keeps the ladder state scoped to this governor alone.
    ladder_state_file: Option<PathBuf>,
    /// (#2774) Resolved once at construction; a tier whose band could not be built is `None` and does not run.
    bands: ThermalBands,
    /// (#2774 C12) A repeating persist failure is reported once per governor.
    ladder_persist_error_reported: bool,
    /// Set only during [`Self::on_sample_beside`]; while set, this governor's releases write nothing. Why: #3638.
    others_pausing: bool,
}

impl ThermalGovernor {
    pub fn new(config: ThermalGovernorConfig) -> Self {
        let current_duty_delay_ms = config.duty_delay_ms;
        // (#2774) Decided once from the config, so no per-sample predicate can disagree with the arming decision.
        let bands = ThermalBands::resolve(&config.pause_at, &config.resume_at);
        Self {
            config,
            state: State::Idle,
            pause_episode_ms: 0,
            resume_hold_accum_ms: 0,
            last_known_state: String::new(),
            duty_hold_accum_ms: 0,
            current_duty_delay_ms,
            serious_episodes: 0,
            ms_since_stamp: 0,
            speed_limit_low_streak: 0,
            last_stamp_instant: Instant::now(),
            last_stamp_wall: SystemTime::now(),
            stop_owner: None,
            last_stop_write_error: None,
            ladder_state_file: None,
            bands,
            ladder_persist_error_reported: false,
            others_pausing: false,
        }
    }

    /// (#2774) A summary: arming is per tier, in [`crate::thermal_bands::ThermalBands`]. A degenerate band disarms its tier
    /// rather than being patched; the breaker stays armed.
    pub fn soft_tiers_armed(&self) -> bool {
        self.bands.any_armed()
    }

    /// (#2774) The one source both the dispatch-start warning and `darkmux doctor` render.
    pub fn disarm_notes(&self) -> &[crate::thermal_bands::DisarmNote] {
        self.bands.disarm_notes()
    }

    /// (#2774 round 9) A floor above 100 or `speed_limit_hold_samples = 0` changes what the breaker does, so each is
    /// disclosed; `ratchet_factor = 0` only holds the delay steady, so only doctor names it.
    pub fn dispatch_start_warnings(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if !self.config.enabled {
            return out;
        }
        let floor_always_trips = self.config.min_cpu_speed_limit_pct > 100;
        let breaker_clause = if floor_always_trips {
            "The breaker is unaffected and still runs — and on this config it trips on EVERY \
             dispatch, cold machine included."
        } else {
            "The breaker (`critical`, and the sustained cpu_speed_limit floor) still runs."
        };
        for note in self.disarm_notes() {
            out.push(format!(
                "darkmux: ⚠ thermal ladder — {} DISARMED for this dispatch: {} {breaker_clause} \
                 Fix with: {}",
                note.tiers, note.why, note.remedy,
            ));
        }
        if self.config.speed_limit_hold_samples == 0 {
            out.push(
                "darkmux: ⚠ thermal breaker — runtime.thermal.speed_limit_hold_samples is 0, \
                 which is coerced to 1: the breaker trips on the FIRST sample below the CPU \
                 floor, not never. There is no way to disable this signal with a 0 — disable \
                 the thermal governor overall (runtime.thermal.enabled) if that is the intent. \
                 Fix with: darkmux config set runtime.thermal.speed_limit_hold_samples 1"
                    .to_string(),
            );
        }
        if floor_always_trips {
            out.push(format!(
                "darkmux: ⚠ thermal breaker — min_cpu_speed_limit_pct={} is above the 100% \
                 ceiling of the reading it is compared against (`cpu_speed_limit_pct`, where 100 \
                 means no cap recorded), so EVERY dispatch trips the breaker after its first {} \
                 sample(s) and drops a `thermal-critical` STOP file — on a cold machine as \
                 readily as a hot one. Fix with: darkmux config set \
                 runtime.thermal.min_cpu_speed_limit_pct 50",
                self.config.min_cpu_speed_limit_pct,
                // The same `.max(1)` the breaker's streak test applies.
                self.config.speed_limit_hold_samples.max(1),
            ));
        }
        out
    }

    /// (#2774 F5) Seeds the ladder from a prior dispatch of the same mission; a missing, malformed or foreign-owned file
    /// starts fresh. Call after [`Self::owned_by`]: the owner check reads `self.stop_owner`.
    #[must_use]
    pub fn seeded_from_mission(mut self, ladder_state_file: Option<&Path>) -> Self {
        let Some(path) = ladder_state_file else { return self };
        if let Some(raw) = read_ladder_state_refusing_symlinks(path) {
            if let Ok(prior) = serde_json::from_str::<PersistedLadderState>(&raw) {
                // `None == None` is not a match: see [`PersistedLadderState`].
                let mine_owns_it = match (&self.stop_owner, &prior.owner) {
                    (Some(mine), Some(theirs)) => mine == theirs,
                    _ => false,
                };
                if mine_owns_it {
                    self.serious_episodes = prior.serious_episodes;
                    // Never below the configured base: a smaller prior value is a hand edit, and `0` would disable tier 2.
                    self.current_duty_delay_ms =
                        prior.current_duty_delay_ms.max(self.config.duty_delay_ms);
                }
            }
        }
        self.ladder_state_file = Some(path.to_path_buf());
        self
    }

    /// (#2774 F5, C6) Read-modify-max, not overwrite: both fields are monotonic, so a concurrent unit can lose an increment
    /// at worst, never go backwards. Atomic, best-effort, and refuses a symlink at the final path.
    fn persist_ladder_state(&mut self) {
        let Some(path) = self.ladder_state_file.clone() else { return };
        // Only against this mission's own state, or a stale foreign file would escalate this mission.
        let prior = read_ladder_state_refusing_symlinks(&path)
            .and_then(|raw| serde_json::from_str::<PersistedLadderState>(&raw).ok())
            .filter(|prior| match (&self.stop_owner, &prior.owner) {
                (Some(mine), Some(theirs)) => mine == theirs,
                _ => false,
            });
        let (prior_episodes, prior_delay) = prior
            .map(|p| (p.serious_episodes, p.current_duty_delay_ms))
            .unwrap_or((0, 0));
        let snapshot = PersistedLadderState {
            schema_version: Some(LADDER_STATE_SCHEMA_VERSION),
            owner: self.stop_owner.clone(),
            serious_episodes: self.serious_episodes.max(prior_episodes),
            current_duty_delay_ms: self.current_duty_delay_ms.max(prior_delay),
        };
        let Ok(json) = serde_json::to_string(&snapshot) else { return };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = crate::exclusive_fs::write_file_refusing_symlinks_0600(&path, json.as_bytes())
        {
            // (#2774 C12) Reported once: a directory at this path silently turns carry-forward off for the whole mission.
            if !self.ladder_persist_error_reported {
                self.ladder_persist_error_reported = true;
                eprintln!(
                    "darkmux: ⚠ could not write the thermal ladder state at {} ({e}) — the \
                     `serious` episode count and the duty-cycle ratchet will not carry \
                     forward to this mission's later units",
                    path.display()
                );
            }
        }
    }

    /// (#2774) Recorded in the run artifact beside `above_nominal_ms`; only grows for this governor's life.
    pub fn current_duty_delay_ms(&self) -> u64 {
        self.current_duty_delay_ms
    }

    pub fn serious_episodes(&self) -> u32 {
        self.serious_episodes
    }

    pub fn ladder_summary(&self) -> ThermalLadderSummary {
        ThermalLadderSummary {
            serious_episodes: self.serious_episodes,
            current_duty_delay_ms: self.current_duty_delay_ms,
        }
    }

    /// (#2774 C11) Test-only: one character from `is_pausing` on a safety predicate, so reinstating the F1 inversion is a
    /// compile error. Not what the battery governor gates on.
    #[cfg(test)]
    pub fn is_pacing(&self) -> bool {
        self.state != State::Idle
    }

    /// (#2774 F1) An actual pause; excludes `DutyCycle`, which writes `pause: false`. The battery governor gates its stand-down
    /// on this, and this governor's releases yield to the others' live pauses (`pace_file`). Why: #3638.
    pub fn is_pausing(&self) -> bool {
        matches!(self.state, State::Paused | State::OperatorHold | State::Broken)
    }

    /// (#2902) The duty-cycle instruction in force, written back by another writer that lets go of the file.
    pub fn duty_cycle(&self) -> Option<(u64, String)> {
        (self.state == State::DutyCycle).then(|| (self.current_duty_delay_ms, self.last_known_state.clone()))
    }

    pub fn last_stop_write_error(&self) -> Option<&str> {
        self.last_stop_write_error.as_deref()
    }

    /// (#2454) Builder form: most tests have no mission and want the unattributed default.
    #[must_use]
    pub fn owned_by(mut self, mission_id: Option<&str>) -> Self {
        self.stop_owner = mission_id.map(str::trim).filter(|m| !m.is_empty()).map(str::to_string);
        self
    }

    /// (#2110 N1) The larger of the `Instant` and `SystemTime` ages; a clock going backward reads as 0.
    fn real_age_past_interval(&self) -> bool {
        let interval = self.restamp_interval_ms();
        let by_instant = Instant::now().duration_since(self.last_stamp_instant).as_millis() as u64;
        let by_wall = SystemTime::now()
            .duration_since(self.last_stamp_wall)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        by_instant.max(by_wall) >= interval
    }

    /// Keeps the tick counter and the two real-clock anchors from drifting apart.
    fn mark_stamped(&mut self) {
        self.ms_since_stamp = 0;
        self.last_stamp_instant = Instant::now();
        self.last_stamp_wall = SystemTime::now();
    }

    /// A quarter of the staleness ceiling, not raw `max_pause_ms`: `0` there is an unbounded episode (#2774 MF2).
    /// `.max(1)` guards a zero interval.
    fn restamp_interval_ms(&self) -> u64 {
        let ceiling = match self.config.max_pause_ms {
            0 => darkmux_types::config_access::THERMAL_MAX_PAUSE_MS_DEFAULT,
            n => n,
        };
        (ceiling / 4).max(1)
    }

    /// (#2774) Reads tier 3's recovery band; `PauseBands` makes it disjoint from the entry band by construction.
    fn is_recovery_reading(&self, reading: SoftReading) -> bool {
        self.bands.pause().is_some_and(|p| p.recovery().contains(reading))
    }

    /// (#2774 MF2) `0` means unbounded: never hand off to the breaker. A method because two arms test it.
    fn pause_episode_exhausted(&self) -> bool {
        self.config.max_pause_ms != 0 && self.pause_episode_ms >= self.config.max_pause_ms
    }

    /// Decides exactly as [`Self::on_sample`]; only the releases are not written over another writer's live pause. Why: #3638.
    pub fn on_sample_beside(
        &mut self,
        thermal: Option<&ThermalSample>,
        elapsed_ms: u64,
        host_out: &Path,
        stop_file: Option<&Path>,
        others_pausing: bool,
    ) -> Option<ThermalEvent> {
        self.others_pausing = others_pausing;
        let event = self.on_sample(thermal, elapsed_ms, host_out, stop_file);
        self.others_pausing = false;
        event
    }

    /// `stop_file` is `None` for a non-crawl dispatch. At most one event fires per tick; a heartbeat re-stamp is not one.
    pub fn on_sample(
        &mut self,
        thermal: Option<&ThermalSample>,
        elapsed_ms: u64,
        host_out: &Path,
        stop_file: Option<&Path>,
    ) -> Option<ThermalEvent> {
        if !self.config.enabled {
            return None;
        }

        if self.state == State::Broken || self.state == State::OperatorHold {
            // (#2114) Terminal for decisions but keeps re-stamping, or the runtime's expiry rule resumes a still-hot unit.
            self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
            if self.ms_since_stamp >= self.restamp_interval_ms() || self.real_age_past_interval() {
                self.mark_stamped();
                write_pace_file(host_out, true, self.terminal_reason(), &self.last_known_state);
            }
            return None;
        }

        // (#2110 finding 3) A missing reading is time passed with no new information: keep the heartbeat, reset any hold.
        let thermal = match thermal {
            Some(t) => {
                self.last_known_state = t.state.clone();
                t
            }
            None => {
                self.speed_limit_low_streak = 0;
                match self.state {
                    State::Paused => {
                        self.pause_episode_ms = self.pause_episode_ms.saturating_add(elapsed_ms);
                        self.resume_hold_accum_ms = 0;
                        self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
                        if self.pause_episode_exhausted() {
                            self.state = State::Broken;
                            self.mark_stamped();
                            write_pace_file(host_out, true, "thermal-critical", &self.last_known_state);
                            if let Some(stop) = stop_file {
                                self.last_stop_write_error =
                                    write_stop_file(stop, self.stop_owner.as_deref(), STOP_FILE_REASON).err();
                            }
                            return Some(ThermalEvent::Breaker {
                                state: self.last_known_state.clone(),
                            });
                        }
                        if self.ms_since_stamp >= self.restamp_interval_ms() || self.real_age_past_interval()
                        {
                            self.mark_stamped();
                            write_pace_file(host_out, true, "thermal", &self.last_known_state);
                        }
                    }
                    State::DutyCycle => {
                        self.duty_hold_accum_ms = 0;
                        self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
                        if self.ms_since_stamp >= self.restamp_interval_ms() || self.real_age_past_interval()
                        {
                            self.mark_stamped();
                            self.write_duty_cycle(host_out, &self.last_known_state);
                        }
                    }
                    State::Idle => {
                        self.duty_hold_accum_ms = 0;
                    }
                    State::OperatorHold | State::Broken => unreachable!("handled above"),
                }
                return None;
            }
        };

        // (#2774) `None` is the breaker class: `critical`, or a name this build does not know (ranked worse, never mild).
        let reading = SoftReading::of(&thermal.state);
        // (#2110 finding 7) N consecutive low samples, since one is DVFS noise; `critical` still trips at once.
        if thermal.cpu_speed_limit_pct < self.config.min_cpu_speed_limit_pct {
            self.speed_limit_low_streak = self.speed_limit_low_streak.saturating_add(1);
        } else {
            self.speed_limit_low_streak = 0;
        }
        let is_breaker_condition = reading.is_none()
            || self.speed_limit_low_streak >= self.config.speed_limit_hold_samples.max(1);

        if is_breaker_condition {
            self.state = State::Broken;
            self.mark_stamped();
            write_pace_file(host_out, true, "thermal-critical", &thermal.state);
            if let Some(stop) = stop_file {
                self.last_stop_write_error = write_stop_file(stop, self.stop_owner.as_deref(), STOP_FILE_REASON).err();
            }
            return Some(ThermalEvent::Breaker { state: thermal.state.clone() });
        }

        // (#2774) Only a fast path: the breaker already ran, and each tier below reads its own band.
        if !self.bands.any_armed() {
            return None;
        }
        let reading = reading.expect("breaker-class readings returned above");

        match self.state {
            State::Idle | State::DutyCycle => {
                if self.bands.pause().is_some_and(|p| p.entry().contains(reading)) {
                    return self.enter_paused(&thermal.state, host_out, stop_file);
                }
                // (#2774 tier 2) Entering needs a sustained hold in the band and leaving one outside it; `duty()` is `None` when the
                // exit would be unreachable, and the exit stays available.
                let was_duty_cycle = self.state == State::DutyCycle;
                let in_duty_band = self.bands.duty().is_some_and(|d| d.contains(reading));
                if was_duty_cycle {
                    self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
                }
                let progressing_toward_transition = if was_duty_cycle { !in_duty_band } else { in_duty_band };
                if progressing_toward_transition {
                    self.duty_hold_accum_ms = self.duty_hold_accum_ms.saturating_add(elapsed_ms);
                } else {
                    // A non-progress sample restarts the clock, or a flapping state would cross the hold on accumulated ticks.
                    self.duty_hold_accum_ms = 0;
                }

                if !was_duty_cycle && in_duty_band && self.duty_hold_accum_ms >= self.config.resume_hold_ms
                {
                    self.state = State::DutyCycle;
                    self.duty_hold_accum_ms = 0;
                    self.mark_stamped();
                    self.write_duty_cycle(host_out, &thermal.state);
                    return Some(ThermalEvent::DutyCycleEntered {
                        state: thermal.state.clone(),
                        delay_ms: self.current_duty_delay_ms,
                    });
                }
                if was_duty_cycle && !in_duty_band && self.duty_hold_accum_ms >= self.config.resume_hold_ms
                {
                    self.state = State::Idle;
                    self.duty_hold_accum_ms = 0;
                    self.mark_stamped();
                    self.write_resume(host_out, &thermal.state);
                    return Some(ThermalEvent::DutyCycleExited { state: thermal.state.clone() });
                }
                if was_duty_cycle
                    && (self.ms_since_stamp >= self.restamp_interval_ms() || self.real_age_past_interval())
                {
                    self.mark_stamped();
                    self.write_duty_cycle(host_out, &thermal.state);
                }
                None
            }
            State::Paused => {
                self.pause_episode_ms = self.pause_episode_ms.saturating_add(elapsed_ms);
                self.ms_since_stamp = self.ms_since_stamp.saturating_add(elapsed_ms);
                let recovering = self.is_recovery_reading(reading);
                if recovering {
                    self.resume_hold_accum_ms = self.resume_hold_accum_ms.saturating_add(elapsed_ms);
                } else {
                    // A continuous hold only: a state that ticks back up restarts the clock.
                    self.resume_hold_accum_ms = 0;
                }
                // (#2774 MF1) Gated on the predicate, not just the accumulator: at `resume_hold_ms = 0` the accumulator alone is a
                // tautology, so `0` means "resume on the first recovery reading".
                if recovering && self.resume_hold_accum_ms >= self.config.resume_hold_ms {
                    // (#2774 tier 3) One-way: nothing in this function ever lowers `current_duty_delay_ms`.
                    self.current_duty_delay_ms = self
                        .current_duty_delay_ms
                        .saturating_mul(u64::from(self.config.ratchet_factor.max(1)));
                    // (#2774 F5) Persisted at once, so a later unit never seeds from a pre-ratchet value.
                    self.persist_ladder_state();
                    self.pause_episode_ms = 0;
                    self.resume_hold_accum_ms = 0;
                    self.mark_stamped();
                    // The same band the `Idle`/`DutyCycle` branch tests, so where it lands cannot disagree with when it leaves.
                    if self.bands.duty().is_some_and(|d| d.contains(reading)) {
                        self.state = State::DutyCycle;
                        self.write_duty_cycle(host_out, &thermal.state);
                    } else {
                        self.state = State::Idle;
                        self.write_resume(host_out, &thermal.state);
                    }
                    return Some(ThermalEvent::Resumed { state: thermal.state.clone() });
                }
                if self.pause_episode_exhausted() {
                    self.state = State::Broken;
                    self.mark_stamped();
                    write_pace_file(host_out, true, "thermal-critical", &thermal.state);
                    if let Some(stop) = stop_file {
                        self.last_stop_write_error = write_stop_file(stop, self.stop_owner.as_deref(), STOP_FILE_REASON).err();
                    }
                    return Some(ThermalEvent::Breaker { state: thermal.state.clone() });
                }
                if self.ms_since_stamp >= self.restamp_interval_ms() || self.real_age_past_interval() {
                    self.mark_stamped();
                    write_pace_file(host_out, true, "thermal", &thermal.state);
                }
                None
            }
            State::OperatorHold | State::Broken => unreachable!("returned early above"),
        }
    }

    /// (#2774) Counts the episode once per transition, never per sample, and picks tier 3 or the tier-4 hold.
    fn enter_paused(&mut self, state: &str, host_out: &Path, stop_file: Option<&Path>) -> Option<ThermalEvent> {
        self.serious_episodes = self.serious_episodes.saturating_add(1);
        // (#2774 F5) Persisted at once: the next unit may seed before this dispatch's next heartbeat.
        self.persist_ladder_state();
        self.pause_episode_ms = 0;
        self.resume_hold_accum_ms = 0;
        self.duty_hold_accum_ms = 0;
        if self.config.tier4_enabled
            && self.config.episode_threshold != 0
            && self.serious_episodes >= self.config.episode_threshold
        {
            self.state = State::OperatorHold;
            self.mark_stamped();
            write_pace_file(host_out, true, STOP_FILE_REASON_EPISODE_LIMIT, state);
            if let Some(stop) = stop_file {
                // (#2774 C8) The pace file's reason, not the breaker's `thermal-critical`.
                self.last_stop_write_error =
                    write_stop_file(stop, self.stop_owner.as_deref(), STOP_FILE_REASON_EPISODE_LIMIT)
                        .err();
            }
            return Some(ThermalEvent::OperatorHold {
                state: state.to_string(),
                episode: self.serious_episodes,
            });
        }
        self.state = State::Paused;
        self.mark_stamped();
        write_pace_file(host_out, true, "thermal", state);
        Some(ThermalEvent::Paused { state: state.to_string() })
    }

    /// Writes nothing while another writer holds a live pause; the writer that lets go last restores it. Why: #3638.
    fn write_duty_cycle(&self, host_out: &Path, state: &str) {
        if !self.others_pausing {
            write_pace_file_with_delay(host_out, "thermal-duty-cycle", state, self.current_duty_delay_ms);
        }
    }

    fn write_resume(&self, host_out: &Path, state: &str) {
        if !self.others_pausing {
            write_pace_file(host_out, false, "thermal", state);
        }
    }

    /// `Broken` and `OperatorHold` share the re-stamp but not the reason.
    fn terminal_reason(&self) -> &'static str {
        match self.state {
            State::OperatorHold => STOP_FILE_REASON_EPISODE_LIMIT,
            _ => STOP_FILE_REASON,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_probe::thermal::THERMAL_STATES;

    fn sample(state: &str, cpu_speed_limit_pct: u64) -> ThermalSample {
        ThermalSample { state: state.to_string(), cpu_speed_limit_pct }
    }

    fn cfg() -> ThermalGovernorConfig {
        ThermalGovernorConfig {
            enabled: true,
            pause_at: "serious".to_string(),
            resume_at: "fair".to_string(),
            resume_hold_ms: 60_000,
            max_pause_ms: 900_000,
            min_cpu_speed_limit_pct: 50,
            speed_limit_hold_samples: 3,
            duty_delay_ms: 15_000,
            ratchet_factor: 2,
            episode_threshold: 2,
            tier4_enabled: true,
        }
    }

    fn cfg_tier4_disabled() -> ThermalGovernorConfig {
        ThermalGovernorConfig { tier4_enabled: false, ..cfg() }
    }

    fn read_pace(host_out: &Path) -> serde_json::Value {
        let raw = std::fs::read_to_string(pace_file_path(host_out)).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    // (#2774) `dispatch_internal.rs` prints these lines verbatim, so the content asserted here is what the operator reads.

    #[test]
    fn an_ordinary_config_earns_no_dispatch_start_warnings() {
        let gov = ThermalGovernor::new(cfg());
        assert!(
            gov.dispatch_start_warnings().is_empty(),
            "{:?}",
            gov.dispatch_start_warnings()
        );
    }

    #[test]
    fn a_disabled_governor_earns_no_dispatch_start_warnings() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            enabled: false,
            pause_at: "fair".to_string(),
            resume_at: "fair".to_string(),
            min_cpu_speed_limit_pct: 150,
            ..cfg()
        });
        assert!(gov.dispatch_start_warnings().is_empty(), "{:?}", gov.dispatch_start_warnings());
    }

    #[test]
    fn a_cpu_floor_above_100_is_disclosed_at_dispatch_start_even_with_the_bands_armed() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            min_cpu_speed_limit_pct: 150,
            speed_limit_hold_samples: 3,
            ..cfg()
        });
        assert!(gov.disarm_notes().is_empty(), "this test needs ARMED bands");

        let lines = gov.dispatch_start_warnings();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("min_cpu_speed_limit_pct=150"), "{}", lines[0]);
        assert!(
            lines[0].contains("EVERY dispatch") && lines[0].contains("cold machine"),
            "the operator must be told a cold machine trips it: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("after its first 3 sample(s)"),
            "…and after how many samples, at the value the breaker actually uses: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("darkmux config set runtime.thermal.min_cpu_speed_limit_pct"),
            "…and how to fix it: {}",
            lines[0]
        );
    }

    #[test]
    fn a_disarmed_band_no_longer_calls_a_trip_on_every_dispatch_breaker_ordinary() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            pause_at: "fair".to_string(),
            resume_at: "fair".to_string(),
            min_cpu_speed_limit_pct: 150,
            ..cfg()
        });
        assert!(!gov.disarm_notes().is_empty(), "this test needs a DISARMED band");

        let lines = gov.dispatch_start_warnings();
        let joined = lines.join("\n");
        assert!(joined.contains("DISARMED"), "{joined}");
        assert!(
            !joined.contains("(`critical`, and the sustained cpu_speed_limit floor) still runs."),
            "the reassuring sentence must not survive a floor that trips on every dispatch: \
             {joined}"
        );
        assert!(
            joined.contains("EVERY dispatch") && joined.contains("min_cpu_speed_limit_pct=150"),
            "{joined}"
        );
    }

    #[test]
    fn a_disarmed_band_with_an_ordinary_floor_still_says_the_breaker_runs() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            pause_at: "fair".to_string(),
            resume_at: "fair".to_string(),
            ..cfg()
        });
        let lines = gov.dispatch_start_warnings();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("(`critical`, and the sustained cpu_speed_limit floor) still runs."),
            "{}",
            lines[0]
        );
        assert!(!lines[0].contains("EVERY dispatch"), "{}", lines[0]);
    }

    #[test]
    fn a_zero_hold_samples_is_disclosed_at_dispatch_start_not_only_by_doctor() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            speed_limit_hold_samples: 0,
            ..cfg()
        });
        assert!(gov.disarm_notes().is_empty(), "this test needs ARMED bands");

        let lines = gov.dispatch_start_warnings();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].contains("speed_limit_hold_samples is 0")
                && lines[0].contains("coerced to 1"),
            "{}",
            lines[0]
        );
        assert!(
            lines[0].contains("FIRST sample"),
            "the operator must be told what the coercion DOES, not just that it happened: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("darkmux config set runtime.thermal.speed_limit_hold_samples"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn a_zero_ratchet_factor_stays_a_doctor_only_disclosure() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig { ratchet_factor: 0, ..cfg() });
        assert!(
            gov.dispatch_start_warnings().is_empty(),
            "{:?}",
            gov.dispatch_start_warnings()
        );
    }

    #[test]
    fn a_floor_of_exactly_100_is_not_disclosed_as_degenerate() {
        let gov = ThermalGovernor::new(ThermalGovernorConfig {
            min_cpu_speed_limit_pct: 100,
            ..cfg()
        });
        assert!(gov.dispatch_start_warnings().is_empty(), "{:?}", gov.dispatch_start_warnings());
    }

    #[test]
    fn nominal_never_pauses() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        let ev = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
        assert_eq!(ev, None);
        assert!(!pace_file_path(dir.path()).exists(), "no pace file until a pause fires");
    }

    #[test]
    fn serious_pauses_and_writes_pace_file_with_written_at_ms() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(ev, Some(ThermalEvent::Paused { state: "serious".to_string() }));
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true));
        assert_eq!(pace["reason"], serde_json::json!("thermal"));
        assert_eq!(pace["state"], serde_json::json!("serious"));
        assert!(pace["written_at_ms"].as_u64().unwrap() > 0, "written_at_ms must be stamped");
        assert!(pace.get("expires").is_none(), "expires must never be written (#2114 cf1b1993)");
    }

    #[test]
    fn full_hysteresis_sequence_nominal_serious_fair_hold_nominal() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());

        assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);

        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );

        // 29 ticks * 2000 ms = 58000 ms, under the 60000 ms hold.
        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None), None);
        }
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true), "hold not yet complete");

        assert_eq!(
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Resumed { state: "fair".to_string() })
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));

        assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
    }

    #[test]
    fn a_tick_back_above_resume_at_resets_the_hold_no_flapping() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);

        for _ in 0..29 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None), None);

        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None), None);
        }
        assert_eq!(
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Resumed { state: "fair".to_string() }),
            "resume only after a FRESH continuous 60s hold"
        );
    }


    #[test]
    fn the_breaker_stamps_its_mission_and_only_that_mission_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("crawl-root").join("STOP");
        let mut gov = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-1"));

        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));
        assert!(stop.exists());

        assert_eq!(
            stop_hold_for_mission(&stop, "crawl-m-1"),
            Some(StopFileHold {
                scope: StopHold::ThisMission,
                reason: Some(STOP_FILE_REASON.to_string()),
            }),
            "the run whose breaker tripped must be stopped"
        );
        assert_eq!(
            stop_hold_for_mission(&stop, "crawl-m-2"),
            None,
            "a LATER mission must not inherit an older run's thermal stop — nothing deletes this \
             file, so inheriting it bricks the workspace forever"
        );
    }

    #[test]
    fn an_unowned_breaker_writes_a_stop_every_mission_honors() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("crawl-root").join("STOP");
        let mut gov = ThermalGovernor::new(cfg());

        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(std::fs::read_to_string(&stop).unwrap(), "thermal-critical\n");
        assert_eq!(
            stop_hold_for_mission(&stop, "anything"),
            Some(StopFileHold {
                scope: StopHold::Unattributed,
                reason: Some(STOP_FILE_REASON.to_string()),
            })
        );
    }

    #[test]
    fn an_absent_or_unreadable_stop_file_is_not_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(stop_hold_for_mission(&dir.path().join("nope"), "m"), None);
        let as_dir = dir.path().join("STOP");
        std::fs::create_dir_all(&as_dir).unwrap();
        assert_eq!(stop_hold_for_mission(&as_dir, "m"), None);
    }

    #[test]
    fn a_blank_owner_is_the_unattributed_shape_not_a_mission_named_empty() {
        assert_eq!(stop_file_body(Some("   "), STOP_FILE_REASON), "thermal-critical\n");
        assert_eq!(stop_file_owner("thermal-critical mission=\n"), None);
        assert_eq!(stop_file_owner("thermal-critical mission=m-9\n"), Some("m-9"));
    }


    #[test]
    fn the_two_stop_unresolved_situations_are_distinguishable_in_the_record() {
        let path = PathBuf::from("/tmp/does-not-matter/STOP");

        assert_eq!(
            stop_unresolved_cause(None, Some("workspace missing"), None),
            Some((StopUnresolvedCause::PathUnderivable, "workspace missing"))
        );

        assert_eq!(
            stop_unresolved_cause(Some(&path), None, Some("refusing to write ... symlink")),
            Some((StopUnresolvedCause::WriteRefused, "refusing to write ... symlink"))
        );

        assert_eq!(StopUnresolvedCause::PathUnderivable.as_str(), "path_underivable");
        assert_eq!(StopUnresolvedCause::WriteRefused.as_str(), "write_refused");
        assert_ne!(
            StopUnresolvedCause::PathUnderivable.as_str(),
            StopUnresolvedCause::WriteRefused.as_str()
        );
    }

    #[test]
    fn a_successful_or_non_crawl_stop_write_warns_about_nothing() {
        let path = PathBuf::from("/tmp/does-not-matter/STOP");
        assert_eq!(stop_unresolved_cause(Some(&path), None, None), None);
        assert_eq!(stop_unresolved_cause(None, None, None), None);
        assert_eq!(stop_unresolved_cause(Some(&path), Some("stale"), None), None);
        assert_eq!(stop_unresolved_cause(None, None, Some("stale")), None);
    }

    #[test]
    fn breaker_does_not_follow_a_symlinked_stop_parent() {
        let dir = tempfile::tempdir().unwrap();
        let real_target = dir.path().join("attacker-owned-dir");
        std::fs::create_dir_all(&real_target).unwrap();
        let crawl_dir = dir.path().join("crawl-root");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &crawl_dir).unwrap();
        let stop = crawl_dir.join("STOP");

        let mut gov = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-1"));
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));

        assert!(
            !real_target.join("STOP").exists(),
            "must refuse the symlinked parent, never write through it onto the real target"
        );
        let err = gov
            .last_stop_write_error()
            .expect("a symlinked parent must be a LOUD refusal, not a silent no-op");
        assert!(err.contains("symlink"), "unexpected error: {err}");
    }

    #[test]
    fn breaker_does_not_follow_a_symlinked_stop_file_itself() {
        let dir = tempfile::tempdir().unwrap();
        let crawl_dir = dir.path().join("crawl-root");
        std::fs::create_dir_all(&crawl_dir).unwrap();
        let attacker_file = dir.path().join("attacker-owned-file");
        std::fs::write(&attacker_file, b"pre-existing\n").unwrap();
        let stop = crawl_dir.join("STOP");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&attacker_file, &stop).unwrap();

        let mut gov = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-1"));
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));

        assert_eq!(
            std::fs::read_to_string(&attacker_file).unwrap(),
            "pre-existing\n",
            "must never write through a symlink planted at the STOP path itself"
        );
        let err = gov
            .last_stop_write_error()
            .expect("a symlinked STOP path must be a LOUD refusal, not a silent replace");
        assert!(err.contains("symlink"), "unexpected error: {err}");
    }

    #[test]
    fn a_refused_stop_write_is_surfaced_not_swallowed() {
        let dir = tempfile::tempdir().unwrap();
        let real_target = dir.path().join("attacker-owned-dir");
        std::fs::create_dir_all(&real_target).unwrap();
        let crawl_dir = dir.path().join("crawl-root");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &crawl_dir).unwrap();
        let stop = crawl_dir.join("STOP");

        let mut gov = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-1"));
        assert_eq!(gov.last_stop_write_error(), None, "nothing attempted yet");
        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        let err = gov.last_stop_write_error().expect("a refused write must be surfaced, not silent");
        assert!(err.contains("symlink"), "unexpected error: {err}");
    }

    #[test]
    fn ordinary_stop_write_still_works_and_a_later_mission_can_overwrite_it() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("crawl-root").join("STOP");

        let mut gov_a = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-1"));
        gov_a.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(gov_a.last_stop_write_error(), None);
        assert_eq!(
            stop_hold_for_mission(&stop, "crawl-m-1"),
            Some(StopFileHold {
                scope: StopHold::ThisMission,
                reason: Some(STOP_FILE_REASON.to_string()),
            })
        );

        let mut gov_b = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-2"));
        gov_b.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(gov_b.last_stop_write_error(), None);
        assert_eq!(
            stop_hold_for_mission(&stop, "crawl-m-2"),
            Some(StopFileHold {
                scope: StopHold::ThisMission,
                reason: Some(STOP_FILE_REASON.to_string()),
            }),
            "a later mission's own trip must be able to re-stamp the file"
        );
        assert_eq!(
            stop_hold_for_mission(&stop, "crawl-m-1"),
            None,
            "the old owner must no longer be held by the re-stamped file"
        );
    }

    #[test]
    fn serious_held_past_max_pause_trips_the_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("crawl-root").join("STOP");
        let mut cfg = cfg();
        cfg.max_pause_ms = 10_000;
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop));
        // 4 more ticks: 8000 ms, under the 10000 ms ceiling.
        for _ in 0..4 {
            let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop));
            assert_ne!(ev, Some(ThermalEvent::Breaker { state: "serious".to_string() }));
        }
        assert!(!stop.exists(), "breaker must not fire before max_pause_ms elapses");

        let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "serious".to_string() }));
        assert!(stop.exists(), "breaker must drop the crawl STOP file");
        let pace = read_pace(dir.path());
        assert_eq!(pace["reason"], serde_json::json!("thermal-critical"));
        assert!(pace.get("expires").is_none());

        assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
    }

    #[test]
    fn critical_trips_the_breaker_immediately_no_hold_needed() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg());
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));
        assert!(stop.exists());
    }


    #[test]
    fn low_cpu_speed_limit_needs_consecutive_samples_before_tripping() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg()); // speed_limit_hold_samples: 3

        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None, "a single low sample is noise, not a sustained condition");
        assert!(!stop.exists());

        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None);
        assert!(!stop.exists());

        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "nominal".to_string() }));
        assert!(stop.exists(), "breaker must fire on the 3rd consecutive low sample");
    }

    #[test]
    fn low_cpu_speed_limit_streak_resets_on_a_single_good_sample() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg());

        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        let ev = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None);

        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None, "streak restarted after the good sample — only 2 consecutive here");
        assert!(!stop.exists());
    }

    #[test]
    fn zero_speed_limit_hold_samples_does_not_trip_on_the_first_sample() {
        // A configured 0 behaves like 1: trips on the first real low sample, never on one that is not low.
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut cfg = cfg();
        cfg.speed_limit_hold_samples = 0;
        let mut gov = ThermalGovernor::new(cfg);

        let ev = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None, "a non-low reading must never trip the breaker, even with hold_samples=0");
        assert!(!stop.exists());

        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "nominal".to_string() }));
        assert!(stop.exists());
    }


    #[test]
    fn none_reading_resets_the_speed_limit_streak() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg()); // speed_limit_hold_samples: 3

        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(gov.on_sample(None, 2000, dir.path(), Some(&stop)), None);

        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None, "streak restarted after the None tick — only 1 consecutive low sample here");
        assert!(!stop.exists());

        gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        let ev = gov.on_sample(Some(&sample("nominal", 30)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "nominal".to_string() }));
        assert!(stop.exists());
    }

    #[test]
    fn critical_state_still_trips_immediately_ignoring_the_speed_limit_hold() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg());
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));
        assert!(stop.exists());
    }

    #[test]
    fn ordinary_pause_and_resume_writes_never_carry_expires() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let pace = read_pace(dir.path());
        assert!(pace.get("expires").is_none(), "ordinary pause must not set expires: {pace}");
    }


    #[test]
    fn paused_re_stamps_written_at_ms_periodically_not_only_on_pause_start() {
        // max_pause_ms=10_000 -> restamp_interval_ms=2_500 (10s/4).
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg();
        cfg.max_pause_ms = 10_000;
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None); // ms_since_stamp=2000
        let mid_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert_eq!(mid_stamp, first_stamp, "not yet at the 2500ms restamp interval");

        std::thread::sleep(std::time::Duration::from_millis(2));
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None); // ms_since_stamp=4000 >= 2500
        let restamped = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert!(
            restamped > first_stamp,
            "written_at_ms must advance once the heartbeat interval elapses, not stay pinned to \
             the pause-start stamp for the whole episode"
        );
    }

    #[test]
    fn broken_re_stamps_written_at_ms_periodically() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut cfg = cfg();
        cfg.max_pause_ms = 10_000; // restamp_interval_ms = 2_500
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        assert_eq!(ev, None, "Broken produces no further EVENT — only the heartbeat write");
        let mid_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert_eq!(mid_stamp, first_stamp, "not yet at the 2500ms restamp interval");

        std::thread::sleep(std::time::Duration::from_millis(2));
        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        let restamped = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert!(
            restamped > first_stamp,
            "written_at_ms must advance while Broken, not freeze at the trip-time write — a \
             silent writer would let the runtime's heartbeat ceiling expire the stop and resume \
             a still-critical machine"
        );
    }

    #[test]
    fn an_unbounded_max_pause_restamps_on_the_default_cadence_not_every_tick() {
        let unbounded = ThermalGovernor::new(ThermalGovernorConfig { max_pause_ms: 0, ..cfg() });
        assert_eq!(
            unbounded.restamp_interval_ms(),
            darkmux_types::config_access::THERMAL_MAX_PAUSE_MS_DEFAULT / 4,
            "`0` is an unbounded EPISODE, not a zero staleness ceiling — the heartbeat cadence \
             must fall back to the same default `thermal_pace_staleness_ceiling_ms` forwards to \
             the container, so host and runtime agree on the window"
        );
        assert_ne!(
            unbounded.restamp_interval_ms(),
            1,
            "`(0 / 4).max(1)` — the bare form this substitution replaced — busy-restamps every \
             tick for the whole life of the longest possible pause"
        );

        let finite =
            ThermalGovernor::new(ThermalGovernorConfig { max_pause_ms: 100_000, ..cfg() });
        assert_eq!(finite.restamp_interval_ms(), 25_000);

        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig { max_pause_ms: 0, ..cfg() });
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();

        for _ in 0..20 {
            std::thread::sleep(std::time::Duration::from_millis(2));
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            read_pace(dir.path())["written_at_ms"].as_u64().unwrap(),
            first_stamp,
            "an unbounded pause must heartbeat on the default cadence, not rewrite the pace \
             file on every sampler tick"
        );
    }


    #[test]
    fn a_single_large_elapsed_ms_tick_re_stamps_within_one_call() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg();
        cfg.max_pause_ms = 100_000; // restamp_interval_ms = 25_000
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(2));
        gov.on_sample(Some(&sample("serious", 100)), 40_000, dir.path(), None);
        let restamped = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert!(restamped > first_stamp, "a single large elapsed_ms tick must re-stamp within one call");
    }

    #[test]
    fn real_wall_clock_gap_re_stamps_even_if_caller_under_reports_elapsed_ms() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = cfg();
        cfg.max_pause_ms = 20; // restamp_interval_ms = (20/4).max(1) = 5
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("serious", 100)), 1, dir.path(), None);
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();

        // A real sleep past the 5 ms interval while the `elapsed_ms` argument stays tiny.
        std::thread::sleep(std::time::Duration::from_millis(30));
        gov.on_sample(Some(&sample("serious", 100)), 1, dir.path(), None);
        let restamped = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert!(
            restamped > first_stamp,
            "real wall-clock age must force a re-stamp even when elapsed_ms under-reports it"
        );
    }


    #[test]
    fn none_reading_while_paused_accumulates_toward_max_pause_and_trips_the_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut cfg = cfg();
        cfg.max_pause_ms = 10_000;
        let mut gov = ThermalGovernor::new(cfg);

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop));

        for _ in 0..4 {
            let ev = gov.on_sample(None, 2000, dir.path(), Some(&stop));
            assert_eq!(ev, None, "not yet at max_pause_ms");
        }
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true), "still paused through the reading gap");
        assert_eq!(pace["state"], serde_json::json!("serious"), "state carries the last known reading");
        assert!(!stop.exists());

        let ev = gov.on_sample(None, 2000, dir.path(), Some(&stop));
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "serious".to_string() }));
        assert!(stop.exists(), "breaker must fire from accumulated None-tick elapsed time alone");
        let pace = read_pace(dir.path());
        assert_eq!(pace["reason"], serde_json::json!("thermal-critical"));
    }

    #[test]
    fn none_reading_while_paused_resets_the_resume_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);

        for _ in 0..29 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.on_sample(None, 2000, dir.path(), None), None);

        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None), None);
        }
        assert_eq!(
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Resumed { state: "fair".to_string() }),
            "resume only after a FRESH continuous 60s hold following the None-tick reset"
        );
    }

    #[test]
    fn none_reading_while_idle_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        assert_eq!(gov.on_sample(None, 2000, dir.path(), None), None);
        assert!(!pace_file_path(dir.path()).exists(), "no pace file — Idle has nothing to accumulate");
    }


    /// No shared type crosses the crate boundary, so this reads the runtime source and checks both literals.
    #[test]
    fn duty_cycle_turn_delay_key_matches_the_runtime_reader() {
        let dir = tempfile::tempdir().unwrap();
        write_pace_file_with_delay(dir.path(), "thermal-duty-cycle", "fair", 15_000);
        let raw = std::fs::read_to_string(pace_file_path(dir.path())).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            v["turn_delay_ms"],
            serde_json::json!(15_000),
            "the host must emit the duty-cycle delay under the key `turn_delay_ms`: {raw}"
        );

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let runtime_pace_rs = manifest_dir.join("../../runtime/src/pace.rs");
        let source = std::fs::read_to_string(&runtime_pace_rs)
            .unwrap_or_else(|e| panic!("reading {}: {e}", runtime_pace_rs.display()));
        assert!(
            source.contains("pub turn_delay_ms: Option<u64>"),
            "runtime/src/pace.rs must read the duty-cycle delay from a field named \
             `turn_delay_ms` to match the key the host writes above — a rename on either \
             side compiles and silently disables tier 2 entirely. Got:\n{source}"
        );
    }

    #[test]
    fn pace_file_path_matches_runtime_out_base() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let runtime_pace_rs = manifest_dir.join("../../runtime/src/pace.rs");
        let source = std::fs::read_to_string(&runtime_pace_rs)
            .unwrap_or_else(|e| panic!("reading {}: {e}", runtime_pace_rs.display()));
        assert!(
            source.contains(r#"out_dir.join("pace.json")"#),
            "runtime/src/pace.rs's pace_file_path must join \"pace.json\" onto its out_dir root \
             to match crates/darkmux-crew/src/thermal_governor.rs's host-side pace_file_path \
             (host_out.join(\"pace.json\")) — got:\n{source}"
        );
        assert!(
            !source.contains("pub expires"),
            "runtime/src/pace.rs must not carry an `expires` field — #2114 cf1b1993 replaced it \
             with a pure heartbeat contract; this crate's GovernorPaceFile intentionally has no \
             `expires` field to match. If the runtime re-adds one, reconcile both sides by hand \
             rather than let this test go silently inert."
        );
        assert_eq!(
            pace_file_path(std::path::Path::new("/darkmux-out")),
            std::path::PathBuf::from("/darkmux-out/pace.json")
        );
    }

    #[test]
    fn disabled_never_writes_anything() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut cfg = cfg();
        cfg.enabled = false;
        let mut gov = ThermalGovernor::new(cfg);
        for state in ["serious", "critical", "nominal"] {
            assert_eq!(gov.on_sample(Some(&sample(state, 10)), 2000, dir.path(), Some(&stop)), None);
        }
        assert!(!pace_file_path(dir.path()).exists());
        assert!(!stop.exists());
    }

    #[test]
    fn no_stop_file_target_never_panics_on_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        let ev = gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), None);
        assert_eq!(ev, Some(ThermalEvent::Breaker { state: "critical".to_string() }));
    }


    #[serial_test::serial]
    #[test]
    fn stop_file_path_derives_from_crawl_record_context() {
        let ctx = crate::ctx(serde_json::json!({
            "workspace": "my-manifest",
            "source": "github",
            "sha": "abc123",
            "rule": "some-rule",
            "rules": ["some-rule"],
            "unit": "unit-1",
        }));
        let path = stop_file_path_from_record_context(Some(&ctx)).unwrap();
        assert!(path.ends_with("crawl/my-manifest/STOP"), "{}", path.display());
    }

    #[test]
    fn stop_file_path_none_without_unit_marker() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "my-manifest" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_when_absent() {
        assert_eq!(stop_file_path_from_record_context(None), None);
    }


    #[test]
    fn stop_file_path_none_for_absolute_manifest_name() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "/etc/passwd", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_for_dotdot_traversal() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "../../../../etc/passwd", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_for_nested_dotdot_that_only_escapes_after_joining() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "a/../../b", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_for_bare_separator() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "/", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_for_trailing_separator() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "my-manifest/", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[test]
    fn stop_file_path_none_for_embedded_empty_component() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "a//b", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
    }

    #[serial_test::serial]
    #[test]
    fn stop_file_path_ordinary_manifest_name_still_resolves() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "crawl_v2.1-final", "unit": "unit-1" }));
        let path = stop_file_path_from_record_context(Some(&ctx)).unwrap();
        assert!(path.ends_with("crawl/crawl_v2.1-final/STOP"), "{}", path.display());
    }

    #[test]
    fn stop_file_unresolved_reason_some_when_workspace_is_traversal() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "../escape", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None, "sibling still returns None");
        assert!(
            stop_file_unresolved_reason(Some(&ctx)).is_some(),
            "an invalid manifest name must warn, not silently agree with the non-crawl case"
        );
    }



    /// Two assertions: `Path::starts_with` alone is lexical, so `<root>/crawl/../../etc/STOP` would pass it.
    #[serial_test::serial]
    #[test]
    fn no_workspace_value_can_escape_the_crawl_root() {
        let root = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root;
        let crawl_root = root.join("crawl");

        let corpus = [
            "/etc/passwd",
            "/",
            "//",
            "../../../../Users/x/Library/LaunchAgents",
            "..",
            ".",
            "./ok",
            "ok/..",
            "a/../../b",
            "ok/",
            "/ok",
            "a//b",
            r"C:\Windows\System32",
            r"a\b",
            r"..\..\evil",
            "\u{FF0F}etc\u{FF0F}passwd", // FULLWIDTH SOLIDUS
            "a\u{2044}b",                // FRACTION SLASH
            "a\u{2215}b",                // DIVISION SLASH
            "\u{0430}bc",                // CYRILLIC homoglyph 'a'
            "\u{FF41}bc",                // FULLWIDTH LATIN SMALL A
            "caf\u{00E9}",               // ordinary non-ASCII
            "e\u{0301}tude",             // combining acute
            "\u{202E}gnp.exe",           // RTL override
            "\u{FEFF}ok",                // BOM
            "",
            " ",
            "\t",
            "   ",
            " ok ",
            "a\nb",
            "a\0b",
            "\0",
            ".hidden",
            "-rf",
            "_scratch",
        ];

        for name in corpus {
            let ctx = crate::ctx(serde_json::json!({ "workspace": name, "unit": "u1" }));
            let Some(path) = stop_file_path_from_record_context(Some(&ctx)) else {
                continue; // rejected outright — the desired outcome
            };
            assert!(
                path.starts_with(&crawl_root),
                "escaped <root>/crawl: {:?} -> {}",
                name,
                path.display()
            );
            assert!(
                !path.components().any(|c| matches!(c, std::path::Component::ParentDir)),
                "resolved path carries a `..` component: {:?} -> {}",
                name,
                path.display()
            );
            let rest: Vec<_> = path.strip_prefix(&crawl_root).unwrap().components().collect();
            assert_eq!(
                rest.len(),
                2,
                "must be exactly <name>/STOP under <root>/crawl: {:?} -> {}",
                name,
                path.display()
            );
        }
    }


    /// The containment corpus cannot pin the ASCII restriction (no homoglyph normalizes to `/` on POSIX), so this does.
    #[serial_test::serial]
    #[test]
    fn accepted_character_class_is_ascii_only() {
        let sweep = (0u32..=0x2FF)
            .chain([0x2044, 0x2215, 0xFEFF, 0xFF0F, 0xFF41, 0x202E, 0x1D400])
            .filter_map(char::from_u32);
        for c in sweep {
            let want_lead = c.is_ascii_alphanumeric();
            let want_tail = c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');

            let lead = crate::ctx(serde_json::json!({ "workspace": format!("{c}x"), "unit": "u1" }));
            assert_eq!(
                stop_file_path_from_record_context(Some(&lead)).is_some(),
                want_lead,
                "leading char U+{:04X} ({c:?})",
                c as u32
            );

            let tail = crate::ctx(serde_json::json!({ "workspace": format!("x{c}"), "unit": "u1" }));
            assert_eq!(
                stop_file_path_from_record_context(Some(&tail)).is_some(),
                want_tail,
                "trailing char U+{:04X} ({c:?})",
                c as u32
            );
        }
    }

    #[serial_test::serial]
    #[test]
    fn ordinary_names_still_resolve() {
        for name in ["a", "1", "acme", "crawl_v2.1-final", "a..b", "a.", "UPPER-case_9"] {
            let ctx = crate::ctx(serde_json::json!({ "workspace": name, "unit": "u1" }));
            let path = stop_file_path_from_record_context(Some(&ctx))
                .unwrap_or_else(|| panic!("legitimate name rejected: {name:?}"));
            assert!(path.ends_with(format!("crawl/{name}/STOP")), "{}", path.display());
        }
    }

    #[serial_test::serial]
    #[test]
    fn very_long_name_is_contained_even_though_accepted() {
        let name = "a".repeat(4096);
        let ctx = crate::ctx(serde_json::json!({ "workspace": name, "unit": "u1" }));
        let root = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root;
        let path = stop_file_path_from_record_context(Some(&ctx)).unwrap();
        assert!(path.starts_with(root.join("crawl")));
    }

    #[serial_test::serial]
    #[test]
    fn path_and_unresolved_reason_never_disagree() {
        let names = [
            "ok", "", " ", "..", ".", "/etc", "a/b", "a\\b", "caf\u{00E9}", "a..b", "-x", "_x",
            "\u{FF0F}x", "1",
        ];
        for name in names {
            let ctx = crate::ctx(serde_json::json!({ "workspace": name, "unit": "u1" }));
            let path = stop_file_path_from_record_context(Some(&ctx));
            let reason = stop_file_unresolved_reason(Some(&ctx));
            assert_eq!(
                path.is_some(),
                reason.is_none(),
                "predicates disagree for {name:?}: path={path:?} reason={reason:?}"
            );
        }
    }


    #[test]
    fn stop_file_unresolved_reason_none_for_non_crawl_dispatch() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "my-manifest" }));
        assert_eq!(stop_file_unresolved_reason(Some(&ctx)), None);
        assert_eq!(stop_file_unresolved_reason(None), None);
    }

    #[serial_test::serial]
    #[test]
    fn stop_file_unresolved_reason_none_when_derivation_succeeds() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "my-manifest", "unit": "unit-1" }));
        assert!(stop_file_path_from_record_context(Some(&ctx)).is_some());
        assert_eq!(
            stop_file_unresolved_reason(Some(&ctx)),
            None,
            "derivation succeeded — no warning, and the two functions must agree"
        );
    }

    #[test]
    fn stop_file_unresolved_reason_some_when_crawl_shaped_but_workspace_missing() {
        let ctx = crate::ctx(serde_json::json!({ "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None, "sibling still returns None");
        assert!(
            stop_file_unresolved_reason(Some(&ctx)).is_some(),
            "but THIS function must distinguish it as a crawl-shaped dispatch with no derivable \
             path, not silently the same as a non-crawl dispatch"
        );
    }

    #[test]
    fn stop_file_unresolved_reason_some_when_workspace_empty() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "   ", "unit": "unit-1" }));
        assert_eq!(stop_file_path_from_record_context(Some(&ctx)), None);
        assert!(stop_file_unresolved_reason(Some(&ctx)).is_some());
    }



    #[test]
    fn is_pausing_excludes_duty_cycle_but_includes_every_real_pause_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        assert!(!gov.is_pausing(), "Idle is not pausing");
        assert!(!gov.is_pacing(), "Idle is not even pacing");

        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert!(gov.is_pacing(), "DutyCycle DOES own the pace file");
        assert!(
            !gov.is_pausing(),
            "but DutyCycle is NOT a pause — it writes pause:false, and the battery \
             governor must be free to act while this holds"
        );

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert!(gov.is_pausing(), "Paused IS a real pause");

        let mut hold_gov = ThermalGovernor::new(ThermalGovernorConfig { episode_threshold: 1, ..cfg() });
        hold_gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert!(hold_gov.is_pausing(), "OperatorHold IS a real pause");

        let mut broken_gov = ThermalGovernor::new(cfg());
        broken_gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), None);
        assert!(broken_gov.is_pausing(), "Broken IS a real pause");
    }

    #[test]
    fn f1_regression_battery_governor_still_acts_while_thermal_duty_cycles() {
        use crate::power_policy::{BatteryGovernor, PowerPolicyConfig};
        let dir = tempfile::tempdir().unwrap();

        let mut thermal = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            thermal.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert!(thermal.is_pacing(), "thermal owns the file (DutyCycle)");
        assert!(!thermal.is_pausing(), "but is not a real pause — the F1 fix's whole point");

        let battery_sample = crate::host_probe::BatterySample {
            charge_pct: 9,
            on_ac: false,
            charging: false,
            state: crate::host_probe::ChargeState::Discharging,
            minutes_to_empty: None,
        };
        let mut battery = BatteryGovernor::new(PowerPolicyConfig {
            min_battery_pct: 20,
            refuse_start_below_min: true,
            pause_running_below_min: true,
        });
        let event = battery.on_sample(Some(&battery_sample), 2000, dir.path(), thermal.is_pausing());
        assert!(
            matches!(event, Some(crate::power_policy::BatteryEvent::Paused { .. })),
            "the battery governor must still fire its own pause while thermal merely \
             duty-cycles: {event:?}"
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true), "the file must end up paused");
        assert_eq!(pace["reason"], serde_json::json!("battery"), "battery's own pause, not thermal's");
    }


    #[test]
    fn duty_cycle_entry_requires_a_sustained_hold_at_fair() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());

        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None), None);
        }
        assert!(!pace_file_path(dir.path()).exists(), "no pace file until the hold completes");

        assert_eq!(
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::DutyCycleEntered { state: "fair".to_string(), delay_ms: 15_000 })
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false), "duty-cycle is NOT a pause");
        assert_eq!(pace["turn_delay_ms"], serde_json::json!(15_000));
        assert_eq!(pace["reason"], serde_json::json!("thermal-duty-cycle"));
    }

    #[test]
    fn duty_cycle_never_engages_below_resume_at() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..100 {
            assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        }
        assert!(!pace_file_path(dir.path()).exists(), "nominal must never engage the duty cycle");
    }

    #[test]
    fn a_tick_back_to_nominal_resets_the_duty_cycle_entry_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..29 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        for _ in 0..29 {
            assert_eq!(
                gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
                None,
                "the hold restarted at the nominal tick — 58s of fair since then is not enough"
            );
        }
        assert_eq!(
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::DutyCycleEntered { state: "fair".to_string(), delay_ms: 15_000 }),
            "enters only after a FRESH continuous 60s hold"
        );
    }

    #[test]
    fn duty_cycle_exit_requires_a_sustained_hold_at_nominal() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(read_pace(dir.path())["turn_delay_ms"], serde_json::json!(15_000));

        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        }
        assert_eq!(
            read_pace(dir.path())["turn_delay_ms"],
            serde_json::json!(15_000),
            "still duty-cycling — the exit hold has not completed"
        );
        assert_eq!(
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::DutyCycleExited { state: "nominal".to_string() })
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert!(
            pace.get("turn_delay_ms").is_none(),
            "leaving duty-cycle must not leave a stale turn_delay_ms behind: {pace}"
        );
    }

    #[test]
    fn a_tick_back_to_fair_resets_the_duty_cycle_exit_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        for _ in 0..29 {
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None), None);
        for _ in 0..29 {
            assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        }
        assert_eq!(
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::DutyCycleExited { state: "nominal".to_string() }),
            "exits only after a FRESH continuous 60s hold at nominal"
        );
    }

    #[test]
    fn duty_cycle_heartbeats_the_pace_file_while_sustained() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        let first_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        // restamp_interval_ms = max_pause_ms/4 = 225_000 ms.
        let mut elapsed = 0u64;
        while elapsed < 230_000 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
            elapsed += 2000;
        }
        let later_stamp = read_pace(dir.path())["written_at_ms"].as_u64().unwrap();
        assert!(later_stamp >= first_stamp, "the heartbeat must keep re-stamping while duty-cycling");
        assert_eq!(read_pace(dir.path())["turn_delay_ms"], serde_json::json!(15_000));
    }


    #[test]
    fn the_ratchet_doubles_on_every_recovery_and_never_goes_back_down() {
        let dir = tempfile::tempdir().unwrap();
        // Tier 4 disabled so several full pause/recover cycles run without escalating.
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled());
        assert_eq!(gov.current_duty_delay_ms(), 15_000, "starts at the configured base");

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.current_duty_delay_ms(), 30_000, "doubled after the FIRST recovery");

        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.current_duty_delay_ms(), 60_000, "doubled AGAIN after the SECOND recovery");

        for _ in 0..30 {
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            gov.current_duty_delay_ms(),
            60_000,
            "recovering to full nominal must not restore the pre-doubling delay"
        );
    }

    #[test]
    fn a_ratchet_factor_of_one_holds_the_delay_steady() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ThermalGovernorConfig { ratchet_factor: 1, tier4_enabled: false, ..cfg() };
        let mut gov = ThermalGovernor::new(cfg);
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.current_duty_delay_ms(), 15_000, "a factor of 1 holds steady, doesn't grow");
    }

    #[test]
    fn a_ratchet_factor_of_zero_is_coerced_to_one_not_zeroed() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ThermalGovernorConfig { ratchet_factor: 0, tier4_enabled: false, ..cfg() };
        let mut gov = ThermalGovernor::new(cfg);
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            gov.current_duty_delay_ms(),
            15_000,
            "a configured 0 must never zero the delay — that would defeat the ratchet entirely"
        );
    }

    #[test]
    fn resume_lands_in_idle_when_the_recovering_sample_is_fully_nominal() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled());
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..29 {
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Resumed { state: "nominal".to_string() })
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert!(
            pace.get("turn_delay_ms").is_none(),
            "landing in Idle must not carry a stray turn_delay_ms: {pace}"
        );
        assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
    }

    #[test]
    fn resume_lands_in_duty_cycle_when_the_recovering_sample_is_still_fair() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled());
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert_eq!(
            pace["turn_delay_ms"],
            serde_json::json!(30_000),
            "lands DIRECTLY in duty-cycle, at the already-ratcheted delay"
        );
    }


    #[test]
    fn a_single_sustained_serious_stretch_is_exactly_one_episode() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        let first = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(first, Some(ThermalEvent::Paused { state: "serious".to_string() }));
        assert_eq!(gov.serious_episodes(), 1);
        for _ in 0..100 {
            let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
            assert_eq!(ev, None, "still the SAME episode — no transition, no event");
            assert_eq!(gov.serious_episodes(), 1, "100 samples at serious is still ONE episode");
        }
    }

    #[test]
    fn the_nth_serious_episode_escalates_straight_to_operator_hold() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg()); // episode_threshold: 2

        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.serious_episodes(), 1);

        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::OperatorHold { state: "serious".to_string(), episode: 2 })
        );
        assert_eq!(gov.serious_episodes(), 2);
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true));
        assert_eq!(pace["reason"], serde_json::json!("thermal-episode-limit"));
    }

    #[test]
    fn operator_hold_never_auto_resumes_even_at_full_nominal() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ThermalGovernorConfig { episode_threshold: 1, ..cfg() };
        let mut gov = ThermalGovernor::new(cfg);
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::OperatorHold { state: "serious".to_string(), episode: 1 })
        );
        for _ in 0..100 {
            assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        }
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(true), "OperatorHold never releases itself");
        assert_eq!(pace["reason"], serde_json::json!("thermal-episode-limit"));
    }

    #[test]
    fn episode_threshold_zero_means_unbounded_never_escalates() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ThermalGovernorConfig { episode_threshold: 0, ..cfg() };
        let mut gov = ThermalGovernor::new(cfg);
        for _ in 0..3 {
            let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
            assert!(matches!(ev, Some(ThermalEvent::Paused { .. })), "{ev:?}");
            for _ in 0..30 {
                gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
            }
        }
        assert_eq!(gov.serious_episodes(), 3, "count still accumulates — only the escalation is off");
    }

    #[test]
    fn tier4_disabled_never_escalates_regardless_of_episode_count() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = ThermalGovernorConfig { tier4_enabled: false, episode_threshold: 1, ..cfg() };
        let mut gov = ThermalGovernor::new(cfg);
        for _ in 0..3 {
            let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
            assert!(
                matches!(ev, Some(ThermalEvent::Paused { .. })),
                "tier4_enabled=false must keep every episode an ordinary tier-3 pause: {ev:?}"
            );
            for _ in 0..30 {
                gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
            }
        }
    }

    #[test]
    fn ladder_summary_reports_episodes_and_the_live_delay() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled());
        assert_eq!(gov.ladder_summary(), ThermalLadderSummary { serious_episodes: 0, current_duty_delay_ms: 15_000 });
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            gov.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 1, current_duty_delay_ms: 30_000 }
        );
    }


    #[test]
    fn every_incoherent_threshold_pair_disarms_the_soft_tiers_entirely() {
        let tokens: Vec<&str> = THERMAL_STATES
            .iter()
            .copied()
            .chain(["seroius", "", "Serious", "unknown-9"])
            .collect();
        let rank = |t: &str| THERMAL_STATES.iter().position(|s| *s == t);
        for pause_at in &tokens {
            for resume_at in &tokens {
                let (pause_at, resume_at) = (*pause_at, *resume_at);
                if let (Some(pi), Some(ri)) = (rank(pause_at), rank(resume_at)) {
                    if pi > ri {
                        continue;
                    }
                }
                let gov_cfg = ThermalGovernorConfig {
                    pause_at: pause_at.to_string(),
                    resume_at: resume_at.to_string(),
                    ..cfg()
                };
                let armed = ThermalGovernor::new(gov_cfg.clone());
                assert!(
                    !armed.soft_tiers_armed(),
                    "pause_at={pause_at} / resume_at={resume_at} leaves no band for the holds \
                     to occupy and must not arm the soft tiers"
                );
                assert!(
                    !armed.disarm_notes().is_empty(),
                    "pause_at={pause_at} / resume_at={resume_at}: a disarmed ladder must say why"
                );
                for reading in ["nominal", "fair"] {
                    let dir = tempfile::tempdir().unwrap();
                    let mut gov = ThermalGovernor::new(gov_cfg.clone());
                    // 600 samples x 2000 ms = 20 minutes, past the 900 s `max_pause_ms`.
                    for _ in 0..600 {
                        let ev = gov.on_sample(Some(&sample(reading, 100)), 2000, dir.path(), None);
                        assert_eq!(
                            ev, None,
                            "pause_at={pause_at} resume_at={resume_at} reading={reading}: an \
                             incoherent pair must produce no soft-tier event at all, got {ev:?}"
                        );
                    }
                    assert_eq!(gov.serious_episodes(), 0);
                    assert!(
                        !pace_file_path(dir.path()).exists(),
                        "pause_at={pause_at} resume_at={resume_at} reading={reading}: a disarmed \
                         ladder must not write the pace file — it has no instruction to give"
                    );
                }
            }
        }
    }

    #[test]
    fn pause_at_nominal_never_pauses_and_never_reaches_the_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        for resume_at in THERMAL_STATES {
            let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
                pause_at: "nominal".to_string(),
                resume_at: resume_at.to_string(),
                ..cfg()
            });
            for _ in 0..600 {
                assert_eq!(
                    gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), Some(&stop)),
                    None,
                    "resume_at={resume_at}: 20 minutes of `nominal` is not a thermal event"
                );
            }
        }
        assert!(
            !stop.exists(),
            "a machine reading `nominal` for 20 minutes must never have its crawl stopped"
        );
        assert!(!pace_file_path(dir.path()).exists(), "…nor its run paced");
    }

    #[test]
    fn the_fair_fair_pair_no_longer_ends_at_a_thermal_critical_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
            pause_at: "fair".to_string(),
            resume_at: "fair".to_string(),
            ..cfg()
        });
        for _ in 0..600 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), Some(&stop));
        }
        assert!(!stop.exists(), "`fair` is not a hardware-critical condition");
        assert!(!pace_file_path(dir.path()).exists());
    }

    #[test]
    fn the_breaker_still_fires_while_the_soft_tiers_are_disarmed() {
        let incoherent = || ThermalGovernorConfig {
            pause_at: "nominal".to_string(),
            resume_at: "critical".to_string(),
            ..cfg()
        };

        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(incoherent());
        assert_eq!(
            gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop)),
            Some(ThermalEvent::Breaker { state: "critical".to_string() }),
            "an OS-reported `critical` still trips the breaker"
        );
        assert!(stop.exists(), "and still stops the crawl");

        let dir2 = tempfile::tempdir().unwrap();
        let mut gov2 = ThermalGovernor::new(incoherent());
        assert_eq!(gov2.on_sample(Some(&sample("nominal", 10)), 2000, dir2.path(), None), None);
        assert_eq!(gov2.on_sample(Some(&sample("nominal", 10)), 2000, dir2.path(), None), None);
        assert_eq!(
            gov2.on_sample(Some(&sample("nominal", 10)), 2000, dir2.path(), None),
            Some(ThermalEvent::Breaker { state: "nominal".to_string() }),
            "the sustained speed-limit floor still trips the breaker"
        );
    }

    #[test]
    fn a_sane_threshold_gap_resumes_exactly_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled()); // serious / fair
        assert!(gov.soft_tiers_armed(), "a one-band gap is a coherent pair");
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let mut resumed = None;
        for _ in 0..31 {
            if let Some(ev) = gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None) {
                resumed = Some(ev);
            }
        }
        assert_eq!(
            resumed,
            Some(ThermalEvent::Resumed { state: "fair".to_string() }),
            "a resume AT resume_at (fair, one band below pause_at) must still fire"
        );
        assert_eq!(gov.current_duty_delay_ms(), 30_000, "and still ratchets on the way out");
    }


    #[test]
    fn resume_at_nominal_never_enters_a_duty_cycle() {
        for pause_at in ["fair", "serious", "critical"] {
            let dir = tempfile::tempdir().unwrap();
            let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
                pause_at: pause_at.to_string(),
                resume_at: "nominal".to_string(),
                ..cfg()
            });
            for _ in 0..900 {
                let ev = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
                assert_eq!(
                    ev, None,
                    "pause_at={pause_at}: 30 minutes of `nominal` is not a duty-cycle \
                     condition, got {ev:?}"
                );
            }
            assert!(
                !pace_file_path(dir.path()).exists(),
                "pause_at={pause_at}: a cold machine must not be paced at all"
            );
            assert_eq!(gov.current_duty_delay_ms(), 15_000, "…and nothing may ratchet");
        }
    }

    #[test]
    fn resume_at_nominal_recovers_into_idle_not_a_permanent_duty_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
            pause_at: "serious".to_string(),
            resume_at: "nominal".to_string(),
            ..cfg_tier4_disabled()
        });
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() }),
            "tiers 3/4 stay armed under this config — only tier 2 is disarmed"
        );
        let mut resumed = None;
        for _ in 0..31 {
            if let Some(ev) = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None) {
                resumed = Some(ev);
            }
        }
        assert_eq!(resumed, Some(ThermalEvent::Resumed { state: "nominal".to_string() }));
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert!(
            pace.get("turn_delay_ms").is_none(),
            "recovery must not hand the run a turn delay it can never shed: {pace}"
        );
        for _ in 0..900 {
            assert_eq!(gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None), None);
        }
        assert_eq!(read_pace(dir.path())["pause"], serde_json::json!(false));
        assert!(read_pace(dir.path()).get("turn_delay_ms").is_none());
    }

    #[test]
    fn every_armed_duty_band_can_be_both_entered_and_exited() {
        let mut exercised = 0;
        for pause_at in THERMAL_STATES {
            for resume_at in THERMAL_STATES {
                let Some(duty) =
                    crate::thermal_bands::ThermalBands::resolve(pause_at, resume_at).duty()
                else {
                    continue;
                };
                exercised += 1;
                let label = format!("pause_at={pause_at} resume_at={resume_at}");
                let dir = tempfile::tempdir().unwrap();
                let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
                    pause_at: pause_at.to_string(),
                    resume_at: resume_at.to_string(),
                    ..cfg()
                });
                let inside = duty.a_member().name();
                let outside = duty.a_non_member().name();

                let mut entered = None;
                for _ in 0..30 {
                    if let Some(ev) = gov.on_sample(Some(&sample(inside, 100)), 2000, dir.path(), None)
                    {
                        entered = Some(ev);
                    }
                }
                assert_eq!(
                    entered,
                    Some(ThermalEvent::DutyCycleEntered {
                        state: inside.to_string(),
                        delay_ms: 15_000
                    }),
                    "{label}: `{inside}` is in the duty band and must enter it"
                );

                let mut exited = None;
                for _ in 0..30 {
                    if let Some(ev) =
                        gov.on_sample(Some(&sample(outside, 100)), 2000, dir.path(), None)
                    {
                        exited = Some(ev);
                    }
                }
                assert_eq!(
                    exited,
                    Some(ThermalEvent::DutyCycleExited { state: outside.to_string() }),
                    "{label}: `{outside}` is outside the duty band and must EXIT it — an exit \
                     that never fires is round 4's defect"
                );
            }
        }
        assert!(exercised >= 3, "the sweep must exercise real armed bands, got {exercised}");
    }

    #[test]
    fn every_armed_pause_band_can_be_both_entered_and_recovered_from() {
        let mut exercised = 0;
        for pause_at in THERMAL_STATES {
            for resume_at in THERMAL_STATES {
                let Some(pause) =
                    crate::thermal_bands::ThermalBands::resolve(pause_at, resume_at).pause()
                else {
                    continue;
                };
                exercised += 1;
                let label = format!("pause_at={pause_at} resume_at={resume_at}");
                let dir = tempfile::tempdir().unwrap();
                let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
                    pause_at: pause_at.to_string(),
                    resume_at: resume_at.to_string(),
                    ..cfg_tier4_disabled()
                });
                let hot = pause.entry().a_member().name();
                let cool = pause.recovery().a_member().name();
                assert_eq!(
                    gov.on_sample(Some(&sample(hot, 100)), 2000, dir.path(), None),
                    Some(ThermalEvent::Paused { state: hot.to_string() }),
                    "{label}: `{hot}` is in the pause-entry band"
                );
                let mut resumed = None;
                for _ in 0..31 {
                    if let Some(ev) = gov.on_sample(Some(&sample(cool, 100)), 2000, dir.path(), None)
                    {
                        resumed = Some(ev);
                    }
                }
                assert_eq!(
                    resumed,
                    Some(ThermalEvent::Resumed { state: cool.to_string() }),
                    "{label}: `{cool}` is in the recovery band and must clear the pause — a \
                     recovery that can never fire is round 2's defect"
                );
            }
        }
        assert!(exercised >= 3, "the sweep must exercise real armed bands, got {exercised}");
    }


    #[test]
    fn resume_hold_ms_zero_never_resumes_a_still_hot_machine() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov =
            ThermalGovernor::new(ThermalGovernorConfig { resume_hold_ms: 0, ..cfg() });

        let mut events = Vec::new();
        for _ in 0..12 {
            if let Some(ev) =
                gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop))
            {
                events.push(ev);
            }
        }

        assert_eq!(
            events,
            vec![ThermalEvent::Paused { state: "serious".to_string() }],
            "a machine that reads `serious` on every sample has never produced a recovery \
             reading, so the ONLY event in 24s is the pause that started it"
        );
        let pace = read_pace(dir.path());
        assert_eq!(
            pace["pause"],
            serde_json::json!(true),
            "the pace file must still say PAUSED — a resumed one tells the runtime to run at \
             full speed on a machine reporting `serious`"
        );
        assert!(
            !stop.exists(),
            "no STOP file: tier 4 is reached by COUNTING EPISODES, and one unbroken pause is \
             one episode"
        );
        assert_eq!(gov.serious_episodes, 1, "one entry into `serious` is one episode");
        assert_eq!(
            gov.current_duty_delay_ms,
            15_000,
            "the ratchet is applied on RECOVERY; none happened, so the base delay stands"
        );
    }

    #[test]
    fn resume_hold_ms_zero_resumes_on_the_first_recovery_reading() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
            resume_hold_ms: 0,
            ..cfg_tier4_disabled()
        });
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );
        assert_eq!(
            gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Resumed { state: "nominal".to_string() }),
            "with no hold configured, the first genuinely cool reading clears the pause"
        );
    }

    #[test]
    fn max_pause_ms_zero_is_unbounded_not_instant() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov =
            ThermalGovernor::new(ThermalGovernorConfig { max_pause_ms: 0, ..cfg() });

        let mut events = Vec::new();
        for _ in 0..40 {
            if let Some(ev) =
                gov.on_sample(Some(&sample("serious", 100)), 60_000, dir.path(), Some(&stop))
            {
                events.push(ev);
            }
        }

        assert_eq!(
            events,
            vec![ThermalEvent::Paused { state: "serious".to_string() }],
            "40 minutes of `serious` under an UNBOUNDED cap is still one pause and no breaker"
        );
        assert!(!stop.exists(), "an unbounded pause writes no STOP file, ever");
        assert_eq!(read_pace(dir.path())["reason"], serde_json::json!("thermal"));
    }

    #[test]
    fn max_pause_ms_zero_is_unbounded_across_reading_gaps_too() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov =
            ThermalGovernor::new(ThermalGovernorConfig { max_pause_ms: 0, ..cfg() });
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop)),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );
        for _ in 0..40 {
            assert_eq!(
                gov.on_sample(None, 60_000, dir.path(), Some(&stop)),
                None,
                "a reading gap under an unbounded cap is time passing, not a breaker trip"
            );
        }
        assert!(!stop.exists());
        assert_eq!(read_pace(dir.path())["reason"], serde_json::json!("thermal"));
    }

    #[test]
    fn a_nonzero_max_pause_ms_still_hands_off_to_the_breaker() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
            max_pause_ms: 10_000,
            ..cfg_tier4_disabled()
        });
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop)),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );
        let mut breaker = None;
        for _ in 0..10 {
            if let Some(ev) =
                gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop))
            {
                breaker = Some(ev);
            }
        }
        assert_eq!(
            breaker,
            Some(ThermalEvent::Breaker { state: "serious".to_string() }),
            "a FINITE cap must still hand off once the episode outlasts it"
        );
        assert!(stop.exists());
    }

    /// (#2774) Every knob at its boundary values: a machine always `serious` never resumes or reaches tier 4, and a
    /// machine always `nominal` never pauses.
    #[test]
    fn no_knob_boundary_value_manufactures_a_transition_the_readings_never_justified() {
        // `u64::MAX` / `u32::MAX` are listed because the saturating accumulators degenerate at the top end too.
        type Mutate = (&'static str, fn(&mut ThermalGovernorConfig));
        let knobs: Vec<Mutate> = vec![
            ("resume_hold_ms=0", |c| c.resume_hold_ms = 0),
            ("resume_hold_ms=1", |c| c.resume_hold_ms = 1),
            ("resume_hold_ms=MAX", |c| c.resume_hold_ms = u64::MAX),
            ("max_pause_ms=0", |c| c.max_pause_ms = 0),
            ("max_pause_ms=1", |c| c.max_pause_ms = 1),
            ("max_pause_ms=MAX", |c| c.max_pause_ms = u64::MAX),
            ("duty_delay_ms=0", |c| c.duty_delay_ms = 0),
            ("duty_delay_ms=MAX", |c| c.duty_delay_ms = u64::MAX),
            ("ratchet_factor=0", |c| c.ratchet_factor = 0),
            ("ratchet_factor=1", |c| c.ratchet_factor = 1),
            ("ratchet_factor=MAX", |c| c.ratchet_factor = u32::MAX),
            ("episode_threshold=0", |c| c.episode_threshold = 0),
            ("episode_threshold=1", |c| c.episode_threshold = 1),
            ("episode_threshold=MAX", |c| c.episode_threshold = u32::MAX),
            ("speed_limit_hold_samples=0", |c| c.speed_limit_hold_samples = 0),
            ("speed_limit_hold_samples=1", |c| c.speed_limit_hold_samples = 1),
            ("speed_limit_hold_samples=MAX", |c| c.speed_limit_hold_samples = u32::MAX),
            ("min_cpu_speed_limit_pct=0", |c| c.min_cpu_speed_limit_pct = 0),
            // (#2774) 100 is the top satisfiable floor and 101 the first tautological one: this knob degenerates upward.
            ("min_cpu_speed_limit_pct=100", |c| c.min_cpu_speed_limit_pct = 100),
            ("min_cpu_speed_limit_pct=101", |c| c.min_cpu_speed_limit_pct = 101),
            ("min_cpu_speed_limit_pct=MAX", |c| c.min_cpu_speed_limit_pct = u64::MAX),
        ];

        const ELAPSED_MS: u64 = 2000;
        const SAMPLES: usize = 24;

        for (label, mutate) in knobs {
            let mut config = cfg();
            mutate(&mut config);
            // Held at 100 so the speed-limit breaker cannot confound the reading-driven invariants.
            let speed_floor_trips = 100 < config.min_cpu_speed_limit_pct;
            let dir = tempfile::tempdir().unwrap();
            let stop = dir.path().join("STOP");
            let mut gov = ThermalGovernor::new(config.clone());
            let mut events = Vec::new();
            for _ in 0..SAMPLES {
                if let Some(ev) =
                    gov.on_sample(Some(&sample("serious", 100)), ELAPSED_MS, dir.path(), Some(&stop))
                {
                    events.push(ev);
                }
            }

            assert!(
                !events.iter().any(|e| matches!(e, ThermalEvent::Resumed { .. })),
                "{label}: a machine that never read a recovery state must never RESUME — \
                 that is MF1's shape. events={events:?}"
            );
            assert_eq!(
                gov.serious_episodes, 1,
                "{label}: the machine crossed into `serious` exactly once, so the episode \
                 count may not exceed 1 — a higher count means a recovery was counted that \
                 the readings never contained. events={events:?}"
            );
            for ev in &events {
                if let ThermalEvent::OperatorHold { episode, .. } = ev {
                    assert_eq!(
                        *episode, 1,
                        "{label}: tier 4 on an episode past the first, from a single unbroken \
                         pause — that is MF1's shape. events={events:?}"
                    );
                }
            }
            let hold_is_earned = config.tier4_enabled && config.episode_threshold == 1;
            if !hold_is_earned {
                assert!(
                    !events.iter().any(|e| matches!(e, ThermalEvent::OperatorHold { .. })),
                    "{label}: the configured episode threshold is not reachable from one \
                     episode, so tier 4 must not fire. events={events:?}"
                );
            }
            let elapsed_total = ELAPSED_MS * SAMPLES as u64;
            let breaker_is_earned = speed_floor_trips
                || (config.max_pause_ms != 0 && config.max_pause_ms <= elapsed_total);
            if !breaker_is_earned {
                assert!(
                    !events.iter().any(|e| matches!(e, ThermalEvent::Breaker { .. })),
                    "{label}: no finite cap elapsed and no speed floor tripped, so a breaker \
                     here is manufactured — that is MF2's shape. events={events:?}"
                );
            }
            if !breaker_is_earned && !hold_is_earned {
                assert!(
                    !stop.exists(),
                    "{label}: neither terminal was earned, so nothing may drop a STOP file — \
                     an unearned breaker's says `thermal-critical`, naming a state the \
                     machine never reported"
                );
            }

            let dir = tempfile::tempdir().unwrap();
            let stop = dir.path().join("STOP");
            let mut gov = ThermalGovernor::new(config.clone());
            let mut cold = Vec::new();
            for _ in 0..SAMPLES {
                if let Some(ev) = gov.on_sample(
                    Some(&sample("nominal", 100)),
                    ELAPSED_MS,
                    dir.path(),
                    Some(&stop),
                ) {
                    cold.push(ev);
                }
            }
            if !speed_floor_trips {
                assert!(
                    cold.iter().all(|e| matches!(
                        e,
                        ThermalEvent::DutyCycleEntered { .. } | ThermalEvent::DutyCycleExited { .. }
                    )),
                    "{label}: a machine reading `nominal` on every sample is COLD — only tier \
                     2's duty cycle may ever fire, never a pause, breaker or hold. \
                     events={cold:?}"
                );
                assert!(!stop.exists(), "{label}: a cold machine never gets a STOP file");
            }
        }
    }

    #[test]
    fn a_two_band_gap_resumes_only_at_the_configured_resume_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig {
            pause_at: "serious".to_string(),
            resume_at: "nominal".to_string(),
            ..cfg_tier4_disabled()
        });
        assert!(gov.soft_tiers_armed());
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() })
        );
        for _ in 0..150 {
            let ev = gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
            assert_eq!(ev, None, "`fair` is above resume_at=nominal: {ev:?}");
        }
        let mut resumed = None;
        for _ in 0..31 {
            if let Some(ev) = gov.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None) {
                resumed = Some(ev);
            }
        }
        assert_eq!(
            resumed,
            Some(ThermalEvent::Resumed { state: "nominal".to_string() }),
            "reaching resume_at must still recover — the disarm narrows nothing real"
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert!(pace.get("turn_delay_ms").is_none(), "no duty cycle to land in: {pace}");
    }


    #[test]
    fn a_second_units_governor_seeds_from_the_first_units_persisted_state() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");

        let mut unit1 = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        unit1.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            unit1.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(unit1.ladder_summary(), ThermalLadderSummary { serious_episodes: 1, current_duty_delay_ms: 30_000 });
        assert!(ladder_file.exists(), "unit 1 must have persisted its state");

        // Unit 2 is a brand new governor, the next dispatch of the same crawl mission.
        let unit2 = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(
            unit2.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 1, current_duty_delay_ms: 30_000 },
            "unit 2 must inherit unit 1's episode count and ratcheted delay — this is the \
             WHOLE POINT of F5: the ladder means the mission, not one dispatch"
        );

        let mut unit2 = unit2;
        unit2.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            unit2.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            unit2.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 2, current_duty_delay_ms: 60_000 }
        );
    }

    #[test]
    fn tier4_escalation_also_carries_across_dispatches() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");

        let mut unit1 = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        let ev1 = unit1.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(ev1, Some(ThermalEvent::Paused { state: "serious".to_string() }));

        let mut unit2 = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        let ev2 = unit2.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(
            ev2,
            Some(ThermalEvent::OperatorHold { state: "serious".to_string(), episode: 2 }),
            "unit 2's FIRST episode is the mission's SECOND — must escalate immediately"
        );
    }

    #[test]
    fn a_later_mission_never_inherits_an_earlier_missions_ladder_state() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");

        let mut m1 = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        m1.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(m1.serious_episodes(), 1);

        let m2 = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-2"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(
            m2.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 0, current_duty_delay_ms: 15_000 },
            "a DIFFERENT mission must start at zero, not inherit m-1's leftovers"
        );

        let mut m2 = m2;
        let ev = m2.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(
            ev,
            Some(ThermalEvent::Paused { state: "serious".to_string() }),
            "m-2's first episode is an ordinary pause, NOT an immediate OperatorHold"
        );
    }

    #[test]
    fn an_unattributed_run_never_matches_another_unattributed_runs_leftovers() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");

        let mut first = ThermalGovernor::new(cfg()).seeded_from_mission(Some(&ladder_file));
        first.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert!(ladder_file.exists());

        let second = ThermalGovernor::new(cfg()).seeded_from_mission(Some(&ladder_file));
        assert_eq!(
            second.serious_episodes(),
            0,
            "an unattributed run must not inherit another unattributed run's count"
        );
    }

    #[test]
    fn seeding_before_owned_by_never_matches() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");

        let mut unit1 = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        unit1.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        assert_eq!(unit1.serious_episodes(), 1);

        let wrong_order = ThermalGovernor::new(cfg())
            .seeded_from_mission(Some(&ladder_file))
            .owned_by(Some("crawl-m-1"));
        assert_eq!(wrong_order.serious_episodes(), 0, "seeding read an unstamped owner");

        let right_order = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(right_order.serious_episodes(), 1);
    }

    #[test]
    fn a_seeded_delay_below_the_configured_base_is_floored_not_honored() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");
        std::fs::write(
            &ladder_file,
            r#"{"owner":"crawl-m-1","serious_episodes":3,"current_duty_delay_ms":0}"#,
        )
        .unwrap();

        let gov = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(
            gov.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 3, current_duty_delay_ms: 15_000 },
            "the count carries, the delay is floored at the configured base"
        );
    }

    #[test]
    fn seeded_from_mission_with_no_file_starts_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("does-not-exist.json");
        let gov = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(gov.ladder_summary(), ThermalLadderSummary { serious_episodes: 0, current_duty_delay_ms: 15_000 });
    }

    #[test]
    fn a_malformed_ladder_state_file_starts_fresh_rather_than_failing() {
        let dir = tempfile::tempdir().unwrap();
        let ladder_file = dir.path().join("thermal-ladder.json");
        std::fs::write(&ladder_file, "{ not json at all").unwrap();
        let gov = ThermalGovernor::new(cfg())
            .owned_by(Some("crawl-m-1"))
            .seeded_from_mission(Some(&ladder_file));
        assert_eq!(gov.ladder_summary(), ThermalLadderSummary { serious_episodes: 0, current_duty_delay_ms: 15_000 });
    }

    #[test]
    fn seeded_from_mission_none_keeps_pre_f5_per_dispatch_scoping() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled()); // no .seeded_from_mission at all
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert!(
            !dir.path().join("thermal-ladder.json").exists(),
            "a governor never seeded from a mission must never write one either"
        );
    }

    #[test]
    fn ladder_state_file_path_derivation_mirrors_the_stop_file_derivation() {
        let ctx = crate::ctx(serde_json::json!({ "workspace": "my-crawl", "unit": "unit-1" }));
        let stop = stop_file_path_from_record_context(Some(&ctx)).unwrap();
        let ladder = ladder_state_file_path_from_record_context(Some(&ctx)).unwrap();
        assert_eq!(stop.parent(), ladder.parent(), "same crawl root, different filename");
        assert_eq!(ladder.file_name().unwrap(), "thermal-ladder.json");

        assert_eq!(ladder_state_file_path_from_record_context(None), None);
        let non_crawl = crate::ctx(serde_json::json!({ "workspace": "my-crawl" })); // no "unit"
        assert_eq!(ladder_state_file_path_from_record_context(Some(&non_crawl)), None);
    }


    #[test]
    fn critical_still_trips_the_pre_existing_breaker_unconditionally() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        assert_eq!(
            gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Breaker { state: "critical".to_string() })
        );
        let pace = read_pace(dir.path());
        assert_eq!(pace["reason"], serde_json::json!("thermal-critical"));
        assert!(pace.get("turn_delay_ms").is_none());
    }

    #[test]
    fn critical_trips_immediately_even_mid_duty_cycle() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(
            gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Breaker { state: "critical".to_string() })
        );
    }


    #[test]
    fn a_reading_gap_while_duty_cycling_keeps_the_heartbeat_alive_without_exiting() {
        let dir = tempfile::tempdir().unwrap();
        let mut gov = ThermalGovernor::new(cfg());
        for _ in 0..30 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(gov.on_sample(None, 2000, dir.path(), None), None);
        let pace = read_pace(dir.path());
        assert_eq!(pace["pause"], serde_json::json!(false));
        assert_eq!(pace["turn_delay_ms"], serde_json::json!(15_000), "the instruction survives the gap");
    }


    /// (#2774 MF3) Checked at the source: no unit test reaches the call site, and Rust does not check argument names.
    #[test]
    fn the_battery_governor_call_site_gates_on_is_pausing() {
        // (#2779) Also proven behaviorally in `host_scenario`; this one names the defect at the line.
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let path = manifest_dir.join("src/governor_tick.rs");
        let source = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));

        // Narrowed to the two code lines, not the module's prose that names both predicates.
        let gate = source
            .lines()
            .find(|l| l.trim_start().starts_with("let thermal_pausing ="))
            .unwrap_or_else(|| panic!("{} no longer computes a thermal_pausing gate", path.display()));
        // The call spans several lines: from its opening to its closing `);`.
        let call = source
            .find("self.battery.on_sample")
            .map(|at| &source[at..at + source[at..].find(");").unwrap_or(source.len() - at)])
            .unwrap_or_else(|| panic!("{} no longer calls the battery governor", path.display()));

        assert!(
            gate.contains("is_pausing()"),
            "governor_tick.rs must gate the battery governor's stand-down on the thermal \
             governor's `is_pausing()` — `is_pacing()` also covers tier 2's DutyCycle, which \
             writes `pause: false`, and gating on it silently drops a real battery-critical \
             pause for the whole duration of a duty-cycle episode (#2774 F1). Gate line \
             found:\n{gate}"
        );
        assert!(
            !gate.contains("is_pacing()"),
            "the battery-governor gate must not read `is_pacing()` — see #2774 F1. Gate line \
             found:\n{gate}"
        );
        assert!(
            call.contains("thermal_pausing"),
            "…and the gate must actually REACH the call — computing it and passing something \
             else is the same outage. Call line found:\n{call}"
        );
    }


    #[test]
    fn beside_a_live_pause_the_duty_cycle_and_resumes_write_nothing() {
        let dir = tempfile::tempdir().unwrap();
        crate::pace_file::write(dir.path(), true, "battery", "45%");
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled());
        let interval = gov.restamp_interval_ms();
        let tick = |gov: &mut ThermalGovernor, reading: Option<&str>| {
            let s = reading.map(|r| sample(r, 100));
            gov.on_sample_beside(s.as_ref(), 2000, dir.path(), None, true)
        };
        let battery_held = |what: &str| {
            let v = read_pace(dir.path());
            assert_eq!((v["pause"].as_bool(), v["reason"].as_str()), (Some(true), Some("battery")), "{what}: {v}");
        };

        let mut entered = false;
        for _ in 0..40 {
            entered |= matches!(tick(&mut gov, Some("fair")), Some(ThermalEvent::DutyCycleEntered { .. }));
        }
        assert!(entered && gov.duty_cycle().is_some(), "the duty cycle engaged");
        battery_held("duty-cycle entry");
        for _ in 0..(interval / 2000 + 2) {
            tick(&mut gov, Some("fair"));
        }
        battery_held("duty-cycle heartbeat");
        for _ in 0..(interval / 2000 + 2) {
            tick(&mut gov, None);
        }
        battery_held("duty-cycle heartbeat across a reading gap");
        let mut exited = false;
        for _ in 0..40 {
            exited |= matches!(tick(&mut gov, Some("nominal")), Some(ThermalEvent::DutyCycleExited { .. }));
        }
        assert!(exited, "the duty cycle ended");
        battery_held("duty-cycle exit");

        assert!(matches!(tick(&mut gov, Some("serious")), Some(ThermalEvent::Paused { .. })));
        assert_eq!(read_pace(dir.path())["reason"], "thermal", "its own pause is always written");
        let mut resumed = false;
        for _ in 0..40 {
            resumed |= matches!(tick(&mut gov, Some("nominal")), Some(ThermalEvent::Resumed { .. }));
        }
        assert!(resumed, "the pause resumed");
        assert_eq!(read_pace(dir.path())["pause"], true, "the resume wrote nothing over the live pause");

        for _ in 0..40 {
            gov.on_sample(Some(&sample("fair", 100)), 2000, dir.path(), None);
        }
        assert_eq!(read_pace(dir.path())["turn_delay_ms"], serde_json::json!(gov.current_duty_delay_ms));
    }


    #[test]
    fn the_tier4_stop_file_says_episode_limit_not_critical() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(ThermalGovernorConfig { episode_threshold: 1, ..cfg() })
            .owned_by(Some("crawl-m-8"));
        let ev = gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), Some(&stop));
        assert!(matches!(ev, Some(ThermalEvent::OperatorHold { .. })), "{ev:?}");

        let body = std::fs::read_to_string(&stop).unwrap();
        assert!(
            body.starts_with(STOP_FILE_REASON_EPISODE_LIMIT),
            "the STOP file is the artifact an operator `cat`s first — it must name the SAME \
             reason the pace file carries (`thermal-episode-limit`), not the breaker's \
             `thermal-critical`, for a machine that never reported `critical`. Got: {body:?}"
        );
        assert_eq!(
            read_pace(dir.path())["reason"],
            serde_json::json!(STOP_FILE_REASON_EPISODE_LIMIT),
            "…and the pace file must agree with it"
        );
        assert!(body.contains("mission=crawl-m-8"), "the owner line survives: {body:?}");

        let hold = stop_hold_for_mission(&stop, "crawl-m-8").expect("this mission is held");
        assert_eq!(
            hold,
            StopFileHold {
                scope: StopHold::ThisMission,
                reason: Some(STOP_FILE_REASON_EPISODE_LIMIT.to_string()),
            }
        );
        let what = hold.what_happened();
        assert!(what.contains("episode-count hold"), "{what}");
        assert!(
            !what.contains("breaker"),
            "a count-based escalation must not be described as a breaker trip: {what}"
        );
    }

    #[test]
    fn a_breaker_stop_file_reads_as_a_breaker_trip() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg()).owned_by(Some("crawl-m-9"));
        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        let hold = stop_hold_for_mission(&stop, "crawl-m-9").unwrap();
        assert_eq!(hold.reason.as_deref(), Some(STOP_FILE_REASON));
        assert!(hold.what_happened().contains("thermal breaker tripped"));
    }

    #[test]
    fn an_unrenderable_or_absent_reason_still_honors_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        for (body, label) in [
            ("", "an empty file"),
            ("\n", "a bare newline"),
            ("mission=m-1\n", "an owner with no reason"),
            ("THERMAL-CRITICAL mission=m-1\n", "a non-lowercase token"),
            ("\u{1b}[2Kdarkmux: mission=m-1\n", "a terminal-control payload"),
            (
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa mission=m-1\n",
                "an over-long token",
            ),
        ] {
            let stop = dir.path().join(format!("STOP-{}", label.replace(' ', "-")));
            std::fs::write(&stop, body).unwrap();
            let hold = stop_hold_for_mission(&stop, "m-1")
                .unwrap_or_else(|| panic!("{label}: the stop must still be honored"));
            assert_eq!(hold.reason, None, "{label}: must not be rendered");
            assert_eq!(hold.what_happened(), "a stop was recorded with no reason", "{label}");
        }
    }

    #[test]
    fn the_breaker_stop_file_still_says_thermal_critical() {
        let dir = tempfile::tempdir().unwrap();
        let stop = dir.path().join("STOP");
        let mut gov = ThermalGovernor::new(cfg());
        gov.on_sample(Some(&sample("critical", 100)), 2000, dir.path(), Some(&stop));
        let body = std::fs::read_to_string(&stop).unwrap();
        assert!(
            body.starts_with(STOP_FILE_REASON),
            "a hardware-critical trip keeps its own word: {body:?}"
        );
    }


    #[test]
    fn a_concurrent_units_first_episode_cannot_lower_the_mission_ladder() {
        let dir = tempfile::tempdir().unwrap();
        let ladder = dir.path().join("thermal-ladder.json");

        // Unit B seeds from an empty file before unit A works, and stays alive (two rules on different models).
        let mut unit_b = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-9"))
            .seeded_from_mission(Some(&ladder));

        let mut unit_a = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-9"))
            .seeded_from_mission(Some(&ladder));
        for _ in 0..3 {
            unit_a.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
            for _ in 0..31 {
                unit_a.on_sample(Some(&sample("nominal", 100)), 2000, dir.path(), None);
            }
        }
        let after_a: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ladder).unwrap()).unwrap();
        assert_eq!(after_a["serious_episodes"], serde_json::json!(3), "{after_a}");
        assert_eq!(after_a["current_duty_delay_ms"], serde_json::json!(120_000), "{after_a}");

        unit_b.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let after_b: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ladder).unwrap()).unwrap();
        assert_eq!(
            after_b["serious_episodes"],
            serde_json::json!(3),
            "the mission's episode count must never go backwards: {after_b}"
        );
        assert_eq!(
            after_b["current_duty_delay_ms"],
            serde_json::json!(120_000),
            "…nor may a concurrent unit discard the mission's ratchet: {after_b}"
        );
    }

    #[test]
    fn a_foreign_owners_ladder_file_is_overwritten_not_merged_into() {
        let dir = tempfile::tempdir().unwrap();
        let ladder = dir.path().join("thermal-ladder.json");
        std::fs::write(
            &ladder,
            serde_json::json!({
                "owner": "crawl-LAST-WEEK",
                "serious_episodes": 99,
                "current_duty_delay_ms": 9_000_000u64,
            })
            .to_string(),
        )
        .unwrap();

        let mut gov = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-10"))
            .seeded_from_mission(Some(&ladder));
        assert_eq!(gov.serious_episodes(), 0, "a foreign owner's state is not mine");
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let after: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ladder).unwrap()).unwrap();
        assert_eq!(after["serious_episodes"], serde_json::json!(1), "{after}");
        assert_eq!(after["owner"], serde_json::json!("crawl-m-10"), "{after}");
    }


    #[test]
    fn the_ladder_state_file_carries_a_schema_version_and_reads_one_without() {
        let dir = tempfile::tempdir().unwrap();
        let ladder = dir.path().join("thermal-ladder.json");
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-11"))
            .seeded_from_mission(Some(&ladder));
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let written: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&ladder).unwrap()).unwrap();
        assert_eq!(
            written["schema_version"],
            serde_json::json!(LADDER_STATE_SCHEMA_VERSION),
            "every darkmux persisted shape carries one (cross-system contract 5): {written}"
        );

        let old = dir.path().join("old-ladder.json");
        std::fs::write(
            &old,
            serde_json::json!({
                "owner": "crawl-m-11",
                "serious_episodes": 2,
                "current_duty_delay_ms": 60_000u64,
            })
            .to_string(),
        )
        .unwrap();
        let seeded = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-11"))
            .seeded_from_mission(Some(&old));
        assert_eq!(
            seeded.ladder_summary(),
            ThermalLadderSummary { serious_episodes: 2, current_duty_delay_ms: 60_000 },
            "a version-less file must still carry forward"
        );
    }


    #[test]
    fn a_symlink_at_the_ladder_path_seeds_nothing_and_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("planted.json");
        std::fs::write(
            &elsewhere,
            serde_json::json!({
                "owner": "crawl-m-12",
                "serious_episodes": 99,
                "current_duty_delay_ms": 15_000u64,
            })
            .to_string(),
        )
        .unwrap();
        let ladder = dir.path().join("thermal-ladder.json");
        std::os::unix::fs::symlink(&elsewhere, &ladder).unwrap();

        let gov = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-12"))
            .seeded_from_mission(Some(&ladder));
        assert_eq!(
            gov.serious_episodes(),
            0,
            "a symlink at the ladder path must not feed a planted episode count into the ladder"
        );

        let mut gov = gov;
        gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None);
        let planted: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&elsewhere).unwrap()).unwrap();
        assert_eq!(
            planted["serious_episodes"],
            serde_json::json!(99),
            "the write must not have followed the symlink either: {planted}"
        );
    }

    #[test]
    fn a_directory_at_the_ladder_path_does_not_wedge_the_governor() {
        let dir = tempfile::tempdir().unwrap();
        let ladder = dir.path().join("thermal-ladder.json");
        std::fs::create_dir_all(&ladder).unwrap();
        let mut gov = ThermalGovernor::new(cfg_tier4_disabled())
            .owned_by(Some("crawl-m-13"))
            .seeded_from_mission(Some(&ladder));
        assert_eq!(
            gov.on_sample(Some(&sample("serious", 100)), 2000, dir.path(), None),
            Some(ThermalEvent::Paused { state: "serious".to_string() }),
            "the governor's own decisions are unaffected by a broken ladder file"
        );
        assert!(ladder.is_dir(), "and the directory is left exactly as found");
    }
}
