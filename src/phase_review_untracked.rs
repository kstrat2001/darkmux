//! The files a change adds without telling git: the coder never commits, and `git diff <base>` lists no untracked file.
//! Read-only, bounded, never complete by accident; a changed `.gitignore` cannot hide the change. Why: #3740, #3757.

use crate::phase_review::git::{Entries, ReviewGit};
use darkmux_crew::contained_file::ContainedFileError;
use std::path::{Path, PathBuf};

pub(crate) const MAX_LISTED: usize = 10_000;

pub(crate) const NOTE_RESERVE: usize = 16_384;

const NOTE_PATH_CHARS: usize = 120;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UntrackedListing {
    pub files: Vec<Vec<u8>>,
    pub unlisted: Vec<(Vec<u8>, &'static str)>,
    /// Any entry here or in `unlisted` makes the review not measured. Why: #3757.
    pub incomplete: Vec<&'static str>,
    /// For the hold's remedy only. Why: #3740.
    pub tool_ignore_lines: Vec<String>,
}

impl UntrackedListing {
    fn push_file(&mut self, path: Vec<u8>) {
        if self.files.len() < MAX_LISTED {
            self.files.push(path);
        } else if !self.incomplete.contains(&TOO_MANY_FILES) {
            self.incomplete.push(TOO_MANY_FILES);
        }
    }

    pub(crate) fn not_measured(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.incomplete.iter().map(|w| w.to_string()).collect();
        lines.extend(self.unlisted.iter().map(|(p, why)| format!("{} ({why})", shown(p))));
        if lines.len() > 20 {
            let more = lines.len() - 19;
            lines.truncate(19);
            lines.push(format!("and {more} more"));
        }
        lines
    }

    pub(crate) fn is_complete(&self) -> bool {
        self.unlisted.is_empty() && self.incomplete.is_empty()
    }
}

const TOO_MANY_FILES: &str = "more new files than darkmux lists: the rest are not shown or counted";

const OTHERS: [&str; 5] = ["ls-files", "-z", "--others", "--exclude-standard", "--"];
const IGNORED: [&str; 7] = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory", "--"];

const ANY_IGNORE_FILE: &str = ":(glob,icase)**/.gitignore";

/// About 500,000 index entries, so a large repository is read whole. Why: #3757.
const STAGE_CAP: usize = 32 * 1024 * 1024;

/// An error when git could not list in time: an unlisted tree is not an empty one.
/// Ignored entries are read only under a changed ignore file's directory. Why: #3740, #3757.
pub(crate) fn list(git: &ReviewGit, tracked: Option<&[Vec<u8>]>) -> anyhow::Result<UntrackedListing> {
    let mut listing = read_listing(git.entries(&OTHERS, MAX_LISTED)?);
    note_if(&mut listing, tracked.is_none(), "the tracked files changed could not be listed: an edited ignore file may hide new files");
    add_hidden_and_submodules(git, tracked.unwrap_or_default(), &mut listing)?;
    Ok(listing)
}

fn add_hidden_and_submodules(git: &ReviewGit, tracked: &[Vec<u8>], listing: &mut UntrackedListing) -> anyhow::Result<()> {
    let hidden = ignored_ignore_files(git, listing)?;
    listing.tool_ignore_lines = tool_ignore_lines(hidden.iter().chain(&listing.files));
    let dirs = gitignore_dirs(tracked.iter().chain(&listing.files).chain(&hidden));
    add_ignored_under(git, &dirs, listing)?;
    add_submodules(git, listing)
}

fn note_if(listing: &mut UntrackedListing, short: bool, why: &'static str) {
    if short {
        listing.incomplete.push(why);
    }
}

/// One inside an ignored directory is left out: it can only ignore what was ignored already.
fn ignored_ignore_files(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut args = IGNORED.to_vec();
    args.push(ANY_IGNORE_FILE);
    let found = git.entries(&args, MAX_LISTED)?;
    note_if(listing, found.truncated, "more ignored ignore files than darkmux lists: one past them may hide new files");
    Ok(found.kept.into_iter().filter(|e| is_ignore_file_entry(e)).collect())
}

fn is_ignore_file_entry(entry: &[u8]) -> bool {
    !entry.ends_with(b"/") && is_ignore_file(entry)
}

/// Words the hold's remedy only, never decides anything. Why: #3740, #3757.
const TOOL_DIR_NAMES: [&str; 6] = [".pytest_cache", ".mypy_cache", ".ruff_cache", ".venv", "venv", ".tox"];

fn tool_ignore_lines<'a>(new_ignore_files: impl Iterator<Item = &'a Vec<u8>>) -> Vec<String> {
    let mut lines: Vec<String> = gitignore_dirs(new_ignore_files).iter().filter_map(|d| tool_ignore_line(d)).collect();
    lines.sort();
    lines.dedup();
    lines
}

