//! Per-step and per-seat execution records and the resolved-staffing snapshot, shared by every mission
//! run (#1877). The scheduler's own record is `step.timing`, never `step result`, so a fold by action stays unambiguous.

use crate::resourcing::{ResolvedSeatStaffing, StaffingProvenance};
use darkmux_profiles::ownership;
use darkmux_types::{BundleSelector, ModelEndpoint, ProfileModel};
use serde::{Deserialize, Serialize};


#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemberRecord {
    pub model: String,
    pub seat: String,
    pub draws: u32,
    pub wall_ms: u64,
    pub total_tokens: u64,
    /// (#1260) The seat dispatched to an unmanaged endpoint: savings surfaces must exclude its tokens.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unmanaged: bool,
    /// (#1260) Endpoint HOST only: never credentials, never the full deployment path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    /// (#1300) The model the response reported serving, distinct from the requested `model`; `None` when
    /// the response omitted it, so provenance never infers aliasing from absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
}

/// (#1230) One step's in/out counts and wall time, the payload of the `step.timing` flow record.
/// The scheduler leaves `items_in`/`items_out` `None`; a producer that knows them sets them (#1877).
pub use darkmux_flow::payload::StepTimingPayload as StepRecord;


/// (#1260) LOCAL seats use the darkmux-namespaced identifier; REMOTE seats keep the bare model id,
/// since nothing is loaded for them.
pub fn seat_identifier(pm: &ProfileModel) -> String {
    if pm.is_managed() {
        ownership::namespaced_identifier(pm)
    } else {
        pm.id.clone()
    }
}

/// (#1260) Host only, never credentials or the deployment path; `None` for local seats.
pub fn seat_endpoint_host(pm: &ProfileModel) -> Option<String> {
    // (#1530) Userinfo is stripped: this host reaches step config and envelopes CI uploads publicly.
    let ep = seat_endpoint(pm)?;
    Some(ep.host().unwrap_or_else(|| "remote".to_string()))
}

/// (#1260) `Some` only when the seat's resolved model declares an unmanaged endpoint.
pub fn seat_endpoint(pm: &ProfileModel) -> Option<&ModelEndpoint> {
    pm.endpoint.as_ref().filter(|e| e.kind().is_ok_and(|k| !k.is_managed()))
}

/// One seat staffing's resolved config, as ACTUALLY used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeatStaffingSnapshot {
    pub name: String,
    /// (#1475) The role this seat was staffed for; no producer sets it since #2310, kept to read old records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_id: Option<String>,
    /// The same form [`MemberRecord::model`] records, so the two line up.
    pub model: String,
    /// (#1260) Skipped when `false` so pre-#1260 snapshots round-trip unchanged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unmanaged: bool,
    /// (#1260) Endpoint HOST only: never credentials, never the full deployment path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub k: u32,
    /// (#1266) The judge's consensus depth; defaults to 2 on read so a pre-1.3 snapshot parses.
    #[serde(default = "default_snapshot_passes")]
    pub passes: u32,
    /// The DECLARED context length, so the load context is never a forensic question (#1135); `None` for a
    /// REMOTE seat (#1282) and on pre-#1256 snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<BundleSelector>,
    /// (#1426) HOW this seat's model was chosen (`scored` or `pinned`), so the decision's origin is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<StaffingProvenance>,
}

/// The retired review funnel's per-seat staffing; no producer populates it since #2310, kept to read
/// old envelopes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StaffingSnapshot {
    pub probes: Vec<SeatStaffingSnapshot>,
    pub judge: Option<SeatStaffingSnapshot>,
    /// (#1260) Present only when the crew declares the `review-verify` seat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<SeatStaffingSnapshot>,
    /// (#1302) The run's blocking-vs-advisory choice, so a later re-render picks the same review event.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub request_changes: bool,
}

/// (#1266) 2 (double-confirm), so a pre-1.3 envelope missing the field reads as today's judge.
fn default_snapshot_passes() -> u32 {
    2
}

