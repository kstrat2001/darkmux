//! Conformance: no production spawn names the model-host binary by a hardcoded `"lms"`; each
//! resolves `lms_bin()` (#661): #1939. A text lint, with the blind spots #2572 names.

use std::path::{Path, PathBuf};

/// Verified against the two #1939 sites before the fix.
const ANTIPATTERN: &str = "Command::new(\"lms\")";

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn workspace_root() -> PathBuf {
    manifest_dir()
        .parent()
        .and_then(Path::parent)
        .expect("crates/darkmux-profiles has two parent directories")
        .to_path_buf()
}

/// Comments are not code (they quote the antipattern on purpose); same limit as `pin_cwd_conformance`.
fn code_only(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}

/// Panics on a missing root: a typo'd path must not sweep zero files and pass.
fn rust_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    assert!(root.is_dir(), "conformance sweep root does not exist: {}", root.display());
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.unwrap_or_else(|e| panic!("reading an entry in {}: {e}", dir.display())).path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(path);
            }
        }
    }
    out
}

/// Production `src/` trees only, `runtime/src` included; tests may build the antipattern on purpose.
fn sweep_roots() -> Vec<PathBuf> {
    let root = workspace_root();
    let mut roots = vec![root.join("src"), root.join("runtime/src")];
    let crates_dir = root.join("crates");
    let mut member_srcs: Vec<PathBuf> = std::fs::read_dir(&crates_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", crates_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .map(|p| p.join("src"))
        .filter(|p| p.is_dir())
        .collect();
    member_srcs.sort();
    roots.extend(member_srcs);
    roots
}

struct Finding {
    file: PathBuf,
    line: usize,
    text: String,
}

fn scan(root: &Path) -> Vec<Finding> {
    let mut findings = Vec::new();
    for file in rust_files(root) {
        let src = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
        for (idx, line) in src.lines().enumerate() {
            if code_only(line).contains(ANTIPATTERN) {
                findings.push(Finding {
                    file: file.clone(),
                    line: idx + 1,
                    text: line.trim().to_string(),
                });
            }
        }
    }
    findings
}

#[test]
fn no_production_spawn_hardcodes_the_lms_binary_name() {
    let mut findings = Vec::new();
    for root in sweep_roots() {
        findings.extend(scan(&root));
    }
    assert!(
        findings.is_empty(),
        "found {} hardcoded `Command::new(\"lms\")` spawn(s) — an operator's `lms_bin` \
         override (env `DARKMUX_LMS_BIN` or `config.lms_bin`) is silently ignored by these \
         (#1939):\n{}\n\n\
         Fix: `Command::new(darkmux_types::config_access::lms_bin())` (or, inside \
         darkmux-profiles itself, the crate-local `crate::lms::lms_bin()` wrapper).",
        findings.len(),
        findings
            .iter()
            .map(|f| format!("  {}:{}: {}", f.file.display(), f.line, f.text))
            .collect::<Vec<_>>()
            .join("\n"),
    );
}

/// Negative control: the scan walks real files and sees the two #1939 fix sites.
#[test]
fn the_scan_sees_real_files_and_the_1939_fix_sites() {
    let roots = sweep_roots();
    assert!(roots.len() >= 5, "sweep_roots() returned suspiciously few roots: {roots:?}");
    let total_files: usize = roots.iter().map(|r| rust_files(r).len()).sum();
    assert!(
        total_files > 50,
        "swept only {total_files} .rs files across {} roots — sweep_roots() is probably wrong",
        roots.len()
    );

    // Both #1939 fix sites moved into the LM Studio backend: #316.
    let backend_path = workspace_root().join("crates/darkmux-profiles/src/engine/lmstudio.rs");
    let backend = std::fs::read_to_string(&backend_path).unwrap_or_else(|e| panic!("reading {}: {e}", backend_path.display()));
    for method in ["fn version(", "fn resident_ids("] {
        let start = backend.find(method).unwrap_or_else(|| panic!("lmstudio.rs has no `{method}`"));
        let body = &backend[start..];
        let body = &body[..body.find("\n    }\n").unwrap_or(body.len())];
        assert!(
            body.contains("config_access::lms_bin()"),
            "the LM Studio backend's `{method}` no longer resolves through the accessor — did #1939 regress?"
        );
    }
}

/// A comment mentioning the antipattern does not trip the scan: #2534.
#[test]
fn a_comment_naming_the_antipattern_does_not_trip_the_scan() {
    let src = "fn spawner() {\n    // do not write: Command::new(\"lms\")\n}\n";
    let findings: Vec<_> = src
        .lines()
        .filter(|l| code_only(l).contains(ANTIPATTERN))
        .collect();
    assert!(
        findings.is_empty(),
        "a comment mentioning the antipattern text tripped the scan: {findings:?}"
    );
}
