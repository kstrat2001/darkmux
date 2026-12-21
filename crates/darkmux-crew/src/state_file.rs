//! Reading a mission state file, refusing one a newer darkmux wrote. Why: #3035.

use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateKind {
    Mission,
    Phase,
    Task,
    Step,
}

impl StateKind {
    pub fn schema_version(self) -> &'static str {
        use darkmux_types::data_version as v;
        match self {
            StateKind::Mission => v::MISSION_SCHEMA_VERSION,
            StateKind::Phase => v::PHASE_SCHEMA_VERSION,
            StateKind::Task => v::TASK_SCHEMA_VERSION,
            StateKind::Step => v::STEP_SCHEMA_VERSION,
        }
    }

    fn label(self) -> &'static str {
        match self {
            StateKind::Mission => "mission",
            StateKind::Phase => "phase",
            StateKind::Task => "task",
            StateKind::Step => "step",
        }
    }
}

/// A file with no `schema_version` marker predates #3035 and is read; `path` only names the file in the refusal.
pub fn parse_state<T: DeserializeOwned>(kind: StateKind, path: &Path, text: &str) -> Result<T> {
    let doc: Value = serde_json::from_str(text).with_context(|| format!("parsing {}", path.display()))?;
    if let Some(file_version) = darkmux_types::data_version::newer(&doc, kind.schema_version()) {
        let why = darkmux_types::data_version::newer_refusal(kind.label(), &file_version, kind.schema_version());
        bail!("{}: {why}", path.display());
    }
    serde_json::from_value(doc).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Mission, MissionStatus};
    use serde_json::json;

    #[test]
    fn a_newer_marker_is_refused_for_every_state_kind() {
        let path = Path::new("/x/f.json");
        for kind in [StateKind::Mission, StateKind::Phase, StateKind::Task, StateKind::Step] {
            let doc = json!({"schema_version": "999.0"});
            let err = parse_state::<Value>(kind, path, &doc.to_string()).unwrap_err().to_string();
            assert!(err.contains(&format!("newer darkmux ({} `999.0`", kind.label())) && err.contains("Upgrade darkmux."), "{err}");
            let same = json!({"schema_version": kind.schema_version()});
            assert!(parse_state::<Value>(kind, path, &same.to_string()).is_ok(), "{kind:?}");
        }
    }

    #[test]
    fn a_current_mission_document_loads() {
        let doc = json!({"id": "m", "description": "d", "status": "active", "phase_ids": ["p1"], "created_ts": 1});
        let m: Mission = parse_state(StateKind::Mission, Path::new("/x/mission.json"), &doc.to_string()).unwrap();
        assert_eq!(m.phase_ids, ["p1"]);
        assert_eq!(m.status, MissionStatus::Active);
    }
}
