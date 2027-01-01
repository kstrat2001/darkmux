//! The engine facade: one interface the rest of darkmux asks about a model server, one backend
//! per kind; LM Studio delegates one-to-one to `crate::lms` and `LmsHost`: #316, ENGINES.md section 8.

pub mod add;
pub mod availability;
pub mod detect;
mod lmstudio;
pub mod model_folder;
mod openai_compat;
pub mod flint;
pub mod server;
pub mod tensorfold;
mod unresolved;

pub use lmstudio::LmStudio;
pub use openai_compat::{OpenAiCompatible, MODELS_PROBE_BOUND};
use unresolved::Unresolved;

use anyhow::Result;
use darkmux_gestalt::ModelHost;
use darkmux_types::LoadedModel;

/// One `lms ls --json` row: every model the catalog has downloaded, loaded or not (`darkmux profile scan`).
#[derive(Debug, Clone)]
pub struct ModelMeta {
    pub model_key: String,
    pub display_name: String,
    pub publisher: String,
    pub size_bytes: u64,
    pub params_string: Option<String>,
    pub architecture: Option<String>,
    pub max_context_length: Option<u32>,
    pub trained_for_tool_use: bool,
    pub model_type: String,
    /// Names `lms load` resolves as it resolves the key: #3466.
    pub load_names: Vec<String>,
}

impl ModelMeta {
    pub fn answers_to(&self, name: &str) -> bool {
        self.model_key == name || self.load_names.iter().any(|n| n == name)
    }
}

/// A fact LM Studio does not say is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProvenance {
    pub backend: Option<String>,
    pub quant: Option<String>,
    pub weights_path: Option<std::path::PathBuf>,
    pub runtime: Option<String>,
    pub runtime_installed_at_ms: Option<u64>,
}

/// Declared once by the engine; the core reads the declaration, never the engine's type (ENGINES.md 3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub residency: Residency,
    pub loading: Loading,
    pub unload: bool,
    /// Contract 4; without a mark, question 3's own record applies.
    pub ownership_mark: bool,
    pub catalog: CatalogFacts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Residency {
    Reported,
    NotReported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Loading {
    Explicit,
    /// darkmux cannot load or predict what the engine holds; it sends the profile's model and says so.
    Unknown,
}

/// A fact not carried is unknown, never zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogFacts {
    pub size: bool,
    pub context_limit: bool,
    pub tool_training: bool,
}

pub trait Engine {
    /// The core reads this, never the engine's type.
    fn capabilities(&self) -> Capabilities;

    /// As `default_engine` spells it; for a value naming no usable engine, that value: #316.
    fn name(&self) -> String;

    /// `false` only for a `default_engine` value naming no usable engine, which every question refuses.
    fn usable(&self) -> bool {
        true
    }

    /// `Ok(vec![])` means the engine reported none; anything it could not interpret is an `Err`.
    fn loaded(&self) -> Result<Vec<LoadedModel>>;

    /// A failed listing is an `Err`, never an empty catalog.
    fn catalog(&self) -> Result<Vec<ModelMeta>>;

    /// Taken verbatim; an instance already gone is the typed not-resident error ([`is_not_resident`]).
    fn unload(&self, identifier: &str) -> Result<()>;

    /// `None` when the engine has no lifecycle (darkmux cannot load or evict there).
    fn host(&self) -> Option<Box<dyn ModelHost>>;

    /// One unbounded spawn with no text fallback, moved as it was (ENGINES.md 8.2).
    fn resident_ids(&self) -> Result<Vec<String>>;

    /// A lab fingerprint field; never an error.
    fn version(&self) -> Option<String>;

    /// Never errors: every probe degrades to a warning in the ledger.
    fn ledger(&self) -> crate::model_ledger::ModelLedger;

    /// The doctor's binary check; `None` when the engine has no local binary.
    fn binary(&self) -> Option<(String, darkmux_types::config_access::Source)>;

    /// `Ok(None)`: the engine does not list that model.
    fn provenance(&self, _model_key: &str) -> Result<Option<ModelProvenance>> {
        Err(NotReported { engine: self.name(), question: "where a model's weights are" }.into())
    }
}