fn tool_ignore_line(dir: &[u8]) -> Option<String> {
    let name = dir_name(dir)?;
    TOOL_DIR_NAMES.contains(&name).then(|| format!("{name}/"))
}

fn dir_name(dir: &[u8]) -> Option<&str> {
    let name = dir.strip_suffix(b"/")?.rsplit(|b| *b == b'/').next()?;
    std::str::from_utf8(name).ok()
}

/// A directory git also listed the contents of is covered by them.
fn add_ignored_under(git: &ReviewGit, dirs: &[Vec<u8>], listing: &mut UntrackedListing) -> anyhow::Result<()> {
    if dirs.is_empty() {
        return Ok(());
    }
    let specs = literal_specs(dirs);
    let ignored = git.entries(&IGNORED.iter().copied().chain(specs.iter().map(String::as_str)).collect::<Vec<_>>(), MAX_LISTED)?;
    note_if(listing, ignored.truncated, "more ignored entries under a changed ignore file than darkmux lists: the rest may hide new files");
    add_under(listing, dirs, ignored.kept);
    Ok(())
}

fn literal_specs(dirs: &[Vec<u8>]) -> Vec<String> {
    if !restrictable(dirs) {
        return Vec::new();
    }
    dirs.iter().map(|d| format!(":(literal,icase){}", String::from_utf8_lossy(d))).collect()
}

fn restrictable(dirs: &[Vec<u8>]) -> bool {
    dirs.iter().all(|d| !d.is_empty() && d.is_ascii())
}

fn add_under(listing: &mut UntrackedListing, dirs: &[Vec<u8>], kept: Vec<Vec<u8>>) {
    let under: Vec<Vec<u8>> = kept.into_iter().filter(|e| under_any(e, dirs)).collect();
    for entry in under.iter().filter(|e| !is_covered_dir(e, &under)) {
        add_hidden(listing, entry.clone());
    }
}

fn under_any(entry: &[u8], dirs: &[Vec<u8>]) -> bool {
    dirs.iter().any(|d| may_be_under(entry, d))
}

fn is_covered_dir(entry: &[u8], entries: &[Vec<u8>]) -> bool {
    entry.ends_with(b"/") && covered(entry, entries)
}

fn covered(dir: &[u8], entries: &[Vec<u8>]) -> bool {
    entries.iter().any(|e| e.len() > dir.len() && e.starts_with(dir))
}

/// Compared without case; a non-ASCII name counts as under `dir`, failing closed. Why: #3740, #3757.
fn may_be_under(entry: &[u8], dir: &[u8]) -> bool {
    !both_ascii(entry, dir) || starts_with_ignoring_ascii_case(entry, dir)
}

fn both_ascii(a: &[u8], b: &[u8]) -> bool {
    a.is_ascii() && b.is_ascii()
}

