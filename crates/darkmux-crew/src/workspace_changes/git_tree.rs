//! A work tree as one git tree id, and what changed between two. The caller builds every git command, so nothing
//! here picks the repository. Why: #3236.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// `git <args>` for one work tree, with `index` as its index when given;
/// its stdout when git succeeded, else why it did not.
pub type GitRun<'a> = &'a dyn Fn(Option<&Path>, &[&str]) -> Result<Vec<u8>, String>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeSnapshot {
    pub tree: String,
    pub skipped: Vec<String>,
}

/// Tracked and untracked files through a fresh, empty index: a copied one can hold a gitlink that runs git in a run's
/// `.git`, and skip bits that hide changes. Why: #3236.
pub fn snapshot_tree(work_tree: &Path, git: GitRun<'_>) -> Result<TreeSnapshot, String> {
    let scratch = tempfile::tempdir().map_err(|e| format!("a scratch index: {e}"))?;
    let index = scratch.path().join("index");
    let skipped = nested_repositories(work_tree, git)?;
    // Why: #3236. A nested repository makes `git add` fail or add a link, so it is excluded by literal name.
    let excludes: Vec<String> = skipped
        .iter()
        .map(|p| format!(":(exclude,literal){p}"))
        .collect();
    let mut add = vec!["add", "-A", "--", "."];
    add.extend(excludes.iter().map(String::as_str));
    git(Some(&index), &add)?;
    add_ignored_tracked(work_tree, scratch.path(), &index, git)?;
    let tree = git(Some(&index), &["write-tree"])?;
    Ok(TreeSnapshot {
        tree: String::from_utf8_lossy(&tree).trim().to_string(),
        skipped,
    })
}

/// Git never ignores a tracked file, but an empty index tracks nothing, so `add -A` leaves these out. Only these are
/// listed: a pathspec per tracked file takes git quadratic time and passes the output cap. Why: #3727.
fn add_ignored_tracked(
    work_tree: &Path,
    scratch: &Path,
    index: &Path,
    git: GitRun<'_>,
) -> Result<(), String> {
    let list = ["ls-files", "--stage", "-z", "--cached", "--ignored", "--exclude-standard"];
    let listing = git(None, &list)?;
    let mut paths = staged_files(&listing);
    paths.retain(|p| is_in_its_own_folder(work_tree, p));
    if paths.is_empty() {
        return Ok(());
    }
    let file = scratch.join("ignored-tracked");
    std::fs::write(&file, literal_pathspecs(&paths)).map_err(|e| format!("a scratch path list: {e}"))?;
    let from = format!("--pathspec-from-file={}", file.display());
    // A sparse checkout refuses paths outside it, and `add --sparse` is newer than some gits in use. Why: #3727.
    git(Some(index), &["-c", "core.sparseCheckout=false", "add", "-f", "--pathspec-file-nul", &from]).map(drop)
}

/// The paths in `git ls-files --stage -z` output, once each, without submodules (mode 160000).
fn staged_files(listing: &[u8]) -> Vec<&OsStr> {
    let mut paths: Vec<&OsStr> = listing
        .split(|b| *b == 0)
        .filter(|entry| !entry.starts_with(b"160000 "))
        .filter_map(|entry| entry.iter().position(|b| *b == b'\t').map(|tab| &entry[tab + 1..]))
        .map(OsStr::from_bytes)
        .collect();
    paths.dedup();
    paths
}

fn literal_pathspecs(paths: &[&OsStr]) -> Vec<u8> {
    paths.iter().flat_map(|p| [b":(literal)", p.as_bytes(), b"\0"].concat()).collect()
}

/// A file or link still there, with no symlink or nested repository above it: `git add` fails on a path past either.
/// Why: #3727.
fn is_in_its_own_folder(work_tree: &Path, rel: &OsStr) -> bool {
    let is_dir = |p: &Path| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    let file = work_tree.join(rel);
    let folders = Path::new(rel).ancestors().skip(1).filter(|p| !p.as_os_str().is_empty());
    file.symlink_metadata().is_ok()
        && !is_dir(&file)
        && folders.map(|p| work_tree.join(p)).all(|d| is_dir(&d) && d.join(".git").symlink_metadata().is_err())
}

