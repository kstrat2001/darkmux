//! What removing a workspace would lose. Whatever git cannot read is a refusal, never "nothing". Why: #3721.

use std::path::Path;

use crate::client_git::{self, WorkCopy};
use crate::client_workspace::{template_commit_of, Coded, WorkspaceKind};
use darkmux_types::client_code::ClientCode;

/// Refused while a commit would go with the workspace. Why: #3536, #3721.
pub(crate) fn refuse_unsaved(base: &Path, name: &str, kind: WorkspaceKind, wc: &WorkCopy) -> Result<(), Coded> {
    match unsaved_at(base, name, kind, wc).map_err(|e| unreadable(name, "commits", &e))? {
        None => Ok(()),
        Some(at) => Err(Coded::new(
            ClientCode::UnsavedCommits,
            format!(
                "workspace {name} holds commits that are nowhere else (on {}; its {} would go with it); save them \
                 (a PR, a backup), then remove it with force",
                darkmux_platform::display_safe(&at),
                if kind == WorkspaceKind::Template { "project's history" } else { "branch" }
            ),
        )),
    }
}

fn unreadable(name: &str, what: &str, why: &str) -> Coded {
    Coded::new(
        ClientCode::Conflict,
        format!(
            "could not read what {what} workspace {name} holds, so it was not removed: {}. Save what you need from it, \
             then remove it with force",
            darkmux_platform::display_safe(why)
        ),
    )
}

/// git's output, or what it complained of: a warning (a broken ref it skipped) counts as unread.
fn read(wc: &WorkCopy, args: &[&str]) -> Result<String, String> {
    let out = client_git::run_or_why(wc, None, args)?;
    match String::from_utf8_lossy(&out.stderr).trim() {
        "" => Ok(String::from_utf8_lossy(&out.stdout).trim().to_string()),
        warned => Err(warned.to_string()),
    }
}

/// Where a commit is that nothing else holds. A tag alone is not looked at: one off every branch is usually the
/// remote's own, and nothing here tells them apart.
fn unsaved_at(base: &Path, name: &str, kind: WorkspaceKind, wc: &WorkCopy) -> Result<Option<String>, String> {
    if holds_no_commit(wc)? {
        return Ok(None);
    }
    let first = template_commit_of(base, name);
    match kind {
        WorkspaceKind::Clone => head_or_ref_not_in(wc, &["--remotes"]),
        WorkspaceKind::Template => head_or_ref_not_in(wc, &first.as_deref().into_iter().collect::<Vec<_>>()),
        // Its branches and stash are the owner's checkout's, and stay there.
        WorkspaceKind::Worktree => head_not_in(wc, &["--branches", "--tags", "--remotes"]),
    }
}

fn head_not_in(wc: &WorkCopy, elsewhere: &[&str]) -> Result<Option<String>, String> {
    if is_held(wc, "HEAD", elsewhere)? {
        return Ok(None);
    }
    let on = client_git::line(wc, &["branch", "--show-current"]).filter(|b| !b.is_empty());
    Ok(Some(on.unwrap_or_else(|| "no branch".to_string())))
}

fn head_or_ref_not_in(wc: &WorkCopy, elsewhere: &[&str]) -> Result<Option<String>, String> {
    if let Some(on) = head_not_in(wc, elsewhere)? {
        return Ok(Some(on));
    }
    for at in read(wc, &["for-each-ref", "--format=%(refname)", "refs/heads/", "refs/stash"])?.lines() {
        if !is_held(wc, at, elsewhere)? && !adds_nothing(wc, at) {
            return Ok(Some(at.trim_start_matches("refs/heads/").trim_start_matches("refs/").to_string()));
        }
    }
    Ok(None)
}

fn is_held(wc: &WorkCopy, at: &str, elsewhere: &[&str]) -> Result<bool, String> {
    let mut args = vec!["rev-list", "--max-count=1", at, "--not"];
    args.extend(elsewhere);
    read(wc, &args).map(|loose| loose.is_empty())
}

/// Joining it into `HEAD` changes no file: what `new_task` leaves behind, carried or squash-merged. Why: #3718.
fn adds_nothing(wc: &WorkCopy, at: &str) -> bool {
    let joined = client_git::line(wc, &["merge-tree", "--write-tree", "HEAD", at]);
    at != "refs/stash" && joined.is_some() && joined == client_git::line(wc, &["rev-parse", "HEAD^{tree}"])
}

/// A clone of an empty repository. A `HEAD` that cannot be read beside commits is damage, not that.
fn holds_no_commit(wc: &WorkCopy) -> Result<bool, String> {
    if client_git::line(wc, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).is_some() {
        return Ok(false);
    }
    let kinds = read(wc, &["cat-file", "--batch-all-objects", "--batch-check=%(objecttype)"])?;
    match kinds.lines().any(|k| k == "commit") {
        true => Err("its HEAD names no commit git can read".to_string()),
        false => Ok(true),
    }
}
