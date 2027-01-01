//! Bakes the build tag, full commit and kind: `DARKMUX_RELEASE` is a release, else a clean checkout at
//! `v<version>`, else the git SHA (`✱` when dirty), else empty. Why: #1129, #3373, #3380.
//! A rebuilt dev build can miss the `✱` until git's index or HEAD changes, to keep rebuilds cheap. Why: #3807.
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let git = git_state();
    let flagged = std::env::var_os("DARKMUX_RELEASE").is_some();
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
    // Why: #3373.
    let env_commit_raw = std::env::var("DARKMUX_COMMIT").ok();
    let env_commit = env_commit_raw
        .as_deref()
        .and_then(accepted_commit)
        .map(str::to_string);
    let (tag, kind) = build_tag(flagged, git.as_ref(), &version, env_commit.as_deref());
    println!("cargo:rustc-env=DARKMUX_BUILD_TAG={tag}");
    println!("cargo:rustc-env=DARKMUX_BUILD_KIND={kind}");
    println!("cargo:rustc-env=DARKMUX_BUILD_COMMIT={}", git.as_ref().map(|g| g.commit.as_str()).or(env_commit.as_deref()).unwrap_or(""));

    // Re-run when the release flag, the commit env or HEAD moves.
    println!("cargo:rerun-if-env-changed=DARKMUX_RELEASE");
    println!("cargo:rerun-if-env-changed=DARKMUX_COMMIT");
    for path in git_watch_paths() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    // A release claim must not outlive an unstaged edit, so a release watches the tracked tree.
    if kind == "release" && git.is_some() {
        for path in tracked_top_level() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

/// The repo's tracked top-level entries (folders and files), absolute.
fn tracked_top_level() -> Vec<PathBuf> {
    let (Some(root), Some(files)) = (git_stdout(&["rev-parse", "--show-toplevel"]), git_stdout(&["ls-files", "--full-name", ":/"]))
    else {
        return Vec::new();
    };
    let mut tops: Vec<&str> = files.lines().filter_map(|f| f.split('/').next()).collect();
    tops.sort_unstable();
    tops.dedup();
    tops.into_iter().map(|t| Path::new(&root).join(t)).filter(|p| p.exists()).collect()
}

/// The git files whose change may move the tag, asked of git (a worktree's `.git` is a file); only
/// existing paths, or cargo re-runs every build. Why: #2976.
fn git_watch_paths() -> Vec<PathBuf> {
    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let Some(out) = git_stdout(&["rev-parse", "--git-dir", "--git-common-dir"]) else {
        return Vec::new();
    };
    let mut dirs = out.lines().map(|l| manifest_dir.join(l.trim()));
    let (Some(git_dir), Some(common_dir)) = (dirs.next(), dirs.next()) else {
        return Vec::new();
    };
    // Tags too: tagging the release commit makes the build a release one.
    let mut paths = vec![
        git_dir.join("HEAD"),
        git_dir.join("index"),
        common_dir.join("refs").join("tags"),
        common_dir.join("packed-refs"),
    ];
    // A commit moves the branch ref, not `HEAD` itself (which stays
    // `ref: refs/heads/<branch>`). Detached HEAD has no ref to add.
    if let Some(head_ref) = git_stdout(&["symbolic-ref", "-q", "HEAD"]) {
        paths.push(common_dir.join(head_ref.trim()));
    }
    paths.retain(|p: &PathBuf| Path::exists(p));
    paths
}

/// Never acquire optional index locks in a build script that watches `.git/index` (#4023).
fn git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd
}

