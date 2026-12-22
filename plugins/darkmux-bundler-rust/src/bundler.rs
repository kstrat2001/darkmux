//! One bundle per hunk that touches a `.rs` file, with or without facts, so a clean hunk is still reviewed.
//! A worktree is optional: without one, a bundle holds only the diff's own lines. Why: #1319.

use crate::contract::{Bundle, BundleRef, BundleSet};
use crate::diff::{parse_diff, Hunk};
use crate::facts;
use crate::scan;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

fn is_rust_file(path: &str) -> bool {
    path.ends_with(".rs") && !path.starts_with("target/")
}

/// `new_lines` holds strictly increasing numbers, so it aligns index for index with `new_block`.
fn new_line_numbers(hunk: &Hunk) -> Vec<u32> {
    hunk.new_lines.iter().copied().collect()
}

fn added_call_pool(hunks: &[Hunk]) -> HashSet<String> {
    let mut pool = HashSet::new();
    for h in hunks {
        pool.extend(facts::extract_calls(&h.new_block.join("\n")));
    }
    pool
}

/// A `fn` line in the hunk's window names the bundle; with none, it stays unnamed rather than guess.
fn bundle_file_diff_only(path: &str, hunks: &[Hunk]) -> Vec<Bundle> {
    let pool = added_call_pool(hunks);
    // Two hunks can resolve to one function: they merge into one bundle over the union of their spans.
    let mut seen_ids: HashMap<String, usize> = HashMap::new();
    let mut bundles: Vec<Bundle> = Vec::with_capacity(hunks.len());
    for h in hunks {
        let line_nums = new_line_numbers(h);
        if line_nums.is_empty() {
            continue; // pure-deletion hunk — nothing on the new side to bundle
        }
        let diff_facts = facts::build_differential_facts(&h.old_block.join("\n"), &pool);

        // A new file lands in one hunk, so a hunk can hold several whole functions.
        let all_spans = scan::find_all_fns_in_lines(&h.new_block);
        if !all_spans.is_empty() {
            for s in &all_spans {
                let start = line_nums.get(s.start0).copied().unwrap_or(h.new_start);
                let end = line_nums.get(s.end0).copied().unwrap_or(*line_nums.last().unwrap());
                let id = format!("{}@{path}", s.name);
                if let Some(&idx) = seen_ids.get(&id) {
                    let existing = &mut bundles[idx];
                    let r = &mut existing.code[0];
                    r.start = r.start.min(start);
                    r.end = r.end.max(end);
                    existing.truncated = existing.truncated || !s.closed;
                    for f in &diff_facts {
                        if !existing.facts.contains(f) {
                            existing.facts.push(f.clone());
                        }
                    }
                    continue;
                }
                seen_ids.insert(id.clone(), bundles.len());
                bundles.push(Bundle {
                    id,
                    code: vec![BundleRef { path: path.to_string(), start, end }],
                    facts: diff_facts.clone(),
                    fact_family: "differential".to_string(),
                    manifest: Vec::new(),
                    truncated: !s.closed,
                });
            }
            continue;
        }

        bundles.push(Bundle {
            id: format!("hunk-L{}@{path}", h.new_start),
            code: vec![BundleRef {
                path: path.to_string(),
                start: *line_nums.first().unwrap(),
                end: *line_nums.last().unwrap(),
            }],
            facts: diff_facts,
            fact_family: "differential".to_string(),
            manifest: vec![
                "enclosing function not resolvable from diff context alone (no worktree; \
                 this hunk's context window doesn't reach a `fn` line)"
                    .to_string(),
            ],
            truncated: true,
        });
    }
    bundles
}

/// The path is the diff author's input: no absolute path, `..` or symlink may leave the checkout. Why: #3074.
fn resolve_inside_worktree(worktree: &Path, path: &str) -> Result<PathBuf> {
    let escapes = || anyhow::anyhow!("diff path `{path}` resolves outside the worktree");
    let rel = Path::new(path);
    if rel.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir)) {
        return Err(escapes());
    }
    let root = worktree
        .canonicalize()
        .with_context(|| format!("resolving worktree {}", worktree.display()))?;
    let full = root
        .join(rel)
        .canonicalize()
        .with_context(|| format!("reading {path} from the worktree"))?;
    if full.starts_with(&root) {
        Ok(full)
    } else {
        Err(escapes())
    }
}

