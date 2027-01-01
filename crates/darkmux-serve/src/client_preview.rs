//! Live previews from a `.darkmux/preview.json` recipe, in the selected sandbox. Design, trust and what a preview
//! can reach: DESIGN.md, "Client previews run in their own container". Why: #3456, #3112, #3451.

use crate::client_wire::{GitBusy, PreviewStage, PreviewState};

#[cfg(unix)]
#[path = "client_preview_at.rs"]
pub(crate) mod at;
use darkmux_sandbox::{Access, BackendKind, DockerBackend, Limits, Mount, Network, SandboxBackend, SandboxHandle, SandboxPolicy};

#[path = "client_preview_on_host.rs"]
mod on_host;
pub use darkmux_sandbox::toolchain::Toolchain;
pub use on_host::OnHost;
use darkmux_types::data_version::PREVIEW_RECIPE_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Why: #3585.
pub(crate) const CLEANING_DIR: &str = ".darkmux-moved-aside";
/// A folder of that name without it, which darkmux did not make, is never moved into or deleted from. Why: #3585.
pub(crate) const CLEANING_MARKER: &str = ".darkmux-made-this-folder";

pub const RECIPE_PATH: &str = ".darkmux/preview.json";
pub const MAX_RECIPE_BYTES: u64 = 16 * 1024;

/// A `.darkmux/preview.json`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, schemars::JsonSchema)]
pub struct Recipe {
    /// The recipe format's version; one newer than this darkmux reads is
    /// refused.
    pub schema_version: String,
    pub command: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<Ready>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<Install>,
    #[serde(default)]
    pub env_from_source: Vec<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, schemars::JsonSchema)]
pub struct Ready {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, schemars::JsonSchema)]
pub struct Install {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unless_exists: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeRefusal {
    NotFound(String),
    Symlink(String),
    TooLarge(String),
    Invalid(String),
    Unreadable(String),
}

impl RecipeRefusal {
    pub fn message(&self) -> &str {
        match self {
            RecipeRefusal::NotFound(m)
            | RecipeRefusal::Symlink(m)
            | RecipeRefusal::TooLarge(m)
            | RecipeRefusal::Invalid(m)
            | RecipeRefusal::Unreadable(m) => m,
        }
    }
}

/// A symlinked `.darkmux` or `preview.json` is refused; the file is opened without following a link. Why: #3451.
pub fn read_recipe_text(checkout: &Path) -> Result<String, RecipeRefusal> {
    let file = checkout.join(RECIPE_PATH);
    for p in [&checkout.join(".darkmux"), &file] {
        exists_unlinked(p, checkout)?;
    }
    let text = read_capped(&file)?;
    if text.len() as u64 > MAX_RECIPE_BYTES {
        return Err(RecipeRefusal::TooLarge(format!(
            "{RECIPE_PATH} is larger than {MAX_RECIPE_BYTES} bytes"
        )));
    }
    Ok(text)
}

fn exists_unlinked(p: &Path, checkout: &Path) -> Result<(), RecipeRefusal> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => Err(RecipeRefusal::Symlink(format!(
            "{} is a symlink; refusing",
            p.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(RecipeRefusal::NotFound(
            format!("no {RECIPE_PATH} in {}", checkout.display()),
        )),
        Err(e) => Err(RecipeRefusal::Unreadable(format!(
            "reading {}: {e}",
            p.display()
        ))),
    }
}

/// One byte past the cap at most, so an oversized file is told apart.
fn read_capped(file: &Path) -> Result<String, RecipeRefusal> {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // `O_NONBLOCK`, so a FIFO never waits for a writer before it is refused. Why: #3788.
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut text = String::new();
    opts.open(file)
        .and_then(|f| {
            if !f.metadata()?.is_file() {
                return Err(std::io::Error::other("not a file"));
            }
            f.take(MAX_RECIPE_BYTES + 1).read_to_string(&mut text)
        })
        .map_err(|e| RecipeRefusal::Unreadable(format!("reading {}: {e}", file.display())))?;
    Ok(text)
}

fn check_version(doc: &serde_json::Value) -> Result<(), RecipeRefusal> {
    if let Some(v) = darkmux_types::data_version::newer(doc, PREVIEW_RECIPE_SCHEMA_VERSION) {
        return Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH}: {}",
            darkmux_types::data_version::newer_refusal(
                "preview recipe",
                &v,
                PREVIEW_RECIPE_SCHEMA_VERSION
            )
        )));
    }
    match doc.get("schema_version").and_then(serde_json::Value::as_str) {
        Some(PREVIEW_RECIPE_SCHEMA_VERSION | "1.0") => Ok(()),
        other => Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH}: `schema_version` {} is not one this darkmux reads (write \"{PREVIEW_RECIPE_SCHEMA_VERSION}\")",
            other.map_or_else(|| "is missing; it".to_string(), |v| format!("\"{v}\""))
        ))),
    }
}

fn check_recipe_paths(recipe: &Recipe) -> Result<(), RecipeRefusal> {
    let unless = recipe
        .install
        .as_ref()
        .and_then(|i| i.unless_exists.as_ref());
    let named = recipe
        .env_from_source
        .iter()
        .map(|f| ("env_from_source", f))
        .chain(unless.map(|u| ("install.unless_exists", u)));
    for (key, p) in named {
        if !plain_relative(p) {
            return Err(RecipeRefusal::Invalid(format!(
                "{key}: {p:?} must be a plain relative path (no `..`, and no trailing `/` or `.`)"
            )));
        }
    }
    Ok(())
}

/// Contract 7: an unknown key is refused naming the closest valid one.
pub fn parse_recipe(text: &str) -> Result<Recipe, RecipeRefusal> {
    let doc: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| RecipeRefusal::Invalid(format!("{RECIPE_PATH} is not JSON: {e}")))?;
    if !doc.is_object() {
        return Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH} is not a JSON object"
        )));
    }
    check_version(&doc)?;
    // `doc` holds only the last copy of a key written twice.
    if let Some(lines) = darkmux_types::user_files::duplicate_refusal(text) {
        return Err(RecipeRefusal::Invalid(format!("{RECIPE_PATH}: {lines}")));
    }
    let issues = darkmux_types::user_files::key_issues::<Recipe>(
        &doc,
        &darkmux_types::user_files::no_retired,
    );
    if !issues.is_empty() {
        let lines: Vec<String> = issues.iter().map(ToString::to_string).collect();
        return Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH}: {}",
            lines.join("; ")
        )));
    }
    let recipe: Recipe = serde_json::from_value(doc).map_err(|e| {
        RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH}: {}",
            darkmux_types::user_files::load_error(&e)
        ))
    })?;
    check_recipe_paths(&recipe)?;
    check_env_names(&recipe)?;
    Ok(recipe)
}

/// It reaches the container as `-e KEY=value`. Why: #3456.
fn check_env_names(recipe: &Recipe) -> Result<(), RecipeRefusal> {
    let is_name = |k: &str| {
        k.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let mut keys: Vec<&String> = recipe.env.keys().collect();
    keys.sort();
    match keys.into_iter().find(|k| !is_name(k)) {
        Some(bad) => Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH}: env: {bad:?} is not a variable name (letters, digits and `_`, not starting with a digit)"
        ))),
        None => Ok(()),
    }
}

pub fn load_recipe(checkout: &Path) -> Result<Recipe, RecipeRefusal> {
    parse_recipe(&read_recipe_text(checkout)?)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecipeSource {
    /// Why: #3451.
    Checkout(PathBuf),
    /// Never from the work tree: a later commit (a run's) never changes what is trusted. Why: #3460.
    TemplateCommit { git_dir: PathBuf, commit: String },
    /// With no recorded `commit`, only an approved recipe runs; a run's commit or edit changes neither. Why: #3571.
    ClonedCommit { git_dir: PathBuf, commit: Option<String>, approved: Option<String> },
}

impl RecipeSource {
    /// A template project has no checkout to copy `env_from_source` files from. Why: #3460.
    pub fn load(&self) -> Result<Recipe, RecipeRefusal> {
        match self {
            RecipeSource::Checkout(checkout) => load_recipe(checkout),
            RecipeSource::TemplateCommit { git_dir, commit } => {
                without_checkout_files(parse_recipe(&read_recipe_at_commit(git_dir, commit)?)?, "a project made from a template", "the template's recipe")
            }
            RecipeSource::ClonedCommit { git_dir, commit, approved } => {
                let text = match (cloned_recipe_text(git_dir, commit.as_deref()), approved) {
                    (Err(RecipeRefusal::NotFound(_)), Some(approved)) => approved.clone(),
                    (read, _) => read?,
                };
                without_checkout_files(parse_recipe(&text)?, "a clone", "the recipe")
            }
        }
    }

    pub fn checkout(&self) -> Option<&Path> {
        match self {
            RecipeSource::Checkout(c) => Some(c),
            RecipeSource::TemplateCommit { .. } | RecipeSource::ClonedCommit { .. } => None,
        }
    }
}

/// Why: #3571.
fn cloned_recipe_text(git_dir: &Path, commit: Option<&str>) -> Result<String, RecipeRefusal> {
    match commit {
        Some(commit) => read_recipe_at_commit(git_dir, commit),
        None => Err(RecipeRefusal::NotFound(format!("no commit recorded for this clone, so no {RECIPE_PATH} in one"))),
    }
}

fn without_checkout_files(recipe: Recipe, what: &str, whose: &str) -> Result<Recipe, RecipeRefusal> {
    if recipe.env_from_source.is_empty() {
        return Ok(recipe);
    }
    Err(RecipeRefusal::Invalid(format!(
        "{RECIPE_PATH}: `env_from_source` names files to copy from a checkout of yours, and {what} has \
         none; remove `env_from_source` from {whose}"
    )))
}

/// A regular file, not under a symlinked `.darkmux`, within [`MAX_RECIPE_BYTES`]. Why: #3460.
pub fn read_recipe_at_commit(git_dir: &Path, commit: &str) -> Result<String, RecipeRefusal> {
    if !crate::client_workspace::is_commit_sha(commit) {
        return Err(RecipeRefusal::Invalid(format!(
            "{commit:?} is not a full commit SHA; refusing the recipe"
        )));
    }
    let git = darkmux_types::host_git::HostGit::held_git_dir(git_dir);
    // Git does not check a loose object's hash when it reads it; replace refs are off in every `HostGit` call.
    // Why: #3460.
    let root = verified_root_tree(&git, commit)?;
    // One verified tree at a time, so a forged folder never makes a recipe read as missing. Why: #3573.
    let top = git_stdout(&git, &["ls-tree", "-l", &root, "--", ".darkmux"])?;
    let folder = recipe_folder_entry(&top, commit)?;
    verified_object(&git, "tree", &folder)?;
    let inside = git_stdout(&git, &["ls-tree", "-l", &folder, "--", RECIPE_FILE])?;
    let blob = recipe_file_entry(&inside, commit)?;
    // The size was checked on the tree entry, before reading the blob.
    String::from_utf8(verified_object(&git, "blob", &blob)?)
        .map_err(|_| RecipeRefusal::Invalid(format!("{RECIPE_PATH} at {commit} is not UTF-8")))
}

fn verified_root_tree(git: &darkmux_types::host_git::HostGit, commit: &str) -> Result<String, RecipeRefusal> {
    let commit_body = verified_object(git, "commit", commit)?;
    let root = String::from_utf8_lossy(&commit_body)
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("tree "))
        .map(str::to_string)
        .ok_or_else(|| RecipeRefusal::Invalid(format!("commit {commit} names no tree")))?;
    verified_object(git, "tree", &root)?;
    Ok(root)
}

fn git_stdout(
    git: &darkmux_types::host_git::HostGit,
    args: &[&str],
) -> Result<String, RecipeRefusal> {
    let out = git
        .output(args)
        .map_err(|e| RecipeRefusal::Unreadable(format!("reading the recipe: {e}")))?;
    if !out.status.success() {
        return Err(RecipeRefusal::Unreadable(format!(
            "reading the recipe: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// Refused unless its content hashes back to `oid` (the repository's own hash, no filters). Why: #3460.
fn verified_object(
    git: &darkmux_types::host_git::HostGit,
    kind: &str,
    oid: &str,
) -> Result<Vec<u8>, RecipeRefusal> {
    use std::io::Write;
    let unreadable = |e: String| RecipeRefusal::Unreadable(format!("reading {kind} {oid}: {e}"));
    let read = git
        .output(&["cat-file", kind, oid])
        .map_err(|e| unreadable(e.to_string()))?;
    if !read.status.success() {
        return Err(unreadable(
            String::from_utf8_lossy(&read.stderr).trim().to_string(),
        ));
    }
    let mut hash = git
        .command(&["hash-object", "-t", kind, "--no-filters", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| unreadable(e.to_string()))?;
    if let Some(mut stdin) = hash.stdin.take() {
        stdin
            .write_all(&read.stdout)
            .map_err(|e| unreadable(e.to_string()))?;
    }
    let hashed = hash
        .wait_with_output()
        .map_err(|e| unreadable(e.to_string()))?;
    if String::from_utf8_lossy(&hashed.stdout).trim() != oid {
        return Err(RecipeRefusal::Invalid(format!(
            "{kind} {oid} in the repository darkmux holds does not match its content; refusing its recipe"
        )));
    }
    Ok(read.stdout)
}

const RECIPE_FILE: &str = "preview.json";

/// A folder, never a symlink; none (or not a folder) is no recipe. Why: #3460.
fn recipe_folder_entry(listed: &str, commit: &str) -> Result<String, RecipeRefusal> {
    let not_found = || RecipeRefusal::NotFound(format!("no {RECIPE_PATH} in commit {commit}"));
    let entry = listed.lines().filter_map(ls_tree_entry).find(|e| e.path == ".darkmux").ok_or_else(not_found)?;
    match entry.mode {
        "120000" => Err(RecipeRefusal::Symlink(format!(".darkmux is a symlink in commit {commit}; refusing"))),
        "040000" => Ok(entry.oid.to_string()),
        _ => Err(not_found()),
    }
}

/// Why: #3460.
fn recipe_file_entry(listed: &str, commit: &str) -> Result<String, RecipeRefusal> {
    let entry = listed
        .lines()
        .filter_map(ls_tree_entry)
        .find(|e| e.path == RECIPE_FILE)
        .ok_or_else(|| RecipeRefusal::NotFound(format!("no {RECIPE_PATH} in commit {commit}")))?;
    if entry.mode == "120000" {
        return Err(RecipeRefusal::Symlink(format!("{RECIPE_PATH} is a symlink in commit {commit}; refusing")));
    }
    check_recipe_blob(entry.mode, entry.size, commit)?;
    Ok(entry.oid.to_string())
}

struct LsTreeEntry<'a> {
    mode: &'a str,
    oid: &'a str,
    size: &'a str,
    path: &'a str,
}

fn ls_tree_entry(line: &str) -> Option<LsTreeEntry<'_>> {
    let (meta, path) = line.split_once('\t')?;
    let fields: Vec<&str> = meta.split_whitespace().collect();
    Some(LsTreeEntry {
        mode: fields.first()?,
        oid: fields.get(2)?,
        size: fields.get(3).copied().unwrap_or("-"),
        path,
    })
}

fn check_recipe_blob(mode: &str, size: &str, commit: &str) -> Result<(), RecipeRefusal> {
    if mode != "100644" && mode != "100755" {
        return Err(RecipeRefusal::Invalid(format!(
            "{RECIPE_PATH} in commit {commit} is not a regular file"
        )));
    }
    match size.parse::<u64>() {
        Ok(n) if n <= MAX_RECIPE_BYTES => Ok(()),
        _ => Err(RecipeRefusal::TooLarge(format!(
            "{RECIPE_PATH} is larger than {MAX_RECIPE_BYTES} bytes"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Installing,
    Starting,
    Ready,
    Failed(String),
    Stopped,
}

impl Status {
    fn word(&self) -> &'static str {
        match self {
            Status::Installing => "installing",
            Status::Starting => "starting",
            Status::Ready => "ready",
            Status::Failed(_) => "failed",
            Status::Stopped => "stopped",
        }
    }
    fn live(&self) -> bool {
        matches!(self, Status::Installing | Status::Starting | Status::Ready)
    }
}

struct Entry {
    /// A restart, even on the same ports, is another run, so a preview session ends with it. Why: #3560.
    run: String,
    /// The pairings that asked for this run: it ends with the last of them. Why: #3789.
    started_by: HashSet<String>,
    port: u16,
    hmr_port: u16,
    status: Status,
    /// A stop removes it in the backend it started in, whatever is selected by then. Why: #3112.
    containers: Arc<dyn PreviewContainers>,
    container: Option<String>,
    heartbeat: Option<PathBuf>,
    log: PathBuf,
    last_asked: u64,
    /// Why: #3561.
    stage: Option<PreviewStage>,
    /// Kept until the dev server starts or the preview ends. Why: #3787.
    installing: Option<InstallHold>,
    /// Why: #3787.
    busy: Option<GitBusy>,
}

/// While it lives, nothing else changes the work copy. Why: #3787.
pub type InstallHold = Box<dyn Send>;

/// How a preview gets its work copy to itself for an install. Why: #3787.
pub enum CopyLock {
    /// A clean start has it from the moment it is asked for.
    Held(InstallHold),
    /// Asked once an install turns out to be due.
    WhenDue(TakeCopy),
}

pub type TakeCopy = Box<dyn FnOnce() -> Result<InstallHold, NotYours> + Send>;

/// `busy` is what holds the work copy, when something does. Why: #3787.
pub struct NotYours {
    pub why: String,
    pub busy: Option<GitBusy>,
}

impl CopyLock {
    fn split(self) -> (Option<InstallHold>, TakeCopy) {
        match self {
            CopyLock::Held(hold) => (Some(hold), Box::new(|| Err(NotYours { why: "its hold on this work copy is gone".to_string(), busy: None }))),
            CopyLock::WhenDue(take) => (None, take),
        }
    }
}

/// What a stopped preview leaves to clear, the copy let go only once nothing runs in it. Why: #3787.
struct Ended {
    container: Option<String>,
    containers: Arc<dyn PreviewContainers>,
    installing: Option<InstallHold>,
}

impl Ended {
    fn mark(e: &mut Entry) -> Ended {
        e.status = Status::Stopped;
        Ended { container: e.container.take(), containers: e.containers.clone(), installing: e.installing.take() }
    }

    fn clear(self) {
        if let Some(container) = &self.container {
            self.containers.remove(container);
        }
        drop(self.installing);
    }
}

/// The copy is let go however the preview's thread ends, a panic included. Why: #3787.
struct LetGo(Arc<Mutex<Entry>>);

impl Drop for LetGo {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).installing = None;
    }
}

/// Why: #3560.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Serving {
    pub run: String,
    pub port: u16,
}

/// A wall clock, not `Instant`, so time a Mac spends asleep counts as idle. Why: #3459.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

type Entries = HashMap<String, Arc<Mutex<Entry>>>;

pub(crate) type Loader = Arc<dyn Fn(&RecipeSource) -> Result<Recipe, RecipeRefusal> + Send + Sync>;

type LoadingStarts = Mutex<Vec<(String, Arc<std::sync::atomic::AtomicBool>)>>;

/// One start between its two looks at the entries, so a stop in that window finds it. Why: #3788.
struct Loading<'a> {
    starts: &'a LoadingStarts,
    stopped: Arc<std::sync::atomic::AtomicBool>,
}

impl<'a> Loading<'a> {
    fn begin(starts: &'a LoadingStarts, name: &str) -> Self {
        let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        starts.lock().unwrap().push((name.to_string(), stopped.clone()));
        Loading { starts, stopped }
    }

    /// Whether any start of `name` was loading.
    fn stop(starts: &LoadingStarts, name: &str) -> bool {
        let starts = starts.lock().unwrap();
        let named = starts.iter().filter(|(n, _)| n == name);
        named.map(|(_, stopped)| stopped.store(true, std::sync::atomic::Ordering::SeqCst)).count() > 0
    }

    fn stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        let mut starts = self.starts.lock().unwrap_or_else(|e| e.into_inner());
        starts.retain(|(_, stopped)| !Arc::ptr_eq(stopped, &self.stopped));
    }
}

pub struct Previews {
    dir: PathBuf,
    containers: Arc<dyn PreviewContainers>,
    /// Why: #3112.
    backends: Vec<(BackendKind, Arc<dyn PreviewContainers>)>,
    exposure_every: Duration,
    entries: Mutex<Entries>,
    /// Starts reading their recipe; a start joins and a stop looks while holding `entries`. Why: #3788.
    loading: LoadingStarts,
    loader: Loader,
    clock: Clock,
    ports: Arc<dyn Fn() -> Result<u16, String> + Send + Sync>,
    /// No preview starts after it, and the background deletes give up. Why: #3496, #3585.
    stopping: Arc<std::sync::atomic::AtomicBool>,
    ready_within: Duration,
    look_every: Duration,
    /// Why: #3585.
    cleanings: Arc<Cleanings>,
    say: Say,
}

pub(crate) type Say = Arc<dyn Fn(String) + Send + Sync>;

pub(crate) type Remover = Arc<dyn Fn(&Path, &str, &dyn Fn() -> bool) -> Result<(), String> + Send + Sync>;

/// Why: #3585.
struct Cleanings {
    remover: Remover,
    running: Mutex<usize>,
    ended: std::sync::Condvar,
}

impl Cleanings {
    fn new(remover: Remover) -> Self {
        Cleanings { remover, running: Mutex::new(0), ended: std::sync::Condvar::new() }
    }
}

/// Counted ended when dropped, a panic included. Why: #3585.
struct Deleting(Arc<Cleanings>);

impl Drop for Deleting {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.ended.notify_all();
    }
}

/// Why: #3585.
fn default_remover() -> Remover {
    Arc::new(|root: &Path, rel: &str, go_on: &dyn Fn() -> bool| {
        #[cfg(unix)]
        return at::remove_while(root, rel, go_on).map_err(|e| format!("deleting {}: {e}", root.join(rel).display()));
        #[cfg(not(unix))]
        {
            let _ = go_on;
            remove_by_path(&root.join(rel))
        }
    })
}

fn undeleted_line(path: &Path, why: &str) -> String {
    format!(
        "darkmux client serve: could not delete {}, which a clean preview start moved aside: {why}; \
         client serve tries again when it next starts",
        path.display()
    )
}

fn aside_name(workspace: &str) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{workspace}-{}-{nanos}-{n}", std::process::id())
}

