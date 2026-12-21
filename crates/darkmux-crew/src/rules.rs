//! (#1959) Rule registry: a named, searchable property bound to files by glob, embedded from `templates/builtin/rules/`;
//! a user rule sharing an id merges over it field by field. `scope` (tree/diff) is not `applies_to`, which holds globs.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Rules compiled into the binary: `(id, json)` pairs, verbatim file contents.
pub(crate) const EMBEDDED_RULES: &[(&str, &str)] = &[
    (
        "swallowed-error",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/rules/swallowed-error.json"
        )),
    ),
    (
        "doc-contradicts-code",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/rules/doc-contradicts-code.json"
        )),
    ),
    (
        "stale-consumer",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/rules/stale-consumer.json"
        )),
    ),
    (
        // (#2206) Compound conditions are common, so a zero here means the model is blind, not that the corpus is clean.
        "unnamed-predicate",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/rules/unnamed-predicate.json"
        )),
    ),
    // (#2310) The review rules catalog v1: diff-scoped, each with its own `confirm` form.
    (
        "intent-vs-diff",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/rules/intent-vs-diff.json")),
    ),
    (
        "existing-solution",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/rules/existing-solution.json")),
    ),
    (
        "shared-symbol-callers",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../templates/builtin/rules/shared-symbol-callers.json"
        )),
    ),
    (
        "union-vs-enum",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/rules/union-vs-enum.json")),
    ),
    (
        "test-gap",
        include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/rules/test-gap.json")),
    ),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    Site,
    Read,
    Edge,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EdgeRuleConfig {
    pub ecosystem: String,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// (#2310) Which mission shape a rule runs under: `["tree"]`, `["diff"]`, or both. Absent or empty reads as both
/// (`Rule::scope_or_default`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleScope {
    Tree,
    Diff,
}

/// (#2310) How a review confirms this rule's finding: a gated patch (`Mod`, the default), a `search` recipe's
/// instance list, or a `compare` question with candidates attached, so the model never guesses the form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConfirmForm {
    #[default]
    Mod,
    Search,
    Question,
}

/// (#2310) The literal recipe a `confirm: "search"` rule declares: patterns the unit's `search` tool runs one at a
/// time over `path`. Lenient on read, like [`Rule`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SearchRecipe {
    /// Literal substrings the unit's `search` tool runs, one call per
    /// pattern, verbatim — not compiled or interpreted here.
    #[serde(default)]
    pub patterns: Vec<String>,
    /// Where to run the recipe, relative to the tree root. Absent means
    /// the whole tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// A short note on what the results mean, injected into the unit's prompt beside the pattern list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

/// One rule, shaped like the built-in files in `templates/builtin/rules/*.json`. Lenient on read: only `id`/`kind`
/// are required.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Rule {
    pub id: String,
    /// (#3035) Data-shape version of this file (`RULE_SCHEMA_VERSION`). Absent is accepted; a newer value is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<String>,
    pub kind: RuleKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub applies_to: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    /// `site`-kind only: mechanical regexes that narrow the tree before the
    /// model ever sees it.
    #[serde(default)]
    pub prefilter: Vec<String>,
    /// `site`/`edge`-kind: lines of context on each side of a hit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<usize>,
    /// `read`-kind: max tokens per chunk (default 12000, applied by
    /// `crate::crawl::plan` when absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunk_tokens: Option<usize>,
    /// `edge`-kind only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge: Option<EdgeRuleConfig>,
    #[serde(rename = "match", default, skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_match: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why_hint: Option<String>,
    /// (#2310) Which mission shapes this rule runs under; read it through [`Rule::scope_or_default`], never directly.
    #[serde(default)]
    pub scope: Vec<RuleScope>,
    /// (#2310) Which confirmation form this rule uses (see [`ConfirmForm`]); defaults to `Mod`.
    #[serde(default)]
    pub confirm: ConfirmForm,
    /// (#2310) The recipe a `confirm: "search"` rule runs; without one the rule is a thin-rule warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchRecipe>,
    /// (#2310) The bounded, single-inference question a `confirm: "question"` rule asks; without one, a thin-rule warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare: Option<String>,
    #[serde(flatten)]
    #[schemars(skip)]
    pub extras: BTreeMap<String, serde_json::Value>,
}

pub const DEFAULT_READ_CHUNK_TOKENS: usize = 12_000;
pub const DEFAULT_WINDOW: usize = 30;

