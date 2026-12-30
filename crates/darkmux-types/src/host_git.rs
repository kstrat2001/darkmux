//! The one way darkmux runs `git` on the host, where a run may have written the `.git` it reads:
//! `trusted`, `run_written` (explicit `--git-dir`) and `held_git_dir`. Why: #3457; limits: #3463.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// The `-c` settings every host git call carries, each switching off a setting that runs a command
/// or makes git read a repository the run wrote.
pub const HARDENING_CONFIG: [&str; 10] = [
    "core.fsmonitor=false",
    "core.hooksPath=/dev/null",
    "commit.gpgsign=false",
    "log.showSignature=false",
    "core.sshCommand=ssh",
    "credential.helper=",
    "diff.ignoreSubmodules=dirty",
    "diff.submodule=short",
    "status.submoduleSummary=false",
    "submodule.recurse=false",
];

/// After a diff-rendering subcommand: no textconv or external diff driver runs.
pub const DIFF_SAFETY: [&str; 2] = ["--no-textconv", "--no-ext-diff"];

/// After `status` and every diff-rendering subcommand: no child git inside a submodule, which drops
/// the `-c` settings; on the command line it beats a run-written `.gitmodules`.
pub const IGNORE_SUBMODULES: &str = "--ignore-submodules=dirty";

/// The subcommands that render a diff: they take both [`DIFF_SAFETY`] and
/// [`IGNORE_SUBMODULES`].
const DIFF_FAMILY: [&str; 7] = ["diff", "diff-index", "diff-files", "diff-tree", "log", "show", "format-patch"];

/// The inherited variables that say which repository git works in and how it reads it, as a git hook or alias exports
/// them; each beats the working directory. `git rev-parse --local-env-vars` lists git's own.
pub const REPOSITORY_ENV: [&str; 16] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_SHALLOW_FILE",
    "GIT_GRAFT_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_QUARANTINE_PATH",
    "GIT_INTERNAL_SUPER_PREFIX",
];

/// The inherited variables a [`HostGit`] call removes besides [`REPOSITORY_ENV`]: they add config or name a program.
/// `GIT_CONFIG_GLOBAL` is kept: it is the operator's own config.
const PROGRAM_ENV: [&str; 7] = [
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_EXTERNAL_DIFF",
    "GIT_SSH_COMMAND",
    "GIT_SSH",
    "GIT_ASKPASS",
    "GIT_EXEC_PATH",
];

/// `git` for a clone or fetch, which needs the operator's credential helpers, ssh command and askpass. It carries none
/// of [`HostGit`]'s hardening, so `tests/host_git_conformance.rs` names each caller. Why: #3457.
pub fn operator_git() -> Command {
    let mut cmd = Command::new("git");
    forget_inherited_repository(&mut cmd);
    cmd
}

/// A git hook's or alias's [`REPOSITORY_ENV`] does not reach `cmd`; one `cmd` sets or removes itself stays as it is.
/// For a command given a directory that may be the hook's own, use [`work_in`]. Why: #3457.
pub fn forget_inherited_repository(cmd: &mut Command) {
    let own: Vec<OsString> = cmd.get_envs().map(|(name, _)| name.to_owned()).collect();
    for var in REPOSITORY_ENV.iter().filter(|var| own.iter().all(|name| name != *var)) {
        cmd.env_remove(var);
    }
}

#[path = "host_git_caller.rs"]
mod caller;
pub use caller::work_in;

/// Where a [`HostGit`] runs, and what git may discover there.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Repo {
    /// A checkout the operator owns: git discovers `.git` from `dir`.
    Trusted { dir: PathBuf },
    /// A work tree a run wrote: git is told the git dir, never discovers it.
    RunWritten { git_dir: PathBuf, work_tree: PathBuf },
    /// A git dir darkmux holds, asked about without any work tree.
    HeldGitDir { git_dir: PathBuf },
}

/// A host git invocation target. See the module doc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostGit {
    repo: Repo,
    /// More `-c` settings a caller adds after [`HARDENING_CONFIG`].
    extra_config: Vec<String>,
}

impl HostGit {
    /// A checkout the operator owns. git runs with `dir` as its working
    /// directory and finds the repository from there.
    pub fn trusted(dir: impl Into<PathBuf>) -> Self {
        Self { repo: Repo::Trusted { dir: dir.into() }, extra_config: Vec::new() }
    }