/// Every step of a managed model's lifecycle asks LM Studio by name, whatever the default engine;
/// a view of this machine's engine asks [`local`].
pub fn lmstudio() -> Box<dyn Engine> {
    Box::new(LmStudio)
}

/// The registry is read only when `default_engine` names an endpoint; a value naming no usable
/// engine is never LM Studio (contract 9).
pub fn local() -> Box<dyn Engine> {
    use darkmux_types::default_engine::{self, EngineChoice};
    let (raw, source) = darkmux_types::config_access::default_engine_with_source();
    if raw.trim().eq_ignore_ascii_case(default_engine::LMSTUDIO) {
        return Box::new(LmStudio);
    }
    let registry = match crate::profiles::load_registry_quiet(None) {
        Ok(l) => l.registry,
        Err(e) => {
            let load_error = format!("{e:#}");
            let refusal = default_engine::resolve_without_registry(&raw, source, &load_error).err();
            return Box::new(Unresolved { name: raw.trim().to_string(), reason: refusal.map_or(load_error, |r| r.to_string()) });
        }
    };
    match default_engine::resolve(&raw, source, &registry) {
        Ok(EngineChoice::Lmstudio) => Box::new(LmStudio),
        // `resolve` accepts only an unmanaged endpoint, which has a `url`.
        Ok(EngineChoice::Endpoint(id)) => {
            let url = registry.endpoints.get(&id).and_then(|e| e.url.clone()).unwrap_or_default();
            Box::new(OpenAiCompatible::new(id, url))
        }
        Err(refusal) => Box::new(Unresolved { name: raw.trim().to_string(), reason: refusal.to_string() }),
    }
}

/// Why: #3083.
pub fn is_not_resident(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<darkmux_gestalt::HostError>(),
        Some(darkmux_gestalt::HostError::NotResident { .. })
    )
}

/// Typed so a caller says so plainly instead of reading "none" (ENGINES.md section 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotReported {
    pub engine: String,
    /// Worded to follow "does not report".
    pub question: &'static str,
}

impl std::fmt::Display for NotReported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} does not report {}", self.engine, self.question)
    }
}

impl std::error::Error for NotReported {}

pub fn is_not_reported(err: &anyhow::Error) -> bool {
    err.downcast_ref::<NotReported>().is_some()
}

/// What [`Engine::capabilities`] declares is what the methods do, checked against a fake.
#[cfg(test)]
pub(crate) fn assert_declaration_holds(engine: &dyn Engine, unload_probe: &str) {
    let caps = engine.capabilities();
    let says_not_reported = |r: Result<()>| r.err().is_some_and(|e| is_not_reported(&e));

    let residency_unreported = [
        says_not_reported(engine.loaded().map(|_| ())),
        says_not_reported(engine.resident_ids().map(|_| ())),
    ];
    assert_eq!(
        residency_unreported,
        [caps.residency == Residency::NotReported; 2],
        "residency {:?} disagrees with loaded/resident_ids",
        caps.residency
    );
    assert_eq!(engine.host().is_some(), caps.loading == Loading::Explicit, "loading {:?} disagrees with host()", caps.loading);
    assert_eq!(!says_not_reported(engine.unload(unload_probe)), caps.unload, "unload {} disagrees with unload()", caps.unload);
    if let Ok(rows) = engine.catalog() {
        assert!(!rows.is_empty(), "the fake must list a model for the catalog facts to be checked");
        for m in &rows {
            assert_eq!(m.size_bytes != 0, caps.catalog.size, "{}: size", m.model_key);
            assert_eq!(m.max_context_length.is_some(), caps.catalog.context_limit, "{}: context limit", m.model_key);
        }
    }
}


pub use crate::lms::{LmStudioServer, ServerNotReady, ServerStart, ServerStartFailed};

/// Asked only when `lmstudio_url` is this machine's: #3578.
pub fn lmstudio_server() -> LmStudioServer {
    crate::lms::server_state()
}

/// Why: #3578.
pub fn ensure_lmstudio_server() -> std::result::Result<ServerStart, ServerNotReady> {
    crate::lms::ensure_server_running()
}

