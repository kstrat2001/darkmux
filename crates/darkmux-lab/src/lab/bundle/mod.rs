//! The built-in review bundler, a port of `bundler.py`: its measured heuristics win over elegance. Why: #1236.

pub mod diff;
pub mod external;
pub mod facts;
pub mod scan;
pub mod source;

pub use external::{external_bundles, is_plugin_decline};
pub use source::FileSource;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

/// A backstop against pathological input, not a judgment that a long function is unreviewable.
/// Measure how often it fires before changing it. Why: #1764.
pub const MAX_BUNDLE_LINES: usize = 2000;

/// 1-indexed and inclusive; part of the frozen external `--bundler` JSON. Why: #1236.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleRef {
    pub path: String,
    pub start: u32,
    pub end: u32,
}

/// This JSON shape is frozen: external `--bundler` commands emit it. Additive fields only. Why: #1236.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bundle {
    /// `<fn>@<path>`, shared by a function's family bundles, or `toplevel:<start>-<end>@<path>`. Why: #1761.
    pub id: String,
    pub code: Vec<BundleRef>,
    pub facts: Vec<String>,
    pub fact_family: String,
    /// Symbols `code` references that neither it nor the `FileSource` defines. Why: #1236.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manifest: Vec<String>,
    /// Some region in `code` shows less than its function's full extent. Why: #1236.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BundleSet {
    pub bundles: Vec<Bundle>,
    /// Empty for an external bundler: its declines are unknown, so its zero-bundle result stays unexplained. Why: #1605.
    #[serde(default)]
    pub skip: BundleSkipReport,
}

/// One variant per decline path in `build_bundles`: a new path adds its own, never reuses one. Why: #1605.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    /// Config, lockfiles and other data; never real source. Why: #1752.
    NonCodeExtension,
    /// Real source in a language this bundler does not parse: not looked at, not benign. Why: #1752.
    SourceLanguageUnsupported,
    /// Excluded on purpose, and labeled so a test-only PR is not called fixtures or config. Why: #1605.
    TestFileExcluded,
    UnreadableInWorktree,
    NoSurvivingLines,
    /// Only for a file with no added lines: an added top-level line gets its own bundle. Why: #1761.
    NoEnclosingFunction,
    /// Recorded per function, so a sibling that bundled never hides it. Why: #1751.
    OverSizeCap,
    /// Recorded per run of top-level lines; the file may still have bundles. Why: #1761.
    TopLevelOverSizeCap,
    /// Recorded by the review's workspace filter, never by `build_bundles`. Why: #1959.
    ExcludedByWorkspaceSpec,
    /// A value from a newer darkmux: read, never written, never taken for a known reason. Why: #3035.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkippedFile {
    pub path: String,
    pub reason: SkipReason,
    /// The dropped function and its lines, e.g. `huge (lines 5-330)`; `None` for a file-scoped reason. Why: #1751.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub function: Option<String>,
}

/// A file in `files_skipped` had at least this much declined; it may still have bundles. Why: #1751.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BundleSkipReport {
    pub files_considered: usize,
    pub files_skipped: Vec<SkippedFile>,
}

/// `Some(full_end1)` when `r` is a header-only stub of a longer function. Why: #1236.
fn truncated_extent(source: &FileSource, r: &BundleRef) -> Result<Option<u32>> {
    let Some(content) = source.read_file(&r.path)? else {
        return Ok(None);
    };
    let lines: Vec<String> = content.lines().map(str::to_string).collect();
    for f in scan::find_all_functions_in_text(&lines) {
        let full_start = f.start0 as u32 + 1;
        let full_end = f.end0 as u32 + 1;
        if full_start == r.start && full_end > r.end {
            return Ok(Some(full_end));
        }
    }
    Ok(None)
}

/// The judge seat's format: its header echoes the ref as given, never clamped. Why: #1258.
pub fn slice_code(source: &FileSource, refs: &[BundleRef]) -> Result<String> {
    let mut out = String::new();
    for r in refs {
        out.push_str(&format!("// {} (lines {}-{})\n", r.path, r.start, r.end));
        match source.read_file(&r.path)? {
            Some(content) => {
                let lines: Vec<&str> = content.lines().collect();
                let start_idx = r.start.saturating_sub(1) as usize;
                let end_idx = (r.end as usize).min(lines.len());
                if start_idx < end_idx {
                    for l in &lines[start_idx..end_idx] {
                        out.push_str(l);
                        out.push('\n');
                    }
                }
                if let Some(full_end) = truncated_extent(source, r)? {
                    out.push_str(&format!(
                        "// … excerpt truncated — full function continues to line {full_end} …\n"
                    ));
                }
            }
            None => {
                out.push_str(&format!("// (unreadable: {})\n", r.path));
            }
        }
        out.push('\n');
    }
    Ok(out)
}

/// The probe seat's Phase A format, kept apart from [`slice_code`] on purpose (#1256).
/// The truncation marker is a deliberate divergence from Phase A. Why: #1754.
pub fn slice_code_probe(source: &FileSource, refs: &[BundleRef]) -> Result<String> {
    let mut seen: HashSet<(String, u32, u32)> = HashSet::new();
    let mut blocks: Vec<String> = Vec::new();
    for r in refs {
        if !seen.insert((r.path.clone(), r.start, r.end)) {
            continue;
        }
        let Some(content) = source.read_file(&r.path)? else {
            continue;
        };
        let lines: Vec<&str> = content.lines().collect();
        let s = r.start.max(1) as usize;
        let e = (r.end as usize).min(lines.len());
        if s > lines.len() {
            continue;
        }
        // A backwards ref still emits its block, empty, as the reference does. Why: #1258.
        let mut snippet = if e >= s { lines[s - 1..e].join("\n") } else { String::new() };
        if let Some(full_end) = truncated_extent(source, r)? {
            if !snippet.is_empty() {
                snippet.push('\n');
            }
            snippet.push_str(&format!(
                "// … excerpt truncated — full function continues to line {full_end} …"
            ));
        }
        blocks.push(format!(
            "### `{}` (lines {}-{})\n```typescript\n{}\n```",
            r.path, s, e, snippet
        ));
    }
    Ok(blocks.join("\n\n"))
}

/// Source lines only: a [`slice_code`] header like `order.ts (lines 3-25)` would scan as a call. Why: #3953.
fn raw_code_text(source: &FileSource, refs: &[BundleRef]) -> Result<String> {
    let mut out = String::new();
    for r in refs {
        if let Some(content) = source.read_file(&r.path)? {
            let lines: Vec<&str> = content.lines().collect();
            let start_idx = r.start.saturating_sub(1) as usize;
            let end_idx = (r.end as usize).min(lines.len());
            if start_idx < end_idx {
                for l in &lines[start_idx..end_idx] {
                    out.push_str(l);
                    out.push('\n');
                }
            }
        }
    }
    Ok(out)
}

