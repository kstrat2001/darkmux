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
fn dispatch_rejects_symlink_workdir() {
    if !redis_available() {
        eprintln!("skipping dispatch_rejects_symlink_workdir: redis-server not on PATH");
        return;
    }

    let harness = FleetHarness::boot(vec![NodeSpec::new("node-a")])
        .expect("FleetHarness::boot");

    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("real");
    std::fs::create_dir(&target).unwrap();
    let sym = tmp.path().join("evil-symlink");
    std::os::unix::fs::symlink(&target, &sym).unwrap();

    // `--skip-preflight`: the workdir check fires before any container launch, so no container runtime is needed.
    let node = harness.node("node-a").unwrap();
    let output = node
        .cmd()
        .args([
            "dispatch",
            "coder",
            "--workdir",
            sym.to_str().unwrap(),
            "hi",
            "--skip-preflight",
        ])
        .output()
        .expect("running darkmux dispatch");

    assert!(
        !output.status.success(),
        "dispatch with symlink --workdir should fail; got success. stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        combined.contains("symlink") || combined.contains("refusing"),
        "expected symlink-reject error in output; got:\n{combined}"
    );
}
