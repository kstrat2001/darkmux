//! Every setting that reaches a run is either in the bundle or left out for a reason written here. A new one fails
//! until somebody chooses. Why: #3395.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

enum Choice {
    /// Where the bundle's run says it.
    Sent(&'static str),
    LeftOut(&'static str),
}
use Choice::{LeftOut, Sent};

const PACE: &str = "rests between calls: it changes how long a run takes, never what a call carries";
const ELSEWHERE: &str = "not read on a lab run's path";
const DISPLAY: &str = "what darkmux shows or keeps, not what it runs";
const ONE_RUN: &str = "one value of every run darkmux makes, which its version and commit name";
const WIRE: &str = "an address, a wire form or a credential; the model and the engine are sent";

/// `config.json`'s `runtime`, `sandbox` and `power`. Each has an environment variable of the same meaning.
const SETTINGS: [(&str, Choice); 44] = [
    ("runtime.inactivity_timeout_seconds", Sent("/ranWith/limits/inactivitySeconds")),
    ("runtime.max_turns", Sent("/ranWith/limits/turns")),
    ("runtime.max_tokens", Sent("/ranWith/limits/totalTokens")),
    ("runtime.max_tokens_per_call", Sent("/ranWith/limits/replyTokens")),
    ("runtime.reasoning_checkpoint_interval_tokens", Sent("/ranWith/limits/reasoningCheckpointTokens")),
    ("runtime.generation_checkpoint_interval_tokens", Sent("/ranWith/limits/generationCheckpointTokens")),
    ("runtime.max_stall_recoveries", Sent("/ranWith/limits/stallRecoveries")),
    ("runtime.feedback_injection", Sent("/ranWith/limits/feedbackInjection")),
    ("runtime.turn_delay_ms", Sent("/ranWith/limits/turnDelayMs")),
    ("runtime.detection.degeneracy.policy", Sent("/ranWith/limits/degeneracyPolicy")),
    ("runtime.sandbox", Sent("/isolation/sandbox")),
    ("runtime.tests_on_host", Sent("/isolation/tests")),
    ("sandbox.memory", Sent("/ranWith/limits/sandboxMemoryBytes")),
    ("runtime.container_user", LeftOut("who owns the files in a Docker sandbox; the commands and their rights in the workspace are the same")),
    ("runtime.model_load_timeout_seconds", LeftOut("a model that did not load never ran")),
    ("runtime.memory.pressure_gate", LeftOut("it refuses a start, and a refused run has no result")),
    ("runtime.default_role", Sent("/ranWith/role")),
    ("runtime.step_command_timeout_seconds", LeftOut("bounds a mission's own step commands")),
    ("runtime.mission_wall_clock_timeout_seconds", LeftOut("bounds a mission, not a lab run")),
    ("runtime.dispatch_free_concurrency", LeftOut(ELSEWHERE)),
    ("runtime.local_dispatch_concurrency", LeftOut(ELSEWHERE)),
    ("runtime.strict_selection", LeftOut("it refuses a start, and a refused run has no result")),
    ("runtime.injected_context_fraction", LeftOut("a mission's brief only")),
    ("runtime.check_updates", LeftOut(DISPLAY)),
    ("runtime.daemon_cors_origins", LeftOut(DISPLAY)),
    ("runtime.acp_idle_exit_minutes", LeftOut(DISPLAY)),
    ("runtime.host_sampler_interval_ms", LeftOut(DISPLAY)),
    ("runtime.live_sample_ms", LeftOut(DISPLAY)),
    ("runtime.liveness_retention_hours", LeftOut(DISPLAY)),
    ("runtime.verbose", LeftOut(DISPLAY)),
    ("runtime.thermal.enabled", LeftOut(PACE)),
    ("runtime.thermal.pause_at", LeftOut(PACE)),
    ("runtime.thermal.resume_at", LeftOut(PACE)),
    ("runtime.thermal.resume_hold_ms", LeftOut(PACE)),
    ("runtime.thermal.max_pause_ms", LeftOut(PACE)),
    ("runtime.thermal.min_cpu_speed_limit_pct", LeftOut(PACE)),
    ("runtime.thermal.speed_limit_hold_samples", LeftOut(PACE)),
    ("runtime.thermal.duty_delay_ms", LeftOut(PACE)),
    ("runtime.thermal.ratchet_factor", LeftOut(PACE)),
    ("runtime.thermal.episode_threshold", LeftOut(PACE)),
    ("runtime.thermal.tier4_enabled", LeftOut(PACE)),
    ("power.min_battery_pct", LeftOut(PACE)),
    ("power.refuse_start_below_min", LeftOut("it refuses a start, and a refused run has no result")),
    ("power.pause_running_below_min", LeftOut(PACE)),
];

/// The runtime program's own arguments: what a profile, a role or a caller can set reaches it as one of these.
const ARGUMENTS: [(&str, Choice); 34] = [
    ("model", Sent("/ranWith/models")),
    ("prompt", LeftOut("the eval's own, at the commit the bundle names")),
    ("system", Sent("/ranWith/systemSha256")),
    ("resume_checkpoint_path", LeftOut("a lab run is never resumed by hand, and a rest resumes as it was")),
    ("role_id", Sent("/ranWith/role")),
    ("execution_id", LeftOut("a name in darkmux's own records")),
    ("response_schema", LeftOut("no lab dispatch sets one")),
    ("streaming", LeftOut(ONE_RUN)),
    ("json_mode", LeftOut("how the runtime prints its own answer")),
    ("allowed_tools", LeftOut("the role's, whose hash is sent")),
    ("max_turns", Sent("/ranWith/limits/turns")),
    ("max_tokens", Sent("/ranWith/limits/totalTokens")),
    ("max_tokens_per_call", Sent("/ranWith/limits/replyTokens")),
    ("reasoning_checkpoint_interval", Sent("/ranWith/limits/reasoningCheckpointTokens")),
    ("generation_checkpoint_interval", Sent("/ranWith/limits/generationCheckpointTokens")),
    ("max_stall_recoveries", Sent("/ranWith/limits/stallRecoveries")),
    ("feedback_templates", LeftOut("the role's, whose hash is sent")),
    ("compact_threshold_tokens", Sent("/ranWith/compaction/thresholdTokens")),
    ("compactor_model", Sent("/ranWith/models")),
    ("compactor_context_window", Sent("/ranWith/models")),
    ("compact_threshold_ratio", Sent("/ranWith/compaction/thresholdRatio")),
    ("context_window", Sent("/ranWith/models")),
    ("compact_strategy", Sent("/ranWith/compaction/strategy")),
    ("bail_after_compactions", Sent("/ranWith/compaction/bailAfter")),
    ("compactor_custom_instructions", Sent("/ranWith/compaction/customInstructionsSha256")),
    ("base_url", LeftOut(WIRE)),
    ("chat_url", LeftOut(WIRE)),
    ("dialect", LeftOut(WIRE)),
    ("assistant_prefill", Sent("/ranWith/sampling/assistantPrefill")),
    ("auth_header_stdin", LeftOut(WIRE)),
    ("endpoints", LeftOut("a block of the arguments above")),
    ("compaction", LeftOut("a block of the arguments above")),
    ("compactor", LeftOut(WIRE)),
    ("bound_sources", LeftOut("who set a limit, sent beside it")),
];

/// Every setting under a schema, by its dotted path; a block is only its settings.
fn paths_of(schema: &Value, root: &Value, at: &str, found: &mut BTreeSet<String>) {
    let of_ref = |r: &str| root.pointer(r.trim_start_matches('#')).expect("a $ref of this schema");
    if let Some(r) = schema.get("$ref").and_then(Value::as_str) {
        return paths_of(of_ref(r), root, at, found);
    }
    for any in schema.get("anyOf").and_then(Value::as_array).into_iter().flatten() {
        paths_of(any, root, at, found);
    }
    for (name, inner) in schema.get("properties").and_then(Value::as_object).into_iter().flatten() {
        let (path, before) = (format!("{at}.{name}"), found.len());
        paths_of(inner, root, &path, found);
        if found.len() == before {
            found.insert(path);
        }
    }
}

fn settings_of_this_darkmux() -> BTreeSet<String> {
    let root = schemars::schema_for!(darkmux_types::config::DarkmuxConfig).to_value();
    let mut found = BTreeSet::new();
    for block in ["runtime", "sandbox", "power"] {
        paths_of(&root["properties"][block], &root, block, &mut found);
    }
    found
}

/// The field names of the structs the runtime parses its arguments into.
fn arguments_of_this_runtime() -> BTreeSet<String> {
    let source = include_str!("../../../../../runtime/src/lib.rs");
    let field = regex::Regex::new(r"(?m)^    ([a-z_]+): ").unwrap();
    let of = |name: &str| {
        let body = source.split(&format!("\nstruct {name} {{\n")).nth(1).unwrap_or_else(|| panic!("no struct {name}"));
        let body = body.split("\n}\n").next().unwrap();
        field.captures_iter(body).map(|c| c[1].to_string()).collect::<Vec<_>>()
    };
    ["RunArgs", "CompactionArgs", "EndpointArgs"].iter().flat_map(|name| of(name)).collect()
}

fn chosen(table: &'static [(&'static str, Choice)]) -> BTreeMap<String, &'static Choice> {
    table.iter().map(|(name, choice)| (name.to_string(), choice)).collect()
}

