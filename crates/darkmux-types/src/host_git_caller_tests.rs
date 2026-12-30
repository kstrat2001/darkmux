use super::super::fixture::{git, repository_at};
use super::*;

/// What git sees in a command at `dir`, as `work_in` left it: the top, what is staged, and what is not.
fn seen_from(dir: &Path) -> String {
    let mut cmd = Command::new("sh");
    cmd.args(["-c", "git rev-parse --show-toplevel && git diff --cached --name-only && echo - && git diff --name-only"]);
    work_in(&mut cmd, dir).unwrap();
    let started_here = std::env::current_dir().unwrap() == dir.canonicalize().unwrap();
    let gets = |var: &str| match cmd.get_envs().find(|(name, _)| *name == var) {
        Some((_, value)) => value.map(OsStr::to_owned),
        None => std::env::var_os(var),
    };
    for (var, value) in PATHS.into_iter().chain(["GIT_DIR", "GIT_WORK_TREE"]).filter_map(|var| Some((var, gets(var)?))) {
        assert!(started_here || Path::new(&value).is_absolute(), "{var} is {value:?}, which a script would misread at {}", dir.display());
        let names_it = NAMES_THE_REPOSITORY.contains(&var) && std::env::var_os("GIT_DIR").is_none();
        assert!(!names_it, "{var} is {value:?}, which a script could not leave, at {}", dir.display());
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
    std::fs::copy(&index, t.at("tools-index")).unwrap();
    let (rel_dir, rel_tree) = (("GIT_DIR", Path::new(".git")), ("GIT_WORK_TREE", Path::new(".")));
    let more_hooks: [(&str, &str, Vars); 12] = [
        // `git --work-tree`: the index's is the only full path.
        ("user", "user", &[rel_dir, rel_tree, ("GIT_INDEX_FILE", &index)]),
        ("user", "", &[rel_dir, rel_tree, ("GIT_INDEX_FILE", &index)]),
        ("user", "other", &[rel_dir, rel_tree, ("GIT_INDEX_FILE", &index)]),
        ("user", "", &[("GIT_DIR", &git_dir), rel_tree, ("GIT_INDEX_FILE", &index)]),
        ("linked", "other", &[("GIT_DIR", &linked_dir), rel_tree, ("GIT_INDEX_FILE", &linked_index)]),
        ("user", "user", &[("GIT_DIR", Path::new(".git")), ("GIT_INDEX_FILE", &index), ("GIT_OBJECT_DIRECTORY", Path::new(".git/objects"))]),
        ("user", "user", &[("GIT_DIR", &git_dir), ("GIT_INDEX_FILE", &t.at("tools-index"))]),
        // A hook that has moved, in a clone and in a linked worktree.
        ("user", "user/.git/hooks", &[("GIT_INDEX_FILE", &index)]),
        ("user", "", &[("GIT_INDEX_FILE", &index)]),
        ("user", "other", &[("GIT_INDEX_FILE", &index)]),
        ("linked", "", &[("GIT_DIR", &linked_dir), ("GIT_INDEX_FILE", &linked_index)]),
        ("linked", "other", &[("GIT_DIR", &linked_dir), ("GIT_INDEX_FILE", &linked_index)]),
    ];
    for (hooks_top, cwd, vars) in hooks.into_iter().chain(more_hooks) {
        started_in(&t.at(cwd), vars);
        for at in [hooks_top.to_string(), format!("{hooks_top}/sub")] {
            assert_eq!(seen_from(&t.at(&at)), t.hooks_index(hooks_top), "at {at}, started in {cwd} with {vars:?}");
        }
        for at in ["other", "user/nested"].into_iter().filter(|at| *at != cwd) {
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

/// `Ok(true)` when `work_in` leaves the inherited `var` to a command at `dir`, `Err` when it refuses.
fn reaches(var: &str, dir: &Path) -> Result<bool> {
    let mut cmd = Command::new("true");
    work_in(&mut cmd, dir)?;
    Ok(cmd.get_envs().all(|(name, value)| name != var || value.is_some()))
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_directory_in_no_repository_is_the_callers_only_in_a_work_tree_the_caller_named() {
    crate::run_in_own_process!();
    let t = Tree::new();
    for dir in ["home/plain", "outside", "dotfiles"] {
        std::fs::create_dir_all(t.at(dir)).unwrap();
    }
    let git_dir = |dir: &str| reaches("GIT_DIR", &t.at(dir));
    let user = t.at("user/.git");

    started_in(&t.at("home"), &[("GIT_DIR", &user), ("GIT_WORK_TREE", &t.at("home"))]);
    assert!(git_dir("home/plain").unwrap());
    assert!(!git_dir("outside").unwrap());
    git_dir("missing").expect("a missing directory is the spawn's own error");

    started_in(&t.at("home"), &[("GIT_DIR", &user)]);
    let refused = git_dir("home/plain").unwrap_err().to_string();
    assert!(refused.contains("cannot tell") && refused.contains("home/plain"), "{refused}");
    assert!(!git_dir("outside").unwrap());

    let dotfiles = t.at("dotfiles");
    git(&dotfiles, &["init", "-q", "--bare"]);
    git(&dotfiles, &["config", "core.bare", "false"]);
    git(&dotfiles, &["config", "core.worktree", t.at("home").to_str().unwrap()]);
    started_in(&t.at("home"), &[("GIT_DIR", &dotfiles)]);
    assert!(git_dir("home/plain").unwrap(), "git's config names the work tree");
    assert!(!git_dir("outside").unwrap());
    assert!(!git_dir("user").unwrap());
}

/// git hands a hook `GIT_WORK_TREE=.`, which says nothing once the hook has moved. Why: #3457.
#[test]
#[serial_test::serial]
fn a_dotfiles_work_tree_a_moved_hook_misplaces_is_refused_not_dropped() {
    crate::run_in_own_process!();
    let t = Tree::new();
    for dir in ["home/plain", "outside", "hooks"] {
        std::fs::create_dir_all(t.at(dir)).unwrap();
    }
    let (user, index, here) = (t.at("user/.git"), t.at("user/.git/next-index"), Path::new("."));
    let by_path = [("GIT_DIR", user.as_path()), ("GIT_WORK_TREE", here), ("GIT_INDEX_FILE", &index)];
    let by_step = [("GIT_DIR", Path::new("../user/.git")), ("GIT_WORK_TREE", here), ("GIT_INDEX_FILE", &index)];
    let elsewhere = [("GIT_DIR", Path::new("../user/.git")), ("GIT_WORK_TREE", &t.at("home")), ("GIT_INDEX_FILE", &index)];
    let anothers = [("GIT_DIR", Path::new(".git")), ("GIT_WORK_TREE", &t.at("home")), ("GIT_INDEX_FILE", &index)];
    for (cwd, vars) in [("hooks", by_path), ("hooks", by_step), ("", by_step), ("", elsewhere), ("other", anothers)] {
        started_in(&t.at(cwd), &vars);
        for at in ["home", "home/plain"] {
            let refused = reaches("GIT_INDEX_FILE", &t.at(at)).unwrap_err().to_string();
            assert!(refused.contains("cannot tell") && refused.contains("may have moved"), "{at} from {cwd:?}: {refused}");
        }
        assert!(!reaches("GIT_INDEX_FILE", &t.at("user/nested")).unwrap(), "a repository of its own");
    }
    // Above the work tree, where everything lies inside the misplaced one; and not moved, which looks the same.
    for (cwd, at) in [("", "home"), ("", "home/plain"), ("home", "home/plain")] {
        started_in(&t.at(cwd), &by_path);
        reaches("GIT_INDEX_FILE", &t.at(at)).expect_err(cwd);
    }
    assert!(reaches("GIT_INDEX_FILE", &t.at("home")).unwrap(), "where darkmux was started");
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_work_tree_stays_the_callers_choice() {
    crate::run_in_own_process!();
    let t = Tree::new();
    std::fs::create_dir(t.at("deploy")).unwrap();
    let tree_in_sub = || {
        let mut cmd = Command::new("true");
        work_in(&mut cmd, &t.at("user/sub")).unwrap();
        let tree = cmd.get_envs().find(|(var, _)| *var == "GIT_WORK_TREE").and_then(|(_, value)| value);
        tree.map(PathBuf::from)
    };
    started_in(&t.at("deploy"), &[("GIT_DIR", &t.at("user/.git")), ("GIT_WORK_TREE", &t.at("deploy"))]);
    assert_eq!(tree_in_sub(), Some(t.at("deploy")));
    started_in(&t.at("user"), &[("GIT_WORK_TREE", Path::new(".")), ("GIT_INDEX_FILE", &t.at("user/.git/next-index"))]);
    assert_eq!(tree_in_sub(), Some(t.at("user")));
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn variables_that_name_no_repository_are_refused_away_from_where_darkmux_was_started() {
    crate::run_in_own_process!();
    let t = Tree::new();
    std::fs::copy(t.at("user/.git/next-index"), t.at("tools-index")).unwrap();
    let cases: [(&str, &str, &Path, &str); 6] = [
        ("user/sub", "GIT_DIR", Path::new(".git"), "name no repository"),
        ("user", "GIT_DIR", &t.at("deleted"), "name no repository"),
        ("user/.git/hooks", "GIT_INDEX_FILE", Path::new(".git/next-index"), "names no file"),
        ("", "GIT_INDEX_FILE", Path::new(".git/next-index"), "names no file"),
        ("other", "GIT_INDEX_FILE", Path::new(".git/next-index"), "names no file"),
        ("user", "GIT_INDEX_FILE", &t.at("tools-index"), "in no git directory"),
    ];
    for (cwd, var, value, why) in cases {
        started_in(&t.at(cwd), &[(var, value)]);
        for at in ["linked", "linked/sub"] {
            let refused = reaches(var, &t.at(at)).unwrap_err().to_string();
            assert!(refused.contains("cannot tell") && refused.contains(why), "{var}={value:?} from {cwd}: {refused}");
        }
        assert!(reaches(var, &t.at(cwd)).unwrap(), "{var}={value:?} at {cwd}, where darkmux was started");
    }
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_command_where_darkmux_was_started_is_left_as_one_without_a_directory() {
    crate::run_in_own_process!();
    let t = Tree::new();
    let untouched = |dir: &Path| {
        let mut cmd = Command::new("true");
        work_in(&mut cmd, dir).unwrap();
        cmd.get_envs().count() == 0
    };
    started_in(&t.at("user"), &[("GIT_DIR", Path::new(".git")), ("GIT_INDEX_FILE", Path::new(".git/next-index"))]);
    assert!([Path::new("."), &t.at("user"), &t.at("link")].into_iter().all(untouched));
    assert!(!untouched(&t.at("user/sub")));

    // SAFETY: a process of its own.
    unsafe { std::env::set_var("PATH", t.at("other")) };
    assert!(untouched(&t.at("user")), "git is not asked");
    for at in ["user/sub", "other"] {
        let refused = reaches("GIT_DIR", &t.at(at)).unwrap_err().to_string();
        assert!(refused.contains("cannot tell") && refused.contains("git could not run"), "{refused}");
    }
}

/// git's default index is no news of the caller's, from wherever its hook has moved to. Why: #3457.
#[test]
#[serial_test::serial]
fn a_plain_commits_index_is_each_repositorys_own() {
    crate::run_in_own_process!();
    let t = Tree::new();
    for cwd in ["user", "user/.git/hooks", "", "other"] {
        started_in(&t.at(cwd), &[("GIT_INDEX_FILE", Path::new(".git/index"))]);
        for at in ["user/sub", "user/nested", "linked"] {
            assert!(!reaches("GIT_INDEX_FILE", &t.at(at)).unwrap(), "at {at}, started in {cwd:?}");
        }
    }
    started_in(&t.at("user"), &[("GIT_DIR", Path::new(".git")), ("GIT_INDEX_FILE", Path::new(".git/index"))]);
    assert!(reaches("GIT_DIR", &t.at("user/sub")).unwrap());
    assert!(!reaches("GIT_DIR", &t.at("other")).unwrap(), "GIT_DIR does name a repository");
    started_in(&t.at("user"), &[("GIT_NAMESPACE", Path::new("mine"))]);
    assert!(reaches("GIT_NAMESPACE", &t.at("other")).unwrap(), "it names no repository");
}

/// Why: #3457.
#[test]
#[serial_test::serial]
fn a_submodule_is_a_repository_of_its_own() {
    crate::run_in_own_process!();
    let t = Tree::new();
    git(&t.at("user"), &["submodule", "add", "-q", t.at("other").to_str().unwrap(), "module"]);
    let (module, index) = (t.at("user/.git/modules/module"), t.at("user/.git/index.lock"));
    std::fs::copy(t.at("user/.git/index"), &index).unwrap();
    for cwd in ["user/module", ""] {
        started_in(&t.at(cwd), &[("GIT_DIR", &module), ("GIT_INDEX_FILE", &module.join("index"))]);
        std::fs::create_dir_all(t.at("user/module/sub")).unwrap();
        assert!(reaches("GIT_INDEX_FILE", &t.at("user/module/sub")).unwrap());
        assert!(!reaches("GIT_INDEX_FILE", &t.at("user/sub")).unwrap());
    }
    started_in(&t.at("user"), &[("GIT_INDEX_FILE", &index)]);
    assert!(reaches("GIT_INDEX_FILE", &t.at("user/sub")).unwrap());
    assert!(!reaches("GIT_INDEX_FILE", &t.at("user/module")).unwrap());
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
