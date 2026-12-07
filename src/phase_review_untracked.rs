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
//! hides is reviewed like any new file. An ignore file matches in any
//! case (`.GitIgnore` is the ignore file on a case-insensitive disk). An ignored DIRECTORY there is named,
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
//! listing is refused. A symlink shows its target, read by the same walk
//! (`read_link_contained`). A submodule's directory, which git does not
//! look inside, is named and makes the review not measured when it holds
//! anything.
//!
//! **Bounded, and never complete by accident.** Each listing keeps at most
//! [`MAX_LISTED`] paths. Any doubt (a listing truncated, the tracked paths
//! unread, a directory not walked) is recorded in the listing, and makes
//! the file count not measured and the review never `clean`: only a
//! complete, untruncated listing can be. Contents are read only while they fit the review's budget.
//! Every file left out is named with why in a note at the head of the diff,
//! the note itself held to [`NOTE_RESERVE`] bytes (past that it counts the
//! rest), so a cut prompt keeps the note whole. Names are kept as bytes, and
//! escaped only to be shown.
//!
//! Paths are relative to the work tree the coder phase reviews
//! (`HostGit::run_written`).

use crate::phase_review::git::{Entries, ReviewGit};
use darkmux_crew::contained_file::ContainedFileError;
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
    /// Files to review, in git's order, at most [`MAX_LISTED`] in all.
    pub files: Vec<Vec<u8>>,
    /// Directories whose files are not listed (a nested repository, or an
    /// ignored directory a changed `.gitignore` may hide), each with why.
    pub unlisted: Vec<(Vec<u8>, &'static str)>,
    /// Why the listing is not complete (a listing truncated, the tracked
    /// paths unread). Any entry here or in `unlisted` makes the review not
    /// measured: only a complete, untruncated listing can count, or read
    /// as nothing to review.
    pub incomplete: Vec<&'static str>,
    /// (#3740 review 8) For the hold's remedy only: the `.gitignore` lines
    /// for new self-ignoring directories named like a tool's.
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

    /// Why the review is not measured, for the gate: the reasons, then the
    /// paths not listed (escaped), at most 20 lines.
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

    /// Every file is known by name: the listing may be counted.
    pub(crate) fn is_complete(&self) -> bool {
        self.unlisted.is_empty() && self.incomplete.is_empty()
    }
}

const TOO_MANY_FILES: &str = "more new files than darkmux lists: the rest are not shown or counted";

/// The `--others` listing: untracked, not-ignored entries.
const OTHERS: [&str; 5] = ["ls-files", "-z", "--others", "--exclude-standard", "--"];
/// The ignored entries, an ignored directory named once and not walked;
/// pathspecs follow.
const IGNORED: [&str; 7] = ["ls-files", "-z", "--others", "--ignored", "--exclude-standard", "--directory", "--"];

/// Every ignore file in any case, as a pathspec.
const ANY_IGNORE_FILE: &str = ":(glob,icase)**/.gitignore";

/// The most bytes of `ls-files --stage` read to name submodules: about
/// 500,000 index entries, so a large repository is read whole.
const STAGE_CAP: usize = 32 * 1024 * 1024;

/// The review's new files: the untracked, not-ignored ones, and the ignored
/// ones under an ignore file the change added, edited, deleted or hid.
/// `tracked` is the paths `git diff --name-only` lists, `None` when they
/// could not be read. An error when git could not list in time: an
/// unlisted tree is not an empty one. Every way the listing can be short
/// is recorded before anything is decided from it.
///
/// (#3740 review 4) Ignored entries are read only under a CHANGED ignore
/// file's directory: build output the unchanged rules already ignored is
/// not the change hiding anything, however much of it there is.
pub(crate) fn list(git: &ReviewGit, tracked: Option<&[Vec<u8>]>) -> anyhow::Result<UntrackedListing> {
    let mut listing = read_listing(git.entries(&OTHERS, MAX_LISTED)?);
    note_if(&mut listing, tracked.is_none(), "the tracked files changed could not be listed: an edited ignore file may hide new files");
    add_hidden_and_submodules(git, tracked.unwrap_or_default(), &mut listing)?;
    Ok(listing)
}

