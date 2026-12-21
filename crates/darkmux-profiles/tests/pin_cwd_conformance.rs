//! Conformance: every `lms` spawn in the swept crates pins its cwd, directly or through `run_bounded`:
//! #2534, #1863. A best-effort text lint; its blind spots and the durable fix: #2572.

use std::path::{Path, PathBuf};

/// The literal shapes this codebase spawns `lms` with: #2534, #1939.
const LMS_SPAWN_PATTERNS: &[&str] = &[
    "Command::new(\"lms\")",
    "Command::new(lms_bin())",
    "Command::new(darkmux_types::config_access::lms_bin())",
];

const PIN_CALL: &str = "pin_cwd(";
/// Its own body is checked by `run_bounded_itself_pins_cwd_via_the_named_helper`.
const CHOKEPOINT_CALL: &str = "run_bounded(";

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every check runs on code, never raw source: a comment naming `pin_cwd(` defeated the guard: #2534.
/// A `//` inside an earlier string on the line blinds the rest, which fails loud.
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

/// Every declaration form Rust allows; a missed one would silently stop checking a renamed anchor.
fn is_fn_decl_line(line: &str) -> bool {
    let mut t = code_only(line).trim_start();
    loop {
        if let Some(rest) = t.strip_prefix("pub") {
            let rest = rest.trim_start();
            let rest = if rest.starts_with('(') {
                match rest.find(')') {
                    Some(i) => &rest[i + 1..],
                    None => return false,
                }
            } else {
                rest
            };
            t = rest.trim_start();
            continue;
        }
        if let Some(rest) = t.strip_prefix('"') {
            match rest.find('"') {
                Some(i) => {
                    t = rest[i + 1..].trim_start();
                    continue;
                }
                None => return false,
            }
        }
        let mut advanced = false;
        for kw in ["const ", "unsafe ", "async ", "extern ", "default "] {
            if let Some(rest) = t.strip_prefix(kw) {
                t = rest.trim_start();
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    t.starts_with("fn ")
}

/// Bounded on brace depth, not the next `fn` line, so no declaration form widens it: #2534.
/// Comment-stripped; a pin after an inner block is missed, which fails loud.
fn same_function_window(lines: &[&str], start_idx: usize) -> String {
    let mut depth: i32 = 0;
    let mut entered = false;
    let mut end = lines.len();
    for (offset, line) in lines[start_idx..].iter().enumerate() {
        for ch in code_only(line).chars() {
            match ch {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            if depth > 0 {
                entered = true;
            }
        }
        if (entered && depth <= 0) || depth < 0 {
            end = start_idx + offset + 1;
            break;
        }
    }
    lines[start_idx..end]
        .iter()
        .map(|l| code_only(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A renamed function must fail loud, not silently stop being checked.
fn find_fn_decl(lines: &[&str], name: &str) -> usize {
    let needle = format!("fn {name}(");
    lines
        .iter()
        .position(|l| is_fn_decl_line(l) && code_only(l).contains(&needle))
        .unwrap_or_else(|| panic!("no `fn {name}(` found — did it get renamed?"))
}

struct Finding {
    file: PathBuf,
    line: usize, // 1-based
    text: String,
}

fn all_lms_spawn_matches(root: &Path) -> Vec<(PathBuf, usize, bool)> {
    let mut matches = Vec::new();
    for file in rust_files(root) {
        let src = std::fs::read_to_string(&file).unwrap_or_else(|e| panic!("reading {}: {e}", file.display()));
        let lines: Vec<&str> = src.lines().collect();
        for (idx, line) in lines.iter().enumerate() {
            if LMS_SPAWN_PATTERNS.iter().any(|p| code_only(line).contains(p)) {
                let window = same_function_window(&lines, idx);
                let pinned = window.contains(PIN_CALL) || window.contains(CHOKEPOINT_CALL);
                matches.push((file.clone(), idx + 1, pinned));
            }
        }
    }
    matches
}

fn sweep_roots() -> Vec<PathBuf> {
    vec![
        manifest_dir().join("src"),
        manifest_dir().join("../darkmux-crew/src"),
        manifest_dir().join("../darkmux-lab/src"),
    ]
}

#[test]
fn every_lms_spawn_in_the_swept_crates_pins_its_cwd() {
    let mut findings: Vec<Finding> = Vec::new();
    for root in sweep_roots() {
        for (file, line, pinned) in all_lms_spawn_matches(&root) {
            if !pinned {
                let src = std::fs::read_to_string(&file).unwrap();
                let text = src.lines().nth(line - 1).unwrap_or("").trim().to_string();
                findings.push(Finding { file, line, text });
            }
        }
    }

    assert!(
        findings.is_empty(),
        "found {} `lms` spawn(s) with no cwd pin in the same function (#2534 — #1863 pinned \
         every spawn's cwd but only the `run_bounded` chokepoint had a test; these bypass it):\n{}\n\n\
         Fix: call `darkmux_profiles::process::pin_cwd(&mut cmd)` right after constructing the \
         `Command`, or route the call through `run_bounded` if it's a darkmux-profiles-internal \
         spawn that can accept that runner's stdio/deadline shape.",
        findings.len(),
        findings.iter().map(|f| format!("  {}:{}: {}", f.file.display(), f.line, f.text)).collect::<Vec<_>>().join("\n"),
    );
}

/// Negative control: the scan sees at least the 6 known sites, so it cannot pass vacuously: #2534.
#[test]
fn the_scan_actually_finds_the_known_sites() {
    let total: usize = sweep_roots().iter().map(|r| all_lms_spawn_matches(r).len()).sum();
    assert!(
        total >= 6,
        "the conformance scan found only {total} `lms` spawn(s) across the swept crates — \
         expected at least 6 (the known #2534 sites). Either the sweep roots are wrong, the \
         `LMS_SPAWN_PATTERNS` no longer match this codebase's spawn style, or a site was \
         deleted — in every case, `every_lms_spawn_in_the_swept_crates_pins_its_cwd` above is \
         not actually testing what it claims to.",
    );
}

/// Negative control: the window never swallows a neighbor's pin.
#[test]
fn the_window_extractor_does_not_leak_into_a_neighboring_function() {
    let src = std::fs::read_to_string(manifest_dir().join("src/lms.rs")).unwrap();
    let lines: Vec<&str> = src.lines().collect();

    // `unload` precedes `verify_unload_outcome` and must not see into it.
    let unload_idx = find_fn_decl(&lines, "unload");
    let unload_window = same_function_window(&lines, unload_idx);
    assert!(
        !unload_window.contains("fn verify_unload_outcome"),
        "the window extractor read past `unload`'s own body into its neighbor — \
         `same_function_window` is over-reaching, so every other assertion in this \
         module is unearned"
    );
    assert!(unload_window.contains("run_bounded("), "sanity: `unload`'s own body is what got extracted");
}

/// Negative control: the window stops before a neighbor in every declaration form: #2534.
#[test]
fn the_window_extractor_stops_before_a_neighbor_in_any_declaration_form() {
    let forms = [
        "fn",
        "pub fn",
        "pub(crate) fn",
        "pub(super) fn",
        "pub(in crate::lms) fn",
        "unsafe fn",
        "pub unsafe fn",
        "const fn",
        "pub const fn",
        "async fn",
        "pub async fn",
        "extern \"C\" fn",
    ];
    for form in forms {
        let src = format!(
            "pub fn spawner() -> Result<()> {{\n\
             \x20   let mut cmd = Command::new(\"lms\");\n\
             \x20   cmd.args([\"ps\"]);\n\
             \x20   Ok(())\n\
             }}\n\
             \n\
             /// A doc comment that happens to mention run_bounded( and pin_cwd(.\n\
             {form} unrelated_neighbor(cmd: &mut Command) {{\n\
             \x20   pin_cwd(cmd);\n\
             }}\n"
        );
        let lines: Vec<&str> = src.lines().collect();
        let idx = lines
            .iter()
            .position(|l| l.contains(LMS_SPAWN_PATTERNS[0]))
            .expect("the synthetic fixture must contain the spawn shape being tested");
        let window = same_function_window(&lines, idx);
        assert!(
            !window.contains(PIN_CALL) && !window.contains(CHOKEPOINT_CALL),
            "`same_function_window` ran past its own function into a neighbor declared \
             `{form}` — an unpinned spawn with a neighbor in that form reads as pinned, and \
             `every_lms_spawn_in_the_swept_crates_pins_its_cwd` is unearned.\n\
             window was:\n{window}"
        );
    }
}

/// Negative control: a comment naming the pin does not satisfy the guard: #2534.
#[test]
fn a_comment_naming_the_pin_does_not_satisfy_the_guard() {
    let cases = [
        "    // TODO: we should call pin_cwd(&mut cmd) here once #9999 lands.",
        "    /// routed through run_bounded( elsewhere",
        "    cmd.args([\"ps\"]); // pin_cwd(&mut cmd) is handled by the caller",
    ];
    for comment in cases {
        let src = format!(
            "pub fn spawner() -> Result<()> {{\n\
             \x20   let mut cmd = Command::new(\"lms\");\n\
             {comment}\n\
             \x20   Ok(())\n\
             }}\n"
        );
        let lines: Vec<&str> = src.lines().collect();
        let idx = lines
            .iter()
            .position(|l| l.contains(LMS_SPAWN_PATTERNS[0]))
            .expect("the synthetic fixture must contain the spawn shape being tested");
        let window = same_function_window(&lines, idx);
        assert!(
            !window.contains(PIN_CALL) && !window.contains(CHOKEPOINT_CALL),
            "a comment satisfied the cwd-pin guard — `code_only` is no longer stripping comment \
             text, so an unpinned spawn passes as long as some line near it MENTIONS the \
             helper.\n  comment: {comment}\n  window was:\n{window}"
        );
    }
}

/// `run_bounded` builds no `Command`, so the scan cannot see its pin; this checks it directly.
#[test]
fn run_bounded_itself_pins_cwd_via_the_named_helper() {
    let src = std::fs::read_to_string(manifest_dir().join("src/gestalt_host/lms_host.rs")).unwrap();
    let lines: Vec<&str> = src.lines().collect();
    let idx = find_fn_decl(&lines, "run_bounded");
    let window = same_function_window(&lines, idx);
    assert!(
        window.contains(PIN_CALL),
        "`run_bounded` (the #1863 chokepoint) no longer calls `pin_cwd(` — every caller that \
         relies on flowing through it for its cwd pin (this module's main scan treats \
         `run_bounded(` as sufficient) is now unprotected too."
    );
}
