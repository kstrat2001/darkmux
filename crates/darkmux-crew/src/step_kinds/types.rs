//! `StepKind` trait + `StepOutcome` — the step-kind execution contract.

use crate::types::{Step, Task};
use anyhow::Result;
use darkmux_flow::FlowRecord;
use darkmux_types::session_id::{RunId, SessionId, SessionScope};
use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

/// (#1442) One dispatch a `dispatch.map` item is about to make, for the [`MapDispatchOverride`] test seam.
/// `endpoint: Some` marks the hosted dialect, where `temperature` is carried as `0.0`.
pub struct OverrideDispatchCall<'a> {
    pub model: &'a str,
    pub system: &'a str,
    pub user: &'a str,
    /// LOCAL dialect only — `0.0` on a hosted call (no wire field).
    pub temperature: f32,
    /// The granted (already bucket-clamped, on the hosted arm) completion
    /// cap this call would send.
    pub max_tokens: u32,
    pub timeout_seconds: u32,
    pub endpoint: Option<&'a darkmux_types::ModelEndpoint>,
}

/// (#1442) An optional transport interceptor for `dispatch.map` items, carried on [`StepRunCtx`] because steps run on
/// scoped worker threads a thread-local cannot reach. `None` in production; budget, retries and records still apply.
pub type MapDispatchOverride =
    Arc<dyn for<'a> Fn(&OverrideDispatchCall<'a>) -> Result<crate::single_shot::SingleShotReply> + Send + Sync>;

// Port declarations and the run-scoped artifact bus (#1530).

/// One named port a [`StepKind`] declares against the run's data flow (#1530), typed by name convention, not a schema.
/// `factory` is a plain `fn` so `Port` stays `Copy` and `const`-constructible.
#[derive(Clone, Copy)]
pub struct Port {
    pub name: &'static str,
    pub kind: PortKind,
}

impl Port {
    /// A `Data` port: flows through the ordinary `Step.output` -> `gather_inputs` wiring; declares intent only.
    pub const fn data(name: &'static str) -> Self {
        Port { name, kind: PortKind::Data }
    }

    /// An `Artifact` port: a run-scoped shared handle the scheduler materializes once and hands to every step.
    pub const fn artifact(name: &'static str, factory: fn() -> Arc<dyn Any + Send + Sync>) -> Self {
        Port { name, kind: PortKind::Artifact(factory) }
    }
}

/// What kind of contract a [`Port`] declares.
#[derive(Clone, Copy)]
pub enum PortKind {
    /// Flows through the ordinary `Step.output` → `gather_inputs` wiring.
    /// A declaration of intent; the scheduler does nothing extra with it.
    Data,
    /// A run-scoped shared handle made once per run by `factory`; type-erased so the scheduler never needs `T`.
    Artifact(fn() -> Arc<dyn Any + Send + Sync>),
}

/// (#1530) The run-scoped artifact bus, built on the scheduler's main thread before any worker spawns, then read-only:
/// build-then-freeze is why it needs no lock.
#[derive(Default)]
pub struct ArtifactBus {
    entries: BTreeMap<&'static str, Arc<dyn Any + Send + Sync>>,
}

impl ArtifactBus {
    /// An empty bus, for a graph whose kinds declare no `Artifact` port.
    pub fn new() -> Self {
        Self::default()
    }

    /// Get-or-create `name`, calling `factory` only the first time (first declaration wins); main thread only.
    pub fn materialize(&mut self, name: &'static str, factory: fn() -> Arc<dyn Any + Send + Sync>) {
        self.entries.entry(name).or_insert_with(factory);
    }

    /// `name` downcast to `T`; `None` when absent or at another type (a naming bug, never a panic).
    pub fn get<T: Any + Send + Sync>(&self, name: &str) -> Option<Arc<T>> {
        self.entries.get(name)?.clone().downcast::<T>().ok()
    }

    /// (#1530) Whether `name` is on the bus at any type: the composition check holds only `dyn StepKind`, and `get`
    /// would read a type mismatch as a missing port.
    pub fn has(&self, name: &str) -> bool {
        self.entries.contains_key(name)
    }

    /// (#1530) Set `name` to a caller-supplied value, over any factory default; pre-wave setup only.
    pub fn seed(&mut self, name: &'static str, value: Arc<dyn Any + Send + Sync>) {
        self.entries.insert(name, value);
    }
}

