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
fn commits_are_only_here_when_no_other_ref_reaches_them() {
    let f = PlantedWorktree::new();
    let git_there = HostGit::trusted(&f.repo);
    let only = |except: &str| commits_only_here(&git_there, "refs/heads/phase", Some(except));
    assert_eq!(only("phase"), None, "main has its commit");
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
    let tip = branch_tip(&git_there, "phase").unwrap();
    assert_eq!(only("phase").unwrap(), format!("commits up to {tip} that are on no remote and no other local branch"));
    assert!(only("Phase").is_some(), "a Mac finds the branch by this name too");
    assert_eq!(commits_only_here(&worktree_git(&f), "HEAD", None), None, "no branch goes with it, so `phase` keeps them");
    git(&f.repo, &["update-ref", "refs/remotes/origin/another-name", "phase"]);
    assert_eq!(only("phase"), None, "pushed under another name");
    git(&f.repo, &["update-ref", "-d", "refs/remotes/origin/another-name"]);
    std::fs::remove_file(f.repo.join(".git/objects").join(&tip[..2]).join(&tip[2..])).unwrap();
    assert!(only("phase").unwrap().starts_with("commits git could not check"), "{:?}", only("phase"));
}

/// Why: #3743.
#[test]
fn what_a_worktree_holds_names_files_and_commits_together() {
    let f = PlantedWorktree::new();
    let holds = || what_it_holds(&worktree_git(&f), Some("phase"), false);
    assert!(holds().is_empty());
    std::fs::create_dir(f.wt.join("new")).unwrap();
    std::fs::write(f.wt.join("new/one"), "").unwrap();
    assert_eq!(holds(), ["1 uncommitted file"]);
    let with_replaced_git = what_it_holds(&worktree_git(&f), Some("phase"), true);
    assert_eq!(with_replaced_git, ["1 uncommitted file", "a .git that replaced its own, with any commits in it"]);
    std::fs::write(f.wt.join("new/two"), "").unwrap();
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "by hand"]);
    let on_branch = git(&f.wt, &["rev-parse", "HEAD"]);
    let commits = |sha: &str| format!("commits up to {} that are on no remote and no other local branch", sha.trim());
    assert_eq!(holds(), ["2 uncommitted files".to_string(), commits(&on_branch)], "each once, and each untracked file");
    git(&f.wt, &["checkout", "-q", "--detach"]);
    git(&f.wt, &["commit", "-q", "--allow-empty", "-m", "on no branch"]);
    let head = git(&f.wt, &["rev-parse", "HEAD"]);
    assert_eq!(holds()[1..], [commits(&head), commits(&on_branch)]);
    std::fs::write(f.admin.join("index"), "junk").unwrap();
    assert!(holds()[0].starts_with("uncommitted files git could not count"), "{:?}", holds());
}

/// Why: #3743.
#[test]
fn the_command_that_deletes_a_kept_worktree_works_when_pasted() {
    type Make = fn(&PlantedWorktree);
    let cases: [(&str, bool, Make); 4] = [
        ("a changed file", false, |f| std::fs::write(f.wt.join("a.txt"), "changed").unwrap()),
        ("a lock", false, |f| { git(&f.repo, &["worktree", "lock", f.wt.to_str().unwrap()]); }),
        ("a submodule", false, |f| std::fs::create_dir(f.admin.join("modules")).unwrap()),
        ("a replaced .git", true, |f| {
            std::fs::remove_file(f.wt.join(".git")).unwrap();
            git(&f.wt, &["init", "-q"]);
        }),
    ];
    for (what, git_replaced, make) in cases {
        let f = PlantedWorktree::new();
        make(&f);
        assert!(remove_worktree(&f.repo, &f.wt, false).is_err(), "git keeps it by itself: {what}");
        let paste = delete_command(&f.repo, &f.wt, Some("phase"), git_replaced);
        let out = std::process::Command::new("sh").args(["-c", &paste]).output().unwrap();
        assert!(out.status.success(), "{what}: `{paste}`: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!f.wt.exists() && !f.branch_exists("phase"), "{what}: `{paste}`");
    }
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
