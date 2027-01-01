//! What a project's repository may carry in its `.darkmux/`, the one list every reader and `darkmux doctor` go
//! by, and the one verified read of such a file from a commit. Why: #4056.

use crate::host_git::HostGit;
use std::path::{Path, PathBuf};

/// Where a project's roles live in its repository: `<id>.json` and `<id>.md`.
pub const ROLES_DIR: &str = ".darkmux/roles";

/// The entries darkmux reads from a repository's `.darkmux/`; anything else there is never read.
pub const PROJECT_ENTRIES: &[&str] =
    &["lessons.db", "lessons.db-wal", "lessons.db-shm", "lessons.db-journal", "conventions.json", "preview.json", "roles"];

pub fn is_project_entry(name: &str) -> bool {
    PROJECT_ENTRIES.contains(&name)
}

/// Why a committed file was not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommittedRefusal {
    NotFound(String),
    Symlink(String),
    /// Not a regular file, not the commit it claims, or an object that does not hash back to its id.
    Invalid(String),
    TooLarge(String),
    Unreadable(String),
}

impl std::fmt::Display for CommittedRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound(m) | Self::Symlink(m) | Self::Invalid(m) | Self::TooLarge(m) | Self::Unreadable(m) => {
                f.write_str(m)
            }
        }
    }
}

/// The git dir darkmux recorded for a work copy (`<base>/.<name>.gitdir`), as (git dir, work tree), both
/// canonical: a real directory outside the work tree, never found through the tree's own `.git`. Why: #4056.
pub fn recorded_git_dir(record: &Path, work_tree: &Path) -> Option<(PathBuf, PathBuf)> {
    if !std::fs::symlink_metadata(record).ok()?.is_file() {
        return None;
    }
    let git_dir = PathBuf::from(std::fs::read_to_string(record).ok()?.trim_end_matches('\n'));
    if !std::fs::symlink_metadata(&git_dir).ok()?.is_dir() {
        return None;
    }
    let (canon_git, canon_tree) = (git_dir.canonicalize().ok()?, work_tree.canonicalize().ok()?);
    (!canon_git.starts_with(&canon_tree)).then_some((canon_git, canon_tree))
}

/// How a project's committed files are read: through the git dir darkmux holds for a workspace it made,
/// else the operator's own checkout at `workdir`. Why: #4056.
pub fn project_git(workdir: &Path) -> HostGit {
    let held = workdir.parent().zip(workdir.file_name().and_then(|n| n.to_str())).and_then(|(base, name)| {
        recorded_git_dir(&base.join(format!(".{name}.gitdir")), workdir)
    });
    match held {
        Some((git_dir, _)) => HostGit::held_git_dir(git_dir),
        None => HostGit::trusted(workdir),
    }
}

pub fn is_commit_sha(r: &str) -> bool {
    matches!(r.len(), 40 | 64) && r.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// `path`'s bytes in `commit`: every folder a real tree, the file a regular blob within `cap`, and every object
/// hashing back to its id, so no link, replace ref or planted object delivers other bytes. Why: #3460, #4056.
pub fn read_committed(git: &HostGit, commit: &str, path: &str, cap: u64) -> Result<Vec<u8>, CommittedRefusal> {
    let segments = checked_path(commit, path)?;
    let (file, folders) = segments.split_last().expect("split always yields one segment");
    let mut tree = root_tree(git, commit)?;
    for (i, folder) in folders.iter().enumerate() {
        tree = folder_tree(git, &tree, folder, (&segments[..=i].join("/"), path, commit))?;
    }
    let entry = entry_in(git, &tree, file)?.ok_or_else(|| not_found(path, commit))?;
    file_blob(git, &entry, (path, commit), cap)
}

fn checked_path<'a>(commit: &str, path: &'a str) -> Result<Vec<&'a str>, CommittedRefusal> {
    if !is_commit_sha(commit) {
        return Err(CommittedRefusal::Invalid(format!("{commit:?} is not a full commit SHA")));
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(CommittedRefusal::Invalid(format!("{path:?} is not a plain relative path")));
    }
    Ok(segments)
}

