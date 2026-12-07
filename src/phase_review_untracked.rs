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
    /// (#3740 review 5) Tool caches the review skips: directories whose own
    /// new `.gitignore` is exactly what a known tool writes there, each with
    /// the tool. Named, never reviewed, and they do not make the review not
    /// measured.
    pub tool_caches: Vec<(Vec<u8>, &'static str)>,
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
    if tracked.is_none() {
        listing.incomplete.push("the tracked files changed could not be listed: an edited ignore file may hide new files");
    }
    let hidden = ignored_ignore_files(git, &mut listing)?;
    let hidden = set_aside_tool_caches(git, hidden, &mut listing)?;
    let dirs = gitignore_dirs(tracked.unwrap_or_default().iter().chain(&listing.files).chain(&hidden));
    if !dirs.is_empty() {
        add_ignored_under(git, &dirs, &mut listing)?;
    }
    add_submodules(git, &mut listing)?;
    Ok(listing)
}

/// The ignore files git itself ignores (a new `.gitignore` holding `*`
/// hides itself). One inside an ignored directory is left out: it can only
/// ignore what was ignored already.
fn ignored_ignore_files(git: &ReviewGit, listing: &mut UntrackedListing) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut args = IGNORED.to_vec();
    args.push(ANY_IGNORE_FILE);
    let found = git.entries(&args, MAX_LISTED)?;
    if found.truncated {
        listing.incomplete.push("more ignored ignore files than darkmux lists: one past them may hide new files");
    }
    Ok(found.kept.into_iter().filter(|e| !e.ends_with(b"/") && is_ignore_file(e)).collect())
}

/// (#3740 review 5) The exact `.gitignore` each tool writes into its own
/// cache or environment directory to ignore it whole, read from each tool's
/// source (not guessed):
/// - pytest 8.4.2, `_pytest/cacheprovider.py` (`Cache._mkdir`)
/// - CPython 3.14 `venv`, `Lib/venv/__init__.py`
///   (`EnvBuilder.create_git_ignore_file`)
/// - virtualenv 20.21, `virtualenv/create/creator.py`
///   (`Creator.setup_ignore_vcs`)
/// - mypy, `mypy/build.py` (`add_catch_all_gitignore`, two `print`s)
/// - ruff, `crates/ruff/src/cache.rs` (the cache dir's `.gitignore`)
const TOOL_CACHE_IGNORES: [(&str, &[u8]); 5] = [
    ("pytest", b"# Created by pytest automatically.\n*\n"),
    ("venv", b"# Created by venv; see https://docs.python.org/3/library/venv.html\n*\n"),
    ("virtualenv", b"# created by virtualenv automatically\n*\n"),
    ("mypy", b"# Automatically created by mypy\n*\n"),
    ("ruff", b"# Automatically created by ruff.\n*\n"),
];

/// The tool whose cache `ignore_file` (a new, self-ignored ignore file)
/// marks, when ALL of these hold; otherwise `None`, and the directory stays
/// conservative (#3740 review 6: a signature alone hid everything beside
/// it):
/// - its bytes are EXACTLY that tool's;
/// - it is not at the top of the tree (a `python3 -m venv .` there would
///   hide every new file);
/// - the directory holds no tracked file (a venv made inside a source
///   directory is not a cache);
/// - it has that tool's own layout ([`shaped_like`]).
fn tool_cache(git: &ReviewGit, ignore_file: &[u8]) -> anyhow::Result<Option<&'static str>> {
    if !ignore_file.contains(&b'/') {
        return Ok(None);
    }
    let root = git.dir();
    let longest = TOOL_CACHE_IGNORES.iter().map(|(_, sig)| sig.len()).max().unwrap_or(0);
    let Ok(bytes) = read_new_file(root, &rel_path(ignore_file), longest) else { return Ok(None) };
    let Some(tool) = TOOL_CACHE_IGNORES.iter().find(|(_, sig)| bytes == *sig).map(|(tool, _)| *tool) else { return Ok(None) };
    let dir = &ignore_file[..ignore_file.len() - b".gitignore".len()];
    if !shaped_like(tool, root, dir) || holds_tracked(git, dir)? {
        return Ok(None);
    }
    Ok(Some(tool))
}

