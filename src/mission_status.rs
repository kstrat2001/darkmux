//! `darkmux mission status`: the read-only mission board (#829, #44). The local half reads only durable
//! JSON; peer missions come from the flow stream, best-effort and degrading legibly. Why: #1711.

use anyhow::Result;
use serde::Serialize;
use std::collections::BTreeMap;

use crate::cli_json;
use crate::crew;
use crate::crew::types::{Mission, MissionStatus, Phase, PhaseStatus};
use darkmux_serve::{
    source_state::SourceState, AbandonReason, DispatchSessionEvidence, Run, RunStatus,
};
use darkmux_types::{config_access, style};

/// What kind of inconsistency a [`Drift`] flags. Closed: it is the `kind` a
/// `mission status --json` reader switches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum DriftKind {
    DoneNotFinalized,
    AllPhasesTerminalNoneComplete,
    MissionTerminalLiveStep,
    MissionTerminalOpenPhase,
    PhaseTerminalLiveStep,
    StaleActive,
    RunningPhaseExecutionDead,
    PlannedPhaseNothingAdvances,
}

#[derive(Debug, Clone, PartialEq)]
struct Drift {
    kind: DriftKind,
    detail: String,
    suggest: Vec<String>,
}

struct MissionView<'a> {
    m: &'a Mission,
    total: usize,
    /// A degraded phase is excluded here and counted in `degraded`. Why: #2406.
    complete: usize,
    /// `Complete` on disk; only the envelope's `PhaseOutcome::outcome` says degraded. Why: #2406.
    degraded: usize,
    running: usize,
    planned: usize,
    abandoned: usize,
    drifts: Vec<Drift>,
    /// `None` for a run minted by a path that never prunes, or one older than the report. Why: #2299.
    graph: Option<crew::mission_config::prune::PruneReport>,
}

impl MissionView<'_> {
    /// A degraded phase counts: it is terminal and shipped output. Why: #2406.
    fn done(&self) -> usize {
        self.complete + self.degraded
    }
}

fn is_terminal(s: PhaseStatus) -> bool {
    matches!(s, PhaseStatus::Complete | PhaseStatus::Abandoned)
}

/// Best-effort: no envelope, an unreadable one or an older one yields an empty set, never an error. Why: #2406.
fn degraded_phase_ids(mission_id: &str) -> std::collections::BTreeSet<String> {
    crew::lifecycle::load_envelope(mission_id)
        .ok()
        .flatten()
        .map(|env| {
            env.phases
                .iter()
                .filter(|p| p.outcome == crew::envelope::PhaseOutcomeKind::Degraded)
                .map(|p| p.phase_id.clone())
                .collect()
        })
        .unwrap_or_default()
}

/// Percent-encoded so the URL is well-formed, not resolvable: the daemon still refuses an id
/// outside `is_valid_catalog_id`. Why: #1569, #1593.
pub(crate) fn mission_url(base: &str, id: &str) -> String {
    let encoded: String = id
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("{base}#mission={encoded}")
}

/// Only inside the console, where "`--all`" is a dead end: the advice matches the surface. Why: #1569.
fn panel_all_link(link_base: &str, unlimited: bool) -> Option<String> {
    std::env::var_os("DARKMUX_PANEL")?;
    if unlimited {
        return None;
    }
    Some(format!("{link_base}#lens=console&panel=mission-status&opt.all=all"))
}

/// The resolved daemon address, never the built-in literal: a dead link reads as working. Why: #2765.
pub(crate) fn board_link_base() -> String {
    // In the console, a root-relative base: no host name leaves the machine. Why: #3071.
    if std::env::var_os("DARKMUX_PANEL").is_some() {
        return "/".to_string();
    }
    darkmux_doctor::viewer_link_base(darkmux_types::config_access::serve_client_port())
}

/// The config's name or the mission's description, never the mint id; the id stays one click away
/// in the row's OSC 8 link. Why: #1612, #2406.
#[cfg(test)]
fn display_label(m: &Mission) -> String {
    display_label_cached(m, &mut BTreeMap::new())
}

fn display_label_cached(m: &Mission, cache: &mut BTreeMap<String, Option<String>>) -> String {
    if let Some(name) = config_title_cached(m, cache) {
        return name;
    }
    let d = m.description.trim();
    if d.is_empty() {
        return m.id.clone();
    }
    d.strip_prefix("dispatch: ").unwrap_or(d).to_string()
}

/// `None` without a loadable config: a `dispatch` crew-of-one's `config_id` is not one. Why: #2406.
#[cfg(test)]
fn config_title(m: &Mission) -> Option<String> {
    config_title_cached(m, &mut BTreeMap::new())
}

/// Memoized per render: each `config_id` resolves once, and `"dispatch"` never reaches `load`. Why: #2406.
fn config_title_cached(m: &Mission, cache: &mut BTreeMap<String, Option<String>>) -> Option<String> {
    let config_id = m.spec.as_ref()?.config_id.as_str();
    if config_id == "dispatch" {
        return None;
    }
    if let Some(cached) = cache.get(config_id) {
        return cached.clone();
    }
    let name = crew::mission_config::load::load(config_id).ok().map(|lc| lc.config.name);
    cache.insert(config_id.to_string(), name.clone());
    name
}

/// Only when the config's name won the title, cut to its first sentence. Why: #2406.
#[cfg(test)]
fn description_note(m: &Mission) -> Option<String> {
    description_note_cached(m, &mut BTreeMap::new())
}

fn description_note_cached(m: &Mission, cache: &mut BTreeMap<String, Option<String>>) -> Option<String> {
    config_title_cached(m, cache)?; // description is already the title; no second line
    let d = m.description.trim();
    if d.is_empty() {
        return None;
    }
    let sentence = first_sentence(d);
    if sentence.is_empty() {
        return None;
    }
    Some(cap_note(sentence, DESCRIPTION_NOTE_CAP_CHARS))
}

const DESCRIPTION_NOTE_CAP_CHARS: usize = 120;

/// A `.` ends a sentence only before whitespace or the end: `review.json` quotes `review.*`. Why: #2406.
pub(crate) fn first_sentence(d: &str) -> &str {
    for (i, ch) in d.char_indices() {
        if ch == '.' {
            let after = &d[i + 1..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                return d[..=i].trim();
            }
        }
    }
    d.trim()
}

/// Backs off to the last whitespace so the ellipsis never lands mid-identifier. Why: #2406.
pub(crate) fn cap_note(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max).collect();
    let cut = match truncated.rfind(char::is_whitespace) {
        Some(i) => &truncated[..i],
        None => &truncated,
    };
    let cut = cut.trim_end_matches(|c: char| c == '.' || c == ',' || c.is_whitespace());
    format!("{cut}…")
}

/// Single-width glyphs: every column budget here counts `chars()`, and an emoji is double-width. Why: #1612.
fn kind_glyph(total_phases: usize) -> &'static str {
    if total_phases > 1 {
        "◆"
    } else {
        "•"
    }
}

/// A display-only heuristic: the last all-hex segment of at least `MIN_HANDLE_HEX` chars, or none. Why: #1612.
fn short_handle(id: &str) -> Option<&str> {
    id.rsplit('-').find(|seg| {
        seg.len() >= MIN_HANDLE_HEX && seg.chars().all(|c| c.is_ascii_hexdigit())
    })
}

/// Below 4, ordinary id fragments (`-0`, a version `-2`) match. Why: #1612.
const MIN_HANDLE_HEX: usize = 4;

/// The predicate lives on `Mission::is_minted_run`, shared with radio's grounding. Why: #1562, #1717.
fn is_minted_run(m: &Mission) -> bool {
    m.is_minted_run()
}

/// One unit, rounding down, so a row never claims to be older than it is. Why: #1612.
fn relative_age(now: u64, then: u64) -> String {
    let secs = now.saturating_sub(then);
    match secs {
        0..=59 => "now".to_string(),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        86_400..=2_591_999 => format!("{}d", secs / 86_400),
        _ => format!("{}w", secs / 604_800),
    }
}

/// The narrow `darkmux_serve::peer_mission_runs`, never `build_runs` (its local half was this
/// command's dominant cost), sorted as `run list` sorts. Why: #1711.
fn peer_mission_runs(
    flows_dir: &std::path::Path,
    fleet: impl Into<darkmux_serve::FleetRecords>,
    known_mission_ids: &std::collections::HashSet<String>,
) -> Vec<Run> {
    let mut peer = darkmux_serve::peer_mission_runs(flows_dir, fleet, known_mission_ids);
    peer.sort_by(|a, b| peer_activity(b).cmp(&peer_activity(a)).then_with(|| a.id.cmp(&b.id)));
    peer
}

/// The same fallback chain `run_list.rs::run_activity` uses. Why: #1711.
fn peer_activity(r: &Run) -> u64 {
    peer_last_seen(r).unwrap_or(0)
}

fn peer_last_seen(r: &Run) -> Option<u64> {
    r.updated_ts.or(r.completed_ts).or(r.started_ts)
}

/// A quiet stream is "silent", never "aborted": darkmux describes, never adjudicates. Why: #1711.
fn peer_status_word(status: RunStatus, reason: Option<AbandonReason>) -> &'static str {
    match (status, reason) {
        (RunStatus::Running, _) => "running",
        (RunStatus::Complete, _) => "complete",
        (RunStatus::Degraded, _) => "degraded",
        (RunStatus::Abandoned, Some(AbandonReason::Aborted)) => "aborted",
        (RunStatus::Abandoned, _) => "silent (no terminal record seen)",
        (RunStatus::Error, _) => "error",
        (RunStatus::Escalated, _) => "escalated",
        (RunStatus::Planned, _) => "planned",
        (RunStatus::Unparseable, _) => "unparseable",
    }
}

/// Says what `run list`'s `fleet_warning` says for each state, never the source's `detail`: a Redis
/// error can carry a password. Why: #1711, #661.
fn fleet_scope_note(state: &SourceState) -> Option<String> {
    match state {
        SourceState::Ok | SourceState::Off => None,
        SourceState::Stale { age_ms, .. } => Some(format!(
            "fleet: could not reach the shared stream; showing a peer-mission snapshot {} old: \
             this board's fleet view may be missing recent work",
            format_age_span(*age_ms / 1000)
        )),
        SourceState::Unavailable { .. } => Some(
            "fleet: could not reach the shared stream and nothing was cached: this board covers \
             this machine's own missions only"
                .to_string(),
        ),
    }
}

pub(crate) fn format_age_span(secs: u64) -> String {
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3_599 => format!("{}m", secs / 60),
        3_600..=86_399 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// Thinner than a local row: the phase graph exists only on the machine that ran it. Why: #1711.
fn peer_mission_lines(peer: &[Run], now: u64, width: Option<usize>) -> Vec<String> {
    let mut out = Vec::new();
    if peer.is_empty() {
        return out;
    }
    out.push(String::new());
    let header = format!(
        "OBSERVED ON THE FLEET ({}): seen via the shared flow stream, not owned by this machine",
        peer.len()
    );
    for line in wrap_indented(&header, 0, width) {
        out.push(style::dim(&line));
    }
    // A peer's id and machine are its own text: escaped, held to their column. Why: #3641.
    let machine_of = |r: &Run| r.machine.as_deref().unwrap_or("unknown machine").to_string();
    let id_w = peer.iter().map(|r| crate::run_list::cell_width(&r.id)).max().unwrap_or(0).clamp(1, 40);
    let machine_w = peer.iter().map(|r| crate::run_list::cell_width(&machine_of(r))).max().unwrap_or(0).clamp(1, 24);
    for r in peer {
        let id = crate::run_list::cell(&r.id, id_w);
        let machine = crate::run_list::cell(&machine_of(r), machine_w);
        let age = peer_last_seen(r).map_or_else(|| "—".to_string(), |ts| relative_age(now, ts));
        let status = peer_status_word(r.status, r.abandoned_reason);
        out.push(format!("  ◇ {id}  {machine}  {age:>age_w$}  {status}", age_w = AGE_COLS));
    }
    out
}

/// Pure: `now`, `stale_days` and the local status are passed in, so the liveness rule stays the one
/// `darkmux run list` ships. Why: #2682, #1230.
fn detect_drift(
    m: &Mission,
    phases: &[&Phase],
    live_steps: &BTreeMap<String, Vec<String>>,
    local_status: Option<RunStatus>,
    local_evidence: Option<DispatchSessionEvidence>,
    now: u64,
    stale_days: u64,
) -> Vec<Drift> {
    let mut out = Vec::new();
    let open: Vec<&&Phase> = phases.iter().filter(|s| !is_terminal(s.status)).collect();
    let complete = phases.iter().filter(|s| s.status == PhaseStatus::Complete).count();
    let all_terminal = !phases.is_empty() && open.is_empty();

    if m.status == MissionStatus::Active && all_terminal && complete > 0 {
        out.push(Drift {
            kind: DriftKind::DoneNotFinalized,
            detail: "all phases are terminal: the mission looks done but is still open"
                .to_string(),
            suggest: vec![format!("darkmux mission finalize {}", m.id)],
        });
    }

    if let Some(d) = nothing_complete_not_closed_drift(m, phases, complete, all_terminal) {
        out.push(d);
    }

    if let Some(d) = stale_active_drift(m, complete, now, stale_days) {
        out.push(d);
    }

    if let Some(d) = running_phase_session_drift(m, phases, local_status, local_evidence) {
        out.push(d);
    }

    if let Some(d) = planned_phase_nothing_advances_drift(m, phases, local_status, local_evidence) {
        out.push(d);
    }

    let step_drifts = live_step_drifts(m, phases, live_steps);
    if let Some(d) = terminal_mission_open_phase_drift(m, phases, &step_drifts) {
        out.push(d);
    }
    out.extend(step_drifts);

    out
}

/// All terminal, none complete: its own kind, since `done-not-finalized` claims "looks done". Needs
/// no dispatch evidence; abort and finalize are offered, not prescribed. Why: #2682.
fn nothing_complete_not_closed_drift(
    m: &Mission,
    phases: &[&Phase],
    complete: usize,
    all_terminal: bool,
) -> Option<Drift> {
    if m.status != MissionStatus::Active {
        return None;
    }
    if !all_terminal || complete > 0 {
        return None;
    }
    let abandoned = phases.iter().filter(|p| p.status == PhaseStatus::Abandoned).count();
    Some(Drift {
        kind: DriftKind::AllPhasesTerminalNoneComplete,
        detail: format!(
            "every phase is terminal and none completed ({abandoned} of {} abandoned): the \
             mission is still open with nothing left to run",
            phases.len()
        ),
        suggest: vec![
            format!(
                "darkmux mission debrief {id} --json   # inspect what each phase recorded first",
                id = m.id
            ),
            format!(
                "darkmux mission abort {id}   # …then this, to close it as a teardown",
                id = m.id
            ),
            format!(
                "darkmux mission finalize {id}   # …or this instead, if you consider the work concluded",
                id = m.id
            ),
        ],
    })
}

/// The close's reconcile is best-effort, so a failure lands here (not the arm #1463 retired); silent
/// when `mission-terminal-live-step` already speaks for the mission. Why: #2682, #1463.
fn terminal_mission_open_phase_drift(
    m: &Mission,
    phases: &[&Phase],
    step_drifts: &[Drift],
) -> Option<Drift> {
    if !matches!(m.status, MissionStatus::Finalized | MissionStatus::Aborted) {
        return None;
    }
    if step_drifts.iter().any(|d| d.kind == DriftKind::MissionTerminalLiveStep) {
        return None;
    }
    let open: Vec<&str> =
        phases.iter().filter(|p| !is_terminal(p.status)).map(|p| p.id.as_str()).collect();
    if open.is_empty() {
        return None;
    }
    let mut suggest = vec![format!(
        "darkmux mission debrief {id} --json   # inspect what each phase recorded first",
        id = m.id
    )];
    // One entry per command: `mission abort --phase` resolves the phase at any status. Why: #1582, #1569.
    suggest.extend(open.iter().map(|pid| {
        format!(
            "darkmux mission abort {id} --phase {pid}   # …then this, once per stranded phase",
            id = m.id
        )
    }));
    Some(Drift {
        kind: DriftKind::MissionTerminalOpenPhase,
        detail: format!(
            "mission is {:?} but {} phase(s) never reached a terminal status: {}",
            m.status,
            open.len(),
            open.join(", ")
        ),
        suggest,
    })
}

/// A live step under a terminal phase or mission; a SIGKILLed run leaves this shape too. `live_steps`
/// is passed in to keep this IO-free. Why: #2310.
fn live_step_drifts(
    m: &Mission,
    phases: &[&Phase],
    live_steps: &BTreeMap<String, Vec<String>>,
) -> Vec<Drift> {
    let mut out = Vec::new();
    let mission_terminal =
        matches!(m.status, MissionStatus::Finalized | MissionStatus::Aborted);

    let mut in_terminal_phase: Vec<String> = Vec::new();
    let mut under_terminal_mission: Vec<String> = Vec::new();
    for phase in phases {
        let Some(ids) = live_steps.get(phase.id.as_str()) else { continue };
        if ids.is_empty() {
            continue;
        }
        if is_terminal(phase.status) {
            in_terminal_phase.extend(ids.iter().cloned());
        } else if mission_terminal {
            under_terminal_mission.extend(ids.iter().cloned());
        }
    }

    // One drift per kind; the instances ride `detail`. Why: #1582.
    if !in_terminal_phase.is_empty() {
        out.push(Drift {
            kind: DriftKind::PhaseTerminalLiveStep,
            detail: format!(
                "{} step(s) are still Planned/Running under a phase that already reached a \
                 terminal status: {}",
                in_terminal_phase.len(),
                in_terminal_phase.join(", ")
            ),
            suggest: vec![format!("darkmux mission finalize {}", m.id)],
        });
    }
    if mission_terminal && !under_terminal_mission.is_empty() {
        out.push(Drift {
            kind: DriftKind::MissionTerminalLiveStep,
            detail: format!(
                "mission is {:?} but {} step(s) are still Planned/Running: {}",
                m.status,
                under_terminal_mission.len(),
                under_terminal_mission.join(", ")
            ),
            suggest: vec![format!("darkmux mission finalize {}", m.id)],
        });
    }
    out
}

/// Loads only where a rule could fire; best-effort per phase. Why: #2310.
fn live_steps_for(m: &Mission, phases: &[&Phase]) -> BTreeMap<String, Vec<String>> {
    let mission_terminal = matches!(m.status, MissionStatus::Finalized | MissionStatus::Aborted);
    let mut out = BTreeMap::new();
    for phase in phases {
        if !(mission_terminal || is_terminal(phase.status)) {
            continue;
        }
        let Ok(steps) = crew::lifecycle::load_steps_for_phase(&m.id, &phase.id) else { continue };
        let live: Vec<String> = steps
            .iter()
            .filter(|s| {
                matches!(s.status, crew::types::NodeStatus::Planned | crew::types::NodeStatus::Running)
            })
            .map(|s| s.id.clone())
            .collect();
        if !live.is_empty() {
            out.insert(phase.id.clone(), live);
        }
    }
    out
}

/// A mission with no `started_ts` cannot be judged stale: fails closed. Why: #1230.
fn stale_active_drift(m: &Mission, complete: usize, now: u64, stale_days: u64) -> Option<Drift> {
    if m.status != MissionStatus::Active || complete > 0 {
        return None;
    }
    let started = m.started_ts?;
    let age_days = now.saturating_sub(started) / 86_400;
    if age_days < stale_days {
        return None;
    }
    Some(Drift {
        kind: DriftKind::StaleActive,
        detail: format!(
            "mission has been Active for {age_days} day(s) with zero phases complete \
             (staleness threshold: {stale_days} day(s))"
        ),
        // One entry per command, so each stays copy-pasteable; debrief first, since its `--json` carries
        // phase detail and `mission status --json` does not. Why: #1582, #1665.
        suggest: vec![
            format!(
                "darkmux mission debrief {id} --json   # inspect the phase details first",
                id = m.id
            ),
            format!(
                "darkmux mission abort {id}   # …then this, to tear the stalled mission down",
                id = m.id
            ),
            format!(
                "darkmux mission finalize {id}   # …or this instead, if the work is actually done",
                id = m.id
            ),
        ],
    })
}

/// Fires only for an Active mission with a Running phase that `run list` reads `Abandoned` on a real
/// dispatch observation; what stays silent, and why, is pinned by the disagreement matrix test. Why: #2682.
fn running_phase_session_drift(
    m: &Mission,
    phases: &[&Phase],
    local_status: Option<RunStatus>,
    local_evidence: Option<DispatchSessionEvidence>,
) -> Option<Drift> {
    if m.status != MissionStatus::Active {
        return None;
    }
    if local_status != Some(RunStatus::Abandoned) {
        return None;
    }
    let running: Vec<&str> =
        phases.iter().filter(|p| p.status == PhaseStatus::Running).map(|p| p.id.as_str()).collect();
    if running.is_empty() {
        return None;
    }

    let cross_check = format!(
        "darkmux run list --json   # cross-check this machine's own dispatch-session read for {id}",
        id = m.id
    );
    let debrief = format!(
        "darkmux mission debrief {id} --json   # inspect what actually happened",
        id = m.id
    );
    let abort =
        format!("darkmux mission abort {id}   # …if the work is in fact dead", id = m.id);

    let (fact, suggest) = match local_evidence {
        // No attributable session: no dispatch-liveness observation, so no drift. Why: #2682, #2691.
        None | Some(DispatchSessionEvidence::NoAttributableSession) => return None,
        Some(DispatchSessionEvidence::RecordedEnd) => (
            "darkmux recorded this mission's dispatch session ENDING (a crash/kill/timeout \
             close-edge, not a clean finish): matching the Abandoned verdict `darkmux run list` \
             reports for this mission"
                .to_string(),
            vec![cross_check, debrief, abort],
        ),
        Some(DispatchSessionEvidence::StaleNoTerminal) => (
            "this mission's dispatch session shows no evidence of life: no terminal record seen \
             (the same staleness rule `darkmux run list` reports this mission Abandoned under)"
                .to_string(),
            vec![cross_check, debrief, abort],
        ),
    };

    Some(Drift {
        kind: DriftKind::RunningPhaseExecutionDead,
        detail: format!("phase(s) {} read Running, but {fact}", running.join(", ")),
        suggest,
    })
}

/// A Planned phase nothing advances once its launch is gone, on `running_phase_session_drift`'s
/// liveness signal. Why: #2954.
fn planned_phase_nothing_advances_drift(
    m: &Mission,
    phases: &[&Phase],
    local_status: Option<RunStatus>,
    local_evidence: Option<DispatchSessionEvidence>,
) -> Option<Drift> {
    if m.status != MissionStatus::Active || local_status != Some(RunStatus::Abandoned) {
        return None;
    }
    match local_evidence? {
        DispatchSessionEvidence::RecordedEnd | DispatchSessionEvidence::StaleNoTerminal => {}
        DispatchSessionEvidence::NoAttributableSession => return None,
    }
    if phases.iter().any(|p| p.status == PhaseStatus::Running) {
        return None;
    }
    let planned: Vec<&str> =
        phases.iter().filter(|p| p.status == PhaseStatus::Planned).map(|p| p.id.as_str()).collect();
    if planned.is_empty() {
        return None;
    }
    Some(Drift {
        kind: DriftKind::PlannedPhaseNothingAdvances,
        detail: format!(
            "phase(s) {} still read Planned, but this mission's dispatch session has ended: \
             nothing is left to advance them",
            planned.join(", ")
        ),
        suggest: vec![
            format!(
                "darkmux mission debrief {id} --json   # inspect what each phase recorded first",
                id = m.id
            ),
            format!("darkmux mission finalize {id}   # …then this, if the work is concluded", id = m.id),
            format!("darkmux mission abort {id}   # …or this, to close it as a teardown", id = m.id),
        ],
    })
}

// `unreachable_phase_drifts` is retired: phases do not gate linearly, and reachability is the
// scheduler's to compute, not this board's. Why: #2406.

/// `limit` caps rows per section and an explicit number applies uniformly (#44); `--json` is never
/// paginated (#1569). `named_only` is membership, not pagination. Why: #1709.
pub fn run(json: bool, limit: Option<usize>, all: bool, named_only: bool) -> Result<i32> {
    let unlimited = all || limit == Some(0);
    let missions = crew::loader::load_missions()?;
    let phases = crew::loader::load_phases()?;
    let now = now_unix();
    let stale_days = config_access::mission_stale_active_days();

    let known_mission_ids: std::collections::HashSet<String> =
        missions.iter().map(|m| m.id.clone()).collect();
    let flows_dir = config_access::flows_dir();
    let fleet = darkmux_serve::fleet_records_for_runs();

    // The same verdict code `darkmux run list` uses, so both read one value per mission. Why: #2682.
    let local_dispatch_status: std::collections::HashMap<
        String,
        (RunStatus, Option<DispatchSessionEvidence>),
    > = darkmux_serve::local_dispatch_status(&missions, &flows_dir, &fleet.records);

    let views = build_views(&missions, &phases, &local_dispatch_status, now, stale_days);

    let peer = peer_mission_runs(&flows_dir, &fleet.records, &known_mission_ids);

    // `--json` is never filtered by `--named` (#1562, #1709). Budget waits read from this machine's
    // flow log are shown above the board. Why: #2902.
    let widest = darkmux_profiles::profiles::load_registry_quiet(None)
        .ok()
        .and_then(|l| crew::budget::widest_window_secs(&l.registry));
    let budget_waits = crew::budget::active_waits(
        &flows_dir,
        now as i64,
        crew::budget::waits_lookback_secs(widest),
        &crew::host_sampler_lock::pid_alive,
    );

    if json {
        return run_json(&views, &peer, &fleet.state, &budget_waits);
    }

    let width = style::terminal_width();
    // Budget waits print first, even on an empty board: a wait can hold a dispatch with no mission.
    // A peer mission alone means the board is not empty. Why: #2902, #1711.
    let mut lines: Vec<String> = budget_wait_lines(&budget_waits)
        .iter()
        .flat_map(|line| wrap_indented(line, 2, width))
        .map(|l| style::warn(&l))
        .collect();
    lines.extend(if views.is_empty() && peer.is_empty() {
        render_empty_board(&fleet.state, width)
    } else {
        // Resolved once per board: it may spawn a tailnet status read. Why: #1569.
        let link_base = board_link_base();
        let all_link = panel_all_link(&link_base, unlimited);
        render_board(&Board {
            views: &views,
            peer: &peer,
            fleet_state: &fleet.state,
            now,
            width,
            limit,
            unlimited,
            named_only,
            link_base: &link_base,
            all_link: all_link.as_deref(),
        })
    });
    for line in lines {
        println!("{line}");
    }
    Ok(0)
}

fn build_views<'a>(
    missions: &'a [Mission],
    phases: &'a [Phase],
    local_dispatch_status: &std::collections::HashMap<String, (RunStatus, Option<DispatchSessionEvidence>)>,
    now: u64,
    stale_days: u64,
) -> Vec<MissionView<'a>> {
    let mut by_mission: BTreeMap<&str, Vec<&Phase>> = BTreeMap::new();
    for s in phases {
        by_mission.entry(s.mission_id.as_str()).or_default().push(s);
    }
    let mut views: Vec<MissionView> = missions
        .iter()
        .map(|m| {
            let ss: Vec<&Phase> = by_mission.get(m.id.as_str()).cloned().unwrap_or_default();
            let (local_status, local_evidence) =
                local_dispatch_status.get(&m.id).map(|(s, e)| (Some(*s), *e)).unwrap_or((None, None));
            let drifts = detect_drift(m, &ss, &live_steps_for(m, &ss), local_status, local_evidence, now, stale_days);
            let graph = crew::lifecycle::load_graph_report(&m.id).ok().flatten();
            count_phases(m, &ss, &degraded_phase_ids(&m.id), drifts, graph)
        })
        .collect();
    views.sort_by(board_order);
    views
}

