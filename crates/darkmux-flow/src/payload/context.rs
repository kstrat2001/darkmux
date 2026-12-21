//! The provenance a dispatch caller stamps on every record its dispatch writes: #3035.
//! Read leniently per field, so every archived record still parses.

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};

/// Leniency per field: a wrong-typed key costs that key, never the record (contract 7).
pub fn lenient<'de, D: Deserializer<'de>, T: serde::de::DeserializeOwned>(d: D) -> Result<Option<T>, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(d)?).ok())
}

/// The rule a unit dispatch ran under: a string, or (a record written when a
/// unit could carry several) a list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum RuleRef {
    One(String),
    Many(Vec<String>),
}

/// The planned span that holds a finding, stamped onto its context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct ContextSite {
    pub file: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub start: u64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub end: u64,
}

/// The provenance a dispatch caller supplied, carried on every record the
/// dispatch writes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RecordContext {
    /// The crawl workspace (manifest) name.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub workspace: Option<String>,
    /// The workspace source id the unit ran against.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub source: Option<String>,
    /// The source's commit.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub sha: Option<String>,
    /// The rule the unit ran under, when it ran under exactly one.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub rule: Option<RuleRef>,
    /// Every rule the unit ran under.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub rules: Option<Vec<String>>,
    /// The confirmation form of the unit's one rule (`mod`, `search`, `question`).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub confirm: Option<String>,
    /// The planned unit's id.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub unit: Option<String>,
    /// The model that staffed the seat.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub model: Option<String>,
    /// Where the seat ran (`local`, `endpoint`, `unknown`).
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub locality: Option<String>,
    /// The profile that staffed the seat.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub profile: Option<String>,
    /// (flow 2.8.0, #3112) Where the dispatch's sandbox saw the workspace,
    /// stamped only when that is not the container's `/workspace` (a sandbox
    /// on the host sees it at its own path). A finding naming a file under
    /// it is mapped to the source the same way as one under `/workspace`.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub root: Option<String>,
    /// On a finding record: the planned span that holds the finding.
    #[serde(default, deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(optional))]
    pub site: Option<ContextSite>,
    /// A key this type does not name (a newer producer's), kept and re-serialized flat.
    #[serde(flatten)]
    #[schemars(skip)]
    #[cfg_attr(feature = "ts-export", ts(skip))]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3112.
    #[test]
    fn the_workspace_root_round_trips_and_is_absent_by_default() {
        let with: RecordContext = serde_json::from_value(serde_json::json!({"source": "app", "root": "/Users/op/tree"})).unwrap();
        assert_eq!(with.root.as_deref(), Some("/Users/op/tree"));
        assert_eq!(serde_json::to_value(&with).unwrap(), serde_json::json!({"source": "app", "root": "/Users/op/tree"}));
        let without: RecordContext = serde_json::from_value(serde_json::json!({"source": "app"})).unwrap();
        assert_eq!(without.root, None);
        assert_eq!(serde_json::to_value(&without).unwrap(), serde_json::json!({"source": "app"}));
    }
}
