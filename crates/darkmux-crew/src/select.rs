//! Capability-scored model selection over a profile's `models[]` (#450, #590). It never falls back to
//! whatever LM Studio has loaded: that is the #1135 ghost.

use crate::types::{Role, Skill};
use anyhow::{anyhow, Result};
use darkmux_types::{CapabilityProfile, Profile, ProfileModel};

/// With no requested capabilities or no offer vectors, falls back to `default_model_id()`. `utility_model` is
/// set aside first (#2914); `None` is the lab's benchmark opt-in.
pub(crate) fn select_model<'a, F>(
    role: &Role,
    profile: &Profile,
    skill_lookup: F,
    utility_model: Option<&str>,
) -> Result<String>
where
    F: Fn(&str) -> Option<&'a Skill>,
{
    let request = role.capabilities(skill_lookup);
    let candidates = work_models(profile, utility_model);
    if candidates.is_empty() {
        return Err(match utility_model {
            Some(util) if !profile.models.is_empty() => utility_only_error(util),
            _ => no_default_error(),
        });
    }
    let any_offers = candidates.iter().any(|m| !m.capabilities.is_empty());

    // A declared default that names the utility model is set aside with it.
    let default_id = profile
        .default_model_id()
        .filter(|d| candidates.iter().any(|m| m.id == *d))
        .or_else(|| candidates.first().map(|m| m.id.as_str()));

    if request.is_empty() || !any_offers {
        return default_id.map(String::from).ok_or_else(no_default_error);
    }

    let mut best: Option<(&ProfileModel, f32)> = None;
    for m in candidates {
        let s = score(&request, m);
        let take = match best {
            None => true,
            Some((bm, bs)) => {
                s > bs
                    || (s == bs
                        && Some(m.id.as_str()) == default_id
                        && Some(bm.id.as_str()) != default_id)
            }
        };
        if take {
            best = Some((m, s));
        }
    }
    // `candidates` is non-empty (checked above), so `best` is always `Some`.
    best.map(|(m, _)| m.id.clone()).ok_or_else(no_default_error)
}

/// (#2914) The one predicate every selection path and the launcher's staffing refusal share.
pub fn work_models<'a>(profile: &'a Profile, utility_model: Option<&str>) -> Vec<&'a ProfileModel> {
    profile
        .models
        .iter()
        .filter(|m| !is_local_utility_model(m, utility_model))
        .collect()
}

/// (#2914) A hosted model sharing the utility id is served elsewhere, so it stays a work model.
pub fn is_local_utility_model(model: &ProfileModel, utility_model: Option<&str>) -> bool {
    model.is_managed() && utility_model.is_some_and(|u| names_utility_model(&model.id, u))
}

/// (#2914) Either spelling on either side: `internal.utility` accepts both (#1615) and `config.model` carries
/// the namespaced wire id.
pub fn names_utility_model(candidate: &str, utility_model: &str) -> bool {
    let bare = darkmux_gestalt::bare_model_key;
    bare(candidate) == bare(utility_model)
}

/// (#2914) Public so the mission launcher refuses with the same words the dispatch would use.
pub fn utility_only_error(utility_model: &str) -> anyhow::Error {
    anyhow!(
        "the profile lists only `{utility_model}`, the machine's utility model \
         (`internal.utility`), and a task never runs on the utility model. Add a work \
         model to the profile's `models[]` (and drop `{utility_model}` from it: its window \
         is declared in `internal.utility`). (#2914)"
    )
}

/// A model with no declared vector is the 0.5-everywhere generalist (#450): neutral, never penalized.
fn score(request: &CapabilityProfile, model: &ProfileModel) -> f32 {
    const GENERALIST: f32 = 0.5;
    request
        .iter()
        .map(|(cap, req_w)| {
            let offer_w = if model.capabilities.is_empty() {
                GENERALIST
            } else {
                model.capabilities.get(cap).copied().unwrap_or(0.0)
            };
            // A non-finite offer weight contributes nothing rather than poisoning the sum; load-time validation of
            // offer vectors is the thorough fix. Why: #3914.
            let offer_w = if offer_w.is_finite() { offer_w } else { 0.0 };
            req_w * offer_w
        })
        .sum()
}

