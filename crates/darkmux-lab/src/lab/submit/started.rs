//! The engine facts of a managed model LM Studio did not serve: what its run recorded of the server darkmux started,
//! else what the folder that server reads says now. Why: #1257.

use super::{model_files, names_engine, ran, read_or_unknown, stack_string, Caches, EngineFields, EngineRead, Input, Machine, ServedBy, Stated};
use crate::lab::manifest::{snapshot_matches, ModelHardware};
use anyhow::Result;
use darkmux_profiles::engine::flint::Rec;
use darkmux_profiles::engine::model_folder::{list, quant_in, ModelFolder, ServedModel};
use darkmux_types::{EndpointKind, ManagedBackend, ProfileModel};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub type FolderOf = Box<dyn Fn(ManagedBackend, &str) -> Option<PathBuf>>;

pub(super) enum Server {
    LmStudio,
    Started(Started),
    /// The run names an endpoint that nothing places today.
    Unplaced,
}

pub(super) struct Started {
    engine: ManagedBackend,
    /// `None` for a run from before a run recorded it, which alone is read by today's folder.
    recorded: Option<ServedModel>,
    /// As the profile names it, which is how the engine finds its folder.
    model_id: String,
}

/// As an engine resolves it on this machine now.
pub(super) fn folder_today(rec: &Rec, engine: ManagedBackend, model_id: &str) -> Option<PathBuf> {
    match engine {
        ManagedBackend::Tensorfold => darkmux_profiles::engine::tensorfold::model_folder(model_id),
        ManagedBackend::Flint => rec.model_dir(model_id).ok(),
        _ => None,
    }
}

fn agreed<T: PartialEq>(mut all: impl Iterator<Item = T>) -> Option<T> {
    let first = all.next()?;
    all.all(|other| other == first).then_some(first)
}

impl Machine {
    pub(super) fn server_of(&self, input: &Input, served: &ServedBy, stated: &Stated) -> Server {
        if !served.lmstudio {
            return Server::LmStudio;
        }
        let server = match input.engine() {
            Some(engine) if engine.starts_servers() => Server::Started(self.started(engine, input)),
            Some(_) => Server::LmStudio,
            None => self.placed(input),
        };
        let typed_another = |s: &Started| stated.engine.as_deref().is_some_and(|t| !names_engine(t, s.engine));
        match server {
            Server::Started(s) if typed_another(&s) => Server::LmStudio,
            other => other,
        }
    }

    fn started(&self, engine: ManagedBackend, input: &Input) -> Started {
        let today = self.entries(input).into_iter().filter(|(kind, _)| *kind == Some(EndpointKind::Managed(engine)));
        Started { engine, recorded: input.server(), model_id: agreed(today.map(|(_, id)| id)).unwrap_or_default() }
    }

    /// For a run that recorded no engine: its endpoint then, and what that endpoint is today.
    fn placed(&self, input: &Input) -> Server {
        let entries = self.entries(input);
        if entries.is_empty() {
            return Server::LmStudio;
        }
        match agreed(entries.iter().map(|(kind, _)| *kind)).flatten() {
            Some(EndpointKind::Managed(engine)) if engine.starts_servers() => Server::Started(self.started(engine, input)),
            Some(EndpointKind::Managed(_)) => Server::LmStudio,
            _ => Server::Unplaced,
        }
    }

    /// Each managed model of the run's name: what its endpoint is today, and the model's id. From the run's own list
    /// when it has one, else from today's profile.
    fn entries(&self, input: &Input) -> Vec<(Option<EndpointKind>, String)> {
        let dispatched = input.stats.get("model").and_then(Value::as_str).unwrap_or_default();
        let listed: Vec<ModelHardware> =
            input.manifest.get("model_hardware").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        let recorded = snapshot_matches(&listed, dispatched).into_iter();
        let recorded: Vec<_> = recorded.map(|e| (self.endpoint_today(e.endpoint.as_deref()), e.model.clone())).collect();
        if !recorded.is_empty() {
            return recorded;
        }
        let today = self.profile_models(&input.manifest, dispatched);
        today.into_iter().filter(|m| m.is_managed()).map(|m| (m.endpoint_kind().ok(), m.id)).collect()
    }

