use super::super::fixture::{git, repository_at};
use super::*;

/// What git sees in a command at `dir`, as `work_in` left it: the top, what is staged, and what is not.
fn seen_from(dir: &Path) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "git rev-parse --show-toplevel && git diff --cached --name-only && echo - && git diff --name-only"]);
    work_in(&mut cmd, dir).unwrap();
    for (var, value) in cmd.get_envs() {
        assert!(value.is_none_or(|v| Path::new(v).is_absolute()), "{var:?} is {value:?}, which a script would misread at {}", dir.display());
    }
    let out = cmd.current_dir(dir).output().unwrap();
    assert!(out.status.success(), "{}: {out:?}", dir.display());
    String::from_utf8(out.stdout).unwrap()
}

/// Starts this process as a hook in `cwd` does, with `vars`.
fn started_in(cwd: &Path, vars: &[(&str, &Path)]) {
    std::env::set_current_dir(cwd).unwrap();
    for var in REPOSITORY_ENV {
        // SAFETY: the test runs in a process of its own.
        unsafe { std::env::remove_var(var) };
    }
    for (var, value) in vars {
        // SAFETY: as above.
        unsafe { std::env::set_var(var, value) };
    }
}

/// `user` and its linked worktree `linked` each have `sub/b.txt` staged in an index only the hook names, and `a.txt`
/// changed but not staged; `user/nested` and `other` are repositories of their own; `link` is a link to `user`.
struct Tree {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Tree {
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let tree = Self { _tmp: tmp, root };
        for repo in ["user", "user/nested", "other"] {
            repository_at(&tree.at(repo));
        }
        std::fs::create_dir(tree.at("user/sub")).unwrap();
        std::fs::write(tree.at("user/sub/b.txt"), "b\n").unwrap();
        std::fs::write(tree.at("user/.gitignore"), "nested\n").unwrap();
        git(&tree.at("user"), &["add", "."]);
        git(&tree.at("user"), &["commit", "-qm", "two"]);
        git(&tree.at("user"), &["worktree", "add", "-q", tree.at("linked").to_str().unwrap()]);
        std::os::unix::fs::symlink(tree.at("user"), tree.at("link")).unwrap();
        for (top, git_dir) in [("user", "user/.git"), ("linked", "user/.git/worktrees/linked")] {
            let index = tree.at(git_dir).join("index");
            let empty = std::fs::read(&index).unwrap();
            std::fs::write(tree.at(top).join("sub/b.txt"), "staged\n").unwrap();
            git(&tree.at(top), &["add", "sub"]);
            std::fs::rename(&index, tree.at(git_dir).join("next-index")).unwrap();
            std::fs::write(&index, empty).unwrap();
            std::fs::write(tree.at(top).join("a.txt"), "changed\n").unwrap();
        }
        tree
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn hooks_index(&self, top: &str) -> String {
        format!("{}\nsub/b.txt\n-\na.txt\n", self.at(top).display())
    }

