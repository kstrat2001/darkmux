//! Bundle format 10: what each run ran with, as its manifest recorded it then. Nothing here reads a profile, a
//! config or this machine. Why: #3395, #1257, #3320.

use super::{looks_like_path, looks_personal, names_any, stack_string, Refusals};
use crate::lab::ending::Ending;
use crate::lab::ran_with::{CompactionRan, ModelRan, RanWith, RequestSent, RunHardware};
use darkmux_flow::payload::{Knob, KnobSource, RuntimeBounds};
use serde_json::{json, Value};

pub(super) const RAN_SINCE: u64 = 10;
pub(super) const RAN_WITH: &str = "ranWith";
pub(super) const ENDING: &str = "ending";
/// (#3776) The eval document that graded, which the site can hash itself.
pub(super) const GRADER: &str = "graderSha256";
/// (#3397) Every model the replies named: `stack.servedModel` can say one only.
pub(super) const SERVED_MODELS: &str = "servedModels";
/// (#3312) What the run's sandbox could reach.
pub(super) const NETWORK: &str = "network";
/// The keys whose value the user typed.
pub(super) const STATED: &str = "stated";
/// The facts that are this machine's as of the submit, since the run recorded none. Why: #1257.
pub(super) const READ_AT_SUBMIT: &str = "readAtSubmit";
/// Replies the server broke off while the run went on. Why: #3999.
pub(super) const BROKEN_REPLIES: &str = "brokenReplies";
/// Every run carries each of them from format 10 on.
const RUN_KEYS: [&str; 8] = [RAN_WITH, ENDING, GRADER, SERVED_MODELS, STATED, NETWORK, BROKEN_REPLIES, READ_AT_SUBMIT];
/// What `isolation.network` may say.
const REACHES: [&str; 2] = ["model-endpoint", "open"];
const MAX_MODEL: usize = 200;
const MAX_ARGS: usize = 64;
const MAX_ARG: usize = 200;
/// Stands where an argument was, so the count still reads right.
pub const WITHHELD: &str = "(withheld)";

pub(super) fn recorded_hardware(manifest: &Value) -> Option<RunHardware> {
    serde_json::from_value(manifest.get("hardware").filter(|v| v.is_object())?.clone()).ok()
}

pub(super) fn recorded_ran_with(manifest: &Value) -> Option<RanWith> {
    serde_json::from_value(manifest.get("ran_with").filter(|v| v.is_object())?.clone()).ok()
}

/// `null` for a run that recorded nothing of it.
pub fn ran_with_from(manifest: &Value, names: &[String], why: &mut Vec<String>) -> Value {
    let Some(ran) = recorded_ran_with(manifest) else { return Value::Null };
    let asked_by_workload = manifest.get("max_completion_tokens").is_some_and(|v| !v.is_null());
    let request = ran.request.as_ref();
    json!({
        "models": ran.models.iter().map(|m| model_json(m, why)).collect::<Vec<_>>(),
        "limits": limits_json(ran.limits.as_ref(), request, asked_by_workload),
        "compaction": ran.compaction.as_ref().map(compaction_json),
        "sampling": request.map(sampling_json),
        "engineArgs": ran.engine_args.as_deref().map(|a| engine_args_json(a, names, why)),
        "systemSha256": ran.system_sha256,
        "role": ran.role.as_ref().map(|r| role_json(r, why)),
    })
}

/// `null` for a run that did not record it, and for a word this darkmux does not know.
pub(super) fn network_from(manifest: &Value) -> Value {
    let said = manifest.pointer("/isolation/network").and_then(Value::as_str);
    json!(said.filter(|w| REACHES.contains(w)))
}

/// `null` for an older run that completed, which every format can carry.
pub(super) fn ending_json(ending: &Ending, recorded: bool, completed: bool) -> Value {
    match ending {
        Ending::Broke { reason, by, .. } if recorded || !completed => json!({ "reason": reason, "causedBy": word(by) }),
        _ if recorded => json!({ "reason": "stop", "causedBy": null }),
        _ => Value::Null,
    }
}