fn line_has_call(line: &str, name: &str) -> bool {
    if name.is_empty() {
        return false;
    }
    let b = line.as_bytes();
    for (idx, _) in line.match_indices(name) {
        let before_ok = idx == 0 || !is_word_byte(b[idx - 1]);
        if !before_ok {
            continue;
        }
        let mut p = idx + name.len();
        while p < b.len() && matches!(b[p], b' ' | b'\t') {
            p += 1;
        }
        if p < b.len() && b[p] == b'(' {
            return true;
        }
    }
    false
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `constructor` has no callers here: another class's declaration line reads as a call to it. Why: #1761.
fn find_caller_refs(
    source: &FileSource,
    candidate_files: &[String],
    name: &str,
    own_path: &str,
    own_span: (usize, usize),
) -> Result<Vec<BundleRef>> {
    if name == "constructor" {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut found = 0usize;
    for crel in candidate_files {
        if found >= facts::MAX_CALLERS {
            break;
        }
        let Some(content) = source.read_file(crel)? else {
            continue;
        };
        let clines: Vec<&str> = content.lines().collect();
        for (i, cl) in clines.iter().enumerate() {
            if crel == own_path && own_span.0 <= i && i <= own_span.1 {
                continue;
            }
            if line_has_call(cl, name) {
                let cs = i.saturating_sub(3);
                let ce = (i + 3).min(clines.len().saturating_sub(1));
                out.push(BundleRef {
                    path: crel.clone(),
                    start: cs as u32 + 1,
                    end: ce as u32 + 1,
                });
                found += 1;
                break;
            }
        }
    }
    Ok(out)
}

/// The module named is from the primary function's own imports, or `unknown`. Why: #1236.
fn build_manifest(
    source: &FileSource,
    code_refs: &[BundleRef],
    repo_index: &facts::RepoIndex,
    own_file_content: &str,
) -> Result<Vec<String>> {
    let mut defined: HashSet<String> = HashSet::new();
    for r in code_refs {
        if let Some(content) = source.read_file(&r.path)? {
            let lines: Vec<String> = content.lines().map(str::to_string).collect();
            for f in scan::find_all_functions_in_text(&lines) {
                if f.start0 as u32 + 1 == r.start {
                    defined.insert(f.name.clone());
                }
            }
        }
    }
    let assembled = raw_code_text(source, code_refs)?;
    let mut seen = HashSet::new();
    let mut referenced: Vec<String> = Vec::new();
    for (bare, _display, _argc) in scan::extract_calls(&assembled) {
        if seen.insert(bare.clone()) {
            referenced.push(bare);
        }
    }
    let bindings = source::parse_import_bindings(own_file_content);
    let mut manifest = Vec::new();
    for name in referenced {
        if defined.contains(&name) {
            continue;
        }
        if repo_index.get(&name).is_some() {
            continue;
        }
        let module = bindings.get(&name).cloned().unwrap_or_else(|| "unknown".to_string());
        manifest.push(format!("referenced but not defined in bundle: {name} <- {module}"));
    }
    manifest.sort();
    Ok(manifest)
}

/// Separate runs, so an import block and a tail chain never merge across a function. Why: #1761.
fn contiguous_runs(sorted: &[u32]) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let mut iter = sorted.iter().copied();
    let Some(first) = iter.next() else { return out };
    let mut start = first;
    let mut prev = first;
    for ln in iter {
        if ln == prev + 1 {
            prev = ln;
        } else {
            out.push((start, prev));
            start = ln;
            prev = ln;
        }
    }
    out.push((start, prev));
    out
}

/// An allowlist: anything else counts as unsupported source, since calling real code benign is the worse error.
/// Why: #1752.
fn is_non_code_data_extension(rel: &str) -> bool {
    const NON_CODE_EXTENSIONS: &[&str] =
        &["json", "lock", "yml", "yaml", "toml", "md", "txt", "xml", "csv", "ini", "env"];
    match rel.rsplit_once('.') {
        Some((_, ext)) => NON_CODE_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
        None => false,
    }
}

impl BundleSkipReport {
    fn decline(&mut self, path: &str, reason: SkipReason, function: Option<String>) {
        self.files_skipped.push(SkippedFile { path: path.to_string(), reason, function });
    }
}

/// Why a file [`scan::ts_file`] refused is not bundled.
fn non_ts_skip_reason(rel: &str) -> SkipReason {
    if rel.ends_with(".ts") || rel.ends_with(".tsx") {
        SkipReason::TestFileExcluded
    } else if is_non_code_data_extension(rel) {
        SkipReason::NonCodeExtension
    } else {
        SkipReason::SourceLanguageUnsupported
    }
}

fn added_call_names(files: &[(String, Vec<diff::Hunk>)]) -> HashSet<String> {
    files
        .iter()
        .flat_map(|(_path, hunks)| hunks)
        .flat_map(|h| scan::extract_calls(&h.added.join("\n")))
        .map(|(name, _display, _argc)| name)
        .collect()
}

/// The functions a file's changed lines sit in, and its added lines outside every function.
#[derive(Debug, Default)]
struct ChangedCode<'a> {
    fns: Vec<&'a scan::FnDef>,
    unenclosed_lines: Vec<u32>,
}

fn changed_code<'a>(all_fns: &'a [scan::FnDef], hunks: &[diff::Hunk]) -> ChangedCode<'a> {
    let changed: BTreeSet<u32> = hunks.iter().flat_map(|h| &h.new_lines).copied().collect();
    // `new_lines` includes unchanged context; only an added line may form a top-level bundle. Why: #1761.
    let added: HashSet<u32> = hunks.iter().flat_map(|h| &h.added_line_numbers).copied().collect();
    let mut out = ChangedCode::default();
    let mut found: HashSet<(usize, usize)> = HashSet::new();
    for ln in changed {
        match scan::enclosing_fn_for_line(all_fns, ln) {
            Some(f) => {
                if found.insert((f.start0, f.end0)) {
                    out.fns.push(f);
                }
            }
            None => {
                if added.contains(&ln) {
                    out.unenclosed_lines.push(ln);
                }
            }
        }
    }
    out
}

/// The whole body of a short callee, only the signature line of a long one.
fn callee_ref(callee: &facts::FnRecord) -> BundleRef {
    let short = callee.end0 - callee.start0 < facts::MAX_CALLEE_BODY_LINES;
    let end0 = if short { callee.end0 } else { callee.start0 };
    BundleRef { path: callee.path.clone(), start: callee.start0 as u32 + 1, end: end0 as u32 + 1 }
}

/// The old side of the first hunk that touches the function; empty when none does.
fn old_block_for<'a>(hunks: &'a [diff::Hunk], f: &scan::FnDef) -> &'a [String] {
    let (first, last) = (f.start0 as u32 + 1, f.end0 as u32 + 1);
    hunks
        .iter()
        .find(|h| h.new_start <= last && (h.new_start + h.new_block.len() as u32) >= first)
        .map_or(&[], |h| h.old_block.as_slice())
}

/// One bundle per fact family that found something; `base` itself when none did.
fn family_bundles(base: Bundle, families: [(&str, Vec<String>); 3]) -> Vec<Bundle> {
    let mut out: Vec<Bundle> = families
        .into_iter()
        .filter(|(_family, facts)| !facts.is_empty())
        .map(|(family, facts)| Bundle { facts, fact_family: family.to_string(), ..base.clone() })
        .collect();
    if out.is_empty() {
        out.push(base);
    }
    out
}

