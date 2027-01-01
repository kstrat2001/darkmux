//! What a result changed against the pristine fixture, for `scope` and `style`. Run artifacts and dependency
//! folders are skipped only at the top level, as the suite's copy skips them. Why: #3354.

use crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS;
use crate::workloads::grade_spec::{ScopeGrade, StyleGrade};
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
enum Entry {
    File(Vec<u8>),
    Symlink(String),
}

/// `None` is a symlink side.
pub(crate) type Modified = (String, Option<Vec<u8>>, Option<Vec<u8>>);

#[derive(Debug, Default)]
pub(crate) struct Changes {
    pub added: Vec<String>,
    /// A symlink is not followed, so it has none.
    pub added_files: BTreeMap<String, Vec<u8>>,
    pub deleted: Vec<String>,
    pub modified: Vec<Modified>,
}

/// `.` is the walked tree itself.
#[derive(Debug)]
pub(crate) struct Unreadable {
    rel: String,
    err: std::io::Error,
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reading {}: {}", self.rel, self.err)
    }
}

impl std::error::Error for Unreadable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.err)
    }
}

/// An unreadable fixture is the eval's fault; an unreadable result is judged by [`super::on_result`].
/// Why: #3774.
pub(crate) fn compare(fixture: &Path, result: &Path) -> Result<Changes> {
    let mut before = walk(fixture).map_err(|u| anyhow::Error::from(u).context("the fixture cannot be read"))?;
    drop_eval_dir(fixture, &mut before);
    let mut after = walk(result).map_err(|u| super::on_result(u.into(), "the result cannot be read"))?;
    take_manifest_as_shown(fixture, &mut before, &after);
    let mut changes = Changes::default();
    for (path, old) in before {
        match after.remove(&path) {
            None => changes.deleted.push(path),
            Some(new) if new == old => {}
            Some(new) => changes.modified.push((path, bytes(old), bytes(new))),
        }
    }
    for (path, entry) in after {
        if let Entry::File(bytes) = entry {
            changes.added_files.insert(path.clone(), bytes);
        }
        changes.added.push(path);
    }
    Ok(changes)
}

const MANIFEST: &str = ".fixture.json";

/// A run's copy of the manifest names nothing of the eval's folder, which is no change of the model's. Why: #3312.
fn take_manifest_as_shown(fixture: &Path, before: &mut BTreeMap<String, Entry>, after: &BTreeMap<String, Entry>) {
    let Some(Entry::File(raw)) = before.get(MANIFEST) else { return };
    let eval_dir = crate::lab::fixture::eval_dir_of(fixture);
    let shown = eval_dir.and_then(|dir| crate::lab::fixture::without_eval(raw, &dir)).map(Entry::File);
    if let Some(shown) = shown.filter(|shown| after.get(MANIFEST) == Some(shown)) {
        before.insert(MANIFEST.to_string(), shown);
    }
}

