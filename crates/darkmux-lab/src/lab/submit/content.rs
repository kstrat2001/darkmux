//! Proves that each run started from the content of the commit its bundle names. Why: #3775.

use super::{fixture_field, sha256, Input};
use crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS;
use crate::lab::sandbox_hash;
use anyhow::{bail, Context, Result};
use darkmux_flow::payload::{DispatchRoleInputs, RoleInputSource};
use darkmux_types::host_git::HostGit;
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The commit's files as git checks them out, so the checkout as it is now proves nothing and hides nothing.
pub(super) struct CommitCopy {
    _tmp: Scratch,
    dir: PathBuf,
    hash: String,
    pub(super) short: String,
    pub(super) eval_dir: String,
    /// Files the commit holds that reach a sandbox but that no content hash covers.
    unhashed: Vec<String>,
    /// The commit names these folders but holds none of their files.
    submodules: Vec<String>,
}

impl CommitCopy {
    /// Every refused run is named with its reason. Returns what the submitter should know.
    pub(super) fn prove(&self, source: &Path, inputs: &[Input]) -> Result<Vec<String>> {
        let untracked = untracked_files(source);
        let mut notes: Vec<String> = unhashed_note(&untracked, &self.eval_dir).into_iter().collect();
        let mut refused = Vec::new();
        for input in inputs {
            let started = self.start_of(input, source, &untracked);
            let checked = started.and_then(|note| self.eval_files_of(input, source, &untracked).and_then(|()| self.unhashed_of(input)).map(|()| note));
            match checked {
                Ok(note) => notes.extend(note.map(|n| format!("{}: {n}", input.run_id))),
                Err(why) => refused.push(format!("{}: {why}", input.run_id)),
            }
        }
        if !refused.is_empty() {
            bail!("not submitted:\n  {}", refused.join("\n  "));
        }
        Ok(notes)
    }

    pub(super) fn of(source: &Path, commit_sha: &str, eval_dir: &str) -> Result<Self> {
        let tmp = Scratch::new().context("making a folder for the fixture's commit")?;
        let dir = tmp.0.join("commit");
        std::fs::create_dir(&dir)?;
        let git = |args: &[&str]| -> Result<Vec<u8>> {
            let out = HostGit::trusted(source)
                .command(args)
                .env("GIT_INDEX_FILE", tmp.0.join("index"))
                .env("GIT_WORK_TREE", &dir)
                .output()
                .context("running git")?;
            if !out.status.success() {
                bail!("reading the fixture's commit from git: {}", String::from_utf8_lossy(&out.stderr).trim());
            }
            Ok(out.stdout)
        };
        git(&["read-tree", commit_sha])?;
        git(&["checkout-index", "--all", "--force"])?;
        let tracked = nul_separated(&git(&["ls-files", "-z"])?);
        let submodules = nul_separated(&git(&["ls-files", "-s", "-z"])?).iter().filter_map(|l| submodule_path(l)).collect();
        Ok(CommitCopy {
            hash: sandbox_hash::hash_fixture_dir(&dir)?,
            short: commit_sha[..7.min(commit_sha.len())].to_string(),
            eval_dir: eval_dir.to_string(),
            unhashed: tracked.into_iter().filter(|f| reaches_unhashed(f, eval_dir)).collect(),
            submodules,
            dir,
            _tmp: tmp,
        })
    }

    /// `Ok(Some)` when the run's only extra files were the Finder's own.
    fn start_of(&self, input: &Input, source: &Path, untracked: &[String]) -> std::result::Result<Option<String>, String> {
        let short = &self.short;
        let Some(baseline) = fixture_field(&input.manifest, "baseline_hash") else {
            return Err(format!(
                "it recorded no hash of the files it started from, so nothing shows it ran the eval at {short}. {AGAIN}"
            ));
        };
        if baseline == self.hash {
            return Ok(None);
        }
        let sandbox = input.dir.join("sandbox");
        let kept = sandbox_hash::hashed_files(&sandbox).unwrap_or_default();
        let held: Vec<String> = untracked.iter().filter(|f| is_hashed(f, &self.eval_dir)).cloned().collect();
        for (from, files) in [(sandbox.as_path(), finder_files(&sandbox, &kept)), (source, finder_files(source, &held))] {
            if self.hash_with(from, &files).as_deref() == Some(baseline.as_str()) {
                return Ok(Some(format!("its folder also held the Finder's {}; the rest is the eval at {short}", listed(&files))));
            }
        }
        if self.hash_with(source, &held).as_deref() == Some(baseline.as_str()) {
            return Err(format!(
                "the fixture folder also held files that git ignores ({}), and the model could read them, so it did not \
                 run on only the eval at {short}. Move them out of the folder, then run it again and share that run",
                listed(&held)
            ));
        }
        Err(self.changed_text(source))
    }