fn any_truncated(source: &FileSource, refs: &[BundleRef]) -> Result<bool> {
    for r in refs {
        if truncated_extent(source, r)?.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What every bundle of one diff is built from.
struct Bundler<'a> {
    source: &'a FileSource,
    candidate_files: &'a [String],
    repo_index: &'a facts::RepoIndex,
    added_calls: &'a HashSet<String>,
}

impl Bundler<'_> {
    fn manifest(&self, code_refs: &[BundleRef], lines: &[String]) -> Result<Vec<String>> {
        let mut manifest = build_manifest(self.source, code_refs, self.repo_index, &lines.join("\n"))?;
        // An incomplete index can leave a symbol unresolved, so every bundle says so itself. Why: #1236.
        let unscanned = self.source.unscanned_file_count();
        if unscanned > 0 {
            manifest.push(format!("file budget exceeded: {unscanned} files not scanned"));
        }
        Ok(manifest)
    }

    fn function_bundles(
        &self,
        rel: &str,
        lines: &[String],
        import_bindings: &HashMap<String, String>,
        hunks: &[diff::Hunk],
        f: &scan::FnDef,
    ) -> Result<Vec<Bundle>> {
        let fn_lines = &lines[f.start0..=f.end0];
        let params = scan::extract_params(lines, f.start0);
        let default_params = scan::extract_param_defaults(lines, f.start0);

        let mut code = vec![BundleRef {
            path: rel.to_string(),
            start: f.start0 as u32 + 1,
            end: f.end0 as u32 + 1,
        }];
        let callees = facts::resolve_callees(fn_lines, self.repo_index, rel, import_bindings);
        code.extend(callees.iter().map(|(_name, callee)| callee_ref(callee)));
        code.extend(find_caller_refs(self.source, self.candidate_files, &f.name, rel, (f.start0, f.end0))?);
        let siblings = facts::find_siblings(&f.name, rel, self.repo_index);
        code.extend(siblings.iter().map(|s| {
            let line = s.start0 as u32 + 1;
            BundleRef { path: s.path.clone(), start: line, end: line }
        }));

        let callee_index: HashMap<String, &facts::FnRecord> = callees.into_iter().collect();
        let families = [
            ("param-flow", facts::build_param_flow_facts(fn_lines, &params, &default_params, &callee_index)),
            ("differential", facts::build_differential_facts(old_block_for(hunks, f), self.added_calls)),
            ("siblings", facts::build_siblings_facts(&siblings)),
        ];
        let base = Bundle {
            id: format!("{}@{rel}", f.name),
            facts: Vec::new(),
            fact_family: "hunk".to_string(),
            manifest: self.manifest(&code, lines)?,
            truncated: any_truncated(self.source, &code)?,
            code,
        };
        Ok(family_bundles(base, families))
    }

    fn toplevel_bundle(&self, rel: &str, lines: &[String], (start, end): (u32, u32)) -> Result<Bundle> {
        let code = vec![BundleRef { path: rel.to_string(), start, end }];
        Ok(Bundle {
            // A TS identifier cannot contain `:`, so this never collides with a function's id. Why: #3953.
            id: format!("toplevel:{start}-{end}@{rel}"),
            facts: Vec::new(),
            fact_family: "toplevel".to_string(),
            manifest: self.manifest(&code, lines)?,
            truncated: false,
            code,
        })
    }
}

