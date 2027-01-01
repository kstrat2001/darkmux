//! (#1959) Bare mirror per source, detached worktree per snapshot of `(id, sha)` (#3188). A mirror is verified
//! before it is trusted, and one `flock` per workspace root, held by [`Materialized::lock`], serializes it (#2399).

use super::{origin_is_relative_local, SourceSpec, WorkspaceSpec};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};

/// Only `flock`ed, never read or written. Why: #2399.
const LOCK_FILE_NAME: &str = ".materialize.lock";

#[derive(Debug, Clone, Copy)]
pub struct MaterializeOptions {
    /// When false, fully offline against what a mirror already has; a `path` origin's first clone is local either way.
    pub fetch: bool,
    /// `chmod -R a-w` the checked-out tree, its own top level included, when true.
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MaterializedSource {
    pub id: String,
    pub sha: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub tree: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkippedFile {
    pub source_id: String,
    pub relative_path: String,
    pub reason: String,
}

/// Not `Clone`: it owns the workspace lock, and a lock guard that can be duplicated is not a lock.
#[derive(Debug)]
pub struct Materialized {
    /// (#1959) Carried so a consumer needs no `&WorkspaceSpec` beside this value.
    pub name: String,
    pub root: PathBuf,
    pub sources: Vec<MaterializedSource>,
    pub edges: Vec<super::EdgeSpec>,
    pub files: std::collections::BTreeMap<String, Vec<String>>,
    pub skipped: Vec<SkippedFile>,
    /// Per source: files the spec's include/exclude left out, counted, never listed (#1959).
    pub out_of_scope: std::collections::BTreeMap<String, usize>,
    /// (#2399) Dropping this value releases the workspace while its trees may still be read: drop the whole value,
    /// never `take()` the lock. `None` only in tests that build the struct directly.
    pub lock: Option<WorkspaceLock>,
}

/// (#3074) A link here would send the deletes and checkouts below into its target.
fn refuse_symlinked_dir(dir: &Path) -> Result<()> {
    let is_link = fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink());
    if is_link {
        bail!(
            "workspace dir {} is a symlink; darkmux deletes and checks out under it, so it must be \
             a real directory — remove the link, or point the workspace `root:` at the volume instead",
            dir.display()
        );
    }
    Ok(())
}

pub fn materialize(spec: &WorkspaceSpec, opts: MaterializeOptions) -> Result<Materialized> {
    // (#2455) Fallible because the name is contained at this join: a literal spec that skipped `load()` is refused here.
    let root = spec.resolved_root()?;
    let mirror_root = root.join("mirror");
    let tree_root = root.join("tree");
    refuse_symlinked_dir(&mirror_root)?;
    refuse_symlinked_dir(&tree_root)?;
    fs::create_dir_all(&mirror_root)
        .with_context(|| format!("creating mirror dir {}", mirror_root.display()))?;
    fs::create_dir_all(&tree_root)
        .with_context(|| format!("creating tree dir {}", tree_root.display()))?;

    // (#2399) Read before blocking on the lock: if it advanced, a peer already fetched. Keyed off the canonical
    // mirror root to match `resolve_one`'s keys; a diverged key would skip a fetch spuriously.
    let canon_mirror_root = mirror_root
        .canonicalize()
        .with_context(|| format!("canonicalizing mirror dir {}", mirror_root.display()))?;
    let gens_before: Vec<u64> = spec
        .sources
        .iter()
        .map(|s| {
            fetch_generation(&fetch_key(
                &canon_mirror_root.join(format!("{}.git", s.id)),
                s.resolved_ref(),
            ))
        })
        .collect();

    // Held through the walk and handed to the caller, which keeps it held while the trees are read (#2399).
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("canonicalizing workspace root {}", root.display()))?;
    let lock = WorkspaceLock::acquire(&canon_root)?;

    // (#3188) Every sha is resolved before any tree is touched: the shas name the snapshot.
    let resolved: Vec<ResolvedSource> = spec
        .sources
        .iter()
        .zip(gens_before)
        .map(|(s, gen_before)| resolve_one(s, &mirror_root, opts, gen_before))
        .collect::<Result<_>>()?;

    let sources = checkout_snapshot(spec, &tree_root, &mirror_root, resolved, opts)?;

    let Walked { files, skipped, out_of_scope } = walk_sources(spec, &sources)?;

    Ok(Materialized {
        name: spec.effective_name().to_string(),
        root,
        sources,
        edges: spec.edges.clone(),
        files,
        skipped,
        out_of_scope,
        lock: Some(lock),
    })
}

struct Walked {
    files: std::collections::BTreeMap<String, Vec<String>>,
    skipped: Vec<SkippedFile>,
    out_of_scope: std::collections::BTreeMap<String, usize>,
}

fn walk_sources(spec: &WorkspaceSpec, sources: &[MaterializedSource]) -> Result<Walked> {
    let include = spec.effective_include();
    let exclude = spec.effective_exclude();
    let mut w = Walked { files: Default::default(), skipped: Vec::new(), out_of_scope: Default::default() };
    for s in sources {
        let (kept, mut skip, oos) = walk_and_filter(&s.tree, &include, &exclude, &s.id)?;
        w.files.insert(s.id.clone(), kept);
        w.skipped.append(&mut skip);
        w.out_of_scope.insert(s.id.clone(), oos);
    }
    Ok(w)
}

/// (#3188) `<root>/tree/<key>/<source id>`, one per set of shas. The lease is taken before the checkout and the
/// prune, under the workspace lock, so no peer's prune sees this snapshot unleased.
fn checkout_snapshot(
    spec: &WorkspaceSpec,
    tree_root: &Path,
    mirror_root: &Path,
    resolved: Vec<ResolvedSource>,
    opts: MaterializeOptions,
) -> Result<Vec<MaterializedSource>> {
    let key = snapshot_key(&resolved);
    let snapshot = contained_child(tree_root, &key).context("resolving the snapshot dir")?;
    refuse_symlinked_dir(&snapshot)?;
    fs::create_dir_all(&snapshot).with_context(|| format!("creating snapshot dir {}", snapshot.display()))?;
    // (#3189) Asked before this process takes its own lease: a snapshot another process holds is never cleaned here.
    let held_elsewhere = snapshot_held_elsewhere(tree_root, &key);
    take_snapshot_lease(tree_root, &key)?;
    let sources = spec
        .sources
        .iter()
        .zip(resolved)
        .map(|(s, r)| checkout_one(s, mirror_root, &snapshot, r, opts, held_elsewhere.as_ref()))
        .collect::<Result<_>>()?;
    prune_unleased_snapshots(tree_root, mirror_root);
    Ok(sources)
}

/// Not in [`ensure_fetch_refspecs`]'s standing set: see [`fetch_pull_heads_once`].
const PULL_HEADS_REFSPEC: &str = "+refs/pull/*/head:refs/pull/*/head";

/// Force-updated `+refs/heads/*` and `+refs/tags/*` (a bare clone sets neither), added idempotently. The pull-heads
/// namespace is a one-shot recovery fetch instead. Why: #2404.
fn ensure_fetch_refspecs(mirror_path: &Path, source_id: &str) -> Result<()> {
    add_fetch_refspecs(mirror_path, source_id, &["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"])
}

/// Never used for the pull-heads namespace, which must not persist in `remote.origin.fetch` (#2404).
fn add_fetch_refspecs(mirror_path: &Path, source_id: &str, specs: &[&str]) -> Result<()> {
    let existing = git(Some(mirror_path))
        .args(["config", "--get-all", "remote.origin.fetch"])
        .output()
        .with_context(|| format!("reading fetch refspecs for source '{source_id}'"))?;
    // A mirror with no refspec configured yet exits non-zero here: an empty set, not an error.
    let have: Vec<String> = if existing.status.success() {
        String::from_utf8_lossy(&existing.stdout).lines().map(|l| l.trim().to_string()).collect()
    } else {
        Vec::new()
    };
    for spec in specs {
        if have.iter().any(|h| h == spec) {
            continue;
        }
        run_git(
            Some(mirror_path),
            &["config", "--add", "remote.origin.fetch", spec],
            &format!("configuring fetch refspec {spec} for source '{source_id}'"),
        )?;
    }
    Ok(())
}

/// (#2404) Miss-recovery only: the pull namespace grew a mirror from 39MB to 778MB, so it is fetched as a one-shot
/// argument that persists no refspec. A PR head fetched here stays as a live ref until the next wildcard `--prune`.
fn fetch_pull_heads_once(mirror_path: &Path, source_id: &str, git_ref: &str) -> Result<()> {
    let refspec =
        if git_ref.starts_with("refs/") { format!("+{git_ref}:{git_ref}") } else { PULL_HEADS_REFSPEC.to_string() };
    run_git(
        Some(mirror_path),
        &["fetch", "--prune", "origin", &refspec],
        &format!("fetching ref '{git_ref}' for source '{source_id}' (not found in heads/tags)"),
    )?;
    Ok(())
}

/// `--no-hardlinks` only for a remote origin: for a local `path` it duplicates the whole repository. Why: #2404.
fn no_hardlinks_flag(source: &SourceSpec) -> &'static [&'static str] {
    if source.path.is_some() { &[] } else { &["--no-hardlinks"] }
}

/// (#3188) Mirror work only: the checkout needs every source's sha first to name the snapshot.
struct ResolvedSource {
    mirror_path: PathBuf,
    sha: String,
}

fn resolve_one(
    source: &SourceSpec,
    mirror_root: &Path,
    opts: MaterializeOptions,
    // Read before this call blocked on the workspace lock (#2399).
    gen_before: u64,
) -> Result<ResolvedSource> {
    let origin = checked_origin(source)?;
    // Contained once, up front, so the clone can never run against an escaping path (#1959).
    let mirror_path = contained_child(mirror_root, &format!("{}.git", source.id))
        .with_context(|| format!("resolving mirror path for source '{}'", source.id))?;
    quarantine_defective_mirror(source, &mirror_path, origin, opts.fetch)?;
    clone_or_fetch_mirror(source, &mirror_path, origin, opts.fetch, gen_before)?;
    let sha = resolve_ref_sha(source, &mirror_path, opts.fetch)?;
    Ok(ResolvedSource { mirror_path, sha })
}

fn checked_origin(source: &SourceSpec) -> Result<&str> {
    let origin = source
        .origin()
        .ok_or_else(|| anyhow::anyhow!("source '{}' names neither `git` nor `path`", source.id))?;
    // Why: #2577, #2612. A relative local origin (in `git` or `path`) would resolve against the ambient cwd here;
    // refused unconditionally because a literal spec skips `load()`'s absolutizing.
    if origin_is_relative_local(origin) {
        bail!(
            "source '{}': origin '{origin}' is a relative local filesystem path — it is not \
             absolute, and it resolves against darkmux's own process working directory, which \
             is neither fixed nor safe to depend on (see `step_kinds::types::CwdPolicy`'s own \
             doc). Use an absolute path, a real git URL, or an scp-like remote \
             (`user@host:path`) — or load this spec through `WorkspaceSpec::load`, which \
             resolves a relative local `git:`/`path:` origin against the spec file's own \
             directory.",
            source.id
        );
    }
    Ok(origin)
}

/// --no-fetch is offline: a `git` origin needs the network; a `path` clone never does.
fn offline_git_origin(fetch: bool, source: &SourceSpec) -> bool {
    !fetch && source.git.is_some()
}

/// (#2399) An existing mirror must be bare and point at this spec's origin, or it is quarantined and re-cloned.
fn quarantine_defective_mirror(source: &SourceSpec, mirror_path: &Path, origin: &str, fetch: bool) -> Result<()> {
    if !mirror_path.exists() {
        return Ok(());
    }
    let Some(defect) = mirror_defect(mirror_path, origin) else {
        return Ok(());
    };
    // (#2399) Quarantine only when a re-clone can follow: a `git` origin under --no-fetch cannot be rebuilt offline.
    if offline_git_origin(fetch, source) {
        bail!(
            "mirror for source '{}' at {} failed its self-check ({defect}); it was left in place \
             because re-cloning it needs the network — run without --no-fetch once to quarantine \
             and rebuild it",
            source.id,
            mirror_path.display()
        );
    }
    quarantine_mirror(mirror_path, &source.id, &defect)
}

