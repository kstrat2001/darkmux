//! What a mission's teardown may delete: only what is provably the mission's own. git decides whether a worktree is
//! clean enough to go; darkmux adds the commits git does not look for. Why: #3743.

use crate::coder_phase::{checked_out_branch, worktree_admin_dir};
use darkmux_types::host_git::HostGit;
use darkmux_types::style;
use darkmux_types::user_files::escape_text;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What stands at the path the mission recorded for its worktree.
#[derive(Debug, PartialEq)]
pub(crate) enum AtPath {
    Nothing,
    /// `git_replaced`: the folder git made, whose `.git` a run replaced. Why: #3457.
    Ours { admin: PathBuf, git_replaced: bool },
    NotOurs(String),
}

pub(crate) fn what_is_at(root: &Path, wt: &Path) -> AtPath {
    if let Some(not_a_folder) = not_a_folder(wt) {
        return not_a_folder;
    }
    match worktree_admin_dir(root, wt) {
        Ok(admin) if points_at(wt, &admin) => AtPath::Ours { admin, git_replaced: false },
        Ok(admin) if git_made_folder(wt, &admin) => AtPath::Ours { admin, git_replaced: true },
        Ok(_) => AtPath::NotOurs("the folder there now is not the one git made for this mission".to_string()),
        Err(e) => AtPath::NotOurs(format!("{e:#}")),
    }
}

fn not_a_folder(wt: &Path) -> Option<AtPath> {
    match std::fs::symlink_metadata(wt) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(AtPath::Nothing),
        Err(e) => Some(AtPath::NotOurs(format!("it cannot be read: {e}"))),
        Ok(m) if !m.is_dir() => Some(AtPath::NotOurs("it is a link or a file, not the folder git made".to_string())),
        Ok(_) => None,
    }
}

/// Whether `wt/.git` is a file that names `admin`.
fn points_at(wt: &Path, admin: &Path) -> bool {
    let dot_git = wt.join(".git");
    if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let text = std::fs::read_to_string(&dot_git).unwrap_or_default();
    let named = text.trim_end_matches(['\n', '\r']).strip_prefix("gitdir: ").map(|p| wt.join(p));
    named.and_then(|p| p.canonicalize().ok()).is_some_and(|p| admin.canonicalize().is_ok_and(|a| a == p))
}

/// git makes `admin`, then the folder, then `admin/commondir`: a folder born outside that span is another one, and
/// one whose birth cannot be read is not provably ours. A run cannot replace the folder itself. Why: #3457.
fn git_made_folder(wt: &Path, admin: &Path) -> bool {
    let at = |p: &Path, read: fn(&Metadata) -> std::io::Result<SystemTime>| read(&std::fs::metadata(p).ok()?).ok();
    let (start, end) = (at(admin, Metadata::created), at(&admin.join("commondir"), Metadata::modified));
    let born = at(wt, Metadata::created);
    matches!((start, born, end), (Some(start), Some(born), Some(end)) if start <= born && born <= end)
}

/// The full sha a local branch points at.
fn branch_tip(git: &HostGit, branch: &str) -> Option<String> {
    git.stdout(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
}

/// Whether the mission made this branch: its worktree has it checked out, or its first reflog entry falls in `made`,
/// the seconds the worktree step ran. A branch made again under the same name starts a new reflog.
pub(crate) fn mission_made_branch(root: &Path, branch: &str, admin: Option<&Path>, made: Option<(u64, u64)>) -> bool {
    if admin.and_then(|a| checked_out_branch(root, a)).as_deref() == Some(branch) {
        return true;
    }
    let first = branch_first_logged(root, branch);
    made.zip(first).is_some_and(|((from, to), first)| from <= first && first <= to)
}

fn branch_first_logged(root: &Path, branch: &str) -> Option<u64> {
    let full = format!("refs/heads/{branch}");
    let log = HostGit::trusted(root).stdout(&["reflog", "show", "--date=unix", "--format=%gd", &full])?;
    log.lines().last()?.rsplit_once("@{")?.1.strip_suffix('}')?.parse().ok()
}

/// `git <args>`: its trimmed output, or what it said when it failed.
fn ask(git: &HostGit, args: &[&str]) -> Result<String, String> {
    let out = git.output(args).map_err(|e| e.to_string())?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string()),
        false => Err(escape_text(&String::from_utf8_lossy(&out.stderr).trim().replace('\n', " "))),
    }
}

/// Names the commits only `tip` and `except`, the branch that would go with it, reach; a check git fails counts.
/// Refs compare without case, since a Mac finds a renamed branch under its old name.
pub(crate) fn commits_only_here(git: &HostGit, tip: &str, except: Option<&str>) -> Option<String> {
    let except = except.map(|b| format!("refs/heads/{b}").to_lowercase());
    let commit = format!("{tip}^{{commit}}");
    let found = ask(git, &["rev-parse", "--verify", &commit]).and_then(|sha| {
        let holders = ask(git, &["for-each-ref", "--contains", &sha, "--format=%(refname)", "refs/heads", "refs/remotes"])?;
        Ok((!holders.lines().any(|r| Some(r.to_lowercase()) != except)).then_some(sha))
    });
    match found {
        Ok(sha) => sha.map(|sha| format!("commits up to {sha} that are on no remote and no other local branch")),
        Err(e) => Some(format!("commits git could not check ({e})")),
    }
}

