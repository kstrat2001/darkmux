//! `new_task`, end to end and with no `git push` in the fixture: the stand-in remote is a bare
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
