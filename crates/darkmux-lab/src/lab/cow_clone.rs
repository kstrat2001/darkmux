//! Copy-on-write clone of a fixture into a run's own sandbox, through `cp` instead of a new crate. POSIX only.
//! Why: #488.

use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn cow_clone_dir(src: &Path, dst: &Path) -> Result<()> {
    let real = real_source(src)?.ok_or_else(|| anyhow!("source dir does not exist: {}", src.display()))?;
    check_destination(dst)?;
    clone_with(&cow_attempts(), &real, dst)
}

/// `None` when nothing is there. `cp` copies a linked source as a link, so a clone of one would be the original.
/// Why: #488.
pub(crate) fn real_source(src: &Path) -> Result<Option<PathBuf>> {
    match src.canonicalize() {
        Ok(real) => Ok(Some(real)),
        Err(e) => match std::fs::read_link(src) {
            Ok(target) => Err(e).with_context(|| {
                format!(
                    "the source folder {} is a symlink to {}, which cannot be opened. Point it at the folder to copy, or delete it",
                    src.display(),
                    target.display()
                )
            }),
            Err(_) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(e).with_context(|| format!("opening the source folder {}", src.display())),
        },
    }
}

fn check_destination(dst: &Path) -> Result<()> {
    if dst.exists() {
        return Err(anyhow!(
            "destination already exists: {} (clone refuses to overwrite)",
            dst.display()
        ));
    }
    match dst.parent() {
        Some(parent) if !parent.exists() => Err(anyhow!(
            "destination parent does not exist: {} (caller must create)",
            parent.display()
        )),
        _ => Ok(()),
    }
}

fn clone_with(attempts: &[Vec<&str>], src: &Path, dst: &Path) -> Result<()> {
    let mut errors: Vec<String> = Vec::new();
    for attempt in attempts {
        match run_cp(attempt, src, dst) {
            Ok(()) => return refuse_linked_clone(src, dst),
            Err(msg) => errors.push(msg),
        }
    }
    // The first failure is kept across fallbacks: a clonefile error says more than the plain copy's. Why: #3953.
    Err(anyhow!(
        "all cp attempts failed for {} → {}:\n  first attempt: {}\n  last attempt:  {}",
        src.display(),
        dst.display(),
        errors.first().map_or("no attempts ran", String::as_str),
        errors.last().map_or("no attempts ran", String::as_str)
    ))
    .context("cow_clone_dir")
}

fn run_cp(attempt: &[&str], src: &Path, dst: &Path) -> std::result::Result<(), String> {
    let out = Command::new("cp")
        .args(attempt)
        .arg(src)
        .arg(dst)
        .output()
        .map_err(|e| format!("cp {attempt:?} failed to spawn: {e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let _ = std::fs::remove_dir_all(dst);
    Err(format!(
        "cp {:?} returned status {}: {}",
        attempt,
        out.status.code().unwrap_or(-1),
        said(&String::from_utf8_lossy(&out.stderr))
    ))
}

/// `cp` says the same for every file on a full disk. Why: #3774.
fn said(stderr: &str) -> String {
    let (first, more) = (stderr.trim().lines().next().unwrap_or_default(), stderr.trim().lines().skip(1).count());
    match more {
        0 => first.to_string(),
        1 => format!("{first} (and 1 more line)"),
        n => format!("{first} (and {n} more lines)"),
    }
}

/// Before anything prunes or writes the clone: through a link, both would reach the original. Why: #488.
fn refuse_linked_clone(src: &Path, dst: &Path) -> Result<()> {
    if std::fs::symlink_metadata(dst).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(anyhow!(
            "the clone of {} at {} is a symlink, not a copy; darkmux changes nothing through it",
            src.display(),
            dst.display()
        ));
    }
    Ok(())
}

/// Clones verbatim, then prunes the clone: filtering during the copy would lose the fast clonefile path. Why: #609.
pub(crate) fn cow_clone_dir_excluding(
    src: &Path,
    dst: &Path,
    exclude_dir_names: &[&str],
) -> Result<()> {
    cow_clone_dir(src, dst)?; // existing clonefile/reflink copy (verbatim, fast)
    for name in exclude_dir_names {
        let p = dst.join(name);
        // An artifact can be a file (`.coverage`); a link is removed as a link. Why: #3354.
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if meta.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            }
            .with_context(|| format!("pruning artifact dir from clone: {}", p.display()))?;
        }
    }
    Ok(())
}