/// [`list`]'s second half: the ignored entries under every ignore file the
/// change touched (in `tracked`, the new files, or hidden by itself), and
/// the submodules.
fn add_hidden_and_submodules(git: &ReviewGit, tracked: &[Vec<u8>], listing: &mut UntrackedListing) -> anyhow::Result<()> {
    let hidden = ignored_ignore_files(git, listing)?;
    listing.tool_ignore_lines = tool_ignore_lines(hidden.iter().chain(&listing.files));
    let dirs = gitignore_dirs(tracked.iter().chain(&listing.files).chain(&hidden));
    add_ignored_under(git, &dirs, listing)?;
    add_submodules(git, listing)
}

/// Record `why` the listing is incomplete, when `short`.
fn note_if(listing: &mut UntrackedListing, short: bool, why: &'static str) {
    if short {
        listing.incomplete.push(why);
    }
}

/// The ignore files git itself ignores (a new `.gitignore` holding `*`
/// hides itself). One inside an ignored directory is left out: it can only
/// ignore what was ignored already.
fn ignored_ignore_files(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut args = IGNORED.to_vec();
    args.push(ANY_IGNORE_FILE);
    let found = git.entries(&args, MAX_LISTED)?;
    note_if(listing, found.truncated, "more ignored ignore files than darkmux lists: one past them may hide new files");
    Ok(found.kept.into_iter().filter(|e| is_ignore_file_entry(e)).collect())
}

/// A listed ignore file (not a directory entry).
fn is_ignore_file_entry(entry: &[u8]) -> bool {
    !entry.ends_with(b"/") && is_ignore_file(entry)
}

/// (#3740 review 8) Directory names Python tools create and ignore with
/// their own `.gitignore`. Used ONLY to word the hold's remedy (the lines
/// to add to the base branch's `.gitignore`), never to decide anything: a
/// directory under a new ignore file holds whatever its name.
const TOOL_DIR_NAMES: [&str; 6] = [".pytest_cache", ".mypy_cache", ".ruff_cache", ".venv", "venv", ".tox"];

/// The `.gitignore` lines (`<name>/`) that would keep the new ignore files'
/// directories out of later reviews, for those named like a tool's.
fn tool_ignore_lines<'a>(new_ignore_files: impl Iterator<Item = &'a Vec<u8>>) -> Vec<String> {
    let mut lines: Vec<String> = gitignore_dirs(new_ignore_files).iter().filter_map(|d| tool_ignore_line(d)).collect();
    lines.sort();
    lines.dedup();
    lines
}

/// `<name>/` when directory `dir` (with its `/`) is named like a tool's.
fn tool_ignore_line(dir: &[u8]) -> Option<String> {
    let name = dir_name(dir)?;
    TOOL_DIR_NAMES.contains(&name).then(|| format!("{name}/"))
}

/// The last component of directory `dir` (with its `/`), when UTF-8.
fn dir_name(dir: &[u8]) -> Option<&str> {
    let name = dir.strip_suffix(b"/")?.rsplit(|b| *b == b'/').next()?;
    std::str::from_utf8(name).ok()
}

/// Every ignored entry under the changed ignore files' `dirs` joins the
/// review: a file is shown, a directory git did not walk is named and makes
/// the review not measured. A directory git also listed the contents of is
/// covered by them. Listed by pathspec (`literal,icase`) when every dir is
/// a plain ASCII subdirectory; otherwise the whole tree, filtered.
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

/// One `literal,icase` pathspec per directory, when every one is a plain
/// ASCII subdirectory; none (the whole tree) otherwise.
fn literal_specs(dirs: &[Vec<u8>]) -> Vec<String> {
    if !restrictable(dirs) {
        return Vec::new();
    }
    dirs.iter().map(|d| format!(":(literal,icase){}", String::from_utf8_lossy(d))).collect()
}

/// Every directory is a plain ASCII subdirectory (not the top).
fn restrictable(dirs: &[Vec<u8>]) -> bool {
    dirs.iter().all(|d| !d.is_empty() && d.is_ascii())
}

/// The `kept` entries under any of `dirs` join the listing, a directory
/// git also listed the contents of left out as covered.
fn add_under(listing: &mut UntrackedListing, dirs: &[Vec<u8>], kept: Vec<Vec<u8>>) {
    let under: Vec<Vec<u8>> = kept.into_iter().filter(|e| under_any(e, dirs)).collect();
    for entry in under.iter().filter(|e| !is_covered_dir(e, &under)) {
        add_hidden(listing, entry.clone());
    }
}

