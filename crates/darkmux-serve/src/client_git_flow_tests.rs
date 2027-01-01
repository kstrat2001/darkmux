//! `new_task` and removing a workspace, end to end and with no `git push` in the fixture: the stand-in remote is a bare
//! clone that fetches what the work copy would have pushed.

use super::*;

const TASK: &str = "mux/test-abc123";

struct Remote {
    wt: PathBuf,
    bare: PathBuf,
    dir: PathBuf,
}

/// Origin `https://github.com/o/<name>`, reached as a local bare repo.
fn remote_of(h: &Harness, name: &str) -> Remote {
    let wt = git_workspace(h, name);
    let bare = h.dir.path().join(format!("{name}-remote.git"));
    run_git(None, &["clone", "--quiet", "--bare", wt.to_str().unwrap(), bare.to_str().unwrap()]);
    run_git(Some(&bare), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    run_git(Some(&bare), &["branch", "-D", TASK]);
    run_git(Some(&wt), &["remote", "add", "origin", &format!("https://github.com/o/{name}")]);
    run_git(Some(&wt), &["update-ref", "refs/remotes/origin/main", "main"]);
    let stand_in = bare.to_str().unwrap().trim_end_matches(".git").to_string();
    h.state.git_net.add_setting(&format!("url.file://{stand_in}.insteadOf=https://github.com/o/{name}"));
    Remote { wt, bare, dir: h.dir.path().to_path_buf() }
}

impl Remote {
    fn head(&self) -> String {
        run_git(Some(&self.wt), &["rev-parse", "HEAD"])
    }

    fn branch(&self) -> String {
        run_git(Some(&self.wt), &["branch", "--show-current"])
    }

    fn subjects(&self, range: &str) -> Vec<String> {
        run_git(Some(&self.wt), &["log", "--format=%s", range]).lines().map(str::to_string).collect()
    }

    /// What a push leaves: the remote has the branch, and the work copy's tracking ref names its head.
    fn sent(&self) -> String {
        let (branch, head) = (self.branch(), self.head());
        run_git(Some(&self.bare), &["fetch", "--quiet", self.wt.to_str().unwrap(), &format!("+{branch}:{branch}")]);
        run_git(Some(&self.wt), &["update-ref", &format!("refs/remotes/origin/{branch}"), &head]);
        head
    }

    /// Someone's commit on `branch` of the remote; its id.
    fn commits(&self, branch: &str, file: &str, text: &str) -> String {
        self.on_remote(branch, |at| {
            std::fs::write(at.join(file), text).unwrap();
            run_git(Some(at), &["add", file]);
            run_git(Some(at), &["commit", "--quiet", "-m", "theirs"]);
        })
    }

    /// GitHub's merge of `branch`: `--squash`, or `--no-ff` for a merge commit; its id.
    fn merges(&self, branch: &str, how: &str) -> String {
        self.on_remote("main", |at| {
            run_git(Some(at), &["merge", "--quiet", how, "--no-commit", &format!("origin/{branch}")]);
            run_git(Some(at), &["commit", "--quiet", "-m", "The merge"]);
        })
    }

    fn deletes(&self, branch: &str) {
        run_git(Some(&self.bare), &["branch", "-D", branch]);
    }

    fn on_remote(&self, branch: &str, change: impl FnOnce(&Path)) -> String {
        let at = self.dir.join(format!("other-{}", random_hex(4).unwrap()));
        run_git(None, &["clone", "--quiet", self.bare.to_str().unwrap(), at.to_str().unwrap()]);
        run_git(Some(&at), &["config", "user.name", "Other"]);
        run_git(Some(&at), &["config", "user.email", "other@example.com"]);
        run_git(Some(&at), &["checkout", "--quiet", "-B", branch, &format!("origin/{branch}")]);
        change(&at);
        run_git(Some(&self.bare), &["fetch", "--quiet", at.to_str().unwrap(), &format!("+{branch}:{branch}")]);
        run_git(Some(&at), &["rev-parse", "HEAD"])
    }
}

async fn verb(h: &Harness, token: &str, verb: &str, args: Value) -> (u16, Value) {
    call(h, git_call("site", token, verb, args)).await
}

async fn done(h: &Harness, token: &str, name: &str) {
    let (code, v) = verb(h, token, name, serde_json::json!({})).await;
    assert_eq!(code, 200, "{name}: {v}");
}

async fn next_task(h: &Harness, token: &str, merged_head: &str, merge_sha: &str) -> (u16, Value) {
    verb(h, token, "new_task", serde_json::json!({"merged_head": merged_head, "merge_sha": merge_sha})).await
}

fn moved(code: u16, v: &Value, carried: u64) {
    assert_eq!((code, &v["result"]["moved"], &v["result"]["carried"]), (200, &true.into(), &carried.into()), "{v}");
}

fn refused(code: u16, v: &Value, with: &str) -> String {
    assert_eq!((code, v["code"].as_str()), (409, Some(with)), "{v}");
    v["error"].as_str().unwrap().to_string()
}

fn nothing_moved(r: &Remote, before: &str) {
    assert_eq!((r.branch().as_str(), r.head().as_str()), (TASK, before), "still where it was");
    assert_eq!(run_git(Some(&r.wt), &["branch", "--list", "mux/*"]).lines().count(), 1, "no new branch is left");
    assert_eq!(run_git(Some(&r.wt), &["status", "--porcelain", "--untracked-files=no"]), "");
}

// ─── #3718: after `merge_main` ───────────────────────────────────────────

#[tokio::test]
async fn new_task_works_after_merge_main_brought_the_merge_in() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    assert_eq!(r.head(), merge_sha, "exactly the merged main");
    assert_ne!(r.branch(), TASK);
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    assert_eq!((code, &v["result"]["moved"]), (200, &false.into()), "a second call changes nothing: {v}");
}

#[tokio::test]
async fn new_task_carries_the_work_on_both_sides_of_a_merge_main_and_no_more() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    run_in(&h, &token, "site", "edit-readme-again").await;
    let files = run_git(Some(&r.wt), &["rev-parse", "HEAD^{tree}"]);
    let own = r.subjects(&format!("{merged_head}..HEAD")).into_iter().filter(|s| s.starts_with("coder:")).collect::<Vec<_>>();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 2);
    assert_eq!(r.subjects(&format!("{merge_sha}..HEAD")), own, "the two runs, in order");
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^{tree}"]), files, "the files are as they were");
}

#[tokio::test]
async fn new_task_works_after_merge_main_fast_forwarded_onto_a_merge_commit() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--no-ff");
    done(&h, &token, "fetch").await;
    let (_, v) = verb(&h, &token, "merge_main", serde_json::json!({})).await;
    assert_eq!(v["result"]["fast_forward"], true, "{v}");
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    assert_eq!(r.head(), merge_sha);
}

#[tokio::test]
async fn new_task_drops_a_change_the_merged_main_already_holds() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "other.txt", "tweak\n");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    assert_eq!(r.head(), merge_sha);
}

/// The change conflicts with main on its own, but it was undone: there is nothing to carry.
#[tokio::test]
async fn new_task_works_when_what_came_after_was_undone() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "README.md", "main's own\n");
    let id = run_in(&h, &token, "site", "edit-readme-again").await;
    done(&h, &token, "fetch").await;
    let before = r.head();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    refused(code, &v, "merge_conflict");
    nothing_moved(&r, &before);
    let (code, v) = call(&h, post(&format!("/client/work/{id}/undo"), Some(&token), Value::Null)).await;
    assert_eq!(code, 200, "{v}");
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    assert_eq!(r.head(), merge_sha);
}

/// A merge someone finished by hand holds changes no cherry-pick of the other commits would bring.
#[tokio::test]
async fn new_task_refuses_to_drop_changes_made_inside_a_merge() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    done(&h, &token, "fetch").await;
    run_git(Some(&r.wt), &["merge", "--quiet", "--no-ff", "--no-commit", "origin/main"]);
    std::fs::write(r.wt.join("README.md"), "decided in the merge\n").unwrap();
    run_git(Some(&r.wt), &["commit", "--quiet", "-am", "Merge by hand"]);
    let before = r.head();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains(&before[..7]) && said.contains("merge"), "names it: {said}");
    nothing_moved(&r, &before);
}