fn no_default_error() -> anyhow::Error {
    anyhow!(
        "active profile has no models configured. Add at least one model to the \
         profile's `models[]` (and optionally set `default_model` to pick the \
         default model). (#590)"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{EscalationContract, Role, Skill, ToolPalette};
    use darkmux_types::{Capability, Profile, ProfileModel};

    fn make_role(id: &str, skill_ids: &[&str]) -> Role {
        Role {
            schema_version: None,
            output_schema: None,
            id: id.into(),
            description: format!("test role {id}"),
            skills: skill_ids.iter().map(|s| s.to_string()).collect(),
            tool_palette: ToolPalette::default(),
            escalation_contract: EscalationContract::BailWithExplanation,
            prompt_path: None,
            bail_after_compactions: None,
            role_family: None,
            feedback_templates: None,
        }
    }

    fn profile_with_primary(model_id: &str) -> Profile {
        Profile {
            models: vec![ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
                endpoint: None,
                extras: Default::default(),
                id: model_id.into(),
                n_ctx: Some(100_000),
                capabilities: Default::default(),
                identifier: None,
            }],
            ..Default::default()
        }
    }

    fn no_skills(_id: &str) -> Option<&'static Skill> {
        None
    }

    fn skill_with(id: &str, caps: &[(Capability, f32)]) -> Skill {
        Skill {
            schema_version: None,
            id: id.into(),
            description: format!("test skill {id}"),
            keywords: vec![],
            capabilities: caps.iter().cloned().collect(),
        }
    }

    fn model_with(id: &str, caps: &[(Capability, f32)]) -> ProfileModel {
        ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            endpoint: None,
            extras: Default::default(),
            id: id.into(),
            n_ctx: Some(100_000),
            capabilities: caps.iter().cloned().collect(),
            identifier: None,
        }
    }

    #[test]
    fn select_falls_back_to_primary_when_no_offers() {
        let profile = profile_with_primary("darkmux:qwen3.6-35b-a3b-turboquant-mlx");
        let role = make_role("coder", &["coding"]);

        let id = select_model(&role, &profile, no_skills, None).unwrap();
        assert_eq!(id, "darkmux:qwen3.6-35b-a3b-turboquant-mlx");
    }

    #[test]
    fn select_returns_primary_for_all_roles_when_no_offers() {
        let profile = profile_with_primary("darkmux:test-model");
        let coder = make_role("coder", &["coding"]);
        let reviewer = make_role("code-reviewer", &["code-reviewing"]);
        let analyst = make_role("analyst", &["analyzing"]);

        assert_eq!(select_model(&coder, &profile, no_skills, None).unwrap(), "darkmux:test-model");
        assert_eq!(select_model(&reviewer, &profile, no_skills, None).unwrap(), "darkmux:test-model");
        assert_eq!(select_model(&analyst, &profile, no_skills, None).unwrap(), "darkmux:test-model");
    }

    #[test]
    fn select_errors_when_profile_has_no_models() {
        let profile = Profile {
            models: vec![],
            ..Default::default()
        };
        let result = select_model(&make_role("coder", &[]), &profile, no_skills, None);
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("no models configured"),
            "error must name the missing models"
        );
    }

    #[test]
    fn select_errors_when_profile_is_empty() {
        let result = select_model(&make_role("coder", &[]), &Profile::default(), no_skills, None);
        assert!(result.is_err());
    }

    #[test]
    fn select_scores_best_capability_fit_over_default() {
        let coding = skill_with("coding", &[(Capability::Code, 0.9), (Capability::Reasoning, 0.3)]);
        let lookup = |id: &str| (id == "coding").then_some(&coding);
        let role = make_role("coder", &["coding"]);
        let profile = Profile {
            models: vec![
                // Default model (first), weak on code: 0.9*0.2 + 0.3*0.9 = 0.45
                model_with("reasoner",
                    &[(Capability::Code, 0.2), (Capability::Reasoning, 0.9)]),
                // Strong on code: 0.9*0.9 + 0.3*0.4 = 0.93
                model_with("codestar",
                    &[(Capability::Code, 0.9), (Capability::Reasoning, 0.4)]),
            ],
            ..Default::default()
        };
        assert_eq!(select_model(&role, &profile, lookup, None).unwrap(), "codestar");
    }

    #[test]
    fn select_treats_unvectored_model_as_half_generalist() {
        let coding = skill_with("coding", &[(Capability::Code, 1.0)]);
        let lookup = |id: &str| (id == "coding").then_some(&coding);
        let role = make_role("coder", &["coding"]);
        let profile = Profile {
            models: vec![
                model_with("weak-coder", &[(Capability::Code, 0.2)]), // 1.0*0.2 = 0.2
                model_with("generalist", &[]),                        // 1.0*0.5 = 0.5
            ],
            ..Default::default()
        };
        assert_eq!(select_model(&role, &profile, lookup, None).unwrap(), "generalist");
    }

    #[test]
    fn select_ties_to_default_model_when_offers_all_empty() {
        let coding = skill_with("coding", &[(Capability::Code, 0.9)]);
        let lookup = |id: &str| (id == "coding").then_some(&coding);
        let role = make_role("coder", &["coding"]);
        let profile = Profile {
            models: vec![model_with("first", &[]), model_with("the-default", &[])],
            // Explicit default_model, so the tie does NOT fall to first-declared.
            default_model: Some("the-default".into()),
            ..Default::default()
        };
        assert_eq!(select_model(&role, &profile, lookup, None).unwrap(), "the-default");
    }

    #[test]
    fn select_ties_to_first_model_when_no_default_set() {
        let coding = skill_with("coding", &[(Capability::Code, 0.9)]);
        let lookup = |id: &str| (id == "coding").then_some(&coding);
        let role = make_role("coder", &["coding"]);
        let profile = Profile {
            models: vec![model_with("first", &[]), model_with("second", &[])],
            ..Default::default()
        };
        assert_eq!(select_model(&role, &profile, lookup, None).unwrap(), "first");
    }


    #[test]
    fn select_excludes_the_machine_utility_model_even_as_the_declared_default() {
        let profile = Profile {
            default_model: Some("util-4b".into()),
            models: vec![model_with("util-4b", &[]), model_with("worker-35b", &[])],
            ..Default::default()
        };
        // Namespaced binding, bare profile entry: matched on the bare key.
        let id = select_model(&make_role("coder", &[]), &profile, no_skills, Some("darkmux:util-4b")).unwrap();
        assert_eq!(id, "worker-35b", "the utility model is not a work model");
    }

    #[test]
    fn select_scoring_never_picks_the_utility_model() {
        let coding = skill_with("coding", &[(Capability::Code, 1.0)]);
        let lookup = |id: &str| (id == "coding").then_some(&coding);
        let profile = Profile {
            models: vec![
                model_with("util-4b", &[(Capability::Code, 1.0)]),
                model_with("worker-35b", &[(Capability::Code, 0.1)]),
            ],
            ..Default::default()
        };
        let id = select_model(&make_role("coder", &["coding"]), &profile, lookup, Some("util-4b")).unwrap();
        assert_eq!(id, "worker-35b");
    }

    #[test]
    fn select_errors_when_a_profile_lists_only_the_utility_model() {
        let profile = profile_with_primary("util-4b");
        let err = select_model(&make_role("coder", &[]), &profile, no_skills, Some("util-4b")).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("util-4b"), "names the model: {msg}");
        assert!(msg.contains("utility model"), "says why: {msg}");
        assert!(msg.contains("internal.utility"), "names the fix: {msg}");
    }

    #[test]
    fn select_allows_the_utility_model_when_no_exclusion_is_supplied() {
        let profile = profile_with_primary("util-4b");
        assert_eq!(select_model(&make_role("coder", &[]), &profile, no_skills, None).unwrap(), "util-4b");
    }

    #[test]
    fn a_hosted_model_sharing_the_utility_id_is_still_a_work_model() {
        let hosted = ProfileModel {
            endpoint: Some(darkmux_types::ModelEndpoint { url: Some("https://provider.example/v1".into()), ..Default::default() }),
            ..model_with("util-4b", &[])
        };
        let profile = Profile { models: vec![hosted], ..Default::default() };
        assert_eq!(work_models(&profile, Some("util-4b")).len(), 1, "a hosted model is never the local utility instance");
        assert_eq!(select_model(&make_role("coder", &[]), &profile, no_skills, Some("util-4b")).unwrap(), "util-4b");
    }

    #[test]
    fn work_models_sets_the_utility_model_aside() {
        let profile = Profile {
            models: vec![model_with("darkmux:util-4b", &[]), model_with("worker-35b", &[])],
            ..Default::default()
        };
        let ids: Vec<&str> = work_models(&profile, Some("util-4b")).iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["worker-35b"]);
        assert!(work_models(&profile_with_primary("util-4b"), Some("util-4b")).is_empty());
        assert_eq!(work_models(&profile, None).len(), 2, "no binding, nothing to set aside");
    }
}