/// The envelope may refine a persisted `Complete` into `Degraded`, never overwrite another terminal,
/// so the buckets sum to `total`. Why: #2406.
fn count_phases<'a>(
    m: &'a Mission,
    ss: &[&Phase],
    degraded_ids: &std::collections::BTreeSet<String>,
    drifts: Vec<Drift>,
    graph: Option<crew::mission_config::prune::PruneReport>,
) -> MissionView<'a> {
    let count = |status: PhaseStatus| ss.iter().filter(|s| s.status == status).count();
    let degraded =
        ss.iter().filter(|s| s.status == PhaseStatus::Complete && degraded_ids.contains(&s.id)).count();
    MissionView {
        m,
        total: ss.len(),
        complete: count(PhaseStatus::Complete) - degraded,
        degraded,
        running: count(PhaseStatus::Running),
        planned: count(PhaseStatus::Planned),
        abandoned: count(PhaseStatus::Abandoned),
        drifts,
        graph,
    }
}

struct Board<'a> {
    views: &'a [MissionView<'a>],
    peer: &'a [Run],
    fleet_state: &'a SourceState,
    now: u64,
    width: Option<usize>,
    limit: Option<usize>,
    unlimited: bool,
    named_only: bool,
    link_base: &'a str,
    all_link: Option<&'a str>,
}

fn render_empty_board(fleet_state: &SourceState, width: Option<usize>) -> Vec<String> {
    let mut out = Vec::new();
    // The prose wraps; the command does not. Why: #1582.
    for line in wrap_indented("no missions yet: launch one from a config with:", 2, width) {
        out.push(style::dim(&line));
    }
    out.push(format!("  {} darkmux mission config list", style::dim("→")));
    out.push(format!("  {} darkmux mission launch <config-id>", style::dim("→")));
    if let Some(note) = fleet_scope_note(fleet_state) {
        out.push(String::new());
        for line in wrap_indented(&note, 0, width) {
            out.push(style::warn(&line));
        }
    }
    out
}

fn render_board(b: &Board) -> Vec<String> {
    // Recent-first by default; `--named` filters. Why: #1709.
    let (visible, hidden) = board_partition(b.views, b.named_only);
    let mut out = vec![style::header(&format!(
        "mission status: {} mission{}",
        visible.len(),
        if visible.len() == 1 { "" } else { "s" }
    ))];
    let sections: Vec<Section> = section_groups(&visible)
        .into_iter()
        .map(|(group, rows)| Section { shown: shown_count(group, rows.len(), b.limit, b.unlimited), group, rows })
        .collect();
    // One cache for the whole render. Why: #2406.
    let mut cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let layout = plan_layout(sections.iter().flat_map(|s| s.rows.iter().take(s.shown).copied()), b.width, &mut cache);

    // One link for the whole board, not one per section. Why: #1569.
    let mut all_link_shown = false;
    let mut any_drift_hidden = false;
    for section in &sections {
        out.push(String::new());
        out.push(style::dim(&format!("{} ({})", status_word(section.group).to_uppercase(), section.rows.len())));
        for v in section.rows.iter().take(section.shown) {
            out.extend(mission_lines(v, &layout, b, &mut cache));
        }
        if section.shown < section.rows.len() {
            let overflow = overflow_lines(section, b, !all_link_shown);
            all_link_shown |= overflow.showed_link;
            any_drift_hidden |= overflow.hidden_drift;
            out.extend(overflow.lines);
        }
    }
    out.extend(footer_lines(b, &visible, &hidden, any_drift_hidden));
    out
}

struct Section<'v, 'a> {
    group: MissionStatus,
    rows: Vec<&'v MissionView<'a>>,
    shown: usize,
}

fn section_groups<'v, 'a>(visible: &[&'v MissionView<'a>]) -> Vec<(MissionStatus, Vec<&'v MissionView<'a>>)> {
    [
        MissionStatus::Active,
        MissionStatus::Finalized,
        // Its own section, last: a torn-down mission is terminal but not a success. Why: #1627.
        MissionStatus::Aborted,
        // Last and never merged: a status a newer darkmux wrote must not vanish. Why: #3035.
        MissionStatus::Unknown,
    ]
    .into_iter()
    .map(|group| (group, visible.iter().filter(|v| v.m.status == group).copied().collect::<Vec<_>>()))
    .filter(|(_, rows)| !rows.is_empty())
    .collect()
}

fn shown_count(group: MissionStatus, len: usize, limit: Option<usize>, unlimited: bool) -> usize {
    if unlimited {
        return len;
    }
    limit.unwrap_or_else(|| default_limit(group)).min(len)
}

fn mission_lines(
    v: &MissionView,
    layout: &Layout,
    b: &Board,
    cache: &mut BTreeMap<String, Option<String>>,
) -> Vec<String> {
    let label = display_label_cached(v.m, cache);
    let row = mission_row(v, layout, b, &label);
    let mut out = vec![if layout.show_mix {
        format!("{row}  {}", style::dim(&phase_mix(v)))
    } else {
        // A narrow terminal drops the mix first: the other columns carry its information. Why: #1612.
        row
    }];
    let notes = graph_notes(v.graph.as_ref()).into_iter().chain(description_note_cached(v.m, cache));
    out.extend(notes.map(|note| format!("      {} {}", style::dim("·"), style::dim(&note))));
    for d in &v.drifts {
        out.extend(drift_lines(d, b.width));
    }
    out
}

fn mission_row(v: &MissionView, layout: &Layout, b: &Board, label: &str) -> String {
    let prog = format!("{}/{}", v.done(), v.total);
    let name = ellipsize(label, layout.name_width);
    // Pad before linking, by visible width: `{:<width$}` counts the OSC 8 escape bytes. Why: #1569.
    let name_cell = format!(
        "{}{}",
        style::link(&mission_url(b.link_base, &v.m.id), &name),
        " ".repeat(layout.name_width.saturating_sub(name.chars().count()))
    );
    // Blank-padded, not omitted, so the column stays straight. Why: #1612.
    let handle_cell = if layout.show_handle {
        let h = short_handle(&v.m.id).unwrap_or("");
        format!("  {}{}", style::dim(h), " ".repeat(layout.handle_width.saturating_sub(h.chars().count())))
    } else {
        String::new()
    };
    // By hand: `{:>width$}` would count `style::dim`'s escape bytes. Why: #1569.
    let age = relative_age(b.now, last_activity(v.m));
    let age_cell = format!("{}{}", " ".repeat(AGE_COLS.saturating_sub(age.chars().count())), style::dim(&age));
    format!(
        "  {} {name_cell}{handle_cell}  {age_cell}  {prog:>5}  {}",
        kind_glyph(v.total),
        progress_bar(v.done(), v.total)
    )
}

/// Growth gets its own line, never folded into "N of M steps minted". Why: #2299, #2300.
fn graph_notes(graph: Option<&crew::mission_config::prune::PruneReport>) -> Vec<String> {
    let Some(g) = graph else { return Vec::new() };
    let pruned = g.pruned_anything().then(|| format!("graph: {}", g.summary_line()));
    let grown = g.grown_line().map(|line| format!("graph: {line}"));
    pruned.into_iter().chain(grown).collect()
}

/// The command is printed verbatim, never wrapped: only its rationale wraps. Why: #1582.
fn drift_lines(d: &Drift, width: Option<usize>) -> Vec<String> {
    let mut out: Vec<String> = wrap_indented(&d.detail, 8, width)
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let marker = if i == 0 { style::warn("⚠") } else { " ".to_string() };
            format!("      {} {}", marker, style::warn(line.trim_start()))
        })
        .collect();
    for cmd in &d.suggest {
        let (command, note) = split_suggestion(cmd);
        out.push(format!("        {} {}", style::dim("→"), command));
        out.extend(wrap_indented(note, 10, width).iter().map(|line| style::dim(line)));
    }
    out
}

struct Overflow {
    lines: Vec<String>,
    hidden_drift: bool,
    showed_link: bool,
}

/// In a panel the flag names itself as the link, so no line gives advice the operator cannot take there. Why: #1569.
fn overflow_lines(section: &Section, b: &Board, link_still_unshown: bool) -> Overflow {
    let (total, shown) = (section.rows.len(), section.shown);
    let hidden_drift = section.rows.iter().skip(shown).filter(|v| !v.drifts.is_empty()).count();
    let in_panel = b.all_link.is_some();
    let more = format!(
        "… {} more ({shown} of {total} shown){}",
        total - shown,
        if in_panel { "" } else { ": `--all` for every mission" }
    );
    let mut lines: Vec<String> = wrap_indented(&more, 2, b.width).iter().map(|l| style::dim(l)).collect();
    if hidden_drift > 0 {
        // Never let a limit silently swallow an attention item.
        let warn = format!(
            "⚠ {hidden_drift} hidden mission{} need{} attention{}",
            if hidden_drift == 1 { "" } else { "s" },
            if hidden_drift == 1 { "s" } else { "" },
            if in_panel { "" } else { ": run with `--all`" }
        );
        lines.extend(wrap_indented(&warn, 2, b.width).iter().map(|l| style::warn(l)));
    }
    let link = b.all_link.filter(|_| link_still_unshown);
    lines.extend(link.map(|url| format!("  {}", style::link(url, "→ show every mission"))));
    Overflow { lines, hidden_drift: hidden_drift > 0, showed_link: link.is_some() }
}

fn footer_lines(b: &Board, visible: &[&MissionView], hidden: &[&MissionView], any_drift_hidden: bool) -> Vec<String> {
    let mut out = Vec::new();
    // A hidden actionable run never reads as silently gone. Why: #1562, #44.
    let hidden_attention = hidden.iter().filter(|v| !v.drifts.is_empty()).count();
    if let Some(line) = hidden_run_summary(hidden.len(), hidden_attention) {
        out.push(String::new());
        out.extend(wrap_indented(&line, 0, b.width).iter().map(|l| style::dim(l)));
    }
    // Never in a panel, which has no prompt to type a flag at. Why: #1709.
    if !b.named_only && b.all_link.is_none() && visible.iter().any(|v| is_minted_run(v.m)) {
        out.extend(wrap_indented("→ `--named` for named missions only", 0, b.width).iter().map(|l| style::dim(l)));
    }
    // After the local sections, before the rollup; the scope note before the rows it qualifies. Why: #1711.
    if let Some(note) = fleet_scope_note(b.fleet_state) {
        out.push(String::new());
        out.extend(wrap_indented(&note, 0, b.width).iter().map(|l| style::warn(l)));
    }
    out.extend(peer_mission_lines(b.peer, b.now, b.width));

    out.push(String::new());
    let visible_attention = visible.iter().filter(|v| !v.drifts.is_empty()).count();
    let (clean, summary) = attention_rollup(
        visible_attention,
        hidden_attention,
        HiddenBy::of(any_drift_hidden, hidden_attention > 0),
        b.all_link.is_some(),
        fleet_complete(b.fleet_state),
    );
    let style_line = if clean { style::success } else { style::warn };
    out.extend(wrap_indented(&summary, 0, b.width).iter().map(|l| style_line(l)));
    out
}