/// Main's own history is main's: a change it made and took back is not made again on the next task.
#[tokio::test]
async fn new_task_never_carries_mains_own_commits() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    r.commits("main", "extra.txt", "tried\n");
    let merge_sha = r.commits("main", "extra.txt", "not that\n");
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    run_in(&h, &token, "site", "edit-readme-again").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha);
}

#[tokio::test]
async fn new_task_skips_one_change_main_holds_and_carries_the_next() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "other.txt", "tweak\n");
    run_in(&h, &token, "site", "edit-other").await;
    run_in(&h, &token, "site", "edit-readme-again").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha);
    r.sent();
    // A merge driver can empty a pick too, so the skipped commit is not called saved. Why: #3718.
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains(TASK), "{v}");
}

/// Pushed again after its merge, with and without the merged main in it: it is still the merged task's branch.
#[tokio::test]
async fn new_task_moves_a_merged_branch_that_was_pushed_again() {
    for (how, main_too) in [("--squash", true), ("--no-ff", false)] {
        let h = harness();
        let token = paired(&h).await;
        let r = remote_of(&h, "site");
        run_in(&h, &token, "site", "edit-readme").await;
        let merged_head = r.sent();
        let merge_sha = r.merges(TASK, how);
        done(&h, &token, "fetch").await;
        if main_too {
            done(&h, &token, "merge_main").await;
        }
        run_in(&h, &token, "site", "edit-other").await;
        r.sent();
        done(&h, &token, "fetch").await;
        let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
        moved(code, &v, 1);
        assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha, "{how}");
    }
}

// ─── #3720: the branch moved on GitHub, then went ────────────────────────

/// Sent, then changed, squash-merged and deleted on the remote; the work copy never saw the change.
async fn merged_past_us(h: &Harness, token: &str, r: &Remote) -> (String, String) {
    run_in(h, token, "site", "edit-readme").await;
    r.sent();
    let merged_head = r.commits(TASK, "suggested.txt", "a reviewer's\n");
    let merge_sha = r.merges(TASK, "--squash");
    r.deletes(TASK);
    (merged_head, merge_sha)
}

#[tokio::test]
async fn new_task_moves_when_the_branch_moved_on_the_remote_and_was_deleted() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let (merged_head, merge_sha) = merged_past_us(&h, &token, &r).await;
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_ne!(r.branch(), TASK);
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha, "the unsent run, on top of the merge");
    assert_eq!(std::fs::read_to_string(r.wt.join("suggested.txt")).unwrap(), "a reviewer's\n");
}

#[tokio::test]
async fn new_task_moves_off_a_deleted_branch_after_merge_main_too() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let (merged_head, merge_sha) = merged_past_us(&h, &token, &r).await;
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    assert_eq!(r.head(), merge_sha);
}

/// Without a fetch since, darkmux cannot know the branch is gone; the remedy it names works.
#[tokio::test]
async fn new_task_that_cannot_tell_refuses_and_a_fetch_settles_it() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let (merged_head, merge_sha) = merged_past_us(&h, &token, &r).await;
    run_git(Some(&r.wt), &["fetch", "--quiet", r.bare.to_str().unwrap(), "main:refs/remotes/origin/main"]);
    let before = r.head();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains(TASK) && said.contains(&merged_head[..7]) && said.contains("fetch"), "{said}");
    nothing_moved(&r, &before);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
}

/// Another task's branch, still on the remote: naming some other merge never moves it.
#[tokio::test]
async fn new_task_never_moves_a_branch_that_is_not_the_merged_one() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    run_git(Some(&r.bare), &["branch", "mux/elsewhere-111111", "main"]);
    let merged_head = r.commits("mux/elsewhere-111111", "theirs.txt", "x\n");
    let merge_sha = r.merges("mux/elsewhere-111111", "--squash");
    done(&h, &token, "fetch").await;
    let before = r.head();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    refused(code, &v, "conflict");
    nothing_moved(&r, &before);
}

#[tokio::test]
async fn new_task_leaves_a_branch_that_was_never_sent() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let before = r.head();
    let (code, v) = next_task(&h, &token, &"a".repeat(40), &"b".repeat(40)).await;
    assert_eq!((code, &v["result"]["moved"]), (200, &false.into()), "{v}");
    nothing_moved(&r, &before);
}

/// Another device asks late about a merge this copy already moved on from, whose next branch has gone too.
#[tokio::test]
async fn a_late_new_task_changes_nothing_even_when_the_next_branch_is_gone() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    run_in(&h, &token, "site", "edit-other").await;
    r.sent();
    let next = r.branch();
    r.deletes(&next);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    assert_eq!((code, &v["result"]["moved"], r.branch()), (200, &false.into(), next), "{v}");
}

/// A `git fetch --prune` of the owner's takes the tracking ref away; the branch is still the merged one.
#[tokio::test]
async fn new_task_moves_when_the_owner_pruned_the_merged_branch() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    run_git(Some(&r.wt), &["update-ref", "-d", &format!("refs/remotes/origin/{TASK}")]);
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
}

/// The merged branch was pushed again before anyone asked for the next task.
#[tokio::test]
async fn new_task_moves_off_a_merged_branch_that_was_sent_again() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    r.sent();
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha);
}

/// The owner's git config prunes on every fetch, or they pruned by hand: the tracking ref is lost, the record is not.
#[tokio::test]
async fn new_task_moves_off_a_deleted_branch_whose_tracking_ref_was_pruned() {
    use crate::client_workspace::{record_sent, sent_of};
    for prunes_itself in [true, false] {
        let h = harness();
        let token = paired(&h).await;
        let r = remote_of(&h, "site");
        if prunes_itself {
            h.state.git_net.add_setting("fetch.prune=true");
        }
        let (merged_head, merge_sha) = merged_past_us(&h, &token, &r).await;
        let tracking = format!("refs/remotes/origin/{TASK}");
        if !prunes_itself {
            record_sent(&h.base, "site", TASK, &r.head());
            run_git(Some(&r.wt), &["update-ref", "-d", &tracking]);
        }
        done(&h, &token, "fetch").await;
        assert_eq!(run_git(Some(&r.wt), &["for-each-ref", &tracking]), "", "pruned");
        assert!(sent_of(&h.base, "site", TASK).is_some());
        let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
        moved(code, &v, 0);
    }
}

/// A branch the remote has again is no longer gone, whatever an earlier fetch saw.
#[tokio::test]
async fn a_branch_back_on_the_remote_is_not_taken_for_a_deleted_one() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let (merged_head, merge_sha) = merged_past_us(&h, &token, &r).await;
    done(&h, &token, "fetch").await;
    r.sent();
    done(&h, &token, "fetch").await;
    let before = r.head();
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    refused(code, &v, "conflict");
    nothing_moved(&r, &before);
}

/// What later runs left is kept when git cannot say whether anything is uncommitted.
#[tokio::test]
async fn an_unreadable_status_moves_and_discards_nothing() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    run_in(&h, &token, "site", "edit-other").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "README.md", "main's own\n");
    run_in(&h, &token, "site", "edit-readme-again").await;
    done(&h, &token, "fetch").await;
    let before = r.head();
    std::fs::write(r.wt.join("other.txt"), "by hand\n").unwrap();
    // git reads this key for `status` only, so every other verb still works.
    run_git(Some(&r.wt), &["config", "status.showUntrackedFiles", "bogus"]);
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains("uncommitted") && said.contains("bogus"), "git's reason: {said}");
    let (code, v) = verb(&h, &token, "merge_main", serde_json::json!({})).await;
    refused(code, &v, "conflict");
    let (_, v) = verb(&h, &token, "status", serde_json::json!({})).await;
    assert_eq!(v["result"]["dirty"], true, "never called clean: {v}");
    assert_eq!((r.branch().as_str(), r.head()), (TASK, before));
    assert_eq!(std::fs::read_to_string(r.wt.join("other.txt")).unwrap(), "by hand\n", "the hand edit is kept");
}

