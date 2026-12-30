//! A command in a directory of its own, when a git hook or alias started darkmux: the hook's variables name its
//! repository and its index, and reach the command only when the directory is in that same work tree. Why: #3457.

use super::{forget_inherited_repository, operator_git, REPOSITORY_ENV};
use std::ffi::{OsStr, OsString};
use std::io::{Error, Result};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Naming one of these, a command names its own repository.
const NAMES_THE_REPOSITORY: [&str; 3] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR"];

/// git reads a relative one from the top of the work tree.
const PATHS: [&str; 7] = [
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CONFIG",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_QUARANTINE_PATH",
];

/// Linked worktrees of one repository each have a git dir of their own.
struct Place {
    git_dir: PathBuf,
    /// `None` in a bare repository or inside a git dir.
    top: Option<PathBuf>,
}

/// Call it last, once `cmd` has its own variables. In the caller's work tree the inherited [`REPOSITORY_ENV`] stays,
/// its paths absolute; elsewhere it is dropped. An error means darkmux cannot tell, and `cmd` must not run.
pub fn work_in(cmd: &mut Command, dir: &Path) -> Result<()> {
    let own: Vec<OsString> = cmd.get_envs().map(|(name, _)| name.to_owned()).collect();
    let is_own = |var: &str| own.iter().any(|name| name == var);
    let inherited: Vec<(&str, OsString)> = REPOSITORY_ENV
        .into_iter()
        .filter(|var| !is_own(var))
        .filter_map(|var| Some((var, std::env::var_os(var)?)))
        .collect();
    if inherited.is_empty() {
        return Ok(());
    }
    let shared = if NAMES_THE_REPOSITORY.into_iter().any(is_own) { None } else { callers_place_at(dir)? };
    match shared {
        Some(place) => keep(cmd, &inherited, &place, dir),
        None => forget_inherited_repository(cmd),
    }
    Ok(())
}

/// The caller's repository and work tree when `dir` is in them, else `None`.
fn callers_place_at(dir: &Path) -> Result<Option<Place>> {
    // A missing directory is the spawn's own error.
    let Ok(dir) = dir.canonicalize() else { return Ok(None) };
    let Some(caller) = place(Command::new("git"))? else { return in_no_repository(&dir) };
    let names_its_tree = std::env::var_os("GIT_WORK_TREE").is_some();
    let mut at_dir = operator_git();
    at_dir.current_dir(&dir);
    match place(at_dir)? {
        Some(at) => Ok(shared(caller, at, names_its_tree)),
        None => without_a_repository(caller, &dir, names_its_tree),
    }
}

/// The caller's variables name no repository.
fn in_no_repository(dir: &Path) -> Result<Option<Place>> {
    match std::env::var_os("GIT_DIR") {
        Some(named) if Path::new(&named).is_relative() => {
            Err(cannot_tell(dir, "GIT_DIR names no repository from where darkmux was started"))
        }
        _ => Ok(None),
    }
}

fn shared(caller: Place, at: Place, names_its_tree: bool) -> Option<Place> {
    let same_tree = !names_its_tree || caller.top == at.top;
    (caller.git_dir == at.git_dir && same_tree).then_some(at)
}

/// git finds no repository from `dir` on its own.
fn without_a_repository(caller: Place, dir: &Path, names_its_tree: bool) -> Result<Option<Place>> {
    let inside = caller.top.as_ref().is_some_and(|top| dir.starts_with(top));
    match (inside, names_its_tree) {
        (false, _) => Ok(None),
        (true, true) => Ok(Some(caller)),
        (true, false) => Err(cannot_tell(dir, "it is in the work tree git reports there, but git finds no repository from it")),
    }
}

fn cannot_tell(dir: &Path, why: &str) -> Error {
    Error::other(format!(
        "a git hook or alias started darkmux, and darkmux cannot tell whether {} is in its repository: {why}. \
         Start darkmux from the top of the work tree, or unset GIT_DIR and GIT_INDEX_FILE before it",
        dir.display()
    ))
}

/// `None` when git finds no repository.
fn place(mut git: Command) -> Result<Option<Place>> {
    let out = git.args(["rev-parse", "--absolute-git-dir", "--show-toplevel"]).stdin(Stdio::null()).output()?;
    // Outside a work tree git prints the first and fails on the second.
    let mut paths = out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| {
        let path = Path::new(OsStr::from_bytes(l));
        path.canonicalize().unwrap_or_else(|_| path.to_owned())
    });
    Ok(paths.next().map(|git_dir| Place { git_dir, top: paths.next() }))
}

fn keep(cmd: &mut Command, inherited: &[(&str, OsString)], place: &Place, dir: &Path) {
    let base = place.top.clone().or_else(|| std::env::current_dir().ok()).unwrap_or_default();
    let has = |var: &str| inherited.iter().any(|(name, _)| *name == var);
    for (var, value) in inherited.iter().filter(|(var, _)| PATHS.contains(var)) {
        cmd.env(var, base.join(value));
    }
    if has("GIT_DIR") {
        cmd.env("GIT_DIR", &place.git_dir);
    }
    // With GIT_DIR alone, git takes the command's directory for the top of the work tree.
    let below = place.top.as_ref().filter(|top| dir.canonicalize().is_ok_and(|dir| dir != **top));
    if let Some(top) = place.top.as_ref().filter(|_| has("GIT_WORK_TREE")).or(below.filter(|_| has("GIT_DIR"))) {
        cmd.env("GIT_WORK_TREE", top);
    }
}

#[cfg(test)]
#[path = "host_git_caller_tests.rs"]
mod tests;
