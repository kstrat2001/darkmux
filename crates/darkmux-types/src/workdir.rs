//! `--workdir` validation shared by the internal runtime and the fleet runner: refuse an
//! operator-named symlink (macOS firmlinks allowed), then canonicalize. Why: #232.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Component, Path, PathBuf};

/// The first symlink in `path` that is not a macOS firmlink. Stops at a missing component,
/// which `canonicalize()` reports.
pub fn first_user_symlink_in(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut acc = PathBuf::new();
    for component in path.components() {
        acc.push(component);
        let meta = match std::fs::symlink_metadata(&acc) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if meta.file_type().is_symlink() && !is_macos_firmlink(&acc) {
            return Ok(Some(acc));
        }
    }
    Ok(None)
}

/// `/tmp`, `/var` and `/etc` only: the firmlinks real workdirs cross.
pub fn is_macos_firmlink(p: &Path) -> bool {
    matches!(p.to_str(), Some("/tmp" | "/var" | "/etc"))
}

/// `path` read from `base`, with every link and `..` before its last part resolved. The last part stays as named, so a
/// link there is still seen as one; parts that do not exist yet are kept. Why: #3743.
pub fn absolute_in(base: &Path, path: &Path) -> PathBuf {
    let joined = base.join(path);
    match (joined.parent(), joined.file_name()) {
        (Some(parent), Some(name)) => real_path(parent).join(name),
        _ => real_path(&joined),
    }
}

fn real_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        if part == Component::ParentDir {
            out.pop();
        } else {
            out.push(part);
            out = out.canonicalize().unwrap_or(out);
        }
    }
    out
}

/// The one path of a workdir a launch is about to make, for its records and every later command. Refuses the
/// operator-named symlink [`validate_workdir`] would refuse once it is made. Why: #3743.
pub fn new_workdir(path: &Path) -> Result<PathBuf> {
    let here = std::env::current_dir().context("reading the current folder")?;
    refuse_user_symlink(&here.join(path))?;
    Ok(absolute_in(&here, path))
}

/// Refuse an operator-named symlink, canonicalize, confirm a directory; returns the canonical path.
/// Messages name the workdir, never a flag. Why: #227, #2302.
pub fn validate_workdir(path: &Path) -> Result<PathBuf> {
    refuse_user_symlink(path)?;
    let resolved = path.canonicalize().with_context(|| {
        format!(
            "workdir path does not exist or cannot be resolved: {} \
             (from the step's `config.workdir`, the task, or `--workdir`)",
            path.display()
        )
    })?;
    if !resolved.is_dir() {
        return Err(anyhow!(
            "workdir path is not a directory: {} \
             (from the step's `config.workdir`, the task, or `--workdir`)",
            resolved.display()
        ));
    }
    Ok(resolved)
}

fn refuse_user_symlink(path: &Path) -> Result<()> {
    if let Some(offending) = first_user_symlink_in(path)
        .with_context(|| format!("checking the workdir for symlinks: {}", path.display()))?
    {
        bail!(
            "workdir traverses an operator-named symlink at {} — refusing to follow.\n  \
             Use the real directory path directly to prevent unintended r/w. \
             (macOS firmlinks /tmp, /var, /etc are tolerated; user-named symlinks anywhere \
             in the path are not.)",
            offending.display()
        );
    }
    Ok(())
}

/// The `gitdir:` target of `workdir/.git` when it is a pointer file, verbatim; `None` otherwise.
/// Advisory only, so I/O errors fold to `None`. Why: #2294.
pub fn worktree_gitdir_target(workdir: &Path) -> Option<PathBuf> {
    let git_path = workdir.join(".git");
    let meta = std::fs::symlink_metadata(&git_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let contents = std::fs::read_to_string(&git_path).ok()?;
    let target = contents.lines().next()?.trim().strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    Some(PathBuf::from(target))
}

/// Each kind breaks git in the dispatch container but has its own remedy. Why: #2294.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitdirPointerKind {
    /// A `git worktree add` checkout (`.git/worktrees/<name>`).
    Worktree,
    /// A submodule checkout (`.git/modules/<path>`): point the workdir at the superproject root.
    Submodule,
    /// An absolute pointer with neither marker (`--separate-git-dir`): the remedy stays neutral.
    Separate,
}