/// Whether `entry` may lie under any of `dirs`.
fn under_any(entry: &[u8], dirs: &[Vec<u8>]) -> bool {
    dirs.iter().any(|d| may_be_under(entry, d))
}

/// A directory entry git also listed something inside.
fn is_covered_dir(entry: &[u8], entries: &[Vec<u8>]) -> bool {
    entry.ends_with(b"/") && covered(entry, entries)
}

/// Whether git also listed something inside directory `dir`.
fn covered(dir: &[u8], entries: &[Vec<u8>]) -> bool {
    entries.iter().any(|e| e.len() > dir.len() && e.starts_with(dir))
}

/// Whether `entry` may lie under directory `dir` (with its `/`). (#3740
/// review 3) Compared without case, as [`is_ignore_file`] is: on a
/// case-insensitive disk git names a tracked ignore file `Src/.gitignore`
/// and the file it hides `src/evil.rs`. A name that is not all ASCII may
/// match through Unicode case folding or normalization, which this does
/// not compute, so it is taken as under `dir`: failing closed.
fn may_be_under(entry: &[u8], dir: &[u8]) -> bool {
    !both_ascii(entry, dir) || starts_with_ignoring_ascii_case(entry, dir)
}

fn both_ascii(a: &[u8], b: &[u8]) -> bool {
    a.is_ascii() && b.is_ascii()
}

fn starts_with_ignoring_ascii_case(entry: &[u8], prefix: &[u8]) -> bool {
    entry.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

/// (#3740 review 3) A submodule's directory is one git never looks inside
/// here: the diff ignores a submodule's own work and `ls-files --others`
/// does not descend into a gitlink. So every gitlink whose directory holds
/// anything is named, and makes the review not measured. An absent or empty
/// one (an uninitialized submodule) holds nothing to review.
fn add_submodules(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<()> {
    if !git.has_gitlinks()? {
        return Ok(());
    }
    add_gitlinks(git, listing)
}

/// Every gitlink in the index whose directory holds anything is named.
fn add_gitlinks(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<()> {
    let index = git.entries_capped(&["ls-files", "-z", "--stage"], usize::MAX, STAGE_CAP)?;
    note_if(listing, index.truncated, "the index is too large to name every submodule: one may hold new files");
    let root = git.dir();
    let held = index.kept.iter().filter_map(|e| gitlink_path(e)).filter(|p| holds_anything(root, &rel_path(p)));
    listing.unlisted.extend(held.map(|p| (p.to_vec(), "a submodule: files inside it are not reviewed")));
    Ok(())
}

/// The path of a `ls-files --stage` entry (`<mode> <oid> <stage>\t<path>`)
/// when it is a gitlink.
fn gitlink_path(entry: &[u8]) -> Option<&[u8]> {
    let tab = entry.iter().position(|b| *b == b'\t')?;
    entry.starts_with(b"160000 ").then(|| &entry[tab + 1..])
}

/// Whether `root/rel` holds anything: an absent path holds nothing, an
/// empty directory nothing; anything else (entries, an unreadable
/// directory, a file or link where the submodule should be) may hold work.
/// Each component is checked with `lstat`: a link anywhere on the way is
/// never followed, and reads as holding work.
fn holds_anything(root: &Path, rel: &Path) -> bool {
    match real_dirs_to(root, rel) {
        Ok(dir) => dir_has_entries(&dir),
        Err(holds) => holds,
    }
}

/// `root/rel` when every component below `root` is a real directory
/// (`lstat`, no link followed); otherwise whether what stopped the walk may
/// hold work: an absent path holds nothing, anything else may.
fn real_dirs_to(root: &Path, rel: &Path) -> std::result::Result<PathBuf, bool> {
    let mut path = root.to_path_buf();
    for part in rel.components() {
        path.push(part);
        real_dir(&path)?;
    }
    Ok(path)
}

/// `Ok` when `path` is a real directory; else whether it may hold work.
fn real_dir(path: &Path) -> std::result::Result<(), bool> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.kind() != std::io::ErrorKind::NotFound)?;
    meta.is_dir().then_some(()).ok_or(true)
}

/// A directory with any entry, or one that cannot be read.
fn dir_has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).map_or(true, |mut d| d.next().is_some())
}

