use super::*;
use darkmux_types::host_git::fixture::git;

/// Runs in its own process: the store follows the working directory and `$DARKMUX_HOME`.
struct Repo {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    recorded: std::cell::Cell<i64>,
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
        Self { _tmp: tmp, root, recorded: std::cell::Cell::new(0) }
    }

    fn enter(&self, rel: &str) {
        std::env::set_current_dir(self.root.join(rel)).unwrap();
    }

    fn record(&self, dir: &str, title: &str) -> PathBuf {
        let path = self.store(dir);
        let conn = lessons::open_at(&path).unwrap();
        let id = lessons::add(&conn, title, "b", None, None).unwrap();
        // Each at a time of its own, as lessons recorded by hand are.
        self.recorded.set(self.recorded.get() + 1);
        conn.execute("UPDATE lessons SET created_ts = ?1 WHERE id = ?2", [self.recorded.get(), id]).unwrap();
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
    assert_eq!(stranded_stores().unwrap(), [], "the store in use is not stranded");

    let (linked, sub) = (repo.record("linked", "old"), repo.record("main/src", "older"));
    lessons::add(&lessons::open_at(&linked).unwrap(), "in use", "b", None, None).unwrap();
    let missing = |path: &Path| {
        let title = if path == sub { "older" } else { "old" };
        StrandedStore { path: path.to_path_buf(), found: StrandedLessons::Unsettled { absent: vec![title.into()], differs: vec![] } }
    };
    assert_eq!(stranded_stores().unwrap(), [missing(&linked)], "from the main checkout, only what is not already there");
    repo.enter("main/src");
    assert_eq!(stranded_stores().unwrap(), [missing(&sub), missing(&linked)]);

    unsafe { std::env::set_var("HOME", repo.root.join("linked")) };
    assert_eq!(stranded_stores().unwrap(), [missing(&sub)], "the global store is read already");
    unsafe { std::env::set_var("HOME", &repo.root) };

    repo.record("main", "old");
    assert_eq!(stranded_stores().unwrap(), [missing(&sub)], "copied lessons are not stranded");
    unsafe { std::env::set_var("DARKMUX_HOME", &repo.root) };
    assert_eq!(stranded_stores().unwrap(), [], "the override names the one store");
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
    let found = stranded_stores().unwrap();
    assert!(matches!(found.as_slice(), [StrandedStore { found: StrandedLessons::Unreadable { .. }, .. }]), "{found:?}");
    assert!(found[0].describe().contains("could not be read"));
    assert_eq!(found[0].copy_command(), None, "nothing to copy from it");
}

/// Why: #3800.
#[test]
fn a_launch_names_the_first_store_and_how_many_more_in_one_line() {
    assert_eq!(launch_line(&[]), None);
    let store = |path: &str| StrandedStore {
        path: path.into(),
        found: StrandedLessons::Unsettled { absent: vec!["t".into()], differs: vec![] },
    };
    let one = launch_line(&[store("/a")]).unwrap();
    assert!(one.starts_with("/a is a lessons store darkmux no longer reads,") && !one.contains("more like it"), "{one}");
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
    let store = RepoStore::here().unwrap();
    assert!(launch_notice(&store).is_some());
    assert_eq!(launch_notice(&store), None);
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
    RepoStore::here().unwrap().refuse_if_shared().unwrap();
    repo.record("main/src", "used from src");
    std::fs::create_dir_all(repo.root.join("main/src/deep")).unwrap();
    repo.enter("main/src/deep");
    assert_eq!(stranded_stores().unwrap(), [], "work in src still reads that store");

    repo.enter("main");
    assert_eq!(lessons::repo_db_path().unwrap(), lessons::global_db_path());
    assert!(RepoStore::here().unwrap().refuse_if_shared().unwrap_err().to_string().contains("pass --global"));
}

/// Why: #3801.
#[test]
fn each_reason_a_store_was_not_read_has_its_own_cause() {
    let sqlite = |code| anyhow::Error::from(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)).context("reading");
    for (code, cause) in [
        (rusqlite::ffi::SQLITE_BUSY, Cause::InUse),
        (rusqlite::ffi::SQLITE_LOCKED, Cause::InUse),
        (rusqlite::ffi::SQLITE_CANTOPEN, Cause::NoAccess),
        (rusqlite::ffi::SQLITE_PERM, Cause::NoAccess),
        (rusqlite::ffi::SQLITE_NOTADB, Cause::Broken),
        (rusqlite::ffi::SQLITE_CORRUPT, Cause::Broken),
    ] {
        assert_eq!(cause_of(&sqlite(code)), cause);
    }
    assert_eq!(cause_of(&anyhow::anyhow!("anything else")), Cause::Broken);
}

/// A title can come from a repository someone else wrote. Why: #3801.
#[test]
fn titles_are_quoted_escaped_and_counted_past_the_first_few() {
    let titles: Vec<String> = ["a\u{1b}[2J", "b\nc", "3", "4", "5", "6", "7"].map(String::from).into();
    assert_eq!(quoted_titles(&titles[..2]), r#""a\u{1b}[2J", "b\nc""#);
    assert_eq!(quoted_titles(&titles).matches(", ").count(), 5);
    assert!(quoted_titles(&titles).ends_with("and 2 more"));
}

/// Nothing can be said about older stores without the lessons to compare them with. Why: #3801.
#[test]
#[serial_test::serial]
fn a_store_in_use_that_cannot_be_read_is_an_error_not_a_notice() {
    darkmux_types::run_in_own_process!();
    let repo = Repo::new();
    repo.record("linked", "old");
    std::fs::create_dir_all(repo.root.join("main/.darkmux")).unwrap();
    std::fs::write(repo.store("main"), "not a database, and long enough to be read as a header").unwrap();
    repo.enter("main");
    assert!(stranded_stores().is_err());
    assert_eq!(launch_notice(&RepoStore::here().unwrap()), None);
}
