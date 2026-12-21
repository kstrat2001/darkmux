//! (#365) Says what the dispatch's residency preflight will do (load a model inside the measured run, or reuse a
//! larger resident), so two runs can be compared. Warns, never blocks.

use darkmux_crew::dispatch_internal::{decide_preflight, PreflightDecision};
use darkmux_profiles::engine::server::EngineServer;
use darkmux_profiles::envelope::ctx_diverges;
use darkmux_types::{EndpointKind, LoadedModel, ManagedBackend, Profile, ProfileModel};

/// Resolved as the dispatch itself resolves it. Why: #3678.
#[derive(Debug, Clone, Default)]
pub(crate) struct DispatchPlan {
    /// The model and the role that selects it. `None` when neither resolved: the profile's default stands in.
    /// Why: #3678.
    pub work: Option<(ProfileModel, String)>,
    /// `None` when the dispatch does not load it on LM Studio.
    pub utility: Option<UtilityPlan>,
}

/// The id as written in `internal.utility`. Why: #3678.
#[derive(Debug, Clone)]
pub(crate) struct UtilityPlan {
    pub id: String,
    pub n_ctx: Option<u32>,
}

/// From crew's own resolvers, with the lab's settings: `role_profiles` is never consulted, and the utility model
/// may be the work model. Why: #3678.
pub(crate) fn dispatch_plan(
    registry: &darkmux_types::ProfileRegistry,
    role: Option<&darkmux_crew::types::Role>,
    profile_name: &str,
) -> DispatchPlan {
    let work = role.and_then(|r| {
        let t = darkmux_crew::target::resolve_in(registry, r, Some(profile_name), None, true).ok()?.target()?;
        Some((t.model, r.id.clone()))
    });
    // The resolver refuses a binding on an unresolved endpoint or one darkmux starts a server for, so nothing loads.
    // Why: #3698.
    let utility = darkmux_crew::target::utility_target_in(registry)
        .ok()
        .flatten()
        .filter(|u| u.kind.is_managed())
        .map(|u| UtilityPlan { id: u.id, n_ctx: u.n_ctx });
    DispatchPlan { work, utility }
}