fn folder_tree(git: &HostGit, tree: &str, folder: &str, (at, path, commit): (&str, &str, &str)) -> Result<String, CommittedRefusal> {
    let entry = entry_in(git, tree, folder)?.ok_or_else(|| not_found(path, commit))?;
    let next = match entry.mode.as_str() {
        "040000" => entry.oid,
        "120000" => return Err(CommittedRefusal::Symlink(format!("{at} is a symlink in commit {commit}; refusing"))),
        _ => return Err(not_found(path, commit)),
    };
    verified_object(git, "tree", &next)?;
    Ok(next)
}

fn file_blob(git: &HostGit, entry: &Entry, (path, commit): (&str, &str), cap: u64) -> Result<Vec<u8>, CommittedRefusal> {
    match entry.mode.as_str() {
        "120000" => return Err(CommittedRefusal::Symlink(format!("{path} is a symlink in commit {commit}; refusing"))),
        "100644" | "100755" => {}
        _ => return Err(CommittedRefusal::Invalid(format!("{path} in commit {commit} is not a regular file"))),
    }
    match entry.size.parse::<u64>() {
        Ok(n) if n <= cap => verified_object(git, "blob", &entry.oid),
        _ => Err(CommittedRefusal::TooLarge(format!("{path} in commit {commit} is larger than {cap} bytes"))),
    }
}

fn not_found(path: &str, commit: &str) -> CommittedRefusal {
    CommittedRefusal::NotFound(format!("no {path} in commit {commit}"))
}

fn root_tree(git: &HostGit, commit: &str) -> Result<String, CommittedRefusal> {
    let body = verified_object(git, "commit", commit)?;
    let root = String::from_utf8_lossy(&body)
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("tree "))
        .map(str::to_string)
        .ok_or_else(|| CommittedRefusal::Invalid(format!("commit {commit} names no tree")))?;
    verified_object(git, "tree", &root)?;
    Ok(root)
}

struct Entry {
    mode: String,
    oid: String,
    size: String,
}

