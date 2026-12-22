//! (#2300) Growth: one [`TaskConfig`] per item of the artifact a `grow` task's `from` produced. Unlike the retired
//! `expand`, the fan-out is unknowable at launch, so it happens at a phase boundary.

use super::{GrowSpec, TaskConfig};
use anyhow::{bail, Context, Result};
use darkmux_types::param_scalar::whole_placeholder;
use serde::{Deserialize, Serialize};

/// Stamped on each grown step's `config` and mirrored into `graph-report.json`. `Step.config`, not a typed
/// field, spares ~104 struct-literal sites. Why: #2300.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrownFrom {
    /// The `grow.from` task id whose output produced this copy.
    pub task: String,
    /// The item's own `id` field, when it has one; otherwise the index.
    pub item: String,
    /// Position of the item in the `items` array.
    pub index: usize,
}

/// (#2300) One growth event, in `graph-report.json` (`PruneReport::grown`) and the `mission.grow` flow record;
/// `minted` carries the real task ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct Grown {
    /// Real phase id the growth minted into.
    pub phase: String,
    /// Document id of the `grow` template task.
    pub task_template: String,
    /// The `grow.from` task id whose output was read.
    pub from: String,
    /// (#2310) The producing step's id, one meaning in every arm. Never the artifact's path: this rides the fleet
    /// stream across machines (contract 3).
    pub source: String,
    /// How many items the artifact's `items` array held.
    pub items: usize,
    /// The real task ids minted, in item order.
    #[serde(default)]
    pub minted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Growth {
    pub tasks: Vec<TaskConfig>,
    pub provenance: Vec<GrownFrom>,
}

/// A missing or non-array `items` is an error, so a drifted plan cannot quietly grow zero tasks; an empty array
/// is a legitimate outcome. Why: #2300.
pub fn items_from_artifact<'a>(
    doc: &'a serde_json::Value,
    items_key: &str,
    source_path: &str,
) -> Result<&'a [serde_json::Value]> {
    // (#2301) Reads a wrapped `step_output::Output` or a bare body. Wrapped means BOTH `kind` and `body`: a body
    // struct may have its own `body` field.
    let doc = match (doc.get("kind"), doc.get("body")) {
        (Some(_), Some(body)) => body,
        _ => doc,
    };
    match doc.get(items_key) {
        Some(serde_json::Value::Array(items)) => Ok(items.as_slice()),
        Some(other) => bail!(
            "grow: `{source_path}` has key `{items_key}`, but it holds {} rather than an array \
             of items",
            type_name(other)
        ),
        None => bail!(
            "grow: `{source_path}` has no top-level key `{items_key}` — a producing step's \
             output must be a path to a JSON document carrying the array to map over (top-level \
             keys present: {})",
            doc.as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "none — the document is not a JSON object".to_string())
        ),
    }
}

/// `grow.config` keys override every step's same-named key, and a copy carries no `grow`: growth is one level.
/// `from_output` renders `{{from.output}}` (#2301). Why: #2300.
pub fn grow_task(
    template: &TaskConfig,
    spec: &GrowSpec,
    items: &[serde_json::Value],
    from_output: &str,
) -> Result<Growth> {
    let mut tasks = Vec::with_capacity(items.len());
    let mut provenance = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let suffix = render(&spec.id, item, from_output, &format!("{}.grow.id", template.id))?;
        if suffix.trim().is_empty() {
            bail!(
                "grow: task `{}` item {index} rendered an empty id suffix from `{}` — every copy \
                 needs a distinct id",
                template.id,
                spec.id
            );
        }
        // Why: #3741.
        super::validate_id(&format!("grow: task `{}` item {index} id suffix", template.id), &suffix)?;
        let from = GrownFrom {
            task: spec.from.clone(),
            item: item
                .get("id")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| index.to_string()),
            index,
        };

        let mut copy = template.clone();
        copy.grow = None;
        copy.id = format!("{}-{suffix}", template.id);
        super::validate_id(&format!("grow: task `{}` grown task id", template.id), &copy.id)?;
        for step in &mut copy.steps {
            step.id = format!("{}-{suffix}", step.id);
            super::validate_id(&format!("grow: task `{}` grown step id", template.id), &step.id)?;
            merge_grown_config(&mut step.config, &spec.config, item, from_output, template, &from)?;
        }
        tasks.push(copy);
        provenance.push(from);
    }
    Ok(Growth { tasks, provenance })
}

/// A step kind never reads it, and no document names it.
pub const GROWN_FROM_KEY: &str = "grown_from";

