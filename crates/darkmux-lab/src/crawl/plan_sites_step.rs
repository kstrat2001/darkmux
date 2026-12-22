//! The `plan.sites` step kind: plans one rule over a tree walk or a diff's hunks, chosen by `source` (#2310).
//! A derived workspace clones an anonymous GitHub URL, so it reaches public repositories only. Why: #3953.

use crate::crawl::plan::{self, Plan, PlanParams};
use crate::crawl::plan_step;
use anyhow::{anyhow, Context, Result};
use darkmux_crew::rules;
use darkmux_crew::step_config::{github_repo, load_checked, non_blank, ConfigKind, PlanSitesConfig, SitesSource};
use darkmux_crew::step_kinds::{Port, SeatClaim, StepKind, StepKindRegistry, StepOutcome, StepRunCtx};
use darkmux_crew::types::{Step, Task};
use darkmux_crew::workspace_spec::{materialize, MaterializeOptions, WorkspaceSpec};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

pub const PLAN_SITES_KIND: &str = ConfigKind::PlanSites.id();

pub struct PlanSitesStepKind;

impl StepKind for PlanSitesStepKind {
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        PLAN_SITES_KIND
    }

    /// Safe for the reason given on `crawl.plan`'s `cwd_policy`, and audited by hand like it. Why: #2577.
    fn cwd_policy(&self) -> darkmux_crew::step_kinds::CwdPolicy {
        darkmux_crew::step_kinds::CwdPolicy::NoAmbientDependency
    }

    fn display_name(&self) -> &'static str {
        "Plan sites"
    }

    /// The same label as `crawl.plan`, so `dispatch.unit` reads a plan from either planner. Why: #2301.
    fn provides(&self) -> &'static [Port] {
        const PORTS: [Port; 1] = [Port::data(darkmux_crew::step_output::labels::PLAN)];
        &PORTS
    }

    fn run(&self, step: &Step, task: &Task, _input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg = SitesStepConfig::from_step(step)?;
        let out_path = match &cfg.plan_out {
            Some(p) => p.clone(),
            None => plan_step::default_plan_path(task, &cfg.rule)?,
        };
        let the_plan = match cfg.source {
            SitesSource::Tree => plan_step::plan_one_rule(&cfg.as_tree_config())?,
            SitesSource::Diff => plan_diff(&cfg)?,
        };
        let wrapped = darkmux_crew::step_output::Output::wrap(
            darkmux_crew::step_output::labels::PLAN,
            the_plan,
            darkmux_crew::step_output::Producer::of(&plan_step::mission_id_of(task), &task.id, &step.id),
        );
        plan_step::write_plan(&out_path, &wrapped)?;
        Ok(StepOutcome { output: darkmux_crew::step_output::ref_output_string(&out_path), flow_records: Vec::new(), degraded: None })
    }
}

#[derive(Debug, Clone)]
struct SitesStepConfig {
    rule: String,
    /// `None` only when `github` and `head_sha` are both set: the spec is then derived from them. Why: #2310.
    workspace: Option<PathBuf>,
    params: PlanParams,
    fetch: bool,
    plan_out: Option<PathBuf>,
    source: SitesSource,
    /// Canonicalized at parse so it does not depend on the cwd at run. Kept as given when that fails, so the
    /// read error names the path the operator wrote. Why: #3953.
    diff_file: Option<PathBuf>,
    head_sha: Option<String>,
    /// `owner/repo` or a full GitHub URL.
    github: Option<String>,
}

