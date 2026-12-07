use super::*;
use crate::phase_review::git::ReviewGit;

/// A throwaway repository with one commit on `main` holding `a.txt`,
/// set up without the operator's global or system config.
fn committed_repo() -> tempfile::TempDir {
    let repo = tempfile::TempDir::new().unwrap();
    for args in [&["init", "-q"][..], &["commit", "-q", "--allow-empty", "-m", "seed"]] {
        let out = std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(repo.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
    repo
}

fn git_for(repo: &Path) -> ReviewGit {
    ReviewGit::new(&darkmux_types::host_git::HostGit::run_written(repo.join(".git"), repo), std::time::Duration::from_secs(60))
}

/// The work tree's new files, as the review lists them.
fn listed(repo: &Path) -> UntrackedListing {
    list(&git_for(repo), Some(&[])).unwrap()
}

/// The listing keeps at most [`MAX_LISTED`] paths and, past them, is not
/// complete; a `dir/` entry is a nested repository, not a file.
#[test]
fn the_listing_keeps_a_bounded_number_of_paths_and_counts_them_all() {
    let mut raw = Vec::new();
    for i in 0..MAX_LISTED + 7 {
        raw.extend_from_slice(format!("f{i}\0").as_bytes());
    }
    raw.extend_from_slice(b"sub/\0");
    let listing = read_listing(crate::phase_review::git::split_entries(&raw, false, MAX_LISTED));
    assert_eq!(listing.files.len(), MAX_LISTED);
    assert!(!listing.is_complete(), "a listing past the cap read as complete");
    assert_eq!(listing.incomplete, vec![TOO_MANY_FILES]);
    let small = read_listing(crate::phase_review::git::split_entries(b"f\0sub/\0", false, MAX_LISTED));
    assert_eq!(small.unlisted, vec![(b"sub/".to_vec(), "a nested repository: its files are not listed")]);
    assert!(small.incomplete.is_empty());
}

/// Files past the budget are not read, and the note at the head names
/// each one with why. Files that fit are shown whole.
#[test]
fn a_file_over_the_budget_is_named_and_not_shown() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("small.rs"), "ok\n").unwrap();
    std::fs::write(repo.path().join("big.rs"), "x".repeat(5_000)).unwrap();
    let listing = listed(repo.path());
    assert_eq!(listing.files.len(), 2);
    let shown = render(repo.path(), &listing, 1_000);
    assert!(shown.diffs.contains("+++ b/small.rs\n@@ -0,0 +1 @@\n+ok\n"), "{}", shown.diffs);
    assert!(!shown.diffs.contains("big.rs"), "{}", shown.diffs);
    assert!(shown.note.contains("#   big.rs (over the review's budget)"), "{}", shown.note);
}

/// A symlink is shown as its target, never followed: a run's link to a
/// file outside the work tree does not put that file in the prompt.
#[cfg(unix)]
#[test]
fn a_new_symlink_shows_its_target_and_is_never_followed() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOP-SECRET\n").unwrap();
    std::os::unix::fs::symlink(&secret, repo.path().join("leak")).unwrap();
    let shown = render(repo.path(), &listed(repo.path()), 10_000);
    assert!(!shown.diffs.contains("TOP-SECRET"), "{}", shown.diffs);
    assert!(shown.diffs.contains(&format!("+{}\n\\ No newline at end of file", secret.display())), "{}", shown.diffs);
}

/// A file in a directory that resolves outside the work tree is not read.
#[cfg(unix)]
#[test]
fn a_file_whose_directory_resolves_outside_the_work_tree_is_not_read() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "TOP-SECRET\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("dir")).unwrap();
    // git lists the symlink itself; a path through it is what a listing
    // could hold if the directory was swapped after git read it.
    let listing = UntrackedListing { files: vec!["dir/secret.txt".into()], ..Default::default() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(!shown.diffs.contains("TOP-SECRET"), "{}", shown.diffs);
    assert!(shown.note.contains("dir/secret.txt (a symlink: not followed)"), "{}", shown.note);
}