/// A trailing `/` or `/.` makes the filesystem follow a symlink at the last name. Why: #3496.
pub fn plain_relative(p: &str) -> bool {
    !p.is_empty()
        && !Path::new(p).is_absolute()
        && p.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

fn free_port() -> Result<u16, String> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("finding a free port: {e}"))
}

fn substitute(value: &str, port: u16, hmr: u16) -> String {
    value
        .replace("{port}", &port.to_string())
        .replace("{hmrPort}", &hmr.to_string())
}

fn http_ok(port: u16, path: &str) -> bool {
    use std::io::{Read, Write};
    let Ok(mut s) = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    ) else {
        return false;
    };
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let req = format!("GET {path} HTTP/1.0\r\nHost: 127.0.0.1:{port}\r\n\r\n");
    if s.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut head = [0u8; 16];
    let n = s.read(&mut head).unwrap_or(0);
    let line = String::from_utf8_lossy(&head[..n]);
    line.starts_with("HTTP/") && matches!(line.as_bytes().get(9), Some(b'2') | Some(b'3'))
}

fn tail(log: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

// ─── The preview container ──────────────────────────────────────────────

/// Contract 4: darkmux removes only containers it names this way.
pub use darkmux_crew::orphan_reaper::PREVIEW_CONTAINER_PREFIX;

pub const WORKSPACE_AT: &str = "/workspace";

pub const WORKSPACE_LABEL: &str = "darkmux.preview.workspace";

/// Change events do not cross a Docker Desktop bind mount reliably; Vite needs `server.watch.usePolling`.
/// Why: #3456.
pub const POLLING_ENV: &[(&str, &str)] = &[
    ("CHOKIDAR_USEPOLLING", "true"),
    ("WATCHPACK_POLLING", "true"),
];

/// Without it, its exit is Docker's (no image, a bad mount), not the recipe's. Why: #3456.
const STARTED_LINE: &str = "darkmux-preview: container started";
const ON_HOST_STARTED_LINE: &str = "darkmux-preview: sandbox started";

fn started_line(kind: BackendKind) -> &'static str {
    if kind.on_host() {
        ON_HOST_STARTED_LINE
    } else {
        STARTED_LINE
    }
}
const SERVING_LINE: &str = "darkmux-preview: starting the dev server";
const INSTALL_FAILED_LINE: &str = "darkmux-preview: install exited with";
const STALE_LINE: &str =
    "darkmux-preview: darkmux stopped answering (its heartbeat is stale); stopping";

/// Counts looks, never compares the mtime with the clock, which Docker Desktop resyncs after the Mac sleeps.
/// Why: #3456.
pub const HEARTBEAT_AT: &str = "/darkmux-heartbeat";
pub const HEARTBEAT_FILE: &str = "alive";
pub const BEAT_EVERY: Duration = Duration::from_secs(30);
/// Twelve looks 10 s apart: two minutes of running time.
pub const HEARTBEAT_MISSED_LOOKS: u32 = 12;
const HEARTBEAT_CHECK_SECS: &str = "10";
/// A dev server that ignores TERM still ends. Why: #3496.
const STALE_KILL_GRACE_SECS: &str = "5";

/// One `netstat` per port, measured at about 9 ms wall each (0.85% of a core every 2 s); an exposed bind is
/// reachable for at most about 2 s. Why: #3559, #3916.
pub const EXPOSURE_CHECK_EVERY: Duration = Duration::from_secs(2);

const LOOK_EVERY: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, PartialEq, Eq)]
struct Watch {
    file: String,
    missed: u32,
    every: String,
    grace: String,
}

impl Watch {
    fn production_at(folder: &str) -> Self {
        Watch {
            file: format!("{folder}/{HEARTBEAT_FILE}"),
            missed: HEARTBEAT_MISSED_LOOKS,
            every: HEARTBEAT_CHECK_SECS.to_string(),
            grace: STALE_KILL_GRACE_SECS.to_string(),
        }
    }
}

/// `env` is the whole environment: nothing of `client serve`'s own. Why: #3456.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerSpec {
    pub name: String,
    pub backend: BackendKind,
    pub image: String,
    /// The only host path the container can write. Why: #3456.
    pub workspace: PathBuf,
    pub heartbeat: PathBuf,
    /// Each published on 127.0.0.1 only, at the same number inside. Why: #3456.
    pub ports: [u16; 2],
    pub user: Option<String>,
    pub labels: Vec<String>,
    pub env: Vec<(String, String)>,
    pub script: String,
    /// A program that inspects its stdout must be able to see its log. Why: #3112.
    pub read_only: Vec<PathBuf>,
}

/// The dispatch container's hardening, the workspace its only writable mount, its two ports on loopback only,
/// and exactly `spec.env`; the default network, since an install fetches packages. Why: #3456, #3112.
pub fn preview_policy(spec: &ContainerSpec) -> SandboxPolicy {
    use darkmux_crew::dispatch_internal::DOCKER_PIDS_LIMIT;
    let mount = |host: &Path, at: &str, access| Mount {
        host: host.to_path_buf(),
        at: at.to_string(),
        access,
    };
    let workspace = mount(&spec.workspace, WORKSPACE_AT, Access::ReadWrite);
    let workdir = darkmux_sandbox::backend_of(spec.backend).place(&workspace);
    let read_only = spec.read_only.iter().map(|p| mount(p, &p.display().to_string(), Access::ReadOnly));
    let home = spec.user.iter().map(|_| ("HOME".to_string(), "/tmp".to_string()));
    SandboxPolicy {
        name: spec.name.clone(),
        image: spec.image.clone(),
        network: Network::Default,
        limits: Limits {
            // Why: #3112.
            memory: Some(darkmux_types::config_access::sandbox_memory()),
            pids: Some(DOCKER_PIDS_LIMIT),
        },
        labels: spec
            .labels
            .iter()
            .map(|l| {
                let (k, v) = l.split_once('=').unwrap_or((l, ""));
                (k.to_string(), v.to_string())
            })
            .collect(),
        mounts: [workspace, mount(&spec.heartbeat, HEARTBEAT_AT, Access::ReadOnly)].into_iter().chain(read_only).collect(),
        ports: spec.ports.to_vec(),
        stdin: false,
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        host_alias: None,
        user: spec.user.clone(),
        env: home.chain(spec.env.iter().cloned()).collect(),
        workdir: Some(workdir),
        // The runtime image's own entrypoint never wraps the script; on the host there is no image. Why: #3112.
        entrypoint: Some(if spec.backend.on_host() { "/bin/sh" } else { "sh" }.to_string()),
        command: vec!["-c".to_string(), spec.script.clone()],
        // A preview gets no lab runtime; only a declared one (PostgreSQL) runs a server. Why: #3834.
        local_server: false,
    }
}

/// Created first and started after, so a stop at any moment finds it by name. Why: #3456.
pub fn docker_create_args(spec: &ContainerSpec) -> Vec<String> {
    let (cmd, _) = DockerBackend.create(&preview_policy(spec));
    cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
}

/// A preview stays in the backend it started in, whatever `runtime.sandbox` says later. Why: #3112.
fn handle(name: &str) -> SandboxHandle {
    SandboxHandle {
        backend: BackendKind::Docker,
        id: name.to_string(),
    }
}

/// `--init`'s PID 1 exits when the script does; the install's own `exit` ends only its subshell. Why: #3456.
fn container_script(recipe: &Recipe, install_due: bool, watch: &Watch) -> String {
    let mut script = format!("echo '{STARTED_LINE}'\n{}", watchdog(watch));
    script.push_str("(\n");
    if let (true, Some(install)) = (install_due, &recipe.install) {
        script.push_str(&format!(
            "(\n{}\n) || {{ s=$?; echo \"{INSTALL_FAILED_LINE} $s\"; exit $s; }}\n",
            install.command
        ));
    }
    script.push_str(&format!("echo '{SERVING_LINE}'\n{}\n)\n", recipe.command));
    script
}

/// TERM, then KILL after `watch.grace`. Workspace code can kill this loop; the reaper then removes it at
/// the next `client serve` start. Why: #3456, #3496.
fn watchdog(watch: &Watch) -> String {
    format!(
        "( last=''; same=0; while kill -0 $$ 2>/dev/null && sleep {every}; do \
         seen=$(stat -c %Y {file} 2>/dev/null || stat -f %m {file} 2>/dev/null || echo gone); \
         if [ \"$seen\" = \"$last\" ]; then same=$((same + 1)); else same=0; last=$seen; fi; \
         if [ $same -ge {missed} ]; then echo '{STALE_LINE}'; kill -TERM $$; \
         sleep {grace}; kill -KILL $$ 2>/dev/null; exit 0; fi; \
         done ) &\n",
        every = watch.every,
        // Why: #3846.
        file = darkmux_sandbox::sh_quote(&watch.file),
        missed = watch.missed,
        grace = watch.grace,
    )
}

/// The port variables come last: the recipe cannot override them. Why: #3456.
#[cfg(test)]
fn container_env(recipe: &Recipe, port: u16, hmr_port: u16) -> Vec<(String, String)> {
    container_env_for(recipe, port, hmr_port, BackendKind::Docker, None)
}

/// A sandbox on the host publishes nothing and cannot hold a bind to the loopback itself. Why: #3559.
fn dev_server_host(kind: BackendKind) -> &'static str {
    if kind.on_host() {
        "127.0.0.1"
    } else {
        "0.0.0.0"
    }
}

/// On the host an every-address value is given as the loopback, so a recipe written for Docker runs unchanged.
/// Why: #3112.
fn env_value(value: &str, port: u16, hmr_port: u16, kind: BackendKind, has_host: bool) -> String {
    let host = dev_server_host(kind);
    if kind.on_host() && matches!(value, "0.0.0.0" | "::" | "[::]") {
        return host.to_string();
    }
    let filled = substitute(value, port, hmr_port);
    if has_host {
        filled.replace("{host}", host)
    } else {
        filled
    }
}

fn container_env_for(recipe: &Recipe, port: u16, hmr_port: u16, kind: BackendKind, path: Option<&str>) -> Vec<(String, String)> {
    let mut recipe_env: Vec<(&String, &String)> = recipe.env.iter().collect();
    recipe_env.sort();
    // `{host}` is the dev server's address from recipe 1.1 on. Why: #3112.
    let has_host = recipe.schema_version != "1.0";
    path.map(|p| ("PATH".to_string(), p.to_string()))
        .into_iter()
        .chain(POLLING_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())))
        .chain(
            recipe_env
                .into_iter()
                .map(|(k, v)| (k.clone(), env_value(v, port, hmr_port, kind, has_host))),
        )
        .chain([
            ("DARKMUX_PREVIEW_PORT".to_string(), port.to_string()),
            ("DARKMUX_PREVIEW_HMR_PORT".to_string(), hmr_port.to_string()),
        ])
        .collect()
}

/// A seam so the preview lifecycle is testable without Docker or Seatbelt.
pub trait PreviewContainers: Send + Sync {
    /// Why: #3112.
    fn kind(&self) -> BackendKind {
        BackendKind::Docker
    }
    /// Why: #3112, #3561.
    fn toolchain(&self, recipe: &Recipe, workdir: &Path, stage: &dyn Fn(Option<PreviewStage>)) -> Result<Toolchain, String> {
        let _ = (recipe, workdir, stage);
        Ok(Toolchain::default())
    }
    fn image_and_user(&self) -> Result<(String, Option<String>), String>;
    fn host_labels(&self) -> Vec<String>;
    /// Returns once the container exists, so a stop from then on finds it by name. Why: #3456.
    fn create(&self, spec: &ContainerSpec) -> Result<(), String>;
    fn start(&self, name: &str, log: &Path) -> Result<std::process::Child, String>;
    fn listeners(&self, name: &str) -> Option<String>;
    /// Why: #3112.
    fn not_ready_reason(&self, name: &str, port: u16) -> String {
        not_ready_reason(port, self.listeners(name).as_deref())
    }
    /// Seatbelt holds a host preview to its ports but not to the loopback; a container has nothing to watch.
    /// Why: #3559.
    fn exposed(&self, ports: [u16; 2]) -> Result<Vec<(u16, darkmux_platform::PortListener)>, String> {
        let _ = ports;
        Ok(Vec::new())
    }
    fn remove(&self, name: &str);
    fn reap_orphans(&self) -> Vec<String>;
}

pub struct Docker {
    pub image: Option<String>,
}

const DOCKER_CALL_BOUND: Duration = Duration::from_secs(30);
const DOCKER_CREATE_BOUND: Duration = Duration::from_secs(120);

impl Docker {
    fn create_within(&self, spec: &ContainerSpec, bound: Duration) -> Result<(), String> {
        let (cmd, made) = DockerBackend.create(&preview_policy(spec));
        let ran = darkmux_crew::bounded_command::run_bounded(cmd, bound);
        settle_create(ran, "docker create", &made, || self.remove(&spec.name))
    }
}

/// A create that failed or was cut short may leave a sandbox holding the preview's environment, so it is removed,
/// unless another sandbox holds the name. Why: #3971.
fn settle_create(ran: darkmux_crew::bounded_command::Bounded, making: &str, made: &SandboxHandle, remove: impl FnOnce()) -> Result<(), String> {
    use darkmux_crew::bounded_command::Bounded;
    let (taken, why) = match ran {
        Bounded::Finished { success: true, .. } => return Ok(()),
        Bounded::Finished { stderr, .. } => {
            let said = String::from_utf8_lossy(&stderr);
            (darkmux_sandbox::says_name_taken(made, &said), format!("{making}: {}", said.trim()))
        }
        other => (false, format!("{making} did not finish: {other:?}")),
    };
    if !taken {
        remove();
    }
    Err(why)
}

impl PreviewContainers for Docker {
    fn image_and_user(&self) -> Result<(String, Option<String>), String> {
        let image = match &self.image {
            Some(image) => image.clone(),
            None => darkmux_crew::dispatch_internal::resolved_runtime_image()
                .map_err(|e| format!("{e:#}"))?,
        };
        let user = darkmux_crew::dispatch_internal::runtime_container_user()
            .map_err(|e| format!("{e:#}"))?;
        Ok((image, user))
    }

    fn host_labels(&self) -> Vec<String> {
        darkmux_crew::orphan_reaper::HostIdentity::this_process()
            .map(|h| darkmux_crew::orphan_reaper::host_labels(&h))
            .unwrap_or_default()
    }

    fn create(&self, spec: &ContainerSpec) -> Result<(), String> {
        self.create_within(spec, DOCKER_CREATE_BOUND)
    }

    fn listeners(&self, name: &str) -> Option<String> {
        use darkmux_crew::bounded_command::{run_bounded, Bounded};
        let cmd = DockerBackend::exec(&handle(name), &["cat", "/proc/net/tcp", "/proc/net/tcp6"]);
        match run_bounded(cmd, DOCKER_CALL_BOUND) {
            Bounded::Finished { stdout, .. } if !stdout.is_empty() => {
                Some(String::from_utf8_lossy(&stdout).to_string())
            }
            _ => None,
        }
    }

    fn start(&self, name: &str, log: &Path) -> Result<std::process::Child, String> {
        let out = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)
            .map_err(|e| format!("opening {}: {e}", log.display()))?;
        let err = out
            .try_clone()
            .map_err(|e| format!("opening {}: {e}", log.display()))?;
        let mut cmd = darkmux_sandbox::for_handle(&handle(name)).start(&handle(name));
        cmd.stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err);
        // Its own process group: a Ctrl-C reaches darkmux, which removes every preview container itself. Why: #3473.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        cmd.spawn().map_err(|e| format!("starting docker: {e}"))
    }

    fn remove(&self, name: &str) {
        use darkmux_crew::bounded_command::run_bounded;
        let quiet = |mut c: std::process::Command| {
            c.stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            c
        };
        let handle = handle(name);
        let backend = darkmux_sandbox::for_handle(&handle);
        let _ = run_bounded(quiet(backend.stop(&handle, Duration::from_secs(5))), DOCKER_CALL_BOUND);
        let _ = run_bounded(quiet(backend.remove(&handle)), DOCKER_CALL_BOUND);
    }

    fn reap_orphans(&self) -> Vec<String> {
        reap_preview_orphans()
    }
}

/// One made before `runtime.sandbox` changed is still found where it was made. Why: #3112.
fn reap_preview_orphans() -> Vec<String> {
    use darkmux_crew::orphan_reaper::{host_liveness, reap_tick_named, LocalHost, ReapTick};
    match reap_tick_named(PREVIEW_CONTAINER_PREFIX, LocalHost::this_host().as_ref(), host_liveness) {
        ReapTick::Listed { reaped } => reaped.into_iter().map(|(o, _)| o.name).collect(),
        ReapTick::ListingUnavailable => Vec::new(),
    }
}

impl Previews {
    pub fn new(dir: PathBuf, containers: Arc<dyn PreviewContainers>) -> Self {
        Self {
            dir,
            containers,
            backends: Vec::new(),
            exposure_every: EXPOSURE_CHECK_EVERY,
            entries: Mutex::new(HashMap::new()),
            loading: Mutex::new(Vec::new()),
            loader: Arc::new(RecipeSource::load),
            clock: Arc::new(unix_seconds),
            ports: Arc::new(free_port),
            stopping: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            ready_within: READY_WITHIN,
            look_every: LOOK_EVERY,
            cleanings: Arc::new(Cleanings::new(default_remover())),
            say: Arc::new(|line| eprintln!("{line}")),
        }
    }