/// A `null` step config (the `procedural.noop` default) becomes an object rather than losing the merge.
#[allow(clippy::too_many_arguments)]
fn merge_grown_config(
    step_config: &mut serde_json::Value,
    spec_config: &serde_json::Value,
    item: &serde_json::Value,
    from_output: &str,
    template: &TaskConfig,
    from: &GrownFrom,
) -> Result<()> {
    if step_config.is_null() {
        *step_config = serde_json::json!({});
    }
    // The step's own config renders per copy, so a key only this step reads need not go in `grow.config`.
    *step_config = render_value(step_config, item, from_output, &format!("{}.steps.config", template.id))?;
    let Some(obj) = step_config.as_object_mut() else {
        bail!(
            "grow: task `{}` has a step whose `config` is not an object, so the grown values \
             have nowhere to merge into",
            template.id
        );
    };
    if let Some(spec_obj) = spec_config.as_object() {
        for (key, value) in spec_obj {
            obj.insert(
                key.clone(),
                render_value(value, item, from_output, &format!("{}.grow.config.{key}", template.id))?,
            );
        }
    }
    obj.insert(
        GROWN_FROM_KEY.to_string(),
        serde_json::to_value(from).expect("GrownFrom serializes"),
    );
    Ok(())
}

/// (#2310) A placeholder in neither `item.*` nor `from.output` is left verbatim, for `interpret_grown`'s own
/// substitution pass to resolve or refuse. Typed values: [`render_value`].
fn render(template: &str, item: &serde_json::Value, from_output: &str, what: &str) -> Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let close = after.find("}}").with_context(|| {
            format!("grow: {what} has an unclosed `{{{{` placeholder: `{template}`")
        })?;
        let key = after[..close].trim();
        match key.strip_prefix("item.") {
            Some(field) => out.push_str(&scalar(item, field, what)?),
            None if key == "from.output" => out.push_str(from_output),
            None => {
                out.push_str("{{");
                out.push_str(key);
                out.push_str("}}");
            }
        }
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

/// A string that is exactly one placeholder keeps the item field's JSON type; other strings go to [`render`].
fn render_value(
    value: &serde_json::Value,
    item: &serde_json::Value,
    from_output: &str,
    what: &str,
) -> Result<serde_json::Value> {
    match value {
        serde_json::Value::String(s) => {
            if let Some(field) = whole_item_placeholder(s) {
                scalar_value(item, field, what)
            } else {
                Ok(serde_json::Value::String(render(s, item, from_output, what)?))
            }
        }
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| render_value(v, item, from_output, what))
            .collect::<Result<Vec<_>>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                out.insert(k.clone(), render_value(v, item, from_output, what)?);
            }
            Ok(serde_json::Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

/// `{{from.output}}` is never a whole placeholder: it is always a path string, with no item type to preserve.
fn whole_item_placeholder(s: &str) -> Option<&str> {
    whole_placeholder(s)?.strip_prefix("item.")
}

fn scalar_value(item: &serde_json::Value, field: &str, what: &str) -> Result<serde_json::Value> {
    match item.get(field) {
        Some(v) if v.is_string() || v.is_number() || v.is_boolean() => Ok(v.clone()),
        Some(other) => bail!(
            "grow: {what} names `item.{field}`, which holds {} — only top-level SCALAR fields \
             (string, number, bool) substitute; a nested value would stringify into a blob \
             nothing downstream can read",
            type_name(other)
        ),
        None => bail!(
            "grow: {what} names `item.{field}`, which the item does not have (fields present: {})",
            item.as_object()
                .map(|o| o.keys().cloned().collect::<Vec<_>>().join(", "))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "none — the item is not a JSON object".to_string())
        ),
    }
}

fn scalar(item: &serde_json::Value, field: &str, what: &str) -> Result<String> {
    Ok(match scalar_value(item, field, what)? {
        serde_json::Value::String(s) => s,
        other => other.to_string(),
    })
}