/// An ignored entry a changed `.gitignore` may hide: a file is reviewed, a
/// directory named.
fn add_hidden(listing: &mut UntrackedListing, entry: Vec<u8>) {
    if entry.ends_with(b"/") {
        listing.unlisted.push((entry, "a directory ignored under a new or changed .gitignore: not listed"));
    } else {
        listing.push_file(entry);
    }
}

/// Whether `path` names a per-directory ignore file. (#3740 review 2) In
/// ANY case: on a case-insensitive file system git reads `.GitIgnore` as
/// `.gitignore`, so every platform matches without case, failing closed.
/// `.gitignore` is ASCII, and no non-ASCII letter case-folds onto its
/// letters.
fn is_ignore_file(path: &[u8]) -> bool {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or_default();
    name.eq_ignore_ascii_case(b".gitignore")
}

/// The directory (with its `/`, or empty for the top) of every ignore file
/// in `paths`.
fn gitignore_dirs<'a>(paths: impl Iterator<Item = &'a Vec<u8>>) -> Vec<Vec<u8>> {
    let mut dirs: Vec<Vec<u8>> = paths.filter(|p| is_ignore_file(p)).map(|p| p[..p.len() - b".gitignore".len()].to_vec()).collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Fold an `--others` listing: files, and nested repositories (git's
/// `dir/` entries). A truncated listing is marked incomplete.
pub(crate) fn read_listing(entries: Entries) -> UntrackedListing {
    let mut listing = UntrackedListing::default();
    note_if(&mut listing, entries.truncated, TOO_MANY_FILES);
    for entry in entries.kept {
        add_listed(&mut listing, entry);
    }
    listing
}

/// One `--others` entry: a nested repository (`dir/`), or a file.
fn add_listed(listing: &mut UntrackedListing, entry: Vec<u8>) {
    if entry.ends_with(b"/") {
        listing.unlisted.push((entry, "a nested repository: its files are not listed"));
    } else {
        listing.push_file(entry);
    }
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
        render_one(work_tree, path, budget, &mut diffs, &mut left_out);
    }
    left_out.extend(listing.unlisted.iter().map(|(p, why)| (p.as_slice(), why.to_string())));
    Rendered { note: skipped_note(&left_out, &listing.incomplete), diffs }
}

/// A listed name as a path (its bytes as they are, on Unix).
/// One file's new-file diff onto `diffs` while it fits `budget`, or the
/// file and why it is not shown onto `left_out`.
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

/// A listed name as the reviewer and the note show it: escaped.
fn shown(bytes: &[u8]) -> String {
    darkmux_types::user_files::escape_text(&String::from_utf8_lossy(bytes))
}

/// One untracked file as a new-file diff, or why it is not shown.
fn new_file_diff(root: &Path, path: &[u8], remaining: usize) -> Result<String, String> {
    let rel = rel_path(path);
    let name = shown(path);
    let header = format!("diff --git a/{name} b/{name}\nnew file (untracked)\n");
    within_budget(header + &file_body(root, &rel, &name, remaining)?, remaining)
}

/// `diff` when it fits `remaining` bytes.
fn within_budget(diff: String, remaining: usize) -> Result<String, String> {
    if diff.len() > remaining {
        return Err("over the review's budget".to_string());
    }
    Ok(diff)
}

/// The lines after a new file's header: a link's target, or the file's
/// content. (#3740 review 3) The link is read by the contained walk too:
/// no directory above it is followed, whatever was swapped in after the
/// listing.
fn file_body(root: &Path, rel: &Path, name: &str, remaining: usize) -> Result<String, String> {
    match darkmux_crew::contained_file::read_link_contained(root, rel) {
        Ok(target) => Ok(link_lines(name, &target)),
        Err(e) => content_body(root, rel, name, remaining, &e),
    }
}

/// The content lines of a path the link read refused with `e`: read as a
/// file when it is "not a symlink", otherwise not shown, saying why.
fn content_body(root: &Path, rel: &Path, name: &str, remaining: usize, e: &ContainedFileError) -> Result<String, String> {
    if !is_not_a_symlink(e) {
        return Err(refusal(e));
    }
    read_new_file(root, rel, remaining).map(|bytes| content_lines(name, &bytes))
}

/// `read_link_contained`'s refusal of a path that is not a symlink.
fn is_not_a_symlink(e: &ContainedFileError) -> bool {
    matches!(e, ContainedFileError::Refused(why) if why.ends_with("` is not a symlink"))
}

/// A symlink's diff lines: its target, never what it points at.
fn link_lines(name: &str, target: &Path) -> String {
    let target = darkmux_types::user_files::escape_text(&target.to_string_lossy());
    format!("--- /dev/null\n+++ b/{name}\n@@ -0,0 +1 @@\n+{target}\n\\ No newline at end of file\n")
}

/// The bytes of the new file `root/rel`, at most `cap`, through
/// `contained_file` (no link followed, a FIFO or socket refused at once);
/// why not otherwise, in words that name no path.
pub(crate) fn read_new_file(root: &Path, rel: &Path, cap: usize) -> Result<Vec<u8>, String> {
    darkmux_crew::contained_file::read_contained(root, rel, cap as u64).map_err(|e| refusal(&e))
}

/// Why a contained read gave no file, naming no path.
fn refusal(e: &ContainedFileError) -> String {
    let reason = if let ContainedFileError::Refused(why) = e { refused_reason(why) } else { unread_reason(e) };
    reason.to_string()
}

/// A read that found nothing, or failed.
fn unread_reason(e: &ContainedFileError) -> &'static str {
    if matches!(e, ContainedFileError::NotFound) { "gone" } else { "unreadable" }
}