/// Whether `dir` (with its `/`) is laid out as `tool` lays out its own
/// directory: (#3740 review 7) a cache's exact directory name
/// ([`named_for`]); every entry at its top one that tool makes there
/// ([`fits_layout`]); and, for pytest, every file under `v/` one pytest
/// itself writes ([`pytest_values_fit`]). Read with `lstat`, no link
/// followed, never deeper than pytest's two levels.
fn shaped_like(tool: &str, root: &Path, dir: &[u8]) -> bool {
    let rel = rel_path(dir);
    let Some(entries) = top_entries(root, &rel) else { return false };
    named_for(tool, dir) && fits_layout(tool, &entries) && (tool != "pytest" || pytest_values_fit(root, &rel))
}

/// The directory name a cache tool uses by default: pytest, mypy and ruff
/// write their cache only into `.pytest_cache`, `.mypy_cache` and
/// `.ruff_cache` (a renamed cache is not recognized, and holds). A venv's
/// directory is named by its user, so any name is one.
fn named_for(tool: &str, dir: &[u8]) -> bool {
    let name = dir.strip_suffix(b"/").unwrap_or(dir).rsplit(|b| *b == b'/').next().unwrap_or_default();
    match tool {
        "pytest" => name == b".pytest_cache",
        "mypy" => name == b".mypy_cache",
        "ruff" => name == b".ruff_cache",
        _ => true,
    }
}

/// pytest's values store, at file level: `v/` holds only `cache/`, which
/// holds only the files pytest's own plugins write: `lastfailed` and
/// `nodeids` (`_pytest/cacheprovider.py`) and `stepwise`
/// (`_pytest/stepwise.py`), pytest 8.4.2 and main. A plugin's own key, or
/// anything else, is not pytest's and holds.
fn pytest_values_fit(root: &Path, rel: &Path) -> bool {
    let v = rel.join("v");
    if std::fs::symlink_metadata(root.join(&v)).is_err() {
        return true;
    }
    let only = |dir: &Path, allowed: &[&str], kind: EntryKind| {
        top_entries(root, dir).is_some_and(|e| e.iter().all(|(n, k)| *k == kind && allowed.contains(&n.as_str())))
    };
    only(&v, &["cache"], EntryKind::Dir) && (std::fs::symlink_metadata(root.join(v.join("cache"))).is_err() || only(&v.join("cache"), &["lastfailed", "nodeids", "stepwise"], EntryKind::File))
}

/// Whether the index holds any file under `dir` (in any case, as git
/// matches paths on a case-insensitive disk). A name that is not UTF-8
/// cannot be asked about, so it counts as holding one.
fn holds_tracked(git: &ReviewGit, dir: &[u8]) -> anyhow::Result<bool> {
    let Ok(dir) = std::str::from_utf8(dir) else { return Ok(true) };
    let spec = format!(":(literal,icase){dir}");
    Ok(!git.entries(&["ls-files", "-z", "--", &spec], 1)?.kept.is_empty())
}

/// What an entry at a directory's top is, read with `lstat`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Dir,
    Link,
    Other,
}

/// The entries at the top of `root/rel`, each with its kind; `None` when
/// the directory, or a directory above it, is a link (never followed) or
/// unreadable, or a name is not UTF-8.
fn top_entries(root: &Path, rel: &Path) -> Option<Vec<(String, EntryKind)>> {
    let dir = real_dir(root, rel)?;
    std::fs::read_dir(dir)
        .ok()?
        .map(|entry| {
            let entry = entry.ok()?;
            Some((entry.file_name().into_string().ok()?, entry_kind(&entry.path())?))
        })
        .collect()
}

/// `root/rel` when it and every directory above it (below `root`) is a
/// real directory, read with `lstat`: a link is never followed.
fn real_dir(root: &Path, rel: &Path) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for part in rel.components() {
        path.push(part);
        if !std::fs::symlink_metadata(&path).ok()?.is_dir() {
            return None;
        }
    }
    Some(path)
}

/// What `path` is, read with `lstat`.
fn entry_kind(path: &Path) -> Option<EntryKind> {
    let t = std::fs::symlink_metadata(path).ok()?.file_type();
    Some(if t.is_symlink() {
        EntryKind::Link
    } else if t.is_dir() {
        EntryKind::Dir
    } else if t.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    })
}

