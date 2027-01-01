//! (#2902) The one endpoint/model resolver: a [`Target`] carries the selected model with its own endpoint and
//! window, so the two cannot come apart. `step_kinds::endpoint_conformance` fails a call site deciding alone.

use anyhow::{bail, Result};
use darkmux_types::{Dialect, EndpointKind, ModelEndpoint, Profile, ProfileModel, ProfileRegistry};

#[derive(Debug, Clone)]
pub struct Target {
    /// After `--profile`, then `role_profiles`, then `default_profile`.
    pub profile_name: String,
    pub profile: Profile,
    /// The SELECTED model (`select_model`), never simply the profile default.
    pub model: ProfileModel,
    pub endpoint: ModelEndpoint,
    pub kind: EndpointKind,
    pub dialect: Dialect,
    /// (#3833) Resolved once from `ModelEndpoint::resolved_assistant_prefill`.
    pub assistant_prefill: darkmux_types::AssistantPrefill,
    pub chat_url: String,
}

impl Target {
    pub fn is_managed(&self) -> bool {
        self.kind.is_managed()
    }

    /// The engine darkmux manages here; `None` for an endpoint it only calls.
    pub fn engine(&self) -> Option<darkmux_types::ManagedBackend> {
        match self.kind {
            EndpointKind::Managed(engine) => Some(engine),
            EndpointKind::Unmanaged => None,
        }
    }

    /// The selected model's own window: the compaction trigger's and the managed load size (#2902).
    pub fn n_ctx(&self) -> Option<u32> {
        self.model.n_ctx
    }

    /// `darkmux:<key>` on a managed endpoint (#2240), the id as written on an unmanaged one. On Flint it is
    /// `flint`, the one name rec's server answers to (#3453).
    pub fn wire_model(&self) -> String {
        match self.kind {
            EndpointKind::Managed(darkmux_types::ManagedBackend::Flint) => {
                darkmux_profiles::engine::flint::SERVED_NAME.to_string()
            }
            EndpointKind::Managed(_) => crate::dispatch_internal::managed_wire_model(&self.model),
            EndpointKind::Unmanaged => self.model.id.clone(),
        }
    }

    /// `None` on a managed endpoint: its records carry the LM Studio base (`usage::lmstudio_endpoint`).
    pub fn route_label(&self) -> Option<String> {
        match self.kind {
            EndpointKind::Unmanaged => Some(endpoint_route_label(&self.endpoint, &self.model.id)),
            // (#3448, #3453) A server darkmux starts is labeled by where it serves, never as the LM Studio default.
            EndpointKind::Managed(backend) if backend.starts_servers() => Some(darkmux_flow::unmanaged_route_label(
                &darkmux_types::endpoint::url_host(&self.chat_url)
                    .unwrap_or_else(|| format!("127.0.0.1:{}", self.endpoint.port.unwrap_or_default())),
                &self.model.id,
            )),
            EndpointKind::Managed(_) => None,
        }
    }
}

/// The host (never the path, never credentials) and the model id.
pub fn endpoint_route_label(ep: &ModelEndpoint, model_id: &str) -> String {
    darkmux_flow::unmanaged_route_label(ep.host().as_deref().unwrap_or("remote"), model_id)
}

/// (#3207) The machine's utility binding resolved to where its jobs go.
#[derive(Debug, Clone)]
pub struct UtilityTarget {
    pub id: String,
    pub n_ctx: Option<u32>,
    pub endpoint: ModelEndpoint,
    pub kind: EndpointKind,
    pub dialect: Dialect,
    pub chat_url: String,
}

impl UtilityTarget {
    pub fn is_managed(&self) -> bool {
        self.kind.is_managed()
    }

    /// The bare id on an unmanaged endpoint: darkmux owns nothing there (contract 4).
    pub fn wire_model(&self) -> String {
        match self.kind {
            EndpointKind::Managed(_) => crate::dispatch_internal::compactor_wire_model_id(&self.id),
            EndpointKind::Unmanaged => self.id.clone(),
        }
    }