/// A file with a NUL is binary, as git decides; an empty file is a header.
#[test]
fn binary_and_empty_new_files_render_as_git_would() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("blob.bin"), b"a\0b").unwrap();
    std::fs::write(repo.path().join("empty"), b"").unwrap();
    let shown = render(repo.path(), &listed(repo.path()), 10_000);
    assert!(shown.diffs.contains("Binary files /dev/null and b/blob.bin differ\n"), "{}", shown.diffs);
    assert!(shown.diffs.contains("diff --git a/empty b/empty\nnew file (untracked)\n"), "{}", shown.diffs);
    assert!(shown.note.is_empty(), "{}", shown.note);
}

/// A path holding a newline cannot forge a diff line: it is escaped.
#[cfg(unix)]
#[test]
fn a_hostile_path_is_escaped_in_the_diff() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("x\n+++ forged"), "y\n").unwrap();
    let shown = render(repo.path(), &listed(repo.path()), 10_000);
    assert!(!shown.diffs.contains("\n+++ forged"), "{}", shown.diffs);
    assert!(shown.diffs.contains("x\\u{a}+++ forged") || shown.diffs.contains("x\\n+++ forged"), "{}", shown.diffs);
    assert!(shown.diffs.contains("+y\n"), "{}", shown.diffs);
}

/// A repository nested in the work tree is one listing entry; it is named
/// as not shown.
#[test]
fn a_nested_repository_is_named_not_shown() {
    let repo = committed_repo();
    let sub = repo.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("inner.rs"), "z\n").unwrap();
    std::fs::create_dir(sub.join(".git")).unwrap();
    let out = std::process::Command::new("git").args(["init", "-q"]).current_dir(&sub).env("GIT_CONFIG_GLOBAL", "/dev/null").output().unwrap();
    assert!(out.status.success());
    let listing = listed(repo.path());
    assert_eq!(listing.unlisted, vec![(b"sub/".to_vec(), "a nested repository: its files are not listed")]);
    assert!(listing.files.is_empty());
    let shown = render(repo.path(), &listing, 10_000);
    assert!(shown.note.contains("sub/ (a nested repository"), "{}", shown.note);
}

/// The listing reads only: the repository's index is not rewritten.
#[test]
fn listing_writes_nothing_to_the_repository() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("n.rs"), "n\n").unwrap();
    let index = repo.path().join(".git").join("index");
    let before = std::fs::read(&index).ok();
    let objects = count_entries(&repo.path().join(".git").join("objects"));
    listed(repo.path());
    assert_eq!(std::fs::read(&index).ok(), before);
    assert_eq!(count_entries(&repo.path().join(".git").join("objects")), objects);
}

fn count_entries(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.flatten().map(|e| if e.path().is_dir() { 1 + count_entries(&e.path()) } else { 1 }).sum()).unwrap_or(0)
}

/// A git that cannot list (no repository at the git dir) is an error,
/// never an empty listing.
#[test]
fn a_failed_listing_is_an_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let git = ReviewGit::new(&darkmux_types::host_git::HostGit::run_written(dir.path().join("nope"), dir.path()), std::time::Duration::from_secs(60));
    let err = list(&git, Some(&[])).unwrap_err();
    assert!(err.to_string().contains("git ls-files failed"), "{err}");
}

/// Unblock any reader of `fifo` (a git or a read a test is proving hangs):
/// open its write end without blocking and close it.
#[cfg(unix)]
pub(crate) fn release_fifo(fifo: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    for _ in 0..20 {
        let _ = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// (#3740 review) The reader never follows a symlink at the file itself,
/// even when it was a regular file when listed (the check-then-open race):
/// a run's link to a private key never reaches the reviewer.
#[cfg(unix)]
#[test]
fn the_new_file_reader_never_follows_a_symlink() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("id_key"), "PRIVATE-KEY\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("id_key"), repo.path().join("leak")).unwrap();
    let got = read_new_file(&repo.path().canonicalize().unwrap(), Path::new("leak"), 10_000);
    assert!(got.as_ref().is_err_and(|why| why.contains("symlink")), "{:?}", got.map(|b| String::from_utf8_lossy(&b).into_owned()));
}

/// (#3740 review) The reader never blocks on a FIFO swapped in after the
/// listing: it is refused at once.
#[cfg(unix)]
#[test]
fn the_new_file_reader_never_blocks_on_a_fifo() {
    let repo = committed_repo();
    let fifo = repo.path().join("pipe");
    assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
    let root = repo.path().canonicalize().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read_new_file(&root, Path::new("pipe"), 10_000));
    });
    let got = rx.recv_timeout(std::time::Duration::from_secs(10));
    release_fifo(&fifo);
    let got = got.expect("reading a FIFO hung");
    assert!(got.as_ref().is_err_and(|why| why.contains("not a regular file")), "{got:?}");
}