/// Whether every top entry is one `tool` makes in its directory, from each
/// tool's own output (#3740 review 6):
/// - venv (CPython 3.14 `EnvBuilder.ensure_directories`, and a run):
///   `bin`/`Scripts`, `include`/`Include`, `lib`/`Lib`, a `lib64` link on
///   64-bit POSIX other than macOS, `pyvenv.cfg`. virtualenv 20.21 (a run)
///   adds `.Python`, a link to the framework Python on macOS, and
///   virtualenv 21.x adds `CACHEDIR.TAG` (`create/creator.py` on main, and
///   a 21.16 run). Both need `pyvenv.cfg`.
/// - pytest 8.4.2 (`_pytest/cacheprovider.py`, and a run): `v`,
///   `README.md`, `CACHEDIR.TAG`.
/// - mypy (`build.py`): `N.N` Python-version directories, `missing_stubs`,
///   `CACHEDIR.TAG`, and a transient `.worker_options.<id>.data`.
/// - ruff (`crates/ruff/src/cache.rs`): `<version>` directories,
///   `CACHEDIR.TAG`.
///
/// Each also holds the `.gitignore` itself.
fn fits_layout(tool: &str, entries: &[(String, EntryKind)]) -> bool {
    let Some(fits) = layout_rule(tool) else { return false };
    has_required(tool, entries) && entries.iter().all(|(n, k)| (n == ".gitignore" && *k == EntryKind::File) || fits(n, *k))
}

/// The entry rule for `tool`'s directory.
fn layout_rule(tool: &str) -> Option<fn(&str, EntryKind) -> bool> {
    match tool {
        "venv" | "virtualenv" => Some(venv_entry),
        "pytest" => Some(pytest_entry),
        "mypy" => Some(mypy_entry),
        "ruff" => Some(ruff_entry),
        _ => None,
    }
}

/// A venv (either tool) needs its `pyvenv.cfg`; the caches need nothing.
fn has_required(tool: &str, entries: &[(String, EntryKind)]) -> bool {
    let needs_cfg = matches!(tool, "venv" | "virtualenv");
    !needs_cfg || entries.iter().any(|(n, k)| n == "pyvenv.cfg" && *k == EntryKind::File)
}

fn venv_entry(name: &str, kind: EntryKind) -> bool {
    match kind {
        EntryKind::Dir => matches!(name, "bin" | "Scripts" | "include" | "Include" | "lib" | "Lib"),
        EntryKind::File => matches!(name, "pyvenv.cfg" | ".Python" | "CACHEDIR.TAG"),
        EntryKind::Link => matches!(name, "lib64" | ".Python"),
        EntryKind::Other => false,
    }
}

fn pytest_entry(name: &str, kind: EntryKind) -> bool {
    match kind {
        EntryKind::Dir => name == "v",
        EntryKind::File => matches!(name, "README.md" | "CACHEDIR.TAG"),
        _ => false,
    }
}

fn mypy_entry(name: &str, kind: EntryKind) -> bool {
    match kind {
        EntryKind::Dir => version_name(name, Some(2)),
        EntryKind::File => {
            matches!(name, "CACHEDIR.TAG" | "missing_stubs") || (name.starts_with(".worker_options.") && name.ends_with(".data"))
        }
        _ => false,
    }
}

fn ruff_entry(name: &str, kind: EntryKind) -> bool {
    match kind {
        EntryKind::Dir => version_name(name, None),
        EntryKind::File => name == "CACHEDIR.TAG",
        _ => false,
    }
}

/// `name` is dot-separated runs of digits (`3.14`, `0.16.1`), with exactly
/// `parts` of them when given.
fn version_name(name: &str, parts: Option<usize>) -> bool {
    let runs: Vec<&str> = name.split('.').collect();
    runs.iter().all(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit())) && parts.is_none_or(|n| runs.len() == n)
}

/// The self-ignored ignore files that are not a tool cache's; each tool
/// cache's directory is recorded in `listing` instead.
fn set_aside_tool_caches(git: &ReviewGit, hidden: Vec<Vec<u8>>, listing: &mut UntrackedListing) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut rest = Vec::new();
    for file in hidden {
        match tool_cache(git, &file)? {
            Some(tool) => listing.tool_caches.push((file[..file.len() - b".gitignore".len()].to_vec(), tool)),
            None => rest.push(file),
        }
    }
    Ok(rest)
}

