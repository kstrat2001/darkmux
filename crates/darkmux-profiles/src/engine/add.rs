//! Adding a detected engine to `profiles.json`: an endpoint and a profile, only what the request
//! names or the engine states, a checked text-level edit, never over a changed file: #3569.

use super::detect::{DetectedEngine, DetectedKind, DetectedState};
use darkmux_types::config_enum::ConfigEnum;
use darkmux_types::{EndpointKind, ManagedBackend};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    pub engine: DetectedKind,
    pub model: Option<String>,
    pub n_ctx: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextFrom {
    Requested,
    /// The engine states it as the model's largest context.
    EngineStated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub engine: ManagedBackend,
    pub endpoint: String,
    pub port: u16,
    pub profile: String,
    pub model: String,
    pub n_ctx: u32,
    pub n_ctx_from: ContextFrom,
    pub text: String,
}

impl Planned {
    pub fn summary(&self) -> String {
        let from = match self.n_ctx_from {
            ContextFrom::Requested => "",
            ContextFrom::EngineStated => ", the largest the engine states for it",
        };
        format!(
            "endpoint `{}` (`\"managed\": \"{}\"`, port {}) and profile `{}` running `{}` at a context of {} tokens{from}",
            self.endpoint,
            self.engine.token(),
            self.port,
            self.profile,
            self.model,
            self.n_ctx
        )
    }
}

/// By kind: what an app branches on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Unavailable(String),
    Configured(String),
    BadRequest(String),
    Registry(String),
    Changed(String),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Refusal::Unavailable(m)
        | Refusal::Configured(m)
        | Refusal::BadRequest(m)
        | Refusal::Registry(m)
        | Refusal::Changed(m)) = self;
        f.write_str(m)
    }
}

/// Ports are taken upward to [`LAST_PORT`], skipping declared and listening ones; 8091 is DESIGN.md's example.
pub const FIRST_PORT: u16 = 8091;
pub const LAST_PORT: u16 = 8190;

/// Writes nothing. `port_free` is `darkmux_platform::tcp_port_free` in production.
pub fn plan(
    text: &str,
    path: &Path,
    found: &[DetectedEngine],
    req: &AddRequest,
    port_free: &dyn Fn(u16) -> bool,
) -> Result<Planned, Refusal> {
    let backend = addable_kind(req.engine)?;
    let registry = crate::profiles::parse_registry_lenient(text)
        .map_err(|e| Refusal::Registry(format!("{e:#}")))?;
    let declared = super::detect::declaring(Some(&registry), backend);
    let engine = usable_unconfigured(found, req.engine, &declared)?;
    let (model, n_ctx, n_ctx_from) = chosen_model(engine, req)?;
    let original = clean_registry(text, path)?;
    let endpoint = free_name(
        backend.token(),
        &registry.endpoints.keys().cloned().collect::<Vec<_>>(),
    );
    let profile = free_name(
        backend.token(),
        &registry.profiles.keys().cloned().collect::<Vec<_>>(),
    );
    let port = free_port(&registry, port_free)?;
    let entries = Entries::new(backend, &endpoint, port, &profile, &model, n_ctx, engine);
    let edited = entries.insert(text)?;
    entries.verify(&original, &edited, path)?;
    Ok(Planned {
        engine: backend,
        endpoint,
        port,
        profile,
        model,
        n_ctx,
        n_ctx_from,
        text: edited,
    })
}

fn addable_kind(kind: DetectedKind) -> Result<ManagedBackend, Refusal> {
    kind.startable().ok_or_else(|| {
        Refusal::BadRequest(format!(
            "{} needs nothing added: darkmux runs work on it as it is. Only an engine darkmux starts servers for \
             (`tensorfold`, `flint`) is added",
            kind.label()
        ))
    })
}

