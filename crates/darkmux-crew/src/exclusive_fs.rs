//! (#2158, #2456) Symlink-refusing primitives for darkmux state at a path whose provenance this crate does not control.
//! The parent race and the gap above the parent (`lstat` follows ancestors) are in #2478.

use anyhow::{bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// (#2478) Test-only seam where the parent race window opens, so a test plants a symlink there deterministically.
/// Gated on `unix` as well as `test`, since its only caller is unix-only.
#[cfg(all(test, unix))]
fn parent_race_test_hook() {
    tests::PARENT_RACE_HOOK.with(|cell| {
        if let Some(hook) = cell.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(all(unix, not(test)))]
#[inline(always)]
fn parent_race_test_hook() {}

/// (#2158) One atomic `mkdir(2)`: anything already at `path` fails `AlreadyExists`, never reused or followed. The later
/// `symlink_metadata` is a postcondition assertion, not a defense; the result is locked to `0o700`.
pub(crate) fn create_dir_exclusive_0700(path: &Path) -> Result<()> {
    if !try_create_dir_exclusive_0700(path)? {
        bail!(
            "darkmux: refusing to create {} — something already exists at that path (a \
             leftover from a prior run, or a planted symlink); never reused or followed",
            path.display()
        );
    }
    Ok(())
}

/// (#2158) `Ok(false)`: something was already there and nothing was created, so auto-named callers can try another name
/// without string-matching an error.
fn try_create_dir_exclusive_0700(path: &Path) -> Result<bool> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
        Err(e) => {
            return Err(e).with_context(|| format!("creating directory: {}", path.display()));
        }
    }
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("stat'ing freshly-created directory: {}", path.display()))?;
    if meta.file_type().is_symlink() {
        bail!(
            "darkmux: refusing to use {} — it resolved as a symlink immediately after creation; \
             not proceeding",
            path.display()
        );
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting permissions on directory: {}", path.display()))?;
    }
    Ok(true)
}

/// Every attempt past the first is a real collision; pre-planting all of them earns a loud refusal, never a redirect.
pub(crate) const EXCLUSIVE_DIR_ATTEMPTS: u32 = 16;

/// (#2158) Auto-named: `<role_id>-<unix_micros>` is a clock, not a uniqueness guarantee, so a collision tries the next
/// name instead of refusing forever. Each attempt is still one exclusive `mkdir(2)`; returns the path created.
pub(crate) fn create_dir_exclusive_unique_0700(base: &Path) -> Result<PathBuf> {
    let stem = base
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("cannot derive a unique directory name from {}", base.display()))?
        .to_os_string();
    for attempt in 0..EXCLUSIVE_DIR_ATTEMPTS {
        let candidate = if attempt == 0 {
            base.to_path_buf()
        } else {
            let mut name = stem.clone();
            name.push(format!("-{attempt}"));
            base.with_file_name(name)
        };
        if try_create_dir_exclusive_0700(&candidate)? {
            return Ok(candidate);
        }
    }
    bail!(
        "darkmux: refusing to create a dispatch directory — {} and its next {} candidate names \
         are all already taken (stale leftovers under the temp dir, or something planting them); \
         nothing was reused or followed",
        base.display(),
        EXCLUSIVE_DIR_ATTEMPTS - 1
    );
}