    /// `None` on a managed endpoint, whose records carry the LM Studio base.
    pub fn route_label(&self) -> Option<String> {
        (!self.is_managed()).then(|| endpoint_route_label(&self.endpoint, &self.id))
    }
}

/// (#3207) `Ok(None)` with no utility model; never a guess at LM Studio. A server darkmux starts is refused:
/// the utility jobs start no server (#3698).
pub fn utility_target_in(registry: &ProfileRegistry) -> Result<Option<UtilityTarget>> {
    let Some(id) = registry.utility_model_id() else { return Ok(None) };
    if let Some(refused) = darkmux_types::config_enum::utility_on_engine_server(registry).first() {
        bail!("utility model `{id}`: {refused}");
    }
    let endpoint = registry.utility_endpoint().unwrap_or_else(ModelEndpoint::managed_lmstudio);
    let kind = endpoint.kind()?;
    let dialect = endpoint.resolved_dialect()?;
    let chat_url = endpoint.chat_url()?;
    Ok(Some(UtilityTarget {
        id: id.to_string(),
        n_ctx: registry.utility_model_n_ctx(),
        endpoint,
        kind,
        dialect,
        chat_url,
    }))
}

#[derive(Debug, Clone)]
pub enum Resolution {
    Target(Box<Target>),
    /// The container path refuses to dispatch. `undefined_default` is a `default_profile` that names no profile.
    NoProfile { undefined_default: Option<String> },
    NoModel { profile_name: String, profile: Box<Profile>, error: String },
}

impl Resolution {
    /// Both no-profile and no-model are fatal for a dispatch; there is no fallback model.
    pub fn require(
        self,
        role_id: &str,
        requested: Option<&str>,
        registry_path: &std::path::Path,
    ) -> Result<Target> {
        match self {
            Resolution::Target(t) => Ok(*t),
            Resolution::NoProfile { undefined_default } => bail!(darkmux_profiles::profiles::no_profile_message(
                Some(role_id),
                requested,
                undefined_default.as_deref(),
                Some(registry_path),
            )),
            Resolution::NoModel { profile_name, error, .. } => bail!(
                "profile `{profile_name}` selects no model for role `{role_id}` ({error}). Add a model \
                 for it to profile `{profile_name}` in {}.",
                registry_path.display()
            ),
        }
    }

    pub fn target(self) -> Option<Target> {
        match self {
            Resolution::Target(t) => Some(*t),
            _ => None,
        }
    }
}

/// (#2905) Read live, and only without an explicit `--profile`: the override always wins.
pub(crate) fn role_profile_binding(role_id: Option<&str>, profile_override: Option<&str>) -> Option<String> {
    match (role_id, profile_override) {
        (Some(role_id), None) => darkmux_types::config_access::role_profile(role_id),
        _ => None,
    }
}

/// (#1547) `--profile`, else `mapped`, else `default_profile`. `mapped` is supplied so every arm is
/// unit-testable (`config_access` is hard-empty under test builds, #811).
pub(crate) fn resolve_role_aware_profile_with<'a>(
    role_id: &str,
    profile_override: Option<&str>,
    mapped: Option<String>,
    registry: &'a ProfileRegistry,
) -> Result<Option<(String, &'a Profile)>> {
    if profile_override.is_none() {
        if let Some(mapped) = mapped {
            let binding = darkmux_profiles::profiles::RoleBinding::Mapped(mapped);
            let resolved = darkmux_profiles::profiles::resolve_role_profile_with(role_id, &binding, registry)?;
            return Ok(Some((resolved.profile_name, resolved.profile)));
        }
    }
    Ok(registry.resolve_active(profile_override).map(|(name, profile)| (name.to_string(), profile)))
}

