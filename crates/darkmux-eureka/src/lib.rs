//! Rules that detect known misconfigurations, shown by `darkmux doctor`. The viewer transport is #657.

use anyhow::Result;
use darkmux_profiles::engine;
use serde::{Deserialize, Serialize};

/// When to bump: this crate's `CLAUDE.md`.
pub const RULES_SCHEMA_VERSION: &str = "3.0.0";

/// `RuleDef::kind` carries the variant on the wire, so a rename is a major bump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RuleKind {
    MemoryHeadroomTight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuleDef {
    pub id: String,
    pub kind: RuleKind,
    pub name: String,
    pub category: String,
    /// A finding may lower it.
    pub severity: Severity,
    pub description: String,
    pub fix_hint: String,
}

/// In doctor's display order.
pub fn all_rules() -> Vec<RuleDef> {
    // (id, kind, name, category, severity, description, fix_hint)
    let table: &[(
        &str,
        RuleKind,
        &str,
        &str,
        Severity,
        &str,
        &str,
    )] = &[
        (
            "memory-headroom-tight",
            RuleKind::MemoryHeadroomTight,
            "Memory headroom tight",
            "resource_pressure",
            Severity::Warn,
            "Estimated KV pre-allocation (primary + compactor) plus working set is \
             close to the unified memory budget. Heavy dispatches may OOM mid-run.",
            "Either lower the primary or compactor `n_ctx`, unload other \
             models, or pick a slimmer darkmux profile (e.g. `balanced`/`fast`).",
        ),
    ];
    table
        .iter()
        .map(|(id, kind, name, category, severity, description, fix_hint)| RuleDef {
            id: (*id).into(),
            kind: *kind,
            name: (*name).into(),
            category: (*category).into(),
            severity: *severity,
            description: (*description).into(),
            fix_hint: (*fix_hint).into(),
        })
        .collect()
}


pub struct Context {
    /// `None` when the listing failed; an empty `Some` is a host with nothing loaded. Why: #2789.
    pub loaded_models: Option<Vec<darkmux_types::LoadedModel>>,
    /// `None` when the listing failed.
    pub available_models: Option<Vec<darkmux_profiles::engine::ModelMeta>>,
    pub total_ram_gb: u32,
}

