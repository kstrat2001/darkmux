//! Whether darkmux can make a profile's model resident, as a listing reports it: #3466. Each engine
//! answers for itself through [`ask`], all at once, each bounded; codes match a dispatch's (#3574).

use super::server::{self, Dirs};
use super::tensorfold::{Tensorfold, TensorfoldProbe, VERIFIED_RELEASES};
use darkmux_types::client_code::ClientCode;
use darkmux_types::{EndpointKind, LoadedModel, ManagedBackend, ProfileModel};
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Every engine is asked at once, so a listing takes about the longest; the other match is [`ask`].
pub fn listing_bound(backend: ManagedBackend) -> Duration {
    match backend {
        // A cold `lms` takes seconds; a timeout reads `unknown`.
        ManagedBackend::Lmstudio => Duration::from_secs(10),
        ManagedBackend::Tensorfold | ManagedBackend::Flint => Duration::from_secs(3),
    }
}

/// Waiting is what keeps a probe killed at the bound from outliving the listing: #3466.
const REAP_GRACE: Duration = Duration::from_secs(1);

/// Whether darkmux can make a model resident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum AvailabilityState {
    /// Loaded or served now, at the profile's context.
    Resident,
    /// Not resident, and darkmux can load it or start its server.
    Startable,
    /// darkmux cannot make it resident; the reason says why.
    Unavailable,
    /// An endpoint darkmux only sends requests to; (#3574) also a Flint
    /// model rec's own server already serves, which a dispatch uses without
    /// darkmux managing it.
    External,
    /// A probe failed or ran out of time; the reason names which. Never read
    /// as `unavailable`. (#3450) Also a state a newer darkmux states that
    /// this one does not know, as a peer's machine card may carry one.
    #[serde(other)]
    Unknown,
}

/// A model's availability and, for every state but `resident`, `startable`
/// and `external`, a one-line reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Availability {
    pub state: AvailabilityState,
    pub reason: Option<String>,
    /// (#3574) Why, for an app to branch on: the code a dispatch refusing
    /// for the same reason carries (`dispatch.error`'s `payload.code`, the
    /// client API's `ClientCode` spelling), so there is one vocabulary:
    /// `engine_in_use` while rec's own server runs and does not serve the
    /// model, `engine_unavailable`, `port_in_use`, `model_start_failed`.
    /// Absent when no dispatch refusal fits (a registry problem a dispatch
    /// refuses before any engine is asked, a state that is not
    /// `unavailable`). Additive (card schema 1.5): an older reader ignores
    /// it, and a code a newer darkmux sends that this one does not know is
    /// kept as its text.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub code: Option<String>,
}

impl Availability {
    fn is(state: AvailabilityState) -> Self {
        Availability {
            state,
            reason: None,
            code: None,
        }
    }
    fn because(state: AvailabilityState, reason: impl Into<String>) -> Self {
        Availability {
            state,
            reason: Some(reason.into()),
            code: None,
        }
    }
    pub fn resident() -> Self {
        Self::is(AvailabilityState::Resident)
    }
    pub fn startable() -> Self {
        Self::is(AvailabilityState::Startable)
    }
    pub fn external() -> Self {
        Self::is(AvailabilityState::External)
    }
    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::because(AvailabilityState::Unavailable, reason)
    }
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self::because(AvailabilityState::Unknown, reason)
    }
    /// The code a dispatch refusing for the same reason carries: #3574.
    pub fn refused(code: ClientCode, reason: impl Into<String>) -> Self {
        let mut a = Self::unavailable(reason);
        a.code = Some(code.as_str().to_string());
        a
    }
}

pub trait EngineAnswer: Send {
    fn judge(&self, model: &ProfileModel) -> Availability;
    /// For the client listing's older `loaded` field.
    fn residents(&self) -> Option<Vec<LoadedModel>> {
        None
    }
}

