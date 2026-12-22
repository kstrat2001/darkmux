//! Real pre-4.0 run directories, scrubbed. `expected.json` came from `jq`, independently of the fold, and the
//! `metrics.json` here is another run's, which must not be read. Why: #2992, #3953.

use darkmux_lab::lab::inspect::run_trajectory;
use darkmux_lab::lab::stats::compute_from_dir;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/legacy-runs").join(name)
}

fn expected(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("expected.json")).unwrap()).unwrap()
}

fn totals(dir: &Path) -> serde_json::Value {
    let fold = run_trajectory(dir);
    serde_json::json!({
        "turns": fold.turns(),
        "compactions": fold.compactions(),
        "prompt_tokens": fold.tokens.prompt,
        "completion_tokens": fold.tokens.completion,
        "total_tokens": fold.tokens.total,
        "rest_ms": fold.rest_ms(),
    })
}

#[test]
fn a_run_with_a_stale_metrics_json_reports_its_trajectory_totals() {
    let dir = fixture("stale-metrics");
    assert!(dir.join("metrics.json").exists(), "the fixture keeps the stale file it must ignore");
    assert_eq!(totals(&dir), expected(&dir));
    let flows = tempfile::TempDir::new().unwrap();
    let stats = compute_from_dir(&dir, flows.path()).unwrap();
    let want = expected(&dir);
    assert_eq!(stats.turns, want["turns"].as_u64().unwrap(), "run stats reads the same fold");
    assert_eq!(stats.completion_tokens, want["completion_tokens"].as_u64().unwrap());
    assert_eq!(stats.rest_ms, want["rest_ms"].as_u64().unwrap());
}
