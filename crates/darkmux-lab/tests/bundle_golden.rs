//! The fixture is synthetic, not from any corpus. To regenerate after a deliberate change, set the update variable
//! read below to `1`, rerun, and review the diff. Why: #1236.

use darkmux_lab::lab::bundle::{build_bundles, FileSource};
use std::path::PathBuf;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bundle")
}

// The `placeOrder` bundles carry 8 refs where a naive count gives 7: two quirks of the Python reference, kept on
// purpose. Why: #1236.
#[test]
fn golden_bundle_set_matches_fixture() {
    let dir = fixture_dir();
    let worktree = dir.join("worktree");
    let diff_text = std::fs::read_to_string(dir.join("diff.patch")).expect("read diff.patch fixture");
    let source = FileSource::worktree(&worktree);
    let set = build_bundles(&source, &diff_text).expect("build_bundles over the synthetic fixture");

    let actual = serde_json::to_string_pretty(&set).expect("serialize BundleSet");
    let golden_path = dir.join("golden.json");

    if std::env::var("DARKMUX_BUNDLE_UPDATE_GOLDEN").is_ok() {
        std::fs::write(&golden_path, format!("{actual}\n")).expect("write golden.json");
        return;
    }

    let expected = std::fs::read_to_string(&golden_path).expect("read golden.json — run with DARKMUX_BUNDLE_UPDATE_GOLDEN=1 to generate it");
    // Compared as parsed JSON, so key order is not part of the golden.
    let parse = |t: &str| serde_json::from_str::<serde_json::Value>(t).expect("golden is JSON");
    assert_eq!(
        parse(&actual),
        parse(&expected),
        "BundleSet output drifted from the committed golden fixture at {}.\n\
         If this drift is an intended behavior change, regenerate with:\n\
         DARKMUX_BUNDLE_UPDATE_GOLDEN=1 cargo test -p darkmux-lab --test bundle_golden\n\
         then review the diff before committing.",
        golden_path.display()
    );
    // Fails when the fixture stops exercising what it is meant to demonstrate.
    assert!(set.bundles.iter().any(|b| b.fact_family == "param-flow"));
    assert!(set.bundles.iter().any(|b| b.fact_family == "differential"));
    assert!(set.bundles.iter().any(|b| b.fact_family == "siblings"));
    assert!(
        set.bundles
            .iter()
            .any(|b| b.facts.iter().any(|f| f.starts_with("default parameter(s):"))),
        "expected a default-parameter fact somewhere in the fixture's output"
    );
}