/// (#3740 review) A FIFO, a socket and a link to an outside file among the
/// new files: none is read, the FIFO and socket are named as not shown,
/// the link shows its target, a plain file beside them is shown.
#[cfg(unix)]
#[test]
fn a_fifo_a_socket_and_an_outside_link_among_new_files_are_not_read() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("id_key"), "PRIVATE-KEY\n").unwrap();
    std::os::unix::fs::symlink(outside.path().join("id_key"), repo.path().join("leak")).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(repo.path().join("pipe")).status().unwrap().success());
    let _sock = std::os::unix::net::UnixListener::bind(repo.path().join("sock")).unwrap();
    std::fs::write(repo.path().join("ok.rs"), "ok\n").unwrap();
    let names = ["leak", "ok.rs", "pipe", "sock"];
    let listing = UntrackedListing { files: names.iter().map(|n| (*n).into()).collect(), ..Default::default() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(!shown.diffs.contains("PRIVATE-KEY"), "{}", shown.diffs);
    assert!(shown.diffs.contains("+ok\n"), "{}", shown.diffs);
    assert!(shown.diffs.contains(&format!("+{}\n", outside.path().join("id_key").display())), "{}", shown.diffs);
    assert!(shown.note.contains("#   pipe (not a regular file)"), "{}", shown.note);
    // A socket cannot be opened at all: named, never read.
    assert!(shown.note.contains("#   sock ("), "{}", shown.note);
    assert!(!shown.diffs.contains("b/sock") && !shown.diffs.contains("b/pipe"), "{}", shown.diffs);
}