/// A quarantined profile is an error (#1282), and so is a model on an unclassified endpoint, named by id:
/// never a silent fall to another profile or a guess at the managed default.
pub fn resolve_in(
    registry: &ProfileRegistry,
    role: &crate::types::Role,
    profile_override: Option<&str>,
    mapped: Option<String>,
    allow_utility_model: bool,
) -> Result<Resolution> {
    if let Some(req) = profile_override {
        // (#2916) A `profile@machine` address is never read as an undefined local name that falls to `default_profile`.
        if let Some(msg) = darkmux_types::profile_address::local_only_refusal(req, "this dispatch path") {
            bail!(msg);
        }
        if let Some(msg) = registry.quarantine_error_for(req) {
            bail!(msg);
        }
    }
    let Some((profile_name, profile)) =
        resolve_role_aware_profile_with(&role.id, profile_override, mapped, registry)?
    else {
        if let Some(default_name) = registry.default_profile.as_deref() {
            if let Some(msg) = registry.quarantine_error_for(default_name) {
                bail!(msg);
            }
        }
        return Ok(Resolution::NoProfile { undefined_default: registry.default_profile.clone() });
    };
    select_in_profile(registry, role, profile_name, profile, allow_utility_model)
}

/// For a caller that resolved the profile by its own precedence (the launcher's strict `--param` bindings).
pub fn select_in_profile(
    registry: &ProfileRegistry,
    role: &crate::types::Role,
    profile_name: String,
    profile: &Profile,
    allow_utility_model: bool,
) -> Result<Resolution> {
    let skill_index: std::collections::HashMap<String, crate::types::Skill> = crate::loader::load_skills()
        .unwrap_or_default()
        .into_iter()
        .map(|s| (s.id.clone(), s))
        .collect();
    let set_aside = if allow_utility_model { None } else { registry.utility_model_id() };
    let id = match crate::select::select_model(role, profile, |id| skill_index.get(id), set_aside) {
        Ok(id) => id,
        Err(e) => {
            return Ok(Resolution::NoModel {
                profile_name,
                profile: Box::new(profile.clone()),
                error: e.to_string(),
            })
        }
    };
    let Some(model) = profile.models.iter().find(|m| m.id == id).cloned() else {
        return Ok(Resolution::NoModel {
            profile_name,
            profile: Box::new(profile.clone()),
            error: format!("selected model `{id}` is not in the profile's models[]"),
        });
    };
    Ok(Resolution::Target(Box::new(target_for(profile_name, profile.clone(), model)?)))
}

pub fn target_for(profile_name: String, profile: Profile, model: ProfileModel) -> Result<Target> {
    let endpoint = model.endpoint.clone().unwrap_or_else(ModelEndpoint::managed_lmstudio);
    let kind = endpoint.kind()?;
    let dialect = endpoint.resolved_dialect()?;
    let assistant_prefill = endpoint.resolved_assistant_prefill()?;
    let chat_url = endpoint.chat_url()?;
    Ok(Target { profile_name, profile, model, endpoint, kind, dialect, assistant_prefill, chat_url })
}

/// An inline definition is used as written; an `endpoints` id is looked up in the registry (#2902, #3035).
fn step_endpoint_of_any_kind(
    endpoint: Option<&crate::step_config::EndpointRef>,
    config_path: Option<&str>,
) -> Result<Option<(ModelEndpoint, EndpointKind)>> {
    use crate::step_config::EndpointRef;
    let Some(endpoint) = endpoint else { return Ok(None) };
    let ep: ModelEndpoint = match endpoint {
        EndpointRef::Id(id) => darkmux_profiles::profiles::load_registry(config_path)?.registry.endpoint_named(id),
        EndpointRef::Inline(inline) => (**inline).clone(),
    };
    let kind = ep.kind()?;
    // (#3448, #3453) A step's own endpoint starts no server, so one darkmux starts would fall through to an
    // LM Studio load: refused by name.
    if let EndpointKind::Managed(backend) = kind {
        if backend.starts_servers() {
            anyhow::bail!(
                "a step's `config.endpoint` names a `{}` endpoint, and `dispatch.single_shot` / `dispatch.map` do \
                 not start engine servers (#3448); run it through a role and a `dispatch` step, which does",
                darkmux_types::config_enum::ConfigEnum::token(backend)
            );
        }
    }
    Ok(Some((ep, kind)))
}