/// `model`'s window is the one it ends resident at. Why: #3678.
#[derive(Debug, Clone)]
pub(crate) struct Planned {
    pub model: ProfileModel,
    pub part: Part,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Part {
    Default,
    Selected(String),
    Utility,
    /// One instance serves both.
    Shared,
}

impl Part {
    fn who(&self, id: &str) -> String {
        match self {
            Part::Default => format!("declares default model `{id}`"),
            Part::Selected(role) => format!("declares model `{id}` for role `{role}`"),
            Part::Utility => format!("runs utility model `{id}` (`internal.utility`)"),
            Part::Shared => format!("runs model `{id}` as both work and utility model"),
        }
    }
}

/// When both are one instance it ends at no less than the larger window, so judging it there gives the answer
/// of both preflights. Why: #3678.
pub(crate) fn planned_models(profile: &Profile, plan: &DispatchPlan) -> Vec<Planned> {
    let work = work_model(profile, plan);
    let Some(u) = &plan.utility else { return work.into_iter().collect() };
    let window = u.n_ctx.or(work.as_ref().and_then(|w| w.model.n_ctx));
    match work {
        Some(w) if shares_instance(&w.model, &u.id) => {
            let n_ctx = w.model.n_ctx.max(window);
            vec![Planned { model: ProfileModel { n_ctx, ..w.model }, part: Part::Shared }]
        }
        work => work.into_iter().chain(window.map(|n| utility_model(&u.id, n))).collect(),
    }
}

fn work_model(profile: &Profile, plan: &DispatchPlan) -> Option<Planned> {
    let default_id = profile.default_model_id();
    let Some((model, role)) = &plan.work else {
        let model = profile.models.iter().find(|m| Some(m.id.as_str()) == default_id)?;
        return Some(Planned { model: model.clone(), part: Part::Default });
    };
    let part = if Some(model.id.as_str()) == default_id { Part::Default } else { Part::Selected(role.clone()) };
    Some(Planned { model: model.clone(), part })
}

/// No identifier opt-out, as crew loads it.
fn utility_model(id: &str, n_ctx: u32) -> Planned {
    let model = ProfileModel { id: id.to_string(), n_ctx: Some(n_ctx), ..Default::default() };
    Planned { model, part: Part::Utility }
}

/// The compactor is always addressed as `darkmux:<key>`, so an opt-out identifier is another instance. Why: #3678.
fn shares_instance(work: &ProfileModel, utility_id: &str) -> bool {
    let bare = darkmux_gestalt::bare_model_key;
    let identifier = |key, explicit| darkmux_gestalt::namespaced_identifier(bare(key), explicit);
    on_lm_studio(work)
        && darkmux_crew::select::names_utility_model(&work.id, utility_id)
        && identifier(&work.id, work.identifier.as_deref()) == identifier(utility_id, None)
}

/// False for an engine darkmux starts servers for.
pub(crate) fn on_lm_studio(pm: &ProfileModel) -> bool {
    pm.is_managed() && !pm.endpoint_kind().is_ok_and(|k| k.starts_servers())
}

/// Empty also when `loaded` is empty: that may mean the query failed. Pure; the caller queries and prints.
pub(crate) fn envelope_warnings(
    planned: &[Planned],
    profile_name: &str,
    loaded: &[LoadedModel],
    servers: &[EngineServer],
    recs_own: Option<&str>,
) -> Vec<String> {
    planned
        .iter()
        // Only a model darkmux manages has a loaded envelope to check. Why: #1282, #2902.
        .filter(|p| p.model.is_managed())
        .filter_map(|p| {
            // Resident as darkmux's server there, never as an LM Studio load. Why: #3450.
            if !on_lm_studio(&p.model) {
                return server_note(&p.model, &p.part.who(&p.model.id), servers, recs_own);
            }
            lms_note(&p.model, &p.part, loaded)
        })
        .map(|n| format!("requested profile `{profile_name}` {n}"))
        .collect()
}

fn lms_note(pm: &ProfileModel, part: &Part, loaded: &[LoadedModel]) -> Option<String> {
    // Empty may mean the query failed, so stay quiet rather than warn against a set we don't trust.
    if loaded.is_empty() {
        return None;
    }
    // The preflight's own function owns the rule; this check only reports it. Why: #2985.
    let declared = pm.n_ctx.map(u64::from);
    let who = part.who(&pm.id);
    match decide_preflight(&pm.id, pm.identifier.as_deref(), pm.n_ctx.unwrap_or(0), loaded) {
        // The utility model loads inside the timed section too. Why: #3678.
        PreflightDecision::LoadFresh { foreign_identifier: None } => Some(format!(
            "{who} (ctx {}) but it is not among the currently loaded models: the dispatch loads a \
             new instance, so this run's wall-clock includes a model load and is not comparable \
             to a warm run.",
            declared.map_or_else(|| "unset".to_string(), |v| v.to_string()),
        )),
        PreflightDecision::Reuse { resident_ctx, .. } => declared.filter(|d| ctx_diverges(*d, resident_ctx)).map(|d| {
            format!(
                "{who} at {d} ctx; the dispatch reuses the resident instance at {resident_ctx} \
                 (larger than the declared {d}), so the run measures the larger window and pays \
                 no model load.",
            )
        }),
        // A resident that reports no context (0) is insufficient, so it reloads. Why: #2985.
        PreflightDecision::Reload { stale_ctx, .. } => declared.map(|d| {
            format!(
                "{who} at {d} ctx but the resident instance is at {stale_ctx}: the dispatch \
                 unloads it and loads a new instance at the declared window, so this run's \
                 wall-clock includes a model load.",
            )
        }),
        PreflightDecision::LoadFresh { foreign_identifier: Some(foreign_identifier) } => Some(format!(
            "model `{}` is resident only as `{foreign_identifier}`, which darkmux never reuses: \
             the dispatch loads a new instance beside it, so this run's wall-clock includes \
             a model load.",
            pm.id,
        )),
    }
}

/// `None` when darkmux's server already runs the model at its window. With rec's own server up, a lab run is
/// refused, and that is the note. Why: #3450, #3574.
fn server_note(pm: &ProfileModel, who: &str, servers: &[EngineServer], recs_own: Option<&str>) -> Option<String> {
    let endpoint = pm.endpoint.as_ref().and_then(|e| e.named_id()).unwrap_or_default();
    if let Some(address) = recs_own_up(pm, servers, recs_own) {
        return Some(format!(
            "{who} on Flint endpoint `{endpoint}`, where rec's own server is up (at \
             {address}): {}, and darkmux starts no server beside rec's, so the dispatch is refused \
             (`engine_in_use`). Run `rec stop` first.",
            darkmux_profiles::engine::flint::LAB_NEVER_REUSES,
        ));
    }
    let declared = pm.n_ctx.map_or_else(|| "unset".to_string(), |v| v.to_string());
    match servers.iter().find(|s| s.endpoint == endpoint && s.model == pm.id) {
        Some(s) if pm.n_ctx == Some(s.n_ctx) => None,
        Some(s) => Some(format!(
            "{who} at {declared} ctx; darkmux's server on endpoint `{endpoint}` runs it at \
             ctx {}: the dispatch restarts it at the declared window, so this run's wall-clock includes a model \
             start and is not comparable to a warm run.",
            s.n_ctx,
        )),
        None => Some(format!(
            "{who} (ctx {declared}) on endpoint `{endpoint}`, where no server of darkmux's \
             runs it: the dispatch starts its server, so this run's wall-clock includes a model start and is not \
             comparable to a warm run.",
        )),
    }
}

/// `None` when `rec status` names darkmux's own server's port. Why: #3574.
fn recs_own_up<'a>(pm: &ProfileModel, servers: &[EngineServer], recs_own: Option<&'a str>) -> Option<&'a str> {
    let flint = pm.endpoint_kind().is_ok_and(|k| k == EndpointKind::Managed(ManagedBackend::Flint));
    let address = recs_own.filter(|_| flint)?;
    let port = darkmux_profiles::engine::flint::endpoint_port(address);
    (!servers.iter().any(|s| Some(s.port) == port)).then_some(address)
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_types::ProfileModel;

    fn planned_envelope_warnings(
        profile: &Profile,
        profile_name: &str,
        plan: &DispatchPlan,
        loaded: &[LoadedModel],
        servers: &[EngineServer],
        recs_own: Option<&str>,
    ) -> Vec<String> {
        super::envelope_warnings(&planned_models(profile, plan), profile_name, loaded, servers, recs_own)
    }

    /// No role resolved and no utility binding: the default model alone.
    fn envelope_warnings(
        profile: &Profile,
        profile_name: &str,
        loaded: &[LoadedModel],
        servers: &[EngineServer],
        recs_own: Option<&str>,
    ) -> Vec<String> {
        planned_envelope_warnings(profile, profile_name, &DispatchPlan::default(), loaded, servers, recs_own)
    }

    fn pm(id: &str, n_ctx: u32) -> ProfileModel {
        ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: id.to_string(),
            n_ctx: Some(n_ctx),
            capabilities: Default::default(),
            identifier: None,
        }
    }

    fn lm(identifier: &str, model: &str, context: u64) -> LoadedModel {
        LoadedModel {
            identifier: identifier.to_string(),
            model: model.to_string(),
            status: "idle".to_string(),
            size: "1.00 GB".to_string(),
            context,
            queued: None,
        }
    }

    fn profile(models: Vec<ProfileModel>) -> Profile {
        Profile {
            extras: Default::default(),
            description: None,
            default_model: None,
            models,
            runtime: None,
            use_when: None,
        }
    }


    #[test]
    fn no_warning_when_envelope_aligns() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262000)];
        assert!(envelope_warnings(&p, "deep", &loaded, &[], None).is_empty());
    }

    #[test]
    fn warns_on_context_envelope_mismatch() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 101000)];
        let w = envelope_warnings(&p, "deep", &loaded, &[], None);
        assert_eq!(w.len(), 1, "expected one mismatch warning, got: {w:?}");
        assert!(w[0].contains("262000") && w[0].contains("101000"));
        assert!(w[0].contains("deep"));
    }

    /// Why: #2985.
    #[test]
    fn larger_resident_is_reported_as_reuse_not_a_load() {
        let p = profile(vec![pm("qwen-35b", 32768)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262144)];
        let w = envelope_warnings(&p, "small", &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("reuses the resident instance at 262144"), "{}", w[0]);
        assert!(w[0].contains("larger than the declared 32768"), "{}", w[0]);
        assert!(!w[0].contains("includes a model load"), "{}", w[0]);
    }

    #[test]
    fn undersized_resident_is_reported_as_a_load() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 101000)];
        let w = envelope_warnings(&p, "deep", &loaded, &[], None);
        assert!(w[0].contains("loads a new instance"), "{}", w[0]);
    }

    /// Why: #1274.
    #[test]
    fn foreign_resident_is_never_reused() {
        let p = profile(vec![pm("qwen-35b", 32768)]);
        let loaded = vec![lm("qwen-35b", "qwen-35b", 262144)];
        let w = envelope_warnings(&p, "small", &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("loads a new instance"), "{}", w[0]);
    }

    #[test]
    fn warns_when_primary_not_loaded() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:other-model", "other-model", 32000)];
        let w = envelope_warnings(&p, "deep", &loaded, &[], None);
        assert_eq!(w.len(), 1, "expected not-loaded warning, got: {w:?}");
        assert!(w[0].contains("not among the currently loaded"));
    }

    /// `work` is selected for role `coder`; `utility` is the binding at its declared window.
    fn plan(work: &ProfileModel, utility: Option<(&str, Option<u32>)>) -> DispatchPlan {
        DispatchPlan {
            work: Some((work.clone(), "coder".to_string())),
            utility: utility.map(|(id, n_ctx)| UtilityPlan { id: id.to_string(), n_ctx }),
        }
    }

    /// Why: #3678.
    #[test]
    fn dogfood_utility_resident_at_its_bindings_window_is_quiet() {
        let p = profile(vec![pm("qwen-35b", 262000), pm("qwen-4b", 120000)]);
        let loaded = [lm("darkmux:qwen-35b", "qwen-35b", 262000), lm("darkmux:qwen-4b", "qwen-4b", 68000)];
        let w = planned_envelope_warnings(&p, "deep", &plan(&p.models[0], Some(("qwen-4b", Some(68000)))), &loaded, &[], None);
        assert!(w.is_empty(), "{w:?}");
        let tighter = plan(&p.models[0], Some(("qwen-4b", Some(120000))));
        let w = planned_envelope_warnings(&p, "deep", &tighter, &loaded, &[], None);
        assert_eq!(w.len(), 1, "a binding above the resident's window still reloads it: {w:?}");
        assert!(w[0].contains("utility model `qwen-4b`"), "{}", w[0]);
        assert!(w[0].contains("at 120000 ctx but the resident instance is at 68000"), "{}", w[0]);
    }

    /// Why: #3678.
    #[test]
    fn a_utility_model_that_is_the_work_model_is_judged_at_the_larger_window() {
        let p = profile(vec![pm("qwen-4b", 120000)]);
        let small = [lm("darkmux:qwen-4b", "qwen-4b", 68000)];
        let w = planned_envelope_warnings(&p, "util", &plan(&p.models[0], Some(("qwen-4b", Some(68000)))), &small, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("as both work and utility model"), "{}", w[0]);
        assert!(w[0].contains("at 120000 ctx but the resident instance is at 68000"), "{}", w[0]);
        let large = [lm("darkmux:qwen-4b", "qwen-4b", 120000)];
        let w = planned_envelope_warnings(&p, "util", &plan(&p.models[0], Some(("qwen-4b", Some(68000)))), &large, &[], None);
        assert!(w.is_empty(), "{w:?}");
    }

    /// Why: #3678.
    #[test]
    fn a_namespaced_utility_binding_names_its_bare_model() {
        let p = profile(vec![pm("qwen-35b", 262000), pm("qwen-4b", 120000)]);
        let loaded = [lm("darkmux:qwen-35b", "qwen-35b", 262000), lm("darkmux:qwen-4b", "qwen-4b", 68000)];
        let bound = plan(&p.models[0], Some(("darkmux:qwen-4b", Some(68000))));
        let w = planned_envelope_warnings(&p, "deep", &bound, &loaded, &[], None);
        assert!(w.is_empty(), "the binding's window, not the profile's listing: {w:?}");
        // The same spelling naming the work model: one instance, larger window.
        let p = profile(vec![pm("qwen-4b", 68000)]);
        let loaded = [lm("darkmux:qwen-4b", "qwen-4b", 68000)];
        let shared = plan(&p.models[0], Some(("darkmux:qwen-4b", Some(120000))));
        let w = planned_envelope_warnings(&p, "util", &shared, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("as both work and utility model"), "{}", w[0]);
        assert!(w[0].contains("at 120000 ctx but the resident instance is at 68000"), "{}", w[0]);
    }

    /// Why: #3678.
    #[test]
    fn an_identifier_opt_out_work_model_is_not_the_utility_instance() {
        let mut work = pm("qwen-4b", 120000);
        work.identifier = Some("my-qwen".into());
        let p = profile(vec![work]);
        let mut loaded = vec![lm("my-qwen", "qwen-4b", 120000), lm("darkmux:qwen-4b", "qwen-4b", 32000)];
        let bound = plan(&p.models[0], Some(("qwen-4b", Some(68000))));
        let w = planned_envelope_warnings(&p, "util", &bound, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("utility model `qwen-4b`") && w[0].contains("resident instance is at 32000"), "{}", w[0]);
        loaded[1].context = 68000;
        assert!(planned_envelope_warnings(&p, "util", &bound, &loaded, &[], None).is_empty());
    }

    /// Why: #3678.
    #[test]
    fn a_utility_binding_on_an_unmanaged_endpoint_is_not_planned() {
        let registry = |endpoint: serde_json::Value| -> darkmux_types::ProfileRegistry {
            let mut r: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
                "default_profile": "p",
                "profiles": {"p": {"models": [{"id": "qwen-35b", "n_ctx": 262000}]}},
                "endpoints": {"hosted": {"url": "https://example.com/v1"}},
                "internal": {"utility": {"id": "qwen-4b", "n_ctx": 68000, "endpoint": endpoint}}
            }))
            .unwrap();
            r.materialize_endpoints();
            r
        };
        let hosted = dispatch_plan(&registry(serde_json::json!("hosted")), None, "p");
        assert!(hosted.utility.is_none(), "{hosted:?}");
        let local = dispatch_plan(&registry(serde_json::Value::Null), None, "p");
        assert_eq!(local.utility.map(|u| (u.id, u.n_ctx)), Some(("qwen-4b".to_string(), Some(68000))));
    }

    /// Why: #3698.
    #[test]
    fn a_utility_binding_on_a_server_endpoint_is_not_planned() {
        let mut r: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "default_profile": "p",
            "profiles": {"p": {"models": [{"id": "qwen-35b", "n_ctx": 262000}]}},
            "endpoints": {"fl": {"managed": "flint", "port": 8092}},
            "internal": {"utility": {"id": "qwen-4b", "n_ctx": 68000, "endpoint": "fl"}}
        }))
        .unwrap();
        r.materialize_endpoints();
        let plan = dispatch_plan(&r, None, "p");
        assert!(plan.utility.is_none(), "{plan:?}");
    }

    /// Why: #3678.
    #[test]
    fn a_windowless_binding_takes_the_selected_models_window() {
        let p = profile(vec![pm("qwen-35b", 262000), pm("coder-30b", 120000), pm("qwen-4b", 68000)]);
        let mut loaded = vec![
            lm("darkmux:qwen-35b", "qwen-35b", 262000),
            lm("darkmux:coder-30b", "coder-30b", 120000),
            lm("darkmux:qwen-4b", "qwen-4b", 120000),
        ];
        let windowless = plan(&p.models[1], Some(("qwen-4b", None)));
        let w = planned_envelope_warnings(&p, "deep", &windowless, &loaded, &[], None);
        assert!(w.is_empty(), "{w:?}");
        loaded[2].context = 68000;
        let w = planned_envelope_warnings(&p, "deep", &windowless, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("`qwen-4b`") && w[0].contains("at 120000 ctx but the resident instance is at 68000"), "{}", w[0]);
    }

    /// Why: #3678.
    #[test]
    fn an_unlisted_utility_model_is_judged_too() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let mut loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262000), lm("darkmux:qwen-4b", "qwen-4b", 32000)];
        let bound = plan(&p.models[0], Some(("qwen-4b", Some(68000))));
        let w = planned_envelope_warnings(&p, "deep", &bound, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("utility model `qwen-4b`") && w[0].contains("loads a new instance"), "{}", w[0]);
        loaded.pop();
        let w = planned_envelope_warnings(&p, "deep", &bound, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("utility model `qwen-4b`") && w[0].contains("not among the currently loaded"), "{}", w[0]);
    }

    /// Why: #3678.
    #[test]
    #[serial_test::serial]
    fn a_capability_selected_model_is_the_one_judged() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let all = |v: f32| serde_json::json!({"code": v, "agentic_tool_use": v, "reasoning": v, "instruction_following": v});
        let mut registry: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "default_profile": "p",
            "profiles": {"p": {"models": [
                {"id": "qwen-35b", "n_ctx": 262000, "capabilities": all(0.1)},
                {"id": "coder-30b", "n_ctx": 120000, "capabilities": all(1.0)}
            ]}}
        }))
        .unwrap();
        registry.materialize_endpoints();
        let role = darkmux_crew::dispatch::lab_role(&darkmux_crew::dispatch::LabInputs::Builtin, "coder").unwrap();
        let plan = dispatch_plan(&registry, Some(&role), "p");
        assert_eq!(plan.work.as_ref().map(|(m, _)| m.id.as_str()), Some("coder-30b"), "{plan:?}");
        let p = &registry.profiles["p"];
        let loaded = [lm("darkmux:qwen-35b", "qwen-35b", 101000)];
        let w = planned_envelope_warnings(p, "p", &plan, &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("`coder-30b` for role `coder`") && w[0].contains("not among the currently loaded"), "{}", w[0]);
    }

    /// Why: #3678.
    #[test]
    fn notes_join_their_clauses_with_a_plain_colon() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        for loaded in [vec![lm("darkmux:qwen-35b", "qwen-35b", 101000)], vec![lm("qwen-35b", "qwen-35b", 262000)]] {
            let w = envelope_warnings(&p, "deep", &loaded, &[], None);
            assert_eq!(w.len(), 1, "{w:?}");
            assert!(!w[0].contains(" : "), "{}", w[0]);
        }
    }

    #[test]
    fn missing_non_default_model_does_not_warn() {
        // Not selected by the dispatch, so not in the plan. Why: #3678.
        let p = profile(vec![pm("qwen-35b", 262000), pm("qwen-4b", 68000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262000)];
        assert!(envelope_warnings(&p, "deep", &loaded, &[], None).is_empty());
    }

    #[test]
    fn tolerates_rounding_within_5_percent() {
        // 262000 declared, 262144 loaded: power-of-two rounding is benign.
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262144)];
        assert!(envelope_warnings(&p, "deep", &loaded, &[], None).is_empty());
    }

    /// Why: #2985.
    #[test]
    fn unreported_loaded_context_is_reported_as_a_reload() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 0)];
        let w = envelope_warnings(&p, "deep", &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("loads a new instance"), "{}", w[0]);
    }

    /// Why: #2985.
    #[test]
    fn identifier_opt_out_with_default_namespaced_resident_is_a_load() {
        let mut m = pm("qwen-35b", 32768);
        m.identifier = Some("my-qwen".into());
        let p = profile(vec![m]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262144)];
        let w = envelope_warnings(&p, "small", &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("loads a new instance"), "{}", w[0]);
    }

    /// Why: #2985, #2240.
    #[test]
    fn differently_named_darkmux_instance_is_a_load() {
        let p = profile(vec![pm("qwen-35b", 32768)]);
        let loaded = vec![lm("darkmux:qwen-35b-alt", "qwen-35b", 262144)];
        let w = envelope_warnings(&p, "small", &loaded, &[], None);
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(w[0].contains("loads a new instance"), "{}", w[0]);
    }

    /// Why: #2985.
    #[test]
    fn namespaced_profile_id_finds_its_resident() {
        let p = profile(vec![pm("darkmux:qwen-35b", 262000)]);
        let loaded = vec![lm("darkmux:qwen-35b", "qwen-35b", 262000)];
        assert!(envelope_warnings(&p, "deep", &loaded, &[], None).is_empty());
    }

    #[test]
    fn empty_loaded_set_yields_no_warnings() {
        let p = profile(vec![pm("qwen-35b", 262000)]);
        assert!(envelope_warnings(&p, "deep", &[], &[], None).is_empty());
    }

    /// Why: #1282.
    #[test]
    fn remote_endpoint_model_is_skipped() {
        let mut remote = pm("gpt-4o", 0);
        remote.n_ctx = None;
        remote.endpoint = Some(darkmux_types::ModelEndpoint {
            url: Some("https://example.azure.com/openai".into()),
            ..Default::default()
        });
        let p = profile(vec![remote]);
        let loaded = vec![lm("darkmux:other-model", "other-model", 32000)];
        assert!(envelope_warnings(&p, "azure", &loaded, &[], None).is_empty());
    }

    fn on_tensorfold(endpoint: &str, id: &str, n_ctx: u32) -> ProfileModel {
        ProfileModel {
            endpoint: Some(darkmux_types::ModelEndpoint {
                managed: Some(darkmux_types::ManagedBackend::Tensorfold.into()),
                port: Some(8091),
                source: darkmux_types::EndpointSource::Named(endpoint.to_string()),
                ..Default::default()
            }),
            ..pm(id, n_ctx)
        }
    }

    fn served(endpoint: &str, model: &str, n_ctx: u32) -> EngineServer {
        EngineServer {
            endpoint: endpoint.into(),
            engine: "tensorfold".into(),
            model: model.into(),
            served_name: format!("darkmux:{model}"),
            n_ctx,
            port: 8091,
            pid: 4242,
            started_at_ms: 0,
            answering: true,
        }
    }

    /// Why: #3450.
    #[test]
    fn a_tensorfold_default_model_is_checked_against_its_server() {
        let p = profile(vec![on_tensorfold("tf", "TensorFold/q38", 262_144)]);
        let warm = envelope_warnings(&p, "tf", &[], &[served("tf", "TensorFold/q38", 262_144)], None);
        assert!(warm.is_empty(), "{warm:?}");
        let cold = envelope_warnings(&p, "tf", &[], &[], None);
        assert_eq!(cold.len(), 1, "{cold:?}");
        assert!(cold[0].contains("starts its server") && cold[0].contains("endpoint `tf`"), "{}", cold[0]);
        let resized = envelope_warnings(&p, "tf", &[], &[served("tf", "TensorFold/q38", 8192)], None);
        assert!(resized[0].contains("at ctx 8192") && resized[0].contains("restarts it"), "{resized:?}");
        // An LM Studio load of the same id is not this model's residency.
        let lms = vec![lm("darkmux:TensorFold/q38", "TensorFold/q38", 262_144)];
        assert_eq!(envelope_warnings(&p, "tf", &lms, &[], None).len(), 1);
    }

    fn on_flint(id: &str, n_ctx: u32) -> ProfileModel {
        let mut reg: darkmux_types::ProfileRegistry = serde_json::from_value(serde_json::json!({
            "profiles": {"p": {"models": [{"id": id, "n_ctx": n_ctx, "endpoint": "fl"}]}},
            "endpoints": {"fl": {"managed": "flint", "port": 8092}}
        }))
        .unwrap();
        reg.materialize_endpoints();
        reg.profiles["p"].models[0].clone()
    }

    /// Why: #3574.
    #[test]
    fn a_flint_default_model_with_recs_own_server_up_is_refused_not_started() {
        let p = profile(vec![on_flint("flint-int4", 8192)]);
        let up = envelope_warnings(&p, "fl", &[], &[], Some("http://127.0.0.1:11500/v1"));
        assert_eq!(up.len(), 1, "{up:?}");
        assert!(up[0].contains("rec's own server is up") && up[0].contains("rec stop"), "{}", up[0]);
        assert!(up[0].contains("refused") && !up[0].contains("starts its server"), "{}", up[0]);
        let mut ours = served("fl", "flint-int4", 8192);
        ours.port = 11500;
        let darkmuxs = envelope_warnings(&p, "fl", &[], &[ours], Some("http://127.0.0.1:11500/v1"));
        assert!(darkmuxs.is_empty(), "{darkmuxs:?}");
        // rec's server has no bearing on a Tensorfold model.
        let tf = profile(vec![on_tensorfold("tf", "TensorFold/q38", 262_144)]);
        let cold = envelope_warnings(&tf, "tf", &[], &[], Some("http://127.0.0.1:11500/v1"));
        assert!(cold[0].contains("starts its server"), "{cold:?}");
    }
}
