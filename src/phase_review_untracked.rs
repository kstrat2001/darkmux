//! (#3740) The files a change adds without telling git.
//!
//! The coder never commits and nothing stages its work, so every file it
//! creates is untracked, and `git diff <base>` never lists an untracked
//! file. Phase review used to read an all-new-files change as an empty diff
//! and pass it `clean` with 0 files and no reviewer. This lists them
//! (`git ls-files --others --exclude-standard`, the listing #3236's
//! `workspace_changes::git_tree` uses: ignored files stay out) and renders
//! each one as a new-file diff for the reviewer.
//!
//! **A changed `.gitignore` cannot hide the change.** The run writes the
//! work tree's `.gitignore` files, so a new one holding `*` hides itself and
//! every new file beside it. So the ignored entries are listed too
//! (`--ignored --directory`, which names an ignored directory without
//! walking it), and every one under a `.gitignore` the change adds, edits or
//! hides is reviewed like any new file. An ignored DIRECTORY there is named,
//! not walked, and makes the count not measured. The other exclude sources
//! (`info/exclude`, `core.excludesFile`) live in the git dir the main
//! repository holds and the operator's own config, never in the work tree.
//!
//! **Nothing is written to the repository.** No `add`, no `add -N`, no
//! index or object write: git only lists, every call bounded by the
//! review's deadline (`phase_review_git`). darkmux reads the files itself
//! through `darkmux_crew::contained_file` (no symlink followed at any
//! component, `O_NONBLOCK`, the open descriptor checked, a byte cap), so no
//! filter runs, a FIFO cannot hang the read and a link swapped in after the
//! listing is refused. A symlink that was one when listed shows its target.
//!
//! **Bounded.** Each listing keeps at most [`MAX_LISTED`] paths and counts
//! them all. Contents are read only while they fit the review's budget.
//! Every file left out is named with why in a note at the head of the diff,
//! the note itself held to [`NOTE_RESERVE`] bytes (past that it counts the
//! rest), so a cut prompt keeps the note whole. Names are kept as bytes, and
//! escaped only to be shown.
//!
//! Paths are relative to the work tree the coder phase reviews
//! (`HostGit::run_written`).

use crate::phase_review::git::{split_z, ReviewGit};
use std::io::Read;
use std::path::{Path, PathBuf};

/// The most paths kept from one listing; every entry is counted.
pub(crate) const MAX_LISTED: usize = 10_000;

/// The bytes the review's budget keeps back for the note, which never
/// grows past it.
pub(crate) const NOTE_RESERVE: usize = 16_384;

/// The most characters of an escaped path the note shows.
const NOTE_PATH_CHARS: usize = 120;

/// The new files of a change that `git diff` does not list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UntrackedListing {
    /// Files to review, in git's order, at most [`MAX_LISTED`].
    pub files: Vec<Vec<u8>>,
    /// Every file to review, kept or not.
    pub files_total: usize,
    /// Directories whose files are not listed (a nested repository, or an
    /// ignored directory a changed `.gitignore` may hide), each with why.
    /// Any entry makes the file count not measured.
    pub unlisted: Vec<(Vec<u8>, &'static str)>,
}

impl UntrackedListing {
    fn push_file(&mut self, path: Vec<u8>) {
        self.files_total += 1;
        if self.files.len() < MAX_LISTED {
            self.files.push(path);
        }
    }
}

/// The review's new files: the untracked, not-ignored ones, and the ignored
/// ones under a `.gitignore` the change touched. `tracked` is the paths
/// `git diff --name-only` lists. An error when git could not list them in
/// time: an unlisted tree is not an empty one.
pub(crate) fn list(git: &ReviewGit, tracked: &[Vec<u8>]) -> anyhow::Result<UntrackedListing> {
    let mut listing = git.stream(&["ls-files", "-z", "--others", "--exclude-standard"], read_listing)?;
    let ignored_args = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory"];
    let (ignored, ignored_total) = git.stream(&ignored_args, |out| split_z(out, MAX_LISTED))?;
    let dirs = gitignore_dirs(tracked.iter().chain(&listing.files).chain(&ignored));
    if dirs.is_empty() {
        return Ok(listing);
    }
    for entry in ignored.into_iter().filter(|e| dirs.iter().any(|d| e.starts_with(d))) {
        add_hidden(&mut listing, entry);
    }
    if ignored_total > MAX_LISTED {
        listing.unlisted.push((b".".to_vec(), "more ignored entries than darkmux lists: not all checked"));
    }
    Ok(listing)
}

/// An ignored entry a changed `.gitignore` may hide: a file is reviewed, a
/// directory named.
fn add_hidden(listing: &mut UntrackedListing, entry: Vec<u8>) {
    if entry.ends_with(b"/") {
        listing.unlisted.push((entry, "an ignored directory a changed .gitignore may hide: not listed"));
    } else {
        listing.push_file(entry);
    }
}

/// The directory (with its `/`, or empty for the top) of every path named
/// `.gitignore`.
fn gitignore_dirs<'a>(paths: impl Iterator<Item = &'a Vec<u8>>) -> Vec<Vec<u8>> {
    let mut dirs: Vec<Vec<u8>> = paths
        .filter(|p| p.as_slice() == b".gitignore" || p.ends_with(b"/.gitignore"))
        .map(|p| p[..p.len() - b".gitignore".len()].to_vec())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Fold a `-z` `--others` listing as it streams: files, and nested
/// repositories (git's `dir/` entries), each kind kept up to
/// [`MAX_LISTED`] and every file counted.
pub(crate) fn read_listing(out: impl Read) -> std::io::Result<UntrackedListing> {
    use std::io::BufRead;
    let mut listing = UntrackedListing::default();
    for entry in std::io::BufReader::new(out).split(0) {
        let entry = entry?;
        if entry.is_empty() {
            continue;
        }
        if !entry.ends_with(b"/") {
            listing.push_file(entry);
        } else if listing.unlisted.len() < MAX_LISTED {
            listing.unlisted.push((entry, "a nested repository: its files are not listed"));
        }
    }
    Ok(listing)
}

/// The untracked files as the reviewer reads them: a note naming what was
/// left out (empty when nothing was), and the new-file diffs that fit in
/// `budget` bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Rendered {
    pub note: String,
    pub diffs: String,
}