/// `Ok(None)` when absent or managed (the local arm).
pub fn step_unmanaged_endpoint(
    endpoint: Option<&crate::step_config::EndpointRef>,
    config_path: Option<&str>,
) -> Result<Option<ModelEndpoint>> {
    Ok(match step_endpoint_of_any_kind(endpoint, config_path)? {
        Some((ep, EndpointKind::Unmanaged)) => Some(ep),
        Some((_, EndpointKind::Managed(_))) | None => None,
    })
}

/// (#3035) A managed endpoint's local arm still carries its limits.
pub fn step_managed_endpoint(
    endpoint: Option<&crate::step_config::EndpointRef>,
    config_path: Option<&str>,
) -> Result<Option<ModelEndpoint>> {
    Ok(match step_endpoint_of_any_kind(endpoint, config_path)? {
        Some((ep, EndpointKind::Managed(_))) => Some(ep),
        Some((_, EndpointKind::Unmanaged)) | None => None,
    })
}

#[cfg(test)]
mod step_endpoint_tests {
    use crate::step_config::EndpointRef;
    use serde_json::json;

    fn step_unmanaged_endpoint(
        config: &serde_json::Value,
        path: Option<&str>,
    ) -> anyhow::Result<Option<darkmux_types::ModelEndpoint>> {
        let endpoint: Option<EndpointRef> = config.get("endpoint").map(|v| serde_json::from_value(v.clone()).unwrap());
        super::step_unmanaged_endpoint(endpoint.as_ref(), path)
    }

    #[test]
    fn a_step_endpoint_is_hosted_only_when_unmanaged() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pf = tmp.path().join("profiles.json");
        std::fs::write(
            &pf,
            r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":1}]}},
                "endpoints":{"hosted":{"url":"https://h.example/v1"},"lms":{"managed":"lmstudio"}}}"#,
        )
        .unwrap();
        let path = pf.to_str();
        assert!(step_unmanaged_endpoint(&json!({}), path).unwrap().is_none());
        let err = step_unmanaged_endpoint(&json!({"endpoint": {}}), path).unwrap_err();
        assert!(format!("{err:#}").contains("neither"), "an endpoint of no declared kind is refused: {err:#}");
        assert!(step_unmanaged_endpoint(&json!({"endpoint": {"managed": "lmstudio"}}), path).unwrap().is_none());
        let inline = step_unmanaged_endpoint(&json!({"endpoint": {"url": "https://i.example/v1"}}), path).unwrap();
        assert_eq!(inline.unwrap().url.as_deref(), Some("https://i.example/v1"));
        let named = step_unmanaged_endpoint(&json!({"endpoint": "hosted"}), path).unwrap().unwrap();
        assert_eq!(named.named_id(), Some("hosted"));
        assert_eq!(named.url.as_deref(), Some("https://h.example/v1"));
        assert!(step_unmanaged_endpoint(&json!({"endpoint": "lms"}), path).unwrap().is_none());
        let managed = |config: &serde_json::Value| {
            let endpoint: Option<EndpointRef> = config.get("endpoint").map(|v| serde_json::from_value(v.clone()).unwrap());
            super::step_managed_endpoint(endpoint.as_ref(), path).unwrap()
        };
        assert_eq!(managed(&json!({"endpoint": "lms"})).unwrap().named_id(), Some("lms"));
        assert!(managed(&json!({"endpoint": "hosted"})).is_none() && managed(&json!({})).is_none());
        let err = step_unmanaged_endpoint(&json!({"endpoint": "nope"}), path).unwrap_err();
        assert!(format!("{err:#}").contains("nope"), "{err:#}");
    }
}

