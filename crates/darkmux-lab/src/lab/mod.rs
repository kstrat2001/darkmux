/// `writeln!` into a `String` report buffer, for the lab's text renderers.
/// Writing to a `String` cannot fail. Defined before the modules so every
/// one of them can use it.
macro_rules! p {
    ($o:expr) => {
        $o.push('\n')
    };
    ($o:expr, $($t:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($o, $($t)*);
    }};
}

// (#3236) Moved to `darkmux-crew`, beside the workspace measure every dispatch now
// takes with the same names; re-exported so lab paths read as before.
pub use darkmux_crew::workspace_changes::artifact_dirs;
// (#1222 Phase B packet 3) Built-in review bundler — diff -> per-changed-
// function code bundles + mechanical facts + manifest.
pub mod bundle;
pub mod characterize;
pub mod compare;
pub mod cow_clone;
pub mod dispatch_end;
pub mod doctor;
pub mod fixture;
// (#3353) The grader: checks on a run's result, each tied to the prompt
// sentence it grades (`verify.grade`).
pub mod grade;
pub mod fixture_cli;
pub mod inspect;
pub mod lifecycle;
pub mod loop_report;
pub mod manifest;
pub mod profile_check;
// #463 workspace split — paths lifted into the darkmux-types foundation crate
// so crew can depend on path resolution without depending on lab. The
// re-export keeps all existing `crate::lab::paths::*` paths resolving unchanged.
pub use darkmux_types::paths;
pub mod registry;
// (#3831) A workload's declared runtimes at the preflight and in the run's
// manifest.
pub mod runtimes;
// (#1222 Phase B packet 4; renamed from `funnel` in #1349 — the earlier
// name described a retired bespoke execution mechanism this driver no
// longer needs) The PR-review pipeline driver — bundles → probe (k draws)
// → dedup → double-confirm judge → envelope.
pub mod review;
pub mod run;
pub mod sandbox_hash;
// (#3394) Setup writes into a run's sandbox that never follow a symlink.
pub(crate) mod sandbox_write;
// (#1198) scores.json — the bench suite's persisted score artifact (#1197).
pub mod scores;
// (#2855) Derived run metrics — the lab computes them once, correctly, with
// the reconciliation checks that say whether each number may be quoted.
pub mod stats;
// (#2855) A set of runs summarized as ranges, with cost per successful outcome.
pub mod stats_set;
pub mod submit;
// (#2855) The text `run stats` prints, as tested pure functions.
pub mod stats_render;
pub mod tune;
// (#2833) The write-the-tests work gate: a run can only pass when it did
// the work, broke nothing, and met any coverage it was asked for.
pub mod verify_gate;