fn starts_with_ignoring_ascii_case(entry: &[u8], prefix: &[u8]) -> bool {
    entry.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// git never looks inside a submodule's directory here: one that holds anything is named, not measured. Why: #3740, #3757.
fn add_submodules(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<()> {
    if !git.has_gitlinks()? {
        return Ok(());
    }
    add_gitlinks(git, listing)
}

fn add_gitlinks(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<()> {
    let index = git.entries_capped(&["ls-files", "-z", "--stage"], usize::MAX, STAGE_CAP)?;
    note_if(listing, index.truncated, "the index is too large to name every submodule: one may hold new files");
    let root = git.dir();
    let held = index.kept.iter().filter_map(|e| gitlink_path(e)).filter(|p| holds_anything(root, &rel_path(p)));
    listing.unlisted.extend(held.map(|p| (p.to_vec(), "a submodule: files inside it are not reviewed")));
    Ok(())
}

fn gitlink_path(entry: &[u8]) -> Option<&[u8]> {
    let tab = entry.iter().position(|b| *b == b'\t')?;
    entry.starts_with(b"160000 ").then(|| &entry[tab + 1..])
}

/// A link anywhere on the way is never followed, and reads as holding work. Why: #3740.
fn holds_anything(root: &Path, rel: &Path) -> bool {
    match real_dirs_to(root, rel) {
        Ok(dir) => dir_has_entries(&dir),
        Err(holds) => holds,
    }
}

fn real_dirs_to(root: &Path, rel: &Path) -> std::result::Result<PathBuf, bool> {
    let mut path = root.to_path_buf();
    for part in rel.components() {
        path.push(part);
        real_dir(&path)?;
    }
    Ok(path)
}

fn real_dir(path: &Path) -> std::result::Result<(), bool> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.kind() != std::io::ErrorKind::NotFound)?;
    meta.is_dir().then_some(()).ok_or(true)
}

fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_some())
}

fn add_hidden(listing: &mut UntrackedListing, entry: Vec<u8>) {
    if entry.ends_with(b"/") {
        listing.unlisted.push((entry, "a directory ignored under a new or changed .gitignore: not listed"));
    } else {
        listing.push_file(entry);
    }
}

/// In ANY case, on every platform: a case-insensitive disk reads `.GitIgnore` as `.gitignore`. Why: #3740.
fn is_ignore_file(path: &[u8]) -> bool {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or_default();
    name.eq_ignore_ascii_case(b".gitignore")
}

fn gitignore_dirs<'a>(paths: impl Iterator<Item = &'a Vec<u8>>) -> Vec<Vec<u8>> {
    let mut dirs: Vec<Vec<u8>> = paths.filter(|p| is_ignore_file(p)).map(|p| p[..p.len() - b".gitignore".len()].to_vec()).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

pub(crate) fn read_listing(entries: Entries) -> UntrackedListing {
    let mut listing = UntrackedListing::default();
    note_if(&mut listing, entries.truncated, TOO_MANY_FILES);
    for entry in entries.kept {
        add_listed(&mut listing, entry);
    }
    listing
}

fn add_listed(listing: &mut UntrackedListing, entry: Vec<u8>) {
    if entry.ends_with(b"/") {
        listing.unlisted.push((entry, "a nested repository: its files are not listed"));
    } else {
        listing.push_file(entry);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rendered {
    pub note: String,
    pub diffs: String,
}

pub(crate) fn render(work_tree: &Path, listing: &UntrackedListing, budget: usize) -> Rendered {
    let mut diffs = String::new();
    let mut left_out: Vec<(&[u8], String)> = Vec::new();
    for path in &listing.files {
        render_one(work_tree, path, budget, &mut diffs, &mut left_out);
    }
    left_out.extend(listing.unlisted.iter().map(|(p, why)| (p.as_slice(), why.to_string())));
    Rendered { note: skipped_note(&left_out, &listing.incomplete), diffs }
}

fn render_one<'a>(root: &Path, path: &'a [u8], budget: usize, diffs: &mut String, left_out: &mut Vec<(&'a [u8], String)>) {
    match new_file_diff(root, path, budget.saturating_sub(diffs.len())) {
        Ok(diff) => diffs.push_str(&diff),
        Err(why) => left_out.push((path, why)),
    }
}

fn rel_path(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}

fn shown(bytes: &[u8]) -> String {
    darkmux_types::user_files::escape_text(&String::from_utf8_lossy(bytes))
}

fn new_file_diff(root: &Path, path: &[u8], remaining: usize) -> Result<String, String> {
    let rel = rel_path(path);
    let name = shown(path);
    let header = format!("diff --git a/{name} b/{name}\nnew file (untracked)\n");
    within_budget(header + &file_body(root, &rel, &name, remaining)?, remaining)
}

fn within_budget(diff: String, remaining: usize) -> Result<String, String> {
    if diff.len() > remaining {
        return Err("over the review's budget".to_string());
    }
    Ok(diff)
}

/// The link is read by the contained walk too: no directory above it is followed. Why: #3740.
fn file_body(root: &Path, rel: &Path, name: &str, remaining: usize) -> Result<String, String> {
    match darkmux_crew::contained_file::read_link_contained(root, rel) {
        Ok(target) => Ok(link_lines(name, &target)),
        Err(e) => content_body(root, rel, name, remaining, &e),
    }
}

fn content_body(root: &Path, rel: &Path, name: &str, remaining: usize, e: &ContainedFileError) -> Result<String, String> {
    if !is_not_a_symlink(e) {
        return Err(refusal(e));
    }
    read_new_file(root, rel, remaining).map(|bytes| content_lines(name, &bytes))
}

fn is_not_a_symlink(e: &ContainedFileError) -> bool {
    matches!(e, ContainedFileError::Refused(why) if why.ends_with("` is not a symlink"))
}

fn link_lines(name: &str, target: &Path) -> String {
    let target = darkmux_types::user_files::escape_text(&target.to_string_lossy());
    format!("--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n")
}

/// No link followed, a FIFO or socket refused at once; the reason names no path. Why: #3757.
pub(crate) fn read_new_file(root: &Path, rel: &Path, cap: usize) -> Result<Vec<u8>, String> {
    darkmux_crew::contained_file::read_contained(root, rel, cap as u64).map_err(|e| refusal(&e))
}

fn refusal(e: &ContainedFileError) -> String {
    let reason = if let ContainedFileError::Refused(why) = e { refused_reason(why) } else { unread_reason(e) };
    reason.to_string()
}

fn unread_reason(e: &ContainedFileError) -> &'static str {
    if matches!(e, ContainedFileError::NotFound) { "gone" } else { "unreadable" }
}

/// First match wins; anything else escapes the work tree.
const REFUSAL_REASONS: [(&str, &str); 3] = [
    ("not a regular file", "not a regular file"),
    ("exceeds", "over the review's budget"),
    ("symlink", "a symlink: not followed"),
];

fn refused_reason(why: &str) -> &'static str {
    REFUSAL_REASONS.iter().find(|(words, _)| why.contains(words)).map_or("refused: it escapes the work tree", |(_, reason)| reason)
}

fn content_lines(shown: &str, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.contains(&0) {
        return format!("Binary files /dev/null and b/{shown} differ\n");
    }
    text_lines(shown, &String::from_utf8_lossy(bytes))
}

fn text_lines(shown: &str, text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = format!("--- /dev/null\n+++ b/{shown}\n@@ -0,0 +1{} @@\n", hunk_len(lines.len()));
    out.extend(lines.iter().map(|line| format!("+{line}\n")));
    out.push_str(no_newline_marker(text));
    out
}

fn no_newline_marker(text: &str) -> &'static str {
    if text.ends_with('\n') { "" } else { "\\ No newline at end of file\n" }
}