#[cfg(test)]
mod resolve_tests {
    fn role() -> crate::types::Role {
        serde_json::from_str(
            r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap()
    }

    #[test]
    fn a_step_endpoint_on_tensorfold_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let pf = dir.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8}]}},"endpoints":{"tf":{"managed":"tensorfold","port":8091}}}"#).unwrap();
        let cfg = Some(pf.to_str().unwrap());
        let tf = crate::step_config::EndpointRef::Id("tf".into());
        for err in [super::step_unmanaged_endpoint(Some(&tf), cfg).unwrap_err(), super::step_managed_endpoint(Some(&tf), cfg).unwrap_err()] {
            let msg = format!("{err:#}");
            assert!(msg.contains("tensorfold") && msg.contains("#3448"), "{msg}");
        }
    }

    #[test]
    fn a_step_endpoint_on_flint_is_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let pf = dir.path().join("profiles.json");
        std::fs::write(&pf, r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":8}]}},"endpoints":{"fl":{"managed":"flint","port":8092}}}"#).unwrap();
        let cfg = Some(pf.to_str().unwrap());
        let fl = crate::step_config::EndpointRef::Id("fl".into());
        for err in [super::step_unmanaged_endpoint(Some(&fl), cfg).unwrap_err(), super::step_managed_endpoint(Some(&fl), cfg).unwrap_err()] {
            let msg = format!("{err:#}");
            assert!(msg.contains("names a `flint` endpoint"), "{msg}");
        }
    }

    #[test]
    fn the_wire_model_is_flint_on_a_flint_endpoint_and_darkmux_named_elsewhere() {
        let target = |managed: &str| {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "flint-int4", "n_ctx": 8192, "endpoint": "e"}]}},
                "endpoints": {"e": {"managed": managed, "port": 8092}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            let profile = reg.profiles["p"].clone();
            super::target_for("p".into(), profile.clone(), profile.models[0].clone()).unwrap()
        };
        let fl = target("flint");
        assert_eq!(fl.wire_model(), "flint");
        assert_eq!(fl.route_label().as_deref(), Some(darkmux_flow::unmanaged_route_label("127.0.0.1:8092", "flint-int4").as_str()));
        assert_eq!(target("tensorfold").wire_model(), "darkmux:flint-int4");
    }

    #[test]
    fn utility_target_in_refuses_a_binding_on_an_engine_server() {
        let registry = |endpoint: &str| {
            let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "profiles": {"p": {"models": [{"id": "w", "n_ctx": 8192}]}},
                "endpoints": {
                    "fl": {"managed": "flint", "port": 8092},
                    "tf": {"managed": "tensorfold", "port": 8091},
                    "lms": {"managed": "lmstudio"},
                    "hosted": {"url": "https://h.example/v1"}
                },
                "internal": {"utility": {"id": "qwen-4b", "n_ctx": 8192, "endpoint": endpoint}}
            }))
            .unwrap();
            reg.materialize_endpoints();
            reg
        };
        for (endpoint, backend) in [("fl", "flint"), ("tf", "tensorfold")] {
            let err = super::utility_target_in(&registry(endpoint)).expect_err(endpoint);
            let msg = format!("{err:#}");
            assert!(msg.contains("`qwen-4b`") && msg.contains("internal.utility.endpoint"), "{msg}");
            assert!(msg.contains(&format!("`{backend}` endpoint")), "{msg}");
        }
        assert!(super::utility_target_in(&registry("lms")).unwrap().unwrap().is_managed());
        assert!(!super::utility_target_in(&registry("hosted")).unwrap().unwrap().is_managed());
    }

    #[test]
    fn resolve_in_refuses_a_model_on_an_undefined_endpoint() {
        let mut reg: darkmux_types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{"p":{"models":[{"id":"gpt","endpoint":"nope"}]}},"default_profile":"p"}"#,
        )
        .unwrap();
        reg.materialize_endpoints();
        let err = super::resolve_in(&reg, &role(), None, None, false).unwrap_err();
        assert!(format!("{err:#}").contains("nope"), "{err:#}");
    }

    #[test]
    fn resolve_in_refuses_a_profile_address() {
        let reg: darkmux_types::ProfileRegistry = serde_json::from_str(
            r#"{"profiles":{"host":{"models":[{"id":"big","n_ctx":32000}]}},"default_profile":"host"}"#,
        )
        .unwrap();
        let err = super::resolve_in(&reg, &role(), Some("host@studio"), None, false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("host@studio") && msg.contains("only on this machine"), "{msg}");
        assert!(super::resolve_in(&reg, &role(), Some("host"), None, false).is_ok(), "a plain name still resolves");
    }
}