/// (#2456, #2478) Refuses a symlink at `path` or its parent, but overwrites a real file: the thermal `STOP` file is
/// re-stamped by later missions. Never panics, since both callers run on the thermal sampler thread.
pub(crate) fn write_file_refusing_symlinks_0600(path: &Path, contents: &[u8]) -> Result<(), String> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => return Err(format!("{} has no parent directory", path.display())),
    };
    #[cfg(unix)]
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?;

    #[cfg(unix)]
    let parent_fd = open_parent_dir_fd(path, parent)?;

    #[cfg(not(unix))]
    match fs::symlink_metadata(parent) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!(
                "refusing to write {} — its parent {} is a symlink, not a real directory",
                path.display(),
                parent.display()
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(format!(
                "refusing to write {} — its parent {} exists but is not a directory",
                path.display(),
                parent.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(parent)
                .map_err(|e| format!("creating parent directory {}: {e}", parent.display()))?;
        }
        Err(e) => {
            return Err(format!("stat'ing parent directory {}: {e}", parent.display()));
        }
    }

    // (#2478) Path-based on purpose: this loudness check writes nothing and the write goes through the pinned fd, so a
    // swap here costs at most a spurious refusal or a missed warning.
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to write {} — it already exists as a symlink, not a regular file",
                path.display()
            ));
        }
    }

    let tmp_name = format!(
        ".{}.tmp.{}.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("write"),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::io::FromRawFd;

        let dir_fd = parent_fd.as_raw();
        let tmp_cname = CString::new(tmp_name.as_bytes())
            .map_err(|_| "temp file name contains a NUL byte".to_string())?;
        let file_cname = CString::new(file_name.as_bytes())
            .map_err(|_| format!("{} file name contains a NUL byte", path.display()))?;

        let raw_fd = openat_create_excl(dir_fd, &tmp_cname, 0o600).map_err(|e| {
            format!(
                "creating temp file {} in {}: {e}",
                tmp_name,
                parent.display()
            )
        })?;
        // SAFETY: `raw_fd` was just returned by a successful `openat(2)` in `openat_create_excl` and nothing else owns it;
        // `File` takes ownership and closes it on every exit.
        let mut f = unsafe { std::fs::File::from_raw_fd(raw_fd) };
        {
            use std::io::Write;
            if let Err(e) = f.write_all(contents) {
                drop(f);
                unlinkat_best_effort(dir_fd, &tmp_cname);
                return Err(format!(
                    "writing temp file {} in {}: {e}",
                    tmp_name,
                    parent.display()
                ));
            }
        }
        drop(f);

        if let Err(e) = renameat_same_dir(dir_fd, &tmp_cname, &file_cname) {
            unlinkat_best_effort(dir_fd, &tmp_cname);
            return Err(format!("renaming temp file onto {}: {e}", path.display()));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let tmp_path = parent.join(tmp_name);
        std::fs::write(&tmp_path, contents)
            .map_err(|e| format!("writing temp file {}: {e}", tmp_path.display()))?;
        std::fs::rename(&tmp_path, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp_path);
            format!("renaming temp file onto {}: {e}", path.display())
        })
    }
}

/// (#2478) Pins `parent` as an `O_NOFOLLOW` directory fd, creating it (locked to `0700`) when absent. The re-open after
/// `create_dir_all` is not a formality: that call accepts a symlink-to-directory as existing.
#[cfg(unix)]
fn open_parent_dir_fd(path: &Path, parent: &Path) -> Result<OwnedDirFd, String> {
    match open_dir_nofollow(parent) {
        Ok(fd) => return Ok(fd),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(describe_open_dir_refusal(path, parent, &e)),
    }

    // (#2478) The race window: the parent was just found absent; the `O_NOFOLLOW` retry below closes it.
    parent_race_test_hook();

    fs::create_dir_all(parent)
        .map_err(|e| format!("creating parent directory {}: {e}", parent.display()))?;

    let fd = match open_dir_nofollow(parent) {
        Ok(fd) => fd,
        Err(e) => return Err(describe_open_dir_refusal(path, parent, &e)),
    };

    // `fchmod` on the pinned fd, not `set_permissions` on the path, so the lock cannot be raced (#2478).
    fchmod_fd(fd.as_raw(), 0o700)
        .map_err(|e| format!("setting permissions on {}: {e}", parent.display()))?;

    Ok(fd)
}

/// (#2478) Closes the pinned fd on every exit path; a leak here would come from the thermal breaker, when the machine is
/// already in trouble.
#[cfg(unix)]
struct OwnedDirFd(std::os::unix::io::RawFd);

