//! Data-shape version markers, independent of the release number: written on every save, read
//! leniently, and a file newer than its constant is refused with [`newer_refusal`]. Why: #3035.

use serde_json::Value;

/// The JSON key every marker lives under.
pub const KEY: &str = "schema_version";

/// Role manifest (`roles/<id>.json`).
pub const ROLE_SCHEMA_VERSION: &str = "1.0";
/// Skill manifest (`skills/<id>.json`).
pub const SKILL_SCHEMA_VERSION: &str = "1.0";
/// Crew manifest (`crews/<id>.json`).
pub const CREW_SCHEMA_VERSION: &str = "1.0";
/// Rule file (`rules/<id>.json`).
pub const RULE_SCHEMA_VERSION: &str = "1.0";
/// Workload manifest (`workloads/<id>.json`). Why: #3353, #3831, #3994.
pub const WORKLOAD_SCHEMA_VERSION: &str = "1.4";
/// Lab fixture manifest (`.fixture.json`); 1.2 means the eval owns its roles. Why: #3361, #3363.
pub const LAB_FIXTURE_SCHEMA_VERSION: &str = "1.2";
/// The first lab fixture schema whose eval owns its roles. Why: #3363.
pub const LAB_FIXTURE_EVAL_ROLES_SINCE: &str = "1.2";
/// A repo's `.darkmux/preview.json`; the marker is required. Why: #3112.
pub const PREVIEW_RECIPE_SCHEMA_VERSION: &str = "1.1";
/// `mission.json`.
pub const MISSION_SCHEMA_VERSION: &str = "1.0";
/// A phase JSON.
pub const PHASE_SCHEMA_VERSION: &str = "1.0";
/// A task JSON. Why: #3457.
pub const TASK_SCHEMA_VERSION: &str = "1.1";
/// A step JSON.
pub const STEP_SCHEMA_VERSION: &str = "1.0";
/// The `resume_origin` sidecar a resumed run writes. Why: #3112.
pub const RESUME_ORIGIN_SCHEMA_VERSION: &str = "1.1";
/// A lab run's `manifest.json`, beside each provider's own `schema_version`.
/// Why: #3112, #3312, #3397, #3831, #3832, #3861, #3395.
pub const RUN_MANIFEST_SCHEMA_VERSION: &str = "1.7";
/// The key the lab run manifest's shared marker lives under.
pub const RUN_MANIFEST_KEY: &str = "manifest_schema_version";
/// A mission's `graph-report.json`.
pub const GRAPH_REPORT_SCHEMA_VERSION: &str = "1.0";
/// The lab fixture registry (`lab-registry.json`).
pub const LAB_REGISTRY_SCHEMA_VERSION: &str = "1.0";

/// The workspace spec (`WorkspaceSpec::schema_version`).
pub const WORKSPACE_SPEC_SCHEMA_VERSION: &str = "1.0";

/// Mission config schema. Each bump's history: `CHANGELOG.md` and its issue; the full log is in
/// `git show 61e9072f1:crates/darkmux-types/src/data_version.rs`.
pub const MISSION_CONFIG_SCHEMA: &str = "4.1";

/// The numeric components of a version written as `"2.1"`, `"1"` or the
/// JSON number `1`; `None` for anything else.
pub fn parse(v: &Value) -> Option<Vec<u64>> {
    let text = match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return None,
    };
    text.split('.').map(|p| p.parse::<u64>().ok()).collect()
}

/// A missing component counts as 0 (`"1"` equals `"1.0"`); an unparseable version is never newer.
pub fn is_newer(file: &Value, known: &str) -> bool {
    let (Some(mut f), Some(mut k)) = (parse(file), parse(&Value::String(known.to_string()))) else {
        return false;
    };
    let len = f.len().max(k.len());
    f.resize(len, 0);
    k.resize(len, 0);
    f > k
}

/// Whether `file` is `version` or newer; an absent or unparseable marker reads as the oldest shape.
pub fn at_least(file: &Value, version: &str) -> bool {
    let (Some(mut f), Some(mut v)) = (parse(file), parse(&Value::String(version.to_string()))) else {
        return false;
    };
    let len = f.len().max(v.len());
    f.resize(len, 0);
    v.resize(len, 0);
    f >= v
}

/// The document's marker under `key`, when it is newer than `known`.
pub fn newer_under(doc: &Value, key: &str, known: &str) -> Option<String> {
    let v = doc.get(key)?;
    is_newer(v, known).then(|| display(v))
}

/// The document's `schema_version`, when it is newer than `known`.
pub fn newer(doc: &Value, known: &str) -> Option<String> {
    newer_under(doc, KEY, known)
}

fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The refusal for a file written by a newer darkmux. `kind` names the shape
/// the way a message does (`role manifest`); one text for every reader.
pub fn newer_refusal(kind: &str, file_version: &str, known: &str) -> String {
    format!(
        "this file was written by a newer darkmux ({kind} `{file_version}`; this binary reads `{known}`). Upgrade darkmux."
    )
}

/// The document must be a JSON object; anything else is left alone.
pub fn stamp_under(doc: &mut Value, key: &str, version: &str) {
    if let Value::Object(map) = doc {
        map.insert(key.to_string(), Value::String(version.to_string()));
    }
}

/// [`stamp_under`] at [`KEY`].
pub fn stamp(doc: &mut Value, version: &str) {
    stamp_under(doc, KEY, version);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn newer_compares_numerically_and_pads() {
        assert!(is_newer(&json!("1.1"), "1.0"));
        assert!(is_newer(&json!("2"), "1.9"));
        assert!(is_newer(&json!("1.10"), "1.9"), "numeric, not lexicographic");
        assert!(is_newer(&json!(3), "2"));
        assert!(!is_newer(&json!("1"), "1.0"));
        assert!(!is_newer(&json!("1.0"), "1.0"));
        assert!(!is_newer(&json!("0.9"), "1.0"));
    }

    #[test]
    fn an_unparseable_marker_is_never_newer() {
        assert!(!is_newer(&json!("banana"), "1.0"));
        assert!(!is_newer(&json!(null), "1.0"));
        assert!(!is_newer(&json!("1.x"), "1.0"));
    }

    /// Why: #3363.
    #[test]
    fn at_least_compares_like_newer_and_counts_equal() {
        assert!(at_least(&json!("1.2"), "1.2"));
        assert!(at_least(&json!("1.10"), "1.2"), "numeric, not lexicographic");
        assert!(at_least(&json!(2), "1.2"));
        assert!(!at_least(&json!("1.1"), "1.2"));
        assert!(!at_least(&json!("1.1.9"), "1.2"));
        assert!(!at_least(&json!(null), "1.2"));
        assert!(!at_least(&json!("banana"), "1.2"));
    }

    #[test]
    fn absent_means_pre_marker() {
        assert_eq!(newer(&json!({"id": "x"}), "1.0"), None);
        assert_eq!(newer(&json!({"schema_version": "9.0"}), "1.0").as_deref(), Some("9.0"));
    }

    #[test]
    fn stamp_writes_the_key_and_ignores_non_objects() {
        let mut doc = json!({"id": "x"});
        stamp(&mut doc, "1.0");
        assert_eq!(doc["schema_version"], "1.0");
        let mut arr = json!([1]);
        stamp(&mut arr, "1.0");
        assert_eq!(arr, json!([1]));
    }

    #[test]
    fn refusal_text_names_both_versions() {
        let m = newer_refusal("role manifest", "2.0", "1.0");
        assert_eq!(
            m,
            "this file was written by a newer darkmux (role manifest `2.0`; this binary reads `1.0`). Upgrade darkmux."
        );
    }
}
