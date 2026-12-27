use super::*;
use darkmux_types::host_git::fixture::{git, PlantedWorktree, TreeChange};

const ALWAYS: Option<(u64, u64)> = Some((0, u64::MAX));

fn now() -> u64 {
    SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

fn worktree_git(f: &PlantedWorktree) -> HostGit {
    HostGit::run_written(&f.admin, &f.wt)
}

/// Why: #3743, #3457.
#[test]
fn only_the_folder_git_made_is_the_missions() {
    let ours = |f: &PlantedWorktree, git_replaced| AtPath::Ours { admin: f.admin.clone(), git_replaced };
    let f = PlantedWorktree::new();
    assert_eq!(what_is_at(&f.repo, &f.wt), ours(&f, false));
    std::fs::write(f.wt.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
    assert_eq!(what_is_at(&f.repo, &f.wt), ours(&f, false), "a relative pointer");
    std::fs::write(f.wt.join(".git"), "gitdir: /somewhere/else\n").unwrap();
    assert_eq!(what_is_at(&f.repo, &f.wt), ours(&f, true), "a run rewrote the pointer");
    std::fs::remove_file(f.wt.join(".git")).unwrap();
    assert_eq!(what_is_at(&f.repo, &f.wt), ours(&f, true), "a run deleted the pointer");
    std::fs::remove_dir_all(&f.wt).unwrap();
    assert_eq!(what_is_at(&f.repo, &f.wt), AtPath::Nothing);
    std::fs::write(&f.wt, "a file").unwrap();
    assert!(matches!(what_is_at(&f.repo, &f.wt), AtPath::NotOurs(_)));
    assert!(matches!(what_is_at(&f.root, &f.root.join("planted")), AtPath::Nothing));

    let f = PlantedWorktree::new();
    f.plant(TreeChange::Content);
    assert_eq!(what_is_at(&f.repo, &f.wt), ours(&f, true), "a run planted a whole git dir");
    assert!(!f.anything_ran());
}

/// Why: #3743.
#[test]
fn a_branch_is_the_missions_by_its_worktree_or_by_when_it_was_made() {
    let f = PlantedWorktree::new();
    let made = |branch: &str, admin: bool, span| mission_made_branch(&f.repo, branch, admin.then_some(f.admin.as_path()), span);
    assert!(made("phase", true, None), "its worktree has it checked out");
    assert!(made("phase", false, Some((now() - 60, now() + 60))), "made while the step ran");
    assert!(!made("phase", false, None), "no record says when");
    assert!(!made("phase", false, Some((0, 1))), "made after the step ended");
    assert!(!made("phase", false, Some((now() + 60, u64::MAX))), "made before the step began: a renamed branch keeps its log");
    assert!(!made("no-such-branch", true, ALWAYS));
    git(&f.repo, &["-c", "core.logAllRefUpdates=false", "branch", "unlogged"]);
    assert!(!made("unlogged", false, ALWAYS), "no log says when");
}

/// Why: #1463, #3743.
#[test]
fn a_branch_git_cannot_read_counts_as_the_only_copy() {
    let f = PlantedWorktree::new();
    assert!(!branch_is_only_copy(&f.repo, "phase"), "main has its commit");
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
    assert!(branch_is_only_copy(&f.repo, "phase"));
    git(&f.repo, &["update-ref", "refs/remotes/origin/another-name", "phase"]);
    assert!(!branch_is_only_copy(&f.repo, "phase"), "pushed under another name");
    git(&f.repo, &["update-ref", "-d", "refs/remotes/origin/another-name"]);
    let tip = branch_tip(&f.repo, "phase").unwrap();
    std::fs::remove_file(f.repo.join(".git/objects").join(&tip[..2]).join(&tip[2..])).unwrap();
    assert_eq!(branch_tip(&f.repo, "phase"), Some(tip), "the branch is there, its commit is not");
    assert!(branch_is_only_copy(&f.repo, "phase"));
}

/// Why: #3743.
#[test]
fn the_reason_to_keep_a_worktree_says_what_is_in_it() {
    let f = PlantedWorktree::new();
    let why = || work_found_nowhere_else(&worktree_git(&f), &f.admin, Some("phase"));
    assert_eq!(why(), None);
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "by hand"]);
    assert_eq!(why().unwrap(), "it has commits that are on no remote and no other local branch");
    assert_eq!(work_found_nowhere_else(&worktree_git(&f), &f.admin, None), None, "no branch goes with it, so `phase` keeps them");
    std::fs::write(f.wt.join("a.txt"), "changed").unwrap();
    assert_eq!(why().unwrap(), "it has 1 uncommitted file");
    std::fs::create_dir(f.wt.join("new")).unwrap();
    std::fs::write(f.wt.join("new/one"), "").unwrap();
    std::fs::write(f.wt.join("new/two"), "").unwrap();
    assert_eq!(why().unwrap(), "it has 3 uncommitted files", "each untracked file counts, not its folder");
    std::fs::write(f.admin.join("index"), "junk").unwrap();
    assert!(why().unwrap().starts_with("git could not say"), "{:?}", why());
    std::fs::create_dir(f.admin.join("modules")).unwrap();
    assert!(why().unwrap().contains("submodule"));
}

/// Why: #3743.
#[test]
fn a_requested_deletion_names_what_it_loses() {
    let f = PlantedWorktree::new();
    let lost = || what_is_lost(&worktree_git(&f), Some("phase"));
    assert_eq!(lost(), "0 uncommitted files lost");
    std::fs::write(f.wt.join("new"), "").unwrap();
    assert_eq!(lost(), "1 uncommitted file lost");
    git(&f.wt, &["checkout", "-q", "--detach"]);
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "on no branch"]);
    let head = git(&f.wt, &["rev-parse", "HEAD"]);
    assert_eq!(lost(), format!("1 uncommitted file lost; it was at commit {}", head.trim()));
    std::fs::write(f.admin.join("index"), "junk").unwrap();
    assert!(lost().starts_with("its uncommitted files could not be counted"), "{}", lost());
}

/// Why: #3743.
#[test]
fn files_git_does_not_report_are_named() {
    let f = PlantedWorktree::new();
    assert_eq!(files_git_skips(&worktree_git(&f)), None);
    std::fs::write(f.repo.join(".git/info/exclude"), "*.log\n.env\ntarget/\n").unwrap();
    for file in ["1.log", "2.log", ".env"] {
        std::fs::write(f.wt.join(file), "").unwrap();
    }
    std::fs::create_dir(f.wt.join("target")).unwrap();
    std::fs::write(f.wt.join("target/x"), "").unwrap();
    git(&f.wt, &["update-index", "--assume-unchanged", "a.txt"]);
    git(&f.wt, &["update-index", "--skip-worktree", "b.txt"]);
    assert_eq!(
        files_git_skips(&worktree_git(&f)).unwrap(),
        "4 ignored (.env, 1.log, 2.log, ...), and 2 marked assume-unchanged or skip-worktree (a.txt, b.txt)"
    );
    std::fs::remove_file(f.wt.join("b.txt")).unwrap();
    assert!(files_git_skips(&worktree_git(&f)).unwrap().contains("and 1 marked"), "a file left out of a sparse checkout");
}

#[test]
fn a_command_to_paste_quotes_only_what_needs_it() {
    assert_eq!(shell_word(Path::new("/a/b-c_d.e")), "/a/b-c_d.e");
    assert_eq!(shell_word(Path::new("/a b/it's")), r"'/a b/it'\''s'");
    assert_eq!(shell_word(Path::new("")), "''");
}
