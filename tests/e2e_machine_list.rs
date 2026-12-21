//! No listener or identity tool runs here, so no peer can be verified. The card crossing between two daemons is
//! in `tests/fleet_profile_address_two_daemons.rs`. Why: #3004.

#![cfg(unix)]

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

fn populate_roster_via_cli(viewer: &e2e::harness::FleetNode, peers: &[&e2e::harness::FleetNode]) {
    for peer in peers {
        let out = viewer
            .cmd()
            .args([
                "machine", "add", &peer.machine_id,
                "--address", &format!("127.0.0.1:{}", peer.daemon_port),
                // Same-host test fleet: loopback does reach the peer (#2924).
                "--allow-loopback",
            ])
            .output()
            .expect("running `darkmux machine add`");
        assert!(
            out.status.success(),
            "machine add of {} failed: stdout={}\nstderr={}",
            peer.machine_id,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }
}

#[test]
fn machine_list_shows_this_machines_card_and_says_why_a_peer_is_not_asked() {
    if !redis_available() {
        eprintln!("skipping: redis-server not on PATH");
        return;
    }

    // Safe to share Redis: no assertion here touches presence. Why: #2727.
    let harness = FleetHarness::boot_sharing_redis(
        vec![NodeSpec::new("node-a"), NodeSpec::new("node-b")],
        "machine_list_shows_this_machines_card_and_says_why_a_peer_is_not_asked",
    )
    .expect("FleetHarness::boot_sharing_redis");

    let node_a = harness.node("node-a").expect("node-a");
    let node_b = harness.node("node-b").expect("node-b");

    populate_roster_via_cli(node_a, &[node_a, node_b]);

    let out = node_a
        .cmd()
        .args(["machine", "list"])
        .output()
        .expect("running `darkmux machine list`");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "machine list should succeed; stdout={stdout}\nstderr={stderr}"
    );

    for id in ["node-a", "node-b"] {
        assert!(stdout.contains(id), "expected {id} in the output: {stdout}");
    }
    assert!(stdout.contains("AI-HEADROOM"), "the card's columns are the default: {stdout}");
    let view = list_json(node_a);
    let a = row(&view, "node-a");
    assert_eq!(a["is_this_machine"], true, "the entry that is this machine is flagged: {a}");
    assert_eq!(a["card"]["state"], "available", "node-a must state its card: {a}");
    assert_eq!(a["card"]["source"], "local", "{a}");
    assert_eq!(a["card"]["card"]["specs"]["darkmux_version"], env!("CARGO_PKG_VERSION"));
    // No overlay here, so node-b was not asked and its row must say why.
    let b = row(&view, "node-b");
    assert_eq!(b["card"]["state"], "unreachable", "{b}");
    let reason = b["card"]["reason"].as_str().unwrap();
    assert!(["identity_unavailable", "not_on_overlay"].contains(&reason), "a typed not-verified reason, got {reason}: {b}");
    assert_eq!(b["accepts"]["state"], "unknown", "nothing answered, so no grant is known: {b}");
}

fn list_json(viewer: &e2e::harness::FleetNode) -> serde_json::Value {
    let out = viewer
        .cmd()
        .args(["machine", "list", "--json"])
        .output()
        .expect("running `darkmux machine list --json`");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).expect("machine list --json")
}

fn row<'a>(view: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    view["machines"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["entry"]["id"] == id))
        .unwrap_or_else(|| panic!("{id} row missing: {view}"))
}

#[test]
fn machine_list_degrades_gracefully_for_a_machine_it_cannot_ask() {
    if !redis_available() {
        eprintln!("skipping: redis-server not on PATH");
        return;
    }

    // Why: #2727.
    let harness = FleetHarness::boot_sharing_redis(
        vec![NodeSpec::new("node-a")],
        "machine_list_degrades_gracefully_for_a_machine_it_cannot_ask",
    )
    .expect("FleetHarness::boot_sharing_redis");
    let node_a = harness.node("node-a").expect("node-a");

    // Nothing listens on port 1.
    populate_roster_via_cli(node_a, &[node_a]);
    let add_unreachable = node_a
        .cmd()
        .args([
            "machine", "add", "ghost-machine",
            "--address", "127.0.0.1:1",
            "--allow-loopback",
        ])
        .output()
        .expect("adding ghost-machine to roster");
    assert!(
        add_unreachable.status.success(),
        "ghost-machine add failed: {}",
        String::from_utf8_lossy(&add_unreachable.stderr)
    );

    let out = node_a
        .cmd()
        .args(["machine", "list"])
        .output()
        .expect("running `darkmux machine list`");
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(
        out.status.success(),
        "machine list should not fail on a machine it cannot ask; stdout={stdout}\nstderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("node-a"), "node-a row missing: {stdout}");
    let view = list_json(node_a);
    assert_eq!(row(&view, "node-a")["card"]["state"], "available");
    assert!(stdout.contains("ghost-machine"), "ghost-machine row missing: {stdout}");
    assert!(stdout.contains("unreachable"), "ghost-machine says why: {stdout}");
    assert_eq!(row(&view, "ghost-machine")["card"]["state"], "unreachable");
}
