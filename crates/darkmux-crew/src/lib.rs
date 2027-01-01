//! Crew architecture: Role, Crew, Mission and Phase schema plus loaders.

// A plain `//`, not `///`: an outer doc here merges with the module's `//!` and breaks its intra-doc
// links. Why: #1748.
pub mod absence_backstop;
#[cfg(test)]
mod test_guard_conformance;
// (#3112) Opt-in: it starts real sandboxes.
#[cfg(test)]
mod sandbox_conformance_tests;
/// (#2361) The one bounded runner every step kind that shells out goes through.
pub mod bounded_command;
pub mod brief_refs;
pub(crate) mod endpoint_relay;
pub mod engine_dispatch;
pub(crate) mod lms_room;
pub mod channel_markup;
pub mod concurrent_dispatch;
/// (#2973, #906) Model-written code (a mod's tests, a lab run's verify and
/// grader suites) run in a locked-down container, or on the host by choice.
pub mod contained_command;
pub mod managed_toolchain;
/// (#2869) No-follow, regular-file-only reads out of a directory a
/// container can write (the out-dir, the workspace).
pub mod contained_file;
/// (#2310) Unified-diff parsing shared by the lab bundler and `deliver_github_review`.
pub mod diff;
// (#849, #1426) The persisted adjudication corrections, darkmux's second memory kind; read-only by construction.
pub mod corrections;
pub mod dispatch;
// (#1509) `darkmux dispatch` as a crew of one, so its residency joins the #1487 lease regime.
pub mod dispatch_as_crew_of_one;
pub mod dispatch_envelope;
pub mod dispatch_internal;
pub(crate) mod direct_stream;
// (#2628) A standalone raw dispatch gets the same Exclusive-reconcile and residency-lease protection as a step.
pub mod dispatch_record;
pub mod dispatch_reconciled;
// (#2158, #2456) Symlink-immune, TOCTOU-immune filesystem primitives; crate-internal only.
mod exclusive_fs;
// (#1684) The operator sign-off gate, `gate: "operator"` on a mission-config step.
pub mod gate;
// (#2108) The in-process host probe (mach, IOReport, IOKit) behind `telemetry_sampler::sample_host`.
pub mod host_probe;
// (#2779) The source the thermal and battery reads resolve through, so a scenario file can drive them.
pub mod host_source;
// (#2779) The scenario driver and the shipped scenario library.
pub mod host_scenario;
// (#2779) The per-tick governor seam both the live sampler and the
// scenario driver call, so a scenario proves the REAL ordering.
pub mod governor_tick;
// (#2413) Singleton coordination lock for the one machine-scoped host sampler.
pub mod host_sampler_lock;
// (#1284) The output contract every mission emits; `ReviewEnvelope` maps into it at the caller, so this
// crate has no reverse dependency on darkmux-lab.
pub mod envelope;
/// (#2265) The finding record — what was observed, stored write-once under
/// `<findings dir>/<execution>/<seq>/finding.json`.
pub mod findings;
pub mod index;
pub mod lessons;
pub mod lessons_stranded;
// (#2928) The live channel's sampler (which per-chunk events become live samples).
pub(crate) mod live_gate;
pub mod lifecycle;
pub mod loader;
/// (#2265) The mod record — how something could change, stored write-once
/// under `<mods dir>/<key>/mod.json` with the mod's own `attachments/`.
pub mod mods;
// (#1284) Mission configs: missions as data; `mission_config::interpret` is the only launch path.
pub mod mission_config;
/// (#3200) Reaping dispatch containers whose darkmux host died unhandled.
pub mod orphan_reaper;
pub mod pace_file;
// (#2706) The battery-charge policy: refuse to start below the floor, pause a run that crosses it;
// a machine with no battery is never gated.
pub mod power_policy;
// (#3035) One dispatch's token cap, `endpoints.<id>.limits.tokens_per_dispatch`.
pub mod budget;
pub mod dispatch_budget;
pub mod state_file;
// (#2421) Mission-envelope records-emitted aggregation.
pub mod records_emitted;
pub mod resourcing;
// (#3363) The one role resolution every dispatch path makes, and the
// prompt provenance `dispatch.start` records.
pub mod project_roles;
pub(crate) mod role_inputs;
// (#1959) The rule registry: a named property bound to files by glob, with match and no-match prose.
pub mod rules;
// (#1876, #1877) The Complete/Partial/Empty run outcome.
pub mod run_outcome;
// (#1877) The run-record substrate: StepRecord, MemberRecord and the resolved-staffing snapshot.
pub mod run_record;
// (#1877) The sink-agnostic run emitter seam.
pub mod run_obs;
/// (#2923) Which runtime image a dispatch runs, and the check that it was
/// built for this darkmux.
pub mod runtime_image;
pub mod radio_persona;
pub mod select;
/// (#3559) The watch that stops a sandbox on the host listening beyond the
/// loopback, which its kernel sandbox cannot prevent.
pub mod sandbox_listeners;
// (#2112) The `PreventUserIdleSystemSleep` assertion held for a mission's life; it does not override a
// thermal-emergency sleep.
pub mod sleep_assertion;
// (#1230) Generic dependency-graph scheduler over `Step` and `Phase`.
pub mod scheduler;
pub(crate) mod messages_wire;
pub(crate) mod hosted_proxy;
pub mod single_shot;
// (#2902 step 3) The one endpoint/model resolver.
pub mod target;
pub mod usage;
pub mod utility;
/// (#2301) The typed envelope every step output rides in; the deserialize is the validation.
pub mod step_output;
pub mod step_config;
pub mod step_kinds;
pub mod step_stop;
pub mod telemetry_sampler;
// (#2774) Validated severity bands for the thermal ladder's soft tiers.
pub mod thermal_bands;
// (#2109, #2110) Host-side thermal governor and breaker.
pub mod thermal_governor;
pub mod types;
pub mod user_files;
// (#1959) A generic mission input: named sources materialized into a read-only tree, filtered by globs.
pub mod workspace_spec;
// (#3236) What a dispatch's workspace changed: the git and snapshot measures, and the
// directory names every workspace walk skips.
pub mod workspace_changes;

#[cfg(test)]
pub(crate) fn ctx(v: serde_json::Value) -> darkmux_flow::payload::RecordContext {
    serde_json::from_value(v).expect("a literal record context parses")
}

#[cfg(test)]
pub(crate) fn test_session(nonce: &str) -> darkmux_types::session_id::SessionId {
    darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::standalone("test").expect("a literal run id is never empty"),
        "coder",
        nonce,
    )
}

#[cfg(test)]
pub(crate) fn mission_test_session(mission: &str, nonce: &str) -> darkmux_types::session_id::SessionId {
    darkmux_types::session_id::SessionId::adhoc(
        darkmux_types::session_id::RunId::mission(mission).expect("a test's mission id is never empty"),
        "coder",
        nonce,
    )
}

#[cfg(test)]
pub(crate) fn test_run() -> darkmux_types::session_id::RunId {
    darkmux_types::session_id::RunId::mission("m-test").expect("a literal run id is never empty")
}