impl Rule {
    pub fn chunk_tokens_or_default(&self) -> usize {
        self.chunk_tokens.unwrap_or(DEFAULT_READ_CHUNK_TOKENS)
    }
    pub fn window_or_default(&self) -> usize {
        self.window.unwrap_or(DEFAULT_WINDOW)
    }
    /// (#2310) An empty `scope` reads as both: the one place callers ask whether a rule applies.
    pub fn scope_or_default(&self) -> &[RuleScope] {
        const BOTH: [RuleScope; 2] = [RuleScope::Tree, RuleScope::Diff];
        if self.scope.is_empty() {
            &BOTH
        } else {
            &self.scope
        }
    }
    /// Whether this rule runs under `scope` (`Tree` for a crawl, `Diff` for a review); the planner filters by it (#2310).
    pub fn applies_to_scope(&self, scope: RuleScope) -> bool {
        self.scope_or_default().contains(&scope)
    }
}

/// (#2298) A rule id is also a file name (`<mission>/plan/<rule>.json`): one path segment, no separators, no leading dot.
pub fn is_safe_rule_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('.')
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// What [`is_safe_rule_id`] requires, for a message naming a refused id.
pub const SAFE_RULE_ID_SHAPE: &str =
    "it must be non-empty, <= 128 chars, never start with `.`, and hold only ascii alphanumerics, `-`, `_`, or `.`";

/// The first `+`-joined part of `dir` that is not a safe path component: the one place a rule id is judged as a path.
pub fn first_unsafe_rule_part(dir: &str) -> Option<&str> {
    dir.split('+').find(|part| !is_safe_rule_id(part))
}

/// (#2298, #2297) Only the regex-list `prefilter` shape is built; the reserved `{"command": ...}` shape is refused by
/// name at load, never read as an empty list. Returns the refusal message.
fn unsupported_prefilter_shape(raw: &serde_json::Value, id: &str) -> Option<String> {
    let pf = raw.get("prefilter")?;
    let reserved = |v: &serde_json::Value| v.is_object() && v.get("command").is_some();
    if reserved(pf) || pf.as_array().is_some_and(|a| a.iter().any(reserved)) {
        return Some(format!(
            "rule '{id}' declares a `prefilter` of the `{{\"command\": ...}}` shape — a tool-backed \
             site producer (SARIF/JSON) is reserved by #2297 and not implemented yet; only a list \
             of regex strings is supported — skipped"
        ));
    }
    None
}

pub fn load_all(user_dir: Option<&Path>) -> (BTreeMap<String, Rule>, Vec<String>) {
    let mut map = BTreeMap::new();
    let mut warnings = Vec::new();

    for (id, json) in EMBEDDED_RULES {
        if let Some(msg) = serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|raw| unsupported_prefilter_shape(&raw, id))
        {
            warnings.push(msg);
            continue;
        }
        match serde_json::from_str::<Rule>(json) {
            Ok(r) => {
                map.insert((*id).to_string(), r);
            }
            Err(e) => warnings.push(format!(
                "embedded rule '{id}' failed to parse ({e}) — this is a darkmux bug"
            )),
        }
    }

    if let Some(dir) = user_dir {
        if let Ok(entries) = fs::read_dir(dir) {
            let mut paths: Vec<_> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for path in paths {
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                match fs::read_to_string(&path) {
                    Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                        Ok(override_value) => {
                            let Some(id) = override_value.get("id").and_then(|v| v.as_str()) else {
                                warnings.push(format!(
                                    "user rule {} has no `id` field — skipped",
                                    path.display()
                                ));
                                continue;
                            };
                            let id = id.to_string();
                            // A user file sharing an id merges over it, only its named fields changing (#1959); a new id starts from empty.
                            let base = map
                                .get(&id)
                                .and_then(|r| serde_json::to_value(r).ok())
                                .unwrap_or_else(|| serde_json::json!({}));
                            let merged = merge_json_object_shallow(base, override_value);
                            if let Some(msg) = unsupported_prefilter_shape(&merged, &id) {
                                warnings.push(format!("user rule {}: {msg}", path.display()));
                                continue;
                            }
                            match serde_json::from_value::<Rule>(merged) {
                                Ok(r) => {
                                    map.insert(id, r);
                                }
                                Err(e) => warnings.push(format!(
                                    "user rule {} failed to parse ({e}) — skipped",
                                    path.display()
                                )),
                            }
                        }
                        Err(e) => warnings.push(format!(
                            "user rule {} failed to parse ({e}) — skipped",
                            path.display()
                        )),
                    },
                    Err(e) => warnings.push(format!(
                        "user rule {} could not be read ({e}) — skipped",
                        path.display()
                    )),
                }
            }
        }
    }

    (map, warnings)
}

