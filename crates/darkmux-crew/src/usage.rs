//! (#2902) The accounting writer: one `telemetry.tokens` record per model call, and a total anywhere is a
//! plain sum of them. Counts are never fabricated; `endpoint` is what darkmux invoked, never a classification.

use darkmux_types::execution_id::ExecutionId;

pub use darkmux_flow::payload::{CallKind, TokenSource, UsagePayload, UsagePurpose, UtilityErrorPayload, UtilityJobKind, UtilityStartPayload};

/// (#2914, #2915) The one definition of darkmux's utility jobs: every compactor call and every radio routing
/// call. No other code may hard-code this list.
pub fn utility_job(call_kind: CallKind, role_id: Option<&str>) -> Option<UtilityJobKind> {
    if call_kind == CallKind::Compaction {
        Some(UtilityJobKind::Compaction)
    } else if role_id == Some(crate::loader::RADIO_ROUTER_ROLE_ID) {
        Some(UtilityJobKind::RadioRouting)
    } else {
        None
    }
}

pub fn call_purpose(call_kind: CallKind, role_id: Option<&str>) -> UsagePurpose {
    if utility_job(call_kind, role_id).is_some() {
        UsagePurpose::Utility
    } else {
        UsagePurpose::Work
    }
}


/// (#2915) Echoed by a job's start and end so the viewer pairs them: routing has no session, and an
/// orphaned start must never absorb a later job's end.
pub fn mint_utility_job_id(job: UtilityJobKind) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    let job = serde_json::to_value(job).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    format!("{job}-{micros}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed))
}

/// A flow record's `ts` is whole-second; utility markers carry ms times.
pub fn unix_ms_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// (#2915) A sub-second job's start and end share a whole-second `ts`; these stamps keep them apart.
pub fn stamp_utility_end(payload: &mut UsagePayload, job_id: &str, started_at_ms: u64, ended_at_ms: u64) {
    payload.job_id = Some(job_id.to_string());
    payload.ended_at_ms = Some(ended_at_ms);
    payload.duration_ms = Some(ended_at_ms.saturating_sub(started_at_ms));
}

pub fn utility_error_payload(
    job: UtilityJobKind,
    model: &str,
    job_id: &str,
    started_at_ms: u64,
    ended_at_ms: u64,
) -> UtilityErrorPayload {
    UtilityErrorPayload {
        job,
        model: model.to_string(),
        job_id: job_id.to_string(),
        ended_at_ms,
        duration_ms: ended_at_ms.saturating_sub(started_at_ms),
    }
}

/// (#2915) `stall_after_ms` rides on the record so the viewer never guesses a bound the host already knows.
pub fn utility_start_payload(
    job: UtilityJobKind,
    job_id: &str,
    model: &str,
    serves: Option<&str>,
    stall_after_ms: u64,
    started_at_ms: u64,
) -> UtilityStartPayload {
    UtilityStartPayload {
        job,
        job_id: job_id.to_string(),
        model: model.to_string(),
        stall_after_ms,
        started_at_ms,
        serves: serves.map(str::to_string),
        generation: None,
        step_id: None,
        context: None,
    }
}

pub fn utility_marker_record(job_role_id: &str, model: &str, payload: darkmux_flow::Payload) -> darkmux_flow::FlowRecord {
    let mut rec = utility_record(job_role_id, model, payload);
    // A marker pairs with its job by `job_id`, so it carries no execution id.
    rec.execution_id = None;
    if rec.action == darkmux_flow::FlowAction::UtilityError {
        rec.level = darkmux_flow::Level::Warn;
    }
    rec.source = Some(darkmux_flow::FlowSource::Utility);
    rec
}

#[derive(Clone, Copy, Debug)]
pub struct CallFacts<'a> {
    pub call_kind: CallKind,
    /// (#2914) Read only by [`call_purpose`]; a step runs no role (`None`).
    pub role_id: Option<&'a str>,
    pub requested_model: &'a str,
    pub reported_model: Option<&'a str>,
    pub endpoint: &'a str,
    /// (#2902) What an endpoint's rolling-window budget sums by; the `endpoint` label is display, not a key.
    pub endpoint_id: Option<&'a str>,
}