/// (#3740 review) However many files are left out and however their names
/// escape, the note fits [`NOTE_RESERVE`], so cutting the prompt can never
/// cut a file the note does not name: past the room it counts the rest.
#[test]
fn the_note_never_outgrows_its_reserve() {
    let repo = committed_repo();
    let files: Vec<_> = (0..400).map(|i| format!("{}{i}", "\u{1}".repeat(250)).into()).collect();
    let listing = UntrackedListing { files, incomplete: vec![TOO_MANY_FILES], tool_caches: Vec::new(), unlisted: (0..60).map(|i| (format!("{}{i}/", "\u{2}".repeat(250)).into(), "a nested repository: its files are not listed")).collect() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(shown.note.len() <= NOTE_RESERVE, "{} bytes", shown.note.len());
    assert!(shown.note.contains("more"), "{}", shown.note);
}

/// Output the runner's cap cut is read only up to its cut note, its last
/// partial entry dropped, and marked truncated; a name that merely holds
/// the note's text in uncut output is a name.
#[test]
fn a_cut_listing_keeps_only_whole_entries_and_is_truncated() {
    let note = darkmux_crew::bounded_command::CUT_NOTE_PREFIX;
    let cut = format!("a\0b\0par\n{note}9 bytes]\ntail\0z\0");
    let got = crate::phase_review::git::split_entries(cut.as_bytes(), true, MAX_LISTED);
    assert_eq!(got.kept, vec![b"a".to_vec(), b"b".to_vec()]);
    assert!(got.truncated);
    let whole = format!("x\n{note}y\0");
    let got = crate::phase_review::git::split_entries(whole.as_bytes(), false, MAX_LISTED);
    assert_eq!(got.kept, vec![whole.trim_end_matches('\0').as_bytes().to_vec()]);
    assert!(!got.truncated);
}

/// When the tracked paths could not be read, an edited ignore file may
/// hide new files the listing cannot find: incomplete, never countable.
#[test]
fn unread_tracked_paths_make_the_listing_incomplete() {
    let repo = committed_repo();
    let listing = list(&git_for(repo.path()), None).unwrap();
    assert!(!listing.is_complete());
    assert!(listed(repo.path()).is_complete(), "a clean tree with its tracked paths read is complete");
}

/// (#3740 review 3) A link listed under a directory that was swapped for
/// a link to outside the tree after the listing: its target is never read
/// through the swapped directory.
#[cfg(unix)]
#[test]
fn a_link_under_a_swapped_directory_is_not_read() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink("/OUTSIDE-TARGET", outside.path().join("link")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("dir")).unwrap();
    let listing = UntrackedListing { files: vec!["dir/link".into()], ..Default::default() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(!shown.diffs.contains("OUTSIDE-TARGET"), "{}", shown.diffs);
    assert!(shown.note.contains("dir/link (a symlink: not followed)"), "{}", shown.note);
}

/// Directory prefixes compare without ASCII case; a name that is not all
/// ASCII (where case folding and normalization could make two spellings
/// one directory) counts as under the directory: fail closed.
#[test]
fn directory_prefixes_compare_without_case_and_fail_closed_on_non_ascii() {
    assert!(may_be_under(b"src/evil.rs", b"Src/"));
    assert!(!may_be_under(b"other/evil.rs", b"Src/"));
    assert!(may_be_under("\u{e4}/evil.rs".as_bytes(), "\u{c4}/".as_bytes()));
    assert!(may_be_under("a\u{301}/x".as_bytes(), "\u{e1}/".as_bytes()));
    assert!(may_be_under(b"anything", b""));
}

/// (#3740 review 4) A submodule path whose parent is a link (to an empty
/// directory outside) is never followed: a link on the way reads as
/// holding work. An absent path and an empty directory hold nothing.
#[cfg(unix)]
#[test]
fn a_submodule_path_under_a_link_reads_as_holding_work() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(outside.path().join("lib")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("vendor")).unwrap();
    assert!(holds_anything(repo.path(), Path::new("vendor/lib")));
    assert!(!holds_anything(repo.path(), Path::new("absent/lib")));
    std::fs::create_dir_all(repo.path().join("empty").join("lib")).unwrap();
    assert!(!holds_anything(repo.path(), Path::new("empty/lib")));
}

/// (#3740 review 5, 6) A tool cache is recognized only by its tool's
/// exact bytes, below the top, in that tool's own layout, holding no
/// tracked file; a venv needs its `pyvenv.cfg`.
#[test]
fn a_tool_cache_needs_the_exact_signature_layout_and_no_tracked_file() {
    let repo = committed_repo();
    let git = git_for(repo.path());
    let cache = repo.path().join(".pytest_cache");
    std::fs::create_dir_all(cache.join("v")).unwrap();
    std::fs::write(cache.join(".gitignore"), "# Created by pytest automatically.\n*\n").unwrap();
    assert_eq!(tool_cache(&git, b".pytest_cache/.gitignore").unwrap(), Some("pytest"));
    std::fs::write(repo.path().join(".gitignore"), "# Created by venv; see https://docs.python.org/3/library/venv.html\n*\n").unwrap();
    assert_eq!(tool_cache(&git, b".gitignore").unwrap(), None, "a venv at the top would hide every new file");
    std::fs::write(cache.join(".gitignore"), "# Created by pytest automatically.\n*\n\n").unwrap();
    assert_eq!(tool_cache(&git, b".pytest_cache/.gitignore").unwrap(), None, "one byte more is not the signature");
    std::fs::write(cache.join(".gitignore"), "# Created by pytest automatically.\n*\n").unwrap();
    std::fs::write(cache.join("evil.py"), "x").unwrap();
    assert_eq!(tool_cache(&git, b".pytest_cache/.gitignore").unwrap(), None, "a file pytest does not make there");
    std::fs::remove_file(cache.join("evil.py")).unwrap();

    let venv = repo.path().join("env");
    std::fs::create_dir_all(venv.join("bin")).unwrap();
    std::fs::write(venv.join(".gitignore"), "# Created by venv; see https://docs.python.org/3/library/venv.html\n*\n").unwrap();
    assert_eq!(tool_cache(&git, b"env/.gitignore").unwrap(), None, "a venv without pyvenv.cfg");
    std::fs::write(venv.join("pyvenv.cfg"), "home = /usr/bin").unwrap();
    assert_eq!(tool_cache(&git, b"env/.gitignore").unwrap(), Some("venv"));
    std::fs::write(venv.join("bin").join("tracked.py"), "x").unwrap();
    let out = std::process::Command::new("git").args(["add", "-f", "env/bin/tracked.py"]).current_dir(repo.path()).env("GIT_CONFIG_GLOBAL", "/dev/null").env_remove("GIT_CONFIG_COUNT").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(tool_cache(&git, b"env/.gitignore").unwrap(), None, "a directory holding a tracked file");
}

