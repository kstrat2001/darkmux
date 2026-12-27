//! What removing a workspace would lose. Whatever git cannot read is a refusal, never "nothing". Why: #3721.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::client_git::{self, WorkCopy};
use crate::client_workspace::{left_tips, template_commit_of, Coded, OnRemote, WorkspaceKind};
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

/// What a check looked at, cheap to compare again once the workspace's name is held. Why: #3721.
pub(crate) struct Seen {
    state: String,
    /// Every folder of the work tree, and when the look began: a file made, removed or renamed since changes its folder.
    folders: Vec<PathBuf>,
    since: SystemTime,
}

/// [`refuse_loss`], and what it saw: `None` when that cannot be compared later. The folders are listed beside git's own
/// look at them, which takes as long.
pub(crate) fn refuse_loss_seeing(base: &Path, name: &str, kind: WorkspaceKind, wc: &WorkCopy) -> Result<Option<Seen>, Coded> {
    // Early enough for a file system or a kernel that rounds a time down.
    let since = SystemTime::now() - Duration::from_secs(1);
    let state = state_of(base, name, wc);
    let (refused, folders) = std::thread::scope(|s| {
        let folders = s.spawn(|| folders_in(wc));
        (refuse_loss(base, name, kind, wc), folders.join())
    });
    refused?;
    let folders = folders.ok().and_then(Result::ok);
    Ok(state.zip(folders).map(|(state, folders)| Seen { state, folders, since }))
}

impl Seen {
    pub(crate) fn still_so(&self, base: &Path, name: &str, wc: &WorkCopy) -> bool {
        self.folders.iter().all(|dir| changed_at(dir).is_ok_and(|at| at < self.since))
            && state_of(base, name, wc).as_ref() == Some(&self.state)
    }
}

/// The commit, the branch and the tracked changes; every ref; darkmux's own records and the files it copied in.
fn state_of(base: &Path, name: &str, wc: &WorkCopy) -> Option<String> {
    let tracked = match has_no_folder(wc) {
        true => client_git::line(wc, &["rev-parse", "HEAD"]).unwrap_or_default(),
        false => read(wc, &["status", "--porcelain=v2", "--branch", "--untracked-files=no"]).ok()?,
    };
    let refs = read(wc, &["for-each-ref", "--format=%(objectname) %(refname)"]).ok()?;
    let copied: Vec<_> = copied_in(base, name).into_keys().map(|path| hash_at(&wc.work_tree, &path)).collect();
    let records = (crate::client_workspace::last_sent(base, name), left_tips(base, name), copied);
    Some(format!("{tracked}\n{refs}\n{records:?}"))
}

/// Links are not followed: git lists one as a file.
fn folders_in(wc: &WorkCopy) -> std::io::Result<Vec<PathBuf>> {
    let mut next = if has_no_folder(wc) { Vec::new() } else { vec![wc.work_tree.clone()] };
    let mut found = Vec::new();
    while let Some(dir) = next.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                next.push(entry.path());
            }
        }
        found.push(dir);
    }
    Ok(found)
}

/// Not the time of its last write, which a program can set back.
fn changed_at(dir: &Path) -> std::io::Result<SystemTime> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(dir)?;
    Ok(SystemTime::UNIX_EPOCH + Duration::new(m.ctime().max(0) as u64, m.ctime_nsec().max(0) as u32))
}

/// See [`crate::client_workspace::leftover`]: there are no files to look at.
fn has_no_folder(wc: &WorkCopy) -> bool {
    wc.work_tree == wc.git_dir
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
    if has_no_folder(wc) {
        return Ok(Vec::new());
    }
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
    if kind == WorkspaceKind::Worktree {
        // Its branches and stash are the owner's checkout's, and stay there.
        return head_not_in(wc, &["--branches", "--tags", "--remotes"]);
    }
    let left = left_tips(base, name);
    match template_commit_of(base, name).filter(|_| kind == WorkspaceKind::Template) {
        Some(first) => head_or_ref_not_in(wc, &[&first], &left),
        None => {
            let but = lost_copy(base, name, wc).map(|branch| format!("--exclude={branch}"));
            head_or_ref_not_in(wc, &but.as_deref().into_iter().chain(["--remotes"]).collect::<Vec<_>>(), &left)
        }
    }
}