fn type_name(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a bool",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_config::StepConfig;
    use serde_json::json;

    const PLAN_PATH: &str = "/runs/crawl-1/plan/r-a.json";

    /// (5.0 release gate) Every step of a `create-mod` copy must pass its kind's key gate.
    #[test]
    fn the_shipped_review_create_mod_copies_pass_the_step_key_gate() {
        let config: crate::mission_config::MissionConfig =
            serde_json::from_str(include_str!("../../../../templates/builtin/mission-configs/review.json")).unwrap();
        for (id, first_kind) in [("create-mod", "procedural.shell"), ("create-mod-dispatch", "dispatch.internal")] {
            let task = config.phases.iter().flat_map(|p| &p.tasks).find(|t| t.id == id).expect(id);
            let spec = task.grow.as_ref().expect("a grow template");
            let item = json!({ "id": "f1", "key": "exec-1/0", "tree_root": "/runs/review-1/tree" });
            let growth = grow_task(task, spec, &[item], "/runs/review-1/summary.json").unwrap();
            let steps: Vec<(&str, &str, &serde_json::Value)> =
                growth.tasks[0].steps.iter().map(|s| (s.id.as_str(), s.kind.as_str(), &s.config)).collect();
            crate::step_config::gate::check_resolved(steps).unwrap_or_else(|e| panic!("{id}: {e:#}"));
            let by_kind = |kind: &str| &growth.tasks[0].steps.iter().find(|s| s.kind == kind).unwrap().config;
            assert_eq!(by_kind("mods.gate")["for_key"], "exec-1/0", "{id}: the gate names its finding");
            assert_eq!(by_kind(first_kind)["workdir"], "/runs/review-1/tree", "{id}: the first step runs in the tree");
        }
    }

    #[test]
    fn a_template_steps_own_config_renders_item_placeholders() {
        let mut t = template();
        t.steps[0].config = json!({ "only_mine": "{{item.id}}", "n": "{{item.est_tokens}}", "plan": "{{from.output}}", "input": "{{an_input}}" });
        let spec = GrowSpec { config: json!({}), ..spec() };
        let growth = grow_task(&t, &spec, &[json!({ "id": "u1", "est_tokens": 1200 })], PLAN_PATH).unwrap();
        let cfg = &growth.tasks[0].steps[0].config;
        assert_eq!(cfg["only_mine"], "u1");
        assert_eq!(cfg["n"], 1200, "type-preserving, as in grow.config");
        assert_eq!(cfg["plan"], PLAN_PATH);
        assert_eq!(cfg["input"], "{{an_input}}", "a launch input stays for the launch's own pass");
    }

    fn template() -> TaskConfig {
        TaskConfig {
            excludes: Vec::new(),
            id: "unit".into(),
            enabled: None,
            description: None,
            display_name: None,
            depends_on: vec!["plan".into()],
            reads: Vec::new(),
            role_id: Some("crawler".into()),
            run_on: None,
            steps: vec![StepConfig {
                id: "unit-step".into(),
                kind: "procedural.noop".into(),
                enabled: None,
                config: json!({ "keep": "me" }),
                gate: None,
                extras: Default::default(),
            }],
            grow: None,
            extras: Default::default(),
        }
    }

    fn spec() -> GrowSpec {
        GrowSpec {
            from: "plan".into(),
            items: "units".into(),
            id: "{{item.id}}".into(),
            config: json!({ "unit": "{{item.id}}", "rule": "{{item.rule}}" }),
            extras: Default::default(),
        }
    }

    #[test]
    fn grows_one_copy_per_item_with_substituted_config() {
        let items = vec![
            json!({"id": "u-0001", "rule": "r-a"}),
            json!({"id": "u-0002", "rule": "r-b"}),
        ];
        let grown = grow_task(&template(), &spec(), &items, PLAN_PATH).unwrap();
        assert_eq!(grown.tasks.len(), 2);
        assert_eq!(grown.tasks[0].id, "unit-u-0001");
        assert_eq!(grown.tasks[1].id, "unit-u-0002");
        assert_eq!(grown.tasks[0].steps[0].id, "unit-step-u-0001");
        let cfg = &grown.tasks[0].steps[0].config;
        assert_eq!(cfg["unit"], json!("u-0001"));
        assert_eq!(cfg["rule"], json!("r-a"));
        assert_eq!(cfg["keep"], json!("me"), "the template's own config keys survive the merge");
        assert_eq!(cfg["grown_from"]["task"], json!("plan"));
        assert_eq!(cfg["grown_from"]["item"], json!("u-0001"));
        assert_eq!(cfg["grown_from"]["index"], json!(0));
        assert_eq!(grown.tasks[1].depends_on, vec!["plan".to_string()]);
        assert!(grown.tasks[1].grow.is_none(), "growth is one level, never recursive");
        assert_eq!(grown.provenance[1].index, 1);
    }

    #[test]
    fn a_number_field_keeps_its_json_type_in_config_and_stringifies_in_an_id() {
        let mut s = spec();
        s.id = "{{item.id}}-{{item.est_tokens}}".into();
        s.config = json!({ "est": "{{item.est_tokens}}", "mixed": "n={{item.est_tokens}}" });
        let items = vec![json!({"id": "u-1", "est_tokens": 1200})];
        let grown = grow_task(&template(), &s, &items, PLAN_PATH).unwrap();
        assert_eq!(grown.tasks[0].id, "unit-u-1-1200");
        let cfg = &grown.tasks[0].steps[0].config;
        assert_eq!(cfg["est"], json!(1200), "a whole-string placeholder keeps the number");
        assert_eq!(cfg["mixed"], json!("n=1200"), "an embedded placeholder renders into the string");
    }

    #[test]
    fn a_null_step_config_still_receives_the_grown_values() {
        let mut t = template();
        t.steps[0].config = json!(null);
        let items = vec![json!({"id": "u-1", "rule": "r"})];
        let grown = grow_task(&t, &spec(), &items, PLAN_PATH).unwrap();
        assert_eq!(grown.tasks[0].steps[0].config["unit"], json!("u-1"));
    }

    #[test]
    fn zero_items_grows_zero_tasks() {
        let grown = grow_task(&template(), &spec(), &[], PLAN_PATH).unwrap();
        assert!(grown.tasks.is_empty() && grown.provenance.is_empty());
    }

    #[test]
    fn a_missing_or_nested_item_field_is_an_error_naming_it() {
        let items = vec![json!({"id": "u-1"})];
        let err = grow_task(&template(), &spec(), &items, PLAN_PATH).unwrap_err().to_string();
        assert!(err.contains("item.rule"), "{err}");

        let items = vec![json!({"id": "u-1", "rule": {"nested": true}})];
        let err = grow_task(&template(), &spec(), &items, PLAN_PATH).unwrap_err().to_string();
        assert!(err.contains("an object"), "{err}");
    }

    #[test]
    fn items_from_artifact_names_the_file_and_the_key_when_the_shape_is_wrong() {
        let doc = json!({ "units": [1, 2], "totals": {} });
        assert_eq!(items_from_artifact(&doc, "units", "/p.json").unwrap().len(), 2);
        let err = items_from_artifact(&doc, "rules", "/p.json").unwrap_err().to_string();
        assert!(err.contains("/p.json") && err.contains("rules"), "{err}");
        let err = items_from_artifact(&doc, "totals", "/p.json").unwrap_err().to_string();
        assert!(err.contains("an object"), "{err}");
    }

    #[test]
    fn from_output_renders_the_producers_own_output_in_config_and_in_an_id() {
        let mut spec = spec();
        spec.config = json!({ "plan": "{{from.output}}", "note": "plan={{from.output}} unit={{item.id}}" });
        let items = vec![json!({"id": "u-1", "rule": "r-a"})];
        let grown = grow_task(&template(), &spec, &items, PLAN_PATH).unwrap();
        let cfg = &grown.tasks[0].steps[0].config;
        assert_eq!(cfg["plan"], json!(PLAN_PATH));
        assert_eq!(cfg["note"], json!(format!("plan={PLAN_PATH} unit=u-1")));
    }

    #[test]
    fn an_unknown_placeholder_namespace_survives_verbatim_for_a_later_pass() {
        let mut spec = spec();
        spec.config = json!({ "plan": "{{from.path}}", "note": "x={{from.path}} y" });
        let items = vec![json!({"id": "u-1", "rule": "r-a"})];
        let grown = grow_task(&template(), &spec, &items, PLAN_PATH).unwrap();
        let cfg = &grown.tasks[0].steps[0].config;
        assert_eq!(cfg["plan"], json!("{{from.path}}"), "left verbatim, not resolved or refused");
        assert_eq!(cfg["note"], json!("x={{from.path}} y"));
    }

    /// Why: #3741.
    #[test]
    fn grow_refuses_path_traversal_and_invalid_identifier_suffixes() {
        for bad in ["../escape", "a/b", "..", "a\\b", "has space", "Upper", "a.b"] {
            let items = vec![json!({"id": bad, "rule": "r-a"})];
            let err = grow_task(&template(), &spec(), &items, PLAN_PATH)
                .expect_err(&format!("suffix {bad:?} must be refused"))
                .to_string();
            assert!(err.contains("id suffix contains invalid char"), "bad={bad:?}: {err}");
        }
    }

    /// A suffix within the limit can still make an id over it. Why: #3741.
    #[test]
    fn grow_refuses_a_grown_task_or_step_id_over_the_length_limit() {
        let over = |template_id: &str, step_id: &str| {
            let mut t = template();
            t.id = template_id.to_string();
            t.steps[0].id = step_id.to_string();
            let items = vec![json!({"id": "s".repeat(100), "rule": "r-a"})];
            grow_task(&t, &spec(), &items, PLAN_PATH).map(|_| ()).map_err(|e| e.to_string())
        };
        assert_eq!(over("t", "s"), Ok(()));
        let task = over(&"t".repeat(100), "s").unwrap_err();
        assert!(task.contains("grown task id exceeds 128-char limit"), "{task}");
        let step = over("t", &"s".repeat(100)).unwrap_err();
        assert!(step.contains("grown step id exceeds 128-char limit"), "{step}");
    }
}