/// Whether the tree lists a gitlink (mode 160000). Streamed and stopped early, never captured: a cap made large
/// repositories unmeasurable. Why: #3236.
pub fn has_gitlinks(
    mut cmd: std::process::Command,
    timeout: std::time::Duration,
) -> Result<bool, String> {
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|_| "git ls-tree could not start".to_string())?;
    let scan = scan_in_background(child.stdout.take().expect("piped above"));
    let found = match await_scan(&scan, timeout) {
        Ok(found) => found,
        Err(e) => {
            stop(&mut child);
            return Err(e);
        }
    };
    if found == Some(true) {
        stop(&mut child);
        return Ok(true);
    }
    let status = child
        .wait()
        .map_err(|_| "git ls-tree could not be waited on".to_string())?;
    match (found, status.success()) {
        (Some(false), true) => Ok(false),
        _ => Err(format!(
            "git ls-tree failed (exit {})",
            status
                .code()
                .map_or("by signal".to_string(), |c| c.to_string())
        )),
    }
}

/// Read `out` to its end on a thread: `Some(true)` as soon as a gitlink is
/// seen, `Some(false)` at the end without one, `None` on a read error.
fn scan_in_background(
    mut out: std::process::ChildStdout,
) -> std::sync::mpsc::Receiver<Option<bool>> {
    use std::io::Read;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut scan = GitlinkScan::default();
        let mut buf = [0u8; 64 * 1024];
        let found = loop {
            match out.read(&mut buf) {
                Ok(0) => break Some(false),
                Ok(n) if scan.feed(&buf[..n]) => break Some(true),
                Ok(_) => {}
                Err(_) => break None,
            }
        };
        let _ = tx.send(found);
    });
    rx
}