impl SitesStepConfig {
    fn from_step(step: &Step) -> Result<Self> {
        let cfg: PlanSitesConfig = load_checked(step, ConfigKind::PlanSites)?;
        let rule = cfg.common.rule.clone();
        let workspace = non_blank(cfg.workspace.clone()).map(PathBuf::from);
        let head_sha = non_blank(cfg.head_sha.clone());
        let github = non_blank(cfg.github.clone());
        let (params, fetch) = plan::plan_params(&cfg.common, &step.id, PLAN_SITES_KIND)?;
        let source = cfg.source.unwrap_or(SitesSource::Tree);
        let diff_file = cfg.diff_file.map(|s| {
            let p = PathBuf::from(s);
            std::fs::canonicalize(&p).unwrap_or(p)
        });
        Ok(Self { rule, workspace, params, fetch, plan_out: cfg.common.plan_out.map(PathBuf::from), source, diff_file, head_sha, github })
    }

    fn resolve_spec(&self) -> Result<(WorkspaceSpec, Vec<String>)> {
        match &self.workspace {
            Some(path) => WorkspaceSpec::load(path)
                .with_context(|| format!("loading workspace spec {}", path.display())),
            None => {
                let github = self.github.as_deref().expect("from_step refuses no workspace with no github");
                let head_sha =
                    self.head_sha.as_deref().expect("from_step refuses no workspace with no head_sha");
                Ok((derive_workspace_spec(github, head_sha)?, Vec::new()))
            }
        }
    }

    /// Goes through `plan_one_rule`, so both kinds plan a tree identically. Why: #2310.
    fn as_tree_config(&self) -> plan_step::PlanStepConfig {
        let workspace = self.workspace.clone().expect("from_step refuses source=tree with no workspace");
        plan_step::PlanStepConfig {
            rule: self.rule.clone(),
            workspace,
            params: self.params,
            fetch: self.fetch,
            plan_out: None, // `run` above resolves + writes the path itself either way
        }
    }
}

/// Pins the bare `head_sha`, never `refs/pull/<n>/head`: that ref moves on a force-push. `materialize`
/// fetches the pull heads when a fork's sha is missing. Why: #3953.
pub(crate) fn derive_workspace_spec(github: &str, head_sha: &str) -> Result<WorkspaceSpec> {
    let Some((owner, repo)) = github_repo(github) else {
        anyhow::bail!("`{PLAN_SITES_KIND}`: config.github must be `owner/repo` or a GitHub URL, got {github:?}")
    };
    let head_sha = head_sha.trim();
    if head_sha.is_empty() {
        anyhow::bail!("`{PLAN_SITES_KIND}`: config.head_sha must not be empty");
    }
    Ok(WorkspaceSpec {
        schema_version: None,
        name: Some(repo.to_string()),
        root: None,
        sources: vec![darkmux_crew::workspace_spec::SourceSpec {
            id: repo.to_string(),
            git: Some(format!("https://github.com/{owner}/{repo}")),
            path: None,
            git_ref: Some(head_sha.to_string()),
            extras: BTreeMap::new(),
        }],
        include: None,
        exclude: None,
        edges: Vec::new(),
        rules: Vec::new(),
        extras: BTreeMap::new(),
    })
}

fn plan_diff(cfg: &SitesStepConfig) -> Result<Plan> {
    let (rules_vec, warnings) = rules::resolve_default(std::slice::from_ref(&cfg.rule))?;
    for w in warnings.iter().filter(|w| w.contains(&cfg.rule)) {
        eprintln!("[darkmux] warning: plan.sites: {w}");
    }
    let rule = rules_vec
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("plan.sites: rule '{}' resolved to nothing", cfg.rule))?;

    let (spec, spec_warnings) = cfg.resolve_spec()?;
    for w in &spec_warnings {
        eprintln!("[darkmux] warning: plan.sites: {w}");
    }
    // Keep `materialized` alive across `plan_diff_rule`: it holds the workspace lock, and without it a peer
    // step could rebuild the tree mid-read, which only shows up as skipped files. Why: #2399.
    let materialized = materialize(&spec, MaterializeOptions { fetch: cfg.fetch, read_only: true })
        .with_context(|| format!("materializing workspace '{}'", spec.effective_name()))?;

    let diff_file = cfg.diff_file.as_ref().expect("SitesStepConfig::from_step refuses source=diff with no diff_file");
    let diff_text = std::fs::read_to_string(diff_file)
        .with_context(|| format!("reading diff file {}", diff_file.display()))?;

    plan::plan_diff_rule(&materialized, &rule, &diff_text, cfg.params).with_context(|| {
        format!(
            "planning rule '{}' over the diff at {} against workspace '{}'",
            rule.id,
            diff_file.display(),
            spec.effective_name()
        )
    })
}

