use super::*;
use crate::host_git::fixture::git;

struct Repos {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Repos {
    /// `main`, one commit, and `linked`, a worktree of it.
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("main/src/deep")).unwrap();
        git(&root.join("main"), &["init", "-q"]);
        git(&root.join("main"), &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&root.join("main"), &["worktree", "add", "-q", "../linked"]);
        Self { _tmp: tmp, root }
    }

    fn at(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }
}

/// Why: #846, #3800.
#[test]
fn every_worktree_and_folder_of_a_repository_names_the_main_one() {
    let repos = Repos::new();
    std::fs::create_dir_all(repos.at("linked/src")).unwrap();
    for here in ["main", "main/src/deep", "linked", "linked/src"] {
        assert_eq!(repo_checkout(&repos.at(here)), Some(repos.at("main")), "from {here}");
    }
    assert_eq!(Checkouts::around(&repos.at("linked")).unwrap().all, [repos.at("main"), repos.at("linked")]);
    assert_eq!(current_checkout(&repos.at("linked/src")), Some(repos.at("linked")));
}

/// Why: #3800.
#[test]
fn a_submodule_is_its_own_repository_from_its_checkout_and_its_worktrees() {
    let repos = Repos::new();
    std::fs::create_dir_all(repos.at("super")).unwrap();
    git(&repos.at("super"), &["init", "-q"]);
    git(&repos.at("super"), &["submodule", "--quiet", "add", repos.at("main").to_str().unwrap(), "mod"]);
    git(&repos.at("super/mod"), &["worktree", "add", "-q", "../../mod-linked"]);
    for here in ["super/mod", "mod-linked"] {
        assert_eq!(repo_checkout(&repos.at(here)), Some(repos.at("super/mod")), "from {here}");
    }
    assert_eq!(repo_checkout(&repos.at("super")), Some(repos.at("super")));
}

/// Neither has one main checkout to name. Why: #3800.
#[test]
fn a_bare_repository_and_a_separate_git_dir_name_the_current_worktree() {
    let repos = Repos::new();
    git(&repos.root, &["clone", "-q", "--bare", "main", "bare.git"]);
    git(&repos.at("bare.git"), &["worktree", "add", "-q", "../of-bare"]);
    std::fs::create_dir_all(repos.at("dotgit")).unwrap();
    git(&repos.root, &["clone", "-q", "--bare", "main", "dotgit/.git"]);
    git(&repos.at("dotgit"), &["worktree", "add", "-q", "../of-dotgit"]);
    git(&repos.root, &["init", "-q", "--separate-git-dir", "sep.git", "sep"]);
    for here in ["of-bare", "of-dotgit", "sep"] {
        assert_eq!(repo_checkout(&repos.at(here)), Some(repos.at(here)), "from {here}");
    }
    assert_eq!(Checkouts::around(&repos.at("of-bare")).unwrap().all, [repos.at("of-bare")], "the bare repository is no checkout");
}

/// Why: #3800.
#[test]
fn a_git_directory_is_never_a_checkout() {
    let repos = Repos::new();
    git(&repos.root, &["clone", "-q", "--bare", "main", "bare.git"]);
    for (here, inside) in [("bare.git", true), ("bare.git/refs", true), ("main", false), ("", false)] {
        assert_eq!(inside_git_dir(&repos.at(here)), inside, "{here}");
    }
    assert_eq!(repo_checkout(&repos.at("bare.git")), None);
    assert_eq!(repo_checkout(&repos.root), None, "no repository at all");
}

/// Why: #3800, #3743.
#[test]
fn the_repository_a_mission_uses_is_the_bare_one_from_every_worktree_of_it() {
    let repos = Repos::new();
    git(&repos.root, &["clone", "-q", "--bare", "main", "bare.git"]);
    git(&repos.at("bare.git"), &["worktree", "add", "-q", "../of-bare"]);
    std::fs::create_dir_all(repos.at("proj")).unwrap();
    std::fs::write(repos.at("proj/.git"), "gitdir: ../bare.git\n").unwrap();
    for here in ["proj", "bare.git/refs", "of-bare"] {
        assert_eq!(main_repository(&repos.at(here)), Some(repos.at("bare.git")), "from {here}");
    }
    for here in ["main", "linked"] {
        assert_eq!(main_repository(&repos.at(here)), Some(repos.at("main")), "from {here}");
    }
    assert_eq!(main_repository(&repos.root), None);
}

/// Why: #907.
#[test]
fn an_odd_path_is_found_as_it_is_spelled() {
    let repos = Repos::new();
    for name in ["ends in space ", "caf\u{e9}", "a\ttab", "quo\"te", "new\nline"] {
        let repo = repos.at(name);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q"]);
        assert_eq!(repo_checkout(&repo.join("src")), Some(repo), "{name:?}");
    }
}

#[test]
fn the_list_is_read_in_order_with_its_bare_marks() {
    let raw = b"worktree /srv/r.git\nbare\n\nworktree /w/a \nHEAD 1\nbranch refs/heads/a\n\n";
    let want = [
        Worktree { path: "/srv/r.git".into(), bare: true },
        Worktree { path: "/w/a ".into(), bare: false },
    ];
    assert_eq!(parse_worktrees(raw), want);
    assert_eq!(parse_worktrees(b""), []);
    assert_eq!(parse_worktrees(b"worktree \nHEAD abc\n"), []);
    assert_eq!(parse_worktrees(b"HEAD abc\nbare\n"), []);
}

/// Why: #907.
#[test]
fn a_c_quoted_path_is_decoded() {
    for (raw, path) in [
        (r#""/home/me/my repo""#, "/home/me/my repo"),
        (r#""/tmp/a\tb\\c\"d\n\r""#, "/tmp/a\tb\\c\"d\n\r"),
        (r#""/tmp/caf\303\2519""#, "/tmp/caf\u{e9}9"),
        ("/plain/a\\tb", "/plain/a\\tb"),
        ("\"", "\""),
    ] {
        assert_eq!(decode_git_path(raw.as_bytes()), PathBuf::from(path), "{raw}");
    }
}
