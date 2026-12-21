//! (#2808) The compactor window reaches the dispatch through `apply_compactor_window`. This guards that wiring
//! only; the resolver's behavior is the unit test's.

use std::fs;

const SITE: &str = "src/dispatch_internal.rs";

#[test]
fn the_dispatch_path_still_routes_through_the_compactor_window_seam() {
    let src = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/dispatch_internal.rs"))
        .expect("dispatch_internal.rs must be readable");

    let calls = src
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| l.contains("apply_compactor_window(&mut compaction"))
        .count();

    assert_eq!(
        calls, 1,
        "{SITE} must call `apply_compactor_window` exactly once on the dispatch path. \
         Without it the runtime gets no `--compactor-context-window`, bounds its \
         compaction excerpt by nothing, and posts a ~30,000-token excerpt to a \
         16,000-token compactor — HTTP 400 on every compaction, silently, because \
         each refusal is a non-fatal skip record (#2808)."
    );

    // A second writer of the field would make the unit test's guarantee local rather than total.
    let writers: Vec<&str> = src
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//"))
        .filter(|l| !l.starts_with("if let") && !l.starts_with("let "))
        .filter(|l| !l.contains("=="))
        .filter(|l| match l.split_once('=') {
            Some((lhs, _)) => lhs.contains("compactor_context_window"),
            None => false,
        })
        .collect();

    assert_eq!(
        writers.len(),
        1,
        "exactly one assignment to `compactor_context_window` may exist, and it belongs \
         inside `apply_compactor_window` where it is tested. Found:\n    {}",
        writers.join("\n    ")
    );
}