/// Over the files [`compare`] reads of a fixture, `node_modules` included, which `baseline_hash` leaves out.
/// Why: #3775.
pub(crate) fn fingerprint(fixture: &Path) -> Result<String> {
    let mut files = walk(fixture)?;
    drop_eval_dir(fixture, &mut files);
    let mut hasher = blake3::Hasher::new();
    for (path, entry) in &files {
        let (kind, content) = match entry {
            Entry::File(bytes) => (b"f", bytes.as_slice()),
            Entry::Symlink(target) => (b"l", target.as_bytes()),
        };
        for part in [path.as_bytes(), kind, content] {
            hasher.update(&(part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// It never reaches the sandbox, so its absence is not a deletion. Why: #3361.
fn drop_eval_dir(fixture: &Path, before: &mut BTreeMap<String, Entry>) {
    if let Some(dir) = crate::lab::fixture::eval_dir_of(fixture) {
        let inside = format!("{dir}/");
        before.retain(|path, _| !path.starts_with(&inside));
    }
}

fn bytes(e: Entry) -> Option<Vec<u8>> {
    match e {
        Entry::File(b) => Some(b),
        Entry::Symlink(_) => None,
    }
}

fn walk(root: &Path) -> std::result::Result<BTreeMap<String, Entry>, Unreadable> {
    let mut out = BTreeMap::new();
    walk_into(root, "", &mut out)?;
    Ok(out)
}

fn walk_into(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Entry>) -> std::result::Result<(), Unreadable> {
    let unreadable = |rel: &str| {
        let rel = if rel.is_empty() { ".".to_string() } else { rel.to_string() };
        move |err| Unreadable { rel, err }
    };
    for (name, path, kind) in entries(dir).map_err(unreadable(prefix))? {
        if is_artifact(prefix, &name) {
            continue;
        }
        let rel = join_rel(prefix, &name);
        if kind.is_dir() {
            walk_into(&path, &rel, out)?;
        } else if let Some(e) = read_entry(&path, kind).map_err(unreadable(&rel))?.filter(|e| !is_finders(&name, e)) {
            out.insert(rel, e);
        }
    }
    Ok(())
}

/// Browsing a folder changes these on either side, so they say nothing about the model. Why: #3775.
fn is_finders(name: &str, entry: &Entry) -> bool {
    matches!(entry, Entry::File(raw) if crate::lab::sandbox_hash::is_finder_file(name, raw))
}

/// A link's own type, never its target's.
fn entries(dir: &Path) -> std::io::Result<Vec<(String, std::path::PathBuf, fs::FileType)>> {
    fs::read_dir(dir)?
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            Ok((name, entry.path(), entry.file_type()?))
        })
        .collect()
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

/// Scope ignores these and every suite copy has them removed: what scope does not see, the suite does not run.
/// Why: #3953.
pub(crate) fn is_artifact(prefix: &str, name: &str) -> bool {
    RUN_ARTIFACT_DIRS.contains(&name) && !prefix.split('/').any(|p| p == "node_modules")
}

/// Symlinks are removed as links, never followed.
pub(crate) fn prune_artifacts(dir: &Path, prefix: &str) -> Result<()> {
    for (name, path, kind) in entries(dir).with_context(|| format!("reading {}", dir.display()))? {
        if is_artifact(prefix, &name) {
            remove(&path, kind)?;
        } else if kind.is_dir() {
            prune_artifacts(&path, &join_rel(prefix, &name))?;
        }
    }
    Ok(())
}

fn remove(path: &Path, kind: fs::FileType) -> Result<()> {
    if kind.is_dir() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

fn read_entry(path: &Path, kind: fs::FileType) -> std::io::Result<Option<Entry>> {
    if kind.is_symlink() {
        return Ok(Some(Entry::Symlink(
            fs::read_link(path)?.to_string_lossy().into_owned(),
        )));
    }
    if kind.is_file() {
        return Ok(Some(Entry::File(fs::read(path)?)));
    }
    Ok(None)
}

/// `append_only` lines must survive in order; lines may be added between them. Why: #3354.
pub(crate) fn scope_violations(changes: &Changes, spec: &ScopeGrade) -> Vec<String> {
    let mut problems: Vec<String> = changes
        .deleted
        .iter()
        .map(|p| format!("deleted {p}"))
        .collect();
    problems.extend(
        changes
            .added
            .iter()
            .filter(|p| !spec.may_add.iter().any(|g| glob_match(g, p)))
            .map(|p| format!("added {p}, outside the files it may add")),
    );
    for (path, old, new) in &changes.modified {
        if !spec.append_only.iter().any(|g| glob_match(g, path)) {
            problems.push(format!("changed {path}"));
            continue;
        }
        // Not UTF-8: no line comparison holds, so it fails.
        let kept = match (old, new) {
            (Some(old), Some(new)) => match (std::str::from_utf8(old), std::str::from_utf8(new)) {
                (Ok(old), Ok(new)) => lines_kept(old, new, &spec.comment_prefixes),
                _ => false,
            },
            _ => false,
        };
        if !kept {
            problems.push(format!(
                "changed existing lines in {path} (it may only gain lines)"
            ));
        }
    }
    problems
}

/// Blank lines may go; comment lines only when a prefix is named. Why: #3354.
pub(crate) fn lines_kept(old: &str, new: &str, comment_prefixes: &[String]) -> bool {
    let may_go = |line: &str| {
        let t = line.trim_start();
        !comment_prefixes.is_empty()
            && (t.is_empty() || comment_prefixes.iter().any(|p| t.starts_with(p.as_str())))
    };
    let mut new_lines = new.lines();
    old.lines()
        .filter(|l| !may_go(l))
        .all(|line| new_lines.any(|n| n == line))
}

pub(crate) fn style_violations(changes: &Changes, spec: &StyleGrade) -> Result<Vec<String>> {
    let mut problems = vec![];
    for path in changes.added.iter().filter(|p| glob_match(&spec.files, p)) {
        let text = changes
            .added_files
            .get(path)
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let missing: Vec<&str> = spec
            .must_contain
            .iter()
            .filter(|s| !text.contains(s.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            problems.push(format!(
                "{path} lacks {}",
                missing
                    .iter()
                    .map(|m| format!("`{m}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    Ok(problems)
}

/// `**` matches whole segments; `*` and `?` stay within one.
pub(crate) fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').collect();
    let segs: Vec<&str> = path.split('/').collect();
    segments_match(&pat, &segs)
}

fn segments_match(pat: &[&str], segs: &[&str]) -> bool {
    match pat.first() {
        None => segs.is_empty(),
        Some(&"**") => (0..=segs.len()).any(|i| segments_match(&pat[1..], &segs[i..])),
        Some(p) => {
            !segs.is_empty()
                && segment_match(p.as_bytes(), segs[0].as_bytes())
                && segments_match(&pat[1..], &segs[1..])
        }
    }
}

fn segment_match(p: &[u8], s: &[u8]) -> bool {
    match (p.first(), s.first()) {
        (None, None) => true,
        (Some(b'*'), _) => {
            segment_match(&p[1..], s) || (!s.is_empty() && segment_match(p, &s[1..]))
        }
        (Some(b'?'), Some(_)) => segment_match(&p[1..], &s[1..]),
        (Some(a), Some(b)) if a == b => segment_match(&p[1..], &s[1..]),
        _ => false,
    }
}
