//! Where the bundler reads files: `Worktree` sees the whole tree; `GithubApi` sees the changed files plus one import
//! hop, capped, and reports what it dropped. Why: #1236.

use super::diff;
use super::scan;
use anyhow::{Context, Result};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Changed files past the cap are dropped and counted (`unscanned_file_count`), never fetched. Why: #1236.
pub const MAX_API_FILES: usize = 30;

pub enum FileSource {
    Worktree(PathBuf),
    GithubApi {
        repo: String,
        head_sha: String,
        /// `None` is a cached 404, so a probed import candidate is fetched once. Why: #1236.
        cache: RefCell<HashMap<String, Option<String>>>,
        unscanned: RefCell<usize>,
    },
}

impl FileSource {
    pub fn worktree(root: impl Into<PathBuf>) -> Self {
        FileSource::Worktree(root.into())
    }

    pub fn github_api(repo: impl Into<String>, head_sha: impl Into<String>) -> Self {
        FileSource::GithubApi {
            repo: repo.into(),
            head_sha: head_sha.into(),
            cache: RefCell::new(HashMap::new()),
            unscanned: RefCell::new(0),
        }
    }

    pub fn unscanned_file_count(&self) -> usize {
        match self {
            FileSource::Worktree(_) => 0,
            FileSource::GithubApi { unscanned, .. } => *unscanned.borrow(),
        }
    }

    /// `Ok(None)` is a missing or unreadable file, never an error. Why: #1236.
    pub fn read_file(&self, path: &str) -> Result<Option<String>> {
        match self {
            FileSource::Worktree(root) => Ok(read_worktree_file(root, path)),
            FileSource::GithubApi { repo, head_sha, cache, .. } => {
                if let Some(hit) = cache.borrow().get(path) {
                    return Ok(hit.clone());
                }
                let fetched = gh_api_fetch(repo, head_sha, path)?;
                cache.borrow_mut().insert(path.to_string(), fetched.clone());
                Ok(fetched)
            }
        }
    }

    pub fn candidate_files(&self, diff_text: &str) -> Result<Vec<String>> {
        match self {
            FileSource::Worktree(root) => Ok(iter_ts_files(root)),
            FileSource::GithubApi { .. } => self.github_candidate_files(diff_text),
        }
    }

    fn github_candidate_files(&self, diff_text: &str) -> Result<Vec<String>> {
        let FileSource::GithubApi { unscanned, .. } = self else {
            unreachable!("github_candidate_files is only dispatched on GithubApi");
        };
        let mut result: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        let mut dropped = 0usize;
        for path in changed_files_from_diff(diff_text) {
            if seen.contains(&path) {
                continue;
            }
            if result.len() >= MAX_API_FILES {
                dropped += 1;
                continue;
            }
            seen.insert(path.clone());
            result.push(path);
        }
        *unscanned.borrow_mut() = dropped;
        if dropped > 0 {
            eprintln!(
                "bundle: GithubApi file budget exceeded — {dropped} changed file(s) beyond \
                 the MAX_API_FILES={MAX_API_FILES} cap will not be scanned (bundles carry a \
                 manifest line naming the truncation)"
            );
        }

        // `fetch_budget` bounds the speculative probes, mostly 404s, apart from the candidate cap. Why: #1236.
        if result.len() < MAX_API_FILES {
            let frontier = result.clone();
            let mut fetch_budget = MAX_API_FILES;
            'hop: for from_path in frontier {
                if result.len() >= MAX_API_FILES || fetch_budget == 0 {
                    break;
                }
                let Some(content) = self.read_file(&from_path)? else {
                    continue;
                };
                for spec in parse_relative_imports(&content) {
                    if result.len() >= MAX_API_FILES {
                        break 'hop;
                    }
                    if fetch_budget == 0 {
                        break 'hop;
                    }
                    for candidate in resolve_relative_import_candidates(&from_path, &spec) {
                        if fetch_budget == 0 {
                            break 'hop;
                        }
                        if seen.contains(&candidate) {
                            continue;
                        }
                        let found = self.read_file(&candidate)?;
                        fetch_budget -= 1;
                        if found.is_some() {
                            seen.insert(candidate.clone());
                            result.push(candidate);
                            break;
                        }
                    }
                }
            }
        }
        Ok(result)
    }
}

fn read_worktree_file(root: &Path, path: &str) -> Option<String> {
    let full = root.join(path);
    std::fs::read_to_string(full).ok()
}

pub fn iter_ts_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    walk_ts_files(root, root, &mut out);
    out.sort();
    out
}

fn walk_ts_files(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if scan::TS_EXCLUDE_DIRS.contains(&name_str.as_ref()) || name_str.starts_with('.') {
                continue;
            }
            walk_ts_files(root, &path, out);
        } else if name_str.ends_with(".ts") || name_str.ends_with(".tsx") {
            if let Ok(rel) = path.strip_prefix(root) {
                let rel_str = rel.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
                if rel_str.starts_with("tests/") {
                    continue;
                }
                out.push(rel_str);
            }
        }
    }
}

