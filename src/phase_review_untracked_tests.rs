use super::*;
use crate::phase_review::git::ReviewGit;

/// Auto maintenance off: a detached maintenance run can still be writing in `.git` while a test reads it.
fn committed_repo() -> tempfile::TempDir {
    let repo = tempfile::TempDir::new().unwrap();
    for args in [&["init", "-q"][..], &["commit", "-q", "--allow-empty", "-m", "seed"]] {
        let out = std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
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

fn listed(repo: &Path) -> UntrackedListing {
    list(&git_for(repo), Some(&[])).unwrap()
}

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

#[cfg(unix)]
#[test]
fn a_file_whose_directory_resolves_outside_the_work_tree_is_not_read() {
    let repo = committed_repo();
    let outside = tempfile::TempDir::new().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "TOP-SECRET\n").unwrap();
    std::os::unix::fs::symlink(outside.path(), repo.path().join("dir")).unwrap();
    // A path through the symlink: what a listing could hold if the directory was swapped after the read.
    let listing = UntrackedListing { files: vec!["dir/secret.txt".into()], ..Default::default() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(!shown.diffs.contains("TOP-SECRET"), "{}", shown.diffs);
    assert!(shown.note.contains("dir/secret.txt (a symlink: not followed)"), "{}", shown.note);
}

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

#[test]
fn listing_writes_nothing_to_the_repository() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("n.rs"), "n\n").unwrap();
    std::fs::create_dir(repo.path().join("sub")).unwrap();
    std::fs::write(repo.path().join("sub").join(".gitignore"), "*\n").unwrap();
    let git_dir = repo.path().join(".git");
    let index_before = std::fs::read(git_dir.join("index")).ok();
    let before = paths_under(&git_dir);
    listed(repo.path());
    let after = paths_under(&git_dir);
    let added: Vec<_> = after.difference(&before).collect();
    let removed: Vec<_> = before.difference(&after).collect();
    assert!(added.is_empty() && removed.is_empty(), "the listing changed .git: added {added:?}, removed {removed:?}");
    assert_eq!(std::fs::read(git_dir.join("index")).ok(), index_before, "the listing rewrote the index");
}

fn paths_under(dir: &Path) -> std::collections::BTreeSet<PathBuf> {
    let mut out = std::collections::BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push(path.clone());
            }
            out.insert(path.strip_prefix(dir).unwrap().to_path_buf());
        }
    }
    out
}

#[test]
fn a_failed_listing_is_an_error() {
    let dir = tempfile::TempDir::new().unwrap();
    let git = ReviewGit::new(&darkmux_types::host_git::HostGit::run_written(dir.path().join("nope"), dir.path()), std::time::Duration::from_secs(60));
    let err = list(&git, Some(&[])).unwrap_err();
    assert!(err.to_string().contains("git ls-files failed"), "{err}");
}

#[cfg(unix)]
pub(crate) fn release_fifo(fifo: &Path) {
    use std::os::unix::fs::OpenOptionsExt;
    for _ in 0..20 {
        let _ = std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(fifo);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Why: #3740.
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

/// Why: #3740.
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

/// Why: #3740.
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
    // A socket cannot be opened at all.
    assert!(shown.note.contains("#   sock ("), "{}", shown.note);
    assert!(!shown.diffs.contains("b/sock") && !shown.diffs.contains("b/pipe"), "{}", shown.diffs);
}

/// Why: #3740.
#[test]
fn the_note_never_outgrows_its_reserve() {
    let repo = committed_repo();
    let files: Vec<_> = (0..400).map(|i| format!("{}{i}", "\u{1}".repeat(250)).into()).collect();
    let listing = UntrackedListing { files, incomplete: vec![TOO_MANY_FILES], tool_ignore_lines: Vec::new(), unlisted: (0..60).map(|i| (format!("{}{i}/", "\u{2}".repeat(250)).into(), "a nested repository: its files are not listed")).collect() };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(shown.note.len() <= NOTE_RESERVE, "{} bytes", shown.note.len());
    assert!(shown.note.contains("more"), "{}", shown.note);
}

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

#[test]
fn unread_tracked_paths_make_the_listing_incomplete() {
    let repo = committed_repo();
    let listing = list(&git_for(repo.path()), None).unwrap();
    assert!(!listing.is_complete());
    assert!(listed(repo.path()).is_complete(), "a clean tree with its tracked paths read is complete");
}

/// Why: #3740.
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

#[test]
fn directory_prefixes_compare_without_case_and_fail_closed_on_non_ascii() {
    assert!(may_be_under(b"src/evil.rs", b"Src/"));
    assert!(!may_be_under(b"other/evil.rs", b"Src/"));
    assert!(may_be_under("\u{e4}/evil.rs".as_bytes(), "\u{c4}/".as_bytes()));
    assert!(may_be_under("a\u{301}/x".as_bytes(), "\u{e1}/".as_bytes()));
    assert!(may_be_under(b"anything", b""));
}

/// Why: #3740.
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


/// Why: #3740.
#[test]
fn tool_ignore_lines_name_tool_directories_only() {
    let files: Vec<Vec<u8>> = [".venv/.gitignore", "sub/.pytest_cache/.gitignore", "tests/.gitignore", ".gitignore", ".venv/.gitignore"]
        .iter()
        .map(|f| f.as_bytes().to_vec())
        .collect();
    assert_eq!(tool_ignore_lines(files.iter()), vec![".pytest_cache/".to_string(), ".venv/".to_string()]);
}

/// Why: #3740.
#[test]
fn every_refusal_reads_as_its_reason_naming_no_path() {
    use darkmux_crew::contained_file::ContainedFileError as E;
    let refused = |why: &str| refusal(&E::Refused(why.to_string()));
    assert_eq!(refusal(&E::NotFound), "gone");
    assert_eq!(refusal(&E::Io(std::io::Error::other("disk on fire"))), "unreadable");
    assert_eq!(refused("`p` is not a regular file"), "not a regular file");
    assert_eq!(refused("`p` exceeds the 9-byte read cap"), "over the review's budget");
    assert_eq!(refused("`p` is a symlink (not followed)"), "a symlink: not followed");
    assert_eq!(refused("`../p` escapes the directory (only plain relative names are read)"), "refused: it escapes the work tree");
    assert_eq!(refused("`d` is not a directory"), "refused: it escapes the work tree");
}