#[cfg(test)]
mod local_engine_tests {
    use super::*;

    /// Why: #316. A managed model's load asks [`lmstudio`]; a view of the machine asks [`local`].
    #[test]
    fn no_production_code_asks_the_local_engine_for_a_load_lifecycle() {
        fn sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut files = Vec::new();
        sources(&root.join("src"), &mut files);
        // Why: #3112 (`darkmux-runtime-linked` has no `src` of its own).
        for krate in std::fs::read_dir(root.join("crates")).unwrap().flatten() {
            let src = krate.path().join("src");
            if src.is_dir() {
                sources(&src, &mut files);
            }
        }
        assert!(files.len() > 100, "the scan found the workspace sources: {}", files.len());
        let offenders: Vec<String> = files
            .iter()
            .filter(|f| !f.to_string_lossy().contains("test"))
            .filter(|f| {
                let code: String = std::fs::read_to_string(f)
                    .unwrap()
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .flat_map(str::split_whitespace)
                    .collect();
                code.contains(&["engine::local()", ".host()"].concat())
            })
            .map(|f| f.display().to_string())
            .collect();
        assert!(offenders.is_empty(), "ask engine::lmstudio() for a managed model's load lifecycle: {offenders:?}");
    }

    /// Why: #316.
    #[test]
    #[serial_test::serial]
    fn the_local_engine_and_endpointless_models_follow_default_engine() {
        let dir = tempfile::tempdir().unwrap();
        let reg = dir.path().join("profiles.json");
        std::fs::write(
            &reg,
            r#"{"profiles": {"p": {"models": [{"id": "m", "n_ctx": 1}, {"id": "k", "n_ctx": 1, "endpoint": "lms"}]}},
                "endpoints": {"mlx": {"url": "http://127.0.0.1:9/v1"}, "lms": {"managed": "lmstudio"}}}"#,
        )
        .unwrap();
        let reg = reg.to_string_lossy().into_owned();
        let with = |value: Option<&str>, profiles: &str| {
            unsafe {
                std::env::set_var("DARKMUX_PROFILES", profiles);
                match value {
                    Some(v) => std::env::set_var("DARKMUX_DEFAULT_ENGINE", v),
                    None => std::env::remove_var("DARKMUX_DEFAULT_ENGINE"),
                }
            }
            let engine = local();
            let models = crate::profiles::load_registry_quiet(None).map(|l| l.registry.profiles["p"].models.clone());
            (engine.capabilities().loading, engine.loaded().map_err(|e| e.to_string()).err(), models)
        };
        let default = with(None, &reg);
        let mlx = with(Some("mlx"), &reg);
        let bogus = with(Some("mxl"), &reg);
        let no_registry = with(Some("mlx"), "/nonexistent/profiles.json");
        unsafe {
            std::env::remove_var("DARKMUX_PROFILES");
            std::env::remove_var("DARKMUX_DEFAULT_ENGINE");
        }

        assert_eq!(default.0, Loading::Explicit, "unset is LM Studio");
        assert!(default.2.as_ref().unwrap()[0].is_managed(), "and an endpointless model stays managed");

        assert_eq!(mlx.0, Loading::Unknown);
        assert_eq!(mlx.1.as_deref(), Some("mlx does not report which models it has loaded"));
        let models = mlx.2.unwrap();
        assert_eq!(models[0].endpoint.as_ref().and_then(|e| e.named_id()), Some("mlx"), "endpointless goes to mlx");
        assert!(models[1].is_managed(), "a model pinned to a managed endpoint stays on LM Studio");

        for (case, err) in [("bogus", bogus.1), ("no registry", no_registry.1)] {
            let err = err.unwrap_or_else(|| panic!("{case}: never read as LM Studio"));
            assert!(err.starts_with("the default engine cannot be used: env var DARKMUX_DEFAULT_ENGINE: "), "{case}: {err}");
        }
        assert_eq!(bogus.0, Loading::Unknown, "a bad value is not LM Studio");
        assert!(bogus.2.unwrap()[0].is_managed(), "a bad value moves no model; preflight refuses it");
    }
}
