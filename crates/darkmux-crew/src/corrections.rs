//! (#849) Adjudication corrections, read-only: the review path records them as flow records (#1426).
//! [`scan`] is the one definition both the coder brief and `memory correction list` read.

use darkmux_types::execution_id::ExecutionId;
use darkmux_types::session_id::{SessionId, SessionKind};
use serde::Serialize;
use std::collections::HashSet;

/// Corrections carry forward within a mission's working window, not the whole trail. Why: #849.
pub const ADJUDICATION_LOOKBACK_DAYS: usize = 7;

/// One recorded adjudication correction, as it sits in the flow trail.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct Correction {
    /// The flow record's timestamp (RFC3339, as written).
    pub ts: String,
    /// The role execution the correction is about. `None` for a record that
    /// names none of its own (written before executions carried an id).
    pub execution_id: Option<ExecutionId>,
    /// The correction text — the `--text` the reviewer recorded.
    pub text: String,
}

/// Each phase's [`SessionKind::Phase`] session: the scope of the coder-brief and debrief reads.
#[derive(Debug, Clone)]
pub struct PhaseSessions {
    mission: String,
    phases: HashSet<String>,
}

impl PhaseSessions {
    pub fn new(mission: &str, phases: impl IntoIterator<Item = String>) -> Self {
        Self { mission: mission.to_string(), phases: phases.into_iter().collect() }
    }

    pub fn is_empty(&self) -> bool {
        self.phases.is_empty()
    }

    /// An exact phase match, never a prefix, so `auth-v2` never bleeds into `auth`. Why: #849.
    pub fn admits(&self, session_id: &str) -> bool {
        SessionId::parse(session_id).is_ok_and(|s| {
            s.mission_id() == Some(self.mission.as_str())
                && matches!(s.kind(), SessionKind::Phase { phase } if self.phases.contains(phase))
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Scope<'a> {
    All,
    Execution(&'a ExecutionId),
    Phases(&'a PhaseSessions),
}

impl Scope<'_> {
    fn admits(&self, session_id: &str, execution_id: Option<&str>) -> bool {
        match self {
            Scope::All => true,
            Scope::Execution(id) => execution_id == Some(id.as_str()),
            Scope::Phases(p) => p.admits(session_id),
        }
    }
}

fn execution_of(record: &serde_json::Value) -> Option<ExecutionId> {
    ExecutionId::parse_minted(record.get("execution_id")?.as_str()?).ok()
}

/// Returned oldest to newest. Best-effort, so an unreadable trail never fails a dispatch; neither deduped nor
/// capped, each consumer applies its own policy. Why: #849.
pub fn scan(days: usize, scope: Scope<'_>) -> Vec<Correction> {
    if matches!(scope, Scope::Phases(p) if p.is_empty()) {
        return Vec::new();
    }
    let flows_dir = darkmux_types::config_access::flows_dir();
    let mut recent = darkmux_flow::reader::recent_day_files(&flows_dir, days);
    recent.reverse();

    let mut out: Vec<Correction> = Vec::new();
    for day in &recent {
        for r in darkmux_flow::reader::day_file_records(day) {
            if darkmux_flow::reader::action_of(&r) != Some(darkmux_flow::FlowAction::OperatorNote)
                || darkmux_flow::reader::source_of(&r) != Some(darkmux_flow::FlowSource::Adjudication)
            {
                continue;
            }
            let Some(sid) = r.get("session_id").and_then(|v| v.as_str()) else {
                continue;
            };
            if !scope.admits(sid, r.get("execution_id").and_then(|v| v.as_str())) {
                continue;
            }
            let text = r
                .get("handle")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if text.is_empty() {
                continue;
            }
            out.push(Correction {
                ts: r
                    .get("ts")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                execution_id: execution_of(&r),
                text: text.to_string(),
            });
        }
    }
    out
}

#[cfg(test)]
#[path = "corrections_tests.rs"]
mod corrections_tests;