/// The one match on the backend: a new engine is one arm here.
pub fn ask(backend: ManagedBackend) -> Box<dyn EngineAnswer> {
    match backend {
        ManagedBackend::Lmstudio => Box::new(LmStudioAnswer::ask()),
        ManagedBackend::Tensorfold => Box::new(TensorfoldAnswer::ask(
            Tensorfold::installed(),
            Dirs::under_home(),
        )),
        ManagedBackend::Flint => Box::new(FlintAnswer::ask(
            super::flint::Rec::installed(),
            Dirs::under_home(),
        )),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Listing {
    pub each: Vec<Availability>,
    pub lmstudio_residents: Option<Vec<LoadedModel>>,
}

/// `refusal` is the dispatch preflight's (`darkmux_crew::user_files::dispatch_refusal`).
pub fn list(models: &[ProfileModel], refusal: Option<String>) -> Listing {
    list_with(models, refusal, ask, listing_bound)
}

pub fn list_with(
    models: &[ProfileModel],
    refusal: Option<String>,
    ask: impl Fn(ManagedBackend) -> Box<dyn EngineAnswer> + Send + Sync + Clone + 'static,
    bound: impl Fn(ManagedBackend) -> Duration + Copy,
) -> Listing {
    if let Some(why) = refusal {
        let each = models
            .iter()
            .map(|_| Availability::unavailable(why.clone()))
            .collect();
        return Listing {
            each,
            lmstudio_residents: None,
        };
    }
    let (mut each, by_engine) = by_engine(models, bound);
    let now = std::time::Instant::now();
    let deadlines: Vec<(ManagedBackend, std::time::Instant)> = by_engine
        .iter()
        .map(|(b, _)| (*b, now + bound(*b)))
        .collect();
    let rx = ask_each(models, &by_engine, ask, &deadlines);
    let last = deadlines.iter().map(|(_, d)| *d).max().unwrap_or(now) + REAP_GRACE;
    let mut lmstudio_residents = None;
    for _ in 0..by_engine.len() {
        let Ok((backend, judged, residents)) =
            rx.recv_timeout(last.saturating_duration_since(std::time::Instant::now()))
        else {
            break;
        };
        // Just past the bound its probe was killed; what its other probes got still stands.
        accept(&mut each, &by_engine, backend, judged);
        if residents.is_some() {
            lmstudio_residents = residents;
        }
    }
    Listing {
        each,
        lmstudio_residents,
    }
}

fn accept(
    each: &mut [Availability],
    by_engine: &ByEngine,
    backend: ManagedBackend,
    judged: Vec<Availability>,
) {
    let idx = by_engine
        .iter()
        .find(|(b, _)| *b == backend)
        .map(|(_, idx)| idx);
    for (&i, a) in idx.into_iter().flatten().zip(judged) {
        each[i] = a;
    }
}

/// Until an engine answers: `external` unmanaged, `unavailable` unresolved, `unknown` managed.
type ByEngine = Vec<(ManagedBackend, Vec<usize>)>;

fn by_engine(
    models: &[ProfileModel],
    bound: impl Fn(ManagedBackend) -> Duration,
) -> (Vec<Availability>, ByEngine) {
    let mut by: ByEngine = Vec::new();
    let each = models
        .iter()
        .enumerate()
        .map(|(i, m)| match m.endpoint_kind() {
            Ok(EndpointKind::Unmanaged) => Availability::external(),
            Err(e) => Availability::unavailable(e.to_string()),
            Ok(EndpointKind::Managed(backend)) => {
                match by.iter_mut().find(|(b, _)| *b == backend) {
                    Some((_, idx)) => idx.push(i),
                    None => by.push((backend, vec![i])),
                }
                Availability::unknown(format!(
                    "{} did not answer within {} s",
                    engine_label(backend),
                    bound(backend).as_secs_f32()
                ))
            }
        })
        .collect();
    (each, by)
}

type Answered = (ManagedBackend, Vec<Availability>, Option<Vec<LoadedModel>>);

/// Detached: an engine that never answers must not hold the listing; each question is bounded.
fn ask_each(
    models: &[ProfileModel],
    by_engine: &ByEngine,
    ask: impl Fn(ManagedBackend) -> Box<dyn EngineAnswer> + Send + Sync + Clone + 'static,
    deadlines: &[(ManagedBackend, std::time::Instant)],
) -> std::sync::mpsc::Receiver<Answered> {
    let (tx, rx) = std::sync::mpsc::channel();
    for (backend, idx) in by_engine {
        let deadline = deadlines
            .iter()
            .find(|(b, _)| b == backend)
            .map(|(_, d)| *d);
        let (backend, tx, ask) = (*backend, tx.clone(), ask.clone());
        let theirs: Vec<ProfileModel> = idx.iter().map(|&i| models[i].clone()).collect();
        // Every probe ends by the listing's deadline, so none outlives it: #3466.
        std::thread::spawn(move || {
            crate::gestalt_host::lms_host::with_deadline_cap(deadline, || {
                let answer = ask(backend);
                let judged = theirs.iter().map(|m| answer.judge(m)).collect();
                let _ = tx.send((backend, judged, answer.residents()));
            })
        });
    }
    rx
}

/// Out of time is `unknown`, never `unavailable`.
fn ran_out_of_time(error: &str) -> bool {
    error.contains(darkmux_gestalt::HostError::TIMED_OUT)
}

fn engine_label(backend: ManagedBackend) -> &'static str {
    match backend {
        ManagedBackend::Lmstudio => "LM Studio",
        ManagedBackend::Tensorfold => "Tensorfold",
        ManagedBackend::Flint => "Flint",
    }
}


/// Through the engine facade ([`super::lmstudio`]), never `lms` directly: #316.
#[derive(Debug, Clone)]
pub struct LmStudioAnswer {
    pub loaded: Result<Vec<LoadedModel>, String>,
    pub catalog: Result<Vec<super::ModelMeta>, String>,
    /// A model can be loaded while LM Studio's server is off; a dispatch starts it, so `startable`: #3578.
    pub server: super::LmStudioServer,
}

impl LmStudioAnswer {
    pub fn ask() -> Self {
        let msg = |e: anyhow::Error| format!("{e:#}");
        let cap = crate::gestalt_host::lms_host::deadline_cap();
        std::thread::scope(|s| {
            let loaded = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, || {
                    super::lmstudio().loaded().map_err(msg)
                })
            });
            let catalog = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, || {
                    super::lmstudio().catalog().map_err(msg)
                })
            });
            let server = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, super::lmstudio_server)
            });
            LmStudioAnswer {
                server: server.join().unwrap_or(super::LmStudioServer::Unknown),
                loaded: loaded
                    .join()
                    .unwrap_or_else(|_| Err("listing its residents panicked".into())),
                catalog: catalog
                    .join()
                    .unwrap_or_else(|_| Err("listing its models panicked".into())),
            }
        })
    }
}