pub fn build_bundles(source: &FileSource, diff_text: &str) -> Result<BundleSet> {
    let files = diff::parse_diff(diff_text);
    let mut skip = BundleSkipReport { files_considered: files.len(), files_skipped: Vec::new() };
    let candidate_files = source
        .candidate_files(diff_text)
        .context("resolving candidate files for the repo-wide function index")?;
    let repo_index = facts::build_repo_index(source, &candidate_files)?;

    let added_calls = added_call_names(&files);
    let bundler =
        Bundler { source, candidate_files: &candidate_files, repo_index: &repo_index, added_calls: &added_calls };

    let mut bundles: Vec<Bundle> = Vec::new();

    for (rel, hunks) in &files {
        if !scan::ts_file(rel) {
            skip.decline(rel, non_ts_skip_reason(rel), None);
            continue;
        }
        let Some(content) = source.read_file(rel)? else {
            skip.decline(rel, SkipReason::UnreadableInWorktree, None);
            continue;
        };
        if hunks.iter().all(|h| h.new_lines.is_empty()) {
            skip.decline(rel, SkipReason::NoSurvivingLines, None);
            continue;
        }
        let lines: Vec<String> = content.lines().map(str::to_string).collect();
        let import_bindings = source::parse_import_bindings(&content);
        let all_fns = scan::find_all_functions_in_text(&lines);
        let changed = changed_code(&all_fns, hunks);
        if changed.fns.is_empty() && changed.unenclosed_lines.is_empty() {
            // A hunk with no added lines whose context lies outside every function: no changed code to bundle. Why: #1761.
            skip.decline(rel, SkipReason::NoEnclosingFunction, None);
            continue;
        }

        for f in changed.fns {
            if f.end0 - f.start0 > MAX_BUNDLE_LINES {
                let dropped = format!("{} (lines {}-{})", f.name, f.start0 as u32 + 1, f.end0 as u32 + 1);
                skip.decline(rel, SkipReason::OverSizeCap, Some(dropped));
                continue;
            }
            bundles.extend(bundler.function_bundles(rel, &lines, &import_bindings, hunks, f)?);
        }

        for (start, end) in contiguous_runs(&changed.unenclosed_lines) {
            if (end - start) as usize > MAX_BUNDLE_LINES {
                skip.decline(rel, SkipReason::TopLevelOverSizeCap, Some(format!("toplevel (lines {start}-{end})")));
                continue;
            }
            bundles.push(bundler.toplevel_bundle(rel, &lines, (start, end))?);
        }
    }

    Ok(BundleSet { bundles, skip })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write(dir: &std::path::Path, rel: &str, content: &str) {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(full, content).unwrap();
    }

    // Every expected string was captured by running `probe-runner.py` on this fixture, not by hand. Why: #1258.

    const PROBE_FIXTURE_TS: &str = "export function clampRetryDelay(attempt: number, base: number): number {\n  const delay = base * Math.pow(2, attempt);\n  return Math.min(delay, 30000);\n}\n\nexport function shouldRetry(attempt: number, maxAttempts: number): boolean {\n  return attempt < maxAttempts;\n}\n";

    fn probe_fixture_source() -> (TempDir, FileSource) {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/example.ts", PROBE_FIXTURE_TS);
        let source = FileSource::worktree(dir.path());
        (dir, source)
    }

    #[test]
    fn slice_code_probe_single_ref_matches_read_code_excerpt_golden() {
        let (_dir, source) = probe_fixture_source();
        let refs = [BundleRef { path: "src/example.ts".to_string(), start: 1, end: 4 }];
        let golden = "### `src/example.ts` (lines 1-4)\n```typescript\nexport function clampRetryDelay(attempt: number, base: number): number {\n  const delay = base * Math.pow(2, attempt);\n  return Math.min(delay, 30000);\n}\n```";
        assert_eq!(slice_code_probe(&source, &refs).unwrap(), golden);
    }

    #[test]
    fn slice_code_probe_dedupes_refs_and_joins_blocks_with_a_blank_line() {
        let (_dir, source) = probe_fixture_source();
        let refs = [
            BundleRef { path: "src/example.ts".to_string(), start: 1, end: 4 },
            BundleRef { path: "src/example.ts".to_string(), start: 1, end: 4 },
            BundleRef { path: "src/example.ts".to_string(), start: 6, end: 8 },
        ];
        let golden = "### `src/example.ts` (lines 1-4)\n```typescript\nexport function clampRetryDelay(attempt: number, base: number): number {\n  const delay = base * Math.pow(2, attempt);\n  return Math.min(delay, 30000);\n}\n```\n\n### `src/example.ts` (lines 6-8)\n```typescript\nexport function shouldRetry(attempt: number, maxAttempts: number): boolean {\n  return attempt < maxAttempts;\n}\n```";
        assert_eq!(slice_code_probe(&source, &refs).unwrap(), golden);
    }

    #[test]
    fn slice_code_probe_clamps_the_header_to_the_files_real_extent() {
        let (_dir, source) = probe_fixture_source();
        let refs = [BundleRef { path: "src/example.ts".to_string(), start: 1, end: 100 }];
        let golden = "### `src/example.ts` (lines 1-8)\n```typescript\nexport function clampRetryDelay(attempt: number, base: number): number {\n  const delay = base * Math.pow(2, attempt);\n  return Math.min(delay, 30000);\n}\n\nexport function shouldRetry(attempt: number, maxAttempts: number): boolean {\n  return attempt < maxAttempts;\n}\n```";
        assert_eq!(slice_code_probe(&source, &refs).unwrap(), golden);
    }

    #[test]
    fn slice_code_probe_skips_unreadable_and_past_eof_refs_entirely() {
        let (_dir, source) = probe_fixture_source();
        let refs = [
            BundleRef { path: "src/missing.ts".to_string(), start: 1, end: 3 },
            BundleRef { path: "src/example.ts".to_string(), start: 99, end: 120 },
            BundleRef { path: "src/example.ts".to_string(), start: 6, end: 8 },
        ];
        let out = slice_code_probe(&source, &refs).unwrap();
        assert!(
            out.starts_with("### `src/example.ts` (lines 6-8)"),
            "skipped refs leave no trace — the surviving block is the whole output: {out}"
        );
        assert!(!out.contains("missing.ts"));
        assert!(!out.contains("unreadable"));
    }

    #[test]
    fn manifest_flags_unresolvable_symbol() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/order.ts",
            "import { computeTotal } from './pricing';\n\
             import { mysteryHelper } from 'some-external-pkg';\n\
             \n\
             function placeOrder(items) {\n\
             \u{20}\u{20}const total = computeTotal(items);\n\
             \u{20}\u{20}mysteryHelper(total);\n\
             \u{20}\u{20}return total;\n\
             }\n",
        );
        write(
            dir.path(),
            "src/pricing.ts",
            "export function computeTotal(items) {\n  return items.length;\n}\n",
        );
        let diff = "+++ b/src/order.ts\n\
@@ -1,3 +1,8 @@\n\
+import { computeTotal } from './pricing';\n\
+import { mysteryHelper } from 'some-external-pkg';\n\
+\n\
+function placeOrder(items) {\n\
+  const total = computeTotal(items);\n\
+  mysteryHelper(total);\n\
+  return total;\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        let manifest_lines: Vec<&String> = set.bundles.iter().flat_map(|b| b.manifest.iter()).collect();
        assert!(
            manifest_lines
                .iter()
                .any(|l| l.contains("mysteryHelper") && l.contains("some-external-pkg")),
            "expected a manifest line for mysteryHelper, got: {manifest_lines:?}"
        );
        assert!(
            !manifest_lines.iter().any(|l| l.contains("computeTotal")),
            "computeTotal is resolvable in-repo and must not be manifested: {manifest_lines:?}"
        );
    }

    #[test]
    fn truncated_callee_marks_bundle_and_slice_marker() {
        let dir = TempDir::new().unwrap();
        let mut long_body = String::from("export function longHelper(x) {\n");
        for i in 0..50 {
            long_body.push_str(&format!("  console.log({i});\n"));
        }
        long_body.push_str("  return x;\n}\n");
        write(dir.path(), "src/helpers.ts", &long_body);
        write(
            dir.path(),
            "src/caller.ts",
            "import { longHelper } from './helpers';\n\
             function useIt(x) {\n\
             \u{20}\u{20}return longHelper(x);\n\
             }\n",
        );
        let diff = "+++ b/src/caller.ts\n\
@@ -1,2 +1,4 @@\n\
+import { longHelper } from './helpers';\n\
+function useIt(x) {\n\
+  return longHelper(x);\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty());
        let b = &set.bundles[0];
        assert!(b.truncated, "expected truncated=true, bundle: {b:?}");
        let code_text = slice_code(&source, &b.code).unwrap();
        assert!(
            code_text.contains("excerpt truncated"),
            "expected a truncation marker in slice_code output:\n{code_text}"
        );
    }

    #[test]
    fn constructor_bundle_never_attaches_a_foreign_classs_constructor() {
        // Why: #1761.
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/foo.ts",
            "export class Foo {\n\
             \u{20}\u{20}x: number;\n\
             \u{20}\u{20}constructor(x: number) {\n\
             \u{20}\u{20}\u{20}\u{20}this.x = x;\n\
             \u{20}\u{20}}\n\
             }\n",
        );
        write(
            dir.path(),
            "src/bar.ts",
            "export class Bar {\n\
             \u{20}\u{20}y: number;\n\
             \u{20}\u{20}constructor(y: number) {\n\
             \u{20}\u{20}\u{20}\u{20}this.y = y;\n\
             \u{20}\u{20}}\n\
             }\n",
        );
        let diff = "+++ b/src/foo.ts\n\
@@ -1,6 +1,6 @@\n\
 \u{20}export class Foo {\n\
 \u{20}\u{20}\u{20}x: number;\n\
 \u{20}\u{20}\u{20}constructor(x: number) {\n\
-\u{20}\u{20}\u{20}\u{20}this.x = 0;\n\
+\u{20}\u{20}\u{20}\u{20}this.x = x;\n\
 \u{20}\u{20}\u{20}}\n\
 \u{20}}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "expected at least one bundle for Foo's changed constructor");
        for b in &set.bundles {
            for r in &b.code {
                assert_ne!(
                    r.path, "src/bar.ts",
                    "Foo's constructor bundle must never carry a code ref into Bar's file — \
                     a foreign class's constructor was attached as a callee/sibling, bundle: {b:?}"
                );
            }
            for m in &b.manifest {
                assert!(
                    !m.contains("src/bar.ts"),
                    "Foo's constructor bundle's manifest must never reference Bar's file, got: {m}"
                );
            }
        }
    }

    #[test]
    fn build_bundles_on_empty_diff_returns_empty_bundle_set() {
        let dir = TempDir::new().unwrap();
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, "").unwrap();
        assert!(set.bundles.is_empty(), "an empty diff must yield an empty (not error, not null) bundle set");
    }

    #[test]
    fn build_bundles_ignores_non_ts_file_changes() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/config.json", "{\"a\": 1}\n");
        let diff = "+++ b/src/config.json\n\
@@ -1,1 +1,1 @@\n\
+{\"a\": 2}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(set.bundles.is_empty(), "a non-TS-file-only diff must yield zero bundles, got: {:?}", set.bundles);
    }


    #[test]
    fn build_bundles_on_diff_of_only_non_code_files_reports_skip_breakdown_by_reason() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "package-lock.json", "{\"lockfileVersion\": 2}\n");
        write(dir.path(), "fixtures/sample.json", "{\"a\": 1}\n");
        let diff = "+++ b/package-lock.json\n\
@@ -1,1 +1,1 @@\n\
+{\"lockfileVersion\": 3}\n\
+++ b/fixtures/sample.json\n\
@@ -1,1 +1,1 @@\n\
+{\"a\": 2}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(set.bundles.is_empty(), "a non-code-only diff must still yield zero bundles");
        assert_eq!(
            set.skip.files_considered, 2,
            "both diffed files must be counted as considered, got: {:?}",
            set.skip
        );
        assert_eq!(
            set.skip.files_skipped.len(),
            2,
            "both files must be recorded as skipped, got: {:?}",
            set.skip
        );
        let non_code_extension_count = set
            .skip
            .files_skipped
            .iter()
            .filter(|f| f.reason == SkipReason::NonCodeExtension)
            .count();
        assert_eq!(
            non_code_extension_count, 2,
            "both skips must carry the NonCodeExtension reason specifically \
             (never just a bare total), got: {:?}",
            set.skip
        );
        let paths: Vec<&str> = set.skip.files_skipped.iter().map(|f| f.path.as_str()).collect();
        assert!(paths.contains(&"package-lock.json"));
        assert!(paths.contains(&"fixtures/sample.json"));
    }

    #[test]
    fn build_bundles_separates_excluded_test_files_from_non_code_data() {
        // Drives the real assignment; `review_tests.rs` builds the reason directly, so neither alone is proof. Why: #1605.
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/foo.test.ts", "export const a = 1;\n");
        write(dir.path(), "package-lock.json", "{}\n");
        let diff = "+++ b/src/foo.test.ts\n\
@@ -1,1 +1,1 @@\n\
+export const a = 2;\n\
+++ b/package-lock.json\n\
@@ -1,1 +1,1 @@\n\
+{\"v\": 2}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();

        let by_path: std::collections::BTreeMap<&str, SkipReason> =
            set.skip.files_skipped.iter().map(|f| (f.path.as_str(), f.reason)).collect();
        assert_eq!(
            by_path.get("src/foo.test.ts"),
            Some(&SkipReason::TestFileExcluded),
            "a .test.ts file is EXCLUDED code, not non-code data: {:?}",
            set.skip
        );
        assert_eq!(
            by_path.get("package-lock.json"),
            Some(&SkipReason::NonCodeExtension),
            "a lockfile is genuinely non-code and must keep that reason: {:?}",
            set.skip
        );
    }

    #[test]
    fn build_bundles_reports_unreadable_file_skip_reason() {
        let dir = TempDir::new().unwrap();
        let diff = "+++ b/src/missing.ts\n\
@@ -1,1 +1,1 @@\n\
+export const x = 2;\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(set.bundles.is_empty());
        assert_eq!(set.skip.files_skipped.len(), 1);
        assert_eq!(set.skip.files_skipped[0].reason, SkipReason::UnreadableInWorktree);
    }

    #[test]
    fn build_bundles_bundles_a_top_level_only_change_instead_of_dropping_it() {
        // Why: #1761.
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/consts.ts",
            "export const A = 1;\nexport function untouched() {\n  return 0;\n}\n",
        );
        let diff = "+++ b/src/consts.ts\n\
@@ -1,1 +1,1 @@\n\
+export const A = 2;\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert_eq!(set.bundles.len(), 1, "the top-level line must reach a seat, got: {:?}", set.bundles);
        assert_eq!(set.bundles[0].fact_family, "toplevel");
        assert_eq!(
            set.bundles[0].code,
            vec![BundleRef { path: "src/consts.ts".to_string(), start: 1, end: 1 }]
        );
        assert!(
            set.skip.files_skipped.is_empty(),
            "a successfully-bundled top-level line must not ALSO be recorded as declined: {:?}",
            set.skip
        );
    }

    #[test]
    fn build_bundles_reports_over_size_cap_skip_reason() {
        let dir = TempDir::new().unwrap();
        let mut body = String::from("export function hugeFn(x) {\n");
        for i in 0..(MAX_BUNDLE_LINES + 20) {
            body.push_str(&format!("  console.log({i});\n"));
        }
        body.push_str("  return x;\n}\n");
        write(dir.path(), "src/huge.ts", &body);
        let diff = "+++ b/src/huge.ts\n\
@@ -1,1 +1,1 @@\n\
+  console.log(0);\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(set.bundles.is_empty(), "an over-cap function must yield zero bundles, got: {:?}", set.bundles);
        assert_eq!(set.skip.files_skipped.len(), 1);
        assert_eq!(set.skip.files_skipped[0].reason, SkipReason::OverSizeCap);
    }

    #[test]
    fn build_bundles_skips_wholly_removed_function_no_context() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/legacy.ts", "function foo(a) {\n  return a;\n}\n");
        let diff = "+++ b/src/legacy.ts\n\
@@ -4,4 +3,0 @@\n\
-\n\
-function bar(b) {\n\
-  return b;\n\
-}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(
            set.bundles.is_empty(),
            "a hunk with only removed lines (no context/added line) must yield zero bundles, got: {:?}",
            set.bundles
        );
        assert_eq!(set.skip.files_skipped.len(), 1);
        assert_eq!(set.skip.files_skipped[0].reason, SkipReason::NoSurvivingLines);
    }

    #[test]
    fn differential_family_absent_for_brand_new_file() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/newfile.ts", "function greet(name) {\n  return name;\n}\n");
        let diff = "+++ b/src/newfile.ts\n\
@@ -0,0 +1,3 @@\n\
+function greet(name) {\n\
+  return name;\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "expected at least one bundle for the new function");
        assert!(
            !set.bundles.iter().any(|b| b.fact_family == "differential"),
            "a brand-new file (no pre-image) must never produce a differential-family bundle, got: {:?}",
            set.bundles
        );
    }

    #[test]
    fn manifest_empty_when_every_symbol_resolves() {
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/order.ts",
            "import { computeTotal } from './pricing';\n\
             \n\
             function placeOrder(items) {\n\
             \u{20}\u{20}const total = computeTotal(items);\n\
             \u{20}\u{20}return total;\n\
             }\n",
        );
        write(
            dir.path(),
            "src/pricing.ts",
            "export function computeTotal(items) {\n  return items.length;\n}\n",
        );
        let diff = "+++ b/src/order.ts\n\
@@ -0,0 +1,6 @@\n\
+import { computeTotal } from './pricing';\n\
+\n\
+function placeOrder(items) {\n\
+  const total = computeTotal(items);\n\
+  return total;\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "expected at least one bundle for placeOrder");
        for b in &set.bundles {
            assert!(
                b.manifest.is_empty(),
                "expected an empty manifest when every referenced symbol resolves, got: {:?}",
                b.manifest
            );
        }
        let json = serde_json::to_string(&set).unwrap();
        assert!(
            !json.contains("\"manifest\""),
            "an empty manifest field must be omitted from serialized JSON entirely, got: {json}"
        );
    }

    #[test]
    fn slice_code_full_file_and_out_of_bounds_end_are_characterized() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/tiny.ts", "function foo(a) {\n  return a;\n}\n");
        let source = FileSource::worktree(dir.path());

        let full_ref = BundleRef { path: "src/tiny.ts".to_string(), start: 1, end: 3 };
        let full_text = slice_code(&source, std::slice::from_ref(&full_ref)).unwrap();
        assert!(full_text.contains("function foo(a) {"));
        assert!(full_text.contains("(lines 1-3)"));
        assert!(!full_text.contains("excerpt truncated"));

        // Current behavior: the slice clamps, the header echoes the ref as given. Why: #1241.
        let oob_ref = BundleRef { path: "src/tiny.ts".to_string(), start: 1, end: 100 };
        let oob_text = slice_code(&source, std::slice::from_ref(&oob_ref)).unwrap();
        assert!(
            oob_text.contains("(lines 1-100)"),
            "header echoes the ref's own out-of-range end verbatim, got: {oob_text}"
        );
        assert!(!oob_text.contains("excerpt truncated"));
        let rendered_source_lines =
            oob_text.lines().filter(|l| !l.starts_with("//") && !l.trim().is_empty()).count();
        assert_eq!(
            rendered_source_lines, 3,
            "only the file's 3 real lines may render despite end=100 (no fabricated/panicking OOB read), got:\n{oob_text}"
        );
    }

    // A synthetic repro of a production miss: a top-level chain after the only function reached no seat. Why: #1761.

    const TOPLEVEL_TAIL_TS: &str = r#"import { AppDataSource } from "./data-source.js"

