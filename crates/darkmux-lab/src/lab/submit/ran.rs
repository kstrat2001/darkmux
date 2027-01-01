//! Bundle format 10: what each run ran with, as its manifest recorded it then. Nothing here reads a profile, a
//! config or this machine. Why: #3395, #1257, #3320.

use super::{model_name, names_any, stack_string, Refusals};
use crate::lab::ending::Ending;
use crate::lab::ran_with::{CompactionRan, ModelRan, RanWith, RequestSent, RunHardware};
use darkmux_types::config_enum::ConfigEnum;
use darkmux_types::{config::DetectionPolicy, AssistantPrefill};
use darkmux_flow::payload::{Knob, KnobSource, KnobValue, RuntimeBounds};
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
/// As many as the site takes.
const MAX_SEATS: usize = 16;
const MAX_SERVED: usize = 20;
const MAX_FLAG: usize = 60;
/// Values that say how a server ran and can name nobody; any other word is withheld.
const KNOWN_WORDS: [&str; 24] = [
    "true", "false", "on", "off", "auto", "none", "all", "default", "metal", "cpu", "gpu", "mlx", "gguf", "f16", "bf16", "f32",
    "float16", "bfloat16", "float32", "q4_0", "q8_0", "4bit", "8bit", "int8",
];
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
        "limits": limits_json(ran.limits.as_ref(), request, asked_by_workload, why),
        "compaction": ran.compaction.as_ref().map(|c| compaction_json(c, why)),
        "sampling": request.map(|r| sampling_json(r, why)),
        "engine": ran.engine,
        "engineArgs": ran.engine_args.as_deref().map(|a| engine_args_json(a, names, why)),
        "systemSha256": sha256_written("systemSha256", ran.system_sha256.as_deref(), why),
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
        "model": model_name("ranWith.models.model", super::model_id_from(Some(&m.model)), why),
        "contextLength": m.n_ctx,
        "contextLengthFrom": m.n_ctx_from.map(word),
    })
}

/// A manifest is a file anybody can edit, and the site shows these as they are. Why: #3395.
fn written<'a>(key: &str, value: Option<&'a str>, is_one: impl Fn(&str) -> bool, why: &mut Vec<String>) -> Option<&'a str> {
    let value = value?;
    if !is_one(value) {
        why.push(format!("{key} withheld: what the run recorded is not one darkmux writes"));
        return None;
    }
    Some(value)
}

pub(super) fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_written<'a>(key: &str, value: Option<&'a str>, why: &mut Vec<String>) -> Option<&'a str> {
    written(key, value, is_sha256, why)
}

fn degeneracy_json(policy: &Knob, why: &mut Vec<String>) -> Value {
    let said = match &policy.value {
        Some(KnobValue::Text(t)) => Some(t.as_str()),
        Some(_) => Some(""),
        None => None,
    };
    let known = written("limits.degeneracyPolicy", said, |p| DetectionPolicy::TOKENS.contains(&p), why);
    if said.is_some() && known.is_none() { Value::Null } else { knob_json(policy) }
}

/// A `null` entry was not recorded; a `null` value inside one means no limit, which darkmux writes as 0 for these
/// three alone: the reply cap, the inactivity budget and one call's seconds. Why: #3074, #3866.
fn limits_json(bounds: Option<&RuntimeBounds>, request: Option<&RequestSent>, asked_by_workload: bool, why: &mut Vec<String>) -> Value {
    let whole = |pick: fn(&RuntimeBounds) -> Option<&Knob>| bounds.and_then(pick).map_or(Value::Null, knob_json);
    json!({
        "replyTokens": reply_cap_json(bounds, request, asked_by_workload),
        "reasoningCheckpointTokens": sent_or(
            bounds.and_then(|b| b.reasoning_checkpoint_interval_tokens.as_ref()),
            request.and_then(|r| r.reasoning_checkpoint_interval),
        ),
        "generationCheckpointTokens": sent_or(
            bounds.and_then(|b| b.generation_checkpoint_interval_tokens.as_ref()),
            request.and_then(|r| r.generation_checkpoint_interval),
        ),
        "stallRecoveries": sent_or(
            bounds.and_then(|b| b.max_stall_recoveries.as_ref()),
            request.and_then(|r| r.max_stall_recoveries),
        ),
        "turns": whole(|b| Some(&b.max_turns)),
        "totalTokens": whole(|b| Some(&b.max_tokens)),
        "inactivitySeconds": zero_is_no_limit(whole(|b| Some(&b.inactivity_timeout_seconds))),
        "callSeconds": request.and_then(|r| r.timeout_seconds).map(|s| zero_is_no_limit(limit(json!(s), json!("built-in")))),
        "turnDelayMs": whole(|b| b.turn_delay_ms.as_ref()),
        "feedbackInjection": whole(|b| b.feedback_injection.as_ref()),
        "degeneracyPolicy": bounds.and_then(|b| b.detection_degeneracy_policy.as_ref()).map(|p| degeneracy_json(p, why)),
        "sandboxMemoryBytes": bounds.and_then(|b| b.sandbox_memory.as_ref()).map(memory_json),
    })
}

