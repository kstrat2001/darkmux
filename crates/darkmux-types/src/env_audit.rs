//! Test-only log of every `DARKMUX_*` read: set `DARKMUX_ENV_AUDIT_LOG=<path>` for one `<thread>\t<key>` line each,
//! for `scripts/env-audit-report.py`. Why, the chokepoints and the known gaps: #2632, #2643.
#[cfg(any(test, feature = "test-support"))]
pub fn audit_env_read(key: &str) {
    if !key.starts_with("DARKMUX_") {
        return;
    }
    // Raw `std::env::var`: reading the audit sink's own destination must not re-enter this function.
    let Ok(log_path) = std::env::var("DARKMUX_ENV_AUDIT_LOG") else {
        return;
    };
    if log_path.trim().is_empty() {
        return;
    }
    let thread = std::thread::current()
        .name()
        .unwrap_or("<unnamed>")
        .to_string();
    // One `write_all` of the whole line, so two threads' lines do not interleave mid-line (#2632).
    let line = format!("{thread}\t{key}\n");
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}