impl EngineAnswer for LmStudioAnswer {
    fn judge(&self, model: &ProfileModel) -> Availability {
        let n_ctx = match model.require_n_ctx() {
            Ok(n) => n,
            Err(e) => return Availability::unavailable(format!("{e:#}")),
        };
        let loaded = match &self.loaded {
            Ok(l) => l,
            Err(e) => return Availability::unknown(format!("LM Studio did not answer: {e}")),
        };
        if let super::LmStudioServer::OnPort(port) = self.server {
            return Availability::refused(ClientCode::EngineUnavailable, crate::lms::on_port_reason(port));
        }
        let key = darkmux_gestalt::bare_model_key(&model.id).to_string();
        if reuses_darkmuxs_instance(loaded, model, &key, n_ctx) {
            // Why: #3578.
            return if self.server == super::LmStudioServer::Off {
                Availability::startable()
            } else {
                Availability::resident()
            };
        }
        self.by_catalog(&key)
    }

    fn residents(&self) -> Option<Vec<LoadedModel>> {
        self.loaded.as_ref().ok().cloned()
    }
}

impl LmStudioAnswer {
    fn by_catalog(&self, key: &str) -> Availability {
        match &self.catalog {
            Err(e) => {
                Availability::unknown(format!("LM Studio did not list its downloaded models: {e}"))
            }
            Ok(models) if models.iter().any(|m| m.answers_to(key)) => Availability::startable(),
            Ok(_) => Availability::refused(
                ClientCode::EngineUnavailable,
                format!("LM Studio has no downloaded model `{key}`"),
            ),
        }
    }
}

/// Only darkmux's own instance at the profile's context or more (contract 4).
fn reuses_darkmuxs_instance(loaded: &[LoadedModel], model: &ProfileModel, key: &str, n_ctx: u32) -> bool {
    let placement = darkmux_gestalt::Placement {
        model_key: key.to_string(),
        identifier: crate::ownership::namespaced_identifier(model),
        min_ctx: n_ctx,
        seat: "availability".into(),
    };
    let residents: Vec<darkmux_gestalt::ResidentFact> = loaded
        .iter()
        .map(|m| darkmux_gestalt::ResidentFact {
            identifier: m.identifier.clone(),
            model_key: m.model.clone(),
            ctx: m.context,
            est_bytes: None,
            parallel: 0,
        })
        .collect();
    matches!(
        darkmux_gestalt::decide_residency(&residents, &placement),
        darkmux_gestalt::ResidencyDecision::Reuse { .. }
    )
}


#[derive(Debug, Clone)]
pub struct TensorfoldAnswer {
    pub tf: Tensorfold,
    pub facts: TensorfoldProbe,
    pub dirs: Dirs,
}

impl TensorfoldAnswer {
    pub fn ask(tf: Tensorfold, dirs: Dirs) -> Self {
        let facts = TensorfoldProbe::probe(&tf);
        TensorfoldAnswer { tf, facts, dirs }
    }
}