pub fn staffing_snapshot(
    probes: &[ResolvedSeatStaffing],
    judge: &ResolvedSeatStaffing,
    verify: Option<&ResolvedSeatStaffing>,
    request_changes: bool,
) -> StaffingSnapshot {
    fn one(s: &ResolvedSeatStaffing) -> SeatStaffingSnapshot {
        SeatStaffingSnapshot {
            name: s.name.clone(),
            role_id: s.role_id.clone(),
            model: seat_identifier(&s.pm),
            unmanaged: !s.pm.is_managed(),
            endpoint: seat_endpoint_host(&s.pm),
            k: s.k,
            passes: s.passes,
            n_ctx: s.pm.n_ctx,
            max_tokens: s.max_tokens,
            selector: s.selector.clone(),
            provenance: s.provenance.clone(),
        }
    }
    StaffingSnapshot {
        probes: probes.iter().map(one).collect(),
        judge: Some(one(judge)),
        verify: verify.map(one),
        request_changes,
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// (#2902) A managed LM Studio endpoint shows no host and no endpoint.
    #[test]
    fn seat_endpoint_shows_only_unmanaged_endpoints() {
        let pm = |ep: serde_json::Value| -> ProfileModel { ProfileModel::hosted_for_test("m", Some(1), ep) };
        let m = pm(serde_json::json!({ "managed": "lmstudio" }));
        assert!(seat_endpoint(&m).is_none());
        assert!(seat_endpoint_host(&m).is_none());
        assert_eq!(seat_identifier(&m), "darkmux:m");
        let hosted = pm(serde_json::json!({ "url": "https://tok@h.example/v1" }));
        assert!(seat_endpoint(&hosted).is_some());
        assert_eq!(seat_endpoint_host(&hosted).as_deref(), Some("h.example"));
        assert_eq!(seat_identifier(&hosted), "m");
    }
    use darkmux_types::ProfileModel;

    #[test]
    fn member_record_serializes_with_the_pre_move_shape() {
        let local = MemberRecord {
            model: "darkmux:probe-a".into(),
            seat: "example-probe".into(),
            draws: 2,
            wall_ms: 1500,
            total_tokens: 4200,
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&local).unwrap(),
            serde_json::json!({
                "model": "darkmux:probe-a",
                "seat": "example-probe",
                "draws": 2,
                "wall_ms": 1500,
                "total_tokens": 4200
            }),
            "a local (managed, no served_model) seat must not serialize unmanaged/endpoint/served_model at all"
        );

        let unmanaged = MemberRecord {
            model: "gpt-4o".into(),
            seat: "example-judge".into(),
            unmanaged: true,
            endpoint: Some("myorg.cognitiveservices.azure.com".into()),
            served_model: Some("gpt-4o-2024-08-06".into()),
            ..Default::default()
        };
        assert_eq!(
            serde_json::to_value(&unmanaged).unwrap(),
            serde_json::json!({
                "model": "gpt-4o",
                "seat": "example-judge",
                "draws": 0,
                "wall_ms": 0,
                "total_tokens": 0,
                "unmanaged": true,
                "endpoint": "myorg.cognitiveservices.azure.com",
                "served_model": "gpt-4o-2024-08-06"
            })
        );
    }

    /// Compares the serialized string: `to_value` is order-insensitive and misses a field reorder.
    #[test]
    fn step_record_with_known_items_serializes_with_the_pre_move_shape() {
        let step = StepRecord {
            step_id: "judge-pass1".into(),
            kind: "dispatch".into(),
            items_in: Some(134),
            items_out: Some(123),
            wall_ms: 87_000,
        };
        assert_eq!(
            serde_json::to_string(&step).unwrap(),
            r#"{"step_id":"judge-pass1","kind":"dispatch","items_in":134,"items_out":123,"wall_ms":87000}"#,
        );
    }

    #[test]
    fn serialization_is_actually_byte_identical_not_just_value_equal() {
        let step = StepRecord {
            step_id: "judge-pass1".into(),
            kind: "dispatch".into(),
            items_in: Some(134),
            items_out: Some(123),
            wall_ms: 87_000,
        };
        let reordered = serde_json::json!({
            "kind": "dispatch",
            "step_id": "judge-pass1",
            "wall_ms": 87000,
            "items_out": 123,
            "items_in": 134
        });
        assert_eq!(
            serde_json::to_value(&step).unwrap(),
            reordered,
            "to_value is order-insensitive — this passing is expected, not a guarantee of byte order"
        );
        assert_ne!(
            serde_json::to_string(&step).unwrap(),
            serde_json::to_string(&reordered).unwrap(),
            "the actual serialized bytes DO differ by field order — a to_value-only golden \
             would have silently let a real reorder through"
        );
    }

    #[test]
    fn step_record_omits_item_counts_when_unknown_never_a_lying_zero() {
        let step = StepRecord {
            // flow-action-guard:allow — a step id, not an action
            step_id: "dispatch.internal-step".into(),
            kind: "dispatch.internal".into(),
            items_in: None,
            items_out: None,
            wall_ms: 4_200,
        };
        let value = serde_json::to_value(&step).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                // flow-action-guard:allow — a step id, not an action
                "step_id": "dispatch.internal-step",
                "kind": "dispatch.internal",
                "wall_ms": 4200
            }),
            "an unknown item count must be ABSENT from the JSON, not present as 0 or null"
        );
        assert!(value.get("items_in").is_none(), "items_in must not appear at all when unknown");
        assert!(value.get("items_out").is_none(), "items_out must not appear at all when unknown");
    }

    fn staffing(name: &str, model: &str, k: u32) -> ResolvedSeatStaffing {
        ResolvedSeatStaffing {
            name: name.to_string(),
            role_id: Some(format!("review-{name}")),
            pm: ProfileModel { id: model.to_string(), n_ctx: Some(32_000), ..Default::default() },
            k,
            passes: 2,
            max_tokens: None,
            selector: None,
            provenance: None,
        }
    }

    fn unmanaged_pm(url: &str) -> ProfileModel {
        ProfileModel {
            id: "endpoint-model".to_string(),
            endpoint: Some(ModelEndpoint { url: Some(url.to_string()), ..Default::default() }),
            ..Default::default()
        }
    }

    fn staffing_unmanaged(name: &str, url: &str) -> ResolvedSeatStaffing {
        ResolvedSeatStaffing {
            name: name.to_string(),
            role_id: Some(format!("review-{name}")),
            pm: unmanaged_pm(url),
            k: 1,
            passes: 2,
            max_tokens: None,
            selector: None,
            provenance: None,
        }
    }


    /// (#1887) The strip must drop both the `@` and the token text.
    #[test]
    fn seat_endpoint_host_strips_token_userinfo_form() {
        let pm = unmanaged_pm("https://tok@proxy.example.com/v1");
        let host = seat_endpoint_host(&pm).expect("an unmanaged pm always yields a host");
        assert_eq!(host, "proxy.example.com");
        assert!(!host.contains('@'), "no userinfo delimiter may survive: {host:?}");
        assert!(!host.contains("tok"), "the token itself must not survive: {host:?}");
    }

    #[test]
    fn seat_endpoint_host_strips_user_pass_userinfo_form() {
        let pm = unmanaged_pm("https://user:pass@proxy.example.com/v1");
        let host = seat_endpoint_host(&pm).expect("an unmanaged pm always yields a host");
        assert_eq!(host, "proxy.example.com");
        assert!(!host.contains('@'), "no userinfo delimiter may survive: {host:?}");
        assert!(!host.contains("user"), "the username must not survive: {host:?}");
        assert!(!host.contains("pass"), "the password must not survive: {host:?}");
    }

    #[test]
    fn seat_endpoint_host_bare_host_is_unchanged() {
        let pm = unmanaged_pm("https://proxy.example.com/v1");
        let host = seat_endpoint_host(&pm).expect("an unmanaged pm always yields a host");
        assert_eq!(host, "proxy.example.com");
    }

    /// (#1887) One test suffices: both producers route through `seat_endpoint_host`.
    #[test]
    fn staffing_snapshot_strips_endpoint_userinfo_too() {
        let judge = staffing_unmanaged("example-judge", "https://tok@proxy.example.com/v1");

        let snap = staffing_snapshot(&[], &judge, None, false);

        let value = serde_json::to_value(&snap).unwrap();
        let endpoint = value["judge"]["endpoint"]
            .as_str()
            .expect("an unmanaged judge seat's snapshot must carry an endpoint host");
        assert_eq!(endpoint, "proxy.example.com");
        assert!(!endpoint.contains('@'), "no userinfo delimiter may survive: {endpoint:?}");
        assert!(!endpoint.contains("tok"), "the token itself must not survive: {endpoint:?}");
    }

    #[test]
    fn staffing_snapshot_serializes_with_the_pre_move_shape() {
        let probes = vec![staffing("example-probe-high", "probe-model", 1)];
        let judge = staffing("example-judge", "judge-model", 1);

        let snap = staffing_snapshot(&probes, &judge, None, false);

        assert_eq!(
            serde_json::to_value(&snap).unwrap(),
            serde_json::json!({
                "probes": [{
                    "name": "example-probe-high",
                    "role_id": "review-example-probe-high",
                    "model": seat_identifier(&probes[0].pm),
                    "k": 1,
                    "passes": 2,
                    "n_ctx": 32000
                }],
                "judge": {
                    "name": "example-judge",
                    "role_id": "review-example-judge",
                    "model": seat_identifier(&judge.pm),
                    "k": 1,
                    "passes": 2,
                    "n_ctx": 32000
                }
            }),
            "no verify seat and request_changes=false must both be absent from the JSON"
        );
    }

    #[test]
    fn staffing_snapshot_with_verify_and_request_changes_serializes_both() {
        let probes = vec![staffing("example-probe-high", "probe-model", 1)];
        let judge = staffing("example-judge", "judge-model", 1);
        let verify = staffing("example-verify", "verify-model", 1);

        let snap = staffing_snapshot(&probes, &judge, Some(&verify), true);

        let value = serde_json::to_value(&snap).unwrap();
        assert_eq!(value["request_changes"], serde_json::json!(true));
        assert_eq!(value["verify"]["name"], serde_json::json!("example-verify"));
        assert_eq!(value["verify"]["model"], serde_json::json!(seat_identifier(&verify.pm)));
    }

    /// (#2540) Fields pairing `#[serde(default)]` with `skip_serializing_if` must read back when absent.
    #[test]
    fn member_record_and_staffing_snapshot_round_trip_through_every_omitted_default() {
        let local_member = MemberRecord {
            model: "darkmux:probe-a".into(),
            seat: "example-probe".into(),
            draws: 2,
            wall_ms: 1500,
            total_tokens: 4200,
            ..Default::default()
        };
        let member_value = serde_json::to_value(&local_member).unwrap();
        assert!(
            member_value.get("unmanaged").is_none(),
            "std::ops::Not::not should have skipped MemberRecord::unmanaged"
        );
        let member_back: MemberRecord = serde_json::from_value(member_value)
            .unwrap_or_else(|e| panic!("a MemberRecord with unmanaged omitted must still deserialize: {e}"));
        assert_eq!(local_member, member_back);

        let probes = vec![staffing("example-probe-high", "probe-model", 1)];
        let judge = staffing("example-judge", "judge-model", 1);
        let snap = staffing_snapshot(&probes, &judge, None, false);

        let snap_value = serde_json::to_value(&snap).unwrap();
        assert!(
            snap_value["probes"][0].get("unmanaged").is_none(),
            "std::ops::Not::not should have skipped SeatStaffingSnapshot::unmanaged on the probe"
        );
        assert!(
            snap_value["judge"].get("unmanaged").is_none(),
            "std::ops::Not::not should have skipped SeatStaffingSnapshot::unmanaged on the judge"
        );
        assert!(
            snap_value.get("request_changes").is_none(),
            "std::ops::Not::not should have skipped StaffingSnapshot::request_changes"
        );

        // Breaks with "missing field" if `#[serde(default)]` is dropped while `skip_serializing_if` stays.
        let snap_back: StaffingSnapshot = serde_json::from_value(snap_value)
            .unwrap_or_else(|e| panic!("a StaffingSnapshot with every default omitted must still deserialize: {e}"));
        assert_eq!(snap, snap_back);
    }

    /// (#2540) JSON equality, not `PartialEq`, so the helper covers types that do not derive it.
    fn assert_omitted_defaults_read_back<T>(label: &str, value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let written = serde_json::to_value(value).unwrap_or_else(|e| panic!("{label} must serialize: {e}"));
        let read_back: T = serde_json::from_value(written.clone()).unwrap_or_else(|e| {
            panic!("{label}: every field its own skip_serializing_if omitted must read back — add #[serde(default)] to the one this names: {e}")
        });
        let rewritten = serde_json::to_value(&read_back).unwrap_or_else(|e| panic!("{label} must re-serialize: {e}"));
        assert_eq!(written, rewritten, "{label} did not survive the round trip unchanged");
    }

    /// (#2540) One line per TYPE, so a new skipped field is covered when added. Blind spot: a field whose
    /// `Default` fails its own skip predicate round-trips vacuously; give it a non-default case above.
    #[test]
    fn every_run_record_type_reads_back_what_it_omits() {
        assert_omitted_defaults_read_back("MemberRecord", &MemberRecord::default());
        assert_omitted_defaults_read_back("StaffingSnapshot", &StaffingSnapshot::default());

        // No `Default` on these two; their exhaustive struct literals make a new field a compile error here.
        let probes = vec![staffing("example-probe", "probe-model", 1)];
        let judge = staffing("example-judge", "judge-model", 1);
        let seat = staffing_snapshot(&probes, &judge, None, false)
            .probes
            .into_iter()
            .next()
            .expect("staffing_snapshot must carry the probe seat it was handed");
        assert_omitted_defaults_read_back("SeatStaffingSnapshot", &seat);

        assert_omitted_defaults_read_back(
            "StepRecord",
            &StepRecord {
                // flow-action-guard:allow — a step id, not an action
                step_id: "dispatch.internal-step".into(),
                kind: "dispatch.internal".into(),
                items_in: None,
                items_out: None,
                wall_ms: 4_200,
            },
        );
    }
}