    /// `git_dir` must be held independently of the work tree, never read out of it.
    pub fn run_written(git_dir: impl Into<PathBuf>, work_tree: impl Into<PathBuf>) -> Self {
        Self { repo: Repo::RunWritten { git_dir: git_dir.into(), work_tree: work_tree.into() }, extra_config: Vec::new() }
    }

    /// A git dir darkmux holds, asked about with no work tree at all.
    pub fn held_git_dir(git_dir: impl Into<PathBuf>) -> Self {
        Self { repo: Repo::HeldGitDir { git_dir: git_dir.into() }, extra_config: Vec::new() }
    }

    /// Adds `-c` settings after [`HARDENING_CONFIG`], for a caller with its
    /// own (a later setting wins over an earlier one for the same key).
    pub fn with_config(mut self, settings: &[&str]) -> Self {
        self.extra_config.extend(settings.iter().map(|s| s.to_string()));
        self
    }

    /// The directory git runs in: the trusted checkout, or the run's work
    /// tree.
    pub fn dir(&self) -> &Path {
        match &self.repo {
            Repo::Trusted { dir } => dir,
            Repo::RunWritten { work_tree, .. } => work_tree,
            Repo::HeldGitDir { git_dir } => git_dir,
        }
    }

    /// Building it runs one `git config` read. The caller must not add a `current_dir` or `-C`.
    pub fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        self.command_with_drivers(args, &self.repo_filter_drivers())
    }

    /// [`HostGit::command`] with the filter drivers read by the caller, under its own deadline. Why: #3236.
    pub fn command_with_drivers<S: AsRef<OsStr>>(&self, args: &[S], drivers: &[String]) -> Command {
        let mut cmd = self.base();
        neutralize_filters(&mut cmd, drivers);
        let args: Vec<&OsStr> = args.iter().map(AsRef::as_ref).collect();
        let at = subcommand_end(&args);
        cmd.args(&args[..at]);
        cmd.args(subcommand_flags(&args[..at]));
        cmd.args(&args[at..]);
        cmd
    }

    /// Run `git <args>` and collect its output.
    pub fn output<S: AsRef<OsStr>>(&self, args: &[S]) -> std::io::Result<Output> {
        self.command(args).output()
    }

    /// Trimmed stdout of `git <args>` when it ran and succeeded; `None`
    /// otherwise.
    pub fn stdout<S: AsRef<OsStr>>(&self, args: &[S]) -> Option<String> {
        let out = self.output(args).ok()?;
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// `git` with the env, the hardening `-c` settings and the mode's
    /// location, before any subcommand.
    fn base(&self) -> Command {
        let mut cmd = operator_git();
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        // (#3460 review) A `refs/replace/<oid>` planted in a repository would
        // change what every object read returns.
        cmd.env("GIT_NO_REPLACE_OBJECTS", "1");
        for var in PROGRAM_ENV {
            cmd.env_remove(var);
        }
        for setting in HARDENING_CONFIG {
            cmd.arg("-c").arg(setting);
        }
        for setting in &self.extra_config {
            cmd.arg("-c").arg(setting);
        }
        match &self.repo {
            Repo::Trusted { dir } => {
                cmd.current_dir(dir);
            }
            Repo::RunWritten { git_dir, work_tree } => {
                cmd.arg(prefixed("--git-dir=", git_dir));
                cmd.arg(prefixed("--work-tree=", work_tree));
                cmd.current_dir(work_tree);
            }
            Repo::HeldGitDir { git_dir } => {
                cmd.arg(prefixed("--git-dir=", git_dir));
                cmd.current_dir(git_dir);
            }
        }
        cmd
    }

    /// Filter drivers any config but the operator's global one defines. A failed read is empty.
    pub fn repo_filter_drivers(&self) -> Vec<String> {
        match self.filter_drivers_command().output() {
            Ok(o) if o.status.success() => repo_defined_drivers(&o.stdout),
            _ => Vec::new(),
        }
    }

    /// The `git config` read alone, for a caller that bounds it; exit 1 means no driver.
    pub fn filter_drivers_command(&self) -> Command {
        let mut cmd = self.base();
        cmd.args(["config", "-z", "--show-scope", "--get-regexp", "^filter\\."]);
        cmd
    }
}

