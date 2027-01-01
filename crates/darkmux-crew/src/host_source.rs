//! (#2779) The source facade the thermal and battery probes resolve through, so the escalation ladder is
//! testable on simulated hardware. A scripted source is announced on every surface, never faked silently.

use crate::host_probe::{battery, thermal, BatterySample, ThermalSample};
use darkmux_flow::FlowAction;
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Both halves are independently absent, as the real probes are.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostReading {
    pub thermal: Option<ThermalSample>,
    pub battery: Option<BatterySample>,
}

/// `Send + Sync`: the resolved source is a process-wide `&'static` read from several threads.
pub trait HostSource: Send + Sync {
    /// The reading as of the source's CURRENT position. Never advances.
    fn read(&self) -> HostReading;

    /// A no-op for every source that reads real hardware.
    fn advance(&self, _elapsed_ms: u64) {}
}

/// (#2779) A simulated source proves the LADDER, never that an IOKit reading is interpreted correctly.
pub struct RealSource;

impl HostSource for RealSource {
    fn read(&self) -> HostReading {
        HostReading { thermal: thermal::sample(), battery: battery::sample() }
    }
}


/// `state` is NOT validated, so a scenario can pin how an unrecognized state is handled.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ScriptedThermal {
    pub state: String,
    /// Defaults to 100, "no cap recorded", what a cool machine reports.
    #[serde(default = "no_cap_recorded")]
    pub cpu_speed_limit_pct: u64,
}

fn no_cap_recorded() -> u64 {
    100
}

/// Only `charge_pct` is required; the rest default to a discharging laptop with no estimate.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ScriptedBattery {
    pub charge_pct: u8,
    #[serde(default)]
    pub on_ac: bool,
    #[serde(default)]
    pub charging: bool,
    /// IOPS `Is Charged`; absent means the source did not say.
    #[serde(default)]
    pub fully_charged: Option<bool>,
    /// IOPS `Current` in milliamps, signed; absent means the source did not say.
    #[serde(default)]
    pub current_ma: Option<i64>,
    #[serde(default)]
    pub minutes_to_empty: Option<u32>,
}

/// An ABSENT `thermal` or `battery` is the `None` reading itself, not a field to default.
/// Unknown fields (`note`) are tolerated so a fixture can explain itself.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct ScenarioFrame {
    /// Must be > 0: a zero-length frame is unreachable and almost always a typo.
    pub hold_ms: u64,
    #[serde(default)]
    pub thermal: Option<ScriptedThermal>,
    #[serde(default)]
    pub battery: Option<ScriptedBattery>,
    #[serde(default)]
    pub note: Option<String>,
}

impl ScenarioFrame {
    fn reading(&self) -> HostReading {
        HostReading {
            thermal: self.thermal.as_ref().map(|t| ThermalSample {
                state: t.state.clone(),
                cpu_speed_limit_pct: t.cpu_speed_limit_pct,
            }),
            battery: self.battery.as_ref().map(|b| BatterySample {
                charge_pct: b.charge_pct,
                on_ac: b.on_ac,
                charging: b.charging,
                state: battery::charge_state_from(b.on_ac, b.charging, b.fully_charged, b.current_ma),
                minutes_to_empty: b.minutes_to_empty,
            }),
        }
    }
}

/// Errors name the 1-based LINE; an EMPTY document is an error, since it reads like a truncated write.
pub fn parse_scenario(text: &str) -> Result<Vec<ScenarioFrame>, String> {
    let mut frames = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let frame: ScenarioFrame = serde_json::from_str(line)
            .map_err(|e| format!("line {}: {e}", i + 1))?;
        if frame.hold_ms == 0 {
            return Err(format!("line {}: hold_ms must be > 0 (a zero-length frame is never read)", i + 1));
        }
        frames.push(frame);
    }
    if frames.is_empty() {
        return Err("no frames (an empty scenario would silently read as `None` forever)".to_string());
    }
    Ok(frames)
}

/// Past the last frame, the last frame holds forever: a scenario describes a condition, not a run's length.
pub struct ScriptedSource {
    frames: Vec<ScenarioFrame>,
    /// Cumulative end time of each frame, so a lookup is one scan over a
    /// handful of entries rather than a running fold.
    ends_ms: Vec<u64>,
    now_ms: AtomicU64,
    path: PathBuf,
}