/// A checkout whose `.git` is a pointer FILE rather than the ordinary
/// `.git` directory, found at or under an operator-supplied workdir.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitGitdir {
    /// The workdir itself, or an immediate child of it for the crawl shape.
    pub checkout: PathBuf,
    /// The parsed `gitdir:` target, verbatim (absolute or relative,
    /// exactly as git wrote it).
    pub target: PathBuf,
    pub kind: GitdirPointerKind,
    /// The superproject root, for [`GitdirPointerKind::Submodule`] only.
    pub superproject: Option<PathBuf>,
}

/// Component-wise, never a substring match.
fn names_git_subdir(target: &Path, name: &str) -> bool {
    let mut comps = target.components().peekable();
    while let Some(c) = comps.next() {
        if c.as_os_str() == ".git" && comps.peek().is_some_and(|n| n.as_os_str() == name) {
            return true;
        }
    }
    false
}

/// Lexical: only derives a path for a diagnostic message.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Keys on the structural marker, never on relative-vs-absolute (git 2.48 relative worktree pointers).
/// Why: #2294.
pub fn classify_gitdir_target(target: &Path) -> GitdirPointerKind {
    if names_git_subdir(target, "worktrees") {
        GitdirPointerKind::Worktree
    } else if names_git_subdir(target, "modules") || target.is_relative() {
        // A relative pointer with neither marker resolves inside a parent tree: the submodule shape.
        GitdirPointerKind::Submodule
    } else {
        GitdirPointerKind::Separate
    }
}

/// The parent of the `.git` directory the target names.
fn submodule_superproject(checkout: &Path, target: &Path) -> Option<PathBuf> {
    let resolved = if target.is_absolute() {
        lexical_normalize(target)
    } else {
        lexical_normalize(&checkout.join(target))
    };
    let mut acc = PathBuf::new();
    for c in resolved.components() {
        if c.as_os_str() == ".git" {
            return Some(acc);
        }
        acc.push(c.as_os_str());
    }
    None
}