#[cfg(test)]
mod equivalence_tests {

    /// `auth` is `(header name, credential source)`: `env:<VAR>` or `keychain:<item>`, never a value.
    struct Row {
        name: &'static str,
        model: &'static str,
        chat_url: &'static str,
        wire_model: &'static str,
        managed: bool,
        cap_field: &'static str,
        auth: Option<(&'static str, &'static str)>,
        n_ctx: Option<u32>,
    }

    const LMS: &str = "http://127.0.0.1:4321";
    const KEY_ENV: &str = "DMX_2902_EQUIV_KEY";

    fn rows() -> Vec<Row> {
        vec![
            Row {
                name: "managed, bare (profiles.example.json fast/balanced/deep)",
                model: r#"{"id":"qwen3.6-35b-a3b","n_ctx":100000}"#,
                chat_url: "http://127.0.0.1:4321/v1/chat/completions",
                wire_model: "darkmux:qwen3.6-35b-a3b",
                managed: true,
                cap_field: "max_tokens",
                auth: None,
                n_ctx: Some(100000),
            },
            Row {
                name: "managed, identifier opt-out",
                model: r#"{"id":"worker-35b","n_ctx":65536,"identifier":"my-alias"}"#,
                chat_url: "http://127.0.0.1:4321/v1/chat/completions",
                wire_model: "my-alias",
                managed: true,
                cap_field: "max_tokens",
                auth: None,
                n_ctx: Some(65536),
            },
            Row {
                name: "managed, namespaced id in the registry",
                model: r#"{"id":"darkmux:worker-35b","n_ctx":65536}"#,
                chat_url: "http://127.0.0.1:4321/v1/chat/completions",
                wire_model: "darkmux:worker-35b",
                managed: true,
                cap_field: "max_tokens",
                auth: None,
                n_ctx: Some(65536),
            },
            Row {
                name: "hosted, api_version (profiles.example.json hosted-frontier)",
                model: r#"{"id":"gpt-5.1","endpoint":{"url":"https://r.cognitiveservices.azure.com/openai/deployments/d","api_version":"2025-01-01-preview"}}"#,
                chat_url: "https://r.cognitiveservices.azure.com/openai/deployments/d/chat/completions?api-version=2025-01-01-preview",
                wire_model: "gpt-5.1",
                managed: false,
                cap_field: "max_completion_tokens",
                auth: None,
                n_ctx: None,
            },
            Row {
                name: "hosted, bearer keychain, declared window (guide mod seats)",
                model: r#"{"id":"grok-4","n_ctx":128000,"endpoint":{"url":"https://api.x.ai/v1","auth":{"type":"bearer","keychain":"darkmux-grok"}}}"#,
                chat_url: "https://api.x.ai/v1/chat/completions",
                wire_model: "grok-4",
                managed: false,
                cap_field: "max_completion_tokens",
                auth: Some(("Authorization", "keychain:darkmux-grok")),
                n_ctx: Some(128000),
            },
            Row {
                name: "hosted, api-key from key_env, trailing slash",
                model: r#"{"id":"gpt-4o","endpoint":{"url":"https://x.openai.azure.com/openai/deployments/gpt-4o/","api_version":"v1","auth":{"type":"api-key","key_env":"DMX_2902_EQUIV_KEY","keychain":"unused-item"}}}"#,
                chat_url: "https://x.openai.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=v1",
                wire_model: "gpt-4o",
                managed: false,
                cap_field: "max_completion_tokens",
                auth: Some(("api-key", "env:DMX_2902_EQUIV_KEY")),
                n_ctx: None,
            },
            Row {
                name: "hosted, auth block with no type sends no header",
                model: r#"{"id":"proxy-model","endpoint":{"url":"http://localhost:8080/v1","auth":{"keychain":"x"}}}"#,
                chat_url: "http://localhost:8080/v1/chat/completions",
                wire_model: "proxy-model",
                managed: false,
                cap_field: "max_completion_tokens",
                auth: None,
                n_ctx: None,
            },
        ]
    }