impl TensorfoldAnswer {
    /// What a dispatch refuses before it looks for a server, judged first: #3466.
    fn dispatch_problem(&self, model: &ProfileModel) -> Option<Availability> {
        if let Some(problem) = self.version_problem() {
            return Some(problem);
        }
        match self.facts.args_problem(model) {
            Err(e) => Some(Availability::unknown(format!("Tensorfold {e}"))),
            Ok(Some(why)) => Some(Availability::refused(
                ClientCode::ModelStartFailed,
                format!("engine_args: {why}"),
            )),
            Ok(None) => None,
        }
    }

    fn model_problem(&self, model: &ProfileModel) -> Option<Availability> {
        match self.facts.has_model(model) {
            Err(e) => Some(Availability::unknown(format!("Tensorfold {e}"))),
            Ok(false) => Some(Availability::refused(
                ClientCode::ModelStartFailed,
                format!("`{} models` does not list `{}`", self.tf.label(), model.id),
            )),
            Ok(true) => None,
        }
    }
}

impl TensorfoldAnswer {
    fn version_problem(&self) -> Option<Availability> {
        match &self.facts.version {
            Err(e) if ran_out_of_time(e) => Some(Availability::unknown(format!(
                "the Tensorfold binary did not answer in time: {e}"
            ))),
            Err(e) => Some(Availability::refused(
                ClientCode::EngineUnavailable,
                format!("the Tensorfold binary did not answer: {e}"),
            )),
            Ok(v) if !v.is_verified() => Some(Availability::refused(
                ClientCode::EngineUnavailable,
                format!("Tensorfold {v} is installed; this darkmux supports Tensorfold {VERIFIED_RELEASES}"),
            )),
            Ok(_) => None,
        }
    }
}

impl EngineAnswer for TensorfoldAnswer {
    /// `resident` only when a dispatch would reuse darkmux's server; `startable` when the engine has
    /// the model and the port is free or darkmux's: #3448, #3466.
    fn judge(&self, model: &ProfileModel) -> Availability {
        let endpoint = model.endpoint.as_ref();
        let id = endpoint.and_then(|e| e.named_id()).unwrap_or_default();
        let Some(port) = endpoint.and_then(|e| e.port) else {
            return Availability::unavailable(format!("endpoint `{id}` declares no `port`"));
        };
        let (argv, served_name) = match self.tf.serve_argv(port, model) {
            Ok(a) => a,
            Err(e) => return Availability::unavailable(format!("{e:#}")),
        };
        if let Some(problem) = self.dispatch_problem(model) {
            return problem;
        }
        let live = server::running_now(&self.dirs, id);
        if live
            .as_ref()
            .is_some_and(|r| server::serves(r, &argv, port, &served_name))
        {
            return Availability::resident();
        }
        if let Some(problem) = self.model_problem(model) {
            return problem;
        }
        if moves_to(port, live.as_ref()) && foreign_on_port(&self.dirs, id, port) {
            return foreign_port(port, id);
        }
        Availability::startable()
    }
}

fn foreign_port(port: u16, id: &str) -> Availability {
    Availability::refused(
        ClientCode::PortInUse,
        format!("something darkmux did not start answers on 127.0.0.1:{port}, the port of endpoint `{id}`"),
    )
}

/// Whether a start would bind `port` anew: no live server, or one on the endpoint's earlier port: #3731.
fn moves_to(port: u16, live: Option<&darkmux_types::engine_record::EngineRecord>) -> bool {
    live.is_none_or(|rec| rec.port != port)
}

/// Workers darkmux's exited server left on the port are darkmux's: #3497.
fn foreign_on_port(dirs: &Dirs, id: &str, port: u16) -> bool {
    server::port_taken(port) && server::left_behind(dirs, id).is_none()
}


#[derive(Debug, Clone)]
pub struct FlintAnswer {
    pub rec: super::flint::Rec,
    pub version: Result<String, String>,
    pub own_server: Result<Option<super::flint::OwnServer>, String>,
    /// Asked only while rec's own server is up; the key is dropped at once: #3574.
    pub key: Option<Result<(), String>>,
    pub dirs: Dirs,
}