fn word<T: serde::Serialize>(v: T) -> Value {
    serde_json::to_value(v).ok().filter(|w| w != "unknown").unwrap_or(Value::Null)
}

fn model_json(m: &ModelRan, why: &mut Vec<String>) -> Value {
    json!({
        "seat": word(m.seat),
        "model": stack_string("ranWith.models.model", super::model_id_from(Some(&m.model)), MAX_MODEL, why),
        "contextLength": m.n_ctx,
        "contextLengthFrom": m.n_ctx_from.map(word),
    })
}

/// A `null` entry was not recorded; a `null` value inside one means no limit.
fn limits_json(bounds: Option<&RuntimeBounds>, request: Option<&RequestSent>, asked_by_workload: bool) -> Value {
    let whole = |pick: fn(&RuntimeBounds) -> Option<&Knob>| bounds.and_then(pick).map_or(Value::Null, knob_json);
    json!({
        "replyTokens": reply_cap_json(bounds, request, asked_by_workload),
        "reasoningCheckpointTokens": sent_or(
            bounds.and_then(|b| b.reasoning_checkpoint_interval_tokens.as_ref()),
            request.and_then(|r| r.reasoning_checkpoint_interval),
        ),
        "turns": whole(|b| Some(&b.max_turns)),
        "totalTokens": whole(|b| Some(&b.max_tokens)),
        "inactivitySeconds": whole(|b| Some(&b.inactivity_timeout_seconds)),
        "callSeconds": request.and_then(|r| r.timeout_seconds).map(|s| limit(json!(s), json!("built-in"))),
        "turnDelayMs": whole(|b| b.turn_delay_ms.as_ref()),
        "feedbackInjection": whole(|b| b.feedback_injection.as_ref()),
        "degeneracyPolicy": whole(|b| b.detection_degeneracy_policy.as_ref()),
    })
}

fn limit(value: Value, from: Value) -> Value {
    json!({ "value": value, "from": from })
}

fn knob_json(k: &Knob) -> Value {
    limit(json!(k.value), word(k.source))
}

/// The value is the one in the request; the setting only says who chose it.
fn sent_or(setting: Option<&Knob>, sent: Option<u64>) -> Value {
    let Some(sent) = sent else { return setting.map_or(Value::Null, knob_json) };
    // The runtime writes no limit as 0.
    limit(json!(Some(sent).filter(|n| *n > 0)), word(setting.map_or(KnobSource::BuiltIn, |k| k.source)))
}

fn reply_cap_json(bounds: Option<&RuntimeBounds>, request: Option<&RequestSent>, asked_by_workload: bool) -> Value {
    let sent = request.and_then(|r| r.max_tokens);
    match (sent, asked_by_workload && bounds.is_none()) {
        (Some(n), true) => limit(json!(n), json!("workload")),
        // A setting with no value in it is no limit only when nothing was sent either.
        (None, _) if request.is_none() => Value::Null,
        _ => sent_or(bounds.map(|b| &b.max_tokens_per_call), sent),
    }
}

fn compaction_json(c: &CompactionRan) -> Value {
    json!({
        "triggerTokens": c.trigger_tokens,
        "thresholdTokens": c.threshold_tokens,
        "thresholdRatio": c.threshold_ratio,
        "strategy": c.strategy,
        "bailAfter": c.bail_after,
        "customInstructionsSha256": c.custom_instructions_sha256,
    })
}

/// A `null` was not in the request: the server used its own default.
fn sampling_json(r: &RequestSent) -> Value {
    json!({ "temperature": r.temperature, "reasoningEffort": r.reasoning_effort })
}