/// `origin/<branch>` once the remote has dropped that branch and main does not hold its changes: git keeps the
/// tracking ref, but there is no copy behind it. Why: #3721.
pub(crate) fn lost_copy(base: &Path, name: &str, wc: &WorkCopy) -> Option<String> {
    let (branch, head, on) = crate::client_workspace::last_sent(base, name)?;
    let tracked = client_git::line(wc, &["rev-parse", "--verify", "--quiet", &format!("refs/remotes/origin/{branch}")]);
    (on == OnRemote::Gone && tracked.as_ref() == Some(&head) && !main_holds(wc, &head)).then(|| format!("origin/{branch}"))
}

/// Whether some state of main took in all `at` changes, as a squash merge leaves it: main may have changed the same
/// lines since. Only main's commits that touch the first of its files are tried, oldest first.
fn main_holds(wc: &WorkCopy, at: &str) -> bool {
    const TRIED: usize = 50;
    let lines = |args: &[&str]| client_git::line(wc, args).unwrap_or_default().lines().map(str::to_string).collect::<Vec<_>>();
    let Some(main) = crate::client_workspace::remote_default_of(wc) else { return false };
    let Some(from) = client_git::line(wc, &["merge-base", &main, at]) else { return false };
    let Some(file) = lines(&["-c", "core.quotePath=false", "diff", "--name-only", "--no-renames", &from, at]).into_iter().next() else {
        return false;
    };
    let since = format!("{from}..{main}");
    let tried = lines(&["--literal-pathspecs", "rev-list", "--first-parent", "--reverse", &since, "--", &file]);
    tried.iter().take(TRIED).any(|commit| adds_nothing(wc, commit, at))
}

fn head_not_in(wc: &WorkCopy, elsewhere: &[&str]) -> Result<Option<String>, String> {
    if is_held(wc, "HEAD", elsewhere)? {
        return Ok(None);
    }
    let on = client_git::line(wc, &["branch", "--show-current"]).filter(|b| !b.is_empty());
    Ok(Some(on.unwrap_or_else(|| "no branch".to_string())))
}

fn head_or_ref_not_in(wc: &WorkCopy, elsewhere: &[&str], left: &[String]) -> Result<Option<String>, String> {
    if let Some(on) = head_not_in(wc, elsewhere)? {
        return Ok(Some(on));
    }
    for line in read(wc, &["for-each-ref", "--format=%(objectname) %(refname)", "refs/heads/", "refs/stash"])?.lines() {
        let (tip, at) = line.split_once(' ').unwrap_or((line, line));
        if !is_held(wc, tip, elsewhere)? && !was_taken_on(wc, (tip, at), left) {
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

/// A branch `new_task` left behind. An older darkmux kept no record of one, so its changes are looked for: in `HEAD`,
/// which is held, and in main. Why: #3718, #3721.
fn was_taken_on(wc: &WorkCopy, (tip, at): (&str, &str), left: &[String]) -> bool {
    at != "refs/stash" && (left.iter().any(|l| l == tip) || adds_nothing(wc, "HEAD", tip) || main_holds(wc, tip))
}

/// Joining `at` into `to` changes no file: `to` holds its changes already.
pub(crate) fn adds_nothing(wc: &WorkCopy, to: &str, at: &str) -> bool {
    let joined = client_git::line(wc, &["merge-tree", "--write-tree", to, at]);
    joined.is_some() && joined == client_git::line(wc, &["rev-parse", &format!("{to}^{{tree}}")])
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

#[cfg(test)]
impl Seen {
    /// Taken now, without the second it allows for.
    pub(crate) fn now(base: &Path, name: &str, wc: &WorkCopy) -> Self {
        Self { state: state_of(base, name, wc).unwrap(), folders: folders_in(wc).unwrap(), since: SystemTime::now() }
    }
}