impl FlintAnswer {
    /// Under the caller's deadline cap (a listing's bound): #3466.
    pub fn ask(rec: super::flint::Rec, dirs: Dirs) -> Self {
        let msg = |e: anyhow::Error| format!("{e:#}");
        let cap = crate::gestalt_host::lms_host::deadline_cap();
        let (version, own_server) = std::thread::scope(|s| {
            let version = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, || {
                    rec.verified_version().map_err(msg)
                })
            });
            let own = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, || {
                    rec.own_server().map_err(msg)
                })
            });
            (
                version
                    .join()
                    .unwrap_or_else(|_| Err("`rec --version` panicked".into())),
                own.join()
                    .unwrap_or_else(|_| Err("`rec status` panicked".into())),
            )
        });
        let key = crate::gestalt_host::lms_host::with_deadline_cap(cap, || own_server_key(&rec, &own_server));
        FlintAnswer {
            rec,
            version,
            own_server,
            key,
            dirs,
        }
    }

    fn rec_verdict(
        &self,
        model: &ProfileModel,
        darkmuxs: Option<&darkmux_types::engine_record::EngineRecord>,
    ) -> Option<Availability> {
        self.version_problem()
            .or_else(|| self.own_server_verdict(model, darkmuxs))
    }

    fn version_problem(&self) -> Option<Availability> {
        match &self.version {
            Err(e) if ran_out_of_time(e) => Some(Availability::unknown(format!(
                "rec did not answer in time: {e}"
            ))),
            Err(e) => Some(Availability::refused(
                ClientCode::EngineUnavailable,
                e.clone(),
            )),
            Ok(_) => None,
        }
    }

    /// Judged as a dispatch judges it ([`super::flint::own_server_use`]): #3574.
    fn own_server_verdict(
        &self,
        model: &ProfileModel,
        darkmuxs: Option<&darkmux_types::engine_record::EngineRecord>,
    ) -> Option<Availability> {
        let own = match &self.own_server {
            Err(e) => {
                return Some(Availability::unknown(format!(
                    "rec could not say whether its own server runs: {e}"
                )))
            }
            Ok(own) => own.as_ref(),
        };
        match keyed_own_server_use(own, model, darkmuxs, self.key.as_ref()) {
            Err(e) => Some(Availability::refused(ClientCode::EngineUnavailable, e)),
            Ok(super::flint::OwnServerUse::Free) => None,
            Ok(super::flint::OwnServerUse::Reuse { .. }) => Some(Availability::external()),
            Ok(super::flint::OwnServerUse::Refuse {
                address,
                why,
                remedy,
            }) => Some(Availability::refused(
                ClientCode::EngineInUse,
                super::flint::own_server_refusal(&address, &why, remedy),
            )),
        }
    }
}

/// The key is dropped at once, never kept; a listing and doctor both ask it here: #3574.
pub fn own_server_key(
    rec: &super::flint::Rec,
    own_server: &Result<Option<super::flint::OwnServer>, String>,
) -> Option<Result<(), String>> {
    matches!(own_server, Ok(Some(_)))
        .then(|| rec.auth_token().map(drop).map_err(|e| format!("{e:#}")))
}

/// The one decision a listing and doctor read; a dispatch makes it in `darkmux_crew::engine_dispatch`: #3574.
pub fn keyed_own_server_use(
    own: Option<&super::flint::OwnServer>,
    model: &ProfileModel,
    darkmuxs: Option<&darkmux_types::engine_record::EngineRecord>,
    key: Option<&Result<(), String>>,
) -> Result<super::flint::OwnServerUse, String> {
    let decided = super::flint::own_server_use(own, model, darkmuxs);
    match (&decided, key) {
        (super::flint::OwnServerUse::Reuse { .. }, Some(Err(e))) => Err(e.clone()),
        _ => Ok(decided),
    }
}

impl EngineAnswer for FlintAnswer {
    /// `external`, `resident` and `startable` as a dispatch would decide them: #3453, #3574.
    fn judge(&self, model: &ProfileModel) -> Availability {
        let endpoint = model.endpoint.as_ref();
        let id = endpoint.and_then(|e| e.named_id()).unwrap_or_default();
        let Some(port) = endpoint.and_then(|e| e.port) else {
            return Availability::unavailable(format!("endpoint `{id}` declares no `port`"));
        };
        let version = self
            .version
            .as_deref()
            .unwrap_or(super::flint::VERIFIED_RELEASE);
        let spec = match self.rec.serve_spec(id, port, model, version) {
            Ok(spec) => spec,
            Err(e) => {
                return Availability::refused(ClientCode::EngineUnavailable, format!("{e:#}"))
            }
        };
        let live = server::running_now(&self.dirs, id);
        if let Some(verdict) = self.rec_verdict(model, live.as_ref()) {
            return verdict;
        }
        if live
            .as_ref()
            .is_some_and(|r| server::serves(r, &spec.argv, port, &spec.served_name))
        {
            return Availability::resident();
        }
        if moves_to(port, live.as_ref()) && foreign_on_port(&self.dirs, id, port) {
            return foreign_port(port, id);
        }
        Availability::startable()
    }
}

#[cfg(test)]
#[path = "availability_tests.rs"]
mod tests;
