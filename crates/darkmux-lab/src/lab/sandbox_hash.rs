//! BLAKE3 over a sandbox's sorted `(path, content)` pairs, so equal trees hash alike on any machine.
//! Why: #488, #494.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// The same lists the clone and the delta view use, so the three cannot drift. Why: #609.
pub(crate) fn default_excludes() -> Vec<&'static str> {
    use crate::lab::artifact_dirs::{HASH_ONLY_EXCLUDES, RUN_ARTIFACT_DIRS};
    RUN_ARTIFACT_DIRS
        .iter()
        .chain(HASH_ONLY_EXCLUDES.iter())
        .copied()
        .collect()
}

pub(crate) fn hash_sandbox_dir(sandbox_dir: &Path) -> Result<String> {
    hash_sandbox_dir_with_excludes(sandbox_dir, &default_excludes())
}

pub(crate) fn hash_sandbox_dir_with_excludes(sandbox_dir: &Path, excludes: &[&str]) -> Result<String> {
    hash_dir_skipping(sandbox_dir, excludes, None)
}

/// Leaves out the eval's own folder, which never reaches a sandbox, so `baseline_hash` matches its checkout.
/// Why: #3361.
pub(crate) fn hash_fixture_dir(fixture_dir: &Path) -> Result<String> {
    let eval_dir = crate::lab::fixture::eval_dir_of(fixture_dir);
    hash_dir_skipping(fixture_dir, &default_excludes(), eval_dir.as_deref())
}

/// Only a real `.DS_Store`: a text file under that name could carry a hint to the model. Why: #3775.
pub(crate) fn is_finder_file(name: &str, raw: &[u8]) -> bool {
    name == ".DS_Store" && raw.starts_with(b"\0\0\0\x01Bud1")
}

pub(crate) fn is_finder_at(root: &Path, rel: &Path) -> bool {
    rel.file_name().and_then(|n| n.to_str()).filter(|n| *n == ".DS_Store").is_some_and(|name| {
        std::fs::read(root.join(rel)).is_ok_and(|raw| is_finder_file(name, &raw))
    })
}

/// Whether `fixture` is what hashed to `baseline`, apart from the Finder's files: as `kept`, the run's own sandbox,
/// has them, or none. Why: #3775.
pub(crate) fn is_same_start(fixture: &Path, kept: &Path, baseline: &str) -> Result<bool> {
    Ok(hash_fixture_dir(fixture)? == baseline || hashes_without_finders(fixture, kept)?.iter().any(|h| h == baseline))
}

fn hashes_without_finders(fixture: &Path, kept: &Path) -> Result<[String; 2]> {
    let (mut alone, mut as_kept) = without_finders(fixture, kept)?;
    Ok([hash_files(&mut alone)?, hash_files(&mut as_kept)?])
}

/// `fixture`'s files without the Finder's, alone and beside those of `kept`.
fn without_finders<'a>(fixture: &'a Path, kept: &'a Path) -> Result<(Vec<Hashed<'a>>, Vec<Hashed<'a>>)> {
    let eval_dir = crate::lab::fixture::eval_dir_of(fixture);
    let mut files = files_of(fixture, &default_excludes(), eval_dir.as_deref())?;
    files.retain(|f| !f.is_finders());
    let mut as_kept = files_of(kept, &default_excludes(), None)?;
    as_kept.retain(Hashed::is_finders);
    as_kept.extend(files.iter().cloned());
    Ok((files, as_kept))
}

/// The files the hash covers, as `/`-separated paths. An unreadable name is left out.
pub(crate) fn hashed_files(dir: &Path) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_files(dir, dir, &default_excludes(), &mut files)?;
    files.sort();
    Ok(files.iter().filter_map(|(rel, _)| rel.to_str().map(str::to_string)).collect())
}

fn hash_dir_skipping(sandbox_dir: &Path, excludes: &[&str], skip: Option<&str>) -> Result<String> {
    if !sandbox_dir.exists() {
        return Err(anyhow::anyhow!(
            "sandbox dir does not exist: {}",
            sandbox_dir.display()
        ));
    }
    if !sandbox_dir.is_dir() {
        return Err(anyhow::anyhow!(
            "sandbox path is not a directory: {}",
            sandbox_dir.display()
        ));
    }

    hash_files(&mut files_of(sandbox_dir, excludes, skip)?)
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Hashed<'a> {
    rel: PathBuf,
    kind: EntryKind,
    root: &'a Path,
}

impl Hashed<'_> {
    fn at(&self) -> PathBuf {
        self.root.join(&self.rel)
    }

    fn is_finders(&self) -> bool {
        is_finder_at(self.root, &self.rel)
    }
}