/// Render `listing`'s files from `work_tree`, their contents within
/// `budget` bytes in all.
pub(crate) fn render(work_tree: &Path, listing: &UntrackedListing, budget: usize) -> Rendered {
    let mut diffs = String::new();
    let mut left_out: Vec<(&[u8], String)> = Vec::new();
    for path in &listing.files {
        match new_file_diff(work_tree, path, budget.saturating_sub(diffs.len())) {
            Ok(diff) => diffs.push_str(&diff),
            Err(why) => left_out.push((path, why)),
        }
    }
    left_out.extend(listing.unlisted.iter().map(|(p, why)| (p.as_slice(), why.to_string())));
    Rendered { note: skipped_note(&left_out, listing.files_total - listing.files.len()), diffs }
}

/// A listed name as a path (its bytes as they are, on Unix).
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

/// A listed name as the reviewer and the note show it: escaped.
fn shown(bytes: &[u8]) -> String {
    darkmux_types::user_files::escape_text(&String::from_utf8_lossy(bytes))
}

/// One untracked file as a new-file diff, or why it is not shown.
fn new_file_diff(root: &Path, path: &[u8], remaining: usize) -> Result<String, String> {
    let rel = rel_path(path);
    let name = shown(path);
    let header = format!("diff --git a/{name} b/{name}\nnew file (untracked)\n");
    let is_link = std::fs::symlink_metadata(root.join(&rel)).is_ok_and(|m| m.file_type().is_symlink());
    let body = if is_link {
        link_lines(&name, &root.join(&rel))?
    } else {
        content_lines(&name, &read_new_file(root, &rel, remaining)?)
    };
    let diff = header + &body;
    if diff.len() > remaining {
        return Err("over the review's budget".to_string());
    }
    Ok(diff)
}

/// A symlink's diff lines: its target, never what it points at.
fn link_lines(name: &str, link: &Path) -> Result<String, String> {
    let target = std::fs::read_link(link).map_err(|_| "unreadable symlink".to_string())?;
    let target = darkmux_types::user_files::escape_text(&target.to_string_lossy());
    Ok(format!("--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n"))
}

/// The bytes of the new file `root/rel`, at most `cap`, through
/// `contained_file` (no link followed, a FIFO or socket refused at once);
/// why not otherwise, in words that name no path.
pub(crate) fn read_new_file(root: &Path, rel: &Path, cap: usize) -> Result<Vec<u8>, String> {
    darkmux_crew::contained_file::read_contained(root, rel, cap as u64).map_err(|e| refusal(&e))
}

/// Why a contained read gave no file, naming no path.
fn refusal(e: &darkmux_crew::contained_file::ContainedFileError) -> String {
    use darkmux_crew::contained_file::ContainedFileError;
    let why = match e {
        ContainedFileError::NotFound => "gone",
        ContainedFileError::Io(_) => "unreadable",
        ContainedFileError::Refused(why) if why.contains("not a regular file") => "not a regular file",
        ContainedFileError::Refused(why) if why.contains("exceeds") => "over the review's budget",
        ContainedFileError::Refused(why) if why.contains("symlink") => "a symlink: not followed",
        ContainedFileError::Refused(_) => "refused: it escapes the work tree",
    };
    why.to_string()
}

/// `bytes` as added lines; a NUL makes it binary, as git decides.
fn content_lines(shown: &str, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.contains(&0) {
        return format!("Binary files /dev/null and b/{shown} differ\n");
    }
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = format!("--- /dev/null\n+++ b/{shown}\n@@ -0,0 +1{} @@\n", hunk_len(lines.len()));
    for line in &lines {
        out.push('+');
        out.push_str(line);
        out.push('\n');
    }
    if !text.ends_with('\n') {
        out.push_str("\\ No newline at end of file\n");
    }
    out
}

/// git's hunk length: omitted for one line.
fn hunk_len(n: usize) -> String {
    if n == 1 { String::new() } else { format!(",{n}") }
}

/// The note at the head of the review's diff naming every new file it does
/// not show, at most [`NOTE_RESERVE`] bytes: names past the room, and the
/// `unlisted` files never kept, are counted in its last line. Empty when
/// nothing was left out.
fn skipped_note(left_out: &[(&[u8], String)], unlisted: usize) -> String {
    if left_out.is_empty() && unlisted == 0 {
        return String::new();
    }
    const TAIL_ROOM: usize = 64;
    let mut note = String::from("# darkmux: new (untracked) files this review does NOT show:\n");
    let mut unnamed = unlisted;
    for (path, why) in left_out {
        let name: String = shown(path).chars().take(NOTE_PATH_CHARS).collect();
        let line = format!("#   {name} ({why})\n");
        if note.len() + line.len() + TAIL_ROOM > NOTE_RESERVE {
            unnamed += 1;
            continue;
        }
        note.push_str(&line);
    }
    if unnamed > 0 {
        note.push_str(&format!("#   and {unnamed} more\n"));
    }
    note
}

#[cfg(test)]
#[path = "phase_review_untracked_tests.rs"]
pub(crate) mod tests;