#[cfg(unix)]
impl OwnedDirFd {
    fn as_raw(&self) -> std::os::unix::io::RawFd {
        self.0
    }
}

#[cfg(unix)]
impl Drop for OwnedDirFd {
    fn drop(&mut self) {
        // SAFETY: `self.0` was returned by a successful `open(2)` in
        // `open_dir_nofollow`, and `OwnedDirFd` is its only owner (never
        // wrapped in a `File`, never cloned) — so this is the single
        // point that closes it, exactly once, on every exit path.
        unsafe {
            libc::close(self.0);
        }
    }
}

/// (#2478) The refusal reason only; the decision is already final. `O_DIRECTORY|O_NOFOLLOW` reports `ENOTDIR` on macOS for
/// both a symlink and a file (Linux `ELOOP`), so an `lstat` tells them apart.
#[cfg(unix)]
fn describe_open_dir_refusal(path: &Path, parent: &Path, e: &std::io::Error) -> String {
    let is_symlink = e.raw_os_error() == Some(libc::ELOOP)
        || (e.raw_os_error() == Some(libc::ENOTDIR)
            && fs::symlink_metadata(parent)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false));
    if is_symlink {
        format!(
            "refusing to write {} — its parent {} is a symlink, not a real directory",
            path.display(),
            parent.display()
        )
    } else if e.raw_os_error() == Some(libc::ENOTDIR) {
        format!(
            "refusing to write {} — its parent {} exists but is not a directory",
            path.display(),
            parent.display()
        )
    } else {
        format!("opening parent directory {}: {e}", parent.display())
    }
}

/// (#2478) The returned fd is pinned to the inode open now; nothing done to the path afterward can retarget it.
#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> std::io::Result<OwnedDirFd> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL byte")
    })?;
    // SAFETY: `c_path` is a valid NUL-terminated C string for the
    // lifetime of this call (it isn't dropped until after `open`
    // returns). The returned `c_int` is checked for `< 0` before being
    // trusted as a real fd, and ownership of a successful fd passes to
    // the returned `OwnedDirFd`, whose `Drop` is the only thing that ever
    // closes it.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(OwnedDirFd(fd))
}