/// One verified tree at a time, so a forged folder never makes a file read as missing. Why: #3573.
fn entry_in(git: &HostGit, tree: &str, name: &str) -> Result<Option<Entry>, CommittedRefusal> {
    let out = git
        .output(&["ls-tree", "-l", tree, "--", name])
        .map_err(|e| CommittedRefusal::Unreadable(format!("listing tree {tree}: {e}")))?;
    if !out.status.success() {
        return Err(CommittedRefusal::Unreadable(format!(
            "listing tree {tree}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    let listed = String::from_utf8_lossy(&out.stdout);
    Ok(listed.lines().find_map(|line| {
        let (meta, path) = line.split_once('\t')?;
        if path != name {
            return None;
        }
        let fields: Vec<&str> = meta.split_whitespace().collect();
        Some(Entry {
            mode: fields.first()?.to_string(),
            oid: fields.get(2)?.to_string(),
            size: fields.get(3).copied().unwrap_or("-").to_string(),
        })
    }))
}

/// Refused unless its content hashes back to `oid` (the repository's own hash, no filters). Why: #3460.
fn verified_object(git: &HostGit, kind: &str, oid: &str) -> Result<Vec<u8>, CommittedRefusal> {
    use std::io::Write;
    let unreadable = |e: String| CommittedRefusal::Unreadable(format!("reading {kind} {oid}: {e}"));
    let read = git.output(&["cat-file", kind, oid]).map_err(|e| unreadable(e.to_string()))?;
    if !read.status.success() {
        return Err(unreadable(String::from_utf8_lossy(&read.stderr).trim().to_string()));
    }
    let mut hash = git
        .command(&["hash-object", "-t", kind, "--no-filters", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| unreadable(e.to_string()))?;
    if let Some(mut stdin) = hash.stdin.take() {
        stdin.write_all(&read.stdout).map_err(|e| unreadable(e.to_string()))?;
    }
    let hashed = hash.wait_with_output().map_err(|e| unreadable(e.to_string()))?;
    if String::from_utf8_lossy(&hashed.stdout).trim() != oid {
        return Err(CommittedRefusal::Invalid(format!(
            "{kind} {oid} in the repository does not match its content; refusing it"
        )));
    }
    Ok(read.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repo_with(files: &[(&str, &str)]) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q"]);
        for (path, text) in files {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "start"]);
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        (dir, head)
    }

    #[test]
    fn reads_the_committed_bytes_not_the_working_file() {
        let (dir, head) = repo_with(&[(".darkmux/roles/a.md", "committed")]);
        std::fs::write(dir.path().join(".darkmux/roles/a.md"), "edited").unwrap();
        let got = read_committed(&HostGit::trusted(dir.path()), &head, ".darkmux/roles/a.md", 1024).unwrap();
        assert_eq!(got, b"committed");
    }

    #[test]
    fn an_object_git_cannot_read_is_unreadable() {
        let (dir, _) = repo_with(&[("a", "x")]);
        let git = HostGit::trusted(dir.path());
        let ghost = "0123456789abcdef0123456789abcdef01234567";
        assert!(matches!(entry_in(&git, ghost, "a"), Err(CommittedRefusal::Unreadable(_))));
        assert!(matches!(verified_object(&git, "blob", ghost), Err(CommittedRefusal::Unreadable(_))));
    }

    #[test]
    fn an_object_whose_bytes_do_not_hash_to_its_name_is_refused() {
        let (dir, _) = repo_with(&[("a", "x")]);
        let real = git(dir.path(), &["hash-object", "-w", "a"]);
        std::fs::write(dir.path().join("b"), "other").unwrap();
        let named = git(dir.path(), &["hash-object", "b"]);
        let objects = dir.path().join(".git/objects");
        std::fs::create_dir_all(objects.join(&named[..2])).unwrap();
        std::fs::copy(objects.join(&real[..2]).join(&real[2..]), objects.join(&named[..2]).join(&named[2..])).unwrap();
        let got = verified_object(&HostGit::trusted(dir.path()), "blob", &named);
        assert!(matches!(got, Err(CommittedRefusal::Invalid(ref why)) if why.contains("does not match")), "{got:?}");
    }

    #[test]
    fn a_missing_file_or_folder_is_not_found() {
        let (dir, head) = repo_with(&[("README", "x")]);
        let git = HostGit::trusted(dir.path());
        assert!(matches!(read_committed(&git, &head, ".darkmux/roles/a.md", 1024), Err(CommittedRefusal::NotFound(_))));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_folder_or_file_is_refused() {
        let (dir, _) = repo_with(&[("elsewhere/a.md", "secret")]);
        std::fs::create_dir_all(dir.path().join(".darkmux")).unwrap();
        std::os::unix::fs::symlink("../elsewhere", dir.path().join(".darkmux/roles")).unwrap();
        std::os::unix::fs::symlink("elsewhere/a.md", dir.path().join("link.md")).unwrap();
        git(dir.path(), &["add", "-A"]);
        git(dir.path(), &["commit", "-qm", "links"]);
        let head = git(dir.path(), &["rev-parse", "HEAD"]);
        let git = HostGit::trusted(dir.path());
        assert!(matches!(read_committed(&git, &head, ".darkmux/roles/a.md", 1024), Err(CommittedRefusal::Symlink(_))));
        assert!(matches!(read_committed(&git, &head, "link.md", 1024), Err(CommittedRefusal::Symlink(_))));
    }

    #[test]
    fn a_file_past_the_cap_is_refused() {
        let (dir, head) = repo_with(&[(".darkmux/roles/a.md", "0123456789")]);
        let got = read_committed(&HostGit::trusted(dir.path()), &head, ".darkmux/roles/a.md", 9);
        assert!(matches!(got, Err(CommittedRefusal::TooLarge(_))), "{got:?}");
    }

    #[test]
    fn a_path_that_climbs_or_a_short_commit_is_refused() {
        let (dir, head) = repo_with(&[("a", "x")]);
        let git = HostGit::trusted(dir.path());
        assert!(matches!(read_committed(&git, &head, "../a", 9), Err(CommittedRefusal::Invalid(_))));
        assert!(matches!(read_committed(&git, &head[..7], "a", 9), Err(CommittedRefusal::Invalid(_))));
    }

    #[test]
    fn preview_and_roles_are_project_entries() {
        assert!(is_project_entry("preview.json") && is_project_entry("roles") && is_project_entry("conventions.json"));
        assert!(!is_project_entry("config.json") && !is_project_entry("profiles.json"));
    }
}