/// Every split-gitdir checkout at `workdir`, or one level under it when it has no `.git` of its own
/// (the crawl mounts the parent of each source's worktree). Why: #3188.
pub fn find_split_gitdirs(workdir: &Path) -> Vec<SplitGitdir> {
    if let Some(found) = split_gitdir_at(workdir) {
        return vec![found];
    }
    if std::fs::symlink_metadata(workdir.join(".git")).is_ok() {
        // An ordinary repo: its own identity is the answer, so its children are not scanned.
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(workdir) else {
        return Vec::new();
    };
    let mut children: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    children.sort();
    children.iter().filter_map(|c| split_gitdir_at(c)).collect()
}

/// [`find_split_gitdirs`] for exactly one directory, no child scan.
fn split_gitdir_at(dir: &Path) -> Option<SplitGitdir> {
    let target = worktree_gitdir_target(dir)?;
    let kind = classify_gitdir_target(&target);
    let superproject = match kind {
        GitdirPointerKind::Submodule => submodule_superproject(dir, &target),
        GitdirPointerKind::Worktree | GitdirPointerKind::Separate => None,
    };
    Some(SplitGitdir {
        checkout: dir.to_path_buf(),
        target,
        kind,
        superproject,
    })
}

/// `<darkmux root>/worktrees`, `ForceUser` so the containment check never depends on cwd.
/// Why: #840, #2450.
pub fn worktrees_base_dir() -> PathBuf {
    crate::paths::resolve(crate::paths::ResolveScope::ForceUser).root.join("worktrees")
}

/// A workdir for a queue-originated dispatch: `validate_workdir` plus containment under the
/// worktrees base, which is created first so both sides are canonical. Why: #840.
pub fn validate_remote_workdir(path: &Path) -> Result<PathBuf> {
    let base = worktrees_base_dir();
    std::fs::create_dir_all(&base).with_context(|| {
        format!(
            "creating worktrees base for containment check: {}",
            base.display()
        )
    })?;
    let canon_base = base.canonicalize().with_context(|| {
        format!(
            "canonicalizing worktrees base for containment check: {}",
            base.display()
        )
    })?;
    validate_remote_workdir_in(path, &canon_base)
}

/// `canon_base` must be canonical: `starts_with` is a lexical prefix test.
pub fn validate_remote_workdir_in(path: &Path, canon_base: &Path) -> Result<PathBuf> {
    // 1. Symlink guard (same as validate_workdir).
    if let Some(offending) = first_user_symlink_in(path)
        .with_context(|| format!("checking --workdir for symlinks: {}", path.display()))?
    {
        bail!(
            "workdir traverses an operator-named symlink at {} — refusing to follow. \
             Queue-originated dispatches must use real directory paths under the \
             worktrees base.",
            offending.display()
        );
    }

    // 2. Must exist and be a directory.
    let resolved = path.canonicalize().with_context(|| {
        format!(
            "workdir path does not exist or cannot be resolved: {} \
             (from the queued job's `workdir`)",
            path.display()
        )
    })?;
    if !resolved.is_dir() {
        return Err(anyhow!(
            "workdir path is not a directory: {} (from the queued job's `workdir`)",
            resolved.display()
        ));
    }

    // 3. Contained under the base; both sides are canonical, so `..` cannot escape.
    if !resolved.starts_with(canon_base) {
        bail!(
            "--workdir {} is outside the allowed worktrees base {}; \
             queue-originated dispatches must use paths under {}",
            resolved.display(),
            canon_base.display(),
            canon_base.display()
        );
    }

    // Why: #3451.
    if resolved == canon_base {
        bail!(
            "--workdir {} is the worktrees base itself, not a worktree under it",
            resolved.display()
        );
    }
    let dotted = resolved
        .strip_prefix(canon_base)
        .map(|rel| {
            rel.components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
        })
        .unwrap_or(true);
    if dotted {
        bail!(
            "--workdir {} is under a dot entry of the worktrees base, which holds darkmux's own \
             repositories and records, never a workdir",
            resolved.display()
        );
    }

    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    /// Why: #3743.
    #[test]
    fn a_path_has_one_absolute_form_whatever_exists_of_it() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("real/sub")).unwrap();
        std::os::unix::fs::symlink(root.join("real/sub"), root.join("link")).unwrap();
        for (path, want) in [
            ("new", "new"),
            ("./new/", "new"),
            ("real/sub/../new", "real/new"),
            ("link/../new", "real/new"),
            ("no/such/../new", "no/new"),
            ("link", "link"),
            ("real/sub/..", "real"),
        ] {
            assert_eq!(absolute_in(&root, Path::new(path)), root.join(want), "{path}");
        }
        assert_eq!(absolute_in(Path::new("/elsewhere"), &root.join("new")), root.join("new"));
        assert!(new_workdir(&root.join("real/new")).is_ok());
        assert!(new_workdir(&root.join("link/new")).unwrap_err().to_string().contains("symlink"));
    }

    #[test]
    fn first_user_symlink_in_returns_none_for_real_path() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        assert!(first_user_symlink_in(&real).unwrap().is_none());
    }

    #[test]
    fn first_user_symlink_in_detects_leaf_symlink() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let sym = tmp.path().join("evilsym");
        symlink(&target, &sym).unwrap();
        assert_eq!(first_user_symlink_in(&sym).unwrap(), Some(sym));
    }

    #[test]
    fn first_user_symlink_in_detects_middle_component_symlink() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(real.join("child")).unwrap();
        let sym = tmp.path().join("sym");
        symlink(&real, &sym).unwrap();
        let probe = sym.join("child");
        assert_eq!(first_user_symlink_in(&probe).unwrap(), Some(sym));
    }

    #[test]
    fn first_user_symlink_in_returns_none_when_path_does_not_exist() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        assert!(first_user_symlink_in(&missing).unwrap().is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn first_user_symlink_in_tolerates_macos_tmp_firmlink() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros();
        let path = std::path::PathBuf::from(format!("/tmp/dm_firmlink_test_{unique}"));
        std::fs::create_dir(&path).unwrap();
        let result = first_user_symlink_in(&path);
        let _ = std::fs::remove_dir(&path);
        assert!(result.unwrap().is_none(), "/tmp/foo must not trip on firmlink");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn first_user_symlink_in_still_catches_user_symlink_under_tmp() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let unique = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros();
        let target = std::path::PathBuf::from(format!("/tmp/dm_target_{unique}"));
        let sym = std::path::PathBuf::from(format!("/tmp/dm_sym_{unique}"));
        std::fs::create_dir(&target).unwrap();
        symlink(&target, &sym).unwrap();
        let result = first_user_symlink_in(&sym);
        let _ = std::fs::remove_file(&sym);
        let _ = std::fs::remove_dir(&target);
        let offending = result.unwrap().expect("user symlink under /tmp must still be caught");
        assert!(offending.to_string_lossy().contains(&format!("dm_sym_{unique}")));
    }

    // worktree_gitdir_target. Why: #2294.

    /// Pins the git config the fixtures depend on (`worktree.useRelativePaths`, `commit.gpgsign`)
    /// and cuts out every other ambient knob.
    fn git_cmd(cwd: &Path) -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        cmd.current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .args(["-c", "commit.gpgsign=false"]);
        cmd
    }

    fn run_git_with(relative_worktree_paths: bool, args: &[&str], cwd: &Path) {
        let mut cmd = git_cmd(cwd);
        cmd.args([
            "-c",
            if relative_worktree_paths {
                "worktree.useRelativePaths=true"
            } else {
                "worktree.useRelativePaths=false"
            },
        ]);
        let out = cmd
            .args(args)
            .output()
            .expect("git must be on PATH to run this test");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn run_git(args: &[&str], cwd: &Path) {
        run_git_with(false, args, cwd);
    }

    /// A real repo with one commit and a real worktree off it.
    fn real_worktree_fixture_with(relative_worktree_paths: bool) -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let main_repo = tmp.path().join("main-repo");
        std::fs::create_dir(&main_repo).unwrap();
        run_git_with(relative_worktree_paths, &["init", "-q", "-b", "main"], &main_repo);
        std::fs::write(main_repo.join("f.txt"), "hello\n").unwrap();
        run_git_with(relative_worktree_paths, &["add", "f.txt"], &main_repo);
        run_git_with(relative_worktree_paths, &["commit", "-q", "-m", "init"], &main_repo);
        let worktree = tmp.path().join("the-worktree");
        run_git_with(
            relative_worktree_paths,
            &[
                "worktree",
                "add",
                "-q",
                worktree.to_str().unwrap(),
                "-b",
                "wt-branch",
            ],
            &main_repo,
        );
        (tmp, main_repo, worktree)
    }

    fn real_worktree_fixture() -> (TempDir, PathBuf, PathBuf) {
        real_worktree_fixture_with(false)
    }

    fn one_split_gitdir(workdir: &Path) -> Option<SplitGitdir> {
        let found = find_split_gitdirs(workdir);
        assert!(found.len() <= 1, "expected at most one hit, got {found:?}");
        found.into_iter().next()
    }

    #[test]
    fn worktree_gitdir_target_detects_a_real_git_worktree() {
        let (_tmp, main_repo, worktree) = real_worktree_fixture();
        let target = worktree_gitdir_target(&worktree)
            .expect("a real `git worktree add` checkout must be detected");
        // git writes an absolute, canonical path into `.git/worktrees/<name>`.
        let canon_main_repo = main_repo.canonicalize().unwrap();
        assert!(target.is_absolute(), "gitdir target must be absolute: {target:?}");
        assert!(
            target.starts_with(canon_main_repo.join(".git").join("worktrees")),
            "gitdir target {target:?} must point into the main repo's .git/worktrees/ \
             (canonical main repo: {canon_main_repo:?})"
        );
        assert!(
            !target.starts_with(&worktree),
            "gitdir target {target:?} must NOT be inside the worktree tree itself \
             (that's the whole bug: it's outside what gets bind-mounted)"
        );
    }

    #[test]
    fn worktree_gitdir_target_is_none_for_the_main_checkout() {
        let (_tmp, main_repo, _worktree) = real_worktree_fixture();
        assert!(worktree_gitdir_target(&main_repo).is_none());
    }

    #[test]
    fn worktree_gitdir_target_is_none_for_a_plain_directory() {
        let tmp = TempDir::new().unwrap();
        let plain = tmp.path().join("not-a-repo-at-all");
        std::fs::create_dir(&plain).unwrap();
        assert!(worktree_gitdir_target(&plain).is_none());
    }

    #[test]
    fn worktree_gitdir_target_is_none_when_git_missing_entirely() {
        let tmp = TempDir::new().unwrap();
        assert!(worktree_gitdir_target(tmp.path()).is_none());
    }

    #[test]
    fn worktree_gitdir_target_is_none_for_malformed_pointer_file() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join(".git"), "not a gitdir line at all\n").unwrap();
        assert!(worktree_gitdir_target(tmp.path()).is_none());
    }

    // Relative `gitdir:` pointers (git 2.48+ `worktree.useRelativePaths`).

    #[test]
    fn a_relative_worktree_pointer_is_not_mistaken_for_a_submodule() {
        let tmp = TempDir::new().unwrap();
        let wt = tmp.path().join("the-worktree");
        std::fs::create_dir(&wt).unwrap();
        std::fs::write(
            wt.join(".git"),
            "gitdir: ../main-repo/.git/worktrees/the-worktree\n",
        )
        .unwrap();
        let target = worktree_gitdir_target(&wt).expect("a relative pointer is still a pointer");
        assert!(target.is_relative(), "{target:?}");
        assert_eq!(
            classify_gitdir_target(&target),
            GitdirPointerKind::Worktree,
            "relative-vs-absolute must not decide the kind; the `.git/worktrees` marker does"
        );
        let found = one_split_gitdir(&wt).expect("must be found");
        assert_eq!(found.kind, GitdirPointerKind::Worktree);
        assert_eq!(found.superproject, None, "a worktree has no superproject remedy");
    }

    #[test]
    fn real_git_relative_worktree_pointer_is_detected_as_a_worktree() {
        let (_tmp, _main_repo, worktree) = real_worktree_fixture_with(true);
        let raw = std::fs::read_to_string(worktree.join(".git")).unwrap();
        let found = one_split_gitdir(&worktree).expect("a real worktree must be detected");
        assert_eq!(
            found.kind,
            GitdirPointerKind::Worktree,
            "raw pointer file was: {raw:?}"
        );
        if raw.contains("gitdir: ..") {
            assert!(
                found.target.is_relative(),
                "git honored useRelativePaths, so the parsed target must be relative: {raw:?}"
            );
        }
    }

    // Submodules: a pointer file that is not a worktree.

    fn real_submodule_fixture() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let inner = tmp.path().join("inner-repo");
        std::fs::create_dir(&inner).unwrap();
        run_git(&["init", "-q", "-b", "main"], &inner);
        std::fs::write(inner.join("lib.txt"), "lib\n").unwrap();
        run_git(&["add", "lib.txt"], &inner);
        run_git(&["commit", "-q", "-m", "inner"], &inner);

        let super_repo = tmp.path().join("super-repo");
        std::fs::create_dir(&super_repo).unwrap();
        run_git(&["init", "-q", "-b", "main"], &super_repo);
        std::fs::write(super_repo.join("top.txt"), "top\n").unwrap();
        run_git(&["add", "top.txt"], &super_repo);
        run_git(&["commit", "-q", "-m", "super"], &super_repo);
        // Modern git refuses the local `file://` transport for submodules unless this is set.
        run_git(
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                inner.to_str().unwrap(),
                "vendor/sub",
            ],
            &super_repo,
        );
        let sub = super_repo.join("vendor").join("sub");
        (tmp, super_repo, sub)
    }

    #[test]
    fn a_submodule_checkout_is_classified_as_a_submodule_naming_the_superproject() {
        let (_tmp, super_repo, sub) = real_submodule_fixture();
        let found = one_split_gitdir(&sub).expect("a submodule checkout is a split gitdir");
        assert_eq!(
            found.kind,
            GitdirPointerKind::Submodule,
            "target was {:?}",
            found.target
        );
        let superproject = found
            .superproject
            .expect("a submodule must name its superproject as the remedy");
        assert_eq!(
            superproject.canonicalize().unwrap(),
            super_repo.canonicalize().unwrap(),
            "the remedy must be the superproject ROOT (parsed target: {:?})",
            found.target
        );
    }

    #[test]
    fn a_superproject_is_not_reported_via_its_own_submodule() {
        let (_tmp, super_repo, _sub) = real_submodule_fixture();
        assert_eq!(find_split_gitdirs(&super_repo), Vec::new());
    }

    // The crawl shape: a worktree one level under the workdir.

    /// The crawl mounts `<workspace>/tree`, whose children are worktrees of a bare mirror. Why: #3188.
    #[test]
    fn find_split_gitdirs_sees_a_worktree_one_level_under_the_workdir() {
        let (tmp, main_repo, _wt) = real_worktree_fixture();
        let tree_root = tmp.path().join("tree");
        std::fs::create_dir(&tree_root).unwrap();
        let source_tree = tree_root.join("the-source");
        run_git(
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                source_tree.to_str().unwrap(),
            ],
            &main_repo,
        );

        assert_eq!(
            worktree_gitdir_target(&tree_root),
            None,
            "the mounted root has no .git of its own — this is why the workdir-only check missed it"
        );
        assert!(worktree_gitdir_target(&source_tree).is_some());

        let found = one_split_gitdir(&tree_root).expect("the child worktree must be found");
        assert_eq!(found.checkout, source_tree);
        assert_eq!(found.kind, GitdirPointerKind::Worktree);
    }

    #[test]
    fn find_split_gitdirs_prefers_the_workdir_itself_over_any_child() {
        let (tmp, _main_repo, worktree) = real_worktree_fixture();
        // A child that is also a pointer file: the workdir's own identity must win.
        let decoy = worktree.join("decoy");
        std::fs::create_dir(&decoy).unwrap();
        std::fs::write(decoy.join(".git"), "gitdir: /nowhere/.git/worktrees/x\n").unwrap();
        let found = one_split_gitdir(&worktree).expect("must find the workdir's own pointer");
        assert_eq!(found.checkout, worktree);
        drop(tmp);
    }

    #[test]
    fn find_split_gitdirs_is_empty_for_a_plain_tree_of_plain_children() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(root.join("a")).unwrap();
        std::fs::create_dir(root.join("b")).unwrap();
        std::fs::write(root.join("b").join("f.txt"), "x").unwrap();
        assert_eq!(find_split_gitdirs(&root), Vec::new());
    }

    /// Why: #3188.
    #[test]
    fn find_split_gitdirs_returns_every_sibling_checkout_not_just_the_first() {
        let (tmp, main_repo, _wt) = real_worktree_fixture();
        let tree_root = tmp.path().join("tree");
        std::fs::create_dir(&tree_root).unwrap();
        for source in ["zeta", "alpha"] {
            run_git(
                &[
                    "worktree",
                    "add",
                    "-q",
                    "--detach",
                    tree_root.join(source).to_str().unwrap(),
                ],
                &main_repo,
            );
        }
        std::fs::create_dir(tree_root.join("notes")).unwrap();

        let found = find_split_gitdirs(&tree_root);
        let names: Vec<String> = found
            .iter()
            .map(|f| f.checkout.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["alpha".to_string(), "zeta".to_string()],
            "every sibling checkout, in sorted order"
        );
        assert!(found.iter().all(|f| f.kind == GitdirPointerKind::Worktree));
    }

    #[test]
    fn a_separate_git_dir_pointer_is_its_own_kind_not_a_worktree() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("the-repo");
        let gitdir = tmp.path().join("elsewhere").join("the-repo.git");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir_all(gitdir.parent().unwrap()).unwrap();
        run_git(
            &[
                "init",
                "-q",
                "-b",
                "main",
                "--separate-git-dir",
                gitdir.to_str().unwrap(),
                repo.to_str().unwrap(),
            ],
            tmp.path(),
        );
        let target = worktree_gitdir_target(&repo).expect("--separate-git-dir writes a pointer");
        assert!(target.is_absolute(), "{target:?}");
        assert_eq!(classify_gitdir_target(&target), GitdirPointerKind::Separate);
        let found = one_split_gitdir(&repo).expect("must be detected");
        assert_eq!(found.kind, GitdirPointerKind::Separate);
        assert_eq!(
            found.superproject, None,
            "there is no superproject and no main checkout to name"
        );
    }

    #[test]
    fn find_split_gitdirs_does_not_recurse_past_one_level() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root");
        let deep = root.join("a").join("b");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join(".git"), "gitdir: /elsewhere/.git/worktrees/x\n").unwrap();
        assert_eq!(find_split_gitdirs(&root), Vec::new());
    }

    #[test]
    fn is_macos_firmlink_allowlist_is_narrow() {
        assert!(is_macos_firmlink(Path::new("/tmp")));
        assert!(is_macos_firmlink(Path::new("/var")));
        assert!(is_macos_firmlink(Path::new("/etc")));
        assert!(!is_macos_firmlink(Path::new("/tmp/sub")));
        assert!(!is_macos_firmlink(Path::new("/")));
        assert!(!is_macos_firmlink(Path::new("/home")));
        assert!(!is_macos_firmlink(Path::new("/Users")));
    }

    // validate_workdir.

    /// Why: #2302.
    #[test]
    fn a_bad_workdir_names_the_field_not_a_cli_flag() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("nope");
        let err = format!("{:#}", validate_workdir(&missing).unwrap_err());
        assert!(err.contains("workdir path does not exist"), "{err}");
        assert!(err.contains("config.workdir"), "it names where a workdir comes from: {err}");
        assert!(!err.contains("--workdir path"), "no CLI-flag vocabulary: {err}");

        let file = tmp.path().join("a-file");
        std::fs::write(&file, "x").unwrap();
        let err = format!("{:#}", validate_workdir(&file).unwrap_err());
        assert!(err.contains("workdir path is not a directory"), "{err}");
        assert!(!err.contains("--workdir path"), "no CLI-flag vocabulary: {err}");
    }

    #[test]
    fn validate_workdir_accepts_real_directory() {
        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let resolved = validate_workdir(&real).unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.is_dir());
    }

    #[test]
    fn validate_workdir_rejects_leaf_symlink() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("target");
        std::fs::create_dir(&target).unwrap();
        let sym = tmp.path().join("evilsym");
        symlink(&target, &sym).unwrap();
        let err = validate_workdir(&sym).unwrap_err().to_string();
        assert!(
            err.contains("symlink") || err.contains("refusing"),
            "expected symlink-reject error; got: {err}"
        );
    }

    #[test]
    fn validate_workdir_rejects_missing_path() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let err = validate_workdir(&missing).unwrap_err().to_string();
        assert!(
            err.contains("does not exist") || err.contains("cannot be resolved"),
            "expected does-not-exist error; got: {err}"
        );
    }

    #[test]
    fn validate_workdir_rejects_file() {
        let tmp = TempDir::new().unwrap();
        let f = tmp.path().join("not-a-dir");
        std::fs::write(&f, b"hi").unwrap();
        let err = validate_workdir(&f).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "got: {err}");
    }

    // validate_remote_workdir_in.

    fn base_and_sub() -> (TempDir, PathBuf, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let base = tmp.path().join("worktrees_base");
        std::fs::create_dir(&base).unwrap();
        let canon_base = base.canonicalize().unwrap();
        let sub = canon_base.join("my_worktree");
        std::fs::create_dir(&sub).unwrap();
        (tmp, canon_base, sub)
    }

    /// Why: #3451.
    #[test]
    fn validate_remote_workdir_in_refuses_the_base_and_dot_entries() {
        let (_tmp, base, sub) = base_and_sub();
        let err = validate_remote_workdir_in(&base, &base)
            .unwrap_err()
            .to_string();
        assert!(err.contains("the worktrees base itself"), "{err}");
        for dot in [
            base.join(".p.git"),
            sub.join(".hidden"),
            base.join(".p.git").join("objects"),
        ] {
            std::fs::create_dir_all(&dot).unwrap();
            let err = validate_remote_workdir_in(&dot, &base)
                .unwrap_err()
                .to_string();
            assert!(err.contains("darkmux's own"), "{}: {err}", dot.display());
        }
        let nested = base.join("repo").join("phase-1");
        std::fs::create_dir_all(&nested).unwrap();
        assert!(
            validate_remote_workdir_in(&nested, &base).is_ok(),
            "a coder-phase worktree"
        );
    }

    #[test]
    fn validate_remote_workdir_in_accepts_path_under_base() {
        let (_tmp, base, sub) = base_and_sub();
        let resolved = validate_remote_workdir_in(&sub, &base).unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.is_dir());
        assert!(resolved.starts_with(&base));
    }

    #[test]
    fn validate_remote_workdir_in_rejects_path_outside_base() {
        let (_tmp, base, _sub) = base_and_sub();
        let outside_tmp = TempDir::new().unwrap();
        let outside = outside_tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        let err = validate_remote_workdir_in(&outside, &base)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the allowed worktrees base"),
            "expected outside-base rejection; got: {err}"
        );
    }

    #[test]
    fn validate_remote_workdir_in_rejects_prefix_sibling() {
        // `Path::starts_with` is component-wise: a sibling sharing a string prefix is refused. Why: #840.
        let (tmp, base, _sub) = base_and_sub();
        let evil = tmp
            .path()
            .join(format!("{}-evil", base.file_name().unwrap().to_str().unwrap()));
        std::fs::create_dir(&evil).unwrap();
        let err = validate_remote_workdir_in(&evil, &base)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the allowed worktrees base"),
            "prefix-sibling must be rejected (component-wise starts_with); got: {err}"
        );
    }

    #[test]
    fn validate_remote_workdir_in_rejects_dotdot_escape() {
        let (tmp, base, _sub) = base_and_sub();
        let sibling = tmp.path().join("sibling_outside");
        std::fs::create_dir(&sibling).unwrap();
        let escape = base.join("..").join("sibling_outside");
        let err = validate_remote_workdir_in(&escape, &base)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("outside the allowed worktrees base"),
            "expected `..`-escape rejection; got: {err}"
        );
    }

    #[test]
    fn validate_remote_workdir_in_rejects_missing_path() {
        let (_tmp, base, _sub) = base_and_sub();
        let missing = base.join("does-not-exist");
        let err = validate_remote_workdir_in(&missing, &base)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("does not exist") || err.contains("cannot be resolved"),
            "expected does-not-exist error; got: {err}"
        );
    }

    #[test]
    fn validate_remote_workdir_in_rejects_symlink() {
        let (_tmp, base, sub) = base_and_sub();
        let target = sub.join("real_target");
        std::fs::create_dir(&target).unwrap();
        let sym = sub.join("evil_sym");
        symlink(&target, &sym).unwrap();
        let err = validate_remote_workdir_in(&sym, &base)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("symlink") || err.contains("refusing"),
            "expected symlink rejection; got: {err}"
        );
    }

    #[test]
    fn validate_remote_workdir_in_rejects_non_directory() {
        let (_tmp, base, sub) = base_and_sub();
        let f = sub.join("not_a_dir");
        std::fs::write(&f, b"hi").unwrap();
        let err = validate_remote_workdir_in(&f, &base)
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a directory"), "got: {err}");
    }

    /// Why: #2450.
    #[test]
    #[serial_test::serial]
    fn worktrees_base_dir_honors_darkmux_home() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        unsafe {
            std::env::set_var("DARKMUX_HOME", tmp.path());
        }
        let base = worktrees_base_dir();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
        assert_eq!(
            base,
            tmp.path().join("worktrees"),
            "must scope under DARKMUX_HOME, not the real user home"
        );
    }

    #[test]
    #[serial_test::serial]
    fn validate_remote_workdir_wrapper_resolves_base_from_home() {
        let tmp = TempDir::new().unwrap();
        let prev = std::env::var("HOME").ok();
        std::env::set_var("HOME", tmp.path().to_str().unwrap());
        let base = worktrees_base_dir();
        let workdir = base.join("my_worktree");
        std::fs::create_dir_all(&workdir).unwrap();
        let result = validate_remote_workdir(&workdir);
        match prev {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        let resolved = result.expect("valid workdir under freshly-created base must pass");
        assert!(resolved.is_dir());
    }
}
