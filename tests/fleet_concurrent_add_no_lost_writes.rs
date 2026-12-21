//! Why: #255.

#![cfg(unix)]

const N_CONCURRENT: usize = 12;

fn redis_available() -> bool {
    true // not needed for this test — no Redis dependency
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================
use darkmux_types::test_isolation::neutralize_state_vars;

/// Neutralize first, then pin: `Command` applies env calls in order.
fn darkmux_cmd(home: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_darkmux"));
    neutralize_state_vars(&mut cmd);
    cmd.env("HOME", home);
    cmd
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

#[test]
fn parallel_fleet_adds_keep_every_entry() {
    if !redis_available() {
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().to_path_buf();
    let roster_path = home.join(".darkmux").join("fleet.json");

    let mut handles = Vec::with_capacity(N_CONCURRENT);
    for i in 0..N_CONCURRENT {
        let home = home.clone();
        let id = format!("node-{i:02}");
        let handle = std::thread::spawn(move || {
            darkmux_cmd(&home)
                .args([
                    "machine", "add", &id,
                    "--address", &format!("127.0.0.1:{}", 10000 + i),
                    "--allow-loopback",
                ])
                .output()
                .expect("running `darkmux fleet add`")
        });
        handles.push(handle);
    }

    for h in handles {
        let out = h.join().expect("join fleet add thread");
        assert!(
            out.status.success(),
            "fleet add failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    let body = std::fs::read_to_string(&roster_path)
        .unwrap_or_else(|e| panic!("read roster {}: {e}", roster_path.display()));
    let parsed: serde_json::Value = serde_json::from_str(&body)
        .expect("roster JSON parses");
    let machines = parsed.get("machines")
        .and_then(|v| v.as_object())
        .expect("roster has `machines` object");

    let missing: Vec<String> = (0..N_CONCURRENT)
        .map(|i| format!("node-{i:02}"))
        .filter(|id| !machines.contains_key(id))
        .collect();
    assert!(
        missing.is_empty(),
        "concurrent fleet-add lost entries: {missing:?}; \
         roster contains {} of {N_CONCURRENT} expected entries",
        machines.len()
    );
}