fn files_of<'a>(root: &'a Path, excludes: &[&str], skip: Option<&str>) -> Result<Vec<Hashed<'a>>> {
    let mut files = Vec::new();
    collect_files(root, root, excludes, &mut files)?;
    files.retain(|(rel, _)| !skip.is_some_and(|skip| rel.starts_with(skip)));
    Ok(files.into_iter().map(|(rel, kind)| Hashed { rel, kind, root }).collect())
}

fn hash_files(files: &mut [Hashed]) -> Result<String> {
    files.sort();
    let mut hasher = blake3::Hasher::new();
    for file in files.iter() {
        // Length-prefixed so (foo, "bar") and (foob, "ar") differ; raw bytes so a non-UTF-8 name never collapses to
        // U+FFFD. Why: #494.
        let path_bytes = os_path_bytes(&file.rel);
        hasher.update(&(path_bytes.len() as u64).to_le_bytes());
        hasher.update(&path_bytes);

        let abs = file.at();
        match file.kind {
            EntryKind::File => {
                let content = std::fs::read(&abs)
                    .with_context(|| format!("reading {}", abs.display()))?;
                hasher.update(&(content.len() as u64).to_le_bytes());
                hasher.update(&content);
            }
            EntryKind::Symlink => {
                // The link's target is hashed, never followed, so there is no loop. Why: #494.
                let target = std::fs::read_link(&abs)
                    .with_context(|| format!("read_link {}", abs.display()))?;
                hasher.update(SYMLINK_MARKER);
                let target_bytes = os_path_bytes(&target);
                hasher.update(&(target_bytes.len() as u64).to_le_bytes());
                hasher.update(&target_bytes);
            }
        }
    }

    Ok(format!("blake3:{}", hasher.finalize().to_hex()))
}

/// Keeps a symlink's target from reading as a file's content. Why: #494.
const SYMLINK_MARKER: &[u8] = b"\0darkmux-symlink\0";