/// The registry being edited, not what detection read, says whether it is configured, so an add
/// another one beat is refused as configured.
fn usable_unconfigured<'a>(
    found: &'a [DetectedEngine],
    kind: DetectedKind,
    declared: &[String],
) -> Result<&'a DetectedEngine, Refusal> {
    let Some(engine) = found.iter().find(|d| d.engine == kind) else {
        return Err(Refusal::Unavailable(format!(
            "{} is not installed on this machine",
            kind.label()
        )));
    };
    if !declared.is_empty() {
        return Err(Refusal::Configured(format!(
            "{} is configured already, as endpoint {}; edit profiles.json to change it",
            kind.label(),
            declared
                .iter()
                .map(|e| format!("`{e}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if engine.state != DetectedState::Usable {
        let why = engine.reason.as_deref().unwrap_or("it did not say why");
        return Err(Refusal::Unavailable(format!(
            "{} cannot be used: {why}",
            kind.label()
        )));
    }
    Ok(engine)
}

fn chosen_model(
    engine: &DetectedEngine,
    req: &AddRequest,
) -> Result<(String, u32, ContextFrom), Refusal> {
    let held = || {
        engine
            .models
            .iter()
            .map(|m| format!("`{}`", m.id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let model = match (&req.model, engine.models.as_slice()) {
        (Some(id), models) => models.iter().find(|m| &m.id == id).ok_or_else(|| {
            Refusal::BadRequest(format!(
                "{} has no model `{id}`; it holds {}",
                engine.engine.label(),
                held()
            ))
        })?,
        (None, [only]) => only,
        (None, _) => {
            return Err(Refusal::BadRequest(format!(
                "{} holds several models ({}); name the one to add",
                engine.engine.label(),
                held()
            )))
        }
    };
    let (n_ctx, from) = context(engine.engine, &model.id, req.n_ctx, model.max_context)?;
    Ok((model.id.clone(), n_ctx, from))
}

fn context(
    kind: DetectedKind,
    id: &str,
    asked: Option<u32>,
    stated: Option<u32>,
) -> Result<(u32, ContextFrom), Refusal> {
    match (asked, stated) {
        (Some(0), _) => Err(Refusal::BadRequest(
            "a context of 0 tokens runs nothing; name a larger one".into(),
        )),
        (Some(n), Some(max)) if n > max => Err(Refusal::BadRequest(format!(
            "`{id}` takes at most {max} tokens of context, as {} states; name {max} or fewer",
            kind.label()
        ))),
        (Some(n), _) => Ok((n, ContextFrom::Requested)),
        (None, Some(0)) => Err(Refusal::BadRequest(format!(
            "{} states a context of 0 tokens for `{id}`; name the context to run it at (`n_ctx`)",
            kind.label()
        ))),
        (None, Some(max)) => Ok((max, ContextFrom::EngineStated)),
        (None, None) => Err(Refusal::BadRequest(format!(
            "{} states no context for `{id}`; name the context to run it at (`n_ctx`)",
            kind.label()
        ))),
    }
}

/// A file the loader refuses (contract 7) is never edited.
fn clean_registry(text: &str, path: &Path) -> Result<serde_json::Value, Refusal> {
    if let Some(problem) = crate::profiles::user_file_problem_text(path, text) {
        return Err(Refusal::Registry(format!(
            "{problem}; fix it before adding an engine"
        )));
    }
    serde_json::from_str(text)
        .map_err(|e| Refusal::Registry(format!("{} is not JSON ({e})", path.display())))
}

pub fn free_name(base: &str, taken: &[String]) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while taken.iter().any(|t| t == &name) {
        name = format!("{base}-{n}");
        n += 1;
    }
    name
}

fn free_port(
    registry: &darkmux_types::ProfileRegistry,
    port_free: &dyn Fn(u16) -> bool,
) -> Result<u16, Refusal> {
    let declared: Vec<u16> = registry
        .endpoints
        .values()
        .filter_map(endpoint_port_here)
        .collect();
    (FIRST_PORT..=LAST_PORT)
        .find(|p| !declared.contains(p) && port_free(*p))
        .ok_or_else(|| {
            Refusal::Registry(format!(
                "no port from {FIRST_PORT} to {LAST_PORT} is free for the engine's server"
            ))
        })
}

/// A server darkmux starts (`port`), or a `url` on this machine's loopback.
fn endpoint_port_here(e: &darkmux_types::ModelEndpoint) -> Option<u16> {
    let url = e
        .url
        .as_deref()
        .filter(|u| darkmux_types::endpoint::url_names_this_machine(u));
    e.port.or_else(|| url.and_then(super::flint::endpoint_port))
}

struct Entries {
    backend: ManagedBackend,
    endpoint: (String, serde_json::Value),
    profile: (String, serde_json::Value),
}

impl Entries {
    fn new(
        backend: ManagedBackend,
        endpoint: &str,
        port: u16,
        profile: &str,
        model: &str,
        n_ctx: u32,
        engine: &DetectedEngine,
    ) -> Self {
        let version = engine
            .version
            .as_deref()
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        let description = format!(
            "{}{version} serving `{model}`, added by darkmux",
            engine.engine.label()
        );
        Entries {
            backend,
            endpoint: (
                endpoint.to_string(),
                serde_json::json!({ "managed": backend.token(), "port": port }),
            ),
            profile: (
                profile.to_string(),
                serde_json::json!({
                    "description": description,
                    "models": [{ "id": model, "n_ctx": n_ctx, "endpoint": endpoint }]
                }),
            ),
        }
    }

    fn insert(&self, text: &str) -> Result<String, Refusal> {
        let text = insert_member(text, "endpoints", &self.endpoint.0, &self.endpoint.1)?;
        insert_member(&text, "profiles", &self.profile.0, &self.profile.1)
    }

    /// Reads back as `original` plus exactly the two entries, passes the key check, and classifies as the engine.
    fn verify(
        &self,
        original: &serde_json::Value,
        edited: &str,
        path: &Path,
    ) -> Result<(), Refusal> {
        let not_written =
            |why: String| Refusal::Registry(format!("the edit was not written: {why}"));
        let back: serde_json::Value = serde_json::from_str(edited)
            .map_err(|e| not_written(format!("it would not parse ({e})")))?;
        if back != self.expected(original) {
            return Err(not_written(
                "it did not read back as the registry plus the two entries".into(),
            ));
        }
        if let Some(problem) = crate::profiles::user_file_problem_text(path, edited) {
            return Err(not_written(problem.to_string()));
        }
        self.classifies(edited).map_err(not_written)
    }

    fn expected(&self, original: &serde_json::Value) -> serde_json::Value {
        let mut want = original.clone();
        for (map, (id, value)) in [("endpoints", &self.endpoint), ("profiles", &self.profile)] {
            let slot = want
                .as_object_mut()
                .map(|o| o.entry(map).or_insert_with(|| serde_json::json!({})));
            if let Some(serde_json::Value::Object(m)) = slot {
                m.insert(id.clone(), value.clone());
            }
        }
        want
    }

    fn classifies(&self, edited: &str) -> Result<(), String> {
        let mut reg =
            crate::profiles::parse_registry_lenient(edited).map_err(|e| format!("{e:#}"))?;
        reg.materialize_endpoints();
        let kind = reg.endpoints.get(&self.endpoint.0).map(|e| e.kind());
        if !matches!(kind, Some(Ok(EndpointKind::Managed(b))) if b == self.backend) {
            return Err(format!(
                "endpoint `{}` would not read as `{}`",
                self.endpoint.0,
                self.backend.token()
            ));
        }
        let model = reg
            .profiles
            .get(&self.profile.0)
            .and_then(|p| p.models.first());
        match model.map(|m| m.endpoint_kind()) {
            Some(Ok(EndpointKind::Managed(b))) if b == self.backend => Ok(()),
            _ => Err(format!(
                "profile `{}` would not run on endpoint `{}`",
                self.profile.0, self.endpoint.0
            )),
        }
    }
}

/// Through the one registry write path, `crate::registry_write`: #3569.
pub fn write(path: &Path, original: &str, planned: &Planned) -> Result<(), Refusal> {
    crate::registry_write::replace(path, Some(original), &planned.text)
        .map_err(|e| written(path, e))
}

/// One hold of the registry's lock for plan and write; an engine another add configured first is refused.
pub fn apply(
    path: &Path,
    found: &[DetectedEngine],
    req: &AddRequest,
    port_free: &dyn Fn(u16) -> bool,
) -> Result<Planned, Refusal> {
    let _held = crate::registry_write::lock(path).map_err(|e| written(path, e))?;
    let text = crate::registry_write::read_now(path)
        .map_err(|e| written(path, e))?
        .ok_or_else(|| {
            Refusal::Registry(
                "there is no profile registry to add it to; run `darkmux init` first".into(),
            )
        })?;
    let planned = plan(&text, path, found, req, port_free)?;
    crate::registry_write::replace_locked(path, Some(&text), &planned.text)
        .map_err(|e| written(path, e))?;
    Ok(planned)
}

fn written(path: &Path, e: crate::registry_write::WriteError) -> Refusal {
    match e {
        crate::registry_write::WriteError::Changed => Refusal::Changed(format!(
            "{} changed since it was read; nothing was written. Ask again",
            path.display()
        )),
        crate::registry_write::WriteError::Failed(why) => Refusal::Registry(why),
    }
}


/// The rest of the text is kept byte for byte.
pub fn insert_member(
    text: &str,
    map: &str,
    id: &str,
    value: &serde_json::Value,
) -> Result<String, Refusal> {
    let entry = format!("{}: {}", serde_json::Value::from(id), value);
    let shape =
        || Refusal::Registry("profiles.json is not a JSON object darkmux can add to".to_string());
    match member_value(text, map) {
        Some(at) if text.as_bytes()[at] == b'{' => {
            Ok(after_brace(text, at, &format!("\n    {entry}")))
        }
        Some(_) => Err(Refusal::Registry(format!(
            "profiles.json's `{map}` is not an object"
        ))),
        None => {
            let root = skip_ws(text.as_bytes(), 0)
                .filter(|&i| text.as_bytes()[i] == b'{')
                .ok_or_else(shape)?;
            Ok(after_brace(
                text,
                root,
                &format!(
                    "\n  {}: {{\n    {entry}\n  }}",
                    serde_json::Value::from(map)
                ),
            ))
        }
    }
}

fn after_brace(text: &str, open: usize, member: &str) -> String {
    let rest = &text[open + 1..];
    let empty = rest.trim_start().starts_with('}');
    let sep = if empty { "\n" } else { "," };
    format!("{}{member}{sep}{rest}", &text[..=open])
}

fn member_value(text: &str, key: &str) -> Option<usize> {
    let b = text.as_bytes();
    let root = skip_ws(b, 0).filter(|&i| b[i] == b'{')?;
    let mut i = skip_ws(b, root + 1)?;
    while b[i] == b'"' {
        let (name, value) = member_at(text, i)?;
        if name == key {
            return Some(value);
        }
        i = next_member(b, skip_value(b, value)?)?;
    }
    None
}

fn member_at(text: &str, i: usize) -> Option<(&str, usize)> {
    let b = text.as_bytes();
    let (name, after) = string_at(text, i)?;
    let colon = skip_ws(b, after).filter(|&c| b[c] == b':')?;
    Some((name, skip_ws(b, colon + 1)?))
}

fn next_member(b: &[u8], after_value: usize) -> Option<usize> {
    let i = skip_ws(b, after_value)?;
    (b[i] == b',').then(|| skip_ws(b, i + 1)).flatten()
}

fn skip_ws(b: &[u8], i: usize) -> Option<usize> {
    (i..b.len()).find(|&j| !b[j].is_ascii_whitespace())
}

fn string_at(text: &str, i: usize) -> Option<(&str, usize)> {
    let end = string_end(text.as_bytes(), i)?;
    Some((&text[i + 1..end - 1], end))
}

fn string_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            b'"' => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

fn skip_value(b: &[u8], i: usize) -> Option<usize> {
    match b[i] {
        b'"' => string_end(b, i),
        b'{' | b'[' => container_end(b, i),
        _ => {
            (i..b.len()).find(|&j| matches!(b[j], b',' | b'}' | b']') || b[j].is_ascii_whitespace())
        }
    }
}

fn container_end(b: &[u8], i: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    while j < b.len() {
        match b[j] {
            b'"' => j = string_end(b, j)?,
            b'{' | b'[' => (depth, j) = (depth + 1, j + 1),
            b'}' | b']' if depth == 1 => return Some(j + 1),
            b'}' | b']' => (depth, j) = (depth - 1, j + 1),
            _ => j += 1,
        }
    }
    None
}

#[cfg(test)]
#[path = "add_tests.rs"]
mod tests;