pub fn usage_payload(facts: &CallFacts<'_>, counts: &darkmux_trajectory::UsageCounts) -> UsagePayload {
    let reported = counts.reported();
    let count = |value: Option<u64>| if reported { value } else { None };
    UsagePayload {
        call_kind: Some(facts.call_kind),
        purpose: Some(call_purpose(facts.call_kind, facts.role_id)),
        requested_model: Some(facts.requested_model.to_string()),
        endpoint: Some(facts.endpoint.to_string()),
        job: utility_job(facts.call_kind, facts.role_id),
        reported_model: facts.reported_model.map(str::to_string),
        endpoint_id: facts.endpoint_id.map(str::to_string),
        token_source: Some(if reported { TokenSource::Provider } else { TokenSource::Absent }),
        prompt_tokens: count(counts.prompt),
        completion_tokens: count(counts.completion),
        total_tokens: count(counts.total_tokens()),
        reasoning_tokens: count(counts.reasoning),
        cached_tokens: count(counts.cached),
        cache_write_tokens: count(counts.cache_write),
        turn_seq: None,
        index: None,
        generation: None,
        parent_role_id: None,
        parent_model: None,
        job_id: None,
        ended_at_ms: None,
        duration_ms: None,
        step_id: None,
        context: None,
    }
}

/// (#2914) No session and no bookends (contract 2): `handle` is the job's role id. Built beside the
/// payload writer so the two cannot drift.
pub fn utility_usage_record(job_role_id: &str, model: &str, execution: &ExecutionId, payload: UsagePayload) -> darkmux_flow::FlowRecord {
    sessionless_usage_record(job_role_id, model, execution, payload)
}

/// Shared with the `doctor --probe` call, so neither drifts from what the breakdown reads.
pub fn sessionless_usage_record(handle: &str, model: &str, execution: &ExecutionId, payload: UsagePayload) -> darkmux_flow::FlowRecord {
    darkmux_flow::FlowRecord {
        execution_id: Some(execution.clone()),
        source: Some(darkmux_flow::FlowSource::Tokens),
        ..utility_record(handle, model, darkmux_flow::Payload::TelemetryTokens(payload))
    }
}

fn utility_record(job_role_id: &str, model: &str, payload: darkmux_flow::Payload) -> darkmux_flow::FlowRecord {
    darkmux_flow::FlowRecord {
        ts: darkmux_flow::ts_utc_now(),
        level: darkmux_flow::Level::Info,
        category: darkmux_flow::Category::Telemetry,
        tier: darkmux_flow::Tier::Darkmux,
        stage: darkmux_flow::Stage::Dispatch,
        action: payload.action(),
        handle: job_role_id.to_string(),
        phase_id: None,
        session_id: None,
        execution_id: None,
        source: None,
        model: Some(model.to_string()),
        reasoning: None,
        mission_id: None,
        machine_id: None,
        machine_uid: None,
        prev_hash: None,
        hash: None,
        payload: Some(payload),
    }
}

/// The host-side address, so every path to the same LM Studio records the same string (the container's
/// `host.docker.internal` rewrite is transport), without its credentials.
pub fn lmstudio_endpoint(base_override: Option<&str>) -> String {
    let base = base_override
        .map(str::to_string)
        .unwrap_or_else(darkmux_types::config_access::lmstudio_url);
    darkmux_types::url_authority::redact_url(&darkmux_types::endpoint::lmstudio_v1_base(&base))
}

#[cfg(test)]
pub(crate) fn assert_one_usage_record<'a>(
    records: &'a [serde_json::Value],
    kind: CallKind,
    path: &str,
) -> &'a serde_json::Value {
    let usage: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["category"] == "telemetry" && r["source"] == "tokens")
        .collect();
    assert_eq!(
        usage.len(),
        1,
        "{path}: one model call must emit exactly one `telemetry.tokens` record, got {usage:#?}"
    );
    let rec = usage[0];
    // flow-action-guard:allow — a test-only assertion on the wire form
    assert_eq!(rec["action"], "telemetry.tokens", "{path}");
    let p = &rec["payload"];
    assert_eq!(p["call_kind"], serde_json::json!(kind), "{path}: call_kind: {p}");
    assert!(
        serde_json::from_value::<UsagePurpose>(p["purpose"].clone()).is_ok(),
        "{path}: every usage record carries a `purpose`: {p}"
    );
    assert!(
        p["requested_model"].as_str().is_some_and(|s| !s.is_empty()),
        "{path}: requested_model: {p}"
    );
    assert!(
        p["endpoint"].as_str().is_some_and(|s| !s.is_empty()),
        "{path}: endpoint: {p}"
    );
    assert!(
        p["token_source"] == "provider" || p["token_source"] == "absent",
        "{path}: token_source: {p}"
    );
    rec
}