/// Hunks in one function share one bundle, and each hunk's own facts are merged into it.
fn bundle_file_with_worktree(worktree: &Path, path: &str, hunks: &[Hunk]) -> Result<Vec<Bundle>> {
    let full_path = resolve_inside_worktree(worktree, path)?;
    let content = std::fs::read_to_string(&full_path)
        .with_context(|| format!("reading {} from the worktree", full_path.display()))?;
    let file_lines: Vec<String> = content.lines().map(str::to_string).collect();
    let pool = added_call_pool(hunks);
    let mut seen_ids: HashMap<String, usize> = HashMap::new();
    let mut bundles: Vec<Bundle> = Vec::with_capacity(hunks.len());
    for h in hunks {
        if h.new_lines.is_empty() {
            continue;
        }
        let touched_line = *h.new_lines.iter().next().unwrap();
        let touched_idx0 = (touched_line as usize).saturating_sub(1);
        if touched_idx0 >= file_lines.len() {
            continue; // diff/worktree mismatch (stale checkout) — skip rather than panic
        }
        let span = scan::find_enclosing_fn(&file_lines, touched_idx0);
        let diff_facts = facts::build_differential_facts(&h.old_block.join("\n"), &pool);

        let (id, start_line, end_line, truncated, manifest) = match &span {
            Some(s) => {
                let id = format!("{}@{path}", s.name);
                if let Some(&idx) = seen_ids.get(&id) {
                    let existing = &mut bundles[idx];
                    for f in diff_facts {
                        if !existing.facts.contains(&f) {
                            existing.facts.push(f);
                        }
                    }
                    continue;
                }
                seen_ids.insert(id.clone(), bundles.len());
                (id, (s.start0 + 1) as u32, (s.end0 + 1) as u32, !s.closed, Vec::new())
            }
            None => {
                let line_nums = new_line_numbers(h);
                (
                    format!("hunk-L{}@{path}", h.new_start),
                    *line_nums.first().unwrap(),
                    *line_nums.last().unwrap(),
                    true,
                    vec!["no enclosing `fn` found (module-level code, or the file didn't \
                          brace-match cleanly)"
                        .to_string()],
                )
            }
        };
        bundles.push(Bundle {
            id,
            code: vec![BundleRef { path: path.to_string(), start: start_line, end: end_line }],
            facts: diff_facts,
            fact_family: "differential".to_string(),
            manifest,
            truncated,
        });
    }
    Ok(bundles)
}

