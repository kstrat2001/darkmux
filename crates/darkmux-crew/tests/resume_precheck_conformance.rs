//! (#2614) A production file that sets a `resume_from` field to anything but `None` overrides `resume_precheck()`
//! in the owning `impl StepKind for` block. A lint, not a parser: its blind spots are in #3914.

use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The same list as `cwd_policy_conformance::sweep_roots`, duplicated per test binary; extend both together.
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

/// A `//` inside a string blinds the rest of the line: a missed match, a loud failure. `/* */` is not blinded.
fn code_only(line: &str) -> &str {
    match line.find("//") {
        Some(i) => &line[..i],
        None => line,
    }
}

/// A `resume_from` struct-literal field set to anything but `None`. `prev_char` carries across lines, since the
/// comma before a field usually ends the line above.
fn resume_non_none_site(line: &str, prev_char_in: Option<char>) -> (Option<String>, Option<char>) {
    let trimmed = line.trim();
    let last_char_of_line = trimmed.chars().last();
    let new_prev_char = last_char_of_line.or(prev_char_in);

    if trimmed.starts_with("let ") {
        // A local binding names a variable, not a field; its later use in a struct literal is what counts.
        return (None, new_prev_char);
    }

    let bytes = line.as_bytes();
    let mut search_from = 0usize;
    let mut prev_char = prev_char_in;
    while let Some(rel) = line[search_from..].find("resume_from") {
        let start = search_from + rel;
        let end = start + "resume_from".len();

        let within_line_prev = line[..start].trim_end().chars().last();
        let effective_prev_char = within_line_prev.or(prev_char);

        let prev_is_word =
            start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let next_is_word =
            end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if prev_is_word || next_is_word {
            search_from = end;
            continue;
        }

        if effective_prev_char == Some('"') {
            // A string literal naming the JSON config key, not a field.
            search_from = end;
            continue;
        }

        let is_field_position = matches!(effective_prev_char, Some('{') | Some(','));
        if is_field_position {
            let rest = &line[end..];
            let next_char = rest.trim_start().chars().next();
            match next_char {
                Some(':') => {
                    let after_colon = rest.trim_start()[1..].trim_start();
                    let value_end = after_colon.find([',', '}']).unwrap_or(after_colon.len());
                    let value = after_colon[..value_end].trim();
                    if value != "None" {
                        return (
                            Some(format!("`resume_from: {value}` (not `None`)")),
                            new_prev_char,
                        );
                    }
                }
                Some(',') | Some('}') => {
                    return (
                        Some(
                            "`resume_from` (struct-literal shorthand field, non-literal value)"
                                .to_string(),
                        ),
                        new_prev_char,
                    );
                }
                _ => {}
            }
        }
        prev_char = Some('_'); // the last char of "resume_from" itself
        search_from = end;
    }
    (None, new_prev_char)
}

/// The line range lets `owning_block` attribute a site to one block, not the whole file (#2614).
struct ImplBlock {
    type_name: String,
    start_line: usize,
    end_line: usize,
    has_precheck: bool,
}