pub fn changed_files_from_diff(diff_text: &str) -> Vec<String> {
    diff::parse_diff(diff_text)
        .into_iter()
        .map(|(path, _)| path)
        .filter(|p| scan::ts_file(p))
        .collect()
}

/// Relative specifiers only: a package name has nothing to resolve against and goes to the manifest. Why: #1236.
pub fn parse_relative_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !(trimmed.starts_with("import") || trimmed.starts_with("export")) {
            continue;
        }
        if let Some(spec) = extract_from_specifier(trimmed) {
            if spec.starts_with("./") || spec.starts_with("../") {
                out.push(spec);
            }
        }
    }
    out
}

/// Known gap: `rfind` mis-anchors when the module itself is named `from`; the result is advisory. Why: #1236.
fn extract_from_specifier(line: &str) -> Option<String> {
    let search_from = if let Some(idx) = line.rfind("from") {
        &line[idx + 4..]
    } else {
        line.strip_prefix("import")?
    };
    let bytes = search_from.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\'' || b == b'"' {
            let quote = b;
            let rest = &search_from[i + 1..];
            if let Some(end) = rest.as_bytes().iter().position(|&c| c == quote) {
                return Some(rest[..end].to_string());
            }
            return None;
        }
    }
    None
}

/// Best-effort: an unrecognized binding clause is skipped. Why: #1236.
pub fn parse_import_bindings(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("import") {
            continue;
        }
        let Some(module) = extract_from_specifier(trimmed) else {
            continue;
        };
        let Some(from_idx) = trimmed.rfind("from") else {
            continue;
        };
        let clause = trimmed["import".len()..from_idx].trim();
        for part in clause.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some(inner) = part.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                for item in inner.split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    let binding = match item.find(" as ") {
                        Some(idx) => item[idx + 4..].trim(),
                        None => item,
                    };
                    if !binding.is_empty() {
                        out.insert(binding.to_string(), module.clone());
                    }
                }
            } else if let Some(rest) = part.strip_prefix("* as ") {
                let binding = rest.trim();
                if !binding.is_empty() {
                    out.insert(binding.to_string(), module.clone());
                }
            } else if part.chars().next().map(|c| c.is_alphabetic() || c == '_' || c == '$').unwrap_or(false) {
                out.insert(part.to_string(), module.clone());
            }
        }
    }
    out
}

/// A NodeNext import names the emitted `.js` file; the source on disk is `.ts`. Why: #1761.
const ESM_SOURCE_EXTENSIONS: &[&str] = &[".js", ".jsx", ".mjs", ".cjs"];

/// In Node/TS resolution order, then the same again with an ESM extension stripped. Why: #1761.
pub fn resolve_relative_import_candidates(from_path: &str, spec: &str) -> Vec<String> {
    let from_dir = match from_path.rfind('/') {
        Some(idx) => &from_path[..idx],
        None => "",
    };
    let resolved = normalize_path(from_dir, spec);
    let mut out = vec![
        format!("{resolved}.ts"),
        format!("{resolved}.tsx"),
        format!("{resolved}/index.ts"),
        format!("{resolved}/index.tsx"),
    ];
    for ext in ESM_SOURCE_EXTENSIONS {
        if let Some(stripped) = resolved.strip_suffix(ext) {
            out.push(format!("{stripped}.ts"));
            out.push(format!("{stripped}.tsx"));
            out.push(format!("{stripped}/index.ts"));
            out.push(format!("{stripped}/index.tsx"));
            break;
        }
    }
    out
}