const LIMIT = 10

async function main(): Promise<number> {
  await AppDataSource.initialize()
  if (LIMIT > 0) {
    return 0
  }
  return 1
}

main()
  .then((code) => {
    // exitCode, never exit() — stdout is non-blocking on a pipe and
    // exit() truncates it.
    process.exitCode = code
  })
  .catch((err) => {
    process.stderr.write(`could not run: ${String(err)}\n`)
    process.exitCode = 2
  })
"#;

    fn new_file_diff(rel: &str, content: &str) -> String {
        let n = content.lines().count();
        let mut d = format!(
            "diff --git a/{rel} b/{rel}\nnew file mode 100644\n--- /dev/null\n+++ b/{rel}\n@@ -0,0 +1,{n} @@\n"
        );
        for l in content.lines() {
            d.push('+');
            d.push_str(l);
            d.push('\n');
        }
        d
    }

    fn covered_lines(set: &BundleSet, rel: &str) -> std::collections::HashSet<u32> {
        let mut out = std::collections::HashSet::new();
        for b in &set.bundles {
            for r in &b.code {
                if r.path == rel {
                    for ln in r.start..=r.end {
                        out.insert(ln);
                    }
                }
            }
        }
        out
    }

    fn toplevel_fixture() -> (TempDir, FileSource, String, BundleSet) {
        let dir = TempDir::new().unwrap();
        let rel = "src/scripts/audit.ts";
        write(dir.path(), rel, TOPLEVEL_TAIL_TS);
        let source = FileSource::worktree(dir.path());
        let diff = new_file_diff(rel, TOPLEVEL_TAIL_TS);
        let set = build_bundles(&source, &diff).unwrap();
        (dir, source, rel.to_string(), set)
    }

    /// Why: #1761.
    #[test]
    fn context_lines_do_not_become_toplevel_bundles() {
        let dir = TempDir::new().unwrap();
        let rel = "src/a.ts";
        write(dir.path(), rel,
            "import { x } from \"./x.js\"\n\nexport function foo() {\n  return x + 1\n}\n");
        // Only line 4 is added; lines 1-2 are unchanged top-level context.
        let diff = format!(
            "diff --git a/{rel} b/{rel}\n--- a/{rel}\n+++ b/{rel}\n@@ -1,5 +1,5 @@\n import {{ x }} from \"./x.js\"\n \n export function foo() {{\n+  return x + 2\n }}\n"
        );
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, &diff).unwrap();
        let toplevel: Vec<&str> =
            set.bundles.iter().filter(|b| b.fact_family == "toplevel").map(|b| b.id.as_str()).collect();
        assert!(
            toplevel.is_empty(),
            "unchanged context lines were bundled as changed code under review: {toplevel:?}"
        );
    }

    /// Control: the next test would pass trivially on a fixture that bundles nothing.
    #[test]
    fn toplevel_control_the_function_body_is_bundled() {
        let (_dir, _source, rel, set) = toplevel_fixture();
        assert!(!set.bundles.is_empty(), "fixture produced no bundles at all — the test below would be vacuous");
        let covered = covered_lines(&set, &rel);
        let body = TOPLEVEL_TAIL_TS
            .lines()
            .position(|l| l.contains("await AppDataSource.initialize()"))
            .map(|i| i as u32 + 1)
            .expect("fixture line missing");
        assert!(covered.contains(&body), "a line inside `main` must be covered; covered = {covered:?}");
    }

    /// Why: #1761.
    #[test]
    fn toplevel_statements_after_a_function_reach_a_seat() {
        let (_dir, _source, rel, set) = toplevel_fixture();
        let covered = covered_lines(&set, &rel);

        for needle in ["process.exitCode = code", ".catch((err) => {"] {
            let ln = TOPLEVEL_TAIL_TS
                .lines()
                .position(|l| l.contains(needle))
                .map(|i| i as u32 + 1)
                .expect("fixture line missing");
            assert!(
                covered.contains(&ln),
                "line {ln} ({needle:?}) reaches no seat — it is in the diff but no bundle ref covers it. \
                 Covered lines: {covered:?}"
            );
        }
    }

    /// The invariant: a changed line is shown to a seat or recorded as declined. Why: #1761.
    #[test]
    fn every_changed_line_is_either_covered_or_accounted_for() {
        let (_dir, _source, rel, set) = toplevel_fixture();
        let covered = covered_lines(&set, &rel);
        let total = TOPLEVEL_TAIL_TS.lines().count() as u32;
        let declined = set.skip.files_skipped.iter().any(|s| s.path == rel);

        let missing: Vec<u32> = (1..=total).filter(|ln| !covered.contains(ln)).collect();
        assert!(
            missing.is_empty() || declined,
            "{} of {total} changed lines are in no bundle and the file records no decline — \
             the loss is invisible to every consumer. Missing: {missing:?}",
            missing.len()
        );
    }

    #[test]
    fn build_bundles_reports_top_level_over_size_cap_skip_reason() {
        let dir = TempDir::new().unwrap();
        let mut content = String::new();
        for i in 0..(MAX_BUNDLE_LINES + 20) {
            content.push_str(&format!("const c{i} = {i};\n"));
        }
        write(dir.path(), "src/huge_toplevel.ts", &content);
        let diff = new_file_diff("src/huge_toplevel.ts", &content);
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, &diff).unwrap();
        assert!(
            set.bundles.is_empty(),
            "an over-cap top-level run must yield zero bundles, got: {:?}",
            set.bundles
        );
        assert_eq!(set.skip.files_skipped.len(), 1, "got: {:?}", set.skip);
        assert_eq!(set.skip.files_skipped[0].reason, SkipReason::TopLevelOverSizeCap);
    }

    // The coverage audit of the invariant above: #1761. What it found but did not fix, or did not execute: #3953.

    #[test]
    fn build_bundles_silently_drops_an_over_cap_function_when_a_sibling_function_in_the_same_file_bundles(
    ) {
        let dir = TempDir::new().unwrap();
        let mut content = String::from("export function small(x) {\n  return x + 1;\n}\n\nexport function huge(x) {\n");
        for i in 0..(MAX_BUNDLE_LINES + 20) {
            content.push_str(&format!("  console.log({i});\n"));
        }
        content.push_str("  return x;\n}\n");
        write(dir.path(), "src/mixed.ts", &content);
        let diff = new_file_diff("src/mixed.ts", &content);
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, &diff).unwrap();

        assert!(!set.bundles.is_empty(), "the small function must bundle, or this test proves nothing");
        let covered = covered_lines(&set, "src/mixed.ts");
        let total = content.lines().count() as u32;
        let huge_start = content
            .lines()
            .position(|l| l.contains("export function huge"))
            .map(|i| i as u32 + 1)
            .expect("fixture line missing");

        let huge_missing: Vec<u32> = (huge_start..=total).filter(|ln| !covered.contains(ln)).collect();
        assert!(
            !huge_missing.is_empty(),
            "expected `huge`'s lines to be dropped by the size cap (fixture assumption failed): {:?}",
            set.bundles
        );

        let declined = set.skip.files_skipped.iter().any(|s| s.path == "src/mixed.ts");
        assert!(
            declined,
            "the over-cap `huge` function's decline must be recorded even though the sibling `small` \
             function bundled successfully — a mixed file must not silently swallow one function's loss: \
             {:?}",
            set.skip
        );
        let huge_entry = set
            .skip
            .files_skipped
            .iter()
            .find(|s| s.path == "src/mixed.ts")
            .expect("checked above");
        assert_eq!(huge_entry.reason, SkipReason::OverSizeCap);
        assert!(
            huge_entry.function.as_deref().is_some_and(|f| f.contains("huge")),
            "the skip entry must name the dropped function (`huge`), got: {huge_entry:?}"
        );
    }

    #[test]
    fn build_bundles_reports_darkmuxs_own_rust_source_as_unsupported_language_not_non_code() {
        // Why: #1752.
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/lib.rs", "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n");
        let diff = "+++ b/src/lib.rs\n\
@@ -0,0 +1,3 @@\n\
+pub fn add(a: i32, b: i32) -> i32 {\n\
+    a + b\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(
            set.bundles.is_empty(),
            "a real Rust source change still yields zero bundles — no language support was added, \
             only honest reporting: {:?}",
            set.bundles
        );
        assert_eq!(set.skip.files_skipped.len(), 1, "got: {:?}", set.skip);
        assert_eq!(set.skip.files_skipped[0].reason, SkipReason::SourceLanguageUnsupported);
    }

    #[test]
    fn build_bundles_reports_common_non_ts_languages_as_unsupported_not_non_code() {
        // Why: #1752.
        let cases: &[(&str, &str, &str)] = &[
            ("src/helper.py", "def add(a, b):\n    return a + b\n", "+def add(a, b):\n+    return a + b\n"),
            (
                "cmd/main.go",
                "func add(a, b int) int {\n\treturn a + b\n}\n",
                "+func add(a, b int) int {\n+\treturn a + b\n+}\n",
            ),
            (
                "scripts/deploy.sh",
                "#!/bin/sh\necho \"deploying\"\n",
                "+#!/bin/sh\n+echo \"deploying\"\n",
            ),
            (
                "migrations/001_up.sql",
                "CREATE TABLE widgets (id INT PRIMARY KEY);\n",
                "+CREATE TABLE widgets (id INT PRIMARY KEY);\n",
            ),
            (
                "src/styles.css",
                ".widget { color: red; }\n",
                "+.widget { color: red; }\n",
            ),
        ];
        for (path, content, added) in cases {
            let dir = TempDir::new().unwrap();
            write(dir.path(), path, content);
            let n = content.lines().count();
            let diff = format!("+++ b/{path}\n@@ -0,0 +1,{n} @@\n{added}");
            let source = FileSource::worktree(dir.path());
            let set = build_bundles(&source, &diff).unwrap();
            assert!(set.bundles.is_empty(), "{path}: expected zero bundles, got: {:?}", set.bundles);
            assert_eq!(
                set.skip.files_skipped.first().map(|s| s.reason),
                Some(SkipReason::SourceLanguageUnsupported),
                "{path}: got: {:?}",
                set.skip
            );
        }
    }

    #[test]
    fn resolve_callees_prefers_the_callers_explicit_import_binding_over_name_only_guessing() {
        // Why: #1753.
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/a.ts",
            "export function validate(x) {\n  return x > 0; // WRONG callee — caller.ts never imports this one\n}\n",
        );
        write(
            dir.path(),
            "src/b.ts",
            "export function validate(x) {\n  return x < 0; // the REAL callee — explicitly imported below\n}\n",
        );
        write(
            dir.path(),
            "src/caller.ts",
            "import { validate } from './b';\nfunction useIt(y) {\n  return validate(y);\n}\n",
        );
        let diff = "+++ b/src/caller.ts\n\
@@ -0,0 +1,4 @@\n\
+import { validate } from './b';\n\
+function useIt(y) {\n\
+  return validate(y);\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "expected at least one bundle for useIt");
        let callee_paths: Vec<&str> = set.bundles[0]
            .code
            .iter()
            .map(|r| r.path.as_str())
            .filter(|p| *p != "src/caller.ts")
            .collect();
        assert!(
            !callee_paths.is_empty(),
            "expected a resolved callee ref for `validate` (fixture assumption failed): {:?}",
            set.bundles[0].code
        );
        assert!(
            callee_paths.contains(&"src/b.ts"),
            "the caller's explicit `import {{ validate }} from './b'` must resolve to the REAL \
             callee (b.ts): {:?}",
            set.bundles[0].code
        );
        assert!(
            !callee_paths.contains(&"src/a.ts"),
            "the WRONG same-named function (a.ts, never imported by caller.ts) must NOT be \
             attached as the callee: {:?}",
            set.bundles[0].code
        );
    }

    #[test]
    fn resolve_callees_resolves_an_esm_js_suffixed_relative_specifier() {
        // Why: #1761.
        let dir = TempDir::new().unwrap();
        write(
            dir.path(),
            "src/data-source.ts",
            "export function loadData(x) {\n  return x; // the REAL callee — explicitly imported below\n}\n",
        );
        write(
            dir.path(),
            "src/decoy.ts",
            "export function loadData(x) {\n  return -x; // a same-named decoy elsewhere in the repo\n}\n",
        );
        write(
            dir.path(),
            "src/caller.ts",
            "import { loadData } from './data-source.js';\nfunction useIt(y) {\n  return loadData(y);\n}\n",
        );
        let diff = "+++ b/src/caller.ts\n\
@@ -0,0 +1,4 @@\n\
+import { loadData } from './data-source.js';\n\
+function useIt(y) {\n\
+  return loadData(y);\n\
+}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "expected at least one bundle for useIt");
        let callee_paths: Vec<&str> = set.bundles[0]
            .code
            .iter()
            .map(|r| r.path.as_str())
            .filter(|p| *p != "src/caller.ts")
            .collect();
        assert!(
            callee_paths.contains(&"src/data-source.ts"),
            "the caller's explicit `import {{ loadData }} from './data-source.js'` must resolve \
             to the REAL callee (data-source.ts) despite the trailing `.js`, got: {:?}",
            set.bundles[0].code
        );
        assert!(
            !callee_paths.contains(&"src/decoy.ts"),
            "the unrelated same-named decoy (decoy.ts, never imported by caller.ts) must NOT be \
             attached as the callee: {:?}",
            set.bundles[0].code
        );
    }

    #[test]
    fn renamed_file_with_edits_still_bundles_under_the_new_path() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/new_name.ts", "export function greet(name) {\n  return `hi ${name}`;\n}\n");
        let diff = "diff --git a/src/old_name.ts b/src/new_name.ts\n\
similarity index 88%\n\
rename from src/old_name.ts\n\
rename to src/new_name.ts\n\
--- a/src/old_name.ts\n\
+++ b/src/new_name.ts\n\
@@ -1,3 +1,3 @@\n\
 \u{20}export function greet(name) {\n\
-  return name;\n\
+  return `hi ${name}`;\n\
 \u{20}}\n";
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, diff).unwrap();
        assert!(!set.bundles.is_empty(), "a renamed-with-edits file must still bundle under its NEW path: {:?}", set.skip);
        assert!(
            set.bundles.iter().any(|b| b.id.contains("src/new_name.ts")),
            "got: {:?}",
            set.bundles
        );
    }

    #[test]
    fn scanner_missed_function_shapes_still_reach_a_seat_via_toplevel_fallback() {
        for (label, content) in [
            (
                "anonymous default export function",
                "export default function (x: number) {\n  return x * 2;\n}\n",
            ),
            (
                "anonymous default export arrow",
                "export default (x: number) => {\n  return x * 2;\n};\n",
            ),
            (
                "object-literal arrow-valued property",
                "export const handlers = {\n  onClick: () => {\n    return 1;\n  },\n};\n",
            ),
        ] {
            let dir = TempDir::new().unwrap();
            write(dir.path(), "src/anon.ts", content);
            let diff = new_file_diff("src/anon.ts", content);
            let source = FileSource::worktree(dir.path());
            let set = build_bundles(&source, &diff).unwrap();
            let covered = covered_lines(&set, "src/anon.ts");
            let total = content.lines().count() as u32;
            let missing: Vec<u32> = (1..=total).filter(|ln| !covered.contains(ln)).collect();
            assert!(
                missing.is_empty(),
                "{label}: lines missing from every bundle: {missing:?}, bundles: {:?}",
                set.bundles
            );
        }
    }

    #[test]
    fn class_member_shapes_are_recognized_by_the_scanner() {
        let dir = TempDir::new().unwrap();
        let content = "export class Widget {\n  private count: number;\n\n  constructor(start: number) {\n    this.count = start;\n  }\n\n  get value(): number {\n    return this.count;\n  }\n\n  static create(): Widget {\n    return new Widget(0);\n  }\n}\n";
        write(dir.path(), "src/widget.ts", content);
        let diff = new_file_diff("src/widget.ts", content);
        let source = FileSource::worktree(dir.path());
        let set = build_bundles(&source, &diff).unwrap();

        let covered = covered_lines(&set, "src/widget.ts");
        let total = content.lines().count() as u32;
        let missing: Vec<u32> = (1..=total).filter(|ln| !covered.contains(ln)).collect();
        assert!(missing.is_empty(), "lines missing from every bundle: {missing:?}, bundles: {:?}", set.bundles);

        let found_names: std::collections::HashSet<String> =
            set.bundles.iter().map(|b| b.id.split('@').next().unwrap().to_string()).collect();
        // Why: #1756.
        for want in ["value", "create", "constructor"] {
            assert!(
                found_names.contains(want),
                "expected {want} to be scanned as its own function, found: {found_names:?}"
            );
        }
    }

    #[test]
    fn github_api_source_still_bundles_every_changed_file_beyond_the_repo_index_cap() {
        let mut diff = String::new();
        for i in 0..35 {
            diff.push_str(&format!(
                "+++ b/src/f{i}.ts\n@@ -0,0 +1,3 @@\n+export function fn{i}(x) {{\n+  return x + {i};\n+}}\n"
            ));
        }
        let source = FileSource::github_api("owner/repo", "deadbeef");
        if let FileSource::GithubApi { cache, .. } = &source {
            let mut c = cache.borrow_mut();
            for i in 0..35 {
                c.insert(
                    format!("src/f{i}.ts"),
                    Some(format!("export function fn{i}(x) {{\n  return x + {i};\n}}\n")),
                );
            }
        } else {
            panic!("expected a GithubApi source");
        }
        let set = build_bundles(&source, &diff).unwrap();
        let bundled_files: HashSet<String> =
            set.bundles.iter().flat_map(|b| b.code.iter().map(|r| r.path.clone())).collect();
        for i in 0..35 {
            let f = format!("src/f{i}.ts");
            assert!(
                bundled_files.contains(&f),
                "{f} must reach a seat despite the 30-file repo-index cap; bundled: {bundled_files:?}"
            );
        }
        assert!(
            set.bundles.iter().all(|b| b.manifest.iter().any(|m| m.contains("file budget exceeded"))),
            "every bundle must self-report the incomplete repo index: {:?}",
            set.bundles.iter().map(|b| &b.manifest).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_file_that_is_not_bundled_says_why() {
        for (rel, reason) in [
            ("src/a.test.ts", SkipReason::TestFileExcluded),
            ("src/a.spec.tsx", SkipReason::TestFileExcluded),
            ("package.json", SkipReason::NonCodeExtension),
            ("src/lib.rs", SkipReason::SourceLanguageUnsupported),
            ("Makefile", SkipReason::SourceLanguageUnsupported),
        ] {
            assert_eq!(non_ts_skip_reason(rel), reason, "{rel}");
        }
    }

    fn fn_def(start0: usize, end0: usize, name: &str) -> scan::FnDef {
        scan::FnDef { start0, end0, header: format!("function {name}() {{"), name: name.to_string() }
    }

    fn hunk(new_start: u32, new_lines: &[u32], added: &[u32], old_block: &[&str]) -> diff::Hunk {
        diff::Hunk {
            new_start,
            new_lines: new_lines.iter().copied().collect(),
            added_line_numbers: added.iter().copied().collect(),
            old_block: old_block.iter().map(|l| l.to_string()).collect(),
            new_block: new_lines.iter().map(|_| String::new()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn changed_lines_name_each_function_once_and_only_added_lines_outside_one() {
        // Lines 1-3 are function `a`, 5-7 function `b`; 4 and 8-9 are top level.
        let fns = [fn_def(0, 2, "a"), fn_def(4, 6, "b")];
        let hunks = [hunk(5, &[5, 6, 7, 8, 9], &[6, 9], &[]), hunk(1, &[1, 2, 4], &[2], &[])];
        let changed = changed_code(&fns, &hunks);
        let names: Vec<&str> = changed.fns.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a", "b"], "in line order, whatever order the hunks came in");
        assert_eq!(changed.unenclosed_lines, [9], "4 and 8 are unchanged context");
    }

    fn fn_record(start0: usize, end0: usize) -> facts::FnRecord {
        facts::FnRecord {
            path: "src/b.ts".to_string(),
            start0,
            end0,
            header: String::new(),
            params: Vec::new(),
            body_text: String::new(),
        }
    }

    #[test]
    fn a_callee_over_the_body_cap_is_shown_by_its_signature_line() {
        let cap = facts::MAX_CALLEE_BODY_LINES;
        let at_cap = callee_ref(&fn_record(9, 9 + cap - 1));
        assert_eq!((at_cap.path.as_str(), at_cap.start, at_cap.end), ("src/b.ts", 10, 9 + cap as u32));
        let over = callee_ref(&fn_record(9, 9 + cap));
        assert_eq!((over.start, over.end), (10, 10));
    }

    #[test]
    fn the_old_block_is_the_first_hunk_that_touches_the_function() {
        // The function is lines 10-20.
        let f = fn_def(9, 19, "f");
        let above = hunk(1, &[1, 2], &[], &["above"]);
        let first = hunk(20, &[20], &[], &["first"]);
        let second = hunk(12, &[12], &[], &["second"]);
        let below = hunk(21, &[21], &[], &["below"]);
        assert_eq!(old_block_for(&[above.clone(), first, second], &f), ["first".to_string()]);
        assert!(old_block_for(&[above, below], &f).is_empty());
    }

    #[test]
    fn a_function_gets_one_bundle_per_family_with_facts_else_one_plain_bundle() {
        let base = || Bundle {
            id: "f@src/a.ts".to_string(),
            code: vec![BundleRef { path: "src/a.ts".to_string(), start: 1, end: 3 }],
            facts: Vec::new(),
            fact_family: "hunk".to_string(),
            manifest: vec!["m".to_string()],
            truncated: true,
        };
        let some = || vec!["fact".to_string()];
        let got = family_bundles(base(), [("param-flow", some()), ("differential", vec![]), ("siblings", some())]);
        let families: Vec<&str> = got.iter().map(|b| b.fact_family.as_str()).collect();
        assert_eq!(families, ["param-flow", "siblings"]);
        assert!(got.iter().all(|b| b.id == "f@src/a.ts" && b.facts == some() && b.manifest == ["m"] && b.truncated));

        let plain = family_bundles(base(), [("param-flow", vec![]), ("differential", vec![]), ("siblings", vec![])]);
        assert_eq!(plain.len(), 1);
        assert_eq!((plain[0].fact_family.as_str(), plain[0].facts.len()), ("hunk", 0));
    }

    #[test]
    fn a_function_two_sections_of_one_diff_touch_is_bundled_once() {
        let dir = TempDir::new().unwrap();
        write(dir.path(), "src/a.ts", "function f(x) {\n  one(x);\n  two(x);\n}\n");
        let source = FileSource::Worktree(dir.path().to_path_buf());
        let section = |line: u32, text: &str| {
            format!("diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -{line},0 +{line},1 @@\n+{text}\n")
        };
        let ids = |diff: &str| -> Vec<(String, String)> {
            let set = build_bundles(&source, diff).unwrap();
            set.bundles.into_iter().map(|b| (b.id, b.fact_family)).collect()
        };
        let once = ids(&section(2, "  one(x);"));
        assert!(!once.is_empty());
        assert_eq!(ids(&format!("{}{}", section(2, "  one(x);"), section(3, "  two(x);"))), once);
    }
}