/// (#1442, #1530) What the scheduler supplies each step from outside it: the run, the live emitter (so records reach
/// the flow stream before the step completes), the `dispatch.map` interceptor and the run-scoped [`ArtifactBus`].
pub struct StepRunCtx {
    run: RunId,
    emitter: Option<std::sync::mpsc::Sender<WaveSignal>>,
    dispatch_override: Option<MapDispatchOverride>,
    artifacts: Arc<ArtifactBus>,
}

/// (#1483) One message from a worker to `run_step_graph`'s drain, a live record or a step's own terminal, on one channel
/// (`mpsc` has no `select`): a done seat freezes at once while the next wave still waits for the whole wave.
// `Record` carries a `FlowRecord` unboxed: boxing would add an allocation to the hot per-item path.
#[allow(clippy::large_enum_variant)]
pub enum WaveSignal {
    /// A live per-item flow record (from [`StepRunCtx::emit`]).
    Record(FlowRecord),
    /// (#2517) This step's own dispatch is beginning; the main thread stamps `Step::started_ts`. Not a terminal signal.
    StepDispatching { index: usize, at: u64 },
    /// A step's terminal transition, keyed by its index in the wave's `ready_ids`; `at` is its completion epoch seconds.
    StepTerminal {
        index: usize,
        at: u64,
        /// (#1877) This job's own `run_streaming` duration from an `Instant` pair, so `StepRecord::wall_ms` is right under
        /// concurrency; epoch seconds are too coarse.
        wall_ms: u64,
        result: std::result::Result<String, String>,
        flow_records: Vec<FlowRecord>,
        /// The step's [`StepOutcome::degraded`] reason (always `None` on an
        /// `Err` result).
        degraded: Option<String>,
    },
}

impl StepRunCtx {
    /// `pub` so a kind's tests outside this crate can run it with a hand-built context (#1530); production goes through
    /// `run_step_graph`.
    pub fn new(
        run: RunId,
        emitter: Option<std::sync::mpsc::Sender<WaveSignal>>,
        dispatch_override: Option<MapDispatchOverride>,
        artifacts: Arc<ArtifactBus>,
    ) -> Self {
        Self { run, emitter, dispatch_override, artifacts }
    }

    /// A context with no emitter, no interceptor and an empty bus: a step run on its own, outside a scheduler.
    pub fn solo(run: RunId) -> Self {
        Self::new(run, None, None, Arc::new(ArtifactBus::new()))
    }

    /// This context when it streams live, `None` for a step run on its own (a kind then batches its records).
    pub(crate) fn live(&self) -> Option<&StepRunCtx> {
        self.emitter.as_ref().map(|_| self)
    }

    /// A solo context in a fixed test run, for unit tests that run a step
    /// on its own.
    #[cfg(test)]
    pub(crate) fn for_test() -> Self {
        Self::solo(RunId::mission("m-test").expect("a literal run id is never empty"))
    }

    /// The run this step belongs to.
    pub fn run_id(&self) -> &RunId {
        &self.run
    }

    /// The session `kind`'s dispatch records for `step` land under in this run; an error for a kind that never dispatches.
    pub fn session(&self, kind: &dyn StepKind, step: &Step) -> Result<SessionId> {
        kind.session_scope()
            .session(&self.run, &step.task_id, &step.id)
            .ok_or_else(|| anyhow::anyhow!("step `{}`: `{}` declares no session", step.id, kind.id()))
    }

    /// Emit one flow record live (#1442); with no emitter it is dropped and [`StepOutcome::flow_records`] is the fallback.
    pub fn emit(&self, record: FlowRecord) {
        if let Some(tx) = &self.emitter {
            // A closed channel is not a step error: the record is best-effort observability.
            let _ = tx.send(WaveSignal::Record(record));
        }
    }

    /// The caller-supplied dispatch interceptor for `dispatch.map` items —
    /// `None` on every production path (see [`MapDispatchOverride`]).
    pub fn dispatch_override(&self) -> Option<&MapDispatchOverride> {
        self.dispatch_override.as_ref()
    }

    /// This run's shared artifact `name` as `T` (#1530): the same instance every step sees, so a mutable one is
    /// declared as `Arc<Mutex<_>>`.
    pub fn artifact<T: Any + Send + Sync>(&self, name: &str) -> Option<Arc<T>> {
        self.artifacts.get::<T>(name)
    }
}

/// One step's completed outcome: `output` becomes `Step.output` and downstream `input`; `flow_records` are extra
/// records beside the scheduler's bookends.
#[derive(Debug)]
pub struct StepOutcome {
    pub output: String,
    pub flow_records: Vec<FlowRecord>,
    /// `Some(reason)` when the step completed but part of its work failed; recorded in `SchedulerReport::degraded` so the
    /// run's verdict cannot read Clean.
    pub degraded: Option<String>,
}

