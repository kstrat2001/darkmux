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
//! **Nothing is written to the repository.** No `add`, no `add -N`, no
//! index or object write: git only lists, and darkmux reads the files
//! itself, so no filter or diff driver runs on them. A symlink is shown as
//! its target and never followed; a file that is not a regular file, or
//! whose directory resolves outside the work tree, is not read.
//!
//! **Bounded.** The listing is streamed: every entry is counted, at most
//! [`MAX_LISTED`] are kept. Contents are read only while they fit the
//! review's byte budget. Every file left out is named (up to
//! [`MAX_NAMED_SKIPPED`]) with why, in a note at the head of the diff, so a
//! cut prompt still says it. A repository nested in the work tree is listed
//! by git as one entry whose files are unknown, so the file count is then
//! not measured (`None`), never a guess.
//!
//! Paths are relative to `git.dir()`, the work tree the coder phase reviews
//! (`HostGit::run_written`).

use darkmux_types::host_git::HostGit;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::Stdio;

/// The most untracked paths kept from the listing; every entry is counted.
pub(crate) const MAX_LISTED: usize = 10_000;

/// The most left-out files the note names; the rest are counted.
pub(crate) const MAX_NAMED_SKIPPED: usize = 50;

/// The bytes a review's budget keeps back for the note: at most
/// [`MAX_NAMED_SKIPPED`] lines of a path cut to [`NOTE_PATH_CHARS`]
/// (escaping can lengthen it) and a reason.
pub(crate) const NOTE_RESERVE: usize = 16_384;

/// The most characters of a path the note shows.
const NOTE_PATH_CHARS: usize = 120;

/// Settings for the listing on top of `HostGit`'s hardening: nothing git
/// might otherwise do in the background writes to the repository.
const LISTING_CONFIG: [&str; 4] = ["gc.auto=0", "maintenance.auto=false", "core.splitIndex=false", "core.untrackedCache=false"];

/// The untracked, not-ignored entries of a work tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UntrackedListing {
    /// Untracked files, in git's order, at most [`MAX_LISTED`].
    pub files: Vec<String>,
    /// Every untracked file entry, kept or not.
    pub files_total: usize,
    /// Repositories nested in the work tree (git's `dir/` entries).
    pub nested: Vec<String>,
}