/// A named function so tests pin the default: the mapping is one `!`. Why: #1709.
fn board_partition<'a>(
    views: &'a [MissionView<'a>],
    named_only: bool,
) -> (Vec<&'a MissionView<'a>>, Vec<&'a MissionView<'a>>) {
    partition_visibility(views, !named_only)
}

fn partition_visibility<'a>(
    views: &'a [MissionView<'a>],
    include_minted: bool,
) -> (Vec<&'a MissionView<'a>>, Vec<&'a MissionView<'a>>) {
    if include_minted {
        return (views.iter().collect(), Vec::new());
    }
    views.iter().partition(|v| !is_minted_run(v.m))
}

/// A hidden run needing attention is named, never silently dropped. Why: #1562, #44.
fn hidden_run_summary(hidden_len: usize, hidden_attention: usize) -> Option<String> {
    if hidden_len == 0 {
        return None;
    }
    let plural = if hidden_len == 1 { "" } else { "s" };
    // Only under `--named`, so the advice names the way back, not `--all`. Why: #1709.
    if hidden_attention == 0 {
        return Some(format!(
            "+{hidden_len} run instance{plural} filtered out: drop `--named` to include them, \
             or see the runs lens"
        ));
    }
    let verb = if hidden_attention == 1 { "needs" } else { "need" };
    Some(format!(
        "+{hidden_len} run instance{plural} filtered out, {hidden_attention} {verb} attention: \
         drop `--named` to include them, or see the runs lens"
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HiddenBy {
    Paginated,
    Filtered,
    Both,
}

impl HiddenBy {
    fn of(paginated: bool, filtered: bool) -> Option<Self> {
        match (paginated, filtered) {
            (false, false) => None,
            (true, false) => Some(Self::Paginated),
            (false, true) => Some(Self::Filtered),
            (true, true) => Some(Self::Both),
        }
    }
}

fn attention_rollup(
    visible_attention: usize,
    hidden_attention: usize,
    hidden_by: Option<HiddenBy>,
    all_link_present: bool,
    // "board is clean" must not claim the fleet when only this machine was read. Why: #1711.
    fleet_complete: bool,
) -> (bool, String) {
    // On every branch, so the scope caveat travels with whichever line prints. Why: #1711.
    let fleet_tail =
        if fleet_complete { "" } else { ": the fleet-wide read did not complete; peer missions may be missing" };
    match (visible_attention, hidden_attention) {
        (0, 0) if fleet_complete => (true, "✓ board is clean: every mission's phases are reconciled".to_string()),
        // Never the checkmark: the line says "board", and the board includes the fleet. Why: #1711.
        (0, 0) => (false, format!("this machine's missions are reconciled{fleet_tail} (see note above)")),
        (0, hidden) => (false, filtered_out_attention(hidden, fleet_tail)),
        (visible, _) => (false, visible_attention_line(visible, hidden_by, all_link_present, fleet_tail)),
    }
}

/// Only under `--named`, so the remedy is to drop the filter. Why: #1709.
fn filtered_out_attention(hidden: usize, fleet_tail: &str) -> String {
    let one = hidden == 1;
    format!(
        "{hidden} filtered-out run instance{s} {verb} attention: drop `--named` to see {it} and {its} \
         reconcile command{s}{fleet_tail}",
        s = if one { "" } else { "s" },
        verb = if one { "needs" } else { "need" },
        it = if one { "it" } else { "them" },
        its = if one { "its" } else { "their" },
    )
}

/// "above" is true only of full rows, so the line names the cure for what hid the others. Why: #1709.
fn visible_attention_line(visible: usize, hidden_by: Option<HiddenBy>, all_link_present: bool, fleet_tail: &str) -> String {
    let tail = match (hidden_by, all_link_present) {
        (None, _) => "",
        (Some(HiddenBy::Paginated), true) => " (some are hidden: open the full board above)",
        (Some(HiddenBy::Paginated), false) => " (some are hidden: `--all` to see them)",
        (Some(HiddenBy::Filtered), _) => " (some are hidden: drop `--named` to see them)",
        (Some(HiddenBy::Both), true) => " (some are hidden: drop `--named` and open the full board above)",
        (Some(HiddenBy::Both), false) => " (some are hidden: drop `--named` and add `--all`)",
    };
    format!(
        "{visible} mission{s} {verb} attention: run the suggested commands above to reconcile{tail}{fleet_tail}",
        s = if visible == 1 { "" } else { "s" },
        verb = if visible == 1 { "needs" } else { "need" },
    )
}

/// Takes the unfiltered `views`, so a test can pin the payload's completeness. Why: #1562.
fn board_json<'a>(
    views: &'a [MissionView],
    peer: &'a [Run],
    fleet_state: &'a SourceState,
    budget_waits: &'a [crew::budget::ActiveWait],
) -> MissionBoard<'a> {
    MissionBoard {
        missions: views.iter().map(BoardMission::of).collect(),
        // Always present, possibly empty: "no peer missions" differs from "the read never ran". Why: #1711.
        peer_missions: peer,
        // The same wire shape `darkmux run list --json` emits. Why: #1711.
        fleet: fleet_state,
        summary: BoardSummary {
            total: views.len(),
            needs_attention: views.iter().filter(|v| !v.drifts.is_empty()).count(),
            fleet_complete: fleet_complete(fleet_state),
        },
        budget_waits,
    }
}

/// `mission status --json`: every mission on this machine, the peers' missions
/// observed through the flow stream, the fleet read's state, and the calls
/// waiting on a budget. Never paginated or filtered.
#[derive(Serialize, schemars::JsonSchema)]
pub struct MissionBoard<'a> {
    pub missions: Vec<BoardMission<'a>>,
    pub peer_missions: &'a [Run],
    pub fleet: &'a SourceState,
    pub summary: BoardSummary,
    pub budget_waits: &'a [crew::budget::ActiveWait],
}

/// One mission on the board.
#[derive(Serialize, schemars::JsonSchema)]
pub struct BoardMission<'a> {
    pub id: &'a str,
    pub status: MissionStatus,
    pub ticket: Option<&'a str>,
    pub phases: BoardPhases,
    /// Present only for a config-launched run: what the config declared, what
    /// was minted, and what was pruned and why (#2299). `null` otherwise.
    pub graph: Option<&'a crew::mission_config::prune::PruneReport>,
    pub drift: Vec<BoardDrift<'a>>,
}

/// A mission's phases by state. The five state buckets sum to `total`: a
/// `degraded` phase is its own bucket and is not counted in `complete`
/// (#2406).
#[derive(Serialize, schemars::JsonSchema)]
pub struct BoardPhases {
    pub total: usize,
    pub complete: usize,
    pub degraded: usize,
    pub running: usize,
    pub planned: usize,
    pub abandoned: usize,
}

/// One flagged inconsistency, with the commands that would reconcile it.
#[derive(Serialize, schemars::JsonSchema)]
pub struct BoardDrift<'a> {
    pub kind: DriftKind,
    pub detail: &'a str,
    pub suggest: &'a [String],
}

/// The board's rollup line.
#[derive(Serialize, schemars::JsonSchema)]
pub struct BoardSummary {
    pub total: usize,
    pub needs_attention: usize,
    pub fleet_complete: bool,
}

impl<'a> BoardMission<'a> {
    fn of(v: &'a MissionView) -> Self {
        BoardMission {
            id: &v.m.id,
            status: v.m.status,
            ticket: v.m.ticket.as_deref(),
            phases: BoardPhases {
                total: v.total,
                complete: v.complete,
                degraded: v.degraded,
                running: v.running,
                planned: v.planned,
                abandoned: v.abandoned,
            },
            graph: v.graph.as_ref(),
            drift: v
                .drifts
                .iter()
                .map(|d| BoardDrift { kind: d.kind, detail: &d.detail, suggest: &d.suggest })
                .collect(),
        }
    }
}

/// Mirrors `SourceState::is_complete`, which is private to `darkmux-serve`. Why: #1711.
fn fleet_complete(state: &SourceState) -> bool {
    matches!(state, SourceState::Ok | SourceState::Off)
}

fn run_json(
    views: &[MissionView],
    peer: &[Run],
    fleet_state: &SourceState,
    budget_waits: &[crew::budget::ActiveWait],
) -> Result<i32> {
    cli_json::emit(&board_json(views, peer, fleet_state, budget_waits))?;
    Ok(0)
}

fn budget_wait_lines(waits: &[crew::budget::ActiveWait]) -> Vec<String> {
    waits
        .iter()
        .map(|w| {
            let what = format!("endpoint `{}`", w.subject);
            let whose = w
                .mission_id
                .as_deref()
                .map(|m| format!(" (mission {})", short_handle(m).unwrap_or(m)))
                .unwrap_or_default();
            let when = match (w.resumes_in_secs, w.resume_at.as_deref()) {
                (Some(secs), Some(at)) => {
                    format!("resumes in about {} (at {at})", crew::budget::human_duration(secs))
                }
                _ => "until the budget is raised".to_string(),
            };
            format!("⏸ waiting on a budget: {what}{whose}, {when}")
        })
        .collect()
}

/// Drift sorts first, so a section cap truncating from the tail hides only clean rows. The drift
/// key is `a.cmp(b)`; only recency is reversed. Why: #1709.
fn board_order(a: &MissionView, b: &MissionView) -> std::cmp::Ordering {
    (a.drifts.is_empty() as u8)
        .cmp(&(b.drifts.is_empty() as u8))
        .then(last_activity(b.m).cmp(&last_activity(a.m)))
        .then(a.m.id.cmp(&b.m.id))
}

/// A max over the present stamps: a mission can finalize without starting. Radio's grounding orders
/// by the same rule. Why: #1713.
pub(crate) fn last_activity(m: &Mission) -> u64 {
    m.created_ts
        .max(m.started_ts.unwrap_or(0))
        .max(m.finalized_ts.unwrap_or(0))
}

/// Closed sections get a smaller budget than open ones: closed work dominates a real board. An
/// explicit `--limit` overrides it uniformly. Why: #44, #1569.
fn default_limit(group: MissionStatus) -> usize {
    match group {
        // Under ACTIVE's 10: open work outranks closed. Why: #1709.
        MissionStatus::Finalized | MissionStatus::Aborted | MissionStatus::Unknown => 8,
        MissionStatus::Active => 10,
    }
}

/// A row with neither optional column; each one shown pays its own gap. Pinned by
/// `plan_layout_row_fits_every_width_it_can_honor`, which measures the rendered string. Why: #1612.
const ROW_FIXED_COLS: usize = 22;

const AGE_COLS: usize = 3;

const MIX_GAP_COLS: usize = 2;

const HANDLE_GAP_COLS: usize = 2;

const MIN_NAME_COLS: usize = 12;

/// Wrapping into a narrower gutter reads worse than one overlong line. Its own constant: it answers
/// a different question from `MIN_NAME_COLS`. Why: #1569.
const MIN_WRAP_ROOM: usize = 12;

#[derive(Debug, PartialEq)]
struct Layout {
    name_width: usize,
    handle_width: usize,
    show_handle: bool,
    show_mix: bool,
}

/// Degrades widest first: the mix, then the handle, then the name is cut; the age never goes. Piped
/// output (`None`) is never adapted. Why: #1569, #1612.
fn plan_layout<'a>(
    rows: impl Iterator<Item = &'a MissionView<'a>>,
    width: Option<usize>,
    label_cache: &mut BTreeMap<String, Option<String>>,
) -> Layout {
    let (max_name, max_handle, max_mix) = rows.fold((0, 0, 0), |(n, h, x), v| {
        (
            n.max(display_label_cached(v.m, &mut *label_cache).chars().count()),
            h.max(short_handle(&v.m.id).map_or(0, |s| s.chars().count())),
            x.max(phase_mix(v).chars().count()),
        )
    });
    let handle_cost = if max_handle == 0 { 0 } else { HANDLE_GAP_COLS + max_handle };
    let with_handle = |name_width: usize, show_mix: bool| Layout {
        name_width,
        handle_width: max_handle,
        show_handle: max_handle > 0,
        show_mix,
    };
    let Some(w) = width else {
        return with_handle(max_name, true);
    };
    if max_name + ROW_FIXED_COLS + handle_cost + MIX_GAP_COLS + max_mix <= w {
        with_handle(max_name, true)
    } else if max_name + ROW_FIXED_COLS + handle_cost <= w {
        with_handle(max_name, false)
    } else if max_name + ROW_FIXED_COLS <= w {
        Layout { name_width: max_name, handle_width: 0, show_handle: false, show_mix: false }
    } else {
        Layout {
            name_width: w.saturating_sub(ROW_FIXED_COLS).max(MIN_NAME_COLS),
            handle_width: 0,
            show_handle: false,
            show_mix: false,
        }
    }
}

/// The rationale holds nearly all the length, so the command stays verbatim while the prose wraps. Why: #1569.
fn split_suggestion(s: &str) -> (&str, &str) {
    match s.find("  #") {
        Some(i) => (s[..i].trim_end(), s[i..].trim_start().trim_start_matches('#').trim_start()),
        None => (s, ""),
    }
}

/// Piped output (`None`) is never wrapped, so each message stays greppable; the wrapped path
/// collapses whitespace runs, the piped one does not. Why: #1569.
fn wrap_indented(text: &str, indent: usize, width: Option<usize>) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let pad = " ".repeat(indent);
    let Some(w) = width.filter(|w| w.saturating_sub(indent) >= MIN_WRAP_ROOM) else {
        return vec![format!("{pad}{text}")];
    };
    let room = w - indent;
    let mut out: Vec<String> = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let add = if line.is_empty() { word.chars().count() } else { line.chars().count() + 1 + word.chars().count() };
        if !line.is_empty() && add > room {
            out.push(format!("{pad}{line}"));
            line = word.to_string();
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    if !line.is_empty() {
        out.push(format!("{pad}{line}"));
    }
    out
}

/// Elides the middle: machine-minted ids carry their discriminator as a suffix. Counts chars, not
/// display columns. Why: #1569.
fn ellipsize(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max == 0 {
        return s.to_string();
    }
    if max == 1 {
        return "…".to_string();
    }
    let keep = max - 1; // one column for the `…`
    let head = keep.div_ceil(2);
    let tail = keep - head;
    let chars: Vec<char> = s.chars().collect();
    let front: String = chars[..head].iter().collect();
    let back: String = chars[n - tail..].iter().collect();
    format!("{front}…{back}")
}

fn status_word(s: MissionStatus) -> &'static str {
    match s {
        MissionStatus::Active => "active",
        MissionStatus::Finalized => "finalized",
        MissionStatus::Aborted => "aborted",
        MissionStatus::Unknown => "unknown",
    }
}

fn phase_mix(v: &MissionView) -> String {
    if v.total == 0 {
        return "no phases".to_string();
    }
    let mut parts = Vec::new();
    if v.complete > 0 { parts.push(format!("{} complete", v.complete)); }
    // Next to `complete`: a degraded phase is terminal and productive. Why: #2406.
    if v.degraded > 0 { parts.push(format!("{} degraded", v.degraded)); }
    if v.running > 0 { parts.push(format!("{} running", v.running)); }
    if v.planned > 0 { parts.push(format!("{} planned", v.planned)); }
    if v.abandoned > 0 { parts.push(format!("{} abandoned", v.abandoned)); }
    parts.join(" · ")
}

fn progress_bar(done: usize, total: usize) -> String {
    if total == 0 {
        return "····".to_string();
    }
    let width = 4;
    let filled = (done * width + total / 2) / total;
    let filled = filled.min(width);
    format!("{}{}", "▓".repeat(filled), "░".repeat(width - filled))
}