    struct Observed {
        chat_url: String,
        wire_model: String,
        managed: bool,
        cap_field: &'static str,
        auth: Option<(String, String)>,
        n_ctx: Option<u32>,
    }

    fn observe(pf: &std::path::Path) -> Observed {
        let role: crate::types::Role = serde_json::from_str(
            r#"{"id":"r","description":"d","tool_palette":{"allow":[],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();
        let loaded = darkmux_profiles::profiles::load_registry(pf.to_str()).unwrap();
        let t = super::resolve_in(&loaded.registry, &role, Some("p"), None, false).unwrap().target().unwrap();
        let wire_model = t.wire_model();
        let body = if t.is_managed() {
            crate::single_shot::local_chat_body(&wire_model, "s", "u", 0.7, 10)
        } else {
            crate::single_shot::chat_body(&crate::single_shot::ChatBody {
                dialect: t.dialect,
                model: &wire_model,
                messages: crate::single_shot::chat_messages("s", "u"),
                max_tokens: 10,
                temperature: None,
                reasoning_effort: None,
            })
        };
        let cap_field = if body.get("max_tokens").is_some() { "max_tokens" } else { "max_completion_tokens" };
        assert_eq!(cap_field, t.dialect.cap_field(), "the body and the resolved dialect agree");
        let auth = t.endpoint.auth.as_ref().and_then(|a| {
            let header = a.auth_type?.header_name().to_string();
            let source = match a.credential_source() {
                darkmux_types::CredentialSource::Env(v) => format!("env:{v}"),
                darkmux_types::CredentialSource::Keychain(k) => format!("keychain:{k}"),
                other => format!("{other:?}"),
            };
            Some((header, source))
        });
        Observed {
            chat_url: t.chat_url.clone(),
            wire_model,
            managed: t.is_managed(),
            cap_field,
            auth,
            n_ctx: t.n_ctx(),
        }
    }

    #[test]
    #[serial_test::serial] // mutates DARKMUX_LMSTUDIO_URL and a key env var
    fn every_shipped_profile_shape_resolves_to_the_same_wire_facts() {
        let prev_url = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_LMSTUDIO_URL", LMS);
            std::env::set_var(KEY_ENV, "fake-test-value");
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let mut failures = Vec::new();
        for row in rows() {
            let mut model: serde_json::Value = serde_json::from_str(row.model).unwrap();
            let mut registry = serde_json::json!({"default_profile": "p"});
            if let Some(ep) = model.as_object_mut().unwrap().remove("endpoint") {
                model["endpoint"] = serde_json::json!("e");
                registry["endpoints"] = serde_json::json!({ "e": ep });
            }
            registry["profiles"] = serde_json::json!({ "p": { "models": [model] } });
            let pf = tmp.path().join("profiles.json");
            std::fs::write(&pf, registry.to_string()).unwrap();
            let got = observe(&pf);
            let want_auth = row.auth.map(|(h, s)| (h.to_string(), s.to_string()));
            if got.chat_url != row.chat_url
                || got.wire_model != row.wire_model
                || got.managed != row.managed
                || got.cap_field != row.cap_field
                || got.auth != want_auth
                || got.n_ctx != row.n_ctx
            {
                failures.push(format!(
                    "{}: url={} model={} managed={} cap={} auth={:?} n_ctx={:?}",
                    row.name, got.chat_url, got.wire_model, got.managed, got.cap_field, got.auth, got.n_ctx
                ));
            }
        }
        unsafe {
            std::env::remove_var(KEY_ENV);
            match prev_url {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
        assert!(failures.is_empty(), "resolution moved:\n{}", failures.join("\n"));
    }
}
