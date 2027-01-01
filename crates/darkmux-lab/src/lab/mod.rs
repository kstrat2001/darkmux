/// Defined before the modules so every one of them can use it.
macro_rules! p {
    ($o:expr) => {
        $o.push('\n')
    };
    ($o:expr, $($t:tt)*) => {{
        use std::fmt::Write as _;
        let _ = writeln!($o, $($t)*);
    }};
}

// Re-exported so lab paths stay stable. Why: #3236.
pub use darkmux_crew::workspace_changes::artifact_dirs;
pub mod bundle;
pub mod characterize;
pub mod compare;
pub mod cow_clone;
pub mod dispatch_end;
pub mod ending;
pub mod doctor;
pub mod fixture;
pub mod grade;
pub mod fixture_cli;
pub mod inspect;
pub mod lifecycle;
pub mod loop_report;
pub mod manifest;
pub mod profile_check;
pub mod ran_with;
// Lives in `darkmux-types` so crew can resolve paths without depending on lab. Why: #463.
pub use darkmux_types::paths;
pub mod registry;
pub mod runtimes;
pub mod review;
pub mod run;
pub mod sandbox_hash;
pub(crate) mod sandbox_write;
pub mod scores;
pub mod stats;
pub mod stats_set;
pub mod submit;
pub mod stats_render;
pub mod tune;
pub mod verify_gate;
