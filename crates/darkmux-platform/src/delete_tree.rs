//! Deletes a folder that a program may have locked against it: #3774.

use std::ffi::{CString, OsStr};
use std::io::{Error, Result};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

/// Deletes `at` and all in it, however deep, whatever locks a program of this user put on them (modes, and what
/// [`crate::Platform::clear_locks`] knows). A link is deleted, never followed.
pub fn delete_tree(at: &Path) -> Result<()> {
    if removed_by_rm(at) {
        return Ok(());
    }
    clear_locks(at);
    // Out of the path a Seatbelt sandbox grants, so a process left in it can no longer put a link in a folder's place.
    let apart = at.with_file_name(format!("{}.deleted", at.file_name().unwrap_or_default().to_string_lossy()));
    let at = if std::fs::rename(at, &apart).is_ok() { apart } else { at.to_path_buf() };
    clear_all_locks(&at);
    // A full disk refuses every rename, so what `rm` can delete goes first.
    if removed_by_rm(&at) {
        return Ok(());
    }
    delete_flat(&at).map_err(|e| Error::new(e.kind(), format!("{} cannot be deleted: {e}", at.display())))
}

/// Not by `std::fs::remove_dir_all`, which overflows its stack in a very deep tree.
fn removed_by_rm(at: &Path) -> bool {
    let gone = || std::fs::symlink_metadata(at).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
    if gone() {
        return true;
    }
    let rm = if Path::new("/bin/rm").exists() { "/bin/rm" } else { "rm" };
    let mut rm = std::process::Command::new(rm);
    rm.arg("-rf").arg("--").arg(at);
    let _ = crate::output_within(rm, Duration::from_secs(10));
    gone()
}

/// Moves each folder found up into `top` before it is emptied: macOS' `rm` takes minutes in a tree some thousand
/// levels deep. Deletes and moves only by an open folder, so a link put in a folder's place leads nowhere.
fn delete_flat(top: &Path) -> Result<()> {
    let top_dir = opened(top)?;
    let mut left = empty(top, top, &top_dir)?;
    while let Some(folder) = left.pop() {
        left.extend(empty(&folder, top, &top_dir)?);
        std::fs::remove_dir(folder)?;
    }
    std::fs::remove_dir(top)
}

/// Returns the folders found in `folder`, which are in `top` now. What can be neither deleted nor moved stays, and
/// the folder it is in cannot be removed.
fn empty(folder: &Path, top: &Path, top_dir: &OwnedFd) -> Result<Vec<PathBuf>> {
    let dir = opened(folder)?;
    let found: Vec<_> = std::fs::read_dir(folder)?.flatten().collect();
    let moved = found.iter().filter_map(|entry| {
        clear_locks(&entry.path());
        let name = c_name(&entry.file_name()).ok()?;
        // SAFETY: `name` is a valid C string and `dir` is open for the call.
        let deleted = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0;
        if deleted { None } else { moved_up(&dir, &name, top, top_dir) }
    });
    Ok(moved.collect())
}

fn moved_up(dir: &OwnedFd, name: &CString, top: &Path, top_dir: &OwnedFd) -> Option<PathBuf> {
    static MOVED: AtomicUsize = AtomicUsize::new(0);
    let up = format!("darkmux-{}-{}", std::process::id(), MOVED.fetch_add(1, Relaxed));
    let to = c_name(OsStr::new(&up)).ok()?;
    // SAFETY: both names are valid C strings and both folders are open for the call.
    let moved = unsafe { libc::renameat(dir.as_raw_fd(), name.as_ptr(), top_dir.as_raw_fd(), to.as_ptr()) } == 0;
    moved.then(|| top.join(up))
}

fn opened(dir: &Path) -> Result<OwnedFd> {
    clear_locks(dir);
    let flags = libc::O_DIRECTORY | libc::O_NOFOLLOW;
    std::fs::OpenOptions::new().read(true).custom_flags(flags).open(dir).map(OwnedFd::from)
}

fn c_name(name: &OsStr) -> Result<CString> {
    CString::new(name.as_bytes()).map_err(Error::other)
}

fn clear_all_locks(at: &Path) {
    let mut left = vec![at.to_path_buf()];
    while let Some(path) = left.pop() {
        clear_locks(&path);
        if std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            left.extend(std::fs::read_dir(&path).into_iter().flatten().flatten().map(|e| e.path()));
        }
    }
}