fn hunk_len(n: usize) -> String {
    if n == 1 { String::new() } else { format!(",{n}") }
}

/// Held to [`NOTE_RESERVE`] bytes: names past the room are counted in its last line. Why: #3757.
fn skipped_note(left_out: &[(&[u8], String)], incomplete: &[&str]) -> String {
    if left_out.is_empty() && incomplete.is_empty() {
        return String::new();
    }
    let mut note = String::from("# darkmux: new (untracked) files this review does NOT show:\n");
    note.extend(incomplete.iter().map(|why| format!("#   {why}\n")));
    let unnamed = name_within_reserve(&mut note, left_out);
    note.push_str(&more_line(unnamed));
    note
}

const TAIL_ROOM: usize = 64;

fn name_within_reserve(note: &mut String, left_out: &[(&[u8], String)]) -> usize {
    let mut unnamed = 0;
    for (path, why) in left_out {
        let line = note_line(path, why);
        if fits_reserve(note, &line) {
            note.push_str(&line);
        } else {
            unnamed += 1;
        }
    }
    unnamed
}

fn note_line(path: &[u8], why: &str) -> String {
    let name: String = shown(path).chars().take(NOTE_PATH_CHARS).collect();
    format!("#   {name} ({why})\n")
}

fn fits_reserve(note: &str, line: &str) -> bool {
    note.len() + line.len() + TAIL_ROOM <= NOTE_RESERVE
}

fn more_line(unnamed: usize) -> String {
    if unnamed > 0 { format!("#   and {unnamed} more\n") } else { String::new() }
}

#[cfg(test)]
#[path = "phase_review_untracked_tests.rs"]
pub(crate) mod tests;
