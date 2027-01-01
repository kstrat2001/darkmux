//! (#2310) `{{<input-id>}}` substitution into step configs from a launch's collected inputs. An uncollected
//! optional input omits a whole-value key, refuses an embedded one; an undeclared name is refused before mint.

use super::MissionConfig;
use anyhow::{bail, Context, Result};
use darkmux_types::param_scalar::whole_placeholder;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// `declared` is the legal placeholder vocabulary; `collected` is what the launch gathered (`--input`/`--param`).
pub fn substitute_step_config(
    config: &Value,
    declared: &BTreeSet<String>,
    collected: &BTreeMap<String, Value>,
    what: &str,
) -> Result<Value> {
    Ok(substitute_value(config, declared, collected, what)?.unwrap_or(Value::Null))
}

/// `Ok(None)` means omit the key or drop the element: a whole-value placeholder naming an uncollected input.
fn substitute_value(
    value: &Value,
    declared: &BTreeSet<String>,
    collected: &BTreeMap<String, Value>,
    what: &str,
) -> Result<Option<Value>> {
    match value {
        Value::String(s) => {
            if let Some(name) = whole_placeholder(s) {
                check_declared(name, declared, what)?;
                Ok(collected.get(name).cloned())
            } else if s.contains("{{") {
                Ok(Some(Value::String(render_embedded(s, declared, collected, what)?)))
            } else {
                Ok(Some(value.clone()))
            }
        }
        Value::Array(items) => {
            // (#2310) Dropped, never `null`: the same "absent means not there" rule the object branch applies to a key.
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(substituted) = substitute_value(item, declared, collected, what)? {
                    out.push(substituted);
                }
            }
            Ok(Some(Value::Array(out)))
        }
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                if let Some(substituted) = substitute_value(v, declared, collected, what)? {
                    out.insert(k.clone(), substituted);
                }
                // An unset optional input's whole-placeholder value: the key is omitted, so a consumer sees "not present".
            }
            Ok(Some(Value::Object(out)))
        }
        other => Ok(Some(other.clone())),
    }
}

/// (#2310) An uncollected input reached embedded is refused, not rendered empty: that would silently shorten
/// the string (a path, most likely).
fn render_embedded(
    s: &str,
    declared: &BTreeSet<String>,
    collected: &BTreeMap<String, Value>,
    what: &str,
) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 2..];
        let close = after
            .find("}}")
            .with_context(|| format!("{what}: has an unclosed `{{{{` placeholder: `{s}`"))?;
        let name = after[..close].trim();
        check_declared(name, declared, what)?;
        match collected.get(name) {
            Some(v) => out.push_str(&scalar_to_string(v)),
            None => bail!(
                "{what}: names embedded placeholder `{{{{{name}}}}}` inside `{s}`, but input \
                 `{name}` is not set for this launch — an EMBEDDED placeholder cannot omit part \
                 of a string (rendering empty would silently shorten it); only a WHOLE-value \
                 placeholder (the field's entire value is `{{{{{name}}}}}` and nothing else) can \
                 be omitted. Supply `{name}`, or move the placeholder to its own field"
            ),
        }
        rest = &after[close + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn check_declared(name: &str, declared: &BTreeSet<String>, what: &str) -> Result<()> {
    if !declared.contains(name) {
        bail!(
            "{what}: names placeholder `{{{{{name}}}}}`, which is not a declared input of this \
             mission config{} — declared inputs: {}",
            grow_namespace_hint(name),
            if declared.is_empty() {
                "none".to_string()
            } else {
                declared.iter().cloned().collect::<Vec<_>>().join(", ")
            }
        );
    }
    Ok(())
}

/// (#2310) A placeholder that survived `grow.rs` but starts with `item.` or `from.` is likely a mistyped grow
/// reference, so the message names that namespace. Empty for anything else.
pub(crate) fn grow_namespace_hint(name: &str) -> &'static str {
    if name == "from.output" {
        // An exact match resolves inside grow.rs and never reaches here.
        ""
    } else if name.starts_with("from.") {
        " (this looks like a mistyped grow namespace: the only producer-output placeholder is `{{from.output}}`, valid only inside a grow template: its `grow.config` or one of its steps' `config`)"
    } else if name.starts_with("item.") {
        " (this looks like a mistyped grow namespace: `{{item.<field>}}` is valid only inside a grow template, in its `grow.config` or one of its steps' `config`, never in a task that does not grow)"
    } else {
        ""
    }
}