/// (#3035) The endpoint a call claims and how many calls to it may run at once: `limits.concurrent_calls`, else one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointSlot {
    key: String,
    label: String,
    kind: SlotKind,
    concurrent_calls: Option<u32>,
}

/// What an [`EndpointSlot`] stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotKind {
    /// A real endpoint.
    Endpoint,
    /// A step whose endpoint could not be resolved (`run` refuses it).
    Unresolved,
    /// The unresolved-local-seat fail-open (#1509).
    UnresolvedLocal,
}

impl EndpointSlot {
    /// A slot for the endpoint `key` with the declared `concurrent_calls`.
    pub fn new(key: impl Into<String>, concurrent_calls: Option<u32>) -> Self {
        let key = key.into();
        Self { label: key.clone(), key, kind: SlotKind::Endpoint, concurrent_calls }
    }

    /// The slot `ep` claims, keyed by `seat_key`; its label is the id or a fixed phrase, since a URL can carry a key.
    pub fn of(ep: &darkmux_types::ModelEndpoint) -> Self {
        let mut slot = Self::new(ep.seat_key(), ep.known_limits().and_then(|l| l.concurrent_calls));
        slot.label = ep.named_id().map_or_else(|| "an inline endpoint".to_string(), str::to_string);
        slot
    }

    /// The name that may be shown to a person or a peer: the endpoint's id,
    /// never its URL.
    pub fn label(&self) -> &str {
        &self.label
    }

    fn fail_open(key: &str, kind: SlotKind) -> Self {
        Self { key: key.to_string(), label: key.to_string(), kind, concurrent_calls: None }
    }

    /// The slot of a step whose endpoint could not be resolved: `run` refuses
    /// it with the reason, and until then it waits its turn alone.
    pub fn unresolved() -> Self {
        Self::fail_open("(unresolved endpoint)", SlotKind::Unresolved)
    }

    /// The slot the unresolved-local-seat fail-open claims (#1509): one at a
    /// time, in a batch of its own. Not an endpoint, so it is never noted.
    pub fn unresolved_local() -> Self {
        Self::fail_open("(unresolved local seat)", SlotKind::UnresolvedLocal)
    }

    /// True for a real endpoint's slot, false for the fail-open slots.
    pub fn is_endpoint(&self) -> bool {
        self.kind == SlotKind::Endpoint
    }

    /// The endpoint's id (or URL), for messages and grouping.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// The declared `limits.concurrent_calls`, when there is one.
    pub fn declared(&self) -> Option<u32> {
        self.concurrent_calls
    }

    /// How many of this endpoint's calls run at once
    /// ([`darkmux_types::endpoint::concurrent_width`]).
    pub fn width(&self) -> usize {
        darkmux_types::endpoint::concurrent_width(self.concurrent_calls)
    }
}

/// (#2394) What one step consumes, matched with no `_` arm anywhere, so a new variant is a compile error at every
/// site that classifies one.
pub enum SeatClaim {
    /// A local model that must be resident first: gestalt-wave-planned and lease-protected against eviction (#1487).
    LocalModel(darkmux_gestalt::Placement),
    /// A call to an endpoint darkmux does not manage (#3035): zero local pool, bounded by its `limits.concurrent_calls`,
    /// one at a time when absent.
    UnmanagedEndpoint(EndpointSlot),
    /// No model at all: bounded by `runtime.dispatch_free_concurrency`, never by an endpoint's limit (#2394).
    NoModel,
    /// A local seat whose placement could not resolve (#1509): run one at a time and warned loudly, since it lost its
    /// #1487 lease protection.
    LocalModelUnresolved { reason: String },
}

impl SeatClaim {
    /// The seat class stamped on `step.start` (FLOW 1.41.0); exhaustive, so a new variant cannot ship without one.
    pub fn class(&self) -> darkmux_flow::payload::SeatClass {
        use darkmux_flow::payload::SeatClass;
        match self {
            SeatClaim::LocalModel(_) => SeatClass::LocalModel,
            SeatClaim::UnmanagedEndpoint(_) => SeatClass::UnmanagedEndpoint,
            SeatClaim::NoModel => SeatClass::NoModel,
            SeatClaim::LocalModelUnresolved { .. } => SeatClass::LocalModelUnresolved,
        }
    }
}