impl ScriptedSource {
    /// `path` is carried only for provenance messages.
    pub fn new(frames: Vec<ScenarioFrame>, path: PathBuf) -> Self {
        let mut ends_ms = Vec::with_capacity(frames.len());
        let mut acc = 0u64;
        for f in &frames {
            acc = acc.saturating_add(f.hold_ms);
            ends_ms.push(acc);
        }
        Self { frames, ends_ms, now_ms: AtomicU64::new(0), path }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let frames = parse_scenario(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self::new(frames, path.to_path_buf()))
    }

    /// The simulated clock's current position, in ms since the first tick.
    pub fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::SeqCst)
    }

    /// The point past which the last frame holds forever.
    pub fn span_ms(&self) -> u64 {
        self.ends_ms.last().copied().unwrap_or(0)
    }

    /// Never `None`: the constructor is only fed [`parse_scenario`]'s non-empty output.
    fn frame_at(&self, sim_ms: u64) -> &ScenarioFrame {
        for (i, end) in self.ends_ms.iter().enumerate() {
            if sim_ms < *end {
                return &self.frames[i];
            }
        }
        // Past the end: the last frame holds. `frames` is never empty.
        &self.frames[self.frames.len() - 1]
    }
}

impl HostSource for ScriptedSource {
    fn read(&self) -> HostReading {
        self.frame_at(self.now_ms()).reading()
    }

    fn advance(&self, elapsed_ms: u64) {
        self.now_ms.fetch_add(elapsed_ms, Ordering::SeqCst);
    }
}

impl std::fmt::Debug for ScriptedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScriptedSource")
            .field("path", &self.path)
            .field("frames", &self.frames.len())
            .field("span_ms", &self.span_ms())
            .finish()
    }
}


/// Every provenance surface renders off this one value, so they cannot disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Provenance {
    Real,
    /// A scenario file is driving the thermal + battery readings.
    Scripted { path: String, frames: usize, span_ms: u64 },
    /// A scenario was NAMED and could not load: the process reads real hardware and says so.
    ScriptedUnavailable { path: String, error: String },
}

impl Provenance {
    /// `true` when the readings are NOT this machine's.
    pub fn is_simulated(&self) -> bool {
        matches!(self, Provenance::Scripted { .. })
    }

    /// The scenario path, when one is actually driving the readings.
    pub fn simulated_path(&self) -> Option<&str> {
        match self {
            Provenance::Scripted { path, .. } => Some(path.as_str()),
            _ => None,
        }
    }

    /// Rendered verbatim by `darkmux doctor` and the dispatch's sampler-start warning; `None` when real.
    pub fn warning(&self) -> Option<String> {
        match self {
            Provenance::Real => None,
            Provenance::Scripted { path, frames, span_ms } => Some(format!(
                "SIMULATED host readings — thermal and battery come from the scenario file \
                 {path} ({frames} frames, {span_ms}ms of simulated time), NOT from this \
                 machine. The governor is pacing against a fiction. Unset \
                 DARKMUX_HOST_SOURCE_SCRIPT to read real hardware."
            )),
            Provenance::ScriptedUnavailable { path, error } => Some(format!(
                "DARKMUX_HOST_SOURCE_SCRIPT names {path}, which could not be loaded ({error}) \
                 — reading REAL hardware instead. Nothing is simulated; fix the path or unset \
                 the variable."
            )),
        }
    }
}

struct Resolved {
    source: Box<dyn HostSource>,
    provenance: Provenance,
}

fn resolved() -> &'static Resolved {
    static CELL: OnceLock<Resolved> = OnceLock::new();
    CELL.get_or_init(|| {
        let Some(path) = darkmux_types::config_access::host_source_script() else {
            return Resolved { source: Box::new(RealSource), provenance: Provenance::Real };
        };
        match ScriptedSource::load(&path) {
            Ok(s) => {
                let provenance = Provenance::Scripted {
                    path: path.display().to_string(),
                    frames: s.frames.len(),
                    span_ms: s.span_ms(),
                };
                Resolved { source: Box::new(s), provenance }
            }
            Err(error) => Resolved {
                source: Box::new(RealSource),
                provenance: Provenance::ScriptedUnavailable { path: path.display().to_string(), error },
            },
        }
    })
}

/// Resolved ONCE: `env(DARKMUX_HOST_SOURCE_SCRIPT) > real`, through `config_access`.
pub fn current() -> &'static dyn HostSource {
    resolved().source.as_ref()
}

pub fn provenance() -> &'static Provenance {
    &resolved().provenance
}

/// Advance THEN read: the reverse hands every tick the previous reading. `elapsed_ms` must be the
/// probe's measured gap, never a constant (#2779).
pub fn advance_and_read(source: &dyn HostSource, elapsed_ms: u64) -> HostReading {
    source.advance(elapsed_ms);
    source.read()
}