// ─── #3721: what removing a workspace would lose ─────────────────────────

async fn a_clone(h: &Harness, token: &str) -> (String, PathBuf) {
    let (code, v) = call(h, post("/client/workspaces", Some(token), serde_json::json!({"repo_url": "https://github.com/o/shop"}))).await;
    assert_eq!(code, 201, "{v}");
    let name = v["workspace"].as_str().unwrap().to_string();
    let ws = h.base.join(&name);
    (name, ws)
}

/// The owner keeps using the repository of a folder they moved away.
#[tokio::test]
async fn a_moved_workspaces_repository_is_never_replaced() {
    let h = harness();
    let token = paired(&h).await;
    for template in [false, true] {
        let ask = || post("/client/workspaces", Some(&token), serde_json::json!({"repo_url": HCR, "template": template, "bot": "Bakery"}));
        let (code, v) = call(&h, ask()).await;
        assert_eq!(code, 201, "{v}");
        let name = v["workspace"].as_str().unwrap().to_string();
        let _ = run_in(&h, &token, &name, "edit").await;
        let kept = h.dir.path().join(format!("moved-{name}"));
        std::fs::rename(h.base.join(&name), &kept).unwrap();
        let head = run_git(Some(&kept), &["rev-parse", "HEAD"]);
        let (code, v) = call(&h, ask()).await;
        assert_eq!(code, 201, "{v}");
        assert_ne!(v["workspace"], name.as_str(), "its name is still taken");
        assert_eq!(run_git(Some(&kept), &["rev-parse", "HEAD"]), head, "its history is all there");
    }
}

#[tokio::test]
async fn a_failed_clone_leaves_no_repository_holding_its_name() {
    let h = harness();
    let token = paired(&h).await;
    let ask = |url: &str| post("/client/workspaces", Some(&token), serde_json::json!({"repo_url": url}));
    let (code, v) = call(&h, ask("https://github.com/o/fail")).await;
    assert_eq!(code, 502, "{v}");
    assert_eq!(kept_for(&h, "fail"), Vec::<String>::new());
    assert!(!name_taken(&h.base, "fail"));
}

#[tokio::test]
async fn a_workspace_whose_head_cannot_be_read_is_not_removable() {
    let h = harness();
    let token = paired(&h).await;
    let (name, ws) = a_clone(&h, &token).await;
    let _ = run_in(&h, &token, &name, "edit").await;
    let git_dir = crate::client_git::clone_git_dir(&h.base, &name);
    let branch = run_git(Some(&ws), &["symbolic-ref", "HEAD"]);
    std::fs::write(git_dir.join(&branch), "").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains("could not read") && said.contains("force"), "{said}");
    assert!(ws.join("made-by-run.txt").exists());
    let (code, v) = remove_ws(&h, &token, &name, Some(serde_json::json!({"force": true}))).await;
    assert_eq!(code, 200, "{v}");
}

#[tokio::test]
async fn commits_on_another_branch_or_in_the_stash_are_unsaved_too() {
    let h = harness();
    let token = paired(&h).await;
    for stash in [false, true] {
        let (name, ws) = a_clone(&h, &token).await;
        let on = run_git(Some(&ws), &["branch", "--show-current"]);
        if stash {
            // Only an untracked file: no comparison of what the stash changed would show it.
            std::fs::write(ws.join("idea.txt"), "an idea\n").unwrap();
            run_git(Some(&ws), &["stash", "push", "--quiet", "--include-untracked"]);
        } else {
            std::fs::write(ws.join("README.md"), "an idea\n").unwrap();
            run_git(Some(&ws), &["switch", "--quiet", "-c", "idea"]);
            run_git(Some(&ws), &["commit", "--quiet", "-am", "an idea"]);
            run_git(Some(&ws), &["switch", "--quiet", &on]);
        }
        let (code, v) = remove_ws(&h, &token, &name, None).await;
        let said = refused(code, &v, "unsaved_commits");
        assert!(said.contains(if stash { "stash" } else { "idea" }), "names where: {said}");
        let (code, v) = remove_ws(&h, &token, &name, Some(serde_json::json!({"force": true}))).await;
        assert_eq!(code, 200, "{v}");
    }
}

/// A tag off every branch is usually the remote's own (an old release): it refuses nothing.
#[tokio::test]
async fn a_tag_of_the_remotes_does_not_hold_a_workspace() {
    let h = harness();
    let token = paired(&h).await;
    run_git(Some(&h.dir.path().join("fixture")), &["checkout", "--quiet", "--detach"]);
    run_git(Some(&h.dir.path().join("fixture")), &["commit", "--quiet", "--allow-empty", "-m", "an old release"]);
    run_git(Some(&h.dir.path().join("fixture")), &["tag", "v0"]);
    run_git(Some(&h.dir.path().join("fixture")), &["checkout", "--quiet", "main"]);
    let (name, ws) = a_clone(&h, &token).await;
    assert_eq!(run_git(Some(&ws), &["tag"]), "v0");
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    assert_eq!(code, 200, "{v}");
}

/// `new_task` leaves the old branch behind: what it carried or GitHub merged is not lost with it.
#[tokio::test]
async fn a_branch_new_task_left_behind_does_not_hold_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    // As after a prune: only the merged main still holds the first task.
    run_git(Some(&r.wt), &["update-ref", "-d", &format!("refs/remotes/origin/{TASK}")]);
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    let said = refused(code, &v, "unsaved_commits");
    assert!(!said.contains(TASK), "only the new branch holds anything: {said}");
    r.sent();
    done(&h, &token, "fetch").await;
    assert!(kept_for(&h, "site").iter().any(|f| f.ends_with(".sent")), "{:?}", kept_for(&h, "site"));
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(kept_for(&h, "site"), Vec::<String>::new());
}

/// git goes on past what it cannot read and only warns: a damaged branch, a folder it may not open.
#[cfg(unix)]
#[tokio::test]
async fn what_git_only_warns_about_is_not_called_saved() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let token = paired(&h).await;
    let (name, ws) = a_clone(&h, &token).await;
    let git_dir = crate::client_git::clone_git_dir(&h.base, &name);
    std::fs::write(git_dir.join("refs/heads/idea"), "").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    assert!(refused(code, &v, "conflict").contains("idea"), "{v}");
    std::fs::remove_file(git_dir.join("refs/heads/idea")).unwrap();
    let closed = ws.join("closed");
    std::fs::create_dir(&closed).unwrap();
    std::fs::write(closed.join("work.txt"), "x\n").unwrap();
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(refused(code, &v, "conflict").contains("closed"), "{v}");
}

/// The commits of a worktree on no branch would go with it: nothing else in the owner's checkout names them.
#[tokio::test]
async fn a_worktrees_commits_on_no_branch_are_unsaved() {
    let h = harness();
    let token = paired(&h).await;
    let (_mine, name, ws) = checkout_workspace(&h, &token).await;
    run_git(Some(&ws), &["checkout", "--quiet", "--detach"]);
    run_git(Some(&ws), &["commit", "--quiet", "--allow-empty", "-m", "on no branch"]);
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    refused(code, &v, "unsaved_commits");
    run_git(Some(&ws), &["branch", "kept"]);
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    assert_eq!(code, 200, "a branch holds them: {v}");
}

// ─── #3721: uncommitted work ─────────────────────────────────────────────