    /// A managed model with no endpoint is LM Studio's.
    fn endpoint_today(&self, id: Option<&str>) -> Option<EndpointKind> {
        let Some(id) = id else { return ProfileModel::default().endpoint_kind().ok() };
        self.registry.as_ref()?.endpoints.get(id)?.kind().ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn started_facts(
        &self,
        server: Started,
        input: &Input,
        stated: &Stated,
        caches: &mut Caches,
        name: &str,
        why: &mut Vec<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<EngineRead> {
        let (folder, weights_hash) = self.weights_served(&server, input, stated, caches, name, why, progress)?;
        // The folder's own words hold for the run when its files do.
        let held = folder.as_deref().filter(|_| weights_hash.is_some());
        let recorded = server.recorded.clone().unwrap_or_default();
        let quant = stated.quant.clone().or(recorded.quant).or_else(|| held.and_then(|f| self.quant_of(f, caches, name)));
        let engine = stated.engine.clone().unwrap_or_else(|| server.engine.display().to_string());
        if quant.is_none() {
            why.push(format!("quantization unknown (pass --engine {} --quant <its quantization>)", server.engine.display()));
        }
        let version = stated.engine_version.clone().or_else(|| version_written(recorded.engine_version?, why));
        let quant = stack_string("quant", quant, 40, why);
        Ok(EngineRead { engine: EngineFields { engine: Some(engine), backend: stated.engine_backend.clone(), version, quant }, weights_hash })
    }

    fn quant_of(&self, folder: &Path, caches: &mut Caches, name: &str) -> Option<String> {
        quant_in(folder).or_else(|| {
            let listed = caches.provenance(&self.provenance, name)?;
            let same = listed.weights_path?.canonicalize().ok()? == folder.canonicalize().ok()?;
            listed.quant.filter(|_| same)
        })
    }

    /// The folder and the hash of its files, when they are still the ones the run was served.
    #[allow(clippy::too_many_arguments)]
    fn weights_served(
        &self,
        server: &Started,
        input: &Input,
        stated: &Stated,
        caches: &mut Caches,
        name: &str,
        why: &mut Vec<String>,
        progress: &mut dyn FnMut(&str),
    ) -> Result<(Option<PathBuf>, Option<String>)> {
        let recorded = server.recorded.as_ref().and_then(|s| s.folder.as_ref());
        if let (None, Some(folder)) = (&stated.weights_dir, recorded) {
            return Ok(recorded_weights(folder, input, caches, name, why, progress));
        }
        let today = || (self.folder_of)(server.engine, &server.model_id).filter(|f| server.recorded.is_none() && model_files(f).is_some_and(|m| !m.is_empty()));
        let Some(folder) = stated.weights_dir.clone().or_else(today) else {
            why.push("weights unknown (pass --weights-dir)".to_string());
            return Ok((None, None));
        };
        let read = caches.weights(&folder, &input.run_id, name, input.started(), why, progress);
        let (hash, _) = read_or_unknown(read, stated, why)?;
        Ok((Some(folder), hash))
    }
}

/// Looked at before and after: a hash takes a minute, and the files can change under it.
fn recorded_weights(
    folder: &ModelFolder,
    input: &Input,
    caches: &mut Caches,
    name: &str,
    why: &mut Vec<String>,
    progress: &mut dyn FnMut(&str),
) -> (Option<PathBuf>, Option<String>) {
    let hash = folder.kept().and_then(|before| {
        let (hash, _) = caches.hashed(&folder.path, &input.run_id, name, progress).ok()?;
        hash.filter(|_| list(&folder.path) == Some(before))
    });
    if hash.is_none() {
        caches.weights.remove(&folder.path);
        why.push("the files in the model's folder are not the ones the run was served from (pass --weights-dir <a folder that has them>)".to_string());
    }
    (Some(folder.path.clone()), hash)
}

/// In the site's form: a version, after its program's name or alone.
fn version_written(version: String, why: &mut Vec<String>) -> Option<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let form = r"^(?:[A-Za-z][A-Za-z0-9._-]{0,39} )?v?\d{1,6}(?:\.\d{1,6}){0,3}(?:[-+][0-9A-Za-z.]{1,20})?$";
    let ok = RE.get_or_init(|| regex::Regex::new(form).expect("valid pattern")).is_match(&version);
    if !ok {
        why.push("engineVersion withheld: what the run recorded is not in the form the site takes".to_string());
    }
    ok.then_some(version)
}

/// What the user typed of the model against what the run recorded of it. Why: #1257.
pub(super) fn contradictions(input: &Input, stated: &Stated) -> Vec<String> {
    let Some(ran) = ran::recorded_ran_with(&input.manifest) else { return Vec::new() };
    let served = ran.served.unwrap_or_default();
    let said = |flag: &str, typed: &str, recorded: &str| {
        format!("{}: {flag} {typed} contradicts what the run recorded: {recorded}. Drop {flag}, or submit this run apart", input.run_id)
    };
    let engine = ran.engine.zip(stated.engine.as_deref()).filter(|(e, typed)| !names_engine(typed, *e));
    let version = served.engine_version.zip(stated.engine_version.as_deref()).filter(|(v, typed)| !same_version(v, typed));
    let quant = served.quant.zip(stated.quant.as_deref()).filter(|(q, typed)| !q.eq_ignore_ascii_case(typed.trim()));
    let folder = served.folder.zip(stated.weights_dir.as_deref()).filter(|(f, typed)| !f.could_be(typed));
    [
        engine.map(|(e, typed)| said("--engine", typed, &format!("{} served it", e.display()))),
        version.map(|(v, typed)| said("--engine-version", typed, &v)),
        quant.map(|(q, typed)| said("--quant", typed, &q)),
        folder.map(|_| said("--weights-dir", "<folder>", "its model's files have other names or sizes")),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// A program's name before the version may be left out.
fn same_version(recorded: &str, typed: &str) -> bool {
    let bare = |v: &str| v.rsplit(' ').next().unwrap_or_default().trim_start_matches('v').to_string();
    let typed = typed.trim();
    recorded.eq_ignore_ascii_case(typed) || (!typed.contains(' ') && bare(recorded) == bare(typed))
}

#[cfg(test)]
#[path = "started_tests.rs"]
mod tests;