/// (#2577) Whether a subprocess-spawning [`StepKind`] can ever fall back to the process's ambient working directory,
/// which every worker thread shares and a worktree workflow may delete (#2532).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CwdPolicy {
    /// No subprocess, or every one gets a directory resolved from config or computed earlier in the run.
    NoAmbientDependency,
    /// May run in the process's ambient directory, refusing loudly when it is gone (`builtins::resolve_shell_cwd`).
    /// Only `procedural.shell`, pinned by the registry test; kinds in other crates record a #2577 audit.
    AmbientWithRefusal,
}

/// One registered step-kind implementation, synchronous and `Send + Sync` for `run_bounded` workers. `input` is each
/// complete dependency's output by id; `task` is the owning, assignable unit whose fields outrank `Step.config` (#1341).
pub trait StepKind: Send + Sync {
    fn id(&self) -> &'static str;
    /// Run the step with what the scheduler supplies from outside it ([`StepRunCtx`]); `Send`, so it crosses worker threads.
    fn run(&self, step: &Step, task: &Task, input: &BTreeMap<String, String>, ctx: &StepRunCtx) -> Result<StepOutcome>;

    /// (#1402) A short, human-facing name the graph lens, viewer and `mission status` show; defaults to `id()`.
    fn display_name(&self) -> &'static str {
        self.id()
    }

    /// (#1979) Which session this kind's dispatch records land under, declared by the kind so declaration and emission
    /// cannot disagree. Default `Step`; `None` only for a kind that never dispatches.
    fn session_scope(&self) -> SessionScope {
        SessionScope::Step
    }

    /// (#3074) Whether the scheduler may still start this kind after an operator signal: only a record-only kind that
    /// writes down how the run ended (#2588).
    fn runs_after_interrupt(&self) -> bool {
        false
    }

    /// Whether a step of this kind that finishes just after an abort is recorded as finished: `darkmux mission abort`
    /// reads that record to delete what the step made. Why: #3743, #3763.
    fn result_outlives_abort(&self) -> bool {
        self.runs_after_interrupt()
    }

    /// (#2394) The seat this step claims, with no default so a new kind must say. A scheduling class only: `run` does its
    /// own strict resolution; `input` and `ctx` let a data-dependent kind claim `NoModel` when its dispatch is a no-op (#1426).
    fn seat(
        &self,
        step: &Step,
        task: &Task,
        input: &std::collections::BTreeMap<String, String>,
        ctx: &StepRunCtx,
    ) -> SeatClaim;

    /// (#2614) A kind-owned precheck asked for every ready step before anything is made resident (`dispatch.internal`:
    /// `resume_from`). Never validate the workdir here: an earlier step in the run may create it.
    fn resume_precheck(
        &self,
        step: &Step,
        task: &Task,
        input: &std::collections::BTreeMap<String, String>,
        ctx: &StepRunCtx,
    ) -> Result<()> {
        let _ = (step, task, input, ctx);
        Ok(())
    }

    /// (#1530) The [`Port`]s this kind produces; an `Artifact` one is materialized on the run's [`ArtifactBus`]. Default none.
    fn provides(&self) -> &'static [Port] {
        &[]
    }

    /// (#1530) The [`Port`]s this kind consumes, declared intent only: nothing checks for a matching `provides`.
    fn requires(&self) -> &'static [Port] {
        &[]
    }

    /// (#2312) For a required data port, the `config` key whose literal value supplies it in place of a producer task.
    fn config_supplies(&self) -> &'static [(&'static str, &'static str)] {
        &[]
    }

    /// (#1530) Whether this kind is a sign-off gate holding its task at a reviewable checkpoint; a caller finds the gate
    /// by this property, not a step-id convention. Default `false`.
    fn is_gate(&self) -> bool {
        false
    }

    /// (#2577) Defaults to [`CwdPolicy::NoAmbientDependency`]; a kind that can fall back to the ambient directory must override.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }
}

#[cfg(test)]
mod endpoint_slot_tests {
    use super::*;

    #[test]
    fn an_inline_endpoints_label_carries_no_part_of_its_url() {
        let ep = darkmux_types::ModelEndpoint {
            url: Some("https://user:hunter2@api.example.com/v1?key=sekret".into()),
            ..Default::default()
        };
        let slot = EndpointSlot::of(&ep);
        assert!(slot.key().contains("api.example.com"), "the key stays unique per URL");
        for leak in ["hunter2", "sekret", "example.com", "https"] {
            assert!(!slot.label().contains(leak), "{leak} leaked into the label {:?}", slot.label());
        }
        assert!(slot.is_endpoint());
    }
}