/// `contained_file`'s refusal words, first match wins, and the reason the
/// review gives for each; anything else (a path that escapes the
/// directory, a component that is not a directory) escapes the work tree.
const REFUSAL_REASONS: [(&str, &str); 3] = [
    ("not a regular file", "not a regular file"),
    ("exceeds", "over the review's budget"),
    ("symlink", "a symlink: not followed"),
];

/// The reason for a refusal that says `why`.
fn refused_reason(why: &str) -> &'static str {
    REFUSAL_REASONS.iter().find(|(words, _)| why.contains(words)).map_or("refused: it escapes the work tree", |(_, reason)| reason)
}

/// `bytes` as added lines; a NUL makes it binary, as git decides.
fn content_lines(shown: &str, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.contains(&0) {
        return format!("Binary files /dev/null and b/{shown} differ\n");
    }
    text_lines(shown, &String::from_utf8_lossy(bytes))
}

/// A text file's hunk: every line added.
fn text_lines(shown: &str, text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = format!("--- /dev/null\n+++ b/{shown}\n@@ -0,0 +1{} @@\n", hunk_len(lines.len()));
    out.extend(lines.iter().map(|line| format!("+{line}\n")));
    out.push_str(no_newline_marker(text));
    out
}

/// git's marker for a last line with no newline.
fn no_newline_marker(text: &str) -> &'static str {
    if text.ends_with('\n') { "" } else { "\\ No newline at end of file\n" }
}

/// git's hunk length: omitted for one line.
fn hunk_len(n: usize) -> String {
    if n == 1 { String::new() } else { format!(",{n}") }
}

/// The note at the head of the review's diff naming every new file it does
/// not show, and why the listing is `incomplete`, at most [`NOTE_RESERVE`]
/// bytes: names past the room are counted in its last line. Empty when
/// nothing was left out.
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

/// Room the note keeps for its last line.
const TAIL_ROOM: usize = 64;

/// Name each left-out file in `note` while the note fits its reserve; how
/// many did not fit.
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

/// One left-out file's line, its escaped name cut to [`NOTE_PATH_CHARS`].
fn note_line(path: &[u8], why: &str) -> String {
    let name: String = shown(path).chars().take(NOTE_PATH_CHARS).collect();
    format!("#   {name} ({why})\n")
}

/// Whether `line` fits after `note` with room for the last line.
fn fits_reserve(note: &str, line: &str) -> bool {
    note.len() + line.len() + TAIL_ROOM <= NOTE_RESERVE
}

/// The count of left-out files not named, when any.
fn more_line(unnamed: usize) -> String {
    if unnamed > 0 { format!("#   and {unnamed} more\n") } else { String::new() }
}

#[cfg(test)]
#[path = "phase_review_untracked_tests.rs"]
pub(crate) mod tests;