    fn changed_text(&self, source: &Path) -> String {
        let submodule = self.submodules.iter().map(|at| holds_files(&source.join(at))).max();
        let sparse = HostGit::trusted(source).stdout(&["config", "--type=bool", "core.sparseCheckout"]).as_deref() == Some("true");
        changed_text(&self.short, submodule, sparse.then(|| self.lacks_files(source)))
    }

    /// Whether files the hash covers were left out of `source` by a sparse checkout.
    fn lacks_files(&self, source: &Path) -> bool {
        let index = HostGit::trusted(source).output(&["ls-files", "-t", "-z"]);
        let listed = index.ok().filter(|o| o.status.success()).map(|o| nul_separated(&o.stdout)).unwrap_or_default();
        listed.iter().filter_map(|l| l.strip_prefix("S ")).any(|f| is_hashed(f, &self.eval_dir))
    }

    fn hash_with(&self, from: &Path, files: &[String]) -> Option<String> {
        self.with_added(from, files, || sandbox_hash::hash_fixture_dir(&self.dir).ok())
    }

    /// `read` while `files` of `from` are added to the commit's copy. `None` when one cannot be read.
    fn with_added(&self, from: &Path, files: &[String], read: impl FnOnce() -> Option<String>) -> Option<String> {
        let added: Vec<PathBuf> = files.iter().map(|f| self.dir.join(f)).filter(|at| !at.exists()).collect();
        let copied = added.iter().all(|at| {
            let rel = at.strip_prefix(&self.dir).unwrap_or(at);
            at.parent().is_some_and(|p| std::fs::create_dir_all(p).is_ok()) && std::fs::copy(from.join(rel), at).is_ok()
        });
        let hash = copied.then(read).flatten();
        added.iter().for_each(|at| drop(std::fs::remove_file(at)));
        hash
    }

    /// The role, and whatever else the run read from the eval's folder, which `baseline_hash` leaves out. Why: #3363.
    fn eval_files_of(&self, input: &Input, source: &Path, untracked: &[String]) -> std::result::Result<(), String> {
        let recorded = input.manifest.pointer("/fixture/eval_inputs").and_then(Value::as_object);
        let files = match recorded {
            Some(files) => files.iter().map(|(p, h)| (p.clone(), h.as_str().unwrap_or_default().to_string())).collect(),
            None => self.role_files_from_flows(input)?,
        };
        let finder = finder_files(source, untracked);
        let is_the_evals = |path: &str, hash: &str| {
            let browsed = || self.with_added(source, &finder, || self.hash_of(path));
            self.hash_of(path).as_deref() == Some(hash) || browsed().as_deref() == Some(hash)
        };
        match files.iter().find(|(path, hash)| !is_the_evals(path, hash)) {
            None => Ok(()),
            Some((path, _)) => Err(format!(
                "it read {path}, and that was not the eval's at {} (it was changed, or is not in the commit). {AGAIN}",
                self.short
            )),
        }
    }

    /// For a run made before darkmux recorded `eval_inputs`: its dispatch still says which role text it got.
    fn role_files_from_flows(&self, input: &Input) -> std::result::Result<Vec<(String, String)>, String> {
        let unnamed = |r: &DispatchRoleInputs| r.source == RoleInputSource::Unknown;
        if input.roles.is_empty() || input.roles.iter().any(unnamed) {
            let so = match self.dir.join(&self.eval_dir).join("roles").is_dir() {
                true => "so it may not be the eval's",
                false => "and the eval brings no role of its own, so nothing here can show it",
            };
            return Err(format!(
                "nothing says which role text the model got (an older darkmux made it, or its flow records are \
                 gone), {so}. {AGAIN}"
            ));
        }
        if let Some(path) = self.unrecorded_read(input) {
            return Err(format!("it read {path}, and this darkmux recorded no hash of that. {AGAIN}"));
        }
        Ok(input.roles.iter().flat_map(|role| role_files(role, &self.eval_dir)).collect())
    }