/// Absent (never `false` or `null`) on real hardware, so presence answers the question. The run
/// artifact's `host_window` does the opposite on purpose: `null` on a real run (#2779).
pub fn stamp(payload: &mut darkmux_flow::Payload) {
    stamp_with(provenance(), payload);
}

/// Split from [`stamp`] so a test can drive the `Scripted` branch; the process resolution is always `Real`.
pub fn stamp_with(provenance: &Provenance, payload: &mut darkmux_flow::Payload) {
    if let Some(path) = provenance.simulated_path() {
        payload.attribute_host_source(path);
    }
}

// (#2779) The registry enforces MEMBERSHIP: `audit` proves every watched literal is classified. Whether
// a `Stamped` entry stamps is proven by each builder's `_with` test.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampDuty {
    /// The record carries a host reading, or exists because of one: a scripted source must be named on it.
    Stamped,
    /// The string is the reason, so the next sweep reads the call instead of re-deriving it.
    Exempt(&'static str),
}

/// Known hole: a producer inventing a NEW family name escapes the scan until its prefix is added.
/// The FILE set has no such hole: see [`PRODUCER_SOURCE_PATHS`].
#[cfg(test)]
// flow-action-guard:allow — a prefix the test-only source scanner matches, not an action
const WATCHED_ACTION_PREFIXES: &[&str] = &["machine.", "thermal.", "battery.", "dispatch.rest"];

/// Checked, not trusted: `producer_paths_are_discovered_not_remembered` requires every file with a watched
/// literal to be here or in [`NON_PRODUCER_SOURCE_PATHS`]. A `build.rs` was rejected: it would widen the scan to consumers.
#[cfg(test)]
pub(crate) const PRODUCER_SOURCE_PATHS: &[&str] = &[
    "crates/darkmux-crew/src/dispatch_internal.rs",
    "crates/darkmux-crew/src/host_probe/mod.rs",
    "crates/darkmux-serve/src/host_sampler.rs",
    "crates/darkmux-flow/src/presence_reconciler.rs",
];

/// Files with a watched literal that build no record from a host reading, each with the reason.
#[cfg(test)]
pub(crate) const NON_PRODUCER_SOURCE_PATHS: &[(&str, &str)] = &[
    (
        "crates/darkmux-crew/tests/mock_dispatch_proof.rs",
        "consumer: a live-container proof that reads the flow stream back and matches on \
         `dispatch.rest` and `dispatch.error`; it builds no record",
    ),
    (
        "crates/darkmux-crew/tests/dispatch_boundary.rs",
        "consumer: boundary pins for `dispatch` and its sampler that read the flow stream \
         back and match on `dispatch.rest`, `machine.telemetry` and the thermal actions; \
         it builds no record",
    ),
    (
        "crates/darkmux-flow/src/payload/engine_server.rs",
        "(#3578) declares `EngineServerPayload`; its `machine.engine_server.*` literals are its \
         own tests' wire spellings, and nothing there builds a record",
    ),
    (
        "crates/darkmux-flow/src/action.rs",
        "the action vocabulary itself: every wire string is declared there, and nothing \
         there builds a record",
    ),
    (
        "crates/darkmux-flow/src/lib.rs",
        "consumer: a test asks `hub_stream` which hub stream `FlowAction::MachineTelemetry` \
         rides, and nothing there builds a record",
    ),
    (
        "crates/darkmux-crew/src/host_source.rs",
        "this file — the registry itself. Its literals ARE the table, plus the scanner's own \
         fixtures; scanning it would classify the table as its own producer",
    ),
    (
        "crates/darkmux-flow/src/hub_link_tests.rs",
        "tests for the Redis sink's hub link, in a sibling file; its `machine.telemetry` \
         literal is a fixture record written to a fake hub",
    ),
    (
        "crates/darkmux-flow/src/hub_route.rs",
        "decides which hub stream a record rides (#3210); its `machine.telemetry` \
         literal is a fixture record in its tests, routed, never written",
    ),
    (
        "crates/darkmux-doctor/src/checks_hooks.rs",
        "consumer: the hooks check names `FlowAction::MachineTelemetry` to probe each rule \
         against the telemetry samples darkmux writes (`is_telemetry_sample`), builds nothing",
    ),
    (
        "crates/darkmux-crew/src/records_emitted.rs",
        "consumer: filters a record stream on `action == \"machine.telemetry\"`, builds nothing",
    ),
    (
        "crates/darkmux-serve/src/runs.rs",
        "consumer: the runs board matches on action strings, builds nothing",
    ),
    (
        "crates/darkmux-serve/src/run_lifecycle.rs",
        "consumer: folds a session's records into its run attempts, builds none",
    ),
    (
        "crates/darkmux-serve/src/fleet_window.rs",
        "consumer: holds the hub's records for the fleet readers and matches on actions to keep \
         a payload; its tests build sample records as fixtures, it publishes none",
    ),
    (
        "crates/darkmux-crew/src/dispatch_internal_tests.rs",
        "tests for a scanned producer, in a sibling file rather than behind the `#[cfg(test)]` \
         marker the scanner cuts at",
    ),
    (
        "crates/darkmux-serve/src/lib_tests.rs",
        "tests for the serve daemon, same sibling-file shape",
    ),
    (
        "crates/darkmux-crew/src/envelope.rs",
        "its only watched literal is a `machine.telemetry` fixture inside its own \
         `#[cfg(test)]` module, which the untruncated discovery scan sees and `audit` does \
         not; the envelope builds no flow records",
    ),
    (
        "crates/darkmux-lab/src/lab/stats.rs",
        "consumer (#2855): reads `machine.telemetry` records back out of the flow files to \
         derive a lab run's power figures, builds nothing",
    ),
    (
        "crates/darkmux-lab/src/lab/stats_tests.rs",
        "tests for that consumer, in a sibling file; its literals are fixture records",
    ),
];