/// Test-only: a real launch leaves no literal `{{` in a minted step's config (#2310).
pub fn find_unsubstituted_braces(value: &Value, path: &str, out: &mut Vec<String>) {
    match value {
        Value::String(s) if s.contains("{{") => out.push(format!("{path}: `{s}`")),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                find_unsubstituted_braces(item, &format!("{path}[{i}]"), out);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                find_unsubstituted_braces(v, &format!("{path}.{k}"), out);
            }
        }
        _ => {}
    }
}

/// (#2310) Scans every step's `config` and every task's `grow.config`, the places substitution runs; `grow.id`
/// is grow's own namespace and is not scanned.
pub fn undeclared_placeholders(config: &MissionConfig) -> Vec<(String, String)> {
    let declared: BTreeSet<String> = config.inputs.iter().map(|i| i.name.clone()).collect();
    let mut out = Vec::new();
    for phase in &config.phases {
        for task in &phase.tasks {
            for step in &task.steps {
                collect_undeclared(&step.config, &declared, &format!("step `{}`", step.id), &mut out);
            }
            if let Some(grow) = &task.grow {
                collect_undeclared(
                    &grow.config,
                    &declared,
                    &format!("task `{}`'s grow.config", task.id),
                    &mut out,
                );
            }
        }
    }
    out
}

fn collect_undeclared(value: &Value, declared: &BTreeSet<String>, where_: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::String(s) => {
            for name in placeholder_names(s) {
                if name.starts_with("item.") || name == "from.output" {
                    continue;
                }
                if !declared.contains(&name) {
                    out.push((where_.to_string(), name));
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_undeclared(v, declared, where_, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_undeclared(v, declared, where_, out);
            }
        }
        _ => {}
    }
}

/// An unclosed `{{` is not reported here: the mint-time scan refuses a malformed placeholder.
fn placeholder_names(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find("{{") {
        let after = &rest[open + 2..];
        match after.find("}}") {
            Some(close) => {
                out.push(after[..close].trim().to_string());
                rest = &after[close + 2..];
            }
            None => break,
        }
    }
    out
}

/// (#2310) Run before `--dry-run` and before anything mints, so a typo is refused before a mission directory
/// exists or a grow phase's dispatches run.
pub fn check_placeholders_declared(config: &MissionConfig) -> Result<()> {
    let bad = undeclared_placeholders(config);
    if bad.is_empty() {
        return Ok(());
    }
    let declared: Vec<&str> = config.inputs.iter().map(|i| i.name.as_str()).collect();
    let lines: Vec<String> = bad
        .iter()
        .map(|(where_, name)| {
            format!("  {where_} names placeholder `{{{{{name}}}}}`{}", grow_namespace_hint(name))
        })
        .collect();
    bail!(
        "mission config \"{}\" has {} undeclared placeholder occurrence(s), refused before minting:\n{}\ndeclared inputs: {}",
        config.id,
        bad.len(),
        lines.join("\n"),
        if declared.is_empty() { "none".to_string() } else { declared.join(", ") }
    );
}

/// (#2310) Unfiltered by declared-ness: [`check_embedded_inputs_collected`] and `MissionConfig::validate` each
/// filter it their own way.
pub(crate) fn embedded_placeholders(config: &MissionConfig) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for phase in &config.phases {
        for task in &phase.tasks {
            for step in &task.steps {
                collect_embedded(&step.config, &format!("step `{}`", step.id), &mut out);
            }
            if let Some(grow) = &task.grow {
                collect_embedded(&grow.config, &format!("task `{}`'s grow.config", task.id), &mut out);
            }
        }
    }
    out
}