// (#2902) Reading a usage record back, the twin of `ui/src/lib/usageRecords.ts`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageAmount {
    /// A lower bound when a half is missing; the endpoint budget counts it as the call's known spend.
    pub total: u64,
    pub prompt: u64,
    pub completion: u64,
    pub cached: Option<u64>,
    pub purpose: UsagePurpose,
    pub reported: bool,
    /// `None` when unknown; the endpoint budget reads it to know whether `total` is the full spend.
    pub spend: Option<u64>,
}

pub fn is_usage_record(v: &serde_json::Value) -> bool {
    let category = v.get("category").and_then(|x| x.as_str());
    (category == Some("telemetry") && darkmux_flow::reader::source_of(v) == Some(darkmux_flow::FlowSource::Tokens))
        || darkmux_flow::reader::action_of(v) == Some(darkmux_flow::FlowAction::TelemetryTokens)
}

pub fn payload_of(v: &serde_json::Value) -> &serde_json::Value {
    static EMPTY: serde_json::Value = serde_json::Value::Null;
    v.get("payload").unwrap_or(&EMPTY)
}

/// `2^53`, the edge of a JS number's integer range: the viewer's twin spells the same constant.
pub const MAX_COUNT: u64 = 1 << 53;

/// The value domain shared with the viewer's `num`: a negative count is not a count.
fn num(v: Option<&serde_json::Value>) -> u64 {
    let Some(x) = v else { return 0 };
    if let Some(u) = x.as_u64() {
        return u.min(MAX_COUNT);
    }
    match x.as_f64() {
        // The clamp is what keeps the two twins on one edge.
        Some(f) if f.is_finite() && f > 0.0 => (f as u64).min(MAX_COUNT),
        _ => 0,
    }
}

/// A reported `-3` for `cached_tokens` is a reported 0, not an absence.
fn is_finite_number(v: &serde_json::Value) -> bool {
    v.as_u64().is_some() || v.as_i64().is_some() || v.as_f64().is_some_and(f64::is_finite)
}

/// Records before flow schema 1.59.0 carry no `purpose`: a compactor call is utility, anything else work.
pub fn usage_purpose(payload: &serde_json::Value) -> UsagePurpose {
    if let Some(p) = payload.get("purpose") {
        if let Ok(purpose) = serde_json::from_value::<UsagePurpose>(p.clone()) {
            return purpose;
        }
    }
    let compaction = payload
        .get("call_kind")
        .and_then(|k| serde_json::from_value::<CallKind>(k.clone()).ok())
        == Some(CallKind::Compaction);
    if compaction {
        UsagePurpose::Utility
    } else {
        UsagePurpose::Work
    }
}

pub fn has_any_token_counts(p: &serde_json::Value) -> bool {
    num(p.get("total_tokens")) > 0
        || num(p.get("prompt_tokens")) > 0
        || num(p.get("completion_tokens")) > 0
}

pub fn amount_of(p: &serde_json::Value) -> UsageAmount {
    let prompt = num(p.get("prompt_tokens"));
    let completion = num(p.get("completion_tokens"));
    // One token rule, so the reader cannot drift from the run total (#3067).
    let total = darkmux_trajectory::UsageCounts {
        prompt: Some(prompt),
        completion: Some(completion),
        total: Some(num(p.get("total_tokens"))),
        ..Default::default()
    }
    .floor_tokens();
    let cached = p.get("cached_tokens").filter(|c| is_finite_number(c)).map(|c| num(Some(c)));
    UsageAmount {
        total,
        prompt,
        completion,
        cached,
        purpose: usage_purpose(p),
        reported: has_any_token_counts(p),
        spend: darkmux_trajectory::UsageCounts::from_provider(p).total_tokens(),
    }
}