/// Shallow merge: each key `patch` names replaces `base`'s wholesale (arrays too), others survive (#1959).
/// `patch` wins outright when either side is not an object.
fn merge_json_object_shallow(base: serde_json::Value, patch: serde_json::Value) -> serde_json::Value {
    match (base, patch) {
        (serde_json::Value::Object(mut base_map), serde_json::Value::Object(patch_map)) => {
            for (k, v) in patch_map {
                base_map.insert(k, v);
            }
            serde_json::Value::Object(base_map)
        }
        (_, patch) => patch,
    }
}

/// (#2310) The one place every thin-rule check lives, shared by `warn_on_thin_rules` and doctor's `build_rules_check`.
/// The `applies_to`/`prefilter` checks apply only under tree scope: for a diff rule, empty means everything.
pub fn thin_rule_warnings(rule: &Rule) -> Vec<String> {
    let mut warnings = Vec::new();
    let tree_scoped = rule.applies_to_scope(RuleScope::Tree);
    if tree_scoped && matches!(rule.kind, RuleKind::Site | RuleKind::Read) && rule.applies_to.is_empty() {
        warnings.push(format!(
            "rule '{}' has an empty `applies_to` — it will never match any file",
            rule.id
        ));
    }
    if tree_scoped && rule.kind == RuleKind::Site && rule.prefilter.is_empty() {
        warnings.push(format!(
            "rule '{}' is a `site` rule with an empty `prefilter` — it will never produce a site",
            rule.id
        ));
    }
    if rule.confirm == ConfirmForm::Search && rule.search.is_none() {
        warnings.push(format!(
            "rule '{}' declares `confirm: \"search\"` but has no `search` recipe — it will never enumerate anything",
            rule.id
        ));
    }
    if rule.confirm == ConfirmForm::Question && rule.compare.is_none() {
        warnings.push(format!(
            "rule '{}' declares `confirm: \"question\"` but has no `compare` question — it has nothing to ask",
            rule.id
        ));
    }
    warnings
}

fn warn_on_thin_rules(resolved: &[Rule], warnings: &mut Vec<String>) {
    for rule in resolved {
        warnings.extend(thin_rule_warnings(rule));
    }
}

/// Resolve a manifest's rule ids against the registry; an unknown id errors, listing every known id.
pub fn resolve(ids: &[String], user_dir: Option<&Path>) -> Result<(Vec<Rule>, Vec<String>)> {
    let (map, mut warnings) = load_all(user_dir);
    let mut out = Vec::new();
    for id in ids {
        match map.get(id) {
            Some(r) => out.push(r.clone()),
            None => {
                let mut known: Vec<&str> = map.keys().map(|s| s.as_str()).collect();
                known.sort();
                // (#2298) A rule that failed to load is "not found" here too, with its load warning as the reason.
                let why: String = warnings
                    .iter()
                    .filter(|w| w.contains(&format!("'{id}'")) || w.contains(&format!("{id}.json")))
                    .map(|w| format!("\n  because: {w}"))
                    .collect();
                bail!(
                    "rule '{id}' not found — known rules: {}{why}",
                    if known.is_empty() {
                        "(none)".to_string()
                    } else {
                        known.join(", ")
                    }
                );
            }
        }
    }
    warn_on_thin_rules(&out, &mut warnings);
    Ok((out, warnings))
}

/// The `<darkmux root>/rules` user tier.
pub fn user_rules_dir() -> std::path::PathBuf {
    darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root.join("rules")
}

