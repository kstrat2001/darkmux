//! (#2577, #2612) Every production `impl StepKind for` block declares its own `cwd_policy()`, found by
//! reading source. A lint with blind spots (#3914); the Tier 1 builtins are the registry walk's.

use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// (#2612) Every workspace tree whose crate depends on darkmux-crew. Extend it before a newly dependent crate
/// implements `StepKind`.
fn sweep_roots() -> Vec<PathBuf> {
    vec![
        manifest_dir().join("src"),
        manifest_dir().join("../darkmux-lab/src"),
        manifest_dir().join("../darkmux-fleet/src"),
        manifest_dir().join("../darkmux-serve/src"),
        manifest_dir().join("../darkmux-doctor/src"),
        manifest_dir().join("../../src"),
    ]
}

/// Panics on a missing root, so a typo never sweeps zero files and passes.
fn rust_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    assert!(root.is_dir(), "conformance sweep root does not exist: {}", root.display());
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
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

/// Blinds comments as `pin_cwd_conformance` does; a `//` inside a string only causes a missed match, a loud failure.
fn code_only(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}

struct ImplBlock {
    file: PathBuf,
    type_name: String,
    has_cwd_policy: bool,
}

/// Line-oriented by design: every swept file writes the impl header and `#[cfg(test)]`/`mod` on lines of their own.
fn scan_file(path: &Path) -> Vec<ImplBlock> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let mut out = Vec::new();
    let mut depth: i64 = 0;
    let mut test_mod_depths: Vec<i64> = Vec::new();
    let mut pending_cfg_test = false;
    let mut current_impl: Option<(i64, String, bool)> = None;

    for raw_line in text.lines() {
        let line = code_only(raw_line);
        let trimmed = line.trim();

        if trimmed == "#[cfg(test)]" {
            pending_cfg_test = true;
        }

        if test_mod_depths.is_empty() && current_impl.is_none() {
            if let Some(idx) = line.find("impl StepKind for ") {
                let rest = &line[idx + "impl StepKind for ".len()..];
                let type_name =
                    rest.split([' ', '{', '<']).next().unwrap_or("").trim().to_string();
                if !type_name.is_empty() {
                    current_impl = Some((depth, type_name, false));
                }
            }
        }

        if pending_cfg_test && trimmed.starts_with("mod ") && line.contains('{') {
            test_mod_depths.push(depth);
            pending_cfg_test = false;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            // Only attribute lines and blanks may sit between `#[cfg(test)]` and its `mod`.
            pending_cfg_test = false;
        }

        if let Some((_, _, has)) = current_impl.as_mut() {
            if line.contains("fn cwd_policy(") {
                *has = true;
            }
        }

        for ch in line.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if test_mod_depths.last() == Some(&depth) {
                        test_mod_depths.pop();
                    }
                    if let Some((start, _, _)) = current_impl {
                        if depth == start {
                            let (_, type_name, has_cwd_policy) = current_impl.take().unwrap();
                            out.push(ImplBlock { file: path.to_path_buf(), type_name, has_cwd_policy });
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// The Tier 1 builtins are pinned by value by the registry walk, a stronger check; two rely on the trait default.
fn is_tier1_builtins_file(path: &Path) -> bool {
    path.ends_with("step_kinds/builtins.rs")
}

#[test]
fn every_production_step_kind_declares_its_own_cwd_policy() {
    let mut missing = Vec::new();
    let mut seen_any = false;
    for root in sweep_roots() {
        for file in rust_files(&root) {
            if is_tier1_builtins_file(&file) {
                continue;
            }
            for block in scan_file(&file) {
                seen_any = true;
                if !block.has_cwd_policy {
                    missing.push(format!("{} ({})", block.type_name, block.file.display()));
                }
            }
        }
    }
    assert!(seen_any, "swept zero `impl StepKind for` blocks — the sweep roots or the match pattern regressed");
    assert!(
        missing.is_empty(),
        "the following `impl StepKind for` block(s) declare no `cwd_policy()` override, so they \
         silently report the trait default `CwdPolicy::NoAmbientDependency` with no record that \
         anyone checked whether that's true — add an explicit `fn cwd_policy(&self) -> CwdPolicy \
         {{ ... }}` naming the audit (see any existing kind's own doc for the shape): {missing:?}",
    );
}
