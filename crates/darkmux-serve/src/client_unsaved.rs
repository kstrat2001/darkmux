//! What removing a workspace would lose. Whatever git cannot read is a refusal, never "nothing". Why: #3721.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::client_git::{self, WorkCopy};
use crate::client_workspace::{template_commit_of, Coded, WorkspaceKind};
use darkmux_types::client_code::ClientCode;

/// Refused while a commit, or work in no commit yet, would go with the workspace. Why: #3536, #3721.
pub(crate) fn refuse_loss(base: &Path, name: &str, kind: WorkspaceKind, wc: &WorkCopy) -> Result<(), Coded> {
    let commits = unsaved_at(base, name, kind, wc).map_err(|e| unreadable(name, "commits", &e))?;
    let files = uncommitted(base, name, wc).map_err(|e| unreadable(name, "uncommitted work", &e))?;
    match (commits, files.is_empty()) {
        (None, true) => Ok(()),
        (None, false) => Err(Coded::new(
            ClientCode::Dirty,
            format!(
                "workspace {name} holds uncommitted work that would go with it: {}; save it (commit it, or copy it \
                 out), then remove it with force",
                counted(&files)
            ),
        )),
        (Some(at), clean) => Err(Coded::new(
            ClientCode::UnsavedCommits,
            format!(
                "workspace {name} holds commits that are nowhere else (on {}; its {} would go with it){}; save them \
                 (a PR, a backup), then remove it with force",
                darkmux_platform::display_safe(&at),
                if kind == WorkspaceKind::Template { "project's history" } else { "branch" },
                if clean { String::new() } else { format!(", and uncommitted work: {}", counted(&files)) }
            ),
        )),
    }
}

/// How many, and the first few names, which a run or a remote may have chosen.
fn counted(files: &[String]) -> String {
    const NAMED: usize = 3;
    let named: Vec<String> =
        files.iter().take(NAMED).map(|f| darkmux_fleet::truncate_chars(&darkmux_platform::display_safe(f), 80)).collect();
    let more = match files.len().saturating_sub(NAMED) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!("{} file{} ({}{more})", files.len(), if files.len() == 1 { "" } else { "s" }, named.join(", "))
}

/// Changed and untracked files, but for ignored ones and an env file a preview copied in that is as it was written.
fn uncommitted(base: &Path, name: &str, wc: &WorkCopy) -> Result<Vec<String>, String> {
    check_submodules(wc)?;
    let listed = read_exactly(wc, &["status", "--porcelain=v1", "-z", "--no-renames", "--untracked-files=all"])?;
    let copied = copied_in(base, name);
    let ours = |entry: &str| {
        let path = entry.strip_prefix("?? ").unwrap_or_default();
        copied.get(path).is_some_and(|hash| hash_at(&wc.work_tree, path).as_ref() == Some(hash))
    };
    // Each entry is two letters, a space and the path.
    Ok(listed.split('\0').filter(|e| !e.is_empty() && !ours(e)).map(|e| e.get(3..).unwrap_or(e).to_string()).collect())
}

/// No git runs inside a submodule (a run may have written its config), so one with files in it is unread. Why: #3496.
fn check_submodules(wc: &WorkCopy) -> Result<(), String> {
    let tracked = read_exactly(wc, &["ls-files", "-s", "-z"])?;
    let mut links = tracked.split('\0').filter_map(|e| e.strip_prefix("160000 ")?.split_once('\t').map(|(_, path)| path));
    match links.find(|path| holds_files(&wc.work_tree.join(path))) {
        Some(path) => Err(format!("darkmux does not look inside the submodule {path}")),
        None => Ok(()),
    }
}

/// One it cannot list counts as holding some.
fn holds_files(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_some(),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn copied_record(base: &Path, name: &str) -> PathBuf {
    base.join(format!(".{name}.copied"))
}

/// That darkmux itself wrote `rel` in the workspace, and what. One it cannot record is taken for the owner's work, so a
/// removal asks. Kept beside the workspace, where no run can write. Why: #3721.
pub(crate) fn record_copied(workdir: &Path, rel: &str, hash: &str) {
    let (Some(base), Some(name)) = (workdir.parent(), workdir.file_name().and_then(|n| n.to_str())) else { return };
    let mut copied = copied_in(base, name);
    copied.insert(rel.to_string(), hash.to_string());
    if let Err(e) = write_copied(base, name, &copied) {
        eprintln!("darkmux client serve: workspace {name}: recording that darkmux copied {rel} in: {e}");
    }
}

fn write_copied(base: &Path, name: &str, copied: &BTreeMap<String, String>) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    forget_copied(base, name);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(copied_record(base, name))?;
    file.write_all(&serde_json::to_vec(copied)?)
}

pub(crate) fn forget_copied(base: &Path, name: &str) {
    let _ = std::fs::remove_file(copied_record(base, name));
}

/// A link is no record, nor is one that does not read.
fn copied_in(base: &Path, name: &str) -> BTreeMap<String, String> {
    let path = copied_record(base, name);
    let plain = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file());
    let text = plain.then(|| std::fs::read(&path).ok()).flatten();
    text.and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default()
}

/// Reached without following a link: a run may have swapped the file for one.
fn hash_at(work_tree: &Path, rel: &str) -> Option<String> {
    let (file, _) = crate::client_preview::at::open_regular(work_tree, rel).ok()?;
    let mut hash = blake3::Hasher::new();
    hash.update_reader(file).ok()?;
    Some(hash.finalize().to_hex().to_string())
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

fn read(wc: &WorkCopy, args: &[&str]) -> Result<String, String> {
    read_exactly(wc, args).map(|text| text.trim().to_string())
}

/// git's output, or what it complained of: a warning (a ref or a folder it skipped) counts as unread.
fn read_exactly(wc: &WorkCopy, args: &[&str]) -> Result<String, String> {
    let out = client_git::run_or_why(wc, None, args)?;
    match String::from_utf8_lossy(&out.stderr).trim() {
        "" => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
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