fn role_json(r: &darkmux_flow::payload::DispatchRoleInputs, why: &mut Vec<String>) -> Value {
    json!({
        "id": stack_string("ranWith.role.id", Some(r.id.clone()), MAX_MODEL, why),
        "source": word(r.source),
        "jsonSha256": r.json_sha256,
        "mdSha256": r.md_sha256,
        "preambleSha256": r.preamble_sha256,
    })
}

/// A flag whose value would be a credential.
fn takes_a_secret(flag: &str) -> bool {
    let flag = flag.trim_start_matches('-').to_ascii_lowercase().replace('_', "-");
    let words: Vec<&str> = flag.split('-').collect();
    words.iter().any(|w| matches!(*w, "key" | "apikey" | "secret" | "password" | "passwd" | "auth" | "bearer"))
        || words.last() == Some(&"token")
}

fn shareable_arg(arg: &str, names: &[String]) -> bool {
    arg.encode_utf16().count() <= MAX_ARG
        && !arg.chars().any(char::is_control)
        && !(looks_like_path(arg) || looks_personal(arg) || names_any(arg, names))
        && !arg.contains("://")
}

/// Each argument as given, or [`WITHHELD`]: a path, a credential or a name never leaves, and that one did not is said.
fn engine_args_json(args: &[String], names: &[String], why: &mut Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut after_secret = false;
    for arg in args.iter().take(MAX_ARGS) {
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(f, _)| (f, true));
        let secret = arg.starts_with('-') && takes_a_secret(flag);
        let keep = !after_secret && !(secret && inline) && shareable_arg(arg, names);
        out.push(if keep { arg.clone() } else { WITHHELD.to_string() });
        after_secret = secret && !inline;
    }
    if args.len() > MAX_ARGS {
        out.push(WITHHELD.to_string());
    }
    let withheld = out.iter().filter(|a| *a == WITHHELD).count();
    if withheld > 0 {
        why.push(format!("{withheld} of the model server's arguments withheld (a path, a name or a credential)"));
    }
    out
}

fn answered_by_several(run: &Value) -> bool {
    run[SERVED_MODELS].as_array().is_some_and(|names| names.len() > 1)
}

/// What a reader of the run should know that only format 10 has a key for.
pub(super) fn marks_of(run: &Value) -> Vec<String> {
    let listed = |key: &str| run[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let (stated, read_here) = (listed(STATED), listed(READ_AT_SUBMIT));
    [
        (!stated.is_empty(), format!("you stated {stated}")),
        (!read_here.is_empty(), "the run did not record its machine, so this one is named as it is now".to_string()),
        (answered_by_several(run), "more than one model answered it, so none is named".to_string()),
    ]
    .into_iter()
    .filter_map(|(there, what)| there.then_some(what))
    .collect()
}

/// Only what the released darkmux cannot share: its site reads up to 9, and must keep taking the rest. Why: #3395.
fn needs_ten(run: &Value) -> bool {
    !run[RAN_WITH].is_null() || !run[ENDING].is_null()
}

/// `Err` hands the runs back as they are: format 10.
pub(super) fn without_ran_with(mut runs: Vec<Value>) -> Result<Vec<Value>, Vec<Value>> {
    if runs.iter().any(needs_ten) {
        return Err(runs);
    }
    for run in runs.iter_mut().filter_map(Value::as_object_mut) {
        run.retain(|key, _| !RUN_KEYS.contains(&key.as_str()));
    }
    Ok(runs)
}

impl Refusals {
    /// Every run carries each key from format 10 on, and none below it.
    pub(super) fn ran(&mut self, i: usize, run: &Value, version: u64) {
        for key in RUN_KEYS {
            match (run.get(key).is_some(), version >= RAN_SINCE) {
                (true, false) => self.errs.push(format!("runs[{i}].{key}: unknown key below format {RAN_SINCE}")),
                (false, true) => self.errs.push(format!("runs[{i}].{key}: missing (use null when not recorded)")),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
#[path = "ran_tests.rs"]
mod tests;