fn clone_or_fetch_mirror(
    source: &SourceSpec,
    mirror_path: &Path,
    origin: &str,
    fetch: bool,
    gen_before: u64,
) -> Result<()> {
    let generation_key = fetch_key(mirror_path, source.resolved_ref());
    if !mirror_path.exists() {
        if offline_git_origin(fetch, source) {
            bail!(
                "mirror for source '{}' does not exist; run without --no-fetch once",
                source.id
            );
        }
        clone_mirror(source, mirror_path, origin)?;
        bump_fetch_generation(&generation_key);
    } else if fetch && !fetch_is_redundant(gen_before, fetch_generation(&generation_key)) {
        fetch_mirror(source, mirror_path)?;
        bump_fetch_generation(&generation_key);
    }
    Ok(())
}

fn clone_mirror(source: &SourceSpec, mirror_path: &Path, origin: &str) -> Result<()> {
    let mirror_path_str = mirror_path.to_string_lossy();
    let mut clone_args: Vec<&str> = vec!["clone", "--bare"];
    clone_args.extend_from_slice(no_hardlinks_flag(source));
    clone_args.extend_from_slice(&["--", origin, &mirror_path_str]);
    run_git(
        None,
        &clone_args,
        &format!("cloning source '{}' ({origin})", source.id),
    )?;
    ensure_fetch_refspecs(mirror_path, &source.id)
}

fn fetch_mirror(source: &SourceSpec, mirror_path: &Path) -> Result<()> {
    // (#2310) An existing mirror learns the current refspec set too, or a ref it cannot see fails as "not found".
    ensure_fetch_refspecs(mirror_path, &source.id)?;
    run_git(
        Some(mirror_path),
        &["fetch", "--prune", "--prune-tags", "origin"],
        &format!("fetching source '{}'", source.id),
    )?;
    Ok(())
}

fn resolve_ref_sha(source: &SourceSpec, mirror_path: &Path, fetch: bool) -> Result<String> {
    let git_ref = source.resolved_ref();
    let rev_parse_ref = || -> Result<std::process::Output> {
        git(Some(mirror_path))
            // `--end-of-options`, not `--`: after `--` rev-parse reads a path and breaks every valid ref.
            .args(["rev-parse", "--verify", "--end-of-options", &format!("{git_ref}^{{commit}}")])
            .output()
            .with_context(|| format!("running git rev-parse for source '{}'", source.id))
    };
    let mut rev_out = rev_parse_ref()?;
    // (#2404) A miss is retried once against the pull-heads namespace, only when `fetch` (offline stays offline).
    if !rev_out.status.success() && fetch {
        fetch_pull_heads_once(mirror_path, &source.id, git_ref)?;
        rev_out = rev_parse_ref()?;
    }
    if !rev_out.status.success() {
        bail!(
            "ref '{git_ref}' not found for source '{}' (git rev-parse failed): {}",
            source.id,
            stderr_of(&rev_out)
        );
    }
    Ok(String::from_utf8_lossy(&rev_out.stdout).trim().to_string())
}

/// (#3188) Reuses a pristine checkout already there; rebuilds anything else.
fn checkout_one(
    source: &SourceSpec,
    mirror_root: &Path,
    snapshot: &Path,
    resolved: ResolvedSource,
    opts: MaterializeOptions,
    held_elsewhere: Option<&String>,
) -> Result<MaterializedSource> {
    let ResolvedSource { mirror_path, sha } = resolved;
    let tree_path = contained_child(snapshot, &source.id)
        .with_context(|| format!("resolving tree path for source '{}'", source.id))?;
    let checkout = Checkout { source, mirror_root, snapshot, mirror_path: &mirror_path, tree_path: &tree_path, sha: &sha };
    let reused = tree_path.exists() && checkout.reuse_or_clear(opts, held_elsewhere)?;
    if !reused {
        checkout.add_worktree()?;
        if opts.read_only {
            make_tree_read_only(&tree_path)?;
        }
    }
    Ok(MaterializedSource { id: source.id.clone(), sha, git_ref: source.resolved_ref().to_string(), tree: tree_path })
}

struct Checkout<'a> {
    source: &'a SourceSpec,
    mirror_root: &'a Path,
    snapshot: &'a Path,
    mirror_path: &'a Path,
    tree_path: &'a Path,
    sha: &'a str,
}

impl Checkout<'_> {
    /// Reuse when pristine (`Ok(true)`), else clear for a fresh `worktree add` (`Ok(false)`); refuses when another live
    /// process holds the snapshot.
    fn reuse_or_clear(&self, opts: MaterializeOptions, held_elsewhere: Option<&String>) -> Result<bool> {
        let id = &self.source.id;
        // Backstop right before the destructive ops, independent of the id check and `contained_child` above.
        assert_direct_child(self.snapshot, self.tree_path, &format!("tree path for source '{id}'"))?;
        assert_direct_child(self.mirror_root, self.mirror_path, &format!("mirror path for source '{id}'"))?;
        // (#2399) A pristine tree at this sha is identical to a rebuild, so a peer's re-entry is cheap.
        if tree_is_reusable(self.tree_path, self.mirror_path, self.sha) {
            set_tree_mode(self.tree_path, opts.read_only)?;
            return Ok(true);
        }
        // (#3189) A held snapshot is never torn down: its units may be reading it (a probe saw ENOENT on most reads).
        if let Some(holders) = held_elsewhere {
            bail!(
                "snapshot {} for source '{id}' at {} is not pristine and is held by another live darkmux \
                 process ({holders}); darkmux never rebuilds a tree another mission may be reading. \
                 Let that mission finish, or stop it, and materialize again",
                self.snapshot.display(),
                self.sha
            );
        }
        // A prior checkout may be read-only: restore write access before the removal needs it.
        make_tree_writable(self.tree_path)?;
        let _ = git(Some(self.mirror_path))
            .args(["worktree", "remove", "--force", "--", &self.tree_path.to_string_lossy()])
            .output();
        if self.tree_path.exists() {
            fs::remove_dir_all(self.tree_path)
                .with_context(|| format!("removing stale worktree {}", self.tree_path.display()))?;
        }
        Ok(false)
    }

    fn add_worktree(&self) -> Result<()> {
        run_git(
            Some(self.mirror_path),
            &["worktree", "add", "--detach", "--force", "--", &self.tree_path.to_string_lossy(), self.sha],
            &format!("checking out source '{}' at {}", self.source.id, self.sha),
        )?;
        Ok(())
    }
}

fn set_tree_mode(tree: &Path, read_only: bool) -> Result<()> {
    if read_only {
        make_tree_read_only(tree)
    } else {
        make_tree_writable(tree)
    }
}

/// (#2399) Exclusive `flock` per workspace root, re-entrant on the owning thread and `!Send` (a moved guard let its
/// birth thread re-enter). Exclusive for the life of `Materialized`, so steps on one workspace run in turn.
#[cfg(unix)]
#[derive(Debug)]
pub struct WorkspaceLock {
    key: PathBuf,
    /// `!Send` marker: the re-entrancy registry keys on the acquiring thread. Nothing is read through it.
    not_send: PhantomData<*const ()>,
}

#[cfg(unix)]
struct HeldWorkspace {
    owner: std::thread::ThreadId,
    depth: usize,
    file: fs::File,
}

#[cfg(unix)]
fn held_workspaces() -> &'static Mutex<HashMap<PathBuf, HeldWorkspace>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, HeldWorkspace>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(unix)]
impl WorkspaceLock {
    /// `root` must be canonical: two spellings of one directory must not look like two workspaces.
    fn acquire(root: &Path) -> Result<Self> {
        use std::os::unix::io::AsRawFd;
        let key = root.to_path_buf();

        {
            let mut held = held_workspaces().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = held.get_mut(&key) {
                if entry.owner == std::thread::current().id() {
                    entry.depth += 1;
                    return Ok(Self { key, not_send: PhantomData });
                }
            }
        }

        // The registry mutex is not held across the blocking flock, which would stall every other workspace.
        let path = root.join(LOCK_FILE_NAME);
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening workspace lock {}", path.display()))?;
        loop {
            // SAFETY: `file` owns the fd for the whole call.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            // A signal can interrupt a blocking flock: ask again.
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(anyhow::Error::new(err)
                .context(format!("locking workspace lock {}", path.display())));
        }

        let mut held = held_workspaces().lock().unwrap_or_else(|e| e.into_inner());
        held.insert(key.clone(), HeldWorkspace { owner: std::thread::current().id(), depth: 1, file });
        Ok(Self { key, not_send: PhantomData })
    }
}

#[cfg(unix)]
impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        let mut held = held_workspaces().lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = held.get_mut(&self.key) else { return };
        entry.depth -= 1;
        if entry.depth > 0 {
            return;
        }
        unsafe {
            libc::flock(entry.file.as_raw_fd(), libc::LOCK_UN);
        }
        held.remove(&self.key);
    }
}

/// Non-Unix: no lock (`flock(2)` is POSIX), so concurrent materialization of one workspace is unsupported there.
#[cfg(not(unix))]
#[derive(Debug)]
pub struct WorkspaceLock {
    /// Same `!Send` contract as the Unix guard.
    not_send: PhantomData<*const ()>,
}

#[cfg(not(unix))]
impl WorkspaceLock {
    fn acquire(_root: &Path) -> Result<Self> {
        Ok(Self { not_send: PhantomData })
    }
}

/// (#3188) 16 hex digits of a blake3 over each `(id, sha)` in spec order: the same shas reuse one snapshot.
fn snapshot_key(resolved: &[ResolvedSource]) -> String {
    let mut h = blake3::Hasher::new();
    for r in resolved {
        // The id is part of the key, so two sources swapping shas never collide.
        h.update(r.mirror_path.file_name().map(|n| n.as_encoded_bytes()).unwrap_or_default());
        h.update(b"\0");
        h.update(r.sha.as_bytes());
        h.update(b"\n");
    }
    h.finalize().to_hex()[..16].to_string()
}

/// Beside the snapshot, never inside it, because the snapshot directory is what a unit mounts.
fn lease_path(tree_root: &Path, key: &str) -> PathBuf {
    tree_root.join(format!("{key}.lease"))
}

/// (#3188) A shared `flock` per leased snapshot; the kernel drops it when the process exits, crash included.
#[cfg(unix)]
fn held_leases() -> &'static Mutex<HashMap<PathBuf, darkmux_types::flock::FlockGuard>> {
    static HELD: OnceLock<Mutex<HashMap<PathBuf, darkmux_types::flock::FlockGuard>>> = OnceLock::new();
    HELD.get_or_init(|| Mutex::new(HashMap::new()))
}

/// (#3188) Leased for the life of the `mission launch` process. Taken only under the workspace lock, which every
/// pruner holds, so it never races a prune.
#[cfg(unix)]
fn take_snapshot_lease(tree_root: &Path, key: &str) -> Result<()> {
    let path = lease_path(tree_root, key);
    let mut held = held_leases().lock().unwrap_or_else(|e| e.into_inner());
    if held.contains_key(&path) {
        return Ok(());
    }
    // One `pid` line per leasing process, so a refusal can name its holder; removed with the snapshot.
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("opening snapshot lease {}", path.display()))?;
        let _ = writeln!(f, "pid {}", std::process::id());
    }
    let guard = darkmux_types::flock::lock_shared_existing(&path)
        .with_context(|| format!("leasing snapshot {}", path.display()))?
        .ok_or_else(|| anyhow::anyhow!("snapshot lease {} vanished before it was locked", path.display()))?;
    held.insert(path, guard);
    Ok(())
}