/// The lines naming the tool caches the review skips; empty when none.
pub(crate) fn tool_cache_note(listing: &UntrackedListing) -> String {
    if listing.tool_caches.is_empty() {
        return String::new();
    }
    let mut note = String::from("# darkmux: tool caches this review skips (each marked by the exact .gitignore its tool writes):\n");
    for (dir, tool) in listing.tool_caches.iter().take(10) {
        let name: String = shown(dir).chars().take(NOTE_PATH_CHARS).collect();
        note.push_str(&format!("#   {name} (tool cache: {tool}, not reviewed)\n"));
    }
    if listing.tool_caches.len() > 10 {
        note.push_str(&format!("#   and {} more\n", listing.tool_caches.len() - 10));
    }
    note
}

/// Every ignored entry under the changed ignore files' `dirs` joins the
/// review: a file is shown, a directory git did not walk is named and makes
/// the review not measured. A directory git also listed the contents of is
/// covered by them. Listed by pathspec (`literal,icase`) when every dir is
/// a plain ASCII subdirectory; otherwise the whole tree, filtered.
fn add_ignored_under(git: &ReviewGit, dirs: &[Vec<u8>], listing: &mut UntrackedListing) -> anyhow::Result<()> {
    let restrict = dirs.iter().all(|d| !d.is_empty() && d.is_ascii());
    let specs: Vec<String> = if restrict { dirs.iter().map(|d| format!(":(literal,icase){}", String::from_utf8_lossy(d))).collect() } else { Vec::new() };
    let mut args = IGNORED.to_vec();
    args.extend(specs.iter().map(String::as_str));
    let ignored = git.entries(&args, MAX_LISTED)?;
    if ignored.truncated {
        listing.incomplete.push("more ignored entries under a changed ignore file than darkmux lists: the rest may hide new files");
    }
    let under: Vec<Vec<u8>> = ignored.kept.into_iter().filter(|e| dirs.iter().any(|d| may_be_under(e, d))).collect();
    for entry in &under {
        if !(entry.ends_with(b"/") && covered(entry, &under)) {
            add_hidden(listing, entry.clone());
        }
    }
    Ok(())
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
    if !entry.is_ascii() || !dir.is_ascii() {
        return true;
    }
    entry.len() >= dir.len() && entry[..dir.len()].eq_ignore_ascii_case(dir)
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
    let index = git.entries_capped(&["ls-files", "-z", "--stage"], usize::MAX, STAGE_CAP)?;
    if index.truncated {
        listing.incomplete.push("the index is too large to name every submodule: one may hold new files");
    }
    let root = git.dir().to_path_buf();
    for path in index.kept.iter().filter_map(|e| gitlink_path(e)) {
        if holds_anything(&root, &rel_path(path)) {
            listing.unlisted.push((path.to_vec(), "a submodule: files inside it are not reviewed"));
        }
    }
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
    let mut path = root.to_path_buf();
    for part in rel.components() {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
            Ok(m) if !m.is_dir() => return true,
            Ok(_) => {}
        }
    }
    std::fs::read_dir(&path).map_or(true, |mut d| d.next().is_some())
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
    if entries.truncated {
        listing.incomplete.push(TOO_MANY_FILES);
    }
    for entry in entries.kept {
        if entry.ends_with(b"/") {
            listing.unlisted.push((entry, "a nested repository: its files are not listed"));
        } else {
            listing.push_file(entry);
        }
    }
    listing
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
    Rendered { note: skipped_note(&left_out, &listing.incomplete), diffs }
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
    // (#3740 review 3) The link is read by the contained walk too: no
    // directory above it is followed, whatever was swapped in after the
    // listing.
    let body = match darkmux_crew::contained_file::read_link_contained(root, &rel) {
        Ok(target) => link_lines(&name, &target),
        Err(ContainedFileError::Refused(why)) if why.ends_with("` is not a symlink") => content_lines(&name, &read_new_file(root, &rel, remaining)?),
        Err(e) => return Err(refusal(&e)),
    };
    let diff = header + &body;
    if diff.len() > remaining {
        return Err("over the review's budget".to_string());
    }
    Ok(diff)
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
/// not show, and why the listing is `incomplete`, at most [`NOTE_RESERVE`]
/// bytes: names past the room are counted in its last line. Empty when
/// nothing was left out.
fn skipped_note(left_out: &[(&[u8], String)], incomplete: &[&str]) -> String {
    if left_out.is_empty() && incomplete.is_empty() {
        return String::new();
    }
    const TAIL_ROOM: usize = 64;
    let mut note = String::from("# darkmux: new (untracked) files this review does NOT show:\n");
    for why in incomplete {
        note.push_str(&format!("#   {why}\n"));
    }
    let mut unnamed = 0;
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
