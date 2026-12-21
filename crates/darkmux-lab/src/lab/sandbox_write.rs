//! Setup writes into a run's sandbox that never follow a fixture's symlink. The walk is check-then-act: sound only
//! while nothing else writes there, as during setup. Why: #3394, #3599.

use anyhow::{bail, Context, Result};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

enum Entry {
    Missing,
    Link,
    Folder,
    File(fs::Permissions),
    Other,
}

fn entry_at(path: &Path) -> io::Result<Entry> {
    match fs::symlink_metadata(path) {
        Ok(m) => Ok(entry_of(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Entry::Missing),
        Err(e) => Err(e),
    }
}

fn entry_of(m: &fs::Metadata) -> Entry {
    let kind = m.file_type();
    if kind.is_symlink() {
        Entry::Link
    } else if kind.is_dir() {
        Entry::Folder
    } else if kind.is_file() {
        Entry::File(m.permissions())
    } else {
        Entry::Other
    }
}

fn plain_names(rel: &Path) -> Result<Vec<&std::ffi::OsStr>> {
    let names: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(Ok(n)),
            Component::CurDir => None,
            _ => Some(Err(())),
        })
        .collect::<std::result::Result<_, _>>()
        .map_err(|()| {
            anyhow::anyhow!(
                "`{}` is not a plain relative path under the sandbox",
                rel.display()
            )
        })?;
    if names.is_empty() {
        bail!("`{}` names no file under the sandbox", rel.display());
    }
    Ok(names)
}

fn refuse_link(shown: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "`{}` in the sandbox is a symlink; darkmux writes no setup file through a link, which could lead out of the sandbox",
        shown.display()
    )
}

fn ensure_folder(root: &Path, shown: &Path) -> Result<()> {
    let at = root.join(shown);
    let in_sandbox = || format!("`{}` in the sandbox", shown.display());
    match entry_at(&at).with_context(|| format!("reading {}", in_sandbox()))? {
        Entry::Folder => Ok(()),
        Entry::Link => Err(refuse_link(shown)),
        Entry::Missing => fs::create_dir(&at).with_context(|| format!("creating {}", in_sandbox())),
        Entry::File(_) | Entry::Other => {
            bail!("`{}` in the sandbox is not a folder", shown.display())
        }
    }
}

/// Returns the parent folder, the last name, and the mode of a regular file already there. Why: #3599.
fn prepare(
    root: &Path,
    rel: &Path,
) -> Result<(PathBuf, std::ffi::OsString, Option<fs::Permissions>)> {
    let names = plain_names(rel)?;
    let (last, folders) = names
        .split_last()
        .expect("plain_names refuses an empty path");
    let mut shown = PathBuf::new();
    for name in folders {
        shown.push(name);
        ensure_folder(root, &shown)?;
    }
    let parent = root.join(&shown);
    shown.push(last);
    let existing = match entry_at(&root.join(&shown))
        .with_context(|| format!("reading `{}` in the sandbox", shown.display()))?
    {
        Entry::Missing => None,
        Entry::File(mode) => Some(mode),
        Entry::Link => return Err(refuse_link(&shown)),
        Entry::Folder | Entry::Other => {
            bail!("`{}` in the sandbox is not a regular file", shown.display())
        }
    };
    Ok((parent, last.to_os_string(), existing))
}

/// A name already taken belongs to the fixture or a concurrent setup. Why: #3599.
const TEMP_ATTEMPTS: u32 = 64;

/// Its length never depends on the target's name, which may already be at the filesystem's limit. Why: #3599.
fn temp_name(n: u32) -> String {
    format!(".darkmux-setup-{}-{n}", std::process::id())
}

/// A taken name, a link included, is skipped and never opened. Why: #3599.
fn create_temp(parent: &Path) -> io::Result<(fs::File, PathBuf)> {
    for n in 0..TEMP_ATTEMPTS {
        let tmp = parent.join(temp_name(n));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => return Ok((f, tmp)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{TEMP_ATTEMPTS} temp names beside the file are all taken"),
    ))
}