pub fn register(registry: &StepKindRegistry) -> Result<()> {
    registry.register(Arc::new(PlanSitesStepKind)).context("registering plan.sites")
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_crew::types::NodeStatus;

    fn step(config: serde_json::Value) -> Step {
        Step {
            id: "plan-step".into(),
            task_id: "plan-task".into(),
            kind: PLAN_SITES_KIND.into(),
            gate: None,
            status: NodeStatus::Planned,
            config,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    #[test]
    fn source_defaults_to_tree() {
        let cfg = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json"
        })))
        .unwrap();
        assert_eq!(cfg.source, SitesSource::Tree);
    }

    /// Why: #2310.
    #[test]
    fn sizing_and_no_fetch_parse_leniently_from_cli_param_strings() {
        let cfg = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json",
            "sizing": {"max_sites_per_unit": "7", "max_est_tokens_per_unit": "1200"},
            "no_fetch": "true"
        })))
        .unwrap();
        assert_eq!(cfg.params.max_sites_per_unit, 7);
        assert_eq!(cfg.params.max_est_tokens_per_unit, 1200);
        assert!(!cfg.fetch, "`no_fetch: \"true\"` (a string) must be honored, not silently ignored");
    }

    #[test]
    fn source_diff_without_diff_file_is_refused_by_name() {
        let err = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json", "source": "diff"
        })))
        .unwrap_err();
        assert!(err.to_string().contains("diff_file"), "{err}");
    }

    #[test]
    fn an_unrecognized_source_value_is_refused_naming_both_valid_ones() {
        let err = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json", "source": "branch"
        })))
        .unwrap_err();
        assert!(err.to_string().contains("`config.source` must be one of `tree`, `diff`"), "{err}");
    }

    #[test]
    fn source_diff_with_diff_file_parses() {
        let cfg = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json", "source": "diff", "diff_file": "/tmp/d.diff"
        })))
        .unwrap();
        assert_eq!(cfg.source, SitesSource::Diff);
        assert_eq!(cfg.diff_file.as_deref(), Some(std::path::Path::new("/tmp/d.diff")));
    }

    #[test]
    fn a_github_slug_and_head_sha_derive_one_source_at_that_sha() {
        let spec = derive_workspace_spec("kstrat2001/darkmux", "abc123def").unwrap();
        assert_eq!(spec.sources.len(), 1, "exactly one source: {:?}", spec.sources);
        let src = &spec.sources[0];
        assert_eq!(src.git.as_deref(), Some("https://github.com/kstrat2001/darkmux"));
        assert_eq!(src.path, None, "a derived source is a git origin, never a local path");
        assert_eq!(src.resolved_ref(), "abc123def");
    }

    #[test]
    fn a_full_github_url_derives_the_same_origin_as_the_slug() {
        let from_url = derive_workspace_spec("https://github.com/kstrat2001/darkmux.git", "sha1").unwrap();
        let from_slug = derive_workspace_spec("kstrat2001/darkmux", "sha1").unwrap();
        assert_eq!(from_url.sources[0].git, from_slug.sources[0].git);
    }

    /// A derived spec never goes through `WorkspaceSpec::validate`, and `foo/..` parses as a repo name, so
    /// only the join in `resolved_root` can refuse it. Why: #2455.
    #[test]
    fn a_derived_spec_with_a_traversal_repo_name_is_refused_at_the_join() {
        for (github, repo) in [("foo/..", ".."), ("foo/.", "."), ("https://github.com/foo/..", "..")] {
            let spec = derive_workspace_spec(github, "sha1")
                .unwrap_or_else(|e| panic!("{github:?} is a parseable owner/repo, not an error: {e}"));
            assert_eq!(spec.name.as_deref(), Some(repo), "the slug parser yields the raw repo name");
            let err = spec.resolved_root().err().unwrap_or_else(|| {
                panic!(
                    "{github:?} resolved a workspace root outside `workspaces/` — \
                     the join-time guard is gone"
                )
            });
            assert!(
                err.to_string().contains("single non-escaping path component"),
                "{github:?} refused for the wrong reason: {err}"
            );
        }
    }

    /// `owner/.github` is a real repository: do not merge the join check with the load-time charset.
    /// Why: #2455.
    #[test]
    fn a_derived_spec_for_a_dot_prefixed_repo_still_resolves() {
        let spec = derive_workspace_spec("kstrat2001/.github", "sha1").unwrap();
        assert_eq!(spec.name.as_deref(), Some(".github"));
        let root = spec.resolved_root().expect(".github is a safe single component");
        assert!(root.ends_with("workspaces/.github"), "{}", root.display());
    }

    #[test]
    fn a_github_value_that_is_not_owner_slash_repo_is_refused_by_name() {
        let err = derive_workspace_spec("darkmux", "sha1").unwrap_err();
        assert!(err.to_string().contains("owner/repo"), "{err}");
    }

    #[test]
    fn no_workspace_with_github_and_head_sha_parses_and_resolves_to_the_derived_spec() {
        let cfg = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "source": "diff", "diff_file": "/tmp/d.diff",
            "github": "kstrat2001/darkmux", "head_sha": "abc123def"
        })))
        .unwrap();
        assert!(cfg.workspace.is_none());
        let (spec, warnings) = cfg.resolve_spec().unwrap();
        assert!(warnings.is_empty());
        assert_eq!(spec.sources.len(), 1);
        assert_eq!(spec.sources[0].resolved_ref(), "abc123def");
    }

    #[test]
    fn an_explicit_workspace_wins_over_the_github_derivation() {
        let cfg = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "workspace": "/tmp/ws.json", "source": "diff",
            "diff_file": "/tmp/d.diff", "github": "kstrat2001/darkmux", "head_sha": "abc123def"
        })))
        .unwrap();
        assert_eq!(cfg.workspace.as_deref(), Some(std::path::Path::new("/tmp/ws.json")));
    }

    #[test]
    fn neither_workspace_nor_github_head_sha_is_refused_naming_both_ways_in() {
        let err = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "source": "diff", "diff_file": "/tmp/d.diff"
        })))
        .unwrap_err();
        assert!(err.to_string().contains("config.workspace"), "{err}");
        assert!(err.to_string().contains("config.github"), "{err}");
    }

    #[test]
    fn a_tree_source_with_no_workspace_is_refused_naming_workspace() {
        let err = SitesStepConfig::from_step(&step(serde_json::json!({
            "rule": "swallowed-error", "github": "kstrat2001/darkmux", "head_sha": "abc"
        })))
        .unwrap_err();
        assert!(err.to_string().contains("config.workspace is required when `source` is the tree"), "{err}");
    }


    #[test]
    fn every_config_the_gate_accepts_is_one_from_step_reads() {
        for (what, config) in darkmux_crew::step_config::sweep::gate_accepted(ConfigKind::PlanSites) {
            SitesStepConfig::from_step(&step(config)).unwrap_or_else(|e| panic!("{what}: {e}"));
        }
    }

    #[test]
    fn the_kind_registers_beside_the_builtins() {
        let registry = StepKindRegistry::with_builtins();
        register(&registry).unwrap();
        assert!(registry.get(PLAN_SITES_KIND).is_ok());
    }
}