/// The exact bytes on Unix, never a lossy view. Why: #494.
#[cfg(unix)]
fn os_path_bytes(p: &Path) -> std::borrow::Cow<'_, [u8]> {
    use std::os::unix::ffi::OsStrExt;
    std::borrow::Cow::Borrowed(p.as_os_str().as_bytes())
}
#[cfg(not(unix))]
fn os_path_bytes(p: &Path) -> std::borrow::Cow<'_, [u8]> {
    std::borrow::Cow::Owned(p.to_string_lossy().into_owned().into_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum EntryKind {
    File,
    Symlink,
}

fn is_excluded(name: &std::ffi::OsStr, excludes: &[&str]) -> bool {
    let name = name.to_string_lossy();
    excludes.iter().any(|e| name.as_ref() == *e)
}

/// `None` for what the hash leaves out: a socket, a fifo or a device.
fn hashed_kind(file_type: std::fs::FileType) -> Option<EntryKind> {
    if file_type.is_file() {
        Some(EntryKind::File)
    } else if file_type.is_symlink() {
        Some(EntryKind::Symlink)
    } else {
        None
    }
}

/// `path` as given when it is not under `root`.
fn relative_to(path: &Path, root: &Path) -> PathBuf {
    path.strip_prefix(root).unwrap_or(path).to_path_buf()
}

fn collect_files(
    dir: &Path,
    root: &Path,
    excludes: &[&str],
    out: &mut Vec<(PathBuf, EntryKind)>,
) -> Result<()> {
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("read_dir {}", dir.display()))?
    {
        let entry = entry?;
        if is_excluded(&entry.file_name(), excludes) {
            continue;
        }
        let path = entry.path();
        // `file_type()` does not follow links, so the walk never enters one. Why: #494.
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_files(&path, root, excludes, out)?;
        } else if let Some(kind) = hashed_kind(file_type) {
            out.push((relative_to(&path, root), kind));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// Why: #3361.
    #[test]
    fn a_fixture_hashes_without_its_eval_folder() {
        let tmp = TempDir::new().unwrap();
        let fixture = tmp.path().join("fixture");
        let sandbox = tmp.path().join("sandbox");
        for d in [&fixture, &sandbox] {
            std::fs::create_dir_all(d.join("src/eval")).unwrap();
            std::fs::write(d.join("src/eval/keep.js"), "k").unwrap();
            std::fs::write(
                d.join(".fixture.json"),
                r#"{"name": "x", "satisfies": "x@1", "eval_dir": "eval"}"#,
            )
            .unwrap();
        }
        std::fs::create_dir_all(fixture.join("eval/workloads")).unwrap();
        std::fs::write(fixture.join("eval/workloads/x.json"), "{}").unwrap();
        assert_eq!(
            hash_fixture_dir(&fixture).unwrap(),
            hash_sandbox_dir(&sandbox).unwrap()
        );
        std::fs::write(fixture.join("src/eval/keep.js"), "changed").unwrap();
        assert_ne!(
            hash_fixture_dir(&fixture).unwrap(),
            hash_sandbox_dir(&sandbox).unwrap()
        );
    }

    #[test]
    fn same_content_same_hash() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("file.txt"), "hello world").unwrap();
            std::fs::write(dir.join("other.md"), "# header").unwrap();
        }
        assert_eq!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap()
        );
    }

    #[test]
    fn different_content_different_hash() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("file.txt"), "hello world").unwrap();
        std::fs::write(b.join("file.txt"), "different content").unwrap();
        assert_ne!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap()
        );
    }

    #[test]
    fn nested_dirs_hashed_consistently() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
            std::fs::write(dir.join("sub/deep/file.txt"), "deep").unwrap();
            std::fs::write(dir.join("top.txt"), "top").unwrap();
        }
        assert_eq!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap()
        );
    }

    #[test]
    fn excluded_dirs_dont_affect_hash() {
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("real.txt"), "real content").unwrap();
            std::fs::create_dir_all(dir.join("node_modules/sub")).unwrap();
        }
        std::fs::write(a.join("node_modules/sub/a-only.txt"), "a-only").unwrap();
        std::fs::write(b.join("node_modules/sub/b-only.txt"), "b-only").unwrap();
        std::fs::create_dir_all(a.join(".darkmux-runtime")).unwrap();
        std::fs::write(
            a.join(".darkmux-runtime/trajectory.jsonl"),
            "different in a",
        )
        .unwrap();
        assert_eq!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap(),
            "excluded dirs must not affect hash"
        );
    }

    #[test]
    fn output_format_prefixed() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("f.txt"), "x").unwrap();
        let h = hash_sandbox_dir(tmp.path()).unwrap();
        assert!(h.starts_with("blake3:"), "hash should be prefixed: {h}");
        assert_eq!(h.len(), 7 + 64, "unexpected hash length: {h}");
    }

    #[test]
    fn rejects_missing_dir() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("nope");
        let err = hash_sandbox_dir(&missing).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "got: {err}");
    }

    #[test]
    fn rejects_file_path() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("file.txt");
        std::fs::write(&f, "x").unwrap();
        let err = hash_sandbox_dir(&f).unwrap_err();
        assert!(err.to_string().contains("not a directory"), "got: {err}");
    }

    #[test]
    fn path_length_prefixing_prevents_collision() {
        // Without the length prefix both streams would read "abcd".
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("ab"), "cd").unwrap();
        std::fs::write(b.join("abc"), "d").unwrap();
        assert_ne!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap()
        );
    }


    #[cfg(unix)]
    #[test]
    fn symlink_presence_affects_hash() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("real.txt"), "content").unwrap();
        }
        symlink("real.txt", b.join("link.txt")).unwrap();
        assert_ne!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap(),
            "a sandbox with a symlink must hash differently from one without"
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_target_change_affects_hash() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("x.txt"), "content").unwrap();
            std::fs::write(dir.join("y.txt"), "content").unwrap();
        }
        symlink("x.txt", a.join("link")).unwrap();
        symlink("y.txt", b.join("link")).unwrap();
        assert_ne!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap(),
            "retargeting a symlink must change the hash"
        );
    }

    #[cfg(unix)]
    #[test]
    fn identical_symlinks_hash_equal() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        for dir in [&a, &b] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("t.txt"), "c").unwrap();
            symlink("t.txt", dir.join("link")).unwrap();
        }
        assert_eq!(
            hash_sandbox_dir(&a).unwrap(),
            hash_sandbox_dir(&b).unwrap(),
            "identical content + identical symlinks must hash equal"
        );
    }

    #[test]
    fn golden_hash_locks_file_only_algorithm_against_regression() {
        // A frozen answer. Changing the algorithm on purpose means updating it and saying that recorded baseline hashes
        // no longer match. Why: #494.
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("s");
        std::fs::create_dir_all(s.join("sub")).unwrap();
        std::fs::write(s.join("a.txt"), "hello\n").unwrap();
        std::fs::write(s.join("sub/b.txt"), "world").unwrap();
        assert_eq!(
            hash_sandbox_dir(&s).unwrap(),
            "blake3:ce6f703d8a29636e4b95beea2773af4bc4176e239842d69a446b2ce2727e9cb9",
            "file-only hash changed — if intentional, update the golden + check baseline-hash impact"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dangling_symlink_is_hashed_not_an_error() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("s");
        std::fs::create_dir_all(&s).unwrap();
        // `read_link` does not stat the target, so a dangling link still hashes.
        symlink("nonexistent-target", s.join("dangling")).unwrap();
        let with = hash_sandbox_dir(&s).unwrap();
        let empty = tmp.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_ne!(with, hash_sandbox_dir(&empty).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_directory_is_recorded_not_traversed() {
        use std::os::unix::fs::symlink;
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("s");
        std::fs::create_dir_all(s.join("realdir")).unwrap();
        std::fs::write(s.join("realdir/inner.txt"), "x").unwrap();
        symlink("realdir", s.join("dirlink")).unwrap();
        let with_link = hash_sandbox_dir(&s).unwrap();

        let without = tmp.path().join("without");
        std::fs::create_dir_all(without.join("realdir")).unwrap();
        std::fs::write(without.join("realdir/inner.txt"), "x").unwrap();
        assert_ne!(
            with_link,
            hash_sandbox_dir(&without).unwrap(),
            "a dir-symlink must contribute (as a symlink target), not be skipped"
        );
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(
        target_os = "macos",
        ignore = "APFS rejects non-UTF8 filenames (EILSEQ); this validates POSIX byte-path hashing APFS can't represent — runs on Linux CI"
    )]
    fn non_utf8_filename_hashes_deterministically_and_distinctly() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("s");
        std::fs::create_dir_all(&s).unwrap();
        // A lossy view would map this name and the next to the same U+FFFD bytes. Why: #494.
        let name1 = OsStr::from_bytes(b"bad\xff\xfe.txt");
        std::fs::write(s.join(name1), "data").unwrap();
        let h1 = hash_sandbox_dir(&s).unwrap();
        assert_eq!(h1, hash_sandbox_dir(&s).unwrap());

        let s2 = tmp.path().join("s2");
        std::fs::create_dir_all(&s2).unwrap();
        let name2 = OsStr::from_bytes(b"bad\xfe\xff.txt");
        std::fs::write(s2.join(name2), "data").unwrap();
        assert_ne!(
            h1,
            hash_sandbox_dir(&s2).unwrap(),
            "distinct non-UTF8 filenames must hash distinctly (no lossy collision)"
        );
    }

    #[test]
    fn deterministic_across_walks() {
        let tmp = TempDir::new().unwrap();
        let s = tmp.path().join("s");
        std::fs::create_dir_all(s.join("z")).unwrap();
        std::fs::create_dir_all(s.join("a")).unwrap();
        std::fs::write(s.join("z/file.txt"), "z").unwrap();
        std::fs::write(s.join("a/file.txt"), "a").unwrap();
        let first = hash_sandbox_dir(&s).unwrap();
        for _ in 0..5 {
            assert_eq!(hash_sandbox_dir(&s).unwrap(), first);
        }
    }

    #[test]
    fn coverage_and_darkmux_agent_dirs_dont_affect_hash() {
        // Why: #609.
        let tmp = TempDir::new().unwrap();
        let with = tmp.path().join("with");
        let without = tmp.path().join("without");
        for dir in [&with, &without] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("real.txt"), "real content").unwrap();
        }
        std::fs::create_dir_all(with.join("coverage/lcov-report")).unwrap();
        std::fs::write(with.join("coverage/lcov-report/index.html"), "<html/>").unwrap();
        std::fs::create_dir_all(with.join(".darkmux-agent")).unwrap();
        std::fs::write(with.join(".darkmux-agent/state.json"), "{}").unwrap();
        assert_eq!(
            hash_sandbox_dir(&with).unwrap(),
            hash_sandbox_dir(&without).unwrap(),
            "coverage/ and .darkmux-agent/ must be excluded from the hash"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_is_left_out_of_the_hash() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "x").unwrap();
        let before = hash_sandbox_dir(tmp.path()).unwrap();
        let socket = tmp.path().join("s");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(hashed_kind(std::fs::symlink_metadata(&socket).unwrap().file_type()), None);
        assert_eq!(hash_sandbox_dir(tmp.path()).unwrap(), before);
    }

    #[test]
    fn a_path_outside_the_root_keeps_its_own_spelling() {
        assert_eq!(relative_to(Path::new("/r/a/b"), Path::new("/r")), Path::new("a/b"));
        assert_eq!(relative_to(Path::new("/other/b"), Path::new("/r")), Path::new("/other/b"));
    }
}