fn cow_attempts() -> Vec<Vec<&'static str>> {
    if cfg!(target_os = "macos") {
        // `-c` is APFS clonefile; plain `-R` covers every other filesystem. Why: #488.
        vec![vec!["-c", "-R"], vec!["-R"]]
    } else {
        // Reflink where the filesystem has it; the plain copy is for a `cp` without that option. Why: #488.
        vec![vec!["--reflink=auto", "-r"], vec!["-r"]]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn clones_simple_dir() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "alpha").unwrap();
        std::fs::write(src.join("b.txt"), "beta").unwrap();
        let dst = tmp.path().join("dst");

        cow_clone_dir(&src, &dst).unwrap();

        assert!(dst.exists());
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "alpha");
        assert_eq!(std::fs::read_to_string(dst.join("b.txt")).unwrap(), "beta");
    }

    #[test]
    fn clones_nested_dir_structure() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("sub/deep")).unwrap();
        std::fs::write(src.join("sub/deep/file.txt"), "deep content").unwrap();
        std::fs::write(src.join("top.txt"), "top content").unwrap();
        let dst = tmp.path().join("dst");

        cow_clone_dir(&src, &dst).unwrap();

        assert_eq!(
            std::fs::read_to_string(dst.join("sub/deep/file.txt")).unwrap(),
            "deep content"
        );
        assert_eq!(
            std::fs::read_to_string(dst.join("top.txt")).unwrap(),
            "top content"
        );
    }

    #[test]
    fn rejects_missing_source() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("does-not-exist");
        let dst = tmp.path().join("dst");
        let err = cow_clone_dir(&src, &dst).unwrap_err();
        assert!(
            err.to_string().contains("source dir does not exist"),
            "expected missing-source error, got: {}",
            err
        );
    }

    #[test]
    fn rejects_existing_destination() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        let err = cow_clone_dir(&src, &dst).unwrap_err();
        assert!(
            err.to_string().contains("destination already exists"),
            "expected existing-dest error, got: {}",
            err
        );
    }

    #[test]
    fn rejects_missing_destination_parent() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let dst = tmp.path().join("missing-parent").join("dst");
        let err = cow_clone_dir(&src, &dst).unwrap_err();
        assert!(
            err.to_string().contains("destination parent does not exist"),
            "expected missing-parent error, got: {}",
            err
        );
    }

    #[test]
    fn cloned_destination_is_independent_of_source() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("baseline.txt"), "original").unwrap();
        let dst = tmp.path().join("dst");

        cow_clone_dir(&src, &dst).unwrap();

        std::fs::write(dst.join("baseline.txt"), "modified").unwrap();
        std::fs::write(dst.join("new-file.txt"), "added in clone").unwrap();

        assert_eq!(
            std::fs::read_to_string(src.join("baseline.txt")).unwrap(),
            "original",
            "source file was mutated by clone edit — COW invariant broken"
        );
        assert!(
            !src.join("new-file.txt").exists(),
            "source got the clone's new file — COW invariant broken"
        );
    }

    #[test]
    fn excluding_clone_prunes_artifact_dirs_but_keeps_node_modules() {
        // The clone keeps `node_modules`, which the in-sandbox `npm test` needs. Why: #609.
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join(".darkmux-runtime")).unwrap();
        std::fs::write(src.join(".darkmux-runtime/x"), "runtime droppings").unwrap();
        std::fs::create_dir_all(src.join("coverage")).unwrap();
        std::fs::write(src.join("coverage/y"), "jest html").unwrap();
        std::fs::create_dir_all(src.join("node_modules")).unwrap();
        std::fs::write(src.join("node_modules/z"), "dep").unwrap();
        std::fs::write(src.join("keep.txt"), "real content").unwrap();
        let dst = tmp.path().join("dst");

        cow_clone_dir_excluding(&src, &dst, &[".darkmux-runtime", "coverage"]).unwrap();

        assert!(
            !dst.join(".darkmux-runtime").exists(),
            ".darkmux-runtime must be pruned from the clone"
        );
        assert!(
            !dst.join("coverage").exists(),
            "coverage must be pruned from the clone"
        );
        assert!(
            dst.join("node_modules/z").exists(),
            "node_modules must survive the clone (in-sandbox tests need deps)"
        );
        assert!(dst.join("keep.txt").exists(), "real content must survive");
    }

    /// A project with what a run would prune (`.git`, `target`), and its file listing.
    fn project(tmp: &TempDir) -> std::path::PathBuf {
        let real = tmp.path().join("code/project");
        std::fs::create_dir_all(real.join(".git")).unwrap();
        std::fs::create_dir_all(real.join("target")).unwrap();
        std::fs::write(real.join(".git/HEAD"), "ref").unwrap();
        std::fs::write(real.join("target/out"), "built").unwrap();
        std::fs::write(real.join("a.txt"), "alpha").unwrap();
        real
    }

    fn assert_untouched(real: &Path) {
        assert_eq!(std::fs::read_to_string(real.join(".git/HEAD")).ok().as_deref(), Some("ref"), "the original lost its .git");
        assert_eq!(std::fs::read_to_string(real.join("target/out")).ok().as_deref(), Some("built"), "the original lost its target");
        assert_eq!(std::fs::read_to_string(real.join("a.txt")).ok().as_deref(), Some("alpha"), "the original was edited");
        assert_eq!(std::fs::read_dir(real).unwrap().count(), 3, "the original gained a file");
    }

    fn link(tmp: &TempDir, target: &Path) -> std::path::PathBuf {
        let at = tmp.path().join("sandboxes/w");
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, &at).unwrap();
        at
    }

    #[test]
    fn a_linked_source_is_copied_and_the_original_is_untouched() {
        for relative in [false, true] {
            let tmp = TempDir::new().unwrap();
            let real = project(&tmp);
            let src = if relative { link(&tmp, Path::new("../code/project")) } else { link(&tmp, &real) };
            let dst = tmp.path().join("dst");

            cow_clone_dir_excluding(&src, &dst, &[".git", "target"]).unwrap();
            assert_untouched(&real);
            assert!(std::fs::symlink_metadata(&dst).unwrap().is_dir(), "relative={relative}: the clone is not a folder");
            assert!(!dst.join(".git").exists() && !dst.join("target").exists(), "relative={relative}: not pruned");

            std::fs::write(dst.join("a.txt"), "edited").unwrap();
            std::fs::write(dst.join("new.txt"), "new").unwrap();
            assert_untouched(&real);
        }
    }

    #[test]
    fn a_link_that_leads_nowhere_is_refused_by_name() {
        let tmp = TempDir::new().unwrap();
        let src = link(&tmp, Path::new("../code/moved-away"));
        let dst = tmp.path().join("dst");
        let err = format!("{:#}", cow_clone_dir(&src, &dst).unwrap_err());
        assert!(err.contains("is a symlink") && err.contains("sandboxes/w") && err.contains("../code/moved-away"), "{err}");
        assert!(std::fs::symlink_metadata(&dst).is_err(), "a refusal leaves no clone");
    }
    #[test]
    fn every_copy_command_copies_a_linked_source() {
        let mut attempts = cow_attempts();
        attempts.push(vec!["-r"]);
        for attempt in attempts {
            let tmp = TempDir::new().unwrap();
            let real = project(&tmp);
            let src = real_source(&link(&tmp, &real)).unwrap().unwrap();
            let dst = tmp.path().join("dst");
            clone_with(std::slice::from_ref(&attempt), &src, &dst).unwrap();
            assert!(std::fs::symlink_metadata(&dst).unwrap().is_dir(), "{attempt:?}");
            std::fs::write(dst.join("a.txt"), "edited").unwrap();
            assert_untouched(&real);
        }
    }

    #[test]
    fn a_clone_that_is_still_a_link_is_refused() {
        let tmp = TempDir::new().unwrap();
        let real = project(&tmp);
        let src = link(&tmp, &real);
        let dst = tmp.path().join("dst");
        let err = clone_with(&[vec!["-R", "-P"]], &src, &dst).unwrap_err().to_string();
        assert!(std::fs::symlink_metadata(&dst).unwrap().file_type().is_symlink(), "precondition: cp copied the link");
        assert!(err.contains("is a symlink, not a copy"), "{err}");
        assert_untouched(&real);
    }

    #[test]
    fn a_source_that_cannot_be_opened_is_an_error_and_not_a_missing_one() {
        let tmp = TempDir::new().unwrap();
        assert_eq!(real_source(&tmp.path().join("nothing")).unwrap(), None);
        std::fs::write(tmp.path().join("file"), "x").unwrap();
        let err = format!("{:#}", real_source(&tmp.path().join("file/below")).unwrap_err());
        assert!(err.contains("opening the source folder"), "{err}");
        let at = tmp.path().join("loop");
        std::os::unix::fs::symlink("loop", &at).unwrap();
        let err = format!("{:#}", real_source(&at).unwrap_err());
        assert!(err.contains("is a symlink to loop"), "{err}");
    }

    #[test]
    fn a_failed_copy_names_the_first_and_the_last_attempt() {
        let tmp = TempDir::new().unwrap();
        let attempts = [vec!["--no-such-option-1"], vec!["--no-such-option-2"]];
        let err = format!("{:#}", clone_with(&attempts, &project(&tmp), &tmp.path().join("dst")).unwrap_err());
        assert!(err.contains("first attempt: cp [\"--no-such-option-1\"]"), "{err}");
        assert!(err.contains("last attempt:  cp [\"--no-such-option-2\"]"), "{err}");
    }

    /// Why: #3774. A full disk makes `cp` print a line for every file.
    #[test]
    fn a_failed_copy_shows_the_first_line_of_cp_and_counts_the_rest() {
        let tmp = TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        for i in 0..9 {
            std::fs::write(src.join(format!("f{i}")), "x").unwrap();
            std::fs::set_permissions(src.join(format!("f{i}")), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        }
        let err = format!("{:#}", cow_clone_dir(&src, &tmp.path().join("dst")).unwrap_err());
        assert_eq!(err.matches("cp: ").count(), 2, "one for each attempt: {err}");
        assert_eq!(err.matches(" (and 8 more lines)").count(), 2, "{err}");
        assert_eq!(said("one\n"), "one");
        assert_eq!(said("one\ntwo"), "one (and 1 more line)");
        assert_eq!(said(""), "");
    }
}
