//! (#2774) The dispatch-start thermal warning is composed by the governor, checked by reading the source.
//! It catches deletion, not unreachability (#3914): a change that moves the call needs its control flow read.

use std::path::PathBuf;

fn dispatch_internal_src() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/dispatch_internal.rs");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

#[test]
fn the_dispatch_start_thermal_warning_comes_from_the_governor() {
    let src = dispatch_internal_src();
    assert!(
        src.contains("thermal_governor.dispatch_start_warnings()"),
        "the dispatch-start thermal warning must be composed by \
         `ThermalGovernor::dispatch_start_warnings`, whose content IS tested — deleting this \
         call silently removes the operator's only dispatch-time notice that the thermal ladder \
         or breaker is misconfigured"
    );
}

#[test]
fn the_old_hand_rolled_breaker_sentence_is_not_reintroduced() {
    let src = dispatch_internal_src();
    assert!(
        !src.contains("and the sustained cpu_speed_limit floor) still runs."),
        "this sentence is now the governor's to write, and only when the floor is ORDINARY — a \
         copy here would assert unconditionally that the breaker is behaving normally, which is \
         false whenever `min_cpu_speed_limit_pct` is above the 100% ceiling of the reading it is \
         compared against"
    );
}
