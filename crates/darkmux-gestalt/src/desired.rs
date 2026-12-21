//! Desired state, read leniently: [`ingest`] never fails the batch, it quarantines an entry with a reason.
//! Why: #1282.

use crate::ownership::namespaced_identifier;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesiredEntry {
    pub model_key: String,
    /// A minimum (#600). `None` is quarantined unless the entry is unmanaged.
    pub n_ctx: Option<u32>,
    /// An explicit alias, the opt-out from the `darkmux:` namespace.
    pub identifier: Option<String>,
    /// Served by an endpoint darkmux does not load for: no local memory, never a [`crate::ports::ModelHost`].
    /// Why: #1177, #1260.
    pub unmanaged: bool,
    /// A label for reasons and reports. Never decides anything: no seat is exempt from residency. Why: #1280.
    pub seat: String,
}

impl DesiredEntry {
    /// `unmanaged` is `!is_managed()`, which dispatch routes on too, so both agree on what darkmux loads.
    /// Why: #2902.
    pub fn from_profile_model(pm: &darkmux_types::ProfileModel, seat: &str) -> Self {
        DesiredEntry {
            model_key: pm.id.clone(),
            n_ctx: pm.n_ctx,
            identifier: pm.identifier.clone(),
            unmanaged: !pm.is_managed(),
            seat: seat.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub model_key: String,
    /// Resolved once, at ingest.
    pub identifier: String,
    pub min_ctx: u32,
    pub seat: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quarantined {
    pub entry: DesiredEntry,
    pub reason: QuarantineReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuarantineReason {
    MissingNCtx,
    /// Deliberate: it never reaches a [`crate::ports::ModelHost`]. Why: #1177, #1260.
    RemoteEndpoint,
}

/// One placement per resolved identifier, and the first entry wins it with its key and context. So list declared
/// models before standing seats: a duplicate utility must not change a declared model's context.
pub fn ingest(entries: &[DesiredEntry]) -> (Vec<Placement>, Vec<Quarantined>) {
    let mut placements: Vec<Placement> = Vec::new();
    let mut quarantined: Vec<Quarantined> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for e in entries {
        if e.unmanaged {
            quarantined.push(Quarantined {
                entry: e.clone(),
                reason: QuarantineReason::RemoteEndpoint,
            });
            continue;
        }
        let Some(n_ctx) = e.n_ctx else {
            quarantined.push(Quarantined {
                entry: e.clone(),
                reason: QuarantineReason::MissingNCtx,
            });
            continue;
        };
        let identifier = namespaced_identifier(&e.model_key, e.identifier.as_deref());
        if !seen.insert(identifier.clone()) {
            continue; // first (declared) entry already won this identifier slot
        }
        placements.push(Placement {
            model_key: e.model_key.clone(),
            identifier,
            min_ctx: n_ctx,
            seat: e.seat.clone(),
        });
    }
    (placements, quarantined)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(model_key: &str, n_ctx: Option<u32>, identifier: Option<&str>, seat: &str) -> DesiredEntry {
        DesiredEntry {
            model_key: model_key.to_string(),
            n_ctx,
            identifier: identifier.map(str::to_string),
            unmanaged: false,
            seat: seat.to_string(),
        }
    }

    #[test]
    fn ingest_dedup_declared_wins() {
        // Declared at 32k first, then the utility at 68k.
        let entries = vec![
            entry("m", Some(32_000), None, "declared"),
            entry("m", Some(68_000), None, "utility"),
        ];
        let (placements, quarantined) = ingest(&entries);
        assert!(quarantined.is_empty());
        assert_eq!(
            placements,
            vec![Placement {
                model_key: "m".into(),
                identifier: "darkmux:m".into(),
                min_ctx: 32_000,
                seat: "declared".into(),
            }]
        );
    }

    #[test]
    fn ingest_dedup_identifier_collision_model_entry_wins() {
        // The declared model's alias is the utility's namespaced identifier.
        let entries = vec![
            entry("worker-35b", Some(100_000), Some("darkmux:util-4b"), "declared"),
            entry("util-4b", Some(68_000), None, "utility"),
        ];
        let (placements, quarantined) = ingest(&entries);
        assert!(quarantined.is_empty());
        assert_eq!(placements.len(), 1, "collision must dedup to a single placement");
        assert_eq!(placements[0].identifier, "darkmux:util-4b");
        assert_eq!(placements[0].model_key, "worker-35b", "the declared entry wins the identifier slot");
        assert_eq!(placements[0].min_ctx, 100_000);
    }

    #[test]
    fn ingest_quarantines_missing_n_ctx() {
        // Why: #1282.
        let entries = vec![
            entry("m1", Some(8_000), None, "a"),
            entry("m2", None, None, "b"),
            entry("m3", Some(8_000), None, "c"),
        ];
        let (placements, quarantined) = ingest(&entries);
        assert_eq!(placements.len(), 2);
        assert_eq!(
            quarantined,
            vec![Quarantined {
                entry: entry("m2", None, None, "b"),
                reason: QuarantineReason::MissingNCtx,
            }]
        );
    }

    #[test]
    fn ingest_quarantines_unmanaged_endpoint() {
        // Unmanaged comes before the missing-`n_ctx` check: such a seat has no local context. Why: #1177, #1260.
        let mut e = entry("gpt-4o", None, None, "judge");
        e.unmanaged = true;
        let (placements, quarantined) = ingest(&[e.clone()]);
        assert!(placements.is_empty());
        assert_eq!(
            quarantined,
            vec![Quarantined { entry: e, reason: QuarantineReason::RemoteEndpoint }]
        );
    }

    #[test]
    fn from_profile_model_maps_fields() {
        let pm = darkmux_types::ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            id: "qwen3.6-35b-a3b".into(),
            n_ctx: Some(100_000),
            identifier: Some("my-alias".into()),
            capabilities: Default::default(),
            endpoint: None,
            extras: Default::default(),
        };
        let e = DesiredEntry::from_profile_model(&pm, "primary");
        assert_eq!(e.model_key, "qwen3.6-35b-a3b");
        assert_eq!(e.n_ctx, Some(100_000));
        assert_eq!(e.identifier.as_deref(), Some("my-alias"));
        assert!(!e.unmanaged);
        assert_eq!(e.seat, "primary");
    }

    /// Why: #1282.
    #[test]
    fn from_profile_model_passes_missing_n_ctx_through_to_ingest_quarantine() {
        let pm = darkmux_types::ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            id: "ctxless-local".into(),
            n_ctx: None,
            identifier: None,
            capabilities: Default::default(),
            endpoint: None,
            extras: Default::default(),
        };
        let e = DesiredEntry::from_profile_model(&pm, "primary");
        assert_eq!(e.n_ctx, None);
        assert!(!e.unmanaged);
        let (placements, quarantined) = ingest(&[e]);
        assert!(placements.is_empty());
        assert_eq!(quarantined.len(), 1);
        assert_eq!(quarantined[0].reason, QuarantineReason::MissingNCtx);
    }

    #[test]
    fn from_profile_model_detects_unmanaged_endpoint() {
        let pm = darkmux_types::ProfileModel { max_output_tokens: None, engine_args: Vec::new(),
            id: "gpt-4o".into(),
            n_ctx: Some(128_000),
            identifier: None,
            capabilities: Default::default(),
            endpoint: Some(darkmux_types::ModelEndpoint {
                url: Some("https://example.azure.com/openai".into()),
                ..Default::default()
            }),
            extras: Default::default(),
        };
        assert!(DesiredEntry::from_profile_model(&pm, "judge").unmanaged);
        // The managed LM Studio endpoint is local, not unmanaged.
        let pm_local = darkmux_types::ProfileModel {
            endpoint: Some(darkmux_types::ModelEndpoint::managed_lmstudio()),
            ..pm
        };
        assert!(!DesiredEntry::from_profile_model(&pm_local, "judge").unmanaged);
    }
}
