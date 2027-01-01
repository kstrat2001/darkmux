//! The flow-record action vocabulary: one closed enum, one wire spelling per event (contract 8).
//! `FlowAction::Other` is for reading only: no writer can emit a string not in the list.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

macro_rules! flow_scopes {
    ( $( $variant:ident => $wire:literal; )* ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum FlowScope {
            $( $variant, )*
        }

        impl FlowScope {
            pub const KNOWN_WIRE: &'static [&'static str] = &[ $( $wire, )* ];

            pub fn as_str(self) -> &'static str {
                match self {
                    $( FlowScope::$variant => $wire, )*
                }
            }
        }
    };
}

flow_scopes! {
    Audit => "audit";
    Battery => "battery";
    Budget => "budget";
    Dispatch => "dispatch";
    Gh => "gh";
    Hook => "hook";
    Machine => "machine";
    Mission => "mission";
    Operator => "operator";
    Phase => "phase";
    Radio => "radio";
    Run => "run";
    Session => "session";
    Step => "step";
    Stream => "stream";
    Telemetry => "telemetry";
    Thermal => "thermal";
    Tier => "tier";
    Toolchain => "toolchain";
    Utility => "utility";
}

/// Built only by the deserializer, so no writer can emit an unknown action.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct UnknownAction(String);

impl UnknownAction {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Which unit a liveness bookend brackets: CLAUDE.md contract 8's grains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Grain {
    /// A whole run, the umbrella the operator started (`run.*`).
    Run,
    /// One role execution inside a run (`dispatch.*`).
    Execution,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Edge {
    Start,
    Complete,
    Error,
}

impl Edge {
    pub fn is_terminal(self) -> bool {
        match self {
            Edge::Start => false,
            Edge::Complete | Edge::Error => true,
        }
    }
}

/// A liveness bookend (contract 2): the grain it brackets and its edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bookend {
    pub grain: Grain,
    pub edge: Edge,
}

impl Bookend {
    pub fn starts(self, grain: Grain) -> bool {
        self.grain == grain && self.edge == Edge::Start
    }

    pub fn action(self) -> FlowAction {
        match (self.grain, self.edge) {
            (Grain::Run, Edge::Start) => FlowAction::RunStart,
            (Grain::Run, Edge::Complete) => FlowAction::RunComplete,
            (Grain::Run, Edge::Error) => FlowAction::RunError,
            (Grain::Execution, Edge::Start) => FlowAction::DispatchStart,
            (Grain::Execution, Edge::Complete) => FlowAction::DispatchComplete,
            (Grain::Execution, Edge::Error) => FlowAction::DispatchError,
        }
    }
}

/// Why two streams: #2101.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HubStream {
    Work,
    Telemetry,
}

macro_rules! flow_bookend {
    () => {
        None
    };
    ($grain:ident) => {
        None
    };
    ($grain:ident $edge:ident) => {
        Some(Bookend { grain: Grain::$grain, edge: Edge::$edge })
    };
}

macro_rules! flow_grain {
    () => {
        None
    };
    ($grain:ident) => {
        Some(Grain::$grain)
    };
}