/// One clone and one worktree, each removable as it stands.
async fn both_kinds(h: &Harness, token: &str) -> Vec<(String, PathBuf)> {
    let (_mine, tree, ws) = checkout_workspace(h, token).await;
    let (code, v) = call(h, post("/client/workspaces", Some(token), serde_json::json!({"repo_url": HCR}))).await;
    assert_eq!(code, 201, "{v}");
    let clone = v["workspace"].as_str().unwrap().to_string();
    let at = h.base.join(&clone);
    vec![(tree, ws), (clone, at)]
}

#[tokio::test]
async fn removing_a_workspace_with_uncommitted_work_is_refused_until_forced() {
    let h = harness();
    let token = paired(&h).await;
    for (name, ws) in both_kinds(&h, &token).await {
        std::fs::write(ws.join("README.md"), "edited by hand\n").unwrap();
        std::fs::write(ws.join("draft\u{1b}[31m.txt"), "new\n").unwrap();
        let (code, v) = remove_ws(&h, &token, &name, None).await;
        let said = refused(code, &v, "dirty");
        assert!(said.contains("2 files") && said.contains("README.md") && said.contains("force"), "{said}");
        assert!(said.contains("draft") && !said.contains('\u{1b}'), "a name cannot move a cursor: {said:?}");
        assert_eq!(std::fs::read_to_string(ws.join("README.md")).unwrap(), "edited by hand\n", "nothing was removed");
        let (code, v) = remove_ws(&h, &token, &name, Some(serde_json::json!({"force": true}))).await;
        assert_eq!(code, 200, "{v}");
        assert!(!ws.exists());
    }
}

#[tokio::test]
async fn removing_a_workspace_ignores_what_the_project_ignores() {
    let h = harness();
    let token = paired(&h).await;
    let (mine, _, _) = checkout_workspace(&h, &token).await;
    std::fs::write(mine.join(".gitignore"), "node_modules/\n").unwrap();
    run_git(Some(&mine), &["add", ".gitignore"]);
    run_git(Some(&mine), &["commit", "--quiet", "-m", "ignore"]);
    let (code, v) = call(&h, post("/client/workspaces", Some(&token), serde_json::json!({"source_path": mine.to_str(), "bot": "c"}))).await;
    assert_eq!(code, 201, "{v}");
    let name = v["workspace"].as_str().unwrap();
    std::fs::create_dir_all(h.base.join(name).join("node_modules/x")).unwrap();
    std::fs::write(h.base.join(name).join("node_modules/x/index.js"), "x").unwrap();
    let (code, v) = remove_ws(&h, &token, name, None).await;
    assert_eq!(code, 200, "{v}");
}

/// The one file a preview puts in a workspace, beside work of the owner's.
#[tokio::test]
async fn an_env_file_a_preview_copied_in_does_not_refuse_the_removal() {
    let h = harness();
    let token = paired(&h).await;
    let (mine, name, ws) = checkout_workspace(&h, &token).await;
    std::fs::write(mine.join(".env"), "SECRET=from-source\n").unwrap();
    recipe(&mine, serde_json::json!({"command": serve(), "env": {"PORT": "{port}"}, "env_from_source": [".env"]}));
    start_preview(&h, &token, &name).await;
    assert_eq!(preview_until(&h, &token, &name, &["ready", "failed"]).await["status"], "ready");
    std::fs::write(ws.join(".env"), "SECRET=edited-here\n").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    let said = refused(code, &v, "dirty");
    assert!(said.contains("1 file") && said.contains(".env"), "an edited copy is work: {said}");
    std::fs::write(ws.join(".env"), "SECRET=from-source\n").unwrap();
    // The owner's own copy may change since; darkmux's is still what it wrote.
    std::fs::write(mine.join(".env"), "SECRET=rotated\n").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    assert_eq!(code, 200, "{v}");
    assert_eq!(kept_for(&h, &name), Vec::<String>::new());
}

#[tokio::test]
async fn an_unreadable_status_refuses_the_removal() {
    let h = harness();
    let token = paired(&h).await;
    for (name, ws) in both_kinds(&h, &token).await {
        let wc = work_copy_for(&h.state, &ws.canonicalize().unwrap()).unwrap();
        std::fs::write(wc.git_dir.join("index"), "not an index").unwrap();
        let (code, v) = remove_ws(&h, &token, &name, None).await;
        let said = refused(code, &v, "conflict");
        assert!(said.contains("could not read") && said.contains("force"), "{said}");
        assert!(ws.join("README.md").exists(), "nothing was removed");
        let (code, v) = remove_ws(&h, &token, &name, Some(serde_json::json!({"force": true}))).await;
        assert_eq!(code, 200, "{v}");
    }
}

/// Work written after the first look, while the removal waits for the name, is seen by the second.
#[tokio::test(flavor = "multi_thread")]
async fn work_written_while_a_removal_waits_is_kept() {
    use crate::client_workspace::{remove_workspace_within, try_hold, Hold};
    let h = harness();
    let token = paired(&h).await;
    for (name, ws) in both_kinds(&h, &token).await {
        let held = try_hold(&h.base, &name, Hold::Shared).unwrap().unwrap();
        let (base, n) = (h.base.clone(), name.clone());
        let removing = std::thread::spawn(move || remove_workspace_within(&base, &n, false, std::time::Duration::from_secs(20)));
        std::thread::sleep(std::time::Duration::from_millis(700));
        assert!(!removing.is_finished(), "it waits for the name");
        std::fs::write(ws.join("late.txt"), "late\n").unwrap();
        drop(held);
        let refused = removing.join().unwrap().unwrap_err();
        assert_eq!(refused.code(), ClientCode::Dirty, "{refused}");
        assert!(ws.join("late.txt").exists());
    }
}

#[tokio::test]
async fn unsaved_commits_say_when_uncommitted_work_would_go_too() {
    let h = harness();
    let token = paired(&h).await;
    let (name, ws) = a_clone(&h, &token).await;
    let _ = run_in(&h, &token, &name, "edit").await;
    std::fs::write(ws.join("draft.txt"), "new\n").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    let said = refused(code, &v, "unsaved_commits");
    assert!(said.contains("1 file") && said.contains("draft.txt"), "agreeing to force is agreeing to both: {said}");
}

/// darkmux runs no git inside a submodule, so it cannot say what one holds.
#[tokio::test]
async fn a_populated_submodule_is_not_called_clean() {
    let h = harness();
    let token = paired(&h).await;
    let (_mine, name, ws) = checkout_workspace(&h, &token).await;
    let head = run_git(Some(&ws), &["rev-parse", "HEAD"]);
    run_git(Some(&ws), &["update-index", "--add", "--cacheinfo", &format!("160000,{head},lib")]);
    run_git(Some(&ws), &["commit", "--quiet", "-m", "lib"]);
    std::fs::create_dir_all(ws.join("lib")).unwrap();
    std::fs::write(ws.join("lib/work.txt"), "x\n").unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains("submodule") && said.contains("lib"), "{said}");
    std::fs::remove_file(ws.join("lib/work.txt")).unwrap();
    let (code, v) = remove_ws(&h, &token, &name, None).await;
    assert_eq!(code, 200, "one never checked out holds nothing: {v}");
}

// ─── What a review of these found ────────────────────────────────────────

/// Main as the review left it, brought in, then partly undone by hand: the undo is a change like any other.
#[tokio::test]
async fn new_task_carries_an_undo_of_what_main_brought() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "extra.txt", "main's\n");
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    run_git(Some(&r.wt), &["rm", "--quiet", "extra.txt"]);
    run_git(Some(&r.wt), &["commit", "--quiet", "-m", "without the extra"]);
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert!(!r.wt.join("extra.txt").exists());
}

/// A commit on GitHub, the merge, then one more push there: a fetch brings the merged head, but only in the remote's.
#[tokio::test]
async fn new_task_moves_when_the_remote_branch_went_on_after_the_merge() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    let merged_head = r.commits(TASK, "suggested.txt", "a reviewer's\n");
    let merge_sha = r.merges(TASK, "--squash");
    r.commits(TASK, "late.txt", "too late\n");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(run_git(Some(&r.wt), &["rev-parse", "HEAD^"]), merge_sha);
}