fn limit(value: Value, from: Value) -> Value {
    json!({ "value": value, "from": from })
}

fn zero_is_no_limit(mut limit: Value) -> Value {
    if limit["value"] == 0 {
        limit["value"] = Value::Null;
    }
    limit
}

fn knob_json(k: &Knob) -> Value {
    limit(json!(k.value), word(k.source))
}

/// A null value is a sandbox that holds no limit.
fn memory_json(k: &Knob) -> Value {
    let bytes = match &k.value {
        Some(KnobValue::Text(t)) => darkmux_types::size::sandbox_memory_bytes(t).ok(),
        _ => None,
    };
    if k.value.is_some() && bytes.is_none() { Value::Null } else { limit(json!(bytes), word(k.source)) }
}

/// The value is the one in the request; the setting only says who chose it. A setting with no value is the
/// runtime's own default, which only the request can say.
fn sent_or(setting: Option<&Knob>, sent: Option<u64>) -> Value {
    let Some(sent) = sent else { return setting.filter(|k| k.value.is_some()).map_or(Value::Null, knob_json) };
    limit(json!(sent), word(setting.map_or(KnobSource::BuiltIn, |k| k.source)))
}

fn reply_cap_json(bounds: Option<&RuntimeBounds>, request: Option<&RequestSent>, asked_by_workload: bool) -> Value {
    let sent = request.and_then(|r| r.max_tokens);
    match (sent, asked_by_workload && bounds.is_none()) {
        (Some(n), true) => limit(json!(n), json!("workload")),
        // A setting with no value in it is no limit only when nothing was sent either.
        (None, _) if request.is_none() => Value::Null,
        _ => zero_is_no_limit(sent_or(bounds.map(|b| &b.max_tokens_per_call), sent)),
    }
}

fn compaction_json(c: &CompactionRan, why: &mut Vec<String>) -> Value {
    let is_strategy = |s: &str| serde_json::from_value::<darkmux_types::CompactionStrategy>(json!(s)).is_ok();
    json!({
        "triggerTokens": c.trigger_tokens,
        "thresholdTokens": c.threshold_tokens,
        "thresholdRatio": c.threshold_ratio,
        "strategy": written("compaction.strategy", Some(&c.strategy), is_strategy, why),
        "bailAfter": c.bail_after,
        "customInstructionsSha256": sha256_written("compaction.customInstructionsSha256", c.custom_instructions_sha256.as_deref(), why),
    })
}

/// The profile's own word, sent as it is, so its form is all there is to check.
fn is_effort(s: &str) -> bool {
    s.len() <= super::MAX_EFFORT && s.starts_with(|c: char| c.is_ascii_lowercase()) && !s.starts_with("sk-")
        && s.chars().all(|c| c.is_ascii_lowercase() || c == '-')
}

/// A `null` was not in the request: the server used its own default. So an effort that is withheld says so.
fn sampling_json(r: &RequestSent, why: &mut Vec<String>) -> Value {
    let effort = written("sampling.reasoningEffort", r.reasoning_effort.as_deref(), is_effort, why);
    let prefill = written("sampling.assistantPrefill", r.assistant_prefill.as_deref(), |p| AssistantPrefill::TOKENS.contains(&p), why);
    json!({
        "temperature": r.temperature,
        "reasoningEffort": effort.or(r.reasoning_effort.as_ref().map(|_| WITHHELD)),
        "assistantPrefill": prefill,
    })
}

fn role_json(r: &darkmux_flow::payload::DispatchRoleInputs, why: &mut Vec<String>) -> Value {
    json!({
        "id": stack_string("ranWith.role.id", Some(r.id.clone()), MAX_MODEL, why),
        "source": word(r.source),
        "jsonSha256": sha256_written("role.jsonSha256", Some(&r.json_sha256), why),
        "mdSha256": sha256_written("role.mdSha256", Some(&r.md_sha256), why),
        "preambleSha256": sha256_written("role.preambleSha256", r.preamble_sha256.as_deref(), why),
    })
}

/// A flag's name alone: what follows `=` is judged as a value. A longer one-dash flag can hold its value (`-psecret`).
fn is_flag(arg: &str) -> bool {
    let short = || arg.strip_prefix('-').filter(|name| name.len() <= 3);
    let name = arg.strip_prefix("--").or_else(short).unwrap_or_default();
    arg.len() <= MAX_FLAG
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
}

fn is_known_value(value: &str) -> bool {
    static NUMBER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let number = NUMBER.get_or_init(|| regex::Regex::new(r"^-?\d{1,9}(?:\.\d{1,6})?$").expect("valid pattern"));
    number.is_match(value) || KNOWN_WORDS.contains(&value.to_ascii_lowercase().as_str())
}