    fn unrecorded_read(&self, input: &Input) -> Option<String> {
        let path = fixture_field(&input.manifest, "workload_path")?;
        let doc: Value = serde_json::from_slice(&std::fs::read(self.dir.join(&path)).ok()?).ok()?;
        let named = |key: &str| doc.pointer(&format!("/workload/{key}")).and_then(Value::as_str);
        if named("provider") != Some("coding-task") {
            return None;
        }
        let beside = |rel: &str| format!("{}/{rel}", path.rsplit_once('/').map_or("", |(dir, _)| dir));
        let seed = beside(named("sandboxSeed").unwrap_or("sandbox"));
        named("promptFile").map(beside).or_else(|| self.dir.join(&seed).is_dir().then_some(seed))
    }

    /// As the run hashed it: a folder by its tree, a file by its SHA-256.
    pub(super) fn hash_of(&self, path: &str) -> Option<String> {
        if path.split('/').any(|part| matches!(part, "" | "." | "..")) {
            return None;
        }
        let at = self.dir.join(path);
        match at.is_dir() {
            true => sandbox_hash::hash_sandbox_dir(&at).ok(),
            false => std::fs::read(&at).ok().map(|bytes| sha256::hex(&bytes)),
        }
    }

    /// No hash covers these, so the run's own kept copy has to be the commit's.
    fn unhashed_of(&self, input: &Input) -> std::result::Result<(), String> {
        let sandbox = input.dir.join("sandbox");
        match self.unhashed.iter().find(|f| !same_file(&self.dir.join(f), &sandbox.join(f))) {
            None => Ok(()),
            Some(file) => Err(format!(
                "{file} is in a folder the content hash leaves out, and the run's own copy of it is not the eval's at {}: \
                 the folder was edited before the run, or the model changed it. {AGAIN}",
                self.short
            )),
        }
    }
}

/// Removed with its last holder.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("darkmux-commit-{}-{nanos}-{n}", std::process::id()));
        std::fs::create_dir(&dir).map(|()| Scratch(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const AGAIN: &str = "Run it again from a clean clone of the eval and share that run";

fn role_files(role: &DispatchRoleInputs, eval_dir: &str) -> Vec<(String, String)> {
    let hashes = [role.json_sha256.clone(), role.md_sha256.clone()];
    darkmux_crew::dispatch::role_file_paths(role.source, eval_dir, &role.id).into_iter().flatten().zip(hashes).collect()
}

/// What `lab run` says before it spends anything on runs that could not be shared.
pub(crate) fn unshareable_checkout(source: &Path, eval_dir: &str) -> Option<String> {
    if has_changes(source, &["--", "."])? {
        return Some("the eval's folder has uncommitted changes: runs from it cannot be shared with `darkmux lab submit`".into());
    }
    let untracked = untracked_files(source);
    let finder = finder_files(source, &untracked);
    let held: Vec<String> = untracked.into_iter().filter(|f| is_hashed(f, eval_dir) && !finder.contains(f)).collect();
    (!held.is_empty()).then(|| {
        format!(
            "the eval's folder holds files that git ignores ({}), and the model can read them: runs from it cannot be \
             shared with `darkmux lab submit` until they are moved out",
            listed(&held)
        )
    })
}

/// `submodule` and `sparse` are `None` for an eval without them, and true when they are why the files differ.
fn changed_text(short: &str, submodule: Option<bool>, sparse: Option<bool>) -> String {
    if submodule == Some(true) {
        return "the eval uses git submodules, whose files are not in its commit, so its runs cannot be shared".into();
    }
    if sparse == Some(true) {
        return format!("the eval's folder is a sparse checkout, so files of the eval were missing from it. {AGAIN}");
    }
    let maybe = [
        submodule.map(|_| " The files of the eval's git submodules may have been in it: they are not in the commit."),
        sparse.map(|_| " It is a sparse checkout, so files of the eval may have been missing from it."),
    ];
    format!(
        "the files it started from are not the eval's at {short}. The folder was edited before the run, or was on \
         another commit (name it with --commit <sha>), or held files that git ignores (a log, a build, a .env) and \
         that have changed since.{} {AGAIN}",
        maybe.into_iter().flatten().collect::<String>()
    )
}

/// Git's own entry aside.
fn holds_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|entries| entries.flatten().any(|e| e.file_name() != ".git"))
}