/// The only clock touch here, so `detect_drift` stays pure.
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board_value(views: &[MissionView], peer: &[Run], fleet_state: &SourceState) -> serde_json::Value {
        serde_json::to_value(board_json(views, peer, fleet_state, &[])).unwrap()
    }

    /// Why: #2902.
    #[test]
    fn budget_wait_lines_say_what_whose_and_how_long() {
        let w = |scope: &str, subject: &str, secs: Option<u64>| crew::budget::ActiveWait {
            scope: scope.into(),
            subject: subject.into(),
            mission_id: Some("review-1790000000-a1b2c3".into()),
            execution_id: Some("s".into()),
            resume_at: secs.map(|_| "2026-09-27T12:14:09Z".into()),
            resumes_in_secs: secs,
            message: String::new(),
        };
        let lines = budget_wait_lines(&[w("endpoint", "azure", Some(843)), w("endpoint", "zero", None)]);
        assert_eq!(
            lines,
            vec![
                "⏸ waiting on a budget: endpoint `azure` (mission a1b2c3), resumes in about 14m 3s (at 2026-09-27T12:14:09Z)".to_string(),
                "⏸ waiting on a budget: endpoint `zero` (mission a1b2c3), until the budget is raised".to_string(),
            ]
        );
        assert!(budget_wait_lines(&[]).is_empty(), "no wait, no line: the board is unchanged");
    }
    use crate::crew::types::MissionSpec;
    use darkmux_serve::RunKind;

    /// Pins every darkmux write destination under one throwaway root; callers still hold
    /// `#[serial_test::serial]`. Why: #2697.
    type DarkmuxHomeGuard = darkmux_types::test_isolation::IsolatedState;

    /// Why: #2698.
    type InactivityBudgetGuard = darkmux_types::test_isolation::InactivityBudget;

    /// The leak it closes is silent, so the restore of its own sentinel is asserted too. Why: #2698.
    #[test]
    #[serial_test::serial]
    fn the_home_guard_pins_the_root_user_state_resolves_under() {
        const SENTINEL: &str = "/darkmux-round3-sentinel-must-not-be-used";
        let ambient = std::env::var_os("DARKMUX_HOME");
        // SAFETY: #[serial].
        unsafe { std::env::set_var("DARKMUX_HOME", SENTINEL) };

        let guard = DarkmuxHomeGuard::new();
        let root = crew::loader::user_state_root();
        let pinned_ok = root == guard.path();
        drop(guard);

        let after_guard = std::env::var("DARKMUX_HOME").ok();

        // SAFETY: #[serial].
        unsafe {
            match &ambient {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }

        assert!(
            pinned_ok,
            "every missions/ write in this module resolves through user_state_root(), which \
             is the pinned root"
        );
        assert_eq!(
            after_guard.as_deref(),
            Some(SENTINEL),
            "the guard must restore the DARKMUX_HOME it displaced"
        );
        assert_eq!(
            std::env::var_os("DARKMUX_HOME"),
            ambient,
            "and this test must leave the ambient environment exactly as it found it: the \
             restore that went unasserted in #2698"
        );
    }

    fn mission(id: &str, status: MissionStatus) -> Mission {
        Mission {
            id: id.into(),
            description: id.into(),
            status,
            phase_ids: vec![],
            created_ts: 0,
            started_ts: None,
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        }
    }
    fn phase(id: &str, mid: &str, status: PhaseStatus) -> Phase {
        Phase {
            id: id.into(),
            mission_id: mid.into(),
            description: "d".into(),
            display_name: None,
            status,
            created_ts: 0,
            started_ts: None,
            completed_ts: None,
            abandoned_ts: None,
            task_ids: Vec::new(),
        }
    }

    fn view<'a>(m: &'a Mission, complete: usize, running: usize) -> MissionView<'a> {
        MissionView {
            m,
            total: complete + running,
            complete,
            degraded: 0,
            running,
            planned: 0,
            abandoned: 0,
            drifts: Vec::new(),
            graph: None,
        }
    }

    fn view_with_degraded<'a>(
        m: &'a Mission,
        complete: usize,
        degraded: usize,
        running: usize,
    ) -> MissionView<'a> {
        MissionView { total: complete + degraded + running, degraded, ..view(m, complete, running) }
    }

    #[test]
    fn split_suggestion_separates_the_command_from_its_rationale() {
        let (cmd, note) = split_suggestion(
            "darkmux mission abort m1 --phase p2   # abandon just this blocked phase",
        );
        assert_eq!(cmd, "darkmux mission abort m1 --phase p2");
        assert_eq!(note, "abandon just this blocked phase");
    }

    #[test]
    fn split_suggestion_leaves_a_bare_command_whole() {
        let (cmd, note) = split_suggestion("darkmux mission finalize m1");
        assert_eq!(cmd, "darkmux mission finalize m1");
        assert_eq!(note, "");
    }

    #[test]
    fn split_suggestion_keeps_a_shell_comment_inside_the_command() {
        let (cmd, note) = split_suggestion("darkmux flow note --text 'fixes #1569'");
        assert_eq!(cmd, "darkmux flow note --text 'fixes #1569'");
        assert_eq!(note, "");
    }

    #[test]
    fn wrap_indented_wraps_to_width_and_indents_every_line() {
        let lines = wrap_indented("alpha beta gamma delta", 4, Some(16));
        assert_eq!(lines, vec!["    alpha beta".to_string(), "    gamma delta".to_string()]);
        assert!(lines.iter().all(|l| l.chars().count() <= 16));
    }

    #[test]
    fn wrap_indented_does_not_wrap_when_output_is_not_a_terminal() {
        let long = "alpha beta gamma delta epsilon zeta eta theta";
        assert_eq!(wrap_indented(long, 4, None), vec![format!("    {long}")]);
    }

    #[test]
    fn wrap_indented_leaves_an_overlong_word_intact() {
        let path = "/very/long/path/that/exceeds/the/room";
        let lines = wrap_indented(&format!("run {path} now"), 4, Some(20));
        assert!(lines.iter().any(|l| l.contains(path)), "path was split: {lines:?}");
        assert!(lines.iter().all(|l| l.starts_with("    ")));
    }

    #[test]
    fn wrap_indented_is_empty_for_empty_text() {
        assert!(wrap_indented("", 4, Some(80)).is_empty());
    }

    #[test]
    fn last_activity_takes_the_newest_present_timestamp() {
        let mut m = mission("m1", MissionStatus::Finalized);
        m.created_ts = 100;
        assert_eq!(last_activity(&m), 100, "created_ts alone is the floor");

        m.started_ts = Some(200);
        m.finalized_ts = Some(300);
        assert_eq!(last_activity(&m), 300);
    }

    fn drifted<'a>(m: &'a Mission) -> MissionView<'a> {
        let mut v = view(m, 1, 0);
        v.drifts.push(Drift { kind: DriftKind::StaleActive, detail: "d".into(), suggest: vec![] });
        v
    }

    #[test]
    fn board_order_puts_drifted_missions_first() {
        let (ma, mb, mc, md) = (
            mission("m-clean-a", MissionStatus::Active),
            mission("m-drift-b", MissionStatus::Active),
            mission("m-clean-c", MissionStatus::Active),
            mission("m-drift-d", MissionStatus::Active),
        );
        let mut views = [view(&ma, 1, 0), drifted(&mb), view(&mc, 1, 0), drifted(&md)];
        views.sort_by(board_order);
        let ids: Vec<&str> = views.iter().map(|v| v.m.id.as_str()).collect();
        assert_eq!(ids, vec!["m-drift-b", "m-drift-d", "m-clean-a", "m-clean-c"]);
    }

    #[test]
    fn board_order_sorts_newest_first_within_equal_drift() {
        let mut older = mission("m-bbb", MissionStatus::Active);
        older.started_ts = Some(100);
        let mut newer = mission("m-ccc", MissionStatus::Active);
        newer.started_ts = Some(900);
        let mut views = [view(&older, 1, 0), view(&newer, 1, 0)];
        views.sort_by(board_order);
        assert_eq!(
            views.iter().map(|v| v.m.id.as_str()).collect::<Vec<_>>(),
            vec!["m-ccc", "m-bbb"],
            "newest-touched must lead despite sorting later by id"
        );
    }

    #[test]
    fn board_order_falls_back_to_id_when_drift_and_recency_tie() {
        let mut a = mission("m-zzz", MissionStatus::Active);
        let mut b = mission("m-aaa", MissionStatus::Active);
        a.created_ts = 500;
        b.created_ts = 500;
        let mut views = [view(&a, 1, 0), view(&b, 1, 0)];
        views.sort_by(board_order);
        assert_eq!(
            views.iter().map(|v| v.m.id.as_str()).collect::<Vec<_>>(),
            vec!["m-aaa", "m-zzz"],
            "identical drift + timestamps must order stably by id"
        );
    }

    #[test]
    fn drift_leads_so_a_section_limit_cannot_hide_an_attention_item() {
        let ms: Vec<Mission> =
            (0..8).map(|i| mission(&format!("m-{i}"), MissionStatus::Finalized)).collect();
        let mut views: Vec<MissionView> = ms
            .iter()
            .enumerate()
            .map(|(i, m)| if i % 3 == 0 { drifted(m) } else { view(m, 1, 0) })
            .collect();
        let total_drift = views.iter().filter(|v| !v.drifts.is_empty()).count();
        views.sort_by(board_order);
        let kept = views.iter().take(total_drift).filter(|v| !v.drifts.is_empty()).count();
        assert_eq!(kept, total_drift, "a tail-truncating limit must not drop drifted rows");
    }

    #[test]
    fn plan_layout_shows_everything_when_output_is_not_a_terminal() {
        let m = mission("a-very-long-machine-minted-mission-id-0001", MissionStatus::Active);
        let v = view(&m, 3, 1);
        let l = plan_layout([v].iter(), None, &mut BTreeMap::new());
        assert_eq!(l.name_width, 42);
        assert!(l.show_mix);
    }

    #[test]
    fn plan_layout_sizes_the_id_column_to_the_widest_shown_row() {
        let short = mission("m1", MissionStatus::Active);
        let long = mission("m-longer-id", MissionStatus::Active);
        let rows = [view(&short, 1, 0), view(&long, 1, 0)];
        let l = plan_layout(rows.iter(), Some(200), &mut BTreeMap::new());
        assert_eq!(l.name_width, "m-longer-id".len());
        assert!(l.show_mix);
    }

    fn render_row(v: &MissionView, layout: &Layout) -> String {
        let prog = format!("{}/{}", v.done(), v.total);
        let bar = progress_bar(v.done(), v.total);
        let name = ellipsize(&display_label(v.m), layout.name_width);
        let handle = if layout.show_handle {
            let h = short_handle(&v.m.id).unwrap_or("");
            format!("  {:<width$}", h, width = layout.handle_width)
        } else {
            String::new()
        };
        let age = format!("{:>width$}", "9d", width = AGE_COLS);
        let row = format!(
            "  {} {:<width$}{}  {}  {:>5}  {}",
            kind_glyph(v.total),
            name,
            handle,
            age,
            prog,
            bar,
            width = layout.name_width
        );
        if layout.show_mix {
            format!("{row}  {}", phase_mix(v))
        } else {
            row
        }
    }

    const NARROWEST_HONORABLE: usize = ROW_FIXED_COLS + MIN_NAME_COLS;

    #[test]
    fn plan_layout_row_fits_every_width_it_can_honor() {
        let m = mission("m-0123456789", MissionStatus::Active);
        for w in NARROWEST_HONORABLE..=90 {
            let layout = plan_layout([view(&m, 2, 1)].iter(), Some(w), &mut BTreeMap::new());
            let row = render_row(&view(&m, 2, 1), &layout);
            let cols = row.chars().count();
            assert!(
                cols <= w,
                "at COLUMNS={w} the row rendered {cols} cols (show_mix={}): {row:?}",
                layout.show_mix
            );
        }
    }

    #[test]
    fn below_the_id_floor_the_row_overflows_by_design_but_stays_bounded() {
        let m = mission("m-0123456789-0123456789", MissionStatus::Active);
        for w in 1..NARROWEST_HONORABLE {
            let layout = plan_layout([view(&m, 2, 1)].iter(), Some(w), &mut BTreeMap::new());
            assert_eq!(layout.name_width, MIN_NAME_COLS, "at COLUMNS={w}");
            assert!(!layout.show_mix, "at COLUMNS={w} the mix must be gone before this point");
            let cols = render_row(&view(&m, 2, 1), &layout).chars().count();
            assert_eq!(cols, NARROWEST_HONORABLE, "at COLUMNS={w} overflow must stay bounded");
        }
    }

    #[test]
    fn plan_layout_drops_the_mix_before_truncating_the_id() {
        let m = mission("m-0123456789", MissionStatus::Active);
        let v = view(&m, 2, 1); // mix = "2 complete · 1 running"
        let mix_cols = phase_mix(&v).chars().count();
        let name_cols = display_label(&m).chars().count();
        let handle_cols =
            HANDLE_GAP_COLS + short_handle(&m.id).map_or(0, |h| h.chars().count());
        let base = name_cols + ROW_FIXED_COLS + handle_cols;

        let l = plan_layout([view(&m, 2, 1)].iter(), Some(base + MIX_GAP_COLS + mix_cols - 1), &mut BTreeMap::new());
        assert_eq!(l.name_width, name_cols, "the name must not shrink while the mix is droppable");
        assert!(l.show_handle, "the handle must not go before the mix");
        assert!(!l.show_mix);

        assert!(plan_layout([view(&m, 2, 1)].iter(), Some(base + MIX_GAP_COLS + mix_cols), &mut BTreeMap::new()).show_mix);
    }

    #[test]
    fn plan_layout_truncates_the_id_only_when_even_that_cannot_fit() {
        let m = mission("m-0123456789-0123456789", MissionStatus::Active);
        let l = plan_layout([view(&m, 1, 0)].iter(), Some(ROW_FIXED_COLS + 15), &mut BTreeMap::new());
        assert_eq!(l.name_width, 15);
        assert!(!l.show_mix);
    }

    #[test]
    fn plan_layout_never_shrinks_the_id_below_the_legible_floor() {
        let m = mission("m-0123456789-0123456789", MissionStatus::Active);
        let l = plan_layout([view(&m, 1, 0)].iter(), Some(10), &mut BTreeMap::new());
        assert_eq!(l.name_width, MIN_NAME_COLS);
    }


    /// Why: #1612.
    #[test]
    fn display_label_prefers_the_description_and_drops_the_dispatch_prefix() {
        let mut m = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Finalized);
        m.description = "dispatch: code-reviewer".into();
        assert_eq!(display_label(&m), "code-reviewer");

        m.description = "PR review: kstrat2001/darkmux@38031a5".into();
        assert_eq!(display_label(&m), "PR review: kstrat2001/darkmux@38031a5");

        m.description = "   ".into();
        assert_eq!(display_label(&m), "dispatch-code-reviewer-1785589698-5d6a-0");
    }

    /// Why: #2406.
    #[test]
    #[serial_test::serial]
    fn display_label_prefers_the_config_name_over_a_config_launched_missions_own_long_description() {
        // A guard, so a failed assertion cannot strand `DARKMUX_HOME` on a deleted directory. Why: #2682.
        let _home = DarkmuxHomeGuard::new();

        let mut m = mission("review-1788656497-cf872b", MissionStatus::Active);
        m.description = "(#2310 P4d) The code review, built on the shared mission building \
             blocks rather than a pipeline of its own: and, since P4d, the ONLY `review`: \
             the bespoke funnel launcher and its ten Tier-3 step kinds are deleted."
            .into();
        m.spec = Some(crate::crew::types::MissionSpec {
            config_id: "review".to_string(),
            inputs_fingerprint: "x".to_string(),
            origin: None,
        });

        let label = display_label(&m);

        assert_eq!(
            label, "Review",
            "the board must show the config's declared name, not its long description"
        );
    }

    /// Why: #2406.
    #[test]
    fn display_label_falls_back_to_description_when_no_config_resolves() {
        let mut m = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        m.description = "dispatch: code-reviewer".into();
        m.spec = Some(minted_spec()); // config_id: "dispatch" — not a real config

        assert_eq!(display_label(&m), "code-reviewer");
        assert_eq!(config_title(&m), None);
    }

    /// Why: #2406.
    #[test]
    #[serial_test::serial]
    fn description_note_is_the_first_sentence_capped_and_never_mid_identifier() {
        let _home = DarkmuxHomeGuard::new();

        let real_description = "The code review, built on the shared mission building blocks rather than \
             a pipeline of its own \u{2014} and, since P4d, the ONLY `review`: the bespoke funnel launcher \
             and its ten Tier-3 `review.*` step kinds were deleted, and the config now runs on generic blocks. \
             A second sentence."
            .to_string();

        let mut m = mission("review-1788656497-cf872b", MissionStatus::Active);
        m.description = real_description.clone();

        let note_without_config = description_note(&m);

        m.spec = Some(crate::crew::types::MissionSpec {
            config_id: "review".to_string(),
            inputs_fingerprint: "x".to_string(),
            origin: None,
        });
        let note = description_note(&m);

        assert_eq!(note_without_config, None);

        let note = note.expect("a config-launched mission with a non-empty description gets a note");
        assert!(
            note.chars().count() <= DESCRIPTION_NOTE_CAP_CHARS + 1, // +1 for the trailing "…"
            "must respect the board-row cap: {note:?} ({} chars)",
            note.chars().count()
        );
        assert!(note.ends_with('…'), "the true first sentence exceeds the cap, so it must be marked cut: {note:?}");
        assert!(
            !note.ends_with("review.…") && !note.ends_with("review."),
            "must never reproduce the original defect (cut inside the literal `review.*` step-kind name): {note:?}"
        );
        assert_eq!(
            note.matches('`').count() % 2,
            0,
            "an odd backtick count means the cut landed INSIDE a backtick-quoted identifier: {note:?}"
        );
        assert!(
            real_description.starts_with(note.trim_end_matches('…').trim_end()),
            "the note's text must be a verbatim PREFIX of the real description, not a rephrasing: {note:?}"
        );
    }

    /// Why: #2406.
    #[test]
    fn first_sentence_treats_a_mid_token_dot_as_punctuation_not_a_terminator() {
        let d = "This mentions `review.*` inline. Full stop.";
        assert_eq!(
            first_sentence(d),
            "This mentions `review.*` inline.",
            "a `.` immediately followed by a non-whitespace character is punctuation INSIDE a token, not a sentence boundary"
        );
    }

    /// Why: #1612.
    #[test]
    fn short_handle_finds_the_mint_discriminator_or_nothing() {
        assert_eq!(short_handle("review-1785400940-136e76"), Some("136e76"));
        assert_eq!(short_handle("dispatch-code-reviewer-1785589698-5d6a-0"), Some("5d6a"));
        assert_eq!(short_handle("doom-loop-m4"), None);
        assert_eq!(short_handle("104-daemon-observability"), None);
        assert!(short_handle("dispatch-x-1785589698-5d6a-0") != Some("0"));
    }

    /// Why: #1612.
    #[test]
    fn relative_age_is_one_unit_and_fits_its_column() {
        assert_eq!(relative_age(30, 0), "now");
        assert_eq!(relative_age(59, 0), "now");
        assert_eq!(relative_age(60, 0), "1m");
        assert_eq!(relative_age(3_599, 0), "59m");
        assert_eq!(relative_age(3_600, 0), "1h");
        assert_eq!(relative_age(86_399, 0), "23h");
        assert_eq!(relative_age(86_400, 0), "1d");
        assert_eq!(relative_age(2_591_999, 0), "29d");
        assert_eq!(relative_age(2_592_000, 0), "4w");
        assert_eq!(relative_age(0, 5_000), "now");
        for secs in [0u64, 61, 4_000, 90_000, 3_000_000, 60_000_000] {
            assert!(
                relative_age(secs, 0).chars().count() <= AGE_COLS,
                "{secs}s rendered wider than AGE_COLS"
            );
        }
    }

    /// Why: #1612.
    #[test]
    fn kind_glyph_separates_graphs_from_single_role_dispatches() {
        assert_eq!(kind_glyph(3), "◆");
        assert_eq!(kind_glyph(1), "•");
        assert_eq!(kind_glyph(0), "•");
        for total in [0, 1, 2, 9] {
            assert_eq!(kind_glyph(total).chars().count(), 1);
        }
    }

    /// Why: #1612.
    #[test]
    fn plan_layout_drops_the_handle_before_truncating_the_name() {
        let m = mission("review-1785400940-136e76", MissionStatus::Active);
        let name_cols = display_label(&m).chars().count();
        let handle_cols = short_handle(&m.id).unwrap().chars().count();

        let with_handle = name_cols + ROW_FIXED_COLS + HANDLE_GAP_COLS + handle_cols;
        let l = plan_layout([view(&m, 2, 1)].iter(), Some(with_handle), &mut BTreeMap::new());
        assert!(l.show_handle && !l.show_mix);
        assert_eq!(l.name_width, name_cols);

        let l = plan_layout([view(&m, 2, 1)].iter(), Some(with_handle - 1), &mut BTreeMap::new());
        assert!(!l.show_handle);
        assert_eq!(l.name_width, name_cols, "the name must not shrink while the handle is droppable");

        let l = plan_layout([view(&m, 2, 1)].iter(), Some(name_cols + ROW_FIXED_COLS - 1), &mut BTreeMap::new());
        assert!(!l.show_handle);
        assert!(l.name_width < name_cols);
    }

    /// Why: #1612.
    #[test]
    fn plan_layout_plans_no_handle_column_when_no_row_has_one() {
        let m = mission("doom-loop-m4", MissionStatus::Active);
        let l = plan_layout([view(&m, 2, 1)].iter(), Some(200), &mut BTreeMap::new());
        assert!(!l.show_handle);
        assert_eq!(l.handle_width, 0);
    }

    /// Why: #1569.
    #[test]
    #[serial_test::serial] // mutates DARKMUX_PANEL, a process-global
    fn panel_all_link_only_fires_inside_a_panel_and_never_when_already_unlimited() {
        let base = "http://127.0.0.1:8765/";
        std::env::remove_var("DARKMUX_PANEL");
        assert_eq!(panel_all_link(base, false), None);

        std::env::set_var("DARKMUX_PANEL", "mission-status");
        assert_eq!(
            panel_all_link(base, false).as_deref(),
            Some("http://127.0.0.1:8765/#lens=console&panel=mission-status&opt.all=all")
        );

        assert_eq!(panel_all_link(base, true), None);
        std::env::remove_var("DARKMUX_PANEL");
    }

    /// Why: #2782.
    #[test]
    #[serial_test::serial] // mutates DARKMUX_PANEL, a process-global
    fn board_link_base_in_a_panel_names_no_host() {
        std::env::set_var("DARKMUX_PANEL", "mission-status");
        let base = board_link_base();
        let url = mission_url(&base, "m-1");
        std::env::remove_var("DARKMUX_PANEL");
        assert_eq!(base, "/", "a panel link is root-relative, never a host");
        assert_eq!(url, "/#mission=m-1");
    }

    #[test]
    #[serial_test::serial]
    fn board_link_base_follows_the_configured_serve_port() {
        let prev = std::env::var("DARKMUX_SERVE_PORT").ok();
        std::env::set_var("DARKMUX_SERVE_PORT", "8799");
        let base = board_link_base();
        match prev {
            Some(v) => std::env::set_var("DARKMUX_SERVE_PORT", v),
            None => std::env::remove_var("DARKMUX_SERVE_PORT"),
        }
        assert!(base.contains(":8799/"), "must use the resolved port: {base}");
        assert!(
            !base.contains(":8765"),
            "the built-in literal must not survive a configured port: {base}"
        );
    }

    #[test]
    fn mission_url_percent_encodes_ids_that_are_not_path_safe() {
        let base = "http://127.0.0.1:8765/";
        assert_eq!(mission_url(base, "doom-loop-m4"), "http://127.0.0.1:8765/#mission=doom-loop-m4");
        // Why: #1563.
        assert_eq!(
            mission_url(base, "review-/tmp/x"),
            "http://127.0.0.1:8765/#mission=review-%2Ftmp%2Fx"
        );
        assert_eq!(
            mission_url(base, "a?b#c"),
            "http://127.0.0.1:8765/#mission=a%3Fb%23c"
        );
        assert_eq!(
            mission_url(base, "a-b_c.d~e"),
            "http://127.0.0.1:8765/#mission=a-b_c.d~e"
        );
    }

    /// Why: #1569.
    // Mutates the process-global colorize override, hence serial. Why: #1544.
    #[test]
    #[serial_test::serial]
    fn linkified_id_cell_pads_by_visible_width_not_byte_length() {
        style::set_colorize_override(Some(true));
        let id = ellipsize("m1", 12);
        let cell = format!(
            "{}{}",
            style::link(&mission_url("http://127.0.0.1:8765/", "m1"), &id),
            " ".repeat(12usize.saturating_sub(id.chars().count()))
        );
        style::set_colorize_override(None);

        assert!(cell.contains("\x1b]8;;"), "{cell:?}");
        let visible: String = strip_ansi(&cell);
        assert_eq!(visible, format!("{:<12}", "m1"), "visible width must match the plain cell");
    }

    /// Why: #2310.
    #[test]
    #[serial_test::serial]
    fn live_steps_for_reads_the_live_steps_of_a_terminal_phase() {
        let _home = DarkmuxHomeGuard::new();

        let m = mission("m1", MissionStatus::Finalized);
        let closed = phase("m1-p1", "m1", PhaseStatus::Complete);
        let step = |id: &str, status: crew::types::NodeStatus| {
            let s = crew::types::Step {
                id: id.to_string(),
                task_id: format!("{id}-task"),
                gate: None,
                kind: "procedural.noop".to_string(),
                status,
                config: serde_json::Value::Null,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            };
            crew::lifecycle::save_step("m1", "m1-p1", &s).unwrap();
        };
        step("s-done", crew::types::NodeStatus::Complete);
        step("s-planned", crew::types::NodeStatus::Planned);
        step("s-running", crew::types::NodeStatus::Running);

        let live = live_steps_for(&m, &[&closed]);

        assert_eq!(
            live.get("m1-p1").cloned(),
            Some(vec!["s-planned".to_string(), "s-running".to_string()]),
            "only the NON-terminal steps, and they must actually be read off disk: {live:?}"
        );
        let drifts = live_step_drifts(&m, &[&closed], &live);
        assert!(
            drifts.iter().any(|d| d.kind == DriftKind::PhaseTerminalLiveStep),
            "{drifts:?}"
        );
    }

    /// Why: #1569.
    // Mutates the process-global colorize override, hence serial. Why: #1544.
    #[test]
    #[serial_test::serial]
    fn a_narrowed_id_still_links_to_the_full_mission() {
        style::set_colorize_override(Some(true));
        let full = "dispatch-code-reviewer-1785570518-17301-0";
        let shown = ellipsize(full, 18);
        assert_ne!(shown, full, "precondition: this width must actually elide");
        assert!(shown.contains('…'), "{shown}");

        let cell = style::link(&mission_url("http://127.0.0.1:8765/", full), &shown);
        style::set_colorize_override(None);

        assert!(strip_ansi(&cell).contains('…'), "{cell:?}");
        assert!(cell.contains(&format!("#mission={full}")), "{cell:?}");
        assert!(!cell.contains(&format!("#mission={shown}")), "elided id must never be the target: {cell:?}");
    }

    fn strip_ansi(s: &str) -> String {
        let mut out = String::new();
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\x1b' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        out
    }

    #[test]
    fn ellipsize_preserves_short_ids_and_marks_truncated_ones() {
        assert_eq!(ellipsize("m1", 10), "m1");
        assert_eq!(ellipsize("m-0123456789", 12), "m-0123456789", "exact fit is untouched");
        let cut = ellipsize("m-0123456789", 6);
        assert_eq!(cut, "m-0…89");
        assert_eq!(cut.chars().count(), 6, "must not exceed the budget");
        assert_eq!(ellipsize("mécanique", 4), "mé…e");
        assert_eq!(ellipsize("m-0123456789", 1), "…");
    }

    #[test]
    fn ellipsize_keeps_suffix_discriminated_ids_distinguishable() {
        let a = ellipsize("dispatch-code-reviewer-1785386551-4b71-0", 20);
        let b = ellipsize("dispatch-code-reviewer-1785384819-157-0", 20);
        assert_ne!(a, b, "rows differing only by suffix must not render identically");
        assert!(a.ends_with("4b71-0"), "the discriminating suffix survives: {a}");
        assert!(a.starts_with("dispatch-"), "the identifying prefix survives: {a}");
        assert_eq!(a.chars().count(), 20);
    }

    /// Why: #2682.
    #[test]
    fn finalized_mission_with_an_open_phase_is_named_not_silently_accepted() {
        let m = mission("m1", MissionStatus::Finalized);
        let running = phase("s1", "m1", PhaseStatus::Running);
        let planned = phase("s2", "m1", PhaseStatus::Planned);
        let d = detect_drift(&m, &[&running, &planned], &BTreeMap::new(), None, None, 0, 14);
        assert_eq!(
            d.iter().map(|dr| dr.kind).collect::<Vec<_>>(),
            vec![DriftKind::MissionTerminalOpenPhase],
            "got: {d:?}"
        );
        assert!(d[0].detail.contains("s1") && d[0].detail.contains("s2"), "{}", d[0].detail);
        assert!(
            d[0].suggest.iter().any(|s| s.starts_with("darkmux mission abort m1 --phase s1")),
            "{:?}",
            d[0].suggest
        );

        let done = phase("s1", "m1", PhaseStatus::Complete);
        let torn = phase("s2", "m1", PhaseStatus::Abandoned);
        assert!(
            detect_drift(&m, &[&done, &torn], &BTreeMap::new(), None, None, 0, 14).is_empty(),
            "a reconciled Finalized mission must stay silent"
        );
    }

    /// Why: #2682.
    #[test]
    fn a_closed_mission_holding_live_steps_is_not_reported_twice() {
        let m = mission("m1", MissionStatus::Finalized);
        let running = phase("s1", "m1", PhaseStatus::Running);
        let mut live = BTreeMap::new();
        live.insert("s1".to_string(), vec!["step-1".to_string()]);

        let kinds: Vec<DriftKind> = detect_drift(&m, &[&running], &live, None, None, 0, 14)
            .iter()
            .map(|d| d.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![DriftKind::MissionTerminalLiveStep],
            "the step-level drift already speaks for this mission: {kinds:?}"
        );

        let kinds: Vec<DriftKind> = detect_drift(&m, &[&running], &BTreeMap::new(), None, None, 0, 14)
            .iter()
            .map(|d| d.kind)
            .collect();
        assert_eq!(kinds, vec![DriftKind::MissionTerminalOpenPhase], "got: {kinds:?}");
    }

    #[test]
    fn finalized_mission_all_terminal_is_clean() {
        let m = mission("m1", MissionStatus::Finalized);
        let s = phase("s1", "m1", PhaseStatus::Complete);
        assert!(detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 0, 14).is_empty());
    }

    #[test]
    fn active_mission_all_terminal_suggests_finalize() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("s1", "m1", PhaseStatus::Complete);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 0, 14);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, DriftKind::DoneNotFinalized);
        assert!(d[0].suggest[0].contains("mission finalize m1"));
    }

    #[test]
    fn active_mission_with_running_phase_is_clean() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("s1", "m1", PhaseStatus::Running);
        assert!(detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 0, 14).is_empty());
    }

    /// Why: #2682.
    #[test]
    fn active_mission_with_every_phase_abandoned_is_named_with_its_own_wording() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("s1", "m1", PhaseStatus::Abandoned);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 0, 14);
        assert_eq!(
            d.iter().map(|dr| dr.kind).collect::<Vec<_>>(),
            vec![DriftKind::AllPhasesTerminalNoneComplete],
            "got: {d:?}"
        );
        assert!(
            !d[0].detail.contains("looks done"),
            "the whole reason this is a separate kind: {}",
            d[0].detail
        );
        assert!(d[0].detail.contains("1 of 1 abandoned"), "{}", d[0].detail);

        let running = phase("s2", "m1", PhaseStatus::Running);
        assert!(
            detect_drift(&m, &[&s, &running], &BTreeMap::new(), None, None, 0, 14).is_empty(),
            "work still in flight is not this shape"
        );
        let complete = phase("s3", "m1", PhaseStatus::Complete);
        let kinds: Vec<DriftKind> = detect_drift(&m, &[&s, &complete], &BTreeMap::new(), None, None, 0, 14)
            .iter()
            .map(|dr| dr.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![DriftKind::DoneNotFinalized],
            "a mission that produced SOMETHING stays with the rule whose sentence fits it: the \
             two kinds must never both fire: {kinds:?}"
        );
        let closed = mission("m1", MissionStatus::Finalized);
        assert!(
            detect_drift(&closed, &[&s], &BTreeMap::new(), None, None, 0, 14).is_empty(),
            "an already-closed mission is not still open"
        );
    }

    #[test]
    fn mission_with_no_phases_is_clean() {
        let m = mission("m1", MissionStatus::Active);
        assert!(detect_drift(&m, &[], &BTreeMap::new(), None, None, 0, 14).is_empty());
    }


    #[test]
    fn stale_active_mission_past_threshold_drifts() {
        let mut m = mission("m1", MissionStatus::Active);
        m.started_ts = Some(0);
        let now = 15 * 86_400; // 15 days later
        let d = detect_drift(&m, &[], &BTreeMap::new(), None, None, now, 14);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].kind, DriftKind::StaleActive);
        assert!(d[0].detail.contains("15 day"));
    }

    /// Why: #1582.
    #[test]
    fn stale_active_actionable_commands_are_each_their_own_suggestion() {
        let mut m = mission("m1", MissionStatus::Active);
        m.started_ts = Some(0);
        let d = detect_drift(&m, &[], &BTreeMap::new(), None, None, 15 * 86_400, 14);
        let stale = d.iter().find(|dr| dr.kind == DriftKind::StaleActive).expect("stale-active drift");

        for want in ["darkmux mission abort m1", "darkmux mission finalize m1"] {
            let is_own_command = stale
                .suggest
                .iter()
                .any(|s| split_suggestion(s).0 == want);
            assert!(is_own_command, "`{want}` must be a suggestion's own verbatim command, not prose");
        }

        for s in &stale.suggest {
            let note = split_suggestion(s).1;
            assert!(
                !note.contains("darkmux mission abort") && !note.contains("darkmux mission finalize"),
                "rationale must not embed a runnable command (it would wrap): {note}"
            );
        }
    }

    /// Why: #1665.
    #[test]
    fn stale_active_phase_detail_suggestion_names_a_command_that_can_deliver_it() {
        let mut m = mission("m9", MissionStatus::Active);
        m.started_ts = Some(0);
        let d = detect_drift(&m, &[], &BTreeMap::new(), None, None, 15 * 86_400, 14);
        let stale = d.iter().find(|dr| dr.kind == DriftKind::StaleActive).expect("stale-active drift");
        let first_cmd = split_suggestion(&stale.suggest[0]).0;
        assert_eq!(
            first_cmd, "darkmux mission debrief m9 --json",
            "the phase-detail suggestion must be a real per-phase read, not `mission status --json` \
             (whose JSON carries only counts): got `{first_cmd}`"
        );
    }

    #[test]
    fn active_mission_within_staleness_threshold_is_clean() {
        let mut m = mission("m1", MissionStatus::Active);
        m.started_ts = Some(0);
        let now = 5 * 86_400; // only 5 days in — under the 14-day default
        assert!(detect_drift(&m, &[], &BTreeMap::new(), None, None, now, 14).is_empty());
    }

    #[test]
    fn active_mission_never_started_is_not_flagged_stale() {
        let m = mission("m1", MissionStatus::Active);
        assert!(m.started_ts.is_none());
        assert!(detect_drift(&m, &[], &BTreeMap::new(), None, None, 999 * 86_400, 14).is_empty());
    }

    #[test]
    fn active_mission_with_a_complete_phase_is_not_flagged_stale() {
        let mut m = mission("m1", MissionStatus::Active);
        m.started_ts = Some(0);
        let s = phase("s1", "m1", PhaseStatus::Complete);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 30 * 86_400, 14);
        assert!(!d.iter().any(|dr| dr.kind == DriftKind::StaleActive));
    }


    #[test]
    fn running_phase_session_drift_fires_when_local_status_is_abandoned() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), Some(RunStatus::Abandoned), Some(DispatchSessionEvidence::StaleNoTerminal), 0, 14);
        let kinds: Vec<DriftKind> = d.iter().map(|x| x.kind).collect();
        let hit = d
            .iter()
            .find(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead)
            .unwrap_or_else(|| panic!("no running-phase-execution-dead drift: {kinds:?}"));
        assert!(hit.detail.contains("p1"), "{}", hit.detail);
        assert!(
            hit.detail.contains("no evidence of life") || hit.detail.contains("no terminal record")
        );
        assert!(
            !hit.detail.to_lowercase().contains("crash")
                && !hit.detail.to_lowercase().contains("failed"),
            "must describe, not adjudicate: {}",
            hit.detail
        );
        assert!(
            // flow-action-guard:allow — the CLI verb, not an action
            hit.suggest.iter().any(|s| s.contains("mission abort")),
            "a genuinely stale session should still offer abort: {:?}",
            hit.suggest
        );
    }

    /// Why: #2682.
    #[test]
    fn running_phase_session_drift_stays_silent_with_no_attributable_session() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(
            &m,
            &[&s],
            &BTreeMap::new(),
            Some(RunStatus::Abandoned),
            Some(DispatchSessionEvidence::NoAttributableSession),
            0,
            14,
        );
        assert!(
            !d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead),
            "a mission with no attributable dispatch session must not be flagged as one whose \
             dispatch session died: {d:?}"
        );
    }

    #[test]
    fn running_phase_session_drift_stays_silent_when_evidence_is_missing() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), Some(RunStatus::Abandoned), None, 0, 14);
        assert!(!d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead), "{d:?}");
    }

    /// Why: #2682.
    #[test]
    fn running_phase_session_drift_recorded_end_describes_an_observed_stop() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(
            &m,
            &[&s],
            &BTreeMap::new(),
            Some(RunStatus::Abandoned),
            Some(DispatchSessionEvidence::RecordedEnd),
            0,
            14,
        );
        let hit = d
            .iter()
            .find(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead)
            .unwrap_or_else(|| panic!("no running-phase-execution-dead drift: {d:?}"));
        assert!(
            hit.detail.to_lowercase().contains("recorded") && hit.detail.to_lowercase().contains("ending"),
            "must describe the POSITIVE observation, not an absence: {}",
            hit.detail
        );
        assert!(
            !hit.detail.to_lowercase().contains("no evidence of life"),
            "a recorded end is a fact, not the same claim as silence: {}",
            hit.detail
        );
        assert!(
            // flow-action-guard:allow — the CLI verb, not an action
            hit.suggest.iter().any(|s| s.contains("mission abort")),
            "a positively recorded end is a reasonable abort case: {:?}",
            hit.suggest
        );
    }

    /// Why: #2682.
    #[test]
    fn running_phase_session_drift_names_every_running_phase_not_just_the_first() {
        let m = mission("m1", MissionStatus::Active);
        let p1 = phase("p1", "m1", PhaseStatus::Running);
        let p2 = phase("p2", "m1", PhaseStatus::Running);
        let d = detect_drift(
            &m,
            &[&p1, &p2],
            &BTreeMap::new(),
            Some(RunStatus::Abandoned),
            Some(DispatchSessionEvidence::StaleNoTerminal),
            0,
            14,
        );
        let hit = d
            .iter()
            .find(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead)
            .unwrap_or_else(|| panic!("no running-phase-execution-dead drift: {d:?}"));
        assert!(hit.detail.contains("p1"), "{}", hit.detail);
        assert!(hit.detail.contains("p2"), "{}", hit.detail);
    }

    /// Why: #2682.
    #[test]
    fn running_phase_session_drift_stays_clean_when_session_is_live() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), Some(RunStatus::Running), None, 0, 14);
        assert!(
            !d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead),
            "a live session must never fire this drift: {d:?}"
        );
    }

    #[test]
    fn running_phase_session_drift_stays_clean_when_status_is_unknown() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Running);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead), "{d:?}");
    }

    #[test]
    fn running_phase_session_drift_stays_clean_with_no_running_phase() {
        let m = mission("m1", MissionStatus::Active);
        let s = phase("p1", "m1", PhaseStatus::Planned);
        let d = detect_drift(&m, &[&s], &BTreeMap::new(), Some(RunStatus::Abandoned), Some(DispatchSessionEvidence::StaleNoTerminal), 0, 14);
        assert!(!d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead), "{d:?}");
    }

    /// Why: #2682.
    #[test]
    #[serial_test::serial]
    fn an_aged_active_mission_with_a_complete_phase_alongside_a_running_one_draws_nothing() {
        let _home = DarkmuxHomeGuard::new();
        // A 60s knob gives a 120s staleness budget, whatever the environment exported.
        let _budget = InactivityBudgetGuard::seconds(60);

        let now = now_unix();
        // Empty on purpose: every dispatch record has aged out of the scan window.
        let flows = tempfile::TempDir::new().unwrap();

        for (id, complete_phases) in [("aged-zero-complete", 0usize), ("aged-with-complete", 1usize)]
        {
            let mut m = mission(id, MissionStatus::Active);
            m.started_ts = Some(now.saturating_sub(30 * 86_400));
            let mut phases = vec![phase(&format!("{id}-run"), id, PhaseStatus::Running)];
            for n in 0..complete_phases {
                phases.push(phase(&format!("{id}-done-{n}"), id, PhaseStatus::Complete));
            }
            m.phase_ids = phases.iter().map(|p| p.id.clone()).collect();
            crew::lifecycle::save_mission(&m).unwrap();
            for p in &phases {
                crew::lifecycle::save_phase(p).unwrap();
            }

            // The same computation `darkmux run list` makes, not hand-typed.
            let local = darkmux_serve::local_dispatch_status(
                std::slice::from_ref(&m),
                flows.path(),
                &[],
            );
            let (status, evidence) = local
                .get(id)
                .copied()
                .unwrap_or_else(|| panic!("no local_dispatch_status entry for {id}"));
            assert_eq!(
                status,
                RunStatus::Abandoned,
                "fixture premise: `run list` must genuinely read {id} abandoned, or the \
                 silence below proves nothing"
            );
            assert_eq!(
                evidence,
                Some(DispatchSessionEvidence::NoAttributableSession),
                "fixture premise: the aged-out shape is the no-attributable-session road"
            );

            let phase_refs: Vec<&Phase> = phases.iter().collect();
            let kinds: Vec<DriftKind> = detect_drift(
                &m,
                &phase_refs,
                &BTreeMap::new(),
                Some(status),
                evidence,
                now,
                14,
            )
            .iter()
            .map(|d| d.kind)
            .collect();

            if complete_phases == 0 {
                assert_eq!(
                    kinds,
                    vec![DriftKind::StaleActive],
                    "the day-scale rule covers the zero-complete sibling: if this arm ever \
                     goes empty too, the narrowing below stopped being narrow"
                );
            } else {
                assert!(
                    kinds.is_empty(),
                    "documented as UNCOVERED in running_phase_session_drift's scope doc: if a \
                     rule starts firing here, update that doc rather than this assertion: \
                     {kinds:?}"
                );
            }
        }
    }


    /// Why: #2954.
    #[test]
    fn a_leftover_planned_phase_with_a_dead_session_draws_a_drift() {
        let m = mission("m1", MissionStatus::Active);
        let done = phase("p1", "m1", PhaseStatus::Complete);
        let left = phase("p2", "m1", PhaseStatus::Planned);
        for ev in [DispatchSessionEvidence::StaleNoTerminal, DispatchSessionEvidence::RecordedEnd] {
            let d = detect_drift(&m, &[&done, &left], &BTreeMap::new(), Some(RunStatus::Abandoned), Some(ev), 0, 14);
            let hit = d
                .iter()
                .find(|x| x.kind == DriftKind::PlannedPhaseNothingAdvances)
                .unwrap_or_else(|| panic!("no drift for {ev:?}: {d:?}"));
            assert!(hit.detail.contains("p2") && !hit.detail.contains("p1"), "{}", hit.detail);
            // flow-action-guard:allow — the CLI verbs, not actions
            assert!(hit.suggest.iter().any(|s| s.contains("mission finalize m1")), "{:?}", hit.suggest);
            // flow-action-guard:allow — the CLI verbs, not actions
            assert!(hit.suggest.iter().any(|s| s.contains("mission abort m1")), "{:?}", hit.suggest);
        }
    }

    /// Why: #2954.
    #[test]
    fn a_leftover_planned_phase_draws_nothing_unless_the_session_is_dead() {
        let kind = DriftKind::PlannedPhaseNothingAdvances;
        let stale = Some(DispatchSessionEvidence::StaleNoTerminal);
        let dead = Some(RunStatus::Abandoned);
        let active = mission("m1", MissionStatus::Active);
        let done = phase("p1", "m1", PhaseStatus::Complete);
        let left = phase("p2", "m1", PhaseStatus::Planned);
        let running = phase("p3", "m1", PhaseStatus::Running);
        let fires = |m: &Mission, ps: &[&Phase], st: Option<RunStatus>, ev: Option<DispatchSessionEvidence>| {
            detect_drift(m, ps, &BTreeMap::new(), st, ev, 0, 14).iter().any(|d| d.kind == kind)
        };
        assert!(fires(&active, &[&done, &left], dead, stale), "the positive shape");
        assert!(!fires(&active, &[&done, &left], Some(RunStatus::Running), stale), "live launch");
        assert!(!fires(&active, &[&done, &left], None, None), "unclassified");
        assert!(
            !fires(&active, &[&done, &left], dead, Some(DispatchSessionEvidence::NoAttributableSession)),
            "no dispatch observation"
        );
        assert!(!fires(&active, &[&done, &left], dead, None), "no evidence");
        assert!(!fires(&active, &[&done, &left, &running], dead, stale), "a Running phase is the sibling rule's");
        assert!(!fires(&active, &[&done], dead, stale), "nothing Planned");
        let closed = mission("m2", MissionStatus::Finalized);
        assert!(!fires(&closed, &[&done, &left], dead, stale), "closed mission");
    }


    #[derive(Clone, Copy, Debug)]
    enum MatrixFlow {
        NoRecords,
        LiveSession,
        StaleOpenSession,
        RecordedEnd,
        ErrorTerminal,
    }

    /// Why: #2682.
    #[test]
    #[serial_test::serial]
    fn board_vs_run_list_disagreement_matrix_is_exactly_as_documented() {
        let _home = DarkmuxHomeGuard::new();
        // A 60s knob gives a 120s staleness budget; the fixtures sit 90 minutes back.
        let _budget = InactivityBudgetGuard::seconds(60);

        let now = now_unix();
        let mission_statuses = [
            MissionStatus::Active,
            MissionStatus::Aborted,
            MissionStatus::Finalized,
        ];
        let phase_shapes = [
            None,
            Some(PhaseStatus::Planned),
            Some(PhaseStatus::Running),
            Some(PhaseStatus::Complete),
            Some(PhaseStatus::Abandoned),
        ];
        let flow_shapes = [
            MatrixFlow::NoRecords,
            MatrixFlow::LiveSession,
            MatrixFlow::StaleOpenSession,
            MatrixFlow::RecordedEnd,
            MatrixFlow::ErrorTerminal,
        ];

        let mut rows = 0usize;
        // Predicate 1: this rule stayed silent.
        let mut raw_rule_silent = 0usize;
        let mut real_rule_silent = 0usize;
        let mut per_status: BTreeMap<String, usize> = BTreeMap::new();
        // Predicate 2: the whole board stayed silent. The headline.
        let mut raw_board_silent = 0usize;
        let mut real_board_silent = 0usize;
        let mut board_per_status: BTreeMap<String, usize> = BTreeMap::new();
        let mut board_detail: Vec<String> = Vec::new();
        let mut detail: Vec<String> = Vec::new();

        for (mi, ms) in mission_statuses.iter().enumerate() {
            for (pi, ps) in phase_shapes.iter().enumerate() {
                for (fi, fs) in flow_shapes.iter().enumerate() {
                    rows += 1;
                    let id = format!("matrix-{mi}-{pi}-{fi}");
                    let mut m = mission(&id, *ms);
                    m.started_ts = Some(now.saturating_sub(90 * 60));
                    let phases: Vec<Phase> = ps
                        .map(|status| phase(&format!("{id}-p"), &id, status))
                        .into_iter()
                        .collect();
                    m.phase_ids = phases.iter().map(|p| p.id.clone()).collect();
                    crew::lifecycle::save_mission(&m).unwrap();
                    for p in &phases {
                        crew::lifecycle::save_phase(p).unwrap();
                    }

                    let flows = tempfile::TempDir::new().unwrap();
                    let session = format!("{id}-s");
                    let rec = |action: &str, ts: &str| {
                        serde_json::json!({
                            "ts": ts,
                            "action": action,
                            "session_id": session,
                            "mission_id": id,
                            "handle": "coder",
                        })
                        .to_string()
                    };
                    // A fixed past stamp: nothing can land on the wrong side of a UTC midnight.
                    let old = "2024-01-01T09:00:00Z";
                    let live = darkmux_flow::ts_utc_now();
                    let lines: Vec<String> = match fs {
                        MatrixFlow::NoRecords => Vec::new(),
                        MatrixFlow::LiveSession => vec![rec("dispatch.start", &live)],
                        MatrixFlow::StaleOpenSession => vec![rec("dispatch.start", old)],
                        MatrixFlow::RecordedEnd => {
                            vec![rec("dispatch.start", old), rec("session.end", old)]
                        }
                        MatrixFlow::ErrorTerminal => {
                            vec![rec("dispatch.start", old), rec("dispatch.error", old)]
                        }
                    };
                    if !lines.is_empty() {
                        std::fs::write(
                            flows.path().join(format!("{}.jsonl", darkmux_flow::day_utc_now())),
                            format!("{}\n", lines.join("\n")),
                        )
                        .unwrap();
                    }

                    let local = darkmux_serve::local_dispatch_status(
                        std::slice::from_ref(&m),
                        flows.path(),
                        &[],
                    );
                    let (status, evidence) = local
                        .get(&id)
                        .copied()
                        .unwrap_or_else(|| panic!("no local_dispatch_status entry for {id}"));

                    let phase_refs: Vec<&Phase> = phases.iter().collect();
                    // `now: 0` keeps the day-scale `stale_active_drift` out of the measurement.
                    let d = detect_drift(
                        &m,
                        &phase_refs,
                        &BTreeMap::new(),
                        Some(status),
                        evidence,
                        0,
                        14,
                    );

                    if status != RunStatus::Abandoned {
                        continue;
                    }
                    // A torn-down mission reads "aborted" on both surfaces: not a disagreement.
                    let counts_as_disagreement = *ms != MissionStatus::Aborted;
                    if !d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead) {
                        raw_rule_silent += 1;
                        if counts_as_disagreement {
                            real_rule_silent += 1;
                            *per_status.entry(format!("{ms:?}")).or_default() += 1;
                            detail.push(format!("{ms:?}/{ps:?}/{fs:?} evidence={evidence:?}"));
                        }
                    }
                    if d.is_empty() {
                        raw_board_silent += 1;
                        if counts_as_disagreement {
                            real_board_silent += 1;
                            *board_per_status.entry(format!("{ms:?}")).or_default() += 1;
                            board_detail
                                .push(format!("{ms:?}/{ps:?}/{fs:?} evidence={evidence:?}"));
                        }
                    }
                }
            }
        }

        // Printed so the counts can be re-derived with `-- --nocapture`.
        println!("matrix rows: {rows}");
        println!("rule-silent, raw (incl. Aborted): {raw_rule_silent}");
        println!("rule-silent, real disagreements:  {real_rule_silent}");
        println!("board-silent, raw (incl. Aborted): {raw_board_silent}");
        println!("board-silent, real disagreements:  {real_board_silent}");
        println!("per mission status (rule-silent): {per_status:?}");
        for line in &detail {
            println!("  · {line}");
        }
        println!("per mission status (board-silent): {board_per_status:?}");
        for line in &board_detail {
            println!("  ▪ {line}");
        }

        assert_eq!(rows, 75, "the matrix must stay 3 x 5 x 5");

        assert_eq!(
            raw_rule_silent, 53,
            "naive count changed: see this test's doc on the Aborted split: {detail:?}"
        );
        assert_eq!(real_rule_silent, 28, "the documented disagreement count moved: {detail:?}");
        assert_eq!(
            per_status.get("Active").copied(),
            Some(13),
            "Active breakdown moved: {per_status:?}"
        );
        assert_eq!(
            per_status.get("Finalized").copied(),
            Some(15),
            "Finalized breakdown moved: {per_status:?}"
        );

        assert_eq!(raw_board_silent, 25, "whole-board-silent raw count moved");
        assert_eq!(
            real_board_silent, 10,
            "(#2682 round 4) 29 before this round, 12 after; (#2954) 10 once a Planned phase with a dead session is drawn. Every remaining row is named, with \
             its reasoning, in `running_phase_session_drift`'s scope doc: if this number moves, \
             update that doc rather than this assertion: {board_detail:?}"
        );
        assert_eq!(
            board_per_status.get("Active").copied(),
            Some(5),
            "Active board-silent breakdown moved: {board_detail:?}"
        );
        assert_eq!(
            board_per_status.get("Finalized").copied(),
            Some(5),
            "Finalized board-silent breakdown moved: only the all-terminal-phases rows should \
             remain; a Finalized mission holding a Planned/Running phase now draws \
             `mission-terminal-open-phase`: {board_detail:?}"
        );
    }

    /// Why: #2682.
    #[test]
    #[serial_test::serial]
    fn cli_board_and_run_list_agree_on_a_crashed_local_mission() {
        let guard = DarkmuxHomeGuard::new();
        let tmp_path = guard.path();

        let mut m = mission("dispatch-crashed-2682", MissionStatus::Active);
        m.phase_ids = vec!["p-crash".to_string()];
        // Stale under any inactivity budget, without pinning a literal "now".
        m.started_ts = Some(1_700_000_000);
        crew::lifecycle::save_mission(&m).unwrap();
        let mut running_phase = phase("p-crash", "dispatch-crashed-2682", PhaseStatus::Running);
        running_phase.task_ids = vec!["t-crash".to_string()];
        crew::lifecycle::save_phase(&running_phase).unwrap();
        let task = crew::types::Task {
            repo_root: None,
            branch: None,
            run_on: crew::types::default_run_on(),
            id: "t-crash".to_string(),
            phase_id: "p-crash".to_string(),
            description: "d".to_string(),
            display_name: None,
            step_ids: vec!["s-crash".to_string()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: Some("coder".to_string()),
            profile_name: None,
            workdir: None,
            image: None,
        };
        crew::lifecycle::save_task("dispatch-crashed-2682", &task).unwrap();
        let step = crew::types::Step {
            id: "s-crash".to_string(),
            task_id: "t-crash".to_string(),
            gate: None,
            kind: "dispatch.internal".to_string(),
            status: crew::types::NodeStatus::Running,
            config: serde_json::json!({ "session_id": "crew-dispatch-coder-2682" }),
            started_ts: Some(1_700_000_000),
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        crew::lifecycle::save_step("dispatch-crashed-2682", "p-crash", &step).unwrap();

        let flows_dir = tmp_path.join("flows");
        std::fs::create_dir_all(&flows_dir).unwrap();
        let day = darkmux_flow::day_utc_now();
        let mut f = std::fs::File::create(flows_dir.join(format!("{day}.jsonl"))).unwrap();
        use std::io::Write as _;
        writeln!(
            f,
            "{}",
            serde_json::json!({
                "ts": "2024-01-01T09:00:00Z",
                "action": "dispatch.start",
                "session_id": "crew-dispatch-coder-2682",
                "mission_id": "dispatch-crashed-2682",
                "handle": "coder",
            })
        )
        .unwrap();
        drop(f);

        let runs = darkmux_serve::build_runs(&flows_dir, None, &[]);
        let run = runs
            .iter()
            .find(|r| r.id == "dispatch-crashed-2682")
            .unwrap_or_else(|| panic!("no Run for the crashed mission: {runs:?}"));

        assert_eq!(
            run.status,
            RunStatus::Abandoned,
            "fixture must actually reproduce the crashed-session shape: {run:?}"
        );

        let local = darkmux_serve::local_dispatch_status(std::slice::from_ref(&m), &flows_dir, &[]);
        let (local_status, local_evidence) = local
            .get(&m.id)
            .copied()
            .unwrap_or_else(|| panic!("no local_dispatch_status entry for {}", m.id));
        assert_eq!(
            local_status,
            RunStatus::Abandoned,
            "local_dispatch_status disagreed with build_runs for the same crashed fixture"
        );
        assert_eq!(
            local_evidence,
            Some(darkmux_serve::DispatchSessionEvidence::StaleNoTerminal),
            "a session with a start but no terminal, past the staleness budget, must read \
             StaleNoTerminal: got {local_evidence:?}"
        );

        let d = detect_drift(
            &m,
            &[&running_phase],
            &BTreeMap::new(),
            Some(local_status),
            local_evidence,
            0,
            14,
        );

        assert!(
            d.iter().any(|dr| dr.kind == DriftKind::RunningPhaseExecutionDead),
            "`darkmux run list` reads this mission Abandoned but the board stayed clean: {d:?}"
        );
        drop(guard);
    }


    /// Why: #2310.
    #[test]
    fn terminal_phase_holding_a_non_terminal_step_drifts() {
        let done = phase("p2", "m1", PhaseStatus::Complete);
        let mut m = mission("m1", MissionStatus::Finalized);
        m.phase_ids = vec!["p2".to_string()];
        let live = BTreeMap::from([(
            "p2".to_string(),
            vec!["s-dep".to_string(), "s-chain".to_string()],
        )]);

        let d = detect_drift(&m, &[&done], &live, None, None, 0, 14);
        let hit = d
            .iter()
            .find(|dr| dr.kind == DriftKind::PhaseTerminalLiveStep)
            .unwrap_or_else(|| panic!("no step-level drift: {:?}", d.iter().map(|x| x.kind).collect::<Vec<_>>()));
        assert!(hit.detail.contains("s-dep") && hit.detail.contains("s-chain"), "{}", hit.detail);
        assert!(hit.suggest.iter().any(|c| c.contains("mission finalize m1")), "{:?}", hit.suggest);
    }

    /// Why: #2310.
    #[test]
    fn terminal_mission_holding_a_non_terminal_step_drifts() {
        let open = phase("p1", "m1", PhaseStatus::Running);
        let mut m = mission("m1", MissionStatus::Aborted);
        m.phase_ids = vec!["p1".to_string()];
        let live = BTreeMap::from([("p1".to_string(), vec!["s-1".to_string()])]);

        let d = detect_drift(&m, &[&open], &live, None, None, 0, 14);
        assert!(
            d.iter().any(|dr| dr.kind == DriftKind::MissionTerminalLiveStep && dr.detail.contains("s-1")),
            "{:?}",
            d.iter().map(|x| x.kind).collect::<Vec<_>>()
        );
        assert!(!d.iter().any(|dr| dr.kind == DriftKind::PhaseTerminalLiveStep));
    }

    /// Why: #2310.
    #[test]
    fn live_steps_under_a_running_phase_of_an_active_mission_are_not_drift() {
        let open = phase("p1", "m1", PhaseStatus::Running);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = vec!["p1".to_string()];
        let live = BTreeMap::from([("p1".to_string(), vec!["s-1".to_string()])]);

        let d = detect_drift(&m, &[&open], &live, None, None, 0, 14);
        assert!(
            !d.iter().any(|dr| matches!(dr.kind, DriftKind::PhaseTerminalLiveStep | DriftKind::MissionTerminalLiveStep)),
            "{:?}",
            d.iter().map(|x| x.kind).collect::<Vec<_>>()
        );
    }

    fn suggests_aborting_a_phase(drift: &Drift) -> bool {
        // flow-action-guard:allow — a CLI command a suggestion must not contain, not a flow action
        drift.suggest.iter().any(|c| c.contains("mission abort") && c.contains("--phase"))
    }


    #[test]
    fn planned_phase_after_abandoned_phase_no_longer_flags_unreachable() {
        let mut dead = phase("dead", "m1", PhaseStatus::Abandoned);
        dead.abandoned_ts = Some(1);
        let blocked = phase("blocked", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = vec!["dead".to_string(), "blocked".to_string()];

        let d = detect_drift(&m, &[&dead, &blocked], &BTreeMap::new(), None, None, 0, 14);
        assert!(
            !d.iter().any(suggests_aborting_a_phase),
            "the phase-order rule is retired (#2406): {d:?}"
        );
    }

    #[test]
    fn siblings_blocked_by_one_dead_ancestor_no_longer_flags_unreachable() {
        let mut dead = phase("dead", "m1", PhaseStatus::Abandoned);
        dead.abandoned_ts = Some(1);
        let a = phase("blocked-a", "m1", PhaseStatus::Planned);
        let b = phase("blocked-b", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = ["dead", "blocked-a", "blocked-b"].map(String::from).to_vec();

        let d = detect_drift(&m, &[&dead, &a, &b], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(suggests_aborting_a_phase), "{d:?}");
    }

    #[test]
    fn bare_abort_caveat_no_longer_offered_because_the_drift_is_gone() {
        let healthy = phase("healthy", "m1", PhaseStatus::Planned);
        let mut dead = phase("dead", "m1", PhaseStatus::Abandoned);
        dead.abandoned_ts = Some(1);
        let blocked = phase("blocked", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = ["healthy", "dead", "blocked"].map(String::from).to_vec();

        let d = detect_drift(&m, &[&healthy, &dead, &blocked], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(suggests_aborting_a_phase), "{d:?}");
    }

    #[test]
    fn a_running_phase_after_the_dead_ancestor_still_not_flagged() {
        let mut dead = phase("dead", "m1", PhaseStatus::Abandoned);
        dead.abandoned_ts = Some(1);
        let running = phase("in-flight", "m1", PhaseStatus::Running);
        let blocked = phase("blocked", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = ["dead", "in-flight", "blocked"].map(String::from).to_vec();

        let d = detect_drift(&m, &[&dead, &running, &blocked], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(suggests_aborting_a_phase), "{d:?}");
    }

    #[test]
    fn planned_phase_after_healthy_phase_is_not_flagged_unreachable() {
        let done = phase("done", "m1", PhaseStatus::Complete);
        let next = phase("next", "m1", PhaseStatus::Planned);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = vec!["done".to_string(), "next".to_string()];

        let d = detect_drift(&m, &[&done, &next], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(suggests_aborting_a_phase));
    }

    #[test]
    fn non_planned_phase_after_abandoned_phase_is_not_flagged() {
        let dead = phase("dead", "m1", PhaseStatus::Abandoned);
        let done = phase("done", "m1", PhaseStatus::Complete);
        let mut m = mission("m1", MissionStatus::Active);
        m.phase_ids = vec!["dead".to_string(), "done".to_string()];

        let d = detect_drift(&m, &[&dead, &done], &BTreeMap::new(), None, None, 0, 14);
        assert!(!d.iter().any(suggests_aborting_a_phase));
    }

    /// Why: #2406.
    #[test]
    fn doom_loop_m4_mission_status_fixture_no_longer_flags_unreachable() {
        let m = Mission {
            id: "doom-loop-m4".to_string(),
            description: "M4 doom-loop arc".to_string(),
            status: MissionStatus::Active,
            phase_ids: vec![
                "runtime-capture".to_string(),
                "file-match".to_string(),
                "sovereignty-verbs".to_string(),
                "validate-cure".to_string(),
            ],
            created_ts: 1_782_141_824,
            started_ts: Some(1_782_141_824),
            finalized_ts: None,
            source_input: None,
            ticket: None,
            spec: None,
            machine: None,
        };
        let runtime_capture = phase("runtime-capture", "doom-loop-m4", PhaseStatus::Planned);
        let mut file_match = phase("file-match", "doom-loop-m4", PhaseStatus::Abandoned);
        file_match.started_ts = Some(1_782_141_937);
        file_match.abandoned_ts = Some(1_782_147_136);
        let sovereignty_verbs =
            phase("sovereignty-verbs", "doom-loop-m4", PhaseStatus::Planned);
        let validate_cure = phase("validate-cure", "doom-loop-m4", PhaseStatus::Planned);
        let phases: Vec<&Phase> =
            vec![&runtime_capture, &file_match, &sovereignty_verbs, &validate_cure];

        let now = now_unix(); // real elapsed time since the real started_ts
        let d = detect_drift(&m, &phases, &BTreeMap::new(), None, None, now, 14);

        assert!(
            d.iter().any(|dr| dr.kind == DriftKind::StaleActive),
            "doom-loop-m4 has sat at 0/4 phases for weeks: must still flag stale-active: {d:?}"
        );
        assert!(
            !d.iter().any(suggests_aborting_a_phase),
            "the phase-order rule is retired (#2406): no phase in this fixture should be \
             flagged unreachable any more: {d:?}"
        );
        assert_eq!(d.len(), 1, "only stale-active should fire now: {d:?}");
    }

    /// Why: #2406.
    #[test]
    fn a_planned_phase_after_an_abandoned_one_that_actually_goes_on_to_run_is_never_told_to_abort() {
        let mut review = phase("review", "review-1788656497-cf872b", PhaseStatus::Abandoned);
        review.abandoned_ts = Some(1_788_657_000);
        let deliver = phase("deliver", "review-1788656497-cf872b", PhaseStatus::Planned);
        let mut m = mission("review-1788656497-cf872b", MissionStatus::Active);
        m.phase_ids = vec!["review".to_string(), "deliver".to_string()];
        m.started_ts = Some(1_788_656_497);

        let d = detect_drift(&m, &[&review, &deliver], &BTreeMap::new(), None, None, 1_788_657_100, 14);

        assert!(
            !d.iter().any(suggests_aborting_a_phase),
            "must never flag `deliver` unreachable while it is legitimately about to run: {d:?}"
        );
        assert!(
            !d.iter().any(|dr| dr.suggest.iter().any(|c| c.contains("--phase deliver"))),
            "must never suggest aborting the phase that is about to complete: {d:?}"
        );
    }

    #[test]
    fn progress_bar_rounds_sensibly() {
        assert_eq!(progress_bar(0, 1), "░░░░");
        assert_eq!(progress_bar(1, 1), "▓▓▓▓");
        assert_eq!(progress_bar(1, 2), "▓▓░░");
        assert_eq!(progress_bar(0, 0), "····");
    }


    fn minted_spec() -> MissionSpec {
        MissionSpec { config_id: "dispatch".to_string(), inputs_fingerprint: "x".to_string(), origin: None }
    }

    #[test]
    fn partition_visibility_keeps_named_and_collapses_minted_when_filtering() {
        let named = mission("doom-loop-m4", MissionStatus::Active);
        let mut minted = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        minted.spec = Some(minted_spec());
        let views = [view(&named, 1, 0), view(&minted, 1, 0)];

        let (visible, hidden) = partition_visibility(&views, false);
        assert_eq!(visible.iter().map(|v| v.m.id.as_str()).collect::<Vec<_>>(), vec!["doom-loop-m4"]);
        assert_eq!(
            hidden.iter().map(|v| v.m.id.as_str()).collect::<Vec<_>>(),
            vec!["dispatch-code-reviewer-1785589698-5d6a-0"]
        );
    }

    #[test]
    fn partition_visibility_all_shows_everything_and_hides_nothing() {
        let named = mission("doom-loop-m4", MissionStatus::Active);
        let mut minted = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        minted.spec = Some(minted_spec());
        let views = [view(&named, 1, 0), view(&minted, 1, 0)];

        let (visible, hidden) = partition_visibility(&views, true);
        assert_eq!(visible.len(), 2, "`--all` must show every mission, minted or named");
        assert!(hidden.is_empty(), "`--all` must hide nothing");
    }

    /// Why: #1709.
    #[test]
    fn the_default_board_includes_minted_run_instances() {
        let named = mission("doom-loop-m4", MissionStatus::Finalized);
        let mut minted = mission("review-1786150410-209398", MissionStatus::Finalized);
        minted.spec = Some(minted_spec());
        let views = [view(&named, 1, 0), view(&minted, 1, 0)];

        let (visible, hidden) = board_partition(&views, false);
        assert!(
            visible.iter().any(|v| v.m.id == "review-1786150410-209398"),
            "today's run instance must be ON the default board, not in a footer"
        );
        assert!(hidden.is_empty(), "nothing is filtered out unless --named asks for it");

        let (visible, hidden) = board_partition(&views, true);
        assert_eq!(visible.iter().map(|v| v.m.id.as_str()).collect::<Vec<_>>(), vec!["doom-loop-m4"]);
        assert_eq!(hidden.len(), 1, "--named filters the minted run out");
    }

    #[test]
    fn hidden_run_summary_is_none_when_nothing_is_hidden() {
        assert_eq!(hidden_run_summary(0, 0), None);
    }

    #[test]
    fn hidden_run_summary_names_the_count_and_pluralizes() {
        assert_eq!(
            hidden_run_summary(1, 0).unwrap(),
            "+1 run instance filtered out: drop `--named` to include them, or see the runs lens"
        );
        assert_eq!(
            hidden_run_summary(32, 0).unwrap(),
            "+32 run instances filtered out: drop `--named` to include them, or see the runs lens"
        );
    }

    #[test]
    fn hidden_run_summary_surfaces_hidden_actionable_runs() {
        assert_eq!(
            hidden_run_summary(32, 2).unwrap(),
            "+32 run instances filtered out, 2 need attention: drop `--named` to include them, \
             or see the runs lens"
        );
        assert_eq!(
            hidden_run_summary(3, 1).unwrap(),
            "+3 run instances filtered out, 1 needs attention: drop `--named` to include them, \
             or see the runs lens"
        );
    }

    #[test]
    fn attention_rollup_is_clean_only_when_both_counts_are_zero() {
        let (clean, msg) = attention_rollup(0, 0, None, false, true);
        assert!(clean);
        assert_eq!(msg, "✓ board is clean: every mission's phases are reconciled");
    }

    #[test]
    fn attention_rollup_names_a_hidden_only_attention_item() {
        let (clean, msg) = attention_rollup(0, 1, Some(HiddenBy::Filtered), false, true);
        assert!(!clean, "a hidden actionable run must never look like a clean board");
        assert!(msg.contains("1 filtered-out run instance needs attention"), "{msg}");
        assert!(msg.contains("--named"), "{msg}");

        let (clean, msg) = attention_rollup(0, 2, Some(HiddenBy::Filtered), false, true);
        assert!(!clean);
        assert!(msg.contains("2 filtered-out run instances need attention"), "{msg}");
        assert!(msg.contains("--named"), "{msg}");
    }

    #[test]
    fn attention_rollup_uses_the_existing_wording_when_visible_missions_need_attention() {
        let (clean, msg) = attention_rollup(3, 0, None, false, true);
        assert!(!clean);
        assert_eq!(msg, "3 missions need attention: run the suggested commands above to reconcile");

        let (_, msg) = attention_rollup(1, 0, None, false, true);
        assert_eq!(msg, "1 mission needs attention: run the suggested commands above to reconcile");
    }

    #[test]
    fn attention_rollup_tail_reflects_hidden_drift_and_panel_presence() {
        let (_, msg) = attention_rollup(3, 0, Some(HiddenBy::Paginated), false, true);
        assert!(msg.ends_with("(some are hidden: `--all` to see them)"), "{msg}");

        let (_, msg) = attention_rollup(3, 0, Some(HiddenBy::Paginated), true, true);
        assert!(msg.ends_with("(some are hidden: open the full board above)"), "{msg}");

        let (_, msg) = attention_rollup(3, 0, None, false, true);
        assert!(!msg.contains("hidden"), "{msg}");
    }

    /// Why: #1709.
    #[test]
    fn attention_rollup_tail_names_the_cure_for_filtered_rows() {
        for panel in [false, true] {
            let (_, msg) = attention_rollup(3, 2, Some(HiddenBy::Filtered), panel, true);
            assert!(msg.ends_with("(some are hidden: drop `--named` to see them)"), "{msg}");
        }
        let (_, msg) = attention_rollup(3, 2, Some(HiddenBy::Both), false, true);
        assert!(msg.ends_with("(some are hidden: drop `--named` and add `--all`)"), "{msg}");
        let (_, msg) = attention_rollup(3, 2, Some(HiddenBy::Both), true, true);
        assert!(msg.ends_with("(some are hidden: drop `--named` and open the full board above)"), "{msg}");
    }

    #[test]
    fn hidden_by_is_none_only_when_nothing_is_hidden() {
        assert_eq!(HiddenBy::of(false, false), None);
        assert_eq!(HiddenBy::of(true, false), Some(HiddenBy::Paginated));
        assert_eq!(HiddenBy::of(false, true), Some(HiddenBy::Filtered));
        assert_eq!(HiddenBy::of(true, true), Some(HiddenBy::Both));
    }


    #[test]
    fn attention_rollup_never_shows_the_green_checkmark_when_the_fleet_read_is_incomplete() {
        let (clean, msg) = attention_rollup(0, 0, None, false, false);
        assert!(!clean, "an incomplete fleet read must never render as the clean checkmark");
        assert!(!msg.starts_with('✓'), "{msg}");
        assert!(
            msg.contains("did not complete") || msg.contains("fleet"),
            "the message must name the fleet gap, got: {msg}"
        );
    }

    #[test]
    fn attention_rollup_still_says_board_is_clean_when_fleet_is_off_or_ok() {
        let (clean, msg) = attention_rollup(0, 0, None, false, true);
        assert!(clean);
        assert_eq!(msg, "✓ board is clean: every mission's phases are reconciled");
    }

    #[test]
    fn attention_rollup_names_the_fleet_gap_even_when_local_missions_need_attention() {
        let (_, msg) = attention_rollup(3, 0, None, false, false);
        assert!(msg.contains("3 missions need attention"), "{msg}");
        assert!(msg.contains("fleet"), "the local-attention branch must still name the fleet gap: {msg}");
    }

    #[test]
    fn board_json_is_complete_regardless_of_what_a_human_board_would_hide() {
        let named = mission("doom-loop-m4", MissionStatus::Active);
        let mut minted = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        minted.spec = Some(minted_spec());
        let views = vec![view(&named, 1, 0), drifted(&minted)];

        let payload = board_value(&views, &[], &SourceState::Off);
        let ids: Vec<&str> =
            payload["missions"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 2, "both named and minted missions must be present");
        assert!(ids.contains(&"doom-loop-m4"));
        assert!(ids.contains(&"dispatch-code-reviewer-1785589698-5d6a-0"));
        assert_eq!(payload["summary"]["total"], 2);
        assert_eq!(payload["summary"]["needs_attention"], 1);
    }


    #[test]
    fn phase_mix_names_a_degraded_phase_instead_of_folding_it_into_complete() {
        let m = mission("m1", MissionStatus::Finalized);
        let v = view_with_degraded(&m, 2, 1, 0);
        assert_eq!(phase_mix(&v), "2 complete · 1 degraded");

        assert_eq!(phase_mix(&view(&m, 3, 0)), "3 complete");
    }

    #[test]
    fn a_degraded_phase_still_counts_as_progress() {
        let m = mission("m1", MissionStatus::Finalized);
        let v = view_with_degraded(&m, 2, 1, 0);
        assert_eq!(v.done(), 3, "2 clean + 1 degraded = 3 phases that finished and produced");
        assert_eq!(v.total, 3);
        assert_eq!(progress_bar(v.done(), v.total), "▓▓▓▓", "a fully-terminal mission reads full");
    }

    #[test]
    fn board_json_carries_degraded_as_its_own_bucket_and_still_sums_to_total() {
        let m = mission("m1", MissionStatus::Finalized);
        let v = view_with_degraded(&m, 2, 1, 0);
        let payload = board_value(std::slice::from_ref(&v), &[], &SourceState::Off);
        let phases = &payload["missions"][0]["phases"];
        assert_eq!(phases["complete"], 2, "the degraded phase must NOT be folded in here");
        assert_eq!(phases["degraded"], 1);
        assert_eq!(phases["total"], 3);
        let sum = ["complete", "degraded", "running", "planned", "abandoned"]
            .iter()
            .map(|k| phases[*k].as_u64().unwrap())
            .sum::<u64>();
        assert_eq!(sum, phases["total"].as_u64().unwrap(), "the buckets must partition `total`");
    }


    fn flow_record(
        mission_id: &str,
        machine_id: &str,
        action: &str,
        ts: &str,
        session_id: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "mission_id": mission_id,
            "machine_id": machine_id,
            "action": action,
            "ts": ts,
            "session_id": session_id,
        })
    }

    fn with_isolated_darkmux_home<R>(f: impl FnOnce() -> R) -> R {
        let _home = DarkmuxHomeGuard::new();
        f()
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_surfaces_a_mission_seen_only_via_the_shared_stream() {
        with_isolated_darkmux_home(|| {
            let flows = tempfile::tempdir().unwrap();
            // Recent, never a literal: the scan window rolls with the wall clock. Why: #2754.
            let ts = darkmux_flow::ts_utc_now();
            let fleet = vec![
                flow_record("review-peer-1", "hub", "mission.start", &ts, "s1"),
                flow_record("review-peer-1", "hub", "mission.close", &ts, "s1"),
            ];
            let known = std::collections::HashSet::new();
            let peer = peer_mission_runs(flows.path(), &fleet, &known);
            assert_eq!(peer.len(), 1, "a peer-only mission must produce exactly one row: {peer:?}");
            assert_eq!(peer[0].id, "review-peer-1");
            assert_eq!(peer[0].machine.as_deref(), Some("hub"));
            assert!(!peer[0].tracked, "an observed-not-owned row must be marked untracked");
            assert_eq!(peer[0].status, RunStatus::Complete);
        });
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_is_empty_on_a_standalone_install_with_no_fleet_records() {
        with_isolated_darkmux_home(|| {
            let flows = tempfile::tempdir().unwrap();
            let known = std::collections::HashSet::new();
            let peer = peer_mission_runs(flows.path(), &[], &known);
            assert!(peer.is_empty(), "a standalone install must see no peer missions: {peer:?}");
        });
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_a_still_running_peer_reads_running() {
        let _budget = InactivityBudgetGuard::seconds(600);
        with_isolated_darkmux_home(|| {
            let flows = tempfile::tempdir().unwrap();
            let now = now_unix();
            let recent = chrono_like_ts(now.saturating_sub(5));
            let fleet = vec![flow_record("review-peer-2", "peer-2", "mission.start", &recent, "s2")];
            let known = std::collections::HashSet::new();
            let peer = peer_mission_runs(flows.path(), &fleet, &known);
            assert_eq!(peer.len(), 1, "{peer:?}");
            assert_eq!(
                peer[0].status,
                RunStatus::Running,
                "a fresh, non-terminal record must read live"
            );
        });
    }

    #[test]
    #[serial_test::serial]
    fn peer_mission_runs_excludes_a_locally_known_mission_id() {
        with_isolated_darkmux_home(|| {
            let flows = tempfile::tempdir().unwrap();
            // Recent, or the record ages out before the filter runs and the test proves nothing. Why: #2754.
            let ts = darkmux_flow::ts_utc_now();
            let fleet = vec![flow_record("review-local-1", "hub", "mission.start", &ts, "s1")];
            let mut known = std::collections::HashSet::new();
            known.insert("review-local-1".to_string());
            let peer = peer_mission_runs(flows.path(), &fleet, &known);
            assert!(
                peer.is_empty(),
                "a mission in `known_mission_ids` must never surface as a peer row: {peer:?}"
            );
        });
    }

    fn chrono_like_ts(secs: u64) -> String {
        // By hand (no chrono dependency here), via civil-from-days.
        let days = secs / 86_400;
        let rem = secs % 86_400;
        let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
        // Howard Hinnant's civil_from_days: days since epoch to (y, m, d).
        let z = days as i64 + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe as i64 + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let mth = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if mth <= 2 { y + 1 } else { y };
        format!("{y:04}-{mth:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
    }

    #[test]
    fn peer_status_word_distinguishes_silent_from_aborted_from_running() {
        assert_eq!(peer_status_word(RunStatus::Running, None), "running");
        assert_eq!(peer_status_word(RunStatus::Complete, None), "complete");
        assert_eq!(peer_status_word(RunStatus::Degraded, None), "degraded");
        assert_eq!(
            peer_status_word(RunStatus::Abandoned, Some(AbandonReason::Aborted)),
            "aborted",
            "a real `mission abort` record must read as a deliberate teardown"
        );
        assert_eq!(
            peer_status_word(RunStatus::Abandoned, Some(AbandonReason::NoTerminal)),
            "silent (no terminal record seen)",
            "no terminal record and not live must NOT be worded as a verdict: darkmux describes, \
             never adjudicates"
        );
        assert_eq!(
            peer_status_word(RunStatus::Abandoned, None),
            "silent (no terminal record seen)",
            "the reason-less Abandoned case (defensive) must fall to the same honest wording"
        );
        assert_eq!(peer_status_word(RunStatus::Error, None), "error");
        assert_eq!(peer_status_word(RunStatus::Planned, None), "planned");
        assert_eq!(peer_status_word(RunStatus::Unparseable, None), "unparseable");
    }

    #[test]
    fn fleet_scope_note_is_silent_for_ok_and_off() {
        assert_eq!(fleet_scope_note(&SourceState::Ok), None);
        assert_eq!(fleet_scope_note(&SourceState::Off), None);
    }

    #[test]
    fn fleet_scope_note_names_an_unreachable_fleet_without_hanging_or_adjudicating() {
        // Never echoes the source detail: a Redis error can carry a password. Why: #661.
        let note = fleet_scope_note(&SourceState::Unavailable { detail: "could not reach Redis" })
            .expect("an unavailable fleet read must be disclosed, not swallowed");
        assert!(note.contains("could not reach the shared stream"), "{note}");
        assert!(!note.contains("could not reach Redis"), "the raw `detail` must never leak: {note}");
    }

    #[test]
    fn fleet_scope_note_names_a_stale_fleet_snapshot_with_its_age() {
        let note = fleet_scope_note(&SourceState::Stale { age_ms: 125_000, detail: "x" })
            .expect("a stale fleet read must be disclosed");
        assert!(note.contains("2m"), "the age must be legible: {note}");
        assert!(!note.contains('x'), "the raw `detail` must never leak: {note}");
    }

    #[test]
    fn board_json_carries_peer_missions_and_fleet_state() {
        let peer_run = Run {
            id: "review-peer-3".to_string(),
            kind: RunKind::Mission,
            status: RunStatus::Running,
            machine: Some("peer-3".to_string()),
            machine_uid: None,
            route: None,
            role: None,
            model: None,
            started_ts: Some(100),
            completed_ts: None,
            updated_ts: Some(100),
            tracked: false,
            dispatch_id: None,
            abandoned_reason: None,
            tokens: None,
            workload: None,
            verify_passed: None,
            relay: None,
            receive_key: 0,
            not_reporting: false,
            activity: None,
            activity_elapsed_ms: None,
        };
        let payload = board_value(&[], std::slice::from_ref(&peer_run), &SourceState::Ok);
        assert_eq!(payload["peer_missions"][0]["id"], "review-peer-3");
        assert_eq!(payload["peer_missions"][0]["tracked"], false);
        assert_eq!(payload["fleet"]["state"], "ok");
        assert_eq!(payload["summary"]["fleet_complete"], true);
        assert!(
            payload["missions"].as_array().unwrap().is_empty(),
            "a peer mission must never land in the local `missions` array"
        );
    }

    #[test]
    fn board_json_fleet_complete_is_false_only_for_stale_and_unavailable() {
        let ok = board_value(&[], &[], &SourceState::Ok);
        assert_eq!(ok["summary"]["fleet_complete"], true);
        let off = board_value(&[], &[], &SourceState::Off);
        assert_eq!(off["summary"]["fleet_complete"], true, "`Off` is a correct standalone machine");
        let unavailable = board_value(&[], &[], &SourceState::Unavailable { detail: "x" });
        assert_eq!(unavailable["summary"]["fleet_complete"], false);
        let stale = board_value(&[], &[], &SourceState::Stale { age_ms: 1, detail: "x" });
        assert_eq!(stale["summary"]["fleet_complete"], false);
    }


    const BOARD_NOW: u64 = 10 * 86_400;

    fn board<'a>(views: &'a [MissionView<'a>]) -> Board<'a> {
        Board {
            views,
            peer: &[],
            fleet_state: &SourceState::Off,
            now: BOARD_NOW,
            width: Some(100),
            limit: None,
            unlimited: false,
            named_only: false,
            link_base: "http://127.0.0.1:8765/",
            all_link: None,
        }
    }

    fn text(lines: Vec<String>) -> String {
        lines.iter().map(|l| strip_ansi(l)).collect::<Vec<_>>().join("\n")
    }

    fn drift(detail: &str, suggest: &[&str]) -> Drift {
        Drift { kind: DriftKind::StaleActive, detail: detail.into(), suggest: suggest.iter().map(|s| s.to_string()).collect() }
    }

    fn peer(id: &str, status: RunStatus, ts: Option<u64>) -> Run {
        Run {
            id: id.to_string(),
            kind: RunKind::Mission,
            status,
            machine: Some("peer-a".to_string()),
            machine_uid: None,
            route: None,
            role: None,
            model: None,
            started_ts: ts,
            completed_ts: None,
            updated_ts: ts,
            tracked: false,
            dispatch_id: None,
            abandoned_reason: None,
            tokens: None,
            workload: None,
            verify_passed: None,
            relay: None,
            receive_key: 0,
            not_reporting: false,
            activity: None,
            activity_elapsed_ms: None,
        }
    }

    fn three_active() -> Vec<Mission> {
        (0..3)
            .map(|i| {
                let mut m = mission(&format!("alpha-{i}"), MissionStatus::Active);
                m.created_ts = BOARD_NOW - 3600 * (i as u64 + 1);
                m
            })
            .collect()
    }

    fn views_of(ms: &[Mission]) -> Vec<MissionView<'_>> {
        let mut vs: Vec<MissionView> = ms.iter().map(|m| view(m, 1, 1)).collect();
        vs[1].drifts.push(drift(
            "a long detail that explains what drifted on this mission and why it matters to the operator reading it",
            &["darkmux mission finalize alpha-1   # every phase is done", "darkmux mission status"],
        ));
        vs.sort_by(board_order);
        vs
    }

    /// Why: #2406.
    #[test]
    fn count_phases_moves_only_disk_complete_phases_into_degraded() {
        let m = mission("m", MissionStatus::Active);
        let ps = [
            phase("p1", "m", PhaseStatus::Complete),
            phase("p2", "m", PhaseStatus::Complete),
            phase("p3", "m", PhaseStatus::Running),
            phase("p4", "m", PhaseStatus::Planned),
            phase("p5", "m", PhaseStatus::Abandoned),
        ];
        let ss: Vec<&Phase> = ps.iter().collect();
        let degraded: std::collections::BTreeSet<String> = ["p1".to_string(), "p3".to_string()].into();
        let v = count_phases(&m, &ss, &degraded, Vec::new(), None);
        assert_eq!(
            (v.total, v.complete, v.degraded, v.running, v.planned, v.abandoned),
            (5, 1, 1, 1, 1, 1),
            "p3 is Running on disk, so the envelope cannot call it degraded"
        );
    }

    #[test]
    fn board_prints_sections_rows_drift_and_the_rollup() {
        let ms = three_active();
        let vs = views_of(&ms);
        assert_eq!(
            text(render_board(&board(&vs))),
            "mission status: 3 missions\n\
             \n\
             ACTIVE (3)\n  \
             ◆ alpha-1   2h    1/2  ▓▓░░  1 complete · 1 running\n      \
             ⚠ a long detail that explains what drifted on this mission and why it matters to the operator\n        \
             reading it\n        \
             → darkmux mission finalize alpha-1\n          \
             every phase is done\n        \
             → darkmux mission status\n  \
             ◆ alpha-0   1h    1/2  ▓▓░░  1 complete · 1 running\n  \
             ◆ alpha-2   3h    1/2  ▓▓░░  1 complete · 1 running\n\
             \n\
             1 mission needs attention: run the suggested commands above to reconcile"
        );
    }

    #[test]
    fn a_clean_board_ends_on_the_checkmark() {
        let ms = three_active();
        let vs: Vec<MissionView> = ms.iter().map(|m| view(m, 2, 0)).collect();
        let out = text(render_board(&board(&vs)));
        assert!(out.ends_with("\n\n✓ board is clean: every mission's phases are reconciled"), "{out}");
    }

    #[test]
    fn a_limit_in_a_terminal_names_the_flag_and_the_hidden_drift() {
        let ms = three_active();
        let mut vs = views_of(&ms);
        vs.reverse(); // put the drifted mission past the limit
        let mut b = board(&vs);
        b.limit = Some(1);
        assert_eq!(
            text(render_board(&b)),
            "mission status: 3 missions\n\
             \n\
             ACTIVE (3)\n  \
             ◆ alpha-2   3h    1/2  ▓▓░░  1 complete · 1 running\n  \
             … 2 more (1 of 3 shown): `--all` for every mission\n  \
             ⚠ 1 hidden mission needs attention: run with `--all`\n\
             \n\
             1 mission needs attention: run the suggested commands above to reconcile (some are hidden: `--all`\n\
             to see them)"
        );
    }

    #[test]
    fn a_limit_in_a_panel_offers_one_link_instead_of_the_flag() {
        let mut ms = three_active();
        ms.extend((0..2).map(|i| mission(&format!("done-{i}"), MissionStatus::Finalized)));
        let mut vs = views_of(&ms);
        vs.reverse();
        let mut b = board(&vs);
        b.limit = Some(1);
        b.all_link = Some("http://127.0.0.1:8765/#lens=console&panel=mission-status&opt.all=all");
        let out = text(render_board(&b));
        assert!(out.contains("  … 2 more (1 of 3 shown)\n  ⚠ 1 hidden mission needs attention\n"), "{out}");
        assert!(out.contains("  … 1 more (1 of 2 shown)\n"), "{out}");
        assert_eq!(out.matches("→ show every mission").count(), 1, "one link for the whole board: {out}");
        assert!(!out.contains("--all"), "{out}");
        assert!(out.ends_with("(some are hidden: open the\nfull board above)"), "{out}");
    }

    #[test]
    fn default_limits_are_ten_open_and_eight_closed_and_unlimited_lifts_them() {
        let mut ms: Vec<Mission> = (0..11).map(|i| mission(&format!("a{i:02}"), MissionStatus::Active)).collect();
        ms.extend((0..9).map(|i| mission(&format!("f{i:02}"), MissionStatus::Finalized)));
        let vs: Vec<MissionView> = ms.iter().map(|m| view(m, 1, 0)).collect();
        let out = text(render_board(&board(&vs)));
        assert!(out.contains("… 1 more (10 of 11 shown)"), "{out}");
        assert!(out.contains("… 1 more (8 of 9 shown)"), "{out}");
        let mut b = board(&vs);
        b.unlimited = true;
        let out = text(render_board(&b));
        assert!(!out.contains("more ("), "{out}");
        assert!(out.contains("a10") && out.contains("f08"), "{out}");
    }

    #[test]
    fn sections_print_in_lifecycle_order_and_empty_ones_are_omitted() {
        let ms = [
            mission("gone", MissionStatus::Aborted),
            mission("done", MissionStatus::Finalized),
            mission("live", MissionStatus::Active),
        ];
        let vs: Vec<MissionView> = ms.iter().map(|m| view(m, 1, 0)).collect();
        let out = text(render_board(&board(&vs)));
        let headers: Vec<&str> = out.lines().filter(|l| l.ends_with("(1)")).collect();
        assert_eq!(headers, ["ACTIVE (1)", "FINALIZED (1)", "ABORTED (1)"]);
    }

    #[test]
    fn minted_runs_show_by_default_with_a_filter_hint_and_hide_under_missions() {
        let named = mission("doom-loop-m4", MissionStatus::Active);
        let mut minted = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        minted.spec = Some(minted_spec());
        let mut vs = vec![view(&named, 1, 0), view(&minted, 1, 0)];
        vs[1].drifts.push(drift("stale", &[]));

        let out = text(render_board(&board(&vs)));
        assert!(out.contains("mission status: 2 missions"), "{out}");
        assert!(out.contains("→ `--named` for named missions only"), "{out}");

        let mut b = board(&vs);
        b.all_link = Some("http://x/#lens=console&panel=mission-status&opt.all=all");
        assert!(!text(render_board(&b)).contains("--named"), "no flag advice inside a panel");

        let mut b = board(&vs);
        b.named_only = true;
        let out = text(render_board(&b));
        assert!(out.contains("mission status: 1 mission\n"), "{out}");
        assert!(
            out.contains("+1 run instance filtered out, 1 needs attention: drop `--named` to include them"),
            "{out}"
        );
        assert!(
            out.ends_with("\n\n1 filtered-out run instance needs attention: drop `--named` to see it and its reconcile command"),
            "{out}"
        );
    }

    /// Why: #1709.
    #[test]
    fn filtered_out_attention_qualifies_a_rollup_that_also_has_visible_attention() {
        let named = mission("doom-loop-m4", MissionStatus::Active);
        let mut minted = mission("dispatch-code-reviewer-1785589698-5d6a-0", MissionStatus::Active);
        minted.spec = Some(minted_spec());
        let mut vs = vec![view(&named, 1, 0), view(&minted, 1, 0)];
        vs[0].drifts.push(drift("named drift", &[]));
        vs[1].drifts.push(drift("minted drift", &[]));
        let mut b = board(&vs);
        b.named_only = true;
        let out = text(render_board(&b));
        let rollup = out.rsplit("\n\n").next().unwrap().replace('\n', " ");
        assert!(rollup.starts_with("1 mission needs attention"), "{rollup}");
        assert!(rollup.ends_with("(some are hidden: drop `--named` to see them)"), "{rollup}");
    }

    #[test]
    fn a_narrow_board_drops_the_phase_mix_first() {
        let ms = three_active();
        let vs = views_of(&ms);
        let mut b = board(&vs);
        b.width = Some(30);
        let out = text(render_board(&b));
        assert!(out.contains("alpha-0"), "{out}");
        assert!(!out.contains("complete ·"), "{out}");
    }

    #[test]
    fn graph_prune_and_growth_each_get_their_own_line() {
        let m = mission("review-1", MissionStatus::Active);
        let mut v = view(&m, 1, 0);
        v.graph = Some(crew::mission_config::prune::PruneReport {
            steps_in_config: 5,
            steps_minted: 3,
            pruned: vec![crew::mission_config::prune::Pruned {
                id: "s".into(),
                kind: "step".into(),
                reason: "disabled".into(),
            }],
            grown: vec![serde_json::from_value(serde_json::json!({
                "phase": "p", "task_template": "t", "from": "plan", "source": "items", "items": 2,
                "minted": ["a", "b"]
            }))
            .unwrap()],
            ..Default::default()
        });
        let vs = [v];
        let out = text(render_board(&board(&vs)));
        assert!(out.contains("\n      · graph: 3 of 5 steps minted (2 left out by config)\n"), "{out}");
        assert!(out.contains("\n      · graph: grew 2 task(s) from `plan`\n"), "{out}");
    }

    #[test]
    fn an_empty_board_points_at_the_launch_commands() {
        assert_eq!(
            text(render_empty_board(&SourceState::Off, Some(100))),
            "  no missions yet: launch one from a config with:\n  \
             → darkmux mission config list\n  \
             → darkmux mission launch <config-id>"
        );
        assert_eq!(
            text(render_empty_board(&SourceState::Unavailable { detail: "x" }, Some(100))),
            "  no missions yet: launch one from a config with:\n  \
             → darkmux mission config list\n  \
             → darkmux mission launch <config-id>\n\
             \n\
             fleet: could not reach the shared stream and nothing was cached: this board covers this machine's\n\
             own missions only"
        );
    }

    #[test]
    fn a_peer_row_with_no_timestamp_shows_an_unknown_age() {
        let rows = peer_mission_lines(&[peer("review-peer-2", RunStatus::Running, None)], BOARD_NOW, Some(100));
        let row = strip_ansi(rows.last().unwrap());
        assert_eq!(row, "  ◇ review-peer-2  peer-a    —  running");
    }

    /// Why: #3641.
    #[test]
    #[serial_test::serial]
    fn a_hostile_peer_row_prints_inert_within_its_columns() {
        let hostile = "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}";
        let mut r = peer(&format!("m{hostile}"), RunStatus::Running, None);
        r.machine = Some(format!("p{hostile}"));
        style::set_colorize_override(Some(false));
        let rows = peer_mission_lines(&[r], BOARD_NOW, Some(100));
        style::set_colorize_override(None);
        let row = rows.last().unwrap();
        assert!(!row.chars().any(|c| c.is_control() || c == '\u{202e}'), "{row:?}");
        assert!(darkmux_flow::hooks::display_columns(row) <= 4 + 40 + 2 + 24 + 2 + AGE_COLS + 2 + "running".len(), "{row:?}");
    }

    #[test]
    fn a_partial_fleet_read_is_qualified_before_the_peer_rows_and_in_the_rollup() {
        let p = [peer("review-peer-1", RunStatus::Running, Some(BOARD_NOW - 120))];
        let mut b = board(&[]);
        b.peer = &p;
        b.fleet_state = &SourceState::Stale { age_ms: 90_000, detail: "x" };
        assert_eq!(
            text(render_board(&b)),
            "mission status: 0 missions\n\
             \n\
             fleet: could not reach the shared stream; showing a peer-mission snapshot 1m old: this board's fleet\n\
             view may be missing recent work\n\
             \n\
             OBSERVED ON THE FLEET (1): seen via the shared flow stream, not owned by this machine\n  \
             ◇ review-peer-1  peer-a   2m  running\n\
             \n\
             this machine's missions are reconciled: the fleet-wide read did not complete; peer missions may be\n\
             missing (see note above)"
        );
    }
}