/// Flags whose value is a credential or names an account, which can be a number too.
const SECRET_WORDS: [&str; 24] = [
    "key", "apikey", "secret", "password", "passwd", "pass", "pwd", "pw", "passcode", "passphrase", "credential", "credentials",
    "auth", "bearer", "pin", "access", "user", "username", "userid", "login", "account", "phone", "email", "clientid",
];
/// Flags whose value is a machine or an address.
const HOST_WORDS: [&str; 18] = [
    "host", "hostname", "hosts", "ip", "bind", "addr", "address", "listen", "server", "servers", "url", "uri", "endpoint", "proxy",
    "peer", "peers", "rpc", "origin",
];

fn words_of(flag: &str) -> Vec<String> {
    let flag = flag.trim_start_matches('-').to_ascii_lowercase().replace('_', "-").replace("client-id", "clientid");
    flag.split('-').map(str::to_string).collect()
}

fn takes_a_secret(flag: &str) -> bool {
    let words = words_of(flag);
    words.iter().any(|w| SECRET_WORDS.contains(&w.as_str())) || words.last().is_some_and(|w| w == "token")
}

/// Part of an address reads as a decimal number (`10.0`).
fn is_part_of_an_address(flag: &str, value: &str) -> bool {
    value.contains('.') && words_of(flag).iter().any(|w| HOST_WORDS.contains(&w.as_str()))
}

fn is_private_to(flag: &str, value: &str) -> bool {
    takes_a_secret(flag) || is_part_of_an_address(flag, value)
}

/// As given when nothing in it can name a person, a file or a secret. Why: #3395.
fn shareable_arg(arg: &str, names: &[String]) -> String {
    let known = |arg: &str| (is_flag(arg) && !names_any(arg, names)) || is_known_value(arg);
    match arg.split_once('=') {
        _ if known(arg) => arg.to_string(),
        Some((flag, value)) if is_flag(flag) && known(flag) => {
            format!("{flag}={}", if is_known_value(value) && !is_private_to(flag, value) { value } else { WITHHELD })
        }
        _ => WITHHELD.to_string(),
    }
}

/// An allow-list, so what nobody thought of is withheld, and that it was is said.
fn engine_args_json(args: &[String], names: &[String], why: &mut Vec<String>) -> Vec<String> {
    let flags_before = std::iter::once("").chain(args.iter().map(String::as_str));
    let one = |(arg, before): (&String, &str)| match before.starts_with('-') && !arg.starts_with("--") && is_private_to(before, arg) {
        true => WITHHELD.to_string(),
        false => shareable_arg(arg, names),
    };
    let mut out: Vec<String> = args.iter().zip(flags_before).take(MAX_ARGS).map(one).collect();
    if args.len() > MAX_ARGS {
        out.push(WITHHELD.to_string());
    }
    let withheld = out.iter().filter(|a| a.ends_with(WITHHELD)).count();
    if withheld > 0 {
        why.push(format!("{withheld} of the model server's arguments withheld (only flags, numbers and a few known words are sent)"));
    }
    out
}

fn answered_by_several(run: &Value) -> bool {
    run[SERVED_MODELS].as_array().is_some_and(|names| names.len() > 1)
}

/// For a run that did not record its engine: what was read off this machine in its place. Why: #1257.
fn engine_read_now(run: &Value) -> Option<String> {
    const WORDS: [(&str, &str); 5] =
        [("engine", "engine"), ("engineBackend", "backend"), ("engineVersion", "engine version"), ("quant", "quantization"), ("weightsHash", "weights")];
    let keys = run[READ_AT_SUBMIT].as_array().filter(|keys| keys.contains(&json!("engine")))?;
    let read: Vec<&str> = WORDS.iter().filter(|(key, _)| keys.contains(&json!(key))).map(|(_, word)| *word).collect();
    let (last, rest) = read.split_last()?;
    let list = if rest.is_empty() { format!("{last} is") } else { format!("{} and {last} are", rest.join(", ")) };
    Some(format!("the run did not record its engine, so its {list} as of now"))
}

/// What a reader of the run should know that only format 10 has a key for.
pub(super) fn marks_of(run: &Value) -> Vec<String> {
    let listed = |key: &str| run[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let stated = listed(STATED);
    let engine_read = engine_read_now(run);
    let machine_read = run[READ_AT_SUBMIT].as_array().is_some_and(|keys| keys.contains(&json!("machine")));
    [
        (!stated.is_empty(), format!("you stated {stated}")),
        (machine_read, "the run did not record its machine, so this one is named as it is now".to_string()),
        (engine_read.is_some(), engine_read.unwrap_or_default()),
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
        for (key, models, most) in [("ranWith.models", &run[RAN_WITH]["models"], MAX_SEATS), (SERVED_MODELS, &run[SERVED_MODELS], MAX_SERVED)] {
            let n = models.as_array().map_or(0, Vec::len);
            if n > most {
                self.errs.push(format!("runs[{i}].{key}: {n} models, and the site takes at most {most}"));
            }
        }
    }
}

#[cfg(test)]
#[path = "ran_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "settings_tests.rs"]
mod settings;