/// GitHub's "Update branch" by rebase gives the sent commits new ids, which nothing proves to be the same work.
#[tokio::test]
async fn new_task_refuses_what_the_review_held_rebased_and_says_what_works() {
    for (how, later) in [("--squash", false), ("--squash", true), ("--no-ff", true)] {
        let h = harness();
        let token = paired(&h).await;
        let r = remote_of(&h, "site");
        run_in(&h, &token, "site", "edit-readme").await;
        run_in(&h, &token, "site", "edit-readme-again").await;
        r.sent();
        r.commits("main", "extra.txt", "main's\n");
        let merged_head = r.on_remote(TASK, |at| {
            run_git(Some(at), &["rebase", "--quiet", "origin/main"]);
        });
        let merge_sha = r.merges(TASK, how);
        if later {
            run_in(&h, &token, "site", "edit-other").await;
        }
        done(&h, &token, "fetch").await;
        let before = r.head();
        let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
        let said = refused(code, &v, "merge_conflict");
        assert!(said.contains("rebased") && said.contains("merge_main") && !said.contains("after the merge"), "{said}");
        nothing_moved(&r, &before);
        if !later {
            done(&h, &token, "merge_main").await;
            let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
            moved(code, &v, 0);
            assert_eq!(r.head(), merge_sha, "the remedy it names works");
        }
    }
}

/// Undone and made again after the merge: the same change as one the review held, but not that one.
#[tokio::test]
async fn new_task_carries_a_change_made_again_after_a_rebased_review_undid_it() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-other").await;
    run_git(Some(&r.wt), &["revert", "--no-edit", "HEAD"]);
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    r.commits("main", "extra.txt", "main's\n");
    let merged_head = r.on_remote(TASK, |at| {
        run_git(Some(at), &["rebase", "--quiet", "origin/main"]);
    });
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    assert_eq!((code, &v["result"]["moved"]), (200, &true.into()), "{v}");
    assert_eq!(std::fs::read_to_string(r.wt.join("other.txt")).unwrap(), "tweak\n");
}

/// Undone with the app's own verb after the merge: main holds the change, so the undo is the work.
#[tokio::test]
async fn new_task_carries_an_undo_made_after_the_merge() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    run_in(&h, &token, "site", "edit-other").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": merged_head})).await;
    assert_eq!(code, 200, "{v}");
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert!(!r.wt.join("other.txt").exists(), "still undone");
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains(&r.branch()), "{v}");
}

/// A reviewer tried the very change and took it back; making it here afterward is new work.
#[tokio::test]
async fn new_task_carries_a_change_the_review_tried_and_took_back() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    r.commits(TASK, "other.txt", "tweak\n");
    let merged_head = r.on_remote(TASK, |at| {
        run_git(Some(at), &["revert", "--no-edit", "HEAD"]);
    });
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(std::fs::read_to_string(r.wt.join("other.txt")).unwrap(), "tweak\n");
}

/// Force-pushed away on GitHub, whose head never came here: sent once is not merged.
#[tokio::test]
async fn new_task_carries_a_sent_commit_the_review_dropped() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-other").await;
    r.sent();
    let merged_head = r.on_remote(TASK, |at| {
        run_git(Some(at), &["reset", "--quiet", "--hard", "origin/main"]);
        std::fs::write(at.join("instead.txt"), "x\n").unwrap();
        run_git(Some(at), &["add", "."]);
        run_git(Some(at), &["commit", "--quiet", "-m", "instead"]);
    });
    let merge_sha = r.merges(TASK, "--squash");
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(std::fs::read_to_string(r.wt.join("other.txt")).unwrap(), "tweak\n");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    r.sent();
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert_eq!(code, 200, "what was carried is on the remote: {v}");
}

/// An app that names a commit that was never sent as the merged one: nothing is carried, so nothing says it is kept.
#[tokio::test]
async fn a_commit_wrongly_named_as_merged_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    let never_sent = r.head();
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &never_sent, &merge_sha).await;
    if code == 200 && v["result"]["moved"] == true {
        r.sent();
        let (code, v) = remove_ws(&h, &token, "site", None).await;
        assert!(refused(code, &v, "unsaved_commits").contains(TASK), "{v}");
    } else {
        panic!("answered {code} {v}");
    }
}

/// What came after the merge was undone: not carried, but not recorded as kept either.
#[tokio::test]
async fn a_change_new_task_did_not_carry_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    run_in(&h, &token, "site", "edit-other").await;
    run_git(Some(&r.wt), &["revert", "--no-edit", "HEAD"]);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains(TASK), "{v}");
}

/// git found the conflict, a person settled it: that is a change of the merge's own, whatever git is installed.
#[tokio::test]
async fn new_task_says_that_a_conflict_was_settled_in_a_merge() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    r.merges(TASK, "--squash");
    let merge_sha = r.commits("main", "README.md", "main's own\n");
    run_in(&h, &token, "site", "edit-readme-again").await;
    done(&h, &token, "fetch").await;
    let out = std::process::Command::new("git").current_dir(&r.wt).args(["merge", "origin/main"]).output().unwrap();
    assert!(!out.status.success(), "it conflicts");
    std::fs::write(r.wt.join("README.md"), "settled by hand\n").unwrap();
    run_git(Some(&r.wt), &["commit", "--quiet", "-am", "Merge by hand"]);
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    let said = refused(code, &v, "conflict");
    assert!(said.contains("holds changes of its own") && !said.contains("git 2.38"), "{said}");
}

/// Deleted by hand, or by a removal that stopped halfway: the repository beside it is left, and holds the name.
#[tokio::test]
async fn a_workspace_whose_folder_is_gone_can_still_be_removed() {
    let h = harness();
    let token = paired(&h).await;
    for template in [false, true] {
        let ask = || post("/client/workspaces", Some(&token), serde_json::json!({"repo_url": "https://github.com/o/shop", "template": template, "bot": "Bakery"}));
        for committed in [false, true] {
            let (code, v) = call(&h, ask()).await;
            assert_eq!(code, 201, "{v}");
            let name = v["workspace"].as_str().unwrap().to_string();
            if committed {
                let _ = run_in(&h, &token, &name, "edit").await;
            }
            std::fs::remove_dir_all(h.base.join(&name)).unwrap();
            assert!(name_taken(&h.base, &name), "someone may have moved it");
            // It may be on a disk that is not mounted, whatever its repository holds.
            let (code, v) = remove_ws(&h, &token, &name, None).await;
            let said = refused(code, &v, "conflict");
            assert!(said.contains("moved") && said.contains("history") && said.contains("force"), "{said}");
            let (code, v) = remove_ws(&h, &token, &name, Some(serde_json::json!({"force": true}))).await;
            assert_eq!((code, v["kind"].as_str()), (200, Some(if template { "template" } else { "clone" })), "{v}");
            assert_eq!(kept_for(&h, &name), Vec::<String>::new());
            assert!(!name_taken(&h.base, &name));
            let (code, v) = remove_ws(&h, &token, &name, None).await;
            assert_eq!(code, 404, "{v}");
        }
    }
}