/// Its commit says what ran only when nothing in it was changed.
pub(super) fn refuse_changed_checkout(source: &Path) -> Result<()> {
    match has_changes(source, &[]) {
        Some(false) => Ok(()),
        Some(true) => bail!("the fixture checkout has uncommitted changes; its commit would not say what ran"),
        None if source.is_dir() => bail!("the fixture folder {} is not a git checkout, so no commit says what ran", source.display()),
        None => bail!(
            "the fixture folder {} is gone (moved, renamed or deleted), so its commit cannot be read. Put the checkout back \
             there, then share the run",
            source.display()
        ),
    }
}

/// Apart from the Finder's own files. `None` when `source` is not a git checkout.
fn has_changes(source: &Path, within: &[&str]) -> Option<bool> {
    let args = [&["status", "--porcelain", "-z", "--untracked-files=all"], within].concat();
    let out = HostGit::trusted(source).output(&args).ok().filter(|o| o.status.success())?;
    let changes = nul_separated(&out.stdout);
    let untracked: Vec<String> = changes.iter().filter_map(|c| c.strip_prefix("?? ")).map(str::to_string).collect();
    Some(finder_files(source, &untracked).len() < changes.len())
}

/// In a checkout with no changes these are the files git ignores, and the Finder's.
fn untracked_files(source: &Path) -> Vec<String> {
    let out = HostGit::trusted(source).output(&["ls-files", "-z", "--others"]);
    out.ok().filter(|o| o.status.success()).map(|o| nul_separated(&o.stdout)).unwrap_or_default()
}

/// From a line of `git ls-files -s`: a gitlink's mode is 160000.
fn submodule_path(line: &str) -> Option<String> {
    line.strip_prefix("160000 ")?.split_once('\t').map(|(_, path)| path.to_string())
}

fn nul_separated(raw: &[u8]) -> Vec<String> {
    raw.split(|b| *b == 0).filter(|p| !p.is_empty()).map(|p| String::from_utf8_lossy(p).into_owned()).collect()
}

/// The part of `path` the content hash leaves out, by name at any depth.
fn left_out(path: &str) -> Option<&str> {
    let names = sandbox_hash::default_excludes();
    path.split('/').find(|part| names.contains(part))
}

fn in_eval_dir(path: &str, eval_dir: &str) -> bool {
    path.split('/').next() == Some(eval_dir)
}

fn is_hashed(path: &str, eval_dir: &str) -> bool {
    !in_eval_dir(path, eval_dir) && left_out(path).is_none()
}

/// The clone drops run artifacts at the top of the fixture only; the hash leaves them out at any depth.
fn reaches_unhashed(path: &str, eval_dir: &str) -> bool {
    let top = path.split('/').next().unwrap_or_default();
    !in_eval_dir(path, eval_dir) && !RUN_ARTIFACT_DIRS.contains(&top) && left_out(path).is_some()
}

fn unhashed_note(ignored: &[String], eval_dir: &str) -> Option<String> {
    let names: BTreeSet<&str> = ignored.iter().filter(|f| reaches_unhashed(f, eval_dir)).filter_map(|f| left_out(f)).collect();
    (!names.is_empty()).then(|| {
        format!(
            "the eval's folder holds {}, which git ignores and the content check does not cover: check that nothing in it was edited",
            names.into_iter().collect::<Vec<_>>().join(", ")
        )
    })
}

fn finder_files(root: &Path, files: &[String]) -> Vec<String> {
    let is_finder = |f: &String| {
        f.rsplit('/').next() == Some(".DS_Store")
            && std::fs::read(root.join(f)).is_ok_and(|raw| sandbox_hash::is_finder_file(".DS_Store", &raw))
    };
    files.iter().filter(|f| is_finder(f)).cloned().collect()
}

fn listed(files: &[String]) -> String {
    let shown = files.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
    match files.len().saturating_sub(3) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::read_link(a), std::fs::read_link(b)) {
        (Ok(x), Ok(y)) => x == y,
        (Err(_), Err(_)) => std::fs::read(a).ok().is_some_and(|x| std::fs::read(b).is_ok_and(|y| x == y)),
        _ => false,
    }
}

#[cfg(test)]
#[path = "content_tests.rs"]
mod tests;