/// Every action in the scanned sources whose payload can carry or be caused by a host reading.
pub const HOST_READING_ACTIONS: &[(FlowAction, StampDuty)] = &[
    // Machine-scoped: these ride the fleet stream to ANOTHER machine's lens.
    (FlowAction::MachineTelemetry, StampDuty::Stamped),
    (FlowAction::MachineThermal, StampDuty::Stamped),
    (FlowAction::MachineBattery, StampDuty::Stamped),
    (
        FlowAction::MachineBatteryHealth,
        StampDuty::Exempt(
            "battery::health() reads IOKit unconditionally and never consults host_source, on \
             macOS and on every other target — there is no simulated reading to name, and \
             stamping would label a real one. Pinned by \
             `the_probes_the_facade_substitutes_never_read_the_facade_themselves`",
        ),
    ),
    (
        FlowAction::MachineOnline,
        StampDuty::Exempt(
            "presence edge from darkmux-flow's reconciler: `payload: None`, so there is no \
             reading in it and nothing to stamp. Emitted from a crate with no host source at all",
        ),
    ),
    (
        FlowAction::MachineOffline,
        StampDuty::Exempt("presence edge, same shape as machine.online"),
    ),
    (
        FlowAction::MachineEngineServerStart,
        StampDuty::Exempt(
            "(#3578) darkmux started LM Studio's own server for a dispatch: the payload is the \
             engine, port, command and how long it took, no host reading, and the record exists \
             because LM Studio reported its server off, never because of a host reading",
        ),
    ),
    (
        FlowAction::MachineEngineServerError,
        StampDuty::Exempt("(#3578) that start failed: same shape as machine.engine_server.start"),
    ),
    // ── dispatch-scoped: session records, but the reading in them is this
    // machine's, and two of them are Warn.
    (FlowAction::DispatchRest, StampDuty::Stamped),
    (FlowAction::ThermalStopUnresolved, StampDuty::Stamped),
    (FlowAction::ThermalTier5Eject, StampDuty::Stamped),
    (FlowAction::ThermalTier5EjectFailed, StampDuty::Stamped),
    (FlowAction::BatteryPauseUnsupported, StampDuty::Stamped),
];

#[cfg(test)]
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HostReadingAudit {
    /// Watched literals [`HOST_READING_ACTIONS`] does not classify: a producer nobody decided about.
    pub unclassified: Vec<String>,
    /// Classified actions no scanned source emits any more.
    pub stale: Vec<&'static str>,
}

/// The one scanner [`audit`] and file discovery share. It misses an action ASSEMBLED rather than written
/// (`format!`, `concat!`) and any line starting with `*`; literals are the odd segments of a quote split.
#[cfg(test)]
pub(crate) fn watched_action_literals(src: &str) -> Vec<String> {
    // Tests after this marker assert on action strings; a marker that stops matching fails LOUD.
    let body = match src.find("\n#[cfg(test)]\nmod tests") {
        Some(i) => &src[..i],
        None => src,
    };
    watched_action_literals_anywhere(body)
}