/// (#3189) Drops this process's own lease, then probes with an exclusive non-blocking claim. Safe because it runs
/// under the workspace lock, which every pruner holds.
#[cfg(unix)]
fn snapshot_held_elsewhere(tree_root: &Path, key: &str) -> Option<String> {
    let path = lease_path(tree_root, key);
    if !path.exists() {
        return None;
    }
    held_leases().lock().unwrap_or_else(|e| e.into_inner()).remove(&path);
    if try_claim_unleased(&path).is_some() {
        return None;
    }
    let me = format!("pid {}", std::process::id());
    let pids: Vec<String> = fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("pid ") && *l != me)
        .map(str::to_string)
        .collect();
    Some(if pids.is_empty() {
        format!("lease {}", path.display())
    } else {
        format!("lease {}, leased by {}", path.display(), pids.join(", "))
    })
}

#[cfg(not(unix))]
fn snapshot_held_elsewhere(_tree_root: &Path, _key: &str) -> Option<String> {
    None
}

#[cfg(not(unix))]
fn take_snapshot_lease(_tree_root: &Path, _key: &str) -> Result<()> {
    Ok(())
}

/// The returned guard keeps the exclusive lock, so the caller deletes the snapshot while still holding it.
#[cfg(unix)]
fn try_claim_unleased(lease: &Path) -> Option<darkmux_types::flock::FlockGuard> {
    // An I/O error proves nothing about the holders, so it answers "held": keep the snapshot.
    darkmux_types::flock::try_lock_exclusive(lease).ok().flatten()
}

#[cfg(not(unix))]
fn try_claim_unleased(_lease: &Path) -> Option<()> {
    None
}

/// (#3188) Removes every other `tree/` snapshot no live process leases; a pre-#3188 tree (no lease file) is left.
/// Best effort under the workspace lock: a failure is named on stderr, never followed through a symlink.
fn prune_unleased_snapshots(tree_root: &Path, mirror_root: &Path) {
    let Ok(entries) = fs::read_dir(tree_root) else { return };
    let mut removed_any = false;
    for entry in entries.flatten() {
        removed_any |= prune_if_unleased(tree_root, &entry);
    }
    if removed_any {
        prune_mirror_worktree_lists(mirror_root);
    }
}

fn prune_if_unleased(tree_root: &Path, entry: &fs::DirEntry) -> bool {
    // `file_type` does not follow symlinks: only real directories are candidates.
    if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
        return false;
    }
    let dir = entry.path();
    let lease = lease_path(tree_root, &entry.file_name().to_string_lossy());
    // (#3189) A pre-#3188 tree has no lease and an older binary may still read it: left for the operator.
    if !lease.exists() {
        return false;
    }
    // This call's own snapshot is leased by this process, so the claim fails on it too.
    let Some(_claim) = try_claim_unleased(&lease) else { return false };
    let _ = make_tree_writable(&dir);
    if let Err(e) = fs::remove_dir_all(&dir) {
        eprintln!(
            "darkmux: could not prune unused workspace snapshot {}: {e} — it is left for the next materialize",
            dir.display()
        );
        return false;
    }
    let _ = fs::remove_file(&lease);
    true
}

fn prune_mirror_worktree_lists(mirror_root: &Path) {
    let Ok(mirrors) = fs::read_dir(mirror_root) else { return };
    for m in mirrors.flatten() {
        let path = m.path();
        if path.extension().is_some_and(|e| e == "git") && path.is_dir() {
            let _ = git(Some(&path)).args(["worktree", "prune"]).output();
        }
    }
}

/// (#3188) A consumer checks this before reading a tree a plan recorded. `GIT_CEILING_DIRECTORIES` keeps a plain
/// directory from reporting the HEAD of a repository above it.
pub fn tree_head(tree: &Path) -> Option<String> {
    let ceiling = tree.parent().unwrap_or(tree);
    let out = git(Some(tree))
        .env("GIT_CEILING_DIRECTORIES", ceiling)
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!sha.is_empty()).then_some(sha)
}

/// (#2399) Only a pristine worktree of this mirror at `sha` makes skipping the rebuild byte-identical; anything
/// unproven answers `false`.
fn tree_is_reusable(tree_path: &Path, mirror_path: &Path, sha: &str) -> bool {
    let git = |args: &[&str]| -> Option<String> {
        let out = git(Some(tree_path)).args(args).output().ok()?;
        if !out.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    if git(&["rev-parse", "HEAD"]).as_deref() != Some(sha) {
        return false;
    }
    // A worktree of this mirror, not another repository's directory at the same sha.
    let (Some(git_dir), Ok(canon_mirror)) = (git(&["rev-parse", "--absolute-git-dir"]), mirror_path.canonicalize())
    else {
        return false;
    };
    match Path::new(&git_dir).canonicalize() {
        Ok(canon_git_dir) if canon_git_dir.starts_with(&canon_mirror) => {}
        _ => return false,
    }
    // `--untracked-files=all` makes an added file count.
    matches!(git(&["status", "--porcelain", "--untracked-files=all"]).as_deref(), Some(""))
}

fn mirror_defect(mirror_path: &Path, origin: &str) -> Option<String> {
    let ask = |args: &[&str]| git(Some(mirror_path)).args(args).output();
    not_a_bare_repository(ask(&["rev-parse", "--is-bare-repository"]))
        .or_else(|| wrong_origin(&configured_origin(ask(&["config", "--get", "remote.origin.url"])), origin))
}

fn not_a_bare_repository(asked: std::io::Result<Output>) -> Option<String> {
    match asked {
        Ok(out) if out.status.success() => {
            let answer = String::from_utf8_lossy(&out.stdout).trim().to_string();
            (answer != "true").then(|| {
                format!("it is not a bare repository (git rev-parse --is-bare-repository said '{answer}')")
            })
        }
        Ok(out) => Some(format!("git cannot read it as a repository ({})", stderr_of(&out).replace('\n', " "))),
        Err(e) => Some(format!("git rev-parse could not run against it ({e})")),
    }
}

/// Empty when none is set.
fn configured_origin(asked: std::io::Result<Output>) -> String {
    match asked {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    }
}

fn wrong_origin(configured: &str, origin: &str) -> Option<String> {
    if same_origin(configured, origin) {
        return None;
    }
    let shown = if configured.is_empty() { "<unset>" } else { configured };
    Some(format!("its remote.origin.url is '{shown}', not this spec's origin '{origin}'"))
}

/// Exact string first, then canonical paths when both are local (decisive: `/a/repo` is not `/a/repo.git`), then
/// [`normalize_remote_url`].
fn same_origin(configured: &str, origin: &str) -> bool {
    if configured == origin {
        return true;
    }
    if configured.is_empty() {
        return false;
    }
    if let (Ok(a), Ok(b)) = (Path::new(configured).canonicalize(), Path::new(origin).canonicalize()) {
        return a == b;
    }
    normalize_remote_url(configured) == normalize_remote_url(origin)
}

/// Trims a trailing `/` and `.git` only; transport is never normalized, since ssh and https use different
/// credentials (#2399).
fn normalize_remote_url(url: &str) -> &str {
    let trimmed = url.trim_end_matches('/');
    match trimmed.strip_suffix(".git") {
        Some(base) => base.trim_end_matches('/'),
        None => trimmed,
    }
}

/// (#2399) Moved aside, never deleted: it is the evidence. stderr because `materialize` has no flow sink.
fn quarantine_mirror(mirror_path: &Path, source_id: &str, defect: &str) -> Result<()> {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut aside = PathBuf::from({
        let mut s = mirror_path.as_os_str().to_os_string();
        s.push(format!(".corrupt-{ts}"));
        s
    });
    let mut n = 1u32;
    while aside.exists() {
        aside = PathBuf::from({
            let mut s = mirror_path.as_os_str().to_os_string();
            s.push(format!(".corrupt-{ts}-{n}"));
            s
        });
        n += 1;
    }
    fs::rename(mirror_path, &aside).with_context(|| {
        format!("moving corrupt mirror {} aside to {}", mirror_path.display(), aside.display())
    })?;
    eprintln!(
        "[darkmux] WARNING: the mirror for source '{source_id}' at {} failed its self-check — {defect}. Moved aside to {} and re-cloning from the spec's origin. (#2399)",
        mirror_path.display(),
        aside.display()
    );
    Ok(())
}

/// In-process by design: #2397's concurrency is threads, and a cross-process peer costs one redundant fetch.
fn fetch_generations() -> &'static Mutex<HashMap<String, u64>> {
    static GENERATIONS: OnceLock<Mutex<HashMap<String, u64>>> = OnceLock::new();
    GENERATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn fetch_key(mirror_path: &Path, git_ref: &str) -> String {
    format!("{}\u{0}{git_ref}", mirror_path.display())
}

fn fetch_generation(key: &str) -> u64 {
    fetch_generations().lock().map(|m| m.get(key).copied().unwrap_or(0)).unwrap_or(0)
}

fn bump_fetch_generation(key: &str) {
    if let Ok(mut m) = fetch_generations().lock() {
        *m.entry(key.to_string()).or_insert(0) += 1;
    }
}

/// Only when a peer's fetch landed while this call waited on the lock; a sequential second call still fetches.
fn fetch_is_redundant(gen_before: u64, gen_now: u64) -> bool {
    gen_now > gen_before
}

fn contained_child(root: &Path, name: &str) -> Result<PathBuf> {
    let canon_root = root
        .canonicalize()
        .with_context(|| format!("canonicalizing root {}", root.display()))?;
    let mut components = Path::new(name).components();
    let single_normal_component =
        matches!(components.next(), Some(std::path::Component::Normal(_))) && components.next().is_none();
    if !single_normal_component {
        bail!(
            "refusing to resolve '{name}' under {} — not a single non-escaping path component (possible path traversal via source id)",
            canon_root.display()
        );
    }
    Ok(canon_root.join(name))
}

fn assert_direct_child(parent: &Path, child: &Path, what: &str) -> Result<()> {
    let canon_parent = parent
        .canonicalize()
        .with_context(|| format!("canonicalizing {what} root {}", parent.display()))?;
    let canon_child = child
        .canonicalize()
        .with_context(|| format!("canonicalizing {what} {}", child.display()))?;
    if canon_child.parent() != Some(canon_parent.as_path()) {
        bail!(
            "refusing to touch {what} {} — it resolves outside {} (possible path traversal via source id)",
            canon_child.display(),
            canon_parent.display()
        );
    }
    Ok(())
}

/// Every git call here: the operator's own credential helper and ssh command, never their repository. Why: #3457.
fn git(cwd: Option<&Path>) -> Command {
    let mut cmd = darkmux_types::host_git::operator_git();
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd
}

fn run_git(cwd: Option<&Path>, args: &[&str], context: &str) -> Result<Output> {
    let out = git(cwd)
        .args(args)
        .output()
        .with_context(|| format!("running `git {}` ({context})", args.join(" ")))?;
    if !out.status.success() {
        bail!("{context} failed: {}", stderr_of(&out));
    }
    Ok(out)
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_dir() {
            walk_files(&path, out)?;
        } else if ft.is_file() {
            out.push(path);
        }
        // Symlinks: `walk_and_filter` records them in `skipped` instead.
    }
    Ok(())
}

fn walk_relative(dir: &Path, out: &mut Vec<(PathBuf, bool)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
            continue;
        }
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            out.push((path, true));
        } else if ft.is_dir() {
            walk_relative(&path, out)?;
        } else if ft.is_file() {
            out.push((path, false));
        }
    }
    Ok(())
}

/// Symlinks are never followed and always land in `skipped` with a reason: one can point outside the tree.
fn walk_and_filter(
    tree: &Path,
    include: &[String],
    exclude: &[String],
    source_id: &str,
) -> Result<(Vec<String>, Vec<SkippedFile>, usize)> {
    let mut entries = Vec::new();
    walk_relative(tree, &mut entries)?;

    let mut kept = Vec::new();
    let mut skipped = Vec::new();
    // Out of scope, not skipped: counted, never listed (a dry run printed 541 such lines, #1959).
    let mut out_of_scope = 0usize;
    for (path, is_symlink) in entries {
        let rel = path
            .strip_prefix(tree)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if is_symlink {
            skipped.push(SkippedFile {
                source_id: source_id.to_string(),
                relative_path: rel,
                reason: "symlink — never followed".to_string(),
            });
            continue;
        }
        if super::glob::applies(include, exclude, &rel) {
            kept.push(rel);
        } else {
            out_of_scope += 1;
        }
    }
    kept.sort();
    Ok((kept, skipped, out_of_scope))
}

