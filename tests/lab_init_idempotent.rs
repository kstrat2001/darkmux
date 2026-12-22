//! Why: #501.

#![cfg(unix)]

use std::path::Path;
use std::process::Command;

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================
use darkmux_types::test_isolation::neutralize_state_vars;

/// Neutralize first, then pin: `Command` applies env calls in order.
fn run_lab_init(home: &Path) -> std::process::Output {
    let bin = Path::new(env!("CARGO_BIN_EXE_darkmux"));
    let bin_dir = bin.parent().expect("binary has a parent dir");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/lab-init.sh");
    let path = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new("bash");
    neutralize_state_vars(&mut cmd);
    cmd.arg(script)
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", path)
        .output()
        .expect("running scripts/lab-init.sh")
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

#[test]
fn lab_init_is_idempotent_on_rerun() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();

    let first = run_lab_init(home);
    let first_out = String::from_utf8_lossy(&first.stdout);
    let first_err = String::from_utf8_lossy(&first.stderr);
    assert!(
        first.status.success(),
        "first lab-init run failed: stdout={first_out} stderr={first_err}"
    );
    assert!(
        first_out.contains("registered"),
        "first run should report registrations: {first_out}"
    );

    let second = run_lab_init(home);
    let second_out = String::from_utf8_lossy(&second.stdout);
    let second_err = String::from_utf8_lossy(&second.stderr);
    assert!(
        second.status.success(),
        "second (idempotent) lab-init run must exit 0: stdout={second_out} stderr={second_err}"
    );
    assert!(
        second_out.contains("skipped: ") || second_out.contains(" skipped,"),
        "second run should report skips, not failures: {second_out}"
    );
    assert!(
        second_out.contains("0 failed"),
        "second run should record no failures: {second_out}"
    );
}
