//! A command in a directory of its own, when a git hook or alias started darkmux: the hook's variables name its
//! repository and its index, and reach the command only when the directory's own repository is that one. Why: #3457.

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

/// Each linked worktree and submodule has a git dir of its own.
struct Place {
    git_dir: PathBuf,
    /// `None` in a bare repository or inside a git dir.
    top: Option<PathBuf>,
}

/// The [`REPOSITORY_ENV`] darkmux was started with, less what the command sets itself.
struct Inherited(Vec<(&'static str, OsString)>);

/// Call it last, once `cmd` has its own variables. The inherited [`REPOSITORY_ENV`] stays where darkmux was started and
/// where git finds the repository it names; elsewhere it is dropped. An error means darkmux cannot tell: do not run `cmd`.
pub fn work_in(cmd: &mut Command, dir: &Path) -> Result<()> {
    let own: Vec<OsString> = cmd.get_envs().map(|(name, _)| name.to_owned()).collect();
    let inherited = Inherited::beside(&own);
    if NAMES_THE_REPOSITORY.into_iter().any(|var| own.iter().any(|name| name == var)) {
        forget_inherited_repository(cmd);
        return Ok(());
    }
    // A missing directory is the spawn's own error.
    let Ok(dir) = dir.canonicalize() else { return Ok(()) };
    if !inherited.names_a_repository() || started_in().is_ok_and(|here| here == dir) {
        return Ok(());
    }
    if inherited.is_a_plain_commits() {
        cmd.env_remove("GIT_INDEX_FILE");
        return Ok(());
    }
    inherited.hand_to(cmd, &dir).map_err(|why| {
        Error::other(format!(
            "a git hook or alias started darkmux, and darkmux cannot tell whether {} is in its repository: {why}. \
             Start darkmux in that directory, or unset GIT_DIR and GIT_INDEX_FILE before it",
            dir.display()
        ))
    })
}

/// The error is why darkmux cannot tell.
type Told<T> = std::result::Result<T, String>;

fn started_in() -> Told<PathBuf> {
    std::env::current_dir().and_then(|dir| dir.canonicalize()).map_err(|e| format!("darkmux's own directory is gone ({e})"))
}

impl Inherited {
    fn beside(own: &[OsString]) -> Self {
        let inherited = REPOSITORY_ENV.into_iter().filter(|var| own.iter().all(|name| name != var));
        Self(inherited.filter_map(|var| Some((var, std::env::var_os(var)?))).collect())
    }

    fn get(&self, var: &str) -> Option<&OsStr> {
        self.0.iter().find(|(name, _)| *name == var).map(|(_, value)| value.as_os_str())
    }

    fn names_a_repository(&self) -> bool {
        NAMES_THE_REPOSITORY.into_iter().chain(["GIT_INDEX_FILE"]).any(|var| self.get(var).is_some())
    }

    /// `.git/index` is where git looks unasked, so it says nothing, and a hook that has moved would misread it.
    fn is_a_plain_commits(&self) -> bool {
        self.get("GIT_INDEX_FILE").is_some_and(|index| index == ".git/index")
            && NAMES_THE_REPOSITORY.into_iter().all(|var| self.get(var).is_none())
    }

    fn hand_to(&self, cmd: &mut Command, dir: &Path) -> Told<()> {
        let caller = place(&mut Command::new("git"))?;
        let base = caller.as_ref().and_then(|at| at.top.clone()).map_or_else(started_in, Ok)?;
        let git_dir = self.git_dir(caller.as_ref(), &base)?;
        match self.place_at(dir, caller, &git_dir)? {
            Some(place) => self.keep(cmd, &place, &base),
            None => forget_inherited_repository(cmd),
        }
        Ok(())
    }

    /// `None` when `dir` is not in the caller's repository.
    fn place_at(&self, dir: &Path, caller: Option<Place>, git_dir: &Path) -> Told<Option<Place>> {
        match place(operator_git().current_dir(dir))? {
            Some(at) => Ok((at.git_dir == git_dir).then_some(at)),
            None => self.work_tree_around(caller, dir),
        }
    }

    /// The git dir the variables belong to: the named one, else the one the index file lies in.
    fn git_dir(&self, caller: Option<&Place>, base: &Path) -> Told<PathBuf> {
        match self.get("GIT_INDEX_FILE") {
            Some(index) if self.get("GIT_DIR").is_none() => git_dir_of_index(&base.join(index)),
            _ => caller.map(|at| at.git_dir.clone()).ok_or("its variables name no repository from where darkmux was started".into()),
        }
    }

    /// git finds no repository from `dir`, so it is the caller's only in a work tree the caller named or configured.
    fn work_tree_around(&self, caller: Option<Place>, dir: &Path) -> Told<Option<Place>> {
        let around = |at: &Place| at.top.as_ref().is_some_and(|top| dir.starts_with(top));
        let Some(caller) = caller.filter(around) else { return Ok(None) };
        // Unconfigured, git takes the directory it is in for the top.
        let configured = place(operator_git().arg("--git-dir").arg(&caller.git_dir).current_dir(dir))?.is_some_and(|at| at.top == caller.top);
        if configured || self.get("GIT_WORK_TREE").is_some() {
            return Ok(Some(caller));
        }
        Err("git finds no repository from it, and GIT_DIR names no work tree".into())
    }

    fn keep(&self, cmd: &mut Command, place: &Place, base: &Path) {
        for (var, value) in self.0.iter().filter(|(var, _)| PATHS.contains(var)) {
            cmd.env(var, base.join(value));
        }
        // With GIT_DIR alone, git takes the command's directory for the top of the work tree.
        let mut top = None;
        if self.get("GIT_DIR").is_some() {
            cmd.env("GIT_DIR", &place.git_dir);
            top = place.top.clone();
        }
        let named = self.get("GIT_WORK_TREE").and_then(|tree| Some(std::env::current_dir().ok()?.join(tree)));
        if let Some(top) = named.or(top) {
            cmd.env("GIT_WORK_TREE", top);
        }
    }
}

/// git makes a commit's index directly in the git dir: the clone's, the linked worktree's or the submodule's own.
fn git_dir_of_index(index: &Path) -> Told<PathBuf> {
    let parent = index.parent().filter(|_| index.exists()).ok_or("GIT_INDEX_FILE names no file from where darkmux was started")?;
    let named = place(operator_git().arg("--git-dir").arg(parent))?;
    named.map(|at| at.git_dir).ok_or("GIT_INDEX_FILE lies in no git directory".into())
}

/// `None` when git finds no repository.
fn place(git: &mut Command) -> Told<Option<Place>> {
    let asked = git.args(["rev-parse", "--absolute-git-dir", "--show-toplevel"]).stdin(Stdio::null()).output();
    let out = asked.map_err(|e| format!("git could not run ({e})"))?;
    // Outside a work tree git prints the first and fails on the second.
    let mut paths = out.stdout.split(|b| *b == b'\n').filter(|l| !l.is_empty()).map(|l| {
        let path = Path::new(OsStr::from_bytes(l));
        path.canonicalize().unwrap_or_else(|_| path.to_owned())
    });
    Ok(paths.next().map(|git_dir| Place { git_dir, top: paths.next() }))
}

#[cfg(test)]
#[path = "host_git_caller_tests.rs"]
mod tests;