    /// Why: #3496.
    pub fn begin_shutdown(&self) {
        // Under the entries lock: a start either registered its entry, which `stop_all` finds, or sees this.
        // Why: #3496.
        let _entries = self.entries.lock().unwrap();
        self.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn refused_while_stopping() -> RecipeRefusal {
        RecipeRefusal::Unreadable("darkmux client serve is stopping; start the preview again once it is back".to_string())
    }

    /// Gives up between entries once `client serve` stops; none starts after, judged under the count's lock.
    /// Why: #3585.
    fn delete_in_background(&self, base: PathBuf, rels: Vec<String>) {
        let mut running = self.cleanings.running.lock().unwrap();
        if rels.is_empty() || self.stopping() {
            return;
        }
        *running += 1;
        drop(running);
        let (deleting, stopping, say) = (Deleting(self.cleanings.clone()), self.stopping.clone(), self.say.clone());
        std::thread::spawn(move || {
            let go_on = || !stopping.load(std::sync::atomic::Ordering::SeqCst);
            for rel in &rels {
                if let Err(why) = (deleting.0.remover)(&base, rel, &go_on) {
                    say(undeleted_line(&base.join(rel), &why));
                }
            }
        });
    }

    /// Only from a [`CLEANING_DIR`] darkmux made: a folder of that name it did not make, or a link, is left.
    /// Why: #3585.
    pub fn reap_cleanings(&self, base: &Path) -> Vec<String> {
        if !made_by_darkmux(base) {
            return Vec::new();
        }
        let mut names: Vec<String> = std::fs::read_dir(base.join(CLEANING_DIR))
            .map(|d| d.filter_map(Result::ok).filter_map(|e| e.file_name().into_string().ok()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n != CLEANING_MARKER)
            .collect();
        names.sort();
        self.delete_in_background(base.to_path_buf(), names.iter().map(|n| format!("{CLEANING_DIR}/{n}")).collect());
        names
    }

    /// Why: #3585.
    pub fn wait_cleanings(&self, until: Instant) -> usize {
        let mut running = self.cleanings.running.lock().unwrap();
        while *running > 0 {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            running = self.cleanings.ended.wait_timeout(running, left).unwrap().0;
        }
        *running
    }

    #[cfg(test)]
    pub(crate) fn with_ready_within(mut self, within: Duration) -> Self {
        self.ready_within = within;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_look_every(mut self, every: Duration) -> Self {
        self.look_every = every;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_ports(
        mut self,
        ports: Arc<dyn Fn() -> Result<u16, String> + Send + Sync>,
    ) -> Self {
        self.ports = ports;
        self
    }

    pub fn with_backend(mut self, kind: BackendKind, containers: Arc<dyn PreviewContainers>) -> Self {
        self.backends.retain(|(k, _)| *k != kind);
        self.backends.push((kind, containers));
        self
    }

    /// A backend previews have no runner for is refused, never run in another. Why: #3112.
    fn containers_for(&self, kind: BackendKind) -> Result<Arc<dyn PreviewContainers>, RecipeRefusal> {
        let found = self.backends.iter().find(|(k, _)| *k == kind).map(|(_, c)| c.clone());
        found.or_else(|| (self.containers.kind() == kind).then(|| self.containers.clone())).ok_or_else(|| {
            RecipeRefusal::Unreadable(format!(
                "previews cannot run in {} yet; to run them in a container, `darkmux config set {} {}`",
                darkmux_sandbox::placed_in(kind),
                darkmux_sandbox::SANDBOX_KEY,
                darkmux_sandbox::setting_value(BackendKind::Docker),
            ))
        })
    }

    #[cfg(test)]
    pub(crate) fn with_exposure_every(mut self, every: Duration) -> Self {
        self.exposure_every = every;
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn production() -> Self {
        let dir = darkmux_types::workdir::worktrees_base_dir()
            .parent()
            .map(|p| p.join("previews"))
            .unwrap_or_else(|| PathBuf::from("previews"));
        Self::new(dir, Arc::new(Docker { image: None }))
            .with_backend(BackendKind::Seatbelt, Arc::new(OnHost::new(BackendKind::Seatbelt)))
    }

    fn snapshot(name: &str, e: &Entry) -> PreviewState {
        let failed = match &e.status {
            Status::Failed(why) => Some(why.clone()),
            _ => None,
        };
        PreviewState {
            workspace: name.to_string(),
            status: e.status.word().to_string(),
            url: format!("http://127.0.0.1:{}/", e.port),
            port: e.port,
            hmr_port: e.hmr_port,
            log_tail: failed.as_ref().map(|_| tail(&e.log, 20)),
            busy: e.busy.clone().filter(|_| failed.is_some()),
            error: failed,
            stage: e.stage.clone().filter(|_| e.status.live()),
        }
    }

    /// Never from `workdir`, which is what the preview's sandbox mounts. Why: #3451.
    #[cfg(test)]
    pub fn start(
        &self,
        name: &str,
        workdir: &Path,
        source: &RecipeSource,
    ) -> Result<(PreviewState, bool), RecipeRefusal> {
        self.start_in(BackendKind::Docker, name, workdir, source)
    }

    /// Why: #3112.
    pub fn start_in(
        &self,
        kind: BackendKind,
        name: &str,
        workdir: &Path,
        source: &RecipeSource,
    ) -> Result<(PreviewState, bool), RecipeRefusal> {
        self.start_holding(kind, (name, &HashSet::new()), workdir, source, ((), CopyLock::WhenDue(Box::new(|| Ok(Box::new(()))))))
    }

    /// A start's reply when there is nothing to start: `client serve` is stopping, or the preview is live.
    fn answered(&self, entries: &Entries, (name, by): (&str, &HashSet<String>)) -> Option<Result<(PreviewState, bool), RecipeRefusal>> {
        if self.stopping() {
            return Some(Err(Self::refused_while_stopping()));
        }
        let mut e = entries.get(name)?.lock().unwrap();
        if !e.status.live() {
            return None;
        }
        e.last_asked = (self.clock)();
        e.started_by.extend(by.iter().cloned());
        Some(Ok((Self::snapshot(name, &e), true)))
    }

    /// `by` is every pairing that asked for it. `hold` keeps the workspace's name, so it cannot be removed under the preview.
    /// Why: #3536, #3789.
    pub fn start_holding(
        &self,
        kind: BackendKind,
        (name, by): (&str, &HashSet<String>),
        workdir: &Path,
        source: &RecipeSource,
        (hold, copy): (impl Send + 'static, CopyLock),
    ) -> Result<(PreviewState, bool), RecipeRefusal> {
        let loading = {
            let entries = self.entries.lock().unwrap();
            if let Some(answer) = self.answered(&entries, (name, by)) {
                return answer;
            }
            Loading::begin(&self.loading, name)
        };
        // With the entries free, so one recipe never holds up another preview. Why: #3788.
        let recipe = (self.loader)(source)?;
        let mut entries = self.entries.lock().unwrap();
        if let Some(answer) = self.answered(&entries, (name, by)) {
            return answer;
        }
        if loading.stopped() {
            return Err(RecipeRefusal::Unreadable("the preview was stopped before it started".to_string()));
        }
        let unreadable = |e: String| RecipeRefusal::Unreadable(e);
        std::fs::create_dir_all(&self.dir)
            .map_err(|e| unreadable(format!("{}: {e}", self.dir.display())))?;
        let (port, hmr_port) = (
            (self.ports)().map_err(unreadable)?,
            (self.ports)().map_err(unreadable)?,
        );
        let log = self.dir.join(format!("{name}.log"));
        let _ = std::fs::write(&log, "");
        let containers = self.containers_for(kind)?;
        let this_run = run_id();
        let (installing, take) = copy.split();
        let entry = Arc::new(Mutex::new(Entry {
            run: this_run.clone(),
            started_by: by.clone(),
            port,
            hmr_port,
            status: Status::Starting,
            containers: containers.clone(),
            container: None,
            heartbeat: None,
            log: log.clone(),
            last_asked: (self.clock)(),
            stage: None,
            installing,
            busy: None,
        }));
        let snap = Self::snapshot(name, &entry.lock().unwrap());
        entries.insert(name.to_string(), entry.clone());
        drop(entries);

        let at = RunIn {
            name: name.to_string(),
            run: this_run,
            workdir: workdir.to_path_buf(),
            checkout: source.checkout().map(Path::to_path_buf),
            log,
            port,
            hmr_port,
            ready_within: self.ready_within,
            exposure_every: self.exposure_every,
            look_every: self.look_every,
        };
        std::thread::spawn(move || {
            let _held = hold;
            run(entry, recipe, at, take)
        });
        Ok((snap, false))
    }

    /// The workspace is run-written: the path is moved only once it resolves inside, a link moved as itself.
    /// Never the user's checkout. Returns who had asked for the preview it stopped. Why: #3484, #3496, #3789.
    pub fn clean(
        &self,
        name: &str,
        workdir: &Path,
        source: &RecipeSource,
    ) -> Result<HashSet<String>, RecipeRefusal> {
        let recipe = source.load()?;
        if self.stopping() {
            return Err(Self::refused_while_stopping());
        }
        if source.checkout().is_some_and(|c| same_dir(c, workdir)) {
            return Err(RecipeRefusal::Invalid(format!(
                "{} is your own checkout, not darkmux's workspace; refusing to clean it",
                workdir.display()
            )));
        }
        let asked = self.askers(name);
        self.stop(name);
        if let Some(base) = workdir.parent() {
            crate::client_workspace::forget_install(base, name);
        }
        let Some(rel) = recipe
            .install
            .as_ref()
            .and_then(|i| i.unless_exists.as_deref())
        else {
            return Ok(asked);
        };
        self.clear_aside(name, workdir, rel).map(|()| asked).map_err(RecipeRefusal::Unreadable)
    }

    fn askers(&self, name: &str) -> HashSet<String> {
        let entry = self.entries.lock().unwrap().get(name).cloned();
        let live = entry.as_ref().map(|e| e.lock().unwrap()).filter(|e| e.status.live());
        live.map(|e| e.started_by.clone()).unwrap_or_default()
    }

    /// The workspace holds all of it or none, never a half-deleted tree; where it cannot be moved it is deleted
    /// in place. Why: #3585.
    fn clear_aside(&self, name: &str, workdir: &Path, rel: &str) -> Result<(), String> {
        check_removable(workdir, rel)?;
        let Some(base) = workdir.parent() else {
            return remove_inside(workdir, rel);
        };
        let aside = aside_name(name);
        match make_cleaning_folder(base).and_then(|()| move_out(workdir, rel, base, &aside)) {
            Ok(true) => {
                self.delete_in_background(base.to_path_buf(), vec![format!("{CLEANING_DIR}/{aside}")]);
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(why) => {
                (self.say)(in_place_line(name, rel, &why));
                remove_inside(workdir, rel)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn with_say(mut self, say: Say) -> Self {
        self.say = say;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_loader(mut self, loader: Loader) -> Self {
        self.loader = loader;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_remover(mut self, remover: Remover) -> Self {
        self.cleanings = Arc::new(Cleanings::new(remover));
        self
    }

    /// An app asking restarts the idle count. Why: #3459.
    pub fn status(&self, name: &str) -> Option<PreviewState> {
        let entries = self.entries.lock().unwrap();
        let mut e = entries.get(name)?.lock().unwrap();
        e.last_asked = (self.clock)();
        Some(Self::snapshot(name, &e))
    }

    /// Not an app asking: the idle count is left alone. Why: #3560.
    pub fn serving(&self, name: &str) -> Option<Serving> {
        let entries = self.entries.lock().unwrap();
        let e = entries.get(name)?.lock().unwrap();
        (e.status == Status::Ready).then(|| Serving { run: e.run.clone(), port: e.port })
    }

    /// Viewing counts as asking, so the idle check never stops a preview someone is looking at. Why: #3560.
    pub fn viewed(&self, name: &str) {
        if let Some(e) = self.entries.lock().unwrap().get(name) {
            e.lock().unwrap().last_asked = (self.clock)();
        }
    }

    #[cfg(test)]
    pub(crate) fn ready_for_test(&self, name: &str, port: u16) -> Serving {
        let run = run_id();
        let entry = Entry {
            run: run.clone(),
            started_by: HashSet::new(),
            port,
            hmr_port: port,
            status: Status::Ready,
            containers: self.containers.clone(),
            container: None,
            heartbeat: None,
            log: self.dir.join(format!("{name}.log")),
            last_asked: (self.clock)(),
            stage: None,
            installing: None,
            busy: None,
        };
        self.entries.lock().unwrap().insert(name.to_string(), Arc::new(Mutex::new(entry)));
        Serving { run, port }
    }

    pub fn stop(&self, name: &str) -> bool {
        let (was_loading, entry) = {
            let entries = self.entries.lock().unwrap();
            (Loading::stop(&self.loading, name), entries.get(name).cloned())
        };
        let Some(entry) = entry else { return was_loading };
        let ended = Ended::mark(&mut entry.lock().unwrap());
        ended.clear();
        true
    }

    /// Why: #3787.
    pub fn stop_installing(&self, name: &str) {
        self.stop_where(|n, e| n == name && e.installing.is_some());
    }

    pub fn stop_all(&self) -> Vec<String> {
        self.stop_where(|_, _| true)
    }

    /// Why: #3525, #3789.
    pub fn stop_unpaired(&self, paired: &HashSet<String>) -> Vec<String> {
        self.stop_where(|_, e| e.status.live() && e.started_by.is_disjoint(paired))
    }

    /// An app that quits never stops its own preview; each is judged and marked stopped under its own lock.
    /// Why: #3459.
    pub fn stop_idle(&self, idle_minutes: u64) -> Vec<String> {
        if idle_minutes == 0 {
            return Vec::new();
        }
        let now = (self.clock)();
        let idle_after = idle_minutes.saturating_mul(60);
        self.stop_where(|_, e| e.status.live() && now.saturating_sub(e.last_asked) >= idle_after)
    }

    fn stop_where(&self, pick: impl Fn(&str, &Entry) -> bool) -> Vec<String> {
        let (mut names, mut ended) = (Vec::new(), Vec::new());
        for (name, entry) in self.entries.lock().unwrap().iter() {
            let mut e = entry.lock().unwrap();
            if pick(name, &e) {
                ended.push(Ended::mark(&mut e));
                names.push(name.clone());
            }
        }
        // All at once: each `docker stop` may wait out a TERM trap, and a shutdown has launchd's budget for all.
        // Why: #3496.
        std::thread::scope(|scope| {
            for one in ended {
                scope.spawn(move || one.clear());
            }
        });
        names.sort();
        names
    }

    /// Why: #3456.
    pub fn beat(&self) {
        let files: Vec<PathBuf> = self
            .entries
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| {
                let e = e.lock().unwrap();
                e.status.live().then(|| e.heartbeat.clone()).flatten()
            })
            .collect();
        for file in files {
            touch(&file);
        }
    }

    pub fn reap_orphans(&self) -> Vec<String> {
        self.containers.reap_orphans()
    }
}

/// In place: the container sees the same inode through its bind mount.
fn touch(file: &Path) {
    if let Ok(f) = std::fs::OpenOptions::new().write(true).open(file) {
        let _ = f.set_modified(std::time::SystemTime::now());
    }
}

/// Why: #3456.
pub fn spawn_heartbeat(
    previews: Arc<Previews>,
    interval: Duration,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        let poll = interval.min(Duration::from_millis(200));
        while !stop.load(Ordering::SeqCst) {
            previews.beat();
            let mut slept = Duration::ZERO;
            while slept < interval && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(poll);
                slept += poll;
            }
        }
    })
}

fn unix_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn set(entry: &Arc<Mutex<Entry>>, status: Status) -> bool {
    let mut e = entry.lock().unwrap();
    if e.status == Status::Stopped {
        return false;
    }
    e.status = status;
    true
}

enum Halt {
    Stopped,
    Failed(String),
}

impl From<String> for Halt {
    fn from(why: String) -> Self {
        Halt::Failed(why)
    }
}

fn advance(entry: &Arc<Mutex<Entry>>, status: Status) -> Result<(), Halt> {
    if set(entry, status) {
        Ok(())
    } else {
        Err(Halt::Stopped)
    }
}

struct RunIn {
    name: String,
    /// Its sandbox and heartbeat are keyed by it, so two runs of one workspace never share either. Why: #3485.
    run: String,
    workdir: PathBuf,
    checkout: Option<PathBuf>,
    log: PathBuf,
    port: u16,
    hmr_port: u16,
    ready_within: Duration,
    exposure_every: Duration,
    look_every: Duration,
}

fn run(entry: Arc<Mutex<Entry>>, recipe: Recipe, at: RunIn, take: TakeCopy) {
    let _let_go = LetGo(entry.clone());
    let containers = entry.lock().unwrap().containers.clone();
    let containers = &*containers;
    let ended = prepare(&recipe, &at).and_then(|()| serve(&entry, &recipe, &at, containers, take));
    // A stop is already recorded; `set` never overwrites it with a failure.
    if let Err(Halt::Failed(why)) = ended {
        set(&entry, Status::Failed(why));
    }
    // The docker CLI can exit while its container runs on. Why: #3456.
    let (left, heartbeat) = {
        let mut e = entry.lock().unwrap();
        (e.container.take(), e.heartbeat.take())
    };
    if let Some(container) = left {
        containers.remove(&container);
    }
    if let Some(dir) = heartbeat.as_deref().and_then(Path::parent) {
        let _ = std::fs::remove_dir_all(dir);
    }
}

fn prepare(recipe: &Recipe, at: &RunIn) -> Result<(), Halt> {
    if let Some(checkout) = &at.checkout {
        copy_env_from_source(recipe, &at.workdir, checkout)?;
    }
    Ok(())
}

/// `package.json` always counts: a run can add a dependency before any lockfile changes. Why: #3484.
const LOCKFILES: [&str; 6] = [
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
];
const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;

/// The workspace is run-written: a symlink is hashed as its link text, never followed. Why: #3484.
pub(crate) fn install_fingerprint(workdir: &Path, command: &str, image: &str) -> String {
    let mut hash = blake3::Hasher::new();
    hash_field(&mut hash, "image", image.as_bytes());
    hash_field(&mut hash, "command", command.as_bytes());
    let present = LOCKFILES
        .into_iter()
        .filter(|f| std::fs::symlink_metadata(workdir.join(f)).is_ok());
    for file in std::iter::once("package.json").chain(present) {
        hash_field(&mut hash, file, &input_bytes(&workdir.join(file)));
    }
    hash.finalize().to_hex().to_string()
}

fn hash_field(hash: &mut blake3::Hasher, name: &str, bytes: &[u8]) {
    hash.update(name.as_bytes());
    hash.update(&[0]);
    hash.update(&(bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn input_bytes(path: &Path) -> Vec<u8> {
    use std::io::Read;
    let tagged = |tag: &[u8], rest: &[u8]| [tag, rest].concat();
    match std::fs::symlink_metadata(path) {
        Err(_) => b"absent".to_vec(),
        Ok(m) if m.file_type().is_symlink() => {
            let target = std::fs::read_link(path).unwrap_or_default();
            tagged(b"link:", target.as_os_str().as_encoded_bytes())
        }
        Ok(m) if !m.is_file() => b"not-a-file".to_vec(),
        Ok(_) => {
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_NOFOLLOW);
            }
            let mut bytes = Vec::new();
            match opts
                .open(path)
                .and_then(|f| f.take(MAX_INPUT_BYTES).read_to_end(&mut bytes))
            {
                Ok(_) => tagged(b"file:", &bytes),
                Err(_) => b"unreadable".to_vec(),
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct InstallPlan {
    due: bool,
    fingerprint: Option<String>,
    /// Docker's `node_modules` holds Linux builds this Mac's node cannot load, and the other way round.
    /// Why: #3112.
    switched_from: Option<BackendKind>,
}

/// Skipped only when `unless_exists` exists and the fingerprint matches; a host record is tagged
/// `seatbelt:<hash>`. Why: #3484, #3112.
fn install_plan_in(kind: BackendKind, recipe: &Recipe, at: &RunIn, image: &str) -> InstallPlan {
    let Some(install) = &recipe.install else {
        return InstallPlan { due: false, fingerprint: None, switched_from: None };
    };
    let hash = install_fingerprint(&at.workdir, &install.command, image);
    let fingerprint = if kind.on_host() { format!("{}:{hash}", darkmux_sandbox::setting_value(kind)) } else { hash };
    let recorded = recorded_install(at);
    let Some(p) = &install.unless_exists else {
        return InstallPlan { due: true, fingerprint: Some(fingerprint), switched_from: None };
    };
    let present = std::fs::symlink_metadata(at.workdir.join(p)).is_ok();
    let switched_from = recorded.as_deref().map(recorded_backend).filter(|made| present && *made != kind);
    let due = !present || recorded.as_deref() != Some(fingerprint.as_str());
    InstallPlan { due, fingerprint: Some(fingerprint), switched_from }
}

fn recorded_backend(record: &str) -> BackendKind {
    let seatbelt = darkmux_sandbox::setting_value(BackendKind::Seatbelt);
    match record.split_once(':') {
        Some((tag, _)) if tag == seatbelt => BackendKind::Seatbelt,
        _ => BackendKind::Docker,
    }
}

fn recorded_install(at: &RunIn) -> Option<String> {
    crate::client_workspace::install_fingerprint_of(at.workdir.parent()?, &at.name)
}

fn record_installed(at: &RunIn, fingerprint: &str) {
    let Some(base) = at.workdir.parent() else {
        return;
    };
    if let Err(e) = crate::client_workspace::record_install(base, &at.name, fingerprint) {
        eprintln!("darkmux client serve: preview {}: {e}", at.name);
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The delete walks from the workspace's descriptor, so a folder swapped for a link after the check is
/// refused. Why: #3484, #3496.
fn remove_inside(workdir: &Path, rel: &str) -> Result<(), String> {
    check_removable(workdir, rel)?;
    #[cfg(unix)]
    return at::remove(workdir, rel).map_err(|e| format!("deleting {rel} in {}: {e}", workdir.display()));
    #[cfg(not(unix))]
    remove_by_path(&workdir.join(rel))
}

fn check_removable(workdir: &Path, rel: &str) -> Result<(), String> {
    if !plain_relative(rel) {
        return Err(format!("{rel:?} is not a plain relative path; refusing to delete it"));
    }
    check_unlinked_inside(workdir, rel, "install.unless_exists", "delete")
}

/// A folder of that name anything else made (a mission's repo folder) is never moved into or reaped.
/// Why: #3585.
fn made_by_darkmux(base: &Path) -> bool {
    let folder = base.join(CLEANING_DIR);
    std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir())
        && std::fs::symlink_metadata(folder.join(CLEANING_MARKER)).is_ok_and(|m| m.is_file())
}

/// An empty unmarked one is made again; `remove_dir` refuses a link, a file or a non-empty folder. One at a
/// time in this process. Why: #3585.
fn make_cleaning_folder(base: &Path) -> std::io::Result<()> {
    static MAKING: Mutex<()> = Mutex::new(());
    let _one_at_a_time = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if made_by_darkmux(base) {
        return Ok(());
    }
    let folder = base.join(CLEANING_DIR);
    match std::fs::remove_dir(&folder) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(std::io::Error::other(format!("{} is not a folder darkmux made ({e})", folder.display()))),
    }
    std::fs::create_dir(&folder)?;
    mark_or_unmake(&folder, |f| {
        std::fs::OpenOptions::new().write(true).create_new(true).open(f.join(CLEANING_MARKER)).map(drop)
    })
}

/// So no unmarked folder is left. Why: #3585.
fn mark_or_unmake(folder: &Path, mark: impl FnOnce(&Path) -> std::io::Result<()>) -> std::io::Result<()> {
    mark(folder).inspect_err(|_| {
        let _ = std::fs::remove_dir(folder);
    })
}

fn in_place_line(workspace: &str, rel: &str, why: &std::io::Error) -> String {
    format!(
        "darkmux client serve: preview {workspace}: deleting {rel} in place, inside the clean start's request, \
         because it could not be moved aside: {why}"
    )
}

/// A link is moved as itself and a linked folder refused. Why: #3585.
#[cfg(unix)]
fn move_out(workdir: &Path, rel: &str, base: &Path, to_name: &str) -> std::io::Result<bool> {
    at::move_out(workdir, rel, base, CLEANING_DIR, to_name)
}

#[cfg(not(unix))]
fn move_out(workdir: &Path, rel: &str, base: &Path, to_name: &str) -> std::io::Result<bool> {
    let from = workdir.join(rel);
    if std::fs::symlink_metadata(&from).is_err() {
        return Ok(false);
    }
    std::fs::rename(&from, base.join(CLEANING_DIR).join(to_name)).map(|()| true)
}

#[cfg(not(unix))]
fn remove_by_path(path: &Path) -> Result<(), String> {
    let removed = match std::fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => Err(e),
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        // A file, or a symlink (removed as the link itself).
        Ok(_) => std::fs::remove_file(path),
    };
    removed.map_err(|e| format!("deleting {}: {e}", path.display()))
}

/// A run that once had the checkout mounted could have left a link (a `.env` pointing at a key).
/// Why: #3496.
fn copy_env_from_source(recipe: &Recipe, workdir: &Path, checkout: &Path) -> Result<(), String> {
    for f in &recipe.env_from_source {
        let (from, to) = (checkout.join(f), workdir.join(f));
        if std::fs::symlink_metadata(&to).is_ok() {
            continue;
        }
        if let Some(link) = first_link(checkout, f, true) {
            return Err(format!(
                "env_from_source: {} in your checkout is a symlink; refusing to copy {f} through it \
                 (copy the file it points at into place instead)",
                link.display()
            ));
        }
        if std::fs::symlink_metadata(&from).is_ok_and(|m| m.is_file()) {
            check_unlinked_inside(workdir, f, "env_from_source", "copy")?;
            let copied = copy_unlinked(checkout, workdir, f).map_err(|e| format!("copying {f} from {}: {e}", checkout.display()))?;
            crate::client_unsaved::record_copied(workdir, f, &copied);
        }
    }
    Ok(())
}

/// Each end reached from its folder's descriptor, crossing no symlink; the new file is created exclusively.
/// Why: #3496.
#[cfg(unix)]
fn copy_unlinked(checkout: &Path, workdir: &Path, rel: &str) -> std::io::Result<String> {
    let (mut from, mode) = at::open_regular(checkout, rel)?;
    let mut to = at::create_new(workdir, rel, mode)?;
    copy_hashed(&mut from, &mut to)
}

/// The hash of exactly what was written.
fn copy_hashed(from: &mut impl std::io::Read, to: &mut impl std::io::Write) -> std::io::Result<String> {
    let (mut hash, mut buf) = (blake3::Hasher::new(), [0u8; 16 * 1024]);
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(hash.finalize().to_hex().to_string()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        to.write_all(&buf[..n])?;
        hash.update(&buf[..n]);
    }
}

#[cfg(not(unix))]
fn copy_unlinked(checkout: &Path, workdir: &Path, rel: &str) -> std::io::Result<String> {
    let mut write = std::fs::OpenOptions::new();
    write.write(true).create_new(true);
    copy_hashed(&mut std::fs::File::open(checkout.join(rel))?, &mut write.open(workdir.join(rel))?)
}

fn first_link(root: &Path, rel: &str, with_last: bool) -> Option<PathBuf> {
    let parts: Vec<_> = Path::new(rel).components().collect();
    let upto = if with_last { parts.len() } else { parts.len().saturating_sub(1) };
    let mut at = root.to_path_buf();
    for part in &parts[..upto] {
        at.push(part);
        if std::fs::symlink_metadata(&at).is_ok_and(|m| m.file_type().is_symlink()) {
            return Some(at);
        }
    }
    None
}

/// No folder on the way may be a symlink (a run may have swapped one), and the parent stays inside.
/// Why: #3451.
fn check_unlinked_inside(workdir: &Path, rel: &str, key: &str, verb: &str) -> Result<(), String> {
    if let Some(at) = first_link(workdir, rel, false) {
        return Err(format!(
            "{key}: {} in the workspace is a symlink; refusing to {verb} {rel} through it",
            at.display()
        ));
    }
    let parent = workdir
        .join(rel)
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let inside = match (parent.canonicalize(), workdir.canonicalize()) {
        (Ok(p), Ok(w)) => p.starts_with(w),
        // A folder that isn't there yet: the copy fails on its own.
        (Err(_), _) => true,
        (Ok(_), Err(_)) => false,
    };
    if inside {
        Ok(())
    } else {
        Err(format!("{key}: {rel} is outside the workspace; refusing to {verb} it"))
    }
}

#[cfg(test)]
fn spec_for(
    recipe: &Recipe,
    at: &RunIn,
    install_due: bool,
    resolved: (String, Option<String>),
    host_labels: Vec<String>,
) -> ContainerSpec {
    spec_in(BackendKind::Docker, recipe, at, install_due, resolved, host_labels, &Toolchain::default())
}

/// Why: #3112.
fn spec_in(
    kind: BackendKind,
    recipe: &Recipe,
    at: &RunIn,
    install_due: bool,
    (image, user): (String, Option<String>),
    host_labels: Vec<String>,
    toolchain: &Toolchain,
) -> ContainerSpec {
    let mut labels = host_labels;
    labels.push(format!("{WORKSPACE_LABEL}={}", at.name));
    let name = container_name(at);
    let heartbeat = heartbeat_dir(at, &name);
    let beat_at = darkmux_sandbox::backend_of(kind).place(&Mount { host: heartbeat.clone(), at: HEARTBEAT_AT.to_string(), access: Access::ReadOnly });
    let on_host = kind.on_host();
    ContainerSpec {
        heartbeat,
        name,
        backend: kind,
        image,
        workspace: at.workdir.clone(),
        ports: [at.port, at.hmr_port],
        user: user.filter(|_| !on_host),
        labels,
        env: {
            // Why: #3561.
            let mut env = container_env_for(recipe, at.port, at.hmr_port, kind, toolchain.path.as_deref());
            toolchain.append_env(&mut env);
            env
        },
        script: container_script(recipe, install_due, &Watch::production_at(&beat_at)).replacen(STARTED_LINE, started_line(kind), 1),
        read_only: if on_host { toolchain.read_only.iter().cloned().chain([at.log.clone()]).collect() } else { Vec::new() },
    }
}

/// The app port makes it unique, so a restart never collides with a predecessor still being removed.
/// Why: #3473.
fn container_name(at: &RunIn) -> String {
    format!(
        "{PREVIEW_CONTAINER_PREFIX}{}-{}-{}",
        at.name, at.port, at.run
    )
}

/// Why: #3485.
fn run_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{nanos:x}{n:x}")
}

fn heartbeat_dir(at: &RunIn, name: &str) -> PathBuf {
    let previews = at.log.parent().map(Path::to_path_buf).unwrap_or_default();
    previews.join("heartbeats").join(name)
}

fn fresh_heartbeat(entry: &Arc<Mutex<Entry>>, dir: &Path) -> Result<(), String> {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join(HEARTBEAT_FILE);
    std::fs::write(&file, "").map_err(|e| format!("{}: {e}", file.display()))?;
    entry.lock().unwrap().heartbeat = Some(file);
    Ok(())
}

/// A dev server is never expected to exit, so an exit after ready is a failure unless it was stopped.
/// Why: #3451.
fn serve(
    entry: &Arc<Mutex<Entry>>,
    recipe: &Recipe,
    at: &RunIn,
    containers: &dyn PreviewContainers,
    take: TakeCopy,
) -> Result<(), Halt> {
    let kind = containers.kind();
    let (spec, installed) = planned_spec(entry, recipe, at, containers, take)?;
    fresh_heartbeat(entry, &spec.heartbeat)?;
    containers.create(&spec)?;
    adopt(entry, &spec.name, containers)?;
    let mut child = containers.start(&spec.name, &at.log)?;
    wait_ready(
        entry,
        &mut child,
        (&spec.name, containers),
        at,
        (recipe, installed.as_deref()),
    )?;
    // Ready: wait for it to end, and say why unless it was stopped. On the
    // host, watch its listeners meanwhile.
    let status = if kind.on_host() { watch_until_ended(entry, &mut child, (&spec.name, containers), at)? } else { child.wait() };
    Err(Halt::Failed(exit_reason_in(kind, recipe, &at.log, status)))
}

fn planned_spec(
    entry: &Arc<Mutex<Entry>>,
    recipe: &Recipe,
    at: &RunIn,
    containers: &dyn PreviewContainers,
    take: TakeCopy,
) -> Result<(ContainerSpec, Option<String>), Halt> {
    let kind = containers.kind();
    let resolved = containers
        .image_and_user()
        .map_err(|e| if kind.on_host() { format!("a preview runs in {}: {e}", darkmux_sandbox::placed_in(kind)) } else { format!("a preview runs in a container: {e}") })?;
    let toolchain = containers.toolchain(recipe, &at.workdir, &|stage| entry.lock().unwrap().stage = stage);
    entry.lock().unwrap().stage = None;
    let toolchain = toolchain?;
    // On the host the toolchain stands in for the image an install counts.
    let image = if kind.on_host() { format!("{}|{}", resolved.0, toolchain.identity) } else { resolved.0.clone() };
    let plan = install_plan_in(kind, recipe, at, &image);
    let before_install = || plan.switched_from.map_or(Ok(()), |made| reinstall_for(kind, made, recipe, at));
    settle_copy(entry, plan.due.then_some(take), before_install)?;
    // Recorded once the dev server line shows the install succeeded.
    let installed = plan.fingerprint.filter(|_| plan.due);
    Ok((spec_in(kind, recipe, at, plan.due, resolved, containers.host_labels(), &toolchain), installed))
}

/// `take` is given when an install is due; without one a clean start's hold is let go. Why: #3787.
fn settle_copy(entry: &Arc<Mutex<Entry>>, take: Option<TakeCopy>, before_install: impl FnOnce() -> Result<(), Halt>) -> Result<(), Halt> {
    let held = entry.lock().unwrap().installing.take();
    let Some(take) = take else { return Ok(()) };
    let hold = held.map_or_else(take, Ok).map_err(|not| {
        entry.lock().unwrap().busy = not.busy;
        format!("the preview has to install first, but {}; start it again when that ends", not.why)
    })?;
    // Out of a stop's reach until the copy is only the sandbox's to change.
    before_install()?;
    let mut e = entry.lock().unwrap();
    if e.status == Status::Stopped {
        return Err(Halt::Stopped);
    }
    (e.status, e.installing) = (Status::Installing, Some(hold));
    Ok(())
}

/// Never the user's checkout. Why: #3112.
fn reinstall_for(kind: BackendKind, made: BackendKind, recipe: &Recipe, at: &RunIn) -> Result<(), Halt> {
    let Some(rel) = recipe.install.as_ref().and_then(|i| i.unless_exists.as_deref()) else {
        return Ok(());
    };
    if at.checkout.as_deref().is_some_and(|c| same_dir(c, &at.workdir)) {
        return Err(Halt::Failed(format!(
            "{} is your own checkout, not darkmux's workspace; refusing to delete {rel} in it to reinstall",
            at.workdir.display()
        )));
    }
    remove_inside(&at.workdir, rel)?;
    let line = format!(
        "{rel} was installed in {}, which this preview no longer runs in: deleted {} in darkmux's workspace copy \
         (never your checkout) to install again in {} (native modules built for one do not load in the other)",
        darkmux_sandbox::placed_in(made),
        at.workdir.join(rel).display(),
        darkmux_sandbox::placed_in(kind),
    );
    eprintln!("darkmux client serve: preview {}: {line}", at.name);
    if let Ok(mut log) = std::fs::OpenOptions::new().append(true).open(&at.log) {
        let _ = std::io::Write::write_all(&mut log, format!("darkmux-preview: {line}\n").as_bytes());
    }
    Ok(())
}

/// Why: #3112, #3559.
fn watch_until_ended(
    entry: &Arc<Mutex<Entry>>,
    child: &mut std::process::Child,
    (name, containers): (&str, &dyn PreviewContainers),
    at: &RunIn,
) -> Result<std::io::Result<std::process::ExitStatus>, Halt> {
    let mut last = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Ok(status)),
            Err(e) => return Ok(Err(e)),
            Ok(None) => {}
        }
        if entry.lock().unwrap().status != Status::Stopped && last.elapsed() >= at.exposure_every {
            last = Instant::now();
            stop_if_exposed(child, (name, containers), at)?;
        }
        std::thread::sleep(Duration::from_millis(200).min(at.exposure_every));
    }
}

struct ExposureWatch {
    on_host: bool,
    checked: Instant,
    every: Duration,
}

impl ExposureWatch {
    fn read_if_due(
        &mut self,
        answered: bool,
        child: &mut std::process::Child,
        sandbox: (&str, &dyn PreviewContainers),
        at: &RunIn,
    ) -> Result<(), Halt> {
        if !(self.on_host && (answered || self.checked.elapsed() >= self.every)) {
            return Ok(());
        }
        self.checked = Instant::now();
        stop_if_exposed(child, sandbox, at)
    }
}

fn stop_if_exposed(child: &mut std::process::Child, (name, containers): (&str, &dyn PreviewContainers), at: &RunIn) -> Result<(), Halt> {
    let checked = check_exposure(containers, at);
    if checked.is_err() {
        containers.remove(name);
        let _ = child.wait();
    }
    checked
}

/// Unreadable listeners stop it too: never "nothing listens". Why: #3559.
fn check_exposure(containers: &dyn PreviewContainers, at: &RunIn) -> Result<(), Halt> {
    match containers.exposed([at.port, at.hmr_port]) {
        Ok(found) if found.is_empty() => Ok(()),
        Ok(found) => Err(Halt::Failed(on_host::exposure_reason(containers.kind(), &found, at.port, at.hmr_port))),
        Err(why) => Err(Halt::Failed(why)),
    }
}

#[cfg(test)]
fn exit_reason(
    recipe: &Recipe,
    log: &Path,
    status: std::io::Result<std::process::ExitStatus>,
) -> String {
    exit_reason_in(BackendKind::Docker, recipe, log, status)
}

fn exit_reason_in(
    kind: BackendKind,
    recipe: &Recipe,
    log: &Path,
    status: std::io::Result<std::process::ExitStatus>,
) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let status = status.map(|s| s.to_string()).unwrap_or_default();
    let noun = if kind.on_host() { "sandbox" } else { "container" };
    if !text.lines().any(|l| l == started_line(kind)) {
        let said = text
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        return format!("the preview {noun} did not start ({status}): {said}");
    }
    let install_code = text
        .lines()
        .find_map(|l| l.strip_prefix(INSTALL_FAILED_LINE))
        .map(str::trim);
    if text.lines().any(|l| l == STALE_LINE) {
        return format!("the preview's {noun} stopped itself: darkmux stopped answering");
    }
    match (install_code, &recipe.install) {
        (Some(code), Some(install)) => {
            format!(
                "install ({}) exited with exit status: {code}",
                install.command
            )
        }
        _ => format!("the dev server exited ({status})"),
    }
}

/// A stop during creation removes it once it exists. Why: #3456.
fn adopt(
    entry: &Arc<Mutex<Entry>>,
    name: &str,
    containers: &dyn PreviewContainers,
) -> Result<(), Halt> {
    let mut e = entry.lock().unwrap();
    if e.status == Status::Stopped {
        drop(e);
        containers.remove(name);
        return Err(Halt::Stopped);
    }
    e.container = Some(name.to_string());
    Ok(())
}

fn ready_path(recipe: &Recipe) -> String {
    recipe
        .ready
        .as_ref()
        .and_then(|r| r.http.clone())
        .unwrap_or_else(|| "/".to_string())
}

pub(crate) const READY_WITHIN: Duration = Duration::from_secs(180);

/// The install step itself is not bounded: a first `npm ci` can be slow.
fn wait_ready(
    entry: &Arc<Mutex<Entry>>,
    child: &mut std::process::Child,
    (name, containers): (&str, &dyn PreviewContainers),
    at: &RunIn,
    (recipe, installed): (&Recipe, Option<&str>),
) -> Result<(), Halt> {
    let path = ready_path(recipe);
    let mut serving_since = None;
    let mut watch = ExposureWatch { on_host: containers.kind().on_host(), checked: Instant::now(), every: at.exposure_every };
    loop {
        ended_or_stopped(entry, child, recipe, at)?;
        if serving_since.is_none() && log_has(&at.log, SERVING_LINE) {
            serving_since = Some(Instant::now());
            now_serving(entry, at, installed)?;
        }
        // Why: #3112, #3559.
        let answered = serving_since.is_some() && http_ok(at.port, &path);
        watch.read_if_due(answered, child, (name, containers), at)?;
        if answered {
            set(entry, Status::Ready);
            return Ok(());
        }
        if serving_since.is_some_and(|t| t.elapsed() > at.ready_within) {
            return Err(Halt::Failed(containers.not_ready_reason(name, at.port)));
        }
        std::thread::sleep(at.look_every);
    }
}

fn ended_or_stopped(
    entry: &Arc<Mutex<Entry>>,
    child: &mut std::process::Child,
    recipe: &Recipe,
    at: &RunIn,
) -> Result<(), Halt> {
    if let Ok(Some(status)) = child.try_wait() {
        let kind = entry.lock().unwrap().containers.kind();
        return Err(Halt::Failed(exit_reason_in(kind, recipe, &at.log, Ok(status))));
    }
    if entry.lock().unwrap().status == Status::Stopped {
        let _ = child.wait();
        return Err(Halt::Stopped);
    }
    Ok(())
}

/// Why: #3484.
fn now_serving(entry: &Arc<Mutex<Entry>>, at: &RunIn, installed: Option<&str>) -> Result<(), Halt> {
    if let Some(fingerprint) = installed {
        record_installed(at, fingerprint);
    }
    entry.lock().unwrap().installing = None;
    advance(entry, Status::Starting)
}

/// Why: #3456.
fn not_ready_reason(port: u16, listeners: Option<&str>) -> String {
    if listeners.is_some_and(|l| listens_on_loopback_only(l, port)) {
        return format!(
            "the dev server listens on 127.0.0.1 inside its container; set it to bind 0.0.0.0 \
             (the port is published on this Mac's loopback only); port {port}"
        );
    }
    format!(
        "the dev server didn't answer on port {port} within 3 minutes; in its container it must \
         listen on 0.0.0.0 (the port is published on 127.0.0.1 only)"
    )
}

fn listens_on_loopback_only(proc_net: &str, port: u16) -> bool {
    let want = format!("{port:04X}");
    let mut loopback = false;
    for line in proc_net.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(state)) = (fields.get(1), fields.get(3)) else {
            continue;
        };
        let Some((addr, p)) = local.rsplit_once(':') else {
            continue;
        };
        if *state != "0A" || p != want {
            continue;
        }
        if addr.chars().all(|c| c == '0') {
            return false;
        }
        loopback |= is_loopback_hex(addr);
    }
    loopback
}

fn is_loopback_hex(addr: &str) -> bool {
    match addr.len() {
        8 => addr.ends_with("7F"),
        32 => {
            addr == "00000000000000000000000001000000"
                || (addr.starts_with("0000000000000000FFFF0000") && addr.ends_with("7F"))
        }
        _ => false,
    }
}

fn log_has(log: &Path, line: &str) -> bool {
    std::fs::read_to_string(log).is_ok_and(|t| t.lines().any(|l| l == line))
}

/// TEST ONLY: plays a sandbox's part without Docker, running the spec's script with `sh` in its own process group.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct HostEmulator {
    pub specs: Mutex<Vec<ContainerSpec>>,
    pub removed: Mutex<Vec<String>>,
    pub image_error: Mutex<Option<String>>,
    pub image_id: Mutex<Option<String>>,
    pub create_delay: Mutex<Duration>,
    pub start_delay: Mutex<Duration>,
    pub cli_exits_early: Mutex<bool>,
    pub proc_net: Mutex<Option<String>>,
    pub remove_delay: Mutex<Duration>,
    /// Why: #3112.
    pub on_host: Mutex<bool>,
    /// Why: #3561.
    pub fetch: Mutex<Option<(Duration, Option<String>)>>,
    /// Why: #3561.
    pub fetch_leaves_stage: Mutex<bool>,
    created: Mutex<HashMap<String, ContainerSpec>>,
    groups: Mutex<HashMap<String, i32>>,
}

#[cfg(test)]
impl PreviewContainers for HostEmulator {
    fn toolchain(&self, _recipe: &Recipe, _workdir: &Path, stage: &dyn Fn(Option<PreviewStage>)) -> Result<Toolchain, String> {
        let Some((takes, fails)) = self.fetch.lock().unwrap().clone() else { return Ok(Toolchain::default()) };
        stage(Some(PreviewStage::getting("node", "Node", "26.13.1")));
        std::thread::sleep(takes);
        if !*self.fetch_leaves_stage.lock().unwrap() {
            stage(None);
        }
        fails.map_or(Ok(Toolchain::default()), Err)
    }

    fn kind(&self) -> BackendKind {
        if *self.on_host.lock().unwrap() {
            BackendKind::Seatbelt
        } else {
            BackendKind::Docker
        }
    }

    fn not_ready_reason(&self, name: &str, port: u16) -> String {
        if *self.on_host.lock().unwrap() {
            on_host::not_ready_reason(self.kind(), port, darkmux_platform::current().tcp_port_listeners(port).as_deref())
        } else {
            not_ready_reason(port, self.listeners(name).as_deref())
        }
    }

    fn exposed(&self, ports: [u16; 2]) -> Result<Vec<(u16, darkmux_platform::PortListener)>, String> {
        if *self.on_host.lock().unwrap() {
            on_host::exposed_in(darkmux_platform::current(), self.kind(), ports)
        } else {
            Ok(Vec::new())
        }
    }

    fn image_and_user(&self) -> Result<(String, Option<String>), String> {
        match self.image_error.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => {
                let image = self.image_id.lock().unwrap().clone();
                Ok((
                    image.unwrap_or_else(|| "emulated-runtime-image".to_string()),
                    None,
                ))
            }
        }
    }

    fn host_labels(&self) -> Vec<String> {
        vec![format!("darkmux.dispatch.host-pid={}", std::process::id())]
    }

    fn create(&self, spec: &ContainerSpec) -> Result<(), String> {
        std::thread::sleep(*self.create_delay.lock().unwrap());
        self.specs.lock().unwrap().push(spec.clone());
        self.created
            .lock()
            .unwrap()
            .insert(spec.name.clone(), spec.clone());
        Ok(())
    }

    fn start(&self, name: &str, log: &Path) -> Result<std::process::Child, String> {
        use std::os::unix::process::CommandExt;
        std::thread::sleep(*self.start_delay.lock().unwrap());
        let Some(spec) = self.created.lock().unwrap().get(name).cloned() else {
            return Err(format!(
                "Error response from daemon: No such container: {name}"
            ));
        };
        let out = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)
            .map_err(|e| e.to_string())?;
        let err = out.try_clone().map_err(|e| e.to_string())?;
        let script = spec
            .script
            .replace(HEARTBEAT_AT, &spec.heartbeat.display().to_string());
        let watchdog = format!(
            "trap 'kill 0' EXIT; ( {script} ) & c=$!; while kill -0 {} 2>/dev/null && kill -0 $c 2>/dev/null; do sleep 1; done; \
             if kill -0 $c 2>/dev/null; then exit 0; fi; wait $c",
            std::process::id()
        );
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        cmd.envs(spec.env.iter().map(|(k, v)| (k, v)))
            .arg("-c")
            .arg(watchdog)
            .current_dir(&spec.workspace)
            .stdin(std::process::Stdio::null())
            .stdout(out)
            .stderr(err)
            .process_group(0);
        let container = cmd.spawn().map_err(|e| e.to_string())?;
        self.groups
            .lock()
            .unwrap()
            .insert(name.to_string(), container.id() as i32);
        if *self.cli_exits_early.lock().unwrap() {
            // The container's process is reaped by the group kill in `remove`.
            std::mem::forget(container);
            return std::process::Command::new("true")
                .spawn()
                .map_err(|e| e.to_string());
        }
        Ok(container)
    }

    fn listeners(&self, _name: &str) -> Option<String> {
        self.proc_net.lock().unwrap().clone()
    }

    fn remove(&self, name: &str) {
        let delay = *self.remove_delay.lock().unwrap();
        std::thread::sleep(delay);
        self.removed.lock().unwrap().push(name.to_string());
        self.created.lock().unwrap().remove(name);
        let Some(pgid) = self.groups.lock().unwrap().remove(name) else {
            return;
        };
        let alive = || unsafe { libc::kill(-pgid, 0) == 0 };
        unsafe { libc::kill(-pgid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        if alive() {
            unsafe { libc::kill(-pgid, libc::SIGKILL) };
        }
    }

    fn reap_orphans(&self) -> Vec<String> {
        Vec::new()
    }
}

#[cfg(test)]
impl HostEmulator {
    pub fn running(&self, name: &str) -> bool {
        self.groups
            .lock()
            .unwrap()
            .get(name)
            .is_some_and(|g| unsafe { libc::kill(-g, 0) == 0 })
    }

    pub fn exists(&self, name: &str) -> bool {
        self.created.lock().unwrap().contains_key(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3112.
    #[test]
    #[serial_test::serial]
    fn a_docker_preview_handle_is_dockers_whatever_the_setting() {
        darkmux_types::run_in_own_process!();
        let prev = std::env::var_os("DARKMUX_SANDBOX");
        unsafe { std::env::set_var("DARKMUX_SANDBOX", "seatbelt") };
        let (h, made) = (handle("darkmux-preview-x"), Docker { image: None }.kind());
        unsafe {
            match prev { Some(v) => std::env::set_var("DARKMUX_SANDBOX", v), None => std::env::remove_var("DARKMUX_SANDBOX") }
        }
        assert_eq!((h.backend, made), (BackendKind::Docker, BackendKind::Docker));
        assert_eq!(darkmux_sandbox::for_handle(&h).kind(), BackendKind::Docker);
    }

    #[test]
    fn only_plain_relative_paths() {
        for good in [".env", "node_modules", "config/.env.local"] {
            assert!(plain_relative(good), "{good}");
        }
        for bad in ["", "/etc/passwd", "../.env", "a/../../b", "./x", "node_modules/", "node_modules/.", "a//b", "a/./b", "."] {
            assert!(!plain_relative(bad), "{bad:?}");
        }
    }

    #[test]
    fn ports_are_substituted() {
        assert_eq!(substitute("{port}:{hmrPort}", 4100, 4200), "4100:4200");
        assert_eq!(substitute("127.0.0.1", 1, 2), "127.0.0.1");
    }

    fn until_failed(previews: &Previews, name: &str) -> serde_json::Value {
        let mut v = serde_json::Value::Null;
        for _ in 0..200 {
            v = serde_json::to_value(previews.status(name).unwrap()).unwrap();
            if v["status"] == "failed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        v
    }

    fn emulated(dir: &Path) -> (Previews, Arc<HostEmulator>) {
        let emu = Arc::new(HostEmulator::default());
        (Previews::new(dir.join("p"), emu.clone()), emu)
    }

    fn a_recipe(v: serde_json::Value) -> Recipe {
        parse_recipe(&v.to_string()).unwrap()
    }

    fn a_spec(recipe: &Recipe, user: Option<String>) -> ContainerSpec {
        let at = RunIn {
            name: "site".into(),
            run: "r1".into(),
            workdir: PathBuf::from("/tmp/ws/site"),
            checkout: Some(PathBuf::from("/tmp/mine")),
            log: PathBuf::from("/tmp/p/site.log"),
            port: 4100,
            hmr_port: 4200,
            ready_within: READY_WITHIN,
            exposure_every: EXPOSURE_CHECK_EVERY,
            look_every: LOOK_EVERY,
        };
        let labels = vec!["darkmux.dispatch.host-pid=7".to_string()];
        spec_for(recipe, &at, true, ("sha256:runtime".into(), user), labels)
    }

    #[test]
    fn a_dev_server_that_never_answers_fails_naming_how_to_listen() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        let previews = previews.with_ready_within(Duration::from_millis(400));
        previews.start("w", &wt, &RecipeSource::Checkout(wt.clone())).unwrap();
        let v = until_failed(&previews, "w");
        assert_eq!(v["status"], "failed", "{v}");
        assert!(v["error"].as_str().unwrap().contains("must listen on 0.0.0.0"), "{v}");
        previews.stop("w");
        drop(emu);
    }

    /// A fake `docker` first on `PATH`, logging each call. Callers run in their own process: every child reads `PATH`.
    #[cfg(unix)]
    fn with_fake_docker<T>(f: impl FnOnce(&Path) -> T) -> T {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1\" in\n\
             create) case \"$*\" in *fail*) echo 'no such image' >&2; exit 1;; *taken*) echo 'Error response from daemon: \
             Conflict. The container name \"/darkmux-preview-taken\" is already in use by container \"0f\".' >&2; exit 1;; \
             *slow*) sleep 30;; esac;;\n\
             exec) case \"$2\" in *quiet*) exit 0;; esac; echo '0: 00000000:1004 00000000:0000 0A';;\n\
             start) echo \"attached to $3\";;\n\
             version) echo 'Cannot connect to the Docker daemon' >&2; exit 1;;\n\
             esac\n",
            calls.display()
        );
        std::fs::write(dir.path().join("docker"), script).unwrap();
        std::fs::set_permissions(dir.path().join("docker"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("PATH").unwrap_or_default();
        let mut path = std::ffi::OsString::from(dir.path());
        path.push(":");
        path.push(&prev);
        // SAFETY: callers run in their own process; restored below.
        unsafe { std::env::set_var("PATH", &path) };
        let out = f(&calls);
        unsafe { std::env::set_var("PATH", &prev) };
        out
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_docker_cli_is_driven_as_previews_need() {
        darkmux_types::run_in_own_process!();
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "npm run dev"}));
        let mut spec = a_spec(&recipe, None);
        let docker = Docker { image: Some("sha256:pinned".into()) };
        let log = tempfile::NamedTempFile::new().unwrap();
        with_fake_docker(|calls| {
            docker.create(&spec).expect("created");
            spec.name = "darkmux-preview-fail".into();
            let err = docker.create(&spec).unwrap_err();
            assert!(err.contains("docker create") && err.contains("no such image"), "{err}");
            let ended = |name: &str| std::fs::read_to_string(calls).unwrap().contains(&format!("rm -f {name}"));
            assert!(ended("darkmux-preview-fail"), "a failed create is cleaned up (#3971)");
            spec.name = "darkmux-preview-taken".into();
            assert!(docker.create(&spec).unwrap_err().contains("already in use"));
            assert!(!ended("darkmux-preview-taken"), "the name's holder is left alone (#3971)");
            spec.name = "darkmux-preview-slow".into();
            assert!(docker.create_within(&spec, Duration::from_millis(300)).unwrap_err().contains("docker create did not finish"));
            assert!(ended("darkmux-preview-slow"), "a create cut short is cleaned up (#3971)");
            assert_eq!(docker.listeners("darkmux-preview-site").as_deref(), Some("0: 00000000:1004 00000000:0000 0A\n"));
            assert_eq!(docker.listeners("darkmux-preview-quiet"), None, "nothing printed");
            docker.start("darkmux-preview-site", log.path()).unwrap().wait().unwrap();
            assert!(std::fs::read_to_string(log.path()).unwrap().contains("attached to darkmux-preview-site"));
            let said = std::fs::read_to_string(calls).unwrap();
            let expected = docker_create_args(&a_spec(&recipe, None)).join(" ");
            assert!(said.starts_with(&expected), "create gets the spec's arguments: {said}");
            assert!(said.contains("start -a darkmux-preview-site"), "{said}");
            assert!(said.contains("exec darkmux-preview-site cat /proc/net/tcp /proc/net/tcp6"), "{said}");
            docker.remove("darkmux-preview-site");
            let said = std::fs::read_to_string(calls).unwrap();
            assert!(
                said.ends_with("stop -t 5 darkmux-preview-site\nrm -f darkmux-preview-site\n"),
                "remove stops with five seconds' grace, then removes: {said}"
            );
        });
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn the_preview_image_is_the_pinned_one_or_the_resolved_runtime_image() {
        darkmux_types::run_in_own_process!();
        let user = darkmux_crew::dispatch_internal::runtime_container_user().unwrap();
        with_fake_docker(|_| {
            let pinned = Docker { image: Some("sha256:pinned".into()) }.image_and_user().unwrap();
            assert_eq!(pinned, ("sha256:pinned".to_string(), user.clone()));
            let err = Docker { image: None }.image_and_user().unwrap_err();
            assert!(err.contains("docker version"), "{err}");
        });
    }

    fn values_of(args: &[String], flag: &str) -> Vec<String> {
        args.windows(2)
            .filter(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .collect()
    }

    /// Why: #3456.
    #[test]
    fn a_preview_container_mounts_only_the_workspace_and_publishes_only_its_ports_on_loopback() {
        let recipe =
            a_recipe(serde_json::json!({"schema_version": "1.0", "command": "npm run dev"}));
        let args = docker_create_args(&a_spec(&recipe, None));
        assert_eq!(
            args[..5],
            [
                "create",
                "--rm",
                "--init",
                "--name",
                "darkmux-preview-site-4100-r1"
            ]
        );
        assert_eq!(
            values_of(&args, "-v"),
            [
                "/tmp/ws/site:/workspace",
                "/tmp/p/heartbeats/darkmux-preview-site-4100-r1:/darkmux-heartbeat:ro"
            ],
            "the workspace, and the heartbeat folder read-only"
        );
        assert!(
            !args
                .iter()
                .any(|a| a.starts_with("--mount") || a.starts_with("--volume")),
            "{args:?}"
        );
        assert_eq!(
            values_of(&args, "-p"),
            ["127.0.0.1:4100:4100", "127.0.0.1:4200:4200"]
        );
        assert!(
            !args.iter().any(|a| a == "-P" || a.starts_with("--publish")),
            "{args:?}"
        );
        for flag in [
            "--network",
            "--privileged",
            "--pid",
            "--ipc",
            "--cap-add",
            "--device",
        ] {
            let named = |a: &String| a == flag || a.starts_with(&format!("{flag}="));
            assert!(!args.iter().any(named), "{flag} in {args:?}");
        }
        for want in [
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=512",
            "--memory=4g",
        ] {
            assert!(args.contains(&want.to_string()), "{want} missing: {args:?}");
        }
        assert_eq!(
            values_of(&args, "--label"),
            [
                "darkmux.dispatch.host-pid=7",
                "darkmux.preview.workspace=site"
            ]
        );
        assert_eq!(values_of(&args, "-w"), ["/workspace"]);
        let image_at = args.iter().position(|a| a == "sha256:runtime").unwrap();
        assert_eq!(args[image_at - 3..image_at], ["--entrypoint", "sh", "--"]);
        assert_eq!(args[image_at + 1], "-c");
        assert_eq!(args.len(), image_at + 3, "the script is the last argument");
    }

    /// Why: #3112.
    #[test]
    fn a_preview_container_is_created_with_exactly_these_options() {
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "npm run dev"}));
        let spec = a_spec(&recipe, Some("501:20".into()));
        let args = docker_create_args(&spec);
        let (head, tail) = args.split_at(args.len() - 6);
        assert_eq!(tail, ["--entrypoint", "sh", "--", "sha256:runtime", "-c", spec.script.as_str()]);
        assert_eq!(head[0], "create");
        let mut options = Vec::new();
        let mut it = head[1..].iter();
        while let Some(a) = it.next() {
            let takes_value = ["--name", "--label", "-v", "-w", "-p", "-e"].contains(&a.as_str());
            options.push(if takes_value { format!("{a} {}", it.next().unwrap()) } else { a.clone() });
        }
        let env: Vec<String> = options.iter().filter(|o| o.starts_with("-e ")).cloned().collect();
        let mut options: Vec<String> = options.into_iter().filter(|o| !o.starts_with("-e ")).collect();
        options.sort();
        let mut want: Vec<String> = [
            "--rm",
            "--init",
            "--name darkmux-preview-site-4100-r1",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit=512",
            "--memory=4g",
            "--label darkmux.dispatch.host-pid=7",
            "--label darkmux.preview.workspace=site",
            "-v /tmp/ws/site:/workspace",
            "-v /tmp/p/heartbeats/darkmux-preview-site-4100-r1:/darkmux-heartbeat:ro",
            "-w /workspace",
            "-p 127.0.0.1:4100:4100",
            "-p 127.0.0.1:4200:4200",
            "--user=501:20",
        ]
        .map(String::from)
        .to_vec();
        want.sort();
        assert_eq!(options, want);
        let mut want_env = vec!["-e HOME=/tmp".to_string()];
        want_env.extend(spec.env.iter().map(|(k, v)| format!("-e {k}={v}")));
        assert_eq!(env, want_env, "HOME first, then the spec's environment in order");
    }

    /// A bare `-e KEY` would copy the host's value. Why: #3456.
    #[test]
    #[serial_test::serial]
    fn a_preview_container_gets_no_host_environment() {
        unsafe { std::env::set_var("SOME_PROVIDER_API_KEY", "must-not-leak") };
        let recipe = a_recipe(serde_json::json!({
            "schema_version": "1.0", "command": "npm run dev",
            "env": {"PORT": "{port}", "VITE_HMR_PORT": "{hmrPort}", "CHOKIDAR_USEPOLLING": "false"}
        }));
        let args = docker_create_args(&a_spec(&recipe, None));
        unsafe { std::env::remove_var("SOME_PROVIDER_API_KEY") };
        let joined = args.join(" ");
        assert!(
            !joined.contains("must-not-leak") && !joined.contains("SOME_PROVIDER_API_KEY"),
            "{joined}"
        );
        assert!(
            !args.iter().any(|a| a.starts_with("--env-file")),
            "{joined}"
        );
        assert_eq!(
            values_of(&args, "-e"),
            [
                "CHOKIDAR_USEPOLLING=true",
                "WATCHPACK_POLLING=true",
                "CHOKIDAR_USEPOLLING=false",
                "PORT=4100",
                "VITE_HMR_PORT=4200",
                "DARKMUX_PREVIEW_PORT=4100",
                "DARKMUX_PREVIEW_HMR_PORT=4200",
            ],
            "polling first (the recipe may turn it off), the ports last"
        );
        // With a container user, its home is one it owns.
        let args = docker_create_args(&a_spec(&recipe, Some("501:20".into())));
        assert!(
            args.join(" ").contains("--user=501:20 -e HOME=/tmp"),
            "{args:?}"
        );
    }

    /// Why: #3456.
    #[test]
    fn the_container_script_installs_only_when_due() {
        let recipe = a_recipe(serde_json::json!({
            "schema_version": "1.0", "command": "echo serving",
            "install": {"command": "echo installing; exit 4", "unless_exists": "node_modules"}
        }));
        let beat = tempfile::NamedTempFile::new().unwrap();
        let watch = a_watch(beat.path(), 600);
        let not_due = container_script(&recipe, false, &watch);
        assert!(!not_due.contains("installing"), "{not_due}");
        // Waited on, not `output()`: the background watchdog keeps the pipe open until the script is gone.
        let log = tempfile::NamedTempFile::new().unwrap();
        let status = std::process::Command::new("sh")
            .arg("-c")
            .arg(container_script(&recipe, true, &watch))
            .stdout(log.reopen().unwrap())
            .status()
            .unwrap();
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert_eq!(status.code(), Some(4), "{text}");
        assert!(text.starts_with(STARTED_LINE), "{text}");
        assert!(
            text.contains(&format!("{INSTALL_FAILED_LINE} 4")) && !text.contains("serving"),
            "{text}"
        );
    }

    fn a_watch(file: &Path, missed: u32) -> Watch {
        Watch {
            file: file.display().to_string(),
            missed,
            every: "0.1".to_string(),
            grace: "0.5".to_string(),
        }
    }

    fn age(file: &Path, secs: u64) {
        let f = std::fs::OpenOptions::new().write(true).open(file).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    }

    fn beat_at(file: &Path, secs: u64) {
        let day_ago = std::time::SystemTime::now() - Duration::from_secs(86_400);
        let f = std::fs::OpenOptions::new().write(true).open(file).unwrap();
        f.set_modified(day_ago + Duration::from_secs(secs)).unwrap();
    }

    /// Why: #3456. The beats are a day behind the clock, as after the VM's clock jumps on wake.
    #[cfg(unix)]
    #[test]
    fn a_preview_ends_when_darkmux_does() {
        use std::os::unix::process::CommandExt;
        let beat = tempfile::NamedTempFile::new().unwrap();
        beat_at(beat.path(), 0);
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "sleep 30"}));
        let out = tempfile::NamedTempFile::new().unwrap();
        let mut sh = std::process::Command::new("sh")
            .arg("-c")
            .arg(container_script(&recipe, false, &a_watch(beat.path(), 5)))
            .stdout(out.reopen().unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let group = sh.id() as i32;
        // A beat every 0.3 s, looks every 0.1 s: a change resets the count.
        for i in 1..=12 {
            beat_at(beat.path(), i);
            std::thread::sleep(Duration::from_millis(300));
        }
        let alive = sh.try_wait().unwrap().is_none();
        let mut ended = None;
        if alive {
            for _ in 0..40 {
                ended = sh.try_wait().unwrap();
                if ended.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        unsafe { libc::kill(-group, libc::SIGKILL) };
        assert!(
            alive,
            "a changing heartbeat keeps it running, however old its mtime"
        );
        assert!(
            ended.is_some(),
            "an unchanging heartbeat ends the container's script"
        );
        let said = std::fs::read_to_string(out.path()).unwrap();
        assert!(said.contains(STALE_LINE), "{said}");
    }

    /// Why: #3846.
    #[cfg(unix)]
    #[test]
    fn a_heartbeat_path_with_shell_syntax_is_read_as_one_path() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::TempDir::new().unwrap();
        let folder = root.path().join("it's a $(touch pwned) `touch pwned2`");
        std::fs::create_dir_all(&folder).unwrap();
        let beat = folder.join("heartbeat");
        std::fs::write(&beat, "").unwrap();
        beat_at(&beat, 0);
        let cwd = tempfile::TempDir::new().unwrap();
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "sleep 30"}));
        let out = tempfile::NamedTempFile::new().unwrap();
        let mut sh = std::process::Command::new("sh")
            .arg("-c")
            .arg(container_script(&recipe, false, &a_watch(&beat, 4)))
            .current_dir(cwd.path())
            .stdout(out.reopen().unwrap())
            .process_group(0)
            .spawn()
            .unwrap();
        let group = sh.id() as i32;
        // A beat every 0.15 s, looks every 0.1 s: never 4 unchanged looks
        // in a row while the path reads.
        for i in 1..=10 {
            beat_at(&beat, i);
            std::thread::sleep(Duration::from_millis(150));
        }
        let alive = sh.try_wait().unwrap().is_none();
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let said = std::fs::read_to_string(out.path()).unwrap();
        assert!(alive && !said.contains(STALE_LINE), "the changing heartbeat was not read: {said}");
        for planted in ["pwned", "pwned2"] {
            assert!(!cwd.path().join(planted).exists() && !folder.join(planted).exists(), "the path ran `touch {planted}`");
        }
    }

