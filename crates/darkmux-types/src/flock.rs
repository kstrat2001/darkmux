//! Shared cross-process `flock(2)` RAII guard. POSIX-only: each caller keeps its own non-unix fallback.

use anyhow::{anyhow, Context, Result};
use std::fs::{File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::Path;

/// Owns the locked `File`, so nothing can close it (and release the lock) before the guard drops.
pub struct FlockGuard(File);

impl FlockGuard {
    /// For a caller that reads or writes the file it locked.
    pub fn file(&mut self) -> &mut File {
        &mut self.0
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Blocking exclusive lock on `path`, created (with its parent) at `0o600`; an existing file keeps its
/// mode. Why: #2259; the unreported pre-#2259 modes: #3906.
pub fn lock_exclusive(path: &Path) -> Result<FlockGuard> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("opening lock file {}", path.display()))?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening lock file {}", path.display()))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(anyhow!(
            "flock(LOCK_EX) failed on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(FlockGuard(file))
}

/// The lock is released strictly after `f` returns.
pub fn with_locked_file<F, T>(path: &Path, f: F) -> Result<T>
where
    F: FnOnce(&mut File) -> Result<T>,
{
    let mut guard = lock_exclusive(path)?;
    f(guard.file())
}

/// [`lock_exclusive`] for a file a holder may replace by rename: once held, relock until the path still
/// names the locked file. Why: #3734.
pub fn lock_exclusive_current(path: &Path) -> Result<FlockGuard> {
    loop {
        let guard = lock_exclusive(path)?;
        if still_names(path, &guard.0)? {
            return Ok(guard);
        }
    }
}

/// [`with_locked_file`] over [`lock_exclusive_current`]: `f` always gets the
/// file the path names, never one a rename has already replaced.
pub fn with_locked_current_file<F, T>(path: &Path, f: F) -> Result<T>
where
    F: FnOnce(&mut File) -> Result<T>,
{
    let mut guard = lock_exclusive_current(path)?;
    f(guard.file())
}

/// Same device and inode; a missing path is false, so the caller relocks and creates it.
fn still_names(path: &Path, file: &File) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata().with_context(|| format!("reading the locked {}", path.display()))?;
    match std::fs::metadata(path) {
        Ok(now) => Ok(now.dev() == held.dev() && now.ino() == held.ino()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow!("reading {}: {e}", path.display())),
    }
}

/// Shared lock on a read-only handle; never creates the file (`Ok(None)` when missing). Why: #2453.
pub fn lock_shared_existing(path: &Path) -> Result<Option<FlockGuard>> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow!("opening {} for shared-locked read: {}", path.display(), e));
        }
    };
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_SH) } != 0 {
        return Err(anyhow!(
            "flock(LOCK_SH) failed on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(Some(FlockGuard(file)))
}

/// Non-blocking: `Ok(None)` when another holder has it. Why: #2093.
pub fn try_lock_exclusive(path: &Path) -> Result<Option<FlockGuard>> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    // Why: #2259.
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("opening lock file {}", path.display()))?
    };
    #[cfg(not(unix))]
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening lock file {}", path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(FlockGuard(file)));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(anyhow!("flock(LOCK_EX|LOCK_NB) failed on {}: {}", path.display(), err))
    }
}