/// Files, then directories bottom-up. POSIX only; a no-op elsewhere.
#[cfg(unix)]
fn make_tree_read_only(tree: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut files = Vec::new();
    walk_files(tree, &mut files)?;
    for f in files {
        let meta = fs::metadata(&f)?;
        let mut perm = meta.permissions();
        perm.set_mode(perm.mode() & !0o222);
        fs::set_permissions(&f, perm)
            .with_context(|| format!("setting {} read-only", f.display()))?;
    }

    let mut dirs = Vec::new();
    walk_dirs(tree, &mut dirs, false)?; // bottom-up: tree's own top level last
    for d in dirs {
        let meta = fs::metadata(&d)?;
        let mut perm = meta.permissions();
        perm.set_mode(perm.mode() & !0o222);
        fs::set_permissions(&d, perm)
            .with_context(|| format!("setting {} read-only", d.display()))?;
    }
    Ok(())
}
#[cfg(not(unix))]
fn make_tree_read_only(_tree: &Path) -> Result<()> {
    Ok(())
}

fn walk_dirs(dir: &Path, out: &mut Vec<PathBuf>, top_down: bool) -> Result<()> {
    if top_down {
        out.push(dir.to_path_buf());
    }
    for entry in fs::read_dir(dir).with_context(|| format!("reading dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            walk_dirs(&path, out, top_down)?;
        }
    }
    if !top_down {
        out.push(dir.to_path_buf());
    }
    Ok(())
}