/// Nothing is removed through a link, nor for a name no app's workspace had.
#[tokio::test]
async fn a_leftover_that_is_a_link_or_nobodys_is_not_removed() {
    let h = harness();
    let token = paired(&h).await;
    let (name, ws) = a_clone(&h, &token).await;
    std::fs::remove_dir_all(ws).unwrap();
    let git_dir = crate::client_git::clone_git_dir(&h.base, &name);
    let elsewhere = h.dir.path().join("elsewhere.git");
    std::fs::rename(&git_dir, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &git_dir).unwrap();
    let force = || Some(serde_json::json!({"force": true}));
    let (code, v) = remove_ws(&h, &token, &name, force()).await;
    assert_eq!(code, 404, "{v}");
    std::fs::create_dir(crate::client_git::clone_git_dir(&h.base, "nobodys")).unwrap();
    let (code, v) = remove_ws(&h, &token, "nobodys", force()).await;
    assert_eq!(code, 404, "{v}");
    assert!(elsewhere.join("HEAD").exists() && h.base.join(".nobodys.git").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_removal_that_stopped_halfway_is_finished_by_the_next_start_or_the_next_try() {
    use std::os::unix::fs::PermissionsExt;
    let h = harness();
    let token = paired(&h).await;
    let force = || Some(serde_json::json!({"force": true}));
    for by_sweep in [true, false] {
        let (name, ws) = a_clone(&h, &token).await;
        std::fs::create_dir(ws.join("closed")).unwrap();
        std::fs::write(ws.join("closed/file"), "x").unwrap();
        std::fs::set_permissions(ws.join("closed"), std::fs::Permissions::from_mode(0o500)).unwrap();
        let (code, v) = remove_ws(&h, &token, &name, force()).await;
        assert_eq!(code, 500, "{v}");
        assert!(!ws.exists(), "never half a workspace");
        let left = h.base.join(format!(".{name}.partial/closed"));
        std::fs::set_permissions(left, std::fs::Permissions::from_mode(0o700)).unwrap();
        if by_sweep {
            assert_eq!(crate::client_workspace::sweep_partials(&h.base), [name.as_str()]);
        } else {
            let (code, v) = remove_ws(&h, &token, &name, force()).await;
            assert_eq!(code, 200, "{v}");
        }
        assert_eq!(kept_for(&h, &name), Vec::<String>::new());
    }
}

/// The first task's later commit was carried and merged with the second; a third edits the same line. `together`: the
/// second task edits it again itself, so no state of main ever held the carried one.
#[tokio::test]
async fn a_carried_commit_that_was_merged_does_not_hold_the_workspace() {
    for together in [false, true] {
        let h = harness();
        let token = paired(&h).await;
        let r = remote_of(&h, "site");
        std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
        run_in(&h, &token, "site", "edit-other").await;
        let merged_head = r.sent();
        let merge_sha = r.merges(TASK, "--squash");
        run_in(&h, &token, "site", "edit-readme").await;
        done(&h, &token, "fetch").await;
        let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
        moved(code, &v, 1);
        if !together {
            let (merged_head, merge_sha) = (r.sent(), r.merges(&r.branch(), "--squash"));
            done(&h, &token, "fetch").await;
            let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
            moved(code, &v, 0);
        }
        run_in(&h, &token, "site", "edit-readme-again").await;
        r.sent();
        r.merges(&r.branch(), "--squash");
        done(&h, &token, "fetch").await;
        let (code, v) = remove_ws(&h, &token, "site", None).await;
        assert_eq!(code, 200, "everything was merged (together: {together}): {v}");
        assert_eq!(kept_for(&h, "site"), Vec::<String>::new());
    }
}

/// The remote dropped the branch without merging it: git's tracking ref is all that still names the commits.
#[tokio::test]
async fn a_branch_the_remote_dropped_unmerged_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    r.commits("main", "README.md", "main's own\n");
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains(TASK), "{v}");
}

/// Its files match main's, since it undid its own change, but main never took it.
#[tokio::test]
async fn a_dropped_branch_that_changes_nothing_is_not_called_merged() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    run_git(Some(&r.wt), &["revert", "--no-edit", "HEAD"]);
    r.sent();
    r.commits("main", "README.md", "main's own\n");
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    refused(code, &v, "unsaved_commits");
}

/// Squash-merged and deleted, as GitHub does by itself: nothing here proves it was merged, until `new_task` is told.
#[tokio::test]
async fn a_branch_the_remote_dropped_once_merged_asks_and_new_task_settles_it() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    let said = refused(code, &v, "unsaved_commits");
    assert!(said.contains("deleted on the remote") && said.contains("merged"), "{said}");
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 0);
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert_eq!(code, 200, "{v}");
}

/// Main holds what the branch undid after its merge, so the undo is only here.
#[tokio::test]
async fn an_undo_on_a_branch_the_remote_dropped_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    run_in(&h, &token, "site", "edit-other").await;
    r.sent();
    r.merges(TASK, "--squash");
    run_git(Some(&r.wt), &["revert", "--no-edit", "HEAD"]);
    r.sent();
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    refused(code, &v, "unsaved_commits");
}

#[tokio::test]
async fn an_idea_tried_and_taken_back_on_another_branch_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_git(Some(&r.wt), &["switch", "--quiet", "-c", "idea"]);
    std::fs::write(r.wt.join("README.md"), "an idea\n").unwrap();
    run_git(Some(&r.wt), &["commit", "--quiet", "-am", "an idea"]);
    run_git(Some(&r.wt), &["revert", "--no-edit", "HEAD"]);
    run_git(Some(&r.wt), &["switch", "--quiet", TASK]);
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains("idea"), "{v}");
}

/// The remote dropped the first; the work copy is on the second, which it still has.
#[tokio::test]
async fn every_branch_the_remote_dropped_holds_the_workspace() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    r.sent();
    done(&h, &token, "fetch").await;
    run_git(Some(&r.wt), &["switch", "--quiet", "-c", "mux/test-second", "main"]);
    run_in(&h, &token, "site", "edit-other").await;
    let second = r.branch();
    r.sent();
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    done(&h, &token, "fetch").await;
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert!(refused(code, &v, "unsaved_commits").contains(TASK), "{v}");
    // Sent once more by the owner's own git, so a copy is there again before any fetch.
    run_git(Some(&r.wt), &["switch", "--quiet", TASK]);
    run_git(Some(&r.wt), &["commit", "--quiet", "--allow-empty", "-m", "more"]);
    r.sent();
    run_git(Some(&r.wt), &["switch", "--quiet", &second]);
    let (code, v) = remove_ws(&h, &token, "site", None).await;
    assert_eq!(code, 200, "{v}");
}

#[tokio::test]
async fn a_worktrees_branch_the_remote_dropped_stays_in_the_owners_checkout() {
    use crate::client_workspace::record_gone;
    let h = harness();
    let token = paired(&h).await;
    for (gone, removed) in [(false, true), (true, false)] {
        let (mine, name, ws) = checkout_workspace(&h, &token).await;
        run_git(Some(&ws), &["commit", "--quiet", "--allow-empty", "-m", "sent once"]);
        let (branch, head) = (run_git(Some(&ws), &["branch", "--show-current"]), run_git(Some(&ws), &["rev-parse", "HEAD"]));
        run_git(Some(&mine), &["update-ref", &format!("refs/remotes/origin/{branch}"), &head]);
        record_gone(&h.base, &name, &gone.then(|| format!("{head} {branch}")).into_iter().collect::<Vec<_>>());
        let (code, v) = remove_ws(&h, &token, &name, None).await;
        assert_eq!((code, v["branch_removed"].as_bool()), (200, Some(removed)), "gone: {gone}: {v}");
        std::fs::remove_dir_all(&mine).unwrap();
    }
}

