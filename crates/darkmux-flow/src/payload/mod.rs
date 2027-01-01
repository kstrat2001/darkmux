//! The typed payload of a flow record, one variant per payload-bearing [`FlowAction`], so a
//! producer cannot pair an action with another action's payload: #3035.

mod audit;
mod context;
mod dispatch;
mod engine_server;
mod hook;
mod lifecycle;
mod machine;
mod telemetry;
mod thermal;
mod toolchain;
mod usage;

pub use audit::AuditWriteFailedPayload;
pub use engine_server::EngineServerPayload;
pub use context::{lenient, ContextSite, RecordContext, RuleRef};
pub use hook::{HookDeliveryPayload, HookDryRunPayload, HookFailedPayload, HookNoticePayload};
pub use dispatch::{
    BoundRef, BriefRef, BriefRefKind, CheckpointVerdict, DispatchCheckpointPayload, DispatchCompactionPayload,
    DispatchDegeneracyWarningPayload, DispatchEndPayload, DispatchFeedbackPayload, DispatchHeartbeatPayload,
    DispatchReasoningPayload, DispatchRestPayload, DispatchRoleInputs, DispatchRoutePayload, DispatchStartPayload,
    DispatchToolPayload, PromptAdditions, RoleInputSource,
    DispatchModelPayload, DispatchTurnPayload, DispatchWorkdirGitUnavailablePayload, GitCheckout, GitdirKind, KilledBy, WorkdirGitMount, HostWindow, Knob, KnobSource, KnobValue,
    LiveSummary, ResultClass, RouteDecision, RuntimeBounds, StreamPhase, ToolOutcome, TurnUsage, WorkspaceChanges,
    WorkspaceMethod,
};
pub use lifecycle::{
    BreachLevel, BudgetMetric, BudgetPayload, BudgetPolicyKind, BudgetScope, GhVerbExecutedPayload, GrowReason,
    MissionGrowPayload, MissionRunTerminalPayload, PhaseReviewVerdictPayload, RadioDecision, RadioRoutePayload, RadioSurface,
    ReviewVerdict, RunPayload, SeatClass, StepCompletePayload, StepErrorPayload, StepResultPayload, StepSeatUnresolvedPayload, StepStartPayload, StepTimingPayload,
};
pub use machine::{
    BatteryCharge, BatteryHealthNow, ChargeState, BatteryTransition, CpuClusterNow, HostSampleNow, LoadWindow, MachineBatteryHealthPayload,
    MachineBatteryPayload, MachineLoad, MachineTelemetryPayload, MachineThermalPayload, MetricWindow,
    PowerNow, PowerWindowWire, SensorsNow, ThermalNow, ThermalWindowWire,
};
pub use telemetry::{
    DARKMUX_INTERNAL_DETECTOR_KINDS, DetectorArea, DetectorKind, DetectorSeverity, LmsEvent, LmsRole, TelemetryCompactionPayload, TelemetryContextPayload,
    TelemetryDetectorPayload, TelemetryLmsPayload, TelemetryRuntimePayload,
};
pub use thermal::{
    BatteryPauseUnsupportedPayload, EjectFailure, EjectedModel, StoppedServer, ThermalStopUnresolvedPayload, ThermalTier5EjectFailedPayload,
    ThermalTier5EjectPayload,
};
pub use toolchain::{ToolchainPayload, ToolchainUse};
pub use usage::{CallKind, TokenSource, UsagePayload, UsagePurpose, UtilityErrorPayload, UtilityJobKind, UtilityStartPayload};

use crate::FlowAction;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::Value;

/// A payload whose keys are not darkmux's to define: an operator- or
/// model-authored JSON object, carried through verbatim.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(transparent)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/", type = "Record<string, unknown>"))]
pub struct OpenPayload(pub serde_json::Map<String, Value>);

impl From<serde_json::Map<String, Value>> for OpenPayload {
    fn from(map: serde_json::Map<String, Value>) -> Self {
        Self(map)
    }
}

/// A payload read from a record whose JSON is not its action's typed shape.
/// Built only by [`Payload::settle`]; it re-serializes as the JSON it was
/// read from.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/", type = "Record<string, unknown>"))]
pub struct UnreadPayload {
    #[cfg_attr(feature = "ts-export", ts(skip))]
    action: FlowAction,
    #[cfg_attr(feature = "ts-export", ts(skip))]
    raw: Value,
}