#[test]
fn every_setting_of_the_runtime_and_the_sandbox_is_sent_or_left_out_for_a_reason() {
    for (there, table) in [(settings_of_this_darkmux(), &SETTINGS[..]), (arguments_of_this_runtime(), &ARGUMENTS[..])] {
        let chosen: BTreeSet<String> = chosen(table).into_keys().collect();
        let new: Vec<_> = there.difference(&chosen).collect();
        assert!(new.is_empty(), "say here whether a shared run carries these, and where, or why not: {new:?}");
        let gone: Vec<_> = chosen.difference(&there).collect();
        assert!(gone.is_empty(), "no longer a setting: {gone:?}");
    }
}

/// A key the bundle does not have would be a promise nobody keeps.
#[test]
fn what_is_said_to_be_sent_is_in_the_bundle() {
    let b = crate::lab::submit::tests::bench();
    let run = b.run("r", "darkmux:m1", json!({ "ran_with": tests::with_tools(), "isolation": { "sandbox": "docker", "tests": "host" } }));
    let (built, _) = b.gather(&b.machine(Some(b.provenance())), &[run], &Default::default()).unwrap();
    for (name, choice) in SETTINGS.iter().chain(&ARGUMENTS) {
        match choice {
            Sent(at) => assert!(built.bundle["runs"][0].pointer(at).is_some(), "{name}: nothing at {at}"),
            LeftOut(reason) => assert!(!reason.is_empty(), "{name}"),
        }
    }
}