pub fn build_bundles(worktree: Option<&Path>, diff_text: &str) -> Result<BundleSet> {
    let files = parse_diff(diff_text);
    let mut bundles = Vec::new();
    for (path, hunks) in &files {
        if !is_rust_file(path) {
            continue;
        }
        let file_bundles = match worktree {
            Some(wt) => bundle_file_with_worktree(wt, path, hunks)?,
            None => bundle_file_diff_only(path, hunks),
        };
        bundles.extend(file_bundles);
    }
    Ok(BundleSet { bundles })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Joined lines, not a `\`-continued literal: continuation strips the leading space a context line needs.
    fn diff(lines: &[&str]) -> String {
        let mut s = lines.join("\n");
        s.push('\n');
        s
    }

    #[test]
    fn non_rust_files_are_skipped() {
        let d = diff(&["+++ b/README.md", "@@ -1,1 +1,1 @@", "-old", "+new"]);
        let set = build_bundles(None, &d).unwrap();
        assert!(set.bundles.is_empty());
    }

    #[test]
    fn diff_only_bundles_a_resolvable_function_and_reports_a_dropped_call() {
        let d = diff(&[
            "+++ b/src/lib.rs",
            "@@ -1,5 +1,4 @@",
            " fn process(x: u32) -> u32 {",
            "-    validate(x);",
            "     let y = x + 1;",
            "     y",
            " }",
        ]);
        let set = build_bundles(None, &d).unwrap();
        assert_eq!(set.bundles.len(), 1);
        let b = &set.bundles[0];
        assert_eq!(b.id, "process@src/lib.rs");
        assert_eq!(b.fact_family, "differential");
        assert!(!b.truncated, "the closing brace is inside the hunk's own context");
        assert!(b.facts.iter().any(|f| f.contains("`validate(...)`")));
    }

    #[test]
    fn diff_only_falls_back_to_hunk_bundle_when_no_signature_in_window() {
        let d = diff(&[
            "+++ b/src/lib.rs",
            "@@ -50,3 +50,3 @@",
            "     let mid = 1;",
            "-    let old_call = compute();",
            "+    let new_call = compute();",
            "     mid",
        ]);
        let set = build_bundles(None, &d).unwrap();
        assert_eq!(set.bundles.len(), 1);
        let b = &set.bundles[0];
        assert!(b.id.starts_with("hunk-L50@"));
        assert!(b.truncated);
        assert!(!b.manifest.is_empty());
    }

    #[test]
    fn diff_only_mode_dedupes_two_hunks_resolving_the_same_function() {
        // Hand-built: a real diff would coalesce two hunks this close.
        let d = diff(&[
            "+++ b/src/lib.rs",
            "@@ -1,6 +1,6 @@",
            " fn shared() {",
            "-    let a = 1;",
            "+    let a = 10;",
            "     let b = 2;",
            "     let c = 3;",
            "     a + b + c",
            " }",
            "@@ -1,6 +1,6 @@",
            " fn shared() {",
            "     let a = 10;",
            "     let b = 2;",
            "-    let c = 3;",
            "+    let c = 30;",
            "     a + b + c",
            " }",
        ]);
        let set = build_bundles(None, &d).unwrap();
        assert_eq!(set.bundles.len(), 1, "both hunks resolve to the same function, must dedup to one bundle");
        assert_eq!(set.bundles[0].id, "shared@src/lib.rs");
    }

    #[test]
    fn worktree_mode_dedupes_multiple_hunks_in_the_same_function() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "fn process(x: u32) -> u32 {\n    let a = 1;\n    let b = 2;\n    a + b + x\n}\n",
        )
        .unwrap();
        let d = diff(&[
            "+++ b/src/lib.rs",
            "@@ -2,1 +2,1 @@",
            "-    let a = 0;",
            "+    let a = 1;",
            "@@ -3,1 +3,1 @@",
            "-    let b = 0;",
            "+    let b = 2;",
        ]);
        let set = build_bundles(Some(dir.path()), &d).unwrap();
        assert_eq!(set.bundles.len(), 1, "both hunks resolve to the same function");
        assert_eq!(set.bundles[0].id, "process@src/lib.rs");
        assert_eq!(set.bundles[0].code[0].start, 1);
        assert_eq!(set.bundles[0].code[0].end, 5);
    }

    /// Why: #3074.
    fn escape_attempt(dir: &std::path::Path, path: &str) -> String {
        let d = diff(&[&format!("+++ b/{path}"), "@@ -1,1 +1,1 @@", "-a", "+b"]);
        build_bundles(Some(dir), &d).unwrap_err().to_string()
    }

    #[test]
    fn worktree_mode_rejects_parent_dir_paths() {
        let outer = tempfile::tempdir().unwrap();
        let wt = outer.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(outer.path().join("secret.rs"), "fn leak() {}\n").unwrap();
        let err = escape_attempt(&wt, "../secret.rs");
        assert!(err.contains("outside the worktree"), "{err}");
    }

    #[test]
    fn worktree_mode_rejects_absolute_paths() {
        let outer = tempfile::tempdir().unwrap();
        let secret = outer.path().join("secret.rs");
        std::fs::write(&secret, "fn leak() {}\n").unwrap();
        let wt = tempfile::tempdir().unwrap();
        let d = diff(&[&format!("+++ b/{}", secret.display()), "@@ -1,1 +1,1 @@", "-a", "+b"]);
        let err = build_bundles(Some(wt.path()), &d).unwrap_err().to_string();
        assert!(err.contains("outside the worktree"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn worktree_mode_rejects_symlink_escape() {
        let outer = tempfile::tempdir().unwrap();
        let wt = outer.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(outer.path().join("secret.rs"), "fn leak() {}\n").unwrap();
        std::os::unix::fs::symlink(outer.path().join("secret.rs"), wt.join("link.rs")).unwrap();
        let err = escape_attempt(&wt, "link.rs");
        assert!(err.contains("outside the worktree"), "{err}");
    }

    #[test]
    fn worktree_mode_rejects_dotdot_even_when_it_lands_back_inside() {
        let wt = tempfile::tempdir().unwrap();
        let name = wt.path().file_name().unwrap().to_str().unwrap().to_string();
        std::fs::write(wt.path().join("a.rs"), "fn a() {}\n").unwrap();
        let err = escape_attempt(wt.path(), &format!("../{name}/a.rs"));
        assert!(err.contains("outside the worktree"), "{err}");
    }
}