/// List the untracked, not-ignored entries under `git.dir()`. An error when
/// git could not list them: an unlisted tree is not an empty one.
pub(crate) fn list(git: &HostGit) -> anyhow::Result<UntrackedListing> {
    let git = git.clone().with_config(&LISTING_CONFIG);
    let mut child = git
        .command(&["ls-files", "-z", "--others", "--exclude-standard"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| anyhow::anyhow!("running git ls-files: {e}"))?;
    let listing = read_listing(BufReader::new(child.stdout.take().expect("piped above")));
    let status = child.wait().map_err(|e| anyhow::anyhow!("waiting on git ls-files: {e}"))?;
    match listing {
        Ok(listing) if status.success() => Ok(listing),
        Ok(_) => anyhow::bail!("git ls-files --others failed ({status})"),
        Err(e) => anyhow::bail!("reading git ls-files --others: {e}"),
    }
}

/// Fold a `-z` listing into an [`UntrackedListing`], keeping at most
/// [`MAX_LISTED`] files. Reads to the end, so git never blocks on a full pipe.
fn read_listing(reader: impl BufRead) -> std::io::Result<UntrackedListing> {
    let mut listing = UntrackedListing::default();
    for entry in reader.split(0) {
        let entry = String::from_utf8_lossy(&entry?).into_owned();
        if entry.is_empty() {
            continue;
        }
        if entry.ends_with('/') {
            if listing.nested.len() < MAX_NAMED_SKIPPED {
                listing.nested.push(entry);
            }
            continue;
        }
        listing.files_total += 1;
        if listing.files.len() < MAX_LISTED {
            listing.files.push(entry);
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
    let root = work_tree.canonicalize().ok();
    let mut diffs = String::new();
    let mut skipped: Vec<(String, String)> = Vec::new();
    for path in &listing.files {
        let remaining = budget.saturating_sub(diffs.len());
        match root.as_deref().ok_or_else(|| "work tree unreadable".to_string()).and_then(|r| new_file_diff(r, path, remaining)) {
            Ok(diff) => diffs.push_str(&diff),
            Err(why) => skipped.push((path.clone(), why)),
        }
    }
    let unlisted = listing.files_total - listing.files.len();
    Rendered { note: skipped_note(&skipped, unlisted, &listing.nested), diffs }
}

/// One untracked file as a new-file diff, or why it is not shown.
fn new_file_diff(root: &Path, path: &str, remaining: usize) -> Result<String, String> {
    let full = root.join(path);
    let meta = std::fs::symlink_metadata(&full).map_err(|_| "unreadable".to_string())?;
    let shown = darkmux_types::user_files::escape_text(path);
    let header = format!("diff --git a/{shown} b/{shown}\nnew file (untracked)\n");
    let body = if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&full).map_err(|_| "unreadable symlink".to_string())?;
        let target = darkmux_types::user_files::escape_text(&target.to_string_lossy());
        format!("--- /dev/null\n+++ b/{shown}\n@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n")
    } else if !meta.is_file() {
        return Err("not a regular file".to_string());
    } else {
        file_body(root, &full, &shown, meta.len(), remaining)?
    };
    let diff = header + &body;
    if diff.len() > remaining {
        return Err(format!("{} bytes, over the review's budget", meta.len()));
    }
    Ok(diff)
}

/// The `---`/`+++`/hunk lines for a regular file, read only when its
/// directory resolves inside `root` and its size fits `remaining`.
fn file_body(root: &Path, full: &Path, shown: &str, len: u64, remaining: usize) -> Result<String, String> {
    if len > remaining as u64 {
        return Err(format!("{len} bytes, over the review's budget"));
    }
    let inside = full.parent().and_then(|d| d.canonicalize().ok()).is_some_and(|d| d.starts_with(root));
    if !inside {
        return Err("resolves outside the work tree".to_string());
    }
    let file = std::fs::File::open(full).map_err(|_| "unreadable".to_string())?;
    if !file.metadata().is_ok_and(|m| m.is_file()) {
        return Err("not a regular file".to_string());
    }
    let mut bytes = Vec::new();
    file.take(remaining as u64 + 1).read_to_end(&mut bytes).map_err(|_| "unreadable".to_string())?;
    if bytes.len() > remaining {
        return Err(format!("over {remaining} bytes, over the review's budget"));
    }
    Ok(content_lines(shown, &bytes))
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
/// not show; empty when it shows them all.
fn skipped_note(skipped: &[(String, String)], unlisted: usize, nested: &[String]) -> String {
    if skipped.is_empty() && unlisted == 0 && nested.is_empty() {
        return String::new();
    }
    let escape = |p: &str| darkmux_types::user_files::escape_text(&p.chars().take(NOTE_PATH_CHARS).collect::<String>());
    let mut note = String::from("# darkmux: new (untracked) files this review does NOT show:\n");
    for (path, why) in skipped.iter().take(MAX_NAMED_SKIPPED) {
        note.push_str(&format!("#   {} ({why})\n", escape(path)));
    }
    let unnamed = skipped.len().saturating_sub(MAX_NAMED_SKIPPED) + unlisted;
    if unnamed > 0 {
        note.push_str(&format!("#   and {unnamed} more\n"));
    }
    for dir in nested {
        note.push_str(&format!("#   {} (a nested repository: its files are not listed)\n", escape(dir)));
    }
    note
}

#[cfg(test)]
#[path = "phase_review_untracked_tests.rs"]
mod tests;