macro_rules! flow_actions {
    ( $( $(#[$meta:meta])* $variant:ident => $scope:ident, $wire:literal $(, $grain:ident $($edge:ident)?)?; )* ) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash)]
        pub enum FlowAction {
            $( $(#[$meta])* $variant, )*
            Other(UnknownAction),
        }

        impl FlowAction {
            pub const KNOWN_WIRE: &'static [&'static str] = &[ $( $wire, )* ];

            /// For a source scanner that meets `FlowAction::<Name>` and needs its wire string.
            #[doc(hidden)]
            pub const VARIANT_NAMES: &'static [&'static str] = &[ $( stringify!($variant), )* ];

            pub fn as_str(&self) -> &str {
                match self {
                    $( FlowAction::$variant => $wire, )*
                    FlowAction::Other(u) => u.as_str(),
                }
            }

            /// Declared on each row, so which actions bookend a unit has one answer.
            pub fn bookend(&self) -> Option<Bookend> {
                match self {
                    $( FlowAction::$variant => flow_bookend!($($grain $($edge)?)?), )*
                    FlowAction::Other(_) => None,
                }
            }

            /// The unit this action is a record of; declared on the row, so which records carry an execution id has one answer.
            pub fn grain(&self) -> Option<Grain> {
                match self {
                    $( FlowAction::$variant => flow_grain!($($grain)?), )*
                    FlowAction::Other(_) => None,
                }
            }

            /// By action alone a heartbeat stays local (#2101); route a record through `hub_route::hub_stream_for` (#3210).
            pub fn hub_stream(&self) -> Option<HubStream> {
                match self {
                    FlowAction::DispatchTurnHeartbeat => None,
                    FlowAction::MachineTelemetry => Some(HubStream::Telemetry),
                    _ => Some(HubStream::Work),
                }
            }

            pub fn scope(&self) -> Option<FlowScope> {
                match self {
                    $( FlowAction::$variant => Some(FlowScope::$scope), )*
                    FlowAction::Other(_) => None,
                }
            }

            /// The action of a payload no record has settled yet: not a real
            /// action, and never written.
            pub(crate) fn unsettled() -> FlowAction {
                FlowAction::Other(UnknownAction(String::new()))
            }

            /// Parse a CURRENT wire string. An unknown string, a retired
            /// spelling included, becomes [`FlowAction::Other`].
            pub(crate) fn from_wire(s: &str) -> FlowAction {
                match s {
                    $( $wire => FlowAction::$variant, )*
                    other => FlowAction::Other(UnknownAction(other.to_string())),
                }
            }

            /// Parse a current wire string, refusing an unknown one. The
            /// boundary for operator input (`darkmux flow record --action`).
            pub fn parse_known(s: &str) -> Result<FlowAction, String> {
                match FlowAction::from_wire(s) {
                    FlowAction::Other(_) => Err(format!(
                        "unknown flow action `{s}`; known actions: {}",
                        FlowAction::KNOWN_WIRE.join(", ")
                    )),
                    known => Ok(known),
                }
            }
        }
    };
}

flow_actions! {
    AuditWriteFailed => Audit, "audit.write_failed";
    BatteryPauseUnsupported => Battery, "battery.pause_unsupported";
    /// A budget was reached (or its `warn_at` fraction was) under `warn`, or
    /// a dispatch's token cap was crossed; the call went ahead.
    BudgetWarn => Budget, "budget.warn", Execution;
    /// A call is waiting on a budget (`wait`).
    BudgetWait => Budget, "budget.wait", Execution;
    /// A waiting call went ahead.
    BudgetResume => Budget, "budget.resume", Execution;
    /// A budget wait ended because its run was stopped; nothing was sent.
    BudgetStop => Budget, "budget.stop", Execution;
    DispatchStart => Dispatch, "dispatch.start", Execution Start;
    DispatchComplete => Dispatch, "dispatch.complete", Execution Complete;
    DispatchError => Dispatch, "dispatch.error", Execution Error;
    DispatchTurn => Dispatch, "dispatch.turn", Execution;
    DispatchTurnHeartbeat => Dispatch, "dispatch.turn.heartbeat", Execution;
    DispatchTool => Dispatch, "dispatch.tool", Execution;
    DispatchCompaction => Dispatch, "dispatch.compaction", Execution;
    DispatchCheckpoint => Dispatch, "dispatch.checkpoint", Execution;
    DispatchReasoning => Dispatch, "dispatch.reasoning", Execution;
    DispatchFeedbackInjected => Dispatch, "dispatch.feedback.injected", Execution;
    DispatchRest => Dispatch, "dispatch.rest", Execution;
    DispatchDegeneracyWarning => Dispatch, "dispatch.degeneracy.warning", Execution;
    DispatchWorkdirGitUnavailable => Dispatch, "dispatch.workdir_git_unavailable", Execution;
    DispatchRoute => Dispatch, "dispatch.route";
    /// A dispatch is making its model resident (starting darkmux's engine server, evicting its own residents): #3448.
    DispatchModelStart => Dispatch, "dispatch.model.start", Execution;
    /// (#3448) Still starting: every 10 s while the model loads.
    DispatchModelLoading => Dispatch, "dispatch.model.loading", Execution;
    /// (#3448) The model answers; the dispatch's first turn follows.
    DispatchModelReady => Dispatch, "dispatch.model.ready", Execution;
    /// A dispatch waits for a model's endpoint or memory a running dispatch holds, then every 20 s: #3504.
    DispatchQueueWait => Dispatch, "dispatch.queue.wait", Execution;
    /// The wait ended; one that timed out or was stopped writes none (`dispatch.error` closes it): #3504.
    DispatchQueueResume => Dispatch, "dispatch.queue.resume", Execution;
    GhVerbExecuted => Gh, "gh.verb.executed";
    HookFired => Hook, "hook.fired";
    HookFailed => Hook, "hook.failed";
    HookDryRun => Hook, "hook.dry_run";
    MachineOnline => Machine, "machine.online";
    MachineOffline => Machine, "machine.offline";
    MachineTelemetry => Machine, "machine.telemetry";
    MachineThermal => Machine, "machine.thermal";
    MachineBattery => Machine, "machine.battery";
    MachineBatteryHealth => Machine, "machine.battery_health";
    /// darkmux started an engine's own server, one it does not run (LM Studio's), for a dispatch; no execution: #3578.
    MachineEngineServerStart => Machine, "machine.engine_server.start";
    /// (#3578) That start failed, and the dispatch that needed it was
    /// refused, naming the command to run.
    MachineEngineServerError => Machine, "machine.engine_server.error";
    MissionStart => Mission, "mission.start";
    MissionClose => Mission, "mission.close";
    MissionAbort => Mission, "mission.abort";
    MissionGrow => Mission, "mission.grow";
    MissionDebriefPrompt => Mission, "mission.debrief.prompt";
    MissionRunFinalize => Mission, "mission.run.finalize";
    MissionRunAbort => Mission, "mission.run.abort";
    OperatorNote => Operator, "operator.note";
    OperatorCatch => Operator, "operator.catch";
    PhaseStart => Phase, "phase.start";
    PhaseComplete => Phase, "phase.complete";
    PhaseAbandon => Phase, "phase.abandon";
    PhaseIdAmbiguous => Phase, "phase.id_ambiguous";
    PhaseReviewBegin => Phase, "phase.review.begin";
    PhaseReviewAborted => Phase, "phase.review.aborted";
    PhaseReviewDispatch => Phase, "phase.review.dispatch";
    PhaseReviewFailed => Phase, "phase.review.failed";
    PhaseReviewVerdict => Phase, "phase.review.verdict";
    RadioRoute => Radio, "radio.route";
    /// A run began (a mission launch or an ACP panel run), on the run's own session: contract 8's run grain.
    RunStart => Run, "run.start", Run Start;
    /// A run finished and did what it was launched to do.
    RunComplete => Run, "run.complete", Run Complete;
    /// A run ended in an error, including an early return or a panic the
    /// run's RAII guard caught.
    RunError => Run, "run.error", Run Error;
    SessionEnd => Session, "session.end";
    StepStart => Step, "step.start";
    /// An admitted step waits its turn (an endpoint limit, the dispatch-free cap, or its wave's model): #3195.
    StepQueueWait => Step, "step.queue.wait";
    /// The waiting step's work starts now; a step stopped before it starts writes none: #3195.
    StepQueueResume => Step, "step.queue.resume";
    /// The step's command still runs, or its sign-off still waits for the operator: neither writes a record of its
    /// own (#3762). Once a minute, so a hook rule gets it only by naming it in full.
    StepHeartbeat => Step, "step.heartbeat";
    StepComplete => Step, "step.complete";
    StepError => Step, "step.error";
    StepResult => Step, "step.result";
    StepTiming => Step, "step.timing";
    StepSeatUnresolved => Step, "step.seat_unresolved";
    StreamError => Stream, "stream.error";
    TelemetryTokens => Telemetry, "telemetry.tokens", Execution;
    TelemetryDetector => Telemetry, "telemetry.detector", Execution;
    TelemetryContext => Telemetry, "telemetry.context", Execution;
    TelemetryCompaction => Telemetry, "telemetry.compaction", Execution;
    TelemetryRuntime => Telemetry, "telemetry.runtime", Execution;
    TelemetryLms => Telemetry, "telemetry.lms", Execution;
    TierDecision => Tier, "tier.decision";
    ThermalStopUnresolved => Thermal, "thermal.stop_unresolved";
    ThermalTier5Eject => Thermal, "thermal.tier5_eject";
    ThermalTier5EjectFailed => Thermal, "thermal.tier5_eject_failed";
    /// (#3561) darkmux began fetching a toolchain it pins (Node.js) for a
    /// sandbox on the host: the first sandbox that needs that version.
    ToolchainFetch => Toolchain, "toolchain.fetch";
    /// (#3561) The fetched archive matched its pinned SHA-256 and is
    /// installed; every later sandbox uses it with no fetch.
    ToolchainReady => Toolchain, "toolchain.ready";
    /// A runtime could not be had; at error level the sandbox was refused, at warn it ran without it: #3561.
    ToolchainError => Toolchain, "toolchain.error";
    UtilityStart => Utility, "utility.start";
    UtilityError => Utility, "utility.error";
}

impl fmt::Display for FlowAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for FlowAction {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for FlowAction {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Strict: a current spelling only; the lenient archive read is `crate::reader`'s.
        let s = String::deserialize(d)?;
        match FlowAction::from_wire(&s) {
            FlowAction::Other(_) => Err(serde::de::Error::custom(format!("unknown flow action `{s}`"))),
            known => Ok(known),
        }
    }
}

#[cfg(feature = "ts-export")]
mod ts {
    use super::{FlowAction, FlowScope};
    use std::path::Path;

    fn union(wires: &[&str]) -> String {
        wires.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" | ")
    }

    macro_rules! ts_union {
        ($ty:ident, $file:literal, $docs:literal) => {
            impl ts_rs::TS for $ty {
                type WithoutGenerics = Self;
                const DOCS: Option<&'static str> = Some($docs);
                fn name() -> String {
                    stringify!($ty).to_string()
                }
                fn decl() -> String {
                    format!("type {} = {};", Self::name(), Self::inline())
                }
                fn decl_concrete() -> String {
                    Self::decl()
                }
                fn inline() -> String {
                    union($ty::KNOWN_WIRE)
                }
                fn inline_flattened() -> String {
                    panic!("{} cannot be flattened", Self::name())
                }
                fn output_path() -> Option<&'static Path> {
                    Some(Path::new(concat!("../../../ui/src/types/generated/", $file)))
                }
            }
        };
    }

    ts_union!(
        FlowAction,
        "FlowAction.ts",
        "/**\n * A flow record's action: `<scope>.<event>[.<detail>]`. The daemon serves\n * every record with one of these spellings; an archive may still hold an\n * action this list does not name, which reads as a plain string.\n */\n"
    );
    ts_union!(
        FlowScope,
        "FlowScope.ts",
        "/**\n * The first segment of a flow action: the subject the action is about.\n */\n"
    );

    /// Built for tests only: another crate's dev-dependency turning `ts-export` on must not compile it in.
    #[cfg(test)]
    pub struct ExecutionGrainAction;

    #[cfg(test)]
    impl ExecutionGrainAction {
        fn wires() -> Vec<&'static str> {
            FlowAction::KNOWN_WIRE
                .iter()
                .copied()
                .filter(|w| FlowAction::from_wire(w).grain() == Some(crate::Grain::Execution))
                .collect()
        }
    }

    #[cfg(test)]
    impl ts_rs::TS for ExecutionGrainAction {
        type WithoutGenerics = Self;
        const DOCS: Option<&'static str> = Some(
            "/**\n * The flow actions that are records of one role execution: every one carries an\n * `execution_id`.\n */\n",
        );
        fn name() -> String {
            "ExecutionGrainAction".to_string()
        }
        fn decl() -> String {
            format!("type {} = {};", Self::name(), Self::inline())
        }
        fn decl_concrete() -> String {
            Self::decl()
        }
        fn inline() -> String {
            union(&Self::wires())
        }
        fn inline_flattened() -> String {
            panic!("{} cannot be flattened", Self::name())
        }
        fn output_path() -> Option<&'static Path> {
            Some(Path::new("../../../ui/src/types/generated/ExecutionGrainAction.ts"))
        }
    }

    #[test]
    fn export_bindings_executiongrainaction() {
        <ExecutionGrainAction as ts_rs::TS>::export_all().expect("could not export ExecutionGrainAction");
    }

    #[test]
    fn export_bindings_flowaction() {
        <FlowAction as ts_rs::TS>::export_all().expect("could not export FlowAction");
    }

    #[test]
    fn export_bindings_flowscope() {
        <FlowScope as ts_rs::TS>::export_all().expect("could not export FlowScope");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn fits_grammar(wire: &str) -> bool {
        let segs: Vec<&str> = wire.split('.').collect();
        (2..=3).contains(&segs.len())
            && segs.iter().all(|seg| {
                seg.starts_with(|c: char| c.is_ascii_lowercase())
                    && seg.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            })
    }

    #[test]
    fn every_wire_string_fits_the_grammar() {
        for wire in FlowAction::KNOWN_WIRE {
            assert!(fits_grammar(wire), "`{wire}` is not <scope>.<event>[.<detail>]");
        }
    }

    #[test]
    fn grammar_check_rejects_the_malformed_shapes() {
        for bad in ["dispatch start", "note", "a.b.c.d", "Dispatch.start", "phase-review.x", "dispatch.", ".x"] {
            assert!(!fits_grammar(bad), "`{bad}` should not fit the grammar");
        }
    }

    #[test]
    fn every_wire_string_is_unique() {
        let mut seen = HashSet::new();
        for wire in FlowAction::KNOWN_WIRE {
            assert!(seen.insert(*wire), "duplicate wire string `{wire}`");
        }
    }

    #[test]
    fn every_variant_round_trips_and_its_scope_is_its_first_segment() {
        for wire in FlowAction::KNOWN_WIRE {
            let action = FlowAction::from_wire(wire);
            assert_eq!(action.as_str(), *wire);
            let json = serde_json::to_string(&action).unwrap();
            assert_eq!(serde_json::from_str::<FlowAction>(&json).unwrap(), action);
            let scope = action.scope().expect("a known wire string parses to a known variant");
            assert_eq!(wire.split('.').next(), Some(scope.as_str()), "`{wire}`'s scope");
        }
    }

    #[test]
    fn every_scope_is_used_by_some_action() {
        let used: HashSet<&str> = FlowAction::KNOWN_WIRE.iter().filter_map(|w| w.split('.').next()).collect();
        for scope in FlowScope::KNOWN_WIRE {
            assert!(used.contains(scope), "scope `{scope}` has no action");
        }
    }

    #[test]
    fn an_unknown_string_reads_as_other_and_writes_back_verbatim() {
        let a = FlowAction::from_wire("future.thing");
        assert!(matches!(a, FlowAction::Other(_)));
        assert_eq!(a.scope(), None);
        assert_eq!(serde_json::to_string(&a).unwrap(), "\"future.thing\"");
    }

    #[test]
    fn serde_refuses_unknown_and_retired_actions() {
        assert!(serde_json::from_str::<FlowAction>("\"future.thing\"").is_err());
        // flow-action-guard:allow — retired spellings are this test's input
        for retired in ["telemetry.process", "dispatch start"] {
            assert!(serde_json::from_str::<FlowAction>(&format!("\"{retired}\"")).is_err(), "{retired}");
        }
        assert_eq!(serde_json::from_str::<FlowAction>("\"dispatch.start\"").unwrap(), FlowAction::DispatchStart);
    }

    #[test]
    fn every_declared_bookend_round_trips_and_each_grain_has_all_three_edges() {
        let mut seen = HashSet::new();
        for wire in FlowAction::KNOWN_WIRE {
            let action = FlowAction::from_wire(wire);
            if let Some(b) = action.bookend() {
                assert_eq!(b.action(), action, "{wire}");
                assert!(seen.insert(b), "{wire}: a second action for {b:?}");
            }
        }
        for grain in [Grain::Run, Grain::Execution] {
            for edge in [Edge::Start, Edge::Complete, Edge::Error] {
                assert!(seen.contains(&Bookend { grain, edge }), "{grain:?} {edge:?} has no action");
            }
        }
        assert_eq!(FlowAction::RunStart.bookend(), Some(Bookend { grain: Grain::Run, edge: Edge::Start }));
        assert_eq!(FlowAction::DispatchError.bookend(), Some(Bookend { grain: Grain::Execution, edge: Edge::Error }));
        assert_eq!(FlowAction::StepStart.bookend(), None, "a step is covered by its scheduler records, not a bookend");
    }

    #[test]
    fn a_bookends_grain_is_the_grain_it_brackets_and_the_run_grain_has_no_inner_record() {
        for wire in FlowAction::KNOWN_WIRE {
            let action = FlowAction::from_wire(wire);
            if let Some(b) = action.bookend() {
                assert_eq!(action.grain(), Some(b.grain), "{wire}");
            }
            if action.grain() == Some(Grain::Run) {
                assert!(action.bookend().is_some(), "{wire}: only a run's own bookend is of the run grain");
            }
        }
        assert_eq!(FlowAction::DispatchTool.grain(), Some(Grain::Execution));
        assert_eq!(FlowAction::TelemetryTokens.grain(), Some(Grain::Execution));
        assert_eq!(FlowAction::StepStart.grain(), None);
        assert_eq!(FlowAction::DispatchRoute.grain(), None, "a route is decided before any execution exists");
    }

    #[test]
    fn parse_known_refuses_an_unknown_action() {
        assert_eq!(FlowAction::parse_known("dispatch.start"), Ok(FlowAction::DispatchStart));
        assert!(FlowAction::parse_known("dispatch start").is_err());
    }
}
