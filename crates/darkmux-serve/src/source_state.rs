//! Empty is never silent: a failed optional-source read is never served as an empty success. Why: #1665.
//! `detail` carries only our own literals, never error text: a Redis error can embed a password (#661).

use crate::wire::{CoverageMeta, CoverageSources};
use serde::Serialize;

/// How completely one underlying source answered for this response.
///
/// Serializes as an internally-tagged object so a reader can switch on
/// `state` and find the variant's fields alongside it:
/// `{"state":"stale","age_ms":41200,"detail":"could not reach Redis"}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../../../ui/src/types/generated/"))]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SourceState {
    /// The read succeeded; this response covers the source completely.
    Ok,
    /// The read failed and the last-known-good snapshot is being served in
    /// its place. `age_ms` is how long ago that snapshot was taken — the
    /// number a client needs to decide whether to warn or to shrug.
    Stale {
        #[cfg_attr(test, ts(type = "number"))]
        age_ms: u64,
        detail: &'static str,
    },
    /// The read failed with nothing cached to fall back on. Whatever this
    /// source would have contributed is simply MISSING from the response;
    /// a client must not render the result as a complete picture.
    Unavailable { detail: &'static str },
    /// The source is not configured on this machine. Not a degradation:
    /// a single-machine install has no shared substrate by design, and
    /// showing it a warning would be the bug.
    Off,
}

/// `detail` is never free text, on the read side too.
const UNRECOGNIZED_DETAIL: &str = "the source reported a problem this darkmux does not recognize";

fn known_detail(wire: &str) -> &'static str {
    [crate::PRESENCE_READ_FAILED, crate::FLEET_READ_ERROR_DETAIL]
        .into_iter()
        .find(|known| *known == wire)
        .unwrap_or(UNRECOGNIZED_DETAIL)
}

#[derive(serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum WireSourceState {
    Ok,
    Stale { age_ms: u64, detail: String },
    Unavailable { detail: String },
    Off,
    /// The cautious reading: never `ok` or `off`, which would say the response is whole.
    #[serde(other)]
    Unrecognized,
}

impl<'de> serde::Deserialize<'de> for SourceState {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match WireSourceState::deserialize(d)? {
            WireSourceState::Ok => SourceState::Ok,
            WireSourceState::Stale { age_ms, detail } => SourceState::Stale { age_ms, detail: known_detail(&detail) },
            WireSourceState::Unavailable { detail } => SourceState::Unavailable { detail: known_detail(&detail) },
            WireSourceState::Off => SourceState::Off,
            WireSourceState::Unrecognized => SourceState::Unavailable { detail: UNRECOGNIZED_DETAIL },
        })
    }
}

impl SourceState {
    /// True for `Off` too: an unconfigured source has nothing to omit. Clients warn on its negation.
    pub(crate) fn is_complete(&self) -> bool {
        matches!(self, SourceState::Ok | SourceState::Off)
    }
}

/// Only tracked sources appear: no `local: ok` until the day-file walk tracks its own failures. Why: #1665.
pub(crate) fn coverage_meta(fleet: &SourceState) -> CoverageMeta {
    CoverageMeta { sources: CoverageSources { fleet: fleet.clone() }, complete: fleet.is_complete() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_state_read_from_the_wire_keeps_its_shape_and_never_a_foreign_sentence() {
        let read = |v: serde_json::Value| serde_json::from_value::<SourceState>(v).unwrap();
        assert_eq!(read(serde_json::json!({"state": "off"})), SourceState::Off);
        let known = crate::PRESENCE_READ_FAILED;
        assert_eq!(
            read(serde_json::json!({"state": "stale", "age_ms": 7, "detail": known})),
            SourceState::Stale { age_ms: 7, detail: known }
        );
        assert_eq!(
            read(serde_json::json!({"state": "unavailable", "detail": "\u{1b}[31m free text from a peer"})),
            SourceState::Unavailable { detail: UNRECOGNIZED_DETAIL }
        );
    }

    #[test]
    fn a_state_from_a_newer_darkmux_reads_as_unavailable_not_as_ok() {
        let read = serde_json::from_value::<SourceState>(serde_json::json!({"state": "delegated", "to": "a hub"})).unwrap();
        assert_eq!(read, SourceState::Unavailable { detail: UNRECOGNIZED_DETAIL });
        assert!(!read.is_complete());
    }

    #[test]
    fn ok_and_off_are_complete_stale_and_unavailable_are_not() {
        // `off` is COMPLETE (a standalone machine is not degraded); `unavailable` is not.
        assert!(SourceState::Ok.is_complete());
        assert!(SourceState::Off.is_complete(), "an unconfigured source is not a degradation");
        assert!(!SourceState::Unavailable { detail: "x" }.is_complete());
        assert!(!SourceState::Stale { age_ms: 1, detail: "x" }.is_complete());
    }

    #[test]
    fn states_serialize_with_a_flat_tag_the_client_can_switch_on() {
        assert_eq!(serde_json::to_value(SourceState::Ok).unwrap(), serde_json::json!({"state": "ok"}));
        assert_eq!(serde_json::to_value(SourceState::Off).unwrap(), serde_json::json!({"state": "off"}));
        assert_eq!(
            serde_json::to_value(SourceState::Stale { age_ms: 41_200, detail: "could not reach Redis" })
                .unwrap(),
            serde_json::json!({"state": "stale", "age_ms": 41_200, "detail": "could not reach Redis"})
        );
        assert_eq!(
            serde_json::to_value(SourceState::Unavailable { detail: "could not reach Redis" }).unwrap(),
            serde_json::json!({"state": "unavailable", "detail": "could not reach Redis"})
        );
    }

    #[test]
    fn coverage_meta_omits_sources_it_does_not_track() {
        // No fabricated `local: ok`: adding `local` needs real local-failure tracking. Why: #1665.
        let meta = serde_json::to_value(coverage_meta(&SourceState::Ok)).unwrap();
        assert_eq!(
            meta,
            serde_json::json!({"sources": {"fleet": {"state": "ok"}}, "complete": true})
        );
        assert!(
            meta["sources"].get("local").is_none(),
            "an untracked source must be absent, never reported as ok"
        );
    }

    #[test]
    fn complete_tracks_the_source_state_including_the_off_case() {
        // The inverted case: `off` must not set `complete: false`, or every standalone machine warns.
        assert!(coverage_meta(&SourceState::Off).complete);
        assert!(!coverage_meta(&SourceState::Unavailable { detail: "x" }).complete);
        assert!(!coverage_meta(&SourceState::Stale { age_ms: 5, detail: "x" }).complete);
    }
}