fn scan_file(path: &Path) -> (Vec<ImplBlock>, Vec<(usize, String)>) {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()));
    let mut depth: i64 = 0;
    let mut test_mod_depths: Vec<i64> = Vec::new();
    let mut pending_cfg_test = false;
    let mut prev_char: Option<char> = None;
    let mut current_impl: Option<(i64, usize, String, bool)> = None;
    let mut impl_blocks: Vec<ImplBlock> = Vec::new();
    let mut flagged: Vec<(usize, String)> = Vec::new();

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = code_only(raw_line);
        let trimmed = line.trim();

        if trimmed == "#[cfg(test)]" {
            pending_cfg_test = true;
        }

        // Threaded across test lines too, so the trailing-comma check stays right; only recording is gated.
        let (site, new_prev_char) = resume_non_none_site(line, prev_char);
        prev_char = new_prev_char;

        if test_mod_depths.is_empty() {
            if current_impl.is_none() {
                if let Some(at) = line.find("impl StepKind for ") {
                    let rest = &line[at + "impl StepKind for ".len()..];
                    let type_name = rest.split([' ', '{', '<']).next().unwrap_or("").trim().to_string();
                    if !type_name.is_empty() {
                        current_impl = Some((depth, line_no, type_name, false));
                    }
                }
            }
            if let Some((_, _, _, has)) = current_impl.as_mut() {
                if line.contains("fn resume_precheck(") {
                    *has = true;
                }
            }
            if let Some(site) = site {
                flagged.push((line_no, site));
            }
        }

        if pending_cfg_test && trimmed.starts_with("mod ") && line.contains('{') {
            test_mod_depths.push(depth);
            pending_cfg_test = false;
        } else if !trimmed.is_empty() && !trimmed.starts_with('#') {
            pending_cfg_test = false;
        }

        for ch in line.chars() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if test_mod_depths.last() == Some(&depth) {
                        test_mod_depths.pop();
                    }
                    if current_impl.as_ref().map(|t| t.0) == Some(depth) {
                        let (_, start_line, type_name, has_precheck) = current_impl.take().unwrap();
                        impl_blocks.push(ImplBlock { type_name, start_line, end_line: line_no, has_precheck });
                    }
                }
                _ => {}
            }
        }
    }
    (impl_blocks, flagged)
}

/// Contained, then the nearest following block (a free builder before its impl, as `dispatch_opts_for`), then
/// the nearest preceding one. Line distance only, not a real ownership link (#3914).
fn owning_block(impl_blocks: &[ImplBlock], site_line: usize) -> Option<&ImplBlock> {
    if let Some(b) = impl_blocks.iter().find(|b| b.start_line <= site_line && site_line <= b.end_line) {
        return Some(b);
    }
    if let Some(b) = impl_blocks.iter().filter(|b| b.start_line > site_line).min_by_key(|b| b.start_line) {
        return Some(b);
    }
    impl_blocks.iter().filter(|b| b.end_line < site_line).max_by_key(|b| b.end_line)
}

#[test]
fn every_resume_wiring_file_declares_resume_precheck() {
    let mut missing = Vec::new();
    let mut seen_any_wiring = false;
    for root in sweep_roots() {
        for file in rust_files(&root) {
            let (impl_blocks, flagged) = scan_file(&file);
            if flagged.is_empty() {
                continue;
            }
            seen_any_wiring = true;
            if impl_blocks.is_empty() {
                // Out of scope: no `StepKind` here for the requirement to attach to.
                continue;
            }
            for (line_no, site) in &flagged {
                let owner = owning_block(&impl_blocks, *line_no).unwrap_or_else(|| {
                    panic!(
                        "{}:{line_no}: `impl_blocks` is non-empty but `owning_block` found no \
                         owner — this attribution logic is broken, not the swept file",
                        file.display()
                    )
                });
                if !owner.has_precheck {
                    missing.push(format!(
                        "{}:{line_no}: {site} (attributed to `impl StepKind for {}` at line {}, \
                         which declares no `fn resume_precheck(`)",
                        file.display(),
                        owner.type_name,
                        owner.start_line
                    ));
                }
            }
        }
    }
    assert!(
        seen_any_wiring,
        "swept zero `resume_from`-non-`None` sites — the sweep roots or the match pattern \
         regressed (dispatch.internal's own wiring in step_kinds/builtins.rs should always match)"
    );
    assert!(
        missing.is_empty(),
        "the following site(s) set a `resume_from`-shaped field to something other than `None` \
         but were attributed to an `impl StepKind for` block that declares no `fn \
         resume_precheck(` override, so a `--resume-from`-shaped value wired through this \
         kind's config would reach model selection with no scheduler-level checkpoint gate ever \
         asked (see `StepKind::resume_precheck`'s own doc for the hazard this closes): \
         {missing:?}",
    );
}