fn collect_embedded(value: &Value, where_: &str, out: &mut Vec<(String, String)>) {
    match value {
        Value::String(s) => {
            if whole_placeholder(s).is_some() {
                return;
            }
            for name in placeholder_names(s) {
                if name.starts_with("item.") || name == "from.output" {
                    continue;
                }
                out.push((where_.to_string(), name));
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_embedded(v, where_, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_embedded(v, where_, out);
            }
        }
        _ => {}
    }
}

/// (#2310) Same call site as [`check_placeholders_declared`], before `--dry-run` and any mint: otherwise only
/// `interpret` refused it, after a mission directory was minted.
pub fn check_embedded_inputs_collected(
    config: &MissionConfig,
    collected: &BTreeMap<String, Value>,
) -> Result<()> {
    let declared: BTreeSet<String> = config.inputs.iter().map(|i| i.name.clone()).collect();
    let bad: Vec<(String, String)> = embedded_placeholders(config)
        .into_iter()
        .filter(|(_, name)| declared.contains(name) && !collected.contains_key(name))
        .collect();
    if bad.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = bad
        .iter()
        .map(|(where_, name)| {
            format!(
                "  {where_} names embedded placeholder `{{{{{name}}}}}`, but input `{name}` is not \
                 set for this launch (declared optional, never supplied) — an embedded placeholder \
                 cannot omit part of a string the way a whole-value placeholder can"
            )
        })
        .collect();
    bail!(
        "mission config \"{}\" has {} embedded placeholder(s) naming an unset input, refused before minting:\n{}",
        config.id,
        bad.len(),
        lines.join("\n")
    );
}

/// A task that grows is skipped: its templates hold references only its items resolve, and each copy is
/// checked when it is minted.
pub fn check_resolved_step_configs(config: &MissionConfig, collected: &BTreeMap<String, Value>) -> Result<()> {
    let declared: BTreeSet<String> = config.inputs.iter().map(|i| i.name.clone()).collect();
    let mut resolved = Vec::new();
    for task in config.phases.iter().flat_map(|p| &p.tasks).filter(|t| t.grow.is_none()) {
        for step in &task.steps {
            let value = substitute_step_config(&step.config, &declared, collected, &format!("step `{}`", step.id))?;
            resolved.push((step.id.as_str(), step.kind.as_str(), value));
        }
    }
    crate::step_config::gate::check_resolved(resolved.iter().map(|(id, kind, value)| (*id, *kind, value)))
        .with_context(|| format!("mission config \"{}\"", config.id))
}

/// Every registry a step names by `config_path`. A grown copy's path that only its item resolves is not here:
/// that copy's own dispatch checks it. Why: #3771.
pub fn named_registries(config: &MissionConfig, collected: &BTreeMap<String, Value>) -> BTreeSet<String> {
    let declared: BTreeSet<String> = config.inputs.iter().map(|i| i.name.clone()).collect();
    let tasks = config.phases.iter().flat_map(|p| &p.tasks);
    tasks
        .flat_map(|t| t.steps.iter().filter_map(|s| registry_of(t, s)))
        .filter_map(|path| substitute_value(path, &declared, collected, "config_path").ok().flatten())
        .filter_map(|path| path.as_str().map(str::to_string))
        .collect()
}

/// `grow.config` is merged over the step's own.
fn registry_of<'a>(task: &'a super::TaskConfig, step: &'a super::StepConfig) -> Option<&'a Value> {
    let grown = task.grow.as_ref().and_then(|g| g.config.get("config_path"));
    grown.or_else(|| step.config.get("config_path"))
}

/// (#2384) The mirror of [`undeclared_placeholders`]: does every declared input have a reference.
pub fn referenced_placeholder_names(config: &MissionConfig) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for phase in &config.phases {
        for task in &phase.tasks {
            for step in &task.steps {
                collect_names(&step.config, &mut out);
            }
            if let Some(grow) = &task.grow {
                collect_names(&grow.config, &mut out);
                out.extend(placeholder_names(&grow.id));
            }
        }
    }
    out
}

