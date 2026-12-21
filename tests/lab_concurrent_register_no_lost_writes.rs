//! Why: #496.

#![cfg(unix)]

const N_CONCURRENT: usize = 12;

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================
use darkmux_types::test_isolation::neutralize_state_vars;

/// Neutralize first, then pin: `Command` applies env calls in order.
fn darkmux_cmd(home: &std::path::Path) -> std::process::Command {
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_darkmux"));
    neutralize_state_vars(&mut cmd);
    cmd.current_dir(home).env("HOME", home);
    cmd
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

#[test]
fn parallel_lab_registers_keep_every_entry() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path().to_path_buf();

    // One fixture dir under N names: `--name` overrides the manifest's.
    let fixture_dir = home.join("fixture");
    std::fs::create_dir_all(&fixture_dir).expect("mkdir fixture");
    std::fs::write(fixture_dir.join(".fixture.json"), r#"{"name": "shared"}"#)
        .expect("write .fixture.json");
    std::fs::write(fixture_dir.join("placeholder.txt"), "x").expect("write placeholder");

    // Run from the tempdir: with no `.darkmux` ancestor, resolution stays on user scope.
    let registry_path = home.join(".darkmux").join("lab-registry.json");

    let mut handles = Vec::with_capacity(N_CONCURRENT);
    for i in 0..N_CONCURRENT {
        let home = home.clone();
        let fixture = fixture_dir.to_string_lossy().to_string();
        let name = format!("fix-{i:02}");
        handles.push(std::thread::spawn(move || {
            darkmux_cmd(&home)
                .args(["lab", "fixture", "register", &fixture, "--name", &name])
                .output()
                .expect("running `darkmux lab fixture register`")
        }));
    }

    for h in handles {
        let out = h.join().expect("join lab fixture register thread");
        assert!(
            out.status.success(),
            "lab fixture register failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
    }

    let body = std::fs::read_to_string(&registry_path)
        .unwrap_or_else(|e| panic!("read registry {}: {e}", registry_path.display()));
    let parsed: serde_json::Value = serde_json::from_str(&body).expect("registry JSON parses");
    let fixtures = parsed
        .get("fixtures")
        .and_then(|v| v.as_object())
        .expect("registry has `fixtures` object");

    let missing: Vec<String> = (0..N_CONCURRENT)
        .map(|i| format!("fix-{i:02}"))
        .filter(|name| !fixtures.contains_key(name))
        .collect();
    assert!(
        missing.is_empty(),
        "concurrent lab-register lost entries: {missing:?}; \
         registry contains {} of {N_CONCURRENT} expected entries",
        fixtures.len()
    );
}