#[cfg(unix)]
fn make_tree_writable(tree: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut dirs = Vec::new();
    walk_dirs(tree, &mut dirs, true)?; // top-down: tree's own top level first
    for d in dirs {
        let meta = fs::metadata(&d)?;
        let mut perm = meta.permissions();
        perm.set_mode(perm.mode() | 0o200);
        fs::set_permissions(&d, perm)
            .with_context(|| format!("restoring write access to {}", d.display()))?;
    }

    let mut files = Vec::new();
    walk_files(tree, &mut files)?;
    for f in files {
        let meta = fs::metadata(&f)?;
        let mut perm = meta.permissions();
        perm.set_mode(perm.mode() | 0o200);
        fs::set_permissions(&f, perm)
            .with_context(|| format!("restoring write access to {}", f.display()))?;
    }
    Ok(())
}
#[cfg(not(unix))]
fn make_tree_writable(_tree: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_spec::WorkspaceSpec;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    /// Two commits: 1 has `a.txt`, 2 adds `b.txt`.
    fn init_source_repo() -> TempDir {
        let dir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "maintenance.auto", "false"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "test"]);
        fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
        run(&["add", "a.txt"]);
        run(&["commit", "-q", "-m", "first"]);
        dir
    }

    fn spec_for(name: &str, root: &Path, source_path: &Path, git_ref: &str) -> WorkspaceSpec {
        let json = serde_json::json!({
            "name": name,
            "root": root.to_string_lossy(),
            "sources": [
                {"id": "app", "path": source_path.to_string_lossy(), "ref": git_ref}
            ]
        });
        serde_json::from_value(json).unwrap()
    }

    const RW: MaterializeOptions = MaterializeOptions { fetch: true, read_only: false };
    const RO: MaterializeOptions = MaterializeOptions { fetch: true, read_only: true };

    #[cfg(unix)]
    #[test]
    fn a_symlinked_tree_or_mirror_dir_is_refused_before_anything_is_touched() {
        for linked in ["tree", "mirror"] {
            let source = init_source_repo();
            let workdir = TempDir::new().unwrap();
            let victim = TempDir::new().unwrap();
            fs::create_dir_all(victim.path().join("app")).unwrap();
            fs::write(victim.path().join("app/precious.txt"), "keep\n").unwrap();
            std::os::unix::fs::symlink(victim.path(), workdir.path().join(linked)).unwrap();

            let spec = spec_for("symlinked", workdir.path(), source.path(), "main");
            let err = materialize(&spec, RO).err().unwrap_or_else(|| panic!("{linked}: materialize accepted a symlink"));
            assert!(format!("{err:#}").contains("symlink"), "{linked}: {err:#}");
            assert!(victim.path().join("app/precious.txt").exists(), "{linked}: the link target was deleted into");
            assert_eq!(fs::read_dir(victim.path()).unwrap().count(), 1, "{linked}: the link target was written into");
        }
    }

    /// Why: #3457.
    #[test]
    #[serial_test::serial]
    fn a_run_started_from_a_git_hook_or_alias_leaves_the_users_repository_alone() {
        darkmux_types::run_in_own_process!();
        use darkmux_types::host_git::fixture::{assert_unchanged, env_of_a_hook_in, files_under};
        let source = init_source_repo();
        let user = init_source_repo();
        fs::write(user.path().join("unpushed.txt"), "mine\n").unwrap();
        let want = tree_head(source.path()).unwrap();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("hooked", workdir.path(), source.path(), "main");
        let before = files_under(user.path());

        // A receiving repository's hook has the last two.
        let receiving = [("GIT_NAMESPACE", "team".into()), ("GIT_QUARANTINE_PATH", user.path().join(".git/objects/q"))];
        for (var, value) in env_of_a_hook_in(user.path()).into_iter().chain(receiving) {
            // SAFETY: serial, in a process of its own.
            unsafe { std::env::set_var(var, value) };
        }
        // The second clears a tree that is no longer pristine, and fetches.
        for run in ["clone", "fetch"] {
            let made = materialize(&spec, RW).unwrap_or_else(|e| panic!("{run}: {e:#}"));
            assert_eq!(made.sources[0].sha, want, "{run}: resolved in the source, not in the user's repository");
            assert_eq!(tree_head(&made.sources[0].tree).as_deref(), Some(want.as_str()), "{run}");
            assert_unchanged(user.path(), &before, run);
            fs::write(made.sources[0].tree.join("a.txt"), "edited\n").unwrap();
        }
        let mirrors: Vec<_> = fs::read_dir(workdir.path().join("mirror")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(mirrors, ["app.git"], "the mirror was not set aside as another repository's");
    }

    /// Why: #3457.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_clone_still_signs_in_with_the_operators_own_ssh_command() {
        darkmux_types::run_in_own_process!();
        let workdir = TempDir::new().unwrap();
        let asked = workdir.path().join("asked");
        // SAFETY: serial, in a process of its own.
        unsafe { std::env::set_var("GIT_SSH_COMMAND", format!("echo \"$@\" > '{}'; false", asked.display())) };
        let mut spec = spec_for("ssh", workdir.path(), Path::new("/unused"), "main");
        spec.sources[0].path = None;
        spec.sources[0].git = Some("git@host.invalid:me/app.git".to_string());
        materialize(&spec, RW).expect_err("the ssh command fails");
        let asked = fs::read_to_string(&asked).expect("git ran the operator's ssh command");
        assert!(asked.contains("git@host.invalid"), "{asked}");
    }

    /// A failed restore panics: a deleted cwd would fail every later test in this binary.
    struct CwdGuard {
        prev: PathBuf,
    }

    impl CwdGuard {
        fn enter(dir: &Path) -> Self {
            let prev = std::env::current_dir().unwrap();
            std::env::set_current_dir(dir).unwrap();
            Self { prev }
        }
    }

    impl Drop for CwdGuard {
        fn drop(&mut self) {
            if let Err(e) = std::env::set_current_dir(&self.prev) {
                let msg = format!("CwdGuard could not restore the process cwd to {}: {e}", self.prev.display());
                if std::thread::panicking() {
                    eprintln!("{msg}");
                } else {
                    panic!("{msg}");
                }
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_relative_path_origin_is_refused_identically_from_every_ambient_directory() {
        fn spec_with_relative_origin(root: &Path) -> WorkspaceSpec {
            WorkspaceSpec {
                schema_version: None,
                name: Some("t-relative".to_string()),
                root: Some(root.to_string_lossy().into_owned()),
                sources: vec![SourceSpec {
                    id: "app".to_string(),
                    git: None,
                    // A struct literal skips `load()`'s absolutizing, as `derive_workspace_spec` does.
                    path: Some("origin-repo".to_string()),
                    git_ref: Some("main".to_string()),
                    extras: Default::default(),
                }],
                include: None,
                exclude: None,
                edges: Vec::new(),
                rules: Vec::new(),
                extras: Default::default(),
            }
        }

        let ambient_a = TempDir::new().unwrap();
        {
            let run = |args: &[&str]| {
                let out = Command::new("git")
                    .current_dir(ambient_a.path().join("origin-repo"))
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            };
            fs::create_dir(ambient_a.path().join("origin-repo")).unwrap();
            run(&["init", "-q", "-b", "main"]);
            run(&["config", "user.email", "test@example.com"]);
            run(&["config", "user.name", "test"]);
            fs::write(ambient_a.path().join("origin-repo").join("a.txt"), "hello\n").unwrap();
            run(&["add", "a.txt"]);
            run(&["commit", "-q", "-m", "first"]);
        }

        let ambient_b = TempDir::new().unwrap();

        let ambient_c = TempDir::new().unwrap();
        let ambient_c_path = ambient_c.path().to_path_buf();

        // Each iteration's `root:` is its own tempdir, so only the ambient directory varies.
        let mut results: Vec<Option<String>> = Vec::new();
        for ambient in [ambient_a.path().to_path_buf(), ambient_b.path().to_path_buf()] {
            let workspace_root = TempDir::new().unwrap();
            let _guard = CwdGuard::enter(&ambient);
            let spec = spec_with_relative_origin(workspace_root.path());
            results.push(materialize(&spec, RW).err().map(|e| e.to_string()));
        }
        {
            let workspace_root = TempDir::new().unwrap();
            let _guard = CwdGuard::enter(&ambient_c_path);
            drop(ambient_c);
            std::fs::remove_dir(&ambient_c_path).ok();
            let spec = spec_with_relative_origin(workspace_root.path());
            results.push(materialize(&spec, RW).err().map(|e| e.to_string()));
        }

        assert!(
            results.iter().all(|r| r.is_some()),
            "every ambient directory must be refused (not merely error, REFUSED with the same \
             reason) once the guard is in place: {results:?}"
        );
        let msgs: Vec<&str> = results.iter().map(|r| r.as_deref().unwrap()).collect();
        for m in &msgs {
            assert!(m.contains("not absolute"), "expected the absoluteness refusal, got: {m}");
        }
        assert_eq!(
            msgs[0], msgs[1],
            "the refusal text must not depend on the ambient directory: {msgs:?}"
        );
        assert_eq!(
            msgs[1], msgs[2],
            "the refusal text must not depend on the ambient directory: {msgs:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_relative_git_origin_is_refused_identically_from_every_ambient_directory() {
        fn spec_with_relative_git_origin(root: &Path) -> WorkspaceSpec {
            WorkspaceSpec {
                schema_version: None,
                name: Some("t-relative-git".to_string()),
                root: Some(root.to_string_lossy().into_owned()),
                sources: vec![SourceSpec {
                    id: "app".to_string(),
                    git: Some("origin-repo".to_string()),
                    path: None,
                    git_ref: Some("main".to_string()),
                    extras: Default::default(),
                }],
                include: None,
                exclude: None,
                edges: Vec::new(),
                rules: Vec::new(),
                extras: Default::default(),
            }
        }

        let ambient_a = TempDir::new().unwrap();
        {
            let run = |args: &[&str]| {
                let out = Command::new("git")
                    .current_dir(ambient_a.path().join("origin-repo"))
                    .args(args)
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            };
            fs::create_dir(ambient_a.path().join("origin-repo")).unwrap();
            run(&["init", "-q", "-b", "main"]);
            run(&["config", "user.email", "test@example.com"]);
            run(&["config", "user.name", "test"]);
            fs::write(ambient_a.path().join("origin-repo").join("a.txt"), "hello\n").unwrap();
            run(&["add", "a.txt"]);
            run(&["commit", "-q", "-m", "first"]);
        }

        let ambient_b = TempDir::new().unwrap();

        let mut results: Vec<Option<String>> = Vec::new();
        for ambient in [ambient_a.path().to_path_buf(), ambient_b.path().to_path_buf()] {
            let workspace_root = TempDir::new().unwrap();
            let _guard = CwdGuard::enter(&ambient);
            let spec = spec_with_relative_git_origin(workspace_root.path());
            results.push(materialize(&spec, RW).err().map(|e| e.to_string()));
        }

        assert!(
            results.iter().all(|r| r.is_some()),
            "every ambient directory must be REFUSED (not one succeeding via an ambient-relative \
             `git` origin) once the guard covers both fields: {results:?}"
        );
        let msgs: Vec<&str> = results.iter().map(|r| r.as_deref().unwrap()).collect();
        for m in &msgs {
            assert!(m.contains("not absolute"), "expected the absoluteness refusal, got: {m}");
        }
        assert_eq!(
            msgs[0], msgs[1],
            "the refusal text must not depend on the ambient directory, nor on which field (git \
             vs path) named the relative origin: {msgs:?}"
        );
    }

    #[test]
    fn a_tilde_prefixed_path_is_refused_naming_the_source_not_absolutized_into_nonsense() {
        let dir = TempDir::new().unwrap();
        let workspace_root = TempDir::new().unwrap();
        let spec_path = dir.path().join("t-tilde.json");
        fs::write(
            &spec_path,
            serde_json::json!({
                "name": "t-tilde",
                "root": workspace_root.path().to_string_lossy(),
                "sources": [
                    {"id": "app", "path": "~/some/repo", "ref": "main"}
                ]
            })
            .to_string(),
        )
        .unwrap();

        let (spec, _warnings) = WorkspaceSpec::load(&spec_path)
            .expect("load should not fail — refusal is resolve_one's job");
        assert_eq!(
            spec.sources[0].path.as_deref(),
            Some("~/some/repo"),
            "a tilde-prefixed path must be left EXACTLY as written, not joined onto the spec \
             directory into a nonsense absolute-looking path"
        );

        let err = materialize(&spec, RW).err().map(|e| e.to_string());
        let msg = err.expect("a tilde-prefixed path must be refused, not silently mis-resolved");
        assert!(msg.contains("not absolute"), "expected the absoluteness refusal, got: {msg}");
        assert!(msg.contains("app"), "the refusal must name the source: {msg}");
    }

    #[test]
    fn no_hardlinks_flag_is_absent_for_a_local_path_origin_and_present_for_a_git_origin() {
        let path_source = SourceSpec {
            id: "app".to_string(),
            git: None,
            path: Some("/tmp/some/local/repo".to_string()),
            git_ref: None,
            extras: Default::default(),
        };
        assert!(
            no_hardlinks_flag(&path_source).is_empty(),
            "a local path origin must allow hardlinking, not force a copy"
        );

        let git_source = SourceSpec {
            id: "app".to_string(),
            git: Some("https://github.com/kstrat2001/darkmux".to_string()),
            path: None,
            git_ref: None,
            extras: Default::default(),
        };
        assert_eq!(
            no_hardlinks_flag(&git_source),
            &["--no-hardlinks"],
            "a remote git origin keeps the explicit --no-hardlinks default"
        );
    }


    #[test]
    fn a_commit_reachable_only_from_a_pull_ref_resolves_after_a_fetch() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(source.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        let spec = spec_for("pullref-test", workdir.path(), source.path(), "main");
        materialize(&spec, RO).expect("the initial clone at main materializes");

        // A commit reachable only from refs/pull/7/head: the shape of a fork PR.
        run(&["checkout", "-q", "-b", "tmp-fork-head"]);
        fs::write(source.path().join("fork.txt"), "from a fork\n").unwrap();
        run(&["add", "fork.txt"]);
        run(&["commit", "-q", "-m", "fork head"]);
        let fork_sha = run(&["rev-parse", "HEAD"]);
        run(&["update-ref", "refs/pull/7/head", &fork_sha]);
        run(&["checkout", "-q", "main"]);
        run(&["branch", "-q", "-D", "tmp-fork-head"]);

        let pull_spec = spec_for("pullref-test", workdir.path(), source.path(), "refs/pull/7/head");
        let out = materialize(&pull_spec, RO).expect("a pull-ref source materializes");
        assert_eq!(out.sources[0].sha, fork_sha, "the checkout must be the pull ref's own commit");
        assert!(
            out.sources[0].tree.join("fork.txt").exists(),
            "the materialized tree must carry the fork commit's file"
        );
    }

    /// Why: #3951.
    #[test]
    fn no_fetch_never_reaches_for_a_ref_the_mirror_does_not_have() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        materialize(&spec_for("offline", workdir.path(), source.path(), "main"), RO).unwrap();
        let (out_of_reach, pull_ref) = (commit_a(source.path(), "from a fork"), "refs/pull/7/head");
        for args in [["update-ref", pull_ref, &out_of_reach], ["reset", "-q", "HEAD~1"]] {
            assert!(Command::new("git").current_dir(source.path()).args(args).status().unwrap().success(), "{args:?}");
        }

        let spec = spec_for("offline", workdir.path(), source.path(), pull_ref);
        let err = materialize(&spec, MaterializeOptions { fetch: false, read_only: true }).unwrap_err().to_string();
        assert!(err.contains(&format!("ref '{pull_ref}' not found for source 'app'")), "{err}");
        let fetched = materialize(&spec, RO).expect("with a fetch the same ref resolves");
        assert_eq!(fetched.sources[0].sha, out_of_reach);
    }

    /// Why: #3951.
    #[test]
    fn a_new_mirror_is_cloned_with_the_heads_and_tags_refspecs() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        materialize(&spec_for("refspecs", workdir.path(), source.path(), "main"), RO).unwrap();
        let out = Command::new("git")
            .current_dir(workdir.path().join("mirror/app.git"))
            .args(["config", "--get-all", "remote.origin.fetch"])
            .output()
            .unwrap();
        let configured: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(configured, ["+refs/heads/*:refs/heads/*", "+refs/tags/*:refs/tags/*"]);
    }

    #[test]
    fn miss_recovery_never_persists_the_pull_heads_refspec_into_mirror_config() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(source.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        let spec = spec_for("pullref-config-test", workdir.path(), source.path(), "main");
        materialize(&spec, RO).expect("the initial clone at main materializes");

        run(&["checkout", "-q", "-b", "tmp-fork-head-2"]);
        fs::write(source.path().join("fork2.txt"), "from a fork\n").unwrap();
        run(&["add", "fork2.txt"]);
        run(&["commit", "-q", "-m", "fork head 2"]);
        let fork_sha = run(&["rev-parse", "HEAD"]);
        run(&["update-ref", "refs/pull/9/head", &fork_sha]);
        run(&["checkout", "-q", "main"]);
        run(&["branch", "-q", "-D", "tmp-fork-head-2"]);

        let pull_spec = spec_for("pullref-config-test", workdir.path(), source.path(), "refs/pull/9/head");
        materialize(&pull_spec, RO).expect("the miss-recovery fetch materializes the fork commit");

        let mirror_path = workdir.path().join("mirror").join("app.git");
        let out = Command::new("git")
            .current_dir(&mirror_path)
            .args(["config", "--get-all", "remote.origin.fetch"])
            .output()
            .expect("reading remote.origin.fetch from the mirror");
        let configured: Vec<String> =
            String::from_utf8_lossy(&out.stdout).lines().map(|l| l.trim().to_string()).collect();
        assert!(
            !configured.iter().any(|spec| spec.contains("refs/pull")),
            "remote.origin.fetch must never carry a pull-heads entry after miss-recovery, only \
             heads+tags — got {configured:?}"
        );
    }

    #[test]
    fn a_bare_sha_reachable_only_from_a_pull_ref_resolves_after_a_fetch() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(source.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };

        let spec = spec_for("pullref-bare-sha-test", workdir.path(), source.path(), "main");
        materialize(&spec, RO).expect("the initial clone at main materializes");

        run(&["checkout", "-q", "-b", "tmp-fork-head-3"]);
        fs::write(source.path().join("fork3.txt"), "from a fork, bare sha\n").unwrap();
        run(&["add", "fork3.txt"]);
        run(&["commit", "-q", "-m", "fork head 3"]);
        let fork_sha = run(&["rev-parse", "HEAD"]);
        run(&["update-ref", "refs/pull/11/head", &fork_sha]);
        run(&["checkout", "-q", "main"]);
        run(&["branch", "-q", "-D", "tmp-fork-head-3"]);

        // The bare sha, the shape `derive_workspace_spec` mints.
        let bare_sha_spec = spec_for("pullref-bare-sha-test", workdir.path(), source.path(), &fork_sha);
        let out = materialize(&bare_sha_spec, RO).expect("a bare-sha fork commit materializes via miss-recovery");
        assert_eq!(out.sources[0].sha, fork_sha, "the checkout must be the pinned bare sha");
        assert!(
            out.sources[0].tree.join("fork3.txt").exists(),
            "the materialized tree must carry the fork commit's file"
        );
    }

    #[test]
    fn materialized_carries_the_spec_name_and_edges() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let mut spec = spec_for("edges-test", workdir.path(), source.path(), "main");
        spec.edges = vec![crate::workspace_spec::EdgeSpec {
            consumer: "app".to_string(),
            library: "app".to_string(),
            package: "self".to_string(),
            extras: Default::default(),
        }];

        let m = materialize(&spec, RW).unwrap();
        assert_eq!(m.name, "edges-test");
        assert_eq!(m.edges.len(), 1);
        assert_eq!(m.edges[0].package, "self");
    }

    #[test]
    fn materialize_checks_out_at_correct_sha_and_advances_on_new_commit() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t1", workdir.path(), source.path(), "main");

        let m = materialize(&spec, RW).unwrap();
        assert_eq!(m.sources.len(), 1);
        let r0 = &m.sources[0];

        let expect_sha = Command::new("git")
            .current_dir(source.path())
            .args(["rev-parse", "main"])
            .output()
            .unwrap();
        let expect_sha = String::from_utf8_lossy(&expect_sha.stdout).trim().to_string();
        assert_eq!(r0.sha, expect_sha);
        assert!(r0.tree.join("a.txt").exists());
        assert_eq!(m.files["app"], vec!["a.txt".to_string()]);

        fs::write(source.path().join("b.txt"), "world\n").unwrap();
        Command::new("git").current_dir(source.path()).args(["add", "b.txt"]).output().unwrap();
        Command::new("git").current_dir(source.path()).args(["commit", "-q", "-m", "second"]).output().unwrap();

        let m2 = materialize(&spec, RW).unwrap();
        let r1 = &m2.sources[0];
        assert_ne!(r1.sha, r0.sha);
        assert!(r1.tree.join("b.txt").exists());
    }

    #[test]
    fn materialize_no_fetch_does_not_advance_past_a_new_commit() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t2", workdir.path(), source.path(), "main");

        let first = materialize(&spec, RW).unwrap();
        let first_sha = first.sources[0].sha.clone();

        fs::write(source.path().join("c.txt"), "new\n").unwrap();
        Command::new("git").current_dir(source.path()).args(["add", "c.txt"]).output().unwrap();
        Command::new("git").current_dir(source.path()).args(["commit", "-q", "-m", "third"]).output().unwrap();

        let second = materialize(&spec, MaterializeOptions { fetch: false, read_only: false }).unwrap();
        assert_eq!(second.sources[0].sha, first_sha, "no-fetch must not pick up the new commit");
    }

    #[test]
    fn materialize_unknown_ref_fails_loudly_naming_the_ref() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t3", workdir.path(), source.path(), "does-not-exist");

        let err = materialize(&spec, RW).unwrap_err();
        assert!(err.to_string().contains("does-not-exist"), "{err}");
    }

    #[test]
    fn containment_guard_rejects_escaping_path_without_touching_it() {
        let root = TempDir::new().unwrap();
        let parent = root.path().join("tree_root");
        fs::create_dir_all(&parent).unwrap();
        let victim = root.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("canary.txt"), "still here").unwrap();

        let err = assert_direct_child(&parent, &victim, "tree path for source 'x'").unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");

        let canary = victim.join("canary.txt");
        assert!(canary.exists());
        assert_eq!(fs::read_to_string(&canary).unwrap(), "still here");
    }

    #[test]
    fn containment_guard_accepts_a_direct_child() {
        let root = TempDir::new().unwrap();
        let parent = root.path().join("tree_root");
        let child = parent.join("app");
        fs::create_dir_all(&child).unwrap();
        assert_direct_child(&parent, &child, "tree path for source 'app'").unwrap();
    }

    #[test]
    fn create_path_containment_guard_rejects_escaping_id_before_any_clone() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let mut spec = spec_for("t6", workdir.path(), source.path(), "main");
        spec.sources[0].id = "../../victim3".to_string();

        let err = materialize(&spec, RW).unwrap_err();
        assert!(err.to_string().contains("victim3"), "{err}");

        assert!(
            fs::read_dir(workdir.path().join("mirror")).unwrap().next().is_none(),
            "mirror dir should stay empty"
        );
        assert!(
            fs::read_dir(workdir.path().join("tree")).unwrap().next().is_none(),
            "tree dir should stay empty"
        );
    }

    #[test]
    fn create_path_containment_guard_accepts_a_normal_id() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t7", workdir.path(), source.path(), "main");

        let m = materialize(&spec, RW).unwrap();
        assert_eq!(m.sources.len(), 1);
        assert!(m.sources[0].tree.join("a.txt").exists());
    }

    #[test]
    fn resolve_advances_a_moved_tag_on_fetch() {
        let source = init_source_repo();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(source.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["tag", "v1"]);

        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t8", workdir.path(), source.path(), "v1");

        let first = materialize(&spec, RW).unwrap();
        let first_sha = first.sources[0].sha.clone();

        fs::write(source.path().join("moved.txt"), "moved\n").unwrap();
        run(&["add", "moved.txt"]);
        run(&["commit", "-q", "-m", "advance"]);
        run(&["tag", "-f", "v1"]);

        let second = materialize(&spec, RW).unwrap();
        assert_ne!(second.sources[0].sha, first_sha, "a moved tag must advance on the next fetch");
        assert!(second.sources[0].tree.join("moved.txt").exists());
    }

    #[test]
    fn no_fetch_with_absent_mirror_bails_for_a_git_origin_instead_of_cloning() {
        let workdir = TempDir::new().unwrap();
        let json = serde_json::json!({
            "name": "t4",
            "root": workdir.path().to_string_lossy(),
            "sources": [
                {"id": "app", "git": "https://example.invalid/never-cloned.git", "ref": "main"}
            ]
        });
        let spec: WorkspaceSpec = serde_json::from_value(json).unwrap();

        let err = materialize(&spec, MaterializeOptions { fetch: false, read_only: false }).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("does not exist"), "{msg}");
        assert!(msg.contains("--no-fetch"), "{msg}");
        assert!(msg.contains("app"), "{msg}");
    }

    #[test]
    fn no_fetch_with_absent_mirror_still_clones_a_local_path_origin() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t5", workdir.path(), source.path(), "main");

        let m = materialize(&spec, MaterializeOptions { fetch: false, read_only: false }).unwrap();
        assert_eq!(m.sources.len(), 1);
    }

    #[test]
    fn read_only_true_locks_the_top_level_directory() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t6ro", workdir.path(), source.path(), "main");

        let m = materialize(&spec, RO).unwrap();
        let tree = &m.sources[0].tree;

        let result = fs::write(tree.join("new-file.txt"), "should not be allowed");
        assert!(result.is_err(), "creating a new file inside the read-only tree must fail");
    }

    #[test]
    fn read_only_false_leaves_the_tree_writable() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t6rw", workdir.path(), source.path(), "main");

        let m = materialize(&spec, RW).unwrap();
        let tree = &m.sources[0].tree;

        let result = fs::write(tree.join("new-file.txt"), "should be allowed");
        assert!(result.is_ok(), "read_only:false must leave the tree writable: {result:?}");
    }

    #[test]
    fn make_tree_read_only_never_chmods_through_a_symlink() {
        let dir = TempDir::new().unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(&tree).unwrap();
        fs::write(tree.join("real.txt"), "in tree").unwrap();

        let outside_dir = dir.path().join("outside");
        fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("external.txt");
        fs::write(&outside_file, "outside").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside_file, tree.join("link-to-external.txt")).unwrap();

        make_tree_read_only(&tree).unwrap();

        let real_mode = fs::metadata(tree.join("real.txt")).unwrap().permissions().mode();
        assert_eq!(real_mode & 0o222, 0, "{real_mode:o}");

        let outside_mode = fs::metadata(&outside_file).unwrap().permissions().mode();
        assert_ne!(outside_mode & 0o222, 0, "symlink target must be untouched: {outside_mode:o}");
    }


    #[test]
    fn walk_and_filter_applies_include_exclude_and_sorts() {
        let source = init_source_repo();
        fs::create_dir_all(source.path().join("src")).unwrap();
        fs::write(source.path().join("src/z.ts"), "z").unwrap();
        fs::write(source.path().join("src/a.ts"), "a").unwrap();
        fs::write(source.path().join("README.md"), "r").unwrap();
        Command::new("git").current_dir(source.path()).args(["add", "-A"]).output().unwrap();
        Command::new("git").current_dir(source.path()).args(["commit", "-q", "-m", "more"]).output().unwrap();

        let workdir = TempDir::new().unwrap();
        let mut spec = spec_for("t9", workdir.path(), source.path(), "main");
        spec.include = Some(vec!["**/*.ts".to_string()]);

        let m = materialize(&spec, RW).unwrap();
        assert_eq!(m.files["app"], vec!["src/a.ts".to_string(), "src/z.ts".to_string()]);
        assert!(m.out_of_scope["app"] >= 2, "{:?}", m.out_of_scope);
        assert!(
            !m.skipped.iter().any(|s| s.reason.contains("include/exclude")),
            "out-of-scope files must not appear in skipped: {:?}",
            m.skipped
        );
    }

    #[test]
    fn walk_and_filter_records_a_symlink_as_skipped_with_reason() {
        let source = init_source_repo();
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("secret.txt"), "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path().join("secret.txt"), source.path().join("link.txt")).unwrap();
        Command::new("git").current_dir(source.path()).args(["add", "-A"]).output().unwrap();
        Command::new("git").current_dir(source.path()).args(["commit", "-q", "-m", "symlink"]).output().unwrap();

        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t10", workdir.path(), source.path(), "main");

        let m = materialize(&spec, RW).unwrap();
        assert!(!m.files["app"].contains(&"link.txt".to_string()));
        let skip = m.skipped.iter().find(|s| s.relative_path == "link.txt").expect("symlink recorded as skipped");
        assert!(skip.reason.contains("symlink"), "{skip:?}");
    }


    fn corrupt_siblings(root: &Path) -> Vec<String> {
        let mirror = root.join("mirror");
        let Ok(rd) = fs::read_dir(&mirror) else { return Vec::new() };
        rd.filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.contains(".corrupt-"))
            .collect()
    }

    #[test]
    fn concurrent_materialize_of_one_spec_serializes_on_the_workspace_lock() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = std::sync::Arc::new(spec_for("t-race", workdir.path(), source.path(), "main"));

        let start = std::sync::Arc::new(std::sync::Barrier::new(6));
        let handles: Vec<_> = (0..6)
            .map(|_| {
                let spec = std::sync::Arc::clone(&spec);
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    // Drop the value inside the thread: six held at once for one workspace would deadlock by contract.
                    materialize(&spec, RW).map(|m| m.sources[0].sha.clone())
                })
            })
            .collect();

        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let mut shas = std::collections::BTreeSet::new();
        for r in &results {
            let sha = r.as_ref().unwrap_or_else(|e| panic!("every concurrent materialize must succeed: {e:#}"));
            shas.insert(sha.clone());
        }
        assert_eq!(shas.len(), 1, "the tree must end pinned at exactly one sha: {shas:?}");

        let mirrors: Vec<_> = fs::read_dir(workdir.path().join("mirror"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(mirrors, vec!["app.git".to_string()], "exactly one mirror: {mirrors:?}");
        assert!(
            corrupt_siblings(workdir.path()).is_empty(),
            "a clean concurrent run must never quarantine a mirror: {:?}",
            corrupt_siblings(workdir.path())
        );
    }

    #[test]
    fn a_non_bare_repo_at_the_mirror_path_is_quarantined_and_recloned() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let mirror_dir = workdir.path().join("mirror");
        fs::create_dir_all(&mirror_dir).unwrap();
        let bad = mirror_dir.join("app.git");
        fs::create_dir_all(&bad).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(&bad).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "test"]);
        fs::write(bad.join("junk.txt"), "junk\n").unwrap();
        run(&["add", "junk.txt"]);
        run(&["commit", "-q", "-m", "not a mirror"]);
        // Wired to the real origin, so with the bareness check removed this reproduces the live fetch refusal.
        run(&["remote", "add", "origin", &source.path().to_string_lossy()]);
        run(&["config", "remote.origin.fetch", "+refs/heads/*:refs/heads/*"]);

        let spec = spec_for("t-nonbare", workdir.path(), source.path(), "main");
        let m = materialize(&spec, RW).unwrap_or_else(|e| panic!("materialize must heal a non-bare mirror: {e:#}"));
        assert!(m.sources[0].tree.join("a.txt").exists(), "the re-cloned mirror must carry the real source");
        assert!(!m.sources[0].tree.join("junk.txt").exists(), "the quarantined repo must not be the source");

        let quarantined = corrupt_siblings(workdir.path());
        assert_eq!(quarantined.len(), 1, "the bad mirror must be moved aside: {quarantined:?}");
        assert!(quarantined[0].starts_with("app.git.corrupt-"), "{quarantined:?}");
        assert!(
            workdir.path().join("mirror").join(&quarantined[0]).join("junk.txt").exists(),
            "quarantine MOVES the directory aside — it never deletes it"
        );

        let bare = Command::new("git")
            .current_dir(workdir.path().join("mirror").join("app.git"))
            .args(["rev-parse", "--is-bare-repository"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&bare.stdout).trim(), "true");
    }

    #[test]
    fn a_mirror_with_a_foreign_origin_is_quarantined_and_recloned() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-foreign", workdir.path(), source.path(), "main");

        let first = materialize(&spec, RW).unwrap();
        let sha = first.sources[0].sha.clone();

        let mirror = workdir.path().join("mirror").join("app.git");
        let out = Command::new("git")
            .current_dir(&mirror)
            .args(["config", "remote.origin.url", "https://example.invalid/not-ours.git"])
            .output()
            .unwrap();
        assert!(out.status.success());

        let m = materialize(&spec, RW).unwrap_or_else(|e| panic!("materialize must heal a foreign-origin mirror: {e:#}"));
        assert_eq!(m.sources[0].sha, sha, "the re-clone resolves the same ref to the same sha");

        let quarantined = corrupt_siblings(workdir.path());
        assert_eq!(quarantined.len(), 1, "{quarantined:?}");
        let url = Command::new("git")
            .current_dir(&mirror)
            .args(["config", "--get", "remote.origin.url"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&url.stdout).trim(),
            source.path().to_string_lossy(),
            "the healed mirror points at the spec's own origin"
        );
    }

    #[test]
    fn fetch_is_skipped_only_when_a_peer_fetched_while_we_waited() {
        assert!(!fetch_is_redundant(0, 0), "nobody fetched while we waited — fetch");
        assert!(fetch_is_redundant(0, 1), "a peer completed a clone/fetch while we were blocked — skip");
        assert!(fetch_is_redundant(7, 9), "two peers went ahead of us — skip");
        assert!(!fetch_is_redundant(3, 3), "a sequential second call must still fetch (a new commit may exist)");
    }




    /// A peer at a different ref forces a real teardown each round; an identical ref would hit `tree_is_reusable` and
    /// prove nothing about the lock.
    #[test]
    fn a_reader_holding_the_materialized_value_keeps_the_workspace_locked() {
        let source = init_source_repo();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(source.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        // `v0` holds only a.txt; `main` adds twenty more, so a checkout swap removes files the reader is reading.
        run(&["tag", "v0"]);
        for i in 0..20 {
            fs::write(source.path().join(format!("f{i}.txt")), format!("payload {i}\n")).unwrap();
        }
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "many"]);

        let workdir = TempDir::new().unwrap();
        let head_spec = std::sync::Arc::new(spec_for("t-reader", workdir.path(), source.path(), "main"));
        let pinned_spec = std::sync::Arc::new(spec_for("t-reader", workdir.path(), source.path(), "v0"));
        // Clone up front so both threads race on an already-populated workspace.
        drop(materialize(&head_spec, RW).unwrap());

        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let reader_done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        let reader = {
            let spec = std::sync::Arc::clone(&head_spec);
            let gate = std::sync::Arc::clone(&gate);
            let reader_done = std::sync::Arc::clone(&reader_done);
            std::thread::spawn(move || {
                let m = materialize(&spec, RW).unwrap();
                gate.wait();
                let tree = m.sources[0].tree.clone();
                let files = m.files["app"].clone();
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1000);
                let mut errors: Vec<String> = Vec::new();
                while std::time::Instant::now() < deadline {
                    for rel in &files {
                        if let Err(e) = fs::read(tree.join(rel)) {
                            errors.push(format!("{rel}: {e}"));
                        }
                    }
                }
                reader_done.store(true, std::sync::atomic::Ordering::SeqCst);
                drop(m);
                errors
            })
        };

        let rebuilder = {
            let spec = std::sync::Arc::clone(&pinned_spec);
            let gate = std::sync::Arc::clone(&gate);
            let reader_done = std::sync::Arc::clone(&reader_done);
            std::thread::spawn(move || {
                gate.wait();
                let mut rounds = 0;
                while !reader_done.load(std::sync::atomic::Ordering::SeqCst) && rounds < 200 {
                    materialize(&spec, RW).unwrap();
                    rounds += 1;
                }
            })
        };

        let errors = reader.join().unwrap();
        rebuilder.join().unwrap();
        assert!(
            errors.is_empty(),
            "a reader holding its Materialized must never see the tree vanish under it ({} errors, first: {:?})",
            errors.len(),
            errors.first()
        );
    }

    #[test]
    fn an_unchanged_tree_at_the_resolved_sha_is_reused_not_torn_down() {
        use std::os::unix::fs::MetadataExt;
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-reuse", workdir.path(), source.path(), "main");

        let m1 = materialize(&spec, RW).unwrap();
        let tree = m1.sources[0].tree.clone();
        let ino1 = fs::metadata(&tree).unwrap().ino();
        drop(m1);

        let m2 = materialize(&spec, RW).unwrap();
        let ino2 = fs::metadata(&m2.sources[0].tree).unwrap().ino();
        assert_eq!(
            ino1, ino2,
            "an unchanged tree already at the resolved sha must be reused, not torn down and re-added"
        );
        assert!(m2.sources[0].tree.join("a.txt").exists());
    }

    /// Holds the inode so it is not reused: the rebuild tests compare inodes, and ext4 hands a freed one straight back.
    fn pin_inode(path: &Path) -> fs::File {
        fs::File::open(path).expect("open the tree directory to pin its inode")
    }

    #[test]
    fn a_dirty_tree_is_still_torn_down_and_rebuilt_pristine() {
        use std::os::unix::fs::MetadataExt;
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-dirty", workdir.path(), source.path(), "main");

        let m1 = materialize(&spec, RW).unwrap();
        let tree = m1.sources[0].tree.clone();
        let ino1 = fs::metadata(&tree).unwrap().ino();
        let _pin = pin_inode(&tree);
        fs::write(tree.join("scribble.txt"), "someone wrote here\n").unwrap();
        fs::write(tree.join("a.txt"), "and edited a tracked file\n").unwrap();
        drop(m1);

        let m2 = materialize(&spec, RW).unwrap();
        let tree2 = m2.sources[0].tree.clone();
        assert!(!tree2.join("scribble.txt").exists(), "an untracked file must not survive");
        assert_eq!(fs::read_to_string(tree2.join("a.txt")).unwrap(), "hello\n", "a tracked edit must not survive");
        assert_ne!(ino1, fs::metadata(&tree2).unwrap().ino(), "a dirty tree is rebuilt, not reused");
    }

    #[test]
    fn no_fetch_refuses_a_defective_git_origin_mirror_without_moving_it_aside() {
        let workdir = TempDir::new().unwrap();
        let mirror_dir = workdir.path().join("mirror");
        fs::create_dir_all(&mirror_dir).unwrap();
        let bad = mirror_dir.join("app.git");
        fs::create_dir_all(&bad).unwrap();
        let run = |args: &[&str]| {
            let out = Command::new("git").current_dir(&bad).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "test"]);
        fs::write(bad.join("junk.txt"), "junk\n").unwrap();
        run(&["add", "junk.txt"]);
        run(&["commit", "-q", "-m", "not a mirror"]);

        let json = serde_json::json!({
            "name": "t-nofetch-defect",
            "root": workdir.path().to_string_lossy(),
            "sources": [{"id": "app", "git": "https://example.invalid/never-cloned.git", "ref": "main"}]
        });
        let spec: WorkspaceSpec = serde_json::from_value(json).unwrap();

        let err = materialize(&spec, MaterializeOptions { fetch: false, read_only: false }).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("--no-fetch"), "{msg}");
        assert!(msg.contains("not a bare repository"), "the refusal names the defect: {msg}");
        assert!(msg.contains("left in place"), "the refusal says the mirror was NOT moved: {msg}");
        assert!(bad.join("junk.txt").exists(), "the mirror must be left exactly where it was");
        assert!(
            corrupt_siblings(workdir.path()).is_empty(),
            "nothing may be quarantined when no re-clone can follow: {:?}",
            corrupt_siblings(workdir.path())
        );
    }

    #[test]
    fn a_mirror_forgets_a_worktree_whose_directory_is_gone_and_other_directories_are_left_alone() {
        use darkmux_types::host_git::fixture::{git, repository_at};
        let root = tempfile::TempDir::new().unwrap();
        let [mirror, not_a_mirror] = ["app.git", "app"].map(|name| root.path().join(name));
        let listed = |repo: &Path| git(repo, &["worktree", "list"]).lines().count();
        for repo in [&mirror, &not_a_mirror] {
            repository_at(repo);
            let gone = root.path().join("gone");
            git(repo, &["worktree", "add", "-q", "--detach", gone.to_str().unwrap()]);
            fs::remove_dir_all(gone).unwrap();
        }
        assert_eq!((listed(&mirror), listed(&not_a_mirror)), (2, 2));
        prune_mirror_worktree_lists(root.path());
        assert_eq!((listed(&mirror), listed(&not_a_mirror)), (1, 2));
    }

    #[test]
    fn a_mirror_is_judged_by_what_git_answered() {
        use std::os::unix::process::ExitStatusExt as _;
        let said = |code: i32, stdout: &str, stderr: &str| {
            Ok(Output { status: std::process::ExitStatus::from_raw(code << 8), stdout: stdout.into(), stderr: stderr.into() })
        };
        let gone = || Err(std::io::Error::other("no git"));
        assert_eq!(not_a_bare_repository(said(0, "true\n", "")), None);
        for (answer, want) in [
            (said(0, "false\n", ""), "it is not a bare repository (git rev-parse --is-bare-repository said 'false')"),
            (said(128, "", "fatal: a\nb\n"), "git cannot read it as a repository (fatal: a b)"),
            (gone(), "git rev-parse could not run against it (no git)"),
        ] {
            assert_eq!(not_a_bare_repository(answer).as_deref(), Some(want));
        }
        let origins = [said(0, "/a/repo\n", ""), said(1, "", ""), gone()].map(configured_origin);
        assert_eq!(origins, ["/a/repo", "", ""]);
        assert_eq!(wrong_origin("https://example.com/r", "https://example.com/r.git"), None);
        let shown = |configured: &str| wrong_origin(configured, "https://example.com/r").unwrap();
        assert_eq!(shown(""), "its remote.origin.url is '<unset>', not this spec's origin 'https://example.com/r'");
        assert_eq!(shown("/other"), "its remote.origin.url is '/other', not this spec's origin 'https://example.com/r'");
    }

    #[test]
    fn same_origin_normalizes_the_git_suffix_and_trailing_slash_but_never_the_transport() {
        assert!(same_origin("https://example.com/o/r.git", "https://example.com/o/r"));
        assert!(same_origin("https://example.com/o/r/", "https://example.com/o/r"));
        assert!(same_origin("https://example.com/o/r.git/", "https://example.com/o/r"));
        assert!(!same_origin("git@example.com:o/r.git", "https://example.com/o/r.git"));
        assert!(!same_origin("https://example.com/o/other", "https://example.com/o/r"));
    }


    /// Untracked file only: the dirty-tree test above also edits a tracked file, so it cannot pin this clause.
    #[test]
    fn an_untracked_file_alone_forces_a_rebuild() {
        use std::os::unix::fs::MetadataExt;
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-untracked", workdir.path(), source.path(), "main");

        let m1 = materialize(&spec, RW).unwrap();
        let tree = m1.sources[0].tree.clone();
        let ino1 = fs::metadata(&tree).unwrap().ino();
        let _pin = pin_inode(&tree);
        fs::write(tree.join("scribble.txt"), "untracked, nothing else\n").unwrap();
        drop(m1);

        let m2 = materialize(&spec, RW).unwrap();
        let tree2 = m2.sources[0].tree.clone();
        assert!(!tree2.join("scribble.txt").exists(), "an untracked file alone must not survive a materialize");
        assert_ne!(ino1, fs::metadata(&tree2).unwrap().ino(), "an untracked-only dirty tree is rebuilt, not reused");
    }

    #[test]
    fn a_tree_at_the_right_sha_from_a_foreign_mirror_is_rebuilt() {
        use std::os::unix::fs::MetadataExt;
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-foreign-tree", workdir.path(), source.path(), "main");

        let m1 = materialize(&spec, RW).unwrap();
        let tree = m1.sources[0].tree.clone();
        let sha = m1.sources[0].sha.clone();
        let ours = workdir.path().join("mirror").join("app.git");
        let ino1 = fs::metadata(&tree).unwrap().ino();
        let _pin = pin_inode(&tree);
        drop(m1);

        // A second, unrelated bare mirror at the same sha, so only the mirror identity differs.
        let out = Command::new("git")
            .current_dir(&ours)
            .args(["worktree", "remove", "--force", "--", &tree.to_string_lossy()])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let elsewhere = TempDir::new().unwrap();
        let foreign = elsewhere.path().join("other.git");
        let out = Command::new("git")
            .args([
                "clone",
                "--bare",
                "--no-hardlinks",
                "--",
                &source.path().to_string_lossy(),
                &foreign.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let out = Command::new("git")
            .current_dir(&foreign)
            .args(["worktree", "add", "--detach", "--force", "--", &tree.to_string_lossy(), &sha])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let planted = Command::new("git")
            .current_dir(&tree)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&planted.stdout).trim(), sha, "the planted tree is at the same sha");

        let m2 = materialize(&spec, RW).unwrap();
        let tree2 = m2.sources[0].tree.clone();
        assert_ne!(ino1, fs::metadata(&tree2).unwrap().ino(), "a foreign worktree is never adopted");
        let git_dir = Command::new("git")
            .current_dir(&tree2)
            .args(["rev-parse", "--absolute-git-dir"])
            .output()
            .unwrap();
        let git_dir = String::from_utf8_lossy(&git_dir.stdout).trim().to_string();
        assert!(
            Path::new(&git_dir).canonicalize().unwrap().starts_with(ours.canonicalize().unwrap()),
            "the rebuilt tree must belong to THIS mirror, not {}: {git_dir}",
            foreign.display()
        );
    }

    /// `recv_timeout` makes a regression fail red instead of hanging the suite.
    #[test]
    fn materializing_one_workspace_twice_on_one_thread_does_not_block() {
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let source = init_source_repo();
            let workdir = TempDir::new().unwrap();
            let spec = spec_for("t-reentrant", workdir.path(), source.path(), "main");
            let first = materialize(&spec, RW).unwrap();
            let second = materialize(&spec, RW).unwrap();
            let same = first.sources[0].sha == second.sources[0].sha;
            let _ = tx.send(same);
            drop(second);
            drop(first);
        });

        match rx.recv_timeout(std::time::Duration::from_secs(15)) {
            Ok(true) => worker.join().unwrap(),
            Ok(false) => panic!("the re-entrant materialize resolved a different sha"),
            // Not joined: the worker is wedged on the lock, and joining would hang the suite.
            Err(_) => panic!(
                "materializing one workspace twice on one thread blocked for 15s — the \
                 re-entrancy registry regressed and every caller that holds a Materialized \
                 across a second materialize now deadlocks"
            ),
        }
    }

    // Drives the bypass: a literal spec (as `derive_workspace_spec` builds) with an absolute `name`, straight into
    // `materialize()`. Both locations are tempdirs, so nothing escapes even with the guard removed.
    #[test]
    #[serial_test::serial]
    fn a_spec_built_without_load_cannot_escape_the_workspaces_root_via_name() {
        let home = TempDir::new().unwrap();
        let escape = TempDir::new().unwrap();
        let source = init_source_repo();

        let prev = std::env::var("DARKMUX_HOME").ok();
        std::env::set_var("DARKMUX_HOME", home.path());

        let spec = WorkspaceSpec {
            schema_version: None,
            name: Some(escape.path().join("pwned").to_string_lossy().into_owned()),
            root: None,
            sources: vec![SourceSpec {
                id: "app".to_string(),
                git: None,
                path: Some(source.path().to_string_lossy().into_owned()),
                git_ref: Some("main".to_string()),
                extras: Default::default(),
            }],
            include: None,
            exclude: None,
            edges: Vec::new(),
            rules: Vec::new(),
            extras: Default::default(),
        };

        let result = materialize(&spec, RW);

        // Restore before any assertion can panic: a leaked DARKMUX_HOME would poison later tests in this process.
        match &prev {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }

        let err = result.err().unwrap_or_else(|| {
            panic!(
                "materialize accepted an absolute `name` on a spec that never went through \
                 load() — escape dir now holds: {:?}",
                fs::read_dir(escape.path()).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>()
            )
        });
        let msg = format!("{err:#}");
        assert!(msg.contains("pwned"), "the refusal must name the offending value: {msg}");
        assert!(
            !escape.path().join("pwned").exists(),
            "refused, but the escape path was created anyway: {msg}"
        );
    }



    fn commit_a(repo: &Path, body: &str) -> String {
        let git = |args: &[&str]| {
            let out = Command::new("git").current_dir(repo).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        fs::write(repo.join("a.txt"), body).unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-q", "-m", body.trim()]);
        git(&["rev-parse", "HEAD"])
    }

    #[test]
    fn two_live_materializations_of_one_source_at_different_shas_each_read_their_own_contents() {
        let source = init_source_repo();
        let sha_one = commit_a(source.path(), "one\n");
        let sha_two = commit_a(source.path(), "two\n");
        let workdir = TempDir::new().unwrap();
        let spec_one = spec_for("t-3188", workdir.path(), source.path(), &sha_one);
        let spec_two = spec_for("t-3188", workdir.path(), source.path(), &sha_two);

        // Each mission keeps only the sha and tree path and drops the `Materialized`, as `crawl.plan`/`plan.sites` do.
        let (tree_one, recorded_one) = {
            let m = materialize(&spec_one, RO).unwrap();
            (m.sources[0].tree.clone(), m.sources[0].sha.clone())
        };
        let (tree_two, recorded_two) = {
            let m = materialize(&spec_two, RO).unwrap();
            (m.sources[0].tree.clone(), m.sources[0].sha.clone())
        };
        assert_eq!(recorded_one, sha_one);
        assert_eq!(recorded_two, sha_two);

        assert_eq!(
            fs::read_to_string(tree_one.join("a.txt")).unwrap(),
            "one\n",
            "mission one's tree must still hold mission one's sha after mission two materialized: {}",
            tree_one.display()
        );
        assert_eq!(fs::read_to_string(tree_two.join("a.txt")).unwrap(), "two\n");
        assert_eq!(tree_head(&tree_one).as_deref(), Some(sha_one.as_str()));
        assert_eq!(tree_head(&tree_two).as_deref(), Some(sha_two.as_str()));
    }

    #[test]
    fn the_same_sha_materialized_twice_reuses_one_tree() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-3188-reuse", workdir.path(), source.path(), "main");
        let first = materialize(&spec, RO).unwrap().sources[0].tree.clone();
        let second = materialize(&spec, RO).unwrap().sources[0].tree.clone();
        assert_eq!(first, second, "one sha, one tree");
        let snapshots: Vec<_> = fs::read_dir(workdir.path().join("tree"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(snapshots.len(), 1, "exactly one snapshot dir: {snapshots:?}");
    }

    #[test]
    fn concurrent_materializations_at_different_shas_share_one_healthy_mirror() {
        let source = init_source_repo();
        let sha_one = commit_a(source.path(), "one\n");
        let sha_two = commit_a(source.path(), "two\n");
        let workdir = TempDir::new().unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = [sha_one.clone(), sha_two.clone()]
            .into_iter()
            .map(|sha| {
                let spec = spec_for("t-3188-race", workdir.path(), source.path(), &sha);
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    materialize(&spec, RO).map(|m| m.sources[0].tree.clone())
                })
            })
            .collect();
        let trees: Vec<PathBuf> =
            handles.into_iter().map(|h| h.join().unwrap().unwrap_or_else(|e| panic!("{e:#}"))).collect();
        assert_eq!(fs::read_to_string(trees[0].join("a.txt")).unwrap(), "one\n");
        assert_eq!(fs::read_to_string(trees[1].join("a.txt")).unwrap(), "two\n");
        assert!(corrupt_siblings(workdir.path()).is_empty());
    }

    #[test]
    fn materialize_prunes_unleased_snapshots_and_keeps_leased_ones() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let tree_root = workdir.path().join("tree");
        // Held elsewhere: its lease carries a shared flock on a description this test owns.
        let held = tree_root.join("0123456789abcdef");
        fs::create_dir_all(held.join("app")).unwrap();
        fs::write(held.join("app/held.txt"), "x").unwrap();
        let held_lease = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(tree_root.join("0123456789abcdef.lease"))
            .unwrap();
        {
            use std::os::unix::io::AsRawFd;
            assert_eq!(unsafe { libc::flock(held_lease.as_raw_fd(), libc::LOCK_SH) }, 0);
        }
        // A snapshot whose holder is gone (lease, no flock), and the old single-tree layout's checkout.
        let orphan = tree_root.join("fedcba9876543210");
        fs::create_dir_all(orphan.join("app")).unwrap();
        fs::write(tree_root.join("fedcba9876543210.lease"), "").unwrap();
        let old_layout = tree_root.join("app");
        fs::create_dir_all(&old_layout).unwrap();
        fs::write(old_layout.join("stale.txt"), "x").unwrap();

        let spec = spec_for("t-3188-prune", workdir.path(), source.path(), "main");
        let m = materialize(&spec, RO).unwrap();

        assert!(held.join("app/held.txt").exists(), "a leased snapshot must survive a prune");
        assert!(!orphan.exists(), "an unleased snapshot must be pruned");
        assert!(!tree_root.join("fedcba9876543210.lease").exists(), "its lease file goes with it");
        assert!(old_layout.join("stale.txt").exists(), "the pre-#3188 single tree must be left alone");
        assert!(m.sources[0].tree.join("a.txt").exists(), "the new snapshot is untouched");
        let new_key = m.sources[0].tree.parent().unwrap().file_name().unwrap().to_string_lossy().to_string();
        let mut left: Vec<String> =
            fs::read_dir(&tree_root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        left.sort();
        let mut expected = vec![
            "0123456789abcdef".to_string(),
            "0123456789abcdef.lease".to_string(),
            "app".to_string(),
            new_key.clone(),
            format!("{new_key}.lease"),
        ];
        expected.sort();
        assert_eq!(left, expected);
        drop(held_lease);
    }

    #[test]
    fn tree_head_reports_the_checkout_sha_and_none_for_a_plain_directory() {
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-3188-head", workdir.path(), source.path(), "main");
        let m = materialize(&spec, RO).unwrap();
        assert_eq!(tree_head(&m.sources[0].tree).as_deref(), Some(m.sources[0].sha.as_str()));
        // A plain directory inside a repository: without the ceiling git would report the repository's HEAD.
        let plain = source.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(tree_head(&plain), None, "a non-checkout has no HEAD, never a parent's");
    }


    #[test]
    fn a_dirty_snapshot_another_process_holds_is_refused_never_rebuilt_under_its_reader() {
        use std::os::unix::io::AsRawFd;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let source = init_source_repo();
        let workdir = TempDir::new().unwrap();
        let spec = spec_for("t-3189-dirty", workdir.path(), source.path(), "main");
        let tree = materialize(&spec, RW).unwrap().sources[0].tree.clone();
        fs::write(tree.join("scribble.txt"), "dirty\n").unwrap();
        let key = tree.parent().unwrap().file_name().unwrap().to_string_lossy().to_string();
        // Mission A's process: a shared flock through a description this process's lease registry does not own.
        let other = fs::OpenOptions::new().read(true).write(true).open(workdir.path().join(format!("tree/{key}.lease"))).unwrap();
        assert_eq!(unsafe { libc::flock(other.as_raw_fd(), libc::LOCK_SH) }, 0);

        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let misses = std::sync::Arc::new(AtomicUsize::new(0));
        let reader = {
            let (stop, misses, file) = (stop.clone(), misses.clone(), tree.join("a.txt"));
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if fs::read(&file).is_err() {
                        misses.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        };
        let result = materialize(&spec, RW);
        stop.store(true, Ordering::Relaxed);
        reader.join().unwrap();

        let err = format!("{:#}", result.expect_err("a dirty snapshot another process holds must be refused"));
        assert!(err.contains(&key), "the refusal must name the snapshot: {err}");
        assert!(err.contains("held by another"), "the refusal must say who holds it: {err}");
        assert_eq!(misses.load(Ordering::Relaxed), 0, "the holder's reader must never miss a file");
        assert!(tree.join("scribble.txt").exists(), "the held tree must not be cleaned");
        drop(other);
    }


    fn source(git: Option<&str>, path: Option<&str>) -> SourceSpec {
        SourceSpec {
            id: "app".to_string(),
            git: git.map(str::to_string),
            path: path.map(str::to_string),
            git_ref: None,
            extras: Default::default(),
        }
    }

    #[test]
    fn a_source_naming_neither_git_nor_path_is_refused_by_name() {
        let err = checked_origin(&source(None, None)).unwrap_err().to_string();
        assert_eq!(err, "source 'app' names neither `git` nor `path`");
    }

    #[test]
    fn an_absolute_or_remote_origin_is_kept_and_a_relative_one_refused() {
        assert_eq!(checked_origin(&source(None, Some("/srv/app"))).unwrap(), "/srv/app");
        assert_eq!(checked_origin(&source(Some("git@host:app"), Some("/srv/app"))).unwrap(), "git@host:app");
        let err = checked_origin(&source(None, Some("../app"))).unwrap_err().to_string();
        assert!(err.starts_with("source 'app': origin '../app' is a relative local filesystem path"), "{err}");
    }

    #[test]
    fn only_a_git_origin_under_no_fetch_needs_a_network_it_does_not_have() {
        let git = source(Some("https://example.com/app"), None);
        let path = source(None, Some("/srv/app"));
        assert!(offline_git_origin(false, &git));
        assert!(!offline_git_origin(true, &git));
        assert!(!offline_git_origin(false, &path));
        assert!(!offline_git_origin(true, &path));
    }
}