pub fn usage_contribution(v: &serde_json::Value) -> Option<UsageAmount> {
    if !is_usage_record(v) {
        return None;
    }
    Some(amount_of(payload_of(v)))
}

#[cfg(test)]
mod tests {

    #[test]
    fn endpoint_id_is_written_only_for_a_named_endpoint() {
        let facts = |endpoint_id| CallFacts {
            call_kind: CallKind::SingleShot,
            role_id: None,
            requested_model: "m",
            reported_model: None,
            endpoint: "h/m",
            endpoint_id,
        };
        let counts = darkmux_trajectory::UsageCounts { total: Some(5), ..Default::default() };
        assert_eq!(usage_payload(&facts(Some("azure")), &counts).endpoint_id.as_deref(), Some("azure"));
        assert!(usage_payload(&facts(None), &counts).endpoint_id.is_none());
        assert_eq!(usage_payload(&facts(Some("azure")), &darkmux_trajectory::UsageCounts::default()).endpoint_id.as_deref(), Some("azure"), "an absent-usage record still names its endpoint");
    }
    #[test]
    fn the_record_reader_and_the_run_total_agree_on_every_shape_of_half_reported_call() {
        let facts = CallFacts { call_kind: CallKind::SingleShot, role_id: None, requested_model: "m", reported_model: None, endpoint: "h/m", endpoint_id: None };
        let opt = |on: bool, v: u64| on.then_some(v);
        for (mask, reported_total) in (0..8u8).flat_map(|m| [(m, 1000u64), (m, 0)]) {
            let counts = darkmux_trajectory::UsageCounts {
                prompt: opt(mask & 1 != 0, 900),
                completion: opt(mask & 2 != 0, 40),
                total: opt(mask & 4 != 0, reported_total),
                ..Default::default()
            };
            let record = serde_json::to_value(usage_payload(&facts, &counts)).unwrap();
            assert_eq!(amount_of(&record).total, counts.floor_tokens(), "counts {counts:?}");
            let mut sum = darkmux_trajectory::TokenSum::default();
            sum.add(&counts);
            assert_eq!(sum.total, amount_of(&record).total, "counts {counts:?}");
        }
    }

    #[test]
    fn the_usage_record_carries_cache_writes_as_their_own_count() {
        let facts = CallFacts { call_kind: CallKind::SingleShot, role_id: None, requested_model: "m", reported_model: None, endpoint: "h/m", endpoint_id: None };
        let counts = darkmux_trajectory::UsageCounts { prompt: Some(110), completion: Some(5), cached: Some(80), cache_write: Some(20), ..Default::default() };
        let record = serde_json::to_value(usage_payload(&facts, &counts)).unwrap();
        assert_eq!((record["cached_tokens"].as_u64(), record["cache_write_tokens"].as_u64()), (Some(80), Some(20)), "{record}");
        let plain = serde_json::to_value(usage_payload(&facts, &darkmux_trajectory::UsageCounts { prompt: Some(1), ..Default::default() })).unwrap();
        assert!(plain.get("cache_write_tokens").is_none(), "an unreported write is absent: {plain}");
    }

    #[test]
    fn the_value_domain_reader_reads_what_the_typed_writer_writes() {
        let facts = CallFacts {
            call_kind: CallKind::SingleShot,
            role_id: None,
            requested_model: "m",
            reported_model: None,
            endpoint: "h/m",
            endpoint_id: Some("azure"),
        };
        let counts = darkmux_trajectory::UsageCounts { total: Some(42), prompt: Some(30), completion: Some(12), cached: Some(7), ..Default::default() };
        let record = serde_json::json!({
            "category": "telemetry",
            "action": "telemetry.tokens",
            "payload": serde_json::to_value(usage_payload(&facts, &counts)).unwrap(),
        });
        let amount = usage_contribution(&record).expect("a telemetry.tokens record is a usage record");
        assert_eq!((amount.total, amount.prompt, amount.completion, amount.cached), (42, 30, 12, Some(7)));
        assert!(amount.reported);
        assert_eq!(amount.purpose, call_purpose(CallKind::SingleShot, None));

        let unreported = serde_json::json!({
            "category": "telemetry",
            "action": "telemetry.tokens",
            "payload": serde_json::to_value(usage_payload(&facts, &darkmux_trajectory::UsageCounts::default())).unwrap(),
        });
        let amount = usage_contribution(&unreported).expect("still a usage record");
        assert!(!amount.reported, "a call that reported nothing sums as unreported, not as zero spend");
        assert_eq!((amount.total, amount.cached), (0, None));
    }

