//! Copy-on-write clone of a fixture into a run's own sandbox, through `cp` instead of a new crate. POSIX only.
//! Why: #488.

use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::process::Command;

pub(crate) fn cow_clone_dir(src: &Path, dst: &Path) -> Result<()> {
    if !src.exists() {
        return Err(anyhow!("source dir does not exist: {}", src.display()));
    }
    if dst.exists() {
        return Err(anyhow!(
            "destination already exists: {} (clone refuses to overwrite)",
            dst.display()
        ));
    }
    if let Some(parent) = dst.parent() {
        if !parent.exists() {
            return Err(anyhow!(
                "destination parent does not exist: {} (caller must create)",
                parent.display()
            ));
        }
    }

    // The first failure is kept across fallbacks: a clonefile error says more than the plain copy's. Why: #3953.
    let attempts = cow_attempts();
    let mut first_err: Option<String> = None;
    let mut last_err: Option<String> = None;
    for attempt in &attempts {
        let mut cmd = Command::new("cp");
        for arg in attempt.iter() {
            cmd.arg(arg);
        }
        cmd.arg(src);
        cmd.arg(dst);
        match cmd.output() {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                let msg = format!(
                    "cp {:?} returned status {}: {}",
                    attempt,
                    out.status.code().unwrap_or(-1),
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                if first_err.is_none() {
                    first_err = Some(msg.clone());
                }
                last_err = Some(msg);
                let _ = std::fs::remove_dir_all(dst);
            }
            Err(e) => {
                let msg = format!("cp {:?} failed to spawn: {}", attempt, e);
                if first_err.is_none() {
                    first_err = Some(msg.clone());
                }
                last_err = Some(msg);
            }
        }
    }
    Err(anyhow!(
        "all cp attempts failed for {} → {}:\n  first attempt: {}\n  last attempt:  {}",
        src.display(),
        dst.display(),
        first_err.unwrap_or_else(|| "no attempts ran".into()),
        last_err.unwrap_or_else(|| "no attempts ran".into())
    ))
    .context("cow_clone_dir")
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
}