/// The scan's answer, or an error once `timeout` passed or darkmux was
/// interrupted.
fn await_scan(
    rx: &std::sync::mpsc::Receiver<Option<bool>>,
    timeout: std::time::Duration,
) -> Result<Option<bool>, String> {
    use std::sync::mpsc::RecvTimeoutError;
    let started = std::time::Instant::now();
    loop {
        match rx.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(found) => return Ok(found),
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
            Err(RecvTimeoutError::Timeout)
                if started.elapsed() >= timeout || darkmux_types::interrupt::is_set() =>
            {
                return Err(format!(
                    "git ls-tree did not finish within {} s",
                    timeout.as_secs()
                ));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn stop(child: &mut std::process::Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// The state of a scan over `git ls-tree -z` output, which may arrive in any
/// chunks: each record is `<mode> SP <type> SP <oid> TAB <path> NUL`.
#[derive(Debug)]
pub(crate) struct GitlinkScan {
    in_mode: bool,
    mode: Vec<u8>,
}

impl Default for GitlinkScan {
    fn default() -> Self {
        GitlinkScan {
            in_mode: true,
            mode: Vec::with_capacity(8),
        }
    }
}

impl GitlinkScan {
    /// Feed the next bytes; `true` once a record's mode is `160000`.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> bool {
        for &b in bytes {
            if self.in_mode {
                if b == b' ' {
                    if self.mode == b"160000" {
                        return true;
                    }
                    self.in_mode = false;
                    self.mode.clear();
                } else if self.mode.len() < 8 {
                    self.mode.push(b);
                }
            } else if b == 0 {
                self.in_mode = true;
            }
        }
        false
    }
}

/// The untracked repositories inside the work tree: git lists each as one
/// `path/` entry and does not descend into it.
fn nested_repositories(work_tree: &Path, git: GitRun<'_>) -> Result<Vec<String>, String> {
    let out = git(None, &["ls-files", "-z", "--others", "--exclude-standard"])?;
    Ok(String::from_utf8_lossy(&out)
        .split('\0')
        .filter_map(|e| e.strip_suffix('/'))
        .filter(|p| std::fs::symlink_metadata(work_tree.join(p).join(".git")).is_ok())
        .map(str::to_string)
        .collect())
}

/// One file that differs between two trees: lines added and removed, `None`
/// for a binary file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFileChange {
    pub path: String,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

/// The files that differ between trees `before` and `after`, with their line
/// counts (`git diff --numstat`, no renames).
pub fn numstat(git: GitRun<'_>, before: &str, after: &str) -> Result<Vec<TreeFileChange>, String> {
    let out = git(
        None,
        &[
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "-z",
            before,
            after,
        ],
    )?;
    Ok(String::from_utf8_lossy(&out)
        .split('\0')
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let mut parts = l.splitn(3, '\t');
            let (added, removed, path) = (parts.next()?, parts.next()?, parts.next()?);
            let n = |s: &str| s.parse::<u64>().ok();
            Some(TreeFileChange {
                path: path.to_string(),
                added: n(added),
                removed: n(removed),
            })
        })
        .collect())
}

/// The files that differ between trees `before` and `after`, each with git's
/// status letter (`A`, `M`, `D`, `T`), no renames.
pub fn name_status(
    git: GitRun<'_>,
    before: &str,
    after: &str,
) -> Result<Vec<(char, String)>, String> {
    let out = git(
        None,
        &[
            "diff",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--name-status",
            "-z",
            before,
            after,
        ],
    )?;
    let text = String::from_utf8_lossy(&out);
    let mut fields = text.split('\0').filter(|f| !f.is_empty());
    let mut entries = Vec::new();
    while let (Some(status), Some(path)) = (fields.next(), fields.next()) {
        entries.push((status.chars().next().unwrap_or('M'), path.to_string()));
    }
    Ok(entries)
}

#[cfg(test)]
mod ignored_tracked_tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn a_listing_reads_as_its_files_once_each_without_submodules() {
        let listing = b"100644 aa 1\ta b.log\x00100644 bb 2\ta b.log\x00160000 cc 0\tsub\x00120000 dd 0\tx/\xff\0";
        assert_eq!(staged_files(listing), [OsStr::new("a b.log"), OsStr::from_bytes(b"x/\xff")]);
        assert!(staged_files(b"").is_empty());
        assert_eq!(literal_pathspecs(&staged_files(listing)), b":(literal)a b.log\0:(literal)x/\xff\0");
    }

    /// Git's cost grows with the square of the paths named, so a tracked file no rule matches is never one. Why: #3727.
    #[test]
    fn only_the_listed_ignored_files_are_named_to_git() {
        let tree = tempfile::tempdir().unwrap();
        for f in ["plain.txt", "vendor.log"] {
            std::fs::write(tree.path().join(f), "x\n").unwrap();
        }
        let calls = RefCell::new(Vec::new());
        let named = RefCell::new(Vec::new());
        let git = |_: Option<&Path>, args: &[&str]| {
            calls.borrow_mut().push(args.join(" "));
            let from = args.iter().find_map(|a| a.strip_prefix("--pathspec-from-file="));
            named.borrow_mut().extend(from.map(|f| std::fs::read(f).unwrap()));
            let ignored = args.contains(&"--ignored") && args.contains(&"--exclude-standard");
            Ok(if ignored { b"100644 aa 0\tvendor.log\x00100644 aa 0\tgone.log\0".to_vec() } else { Vec::new() })
        };
        snapshot_tree(tree.path(), &git).unwrap();
        assert_eq!(*named.borrow(), [b":(literal)vendor.log\0".to_vec()], "{:?}", calls.borrow());

        std::fs::remove_file(tree.path().join("vendor.log")).unwrap();
        calls.borrow_mut().clear();
        snapshot_tree(tree.path(), &git).unwrap();
        assert!(!calls.borrow().iter().any(|c| c.contains("add -f")), "nothing to name, no call: {:?}", calls.borrow());
    }

    /// Why: #3727.
    #[test]
    fn a_listing_that_fails_fails_the_snapshot() {
        let tree = tempfile::tempdir().unwrap();
        let git = |_: Option<&Path>, args: &[&str]| match args.contains(&"--cached") {
            true => Err("git ls-files wrote more output than darkmux keeps".to_string()),
            false => Ok(Vec::new()),
        };
        assert_eq!(snapshot_tree(tree.path(), &git).unwrap_err(), "git ls-files wrote more output than darkmux keeps");
    }
}

#[cfg(test)]
mod await_scan_tests {
    use super::await_scan;
    use std::time::Duration;

    #[test]
    fn a_finished_scan_answers_and_a_dropped_one_reads_as_unknown() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(Some(true)).unwrap();
        assert_eq!(await_scan(&rx, Duration::from_secs(5)), Ok(Some(true)));
        drop(tx);
        assert_eq!(await_scan(&rx, Duration::from_secs(5)), Ok(None));
    }

    #[test]
    fn a_scan_that_never_answers_ends_at_the_bound() {
        let (_tx, rx) = std::sync::mpsc::channel::<Option<bool>>();
        let started = std::time::Instant::now();
        let err = await_scan(&rx, Duration::from_millis(250)).unwrap_err();
        assert!(err.contains("did not finish within"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}