/// Version-directory names: dot-separated digits, with a part count when
/// asked.
#[test]
fn version_names_are_dotted_digits() {
    assert!(version_name("3.14", Some(2)));
    assert!(!version_name("3.14.1", Some(2)));
    assert!(version_name("0.16.1", None));
    assert!(!version_name("0.16.x", None));
    assert!(!version_name("", None));
    assert!(!version_name("evil", None));
}

/// A cache directory's entries are read without following a link: a
/// directory, or one above it, swapped for a link reads as no layout.
#[cfg(unix)]
#[test]
fn top_entries_never_follow_a_link() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(outside.path().join("v")).unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("cache")).unwrap();
    assert_eq!(top_entries(repo.path(), Path::new("cache")), None);
    std::fs::create_dir_all(repo.path().join("real").join("v")).unwrap();
    assert_eq!(top_entries(repo.path(), Path::new("real")), Some(vec![("v".to_string(), EntryKind::Dir)]));
}

/// (#3740 review 7) A cache tool's directory has its exact name; a venv's
/// any name.
#[test]
fn cache_directories_have_their_tools_exact_name() {
    assert!(named_for("pytest", b".pytest_cache/"));
    assert!(named_for("pytest", b"sub/.pytest_cache/"));
    assert!(!named_for("pytest", b"tests/"));
    assert!(!named_for("mypy", b"cache/"));
    assert!(named_for("ruff", b".ruff_cache/"));
    assert!(!named_for("ruff", b".Ruff_cache/"));
    assert!(named_for("venv", b"anything/"));
}

/// (#3740 review 7) pytest's `v/` holds only `cache/`, which holds only
/// the files pytest writes.
#[test]
fn pytest_values_hold_only_what_pytest_writes() {
    let repo = committed_repo();
    let c = repo.path().join(".pytest_cache");
    std::fs::create_dir_all(c.join("v").join("cache")).unwrap();
    for f in ["lastfailed", "nodeids", "stepwise"] {
        std::fs::write(c.join("v").join("cache").join(f), "{}").unwrap();
    }
    assert!(pytest_values_fit(repo.path(), Path::new(".pytest_cache")));
    std::fs::write(c.join("v").join("cache").join("xdist"), "{}").unwrap();
    assert!(!pytest_values_fit(repo.path(), Path::new(".pytest_cache")), "a key pytest does not write");
    std::fs::remove_file(c.join("v").join("cache").join("xdist")).unwrap();
    std::fs::write(c.join("v").join("main.rs"), "x").unwrap();
    assert!(!pytest_values_fit(repo.path(), Path::new(".pytest_cache")), "a file beside cache/");
    std::fs::remove_file(c.join("v").join("main.rs")).unwrap();
    std::fs::create_dir(c.join("v").join("cache").join("sub")).unwrap();
    assert!(!pytest_values_fit(repo.path(), Path::new(".pytest_cache")), "a directory in cache/");
}
