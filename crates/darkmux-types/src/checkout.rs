//! The checkout that holds a repository's own `.darkmux/` files, the same from every one of its worktrees.
//! Why: #846, #3800.

use crate::host_git::HostGit;
use std::path::{Path, PathBuf};

/// A repository's checkouts, from one look at it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkouts {
    /// The one that holds the repository's `.darkmux/` files: the main worktree, or a submodule's own checkout.
    /// `None` for a bare repository or a separate git dir, where each worktree holds its own. Why: #3800.
    pub shared: Option<PathBuf>,
    /// Every one that is still on disk.
    pub all: Vec<PathBuf>,
}

impl Checkouts {
    /// `None` outside every repository.
    pub fn around(here: &Path) -> Option<Self> {
        let listed = parse_worktrees(&worktree_list(here)?);
        let shared = listed.first().and_then(shared_checkout);
        let all = listed.into_iter().filter(|w| !w.bare && is_checkout(&w.path)).map(|w| w.path).collect();
        Some(Self { shared, all })
    }

    /// The one for work in `folder`. Never a git directory.
    pub fn of(&self, folder: &Path) -> Option<PathBuf> {
        self.shared.clone().or_else(|| current_checkout(folder))
    }
}

fn shared_checkout(main: &Worktree) -> Option<PathBuf> {
    match main.bare {
        true => None,
        false if is_checkout(&main.path) => Some(main.path.clone()),
        // git lists the git dir itself for a submodule, which knows its checkout, and for a separate git dir.
        false => top_level(&HostGit::held_git_dir(&main.path)),
    }
}

/// The repository a mission adds worktrees to: the bare repository when there is one, wherever in it `here` is, so
/// that it outlives every checkout; else [`repo_checkout`]. Why: #3800, #3743.
pub fn main_repository(here: &Path) -> Option<PathBuf> {
    let main = parse_worktrees(&worktree_list(here)?).into_iter().next()?;
    match main.bare {
        true => Some(main.path),
        false => shared_checkout(&main).or_else(|| current_checkout(here)),
    }
}

/// [`Checkouts::of`] the repository around `here`; `None` outside every checkout.
pub fn repo_checkout(here: &Path) -> Option<PathBuf> {
    Checkouts::around(here)?.of(here)
}

pub fn inside_git_dir(here: &Path) -> bool {
    HostGit::trusted(here).stdout(&["rev-parse", "--is-inside-git-dir"]).as_deref() == Some("true")
}

/// The top of the worktree `here` is in, which for a linked worktree is not the main one.
fn current_checkout(here: &Path) -> Option<PathBuf> {
    top_level(&HostGit::trusted(here))
}

fn top_level(git: &HostGit) -> Option<PathBuf> {
    let out = git.output(&["rev-parse", "--show-toplevel"]).ok().filter(|o| o.status.success())?;
    let path = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
    Some(path_from_bytes(path.to_vec())).filter(|p| is_checkout(p))
}

/// A checkout's top holds `.git`, a directory or a pointer file; a git directory holds neither.
fn is_checkout(path: &Path) -> bool {
    path.join(".git").exists()
}

#[derive(Debug, PartialEq, Eq)]
struct Worktree {
    path: PathBuf,
    bare: bool,
}

/// Not `-z`: git 2.34 has no such option.
fn worktree_list(here: &Path) -> Option<Vec<u8>> {
    let out = HostGit::trusted(here).output(&["worktree", "list", "--porcelain"]).ok()?;
    out.status.success().then_some(out.stdout)
}

fn parse_worktrees(porcelain: &[u8]) -> Vec<Worktree> {
    let mut found: Vec<Worktree> = Vec::new();
    for line in porcelain.split(|b| *b == b'\n') {
        if let Some(path) = line.strip_prefix(b"worktree ").filter(|p| !p.is_empty()) {
            // No trim: an unquoted path whose name ends in whitespace must round-trip intact.
            found.push(Worktree { path: decode_git_path(path), bare: false });
        } else if line == b"bare" {
            if let Some(last) = found.last_mut() {
                last.bare = true;
            }
        }
    }
    found
}

/// git C-quotes a path with unusual bytes when `core.quotePath` is on; an unquoted path is verbatim. Why: #907.
fn decode_git_path(raw: &[u8]) -> PathBuf {
    let quoted = raw.strip_prefix(b"\"").and_then(|r| r.strip_suffix(b"\""));
    path_from_bytes(quoted.map_or_else(|| raw.to_vec(), unescape))
}

fn unescape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let Some((&first, tail)) = rest.split_first() {
        if first != b'\\' || tail.is_empty() {
            out.push(first);
            rest = tail;
            continue;
        }
        let (byte, used) = escaped(tail);
        out.push(byte);
        rest = &tail[used..];
    }
    out
}

/// The byte an escape stands for, and how much of `tail` (what follows the backslash) spelled it.
fn escaped(tail: &[u8]) -> (u8, usize) {
    match tail[0] {
        b'n' => (b'\n', 1),
        b't' => (b'\t', 1),
        b'r' => (b'\r', 1),
        b'0'..=b'7' => {
            let digits = tail.iter().take(3).take_while(|b| (b'0'..=b'7').contains(*b)).count();
            let value = tail[..digits].iter().fold(0u32, |v, d| v * 8 + u32::from(d - b'0'));
            (value as u8, digits)
        }
        other => (other, 1),
    }
}

/// git writes raw path bytes, which need not be UTF-8.
#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(std::ffi::OsString::from_vec(bytes))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
#[path = "checkout_tests.rs"]
mod tests;