impl Context {
    /// Best effort: a failed read is a `None` field.
    pub fn collect() -> Self {
        // Not a default: a failed listing must not read as no models loaded. Why: #2789.
        let loaded_models = engine::local().loaded().ok();
        let available_models = engine::local().catalog().ok();
        let total_ram_gb = darkmux_hardware::detect().total_ram_gb;
        Self {
            loaded_models,
            available_models,
            total_ram_gb,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Verdict {
    Pass,
    /// Not a misconfiguration, but worth showing.
    PassWith(String),
    Fire {
        severity: Severity,
        message: String,
    },
    /// Carries the reason, so doctor never shows a skipped rule as all clear.
    Skipped(String),
}

pub fn evaluate_all(ctx: &Context) -> Vec<(RuleDef, Verdict)> {
    all_rules()
        .into_iter()
        .map(|def| {
            let verdict = evaluate_one(&def.kind, ctx);
            (def, verdict)
        })
        .collect()
}

fn evaluate_one(kind: &RuleKind, ctx: &Context) -> Verdict {
    match kind {
        RuleKind::MemoryHeadroomTight => eval_memory_headroom(ctx),
    }
}


fn eval_memory_headroom(ctx: &Context) -> Verdict {
    if ctx.total_ram_gb == 0 {
        return Verdict::Skipped("ram total unavailable".into());
    }
    let Some(loaded_models) = ctx.loaded_models.as_deref() else {
        return Verdict::Skipped("could not read the loaded-model list".into());
    };
    if loaded_models.is_empty() {
        return Verdict::Skipped("no models loaded".into());
    }
    let total_ram_gb = ctx.total_ram_gb;

    // 0.5 GB of KV per 32K tokens of context, a rough figure for a Qwen-class model, and a limit of 80%
    // of unified memory. Why: #3952.
    let mut estimated_gb: f64 = 0.0;
    let mut unparseable: Vec<String> = Vec::new();
    for m in loaded_models {
        if m.context == 0 {
            unparseable.push(format!("{} (context=0)", m.identifier));
            continue;
        }
        match darkmux_types::size::parse_size_gb(&m.size) {
            Some(size_gb) => {
                let kv_gb = 0.5 * (m.context as f64) / 32_768.0;
                estimated_gb += size_gb + kv_gb;
            }
            // Skipped, not counted as 0: the warning would stay silent on a tight machine. Why: #904.
            None => unparseable.push(format!("{} ({})", m.identifier, m.size)),
        }
    }
    if !unparseable.is_empty() {
        return Verdict::Skipped(format!(
            "couldn't parse loaded-model size(s) or context length(s): {} — headroom estimate would be \
             wrong-low, so not firing",
            unparseable.join(", ")
        ));
    }
    let budget_gb = total_ram_gb as f64;
    let pct = (estimated_gb / budget_gb) * 100.0;
    if pct > 80.0 {
        Verdict::Fire {
            severity: Severity::Warn,
            message: format!(
                "estimated working set ~{estimated_gb:.1} GB of {budget_gb:.0} GB unified ({pct:.0}%)",
            ),
        }
    } else {
        Verdict::Pass
    }
}

/// Not emitted yet: #657.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesPayload {
    pub schema_version: String,
    pub rules: Vec<RuleDef>,
}

impl RulesPayload {
    pub fn current() -> Self {
        Self {
            schema_version: RULES_SCHEMA_VERSION.to_string(),
            rules: all_rules(),
        }
    }

    pub fn as_meta_fields(&self) -> Result<serde_json::Map<String, serde_json::Value>> {
        let mut out = serde_json::Map::new();
        out.insert(
            "rules_schema_version".to_string(),
            serde_json::Value::String(self.schema_version.clone()),
        );
        out.insert("rules".to_string(), serde_json::to_value(&self.rules)?);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_version_is_semver_shaped() {
        let parts: Vec<&str> = RULES_SCHEMA_VERSION.split('.').collect();
        assert_eq!(parts.len(), 3, "schema version must be MAJOR.MINOR.PATCH");
        for p in parts {
            assert!(p.parse::<u32>().is_ok(), "segment `{p}` must be numeric");
        }
    }

    #[test]
    fn all_rules_have_unique_ids() {
        let rules = all_rules();
        let mut ids: Vec<String> = rules.iter().map(|r| r.id.clone()).collect();
        ids.sort();
        let dups: Vec<&String> = ids
            .windows(2)
            .filter_map(|w| if w[0] == w[1] { Some(&w[0]) } else { None })
            .collect();
        assert!(dups.is_empty(), "duplicate rule ids: {dups:?}");
    }

    #[test]
    fn rules_payload_serializes() {
        let payload = RulesPayload::current();
        let json = serde_json::to_string(&payload).expect("serialize");
        for r in all_rules() {
            assert!(json.contains(r.id.as_str()), "missing rule id `{}` in output", r.id);
        }
    }

    #[test]
    fn memory_headroom_skips_when_a_model_size_is_unparseable() {
        use darkmux_types::LoadedModel;
        // Why: #904.
        let ctx = Context {
            loaded_models: Some(vec![LoadedModel {
                identifier: "weird-model".into(),
                model: "weird-model".into(),
                status: "idle".into(),
                size: "18,45 GB".into(), // localized comma → unparseable
                context: 32_768,
                queued: None,
            }]),
            available_models: None,
            total_ram_gb: 32,
        };
        match eval_memory_headroom(&ctx) {
            Verdict::Skipped(msg) => {
                assert!(msg.contains("weird-model"), "got: {msg}");
                assert!(msg.contains("couldn't parse"), "got: {msg}");
            }
            other => panic!("expected Skipped on unparseable size, got {other:?}"),
        }
    }

    #[test]
    fn context_length_zero_skips_headroom_rule_naming_the_model() {
        let ctx = ctx_with(32, vec![loaded("zero-ctx-model", "18 GB", 0)]);
        match eval_memory_headroom(&ctx) {
            Verdict::Skipped(msg) => {
                assert!(msg.contains("zero-ctx-model"), "got: {msg}");
                assert!(msg.contains("context=0"), "got: {msg}");
            }
            other => panic!("expected Skipped on context=0, got {other:?}"),
        }
    }

    // The fixtures sit on the 80% line: far from it, a swapped operator gives the same verdict. Why: #2724.

    fn loaded(identifier: &str, size: &str, context: u64) -> darkmux_types::LoadedModel {
        darkmux_types::LoadedModel {
            identifier: identifier.into(),
            model: identifier.into(),
            status: "idle".into(),
            size: size.into(),
            context,
            queued: None,
        }
    }

    /// Why: #2789.
    #[test]
    fn an_unreadable_model_list_skips_for_a_reason_it_can_actually_back() {
        let unknown = Context {
            loaded_models: None,
            available_models: None,
            total_ram_gb: 128,
        };
        match eval_memory_headroom(&unknown) {
            Verdict::Skipped(reason) => {
                assert!(
                    !reason.contains("no models loaded"),
                    "a failed listing must not be reported as an empty one: {reason}"
                );
                assert!(reason.contains("could not read"), "{reason}");
            }
            other => panic!("expected Skipped, got {other:?}"),
        }

        match eval_memory_headroom(&ctx_with(128, vec![])) {
            Verdict::Skipped(reason) => assert_eq!(reason, "no models loaded"),
            other => panic!("expected Skipped, got {other:?}"),
        }
    }

    fn ctx_with(total_ram_gb: u32, loaded_models: Vec<darkmux_types::LoadedModel>) -> Context {
        Context {
            loaded_models: Some(loaded_models),
            available_models: None,
            total_ram_gb,
        }
    }

    fn expect_fire(v: Verdict) -> String {
        match v {
            Verdict::Fire { severity, message } => {
                assert_eq!(severity, Severity::Warn, "headroom fires as a warning");
                message
            }
            other => panic!("expected Fire, got {other:?}"),
        }
    }

    #[test]
    fn memory_headroom_fires_just_over_the_threshold() {
        // 24 GB + 2 GB of KV (128K) = 26 of 32 GB, 81.25%.
        let ctx = ctx_with(32, vec![loaded("primary", "24 GB", 131_072)]);
        let msg = expect_fire(eval_memory_headroom(&ctx));
        assert!(msg.contains("~26.0 GB"), "estimate in message: {msg}");
        assert!(msg.contains("32 GB unified"), "budget in message: {msg}");
        assert!(msg.contains("(81%)"), "percentage in message: {msg}");
    }

    #[test]
    fn memory_headroom_passes_just_under_the_threshold_even_at_long_context() {
        // 21 GB + 4 GB of KV (256K) = 25 of 32 GB, 78.1%. A short context would hide a doubled KV term.
        let ctx = ctx_with(32, vec![loaded("primary", "21 GB", 262_144)]);
        match eval_memory_headroom(&ctx) {
            Verdict::Pass => {}
            other => panic!("expected Pass at 78% of unified memory, got {other:?}"),
        }
    }

    #[test]
    fn memory_headroom_does_not_fire_exactly_at_the_threshold() {
        // 30 GB + 2 GB of KV = exactly 80% of 40 GB, exact in f64. The one fixture that separates `>` from `>=`.
        let ctx = ctx_with(40, vec![loaded("primary", "30 GB", 131_072)]);
        match eval_memory_headroom(&ctx) {
            Verdict::Pass => {}
            other => panic!("expected Pass at exactly 80.0%, got {other:?}"),
        }
    }

    #[test]
    fn memory_headroom_sums_across_loaded_models() {
        // Each is well under the limit alone; together they are 27 of 32 GB, 84%.
        let both = ctx_with(
            32,
            vec![
                loaded("primary", "12 GB", 131_072),
                loaded("compactor", "11 GB", 131_072),
            ],
        );
        let msg = expect_fire(eval_memory_headroom(&both));
        assert!(msg.contains("~27.0 GB"), "summed estimate: {msg}");

        for one in [
            loaded("primary", "12 GB", 131_072),
            loaded("compactor", "11 GB", 131_072),
        ] {
            let id = one.identifier.clone();
            match eval_memory_headroom(&ctx_with(32, vec![one])) {
                Verdict::Pass => {}
                other => panic!("expected Pass for `{id}` alone, got {other:?}"),
            }
        }
    }


    #[test]
    fn all_rules_contains_the_memory_headroom_rule() {
        // `all_rules_have_unique_ids` and `rules_payload_serializes` both pass on an empty table.
        let rules = all_rules();
        assert!(!rules.is_empty(), "the rule table must not be empty");
        let r = rules
            .iter()
            .find(|r| r.id == "memory-headroom-tight")
            .expect("memory-headroom-tight must be in the rule table");
        assert_eq!(r.kind, RuleKind::MemoryHeadroomTight);
        assert_eq!(r.category, "resource_pressure");
        assert_eq!(r.severity, Severity::Warn);
        assert!(!r.name.is_empty(), "rules render a display label");
        assert!(!r.fix_hint.is_empty(), "a firing rule points at the fix");
    }

    #[test]
    fn evaluate_all_returns_a_verdict_for_every_rule() {
        // Doctor would show an empty verdict list as all clear.
        let ctx = ctx_with(32, vec![loaded("primary", "24 GB", 131_072)]);
        let verdicts = evaluate_all(&ctx);
        let defs = all_rules();
        assert_eq!(
            verdicts.len(),
            defs.len(),
            "one verdict per rule, in rule order"
        );
        let ids: Vec<&str> = verdicts.iter().map(|(d, _)| d.id.as_str()).collect();
        let expected: Vec<&str> = defs.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, expected);

        let (_, verdict) = verdicts
            .iter()
            .find(|(d, _)| d.kind == RuleKind::MemoryHeadroomTight)
            .expect("headroom rule evaluated");
        // The fires-just-over fixture, so this pins the real evaluator and not a constant.
        expect_fire(verdict.clone());
    }

    #[test]
    fn as_meta_fields_carries_the_version_and_the_rules() {
        // An empty map would read as no rules, not as an error.
        let fields = RulesPayload::current()
            .as_meta_fields()
            .expect("meta fields serialize");
        assert_eq!(
            fields.get("rules_schema_version").and_then(|v| v.as_str()),
            Some(RULES_SCHEMA_VERSION),
        );
        let rules = fields
            .get("rules")
            .and_then(|v| v.as_array())
            .expect("`rules` must be an array");
        assert_eq!(rules.len(), all_rules().len());
        let ids: Vec<&str> = rules
            .iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_str()))
            .collect();
        assert!(
            ids.contains(&"memory-headroom-tight"),
            "rule ids in payload: {ids:?}"
        );
    }