fn normalize_path(base_dir: &str, spec: &str) -> String {
    let mut segments: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').collect()
    };
    for part in spec.split('/') {
        match part {
            "." | "" => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    segments.join("/")
}

/// The module's only network call; unit tests cover the pure functions above instead. Why: #1236.
fn gh_api_fetch(repo: &str, head_sha: &str, path: &str) -> Result<Option<String>> {
    let endpoint = format!("repos/{repo}/contents/{path}?ref={head_sha}");
    let output = Command::new("gh")
        .args(["api", &endpoint, "-H", "Accept: application/vnd.github.raw"])
        .output()
        .with_context(|| format!("running `gh api {endpoint}`"))?;
    if !output.status.success() {
        // Any failure reads as not found: a 404 is the normal answer to a speculative probe. Why: #1236.
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_files_from_diff_filters_ts_and_drops_deletions() {
        let d = "+++ b/src/a.ts\n@@ -1,1 +1,1 @@\n+x\n\
+++ b/src/b.json\n@@ -1,1 +1,1 @@\n+y\n\
+++ /dev/null\n@@ -1,1 +0,0 @@\n-z\n";
        let files = changed_files_from_diff(d);
        assert_eq!(files, vec!["src/a.ts".to_string()]);
    }

    #[test]
    fn parse_relative_imports_finds_relative_specs_only() {
        let src = "import { foo } from './helpers';\n\
                    import bar from '../lib/bar';\n\
                    import 'reflect-metadata';\n\
                    import { z } from 'zod';\n\
                    export { thing } from './thing';\n";
        let specs = parse_relative_imports(src);
        assert_eq!(specs, vec!["./helpers", "../lib/bar", "./thing"]);
    }

    #[test]
    fn resolve_relative_import_candidates_builds_four_variants() {
        let cands = resolve_relative_import_candidates("src/services/order.ts", "./helpers");
        assert_eq!(
            cands,
            vec![
                "src/services/helpers.ts".to_string(),
                "src/services/helpers.tsx".to_string(),
                "src/services/helpers/index.ts".to_string(),
                "src/services/helpers/index.tsx".to_string(),
            ]
        );
    }

    #[test]
    fn resolve_relative_import_candidates_handles_parent_dir() {
        let cands = resolve_relative_import_candidates("src/services/order.ts", "../lib/bar");
        assert_eq!(cands[0], "src/lib/bar.ts");
    }

    #[test]
    fn resolve_relative_import_candidates_also_strips_the_esm_js_extension() {
        // Why: #1761.
        let cands = resolve_relative_import_candidates("src/services/order.ts", "./data-source.js");
        assert_eq!(
            cands,
            vec![
                "src/services/data-source.js.ts".to_string(),
                "src/services/data-source.js.tsx".to_string(),
                "src/services/data-source.js/index.ts".to_string(),
                "src/services/data-source.js/index.tsx".to_string(),
                "src/services/data-source.ts".to_string(),
                "src/services/data-source.tsx".to_string(),
                "src/services/data-source/index.ts".to_string(),
                "src/services/data-source/index.tsx".to_string(),
            ]
        );
    }

    #[test]
    fn resolve_relative_import_candidates_strips_jsx_mjs_cjs_too() {
        assert!(resolve_relative_import_candidates("src/order.ts", "./widget.jsx")
            .contains(&"src/widget.ts".to_string()));
        assert!(resolve_relative_import_candidates("src/order.ts", "./legacy.mjs")
            .contains(&"src/legacy.ts".to_string()));
        assert!(resolve_relative_import_candidates("src/order.ts", "./old.cjs")
            .contains(&"src/old.ts".to_string()));
    }

    #[test]
    fn resolve_relative_import_candidates_leaves_a_bare_ts_specifier_unchanged() {
        let cands = resolve_relative_import_candidates("src/order.ts", "./pricing.ts");
        assert_eq!(
            cands,
            vec![
                "src/pricing.ts.ts".to_string(),
                "src/pricing.ts.tsx".to_string(),
                "src/pricing.ts/index.ts".to_string(),
                "src/pricing.ts/index.tsx".to_string(),
            ]
        );
    }

    #[test]
    fn parse_relative_imports_skips_empty_specifier() {
        let src = "import from '';\n";
        let specs = parse_relative_imports(src);
        assert!(specs.is_empty(), "empty specifier must not be treated as a relative import: {specs:?}");
    }

    #[test]
    fn parse_relative_imports_on_dynamic_import_call() {
        // Current behavior, not a contract: with no `from`, the quote scan also picks up a dynamic import. Why: #1241.
        let src = "import('./foo');\n";
        let specs = parse_relative_imports(src);
        assert_eq!(
            specs,
            vec!["./foo".to_string()],
            "dynamic import() calls are currently swept up by the same best-effort scan as static imports"
        );
    }

    #[test]
    fn github_candidate_files_hard_caps_at_max_api_files() {
        // Network-free: the changed files use up the budget, so the import hop never runs.
        let mut diff = String::new();
        for i in 0..35 {
            diff.push_str(&format!("+++ b/src/f{i}.ts\n@@ -1,1 +1,1 @@\n+x\n"));
        }
        let source = FileSource::github_api("owner/repo", "deadbeef");
        let files = source.candidate_files(&diff).unwrap();
        assert_eq!(files.len(), MAX_API_FILES, "hard cap must bound total candidates");
        assert_eq!(
            source.unscanned_file_count(),
            5,
            "the 5 changed files over the cap must be reported as unscanned"
        );
        assert_eq!(files[0], "src/f0.ts");
        assert_eq!(files[MAX_API_FILES - 1], format!("src/f{}.ts", MAX_API_FILES - 1));
    }

    #[test]
    fn github_candidate_files_reports_zero_unscanned_under_cap() {
        let diff = "+++ b/src/only.ts\n@@ -1,1 +1,1 @@\n+x\n";
        let source = FileSource::github_api("invalid/invalid", "0000000");
        // Seeds the cache so the changed file's content is never fetched.
        if let FileSource::GithubApi { cache, .. } = &source {
            cache.borrow_mut().insert("src/only.ts".to_string(), None);
        }
        let files = source.candidate_files(diff).unwrap();
        assert_eq!(files, vec!["src/only.ts".to_string()]);
        assert_eq!(source.unscanned_file_count(), 0);
    }
}