    fn no_change(&self, top: &str) -> String {
        format!("{}\n-\n", self.at(top).display())
    }
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_command_gets_the_hooks_index_in_the_hooks_work_tree_and_nowhere_else() {
    crate::run_in_own_process!();
    let t = Tree::new();
    let (index, linked_index) = (t.at("user/.git/next-index"), t.at("user/.git/worktrees/linked/next-index"));
    let (git_dir, linked_dir) = (t.at("user/.git"), t.at("user/.git/worktrees/linked"));
    let relative = [("GIT_INDEX_FILE", Path::new(".git/next-index"))];
    type Vars<'a> = &'a [(&'a str, &'a Path)];
    let hooks: [(&str, &str, Vars); 8] = [
        ("user", "user", &relative),
        ("user", "user/sub", &relative),
        ("user", "link", &relative),
        ("user", "user", &[("GIT_INDEX_FILE", &index)]),
        ("user", "user", &[("GIT_DIR", Path::new(".git")), ("GIT_INDEX_FILE", Path::new(".git/next-index"))]),
        ("user", "", &[("GIT_DIR", Path::new("user/.git")), ("GIT_WORK_TREE", Path::new("user")), ("GIT_INDEX_FILE", &index)]),
        ("linked", "linked", &[("GIT_DIR", &linked_dir), ("GIT_INDEX_FILE", &linked_index)]),
        ("user", "other", &[("GIT_DIR", &git_dir), ("GIT_WORK_TREE", &t.at("user")), ("GIT_INDEX_FILE", &index)]),
    ];
    for (hooks_top, cwd, vars) in hooks {
        started_in(&t.at(cwd), vars);
        for at in [hooks_top.to_string(), format!("{hooks_top}/sub")] {
            assert_eq!(seen_from(&t.at(&at)), t.hooks_index(hooks_top), "at {at}, started in {cwd} with {vars:?}");
        }
        for at in ["other", "user/nested"] {
            assert_eq!(seen_from(&t.at(at)), t.no_change(at), "at {at}, started in {cwd} with {vars:?}");
        }
        let (tree, other_tree) = if hooks_top == "user" { ("link", "linked") } else { ("linked", "user") };
        assert_eq!(seen_from(&t.at(tree)), t.hooks_index(hooks_top), "through a link, with {vars:?}");
        let its_own = format!("{}\n-\na.txt\nsub/b.txt\n", t.at(other_tree).display());
        assert_eq!(seen_from(&t.at(other_tree)), its_own, "another work tree, with {vars:?}");
    }
    started_in(&t.at("user"), &relative);
    assert_eq!(seen_from(Path::new(".")), t.hooks_index("user"));
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_directory_in_no_repository_is_the_callers_only_in_a_work_tree_the_caller_named() {
    crate::run_in_own_process!();
    let t = Tree::new();
    for dir in ["home/plain", "outside"] {
        std::fs::create_dir_all(t.at(dir)).unwrap();
    }
    let git_dir = |dir: &str| -> Result<Option<PathBuf>> {
        let mut cmd = Command::new("true");
        work_in(&mut cmd, &t.at(dir))?;
        Ok(cmd.get_envs().find(|(k, _)| *k == "GIT_DIR").and_then(|(_, v)| v.map(PathBuf::from)))
    };
    let user = t.at("user/.git");

    started_in(&t.at("home"), &[("GIT_DIR", &user), ("GIT_WORK_TREE", &t.at("home"))]);
    assert_eq!(git_dir("home/plain").unwrap(), Some(user.clone()));
    assert_eq!(git_dir("outside").unwrap(), None);
    assert_eq!(git_dir("user").unwrap(), None, "the caller's repository, in another work tree than it named");
    assert_eq!(git_dir("missing").unwrap(), None);

    started_in(&t.at("home"), &[("GIT_DIR", &user)]);
    let refused = git_dir("home/plain").unwrap_err().to_string();
    assert!(refused.contains("cannot tell") && refused.contains("home/plain"), "{refused}");
    assert_eq!(git_dir("outside").unwrap(), None);

    started_in(&t.at("user/sub"), &[("GIT_DIR", Path::new(".git"))]);
    assert!(git_dir("user").unwrap_err().to_string().contains("GIT_DIR names no repository"));
    started_in(&t.at("user"), &[("GIT_DIR", &t.at("deleted"))]);
    assert_eq!(git_dir("user").unwrap(), None);
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_command_that_names_its_own_repository_gets_none_of_the_callers() {
    crate::run_in_own_process!();
    let t = Tree::new();
    started_in(&t.at("user"), &[("GIT_INDEX_FILE", Path::new(".git/next-index"))]);
    let mut cmd = Command::new("true");
    cmd.env("GIT_DIR", "/declared/.git");
    work_in(&mut cmd, &t.at("user")).unwrap();
    let set = |var: &str| cmd.get_envs().find(|(k, _)| *k == var).map(|(_, v)| v.map(PathBuf::from));
    assert_eq!((set("GIT_DIR"), set("GIT_INDEX_FILE")), (Some(Some("/declared/.git".into())), Some(None)));

    started_in(&t.at("user"), &[]);
    // SAFETY: a process of its own; with no `git` on PATH, asking it would be an error.
    unsafe { std::env::set_var("PATH", t.at("outside")) };
    let mut cmd = Command::new("true");
    work_in(&mut cmd, &t.at("user")).expect("nothing inherited, so git is not asked");
    assert_eq!(cmd.get_envs().count(), 0);
}
