use super::*;
use darkmux_types::host_git::fixture::git;

/// Runs in its own process: the store follows the working directory and `$DARKMUX_HOME`.
struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Repo {
    /// `main` and `linked`, a real worktree of it, with `$DARKMUX_HOME` unset and `$HOME` in the temp dir.
    fn new() -> Self {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("main/src")).unwrap();
        git(&root.join("main"), &["init", "-q"]);
        git(&root.join("main"), &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&root.join("main"), &["worktree", "add", "-q", "../linked"]);
        unsafe {
            std::env::remove_var("DARKMUX_HOME");
            std::env::set_var("HOME", &root);
        }
        Self { _tmp: tmp, root }
    }

    fn enter(&self, rel: &str) {
        std::env::set_current_dir(self.root.join(rel)).unwrap();
    }

    fn record(&self, dir: &str, title: &str) -> PathBuf {
        let path = self.store(dir);
        lessons::add(&lessons::open_at(&path).unwrap(), title, "b", None, None).unwrap();
        path
    }

    fn store(&self, dir: &str) -> PathBuf {
        self.root.join(dir).join(".darkmux/lessons.db")
    }
}

/// Why: #3800.
#[test]
#[serial_test::serial]
fn one_store_serves_every_folder_and_worktree_and_the_home_override_wins() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    for here in ["main", "main/src", "linked"] {
        repo.enter(here);
        assert_eq!(lessons::repo_db_path().unwrap(), repo.store("main"), "from {here}");
    }
    unsafe { std::env::set_var("DARKMUX_HOME", repo.root.join("home")) };
    assert_eq!(lessons::repo_db_path().unwrap(), repo.root.join("home/lessons.db"));
    unsafe { std::env::remove_var("DARKMUX_HOME") };

    std::fs::create_dir_all(repo.root.join("plain")).unwrap();
    repo.enter("plain");
    assert_eq!(lessons::repo_db_path().unwrap(), repo.store("plain"), "outside a repository");
}

/// Why: #3800.
#[test]
#[serial_test::serial]
fn a_git_directory_is_refused_as_a_place_for_lessons() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    git(&repo.root, &["clone", "-q", "--bare", "main", "bare.git"]);
    repo.enter("bare.git");
    let err = lessons::repo_db_path().unwrap_err().to_string();
    assert!(err.contains("run this from a checkout"), "{err}");
}

/// Why: #3800.
#[test]
#[serial_test::serial]
fn a_store_left_in_a_worktree_or_a_subfolder_is_named_until_its_lessons_are_copied() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    repo.record("main", "in use");
    repo.enter("main");
    assert_eq!(stranded_stores(), [], "the store in use is not stranded");

    let (linked, sub) = (repo.record("linked", "old"), repo.record("main/src", "older"));
    lessons::add(&lessons::open_at(&linked).unwrap(), "in use", "b", None, None).unwrap();
    let missing = |path: &Path| StrandedStore { path: path.to_path_buf(), found: StrandedLessons::Missing(1) };
    assert_eq!(stranded_stores(), [missing(&linked)], "from the main checkout, only what is not already there");
    repo.enter("main/src");
    assert_eq!(stranded_stores(), [missing(&sub), missing(&linked)]);

    unsafe { std::env::set_var("HOME", repo.root.join("linked")) };
    assert_eq!(stranded_stores(), [missing(&sub)], "the global store is read already");
    unsafe { std::env::set_var("HOME", &repo.root) };

    repo.record("main", "old");
    assert_eq!(stranded_stores(), [missing(&sub)], "copied lessons are not stranded");
    unsafe { std::env::set_var("DARKMUX_HOME", &repo.root) };
    assert_eq!(stranded_stores(), [], "the override names the one store");
}

/// Why: #3800.
#[test]
#[serial_test::serial]
fn a_store_that_cannot_be_opened_is_named_with_the_reason() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    std::fs::create_dir_all(repo.root.join("linked/.darkmux")).unwrap();
    std::fs::write(repo.store("linked"), "not a database, and long enough to be read as a header").unwrap();
    repo.enter("linked");
    let found = stranded_stores();
    assert!(matches!(found.as_slice(), [StrandedStore { found: StrandedLessons::Unreadable(_), .. }]), "{found:?}");
    assert!(found[0].describe().contains("could not be opened"));
    assert_eq!(found[0].copy_command(), None, "nothing to copy from it");
}

/// Why: #3800.
#[test]
fn a_launch_names_the_first_store_and_how_many_more_in_one_line() {
    assert_eq!(launch_line(&[]), None);
    let store = |path: &str| StrandedStore { path: path.into(), found: StrandedLessons::Missing(2) };
    let one = launch_line(&[store("/a")]).unwrap();
    assert!(one.starts_with("/a holds 2 lesson(s)") && !one.contains("more like it"), "{one}");
    assert!(one.contains("darkmux memory lesson list") && !one.contains('\n'), "{one}");
    assert!(launch_line(&[store("/a"), store("/b"), store("/c")]).unwrap().contains("(and 2 more like it)"));
}

/// Why: #3800.
#[test]
#[serial_test::serial]
fn a_launch_says_it_once() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    repo.record("linked", "old");
    repo.enter("main");
    assert!(launch_notice().is_some());
    assert_eq!(launch_notice(), None);
}

/// Why: #3800.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_repository_at_home_is_known_through_a_link_and_keeps_its_folders_apart() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    std::os::unix::fs::symlink(repo.root.join("main"), repo.root.join("home")).unwrap();
    unsafe { std::env::set_var("HOME", repo.root.join("home")) };
    repo.enter("main/src");
    assert_eq!(lessons::repo_db_path().unwrap(), repo.store("main/src"));
    assert_eq!(lessons::repo_db_path_to_change().unwrap(), repo.store("main/src"));
    repo.record("main/src", "used from src");
    std::fs::create_dir_all(repo.root.join("main/src/deep")).unwrap();
    repo.enter("main/src/deep");
    assert_eq!(stranded_stores(), [], "work in src still reads that store");

    repo.enter("main");
    assert_eq!(lessons::repo_db_path().unwrap(), lessons::global_db_path());
    assert!(lessons::repo_db_path_to_change().unwrap_err().to_string().contains("pass --global"));
}