/// SAFETY: `fd` must be a currently-open, valid file descriptor. Every caller passes `OwnedDirFd::as_raw()`, so it is.
#[cfg(unix)]
fn fchmod_fd(fd: std::os::unix::io::RawFd, mode: u32) -> std::io::Result<()> {
    let ret = unsafe { libc::fchmod(fd, mode as libc::mode_t) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// SAFETY: `dir_fd` must be a valid, currently-open directory fd (callers
/// pass `OwnedDirFd::as_raw()`); `name` must be a bare filename with no `/`.
#[cfg(unix)]
fn openat_create_excl(
    dir_fd: std::os::unix::io::RawFd,
    name: &std::ffi::CStr,
    mode: u32,
) -> std::io::Result<std::os::unix::io::RawFd> {
    let fd = unsafe {
        libc::openat(
            dir_fd,
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            // (#2478) Variadic args promote to `c_uint` whatever `mode_t`'s width (`u16` on macOS, `u32` on Linux), so pass `c_uint`.
            mode as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(fd)
}

/// SAFETY: `dir_fd` must be a valid, currently-open directory fd; `old` and `new` must be bare filenames resolved
/// within it.
#[cfg(unix)]
fn renameat_same_dir(
    dir_fd: std::os::unix::io::RawFd,
    old: &std::ffi::CStr,
    new: &std::ffi::CStr,
) -> std::io::Result<()> {
    let ret = unsafe { libc::renameat(dir_fd, old.as_ptr(), dir_fd, new.as_ptr()) };
    if ret != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// SAFETY: `dir_fd` must be a valid, currently-open directory fd; `name` must be a bare filename resolved within it.
#[cfg(unix)]
fn unlinkat_best_effort(dir_fd: std::os::unix::io::RawFd, name: &std::ffi::CStr) {
    unsafe {
        libc::unlinkat(dir_fd, name.as_ptr(), 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `pub(super)` because the hook that reads it lives in the outer module, called from production code.
    #[cfg(unix)]
    thread_local! {
        pub(super) static PARENT_RACE_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            std::cell::RefCell::new(None);
    }

    /// Resets the hook after `body`, since tests share threads and residue would fire in an unrelated test.
    #[cfg(unix)]
    fn with_parent_race_hook(hook: impl FnOnce() + 'static, body: impl FnOnce()) {
        // Cleared from a `Drop` guard: `body` may panic, and an unfired hook would then fire in a later test on this thread.
        struct Clear;
        impl Drop for Clear {
            fn drop(&mut self) {
                PARENT_RACE_HOOK.with(|cell| *cell.borrow_mut() = None);
            }
        }
        let _clear = Clear;
        PARENT_RACE_HOOK.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
        body();
    }

    /// (#2478) Plants a symlink at the parent in the exact race window; the `O_NOFOLLOW` open must refuse.
    #[test]
    #[cfg(unix)]
    fn write_file_refusing_symlinks_closes_the_parent_race_window() {
        let dir = tempfile::tempdir().unwrap();
        let attacker_dir = dir.path().join("attacker-owned");
        fs::create_dir_all(&attacker_dir).unwrap();
        // A fresh parent: the first write to a new workspace opens the widest window.
        let parent = dir.path().join("crawl-workspace");
        let victim = parent.join("STOP");

        {
            with_parent_race_hook(
                {
                    let parent = parent.clone();
                    let attacker_dir = attacker_dir.clone();
                    move || {
                        std::os::unix::fs::symlink(&attacker_dir, &parent).unwrap();
                    }
                },
                || {
                    let result =
                        write_file_refusing_symlinks_0600(&victim, b"thermal-critical\n");
                    if result.is_ok() {
                        panic!(
                            "VULNERABLE: write_file_refusing_symlinks_0600 succeeded through a \
                             parent-directory symlink planted in the documented race window; \
                             landed in attacker dir: {}",
                            attacker_dir.join("STOP").exists()
                        );
                    }
                },
            );

            assert!(
                !attacker_dir.join("STOP").exists(),
                "the write must not land in the attacker's directory"
            );
            assert!(
                !parent.join("STOP").exists() || fs::symlink_metadata(&parent)
                    .map(|m| !m.file_type().is_symlink())
                    .unwrap_or(true),
                "the parent must not have been left as (or resolved through) the planted symlink"
            );
        }
    }

    #[test]
    fn write_file_refusing_symlinks_refuses_a_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let real_target = dir.path().join("real-target");
        fs::create_dir_all(&real_target).unwrap();
        let linked_parent = dir.path().join("linked-parent");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_target, &linked_parent).unwrap();

        let victim = linked_parent.join("STOP");
        let err = write_file_refusing_symlinks_0600(&victim, b"thermal-critical\n").unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert!(
            !real_target.join("STOP").exists(),
            "must not follow the symlinked parent onto the real target"
        );
    }

    /// (#2478) On macOS `ENOTDIR` covers both a symlink and a file, so this pins the `lstat` split in the wording.
    #[test]
    #[cfg(unix)]
    fn write_file_refusing_symlinks_refuses_a_regular_file_parent() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        fs::write(&parent, b"i am a file, not a directory\n").unwrap();

        let err = write_file_refusing_symlinks_0600(&parent.join("STOP"), b"thermal-critical\n")
            .unwrap_err();

        assert!(
            err.contains("exists but is not a directory"),
            "a regular-file parent must be reported as such: {err}"
        );
        assert!(
            !err.contains("is a symlink"),
            "a regular file must NOT be reported as a symlink: {err}"
        );
        assert_eq!(
            fs::read_to_string(&parent).unwrap(),
            "i am a file, not a directory\n",
            "the refusal must not have written through or truncated the file"
        );
    }

    /// (#2478) A dangling symlink must not classify as `NotFound`, or the refusal stops naming the planted link (#2456).
    /// macOS reports `ENOTDIR`, Linux `ELOOP`.
    #[test]
    #[cfg(unix)]
    fn write_file_refusing_symlinks_refuses_a_dangling_symlinked_parent() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        let attacker_target = dir.path().join("attacker-named-target");
        std::os::unix::fs::symlink(&attacker_target, &parent).unwrap();

        let err = write_file_refusing_symlinks_0600(&parent.join("STOP"), b"thermal-critical\n")
            .unwrap_err();

        assert!(
            err.contains("is a symlink"),
            "a dangling symlinked parent must still be REFUSED AS A SYMLINK — a generic \
             \"File exists\" here means the NotFound classification has widened and the \
             refusal has stopped naming the planted link: {err}"
        );
        assert!(
            !attacker_target.exists(),
            "nothing may be created at the symlink's target"
        );
    }

    #[test]
    fn write_file_refusing_symlinks_refuses_a_symlinked_target() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        fs::create_dir_all(&parent).unwrap();
        let attacker_target = dir.path().join("attacker-owned-file");
        std::fs::write(&attacker_target, b"pre-existing\n").unwrap();
        let victim = parent.join("STOP");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&attacker_target, &victim).unwrap();

        let err = write_file_refusing_symlinks_0600(&victim, b"thermal-critical\n").unwrap_err();
        assert!(err.contains("symlink"), "unexpected error: {err}");
        assert_eq!(
            std::fs::read_to_string(&attacker_target).unwrap(),
            "pre-existing\n",
            "must never write through a symlink planted at the target itself"
        );
    }

    /// (#2456) Pins the platform property the leaf guarantee rests on: `rename(2)` replaces a symlinked destination.
    #[test]
    fn rename_replaces_a_symlinked_destination_rather_than_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, b"ORIGINAL\n").unwrap();
        let dest = dir.path().join("STOP");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, &dest).unwrap();
        let tmp = dir.path().join(".STOP.tmp");
        fs::write(&tmp, b"replacement\n").unwrap();

        fs::rename(&tmp, &dest).unwrap();

        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "ORIGINAL\n",
            "rename must not write through the symlinked destination"
        );
        let meta = fs::symlink_metadata(&dest).unwrap();
        assert!(!meta.file_type().is_symlink(), "the symlink entry must be replaced");
        assert!(meta.is_file());
        assert_eq!(fs::read_to_string(&dest).unwrap(), "replacement\n");
    }

    #[test]
    fn write_file_refusing_symlinks_writes_and_overwrites_the_ordinary_case() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        let path = parent.join("STOP");

        write_file_refusing_symlinks_0600(&path, b"thermal-critical mission=m-1\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "thermal-critical mission=m-1\n");

        // A legitimate re-stamp by another mission, which `create_new` alone would wrongly refuse.
        write_file_refusing_symlinks_0600(&path, b"thermal-critical mission=m-2\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "thermal-critical mission=m-2\n");
    }

    #[test]
    #[cfg(unix)]
    fn write_file_refusing_symlinks_locks_a_freshly_created_parent_to_0700() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        let path = parent.join("STOP");

        write_file_refusing_symlinks_0600(&path, b"thermal-critical\n").unwrap();

        let mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o700,
            "freshly-created parent must be locked to 0700, not create_dir_all's default 0755"
        );
    }

    #[test]
    #[cfg(unix)]
    fn write_file_refusing_symlinks_does_not_rechmod_an_existing_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("crawl-root");
        fs::create_dir_all(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o750)).unwrap();
        let path = parent.join("STOP");

        write_file_refusing_symlinks_0600(&path, b"thermal-critical\n").unwrap();

        let mode = fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o750,
            "an already-existing parent's mode must be left exactly as it was"
        );
    }
}