/// Discovery scans the whole file: a cut would hide a producer appended below a test module, which
/// is what defeated the first discovery guard (#2779).
#[cfg(test)]
pub(crate) fn watched_action_literals_anywhere(src: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        for (i, segment) in line.split('"').enumerate() {
            if i % 2 == 0 {
                continue;
            }
            if WATCHED_ACTION_PREFIXES.iter().any(|p| segment.starts_with(p))
                && !found.iter().any(|f| f == segment)
            {
                found.push(segment.to_string());
            }
        }
        for wire in flow_action_variants_named(line) {
            if WATCHED_ACTION_PREFIXES.iter().any(|p| wire.starts_with(p)) && !found.iter().any(|f| f == wire) {
                found.push(wire.to_string());
            }
        }
    }
    found
}

/// The wire string of every `FlowAction::<Name>` or `Payload::<Name>` a line names.
#[cfg(test)]
fn flow_action_variants_named(line: &str) -> Vec<&'static str> {
    let mut out = Vec::new();
    for path in ["FlowAction::", "Payload::"] {
        let mut rest = line;
        while let Some(i) = rest.find(path) {
            rest = &rest[i + path.len()..];
            let name_len = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(rest.len());
            let name = &rest[..name_len];
            if let Some(k) = FlowAction::VARIANT_NAMES.iter().position(|n| *n == name) {
                out.push(FlowAction::KNOWN_WIRE[k]);
            }
        }
    }
    out
}

/// `#[cfg(test)]`: only this module's registry test calls it. [`StampDuty`] and [`HOST_READING_ACTIONS`]
/// stay public because `darkmux-serve`'s tests read them.
#[cfg(test)]
pub(crate) fn audit(sources: &[&str]) -> HostReadingAudit {
    let mut found: Vec<String> = Vec::new();
    for src in sources {
        for lit in watched_action_literals(src) {
            if !found.contains(&lit) {
                found.push(lit);
            }
        }
    }
    HostReadingAudit {
        unclassified: found
            .iter()
            .filter(|f| !HOST_READING_ACTIONS.iter().any(|(a, _)| a.as_str() == f.as_str()))
            .cloned()
            .collect(),
        stale: HOST_READING_ACTIONS
            .iter()
            .filter(|(a, _)| !found.iter().any(|f| f == a.as_str()))
            .map(|(a, _)| a.as_str())
            .collect(),
    }
}

#[cfg(test)]
mod producer_registry_tests {
    use super::*;