/// `O_NOFOLLOW`, and refused unless this process's effective uid owns the file.
#[cfg(unix)]
pub fn try_lock_exclusive_owned(path: &Path) -> Result<Option<FlockGuard>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        }
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .with_context(|| format!("opening lock file {} (a symlink there is refused)", path.display()))?;
    let owner = file.metadata().with_context(|| format!("reading {}", path.display()))?.uid();
    let me = unsafe { libc::geteuid() };
    if owner != me {
        return Err(anyhow!(
            "lock file {} is owned by uid {owner}, not this process's uid {me}; refusing to use it",
            path.display()
        ));
    }
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if rc == 0 {
        return Ok(Some(FlockGuard(file)));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(anyhow!("flock(LOCK_EX|LOCK_NB) failed on {}: {}", path.display(), err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, SeekFrom, Write};
    use tempfile::TempDir;

    #[test]
    fn lock_exclusive_creates_parent_dir_and_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("nested/deep/registry.json.lock");
        let guard = lock_exclusive(&path);
        assert!(guard.is_ok());
        assert!(path.exists());
    }

    #[test]
    fn with_locked_file_runs_closure_and_releases_after() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("audit.jsonl");
        let result = with_locked_file(&path, |file| {
            file.write_all(b"hello\n")?;
            Ok(42)
        });
        assert_eq!(result.unwrap(), 42);

        let mut guard2 = lock_exclusive(&path).expect("second lock should succeed");
        let mut contents = String::new();
        guard2.file().seek(SeekFrom::Start(0)).unwrap();
        guard2.file().read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "hello\n");
    }

    /// (#3734) The check `lock_exclusive_current` relocks on: a handle whose
    /// file was renamed over, or removed, no longer names the path.
    #[test]
    fn a_file_renamed_over_or_removed_is_no_longer_the_one_the_path_names() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("outbox.jsonl");
        let held = lock_exclusive(&path).unwrap();
        assert!(still_names(&path, &held.0).unwrap(), "a fresh lock names its path");

        let replacement = tmp.path().join("outbox.jsonl.compact.tmp");
        std::fs::write(&replacement, b"repacked\n").unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        assert!(!still_names(&path, &held.0).unwrap(), "after a rename over the path, the old file is not it");

        std::fs::remove_file(&path).unwrap();
        assert!(!still_names(&path, &held.0).unwrap(), "a removed path names nothing");
    }

    #[test]
    fn with_locked_file_propagates_closure_error() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lock");
        let result: Result<()> = with_locked_file(&path, |_file| Err(anyhow!("boom")));
        assert!(result.is_err());
    }

    /// Why: #2093, #2453.
    #[test]
    fn lock_shared_existing_locks_a_read_only_handle() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("status.json");
        std::fs::write(&path, b"{}").unwrap();
        let guard = lock_shared_existing(&path).unwrap();
        assert!(guard.is_some(), "a shared lock on a read-only handle must succeed");
    }

    /// Why: #2453.
    #[test]
    fn lock_shared_existing_admits_concurrent_readers() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("status.json");
        std::fs::write(&path, b"{}").unwrap();
        let _a = lock_shared_existing(&path).unwrap().expect("first reader");
        let b = lock_shared_existing(&path).unwrap();
        assert!(b.is_some(), "a second shared reader must not block behind the first");
    }

    /// (#2453) The whole point: while an exclusive writer holds the file
    /// mid-rewrite, a shared reader cannot get in.
    #[test]
    fn lock_shared_existing_is_excluded_by_an_exclusive_holder() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("status.json");
        std::fs::write(&path, b"{}").unwrap();
        let _held = lock_exclusive(&path).unwrap();
        // A non-blocking probe stands in for "would block", so the test fails rather than hangs.
        let rc = unsafe {
            let f = OpenOptions::new().read(true).open(&path).unwrap();
            libc::flock(f.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB)
        };
        assert_eq!(rc, -1, "a shared lock must be refused while an exclusive holder has the file");
    }

    /// Why: #2453.
    #[test]
    fn lock_shared_existing_never_creates_the_file() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("absent.json");
        let guard = lock_shared_existing(&path).unwrap();
        assert!(guard.is_none(), "a missing file must report absence");
        assert!(!path.exists(), "and must NOT have been created");
    }

    #[test]
    fn try_lock_exclusive_returns_none_when_already_held() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("drain.lock");
        let _held = lock_exclusive(&path).unwrap();

        let attempt = try_lock_exclusive(&path).unwrap();
        assert!(attempt.is_none(), "must return Ok(None), never block, while another holder has the lock");
    }

    #[test]
    fn try_lock_exclusive_succeeds_once_released() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("drain.lock");
        {
            let _held = lock_exclusive(&path).unwrap();
        } // released here

        let attempt = try_lock_exclusive(&path).unwrap();
        assert!(attempt.is_some(), "must acquire once the prior holder released");
    }

    #[cfg(unix)]
    #[test]
    fn the_owned_lock_refuses_a_symlink_and_keeps_exclusion() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real.lock");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("planted.lock");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = try_lock_exclusive_owned(&link).err().expect("a symlink is refused, not followed");
        assert!(err.to_string().contains("symlink"), "{err:#}");

        let path = dir.path().join("mine.lock");
        let held = try_lock_exclusive_owned(&path).unwrap().expect("first lock");
        assert!(try_lock_exclusive_owned(&path).unwrap().is_none(), "a second lock on it is refused");
        drop(held);
        assert!(try_lock_exclusive_owned(&path).unwrap().is_some(), "free once released");
    }
}
