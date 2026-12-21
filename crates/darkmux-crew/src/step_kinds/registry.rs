//! `StepKindRegistry`: an owned step-kind lookup the caller passes by reference, not a process-global `OnceLock` (#1230).

use super::builtins::{
    DispatchInternalStepKind, DispatchMapStepKind, DispatchSingleShotStepKind,
    ProceduralNoopStepKind, ProceduralShellStepKind,
};
use super::types::StepKind;
use anyhow::{anyhow, Result};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub struct StepKindRegistry {
    kinds: Mutex<HashMap<String, Arc<dyn StepKind>>>,
}

impl StepKindRegistry {
    /// An empty registry, for tests that want a tightly scoped set.
    pub fn new() -> Self {
        Self {
            kinds: Mutex::new(HashMap::new()),
        }
    }

    /// The registry `run_step_graph` uses in production: the built-in kinds from `step_kinds::builtins`.
    pub fn with_builtins() -> Self {
        let registry = Self::new();
        registry
            .register(Arc::new(DispatchInternalStepKind))
            .expect("built-in step kind ids are unique by construction");
        registry
            .register(Arc::new(DispatchSingleShotStepKind))
            .expect("built-in step kind ids are unique by construction");
        registry
            .register(Arc::new(ProceduralShellStepKind))
            .expect("built-in step kind ids are unique by construction");
        registry
            .register(Arc::new(ProceduralNoopStepKind))
            .expect("built-in step kind ids are unique by construction");
        // (#1442) The generic map block: one single-shot per item of a runtime collection.
        registry
            .register(Arc::new(DispatchMapStepKind))
            .expect("built-in step kind ids are unique by construction");
        registry
    }

    /// Register a step kind; a duplicate id is a calling-order bug and errors.
    pub fn register(&self, kind: Arc<dyn StepKind>) -> Result<()> {
        let mut map = self.kinds.lock().expect("step-kind registry poisoned");
        let id = kind.id().to_string();
        if map.contains_key(&id) {
            return Err(anyhow!("step kind already registered: {id}"));
        }
        map.insert(id, kind);
        Ok(())
    }

    /// Every registered id, sorted (#1284). Kinds a mission builder registers into its own per-call registry are not
    /// here, which is why the doctor check warns rather than fails on an unknown Tier 3 id.
    pub fn ids(&self) -> Vec<String> {
        let map = self.kinds.lock().expect("step-kind registry poisoned");
        let mut keys: Vec<String> = map.keys().cloned().collect();
        keys.sort();
        keys
    }

    /// Every registered kind's id and data ports, for `MissionConfig::validate_with` (#2312); artifact ports are run-scoped, so left out.
    pub fn catalog(&self) -> crate::mission_config::KindCatalog {
        let map = self.kinds.lock().expect("step-kind registry poisoned");
        let data = |ports: &[super::Port]| -> Vec<String> {
            ports.iter().filter(|p| matches!(p.kind, super::PortKind::Data)).map(|p| p.name.to_string()).collect()
        };
        let mut catalog = crate::mission_config::KindCatalog::default();
        for (id, kind) in map.iter() {
            catalog.insert(id, crate::mission_config::KindPorts {
                    requires: data(kind.requires()),
                    provides: data(kind.provides()),
                    config_supplies: kind.config_supplies().iter().map(|(l, k)| (l.to_string(), k.to_string())).collect(),
                });
        }
        catalog
    }

    /// Look up a kind by id as an owned `Arc`, so a `run_bounded` worker gets it without holding the registry lock.
    pub fn get(&self, id: &str) -> Result<Arc<dyn StepKind>> {
        let map = self.kinds.lock().expect("step-kind registry poisoned");
        map.get(id).cloned().ok_or_else(|| {
            anyhow!(
                "unknown step kind: \"{id}\". Registered: {}",
                list_inner(&map)
            )
        })
    }
}

impl Default for StepKindRegistry {
    fn default() -> Self {
        Self::new()
    }
}