/// Changed and untracked files, whatever the user's git config hides. A dirty submodule is not looked into, since
/// git would run in a folder the run wrote. Why: #3457.
fn uncommitted_files(worktree: &HostGit) -> Option<String> {
    match ask(&shows_every_file(worktree), &["status", "--porcelain"]).map(|out| out.lines().count()) {
        Ok(0) => None,
        Ok(1) => Some("1 uncommitted file".to_string()),
        Ok(n) => Some(format!("{n} uncommitted files")),
        Err(e) => Some(format!("uncommitted files git could not count ({e})")),
    }
}

fn shows_every_file(git: &HostGit) -> HostGit {
    git.clone().with_config(&["core.excludesFile=/dev/null", "status.showUntrackedFiles=all"])
}

/// What deleting this worktree and `branch` would lose.
pub(crate) fn what_it_holds(worktree: &HostGit, branch: Option<&str>, git_replaced: bool) -> Vec<String> {
    let on_branch = branch.filter(|b| branch_tip(worktree, b).is_some()).map(|b| format!("refs/heads/{b}"));
    let mut found = vec![uncommitted_files(worktree), commits_only_here(worktree, "HEAD", branch)];
    found.extend(on_branch.map(|tip| commits_only_here(worktree, &tip, branch)));
    found.push(git_replaced.then(|| "a .git that replaced its own, with any commits in it".to_string()));
    let mut found: Vec<String> = found.into_iter().flatten().collect();
    found.dedup();
    found
}

/// Files git does not report: ignored ones, and ones marked assume-unchanged or skip-worktree. They never keep a
/// worktree; the teardown names them.
pub(crate) fn files_git_skips(worktree: &HostGit) -> Option<String> {
    let git = shows_every_file(worktree);
    let list = |args: &[&str]| ask(&git, args).unwrap_or_default();
    let ignored = list(&["ls-files", "--others", "--ignored", "--exclude-standard", "--directory"]);
    let ignored: Vec<&str> = ignored.lines().collect();
    let tracked = list(&["ls-files", "-v"]);
    let marked: Vec<&str> = tracked
        .lines()
        .filter(|l| l.starts_with(|c: char| c == 'S' || c.is_ascii_lowercase()))
        .filter_map(|l| l.get(2..))
        .filter(|f| worktree.dir().join(f).exists())
        .collect();
    let parts: Vec<String> =
        [named("ignored", &ignored), named("marked assume-unchanged or skip-worktree", &marked)].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(", and "))
}

const NAMED_AT_MOST: usize = 3;

fn named(what: &str, files: &[&str]) -> Option<String> {
    let shown: Vec<String> = files.iter().take(NAMED_AT_MOST).map(|f| escape_text(f)).collect();
    let more = if files.len() > NAMED_AT_MOST { ", ..." } else { "" };
    (!files.is_empty()).then(|| format!("{} {what} ({}{more})", files.len(), shown.join(", ")))
}

/// `path` as one word of a command to paste.
pub(crate) fn shell_word(path: &Path) -> String {
    darkmux_types::shell::quote(&path.to_string_lossy())
}

/// The command that deletes a kept worktree and its branch whatever they hold, to paste. git refuses a worktree whose
/// `.git` was replaced, but not one whose folder is gone; the second `--force` is for a locked one.
pub(crate) fn delete_command(root: &Path, wt: &Path, branch: Option<&str>, git_replaced: bool) -> String {
    let (root, wt) = (shell_word(root), shell_word(wt));
    let folder = if git_replaced { format!("rm -rf {wt} && ") } else { String::new() };
    let branch = branch.map_or(String::new(), |b| format!(" && git -C {root} branch -D {}", shell_word(Path::new(b))));
    format!("{folder}git -C {root} worktree remove --force --force {wt}{branch}")
}

/// Without `force`, git refuses a worktree with changed or untracked files, or a submodule. `Err` is what git said.
pub(crate) fn remove_worktree(root: &Path, wt: &Path, force: bool) -> Result<(), String> {
    let mut args = vec!["worktree", "remove"];
    args.extend(force.then_some("--force"));
    let wt = wt.to_string_lossy();
    args.push(&wt);
    ask(&shows_every_file(&HostGit::trusted(root)), &args).map(|_| ())
}

/// Deletes the mission's branch, or says why it stays. `by_request`: the operator aborted a phase that was open.
pub(crate) fn settle_branch(root: &Path, branch: &str, ours: bool, by_request: bool) {
    let delete = format!("git -C {} branch -D {}", shell_word(root), shell_word(Path::new(branch)));
    let git = HostGit::trusted(root);
    let Some(tip) = branch_tip(&git, branch) else {
        return println!("{}", style::dim(&format!("branch {branch} is already gone")));
    };
    let only_copy = commits_only_here(&git, &format!("refs/heads/{branch}"), Some(branch)).is_some();
    if !ours {
        return kept_branch(branch, &tip, "darkmux cannot tell whether this mission made it", &delete);
    }
    if only_copy && !by_request {
        return kept_branch(branch, &tip, "it has commits that are on no remote and no other local branch", &delete);
    }
    match ask(&git, &["branch", "-D", branch]) {
        Ok(_) => {
            let lost = if only_copy { ", with commits that were nowhere else" } else { "" };
            println!("{}", style::success(&format!("✓ deleted branch {branch} (its tip was {tip}{lost})")));
        }
        Err(e) => {
            let why = format!("git says: {e}. A worktree that is gone for good needs `git -C {} worktree prune` first", shell_word(root));
            kept_branch(branch, &tip, &why, &delete)
        }
    }
}

fn kept_branch(branch: &str, tip: &str, why: &str, delete: &str) {
    eprintln!("{}", style::warn(&format!("kept branch {branch} at {tip}: {why}. If nothing needs it: `{delete}`")));
}

#[cfg(test)]
#[path = "phase_teardown_tests.rs"]
mod tests;