/// Every way the work can change between the check and the hold; nothing else makes it look again.
#[cfg(unix)]
#[tokio::test]
async fn a_look_taken_again_sees_every_change() {
    use crate::client_unsaved::{record_copied, Seen};
    let h = harness();
    let token = paired(&h).await;
    let (name, ws) = a_clone(&h, &token).await;
    std::fs::create_dir_all(ws.join("deep/er")).unwrap();
    std::fs::write(ws.join("deep/er/tracked.txt"), "one\n").unwrap();
    run_git(Some(&ws), &["add", "."]);
    let _ = run_in(&h, &token, &name, "edit").await;
    std::fs::write(ws.join(".env"), "A=1\n").unwrap();
    record_copied(&ws, ".env", "not its hash");
    let wc = crate::client_git::work_copy_of(&h.base, &name, &ws).unwrap();
    let head = run_git(Some(&ws), &["rev-parse", "HEAD"]);
    type Change<'a> = Box<dyn Fn() + 'a>;
    let changes: [(&str, Change); 8] = [
        ("a tracked file", Box::new(|| std::fs::write(ws.join("deep/er/tracked.txt"), "two!\n").unwrap())),
        ("a new file", Box::new(|| std::fs::write(ws.join("deep/er/new.txt"), "x").unwrap())),
        ("a new folder", Box::new(|| std::fs::create_dir(ws.join("deep/more")).unwrap())),
        ("a file in it", Box::new(|| std::fs::write(ws.join("deep/more/new.txt"), "x").unwrap())),
        ("the copied file", Box::new(|| std::fs::write(ws.join(".env"), "A=2\n").unwrap())),
        ("another branch", Box::new(|| drop(run_git(Some(&ws), &["branch", "idea", &format!("{head}^")])))),
        ("the branch it is on", Box::new(|| drop(run_git(Some(&ws), &["symbolic-ref", "HEAD", "refs/heads/idea"])))),
        ("the remote's branch", Box::new(|| crate::client_workspace::record_gone(&h.base, &name, &["x".to_string()]))),
    ];
    for (what, change) in changes {
        // Longer than the step of any file system clock these run on.
        let step = || std::thread::sleep(std::time::Duration::from_millis(30));
        step();
        let seen = Seen::now(&h.base, &name, &wc);
        assert!(seen.still_so(&h.base, &name, &wc), "before {what}");
        step();
        change();
        assert!(!seen.still_so(&h.base, &name, &wc), "{what}");
    }
}

#[tokio::test]
async fn what_the_remote_dropped_is_forgotten_only_when_it_is_sent_again() {
    use crate::client_workspace::gone_of;
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    run_in(&h, &token, "site", "edit-readme").await;
    let head = r.sent();
    r.deletes(TASK);
    done(&h, &token, "fetch").await;
    let gone = vec![format!("{head} {TASK}")];
    assert_eq!(gone_of(&h.base, "site"), gone);
    let wc = crate::client_git::work_copy_of(&h.base, "site", &r.wt).unwrap();
    std::fs::write(wc.git_dir.join("FETCH_HEAD"), "").unwrap();
    crate::client_git_route::note_remote(&h.base, "site", &wc, None);
    assert_eq!(gone_of(&h.base, "site"), gone, "nothing listed says nothing");
    crate::client_git_route::note_push(&h.base, "site", TASK, &head);
    assert!(gone_of(&h.base, "site").is_empty());
}

async fn undo(h: &Harness, token: &str, id: &str) -> (u16, Value) {
    call(h, post(&format!("/client/work/{id}/undo"), Some(token), serde_json::json!({}))).await
}

/// The carried copy is the run's commit from then on, for its own Undo too. Why: #3721.
#[tokio::test]
async fn a_run_whose_commit_new_task_carried_can_still_be_undone() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    let merged = run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    let later = run_in(&h, &token, "site", "edit-other").await;
    let old = r.head();
    let mut elsewhere = h.state.works.lock().unwrap()[&later].clone();
    elsewhere.git.as_mut().unwrap().git_dir = h.dir.path().join("another");
    h.state.works.lock().unwrap().insert("elsewhere".into(), elsewhere);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_ne!(r.head(), old, "the carried copy has an id of its own");
    let of = |id: &str| h.state.works.lock().unwrap()[id].commit.clone().unwrap();
    assert_eq!((of(&later), of(&merged)), (r.head(), merged_head), "only the carried run's commit changed");
    assert_eq!(h.state.works.lock().unwrap()[&later].branch, Some(r.branch()));
    assert_eq!(of("elsewhere"), old, "another work copy's run keeps its commit");
    h.state.works.lock().unwrap().remove("elsewhere");
    let (code, v) = undo(&h, &token, &later).await;
    assert_eq!(code, 200, "{v}");
    assert!(!r.wt.join("other.txt").exists(), "undone");
    let (code, v) = undo(&h, &token, &later).await;
    assert_eq!((code, v["error"].as_str()), (409, Some("already undone")), "{v}");
}

/// Why: #3721.
#[tokio::test]
async fn a_fetch_does_not_report_the_work_copy_busy_with_itself() {
    let h = harness();
    let token = paired(&h).await;
    remote_of(&h, "site");
    let (code, v) = verb(&h, &token, "fetch", serde_json::json!({})).await;
    assert_eq!((code, &v["result"]["busy"]), (200, &Value::Null), "{v}");
}

/// By the git route and by the run's own Undo. Why: #3721.
#[tokio::test]
async fn a_change_undone_and_restored_can_be_undone_again() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let run = run_in(&h, &token, "site", "edit-readme").await;
    let change = r.head();
    let readme = || std::fs::read_to_string(r.wt.join("README.md")).unwrap();
    let changed = readme();
    let revert = async |commit: &str| verb(&h, &token, "revert", serde_json::json!({"commit": commit})).await;
    for by_run in [false, true] {
        let (code, v) = if by_run { undo(&h, &token, &run).await } else { revert(&change).await };
        assert_eq!((code, readme().as_str()), (200, "hi\n"), "{v}");
        let (code, v) = revert(&change).await;
        assert_eq!((code, v["error"].as_str()), (409, Some("already undone")), "{v}");
        let (code, v) = undo(&h, &token, &run).await;
        assert_eq!((code, v["error"].as_str()), (409, Some("already undone")), "{v}");
        let (code, v) = revert(&r.head()).await;
        assert_eq!((code, readme()), (200, changed.clone()), "the change is back: {v}");
    }
}

/// Why: #3721.
#[tokio::test]
async fn a_carried_undo_still_undoes_its_run_and_can_be_taken_back() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-readme").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    let later = run_in(&h, &token, "site", "edit-other").await;
    assert_eq!(undo(&h, &token, &later).await.0, 200);
    run_in(&h, &token, "site", "edit-readme-again").await;
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 3);
    let copy = run_git(Some(&r.wt), &["rev-parse", "HEAD~1"]);
    assert_eq!(h.state.works.lock().unwrap()[&later].decided, Some(format!("undone by {copy}")));
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": copy})).await;
    assert_eq!((code, r.wt.join("other.txt").exists()), (200, true), "{v}");
    let (code, v) = undo(&h, &token, &later).await;
    assert_eq!((code, r.wt.join("other.txt").exists()), (200, false), "{v}");
}

/// Why: #3721.
#[tokio::test]
async fn a_later_change_undone_and_restored_counts_again() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let first = run_in(&h, &token, "site", "edit-readme").await;
    let first_commit = r.head();
    run_in(&h, &token, "site", "edit-readme-again").await;
    let second = r.head();
    for commit in [second.clone(), "HEAD".to_string()] {
        let commit = if commit == "HEAD" { r.head() } else { commit };
        let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": commit})).await;
        assert_eq!(code, 200, "{v}");
    }
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": first_commit})).await;
    assert_eq!(code, 409, "{v}");
    assert!(v["error"].as_str().unwrap().contains(&format!("commit {} changed the same files later", &second[..7])), "{v}");
    let (code, v) = undo(&h, &token, &first).await;
    assert!(code == 409 && v["error"].as_str().unwrap().contains("changed the same files later"), "{v}");
}