fn list_inner(map: &HashMap<String, Arc<dyn StepKind>>) -> String {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    if keys.is_empty() {
        "(none)".to_string()
    } else {
        keys.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step_kinds::StepOutcome;
    use crate::types::{Step, Task};
    use darkmux_types::session_id::SessionScope;
    use std::collections::BTreeMap;

    use super::super::types::{SeatClaim, StepRunCtx};

    struct StubKind(&'static str);
    impl StepKind for StubKind {
        /// (#2394) [`SeatClaim::NoModel`]: a test stub that dispatches nothing.
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &std::collections::BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
            self.0
        }

        fn run(&self, _step: &Step, _task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
            Ok(StepOutcome {
                output: "stub".to_string(),
                flow_records: Vec::new(),
                degraded: None,
            })
        }
    }

    /// (#1979) The session scope each registered kind must declare, pinned by value; `None` means the kind has no row.
    fn expected_scope(kind_id: &str) -> Option<SessionScope> {
        Some(match kind_id {
            // Step-scoped: a solo dispatch owns its own session.
            "dispatch.internal" => SessionScope::Step,
            // Task-scoped: sibling seats fanned out within one task share a
            // join key so a seat's tokens tie to its endpoint.
            "dispatch.single_shot" | "dispatch.map" => SessionScope::Task,
            // Declared no-dispatch.
            "procedural.shell" | "procedural.noop" => SessionScope::None,
            _ => return None,
        })
    }

    /// A kind's scheduling class, matched exhaustively so a new `SeatClaim` variant is a compile error here.
    #[derive(Debug, PartialEq, Eq)]
    enum SeatClass {
        Local,
        Unmanaged,
        NoModel,
        Unresolved,
    }

    impl SeatClass {
        fn of(claim: &SeatClaim) -> Self {
            match claim {
                SeatClaim::LocalModel(_) => SeatClass::Local,
                SeatClaim::UnmanagedEndpoint(_) => SeatClass::Unmanaged,
                SeatClaim::NoModel => SeatClass::NoModel,
                SeatClaim::LocalModelUnresolved { .. } => SeatClass::Unresolved,
            }
        }
    }

    /// The seat class each crew-crate kind must claim; model-free kinds must be `NoModel`, or they queue behind a serial
    /// endpoint's one-at-a-time limit (#2394).
    fn expected_seat(kind_id: &str) -> Option<(SeatClass, serde_json::Value)> {
        use serde_json::json;
        let endpoint = json!({ "url": "https://h.example/v1" });
        Some(match kind_id {
            "procedural.shell" | "procedural.noop" | "mods.gate" | "records.gather" | "deliver.github_review" => {
                (SeatClass::NoModel, json!({}))
            }
            "dispatch.single_shot" => (SeatClass::Unmanaged, json!({ "model": "m", "user": "hi", "endpoint": endpoint })),
            "dispatch.map" => (
                SeatClass::Unmanaged,
                json!({ "model": "m", "user_template": "check {item}", "collection": ["a"], "endpoint": endpoint }),
            ),
            // No role on the task or in config: nothing to resolve.
            "dispatch.internal" => (SeatClass::Unresolved, json!({})),
            _ => return None,
        })
    }

    #[test]
    fn every_crew_step_kind_claims_the_seat_class_pinned_for_it() {
        let registry = StepKindRegistry::with_builtins();
        for extra in [
            Arc::new(super::super::mods_gate::ModsGateStepKind) as Arc<dyn StepKind>,
            Arc::new(super::super::records_gather::RecordsGatherStepKind),
            Arc::new(super::super::deliver_github_review::DeliverGithubReviewStepKind),
        ] {
            registry.register(extra).expect("distinct ids");
        }
        assert_eq!(registry.ids().len(), 8, "five builtins plus the three dispatch-free crew kinds: {:?}", registry.ids());
        for id in registry.ids() {
            let (expected, config) = expected_seat(&id).unwrap_or_else(|| {
                panic!("step kind `{id}` is registered but has no row in `expected_seat`; state whether it claims a model")
            });
            let kind = registry.get(&id).unwrap();
            let step = Step {
                id: "s1".to_string(),
                task_id: "t1".to_string(),
                gate: None,
                kind: id.clone(),
                status: crate::types::NodeStatus::Planned,
                config,
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            };
            let task = Task {
                repo_root: None,
                branch: None,
                run_on: crate::types::default_run_on(),
                id: "t1".to_string(),
                phase_id: "p1".to_string(),
                description: "t".to_string(),
                display_name: None,
                step_ids: vec!["s1".to_string()],
                depends_on: Vec::new(),
                reads: Vec::new(),
                role_id: None,
                profile_name: None,
                workdir: None,
                image: None,
            };
            let claim = kind.seat(&step, &task, &BTreeMap::new(), &StepRunCtx::for_test());
            assert_eq!(SeatClass::of(&claim), expected, "`{id}` claims a different seat class than the one pinned");
        }
    }

    #[test]
    fn every_registered_kind_declares_the_session_scope_it_emits_under() {
        // Asserts the value, since `session_scope` has a trait default; iterating the registry makes a new kind fail until
        // it has a row.
        let registry = StepKindRegistry::with_builtins();
        for id in registry.ids() {
            let kind = registry.get(&id).expect("registry.ids() only yields registered kinds");
            let expected = expected_scope(&id).unwrap_or_else(|| {
                panic!(
                    "step kind `{id}` is registered but has no row in `expected_scope`. Add one \
                     naming the session this kind ACTUALLY emits under (check its `run` in \
                     step_kinds::builtins), or `SessionScope::None` if it never dispatches.",
                )
            });
            assert_eq!(kind.session_scope(), expected, "{id} declares a different scope than the one pinned");
        }
    }

    /// (#2577) The `cwd_policy()` every registered Tier 1 kind must report, pinned by value: the trait has a default.
    fn expected_cwd_policy(kind_id: &str) -> Option<super::super::types::CwdPolicy> {
        use super::super::types::CwdPolicy;
        Some(match kind_id {
            // The one kind allowed the ambient working directory: see `CwdPolicy::AmbientWithRefusal`.
            "procedural.shell" => CwdPolicy::AmbientWithRefusal,
            // The rest dispatch to a model or, for `procedural.noop`, spawn no subprocess.
            "dispatch.internal" | "dispatch.single_shot" | "dispatch.map" | "procedural.noop" => {
                CwdPolicy::NoAmbientDependency
            }
            _ => return None,
        })
    }

    #[test]
    fn with_builtins_has_exactly_one_kind_with_ambient_cwd_fallback() {
        // Iterating the registry makes a new Tier 1 kind fail here until it has a row. Tier 2/3 kinds in other crates carry
        // their own explicit `cwd_policy()` override, each with its audit (#2577).
        let registry = StepKindRegistry::with_builtins();
        for id in registry.ids() {
            let kind = registry.get(&id).expect("registry.ids() only yields registered kinds");
            let expected = expected_cwd_policy(&id).unwrap_or_else(|| {
                panic!(
                    "step kind `{id}` is registered but has no row in `expected_cwd_policy`. \
                     Add one naming whether this kind can ever spawn a subprocess in the \
                     process's own ambient working directory — check its `run`/`run_streaming` \
                     for a `Command`/subprocess spawn with no explicitly-resolved directory. \
                     Do not guess from the trait default (`NoAmbientDependency`) without \
                     checking: the default exists so kinds that never touch a filesystem don't \
                     have to say so, not to let a genuine subprocess spawn go unexamined.",
                )
            });
            let actual = kind.cwd_policy();
            assert_eq!(
                actual, expected,
                "{id} reports cwd_policy() == {actual:?}, but `expected_cwd_policy` pins \
                 {expected:?}. If you just gave a SECOND kind `AmbientWithRefusal`, give it \
                 `procedural.shell`'s own resolve+refuse chain (`builtins::resolve_shell_cwd`) \
                 rather than a fresh copy, and add it to this table deliberately -- don't let \
                 the mismatch alone be what tells you.",
            );
        }
        let ambient: Vec<String> = registry
            .ids()
            .into_iter()
            .filter(|id| registry.get(id).unwrap().cwd_policy() == super::super::types::CwdPolicy::AmbientWithRefusal)
            .collect();
        assert_eq!(
            ambient,
            vec!["procedural.shell".to_string()],
            "exactly one built-in kind may depend on the process's own ambient working \
             directory; found: {ambient:?}",
        );
    }

    #[test]
    fn register_and_lookup_basic() {
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(StubKind("test.stub"))).unwrap();
        let kind = registry.get("test.stub").unwrap();
        assert_eq!(kind.id(), "test.stub");
    }

    #[test]
    fn double_register_errors() {
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(StubKind("dup"))).unwrap();
        let err = registry.register(Arc::new(StubKind("dup"))).unwrap_err();
        assert!(err.to_string().contains("already registered"));
    }

    #[test]
    fn unknown_kind_errors_with_list() {
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(StubKind("known"))).unwrap();
        // `Arc<dyn StepKind>` is not `Debug`, so `unwrap_err()` does not apply; match it out.
        let err = match registry.get("ghost") {
            Ok(_) => panic!("expected an error for an unregistered id"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("unknown step kind"));
        assert!(msg.contains("known"));
    }

    #[test]
    fn with_builtins_registers_every_tier1_kind() {
        let registry = StepKindRegistry::with_builtins();
        for id in [
            "dispatch.internal",
            "dispatch.single_shot",
            "dispatch.map",
            "procedural.shell",
            "procedural.noop",
        ] {
            assert!(registry.get(id).is_ok(), "expected `{id}` to be registered");
        }
    }

    #[test]
    fn ids_lists_every_registered_kind_sorted() {
        let registry = StepKindRegistry::new();
        registry.register(Arc::new(StubKind("zebra"))).unwrap();
        registry.register(Arc::new(StubKind("alpha"))).unwrap();
        assert_eq!(registry.ids(), vec!["alpha".to_string(), "zebra".to_string()]);
    }

    #[test]
    fn ids_is_empty_for_a_fresh_registry() {
        assert!(StepKindRegistry::new().ids().is_empty());
    }

    #[test]
    fn with_builtins_ids_matches_the_known_tier_1_kinds() {
        let registry = StepKindRegistry::with_builtins();
        assert_eq!(
            registry.ids(),
            vec![
                "dispatch.internal".to_string(),
                "dispatch.map".to_string(),
                "dispatch.single_shot".to_string(),
                "procedural.noop".to_string(),
                "procedural.shell".to_string(),
            ]
        );
    }

    #[test]
    fn registries_are_independently_scoped() {
        // Two instances share no state, unlike a global registry.
        let a = StepKindRegistry::new();
        let b = StepKindRegistry::new();
        a.register(Arc::new(StubKind("shared-id"))).unwrap();
        b.register(Arc::new(StubKind("shared-id"))).unwrap();
        assert!(a.get("shared-id").is_ok());
        assert!(b.get("shared-id").is_ok());
    }
}