/// `git <args>`'s trimmed stdout, or `None` when git is missing or fails.
fn git_stdout(args: &[&str]) -> Option<String> {
    git_command()
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// What git says about the checkout being built.
struct GitState {
    commit: String,
    short: String,
    dirty: bool,
    tags: Vec<String>,
}

/// `None` when git is unavailable (no `.git`, no `git` binary, empty repo).
fn git_state() -> Option<GitState> {
    let commit = git_stdout(&["rev-parse", "HEAD"])?;
    let short = git_stdout(&["rev-parse", "--short", "HEAD"])?;
    let dirty = git_command()
        .args(["status", "--porcelain"])
        .output()
        .map(|o| porcelain_is_dirty(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or(false);
    let tags = git_stdout(&["tag", "--points-at", "HEAD"])
        .map(|t| t.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default();
    Some(GitState { commit, short, dirty, tags })
}

/// The marker cargo writes at the root of its own checkout for
/// `cargo install --git` (#3380): untracked, and not a change to the source.
const CARGO_CHECKOUT_MARKER: &str = "?? .cargo-ok";

/// Whether `git status --porcelain` output reports a change. Cargo's
/// checkout marker alone is not one; anything else, tracked or not, is.
fn porcelain_is_dirty(porcelain: &str) -> bool {
    porcelain.lines().any(|l| l != CARGO_CHECKOUT_MARKER)
}

/// The tag and the kind for a build: see the module doc for the precedence.
fn build_tag(
    flagged: bool,
    git: Option<&GitState>,
    version: &str,
    env_commit: Option<&str>,
) -> (String, &'static str) {
    match git {
        // Why: #3373.
        None if flagged => tarball_release(env_commit),
        None => (String::new(), ""),
        Some(g) if g.dirty => (format!("{}\u{2731}", g.short), "dev"),
        Some(g) if flagged || g.tags.iter().any(|t| *t == format!("v{version}")) => {
            (format!("release {}", g.short), "release")
        }
        Some(g) => (g.short.clone(), "dev"),
    }
}

/// No `.git`: `release <7>` from a full SHA, otherwise a bare `release`.
fn tarball_release(env_commit: Option<&str>) -> (String, &'static str) {
    match env_commit.and_then(accepted_commit) {
        Some(c) => (format!("release {}", &c[..7]), "release"),
        None => ("release".to_string(), "release"),
    }
}

/// A full git SHA (40 hex characters), whitespace ignored; it cannot tell a commit from a tag object.
fn accepted_commit(raw: &str) -> Option<&str> {
    let c = raw.trim();
    (c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit())).then_some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v5.6.0's commit (`git rev-parse v5.6.0^{commit}`), not the tag object.
    const SHA: &str = "69b8fc5032ecd872885780be0bf5b4f7f24844a8";

    #[test]
    fn no_git_flagged_with_env_commit_is_release_short() {
        let (tag, kind) = build_tag(true, None, "5.6.0", Some(SHA));
        assert_eq!(tag, "release 69b8fc5");
        assert_eq!(kind, "release");
    }

    #[test]
    fn no_git_flagged_without_env_commit_is_bare_release() {
        let (tag, kind) = build_tag(true, None, "5.6.0", None);
        assert_eq!((tag.as_str(), kind), ("release", "release"));
    }

    #[test]
    fn no_git_not_flagged_is_empty() {
        // An env commit does not make a non-release tarball a release.
        let (tag, kind) = build_tag(false, None, "5.6.0", Some(SHA));
        assert_eq!((tag.as_str(), kind), ("", ""));
        let (tag, kind) = build_tag(false, None, "5.6.0", None);
        assert_eq!((tag.as_str(), kind), ("", ""));
    }

    /// Why: #3380.
    #[test]
    fn cargo_checkout_marker_is_not_a_change() {
        assert!(!porcelain_is_dirty(""));
        assert!(!porcelain_is_dirty("?? .cargo-ok\n"));
        assert!(!porcelain_is_dirty("?? .cargo-ok"));
        // Any real change still marks the build dirty, marker or not.
        assert!(porcelain_is_dirty("?? .cargo-ok\n M src/lib.rs\n"));
        assert!(porcelain_is_dirty(" M src/lib.rs\n?? .cargo-ok\n"));
        assert!(porcelain_is_dirty("?? notes.txt\n"));
        assert!(porcelain_is_dirty("?? crates/x/.cargo-ok\n"));
    }

    /// (#3380) A clean cargo checkout of a tag has no tags of its own, so the
    /// release claim comes from `DARKMUX_RELEASE`; git still names the commit.
    #[test]
    fn flagged_clean_checkout_without_tags_is_release() {
        let git = GitState { commit: SHA.to_string(), short: SHA[..7].to_string(), dirty: false, tags: Vec::new() };
        assert_eq!(build_tag(true, Some(&git), "5.6.0", None), ("release 69b8fc5".to_string(), "release"));
        assert_eq!(build_tag(false, Some(&git), "5.6.0", None), ("69b8fc5".to_string(), "dev"));
    }

    #[test]
    fn env_commit_must_be_40_hex_chars() {
        for bad in [
            "",
            "   ",
            "69b8fc5",
            "not-a-commit",
            "69b8fc5032ecd872885780be0bf5b4f7f24844a8extra",
            "gggggggggggggggggggggggggggggggggggggggg",
            "fabfdc84603ed07115b8f971345c3a2645733ad",
        ] {
            let (tag, kind) = build_tag(true, None, "5.6.0", Some(bad));
            assert_eq!((tag.as_str(), kind), ("release", "release"), "{bad:?}");
        }
        let padded = "  69b8fc5032ecd872885780be0bf5b4f7f24844a8\n";
        let (tag, kind) = build_tag(true, None, "5.6.0", Some(padded));
        assert_eq!((tag.as_str(), kind), ("release 69b8fc5", "release"));
    }

    /// Why: #4023.
    #[test]
    fn git_command_status_does_not_rewrite_stat_dirty_index() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(dir.path())
                .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        let tracked = dir.path().join("f.txt");
        std::fs::write(&tracked, "hello\n").unwrap();
        run(&["add", "f.txt"]);
        run(&["commit", "-q", "-m", "init"]);

        // Make the tracked file stat-dirty (newer mtime, same content) without editing it;
        // without GIT_OPTIONAL_LOCKS=0, `git status --porcelain` refreshes and rewrites `.git/index`.
        let index = dir.path().join(".git").join("index");
        let before = std::fs::metadata(&index).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        std::fs::write(&tracked, "hello\n").unwrap();

        let clean_out = git_command()
            .current_dir(dir.path())
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(clean_out.status.success());
        assert!(!porcelain_is_dirty(&String::from_utf8_lossy(&clean_out.stdout)));
        let after = std::fs::metadata(&index).unwrap().modified().unwrap();
        assert_eq!(before, after, "git_command must not rewrite .git/index on stat-dirty files");

        // Real content edits are still reported dirty.
        std::fs::write(&tracked, "changed\n").unwrap();
        let dirty_out = git_command()
            .current_dir(dir.path())
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(porcelain_is_dirty(&String::from_utf8_lossy(&dirty_out.stdout)));
    }
}
