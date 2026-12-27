//! What a mission's teardown may delete: only what is provably the mission's own, and never the only copy of
//! something. What cannot be told is kept, and named. Why: #3743.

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
    match std::fs::symlink_metadata(wt) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return AtPath::Nothing,
        Err(e) => return AtPath::NotOurs(format!("it cannot be read: {e}")),
        Ok(m) if !m.is_dir() => return AtPath::NotOurs("it is a link or a file, not the folder git made".to_string()),
        Ok(_) => {}
    }
    let admin = match worktree_admin_dir(root, wt) {
        Ok(admin) => admin,
        Err(e) => return AtPath::NotOurs(format!("{e:#}")),
    };
    if points_at(wt, &admin) {
        return AtPath::Ours { admin, git_replaced: false };
    }
    match git_made_folder(wt, &admin) {
        true => AtPath::Ours { admin, git_replaced: true },
        false => AtPath::NotOurs("the folder there now is not the one git made for this mission".to_string()),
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
pub(crate) fn branch_tip(root: &Path, branch: &str) -> Option<String> {
    HostGit::trusted(root).stdout(&["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")])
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

/// Whether `tip` has a commit that no remote-tracking branch and no local branch but `except` reaches.
fn only_here(git: &HostGit, tip: &str, except: Option<&str>) -> Result<bool, String> {
    let except = except.map(|b| format!("--exclude={b}"));
    let mut args = vec!["rev-list", "--max-count=1", tip, "--not", "--remotes"];
    args.extend(except.as_deref());
    args.push("--branches");
    ask(git, &args).map(|found| !found.is_empty())
}

/// A git error counts as holding the only copy.
pub(crate) fn branch_is_only_copy(root: &Path, branch: &str) -> bool {
    only_here(&HostGit::trusted(root), &format!("refs/heads/{branch}"), Some(branch)).unwrap_or(true)
}

/// Changed and untracked files, whatever the user's git config hides. A dirty submodule is not looked into, since
/// git would run in a folder the run wrote. Why: #3457.
fn uncommitted_files(worktree: &HostGit) -> Result<usize, String> {
    let git = shows_every_file(worktree);
    ask(&git, &["status", "--porcelain", "--untracked-files=all"]).map(|out| out.lines().count())
}

fn shows_every_file(worktree: &HostGit) -> HostGit {
    worktree.clone().with_config(&["core.excludesFile=/dev/null"])
}

/// Why this worktree must be kept: what in it is nowhere else, or what could not be checked. `None` when nothing is.
/// `branch` is the one that goes with it.
pub(crate) fn work_found_nowhere_else(worktree: &HostGit, admin: &Path, branch: Option<&str>) -> Option<String> {
    if admin.join("modules").exists() {
        return Some("it has a submodule checked out, which darkmux does not look into".to_string());
    }
    match (uncommitted_files(worktree), only_here(worktree, "HEAD", branch)) {
        (Err(e), _) | (_, Err(e)) => Some(format!("git could not say whether it holds unsaved work ({e})")),
        (Ok(0), Ok(false)) => None,
        (Ok(0), Ok(true)) => Some("it has commits that are on no remote and no other local branch".to_string()),
        (Ok(n), _) => Some(format!("it has {n} uncommitted {}", if n == 1 { "file" } else { "files" })),
    }
}

/// What deleting a worktree by request loses, for the line that says it was deleted.
pub(crate) fn what_is_lost(worktree: &HostGit, branch: Option<&str>) -> String {
    let files = match uncommitted_files(worktree) {
        Ok(n) => format!("{n} uncommitted {} lost", if n == 1 { "file" } else { "files" }),
        Err(e) => format!("its uncommitted files could not be counted: {e}"),
    };
    let head = ask(worktree, &["rev-parse", "HEAD"]).ok();
    let on_branch = branch.and_then(|b| ask(worktree, &["rev-parse", &format!("refs/heads/{b}")]).ok());
    match head.filter(|h| Some(h) != on_branch.as_ref()) {
        Some(head) => format!("{files}; it was at commit {head}"),
        None => files,
    }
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
    let text = path.display().to_string();
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@:,".contains(c);
    match !text.is_empty() && text.chars().all(plain) {
        true => text,
        false => darkmux_sandbox::seatbelt::sh_quote(&text),
    }
}

/// `git worktree remove` of a worktree proven ours; `what_is_lost` goes in the line that reports it.
pub(crate) fn remove_worktree(root: &Path, wt: &Path, lost: Option<&str>, skipped: Option<&str>) -> bool {
    match ask(&HostGit::trusted(root), &["worktree", "remove", "--force", &wt.to_string_lossy()]) {
        Ok(_) => {
            let lost = lost.map_or(String::new(), |l| format!(" ({l})"));
            println!("{}", style::success(&format!("✓ removed worktree {}{lost}", wt.display())));
            if let Some(skipped) = skipped {
                println!("{}", style::dim(&format!("  it also held files git does not report: {skipped}")));
            }
            true
        }
        Err(e) => {
            eprintln!("{}", style::warn(&format!("kept worktree {} and its branch: git says: {e}", wt.display())));
            false
        }
    }
}

/// Deletes the mission's branch, or says why it stays. `by_request`: the operator aborted a phase that was open.
pub(crate) fn settle_branch(root: &Path, branch: &str, ours: bool, by_request: bool) {
    let delete = format!("git -C {} branch -D {}", shell_word(root), shell_word(Path::new(branch)));
    let Some(tip) = branch_tip(root, branch) else {
        return println!("{}", style::dim(&format!("branch {branch} is already gone")));
    };
    let only_copy = branch_is_only_copy(root, branch);
    if !ours {
        return kept_branch(branch, &tip, "darkmux cannot tell whether this mission made it", &delete);
    }
    if only_copy && !by_request {
        return kept_branch(branch, &tip, "it has commits that are on no remote and no other local branch", &delete);
    }
    match ask(&HostGit::trusted(root), &["branch", "-D", branch]) {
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