/// A failure removes only the temp file this call made. Why: #3599.
fn replace(
    parent: &Path,
    name: &std::ffi::OsStr,
    mode: Option<fs::Permissions>,
    fill: impl FnOnce(&mut fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let (mut f, tmp) = create_temp(parent)?;
    let placed = (|| {
        fill(&mut f)?;
        f.flush()?;
        if let Some(mode) = mode {
            f.set_permissions(mode)?;
        }
        fs::rename(&tmp, parent.join(name))
    })();
    if placed.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    placed
}

/// A file already there keeps its mode. Why: #3599.
pub(crate) fn write_file(root: &Path, rel: &Path, content: &[u8]) -> Result<()> {
    let (parent, name, existing) = prepare(root, rel)?;
    replace(&parent, &name, existing, |f| f.write_all(content))
        .with_context(|| format!("writing `{}` in the sandbox", rel.display()))
}

/// The copy takes `src`'s mode, as `fs::copy` does. Why: #3599.
pub(crate) fn copy_file(src: &Path, root: &Path, rel: &Path) -> Result<()> {
    let (parent, name, _) = prepare(root, rel)?;
    let mut from = fs::File::open(src).with_context(|| format!("opening {}", src.display()))?;
    let mode = from.metadata()?.permissions();
    replace(&parent, &name, Some(mode), |f| {
        io::copy(&mut from, f).map(|_| ())
    })
    .with_context(|| {
        format!(
            "copying {} to `{}` in the sandbox",
            src.display(),
            rel.display()
        )
    })
}

/// Never follows a symlink. Why: #3394.
pub(crate) fn make_folders(root: &Path, rel: &Path) -> Result<()> {
    let mut shown = PathBuf::new();
    for name in plain_names(rel)? {
        shown.push(name);
        ensure_folder(root, &shown)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    #[test]
    fn plain_names_refuses_escapes_and_empty_paths() {
        for bad in ["../x", "/etc/passwd", "a/../../b", "", "."] {
            assert!(
                plain_names(Path::new(bad)).is_err(),
                "{bad} must be refused"
            );
        }
        assert_eq!(plain_names(Path::new("./a/b")).unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn write_file_refuses_a_link_where_a_folder_is_needed() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        let root = tmp.path().join("root");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&root).unwrap();
        symlink(&outside, root.join("d")).unwrap();
        let err = write_file(&root, Path::new("d/x"), b"x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("`d`") && err.contains("symlink"), "{err}");
        assert!(!outside.join("x").exists());
    }

    #[test]
    fn write_file_refuses_a_file_where_a_folder_is_needed() {
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join("f"), "a file").unwrap();
        let err = write_file(tmp.path(), Path::new("f/x"), b"x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a folder"), "{err}");
    }

    #[test]
    fn write_file_refuses_a_folder_as_the_file() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("d")).unwrap();
        let err = write_file(tmp.path(), Path::new("d"), b"x")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
    }

    #[test]
    fn write_file_leaves_no_temp_file_behind() {
        let tmp = TempDir::new().unwrap();
        write_file(tmp.path(), Path::new("a/b.txt"), b"one").unwrap();
        write_file(tmp.path(), Path::new("a/b.txt"), b"two").unwrap();
        let names: Vec<_> = fs::read_dir(tmp.path().join("a"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["b.txt"]);
        assert_eq!(
            fs::read_to_string(tmp.path().join("a/b.txt")).unwrap(),
            "two"
        );
    }

    #[test]
    fn write_file_replaces_a_hard_link_instead_of_writing_into_it() {
        // Writing through the shared inode would change the file's other name too. Why: #3599.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "keep").unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::hard_link(&outside, root.join("f.txt")).unwrap();
        write_file(&root, Path::new("f.txt"), b"new").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), "new");
    }

    #[test]
    fn make_folders_refuses_a_link_and_makes_real_folders() {
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside");
        let root = tmp.path().join("root");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&root).unwrap();
        make_folders(&root, Path::new("a/b")).unwrap();
        assert!(root.join("a/b").is_dir());
        symlink(&outside, root.join("l")).unwrap();
        let err = make_folders(&root, Path::new("l/c"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("`l`"), "{err}");
        assert!(!outside.join("c").exists());
    }

    #[test]
    fn write_file_takes_a_name_as_long_as_the_filesystem_allows() {
        // A legal 250-byte name leaves no room for a temp name derived from it. Why: #3599.
        let tmp = TempDir::new().unwrap();
        let name = format!("{}.txt", "a".repeat(246));
        assert_eq!(name.len(), 250);
        write_file(tmp.path(), Path::new(&name), b"long").unwrap();
        assert_eq!(fs::read_to_string(tmp.path().join(&name)).unwrap(), "long");
    }

    #[test]
    fn a_link_planted_at_the_temp_name_is_never_written_through() {
        // The write must not open the link it finds at its temp name. Why: #3599.
        let tmp = TempDir::new().unwrap();
        let outside = tmp.path().join("outside.txt");
        fs::write(&outside, "keep").unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        symlink(&outside, root.join(temp_name(0))).unwrap();
        write_file(&root, Path::new("notes.txt"), b"new").unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
        assert_eq!(fs::read_to_string(root.join("notes.txt")).unwrap(), "new");
        assert!(fs::symlink_metadata(root.join(temp_name(0)))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn an_entry_the_fixture_holds_at_the_temp_name_survives() {
        // A name `create_new` refused is the fixture's, so the cleanup leaves it. Why: #3599.
        let tmp = TempDir::new().unwrap();
        fs::write(tmp.path().join(temp_name(0)), "the fixture's own").unwrap();
        write_file(tmp.path(), Path::new("notes.txt"), b"new").unwrap();
        assert_eq!(
            fs::read_to_string(tmp.path().join(temp_name(0))).unwrap(),
            "the fixture's own"
        );
        let failed = replace(tmp.path(), "x".as_ref(), None, |_| {
            Err(io::Error::other("fill failed"))
        });
        assert!(failed.is_err());
        assert_eq!(
            fs::read_to_string(tmp.path().join(temp_name(0))).unwrap(),
            "the fixture's own"
        );
    }

    #[test]
    fn a_failed_write_leaves_no_temp_file_behind() {
        let tmp = TempDir::new().unwrap();
        let failed = replace(tmp.path(), "x".as_ref(), None, |_| {
            Err(io::Error::other("fill failed"))
        });
        assert!(failed.is_err());
        // A rename that fails after the fill: the target is a non-empty folder.
        fs::create_dir(tmp.path().join("full")).unwrap();
        fs::write(tmp.path().join("full/in"), "").unwrap();
        let failed = replace(tmp.path(), "full".as_ref(), None, |f| f.write_all(b"x"));
        assert!(failed.is_err());
        let names: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec!["full"], "only the folder is left");
    }

    #[test]
    fn create_temp_gives_up_when_every_name_is_taken() {
        let tmp = TempDir::new().unwrap();
        for n in 0..TEMP_ATTEMPTS {
            fs::write(tmp.path().join(temp_name(n)), "").unwrap();
        }
        let err = create_temp(tmp.path()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn a_folder_that_cannot_be_made_is_named_by_its_sandbox_path() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o500)).unwrap();
        let err = write_file(&root, Path::new("a/x"), b"x").map_err(|e| format!("{e:#}"));
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let err = err.unwrap_err();
        assert!(err.starts_with("creating `a` in the sandbox"), "{err}");
        assert!(!err.contains(&*root.to_string_lossy()), "{err}");
    }
}