    /// `include_str!`, so a moved file breaks the BUILD instead of scanning nothing.
    fn producer_sources() -> Vec<&'static str> {
        vec![
            include_str!("dispatch_internal.rs"),
            include_str!("host_probe/mod.rs"),
            include_str!("../../darkmux-serve/src/host_sampler.rs"),
            include_str!("../../darkmux-flow/src/presence_reconciler.rs"),
        ]
    }

    /// Derived at COMPILE time, so it holds wherever the test binary runs.
    fn workspace_root() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("crates/<crate> has a workspace root two levels up")
            .to_path_buf()
    }

    /// Every `.rs` file under the workspace, skipping build output and
    /// vendored trees.
    fn all_rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                if matches!(name.as_ref(), "target" | "node_modules" | ".git") {
                    continue;
                }
                all_rust_sources(&path, out);
            } else if name.ends_with(".rs") {
                out.push(path);
            }
        }
    }

    #[test]
    fn every_host_reading_producer_is_classified_and_every_classification_has_a_producer() {
        let result = audit(&producer_sources());
        assert_eq!(
            result,
            HostReadingAudit::default(),
            "a flow-record action in a watched family is either stamped or exempt, and the \
             decision lives in HOST_READING_ACTIONS. `unclassified` = a producer nobody decided \
             about (add it, with the reason if it is exempt). `stale` = a classification whose \
             producer is gone (remove it, so this table does not rot the way the module doc \
             above did)."
        );
    }

    #[test]
    fn producer_paths_are_discovered_not_remembered() {
        let root = workspace_root();
        let mut files = Vec::new();
        all_rust_sources(&root, &mut files);

        // A walk that found nothing looks exactly like a clean result.
        assert!(
            files.len() > 200,
            "the workspace walk found only {} .rs files under {} — it is not scanning the source \
             tree, and a scan of nothing passes every assertion below",
            files.len(),
            root.display()
        );

        let mut discovered: Vec<String> = Vec::new();
        for path in &files {
            let Ok(text) = std::fs::read_to_string(path) else { continue };
            if watched_action_literals_anywhere(&text).is_empty() {
                continue;
            }
            let rel = path.strip_prefix(&root).unwrap_or(path).to_string_lossy().replace('\\', "/");
            discovered.push(rel);
        }
        discovered.sort();

        let mut classified: Vec<String> = PRODUCER_SOURCE_PATHS
            .iter()
            .map(|p| (*p).to_string())
            .chain(NON_PRODUCER_SOURCE_PATHS.iter().map(|(p, _)| (*p).to_string()))
            .collect();
        classified.sort();

        assert_eq!(
            discovered, classified,
            "every workspace file containing a watched action literal must be classified. A file \
             in `discovered` but not `classified` is the MF1 failure: it is unscanned, so any \
             record it builds ships unstamped with a green suite — add it to \
             PRODUCER_SOURCE_PATHS (and to `producer_sources()`), or to NON_PRODUCER_SOURCE_PATHS \
             with the reason. A file in `classified` but not `discovered` no longer has one."
        );
    }

    /// Keeps `producer_sources()` and [`PRODUCER_SOURCE_PATHS`] one list, so discovery checks what is scanned.
    #[test]
    fn the_included_sources_are_exactly_the_paths_the_discovery_test_guards() {
        let root = workspace_root();
        let included = producer_sources();
        assert_eq!(
            included.len(),
            PRODUCER_SOURCE_PATHS.len(),
            "producer_sources() and PRODUCER_SOURCE_PATHS must name the same files"
        );
        for (path, text) in PRODUCER_SOURCE_PATHS.iter().zip(included) {
            let on_disk = std::fs::read_to_string(root.join(path))
                .unwrap_or_else(|e| panic!("{path} must exist and be readable: {e}"));
            assert_eq!(
                on_disk, text,
                "{path} is not the file `producer_sources()` includes at that position — the two \
                 lists have drifted, in order or in content"
            );
        }
    }

    /// `machine.battery_health` is `Exempt` only while `battery::health()` never reads the facade; a
    /// builder test cannot observe that, a source check can.
    #[test]
    fn the_probes_the_facade_substitutes_never_read_the_facade_themselves() {
        for (name, src, probe) in [
            ("host_probe/battery.rs", include_str!("host_probe/battery.rs"), "pub fn health() -> Option<BatteryHealth>"),
            ("host_probe/thermal.rs", include_str!("host_probe/thermal.rs"), "pub fn sample() -> Option<ThermalSample>"),
        ] {
            // Why: #3142.
            assert!(src.contains(probe), "{name} no longer holds `{probe}`: read the file that does");
            assert!(
                !src.contains("host_source"),
                "{name} must not reference `host_source`: the facade substitutes these probes \
                 from OUTSIDE, and a probe reading the facade back inverts that. For battery.rs \
                 specifically, `machine.battery_health`'s Exempt classification rests on \
                 `health()` being an unconditional IOKit read — if that changed, the record now \
                 needs a stamp and the registry entry is a lie."
            );
        }
    }

    /// A rule that matches nothing looks like a clean result, so pin the floor.
    #[test]
    fn the_scan_reaches_the_records_the_sweep_was_about() {
        let sources = producer_sources();
        let found_but_removed_from_the_table: Vec<&str> = ["machine.battery", "machine.thermal"]
            .into_iter()
            .filter(|a| audit(&sources).stale.contains(a))
            .collect();
        assert!(
            found_but_removed_from_the_table.is_empty(),
            "these actions must be visible to the scanner in the producing sources, or the \
             registry is guarding nothing: {found_but_removed_from_the_table:?}"
        );
        assert!(
            HOST_READING_ACTIONS.len() >= 10,
            "the enumeration is the deliverable — a shrunken table means a producer was dropped \
             rather than reclassified"
        );
    }

    #[test]
    fn prose_naming_an_action_is_not_a_producer() {
        let src = "// emits \"machine.invented\" when hot\n    /// see \"thermal.invented\"\n";
        assert_eq!(audit(&[src]).unclassified, Vec::<String>::new());
        // …but the same literal in code IS one.
        assert_eq!(
            audit(&["let a = \"machine.invented\";\n"]).unclassified,
            // flow-action-guard:allow — an unknown literal the scanner under test must report
            vec!["machine.invented".to_string()]
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(text: &str) -> Vec<ScenarioFrame> {
        parse_scenario(text).expect("scenario parses")
    }

    #[test]
    fn a_frame_holds_for_its_own_hold_ms_and_the_last_one_holds_forever() {
        let src = ScriptedSource::new(
            frames(
                r#"{"hold_ms": 1000, "thermal": {"state": "nominal"}}
{"hold_ms": 2000, "thermal": {"state": "fair"}}"#,
            ),
            PathBuf::from("<test>"),
        );
        assert_eq!(src.read().thermal.unwrap().state, "nominal");
        src.advance(999);
        assert_eq!(src.read().thermal.unwrap().state, "nominal", "999ms is still inside frame 1");
        src.advance(1);
        assert_eq!(src.read().thermal.unwrap().state, "fair", "1000ms is frame 2's first ms");
        src.advance(2000);
        assert_eq!(src.read().thermal.unwrap().state, "fair", "past the end, the last frame holds");
        src.advance(10_000_000);
        assert_eq!(src.read().thermal.unwrap().state, "fair");
    }

    #[test]
    fn read_does_not_advance_the_cursor() {
        let src = ScriptedSource::new(
            frames(
                r#"{"hold_ms": 100, "thermal": {"state": "nominal"}}
{"hold_ms": 100, "thermal": {"state": "critical"}}"#,
            ),
            PathBuf::from("<test>"),
        );
        for _ in 0..50 {
            assert_eq!(src.read().thermal.unwrap().state, "nominal");
        }
        assert_eq!(src.now_ms(), 0, "the three one-shot call sites must not move the cursor");
    }

    #[test]
    fn an_absent_thermal_key_is_the_none_reading_not_a_default() {
        let src = ScriptedSource::new(
            frames(r#"{"hold_ms": 100, "battery": {"charge_pct": 40}}"#),
            PathBuf::from("<test>"),
        );
        let r = src.read();
        assert!(r.thermal.is_none(), "an absent thermal key is the governor's `None` arm");
        assert_eq!(r.battery.unwrap().charge_pct, 40);
    }

    #[test]
    fn cpu_speed_limit_defaults_to_no_cap_recorded() {
        let src = ScriptedSource::new(
            frames(r#"{"hold_ms": 100, "thermal": {"state": "fair"}}"#),
            PathBuf::from("<test>"),
        );
        assert_eq!(
            src.read().thermal.unwrap().cpu_speed_limit_pct,
            100,
            "100 is `no cap recorded`, what a cool machine reports"
        );
    }

    #[test]
    fn battery_defaults_are_a_discharging_laptop_with_no_estimate() {
        let src = ScriptedSource::new(
            frames(r#"{"hold_ms": 100, "battery": {"charge_pct": 12}}"#),
            PathBuf::from("<test>"),
        );
        let b = src.read().battery.unwrap();
        assert_eq!((b.charge_pct, b.on_ac, b.charging, b.minutes_to_empty), (12, false, false, None));
    }

    #[test]
    fn a_parse_error_names_the_line() {
        let err = parse_scenario("{\"hold_ms\": 1}\nnot json\n").unwrap_err();
        assert!(err.starts_with("line 2:"), "got {err}");
    }

    #[test]
    fn a_zero_length_frame_is_refused() {
        let err = parse_scenario(r#"{"hold_ms": 0, "thermal": {"state": "fair"}}"#).unwrap_err();
        assert!(err.contains("hold_ms must be > 0"), "got {err}");
    }

    #[test]
    fn an_empty_scenario_is_refused_rather_than_reading_none_forever() {
        assert!(parse_scenario("").is_err());
        assert!(parse_scenario("\n\n   \n").is_err());
    }

    #[test]
    fn blank_lines_are_skipped_and_notes_are_tolerated() {
        let f = frames(
            "\n{\"hold_ms\": 5, \"note\": \"why this frame exists\", \"thermal\": {\"state\": \"serious\"}}\n\n",
        );
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].note.as_deref(), Some("why this frame exists"));
    }


    #[test]
    fn a_real_source_says_nothing_and_stamps_nothing() {
        let p = Provenance::Real;
        assert!(!p.is_simulated());
        assert_eq!(p.simulated_path(), None);
        assert_eq!(p.warning(), None);
    }

    #[test]
    fn a_scripted_provenance_names_the_file_and_says_the_readings_are_not_this_machines() {
        let p = Provenance::Scripted { path: "/tmp/hot.jsonl".into(), frames: 4, span_ms: 600_000 };
        assert!(p.is_simulated());
        assert_eq!(p.simulated_path(), Some("/tmp/hot.jsonl"));
        let w = p.warning().expect("a simulated source must never be silent");
        assert!(w.contains("SIMULATED"), "{w}");
        assert!(w.contains("/tmp/hot.jsonl"), "{w}");
        assert!(w.contains("NOT from this"), "{w}");
        assert!(w.contains("DARKMUX_HOST_SOURCE_SCRIPT"), "the remedy must name the knob: {w}");
    }

    #[test]
    fn an_unloadable_scenario_reads_real_hardware_and_says_so() {
        let p = Provenance::ScriptedUnavailable {
            path: "/nope.jsonl".into(),
            error: "No such file or directory (os error 2)".into(),
        };
        assert!(!p.is_simulated(), "a failed load must not read as simulated");
        assert_eq!(p.simulated_path(), None, "nothing may be stamped when nothing is simulated");
        let w = p.warning().expect("a named-but-unloadable scenario must never be silent");
        assert!(w.contains("/nope.jsonl"), "{w}");
        assert!(w.contains("REAL hardware"), "{w}");
    }

    /// A `dispatch.rest` payload to stamp: any host-derived record would do.
    fn rest_payload() -> darkmux_flow::Payload {
        darkmux_flow::Payload::DispatchRest(darkmux_flow::payload::DispatchRestPayload {
            reason: Some("thermal".to_string()),
            state: Some("fair".to_string()),
            ..Default::default()
        })
    }

    #[test]
    fn stamp_is_absent_not_false_when_the_source_is_real() {
        let mut payload = rest_payload();
        stamp_with(&Provenance::Real, &mut payload);
        let json = serde_json::to_value(&payload).unwrap();
        assert!(
            json.get("simulated_host_source").is_none(),
            "a real run must carry no key at all, not `false` and not `null` — its mere \
             PRESENCE is what answers `were these readings real`"
        );

        let mut payload = rest_payload();
        stamp_with(
            &Provenance::ScriptedUnavailable { path: "/nope".into(), error: "boom".into() },
            &mut payload,
        );
        let json = serde_json::to_value(&payload).unwrap();
        assert!(
            json.get("simulated_host_source").is_none(),
            "a scenario that failed to LOAD is reading real hardware, so nothing may be \
             stamped — stamping the path here would mark real readings as simulated"
        );
    }

    #[test]
    fn stamp_names_the_scenario_on_every_simulated_payload() {
        let mut payload = rest_payload();
        stamp_with(
            &Provenance::Scripted { path: "/s.jsonl".into(), frames: 1, span_ms: 1 },
            &mut payload,
        );
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(
            json["simulated_host_source"],
            serde_json::json!("/s.jsonl"),
            "a pacing record made on scripted readings must say so — a flow stream that \
             cannot distinguish a simulated pause from a real one is a flow stream that \
             lies about the machine"
        );
        assert_eq!(json["reason"], serde_json::json!("thermal"), "and must not disturb the rest");
    }

    #[test]
    fn advance_and_read_advances_first_so_a_tick_never_reads_stale() {
        let src = ScriptedSource::new(
            frames(
                r#"{"hold_ms": 1000, "thermal": {"state": "nominal"}}
{"hold_ms": 1000, "thermal": {"state": "serious"}}"#,
            ),
            PathBuf::from("<test>"),
        );
        // A 1000 ms tick lands on frame 2's first ms; reading before advancing would be one tick stale.
        let r = advance_and_read(&src, 1000);
        assert_eq!(r.thermal.unwrap().state, "serious");
    }

    #[test]
    fn advance_and_read_applies_the_elapsed_it_is_given() {
        let src = ScriptedSource::new(
            frames(
                r#"{"hold_ms": 10000, "thermal": {"state": "nominal"}}
{"hold_ms": 10000, "thermal": {"state": "fair"}}"#,
            ),
            PathBuf::from("<test>"),
        );
        // A constant or zero advance would freeze the scenario at frame 1, a permanently cool machine.
        for _ in 0..5 {
            assert_eq!(advance_and_read(&src, 1000).thermal.unwrap().state, "nominal");
        }
        assert_eq!(advance_and_read(&src, 10_000).thermal.unwrap().state, "fair");
        assert_eq!(src.now_ms(), 15_000);
    }

    #[test]
    fn the_host_probe_advances_the_source_by_its_own_measured_interval() {
        // `HostProbe::sample` reads the source through a process-wide `OnceLock`, so only a source check
        // can pin this wiring.
        let src = include_str!("host_probe/mod.rs");
        assert!(
            src.contains("advance_and_read(source, interval_ms)"),
            "HostProbe::sample must advance the scripted clock by its OWN measured gap — a \
             constant, or zero, freezes every scenario at its first frame and reports a \
             permanently cool machine"
        );
    }

    #[test]
    fn load_reports_the_path_in_its_error() {
        let err = ScriptedSource::load(Path::new("/definitely/not/here.jsonl")).unwrap_err();
        assert!(err.contains("/definitely/not/here.jsonl"), "got {err}");
    }
}