/// Undo, redo, undo of the redo, and redo again. Why: #3721.
#[tokio::test]
async fn a_run_reads_as_undone_after_each_undo_of_an_undo() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let run = run_in(&h, &token, "site", "edit-readme").await;
    let mut elsewhere = h.state.works.lock().unwrap()[&run].clone();
    elsewhere.git.as_mut().unwrap().git_dir = h.dir.path().join("another");
    h.state.works.lock().unwrap().insert("elsewhere".into(), elsewhere);
    let readme = || std::fs::read_to_string(r.wt.join("README.md")).unwrap();
    let changed = readme();
    assert_eq!(undo(&h, &token, &run).await.0, 200);
    let first_undo = format!("undone by {}", r.head());
    for undone in [false, true, false] {
        let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": r.head()})).await;
        assert_eq!((code, readme() == changed), (200, !undone), "{v}");
        let (_, v) = call(&h, get(&format!("/client/work/{run}"), &[("authorization", &bearer(&token))])).await;
        assert_eq!(v["undone"], undone, "{v}");
        let by = h.state.works.lock().unwrap()[&run].decided.clone();
        assert_eq!(by, undone.then(|| first_undo.clone()), "the undo that stands again");
        if undone {
            let (code, v) = undo(&h, &token, &run).await;
            assert_eq!((code, v["error"].as_str()), (409, Some("already undone")), "{v}");
        }
    }
    assert_eq!(undo(&h, &token, &run).await.0, 200);
    assert_eq!(h.state.works.lock().unwrap()["elsewhere"].decided, None, "another work copy's run is not undone");

    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    let other = run_in(&h, &token, "site", "edit-other").await;
    assert_eq!(undo(&h, &token, &other).await.0, 200);
    assert!(h.state.works.lock().unwrap()[&run].decided.is_some(), "the undo of a later run leaves it undone");
}

/// A carried undo names the copy of what it undid. Why: #3721.
#[tokio::test]
async fn a_change_undone_before_new_task_carried_it_does_not_hold_an_earlier_one() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-other").await;
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    let first = run_in(&h, &token, "site", "edit-readme").await;
    let second = run_in(&h, &token, "site", "edit-readme-again").await;
    assert_eq!(undo(&h, &token, &second).await.0, 200);
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 3);
    let message = run_git(Some(&r.wt), &["log", "-1", "--format=%B"]);
    assert!(message.contains(&format!("This reverts commit {}.", run_git(Some(&r.wt), &["rev-parse", "HEAD~1"]))), "{message}");

    let (code, v) = undo(&h, &token, &second).await;
    assert_eq!((code, v["error"].as_str()), (409, Some("already undone")), "{v}");
    let (code, v) = undo(&h, &token, &first).await;
    assert_eq!((code, std::fs::read_to_string(r.wt.join("README.md")).unwrap().as_str()), (200, "hi\n"), "{v}");
}

/// What the run's own state, and its file, say after each `revert` of the newest commit.
async fn goes_back_and_forth(h: &Harness, token: &str, r: &Remote, run: &str, undone_first: bool) {
    let changed = "changed by the run\n";
    for undone in [undone_first, !undone_first, undone_first] {
        let (code, v) = verb(h, token, "revert", serde_json::json!({"commit": r.head()})).await;
        assert_eq!(code, 200, "{v}");
        assert_eq!(std::fs::read_to_string(r.wt.join("README.md")).unwrap() == changed, !undone);
        assert_eq!(h.state.works.lock().unwrap()[run].decided.is_some(), undone);
    }
}

/// GitHub's squash quotes the messages it joined; none of them is an undo. Why: #3721.
#[tokio::test]
async fn a_merge_that_quotes_an_undo_undoes_nothing() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    let run = run_in(&h, &token, "site", "edit-readme").await;
    let change = r.head();
    goes_back_and_forth(&h, &token, &r, &run, true).await;
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": r.head()})).await;
    assert_eq!(code, 200, "{v}");
    r.sent();
    r.on_remote("main", |at| {
        run_git(Some(at), &["merge", "--quiet", "--squash", &format!("origin/{TASK}")]);
        let quoted = format!("* coder: edit-readme\n\n* Revert \"coder: edit-readme\"\n\nThis reverts commit {change}.");
        run_git(Some(at), &["commit", "--quiet", "-m", "Tidy the readme (#1)", "-m", &quoted]);
    });
    done(&h, &token, "fetch").await;
    done(&h, &token, "merge_main").await;
    let (code, v) = undo(&h, &token, &run).await;
    assert_eq!(code, 200, "{v}");
    goes_back_and_forth(&h, &token, &r, &run, false).await;
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": change})).await;
    assert_eq!(code, 200, "{v}");
}

/// Why: #3721.
#[tokio::test]
async fn an_undo_from_before_the_merge_can_go_back_and_forth_after_it() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
    run_in(&h, &token, "site", "edit-other").await;
    let run = run_in(&h, &token, "site", "edit-readme").await;
    assert_eq!(undo(&h, &token, &run).await.0, 200);
    let merged_head = r.sent();
    let merge_sha = r.merges(TASK, "--squash");
    let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": merged_head})).await;
    assert_eq!(code, 200, "{v}");
    done(&h, &token, "fetch").await;
    let (code, v) = next_task(&h, &token, &merged_head, &merge_sha).await;
    moved(code, &v, 1);
    assert_eq!(h.state.works.lock().unwrap()[&run].decided, None, "restored before the move");
    goes_back_and_forth(&h, &token, &r, &run, true).await;
}

/// Why: #3721.
#[tokio::test]
async fn a_title_cannot_pass_for_an_undo() {
    for subject in ["Tidy", "Revert \"x\"", "Reapply \"x\""] {
        let h = harness();
        let token = paired(&h).await;
        let r = remote_of(&h, "site");
        std::fs::remove_file(r.wt.join("notes.txt")).unwrap();
        run_in(&h, &token, "site", "edit-readme").await;
        let change = r.head();
        let title = format!("{subject}\r\n\nThis reverts commit {change}.");
        let body = serde_json::json!({"role": "coder", "message": "edit-other", "workspace": "site", "title": title});
        let (code, v) = call(&h, post("/client/work", Some(&token), body)).await;
        assert_eq!(code, 202, "{v}");
        work_reaches(&h, v["work_id"].as_str().unwrap(), "done").await;
        let message = run_git(Some(&r.wt), &["log", "-1", "--format=%B"]);
        assert!(message.starts_with(&format!("coder: {subject} This reverts commit {change}. (work ")) && message.lines().count() == 1, "{message}");
        let (code, v) = verb(&h, &token, "revert", serde_json::json!({"commit": change})).await;
        assert_eq!(code, 200, "{v}");
    }
}

/// An undo done by hand that left something else there. Why: #3721.
#[tokio::test]
async fn an_undo_that_conflicts_names_the_files_and_changes_nothing() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let run = run_in(&h, &token, "site", "edit-readme").await;
    let change = r.head();
    run_in(&h, &token, "site", "edit-readme-again").await;
    std::fs::write(r.wt.join("README.md"), "by hand\n").unwrap();
    let message = format!("Revert \"coder: edit-readme-again\"\n\nThis reverts commit {}.", r.head());
    run_git(Some(&r.wt), &["commit", "--quiet", "-am", &message]);
    let before = r.head();
    let (code, by_route) = verb(&h, &token, "revert", serde_json::json!({"commit": change})).await;
    let (again, by_run) = undo(&h, &token, &run).await;
    for (code, v) in [(code, by_route), (again, by_run)] {
        let why = "couldn't undo it: it conflicts with later changes in README.md, so nothing changed";
        assert_eq!((code, v["error"].as_str()), (409, Some(why)), "{v}");
    }
    assert_eq!((r.head(), std::fs::read_to_string(r.wt.join("README.md")).unwrap().as_str()), (before, "by hand\n"));
}

/// Why: #3721.
#[tokio::test]
async fn an_undo_git_refuses_says_why_without_its_hints() {
    let h = harness();
    let token = paired(&h).await;
    let r = remote_of(&h, "site");
    let run = run_in(&h, &token, "site", "edit-readme").await;
    std::fs::write(r.wt.join("README.md"), "not committed\n").unwrap();
    for (staged, says) in [(false, "README.md"), (true, "your local changes would be overwritten")] {
        if staged {
            run_git(Some(&r.wt), &["add", "README.md"]);
        }
        let (code, v) = undo(&h, &token, &run).await;
        let why = v["error"].as_str().unwrap();
        assert!(code == 409 && why.contains(says) && !why.contains("hint:"), "{v}");
    }
    assert_eq!(std::fs::read_to_string(r.wt.join("README.md")).unwrap(), "not committed\n");
}