/// `resolve` against the real [`user_rules_dir`].
pub fn resolve_default(ids: &[String]) -> Result<(Vec<Rule>, Vec<String>)> {
    resolve(ids, Some(&user_rules_dir()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn embedded_rules_all_parse() {
        let (map, warnings) = load_all(None);
        assert!(warnings.is_empty(), "{warnings:?}");
        // (#2310) 4 crawl rules + 5 review-catalog rules.
        assert_eq!(map.len(), 9, "{:?}", map.keys().collect::<Vec<_>>());
        assert_eq!(map["swallowed-error"].kind, RuleKind::Site);
        assert_eq!(map["doc-contradicts-code"].kind, RuleKind::Read);
        assert_eq!(map["stale-consumer"].kind, RuleKind::Edge);
        assert_eq!(
            map["stale-consumer"].edge.as_ref().unwrap().ecosystem,
            "npm"
        );
        assert!(!map["swallowed-error"].prefilter.is_empty());
        // (#2206) Site-shaped and judgment-shaped: a prefilter, prose `match`/`no_match`, and a `why_hint` demanding a signature.
        let up = &map["unnamed-predicate"];
        assert_eq!(up.kind, RuleKind::Site);
        assert_eq!(up.prefilter.len(), 3, "{:?}", up.prefilter);
        assert_eq!(up.window, Some(40));
        assert!(up.matches.as_deref().unwrap_or("").contains("THREE OR MORE operands"));
        assert!(up.no_match.as_deref().unwrap_or("").contains("null guard"));
        assert!(up.why_hint.as_deref().unwrap_or("").contains("SIGNATURE"));
        assert!(up.exclude.iter().any(|g| g.contains("*.test.")), "tests are excluded: {:?}", up.exclude);
    }

    #[test]
    fn resolve_known_ids_in_order() {
        let (rules, _) = resolve(
            &[
                "stale-consumer".to_string(),
                "swallowed-error".to_string(),
            ],
            None,
        )
        .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].id, "stale-consumer");
        assert_eq!(rules[1].id, "swallowed-error");
    }

    #[test]
    fn resolve_unknown_id_errors_loudly_listing_known() {
        let err = resolve(&["not-a-real-rule".to_string()], None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not-a-real-rule"), "{msg}");
        assert!(msg.contains("swallowed-error"), "{msg}");
        assert!(msg.contains("doc-contradicts-code"), "{msg}");
        assert!(msg.contains("stale-consumer"), "{msg}");
        assert!(msg.contains("unnamed-predicate"), "{msg}");
    }

    #[test]
    fn a_command_shaped_prefilter_is_refused_by_name_not_parsed_as_empty() {
        let dir = TempDir::new().unwrap();
        for (file, prefilter) in [
            ("obj.json", serde_json::json!({"command": "semgrep --config p/ts --sarif"})),
            ("mixed.json", serde_json::json!(["\\bif\\b", {"command": "ast-grep --json"}])),
        ] {
            fs::write(
                dir.path().join(file),
                serde_json::json!({
                    "id": format!("tool-{file}"), "kind": "site", "applies_to": ["**/*.ts"], "prefilter": prefilter
                })
                .to_string(),
            )
            .unwrap();
        }
        let (map, warnings) = load_all(Some(dir.path()));
        assert!(!map.contains_key("tool-obj.json") && !map.contains_key("tool-mixed.json"), "{map:?}");
        let named: Vec<&String> = warnings.iter().filter(|w| w.contains("#2297") && w.contains("command")).collect();
        assert_eq!(named.len(), 2, "each refusal names the reserved shape and the issue: {warnings:?}");
    }

    #[test]
    fn a_rule_refused_at_load_names_the_reason_when_resolved() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("tool-rule.json"),
            serde_json::json!({
                "id": "tool-rule", "kind": "site", "applies_to": ["**/*.ts"],
                "prefilter": {"command": "semgrep --sarif"}
            })
            .to_string(),
        )
        .unwrap();
        let err = resolve(&["tool-rule".to_string()], Some(dir.path())).unwrap_err();
        let msg = format!("{err}");
        assert!(msg.contains("not found"), "{msg}");
        assert!(msg.contains("#2297") && msg.contains("command"), "the load refusal is the reason: {msg}");
    }

    #[test]
    fn rule_ids_usable_as_file_names() {
        for ok in ["unnamed-predicate", "swallowed_error", "r.1"] {
            assert!(is_safe_rule_id(ok), "{ok}");
        }
        for bad in ["", ".hidden", "a/b", "a b", "..", "a\\b"] {
            assert!(!is_safe_rule_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn user_tier_override_merges_named_fields_over_the_embedded_rule() {
        let dir = TempDir::new().unwrap();
        let override_json = serde_json::json!({
            "id": "swallowed-error",
            "kind": "site",
            "title": "operator override",
            "window": 5
        });
        fs::write(
            dir.path().join("swallowed-error.json"),
            override_json.to_string(),
        )
        .unwrap();

        let (map, warnings) = load_all(Some(dir.path()));
        assert!(warnings.is_empty(), "{warnings:?}");
        let merged = &map["swallowed-error"];
        assert_eq!(merged.title.as_deref(), Some("operator override"));
        assert_eq!(merged.window, Some(5));
        // Everything the override did not name survived from the embedded rule (#1959).
        let (embedded, _) = load_all(None);
        assert_eq!(merged.applies_to, embedded["swallowed-error"].applies_to);
        assert!(!merged.prefilter.is_empty(), "{merged:?}");
        assert_eq!(merged.prefilter, embedded["swallowed-error"].prefilter);
    }

    #[test]
    fn user_tier_override_array_field_replaces_rather_than_concatenates() {
        let dir = TempDir::new().unwrap();
        let override_json = serde_json::json!({
            "id": "swallowed-error",
            "kind": "site",
            "applies_to": ["**/*.custom"]
        });
        fs::write(
            dir.path().join("swallowed-error.json"),
            override_json.to_string(),
        )
        .unwrap();

        let (map, _) = load_all(Some(dir.path()));
        // Replaced, not appended to the embedded rule's own applies_to.
        assert_eq!(
            map["swallowed-error"].applies_to,
            vec!["**/*.custom".to_string()]
        );
    }

    #[test]
    fn malformed_user_rule_file_is_a_warning_not_a_crash() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("broken.json"), "{ not json").unwrap();

        let (map, warnings) = load_all(Some(dir.path()));
        // Embedded rules are still all present.
        assert_eq!(map.len(), 9);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("broken.json"), "{warnings:?}");
    }

    #[test]
    fn resolve_warns_on_empty_applies_to_and_empty_site_prefilter() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("thin-site.json"),
            serde_json::json!({"id": "thin-site", "kind": "site"}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("thin-read.json"),
            serde_json::json!({"id": "thin-read", "kind": "read", "applies_to": ["**/*.ts"]})
                .to_string(),
        )
        .unwrap();

        let (rules, warnings) = resolve(
            &["thin-site".to_string(), "thin-read".to_string()],
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(rules.len(), 2);

        // thin-site: empty applies_to AND empty prefilter -> two warnings.
        assert!(
            warnings.iter().any(|w| w.contains("thin-site") && w.contains("applies_to")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("thin-site") && w.contains("prefilter")),
            "{warnings:?}"
        );
        // thin-read: applies_to is populated, so no applies_to warning for it.
        assert!(
            !warnings.iter().any(|w| w.contains("thin-read")),
            "{warnings:?}"
        );
    }

    #[test]
    fn resolve_does_not_warn_on_an_empty_applies_to_or_prefilter_for_a_diff_only_rule() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("diff-only-thin.json"),
            serde_json::json!({"id": "diff-only-thin", "kind": "site", "scope": ["diff"]}).to_string(),
        )
        .unwrap();

        let (rules, warnings) = resolve(&["diff-only-thin".to_string()], Some(dir.path())).unwrap();
        assert_eq!(rules.len(), 1);
        assert!(
            warnings.is_empty(),
            "a diff-only rule's empty applies_to/prefilter is deliberate, not thin: {warnings:?}"
        );
    }

    #[test]
    fn user_tier_adds_a_new_rule_id() {
        let dir = TempDir::new().unwrap();
        let new_rule = serde_json::json!({
            "id": "custom-rule",
            "kind": "read",
            "applies_to": ["**/*.py"]
        });
        fs::write(dir.path().join("custom-rule.json"), new_rule.to_string()).unwrap();

        let (rules, _) = resolve(&["custom-rule".to_string()], Some(dir.path())).unwrap();
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].kind, RuleKind::Read);
    }

    // #2310: scope / confirm / search / compare.

    #[test]
    fn an_absent_scope_reads_as_both_tree_and_diff() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("no-scope.json"),
            serde_json::json!({"id": "no-scope", "kind": "site"}).to_string(),
        )
        .unwrap();
        let (rules, _) = resolve(&["no-scope".to_string()], Some(dir.path())).unwrap();
        assert_eq!(rules[0].scope, Vec::<RuleScope>::new(), "the wire field itself stays empty");
        assert_eq!(rules[0].scope_or_default(), &[RuleScope::Tree, RuleScope::Diff]);
        assert!(rules[0].applies_to_scope(RuleScope::Tree));
        assert!(rules[0].applies_to_scope(RuleScope::Diff));
    }

    #[test]
    fn an_explicit_single_element_scope_excludes_the_other() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("diff-only.json"),
            serde_json::json!({"id": "diff-only", "kind": "site", "scope": ["diff"]}).to_string(),
        )
        .unwrap();
        let (rules, _) = resolve(&["diff-only".to_string()], Some(dir.path())).unwrap();
        assert!(!rules[0].applies_to_scope(RuleScope::Tree));
        assert!(rules[0].applies_to_scope(RuleScope::Diff));
    }

    #[test]
    fn an_absent_confirm_defaults_to_mod() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("no-confirm.json"),
            serde_json::json!({
                "id": "no-confirm", "kind": "site", "applies_to": ["**/*.rs"], "prefilter": ["x"]
            })
            .to_string(),
        )
        .unwrap();
        let (rules, warnings) = resolve(&["no-confirm".to_string()], Some(dir.path())).unwrap();
        assert_eq!(rules[0].confirm, ConfirmForm::Mod);
        assert!(
            !warnings.iter().any(|w| w.contains("no-confirm")),
            "a mod-confirm rule with no search/compare gets no thin-rule warning \
             (`applies_to`/`prefilter` are populated so those unrelated thin-rule checks stay \
             quiet too): {warnings:?}"
        );
    }

    #[test]
    fn an_unrecognized_confirm_value_fails_to_parse_loudly() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("bad-confirm.json"),
            serde_json::json!({"id": "bad-confirm", "kind": "site", "confirm": "vibes"}).to_string(),
        )
        .unwrap();
        let (map, warnings) = load_all(Some(dir.path()));
        assert!(!map.contains_key("bad-confirm"), "{map:?}");
        assert!(
            warnings.iter().any(|w| w.contains("bad-confirm") && w.contains("failed to parse")),
            "an invalid confirm value is a loud, named warning, not a silent default: {warnings:?}"
        );
    }

    #[test]
    fn search_confirm_with_no_recipe_warns_and_question_confirm_with_no_compare_warns() {
        // (#2310) `applies_to`/`prefilter` are populated so the unrelated checks stay quiet, and the id `thin-alpha` shares
        // no substring with any check's wording, so only the recipe check can satisfy the assertion.
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("thin-alpha.json"),
            serde_json::json!({
                "id": "thin-alpha", "kind": "site", "confirm": "search",
                "applies_to": ["**/*.rs"], "prefilter": ["x"]
            })
            .to_string(),
        )
        .unwrap();
        fs::write(
            dir.path().join("thin-question.json"),
            serde_json::json!({
                "id": "thin-question", "kind": "site", "confirm": "question",
                "applies_to": ["**/*.rs"], "prefilter": ["x"]
            })
            .to_string(),
        )
        .unwrap();
        let (_, warnings) = resolve(
            &["thin-alpha".to_string(), "thin-question".to_string()],
            Some(dir.path()),
        )
        .unwrap();
        assert_eq!(
            warnings.len(),
            2,
            "with applies_to/prefilter populated, only the confirm-specific checks should fire: {warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("thin-alpha") && w.contains("recipe")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("thin-question") && w.contains("compare")),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_search_recipe_and_a_compare_question_round_trip() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("full-search.json"),
            serde_json::json!({
                "id": "full-search",
                "kind": "site",
                "confirm": "search",
                "search": {"patterns": ["fn helper_name"], "note": "list every caller"},
                "applies_to": ["**/*.rs"],
                "prefilter": ["helper_name"]
            })
            .to_string(),
        )
        .unwrap();
        let (rules, warnings) = resolve(&["full-search".to_string()], Some(dir.path())).unwrap();
        assert!(
            !warnings.iter().any(|w| w.contains("full-search")),
            "a search rule with a recipe gets no thin-rule warning: {warnings:?}"
        );
        let recipe = rules[0].search.as_ref().expect("search recipe present");
        assert_eq!(recipe.patterns, vec!["fn helper_name".to_string()]);
        assert_eq!(recipe.note.as_deref(), Some("list every caller"));
    }

    /// (#2310) The two site-shaped rules the review reuses declare both scopes; read/edge rules have no diff meaning.
    #[test]
    fn the_four_crawl_rules_gained_scope_and_confirm_with_no_behavior_change() {
        let (map, warnings) = load_all(None);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(map["swallowed-error"].applies_to_scope(RuleScope::Diff));
        assert!(map["unnamed-predicate"].applies_to_scope(RuleScope::Diff));
        assert!(!map["doc-contradicts-code"].applies_to_scope(RuleScope::Diff));
        assert!(!map["stale-consumer"].applies_to_scope(RuleScope::Diff));
        for id in ["swallowed-error", "unnamed-predicate", "doc-contradicts-code", "stale-consumer"] {
            assert_eq!(map[id].confirm, ConfirmForm::Mod, "{id}");
        }
    }
}