    use super::*;

    fn facts(reported: Option<&'static str>) -> CallFacts<'static> {
        CallFacts {
            endpoint_id: None,
            call_kind: CallKind::SingleShot,
            role_id: None,
            requested_model: "m",
            reported_model: reported,
            endpoint: "http://h:1234/v1",
        }
    }

    #[test]
    fn provider_total_wins_over_the_sum() {
        let p = serde_json::to_value(usage_payload(
            &facts(Some("served")),
            &darkmux_trajectory::UsageCounts {
                prompt: Some(10),
                completion: Some(5),
                total: Some(40),
                ..Default::default()
            },
        )).unwrap();
        assert_eq!(p["total_tokens"], 40);
        assert_eq!(p["token_source"], "provider");
        assert_eq!(p["reported_model"], "served");
        assert_eq!(p["call_kind"], "single_shot");
    }

    #[test]
    fn purpose_names_darkmux_utility_jobs_and_nothing_else() {
        let purpose = |call_kind, role_id| {
            let f = CallFacts {
                endpoint_id: None,
                call_kind,
                role_id,
                requested_model: "m",
                reported_model: None,
                endpoint: "http://h:1234/v1",
            };
            usage_payload(&f, &darkmux_trajectory::UsageCounts::default()).purpose
        };
        let utility = Some(UsagePurpose::Utility);
        let work = Some(UsagePurpose::Work);
        assert_eq!(purpose(CallKind::Compaction, Some("compactor")), utility, "compactor call");
        assert_eq!(purpose(CallKind::Compaction, None), utility, "compactor call, no role");
        assert_eq!(
            purpose(CallKind::SingleShot, Some(crate::loader::RADIO_ROUTER_ROLE_ID)),
            utility,
            "radio routing (single-shot)"
        );
        assert_eq!(
            purpose(CallKind::Turn, Some(crate::loader::RADIO_ROUTER_ROLE_ID)),
            utility,
            "radio routing (container turn)"
        );
        assert_eq!(purpose(CallKind::Turn, Some("coder")), work, "a coder turn");
        assert_eq!(purpose(CallKind::SingleShot, Some("radio-host")), work, "another role's single-shot");
        assert_eq!(purpose(CallKind::SingleShot, None), work, "a single-shot step");
        assert_eq!(purpose(CallKind::MapItem, None), work, "a map item");
    }

    #[test]
    fn a_utility_usage_record_names_its_job_and_work_carries_none() {
        let payload = |call_kind, role_id| {
            let f = CallFacts {
                endpoint_id: None,
                call_kind,
                role_id,
                requested_model: "m",
                reported_model: None,
                endpoint: "http://h:1234/v1",
            };
            usage_payload(&f, &darkmux_trajectory::UsageCounts::default())
        };
        assert_eq!(payload(CallKind::Compaction, Some("compactor")).job, Some(UtilityJobKind::Compaction));
        assert_eq!(
            payload(CallKind::SingleShot, Some(crate::loader::RADIO_ROUTER_ROLE_ID)).job,
            Some(UtilityJobKind::RadioRouting)
        );
        let work = serde_json::to_value(payload(CallKind::Turn, Some("coder"))).unwrap();
        assert!(work.get("job").is_none(), "work names no job: {work}");
    }

    #[test]
    fn utility_job_is_the_single_definition_purpose_reads() {
        assert_eq!(utility_job(CallKind::Compaction, None), Some(UtilityJobKind::Compaction));
        assert_eq!(
            utility_job(CallKind::Turn, Some(crate::loader::RADIO_ROUTER_ROLE_ID)),
            Some(UtilityJobKind::RadioRouting)
        );
        assert_eq!(utility_job(CallKind::MapItem, None), None);
        assert_eq!(utility_job(CallKind::SingleShot, Some("radio-host")), None);
    }

    #[test]
    fn utility_start_payload_names_job_model_bound_and_what_it_serves() {
        let p = serde_json::to_value(utility_start_payload(UtilityJobKind::Compaction, "j-1", "darkmux:u4b", Some("sid-1"), 600_000, 5)).unwrap();
        assert_eq!(p["job_id"], "j-1");
        assert_eq!(p["started_at_ms"], 5);
        assert_eq!(p["job"], "compaction");
        assert_eq!(p["model"], "darkmux:u4b");
        assert_eq!(p["serves"], "sid-1");
        assert_eq!(p["stall_after_ms"], 600_000);
        let r = utility_start_payload(UtilityJobKind::RadioRouting, "j-2", "u4b", None, 30_000, 5);
        assert!(serde_json::to_value(&r).unwrap().get("serves").is_none(), "absent, never null: {r:?}");
        let rec = utility_marker_record("radio-router", "u4b", darkmux_flow::Payload::UtilityStart(r));
        assert_eq!(rec.action, darkmux_flow::FlowAction::UtilityStart);
        assert_eq!(rec.source, Some(darkmux_flow::FlowSource::Utility));
        assert!(rec.session_id.is_none(), "a host-side utility job has no session");
    }

    #[test]
    fn utility_job_ids_are_unique_even_within_one_microsecond() {
        let ids: std::collections::BTreeSet<String> =
            (0..2000).map(|_| mint_utility_job_id(UtilityJobKind::RadioRouting)).collect();
        assert_eq!(ids.len(), 2000);
        assert!(ids.iter().all(|i| i.starts_with("radio_routing-")));
    }

    /// The generated TS binding carries the same union, so a serde rename is a visible change.
    #[test]
    fn wire_spellings_are_snake_case() {
        assert_eq!(serde_json::json!(UtilityJobKind::Compaction), "compaction");
        assert_eq!(serde_json::json!(UtilityJobKind::RadioRouting), "radio_routing");
        assert_eq!(serde_json::json!(UsagePurpose::Work), "work");
        assert_eq!(serde_json::json!(UsagePurpose::Utility), "utility");
        assert_eq!(serde_json::json!(CallKind::SingleShot), "single_shot");
        assert_eq!(serde_json::json!(CallKind::MapItem), "map_item");
        assert_eq!(serde_json::json!(CallKind::Compaction), "compaction");
        assert_eq!(serde_json::json!(CallKind::Turn), "turn");
    }

    #[test]
    fn a_split_without_a_total_sums() {
        let p = serde_json::to_value(usage_payload(
            &facts(None),
            &darkmux_trajectory::UsageCounts {
                prompt: Some(10),
                completion: Some(5),
                ..Default::default()
            },
        )).unwrap();
        assert_eq!(p["total_tokens"], 15);
        assert!(p.get("reported_model").is_none(), "absent, not null: {p}");
        assert!(
            p.get("reasoning_tokens").is_none(),
            "unreported count omitted: {p}"
        );
    }

    #[test]
    fn no_usage_block_is_absent_with_no_counts() {
        let p = serde_json::to_value(usage_payload(&facts(None), &darkmux_trajectory::UsageCounts::default())).unwrap();
        assert_eq!(p["token_source"], "absent");
        for k in [
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "reasoning_tokens",
            "cached_tokens",
        ] {
            assert!(p.get(k).is_none(), "{k} must not be fabricated: {p}");
        }
    }

    #[test]
    fn lmstudio_endpoint_normalizes_to_the_v1_root() {
        assert_eq!(
            lmstudio_endpoint(Some("http://h:1234/")),
            "http://h:1234/v1"
        );
        assert_eq!(
            lmstudio_endpoint(Some("http://h:1234/v1")),
            "http://h:1234/v1"
        );
        // Why: #3726.
        assert_eq!(lmstudio_endpoint(Some("http://kain:s3cret@h:1234")), "http://redacted-by-darkmux@h:1234/v1");
    }
}