impl UnreadPayload {
    pub fn raw(&self) -> &Value {
        &self.raw
    }

    pub(crate) fn into_raw(self) -> Value {
        self.raw
    }
}

/// Unread until the record around it settles it ([`crate::FlowRecord::settled`]).
impl<'de> Deserialize<'de> for Payload {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(d)?;
        Ok(Payload::Unread(UnreadPayload { action: FlowAction::unsettled(), raw }))
    }
}

impl Serialize for UnreadPayload {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.raw.serialize(s)
    }
}

/// What a crew-built record lays over its payload beyond its type's own fields; a type
/// without the slot is never attributed.
pub trait Attribution {
    fn step_slot(&mut self) -> Option<&mut Option<String>> {
        None
    }
    fn step(&self) -> Option<&str> {
        None
    }
    fn context_slot(&mut self) -> Option<&mut Option<RecordContext>> {
        None
    }
    fn host_source_slot(&mut self) -> Option<&mut Option<String>> {
        None
    }
}

impl Attribution for OpenPayload {}

macro_rules! flow_payloads {
    ( $( $variant:ident => $ty:ty; )* ) => {
        /// A flow record's payload: one variant per payload-bearing action.
        /// See the module doc.
        #[derive(Debug, Clone, PartialEq, Serialize)]
        #[serde(untagged)]
        // Not boxed: a record is built, written and dropped, never stored in bulk.
        #[allow(clippy::large_enum_variant)]
        #[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
        #[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
        pub enum Payload {
            $( $variant($ty), )*
            /// A payload that did not parse as its action's type.
            Unread(UnreadPayload),
        }

        impl Payload {
            pub fn action(&self) -> FlowAction {
                match self {
                    $( Payload::$variant(_) => FlowAction::$variant, )*
                    Payload::Unread(u) => u.action.clone(),
                }
            }

            pub fn attribute_step(&mut self, step: &str) {
                match self {
                    $( Payload::$variant(p) => {
                        if let Some(slot) = Attribution::step_slot(p) {
                            slot.get_or_insert_with(|| step.to_string());
                        }
                    } )*
                    Payload::Unread(_) => {}
                }
            }

            pub fn attribute_context(&mut self, context: &RecordContext) {
                match self {
                    $( Payload::$variant(p) => {
                        if let Some(slot) = Attribution::context_slot(p) {
                            *slot = Some(context.clone());
                        }
                    } )*
                    Payload::Unread(_) => {}
                }
            }

            pub fn step_id(&self) -> Option<&str> {
                match self {
                    $( Payload::$variant(p) => Attribution::step(p), )*
                    Payload::Unread(_) => None,
                }
            }

            pub fn attribute_host_source(&mut self, path: &str) {
                match self {
                    $( Payload::$variant(p) => {
                        if let Some(slot) = Attribution::host_source_slot(p) {
                            *slot = Some(path.to_string());
                        }
                    } )*
                    Payload::Unread(_) => {}
                }
            }

            pub fn carried_by(action: &FlowAction) -> bool {
                match action {
                    $( FlowAction::$variant => true, )*
                    _ => false,
                }
            }

            pub fn settle(action: &FlowAction, raw: Value) -> Payload {
                match action {
                    $(
                        FlowAction::$variant => match <$ty as Deserialize>::deserialize(&raw) {
                            Ok(typed) => Payload::$variant(typed),
                            Err(_) => Payload::Unread(UnreadPayload { action: action.clone(), raw }),
                        },
                    )*
                    _ => Payload::Unread(UnreadPayload { action: action.clone(), raw }),
                }
            }
        }

        /// The source of the generated TypeScript `FlowPayloads` map.
        #[cfg(all(test, feature = "ts-export"))]
        pub(crate) fn payload_types() -> Vec<(String, &'static str)> {
            vec![ $( (FlowAction::$variant.as_str().to_string(), stringify!($ty)), )* ]
        }
    };
}