    /// The one test in this crate that touches the environment; it restores what it set. Why: #316, #2789.
    #[test]
    fn collect_reads_the_engines_listing_and_keeps_a_failure_distinct() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("darkmux-eureka-collect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("lms");
        std::fs::write(
            &fake,
            r#"#!/bin/sh
case "$1" in
  ps) echo '[{"identifier":"darkmux:m","modelKey":"m","status":"idle","sizeBytes":2000000000,"contextLength":4096}]' ;;
  ls) echo '[{"modelKey":"m","type":"llm","sizeBytes":2000000000,"maxContextLength":32768}]' ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: no other test in this crate reads or writes the environment.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &fake) };
        let read = Context::collect();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", dir.join("no-such-lms")) };
        let unread = Context::collect();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        let _ = std::fs::remove_dir_all(&dir);

        let listed = read.loaded_models.expect("a readable listing is Some");
        assert_eq!(listed.len(), 1, "{listed:?}");
        assert_eq!(listed[0].identifier, "darkmux:m");
        assert_eq!(listed[0].size, "2.00 GB");
        let catalog = read.available_models.expect("a readable catalog is Some");
        assert_eq!(catalog.len(), 1, "{catalog:?}");
        assert_eq!(catalog[0].model_key, "m");
        assert_eq!(catalog[0].max_context_length, Some(32768));
        let failed = unread.loaded_models;
        assert!(failed.is_none(), "an unreadable listing is None, not empty: {failed:?}");
        let failed = unread.available_models;
        assert!(failed.is_none(), "an unreadable catalog is None, not empty: {failed:?}");
    }
}