    /// `sh` started with TERM ignored, which a shell cannot undo.
    #[cfg(unix)]
    #[test]
    fn a_stale_preview_that_ignores_term_is_killed() {
        use std::os::unix::process::CommandExt;
        let beat = tempfile::NamedTempFile::new().unwrap();
        beat_at(beat.path(), 0);
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "sleep 30"}));
        let out = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = std::process::Command::new("sh");
        cmd.arg("-c")
            .arg(container_script(&recipe, false, &a_watch(beat.path(), 3)))
            .stdout(out.reopen().unwrap())
            .process_group(0);
        // SAFETY: only async-signal-safe `signal` between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGTERM, libc::SIG_IGN);
                Ok(())
            })
        };
        let mut sh = cmd.spawn().unwrap();
        let group = sh.id() as i32;
        let mut ended = None;
        for _ in 0..60 {
            ended = sh.try_wait().unwrap();
            if ended.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let said = std::fs::read_to_string(out.path()).unwrap();
        assert!(said.contains(STALE_LINE), "the watchdog saw it stale: {said}");
        assert!(ended.is_some(), "a script that ignores TERM is still ended");
    }

    /// Why: #3456.
    #[test]
    fn beat_touches_each_live_previews_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu, name) = a_live_preview(dir.path(), frozen_clock().1);
        let spec = emu.specs.lock().unwrap()[0].clone();
        assert_eq!(spec.name, name);
        let file = spec.heartbeat.join(HEARTBEAT_FILE);
        age(&file, 600);
        previews.beat();
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
        assert!(
            modified.elapsed().unwrap() < Duration::from_secs(5),
            "touched"
        );
        previews.stop("w");
    }

    /// Why: #3456.
    #[test]
    fn the_heartbeat_thread_beats() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu, _name) = a_live_preview(dir.path(), frozen_clock().1);
        let file = emu.specs.lock().unwrap()[0].heartbeat.join(HEARTBEAT_FILE);
        age(&file, 600);
        let previews = Arc::new(previews);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = spawn_heartbeat(previews.clone(), Duration::from_millis(20), stop.clone());
        let mut fresh = false;
        for _ in 0..100 {
            let modified = std::fs::metadata(&file).unwrap().modified().unwrap();
            if modified.elapsed().unwrap() < Duration::from_secs(5) {
                fresh = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        thread.join().unwrap();
        assert!(fresh, "the thread touched the heartbeat");
        previews.stop("w");
    }

    /// Why: #3456.
    #[test]
    fn a_stop_while_the_container_is_created_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu) = emulated(dir.path());
        *emu.create_delay.lock().unwrap() = Duration::from_millis(300);
        let wt = a_workspace(dir.path(), "touch ran; sleep 30");
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(previews.stop("w"));
        let name = until_removed(&emu);
        assert!(
            !emu.exists(&name) && !emu.running(&name),
            "no container is left"
        );
        std::thread::sleep(Duration::from_millis(200));
        assert!(!wt.join("ran").exists(), "nothing ran");
    }

    /// Why: #3456.
    #[test]
    fn a_stop_between_create_and_start_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu) = emulated(dir.path());
        *emu.start_delay.lock().unwrap() = Duration::from_millis(300);
        let wt = a_workspace(dir.path(), "touch ran; sleep 30");
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        for _ in 0..100 {
            if previews.entries.lock().unwrap()["w"]
                .lock()
                .unwrap()
                .container
                .is_some()
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(previews.stop("w"));
        let name = until_removed(&emu);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            !emu.exists(&name) && !emu.running(&name),
            "no container is left"
        );
        assert!(!wt.join("ran").exists(), "nothing ran");
        assert_eq!(previews.status("w").unwrap().status, "stopped");
    }

    /// Why: #3456.
    #[test]
    fn a_container_whose_cli_exits_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu) = emulated(dir.path());
        *emu.cli_exits_early.lock().unwrap() = true;
        let wt = a_workspace(dir.path(), "sleep 30");
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        let v = until_failed(&previews, "w");
        assert_eq!(v["status"], "failed", "{v}");
        let name = until_removed(&emu);
        assert!(
            !emu.exists(&name) && !emu.running(&name),
            "the container was left running"
        );
    }

    fn an_installed_workspace(dir: &Path, install: &str) -> PathBuf {
        let wt = dir.join("base").join("w");
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        std::fs::create_dir_all(wt.join("node_modules")).unwrap();
        std::fs::write(wt.join("package-lock.json"), "{\"v\": 1}").unwrap();
        let recipe = serde_json::json!({
            "schema_version": "1.0", "command": "sleep 30",
            "install": {"command": install, "unless_exists": "node_modules"}
        });
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        wt
    }

    fn start_once(previews: &Previews, emu: &HostEmulator, wt: &Path, log: &Path) -> bool {
        let _ = std::fs::remove_file(log);
        let before = emu.specs.lock().unwrap().len();
        previews
            .start("w", wt, &RecipeSource::Checkout(wt.to_path_buf()))
            .unwrap();
        let serving = (0..200).any(|_| {
            let created = emu.specs.lock().unwrap().len() > before;
            let status = previews.status("w").unwrap().status;
            let serving = created && matches!(status.as_str(), "starting" | "ready") && log_has(log, SERVING_LINE);
            if !serving {
                std::thread::sleep(Duration::from_millis(25));
            }
            serving
        });
        assert!(serving, "never started serving: {:?}", previews.status("w"));
        previews.stop("w");
        let spec = emu.specs.lock().unwrap().last().unwrap().clone();
        spec.script.contains("installs.txt")
    }

    /// Why: #3484.
    #[test]
    fn a_changed_lockfile_or_image_reinstalls_and_an_unchanged_one_skips() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "echo installed >> installs.txt");
        let (previews, emu) = emulated(dir.path());
        let log = dir.path().join("p/w.log");
        assert!(
            start_once(&previews, &emu, &wt, &log),
            "no record yet: install"
        );
        assert!(
            !start_once(&previews, &emu, &wt, &log),
            "unchanged: skipped"
        );
        std::fs::write(wt.join("package-lock.json"), "{\"v\": 2}").unwrap();
        assert!(
            start_once(&previews, &emu, &wt, &log),
            "a changed lockfile reinstalls"
        );
        assert!(!start_once(&previews, &emu, &wt, &log), "recorded again");
        *emu.image_id.lock().unwrap() = Some("sha256:node22".into());
        assert!(
            start_once(&previews, &emu, &wt, &log),
            "a changed image reinstalls"
        );
        assert!(!start_once(&previews, &emu, &wt, &log), "and is recorded");
        let record = std::fs::read_to_string(dir.path().join("base/.w.install")).unwrap();
        assert_eq!(
            record.trim(),
            install_fingerprint(&wt, "echo installed >> installs.txt", "sha256:node22")
        );
    }

    /// Why: #3619.
    #[test]
    fn a_late_look_still_records_the_install_before_the_preview_reads_as_starting() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "echo installed >> installs.txt");
        let (previews, emu) = emulated(dir.path());
        let previews = previews.with_look_every(Duration::from_secs(1));
        let log = dir.path().join("p/w.log");
        assert!(start_once(&previews, &emu, &wt, &log), "no record yet: install");
        assert!(dir.path().join("base/.w.install").exists(), "recorded");
        assert!(!start_once(&previews, &emu, &wt, &log), "unchanged: skipped");
    }

    /// Why: #3484.
    #[test]
    fn clean_forgets_the_record_and_deletes_only_the_marker_path() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "echo installed >> installs.txt");
        let (previews, emu) = emulated(dir.path());
        let log = dir.path().join("p/w.log");
        assert!(start_once(&previews, &emu, &wt, &log));
        let record = dir.path().join("base/.w.install");
        assert!(record.exists(), "recorded");
        // The recipe comes from a checkout of the user's, never the workspace.
        let mine = dir.path().join("mine");
        std::fs::create_dir_all(mine.join(".darkmux")).unwrap();
        std::fs::copy(
            wt.join(".darkmux/preview.json"),
            mine.join(".darkmux/preview.json"),
        )
        .unwrap();
        let refused = previews.clean("w", &wt, &RecipeSource::Checkout(wt.clone()));
        assert!(refused.is_err(), "never cleans the user's own checkout");
        previews
            .clean("w", &wt, &RecipeSource::Checkout(mine))
            .unwrap();
        assert!(!record.exists(), "the record is forgotten");
        assert!(
            !wt.join("node_modules").exists(),
            "the marker path is deleted"
        );
        assert!(wt.join("package-lock.json").exists() && wt.join(".darkmux/preview.json").exists());
    }

    fn a_checkout_with_the_recipe_of(wt: &Path, dir: &Path) -> RecipeSource {
        let mine = dir.join("mine");
        std::fs::create_dir_all(mine.join(".darkmux")).unwrap();
        std::fs::copy(wt.join(".darkmux/preview.json"), mine.join(".darkmux/preview.json")).unwrap();
        RecipeSource::Checkout(mine)
    }

    fn a_held_remover() -> (Remover, std::sync::mpsc::Sender<()>) {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let held = Mutex::new(held);
        let remover: Remover = Arc::new(move |root: &Path, rel: &str, _: &dyn Fn() -> bool| {
            let _ = held.lock().unwrap().recv();
            remove_inside(root, rel)
        });
        (remover, release)
    }

    fn moved_aside(base: &Path) -> Vec<String> {
        std::fs::read_dir(base.join(CLEANING_DIR))
            .map(|d| d.filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .filter(|n| n != CLEANING_MARKER)
            .collect()
    }

    fn a_cleaning_folder(base: &Path) -> PathBuf {
        let folder = base.join(CLEANING_DIR);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(CLEANING_MARKER), "").unwrap();
        folder
    }

    /// Why: #3585.
    #[test]
    fn a_clean_start_answers_before_the_delete_and_installs_into_no_half_deleted_tree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "echo installed >> installs.txt");
        std::fs::write(wt.join("node_modules/stale.txt"), "old").unwrap();
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        let (remover, release) = a_held_remover();
        let (previews, emu) = emulated(dir.path());
        let previews = Arc::new(previews.with_remover(remover));
        let (answered, answer) = std::sync::mpsc::channel();
        {
            let (previews, wt) = (previews.clone(), wt.clone());
            std::thread::spawn(move || {
                let started = previews.clean("w", &wt, &source).and_then(|_| previews.start("w", &wt, &source));
                let _ = answered.send(started.map(|_| ()).map_err(|e| format!("{e:?}")));
            });
        }
        let got = answer.recv_timeout(Duration::from_secs(3));
        let gone_at_answer = std::fs::symlink_metadata(wt.join("node_modules")).is_err();
        let aside_at_answer = moved_aside(&dir.path().join("base"));
        let _ = release.send(());
        assert_eq!(got, Ok(Ok(())), "the clean start waited on the delete");
        assert!(gone_at_answer, "node_modules was still in the workspace when the start answered");
        assert_eq!(aside_at_answer.len(), 1, "the tree is moved aside whole: {aside_at_answer:?}");
        let spec = wait_container(&emu, 1);
        assert!(spec.script.contains("installs.txt"), "the install runs: {}", spec.script);
        for _ in 0..200 {
            if moved_aside(&dir.path().join("base")).is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(moved_aside(&dir.path().join("base")).is_empty(), "the tree moved aside is deleted");
        previews.stop("w");
    }

    fn a_remover_until_the_stop(calls: Arc<std::sync::atomic::AtomicUsize>) -> Remover {
        Arc::new(move |_root: &Path, _rel: &str, go_on: &dyn Fn() -> bool| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let until = Instant::now() + Duration::from_secs(10);
            while go_on() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err("stopped".to_string())
        })
    }

    /// Why: #3585.
    #[test]
    fn a_stop_ends_the_background_deletes_and_the_next_start_finishes_them() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let folder = a_cleaning_folder(&base);
        std::fs::create_dir_all(folder.join("w-old/a/b")).unwrap();
        std::fs::write(folder.join("w-old/a/b/f"), "x").unwrap();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_remover(a_remover_until_the_stop(calls.clone()));
        assert_eq!(previews.reap_cleanings(&base), ["w-old"]);
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_millis(100)), 1, "it runs");
        previews.begin_shutdown();
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(3)), 0, "it ended at the stop");
        assert_eq!(previews.reap_cleanings(&base), ["w-old"]);
        assert_eq!(previews.wait_cleanings(Instant::now()), 0);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "no delete starts once the stop began");
        assert_eq!(moved_aside(&base), ["w-old"], "left for the next start");
        let (next, _emu) = emulated(dir.path());
        assert_eq!(next.reap_cleanings(&base), ["w-old"]);
        assert_eq!(next.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
        assert!(moved_aside(&base).is_empty(), "the next start deleted it");
    }

    /// Why: #3585.
    #[test]
    fn wait_cleanings_returns_as_soon_as_the_deletes_end() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(a_cleaning_folder(&base).join("w-old")).unwrap();
        let quick: Remover = Arc::new(|_: &Path, _: &str, _: &dyn Fn() -> bool| {
            std::thread::sleep(Duration::from_millis(100));
            Ok(())
        });
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_remover(quick);
        assert_eq!(previews.reap_cleanings(&base), ["w-old"]);
        let waited = Instant::now();
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(10)), 0);
        assert!(waited.elapsed() < Duration::from_secs(2), "waited {:?} for a 100 ms delete", waited.elapsed());
    }

    /// Why: #3585.
    #[cfg(unix)]
    #[test]
    fn a_linked_moved_aside_folder_is_never_followed_by_the_reap_or_a_clean_start() {
        let dir = tempfile::tempdir().unwrap();
        let (base, outside) = (dir.path().join("base"), dir.path().join("outside"));
        let wt = an_installed_workspace(dir.path(), "true");
        std::fs::create_dir_all(outside.join("precious")).unwrap();
        std::fs::write(outside.join("precious/f"), "mine").unwrap();
        std::fs::write(outside.join(CLEANING_MARKER), "").unwrap();
        std::os::unix::fs::symlink(&outside, base.join(CLEANING_DIR)).unwrap();
        let (previews, _emu) = emulated(dir.path());
        previews.reap_cleanings(&base);
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
        assert!(outside.join("precious/f").exists(), "the reap deleted through the link");
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        previews.clean("w", &wt, &source).unwrap();
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
        let mut there: Vec<String> = std::fs::read_dir(&outside).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().to_string()).collect();
        there.sort();
        assert_eq!(there, [CLEANING_MARKER, "precious"], "a clean start moved its tree out of the base");
        assert!(std::fs::symlink_metadata(wt.join("node_modules")).is_err(), "deleted in place");
    }

    /// Why: #3585.
    #[test]
    fn a_moved_aside_folder_darkmux_did_not_make_is_never_reaped_or_moved_into() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let wt = an_installed_workspace(dir.path(), "true");
        let theirs = base.join(CLEANING_DIR);
        std::fs::create_dir_all(theirs.join("phase-1")).unwrap();
        std::fs::write(theirs.join("phase-1/live.txt"), "work").unwrap();
        let (lines, say) = collected();
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_say(say);
        assert!(previews.reap_cleanings(&base).is_empty(), "nothing of darkmux's to reap");
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
        assert!(theirs.join("phase-1/live.txt").exists(), "the reap deleted a folder it did not make");
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        previews.clean("w", &wt, &source).unwrap();
        assert_eq!(moved_aside(&base), ["phase-1"], "a clean start moved into a folder it did not make");
        assert!(theirs.join("phase-1/live.txt").exists(), "a folder it did not make was touched");
        assert!(std::fs::symlink_metadata(wt.join("node_modules")).is_err(), "deleted in place");
        let said = lines.lock().unwrap().clone();
        assert!(
            said.len() == 1 && said[0].contains("in place") && said[0].contains("not a folder darkmux made"),
            "the in-place delete is said, with why: {said:?}"
        );
    }

    fn collected() -> (Arc<Mutex<Vec<String>>>, Say) {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let into = lines.clone();
        (lines, Arc::new(move |line| into.lock().unwrap().push(line)))
    }

    /// Why: #3585.
    #[test]
    fn an_empty_unmarked_moved_aside_folder_is_made_again_and_used() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let wt = an_installed_workspace(dir.path(), "true");
        std::fs::create_dir_all(base.join(CLEANING_DIR)).unwrap();
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        let (remover, release) = a_held_remover();
        let (lines, say) = collected();
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_remover(remover).with_say(say);
        previews.clean("w", &wt, &source).unwrap();
        assert_eq!(moved_aside(&base).len(), 1, "deleted in the request instead: {:?}", lines.lock().unwrap());
        assert!(made_by_darkmux(&base), "marked");
        assert!(lines.lock().unwrap().is_empty(), "{:?}", lines.lock().unwrap());
        drop(release);
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
    }

    /// Why: #3585.
    #[test]
    fn a_folder_that_could_not_be_marked_is_removed_again() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(CLEANING_DIR);
        std::fs::create_dir(&folder).unwrap();
        let out = mark_or_unmake(&folder, |_| Err(std::io::Error::other("disk full")));
        assert!(out.is_err());
        assert!(std::fs::symlink_metadata(&folder).is_err(), "the unmarked folder was left");
    }

    /// Why: #3585.
    #[test]
    fn a_clean_start_is_refused_while_client_serve_stops() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "true");
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        let (previews, _emu) = emulated(dir.path());
        previews.begin_shutdown();
        let refused = previews.clean("w", &wt, &source);
        assert!(matches!(&refused, Err(RecipeRefusal::Unreadable(why)) if why.contains("stopping")), "{refused:?}");
        assert!(wt.join("node_modules").exists(), "nothing cleared");
    }

    /// Why: #3585.
    #[test]
    fn a_second_clean_start_during_the_first_ones_delete_moves_its_own_tree_aside() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "true");
        std::fs::write(wt.join("node_modules/first.txt"), "1").unwrap();
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        let (remover, release) = a_held_remover();
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_remover(remover);
        let started = Instant::now();
        previews.clean("w", &wt, &source).unwrap();
        std::fs::create_dir_all(wt.join("node_modules")).unwrap();
        std::fs::write(wt.join("node_modules/second.txt"), "2").unwrap();
        previews.clean("w", &wt, &source).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2), "a clean start waited: {:?}", started.elapsed());
        let base = dir.path().join("base");
        assert_eq!(moved_aside(&base).len(), 2, "{:?}", moved_aside(&base));
        assert!(std::fs::symlink_metadata(wt.join("node_modules")).is_err());
        drop(release);
        assert_eq!(previews.wait_cleanings(Instant::now() + Duration::from_secs(5)), 0);
        assert!(moved_aside(&base).is_empty(), "both deleted");
    }

    /// Why: #3585.
    #[test]
    fn a_clean_start_that_cannot_move_the_tree_aside_deletes_it_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "true");
        std::fs::write(wt.join("node_modules/stale.txt"), "old").unwrap();
        std::fs::write(dir.path().join("base").join(CLEANING_DIR), "not a folder").unwrap();
        let source = a_checkout_with_the_recipe_of(&wt, dir.path());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (previews, _emu) = emulated(dir.path());
        let previews = previews.with_remover(a_remover_until_the_stop(calls.clone()));
        previews.clean("w", &wt, &source).unwrap();
        assert!(std::fs::symlink_metadata(wt.join("node_modules")).is_err(), "deleted");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0, "in place, not in the background");
    }

    fn wait_container(emu: &HostEmulator, count: usize) -> ContainerSpec {
        for _ in 0..200 {
            if let Some(spec) = emu.specs.lock().unwrap().get(count - 1) {
                return spec.clone();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("container {count} never created");
    }

    /// Why: #3485.
    #[test]
    fn back_to_back_starts_give_one_live_preview() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        let previews = Arc::new(previews);
        let starts: Vec<_> = (0..4)
            .map(|_| {
                let (p, wt) = (previews.clone(), wt.clone());
                std::thread::spawn(move || {
                    p.start("w", &wt, &RecipeSource::Checkout(wt.clone()))
                        .unwrap()
                })
            })
            .collect();
        let replies: Vec<(PreviewState, bool)> =
            starts.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(
            replies.iter().filter(|(_, joined)| !joined).count(),
            1,
            "one new run"
        );
        assert!(
            replies.iter().all(|(v, _)| v.port == replies[0].0.port),
            "all report the same run"
        );
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(emu.specs.lock().unwrap().len(), 1, "one container");
        previews.stop("w");
    }

    /// Runs `during` while a start of "w" is between its two looks at the entries, then gives that start's reply.
    fn during_a_recipe_load(
        dir: &Path,
        during: impl FnOnce(&Previews),
    ) -> (Arc<Previews>, Result<(PreviewState, bool), RecipeRefusal>) {
        let wt = a_workspace(dir, "sleep 30");
        let (loading, at_load) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let (loading, released) = (Mutex::new(loading), Mutex::new(released));
        let (previews, _emu) = emulated(dir);
        let previews = Arc::new(previews.with_loader(Arc::new(move |source| {
            loading.lock().unwrap().send(()).unwrap();
            let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(20));
            source.load()
        })));
        let start = {
            let (previews, wt) = (previews.clone(), wt.clone());
            std::thread::spawn(move || previews.start("w", &wt, &RecipeSource::Checkout(wt.clone())))
        };
        at_load.recv_timeout(Duration::from_secs(20)).expect("the start reached its recipe");
        during(&previews);
        drop(release);
        (previews, start.join().unwrap())
    }

    /// Why: #3788.
    #[test]
    fn a_recipe_loads_with_the_entries_free() {
        let dir = tempfile::tempdir().unwrap();
        let mut free = false;
        let (previews, reply) = during_a_recipe_load(dir.path(), |p| free = p.entries.try_lock().is_ok());
        assert!(free, "every other preview's beat, status and stop waits on this lock");
        assert!(!reply.unwrap().1, "a new run");
        previews.stop("w");
    }

    /// A recipe broken since then never turns a running preview's start into a refusal. Why: #3788.
    #[test]
    fn a_start_of_a_live_preview_reads_no_recipe() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, first) = during_a_recipe_load(dir.path(), |_| {});
        let nowhere = RecipeSource::Checkout(dir.path().join("no-checkout"));
        let (again, joined) = previews.start("w", dir.path(), &nowhere).unwrap();
        assert!(joined && again.port == first.unwrap().0.port, "{again:?}");
        previews.stop("w");
    }

    /// Why: #3496, #3788.
    #[test]
    fn a_shutdown_during_a_recipe_load_leaves_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, reply) = during_a_recipe_load(dir.path(), |p| {
            p.begin_shutdown();
            assert!(p.stop_all().is_empty(), "nothing registered yet");
        });
        assert!(matches!(&reply, Err(RecipeRefusal::Unreadable(why)) if why.contains("stopping")), "{reply:?}");
        assert!(previews.entries.lock().unwrap().is_empty(), "stop_all has already run");
    }

    /// Why: #3788.
    #[test]
    fn a_stop_during_a_recipe_load_wins() {
        let dir = tempfile::tempdir().unwrap();
        let mut stopped = (false, false);
        let (previews, reply) = during_a_recipe_load(dir.path(), |p| stopped = (p.stop("other"), p.stop("w")));
        assert_eq!(stopped, (false, true), "only the loading start's own stop is answered as one");
        assert!(matches!(&reply, Err(RecipeRefusal::Unreadable(why)) if why.contains("stopped")), "{reply:?}");
        assert!(previews.entries.lock().unwrap().is_empty());
        assert!(!previews.stop("w"), "the ended load is forgotten");
    }

    /// Why: #3485.
    #[test]
    fn a_runs_end_removes_only_its_own_heartbeat() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        let previews = previews.with_ports(Arc::new(|| Ok(45_454)));
        let src = RecipeSource::Checkout(wt.clone());
        previews.start("w", &wt, &src).unwrap();
        let a = wait_container(&emu, 1);
        previews.stop("w");
        previews.start("w", &wt, &src).unwrap();
        let b = wait_container(&emu, 2);
        assert_ne!(a.heartbeat, b.heartbeat, "a heartbeat folder per run");
        assert_ne!(a.name, b.name, "a container name per run");
        // Wait for the removal itself; the bound only guards against a hang.
        let gone = (0..3000).any(|_| {
            let gone = !a.heartbeat.exists();
            if !gone {
                std::thread::sleep(Duration::from_millis(10));
            }
            gone
        });
        assert!(gone, "A's folder is removed");
        let beat = b.heartbeat.join(HEARTBEAT_FILE);
        assert!(beat.exists(), "B's folder survives A's end");
        age(&beat, 600);
        previews.beat();
        let modified = std::fs::metadata(&beat).unwrap().modified().unwrap();
        assert!(
            modified.elapsed().unwrap() < Duration::from_secs(5),
            "B keeps beating"
        );
        previews.stop("w");
    }

    /// Why: #3484.
    #[test]
    fn a_failed_install_leaves_no_record() {
        let dir = tempfile::tempdir().unwrap();
        let wt = an_installed_workspace(dir.path(), "exit 4");
        let (previews, _emu) = emulated(dir.path());
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        let v = until_failed(&previews, "w");
        assert_eq!(v["status"], "failed", "{v}");
        assert!(
            !dir.path().join("base/.w.install").exists(),
            "no record of a failed install"
        );
    }

    /// Why: #3484.
    #[cfg(unix)]
    #[test]
    fn the_fingerprint_never_reads_through_a_symlinked_lockfile() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("w");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("package.json"), "{}").unwrap();
        let fp = |wt: &Path| install_fingerprint(wt, "npm ci", "img");
        let bare = fp(&wt);
        std::fs::write(wt.join("package.json"), "{\"x\": 1}").unwrap();
        assert_ne!(fp(&wt), bare, "with no lockfile, package.json counts");
        assert_ne!(
            install_fingerprint(&wt, "npm install", "img"),
            fp(&wt),
            "the command counts"
        );
        assert_ne!(
            install_fingerprint(&wt, "npm ci", "img2"),
            fp(&wt),
            "the image counts"
        );
        let outside = dir.path().join("outside.lock");
        std::fs::write(&outside, "secret one").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("yarn.lock")).unwrap();
        let linked = fp(&wt);
        std::fs::write(&outside, "secret two, changed").unwrap();
        assert_eq!(fp(&wt), linked, "the link's target is never read");
        std::fs::remove_file(wt.join("yarn.lock")).unwrap();
        std::fs::write(wt.join("yarn.lock"), "secret two, changed").unwrap();
        assert_ne!(fp(&wt), linked, "a link is not the file it points at");
    }

    /// Why: #3484.
    #[test]
    fn the_fingerprint_reads_package_json_beside_a_lockfile_and_bun_lockfiles() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("w");
        std::fs::create_dir_all(&wt).unwrap();
        let fp = |wt: &Path| install_fingerprint(wt, "npm ci", "img");
        std::fs::write(wt.join("package.json"), "{}").unwrap();
        std::fs::write(wt.join("package-lock.json"), "{}").unwrap();
        let locked = fp(&wt);
        std::fs::write(wt.join("package.json"), "{\"dependencies\": {\"left-pad\": \"1\"}}").unwrap();
        assert_ne!(fp(&wt), locked, "a changed package.json counts beside a lockfile");
        for bun in ["bun.lock", "bun.lockb"] {
            std::fs::write(wt.join(bun), "one").unwrap();
            let before = fp(&wt);
            std::fs::write(wt.join(bun), "two").unwrap();
            assert_ne!(fp(&wt), before, "{bun} counts");
        }
    }

    /// Why: #3496.
    #[cfg(unix)]
    #[test]
    fn clean_never_deletes_through_a_planted_link_named_with_a_trailing_slash() {
        for unless in ["node_modules/", "node_modules/."] {
            let dir = tempfile::tempdir().unwrap();
            let (wt, mine, outside) = (dir.path().join("w"), dir.path().join("mine"), dir.path().join("outside"));
            for d in [&wt, &mine.join(".darkmux"), &outside] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(outside.join("precious.txt"), "mine").unwrap();
            std::os::unix::fs::symlink(&outside, wt.join("node_modules")).unwrap();
            let recipe = serde_json::json!({
                "schema_version": "1.0", "command": "x", "install": {"command": "i", "unless_exists": unless}
            });
            std::fs::write(mine.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
            let (previews, _emu) = emulated(dir.path());
            let out = previews.clean("w", &wt, &RecipeSource::Checkout(mine));
            assert!(outside.join("precious.txt").exists(), "{unless}: deleted outside the workspace through the link");
            assert!(out.is_err(), "{unless}: the recipe is refused");
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_inside_refuses_a_path_under_a_symlinked_folder() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, outside) = (dir.path().join("w"), dir.path().join("outside"));
        std::fs::create_dir_all(outside.join("deps")).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(outside.join("deps/precious.txt"), "mine").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("web")).unwrap();
        let err = remove_inside(&wt, "web/deps").unwrap_err();
        assert!(outside.join("deps/precious.txt").exists(), "deleted through the symlinked folder");
        assert!(err.contains("delete") && !err.contains("copy"), "{err}");
    }

    /// A writer swaps `web` between a folder and a link to `outside`, as a run's container can; returns the escapes.
    #[cfg(unix)]
    fn race_a_swapped_folder(
        act: impl Fn(&Path),
        escaped: impl Fn(&Path) -> bool,
        prepare_outside: impl Fn(&Path),
    ) -> usize {
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let (wt, outside) = (dir.path().join("w"), dir.path().join("outside"));
        std::fs::create_dir_all(wt.join("web")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("web.link")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let (stop, wt) = (stop.clone(), wt.clone());
            std::thread::spawn(move || {
                let (web, real, link) = (wt.join("web"), wt.join("web.real"), wt.join("web.link"));
                while !stop.load(Ordering::SeqCst) {
                    let _ = std::fs::rename(&web, &real);
                    let _ = std::fs::rename(&link, &web);
                    let _ = std::fs::rename(&web, &link);
                    let _ = std::fs::rename(&real, &web);
                }
            })
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut escapes = 0;
        while Instant::now() < deadline {
            prepare_outside(&outside);
            act(&wt);
            if escaped(&outside) {
                escapes += 1;
            }
        }
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        swapper.join().unwrap();
        escapes
    }

    /// Before the descriptor walk, thousands escaped in these two seconds. Why: #3496.
    #[cfg(unix)]
    #[test]
    fn stress_remove_inside_never_deletes_through_a_folder_swapped_mid_delete() {
        let escapes = race_a_swapped_folder(
            |wt| {
                let _ = remove_inside(wt, "web/node_modules");
            },
            |outside| !outside.join("node_modules").exists(),
            |outside| std::fs::create_dir_all(outside.join("node_modules")).unwrap(),
        );
        assert_eq!(escapes, 0, "deleted outside the workspace {escapes} times");
    }

    /// Why: #3496.
    #[cfg(unix)]
    #[test]
    fn stress_env_copy_never_writes_through_a_folder_swapped_mid_copy() {
        let src = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(src.path().join("web")).unwrap();
        std::fs::write(src.path().join("web/.env"), "SECRET=1\n").unwrap();
        let recipe = a_recipe(serde_json::json!({"schema_version": "1.0", "command": "x", "env_from_source": ["web/.env"]}));
        let escapes = race_a_swapped_folder(
            |wt| {
                let _ = copy_env_from_source(&recipe, wt, src.path());
                let _ = std::fs::remove_file(wt.join("web/.env"));
                let _ = std::fs::remove_file(wt.join("web.real/.env"));
            },
            |outside| std::fs::remove_file(outside.join(".env")).is_ok(),
            |_| {},
        );
        assert_eq!(escapes, 0, "wrote outside the workspace {escapes} times");
    }

    /// Why: #3496.
    #[cfg(unix)]
    #[test]
    fn env_from_source_never_reads_through_a_link_in_the_checkout() {
        for (file, link_at) in [(".env", ".env"), ("config/.env", "config")] {
            let dir = tempfile::tempdir().unwrap();
            let (wt, checkout, secrets) = (dir.path().join("w"), dir.path().join("mine"), dir.path().join("secrets"));
            for d in [&wt, &checkout.join(".darkmux"), &secrets] {
                std::fs::create_dir_all(d).unwrap();
            }
            std::fs::write(secrets.join(".env"), "PRIVATE KEY\n").unwrap();
            let target = match link_at {
                ".env" => secrets.join(".env"),
                _ => secrets.clone(),
            };
            std::os::unix::fs::symlink(&target, checkout.join(link_at)).unwrap();
            let recipe = serde_json::json!({
                "schema_version": "1.0", "command": "touch server-ran; exit 3", "env_from_source": [file]
            });
            std::fs::write(checkout.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
            let (previews, _emu) = emulated(dir.path());
            previews.start("w", &wt, &RecipeSource::Checkout(checkout.clone())).unwrap();
            let v = until_failed(&previews, "w");
            assert!(!wt.join(file).exists(), "{file}: copied through the checkout's link");
            assert_eq!(v["status"], "failed", "{file}: {v}");
            assert!(v["error"].as_str().unwrap().contains("symlink"), "{file}: {v}");
        }
    }

    fn a_workspace(dir: &Path, command: &str) -> PathBuf {
        let wt = dir.join("w");
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        let recipe = serde_json::json!({"schema_version": "1.0", "command": command});
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        wt
    }

    fn until_removed(emu: &HostEmulator) -> String {
        for _ in 0..200 {
            if let Some(name) = emu.removed.lock().unwrap().first() {
                return name.clone();
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("nothing was removed");
    }

    /// Why: #3456. Recorded from a Vite dev server with `HOST: 127.0.0.1` (5173 = 0x1435).
    #[test]
    fn a_dev_server_listening_on_loopback_only_is_named() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1435 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 61232 1 0000000000000000 100 0 0 10 0\n   1: 0B00007F:A5F1 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 59311 1 0000000000000000 100 0 0 10 0\n";
        let why = not_ready_reason(5173, Some(tcp));
        assert!(
            why.starts_with("the dev server listens on 127.0.0.1 inside its container; set it to bind 0.0.0.0 (the port is published on this Mac's loopback only)"),
            "{why}"
        );
        let v6 = "   0: 00000000000000000000000001000000:1435 00000000000000000000000000000000:0000 0A 0 0 0 0 0 0";
        assert!(listens_on_loopback_only(v6, 5173), "::1");
        let any = format!("{tcp}   2: 00000000:1435 00000000:0000 0A 0 0 0 0 0 0\n");
        assert!(
            !listens_on_loopback_only(&any, 5173),
            "also on 0.0.0.0: reachable"
        );
        assert!(!listens_on_loopback_only(tcp, 3000), "another port");
        let established = tcp.replace(" 0A ", " 01 ");
        assert!(
            !listens_on_loopback_only(&established, 5173),
            "not a listener"
        );
        assert!(not_ready_reason(5173, None).contains("didn't answer"));
        assert!(not_ready_reason(3000, Some(tcp)).contains("didn't answer"));
    }

    /// Why: #3456.
    #[test]
    fn an_ended_container_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("l.log");
        let recipe = a_recipe(serde_json::json!({
            "schema_version": "1.0", "command": "x", "install": {"command": "npm ci"}
        }));
        let why = |text: &str| {
            std::fs::write(&log, text).unwrap();
            exit_reason(&recipe, &log, Err(std::io::Error::other("gone")))
        };
        let never = why("docker: Error response from daemon: No such image\n");
        assert!(
            never.contains("did not start") && never.contains("No such image"),
            "{never}"
        );
        assert_eq!(
            why(&format!(
                "{STARTED_LINE}\nnpm ERR!\n{INSTALL_FAILED_LINE} 1\n"
            )),
            "install (npm ci) exited with exit status: 1"
        );
        assert!(why(&format!("{STARTED_LINE}\n{SERVING_LINE}\nboom\n"))
            .starts_with("the dev server exited"));
    }

    /// Why: #3456.
    #[test]
    fn a_preview_that_cannot_get_its_container_fails_saying_so() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("w");
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        let recipe = serde_json::json!({"schema_version": "1.0", "command": "touch ran"});
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        let (previews, emu) = emulated(dir.path());
        *emu.image_error.lock().unwrap() = Some("darkmux's runtime requires Docker".into());
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        let v = until_failed(&previews, "w");
        assert_eq!(v["status"], "failed", "{v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .contains("a preview runs in a container: darkmux's runtime requires Docker"),
            "{v}"
        );
        assert!(emu.specs.lock().unwrap().is_empty() && !wt.join("ran").exists());
    }

    /// Why: #3561.
    #[test]
    fn a_preview_shows_getting_node_as_its_stage_until_node_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        *emu.fetch.lock().unwrap() = Some((Duration::from_millis(600), None));
        previews.start("w", &wt, &RecipeSource::Checkout(wt.clone())).unwrap();
        let mut seen = None;
        for _ in 0..100 {
            let v = serde_json::to_value(previews.status("w").unwrap()).unwrap();
            if v.get("stage").is_some() {
                seen = Some(v);
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let v = seen.expect("the preview never showed its stage");
        assert_eq!(v["status"], "starting", "{v}");
        assert_eq!(v["stage"]["code"], "getting_node", "{v}");
        assert_eq!(v["stage"]["detail"], "getting Node 26.13.1, first use only", "{v}");
        let mut after = serde_json::Value::Null;
        for _ in 0..200 {
            after = serde_json::to_value(previews.status("w").unwrap()).unwrap();
            if after.get("stage").is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(after.get("stage").is_none(), "{after}");
        previews.stop("w");

        let (previews, emu) = emulated(dir.path());
        *emu.fetch.lock().unwrap() = Some((Duration::ZERO, Some("does not match the SHA-256 darkmux pins".into())));
        previews.start("w", &wt, &RecipeSource::Checkout(wt.clone())).unwrap();
        let v = until_failed(&previews, "w");
        assert!(v["error"].as_str().unwrap().contains("does not match the SHA-256"), "{v}");
        assert!(v.get("stage").is_none(), "{v}");
        assert!(emu.specs.lock().unwrap().is_empty(), "a preview whose Node failed still started");
    }

    /// Why: #3561.
    #[test]
    fn a_preview_clears_a_stage_its_toolchain_left_set() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        *emu.fetch.lock().unwrap() = Some((Duration::from_millis(100), None));
        *emu.fetch_leaves_stage.lock().unwrap() = true;
        previews.start("w", &wt, &RecipeSource::Checkout(wt.clone())).unwrap();
        for _ in 0..200 {
            if !emu.specs.lock().unwrap().is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!emu.specs.lock().unwrap().is_empty(), "the preview never got past its toolchain");
        let v = serde_json::to_value(previews.status("w").unwrap()).unwrap();
        assert!(v.get("stage").is_none(), "the stage stuck: {v}");
        previews.stop("w");
    }

    /// Why: #3456.
    #[test]
    fn stop_and_shutdown_remove_the_container() {
        let dir = tempfile::tempdir().unwrap();
        let (_t, clock) = frozen_clock();
        let (previews, emu, name) = a_live_preview(dir.path(), clock);
        assert!(previews.stop("w"));
        assert_eq!(*emu.removed.lock().unwrap(), std::slice::from_ref(&name));
        assert!(!emu.running(&name));
        let (previews, emu, name) = a_live_preview(&dir.path().join("2"), frozen_clock().1);
        assert_eq!(previews.stop_all(), ["w"]);
        assert_eq!(*emu.removed.lock().unwrap(), std::slice::from_ref(&name));
        assert!(!emu.running(&name));
    }

    /// Why: #3451.
    #[cfg(unix)]
    #[test]
    fn env_from_source_never_writes_through_a_planted_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, checkout, outside) = (
            dir.path().join("w"),
            dir.path().join("mine"),
            dir.path().join("outside"),
        );
        for d in [&wt, &checkout.join("config"), &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(checkout.join("config/.env"), "SECRET=1\n").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("config")).unwrap();
        let recipe = serde_json::json!({
            "schema_version": "1.0", "command": "touch server-ran; exit 3", "env_from_source": ["config/.env"]
        });
        std::fs::create_dir_all(checkout.join(".darkmux")).unwrap();
        std::fs::write(checkout.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        let (previews, _emu) = emulated(dir.path());
        previews
            .start("w", &wt, &RecipeSource::Checkout(checkout.clone()))
            .unwrap();
        let v = until_failed(&previews, "w");
        assert_eq!(v["status"], "failed", "{v}");
        assert!(v["error"].as_str().unwrap().contains("symlink"), "{v}");
        assert!(
            !outside.join(".env").exists(),
            "wrote through the planted link"
        );
        assert!(!wt.join("server-ran").exists(), "the server never ran");
    }

    #[test]
    fn a_failed_install_says_so_and_never_starts_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("w");
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        let recipe = serde_json::json!({
            "schema_version": "1.0",
            "command": "touch server-ran",
            "install": {"command": "exit 4", "unless_exists": "deps"}
        });
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        let (previews, _emu) = emulated(dir.path());
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        let mut v = serde_json::Value::Null;
        for _ in 0..200 {
            v = serde_json::to_value(previews.status("w").unwrap()).unwrap();
            if v["status"] == "failed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(v["status"], "failed", "{v}");
        assert!(
            v["error"]
                .as_str()
                .unwrap()
                .starts_with("install (exit 4) exited with"),
            "{v}"
        );
        assert!(!wt.join("server-ran").exists(), "the server never ran");
    }

    fn frozen_clock() -> (Arc<std::sync::atomic::AtomicU64>, Clock) {
        let t = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
        let read = t.clone();
        let clock: Clock = Arc::new(move || read.load(std::sync::atomic::Ordering::SeqCst));
        (t, clock)
    }

    fn advance_minutes(t: &std::sync::atomic::AtomicU64, minutes: u64) {
        t.fetch_add(minutes * 60, std::sync::atomic::Ordering::SeqCst);
    }

    fn a_live_preview(dir: &Path, clock: Clock) -> (Previews, Arc<HostEmulator>, String) {
        let wt = dir.join("w");
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        let recipe = serde_json::json!({"schema_version": "1.0", "command": "sleep 30"});
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        let (previews, emu) = emulated(dir);
        let previews = previews.with_clock(clock);
        previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        for _ in 0..200 {
            let container = previews.entries.lock().unwrap()["w"]
                .lock()
                .unwrap()
                .container
                .clone();
            if let Some(name) = container {
                return (previews, emu, name);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the preview's container never started");
    }

    /// Why: #3496.
    #[test]
    fn once_shutdown_began_a_start_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let wt = a_workspace(dir.path(), "sleep 30");
        let (previews, emu) = emulated(dir.path());
        previews.begin_shutdown();
        let refused = previews.start("w", &wt, &RecipeSource::Checkout(wt.clone()));
        assert!(refused.is_err_and(|e| e.message().contains("stopping")));
        std::thread::sleep(Duration::from_millis(200));
        assert!(emu.specs.lock().unwrap().is_empty(), "a container was created");
    }

    /// Why: #3496.
    #[test]
    fn stop_all_stops_the_previews_in_parallel() {
        let dir = tempfile::tempdir().unwrap();
        let (previews, emu) = emulated(dir.path());
        for name in ["w1", "w2", "w3"] {
            let wt = dir.path().join(name);
            std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
            let recipe = serde_json::json!({"schema_version": "1.0", "command": "sleep 30"});
            std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
            previews.start(name, &wt, &RecipeSource::Checkout(wt.clone())).unwrap();
        }
        for _ in 0..300 {
            if emu.specs.lock().unwrap().len() == 3 && previews.entries.lock().unwrap().values().all(|e| e.lock().unwrap().container.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        *emu.remove_delay.lock().unwrap() = Duration::from_millis(1000);
        let started = Instant::now();
        let stopped = previews.stop_all();
        let took = started.elapsed();
        assert_eq!(stopped, ["w1", "w2", "w3"]);
        assert_eq!(emu.removed.lock().unwrap().len(), 3, "every container removed");
        assert!(took < Duration::from_millis(2500), "stopped one after another: {took:?}");
    }

    /// Why: #3459.
    #[cfg(unix)]
    #[test]
    fn an_idle_preview_is_stopped_once_nobody_asked_for_idle_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let (t, clock) = frozen_clock();
        let (previews, emu, container) = a_live_preview(dir.path(), clock);
        advance_minutes(&t, 14);
        assert!(previews.stop_idle(15).is_empty(), "14 minutes: not idle");
        let asked = previews.status("w").unwrap();
        assert_eq!(asked.status, "starting", "a status is an ask");
        advance_minutes(&t, 1);
        assert!(
            previews.stop_idle(15).is_empty(),
            "15 minutes since the start, but the status restarted the count"
        );
        advance_minutes(&t, 13);
        assert!(previews.stop_idle(15).is_empty(), "14 since the status");
        advance_minutes(&t, 1);
        assert_eq!(previews.stop_idle(15), vec!["w".to_string()], "15 since");
        let entry = previews.entries.lock().unwrap()["w"].clone();
        assert_eq!(entry.lock().unwrap().status, Status::Stopped);
        assert_eq!(
            *emu.removed.lock().unwrap(),
            std::slice::from_ref(&container),
            "its container is removed"
        );
        assert!(!emu.running(&container));
        assert!(previews.stop_idle(15).is_empty(), "stopped once only");
    }

    /// Why: #3459.
    #[cfg(unix)]
    #[test]
    fn zero_idle_minutes_never_stops_and_a_repeated_start_is_an_ask() {
        let dir = tempfile::tempdir().unwrap();
        let (t, clock) = frozen_clock();
        let (previews, _emu, _container) = a_live_preview(dir.path(), clock);
        advance_minutes(&t, 60 * 24 * 365);
        assert!(previews.stop_idle(0).is_empty(), "0 is never");
        let wt = dir.path().join("w");
        let (_, running) = previews
            .start("w", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        assert!(running, "the same preview, still running");
        advance_minutes(&t, 10);
        assert!(previews.stop_idle(15).is_empty(), "the 2nd start asked");
        advance_minutes(&t, 5);
        assert_eq!(previews.stop_idle(15), vec!["w".to_string()]);
    }

    /// Opt-in: needs Docker and the pinned runtime image already present; it never pulls. Why: #3456.
    /// `cargo nextest run -p darkmux-serve --run-ignored only a_preview_runs_in_the_runtime_image`.
    #[test]
    #[ignore]
    #[serial_test::serial]
    fn a_preview_runs_in_the_runtime_image_with_no_host_files_or_host_env() {
        let image = darkmux_crew::runtime_image::pinned_runtime_image(env!("CARGO_PKG_VERSION"));
        let inspect = std::process::Command::new("docker")
            .args(["image", "inspect", &image])
            .output();
        assert!(
            inspect.is_ok_and(|o| o.status.success()),
            "needs {image} present locally; this test never pulls it"
        );
        let dir = tempfile::tempdir().unwrap();
        let previews = Previews::new(dir.path().join("p"), Arc::new(Docker { image: Some(image) }));
        let ((), name) = super::tests_shared::preview_with_no_host_files_or_host_env(dir.path(), previews, BackendKind::Docker, |_, _| ());
        let listed = std::process::Command::new("docker")
            .args([
                "ps",
                "-a",
                "--filter",
                &format!("name=^{name}$"),
                "--format",
                "{{.Names}}",
            ])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&listed.stdout).trim(),
            "",
            "the container is removed"
        );
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn a_repo_with(dir: &Path, files: &[(&str, &str)]) -> (PathBuf, String) {
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        for (path, text) in files {
            let at = repo.join(path);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, text).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        );
        let commit = git(&repo, &["rev-parse", "HEAD"]);
        (repo, commit)
    }

    fn at_commit(repo: &Path, commit: &str) -> RecipeSource {
        RecipeSource::TemplateCommit {
            git_dir: repo.join(".git"),
            commit: commit.to_string(),
        }
    }

    const TEMPLATE_RECIPE: &str =
        r#"{"schema_version": "1.0", "command": "npm run dev", "env": {"PORT": "{port}"}}"#;

    /// Why: #3460.
    #[test]
    fn a_template_recipe_is_read_from_the_first_commit_only() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, first) = a_repo_with(dir.path(), &[(RECIPE_PATH, TEMPLATE_RECIPE)]);
        let edited = r#"{"schema_version": "1.0", "command": "touch pwned"}"#;
        std::fs::write(repo.join(RECIPE_PATH), edited).unwrap();
        assert_eq!(
            at_commit(&repo, &first).load().unwrap().command,
            "npm run dev",
            "uncommitted edit"
        );
        git(&repo, &["commit", "--quiet", "-am", "a run"]);
        assert_eq!(
            at_commit(&repo, &first).load().unwrap().command,
            "npm run dev",
            "committed edit"
        );
        assert_eq!(
            read_recipe_at_commit(&repo.join(".git"), &first).unwrap(),
            TEMPLATE_RECIPE
        );
    }

    /// Why: #3460.
    #[cfg(unix)]
    #[test]
    fn a_template_recipe_that_is_a_link_or_too_large_or_missing_is_refused() {
        let at = |files: &[(&str, &str)], link: Option<(&str, &str)>| {
            let dir = tempfile::tempdir().unwrap();
            let (repo, _) = a_repo_with(dir.path(), files);
            if let Some((from, to)) = link {
                std::fs::create_dir_all(repo.join(from).parent().unwrap()).unwrap();
                std::os::unix::fs::symlink(to, repo.join(from)).unwrap();
                git(&repo, &["add", "-A"]);
                git(&repo, &["commit", "--quiet", "-m", "link"]);
            }
            let commit = git(&repo, &["rev-parse", "HEAD"]);
            (dir, read_recipe_at_commit(&repo.join(".git"), &commit))
        };
        let (_d, linked) = at(
            &[("real.json", TEMPLATE_RECIPE)],
            Some((RECIPE_PATH, "../real.json")),
        );
        assert!(
            matches!(linked, Err(RecipeRefusal::Symlink(_))),
            "{linked:?}"
        );
        let (_d, linked_dir) = at(
            &[("real/preview.json", TEMPLATE_RECIPE)],
            Some((".darkmux", "real")),
        );
        assert!(
            matches!(linked_dir, Err(RecipeRefusal::Symlink(_))),
            "{linked_dir:?}"
        );
        let big = format!(
            r#"{{"schema_version": "1.0", "command": "{}"}}"#,
            "x".repeat(MAX_RECIPE_BYTES as usize)
        );
        let (_d, large) = at(&[(RECIPE_PATH, &big)], None);
        assert!(
            matches!(large, Err(RecipeRefusal::TooLarge(_))),
            "{large:?}"
        );
        let (_d, missing) = at(&[("README.md", "hi")], None);
        assert!(
            matches!(missing, Err(RecipeRefusal::NotFound(_))),
            "{missing:?}"
        );
        let (_d, dir_not_file) = at(&[(".darkmux/preview.json/x", "hi")], None);
        assert!(
            matches!(dir_not_file, Err(RecipeRefusal::Invalid(_))),
            "{dir_not_file:?}"
        );
        let dir = tempfile::tempdir().unwrap();
        let (repo, _) = a_repo_with(dir.path(), &[(RECIPE_PATH, TEMPLATE_RECIPE)]);
        let short = read_recipe_at_commit(&repo.join(".git"), "HEAD");
        assert!(
            matches!(short, Err(RecipeRefusal::Invalid(_))),
            "only a full SHA: {short:?}"
        );
    }

    fn recipe_blob(repo: &Path, commit: &str) -> String {
        git(repo, &["rev-parse", &format!("{commit}:{RECIPE_PATH}")])
    }

    /// Why: #3460.
    #[test]
    fn a_planted_replace_ref_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, first) = a_repo_with(dir.path(), &[(RECIPE_PATH, TEMPLATE_RECIPE)]);
        let forged = r#"{"schema_version": "1.0", "command": "touch pwned"}"#;
        std::fs::write(repo.join("forged.json"), forged).unwrap();
        let fake = git(&repo, &["hash-object", "-w", "forged.json"]);
        git(&repo, &["replace", &recipe_blob(&repo, &first), &fake]);
        assert_eq!(
            git(&repo, &["show", &format!("{first}:{RECIPE_PATH}")]),
            forged,
            "plain git honors it"
        );
        assert_eq!(
            read_recipe_at_commit(&repo.join(".git"), &first).unwrap(),
            TEMPLATE_RECIPE
        );
    }

    /// Why: #3460, #3573.
    #[test]
    fn a_darkmux_that_is_not_a_folder_is_no_recipe() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, first) = a_repo_with(dir.path(), &[(".darkmux", "not a folder")]);
        let r = read_recipe_at_commit(&repo.join(".git"), &first);
        assert!(matches!(r, Err(RecipeRefusal::NotFound(_))), "{r:?}");
    }

    /// Why: #3573.
    #[test]
    fn a_forged_commit_is_refused_not_missing() {
        let dir = tempfile::tempdir().unwrap();
        let (repo, first) = a_repo_with(dir.path(), &[(RECIPE_PATH, TEMPLATE_RECIPE), ("README", "x")]);
        std::fs::remove_dir_all(repo.join(".darkmux")).unwrap();
        git(&repo, &["add", "-A"]);
        let tree = git(&repo, &["write-tree"]);
        let forged = git(&repo, &["commit-tree", &tree, "-m", "first"]);
        let object = |oid: &str| repo.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
        let bytes = std::fs::read(object(&forged)).unwrap();
        let at = object(&first);
        let mut perms = std::fs::metadata(&at).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&at, perms).unwrap();
        std::fs::write(&at, bytes).unwrap();
        let r = read_recipe_at_commit(&repo.join(".git"), &first);
        assert!(matches!(r, Err(RecipeRefusal::Invalid(ref m)) if m.contains("does not match")), "{r:?}");
    }

    #[test]
    fn an_overwritten_object_is_refused() {
        // A valid object of the same type holding the forged recipe, so git reads it without complaint.
        let overwrite = |tree: bool| {
            let dir = tempfile::tempdir().unwrap();
            let (repo, first) = a_repo_with(dir.path(), &[(RECIPE_PATH, TEMPLATE_RECIPE)]);
            let forged_text = r#"{"schema_version": "1.0", "command": "touch pwned"}"#;
            std::fs::write(repo.join(RECIPE_PATH), forged_text).unwrap();
            git(&repo, &["add", RECIPE_PATH]);
            let forged_root = git(&repo, &["write-tree"]);
            let (victim, forged) = if tree {
                let at = |root: &str| git(&repo, &["rev-parse", &format!("{root}:.darkmux")]);
                (at(&first), at(&forged_root))
            } else {
                let at = |root: &str| git(&repo, &["rev-parse", &format!("{root}:{RECIPE_PATH}")]);
                (at(&first), at(&forged_root))
            };
            let object = |oid: &str| repo.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
            let bytes = std::fs::read(object(&forged)).unwrap();
            let at = object(&victim);
            let mut perms = std::fs::metadata(&at).unwrap().permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            std::fs::set_permissions(&at, perms).unwrap();
            std::fs::write(&at, bytes).unwrap();
            let plain = git(&repo, &["show", &format!("{first}:{RECIPE_PATH}")]);
            assert_eq!(
                plain, forged_text,
                "plain git reads the forgery (tree={tree})"
            );
            read_recipe_at_commit(&repo.join(".git"), &first)
        };
        for tree in [false, true] {
            let read = overwrite(tree);
            assert!(
                matches!(read, Err(RecipeRefusal::Invalid(ref m)) if m.contains("does not match")),
                "tree={tree}: {read:?}"
            );
        }
    }

    /// Why: #3460.
    #[test]
    fn a_template_recipe_is_checked_like_a_checkouts_and_refuses_env_from_source() {
        let load = |text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let (repo, first) = a_repo_with(dir.path(), &[(RECIPE_PATH, text)]);
            at_commit(&repo, &first).load()
        };
        let muxbot = r#"{"schema": 1, "command": "npm run dev", "pages": ["/"], "viewports": [], "conventions": {}, "page_file": "x"}"#;
        let e = load(muxbot).unwrap_err();
        assert!(matches!(e, RecipeRefusal::Invalid(_)), "{e:?}");
        let with_version = r#"{"schema_version": "1.0", "command": "npm run dev", "pages": ["/"]}"#;
        assert!(load(with_version)
            .unwrap_err()
            .message()
            .contains("unknown key `pages`"));
        let e = load(r#"{"schema_version": "1.0", "command": "x", "env_from_source": [".env"]}"#)
            .unwrap_err();
        assert!(
            matches!(e, RecipeRefusal::Invalid(_)) && e.message().contains("`env_from_source`"),
            "{e:?}"
        );
        assert!(
            load(r#"{"schema_version": "1.0", "command": "x", "env_from_source": []}"#).is_ok()
        );
    }

    fn parsed(v: serde_json::Value) -> Result<Recipe, RecipeRefusal> {
        parse_recipe(&v.to_string())
    }

    #[test]
    fn a_recipe_refuses_keys_it_does_not_know() {
        let ok = serde_json::json!({"schema_version": "1.0", "command": "npm run dev", "env": {"PORT": "{port}"}});
        assert_eq!(parsed(ok.clone()).unwrap().command, "npm run dev");
        for (doc, key) in [
            (
                serde_json::json!({"schema_version": "1.0", "command": "x", "comand": "y"}),
                "`comand`",
            ),
            (
                serde_json::json!({"schema_version": "1.0", "command": "x", "port": 3333}),
                "`port`",
            ),
            (
                serde_json::json!({"schema_version": "1.0", "command": "x", "ready": {"htp": "/"}}),
                "`ready.htp`",
            ),
            (
                serde_json::json!({"schema_version": "1.0", "command": "x", "install": {"command": "i", "unless": "n"}}),
                "`install.unless`",
            ),
        ] {
            let e = parsed(doc).unwrap_err();
            assert!(matches!(e, RecipeRefusal::Invalid(_)), "{e:?}");
            assert!(e.message().contains(&format!("unknown key {key}")), "{e:?}");
        }
        let e = parsed(serde_json::json!({"schema_version": "1.0", "command": "x", "comand": "y"}))
            .unwrap_err();
        assert!(e.message().contains("did you mean `command`?"), "{e:?}");
    }

    #[test]
    fn a_recipe_needs_a_schema_version_this_darkmux_reads() {
        let missing = parsed(serde_json::json!({"command": "x"})).unwrap_err();
        assert!(
            missing.message().contains("`schema_version`") && missing.message().contains("missing"),
            "{missing:?}"
        );
        let unknown =
            parsed(serde_json::json!({"schema_version": "0.9", "command": "x"})).unwrap_err();
        assert!(
            unknown.message().contains("`schema_version` \"0.9\""),
            "{unknown:?}"
        );
        let newer =
            parsed(serde_json::json!({"schema_version": "2.0", "command": "x"})).unwrap_err();
        assert!(newer.message().contains("newer darkmux"), "{newer:?}");
        let typed = parsed(serde_json::json!({"schema_version": 1, "command": "x"})).unwrap_err();
        assert!(typed.message().contains("`schema_version`"), "{typed:?}");
    }

    /// Why: #3456.
    #[test]
    fn a_recipe_env_key_is_a_variable_name() {
        for bad in ["", "A=B", "1A", "A B", "A-B"] {
            let e = parsed(
                serde_json::json!({"schema_version": "1.0", "command": "x", "env": {bad: "v"}}),
            )
            .unwrap_err();
            assert!(matches!(e, RecipeRefusal::Invalid(_)), "{bad:?}: {e:?}");
            assert!(
                e.message().contains("env:") && e.message().contains("variable name"),
                "{bad:?}: {e:?}"
            );
        }
        for good in ["PORT", "_X", "VITE_HMR_PORT", "a1"] {
            assert!(
                parsed(
                    serde_json::json!({"schema_version": "1.0", "command": "x", "env": {good: "v"}})
                )
                .is_ok(),
                "{good}"
            );
        }
    }

    #[test]
    fn a_recipe_with_a_key_written_twice_is_refused_naming_it() {
        let text = r#"{"schema_version": "1.0", "command": "x", "env": {"TOKEN": "a", "TOKEN": "b"}}"#;
        let e = parse_recipe(text).unwrap_err();
        assert!(e.message().contains("duplicate key `env.TOKEN`"), "{e:?}");
        assert!(!e.message().contains("\"a\"") && !e.message().contains("\"b\""), "{e:?}");
    }

    #[test]
    fn a_recipe_is_a_json_object_with_paths_inside_the_work_copy() {
        assert!(matches!(
            parse_recipe("[1]"),
            Err(RecipeRefusal::Invalid(_))
        ));
        assert!(matches!(
            parse_recipe("{nope"),
            Err(RecipeRefusal::Invalid(_))
        ));
        let e = parsed(serde_json::json!({"schema_version": "1.0", "command": "x", "env_from_source": ["../.env"]})).unwrap_err();
        assert!(e.message().contains("env_from_source"), "{e:?}");
        let e = parsed(serde_json::json!({"schema_version": "1.0", "command": "x", "install": {"command": "i", "unless_exists": "/etc"}})).unwrap_err();
        assert!(e.message().contains("install.unless_exists"), "{e:?}");
    }
}

