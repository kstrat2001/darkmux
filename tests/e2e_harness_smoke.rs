//! Why: #255.

#[path = "e2e/mod.rs"]
mod e2e;

use e2e::harness::{FleetHarness, NodeSpec};

fn redis_available() -> bool {
    let ok = std::process::Command::new("redis-server")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    // Not keyed on `CI`: the macOS job sets it too and installs no redis. Why: #1662.
    if !ok && std::env::var("DARKMUX_E2E_REQUIRED").is_ok() {
        panic!(
            "redis-server is not on PATH, but DARKMUX_E2E_REQUIRED is set — the job that \
             opted in must never silently skip the fleet e2e suite (#1662). Install it \
             (`apt-get install -y redis-server`) or fix the runner image — do NOT relax \
             this back into a skip."
        );
    }
    ok
}

#[test]
fn dual_node_harness_boots_cleanly() {
    if !redis_available() {
        eprintln!(
            "skipping dual_node_harness_boots_cleanly: redis-server not on PATH \
             (install via `brew install redis` or distro package). \
             This isn't a regression — the harness requires redis."
        );
        return;
    }

    let harness = FleetHarness::boot(vec![
        NodeSpec::new("node-a"),
        NodeSpec::new("node-b"),
    ])
    .expect("FleetHarness::boot");

    assert_eq!(harness.nodes.len(), 2, "expected two nodes");
    assert!(
        !harness.redis_url().is_empty(),
        "redis_url should be set"
    );
    assert!(
        harness.mock_lmstudio.addr().port() != 0,
        "mock_lmstudio should have a real port"
    );

    let node_a = harness.node("node-a").expect("node-a present");
    let node_b = harness.node("node-b").expect("node-b present");

    assert!(node_a.daemon_port != 0);
    assert!(node_b.daemon_port != 0);
    assert_ne!(node_a.daemon_port, node_b.daemon_port);

    assert_eq!(node_a.machine_id, "node-a");
    assert_eq!(node_b.machine_id, "node-b");

    // Doctor may exit nonzero here, so only the echoed machine id is asserted. `-v`: a passing check is
    // otherwise collapsed to a count (#1130).
    let mut cmd = node_a.cmd();
    let output = cmd
        .arg("doctor")
        .arg("-v")
        .output()
        .expect("running darkmux doctor on node-a");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("node-a"),
        "node-a doctor should echo the propagated DARKMUX_MACHINE_ID=node-a; got:\n{stdout}"
    );
    let output_b = node_b
        .cmd()
        .arg("doctor")
        .arg("-v")
        .output()
        .expect("running darkmux doctor on node-b");
    let stdout_b = String::from_utf8_lossy(&output_b.stdout);
    assert!(
        stdout_b.contains("node-b"),
        "node-b doctor should echo the propagated DARKMUX_MACHINE_ID=node-b; got:\n{stdout_b}"
    );
}
