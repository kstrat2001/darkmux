//! The one reading of how a lab run's dispatch ended, shared by every lab surface. Why: #3039.

use darkmux_trajectory::TerminalResult;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DispatchEnd {
    Completed,
    /// The runtime handed the work to a higher tier; `reason` is its own `escalation_*` result. Why: #3039.
    Escalated { reason: String },
    #[default]
    Failed,
}

impl DispatchEnd {
    /// The envelope's `result` wins over the exit code: the runtime exits non-zero after an escalation. Why: #3039.
    pub fn from_dispatch(exit_code: i32, stdout: &str) -> Self {
        let result = crate::lab::scores::envelope_result(stdout);
        match result {
            Some(r) if TerminalResult::parse(&r) == TerminalResult::Escalated => Self::Escalated { reason: r },
            _ if exit_code == 0 => Self::Completed,
            _ => Self::Failed,
        }
    }

    /// From what a run recorded: `ok` is false for an escalation and an error alike. Why: #3039.
    pub fn recorded(escalation: Option<&str>, ok: bool) -> Self {
        match (escalation, ok) {
            (Some(reason), _) => Self::Escalated { reason: reason.to_string() },
            (None, true) => Self::Completed,
            (None, false) => Self::Failed,
        }
    }

    /// An escalation is not `ok`, and it is not an error either. Why: #3039.
    pub fn ok(&self) -> bool {
        matches!(self, Self::Completed)
    }

    /// The one writer of the `escalation` key: a manifest without it never escalated. Why: #3039.
    pub(crate) fn record_in(&self, manifest: &mut crate::lab::manifest::RunManifest) {
        if let Some(reason) = self.escalation() {
            manifest.escalation = Some(reason.to_string());
        }
    }

    pub(crate) fn inspect_note(manifest: &crate::lab::manifest::RunManifest) -> Option<String> {
        let reason = manifest.escalation.as_deref()?;
        Some(format!("outcome=escalated ({reason})"))
    }

    pub fn escalation(&self) -> Option<&str> {
        match self {
            Self::Escalated { reason } => Some(reason),
            _ => None,
        }
    }
}

/// A provider derives the ending from these facts, never from a value passed beside them. Why: #3039.
pub(crate) struct Dispatched {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    /// What the dispatch's host sandbox got. Why: #3861.
    pub runtimes: darkmux_crew::managed_toolchain::Supplied,
    /// Why: #3395.
    pub recorded: Option<Box<darkmux_crew::dispatch_record::DispatchRecord>>,
}

impl Dispatched {
    pub(crate) fn of(result: darkmux_crew::dispatch::DispatchResult) -> (Self, Option<std::path::PathBuf>) {
        let dispatched = Self {
            exit_code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
            runtimes: result.runtimes,
            recorded: result.recorded,
        };
        (dispatched, result.out_dir)
    }

    /// Into a manifest already written; a dispatch that recorded nothing leaves it as it is. Why: #3395, #3999.
    pub(crate) fn record_ran_with(&self, run_dir: &std::path::Path) -> anyhow::Result<()> {
        let Some(r) = self.recorded.as_deref() else { return Ok(()) };
        let mut manifest = crate::lab::manifest::RunManifest::read(run_dir)?;
        manifest.ran_with = Some(crate::lab::ran_with::RanWith::of(r));
        manifest.killed_by = r.killed_by;
        if let Some(isolation) = manifest.isolation.as_mut() {
            isolation.network = self.network_reached();
        }
        manifest.write(run_dir)
    }

    /// As the dispatch reports it, never worked out from the settings. Why: #3312.
    pub(crate) fn network_reached(&self) -> Option<String> {
        self.recorded.as_deref()?.network.map(|n| n.word().to_string())
    }

    pub(crate) fn end(&self) -> DispatchEnd {
        DispatchEnd::from_dispatch(self.exit_code, &self.stdout)
    }

    /// An escalation is not an error. Why: #3039.
    pub(crate) fn error(&self) -> Option<String> {
        (self.end() == DispatchEnd::Failed).then(|| format!("runtime exit: {}", self.stderr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3861.
    #[test]
    fn a_dispatchs_facts_carry_the_builds_its_sandbox_got() {
        use darkmux_types::session_id::{RunId, SessionId};
        let node: darkmux_crew::managed_toolchain::Supplied = [("node".to_string(), "22.23.5".to_string())].into();
        let (d, out) = Dispatched::of(darkmux_crew::dispatch::DispatchResult {
            exit_code: 3,
            stdout: "out".into(),
            stderr: "err".into(),
            session_id: SessionId::adhoc(RunId::lab("r").unwrap(), "coder", "s"),
            execution: None,
            runtimes: node.clone(),
            out_dir: Some("/o".into()),
            trajectory: None,
            recorded: None,
        });
        assert_eq!((d.exit_code, d.stdout.as_str(), d.stderr.as_str()), (3, "out", "err"));
        assert_eq!(d.runtimes, node);
        assert_eq!(out, Some("/o".into()));
    }
    use crate::lab::manifest::RunManifest;

    const ESCALATED: &str = r#"{"result":"escalation_compaction_reread_loop","final_assistant":"x"}"#;

    #[test]
    fn an_escalation_is_typed_from_the_envelope_even_though_the_exit_is_non_zero() {
        let end = DispatchEnd::from_dispatch(1, ESCALATED);
        assert_eq!(end, DispatchEnd::Escalated { reason: "escalation_compaction_reread_loop".into() });
        assert!(!end.ok());
        assert_eq!(end.escalation(), Some("escalation_compaction_reread_loop"));
    }

    #[test]
    fn the_manifest_carries_the_escalation_only_when_there_was_one() {
        let mut m = RunManifest::default();
        DispatchEnd::from_dispatch(1, ESCALATED).record_in(&mut m);
        assert_eq!(m.escalation.as_deref(), Some("escalation_compaction_reread_loop"));
        let mut plain = RunManifest::default();
        DispatchEnd::Failed.record_in(&mut plain);
        assert_eq!(plain.escalation, None);
        assert!(serde_json::to_value(&plain).unwrap().get("escalation").is_none(), "absent on the wire, never null");
    }

    #[test]
    fn inspect_names_a_recorded_escalation_and_is_silent_otherwise() {
        let mut m = RunManifest::default();
        assert_eq!(DispatchEnd::inspect_note(&m), None);
        DispatchEnd::from_dispatch(1, ESCALATED).record_in(&mut m);
        assert_eq!(
            DispatchEnd::inspect_note(&m).as_deref(),
            Some("outcome=escalated (escalation_compaction_reread_loop)")
        );
    }

    #[test]
    fn a_non_escalation_keeps_its_exit_code_reading() {
        assert_eq!(DispatchEnd::from_dispatch(0, r#"{"result":"stop"}"#), DispatchEnd::Completed);
        assert_eq!(DispatchEnd::from_dispatch(1, r#"{"result":"error"}"#), DispatchEnd::Failed);
        assert_eq!(DispatchEnd::from_dispatch(137, "no envelope at all"), DispatchEnd::Failed);
        assert_eq!(DispatchEnd::from_dispatch(0, ""), DispatchEnd::Completed);
    }
}