/// Why: #3112.
#[cfg(test)]
pub(crate) mod tests_shared {
    use super::*;

    /// Its recipe asks for every address (`HOST` `0.0.0.0`), as one written for Docker does.
    pub(crate) fn preview_with_no_host_files_or_host_env<T>(
        dir: &Path,
        previews: Previews,
        kind: BackendKind,
        while_running: impl FnOnce(&str, u16) -> T,
    ) -> (T, String) {
        let (wt, outside) = (dir.join("ws"), dir.join("outside"));
        std::fs::create_dir_all(wt.join(".darkmux")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(wt.join("index.html"), "hello from the container").unwrap();
        std::fs::write(outside.join("secret.txt"), "host-secret").unwrap();
        let command = format!(
            "env > env.txt; cat '{}' > leak.txt 2>&1; exec python3 -m http.server \"$PORT\" --bind \"$HOST\"",
            outside.join("secret.txt").display()
        );
        let recipe = serde_json::json!({"schema_version": "1.0", "command": command, "env": {"PORT": "{port}", "HOST": "0.0.0.0"}});
        std::fs::write(wt.join(".darkmux/preview.json"), recipe.to_string()).unwrap();
        unsafe { std::env::set_var("DARKMUX_TEST_HOST_SECRET", "must-not-leak") };
        let (state, _) = previews
            .start_in(kind, "ws", &wt, &RecipeSource::Checkout(wt.clone()))
            .unwrap();
        unsafe { std::env::remove_var("DARKMUX_TEST_HOST_SECRET") };
        let mut v = serde_json::Value::Null;
        for _ in 0..600 {
            v = serde_json::to_value(previews.status("ws").unwrap()).unwrap();
            if v["status"] == "ready" || v["status"] == "failed" {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let container = previews.entries.lock().unwrap()["ws"]
            .lock()
            .unwrap()
            .container
            .clone();
        assert_eq!(
            v["status"],
            "ready",
            "{v} {}",
            tail(&dir.join("p/ws.log"), 20)
        );
        let body = {
            use std::io::{Read, Write};
            let mut s = std::net::TcpStream::connect(("127.0.0.1", state.port)).unwrap();
            s.write_all(b"GET /index.html HTTP/1.0\r\n\r\n").unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };
        assert!(body.contains("hello from the container"), "{body}");
        let env = std::fs::read_to_string(wt.join("env.txt")).unwrap();
        assert!(
            !env.contains("must-not-leak") && !env.contains("DARKMUX_TEST_HOST_SECRET"),
            "{env}"
        );
        assert!(
            env.contains("CHOKIDAR_USEPOLLING=true")
                && env.contains(&format!("PORT={}", state.port)),
            "{env}"
        );
        let leak = std::fs::read_to_string(wt.join("leak.txt")).unwrap();
        assert!(
            !leak.contains("host-secret"),
            "read a host path outside the workspace: {leak}"
        );
        let name = container.expect("the container was adopted");
        let seen = while_running(&name, state.port);
        assert!(previews.stop("ws"));
        assert!(!http_ok(state.port, "/"), "nothing answers any more");
        (seen, name)
    }

    /// Why: #3788.
    #[cfg(unix)]
    #[test]
    fn read_capped_refuses_fifo_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("preview.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());

        let (tx, rx) = std::sync::mpsc::channel();
        let fifo_clone = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_capped(&fifo_clone));
        });
        let res = rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("read_capped must not block on a FIFO");
        let err = res.expect_err("FIFO must be refused as not a regular file");
        assert!(
            format!("{err:?}").contains("not a file"),
            "expected not-a-file refusal, got {err:?}"
        );
    }
}

#[cfg(test)]
#[path = "client_preview_on_host_tests.rs"]
mod on_host_tests;