flow_payloads! {
    AuditWriteFailed => AuditWriteFailedPayload;
    BatteryPauseUnsupported => BatteryPauseUnsupportedPayload;
    BudgetWarn => BudgetPayload;
    BudgetWait => BudgetPayload;
    BudgetResume => BudgetPayload;
    BudgetStop => BudgetPayload;
    DispatchStart => DispatchStartPayload;
    DispatchComplete => DispatchEndPayload;
    DispatchError => DispatchEndPayload;
    DispatchTurn => DispatchTurnPayload;
    DispatchTurnHeartbeat => DispatchHeartbeatPayload;
    DispatchTool => DispatchToolPayload;
    DispatchCompaction => DispatchCompactionPayload;
    DispatchCheckpoint => DispatchCheckpointPayload;
    DispatchReasoning => DispatchReasoningPayload;
    DispatchFeedbackInjected => DispatchFeedbackPayload;
    DispatchRest => DispatchRestPayload;
    DispatchDegeneracyWarning => DispatchDegeneracyWarningPayload;
    DispatchWorkdirGitUnavailable => DispatchWorkdirGitUnavailablePayload;
    DispatchRoute => DispatchRoutePayload;
    DispatchModelStart => DispatchModelPayload;
    DispatchModelLoading => DispatchModelPayload;
    DispatchModelReady => DispatchModelPayload;
    DispatchQueueWait => DispatchModelPayload;
    DispatchQueueResume => DispatchModelPayload;
    GhVerbExecuted => GhVerbExecutedPayload;
    HookFired => HookDeliveryPayload;
    HookFailed => HookFailedPayload;
    HookDryRun => HookDryRunPayload;
    MachineTelemetry => MachineTelemetryPayload;
    MachineThermal => MachineThermalPayload;
    MachineBattery => MachineBatteryPayload;
    MachineBatteryHealth => MachineBatteryHealthPayload;
    MachineEngineServerStart => EngineServerPayload;
    MachineEngineServerError => EngineServerPayload;
    MissionStart => OpenPayload;
    MissionClose => OpenPayload;
    MissionAbort => OpenPayload;
    MissionGrow => MissionGrowPayload;
    MissionRunFinalize => MissionRunTerminalPayload;
    MissionRunAbort => MissionRunTerminalPayload;
    PhaseReviewVerdict => PhaseReviewVerdictPayload;
    RadioRoute => RadioRoutePayload;
    RunStart => RunPayload;
    RunComplete => RunPayload;
    RunError => RunPayload;
    StepStart => StepStartPayload;
    StepComplete => StepCompletePayload;
    StepError => StepErrorPayload;
    StepResult => StepResultPayload;
    StepTiming => StepTimingPayload;
    StepSeatUnresolved => StepSeatUnresolvedPayload;
    TelemetryTokens => UsagePayload;
    TelemetryDetector => TelemetryDetectorPayload;
    TelemetryContext => TelemetryContextPayload;
    TelemetryCompaction => TelemetryCompactionPayload;
    TelemetryRuntime => TelemetryRuntimePayload;
    TelemetryLms => TelemetryLmsPayload;
    ThermalStopUnresolved => ThermalStopUnresolvedPayload;
    ThermalTier5Eject => ThermalTier5EjectPayload;
    ThermalTier5EjectFailed => ThermalTier5EjectFailedPayload;
    ToolchainFetch => ToolchainPayload;
    ToolchainReady => ToolchainPayload;
    ToolchainError => ToolchainPayload;
    UtilityStart => UtilityStartPayload;
    UtilityError => UtilityErrorPayload;
}

#[cfg(all(test, feature = "ts-export"))]
mod ts_export {
    use super::payload_types;

    fn render() -> String {
        let types = payload_types();
        let mut names: Vec<&str> = types.iter().map(|(_, ty)| *ty).collect();
        names.sort_unstable();
        names.dedup();
        let mut out = String::from("// This file was generated by [darkmux-flow](crates/darkmux-flow/src/payload/mod.rs). Do not edit this file manually.\n");
        for name in &names {
            out.push_str(&format!("import type {{ {name} }} from \"./{name}\";\n"));
        }
        out.push_str("\n/**\n * The payload type of each payload-bearing flow action, keyed by the action's\n * wire spelling. An action absent here never carries a payload.\n */\nexport type FlowPayloads = {\n");
        for (wire, ty) in &types {
            out.push_str(&format!("  \"{wire}\": {ty},\n"));
        }
        out.push_str("};\n");
        out
    }

    #[test]
    fn export_bindings_flowpayloads() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/src/types/generated/FlowPayloads.ts");
        std::fs::write(&path, render()).unwrap_or_else(|e| panic!("could not write {}: {e}", path.display()));
    }
}
