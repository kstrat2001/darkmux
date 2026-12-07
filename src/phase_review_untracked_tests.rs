use super::*;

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

fn git_for(repo: &Path) -> HostGit {
    HostGit::run_written(repo.join(".git"), repo)
}

/// The listing keeps at most [`MAX_LISTED`] paths and counts every one; a
/// `dir/` entry is a nested repository, not a file.
#[test]
fn the_listing_keeps_a_bounded_number_of_paths_and_counts_them_all() {
    let mut raw = Vec::new();
    for i in 0..MAX_LISTED + 7 {
        raw.extend_from_slice(format!("f{i}\0").as_bytes());
    }
    raw.extend_from_slice(b"sub/\0");
    let listing = read_listing(&raw[..]).unwrap();
    assert_eq!(listing.files.len(), MAX_LISTED);
    assert_eq!(listing.files_total, MAX_LISTED + 7);
    assert_eq!(listing.nested, vec!["sub/".to_string()]);
}

/// Files past the budget are not read, and the note at the head names
/// each one with why. Files that fit are shown whole.
#[test]
fn a_file_over_the_budget_is_named_and_not_shown() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("small.rs"), "ok\n").unwrap();
    std::fs::write(repo.path().join("big.rs"), "x".repeat(5_000)).unwrap();
    let listing = list(&git_for(repo.path())).unwrap();
    assert_eq!(listing.files_total, 2);
    let shown = render(repo.path(), &listing, 1_000);
    assert!(shown.diffs.contains("+++ b/small.rs\n@@ -0,0 +1 @@\n+ok\n"), "{}", shown.diffs);
    assert!(!shown.diffs.contains("big.rs"), "{}", shown.diffs);
    assert!(shown.note.contains("#   big.rs (5000 bytes, over the review's budget)"), "{}", shown.note);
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
    let shown = render(repo.path(), &list(&git_for(repo.path())).unwrap(), 10_000);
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
    let listing = UntrackedListing { files: vec!["dir/secret.txt".into()], files_total: 1, nested: vec![] };
    let shown = render(repo.path(), &listing, 10_000);
    assert!(!shown.diffs.contains("TOP-SECRET"), "{}", shown.diffs);
    assert!(shown.note.contains("dir/secret.txt (resolves outside the work tree)"), "{}", shown.note);
}

/// A file with a NUL is binary, as git decides; an empty file is a header.
#[test]
fn binary_and_empty_new_files_render_as_git_would() {
    let repo = committed_repo();
    std::fs::write(repo.path().join("blob.bin"), b"a\0b").unwrap();
    std::fs::write(repo.path().join("empty"), b"").unwrap();
    let shown = render(repo.path(), &list(&git_for(repo.path())).unwrap(), 10_000);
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
    let shown = render(repo.path(), &list(&git_for(repo.path())).unwrap(), 10_000);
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
    let listing = list(&git_for(repo.path())).unwrap();
    assert_eq!(listing.nested, vec!["sub/".to_string()]);
    assert_eq!(listing.files_total, 0);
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
    list(&git_for(repo.path())).unwrap();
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
    let err = list(&HostGit::run_written(dir.path().join("nope"), dir.path())).unwrap_err();
    assert!(err.to_string().contains("git ls-files --others failed"), "{err}");
}
