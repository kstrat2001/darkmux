//! darkmux recommends nothing: detection is read-only and bounded, and starts, loads and pulls nothing. Why: #3569.
//! An add writes `profiles.json`, so an app sends it only after its user confirms: the request is that confirmation.

use crate::client_pairing::{
    authenticate, err, internal, json_body, ApprovedClient, ClientMachine, ClientServerState,
};
use crate::client_wire::RequestVia;
use anyhow::anyhow;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use axum::Json;
use darkmux_profiles::engine::add::{AddRequest, Planned, Refusal};
use darkmux_profiles::engine::detect::{Detected, DetectedEngine, DetectedKind};
use darkmux_types::client_code::ClientCode;
use darkmux_types::ProfileRegistry;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub type DetectEngines = Arc<dyn Fn() -> Detected + Send + Sync>;
pub type LogAdd = Arc<dyn Fn(&str) + Send + Sync>;
pub type AddEngine = Arc<dyn Fn(&AddRequest) -> Result<Planned, Refusal> + Send + Sync>;

/// `GET /client/engines`.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ClientEngines {
    /// Some engine found is `usable`. `false` when none is installed or none
    /// found can be used.
    pub usable: bool,
    /// Each engine found (an engine not installed is not listed).
    pub detected: Vec<DetectedEngine>,
    pub machine: ClientMachine,
}

/// `POST /client/engines`: the engine to add, after the user confirmed.
/// Any paired client may send it: an app on this Mac, or a device paired
/// over the tailnet through the entry (as every route takes it there: its
/// token, from the tailnet user and device it paired as). Every add is
/// recorded in the `client serve` log, naming which of the two it came by.
#[derive(Debug, Clone, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddEngineBody {
    /// `tensorfold` or `flint`: an engine darkmux starts servers for, as
    /// `detected` lists it with `can_add`.
    pub engine: DetectedKind,
    /// Which of its `models` to add; may be left out when it holds one.
    #[serde(default)]
    pub model: Option<String>,
    /// The context to run it at, in tokens; may be left out when the model's
    /// `max_context` is stated, which is then used.
    #[serde(default)]
    pub n_ctx: Option<u32>,
}

/// `POST /client/engines`, 200: what was added to `profiles.json`.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EngineAdded {
    pub engine: DetectedKind,
    /// The new endpoint's id.
    pub endpoint: String,
    /// The loopback port darkmux serves the engine on.
    pub port: u16,
    /// The new profile, which `POST /client/work` names to run on it.
    pub profile: String,
    pub model: String,
    pub n_ctx: u32,
}

impl EngineAdded {
    fn of(engine: DetectedKind, p: &Planned) -> Self {
        EngineAdded {
            engine,
            endpoint: p.endpoint.clone(),
            port: p.port,
            profile: p.profile.clone(),
            model: p.model.clone(),
            n_ctx: p.n_ctx,
        }
    }
}

pub(crate) fn refusal_response(r: &Refusal) -> Response {
    let (status, code) = match r {
        Refusal::Unavailable(_) => (StatusCode::CONFLICT, ClientCode::EngineUnavailable),
        Refusal::Configured(_) | Refusal::Changed(_) => {
            (StatusCode::CONFLICT, ClientCode::Conflict)
        }
        Refusal::BadRequest(_) => (StatusCode::BAD_REQUEST, ClientCode::BadRequest),
        Refusal::Registry(_) => (StatusCode::UNPROCESSABLE_ENTITY, ClientCode::Unprocessable),
    };
    err(status, code, r.to_string())
}

pub(crate) async fn engines_handler(
    State(state): State<ClientServerState>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authenticate(&state, &headers) {
        return *r;
    }
    let detect = state.detect_engines.clone();
    match tokio::task::spawn_blocking(move || detect()).await {
        Ok(found) => Json(ClientEngines {
            usable: found.usable,
            detected: found.detected,
            machine: state.machine.clone(),
        })
        .into_response(),
        Err(e) => internal(anyhow!("engine detection panicked: {e}")),
    }
}

/// The listener's gate already let it in; the handler takes the token again, as every route does.
pub(crate) async fn engine_add_handler(
    State(state): State<ClientServerState>,
    via: Option<Extension<RequestVia>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let via = via.map_or(RequestVia::Local, |v| v.0);
    let req: AddEngineBody = match json_body(body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let add = state.add_engine.clone();
    let asked = AddRequest {
        engine: req.engine,
        model: req.model,
        n_ctx: req.n_ctx,
    };
    match tokio::task::spawn_blocking(move || add(&asked)).await {
        Ok(Ok(planned)) => {
            (state.log_add)(&added_line(&client, via, &planned));
            Json(EngineAdded::of(req.engine, &planned)).into_response()
        }
        Ok(Err(refused)) => refusal_response(&refused),
        Err(e) => internal(anyhow!("engine add panicked: {e}")),
    }
}

/// The serve log's line for an add: no token, no path.
pub(crate) fn added_line(client: &ApprovedClient, via: RequestVia, p: &Planned) -> String {
    use darkmux_types::config_enum::ConfigEnum;
    let signed = client
        .auto_approved
        .as_ref()
        .map(|s| format!(", signed {}/{}", s.team, s.bundle))
        .unwrap_or_default();
    darkmux_types::user_files::escape_text(&format!(
        "darkmux client serve: client `{}` ({}{signed}, {}) added engine `{}` to profiles.json: endpoint `{}` on port {}, profile `{}` running `{}` at {} tokens",
        client.name, client.id, origin(client, via), p.engine.token(), p.endpoint, p.port, p.profile, p.model, p.n_ctx
    ))
}

/// Through the tailnet entry the recorded identity is named: the gate let in only that one.
fn origin(client: &ApprovedClient, via: RequestVia) -> String {
    match (via, &client.tailnet) {
        (RequestVia::Local, _) => "an app on this Mac".to_string(),
        (RequestVia::Tailnet, Some(id)) => {
            format!(
                "over the tailnet from {}",
                crate::client_tailnet::described(id)
            )
        }
        (RequestVia::Tailnet, None) => "over the tailnet".to_string(),
    }
}

pub fn detect_here() -> Detected {
    let registry = darkmux_profiles::profiles::load_registry_quiet(None)
        .ok()
        .map(|l| l.registry);
    darkmux_profiles::engine::detect::detect(registry.as_ref())
}

pub fn add_here(req: &AddRequest) -> Result<Planned, Refusal> {
    let path = darkmux_profiles::profiles::registry_path(None);
    add_in(
        path.as_deref(),
        req,
        &darkmux_profiles::engine::detect::detect_servers,
        &darkmux_platform::tcp_port_free,
    )
}

pub type DetectIn<'a> = &'a dyn Fn(Option<&ProfileRegistry>) -> Vec<DetectedEngine>;

/// The request is the user's confirmation.
pub fn add_in(
    path: Option<&std::path::Path>,
    req: &AddRequest,
    detect: DetectIn<'_>,
    port_free: &dyn Fn(u16) -> bool,
) -> Result<Planned, Refusal> {
    let path = path.ok_or_else(|| {
        Refusal::Registry("this Mac has no profile registry; run `darkmux init` first".into())
    })?;
    if !path.exists() {
        return Err(Refusal::Registry(
            "this Mac has no profile registry; run `darkmux init` first".into(),
        ));
    }
    // Installed engines do not depend on the registry; whether one is configured is read under the lock (`apply`).
    let found = detect(None);
    darkmux_profiles::engine::add::apply(path, &found, req, port_free)
}