/// The driver names a successful [`HostGit::filter_drivers_command`] printed.
pub fn filter_drivers_in(stdout: &[u8]) -> Vec<String> {
    repo_defined_drivers(stdout)
}

/// Entries are `<scope> NUL <key> LF <value> NUL`; drivers whose every key is global are left out.
fn repo_defined_drivers(raw: &[u8]) -> Vec<String> {
    let fields: Vec<&[u8]> = raw.split(|b| *b == 0).collect();
    let mut names: Vec<String> = Vec::new();
    for pair in fields.chunks_exact(2) {
        if pair[0] == b"global" {
            continue;
        }
        let key = pair[1].split(|b| *b == b'\n').next().unwrap_or_default();
        let key = String::from_utf8_lossy(key);
        let Some(name) = key.strip_prefix("filter.").and_then(|k| k.rsplit_once('.')).map(|(n, _)| n) else {
            continue;
        };
        if !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Pass every driver in `names` empty, through `GIT_CONFIG_COUNT` (exact for
/// any name, unlike `-c`, which splits at the first `=`).
fn neutralize_filters(cmd: &mut Command, names: &[String]) {
    if names.is_empty() {
        return;
    }
    let mut i = 0usize;
    for name in names {
        for (key, value) in [("clean", ""), ("smudge", ""), ("process", ""), ("required", "false")] {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), format!("filter.{name}.{key}"));
            cmd.env(format!("GIT_CONFIG_VALUE_{i}"), value);
            i += 1;
        }
    }
    cmd.env("GIT_CONFIG_COUNT", i.to_string());
}

/// git's global options that take their value as the next argument.
const GLOBAL_OPTIONS_WITH_VALUE: [&str; 7] =
    ["-c", "-C", "--git-dir", "--work-tree", "--namespace", "--config-env", "--attr-source"];

/// Past any leading global options; `args.len()` when there is no subcommand.
fn subcommand_at<S: AsRef<OsStr>>(args: &[S]) -> usize {
    let mut i = 0;
    while let Some(a) = args.get(i).and_then(|a| a.as_ref().to_str()) {
        if GLOBAL_OPTIONS_WITH_VALUE.contains(&a) {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            return i;
        }
    }
    args.len()
}

/// The git subcommand `args` run, past any leading global options.
pub fn subcommand_of<'a>(args: &[&'a str]) -> Option<&'a str> {
    args.get(subcommand_at(args)).copied()
}

/// The index just past the subcommand (past `show` in `stash show`), so a
/// flag lands where that subcommand reads it.
fn subcommand_end(args: &[&OsStr]) -> usize {
    let at = subcommand_at(args);
    match (args.get(at).and_then(|a| a.to_str()), args.get(at + 1).and_then(|a| a.to_str())) {
        (None, _) => args.len(),
        (Some("stash"), Some("show")) => at + 2,
        _ => at + 1,
    }
}

/// The flags the subcommand that ends `head` takes: both for a diff renderer (and `stash show`),
/// [`DIFF_SAFETY`] for `blame`, [`IGNORE_SUBMODULES`] for `status`.
fn subcommand_flags(head: &[&OsStr]) -> Vec<&'static str> {
    let sub = head.last().and_then(|a| a.to_str()).unwrap_or_default();
    match sub {
        _ if DIFF_FAMILY.contains(&sub) => vec![DIFF_SAFETY[0], DIFF_SAFETY[1], IGNORE_SUBMODULES],
        "blame" => DIFF_SAFETY.to_vec(),
        "status" => vec![IGNORE_SUBMODULES],
        _ => Vec::new(),
    }
}

fn prefixed(flag: &str, path: &Path) -> OsString {
    let mut s = OsString::from(flag);
    s.push(path.as_os_str());
    s
}

/// (#3457) The run's side, for host-git tests in every crate: a worktree
/// whose `.git` was replaced by a directory that runs marker commands.
#[cfg(any(test, feature = "test-support"))]
#[path = "host_git_fixture.rs"]
pub mod fixture;

#[cfg(test)]
#[path = "host_git_tests.rs"]
mod tests;