fn collect_names(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(s) => out.extend(placeholder_names(s)),
        Value::Array(items) => items.iter().for_each(|v| collect_names(v, out)),
        Value::Object(map) => map.values().for_each(|v| collect_names(v, out)),
        _ => {}
    }
}

/// (#2384) `consumed_by_launcher` is passed in because a launcher reading an input by name in Rust is invisible
/// to a document scan, and why this is not a `validate` finding. An `ignored: true` input is exempt.
pub fn unreferenced_inputs(config: &MissionConfig, consumed_by_launcher: &[&str]) -> Vec<String> {
    let referenced = referenced_placeholder_names(config);
    config
        .inputs
        .iter()
        .filter(|i| i.ignored != Some(true))
        .filter(|i| !referenced.contains(&i.name))
        .filter(|i| !consumed_by_launcher.contains(&i.name.as_str()))
        .map(|i| i.name.clone())
        .collect()
}

/// (#2384) Supplied-only: a blanket refusal blocked launches over knobs the operator never touched.
/// `operator_supplied` is the pre-default set, so a defaulted inert input is not the operator's action (#2386).
pub fn check_supplied_inert_inputs(
    config: &MissionConfig,
    consumed_by_launcher: &[&str],
    operator_supplied: &BTreeSet<String>,
) -> Result<()> {
    let supplied: Vec<String> = unreferenced_inputs(config, consumed_by_launcher)
        .into_iter()
        .filter(|name| operator_supplied.contains(name))
        .collect();
    if supplied.is_empty() {
        return Ok(());
    }
    let lines: Vec<String> = supplied
        .iter()
        .map(|name| {
            format!(
                "  input `{name}` is declared but referenced by no step, so the value you \
                 supplied would change nothing about this run; mark it ignored \
                 (`\"ignored\": true` with an `ignored_reason`) if that is intended, or \
                 reference it as `{{{{{name}}}}}` in a step's config"
            )
        })
        .collect();
    bail!(
        "mission config \"{}\" was given {} input(s) nothing consumes, refused before minting:\n{}",
        config.id,
        supplied.len(),
        lines.join("\n")
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mission_config::{GrowSpec, PhaseConfig, StepConfig, TaskConfig};
    use serde_json::json;

    fn declared(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn whole_placeholder_substitutes_the_collected_value_verbatim() {
        let mut collected = BTreeMap::new();
        collected.insert("workspace".to_string(), json!("/tmp/ws.json"));
        let cfg = json!({"rule": "x", "workspace": "{{workspace}}"});
        let out = substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `s`").unwrap();
        assert_eq!(out, json!({"rule": "x", "workspace": "/tmp/ws.json"}));
    }

    #[test]
    fn a_declared_but_uncollected_whole_placeholder_omits_the_key() {
        let collected = BTreeMap::new();
        let cfg = json!({"rule": "x", "head_sha": "{{head_sha}}"});
        let out =
            substitute_step_config(&cfg, &declared(&["head_sha"]), &collected, "step `s`").unwrap();
        assert_eq!(out, json!({"rule": "x"}), "the key is gone, not an empty string");
    }

    #[test]
    fn an_embedded_placeholder_is_refused_when_uncollected() {
        let collected = BTreeMap::new();
        let cfg = json!({"note": "plan={{workspace}} done"});
        let err = substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `s`")
            .unwrap_err()
            .to_string();
        assert!(err.contains("workspace"), "{err}");
        assert!(err.contains("embedded"), "{err}");
    }

    #[test]
    fn an_embedded_placeholder_still_substitutes_when_collected() {
        let mut collected = BTreeMap::new();
        collected.insert("workspace".to_string(), json!("ws"));
        let cfg = json!({"note": "plan={{workspace}} done"});
        let out =
            substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `s`").unwrap();
        assert_eq!(out, json!({"note": "plan=ws done"}));
    }

    #[test]
    fn an_uncollected_whole_placeholder_array_element_is_dropped_not_null() {
        let mut collected = BTreeMap::new();
        collected.insert("a".to_string(), json!("A"));
        let cfg = json!({"list": ["{{a}}", "{{b}}", "x"]});
        let out = substitute_step_config(&cfg, &declared(&["a", "b"]), &collected, "step `s`").unwrap();
        assert_eq!(out, json!({"list": ["A", "x"]}), "no null in the middle");
    }

    #[test]
    fn an_undeclared_placeholder_is_refused_naming_the_step_and_placeholder() {
        let collected = BTreeMap::new();
        let cfg = json!({"rule": "{{bogus}}"});
        let err = substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `plan-step`")
            .unwrap_err()
            .to_string();
        assert!(err.contains("plan-step"), "{err}");
        assert!(err.contains("bogus"), "{err}");
        assert!(err.contains("workspace"), "{err}");
    }

    #[test]
    fn a_from_dot_typo_names_the_grow_namespace_not_the_declared_inputs() {
        let collected = BTreeMap::new();
        let cfg = json!({"plan": "{{from.typo}}"});
        let err = substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `unit-step`")
            .unwrap_err()
            .to_string();
        assert!(err.contains("from.typo"), "{err}");
        assert!(err.contains("from.output"), "{err}");
        assert!(err.contains("grow"), "{err}");
    }

    #[test]
    fn an_item_dot_typo_in_a_static_step_names_the_grow_namespace() {
        let collected = BTreeMap::new();
        let cfg = json!({"plan": "{{item.rule}}"});
        let err = substitute_step_config(&cfg, &declared(&["workspace"]), &collected, "step `plan-step`")
            .unwrap_err()
            .to_string();
        assert!(err.contains("item.rule"), "{err}");
        assert!(err.contains("grow.config"), "{err}");
    }

    #[test]
    fn nested_objects_and_arrays_substitute_recursively() {
        let mut collected = BTreeMap::new();
        collected.insert("a".to_string(), json!("A"));
        let cfg = json!({"outer": {"inner": ["{{a}}", "x"]}});
        let out = substitute_step_config(&cfg, &declared(&["a"]), &collected, "step `s`").unwrap();
        assert_eq!(out, json!({"outer": {"inner": ["A", "x"]}}));
    }

    #[test]
    fn find_unsubstituted_braces_reports_the_path() {
        let cfg = json!({"a": {"b": "{{oops}}"}});
        let mut found = Vec::new();
        find_unsubstituted_braces(&cfg, "config", &mut found);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("config.a.b"), "{}", found[0]);
        assert!(found[0].contains("oops"), "{}", found[0]);
    }


    fn minimal_config(phases: Vec<PhaseConfig>) -> MissionConfig {
        MissionConfig {
            id: "test-config".to_string(),
            name: "Test".to_string(),
            description: None,
            schema_version: None,
            inputs: vec![crate::mission_config::MissionInput {
                name: "workspace".to_string(),
                description: None,
                required: Some(true),
                default: None,
                ignored: None,
                ignored_reason: None,
                whole_number: None,
                extras: BTreeMap::new(),
            }],
            phases,
            outcome_from: None,
            cmd: None,
            source_input: None,
            ticket: None,
            extras: BTreeMap::new(),
        }
    }

    fn step(id: &str, kind: &str, config: Value) -> StepConfig {
        StepConfig { id: id.to_string(), kind: kind.to_string(), enabled: None, config, gate: None, extras: BTreeMap::new() }
    }

    fn task(id: &str, steps: Vec<StepConfig>) -> TaskConfig {
        TaskConfig {
            excludes: Vec::new(),
            id: id.to_string(),
            enabled: None,
            description: None,
            display_name: None,
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            run_on: None,
            steps,
            grow: None,
            extras: BTreeMap::new(),
        }
    }

    #[test]
    fn a_clean_document_passes_the_placeholder_check() {
        let cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("s", "k", json!({"workspace": "{{workspace}}"}))])],
            extras: BTreeMap::new(),
        }]);
        assert!(check_placeholders_declared(&cfg).is_ok());
    }

    #[test]
    fn a_static_step_typo_is_refused_naming_the_step_and_placeholder() {
        let cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("s", "k", json!({"intent_file": "{{intent_fle}}"}))])],
            extras: BTreeMap::new(),
        }]);
        let err = check_placeholders_declared(&cfg).unwrap_err().to_string();
        assert!(err.contains("step `s`"), "{err}");
        assert!(err.contains("intent_fle"), "{err}");
    }

    #[test]
    fn a_grow_config_typo_is_refused_before_any_phase_runs() {
        let mut t = task("t", vec![step("s", "k", json!({}))]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: json!({"intent_file": "{{intent_fle}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![t],
            extras: BTreeMap::new(),
        }]);
        let err = check_placeholders_declared(&cfg).unwrap_err().to_string();
        assert!(err.contains("grow.config"), "{err}");
        assert!(err.contains("intent_fle"), "{err}");
    }

    #[test]
    fn grow_namespace_placeholders_in_grow_config_are_never_flagged() {
        let mut t = task("t", vec![step("s", "k", json!({}))]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: json!({"plan": "{{from.output}}", "unit": "{{item.id}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![t],
            extras: BTreeMap::new(),
        }]);
        assert!(check_placeholders_declared(&cfg).is_ok());
    }


    fn config_with_optional_tag(phases: Vec<PhaseConfig>) -> MissionConfig {
        let mut cfg = minimal_config(phases);
        cfg.inputs.push(crate::mission_config::MissionInput {
            name: "tag".to_string(),
            description: None,
            required: Some(false),
            default: None,
            ignored: None,
            ignored_reason: None,
            whole_number: None,
            extras: BTreeMap::new(),
        });
        cfg
    }

    #[test]
    fn an_embedded_placeholder_naming_an_uncollected_optional_input_is_refused() {
        let cfg = config_with_optional_tag(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"label": "run-{{tag}}"}))])],
            extras: BTreeMap::new(),
        }]);
        let collected: BTreeMap<String, Value> =
            [("workspace".to_string(), json!("/tmp/ws.json"))].into_iter().collect();
        let err = check_embedded_inputs_collected(&cfg, &collected).unwrap_err().to_string();
        assert!(err.contains("t-step"), "{err}");
        assert!(err.contains("tag"), "{err}");
    }

    #[test]
    fn an_embedded_placeholder_naming_a_collected_optional_input_is_fine() {
        let cfg = config_with_optional_tag(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"label": "run-{{tag}}"}))])],
            extras: BTreeMap::new(),
        }]);
        let collected: BTreeMap<String, Value> = [
            ("workspace".to_string(), json!("/tmp/ws.json")),
            ("tag".to_string(), json!("nightly")),
        ]
        .into_iter()
        .collect();
        assert!(check_embedded_inputs_collected(&cfg, &collected).is_ok());
    }

    #[test]
    fn a_whole_value_placeholder_for_an_uncollected_optional_input_is_never_flagged_here() {
        let cfg = config_with_optional_tag(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"tag": "{{tag}}"}))])],
            extras: BTreeMap::new(),
        }]);
        let collected: BTreeMap<String, Value> =
            [("workspace".to_string(), json!("/tmp/ws.json"))].into_iter().collect();
        assert!(check_embedded_inputs_collected(&cfg, &collected).is_ok());
    }

    #[test]
    fn an_embedded_placeholder_naming_an_uncollected_optional_input_in_grow_config_is_refused() {
        let mut t = task("t", vec![step("t-step", "k", json!({}))]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: json!({"label": "run-{{tag}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = config_with_optional_tag(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![t],
            extras: BTreeMap::new(),
        }]);
        let collected: BTreeMap<String, Value> =
            [("workspace".to_string(), json!("/tmp/ws.json"))].into_iter().collect();
        let err = check_embedded_inputs_collected(&cfg, &collected).unwrap_err().to_string();
        assert!(err.contains("grow.config"), "{err}");
        assert!(err.contains("tag"), "{err}");
    }

    #[test]
    fn a_declared_input_no_step_references_is_refused_by_name() {
        let mut cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"workspace": "{{workspace}}"}))])],
            extras: BTreeMap::new(),
        }]);
        cfg.inputs.push(crate::mission_config::MissionInput {
            name: "review-probe-high".to_string(),
            description: None,
            required: None,
            default: None,
            ignored: None,
            ignored_reason: None,
            whole_number: None,
            extras: BTreeMap::new(),
        });
        assert_eq!(
            unreferenced_inputs(&cfg, &[]),
            vec!["review-probe-high".to_string()],
            "the inert knob is named"
        );
        assert!(check_supplied_inert_inputs(&cfg, &[], &BTreeSet::new()).is_ok());
        let supplied: BTreeSet<String> = ["review-probe-high".to_string()].into_iter().collect();
        let err = check_supplied_inert_inputs(&cfg, &[], &supplied).unwrap_err().to_string();
        assert!(err.contains("review-probe-high"), "{err}");
        assert!(err.contains("would change nothing about this run"), "{err}");
        assert!(err.contains("ignored"), "the remedy names the escape hatch: {err}");
    }

    #[test]
    fn an_ignored_input_no_step_references_is_clean() {
        let mut cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"workspace": "{{workspace}}"}))])],
            extras: BTreeMap::new(),
        }]);
        cfg.inputs.push(crate::mission_config::MissionInput {
            name: "bundler".to_string(),
            description: None,
            required: None,
            default: None,
            ignored: Some(true),
            ignored_reason: Some("review-v2 has no external bundler".to_string()),
            whole_number: None,
            extras: BTreeMap::new(),
        });
        assert!(unreferenced_inputs(&cfg, &[]).is_empty());
    }

    #[test]
    fn an_input_the_launcher_consumes_itself_is_clean() {
        let mut cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![task("t", vec![step("t-step", "k", json!({"workspace": "{{workspace}}"}))])],
            extras: BTreeMap::new(),
        }]);
        cfg.inputs.push(crate::mission_config::MissionInput {
            name: "dry_run".to_string(),
            description: None,
            required: None,
            default: None,
            ignored: None,
            ignored_reason: None,
            whole_number: None,
            extras: BTreeMap::new(),
        });
        let supplied: BTreeSet<String> = ["dry_run".to_string()].into_iter().collect();
        assert!(check_supplied_inert_inputs(&cfg, &["dry_run"], &supplied).is_ok());
        assert_eq!(unreferenced_inputs(&cfg, &[]), vec!["dry_run".to_string()], "and it IS caught without the allowance");
    }

    #[test]
    fn a_reference_from_a_grow_template_counts_as_a_reference() {
        let mut t = task("t", vec![step("t-step", "k", json!({}))]);
        t.grow = Some(GrowSpec {
            from: "other".to_string(),
            items: "units".to_string(),
            id: "{{item.id}}".to_string(),
            config: json!({"workspace": "{{workspace}}"}),
            extras: BTreeMap::new(),
        });
        let cfg = minimal_config(vec![PhaseConfig {
            id: "p".to_string(),
            display_name: None,
            description: None,
            enabled: None,
            tasks: vec![t],
            extras: BTreeMap::new(),
        }]);
        assert!(unreferenced_inputs(&cfg, &[]).is_empty());
    }
}