/// Only a folder's own mode can keep what is in it from being deleted.
fn clear_locks(path: &Path) {
    crate::current().clear_locks(path);
    let locked = std::fs::symlink_metadata(path).ok().filter(|m| m.is_dir() && m.mode() & 0o700 != 0o700);
    if let (Some(meta), Ok(name)) = (locked, c_name(path.as_os_str())) {
        // SAFETY: `name` is a valid C string for the call, which changes only the mode of what it names.
        unsafe { libc::fchmodat(libc::AT_FDCWD, name.as_ptr(), (meta.mode() & 0o777 | 0o700) as libc::mode_t, libc::AT_SYMLINK_NOFOLLOW) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn mode(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// `outside` is read only too, and a link in the tree leads to it.
    fn tree(tmp: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        let (at, outside) = (tmp.join("copy"), tmp.join("outside"));
        std::fs::create_dir_all(at.join("a/b")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(at.join("a/b/f"), "x").unwrap();
        std::fs::write(outside.join("kept"), "kept").unwrap();
        symlink(&outside, at.join("a/link")).unwrap();
        symlink(outside.join("kept"), at.join("a/link2")).unwrap();
        mode(&outside.join("kept"), 0o400);
        mode(&outside, 0o500);
        (at, outside)
    }

    fn deleted_and_nothing_outside_changed(tmp: &Path, at: &Path, outside: &Path) {
        delete_tree(at).unwrap();
        nothing_outside_changed(tmp, outside);
    }

    fn nothing_outside_changed(tmp: &Path, outside: &Path) {
        assert_eq!(std::fs::read_dir(tmp).unwrap().count(), 1, "only the folder outside is left");
        assert_eq!(std::fs::read_to_string(outside.join("kept")).unwrap(), "kept");
        for (path, was) in [(outside.to_path_buf(), 0o500), (outside.join("kept"), 0o400)] {
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, was, "{}", path.display());
        }
        mode(outside, 0o700);
    }

    #[test]
    fn a_folder_locked_by_its_modes_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let (at, outside) = tree(tmp.path());
        mode(&at.join("a/b"), 0);
        mode(&at.join("a"), 0o500);
        mode(&at, 0);
        deleted_and_nothing_outside_changed(tmp.path(), &at, &outside);
    }

    #[test]
    fn a_folder_that_is_not_there_is_deleted_already_and_a_link_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        delete_tree(&tmp.path().join("nothing")).unwrap();
        let (at, outside) = tree(tmp.path());
        std::fs::remove_dir_all(&at).unwrap();
        symlink(&outside, &at).unwrap();
        deleted_and_nothing_outside_changed(tmp.path(), &at, &outside);
    }

    /// Runs where the host has both tools.
    #[test]
    fn a_folder_locked_by_flags_and_access_lists_is_deleted() {
        let (chflags, deny) = ("/usr/bin/chflags", "everyone deny delete,delete_child,read,list,search,writeattr,writesecurity");
        if !Path::new(chflags).exists() {
            return;
        }
        let run = |tool: &str, args: &[&str], at: &Path| {
            assert!(std::process::Command::new(tool).args(args).arg(at).status().unwrap().success(), "{tool} {args:?}");
        };
        let tmp = tempfile::tempdir().unwrap();
        let (at, outside) = tree(tmp.path());
        for path in [at.join("a/b/f"), at.join("a/b"), at.join("a"), at.clone()] {
            run("/bin/chmod", &["+a", deny], &path);
        }
        deleted_and_nothing_outside_changed(tmp.path(), &at, &outside);

        let tmp = tempfile::tempdir().unwrap();
        let (at, outside) = tree(tmp.path());
        run(chflags, &["-h", "uchg"], &at.join("a/link"));
        for path in [at.join("a/b/f"), at.join("a/b"), at.join("a"), at.clone()] {
            mode(&path, 0);
            mode(&path, 0o500);
            run(chflags, &["uchg,uappnd"], &path);
        }
        deleted_and_nothing_outside_changed(tmp.path(), &at, &outside);
    }

    /// As for a tree that `rm` cannot finish.
    #[test]
    fn a_locked_folder_is_deleted_without_rm_too_and_only_a_folder_is() {
        let tmp = tempfile::tempdir().unwrap();
        let (at, outside) = tree(tmp.path());
        mode(&at.join("a/b"), 0);
        mode(&at.join("a"), 0o500);
        delete_flat(&at).unwrap();
        nothing_outside_changed(tmp.path(), &outside);
        symlink(&outside, &at).unwrap();
        assert!(delete_flat(&at).is_err(), "a link put in the folder's place is not followed");
        assert!(outside.join("kept").exists());
    }

    #[test]
    fn a_very_deep_folder_is_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let at = tmp.path().join("deep");
        std::fs::create_dir(&at).unwrap();
        let dig = format!("for i in $(seq 20); do mkdir -p {0} && cd -P {0} || exit 1; done", "dddddddd/".repeat(80));
        assert!(std::process::Command::new("sh").arg("-c").arg(dig).current_dir(&at).status().unwrap().success());
        delete_flat(&at).unwrap();
        assert!(!at.exists(), "and with no `rm`, which takes minutes on a deeper one");
    }
}
