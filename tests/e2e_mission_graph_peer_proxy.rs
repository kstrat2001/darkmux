//! Lives with the e2e binaries because their CI job installs Redis; elsewhere it would skip silently.
//! Why: #2673.
#![cfg(unix)]

#[path = "e2e/mod.rs"]
mod e2e;

use e2e::harness::{FleetHarness, FleetNode, NodeSpec};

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

fn seed_minimal_mission_on(node: &FleetNode, mission_id: &str) {
    let dir = node.crew_root.join("missions").join(mission_id);
    std::fs::create_dir_all(&dir).expect("create mission dir");
    let mission = serde_json::json!({
        "id": mission_id,
        "description": "e2e #1466 gate MUST FIX 4 fixture — no real dispatch",
        "status": "active",
        "phase_ids": [],
        "created_ts": 1_700_000_000u64,
    });
    std::fs::write(
        dir.join("mission.json"),
        serde_json::to_string_pretty(&mission).unwrap(),
    )
    .expect("write mission.json");
}

/// The local-disk half of `mission_owner_machine`; the fleet-stream half is not covered here.
fn attribute_mission_locally(reader: &FleetNode, mission_id: &str, owner_machine_id: &str) {
    let today = darkmux_flow::day_utc_now();
    let day_file = reader.flows_dir.join(format!("{today}.jsonl"));
    let record = format!(
        r#"{{"ts":"{today}T10:00:00Z","action":"mission.start","mission_id":"{mission_id}","machine_id":"{owner_machine_id}"}}"#
    );
    std::fs::write(&day_file, record + "\n").expect("write day-file attribution record");
}

fn register_peer(reader: &FleetNode, peer: &FleetNode) {
    let out = reader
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

/// Written directly: daemons on one host share a machine uid, so their own beats cannot tell the nodes apart.
/// Why: #3275.
fn publish_live_presence(redis_url: &str, machine_id: &str) {
    let client = redis::Client::open(redis_url).expect("redis client");
    let beat = darkmux_flow::presence::PresenceBeat {
        machine_uid: format!("uid-{machine_id}"),
        display_name: machine_id.to_string(),
        schema_version: "1.0.0".to_string(),
        beat_ts_ms: darkmux_flow::presence::now_ms(),
        specs: None,
        darkmux_version: None,
        fleet_mode: None,
    };
    darkmux_flow::presence::write_beat(&client, &beat, 60).expect("write presence beat");
}

#[test]
fn mission_graph_json_handler_proxies_a_live_peers_graph_end_to_end() {
    if !redis_available() {
        eprintln!("skipping: redis-server not on PATH");
        return;
    }
    const MISSION_ID: &str = "peer-live-mission-e2e-1";

    let harness = FleetHarness::boot(vec![
        NodeSpec::new("reader-node"),
        NodeSpec::new("peer-node"),
    ])
    .expect("FleetHarness::boot");
    let reader = harness.node("reader-node").expect("reader-node");
    let peer = harness.node("peer-node").expect("peer-node");

    seed_minimal_mission_on(peer, MISSION_ID);
    attribute_mission_locally(reader, MISSION_ID, &peer.machine_id);
    register_peer(reader, peer);
    publish_live_presence(harness.redis_url(), &peer.machine_id);

    let url = format!(
        "http://127.0.0.1:{}/mission/{MISSION_ID}/graph.json",
        reader.daemon_port
    );
    let resp = ureq::get(&url).call().expect("GET graph.json from reader");
    assert_eq!(
        resp.status(),
        200,
        "a local miss attributed to a live, rostered, reachable peer must render, not 404"
    );
    let body_str = resp.into_string().expect("response body is readable");
    let body: serde_json::Value =
        serde_json::from_str(&body_str).expect("response body is valid JSON");
    assert_eq!(body["mission_id"], MISSION_ID);
    assert_eq!(
        body["note"],
        format!("fetched live from peer `{}`", peer.machine_id),
        "provenance must name the peer that actually answered: {body}"
    );
}

#[test]
fn mission_graph_json_handler_refuses_to_proxy_an_already_relayed_request() {
    // Same setup as the happy path; only the relay header differs. Why: #2673.
    if !redis_available() {
        eprintln!("skipping: redis-server not on PATH");
        return;
    }
    const MISSION_ID: &str = "peer-live-mission-e2e-2";

    let harness = FleetHarness::boot(vec![
        NodeSpec::new("reader-node"),
        NodeSpec::new("peer-node"),
    ])
    .expect("FleetHarness::boot");
    let reader = harness.node("reader-node").expect("reader-node");
    let peer = harness.node("peer-node").expect("peer-node");

    seed_minimal_mission_on(peer, MISSION_ID);
    attribute_mission_locally(reader, MISSION_ID, &peer.machine_id);
    register_peer(reader, peer);
    publish_live_presence(harness.redis_url(), &peer.machine_id);

    let url = format!(
        "http://127.0.0.1:{}/mission/{MISSION_ID}/graph.json",
        reader.daemon_port
    );
    // `peer_graph::PEER_RELAY_HEADER`, spelled out because this binary does not link darkmux-serve.
    let result = ureq::get(&url)
        .set("x-darkmux-peer-relay", "1")
        .call();
    match result {
        Err(ureq::Error::Status(404, _)) => {
            // Expected: the relay guard refused to proxy.
        }
        Ok(resp) => panic!(
            "an already-relayed request must never be proxied — got HTTP {} instead of 404",
            resp.status()
        ),
        Err(e) => panic!("unexpected error calling reader daemon: {e}"),
    }
}
