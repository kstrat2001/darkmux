//! `darkmux client serve`: a loopback-only listener that paired apps run work through.
//! Why: #3447; gate and tailnet #3560, trust #3544, owners #3498, host git #3496, store #3526.

use axum::{
    body::Body,
    extract::{Path as UrlPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::client_git::WorkCopy;
use crate::client_preview::{CopyLock, NotYours};
use crate::client_wire::*;
use darkmux_types::client_capability::ClientCapability;
use darkmux_types::client_code::ClientCode;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};

pub const DEFAULT_PORT: u16 = darkmux_types::config_access::CLIENT_SERVE_PORT;
pub const PENDING_TTL_SECS: u64 = 600;
/// Past the TTL, so the app can still hear `expired` or `denied`.
/// Why: #3916.
const KEEP_FINISHED_SECS: u64 = 3600;
pub const MAX_PENDING: usize = 16;
/// Its next replaces its oldest; a tailnet device's next is refused instead. Why: #3498, #3560.
pub const PAIR_REQUESTS_PER_PROCESS: usize = 2;
/// The rest of [`MAX_PENDING`] stays free for apps on this Mac. Why: #3560.
pub const MAX_REMOTE_PENDING: usize = MAX_PENDING / 2;
pub const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_RUNNING_PER_CLIENT: usize = 2;
const KEEP_WORK_SECS: u64 = 3600;
/// 1.1 dropped `scopes`, 1.2 added client ids, 1.3 added `tailnet`.
/// Why: #3447, #3498, #3544, #3560.
pub const CLIENTS_SCHEMA_VERSION: &str = "1.3";


/// Where a pairing request stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PendingStatus {
    Pending,
    /// Approved by the operator; the token is minted when the app collects it.
    Approved,
    Denied,
}

/// One pairing request, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct PendingRequest {
    pub request_id: String,
    pub device_name: String,
    pub code: String,
    /// BLAKE3 of the app's `pair_secret`, hex. The secret itself is never stored.
    pub pair_secret_hash: String,
    /// Unix seconds.
    pub created: u64,
    pub status: PendingStatus,
    /// The name the client will have, set at approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    /// The id the client will have, minted at approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// (#3544) The signing identity that approved it with no operator step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approved: Option<SigningIdentity>,
    /// For a request through the tailnet entry: Tailscale's identity, never the body's. Why: #3560.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<crate::client_tailnet::TailnetIdentity>,
}

impl PendingRequest {
    pub fn expired(&self, now: u64) -> bool {
        now.saturating_sub(self.created) > PENDING_TTL_SECS
    }
    pub fn live(&self, now: u64) -> bool {
        self.status == PendingStatus::Pending && !self.expired(now)
    }
}

/// One paired client, as stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ApprovedClient {
    pub name: String,
    /// Stable and random: a later client given the same name never inherits its workspaces or runs. Why: #3498.
    pub id: String,
    /// Unix seconds.
    pub created: u64,
    /// BLAKE3 of the bearer token, hex. The token itself is never stored.
    pub token_hash: String,
    /// (#3544) The signing identity that approved it with no operator step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approved: Option<SigningIdentity>,
    /// `None` (paired on this Mac): the token is refused remotely (`not_paired_remotely`). Why: #3560.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailnet: Option<crate::client_tailnet::TailnetIdentity>,
}

/// (#3544) An app as its code signature names it: the developer team and
/// the bundle id. Written `<team>/<bundle>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SigningIdentity {
    pub team: String,
    pub bundle: String,
}

impl SigningIdentity {
    pub fn parse(s: &str) -> Option<Self> {
        let (team, bundle) = s.trim().split_once('/')?;
        (!team.is_empty() && !bundle.is_empty()).then(|| Self { team: team.to_string(), bundle: bundle.to_string() })
    }
}

impl From<&darkmux_platform::SignedApp> for SigningIdentity {
    fn from(app: &darkmux_platform::SignedApp) -> Self {
        Self { team: app.team.clone(), bundle: app.bundle.clone() }
    }
}

impl std::fmt::Display for SigningIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.team, self.bundle)
    }
}

/// Allowed in the dialog, it pairs at once until `client forget`. Why: #3544.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RememberedApp {
    pub team: String,
    pub bundle: String,
    /// Unix seconds.
    pub allowed: u64,
}

impl RememberedApp {
    pub fn identity(&self) -> SigningIdentity {
        SigningIdentity { team: self.team.clone(), bundle: self.bundle.clone() }
    }
}

/// `~/.darkmux/clients.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ClientsFile {
    pub schema_version: String,
    #[serde(default)]
    pub pending: Vec<PendingRequest>,
    #[serde(default)]
    pub clients: Vec<ApprovedClient>,
    /// The one client paired at the 1.2 migration, if exactly one was; never set otherwise. Why: #3498.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_owner: Option<String>,
    /// (#3544) Apps the operator allowed in the pairing dialog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remembered_apps: Vec<RememberedApp>,
}

impl Default for ClientsFile {
    fn default() -> Self {
        Self {
            schema_version: CLIENTS_SCHEMA_VERSION.to_string(),
            pending: Vec::new(),
            clients: Vec::new(),
            legacy_owner: None,
            remembered_apps: Vec::new(),
        }
    }
}

pub struct ClientStore {
    path: PathBuf,
}

impl ClientStore {
    pub fn production() -> Self {
        let root =
            darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root;
        Self {
            path: root.join("clients.json"),
        }
    }

    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> Result<ClientsFile> {
        self.update(|f| Ok(f.clone()))
    }

    /// Never writes, not even a migration: for `darkmux doctor`. Why: #3658.
    pub fn peek(&self) -> Result<ClientsFile> {
        Ok(self.peek_parsed()?.0)
    }

    /// Shared lock, never written; a store that needs a migration goes through `read`. Why: #3658.
    pub fn read_for_check(&self) -> Result<ClientsFile> {
        match self.peek_parsed()? {
            (_, true) => self.read(),
            (file, false) => Ok(file),
        }
    }

    fn peek_parsed(&self) -> Result<(ClientsFile, bool)> {
        let Some(mut guard) = self.lock_shared_current()? else {
            return Ok((ClientsFile::default(), false));
        };
        let mut text = String::new();
        guard
            .file()
            .take(darkmux_types::user_files::MAX_USER_FILE_BYTES + 1)
            .read_to_string(&mut text)
            .with_context(|| format!("reading {}", self.path.display()))?;
        parse_clients(&self.path, &text)
    }

    pub fn update<T>(&self, f: impl FnOnce(&mut ClientsFile) -> Result<T>) -> Result<T> {
        let mut guard = self.lock_current()?;
        let file = guard.file();
        let mut text = String::new();
        file.take(darkmux_types::user_files::MAX_USER_FILE_BYTES + 1)
            .read_to_string(&mut text)
            .with_context(|| format!("reading {}", self.path.display()))?;
        let (mut doc, migrated) = parse_clients(&self.path, &text)?;
        let before = doc.clone();
        let out = f(&mut doc)?;
        // Minted ids must be the same at the next read. Why: #3498, #3658.
        if migrated || doc != before {
            replace_store(&self.path, &doc)?;
        }
        owner_only(&self.path)?;
        Ok(out)
    }

    fn lock_shared_current(&self) -> Result<Option<darkmux_types::flock::FlockGuard>> {
        let Some(mut guard) = darkmux_types::flock::lock_shared_existing(&self.path)? else {
            return Ok(None);
        };
        if is_file_at(guard.file(), &self.path)? {
            return Ok(Some(guard));
        }
        darkmux_types::flock::lock_shared_existing(&self.path)
    }

    /// A change replaces the file, so a lock that was waited for may be on the old one. Why: #3526.
    fn lock_current(&self) -> Result<darkmux_types::flock::FlockGuard> {
        loop {
            let mut guard = darkmux_types::flock::lock_exclusive(&self.path)?;
            if is_file_at(guard.file(), &self.path)? {
                return Ok(guard);
            }
        }
    }
}

fn is_file_at(file: &std::fs::File, path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata().with_context(|| format!("reading {}", path.display()))?;
    match std::fs::metadata(path) {
        Ok(there) => Ok((held.dev(), held.ino()) == (there.dev(), there.ino())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(anyhow!("reading {}: {e}", path.display())),
    }
}

/// One rename, so the path never holds an empty file, which would read as no pairings. Why: #3526.
fn replace_store(path: &Path, doc: &ClientsFile) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(doc)?;
    bytes.push(b'\n');
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let written = write_new_owner_only(&tmp, &bytes).and_then(|()| std::fs::rename(&tmp, path));
    written.map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        anyhow!("writing {}: {e}", path.display())
    })
}

fn write_new_owner_only(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn parse_clients(path: &Path, text: &str) -> Result<(ClientsFile, bool)> {
    if text.trim().is_empty() {
        return Ok((ClientsFile::default(), false));
    }
    if text.len() as u64 > darkmux_types::user_files::MAX_USER_FILE_BYTES {
        bail!(
            "{} is larger than the {}-byte cap",
            path.display(),
            darkmux_types::user_files::MAX_USER_FILE_BYTES
        );
    }
    let mut doc: Value = serde_json::from_str(text)
        .with_context(|| format!("{} is not valid JSON", path.display()))?;
    // `doc` keeps only the last copy of a key written twice. Why: #3642.
    if let Some(lines) = darkmux_types::user_files::duplicate_refusal(text) {
        bail!("client store {}: {lines}", path.display());
    }
    if let Some(v) = darkmux_types::data_version::newer(&doc, CLIENTS_SCHEMA_VERSION) {
        bail!("{} was written by a newer darkmux (schema_version {v}; this one reads {CLIENTS_SCHEMA_VERSION}). Upgrade darkmux.", path.display());
    }
    let migrated = doc.get("schema_version").and_then(Value::as_str) != Some(CLIENTS_SCHEMA_VERSION);
    migrate_1_0(&mut doc);
    migrate_1_1(&mut doc)?;
    migrate_1_2(&mut doc);
    let issues = darkmux_types::user_files::key_issues::<ClientsFile>(
        &doc,
        &darkmux_types::user_files::no_retired,
    );
    if !issues.is_empty() {
        let lines: Vec<String> = issues.iter().map(ToString::to_string).collect();
        bail!("client store {}: {}", path.display(), lines.join("; "));
    }
    let file = serde_json::from_value(doc).with_context(|| format!("reading {}", path.display()))?;
    Ok((file, migrated))
}

fn migrate_1_0(doc: &mut Value) {
    if doc.get("schema_version").and_then(Value::as_str) != Some("1.0") {
        return;
    }
    for list in ["pending", "clients"] {
        if let Some(items) = doc.get_mut(list).and_then(Value::as_array_mut) {
            for item in items.iter_mut().filter_map(Value::as_object_mut) {
                item.remove("scopes");
            }
        }
    }
    doc["schema_version"] = Value::from("1.1");
}

/// With exactly one client paired, it becomes `legacy_owner` of the workspaces from before owners. Why: #3498.
fn migrate_1_1(doc: &mut Value) -> Result<()> {
    if doc.get("schema_version").and_then(Value::as_str) != Some("1.1") {
        return Ok(());
    }
    let mut ids = Vec::new();
    if let Some(items) = doc.get_mut("clients").and_then(Value::as_array_mut) {
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            if !item.contains_key("id") {
                item.insert("id".to_string(), Value::from(new_client_id()?));
            }
            ids.push(item["id"].clone());
        }
    }
    if let [only] = ids.as_slice() {
        doc["legacy_owner"] = only.clone();
    }
    doc["schema_version"] = Value::from("1.2");
    Ok(())
}

fn migrate_1_2(doc: &mut Value) {
    if doc.get("schema_version").and_then(Value::as_str) == Some("1.2") {
        doc["schema_version"] = Value::from(CLIENTS_SCHEMA_VERSION);
    }
}

fn new_client_id() -> Result<String> {
    Ok(format!("c-{}", random_hex(8)?))
}

fn owner_only(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting {} to 0600", path.display()))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn prune(f: &mut ClientsFile, now: u64) {
    f.pending
        .retain(|p| now.saturating_sub(p.created) <= PENDING_TTL_SECS + KEEP_FINISHED_SECS);
}


pub(crate) fn hash_hex(s: &str) -> String {
    blake3::hash(s.as_bytes()).to_hex().to_string()
}

/// Never a string compare: `blake3::Hash`'s `PartialEq` is constant-time. Why: #3916.
pub(crate) fn secret_matches(stored_hex: &str, presented: &str) -> bool {
    match blake3::Hash::from_hex(stored_hex) {
        Ok(stored) => stored == blake3::hash(presented.as_bytes()),
        Err(_) => false,
    }
}

/// `/dev/urandom`: no RNG crate (the root CLAUDE.md's small dependency set).
pub(crate) fn random_hex(n: usize) -> Result<String> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .context("reading /dev/urandom")?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}


pub fn list_pending(store: &ClientStore, now: u64) -> Result<Vec<PendingRequest>> {
    let mut out: Vec<PendingRequest> = store
        .read()?
        .pending
        .into_iter()
        .filter(|p| p.live(now))
        .collect();
    out.sort_by_key(|p| p.created);
    Ok(out)
}

pub fn find_by_code(store: &ClientStore, code: &str, now: u64) -> Result<PendingRequest> {
    let found: Vec<PendingRequest> = list_pending(store, now)?
        .into_iter()
        .filter(|p| p.code.eq_ignore_ascii_case(code.trim()))
        .collect();
    match found.len() {
        0 => bail!("no live pairing request shows code {code}"),
        1 => Ok(found.into_iter().next().unwrap()),
        n => bail!(
            "{n} live pairing requests show code {code}; approve them one at a time without --code"
        ),
    }
}

/// Every way goes through [`approve_as`]. Why: #3544.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Approval {
    Operator,
    Dialog { remember: Option<SigningIdentity> },
    Verified(SigningIdentity),
}

/// The token is minted only when the app collects it. Why: #3447.
pub fn approve(store: &ClientStore, request_id: &str, now: u64) -> Result<String> {
    approve_as(store, request_id, now, &Approval::Operator)
}

pub fn approve_as(store: &ClientStore, request_id: &str, now: u64, how: &Approval) -> Result<String> {
    store.update(|f| {
        let name = approve_in(f, request_id, now)?;
        match how {
            Approval::Operator | Approval::Dialog { remember: None } => {}
            Approval::Verified(app) => {
                if let Some(p) = f.pending.iter_mut().find(|p| p.request_id == request_id) {
                    p.auto_approved = Some(app.clone());
                }
            }
            Approval::Dialog { remember: Some(app) } => remember_in(f, app, now),
        }
        Ok(name)
    })
}

/// A container engine's team is never remembered: every container behind it would pair on its own. Why: #3544.
fn remember_in(f: &mut ClientsFile, app: &SigningIdentity, now: u64) {
    if darkmux_platform::container_engine_of_team(&app.team).is_some() {
        return;
    }
    if !f.remembered_apps.iter().any(|r| &r.identity() == app) {
        f.remembered_apps.push(RememberedApp { team: app.team.clone(), bundle: app.bundle.clone(), allowed: now });
    }
}

pub fn remembered_apps(store: &ClientStore) -> Result<Vec<RememberedApp>> {
    Ok(store.read()?.remembered_apps)
}

pub fn forget(store: &ClientStore, app: &SigningIdentity) -> Result<bool> {
    store.update(|f| {
        let before = f.remembered_apps.len();
        f.remembered_apps.retain(|r| &r.identity() != app);
        Ok(f.remembered_apps.len() != before)
    })
}

fn approve_in(f: &mut ClientsFile, request_id: &str, now: u64) -> Result<String> {
    prune(f, now);
    let mut taken: Vec<String> = f.clients.iter().map(|c| c.name.clone()).collect();
    taken.extend(f.pending.iter().filter_map(|p| p.client_name.clone()));
    let p = f
        .pending
        .iter_mut()
        .find(|p| p.request_id == request_id)
        .ok_or_else(|| anyhow!("no pairing request {request_id}"))?;
    if !p.live(now) {
        bail!("pairing request {request_id} is no longer pending (expired or already decided)");
    }
    let name = client_name_for(&p.device_name, &taken);
    p.status = PendingStatus::Approved;
    p.client_name = Some(name.clone());
    p.client_id = Some(new_client_id()?);
    Ok(name)
}

pub fn deny(store: &ClientStore, request_id: &str, now: u64) -> Result<()> {
    store.update(|f| {
        let p = f
            .pending
            .iter_mut()
            .find(|p| p.request_id == request_id)
            .ok_or_else(|| anyhow!("no pairing request {request_id}"))?;
        if p.expired(now) || p.status == PendingStatus::Denied {
            bail!("pairing request {request_id} is no longer pending (expired or already denied)");
        }
        p.status = PendingStatus::Denied;
        p.client_name = None;
        p.client_id = None;
        p.auto_approved = None;
        Ok(())
    })
}

pub fn list_clients(store: &ClientStore) -> Result<Vec<ApprovedClient>> {
    Ok(store.read()?.clients)
}

pub fn list_uncollected(store: &ClientStore, now: u64) -> Result<Vec<PendingRequest>> {
    let mut out: Vec<PendingRequest> = store
        .read()?
        .pending
        .into_iter()
        .filter(|p| p.status == PendingStatus::Approved && !p.expired(now))
        .collect();
    out.sort_by_key(|p| p.created);
    Ok(out)
}

pub fn revoke(store: &ClientStore, name: &str) -> Result<bool> {
    store.update(|f| {
        let before = f.clients.len();
        f.clients.retain(|c| c.name != name);
        let mut found = f.clients.len() != before;
        for p in f.pending.iter_mut().filter(|p| p.status == PendingStatus::Approved) {
            if p.client_name.as_deref() == Some(name) {
                p.status = PendingStatus::Denied;
                p.client_name = None;
                p.client_id = None;
                p.auto_approved = None;
                found = true;
            }
        }
        Ok(found)
    })
}

fn legacy_heir(store: &ClientStore) -> Result<Option<String>> {
    let f = store.read()?;
    Ok(f.legacy_owner.filter(|id| f.clients.iter().any(|c| &c.id == id)))
}

/// Only to the one client paired when the store moved to ids, while it stays paired. Why: #3498.
pub fn adopt_unowned(store: &ClientStore, base: &Path) -> Result<Vec<String>> {
    let Some(id) = legacy_heir(store)? else {
        return Ok(Vec::new());
    };
    let mut given = Vec::new();
    for (name, owner) in crate::client_workspace::held_owners(base) {
        if owner.is_none() {
            crate::client_workspace::record_owner(base, &name, &id).map_err(|e| anyhow!(e))?;
            given.push(name);
        }
    }
    Ok(given)
}

pub fn unowned_workspaces(store: &ClientStore, base: &Path) -> Result<Vec<String>> {
    let live: Vec<String> = store.peek()?.clients.into_iter().map(|c| c.id).collect();
    Ok(crate::client_workspace::held_owners(base)
        .into_iter()
        .filter(|(_, owner)| !owner.as_ref().is_some_and(|o| live.contains(o)))
        .map(|(n, _)| n)
        .collect())
}

/// Refuses a folder darkmux did not make for an app. Why: #3498.
pub fn claim(store: &ClientStore, base: &Path, workspace: &str, client: &str) -> Result<String> {
    let id = store
        .read()?
        .clients
        .into_iter()
        .find(|c| c.name == client)
        .map(|c| c.id)
        .ok_or_else(|| anyhow!("no paired client named {client} (see `darkmux client list`)"))?;
    if !crate::client_workspace::held_owners(base).iter().any(|(n, _)| n == workspace) {
        bail!(
            "{workspace} is not a workspace darkmux made for a paired app under {}",
            base.display()
        );
    }
    crate::client_workspace::record_owner(base, workspace, &id).map_err(|e| anyhow!(e))?;
    Ok(id)
}

pub(crate) fn client_name_for(device: &str, taken: &[String]) -> String {
    let mut slug = String::new();
    for c in device.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    let mut base: String = slug.trim_matches('-').chars().take(32).collect();
    base = base.trim_end_matches('-').to_string();
    if base.is_empty() {
        base = "client".to_string();
    }
    if !taken.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|c| !taken.contains(c))
        .unwrap()
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkSpec {
    pub work_id: String,
    pub role: String,
    /// (#4056) The commit `role` is read from, as the workspace's own role.
    pub project_commit: Option<String>,
    pub profile: String,
    pub workdir: Option<PathBuf>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub enum WorkStatus {
    Running,
    Done {
        result: Value,
        changes: Option<RunChanges>,
        /// Never read as "no changes". Why: #3447.
        changes_error: Option<String>,
    },
    Error(RunError),
    Cancelled(Option<RunError>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunError {
    pub reason: String,
    pub error: String,
    /// Read from the flow or the refusal envelope, never from `error`. Why: #3468, #3505.
    pub code: Option<String>,
}

#[derive(Debug, Default)]
pub struct CancelFlag(std::sync::atomic::AtomicBool);

impl CancelFlag {
    pub fn request(&self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn requested(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[derive(Debug, Clone)]
pub struct WorkEntry {
    /// Never the name: a later pairing can reuse it. Why: #3498.
    pub client_id: String,
    pub created: u64,
    pub finished: Option<u64>,
    pub status: WorkStatus,
    pub cancel: Arc<CancelFlag>,
    pub workdir: Option<PathBuf>,
    /// The repository darkmux holds, outside the work copy. Why: #3496.
    pub git: Option<WorkCopy>,
    pub baseline: Option<String>,
    pub decided: Option<String>,
    pub undoing: bool,
    pub continues: Option<String>,
    pub title: String,
    pub role: String,
    pub commit: Option<String>,
    pub files: Vec<String>,
    pub branch: Option<String>,
    pub commit_error: Option<String>,
}

pub type CloneRepo = dyn Fn(&str, Option<&str>, &Path, &Path) -> Result<(), String> + Send + Sync;

pub type NameCheck = Arc<dyn Fn(&str) -> Result<bool, String> + Send + Sync>;
pub type ResolveProfile = Arc<dyn Fn(&str, Option<&str>) -> Result<String, String> + Send + Sync>;
pub type ProfilesPolicy = Arc<dyn Fn() -> Result<Option<Vec<String>>, String> + Send + Sync>;
pub type DescribeProfiles =
    Arc<dyn Fn(&str, &[String]) -> Vec<Result<ClientProfileInfo, String>> + Send + Sync>;
pub type RoleProfileCheck = Arc<dyn Fn(&str, &str) -> Result<bool, String> + Send + Sync>;
pub type Lister = Arc<dyn Fn() -> Result<Vec<String>, String> + Send + Sync>;
pub type PathCheck = Arc<dyn Fn(&Path) -> Result<PathBuf, String> + Send + Sync>;
pub type PathSource = Arc<dyn Fn() -> Result<PathBuf, String> + Send + Sync>;
pub type PathAction = Arc<dyn Fn(&Path) -> Result<(), crate::client_workspace::Coded> + Send + Sync>;
pub type PreviewSwitch = Arc<dyn Fn() -> Result<bool, String> + Send + Sync>;
pub type PreviewSandbox = Arc<dyn Fn() -> Result<darkmux_sandbox::BackendKind, String> + Send + Sync>;
pub type PreviewMinutes = Arc<dyn Fn() -> Result<u64, String> + Send + Sync>;
pub type WorkActivity = Arc<dyn Fn(&str, &str) -> (Option<crate::runs::RunActivity>, Option<u64>) + Send + Sync>;
pub type PeerProcesses =
    Arc<dyn Fn(Option<SocketAddr>, &[SocketAddr]) -> Option<HashMap<SocketAddr, Vec<u32>>> + Send + Sync>;

/// One look at every connection per round: under a flood a request waits at most two rounds. Why: #3498.
#[derive(Default)]
pub struct PeerRounds {
    pub(crate) turn: Arc<tokio::sync::Mutex<()>>,
    begun: std::sync::atomic::AtomicU64,
    last: Mutex<(u64, HashMap<SocketAddr, Vec<u32>>)>,
    waiting: Mutex<Vec<SocketAddr>>,
}

impl PeerRounds {
    fn answer_since(&self, after: u64, peer: SocketAddr) -> Option<Vec<u32>> {
        let last = self.last.lock().unwrap();
        (last.0 > after).then(|| last.1.get(&peer).cloned().unwrap_or_default())
    }
}

struct Waiting<'a>(&'a PeerRounds, SocketAddr);

impl<'a> Waiting<'a> {
    fn new(rounds: &'a PeerRounds, peer: SocketAddr) -> Self {
        rounds.waiting.lock().unwrap().push(peer);
        Waiting(rounds, peer)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut waiting = self.0.waiting.lock().unwrap();
        if let Some(i) = waiting.iter().position(|p| *p == self.1) {
            waiting.remove(i);
        }
    }
}
pub type Execute = Arc<dyn Fn(WorkSpec, Arc<CancelFlag>) -> Result<Value, RunError> + Send + Sync>;

#[derive(Clone)]
pub struct ClientServerState {
    pub store: Arc<ClientStore>,
    pub now: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub role_known: NameCheck,
    /// A requested name never falls back. Why: #3916.
    pub resolve_profile: ResolveProfile,
    /// `Err` refuses work, never run on a guessed policy. Why: #3447.
    pub profiles_policy: ProfilesPolicy,
    pub profile_info: DescribeProfiles,
    /// Judged by the resolved target's own classification, the one dispatch routes on. Why: #3447.
    pub profile_is_local: RoleProfileCheck,
    pub registry_profiles: Lister,
    pub detect_engines: crate::client_engines::DetectEngines,
    pub add_engine: crate::client_engines::AddEngine,
    pub log_add: crate::client_engines::LogAdd,
    pub machine: ClientMachine,
    pub check_workdir: PathCheck,
    pub execute: Execute,
    pub works: Arc<Mutex<HashMap<String, WorkEntry>>>,
    pub work_activity: WorkActivity,
    pub worktrees_base: PathSource,
    pub clone_repo: Arc<CloneRepo>,
    /// Remote-tracking refs only, never the branch or files. Why: #3916.
    pub fetch_repo: PathAction,
    /// Names are held one by one, never all at once. Why: #3536.
    pub workspace_asks: Arc<crate::client_workspace::Asks>,
    pub previews: Arc<crate::client_preview::Previews>,
    /// Why: #3681.
    pub holds: Arc<CopyHolds>,
    pub git_net: Arc<crate::client_git_route::GitNet>,
    /// So a `Host` naming another port is not this listener's. Why: #3447.
    pub bound: Option<SocketAddr>,
    /// `Err`: unreadable, so previews are refused. Why: #3447.
    pub preview_enabled: PreviewSwitch,
    pub preview_sandbox: PreviewSandbox,
    /// `Err`: unreadable, so that check stops nothing. Why: #3459.
    pub preview_idle_minutes: PreviewMinutes,
    pub peer_processes: PeerProcesses,
    pub pair_lookups: Arc<PeerRounds>,
    /// In memory only: after a restart those requests count only toward [`MAX_PENDING`]. Why: #3498.
    pub pair_peers: Arc<Mutex<HashMap<String, Requester>>>,
    pub pairing_policy: crate::client_trust::PairingPolicySource,
    pub signed_app: crate::client_trust::SignedAppCheck,
    pub ask_allow: crate::client_trust::AskAllow,
    pub notify: crate::client_trust::Notify,
    pub dialogs: Arc<crate::client_trust::DialogSlots>,
    pub body_limits: BodyLimits,
    pub remote: ClientRemote,
    /// `None`: every request not from this machine is refused `not_local`. Why: #3560.
    pub tailnet_entry: Option<darkmux_fleet::overlay::ServeEntry>,
    pub device_at: crate::client_tailnet::DeviceLookup,
    pub(crate) device_cache: Arc<crate::fleet_listener::IdentityCache>,
    pub tailnet_status: crate::client_tailnet::StatusLookup,
    pub(crate) status_cache: Arc<crate::client_tailnet::StatusCache>,
    pub(crate) tailnet_calls: Arc<tokio::sync::Semaphore>,
    /// In memory only: a restart ends every one. Why: #3560.
    pub preview_sessions: Arc<crate::client_preview_proxy::PreviewSessions>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Requester {
    Process(u32),
    /// By stable id: every request through the entry comes from Tailscale's one process. Why: #3560.
    Device(String),
}

/// Each may hold up to [`MAX_IMAGE_BODY_BYTES`] until its image is committed. Why: #3545.
pub const IMAGE_READS: usize = 2;

pub const BODY_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

#[derive(Clone)]
pub struct BodyLimits {
    pub image_reads: Arc<tokio::sync::Semaphore>,
    pub read_timeout: std::time::Duration,
}

impl BodyLimits {
    pub fn new(read_timeout: std::time::Duration) -> Self {
        BodyLimits { image_reads: Arc::new(tokio::sync::Semaphore::new(IMAGE_READS)), read_timeout }
    }
}

impl Default for BodyLimits {
    fn default() -> Self {
        BodyLimits::new(BODY_READ_TIMEOUT)
    }
}

impl ClientServerState {
    pub fn production() -> Result<Self> {
        let exe = std::env::current_exe().context("locating this darkmux binary")?;
        let askpass = exe.clone();
        Ok(Self {
            store: Arc::new(ClientStore::production()),
            now: Arc::new(unix_now),
            role_known: Arc::new(role_known_here),
            resolve_profile: Arc::new(|role, requested| {
                profile_verdict(requested, darkmux_fleet::resolve_work_profile(role, requested, "this machine"))
            }),
            profiles_policy: Arc::new(read_profiles_policy),
            profile_info: Arc::new(crate::client_profiles::describe_profiles),
            profile_is_local: Arc::new(crate::client_profiles::work_stays_here),
            registry_profiles: Arc::new(registry_profiles_here),
            detect_engines: Arc::new(crate::client_engines::detect_here),
            add_engine: Arc::new(crate::client_engines::add_here),
            log_add: Arc::new(|line| eprintln!("{line}")),
            machine: ClientMachine::this_one(),
            check_workdir: Arc::new(check_workdir_here),
            execute: Arc::new(move |spec, cancel| {
                run_dispatch_child(&exe, &spec, &cancel, CANCEL_GRACE, &ProductionTeardown)
            }),
            works: Arc::new(Mutex::new(HashMap::new())),
            work_activity: Arc::new(|role, work_id| {
                work_activity_in(&WORK_ACTIVITY_RECORDS, &darkmux_flow::flows_dir(), role, work_id)
            }),
            worktrees_base: Arc::new(|| canonical_base(&darkmux_types::workdir::worktrees_base_dir())),
            clone_repo: Arc::new(crate::client_workspace::clone_with_git),
            fetch_repo: Arc::new(crate::client_workspace::fetch_with_git),
            workspace_asks: Arc::new(crate::client_workspace::Asks::default()),
            previews: Arc::new(crate::client_preview::Previews::production()),
            holds: Arc::new(CopyHolds::default()),
            git_net: Arc::new(crate::client_git_route::GitNet::production(askpass)),
            bound: None,
            preview_enabled: Arc::new(read_preview_enabled),
            preview_sandbox: Arc::new(read_preview_sandbox),
            preview_idle_minutes: Arc::new(read_preview_idle_minutes),
            peer_processes: Arc::new(peer_processes_here),
            pair_peers: Arc::new(Mutex::new(HashMap::new())),
            pair_lookups: Arc::new(PeerRounds::default()),
            pairing_policy: Arc::new(read_pairing_policy),
            signed_app: Arc::new(|pid| darkmux_platform::current().signed_app(pid)),
            ask_allow: Arc::new(|message, icon, timeout| darkmux_platform::current().ask_allow(message, icon, timeout)),
            notify: Arc::new(|message| darkmux_platform::current().notify(message)),
            dialogs: Arc::new(crate::client_trust::DialogSlots::default()),
            body_limits: BodyLimits::default(),
            remote: ClientRemote::off(),
            tailnet_entry: None,
            device_at: Arc::new(device_at_here),
            device_cache: Arc::new(crate::fleet_listener::IdentityCache::new()),
            tailnet_status: Arc::new(tailnet_status_here),
            status_cache: Arc::new(crate::client_tailnet::StatusCache::new(crate::fleet_listener::IdentityCache::TTL)),
            tailnet_calls: Arc::new(tokio::sync::Semaphore::new(1)),
            preview_sessions: Arc::new(crate::client_preview_proxy::PreviewSessions::default()),
        })
    }
}

fn device_at_here(ip: std::net::IpAddr) -> Result<Option<darkmux_fleet::NodeIdentity>, String> {
    darkmux_fleet::provider_for("tailscale", None)
        .and_then(|p| p.identify(ip))
        .map_err(|e| format!("{e:#}"))
}

fn tailnet_status_here() -> Result<crate::client_tailnet::TailnetStatus, String> {
    let nodes = darkmux_fleet::provider_for("tailscale", None)
        .and_then(|p| p.nodes())
        .map_err(|e| format!("{e:#}"))?;
    Ok(crate::client_tailnet::TailnetStatus {
        own_login: nodes.first().and_then(|me| me.login.clone()),
        peers: nodes.iter().flat_map(|n| n.addresses.iter().copied()).collect(),
    })
}

fn role_known_here(role: &str) -> Result<bool, String> {
    let roles = darkmux_crew::loader::load_roles().map_err(|e| format!("{e:#}"))?;
    Ok(roles.iter().any(|r| r.id == role))
}

fn registry_profiles_here() -> Result<Vec<String>, String> {
    let loaded = darkmux_profiles::profiles::load_registry_quiet(None).map_err(|e| format!("{e:#}"))?;
    Ok(loaded.registry.profiles.keys().cloned().collect())
}

fn check_workdir_here(p: &Path) -> Result<PathBuf, String> {
    darkmux_types::workdir::validate_remote_workdir(p).map_err(|e| format!("{e:#}"))
}

/// Never a profile other than the one asked for, never a utility-only one. Why: #3500.
fn profile_verdict(requested: Option<&str>, resolved: darkmux_fleet::ProfileResolution) -> Result<String, String> {
    use darkmux_fleet::ProfileResolution as R;
    match resolved {
        R::Work { profile, .. } => match requested {
            Some(asked) if asked != profile => Err(format!(
                "profile {asked} resolves to {profile} here; refusing"
            )),
            _ => Ok(profile),
        },
        R::UtilityOnly(p) => Err(format!(
            "profile {p} holds only the utility model; work never runs on it"
        )),
        R::Unresolved(why) => Err(why),
    }
}

fn canonical_base(base: &Path) -> Result<PathBuf, String> {
    let named = |e: std::io::Error| format!("{}: {e}", base.display());
    std::fs::create_dir_all(base).map_err(named)?;
    base.canonicalize().map_err(named)
}

fn peer_processes_here(bound: Option<SocketAddr>, wanted: &[SocketAddr]) -> Option<HashMap<SocketAddr, Vec<u32>>> {
    let all = darkmux_platform::current().tcp_peers_of(bound?)?;
    Some(holders_by_peer(all.into_iter().filter(|(peer, _)| wanted.contains(peer))))
}

pub(crate) fn holders_by_peer(pairs: impl Iterator<Item = (SocketAddr, u32)>) -> HashMap<SocketAddr, Vec<u32>> {
    let mut by_peer: HashMap<SocketAddr, Vec<u32>> = HashMap::new();
    for (peer, pid) in pairs {
        by_peer.entry(peer).or_default().push(pid);
    }
    for pids in by_peer.values_mut() {
        pids.sort_unstable();
        pids.dedup();
    }
    by_peer
}

/// Read now, so `config set` applies without a restart; unreadable refuses, never a fallback. Why: #3447.
fn read_profiles_policy() -> Result<Option<Vec<String>>, String> {
    read_profiles_policy_at(
        &darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config,
    )
}

/// Read per request, so `config set` applies without a restart. Why: #3544.
fn read_pairing_policy() -> Result<crate::client_trust::PairingPolicy, String> {
    read_pairing_policy_at(&darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config)
}

pub(crate) fn read_pairing_policy_at(path: &Path) -> Result<crate::client_trust::PairingPolicy, String> {
    use darkmux_types::config_access as ca;
    read_config_at(path).map(|cfg| crate::client_trust::PairingPolicy {
        verified_teams: ca::clients_pairing_verified_teams_in(&cfg),
        dialog: ca::clients_pairing_dialog_in(&cfg),
    })
}

pub fn preflight() -> Result<()> {
    darkmux_types::config_enum::preflight(darkmux_types::config_enum::Scope::ClientServe)
        .map_err(|e| anyhow!("{e}"))
}

/// Read once at the start; a bad value written since is refused, never read as `off`. Why: #3560.
fn read_remote_setting() -> Result<darkmux_types::config::ClientsRemote> {
    read_remote_setting_at(&darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config)
}

pub(crate) fn read_remote_setting_at(path: &Path) -> Result<darkmux_types::config::ClientsRemote> {
    let cfg = read_config_at(path).map_err(|e| anyhow!(e))?;
    Ok(darkmux_types::config_access::clients_remote_with_source_in(&cfg)?.0)
}

pub(crate) fn read_profiles_policy_at(path: &Path) -> Result<Option<Vec<String>>, String> {
    read_config_at(path).map(|cfg| darkmux_types::config_access::clients_profiles_in(&cfg))
}

fn read_preview_enabled() -> Result<bool, String> {
    read_preview_enabled_at(
        &darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config,
    )
}

fn read_preview_sandbox() -> Result<darkmux_sandbox::BackendKind, String> {
    read_preview_sandbox_at(&darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config)
}

pub(crate) fn read_preview_sandbox_at(path: &Path) -> Result<darkmux_sandbox::BackendKind, String> {
    darkmux_sandbox::selection_in(&read_config_at(path)?).map(|s| s.kind)
}

pub(crate) fn read_preview_enabled_at(path: &Path) -> Result<bool, String> {
    read_config_at(path).map(|cfg| darkmux_types::config_access::clients_preview_enabled_in(&cfg))
}

fn read_preview_idle_minutes() -> Result<u64, String> {
    read_preview_idle_minutes_at(
        &darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).config,
    )
}

pub(crate) fn read_preview_idle_minutes_at(path: &Path) -> Result<u64, String> {
    read_config_at(path)
        .map(|cfg| darkmux_types::config_access::clients_preview_idle_minutes_in(&cfg))
}

fn read_config_at(path: &Path) -> Result<darkmux_types::config::DarkmuxConfig, String> {
    let cfg = match std::fs::read_to_string(path) {
        Ok(text) => {
            // A key written while serving is gated too, so a misspelling refuses. Why: #3447.
            if let Some(problem) = darkmux_types::user_files::config_check_text(path, &text).refusal {
                return Err(format!("{problem}; refusing client work"));
            }
            serde_json::from_str::<darkmux_types::config::DarkmuxConfig>(&text).map_err(|e| {
                format!(
                    "{} does not parse ({}); refusing client work",
                    path.display(),
                    darkmux_types::user_files::load_error(&e)
                )
            })?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
        Err(e) => {
            return Err(format!(
                "{} could not be read ({e}); refusing client work",
                path.display()
            ))
        }
    };
    Ok(cfg)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Loopback only: never `0.0.0.0`, never the tailnet address. Why: #3447.
pub fn bind_addr(port: u16) -> SocketAddr {
    SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port))
}

pub async fn bind_listener(port: u16) -> std::io::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(bind_addr(port)).await
}

pub fn run(port: u16) -> Result<()> {
    darkmux_types::config_enum::name_this_process("`darkmux client serve`");
    preflight()?;
    let state = ClientServerState::production()?;
    state.store.read()?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let served = rt.block_on(async move {
        // Handlers first: a signal never takes the default action, which would leave a tailnet entry up. Why: #3591.
        let mut signals = ShutdownSignals::install();
        let listener = bind_listener(port)
            .await
            .with_context(|| format!("binding {}", bind_addr(port)))?;
        // With `clients.remote` off this runs no tool. Why: #3560.
        let rig = crate::client_remote::Rig::production();
        let started = reach_from_the_tailnet(&listener, &rig).await?;
        eprintln!(
            "darkmux client serve: listening on http://{}",
            listener.local_addr()?
        );
        eprintln!(
            "darkmux client serve: store {}",
            state.store.path().display()
        );
        let mut state = state;
        state.bound = Some(listener.local_addr()?);
        state.remote = started.wire;
        state.tailnet_entry = started.serving.clone();
        log_lines(swept_partials(&state));
        log_lines(reaped_cleanings(&state));
        let reaper = state.previews.clone();
        std::thread::spawn(move || {
            for name in reaper.reap_orphans() {
                eprintln!("darkmux client serve: removed orphaned preview container {name} (its darkmux host is gone)");
            }
        });
        let idle_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // Its preview containers stop themselves once this heartbeat goes stale. Why: #3456.
        let _heartbeat = crate::client_preview::spawn_heartbeat(
            state.previews.clone(),
            crate::client_preview::BEAT_EVERY,
            idle_stop.clone(),
        );
        let _idle_check = spawn_preview_idle_check(
            state.clone(),
            PREVIEW_IDLE_CHECK_INTERVAL,
            idle_stop.clone(),
        );
        let (previews, works) = (state.previews.clone(), state.works.clone());
        let stopped_at = Arc::new(std::sync::OnceLock::new());
        let (stopping, cancel_from, stop_began) = (previews.clone(), works.clone(), stopped_at.clone());
        let sessions = state.preview_sessions.clone();
        let served = serve_until_stopped(listener, router(state), &mut signals, move || {
            sessions.end_all();
            let _ = stop_began.set(begin_stop(&stopping, &cancel_from));
        })
        .await;
        idle_stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let began = stopped_at.get().copied().unwrap_or_else(std::time::Instant::now);
        unpublish_during(started.owned, rig, finish_stop(previews, works, began + SHUTDOWN_WORK_WAIT)).await;
        served
    });
    end_runtime(rt, RUNTIME_EXIT_WAIT);
    served
}

async fn reach_from_the_tailnet(
    listener: &tokio::net::TcpListener,
    rig: &crate::client_remote::Rig,
) -> Result<crate::client_remote::Started> {
    let remote = read_remote_setting()?;
    let port = listener.local_addr()?.port();
    let rig = rig.clone();
    let started = tokio::task::spawn_blocking(move || crate::client_remote::start(remote, port, &rig)).await?;
    log_lines(started.log.clone());
    Ok(started)
}

async fn unpublish_during(
    owned: Option<darkmux_fleet::overlay::ServeEntry>,
    rig: crate::client_remote::Rig,
    rest: impl std::future::Future,
) {
    let unpublish = owned.map(|entry| tokio::task::spawn_blocking(move || crate::client_remote::stop(&entry, &rig)));
    rest.await;
    if let Some(unpublish) = unpublish {
        log_lines(unpublish.await.unwrap_or_default());
    }
}

pub(crate) fn swept_partials(state: &ClientServerState) -> Vec<String> {
    let Ok(base) = (state.worktrees_base)() else {
        return Vec::new();
    };
    crate::client_workspace::sweep_partials(&base)
        .into_iter()
        .map(|name| format!("darkmux client serve: removed workspace {name}'s unfinished clone or removal (a stop interrupted it)"))
        .collect()
}

pub(crate) fn reaped_cleanings(state: &ClientServerState) -> Vec<String> {
    let Ok(base) = (state.worktrees_base)() else {
        return Vec::new();
    };
    let left = state.previews.reap_cleanings(&base);
    if left.is_empty() {
        return Vec::new();
    }
    vec![format!(
        "darkmux client serve: deleting {} tree(s) a clean preview start moved aside and a stop left",
        left.len()
    )]
}

/// With [`RUNTIME_EXIT_WAIT`] the whole stop fits launchd's 20 s before SIGKILL. Why: #3496, #3526.
const SHUTDOWN_WORK_WAIT: std::time::Duration = std::time::Duration::from_secs(CANCEL_GRACE.as_secs() + 5);

const RUNTIME_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);

fn begin_stop(previews: &crate::client_preview::Previews, works: &Mutex<HashMap<String, WorkEntry>>) -> std::time::Instant {
    previews.begin_shutdown();
    let canceled = cancel_running_work(works);
    if !canceled.is_empty() {
        eprintln!("darkmux client serve: canceling running work ({})", canceled.join(", "));
    }
    std::time::Instant::now()
}

async fn finish_stop(
    previews: Arc<crate::client_preview::Previews>,
    works: Arc<Mutex<HashMap<String, WorkEntry>>>,
    work_until: std::time::Instant,
) -> Vec<String> {
    let ending = tokio::task::spawn_blocking(move || end_running_work(&works, work_until));
    let stopping = tokio::task::spawn_blocking(move || {
        let removed = previews.stop_all();
        let deleting = previews.wait_cleanings(work_until);
        if deleting > 0 {
            eprintln!(
                "darkmux client serve: {deleting} background delete(s) of a clean preview start still running; \
                 no longer waiting (what they leave is deleted when client serve next starts)"
            );
        }
        removed
    });
    match tokio::time::timeout_at(work_until.into(), stopping).await {
        Ok(removed) => {
            let removed = removed.unwrap_or_default();
            for name in &removed {
                eprintln!("{}", preview_log_line(name, "shutdown", "stopped"));
            }
            eprintln!("darkmux client serve: previews stopped ({})", removed.len());
        }
        Err(_) => eprintln!(
            "darkmux client serve: docker had not removed every preview container by the stop's bound; \
             no longer waiting (each stops itself once this process's heartbeat goes stale)"
        ),
    }
    let left = ending.await.unwrap_or_default();
    if !left.is_empty() {
        eprintln!(
            "darkmux client serve: work still running after its cancel; no longer waiting for it ({})",
            left.join(", ")
        );
    }
    left
}

fn cancel_running_work(works: &Mutex<HashMap<String, WorkEntry>>) -> Vec<String> {
    let works = works.lock().unwrap();
    let mut running: Vec<String> = works
        .iter()
        .filter(|(_, w)| matches!(w.status, WorkStatus::Running))
        .map(|(id, w)| {
            w.cancel.request();
            id.clone()
        })
        .collect();
    running.sort();
    running
}

pub(crate) fn end_running_work(works: &Mutex<HashMap<String, WorkEntry>>, until: std::time::Instant) -> Vec<String> {
    loop {
        let running = cancel_running_work(works);
        if running.is_empty() || std::time::Instant::now() >= until {
            return running;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Dropping the runtime would wait without bound on a run that outlived its cancel. Why: #3526.
pub(crate) fn end_runtime(rt: tokio::runtime::Runtime, within: std::time::Duration) {
    rt.shutdown_timeout(within);
}

/// `client revoke` only edits the store, so nothing else could stop them. Why: #3526.
pub fn unpaired_tick(state: &ClientServerState) -> Vec<String> {
    let Ok(store) = state.store.peek() else {
        return Vec::new();
    };
    let paired: std::collections::HashSet<String> = store.clients.into_iter().map(|c| c.id).collect();
    let mut lines = cancel_unpaired_work(&state.works, &paired);
    let Ok(base) = (state.worktrees_base)() else {
        return lines;
    };
    let unpaired = |workspace: &str| {
        crate::client_workspace::owner_of(&base, workspace).is_some_and(|owner| !paired.contains(&owner))
    };
    for name in state.previews.stop_live(unpaired) {
        lines.push(preview_log_line(&name, "revoked", "stopped: its app is no longer paired"));
    }
    lines
}

fn cancel_unpaired_work(
    works: &Mutex<HashMap<String, WorkEntry>>,
    paired: &std::collections::HashSet<String>,
) -> Vec<String> {
    let works = works.lock().unwrap();
    let mut lines: Vec<String> = works
        .iter()
        .filter(|(_, w)| matches!(w.status, WorkStatus::Running) && !w.cancel.requested())
        .filter(|(_, w)| !paired.contains(&w.client_id))
        .map(|(id, w)| {
            w.cancel.request();
            format!("darkmux client serve: work {id}: canceled: its app is no longer paired")
        })
        .collect();
    lines.sort();
    lines
}

fn store_stamp(store: &ClientStore) -> Option<(Option<std::time::SystemTime>, u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(store.path()).ok()?;
    Some((meta.modified().ok(), meta.len(), meta.ino()))
}

/// The whole shutdown fits launchd's 20 s before SIGKILL; only a wedged docker call outlasts it. Why: #3496.
const SHUTDOWN_DRAIN: std::time::Duration = std::time::Duration::from_secs(5);

/// A connection still open past the drain (half a request, which a container can hold) is dropped. Why: #3496.
async fn serve_until_stopped(
    listener: tokio::net::TcpListener,
    app: Router,
    signals: &mut ShutdownSignals,
    on_stop: impl FnOnce(),
) -> Result<()> {
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let mut serving = tokio::spawn(serve_client_listener(listener, app, stopped));
    let ended = tokio::select! {
        ended = &mut serving => Some(ended),
        signal = signals.next() => {
            eprintln!("darkmux client serve: stopping ({signal})");
            None
        }
    };
    if ended.is_none() {
        on_stop();
    }
    let ended = match ended {
        Some(ended) => ended,
        None => {
            let _ = stop.send(true);
            tokio::select! {
                ended = &mut serving => ended,
                _ = tokio::time::sleep(SHUTDOWN_DRAIN) => {
                    eprintln!(
                        "darkmux client serve: connections still open after {}s; no longer waiting for them",
                        SHUTDOWN_DRAIN.as_secs()
                    );
                    serving.abort();
                    Ok(())
                }
                signal = signals.next() => {
                    eprintln!("darkmux client serve: {signal} again; no longer waiting for open connections");
                    serving.abort();
                    Ok(())
                }
            }
        }
    };
    ended.context("the server task")
}

/// Connections are capped and idle ones closed, so the tailnet cannot take this process's fds. Why: #3658.
pub(crate) async fn serve_client_listener(
    listener: tokio::net::TcpListener,
    app: Router,
    stop: tokio::sync::watch::Receiver<bool>,
) {
    crate::bounded_serve::serve_kept_alive(listener, app, crate::bounded_serve::CLIENT, stop).await;
}

/// Installed once, at the start of `run`: the default action never runs. Why: #3591.
struct ShutdownSignals {
    #[cfg(unix)]
    streams: [(Option<tokio::signal::unix::Signal>, &'static str); 3],
}

impl ShutdownSignals {
    fn install() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let on = |kind: SignalKind, name| (signal(kind).ok(), name);
            ShutdownSignals {
                streams: [
                    on(SignalKind::interrupt(), "SIGINT"),
                    on(SignalKind::terminate(), "SIGTERM"),
                    on(SignalKind::hangup(), "SIGHUP"),
                ],
            }
        }
        #[cfg(not(unix))]
        ShutdownSignals {}
    }

    async fn next(&mut self) -> &'static str {
        #[cfg(unix)]
        {
            let [(int, a), (term, b), (hup, c)] = &mut self.streams;
            tokio::select! {
                _ = recv(int) => *a,
                _ = recv(term) => *b,
                _ = recv(hup) => *c,
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "Ctrl-C"
        }
    }
}

#[cfg(unix)]
async fn recv(stream: &mut Option<tokio::signal::unix::Signal>) {
    match stream {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

pub fn router(state: ClientServerState) -> Router {
    crate::routes::client_router(state)
}

pub(crate) async fn no_such_route() -> Response {
    err(StatusCode::NOT_FOUND, ClientCode::NotFound, "no such route")
}

pub(crate) async fn method_not_allowed() -> Response {
    err(StatusCode::METHOD_NOT_ALLOWED, ClientCode::MethodNotAllowed, "method not allowed")
}

/// Only this machine's apps or a paired tailnet device; never a web page (`Origin`), JSON bodies only.
/// Why: #3447, #3560.
pub(crate) async fn only_this_machines_apps(
    State(state): State<ClientServerState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if let Err(refused) = let_in(&state, &mut req).await {
        return *refused;
    }
    match refused_while_stopping(&state, req).await {
        Ok((req, turn)) => {
            let response = next.run(req).await;
            drop(turn);
            response
        }
        Err(refused) => refused,
    }
}

async fn let_in(state: &ClientServerState, req: &mut axum::extract::Request) -> Result<(), Refused> {
    let via = match admitted(state, req)? {
        Gate::Pairing(forwarded) => {
            req.extensions_mut().insert(forwarded);
            RequestVia::Tailnet
        }
        gate => match device_checked(state, gate).await? {
            Some(()) => RequestVia::Tailnet,
            None => RequestVia::Local,
        },
    };
    req.extensions_mut().insert(via);
    Ok(())
}

/// The body is read first, so one still arriving when the stop began is refused too. Why: #3545.
async fn refused_while_stopping(
    state: &ClientServerState,
    req: axum::extract::Request,
) -> Result<(axum::extract::Request, Option<tokio::sync::OwnedSemaphorePermit>), Response> {
    use axum::http::Method;
    if matches!(*req.method(), Method::GET | Method::HEAD) {
        return Ok((req, None));
    }
    let limits = &state.body_limits;
    let (limit, too_large, turn) = match body_cap(state, &req) {
        Some(image) => (image, image_too_large as fn() -> Response, Some(image_turn(limits).await?)),
        None => (MAX_BODY_BYTES, body_too_large as fn() -> Response, None),
    };
    let (parts, body) = req.into_parts();
    let bytes = match tokio::time::timeout(limits.read_timeout, axum::body::to_bytes(body, limit)).await {
        Ok(read) => read.map_err(|_| too_large())?,
        Err(_) => return Err(body_too_slow(limits.read_timeout)),
    };
    if state.previews.stopping() {
        return Err(stopping_refusal());
    }
    Ok((axum::extract::Request::from_parts(parts, Body::from(bytes)), turn))
}

/// Anything but a paired app's image is refused past 64 KB without the rest being read. Why: #3545.
fn body_cap(state: &ClientServerState, req: &axum::extract::Request) -> Option<usize> {
    let route = req.extensions().get::<axum::extract::MatchedPath>();
    let image = req.method() == axum::http::Method::POST && route.is_some_and(|r| r.as_str() == IMAGE_ROUTE);
    (image && authenticate(state, req.headers()).is_ok()).then_some(MAX_IMAGE_BODY_BYTES)
}

async fn image_turn(limits: &BodyLimits) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    let busy = || {
        err(
            StatusCode::TOO_MANY_REQUESTS,
            ClientCode::TooManyRequests,
            format!("darkmux is already receiving {IMAGE_READS} images; send this one again once one has been added"),
        )
    };
    match tokio::time::timeout(limits.read_timeout, limits.image_reads.clone().acquire_owned()).await {
        Ok(Ok(turn)) => Ok(turn),
        _ => Err(busy()),
    }
}

fn body_too_slow(limit: std::time::Duration) -> Response {
    err(
        StatusCode::REQUEST_TIMEOUT,
        ClientCode::BadRequest,
        format!("the request's body did not arrive within {} seconds", limit.as_secs_f64()),
    )
}

fn body_too_large() -> Response {
    err(
        StatusCode::PAYLOAD_TOO_LARGE, ClientCode::PayloadTooLarge,
        format!("body larger than {MAX_BODY_BYTES} bytes"),
    )
}

fn image_too_large() -> Response {
    err(
        StatusCode::PAYLOAD_TOO_LARGE,
        ClientCode::PayloadTooLarge,
        format!("an image is at most {} MiB", crate::client_image::MAX_IMAGE_BYTES / (1024 * 1024)),
    )
}

pub(crate) fn stopping_refusal() -> Response {
    err(
        StatusCode::SERVICE_UNAVAILABLE, ClientCode::Unavailable,
        "darkmux client serve is stopping; send the request again once it is back",
    )
}

enum Gate {
    Local,
    Device {
        from: std::net::IpAddr,
        login: String,
        expect: crate::client_tailnet::TailnetDevice,
    },
    Pairing(Forwarded),
}

/// Neither checked yet: any process on this Mac can send these headers. Why: #3560.
#[derive(Debug, Clone)]
pub(crate) struct Forwarded {
    pub(crate) from: std::net::IpAddr,
    pub(crate) login: String,
}

fn admitted(state: &ClientServerState, req: &axum::extract::Request) -> Result<Gate, Refused> {
    use crate::client_tailnet::Arrival;
    let peer = req.extensions().get::<axum::extract::ConnectInfo<SocketAddr>>().map(|c| c.0);
    let entry = state.tailnet_entry.as_ref();
    let arrival = crate::client_tailnet::arrival(peer, req.headers(), state.bound, entry);
    if let Some((status, code, why)) = foreign_request(req, &arrival, entry) {
        return Err(refuse(status, code, why));
    }
    match arrival {
        Arrival::Tailnet { login, from } => remote_admitted(state, req, login.as_deref(), from),
        _ => Ok(Gate::Local),
    }
}

/// The headers alone are never enough: any process here can send them to loopback. Why: #3560.
fn remote_admitted(
    state: &ClientServerState,
    req: &axum::extract::Request,
    login: Option<&str>,
    from: std::net::IpAddr,
) -> Result<Gate, Refused> {
    let forbidden = |(code, why): (ClientCode, String)| refuse(StatusCode::FORBIDDEN, code, why);
    let route = req.extensions().get::<axum::extract::MatchedPath>();
    if route.is_some_and(|r| crate::routes::takes_no_token(r.as_str())) {
        let login = crate::client_tailnet::pairing_login(login).map_err(forbidden)?;
        return Ok(Gate::Pairing(Forwarded { from, login }));
    }
    let client = authenticate(state, req.headers())?;
    let url = state.tailnet_entry.as_ref().map(darkmux_fleet::overlay::ServeEntry::url).unwrap_or_default();
    let paired = crate::client_tailnet::identity_checked(client.tailnet.as_ref(), login, &url).map_err(forbidden)?;
    Ok(Gate::Device { from, login: paired.login.clone(), expect: paired.device.clone() })
}

/// Fail closed: a `whois` that fails, names no device or another user refuses. Why: #3560.
async fn device_checked(state: &ClientServerState, gate: Gate) -> Result<Option<()>, Refused> {
    let Gate::Device { from, login, expect } = gate else {
        return Ok(None);
    };
    let found = whois(state, from).await;
    match crate::client_tailnet::device_refusal(&expect, found, &login) {
        Some((code, why)) => Err(refuse(StatusCode::FORBIDDEN, code, why)),
        None => Ok(Some(())),
    }
}

async fn status(state: &ClientServerState) -> Result<crate::client_tailnet::TailnetStatus, String> {
    crate::client_tailnet::tailnet_status(&state.tailnet_status, &state.status_cache, &state.tailnet_calls).await
}

/// A made-up address is no device and costs no call; an unreadable status refuses. Why: #3560.
pub(crate) async fn whois(state: &ClientServerState, from: std::net::IpAddr) -> Result<Option<darkmux_fleet::NodeIdentity>, String> {
    if !status(state).await?.peers.contains(&from) {
        return Ok(None);
    }
    crate::client_tailnet::device_at(&state.device_at, &state.device_cache, &state.tailnet_calls, from).await
}

/// Fail closed. Why: #3560.
async fn forwarded_identity(state: &ClientServerState, f: &Forwarded) -> Result<crate::client_tailnet::TailnetIdentity, Refused> {
    let found = whois(state, f.from).await;
    let device = crate::client_tailnet::device_named(found, &f.login)
        .map_err(|(code, why)| refuse(StatusCode::FORBIDDEN, code, why))?;
    Ok(crate::client_tailnet::TailnetIdentity { login: f.login.clone(), device })
}

fn foreign_request(
    req: &axum::extract::Request,
    arrival: &crate::client_tailnet::Arrival,
    entry: Option<&darkmux_fleet::overlay::ServeEntry>,
) -> Option<(StatusCode, ClientCode, String)> {
    use axum::http::header::ORIGIN;
    if *arrival == crate::client_tailnet::Arrival::Foreign {
        return Some(crate::client_tailnet::not_from_here(entry));
    }
    if req.headers().contains_key(ORIGIN) {
        return Some((
            StatusCode::FORBIDDEN,
            ClientCode::NotLocal,
            "a request from a web page (it carries an Origin header) is refused: only an app may use darkmux client serve".to_string(),
        ));
    }
    if req.method() == axum::http::Method::POST && has_body(req) && !is_json(req) {
        return Some((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ClientCode::UnsupportedMediaType,
            "a request body must be Content-Type: application/json".to_string(),
        ));
    }
    None
}

fn has_body(req: &axum::extract::Request) -> bool {
    use axum::body::HttpBody;
    req.body().size_hint().exact() != Some(0)
}

fn is_json(req: &axum::extract::Request) -> bool {
    req.headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
}

pub(crate) fn err(status: StatusCode, code: ClientCode, msg: impl Into<String>) -> Response {
    (status, Json(ClientError { error: msg.into(), code, holder: None, work_id: None, paths: None })).into_response()
}

pub(crate) fn err_with(status: StatusCode, error: ClientError) -> Response {
    (status, Json(error)).into_response()
}

/// Refused as a coded JSON 400, never axum's plain-text rejection. Why: #3468.
pub(crate) struct ClientPath<T>(pub T);

#[axum::async_trait]
impl<T, S> axum::extract::FromRequestParts<S> for ClientPath<T>
where
    T: serde::de::DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, Response> {
        use axum::response::IntoResponse as _;
        match UrlPath::<T>::from_request_parts(parts, state).await {
            Ok(UrlPath(v)) => Ok(ClientPath(v)),
            Err(e) => {
                let text = e.body_text();
                let _ = e.into_response();
                Err(err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, text))
            }
        }
    }
}

/// A coded 500, never a dropped connection. Why: #3468.
pub(crate) fn panic_response(_panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    eprintln!("darkmux client serve: a handler panicked");
    err(StatusCode::INTERNAL_SERVER_ERROR, ClientCode::Internal, "internal error; see the darkmux client serve log")
}

pub(crate) type Refused = Box<Response>;

pub(crate) fn refuse(status: StatusCode, code: ClientCode, msg: impl Into<String>) -> Refused {
    Box::new(err(status, code, msg))
}

fn not_found() -> Response {
    err(StatusCode::NOT_FOUND, ClientCode::NotFound, "not found")
}

pub(crate) fn internal(e: anyhow::Error) -> Response {
    eprintln!("darkmux client serve: {e:#}");
    err(
        StatusCode::INTERNAL_SERVER_ERROR, ClientCode::Internal,
        "internal error; see the darkmux client serve log",
    )
}

pub(crate) async fn json_body<T: serde::de::DeserializeOwned>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES).await.map_err(|_| body_too_large())?;
    serde_json::from_slice(&bytes)
        .map_err(|e| err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("bad JSON body: {e}")))
}

fn clean_text(s: &str, field: &str, min: usize, max: usize) -> Result<(), Refused> {
    let n = s.chars().count();
    if n < min || n > max || s.chars().any(char::is_control) {
        return Err(refuse(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            format!("`{field}` must be {min}-{max} characters with no control characters"),
        ));
    }
    Ok(())
}

/// Also nothing the approval surface would hide, so it is stored as it is shown. Why: #3658.
fn shown_text(s: &str, field: &str, min: usize, max: usize) -> Result<(), Refused> {
    clean_text(s, field, min, max)?;
    refused_unless(
        darkmux_platform::display_safe(s) == s,
        format!("`{field}` must have no invisible formatting characters (bidirectional controls or marks, zero-width characters)"),
    )
}

/// Also nothing [`escape_text_strict`] would escape, so the operator compares it as stored. Why: #3658.
fn exact_text(s: &str, field: &str, min: usize, max: usize) -> Result<(), Refused> {
    clean_text(s, field, min, max)?;
    refused_unless(
        darkmux_types::user_files::escape_text_strict(s) == s,
        format!("`{field}` must have no invisible, formatting or right-to-left characters: it is compared character for character"),
    )
}

fn refused_unless(ok: bool, why: String) -> Result<(), Refused> {
    ok.then_some(()).ok_or_else(|| refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, why))
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairBody {
    device_name: String,
    code: String,
    pair_secret: String,
    /// Accepted for apps built against the first contract, and ignored: what
    /// a paired app may run is this machine's `clients.profiles`.
    #[serde(default)]
    #[allow(dead_code)]
    #[schemars(with = "Option<serde_json::Value>")]
    scopes: Option<serde::de::IgnoredAny>,
}

pub(crate) async fn pair_handler(
    State(state): State<ClientServerState>,
    peer: Option<axum::extract::ConnectInfo<SocketAddr>>,
    caller: Option<axum::Extension<Forwarded>>,
    body: Body,
) -> Response {
    let req: PairBody = match json_body(body).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let checks = [
        shown_text(&req.device_name, "device_name", 1, 64),
        exact_text(&req.code, "code", 1, 16),
        clean_text(&req.pair_secret, "pair_secret", 16, 256),
    ];
    if let Some(Err(r)) = checks.into_iter().find(Result::is_err) {
        return *r;
    }
    let now = (state.now)();
    match caller {
        Some(axum::Extension(forwarded)) => remote_pair(&state, req, &forwarded, now).await,
        None => local_pair(&state, req, peer, now).await,
    }
}

async fn local_pair(
    state: &ClientServerState,
    req: PairBody,
    peer: Option<axum::extract::ConnectInfo<SocketAddr>>,
    now: u64,
) -> Response {
    let (record, holders) = match new_request(state, req, peer, now).await {
        Ok(made) => made,
        Err(e) => return internal(e),
    };
    let (request_id, code) = (record.request_id.clone(), record.code.clone());
    // The per-process bound counts a shared connection against its lowest holder; trust needs exactly one. Why: #3544.
    let from = holders.first().copied();
    let sender = crate::client_trust::sender_of(state, &holders).await;
    match add_pending(state, record, from.map(Requester::Process), now) {
        Ok(true) => {
            let peer = peer.map(|axum::extract::ConnectInfo(p)| p);
            log_lines(crate::client_trust::decide(state, (&request_id, &code), peer, from, sender).await);
            pair_accepted(request_id)
        }
        Ok(false) => queue_full(),
        Err(e) => internal(e),
    }
}

/// Cheapest check first; stored with Tailscale's identity, never approved on its own, evicts nothing.
/// Why: #3560.
async fn remote_pair(state: &ClientServerState, req: PairBody, f: &Forwarded, now: u64) -> Response {
    let room = state.store.read().map(|file| remote_room(&file, None, now));
    match room {
        Ok(true) => {}
        Ok(false) => return queue_full(),
        Err(e) => return internal(e),
    }
    let own = status(state).await.map(|s| s.own_login);
    if let Some((status, code, why)) = crate::client_tailnet::owner_refusal(&f.login, &own) {
        return err(status, code, why);
    }
    let identity = match forwarded_identity(state, f).await {
        Ok(identity) => identity,
        Err(refused) => return *refused,
    };
    store_remote(state, req, identity, now)
}

fn store_remote(state: &ClientServerState, req: PairBody, identity: crate::client_tailnet::TailnetIdentity, now: u64) -> Response {
    match stored_remote(state, req, &identity, now) {
        Ok(Some((request_id, code))) => {
            let from = Requester::Device(identity.device.id.clone());
            log_lines(crate::client_trust::decide_remote(state, (&request_id, &code), from, &identity));
            pair_accepted(request_id)
        }
        Ok(None) => queue_full(),
        Err(e) => internal(e),
    }
}

fn stored_remote(
    state: &ClientServerState,
    req: PairBody,
    identity: &crate::client_tailnet::TailnetIdentity,
    now: u64,
) -> Result<Option<(String, String)>> {
    let mut record = pending_for(req, now)?;
    record.tailnet = Some(identity.clone());
    let ids = (record.request_id.clone(), record.code.clone());
    state.store.update(|f| {
        prune(f, now);
        if !remote_room(f, Some(&identity.device.id), now) {
            return Ok(None);
        }
        f.pending.push(record);
        Ok(Some(ids))
    })
}

/// A remote request that does not fit is refused, never makes room: a local process can name any device. Why: #3560.
fn remote_room(f: &ClientsFile, device: Option<&str>, now: u64) -> bool {
    let live: Vec<&PendingRequest> = f.pending.iter().filter(|p| p.live(now)).collect();
    let remote: Vec<&crate::client_tailnet::TailnetIdentity> = live.iter().filter_map(|p| p.tailnet.as_ref()).collect();
    let mine = remote.iter().filter(|t| Some(t.device.id.as_str()) == device).count();
    live.len() < MAX_PENDING && remote.len() < MAX_REMOTE_PENDING && mine < PAIR_REQUESTS_PER_PROCESS
}

fn pair_accepted(request_id: String) -> Response {
    (StatusCode::ACCEPTED, Json(PairAccepted { request_id })).into_response()
}

fn queue_full() -> Response {
    err(StatusCode::TOO_MANY_REQUESTS, ClientCode::TooManyRequests, "too many pairing requests are waiting; try again later")
}

async fn new_request(
    state: &ClientServerState,
    req: PairBody,
    peer: Option<axum::extract::ConnectInfo<SocketAddr>>,
    now: u64,
) -> Result<(PendingRequest, Vec<u32>)> {
    let record = pending_for(req, now)?;
    let from = peer_holders_of(state, peer).await;
    Ok((record, from))
}

fn pending_for(req: PairBody, now: u64) -> Result<PendingRequest> {
    Ok(PendingRequest {
        request_id: format!("r-{}", random_hex(16)?),
        device_name: req.device_name,
        code: req.code,
        pair_secret_hash: hash_hex(&req.pair_secret),
        created: now,
        status: PendingStatus::Pending,
        client_name: None,
        client_id: None,
        auto_approved: None,
        tailnet: None,
    })
}

/// From a round that began after it arrived; a request whose sender left starts none. Why: #3498.
pub(crate) async fn peer_holders_of(state: &ClientServerState, peer: Option<axum::extract::ConnectInfo<SocketAddr>>) -> Vec<u32> {
    use std::sync::atomic::Ordering::SeqCst;
    let Some(axum::extract::ConnectInfo(p)) = peer else {
        return Vec::new();
    };
    let rounds = state.pair_lookups.clone();
    let _waiting = Waiting::new(&rounds, p);
    let arrived = rounds.begun.load(SeqCst);
    let turn = rounds.turn.clone().lock_owned().await;
    if let Some(answer) = rounds.answer_since(arrived, p) {
        return answer;
    }
    let round = rounds.begun.fetch_add(1, SeqCst) + 1;
    let wanted = rounds.waiting.lock().unwrap().clone();
    let (st, r) = (state.clone(), rounds.clone());
    // The turn and the answers go with the round, so it is the only one running. Why: #3498.
    tokio::task::spawn_blocking(move || {
        let _one_round_at_a_time = turn;
        let found = (st.peer_processes)(st.bound, &wanted).unwrap_or_default();
        let holders = found.get(&p).cloned().unwrap_or_default();
        *r.last.lock().unwrap() = (round, found);
        holders
    })
    .await
    .unwrap_or_default()
}

fn add_pending(state: &ClientServerState, record: PendingRequest, from: Option<Requester>, now: u64) -> Result<bool> {
    state.store.update(|f| {
        prune(f, now);
        let mut peers = state.pair_peers.lock().unwrap();
        make_room(f, &mut peers, from.clone(), now);
        if f.pending.iter().filter(|p| p.live(now)).count() >= MAX_PENDING {
            return Ok(false);
        }
        if let Some(who) = from {
            peers.insert(record.request_id.clone(), who);
        }
        f.pending.push(record);
        Ok(true)
    })
}

/// Every container arrives from Docker's one forwarding process, so no one process may fill the queue. Why: #3498.
fn make_room(f: &mut ClientsFile, peers: &mut HashMap<String, Requester>, from: Option<Requester>, now: u64) {
    peers.retain(|id, _| f.pending.iter().any(|p| &p.request_id == id && p.live(now)));
    let Some(who) = from else { return };
    let mut mine: Vec<String> = f
        .pending
        .iter()
        .filter(|p| p.live(now) && peers.get(&p.request_id) == Some(&who))
        .map(|p| p.request_id.clone())
        .collect();
    while mine.len() >= PAIR_REQUESTS_PER_PROCESS {
        let oldest = mine.remove(0);
        f.pending.retain(|p| p.request_id != oldest);
        peers.remove(&oldest);
    }
}

/// Only the way the pairing was asked for: a poll another way learns and uses up nothing. Why: #3560.
fn poll_pending(
    f: &mut ClientsFile,
    request_id: &str,
    secret: &str,
    polling: Option<&crate::client_tailnet::TailnetIdentity>,
    now: u64,
) -> Result<PollOutcome> {
    use crate::client_tailnet::{poll_refusal, PollRefusal};
    prune(f, now);
    let Some(i) = f.pending.iter().position(|p| p.request_id == request_id) else {
        return Ok(PollOutcome::NotFound);
    };
    if !secret_matches(&f.pending[i].pair_secret_hash, secret) {
        return Ok(PollOutcome::NotFound);
    }
    match poll_refusal(f.pending[i].tailnet.as_ref(), polling) {
        Some(PollRefusal::NotFound) => return Ok(PollOutcome::NotFound),
        Some(PollRefusal::Coded(code, why)) => return Ok(PollOutcome::Refused(code, why)),
        None => {}
    }
    let p = f.pending[i].clone();
    if p.status == PendingStatus::Denied {
        return Ok(PollOutcome::Status(PairPoll::Denied));
    }
    if p.expired(now) {
        return Ok(PollOutcome::Status(PairPoll::Expired));
    }
    if p.status == PendingStatus::Pending {
        return Ok(PollOutcome::Status(PairPoll::Pending));
    }
    collect(f, i, p, now)
}

/// The request is dropped, so the token is collected exactly once and never stored. Why: #3916.
fn collect(f: &mut ClientsFile, i: usize, p: PendingRequest, now: u64) -> Result<PollOutcome> {
    let token = random_hex(32)?;
    let client_name = p.client_name.clone().unwrap_or_else(|| {
        let taken: Vec<String> = f.clients.iter().map(|c| c.name.clone()).collect();
        client_name_for(&p.device_name, &taken)
    });
    let id = match p.client_id.clone() {
        Some(id) => id,
        None => new_client_id()?,
    };
    f.clients.push(ApprovedClient {
        name: client_name.clone(),
        id,
        created: now,
        token_hash: hash_hex(&token),
        auto_approved: p.auto_approved.clone(),
        tailnet: p.tailnet.clone(),
    });
    f.pending.remove(i);
    Ok(PollOutcome::Approved { client_name, token })
}

enum PollOutcome {
    NotFound,
    Refused(ClientCode, String),
    Status(PairPoll),
    Approved { client_name: String, token: String },
}

fn policy_or_503(state: &ClientServerState) -> Result<Option<Vec<String>>, Refused> {
    (state.profiles_policy)().map_err(|e| refuse(StatusCode::SERVICE_UNAVAILABLE, ClientCode::Unavailable, e))
}

pub(crate) async fn poll_handler(
    State(state): State<ClientServerState>,
    ClientPath(request_id): ClientPath<String>,
    caller: Option<axum::Extension<Forwarded>>,
    headers: HeaderMap,
) -> Response {
    let Some(secret) = headers.get("x-pair-secret").and_then(|v| v.to_str().ok()) else {
        return not_found();
    };
    // Read before anything is consumed, so an unreadable policy never costs the one token delivery. Why: #3447.
    let policy = match policy_or_503(&state) {
        Ok(p) => p,
        Err(r) => return *r,
    };
    let now = (state.now)();
    let polling = match caller {
        Some(axum::Extension(f)) => match polled_identity(&state, &request_id, secret, &f).await {
            Ok(identity) => Some(identity),
            Err(refused) => return *refused,
        },
        None => None,
    };
    let outcome = state.store.update(|f| poll_pending(f, &request_id, secret, polling.as_ref(), now));
    poll_answer(outcome, &policy)
}

fn poll_answer(outcome: Result<PollOutcome>, policy: &Option<Vec<String>>) -> Response {
    match outcome {
        Ok(PollOutcome::NotFound) => not_found(),
        Ok(PollOutcome::Refused(code, why)) => err(StatusCode::FORBIDDEN, code, why),
        Ok(PollOutcome::Status(s)) => Json(s).into_response(),
        Ok(PollOutcome::Approved { client_name, token }) => Json(PairPoll::Approved {
            client_name,
            token,
            scopes: ClientScopes::of(policy),
        })
        .into_response(),
        Err(e) => internal(e),
    }
}

/// Asked of Tailscale only once the id and secret match: a made-up one costs no call. Why: #3560.
async fn polled_identity(
    state: &ClientServerState,
    request_id: &str,
    secret: &str,
    f: &Forwarded,
) -> Result<crate::client_tailnet::TailnetIdentity, Refused> {
    let stored = state.store.read().map_err(|e| Box::new(internal(e)))?;
    let known = stored.pending.iter().any(|p| p.request_id == request_id && secret_matches(&p.pair_secret_hash, secret));
    if !known {
        return Err(Box::new(not_found()));
    }
    forwarded_identity(state, f).await
}

/// Every stored hash compared, no early exit, each in constant time; the store is read per request.
/// Why: #3658, #3916.
pub(crate) fn authenticate(
    state: &ClientServerState,
    headers: &HeaderMap,
) -> Result<ApprovedClient, Refused> {
    let unauthorized = || err(StatusCode::UNAUTHORIZED, ClientCode::Unauthorized, "missing or unknown bearer token");
    let token = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(unauthorized)?;
    let clients = state.store.read_for_check().map_err(internal)?.clients;
    let found = clients.into_iter().fold(None, |hit, c| {
        let ok = secret_matches(&c.token_hash, token);
        if ok && hit.is_none() {
            Some(c)
        } else {
            hit
        }
    });
    found.ok_or_else(|| Box::new(unauthorized()))
}

/// This machine, as `/client/whoami` and `/client/profiles` name it.
#[derive(Debug, Clone, Serialize, PartialEq, schemars::JsonSchema)]
pub struct ClientMachine {
    /// `m-` and 16 hex digits of a hash of the hardware uuid (never the
    /// uuid itself): stable across renames and every device that pairs.
    pub id: String,
    /// The fleet name (`DARKMUX_MACHINE_ID`, else the hostname).
    pub name: String,
}

impl ClientMachine {
    pub fn from_parts(hardware_uid: Option<&str>, name: &str) -> ClientMachine {
        let basis = hardware_uid
            .map(|u| format!("uid:{u}"))
            .unwrap_or_else(|| format!("name:{name}"));
        let hash = blake3::hash(format!("darkmux client machine {basis}").as_bytes())
            .to_hex()
            .to_string();
        ClientMachine {
            id: format!("m-{}", &hash[..16]),
            name: name.to_string(),
        }
    }

    pub fn this_one() -> ClientMachine {
        let name = darkmux_flow::resolve_machine_id().unwrap_or_else(|| "this machine".to_string());
        ClientMachine::from_parts(darkmux_hardware::machine_uid(), &name)
    }
}

pub use crate::client_profiles::ClientProfileInfo;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct ProfilesQuery {
    role: Option<String>,
}

pub(crate) async fn profiles_handler(
    State(state): State<ClientServerState>,
    query: Result<axum::extract::Query<ProfilesQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authenticate(&state, &headers) {
        return *r;
    }
    let query = match query {
        Ok(axum::extract::Query(q)) => q,
        Err(e) => return err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, e.body_text()),
    };
    let role = query.role.unwrap_or_else(|| "coder".to_string());
    let names = match listable_profiles(&state, &role) {
        Ok(names) => names,
        Err(r) => return *r,
    };
    let st = state.clone();
    let asked = role.clone();
    let profiles = tokio::task::spawn_blocking(move || describe_listed(&st, &asked, &names))
        .await
        .unwrap_or_default();
    Json(ClientProfiles {
        role,
        profiles,
        machine: state.machine.clone(),
    })
    .into_response()
}

fn listable_profiles(state: &ClientServerState, role: &str) -> Result<Vec<String>, Refused> {
    match (state.role_known)(role) {
        Ok(true) => {}
        Ok(false) => {
            return Err(refuse(
                StatusCode::BAD_REQUEST, ClientCode::BadRequest,
                format!("no role {role} on this machine"),
            ))
        }
        Err(e) => return Err(Box::new(internal(anyhow!(e)))),
    }
    local_profiles(state, role)
}

fn local_profiles(state: &ClientServerState, role: &str) -> Result<Vec<String>, Refused> {
    if let Some(list) = policy_or_503(state)? {
        return Ok(list);
    }
    let own = (state.resolve_profile)(role, None).map_err(forbidden)?;
    let all = (state.registry_profiles)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    // The role's own is listed only when it runs here too. Why: #3447.
    let mut names: Vec<String> = matches!((state.profile_is_local)(role, &own), Ok(true))
        .then(|| own.clone())
        .into_iter()
        .collect();
    names.extend(all.into_iter().filter(|n| {
        n != &own
            && !n.contains('@')
            && matches!((state.profile_is_local)(role, n), Ok(true))
            && (state.resolve_profile)(role, Some(n)).is_ok()
    }));
    Ok(names)
}

/// One the registry can't describe is listed with its error, never dropped. Why: #3447.
fn describe_listed(state: &ClientServerState, role: &str, names: &[String]) -> Vec<ClientProfileInfo> {
    let infos = (state.profile_info)(role, names);
    names
        .iter()
        .zip(infos)
        .map(|(name, info)| info.unwrap_or_else(|e| ClientProfileInfo::unknown(name, e)))
        .collect()
}

pub(crate) async fn whoami_handler(
    State(state): State<ClientServerState>,
    via: Option<axum::Extension<RequestVia>>,
    headers: HeaderMap,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    match policy_or_503(&state) {
        Ok(policy) => {
            Json(Whoami {
                client_name: client.name,
                scopes: ClientScopes::of(&policy),
                machine: state.machine.clone(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                capabilities: ClientCapability::ALL.to_vec(),
                remote: state.remote.clone(),
                via: via.map_or(RequestVia::Local, |v| v.0),
            })
            .into_response()
        }
        Err(r) => *r,
    }
}

pub(crate) async fn openapi_handler(State(state): State<ClientServerState>, headers: HeaderMap) -> Response {
    match authenticate(&state, &headers) {
        Ok(_) => Json(crate::client_openapi::served()).into_response(),
        Err(r) => *r,
    }
}

/// Canonicalized, so a relative path is judged by where it really lands. Why: #3447.
fn checked_workdir(state: &ClientServerState, w: &str) -> Result<PathBuf, Refused> {
    (state.check_workdir)(Path::new(w)).map_err(|e| refuse(StatusCode::FORBIDDEN, ClientCode::Forbidden, e))
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkBody {
    /// One of this machine's roles. Send it or `project_role`.
    #[serde(default)]
    role: Option<String>,
    /// (#4056) The workspace's own role, `.darkmux/roles/<id>.*` in its
    /// repository; needs `workspace`.
    #[serde(default)]
    project_role: Option<String>,
    message: String,
    /// Absent or null: resolved as `darkmux dispatch <role>` would.
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
    /// A workspace name (`POST /client/workspaces`), in place of `workdir`.
    #[serde(default)]
    workspace: Option<String>,
    /// A Tweak: the id of this client's finished run in the same work copy
    /// that this run follows up on.
    #[serde(default)]
    continues: Option<String>,
    /// A short title for the run's commit message (default: the message's
    /// first line).
    #[serde(default)]
    title: Option<String>,
}

pub(crate) async fn work_handler(
    State(state): State<ClientServerState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let (client, req) = match work_request(&state, &headers, body).await {
        Ok(asked) => asked,
        Err(r) => return *r,
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    tokio::task::spawn_blocking(move || admit_and_run(&state, &client, req, answer));
    match answered.await {
        Ok(Ok(accepted)) => (StatusCode::ACCEPTED, Json(accepted)).into_response(),
        Ok(Err(r)) => *r,
        Err(_) => internal(anyhow!("work admission panicked")),
    }
}

async fn work_request(
    state: &ClientServerState,
    headers: &HeaderMap,
    body: Body,
) -> Result<(ApprovedClient, WorkBody), Refused> {
    let client = authenticate(state, headers)?;
    let req: WorkBody = json_body(body).await.map_err(Box::new)?;
    if req.message.trim().is_empty() {
        return Err(refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, "`message` is empty"));
    }
    Ok((client, req))
}

/// A client that hangs up mid-admission drops its future, never the task: registered work always has its runner.
/// Why: #3526.
fn admit_and_run(
    state: &ClientServerState,
    client: &ApprovedClient,
    req: WorkBody,
    answer: tokio::sync::oneshot::Sender<Result<WorkAccepted, Refused>>,
) {
    let (spec, cancel, _in_use) = match admit(state, client, req) {
        Ok(admitted) => admitted,
        Err(r) => {
            let _ = answer.send(Err(r));
            return;
        }
    };
    let _ = answer.send(Ok(WorkAccepted { work_id: spec.work_id.clone(), profile: spec.profile.clone() }));
    run_work(&state.execute, &state.works, spec, &cancel, &*state.now);
}

fn run_work(
    execute: &Execute,
    works: &Mutex<HashMap<String, WorkEntry>>,
    spec: WorkSpec,
    cancel: &Arc<CancelFlag>,
    now: &(dyn Fn() -> u64 + Send + Sync),
) {
    let id = spec.work_id.clone();
    let git = works.lock().unwrap().get(&id).and_then(|e| e.git.clone());
    // So what the copy held already is never reported as the run's change. Why: #3447.
    let baseline = git.as_ref().map(snapshot_tree);
    if let Some(e) = works.lock().unwrap().get_mut(&id) {
        e.baseline = baseline.as_ref().and_then(|b| b.as_ref().ok()).map(|b| b.tree.clone());
    }
    let flag = cancel.clone();
    let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(spec, flag)));
    let status = run_status(ran, cancel, git.as_ref(), baseline.as_ref());
    // One commit however the run ended, so the next run's commit never carries it. Why: #3498.
    let (changed, unread) = run_files(&status, git.as_ref(), baseline.as_ref());
    let (title, role) = works
        .lock()
        .unwrap()
        .get(&id)
        .map(|e| (e.title.clone(), e.role.clone()))
        .unwrap_or_default();
    let committed = match (&git, changed.is_empty()) {
        (Some(w), false) => Some(commit_run(w, &changed, &commit_message(&role, &title, &id, &status))),
        _ => None,
    };
    if let Some(w) = works.lock().unwrap().get_mut(&id) {
        w.status = status;
        w.finished = Some(now());
        w.files = changed;
        w.commit_error = unread;
        match committed {
            Some(Ok((sha, branch))) => {
                w.commit = Some(sha);
                w.branch = Some(branch);
            }
            Some(Err(e)) => w.commit_error = Some(e),
            None => {}
        }
    }
}

fn run_files(
    status: &WorkStatus,
    git: Option<&WorkCopy>,
    baseline: Option<&Result<Snapshot, String>>,
) -> (Vec<String>, Option<String>) {
    match status {
        WorkStatus::Error(_) | WorkStatus::Cancelled(_) => match run_changes(git, baseline) {
            (Some(c), _) => (c.files.into_iter().map(|f| f.path).collect(), None),
            (None, why) => (Vec::new(), why),
        },
        _ => (changed_paths(status), None),
    }
}

fn commit_message(role: &str, title: &str, id: &str, status: &WorkStatus) -> String {
    let ended = match status {
        WorkStatus::Error(_) => ", failed",
        WorkStatus::Cancelled(_) => ", cancelled",
        _ => "",
    };
    format!("{role}: {title} (work {id}{ended})")
}

fn run_changes(
    git: Option<&WorkCopy>,
    baseline: Option<&Result<Snapshot, String>>,
) -> (Option<RunChanges>, Option<String>) {
    match (git, baseline) {
        (Some(w), Some(Ok(before))) => match changes_since(w, &before.tree) {
            Ok(c) => (Some(c), None),
            Err(e) => (None, Some(format!("reading the run's changes failed: {e}"))),
        },
        (Some(_), Some(Err(e))) => (None, Some(format!("reading the work copy before the run failed: {e}"))),
        _ => (None, None),
    }
}

/// A run that produced its result finished, whenever a cancel landed. Why: #3498.
fn run_status(
    ran: std::thread::Result<Result<Value, RunError>>,
    cancel: &CancelFlag,
    git: Option<&WorkCopy>,
    baseline: Option<&Result<Snapshot, String>>,
) -> WorkStatus {
    match ran {
        Ok(Err(e)) if cancel.requested() => WorkStatus::Cancelled(Some(e)),
        Err(_) if cancel.requested() => WorkStatus::Cancelled(None),
        Ok(Ok(result)) => {
            let (changes, changes_error) = run_changes(git, baseline);
            WorkStatus::Done {
                result,
                changes,
                changes_error,
            }
        }
        Ok(Err(e)) => WorkStatus::Error(e),
        Err(_) => WorkStatus::Error(RunError {
            reason: "panic".to_string(),
            error: "the dispatch runner panicked".to_string(),
            code: None,
        }),
    }
}

fn changed_paths(status: &WorkStatus) -> Vec<String> {
    match status {
        WorkStatus::Done {
            changes: Some(c), ..
        } => c.files.iter().map(|f| f.path.clone()).collect(),
        _ => Vec::new(),
    }
}

fn admit(
    state: &ClientServerState,
    client: &ApprovedClient,
    req: WorkBody,
) -> Result<(WorkSpec, Arc<CancelFlag>, Option<crate::client_workspace::NameHold>), Refused> {
    let workdir = admitted_workdir(state, client, &req)?;
    let role = admitted_role(state, &req, workdir.as_deref())?;
    let profile = admitted_profile(state, &role.base, req.profile.as_deref())?;
    let work_id = format!("w-{}", random_hex(8).map_err(internal)?);
    let now = (state.now)();
    let git = workdir.as_deref().and_then(|w| work_copy_for(state, w));
    // Held until the run has committed, so the workspace cannot be removed under it. Why: #3536.
    let in_use = held_work_copy(state, git.as_ref())?;
    let cancel = Arc::new(CancelFlag::default());
    let mut works = state.works.lock().unwrap();
    // Under the stop's lock: admitted before the stop is registered when it looks, none after. Why: #3526.
    if state.previews.stopping() {
        return Err(Box::new(stopping_refusal()));
    }
    check_capacity(&mut works, client, now)?;
    check_work_copy(&works, &state.holds, client, workdir.as_ref(), req.continues.as_deref())?;
    let continues = req.continues.clone().filter(|c| works.contains_key(c));
    works.insert(
        work_id.clone(),
        WorkEntry {
            client_id: client.id.clone(),
            created: now,
            finished: None,
            status: WorkStatus::Running,
            cancel: cancel.clone(),
            git: git.clone(),
            workdir: workdir.clone(),
            baseline: None,
            decided: None,
            undoing: false,
            continues,
            title: work_title(&req),
            role: role.id.clone(),
            commit: None,
            files: Vec::new(),
            branch: None,
            commit_error: None,
        },
    );
    // Registered first, so nothing else starts in the copy while it moves off its base branch. Why: #3513.
    drop(works);
    if let Err(r) = onto_own_branch(state, git.as_ref()) {
        state.works.lock().unwrap().remove(&work_id);
        return Err(r);
    }
    let spec = WorkSpec {
        work_id,
        role: role.id,
        project_commit: role.project_commit,
        profile,
        workdir,
        message: req.message,
    };
    Ok((spec, cancel, in_use))
}

/// So a run never commits to a branch of the user's, and a PR never pushes onto one. Why: #3513.
fn onto_own_branch(state: &ClientServerState, wc: Option<&WorkCopy>) -> Result<(), Refused> {
    let Some(wc) = wc else { return Ok(()) };
    let Some(on) = not_on_own_branch(wc) else { return Ok(()) };
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    let name = wc.work_tree.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let branch = new_bot_branch(&bot_slug(crate::client_workspace::bot_of(&base, &name).as_deref()))?;
    head_onto_new_branch(wc, &branch).map_err(|e| branch_failed(&format!("moving {name} off {on} onto {branch}: {e}")))
}

fn not_on_own_branch(wc: &WorkCopy) -> Option<String> {
    crate::client_workspace::remote_default_of(wc)?;
    let branch = git_line(wc, &["branch", "--show-current"])?;
    (!is_own_branch(&branch)).then_some(branch)
}

fn is_own_branch(branch: &str) -> bool {
    branch.starts_with("mux/")
}

pub(crate) fn work_copy_for(state: &ClientServerState, dir: &Path) -> Option<WorkCopy> {
    let base = (state.worktrees_base)().ok()?;
    let name = dir.file_name()?.to_str()?;
    if dir.parent()? != base {
        return None;
    }
    crate::client_git::work_copy_of(&base, name, dir)
}

fn check_role(state: &ClientServerState, role: &str) -> Result<(), Refused> {
    match (state.role_known)(role) {
        Ok(true) => Ok(()),
        Ok(false) => Err(refuse(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            format!("role {role} is not defined on this machine"),
        )),
        Err(e) => Err(Box::new(internal(anyhow!(e)))),
    }
}

fn admitted_workdir(
    state: &ClientServerState,
    client: &ApprovedClient,
    req: &WorkBody,
) -> Result<Option<PathBuf>, Refused> {
    match (&req.workdir, &req.workspace) {
        (Some(_), Some(_)) => Err(refuse(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            "send `workdir` or `workspace`, not both",
        )),
        // Why: #3474.
        (Some(w), None) => {
            let name = workspace_of_workdir(state, w)?;
            Ok(Some(owned_workspace(state, client, &name)?))
        }
        (None, Some(name)) => Ok(Some(owned_workspace(state, client, name)?)),
        (None, None) => Ok(None),
    }
}

fn forbidden(e: impl Into<String>) -> Refused {
    refuse(StatusCode::FORBIDDEN, ClientCode::Forbidden, e)
}

/// The role a run names, and the one whose model binding and local check it takes. Why: #4056.
struct AdmittedRole {
    id: String,
    base: String,
    project_commit: Option<String>,
}

fn admitted_role(state: &ClientServerState, req: &WorkBody, workdir: Option<&Path>) -> Result<AdmittedRole, Refused> {
    let bad = |m: &str| refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, m);
    match (&req.role, &req.project_role) {
        (Some(_), Some(_)) => Err(bad("send `role` or `project_role`, not both")),
        (None, None) => Err(bad("`role` is missing")),
        (Some(role), None) => {
            check_role(state, role)?;
            Ok(AdmittedRole { id: role.clone(), base: role.clone(), project_commit: None })
        }
        (None, Some(id)) => match (req.workspace.as_deref(), workdir) {
            (Some(name), Some(dir)) => project_role(state, name, dir, id),
            _ => Err(bad("`project_role` needs the `workspace` it belongs to")),
        },
    }
}

/// Read from the work copy's `HEAD` commit, and run only in a version that was approved. Why: #4056.
fn project_role(state: &ClientServerState, name: &str, dir: &Path, id: &str) -> Result<AdmittedRole, Refused> {
    let bad = |e: anyhow::Error| refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("{e:#}"));
    if (state.role_known)(id).map_err(|e| Box::new(internal(anyhow!(e))))? {
        return Err(bad(anyhow!(darkmux_crew::project_roles::taken(name, id))));
    }
    let wc = work_copy_for(state, dir)
        .ok_or_else(|| refuse(StatusCode::CONFLICT, ClientCode::Conflict, "darkmux holds no repository for this workspace"))?;
    let head = git_line(&wc, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .ok_or_else(|| bad(anyhow!("workspace {name} has no commit, so no project role `{id}`")))?;
    let git = darkmux_types::host_git::HostGit::held_git_dir(&wc.git_dir);
    let (json, md) = darkmux_crew::project_roles::read_files(&git, &head, id).map_err(bad)?;
    let base = darkmux_crew::project_roles::base_of(&json, id).map_err(bad)?;
    let worktrees = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    let paths = darkmux_crew::project_roles::role_paths(id);
    for (path, text) in paths.iter().zip([&json, &md]) {
        if !approved_role_file(&worktrees, name, dir, path, text) {
            return Err(refuse(
                StatusCode::CONFLICT,
                ClientCode::ProjectRoleNotApproved,
                format!(
                    "{} in workspace {name} was changed since it was approved, so it does not run. Approve the \
                     change, or undo it",
                    path
                ),
            ));
        }
    }
    check_role(state, &base)?;
    darkmux_crew::project_roles::check_base_here(name, id, &base).map_err(bad)?;
    Ok(AdmittedRole { id: id.to_string(), base, project_commit: Some(head) })
}

/// Approved: saved through the file route, or as the workspace started (its template's or clone's commit, or
/// your own checkout's). Why: #4056.
fn approved_role_file(base: &Path, name: &str, dir: &Path, path: &str, text: &str) -> bool {
    use crate::client_workspace as ws;
    if ws::is_approved_role_file(base, name, path, &darkmux_flow::sha256_hex(text.as_bytes())) {
        return true;
    }
    let cap = darkmux_types::user_files::MAX_USER_FILE_BYTES;
    let committed = |git: &darkmux_types::host_git::HostGit, commit: &str| {
        darkmux_types::project_files::read_committed(git, commit, path, cap).is_ok_and(|b| b == text.as_bytes())
    };
    let started = ws::template_commit_of(base, name).or_else(|| ws::cloned_commit_of(base, name));
    if let (Some(commit), Some(wc)) = (started, crate::client_git::work_copy_of(base, name, dir)) {
        return committed(&darkmux_types::host_git::HostGit::held_git_dir(&wc.git_dir), &commit);
    }
    let Ok(checkout) = ws::own_checkout_of(base, name, dir) else { return false };
    let git = darkmux_types::host_git::HostGit::trusted(&checkout);
    git.stdout(&["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]).is_some_and(|head| committed(&git, &head))
}

fn admitted_profile(state: &ClientServerState, role: &str, requested: Option<&str>) -> Result<String, Refused> {
    let policy = policy_or_503(state)?;
    let profile = (state.resolve_profile)(role, requested).map_err(forbidden)?;
    if profile.contains('@') {
        return Err(forbidden(format!(
            "profile {profile} names another machine; client work runs here only"
        )));
    }
    match &policy {
        Some(allowed) => check_granted(allowed, &profile)?,
        // Unset: the role's own profile (an omitted one) is judged like a named one. Why: #3447.
        None => check_local(state, role, &profile)?,
    }
    Ok(profile)
}

fn check_granted(allowed: &[String], profile: &str) -> Result<(), Refused> {
    if allowed.iter().any(|p| p == profile) {
        return Ok(());
    }
    let list = if allowed.is_empty() {
        "empty".to_string()
    } else {
        allowed.join(", ")
    };
    Err(forbidden(format!(
        "profile {profile} is not in this machine's clients.profiles ({list})"
    )))
}

fn check_local(state: &ClientServerState, role: &str, profile: &str) -> Result<(), Refused> {
    match (state.profile_is_local)(role, profile) {
        Ok(true) => Ok(()),
        Ok(false) => Err(forbidden(format!(
            "profile {profile} isn't local (it sends work off this machine); \
             `darkmux config set clients.profiles <list>` can grant it"
        ))),
        Err(e) => Err(forbidden(e)),
    }
}

fn check_capacity(
    works: &mut HashMap<String, WorkEntry>,
    client: &ApprovedClient,
    now: u64,
) -> Result<(), Refused> {
    works.retain(|_, w| {
        let ended = w.finished.unwrap_or(w.created);
        matches!(w.status, WorkStatus::Running) || w.undoing || now.saturating_sub(ended) <= KEEP_WORK_SECS
    });
    let running = works
        .values()
        .filter(|w| w.client_id == client.id && matches!(w.status, WorkStatus::Running))
        .count();
    if running >= MAX_RUNNING_PER_CLIENT {
        return Err(refuse(
            StatusCode::TOO_MANY_REQUESTS, ClientCode::TooManyRequests,
            format!(
                "client {} already has {running} work items running",
                client.name
            ),
        ));
    }
    Ok(())
}

/// Why: #3683.
fn may_see_run(w: &WorkEntry, client: &ApprovedClient) -> bool {
    w.git.is_some() || w.client_id == client.id
}

/// A Tweak's `continues` is a label: one darkmux has forgotten makes a plain new run. Why: #3513.
fn check_work_copy(
    works: &HashMap<String, WorkEntry>,
    holds: &CopyHolds,
    _client: &ApprovedClient,
    workdir: Option<&PathBuf>,
    continues: Option<&str>,
) -> Result<(), Refused> {
    let Some(w) = workdir else {
        return match continues {
            Some(_) => Err(refuse(
                StatusCode::CONFLICT, ClientCode::Conflict,
                "only a run in a work copy can continue another",
            )),
            None => Ok(()),
        };
    };
    if let Some(r) = busy_copy(works, holds, w) {
        return Err(r);
    }
    let foreign = continues
        .and_then(|c| works.get(c).map(|e| (c, e)))
        .filter(|(_, e)| e.workdir.as_ref() != Some(w));
    if let Some((c, _)) = foreign {
        return Err(refuse(
            StatusCode::CONFLICT, ClientCode::Conflict,
            format!("run {c} isn't a run in this work copy"),
        ));
    }
    Ok(())
}

/// One lock per work copy: whatever holds it, nothing else that changes it starts. Why: #3681.
pub(crate) fn holder_of(works: &HashMap<String, WorkEntry>, holds: &CopyHolds, w: &Path) -> Option<(String, Option<String>)> {
    let mut here = works.iter().filter(|(_, e)| e.workdir.as_deref() == Some(w));
    if let Some((id, e)) = here.find(|(_, e)| e.undoing || matches!(e.status, WorkStatus::Running)) {
        let holder = match (e.undoing, e.role.as_str()) {
            (true, _) => "undo",
            (false, HAND_EDIT_ROLE) => "edit",
            _ => "run",
        };
        return Some((holder.to_string(), Some(id.clone())));
    }
    holds.holder(w).map(|h| (h, None))
}

const PREVIEW_INSTALL: &str = "preview_install";

fn held_by_words(holder: &str, work_id: Option<&str>) -> String {
    match (holder, work_id) {
        ("undo", Some(id)) => format!("run {id} is being undone in this work copy"),
        ("edit", Some(id)) => format!("hand edit {id} is changing this work copy"),
        (_, Some(id)) => format!("run {id} is already working in this work copy"),
        (PREVIEW_INSTALL, None) => "the preview is reinstalling in this work copy".to_string(),
        (h, None) => format!("`{}` is going in this work copy", h.replace(':', " ")),
    }
}

fn busy_copy(works: &HashMap<String, WorkEntry>, holds: &CopyHolds, w: &Path) -> Option<Refused> {
    holder_of(works, holds, w).map(|(holder, work_id)| copy_conflict(holder, work_id))
}

fn copy_conflict(holder: String, work_id: Option<String>) -> Refused {
    Box::new(err_with(
        StatusCode::CONFLICT,
        ClientError {
            error: held_by_words(&holder, work_id.as_deref()),
            code: ClientCode::Conflict,
            holder: Some(holder),
            work_id,
            paths: None,
        },
    ))
}

pub(crate) fn work_copy_busy(holder: String, work_id: Option<String>) -> Response {
    err_with(
        StatusCode::CONFLICT,
        ClientError {
            error: held_by_words(&holder, work_id.as_deref()),
            code: ClientCode::WorkCopyBusy,
            holder: Some(holder),
            work_id,
            paths: None,
        },
    )
}

/// Taken only under the works map's lock, so a run and a git verb never both start in one copy. Why: #3681.
#[derive(Debug, Default)]
pub struct CopyHolds(Mutex<HashMap<PathBuf, String>>);

impl CopyHolds {
    fn holder(&self, w: &Path) -> Option<String> {
        self.0.lock().unwrap().get(w).cloned()
    }
}

pub(crate) struct CopyHold {
    holds: Arc<CopyHolds>,
    w: PathBuf,
}

impl Drop for CopyHold {
    fn drop(&mut self) {
        self.holds.0.lock().unwrap().remove(&self.w);
    }
}

enum NotTaken {
    Stopping,
    HeldBy(String, Option<String>),
}

pub(crate) fn take_copy(state: &ClientServerState, w: &Path, holder: &str) -> Result<CopyHold, Refused> {
    copy_for(state, w, holder).map_err(|not| match not {
        NotTaken::Stopping => Box::new(stopping_refusal()),
        NotTaken::HeldBy(h, id) => Box::new(work_copy_busy(h, id)),
    })
}

fn copy_for(state: &ClientServerState, w: &Path, holder: &str) -> Result<CopyHold, NotTaken> {
    let works = state.works.lock().unwrap();
    if state.previews.stopping() {
        return Err(NotTaken::Stopping);
    }
    if let Some((h, id)) = holder_of(&works, &state.holds, w) {
        return Err(NotTaken::HeldBy(h, id));
    }
    state.holds.0.lock().unwrap().insert(w.to_path_buf(), holder.to_string());
    Ok(CopyHold { holds: state.holds.clone(), w: w.to_path_buf() })
}

const HAND_EDIT_ROLE: &str = "hand-edit";

struct UndoHold {
    works: Arc<Mutex<HashMap<String, WorkEntry>>>,
    id: String,
}

impl UndoHold {
    fn take(works: &Arc<Mutex<HashMap<String, WorkEntry>>>, holds: &CopyHolds, id: &str) -> Result<UndoHold, Refused> {
        let mut all = works.lock().unwrap();
        let entry = all.get(id).ok_or_else(|| Box::new(not_found()))?;
        if entry.decided.is_some() {
            return Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, "already undone"));
        }
        let w = entry.workdir.clone().ok_or_else(|| Box::new(not_found()))?;
        if let Some(r) = busy_copy(&all, holds, &w) {
            return Err(r);
        }
        if let Some(e) = all.get_mut(id) {
            e.undoing = true;
        }
        Ok(UndoHold { works: works.clone(), id: id.to_string() })
    }
}

impl Drop for UndoHold {
    fn drop(&mut self) {
        if let Some(e) = self.works.lock().unwrap().get_mut(&self.id) {
            e.undoing = false;
        }
    }
}

fn work_title(req: &WorkBody) -> String {
    req.title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| req.message.lines().next().unwrap_or("").chars().take(72).collect())
}

pub use crate::client_preview::MAX_RECIPE_BYTES;

#[derive(Deserialize, schemars::JsonSchema)]
pub(crate) struct RecipeQuery {
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    workspace: Option<String>,
}

/// Read as a preview start reads it, never from the workspace. Why: #3447.
pub(crate) async fn recipe_handler(
    State(state): State<ClientServerState>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<RecipeQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let q = match query {
        Ok(axum::extract::Query(q)) if q.workdir.is_some() != q.workspace.is_some() => q,
        Err(e) => return err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, e.body_text()),
        Ok(_) => {
            return err(
                StatusCode::BAD_REQUEST, ClientCode::BadRequest,
                "one of the `workdir` or `workspace` query parameters is required",
            )
        }
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || recipe_of(&st, &client, &q))
        .await
        .unwrap_or_else(|e| internal(anyhow!("recipe read panicked: {e}")))
}

fn recipe_of(state: &ClientServerState, client: &ApprovedClient, q: &RecipeQuery) -> Response {
    let name = match (&q.workdir, &q.workspace) {
        (Some(w), _) => workspace_of_workdir(state, w),
        (_, Some(n)) => Ok(n.clone()),
        _ => unreachable!("checked above"),
    };
    let owned = name.and_then(|n| owned_workspace(state, client, &n).map(|_| n));
    match owned.and_then(|n| workspace_and_recipe_source(state, &n)) {
        Ok((_dir, source)) => read_recipe(&source),
        Err(r) => *r,
    }
}

fn workspace_of_workdir(state: &ClientServerState, w: &str) -> Result<String, Refused> {
    let dir = checked_workdir(state, w)?;
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    match (dir.parent(), dir.file_name().and_then(|n| n.to_str())) {
        (Some(parent), Some(name)) if parent == base => Ok(name.to_string()),
        _ => Err(refuse(
            StatusCode::NOT_FOUND, ClientCode::NotFound,
            format!("{} is not a workspace, so it has no recipe", dir.display()),
        )),
    }
}

fn read_recipe(source: &crate::client_preview::RecipeSource) -> Response {
    match source.load() {
        Ok(recipe) => Json(RecipeReply { recipe }).into_response(),
        Err(e) => recipe_refusal(source, &no_recipe_in(source, e)),
    }
}


fn workspace_dir(state: &ClientServerState, name: &str) -> Result<PathBuf, Refused> {
    use crate::client_workspace::valid_name;
    if !valid_name(name) {
        return Err(refuse(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            format!("{name:?} is not a workspace name"),
        ));
    }
    let base = (state.worktrees_base)().map_err(|e| internal(anyhow!(e)))?;
    let dir = base.join(name);
    if std::fs::symlink_metadata(&dir).is_err() {
        return Err(refuse(
            StatusCode::NOT_FOUND, ClientCode::NotFound,
            format!("no workspace named {name}"),
        ));
    }
    (state.check_workdir)(&dir).map_err(|e| refuse(StatusCode::FORBIDDEN, ClientCode::Forbidden, e))
}

/// Any live pairing may act on any workspace darkmux made for an app; the record is attribution.
/// Why: #3498, #3683.
pub(crate) fn owned_workspace(state: &ClientServerState, client: &ApprovedClient, name: &str) -> Result<PathBuf, Refused> {
    let dir = workspace_dir(state, name)?;
    let base = (state.worktrees_base)().map_err(|e| internal(anyhow!(e)))?;
    let owner = match crate::client_workspace::owner_of(&base, name) {
        None => {
            adopt_unowned(&state.store, &base).map_err(internal)?;
            crate::client_workspace::owner_of(&base, name)
        }
        recorded => recorded,
    };
    let _ = client;
    if owner.is_none() {
        return Err(forbidden(format!(
            "workspace {name} was not made for an app: an app works only in a workspace darkmux \
             made for one (POST /client/workspaces)"
        )));
    }
    Ok(dir)
}

fn workspace_json(state: &ClientServerState, name: &str, dir: &Path, created: bool) -> WorkspaceInfo {
    let wc = work_copy_for(state, dir);
    let (branch, head) = wc
        .as_ref()
        .and_then(crate::client_workspace::status_of)
        .unwrap_or_default();
    WorkspaceInfo {
        workspace: name.to_string(),
        branch,
        head,
        repo: wc.as_ref().and_then(crate::client_workspace::origin_of),
        created,
        from: None,
        fetch_error: None,
        fetch_error_code: None,
    }
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WorkspaceBody {
    /// Clone (or reuse a checkout of) this repo.
    #[serde(default)]
    repo_url: Option<String>,
    /// Or start from this local checkout, as a git worktree on a new branch.
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default, rename = "ref")]
    git_ref: Option<String>,
    /// The asking bot's name, for the workspace and branch names.
    #[serde(default)]
    bot: Option<String>,
    /// `repo_url` is a template: make a new project from it (at `ref`) with
    /// none of its history and no remote, named for the bot; never reuse a
    /// workspace.
    #[serde(default)]
    template: bool,
}

enum WorkspaceAsk {
    Clone { url: String, normalized: String },
    Template { url: String, normalized: String },
    Worktree { path: String },
}

fn workspace_ask(req: &WorkspaceBody) -> Result<WorkspaceAsk, Refused> {
    use crate::client_workspace as ws;
    match (&req.repo_url, &req.source_path) {
        (Some(url), None) => {
            let Some(normalized) = ws::normalize_repo_url(url) else {
                return Err(refuse(
                    StatusCode::BAD_REQUEST, ClientCode::BadRequest,
                    "repo_url must be https://host/owner/repo or git@host:owner/repo",
                ));
            };
            let url = url.clone();
            Ok(if req.template {
                WorkspaceAsk::Template { url, normalized }
            } else {
                WorkspaceAsk::Clone { url, normalized }
            })
        }
        (None, Some(path)) if !req.template => Ok(WorkspaceAsk::Worktree { path: path.clone() }),
        (None, Some(_)) => Err(refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, "a template needs `repo_url`, not `source_path`")),
        _ => Err(refuse(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            "send `repo_url` or `source_path`, not both or neither",
        )),
    }
}

/// The owner's own working tree is never touched; never another bot's workspace or branch. Why: #3513.
pub(crate) async fn workspace_create_handler(
    State(state): State<ClientServerState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    use crate::client_workspace as ws;
    let client = match authenticate(&state, &headers) {
        Ok(c) => c.id,
        Err(r) => return *r,
    };
    let req: WorkspaceBody = match json_body(body).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    if let Some(r) = req.git_ref.as_deref().filter(|r| !ws::valid_ref(r)) {
        return err(
            StatusCode::BAD_REQUEST, ClientCode::BadRequest,
            format!("{r:?} is not a branch name"),
        );
    }
    let bot = bot_slug(req.bot.as_deref());
    let exact = req.bot.clone().unwrap_or_default();
    let ask = match workspace_ask(&req) {
        Ok(ask) => ask,
        Err(r) => return *r,
    };
    let st = state.clone();
    let git_ref = req.git_ref;
    tokio::task::spawn_blocking(move || {
        let bot = crate::client_workspace::BotName { slug: &bot, exact: &exact };
        make_workspace(&st, ask, Made { git_ref: git_ref.as_deref(), client: &client, bot })
    })
        .await
        .unwrap_or_else(|e| internal(anyhow!("workspace setup panicked: {e}")))
}

pub(crate) fn bot_slug(bot: Option<&str>) -> String {
    let slug = crate::client_workspace::slug(bot.unwrap_or("app"));
    if slug.is_empty() {
        "app".to_string()
    } else {
        slug
    }
}

/// So a later bot whose name makes the same slug gets its own. Why: #3513.
fn claimed(base: &Path, name: &str, made: &Made, reuse: impl FnOnce() -> Response) -> Response {
    if crate::client_workspace::bot_of(base, name).is_none() {
        if let Err(e) = crate::client_workspace::record_bot(base, name, made.bot.exact) {
            return internal(anyhow!(e));
        }
    }
    reuse()
}

fn reusable(state: &ClientServerState, base: &Path, find: impl FnOnce() -> Option<String>) -> Result<Option<String>, Refused> {
    adopt_unowned(&state.store, base).map_err(|e| Box::new(internal(e)))?;
    Ok(find())
}

fn make_workspace(state: &ClientServerState, ask: WorkspaceAsk, made: Made) -> Response {
    match ask {
        WorkspaceAsk::Clone { url, normalized } => clone_workspace(state, &url, &normalized, &made),
        WorkspaceAsk::Template { url, normalized } => template_workspace(state, &url, &normalized, &made),
        WorkspaceAsk::Worktree { path } => worktree_workspace(state, Path::new(&path), &made),
    }
}

struct Made<'a> {
    git_ref: Option<&'a str>,
    client: &'a str,
    bot: crate::client_workspace::BotName<'a>,
}

/// A branch of its own, so its runs never commit to the branch the clone checked out. Why: #3513.
fn clone_workspace(state: &ClientServerState, url: &str, normalized: &str, made: &Made) -> Response {
    use crate::client_workspace as ws;
    let base = match (state.worktrees_base)() {
        Ok(b) => b,
        Err(e) => return internal(anyhow!(e)),
    };
    let _asked = state.workspace_asks.hold(ask_key("clone", made, normalized));
    let found = reusable(state, &base, || ws::find_by_origin(&base, normalized, made.bot, made.client));
    reuse_or_make(
        &base,
        found,
        |name| claimed(&base, name, made, || existing_clone(state, name)),
        || new_clone(state, &base, (url, normalized), made),
    )
}

fn reuse_or_make(
    base: &Path,
    found: Result<Option<String>, Refused>,
    reuse: impl FnOnce(&str) -> Response,
    make: impl FnOnce() -> Response,
) -> Response {
    let name = match found {
        Ok(Some(name)) => name,
        Ok(None) => return make(),
        Err(r) => return *r,
    };
    match held_to_reuse(base, &name) {
        Ok(Some(_held)) => reuse(&name),
        Ok(None) => make(),
        Err(r) => *r,
    }
}

/// By the bot's slug, so bots whose names make one slug take turns. Why: #3536.
fn ask_key(what: &str, made: &Made, of: &str) -> String {
    format!("{what}\0{}\0{}\0{of}", made.client, made.bot.slug)
}

fn held_to_reuse(base: &Path, name: &str) -> Result<Option<crate::client_workspace::NameHold>, Refused> {
    use crate::client_workspace as ws;
    match ws::try_hold(base, name, ws::Hold::Shared) {
        Ok(Some(held)) => Ok(crate::client_git::work_copy_of(base, name, &base.join(name)).map(|_| held)),
        Ok(None) => Err(being_removed(name)),
        Err(e) => Err(Box::new(internal(anyhow!(e)))),
    }
}

pub(crate) fn held_in_use(state: &ClientServerState, name: &str) -> Result<crate::client_workspace::NameHold, Refused> {
    use crate::client_workspace as ws;
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    match ws::try_hold(&base, name, ws::Hold::Shared) {
        Ok(Some(held)) => Ok(held),
        Ok(None) => Err(being_removed(name)),
        Err(e) => Err(Box::new(internal(anyhow!(e)))),
    }
}

fn held_work_copy(state: &ClientServerState, wc: Option<&WorkCopy>) -> Result<Option<crate::client_workspace::NameHold>, Refused> {
    let Some(wc) = wc else { return Ok(None) };
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    match (wc.work_tree.parent(), wc.work_tree.file_name().and_then(|n| n.to_str())) {
        (Some(parent), Some(name)) if parent == base && crate::client_workspace::valid_name(name) => {
            held_in_use(state, name).map(Some)
        }
        _ => Ok(None),
    }
}

fn being_removed(name: &str) -> Refused {
    refuse(
        StatusCode::CONFLICT, ClientCode::Conflict,
        format!("workspace {name} is being made or removed; ask again in a moment"),
    )
}

fn hold_new_name(base: &Path, names: Vec<String>, what: &str) -> Result<(String, crate::client_workspace::NameHold), Refused> {
    match crate::client_workspace::hold_free_name(base, names, |n| name_taken(base, n)) {
        Ok(Some(held)) => Ok(held),
        Ok(None) => Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, format!("no free workspace name for this {what}"))),
        Err(e) => Err(Box::new(internal(anyhow!(e)))),
    }
}

fn new_clone(state: &ClientServerState, base: &Path, (url, normalized): (&str, &str), made: &Made) -> Response {
    let (name, held) = match hold_new_name(base, crate::client_workspace::name_candidates(normalized), "repo") {
        Ok(found) => found,
        Err(r) => return *r,
    };
    if let Err(r) = place_clone(state, url, normalized, made, base, &name) {
        held.forget();
        return *r;
    }
    // The commit cloned is the repo's own: its recipe is the one a preview trusts. Why: #3571.
    let from = match start_bot_branch(state, base, &name, made.git_ref, made.bot.slug).and_then(|from| {
        record_cloned_head(state, base, &name)?;
        Ok(from)
    }) {
        Ok(from) => from,
        Err(r) => {
            forget_clone(base, &name);
            held.forget();
            return *r;
        }
    };
    created_from(state, &name, from)
}

fn record_cloned_head(state: &ClientServerState, base: &Path, name: &str) -> Result<(), Refused> {
    let wc = work_copy_for(state, &base.join(name))
        .ok_or_else(|| Box::new(internal(anyhow!("darkmux holds no repository for {name}"))))?;
    // An empty repository has no commit, so no recipe to record. Why: #3571.
    let Some(head) = git_line(&wc, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) else {
        return Ok(());
    };
    crate::client_workspace::record_cloned_commit(base, name, &head).map_err(|e| Box::new(internal(anyhow!(e))))
}

/// Only `HEAD` moves: the files and the index are already that commit's. Why: #3513.
fn start_bot_branch(state: &ClientServerState, base: &Path, name: &str, git_ref: Option<&str>, bot: &str) -> Result<String, Refused> {
    let Some(wc) = work_copy_for(state, &base.join(name)) else {
        return Err(Box::new(internal(anyhow!("darkmux holds no repository for {name}"))));
    };
    let from = git_ref
        .map(str::to_string)
        .or_else(|| crate::client_workspace::remote_default_of(&wc))
        .unwrap_or_else(|| "HEAD".to_string());
    let branch = new_bot_branch(bot)?;
    head_onto_new_branch(&wc, &branch).map_err(|e| branch_failed(&format!("starting {name} on {branch}: {e}")))?;
    Ok(from)
}

fn branch_failed(why: &str) -> Refused {
    refuse(StatusCode::UNPROCESSABLE_ENTITY, ClientCode::BranchFailed, why)
}

/// On an unborn `HEAD` (an empty repo) `HEAD` just names it, and the first commit makes it. Why: #3513.
fn head_onto_new_branch(wc: &WorkCopy, branch: &str) -> Result<(), String> {
    if git_line(wc, &["rev-parse", "--verify", "--quiet", "HEAD"]).is_some() {
        git_quiet(wc, &["branch", branch])?;
    }
    git_quiet(wc, &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")])
}

pub(crate) fn new_bot_branch(bot: &str) -> Result<String, Refused> {
    use crate::client_workspace as ws;
    let short = random_hex(ws::BOT_BRANCH_SUFFIX_LEN / 2).map_err(|e| Box::new(internal(e)))?;
    Ok(ws::bot_branch(bot, &short))
}

fn forget_clone(base: &Path, name: &str) {
    let _ = std::fs::remove_dir_all(base.join(name));
    let _ = std::fs::remove_dir_all(crate::client_git::clone_git_dir(base, name));
    crate::client_git::forget_git_dir(base, name);
    crate::client_workspace::forget_template_commit(base, name);
    crate::client_workspace::forget_cloned(base, name);
    crate::client_workspace::forget_approved_roles(base, name);
    crate::client_workspace::forget_owner(base, name);
    crate::client_workspace::forget_bot(base, name);
}

/// History and remote dropped, so nothing points back at the template. Why: #3447.
fn template_workspace(state: &ClientServerState, url: &str, normalized: &str, made: &Made) -> Response {
    let git_ref = made.git_ref;
    let base = match (state.worktrees_base)() {
        Ok(b) => b,
        Err(e) => return internal(anyhow!(e)),
    };
    let (name, held) = match hold_new_name(&base, project_names(made.bot.slug), "project") {
        Ok(found) => found,
        Err(r) => return *r,
    };
    if let Err(r) = place_clone(state, url, normalized, made, &base, &name) {
        held.forget();
        return *r;
    }
    let from = match git_ref {
        Some(r) => format!("{normalized}@{r}"),
        None => normalized.to_string(),
    };
    // The first commit is darkmux's own: its recipe is the one a preview trusts. Why: #3460.
    let started = start_fresh(&base, &name, &format!("Start from {from}"))
        .and_then(|commit| crate::client_workspace::record_template_commit(&base, &name, &commit));
    if let Err(e) = started {
        forget_clone(&base, &name);
        held.forget();
        return internal(anyhow!("starting {name} from the template: {e}"));
    }
    created_from(state, &name, from)
}

fn created_from(state: &ClientServerState, name: &str, from: String) -> Response {
    match workspace_dir(state, name) {
        Ok(dir) => {
            let mut v = workspace_json(state, name, &dir, true);
            v.from = Some(from);
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(r) => *r,
    }
}

fn project_names(bot: &str) -> Vec<String> {
    std::iter::once(bot.to_string())
        .chain((2..100).map(|n| format!("{bot}-{n}")))
        .collect()
}

fn name_taken(base: &Path, n: &str) -> bool {
    std::fs::symlink_metadata(base.join(n)).is_ok()
        || std::fs::symlink_metadata(base.join(format!(".{n}.partial"))).is_ok()
        // Someone who moved the folder away still uses its repository. Why: #3721.
        || std::fs::symlink_metadata(crate::client_git::clone_git_dir(base, n)).is_ok()
}

pub(crate) const TEMPLATE_BRANCH: &str = "main";

fn start_fresh(base: &Path, name: &str, message: &str) -> Result<String, String> {
    let dir = base.join(name);
    let git_dir = crate::client_git::clone_git_dir(base, name);
    std::fs::remove_dir_all(&git_dir).map_err(|e| format!("removing the template's history: {e}"))?;
    let _ = std::fs::remove_file(dir.join(".git"));
    let (gd, wd) = (git_dir.to_string_lossy(), dir.to_string_lossy());
    let initial = format!("--initial-branch={TEMPLATE_BRANCH}");
    let init = darkmux_types::host_git::HostGit::trusted(base)
        .command(&["init", "--quiet", &initial, "--separate-git-dir", &gd, &wd])
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("running git: {e}"))?;
    if !init.status.success() {
        return Err(String::from_utf8_lossy(&init.stderr).trim().to_string());
    }
    let canon = |p: &Path| p.canonicalize().map_err(|e| format!("{}: {e}", p.display()));
    let dir = &WorkCopy {
        work_tree: canon(&dir)?,
        git_dir: canon(&git_dir)?,
    };
    first_commit(dir, message)
}

/// A Mac with no git identity gets its own; the owner's takes over once there is one. Why: #3916.
pub(crate) fn ensure_identity(dir: &WorkCopy) -> Result<(), String> {
    if git_line(dir, &["config", "user.email"]).unwrap_or_default().is_empty() {
        git_quiet(dir, &["config", "user.name", "darkmux"])?;
        git_quiet(dir, &["config", "user.email", "darkmux@localhost"])?;
    }
    Ok(())
}

fn first_commit(dir: &WorkCopy, message: &str) -> Result<String, String> {
    ensure_identity(dir)?;
    git_quiet(dir, &["add", "-A"])?;
    // The recipe goes in even when an ignore rule leaves it out: a preview reads it from here. Why: #3476.
    let recipe = crate::client_preview::RECIPE_PATH;
    if std::fs::symlink_metadata(dir.work_tree.join(recipe)).is_ok() {
        git_quiet(dir, &["add", "-f", "--", recipe])?;
    }
    git_quiet(dir, &["commit", "--quiet", "-m", message])?;
    git_line(dir, &["rev-parse", "HEAD"]).ok_or_else(|| "reading the first commit".to_string())
}

fn existing_clone(state: &ClientServerState, name: &str) -> Response {
    let dir = match workspace_dir(state, name) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let mut v = workspace_json(state, name, &dir, false);
    let held = work_copy_for(state, &dir).map(|wc| wc.git_dir);
    let no_repo = || crate::client_workspace::Coded::new(ClientCode::FetchFailed, "darkmux holds no repository for it");
    if let Err(e) = held.ok_or_else(no_repo).and_then(|g| (state.fetch_repo)(&g)) {
        v.fetch_error_code = Some(e.code());
        v.fetch_error = Some(e.message);
    }
    Json(v).into_response()
}

/// Clones beside the final name, then renames: a failed clone never leaves a half workspace. Why: #3916.
fn place_clone(
    state: &ClientServerState,
    url: &str,
    normalized: &str,
    made: &Made,
    base: &Path,
    name: &str,
) -> Result<(), Refused> {
    use crate::client_git as cg;
    let git_ref = made.git_ref;
    let partial = base.join(format!(".{name}.partial"));
    let git_dir = cg::clone_git_dir(base, name);
    if let Err(e) = (state.clone_repo)(url, git_ref, &partial, &git_dir) {
        let _ = std::fs::remove_dir_all(&partial);
        let _ = std::fs::remove_dir_all(&git_dir);
        return Err(refuse(
            StatusCode::BAD_GATEWAY, ClientCode::CloneFailed,
            format!("cloning {normalized}: {e}"),
        ));
    }
    if let Err(e) = std::fs::rename(&partial, base.join(name)) {
        let _ = std::fs::remove_dir_all(&partial);
        let _ = std::fs::remove_dir_all(&git_dir);
        return Err(Box::new(internal(anyhow!("placing workspace {name}: {e}"))));
    }
    // A clone is no checkout of the user's: no source record, whatever an earlier one had. Why: #3496.
    crate::client_workspace::forget_source(base, name);
    crate::client_workspace::forget_template_commit(base, name);
    crate::client_workspace::forget_approved_roles(base, name);
    cg::record_git_dir(base, name, &git_dir)
        .and_then(|()| crate::client_workspace::record_bot(base, name, made.bot.exact))
        .and_then(|()| crate::client_workspace::record_owner(base, name, made.client))
        .map_err(|e| Box::new(internal(anyhow!(e))))
}

fn worktree_workspace(state: &ClientServerState, source: &Path, made: &Made) -> Response {
    use crate::client_workspace as ws;
    let base = match (state.worktrees_base)() {
        Ok(b) => b,
        Err(e) => return internal(anyhow!(e)),
    };
    let (source, common) = match worktree_source(source, &base) {
        Ok(found) => found,
        Err(r) => return *r,
    };
    let _asked = state.workspace_asks.hold(ask_key("worktree", made, &common.to_string_lossy()));
    let found = reusable(state, &base, || ws::find_worktree_of(&base, &common, made.bot, made.client));
    reuse_or_make(
        &base,
        found,
        |name| claimed(&base, name, made, || reused_worktree(state, &base, name, &source)),
        || new_worktree(state, &base, (&source, &common), made),
    )
}

fn new_worktree(state: &ClientServerState, base: &Path, (source, common): (&Path, &Path), made: &Made) -> Response {
    let (name, held) = match hold_new_name(base, worktree_names(source, made.bot.slug), "checkout") {
        Ok(found) => found,
        Err(r) => return *r,
    };
    match add_bot_worktree(state, source, made.git_ref, made.bot.slug, &base.join(&name)) {
        Ok(added) => match record_worktree(base, &name, source, common, made) {
            Ok(()) => created_worktree(state, &name, added.0, added.1),
            Err(e) => {
                remove_worktree(source, &base.join(&name), &added.2);
                held.forget();
                internal(anyhow!(e))
            }
        },
        Err(r) => {
            held.forget();
            *r
        }
    }
}

/// So a retry never leaves an orphan behind. Why: #3916.
fn remove_worktree(source: &Path, dest: &Path, branch: &str) {
    let in_checkout = |args: &[&str]| {
        let _ = darkmux_types::host_git::HostGit::trusted(source)
            .command(args)
            .stdin(std::process::Stdio::null())
            .output();
    };
    in_checkout(&["worktree", "remove", "--force", &dest.to_string_lossy()]);
    let _ = std::fs::remove_dir_all(dest);
    in_checkout(&["worktree", "prune"]);
    in_checkout(&["branch", "-D", branch]);
}

/// Its repository is read once now, before any run has been in it. Why: #3496.
fn record_worktree(base: &Path, name: &str, source: &Path, common: &Path, made: &Made) -> Result<(), String> {
    let admin = crate::client_git::worktree_admin_dir(&base.join(name), common)?;
    crate::client_git::record_git_dir(base, name, &admin)?;
    crate::client_workspace::record_source(base, name, source)?;
    crate::client_workspace::record_bot(base, name, made.bot.exact)?;
    crate::client_workspace::record_owner(base, name, made.client)
}

fn reused_worktree(state: &ClientServerState, base: &Path, name: &str, source: &Path) -> Response {
    if let Err(e) = crate::client_workspace::record_source(base, name, source) {
        return internal(anyhow!(e));
    }
    match workspace_dir(state, name) {
        Ok(dir) => Json(workspace_json(state, name, &dir, false)).into_response(),
        Err(r) => *r,
    }
}

/// From the remote's default branch as it is now; the owner's branch, index and files are never touched. Why: #3513.
fn add_bot_worktree(
    state: &ClientServerState,
    source: &Path,
    git_ref: Option<&str>,
    bot: &str,
    dest: &Path,
) -> Result<(String, Option<crate::client_workspace::Coded>, String), Refused> {
    use crate::client_workspace as ws;
    let branch = new_bot_branch(bot)?;
    // Two bots' worktrees of one checkout: git refuses a second fetch's ref updates. Why: #3536.
    let fetching = state.workspace_asks.hold(format!("fetch\0{}", source.display()));
    let fetch_error = (state.fetch_repo)(source).err();
    drop(fetching);
    let start = git_ref
        .map(str::to_string)
        .or_else(|| ws::remote_default(source))
        .unwrap_or_else(|| "HEAD".to_string());
    ws::add_worktree(source, &branch, dest, &start).map_err(|e| {
        refuse(
            StatusCode::UNPROCESSABLE_ENTITY,
            e.code(),
            format!("adding a worktree of {}: {e}", source.display()),
        )
    })?;
    Ok((start, fetch_error, branch))
}

fn created_worktree(
    state: &ClientServerState,
    name: &str,
    start: String,
    fetch_error: Option<crate::client_workspace::Coded>,
) -> Response {
    match workspace_dir(state, name) {
        Ok(dir) => {
            let mut v = workspace_json(state, name, &dir, true);
            v.from = Some(start);
            if let Some(e) = fetch_error {
                v.fetch_error_code = Some(e.code());
                v.fetch_error = Some(e.message);
            }
            (StatusCode::CREATED, Json(v)).into_response()
        }
        Err(r) => *r,
    }
}

fn worktree_source(source: &Path, base: &Path) -> Result<(PathBuf, PathBuf), Refused> {
    use crate::client_workspace as ws;
    let source = ws::check_source(source, base).map_err(forbidden)?;
    let Some(common) = ws::common_dir(&source) else {
        return Err(forbidden(format!(
            "{} is not a git repository",
            source.display()
        )));
    };
    Ok((source, common))
}

/// Cut short so every name, the numbered ones included, is valid. Why: #3513.
fn worktree_names(source: &Path, bot: &str) -> Vec<String> {
    use crate::client_workspace as ws;
    let repo = ws::slug(
        &source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
    );
    let room = ws::MAX_NAME_LEN.saturating_sub(ws::NAME_SUFFIX_LEN + 1 + bot.len());
    let repo: String = repo.chars().take(room).collect();
    let repo = repo.trim_end_matches('-');
    let stem = format!("{}-{bot}", if repo.is_empty() { "repo" } else { repo });
    std::iter::once(stem.clone())
        .chain((2..100).map(|n| format!("{stem}-{n}")))
        .collect()
}

fn recipe_refusal(source: &crate::client_preview::RecipeSource, r: &crate::client_preview::RecipeRefusal) -> Response {
    use crate::client_preview::{RecipeRefusal as R, RecipeSource};
    let missing = match source {
        RecipeSource::TemplateCommit { .. } => ClientCode::TemplateNoRecipe,
        RecipeSource::Checkout(_) | RecipeSource::ClonedCommit { .. } => ClientCode::NoRecipe,
    };
    let (status, code) = match r {
        R::NotFound(_) => (StatusCode::NOT_FOUND, missing),
        R::Symlink(_) => (StatusCode::FORBIDDEN, ClientCode::RecipeInvalid),
        R::TooLarge(_) => (StatusCode::PAYLOAD_TOO_LARGE, ClientCode::RecipeInvalid),
        R::Invalid(_) => (StatusCode::UNPROCESSABLE_ENTITY, ClientCode::RecipeInvalid),
        R::Unreadable(_) => (StatusCode::INTERNAL_SERVER_ERROR, ClientCode::Internal),
    };
    err(status, code, r.message())
}

/// Why: #3460, #3571.
fn workspace_and_recipe_source(
    state: &ClientServerState,
    name: &str,
) -> Result<(PathBuf, crate::client_preview::RecipeSource), Refused> {
    use crate::client_preview::RecipeSource;
    let dir = workspace_dir(state, name)?;
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    if let Some(commit) = crate::client_workspace::template_commit_of(&base, name) {
        let held = crate::client_git::work_copy_of(&base, name, &dir).ok_or_else(|| {
            refuse(
                StatusCode::NOT_FOUND,
                ClientCode::NotFound,
                format!(
                    "darkmux holds no repository for template project {name}, so it has no preview"
                ),
            )
        })?;
        let git_dir = held.git_dir;
        return Ok((dir, RecipeSource::TemplateCommit { git_dir, commit }));
    }
    // Why: #3571.
    if let Some(held) = crate::client_git::work_copy_of(&base, name, &dir) {
        if crate::client_workspace::is_clone(&base, name, &held) {
            let commit = crate::client_workspace::cloned_commit_of(&base, name);
            let approved = crate::client_workspace::approved_recipe_of(&base, name);
            return Ok((dir, RecipeSource::ClonedCommit { git_dir: held.git_dir, commit, approved }));
        }
    }
    let checkout = crate::client_workspace::own_checkout_of(&base, name, &dir)
        .map_err(|e| refuse(StatusCode::NOT_FOUND, e.code(), e.to_string()))?;
    Ok((dir, RecipeSource::Checkout(checkout)))
}

fn no_recipe_in(
    source: &crate::client_preview::RecipeSource,
    r: crate::client_preview::RecipeRefusal,
) -> crate::client_preview::RecipeRefusal {
    use crate::client_preview::{RecipeRefusal as R, RecipeSource};
    match (r, source) {
        (R::NotFound(_), RecipeSource::Checkout(checkout)) => {
            let repo = crate::client_workspace::checkout_origin(checkout).unwrap_or_else(|| "this repo".to_string());
            R::NotFound(format!(
                "no .darkmux/preview.json in your checkout {}: add .darkmux/preview.json to your own \
                 checkout of {repo} (a copy in the workspace is never read)",
                checkout.display()
            ))
        }
        (R::NotFound(_), RecipeSource::TemplateCommit { commit, .. }) => R::NotFound(format!(
            "the template this project was made from had no .darkmux/preview.json in its first commit \
             {commit}, so it has no preview (a recipe added in the workspace is never read)"
        )),
        (R::NotFound(_), RecipeSource::ClonedCommit { commit: Some(commit), .. }) => R::NotFound(format!(
            "this clone's repo had no .darkmux/preview.json at {commit}, the commit darkmux cloned, and \
             no recipe was approved for it: set one with PUT /client/workspaces/{{name}}/recipe, or add \
             .darkmux/preview.json to the repo (a recipe added in the workspace is never read)"
        )),
        (R::NotFound(_), RecipeSource::ClonedCommit { commit: None, .. }) => R::NotFound(
            "darkmux recorded no commit for this clone (its repo was empty when cloned, or the clone was \
             made before darkmux recorded one), and no recipe was approved for it: set one with PUT \
             /client/workspaces/{name}/recipe (a recipe added in the workspace is never read)"
                .to_string(),
        ),
        (other, _) => other,
    }
}

pub(crate) async fn preview_start_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let ask = match preview_start_body(body).await {
        Ok(ask) => ask,
        Err(r) => return r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        let reply = start_preview(&st, &client, &name, ask.clean);
        let outcome = match reply.status() {
            StatusCode::OK => "already running (200)".to_string(),
            StatusCode::ACCEPTED => "starting (202)".to_string(),
            code => format!("refused ({})", code.as_u16()),
        };
        eprintln!("{}", preview_log_line(&name, "start", &outcome));
        reply
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("preview start panicked: {e}")))
}

/// (#3571) `PUT /client/workspaces/{name}/recipe`'s body: the recipe the
/// user approved for a clone whose repo has none.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecipeSetBody {
    /// A `.darkmux/preview.json`, checked as strictly as one in a checkout
    /// and refused (422 `recipe_invalid`) unless it holds: no key the
    /// recipe format does not know, a `schema_version` this darkmux reads,
    /// no `env_from_source` (a clone has no checkout of yours to copy from),
    /// and at most 16 KB (16384 bytes) as JSON.
    #[schemars(with = "crate::client_preview::Recipe")]
    recipe: serde_json::Value,
}

/// Kept beside the workspace, never in it; taken only while it is the recipe the preview runs.
/// Why: #3571.
pub(crate) async fn recipe_set_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let req: RecipeSetBody = match json_body(body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || match set_recipe(&st, &client, &name, &req.recipe) {
        Ok(reply) => Json(reply).into_response(),
        Err(r) => *r,
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("recipe set panicked: {e}")))
}

fn set_recipe(
    state: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
    recipe: &serde_json::Value,
) -> Result<RecipeReply, Refused> {
    owned_workspace(state, client, name)?;
    let _held = held_in_use(state, name)?;
    let (_dir, source) = workspace_and_recipe_source(state, name)?;
    refuse_unless_clone_without_recipe(name, &source)?;
    let (text, parsed) = checked_approved_recipe(recipe)?;
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    crate::client_workspace::record_approved_recipe(&base, name, &text).map_err(|e| Box::new(internal(anyhow!(e))))?;
    eprintln!("{}", preview_log_line(name, "recipe", "approved recipe kept"));
    Ok(RecipeReply { recipe: parsed })
}

/// One refused counts: it decides. Why: #3571.
fn refuse_unless_clone_without_recipe(name: &str, source: &crate::client_preview::RecipeSource) -> Result<(), Refused> {
    use crate::client_preview::{RecipeRefusal as R, RecipeSource, RECIPE_PATH};
    let conflict = |why: String| refuse(StatusCode::CONFLICT, ClientCode::Conflict, why);
    let RecipeSource::ClonedCommit { git_dir, commit, .. } = source else {
        return Err(conflict(format!(
            "workspace {name} is not a clone of a repo URL: its preview's recipe is read from your own \
             checkout (or a template project's first commit), never set here"
        )));
    };
    let own = RecipeSource::ClonedCommit { git_dir: git_dir.clone(), commit: commit.clone(), approved: None };
    match own.load() {
        Err(R::NotFound(_)) => Ok(()),
        Ok(_) => Err(conflict(format!(
            "workspace {name}'s repo has its own {RECIPE_PATH} in the commit darkmux cloned, and that is the \
             recipe its preview runs: change it in the repo"
        ))),
        Err(refused) => Err(conflict(format!(
            "workspace {name}'s repo has a {RECIPE_PATH} in the commit darkmux cloned, and its preview runs \
             that one or none: {}; fix it in the repo",
            refused.message()
        ))),
    }
}

/// No `env_from_source`: a clone has no checkout of the user's. Why: #3571.
fn checked_approved_recipe(recipe: &serde_json::Value) -> Result<(String, crate::client_preview::Recipe), Refused> {
    use crate::client_preview::{MAX_RECIPE_BYTES, RECIPE_PATH};
    let invalid = |why: String| refuse(StatusCode::UNPROCESSABLE_ENTITY, ClientCode::RecipeInvalid, why);
    let text = serde_json::to_string(recipe).map_err(|e| Box::new(internal(anyhow!(e))))?;
    if text.len() as u64 > MAX_RECIPE_BYTES {
        return Err(invalid(format!("the recipe is larger than {MAX_RECIPE_BYTES} bytes")));
    }
    let parsed = crate::client_preview::parse_recipe(&text).map_err(|r| invalid(r.message().to_string()))?;
    if !parsed.env_from_source.is_empty() {
        return Err(invalid(format!(
            "{RECIPE_PATH}: `env_from_source` names files to copy from a checkout of yours, and a clone has \
             none; remove it"
        )));
    }
    Ok((text, parsed))
}

pub(crate) fn previews_allowed(state: &ClientServerState) -> Result<(), Refused> {
    match (state.preview_enabled)() {
        Ok(true) => Ok(()),
        Ok(false) => Err(refuse(
            StatusCode::FORBIDDEN, ClientCode::PreviewDisabled,
            "previews are off on this machine: a preview runs the workspace's own code (its \
             package.json scripts and whatever they call, which a model may have written) in a \
             sandbox with network access (a container, or Seatbelt on this Mac, `runtime.sandbox`), \
             the workspace writable and its dev server on 127.0.0.1. To allow it: \
             `darkmux config set clients.preview.enabled true`",
        )),
        Err(e) => Err(refuse(StatusCode::SERVICE_UNAVAILABLE, ClientCode::Unavailable, e)),
    }
}

/// Landlock has no preview runner yet, so it answers here, naming the fix. Why: #3112.
pub(crate) fn preview_sandbox_refusal(selected: &Result<darkmux_sandbox::BackendKind, String>) -> Option<String> {
    let docker = darkmux_sandbox::setting_value(darkmux_sandbox::BackendKind::Docker);
    match selected {
        Ok(darkmux_sandbox::BackendKind::Docker | darkmux_sandbox::BackendKind::Seatbelt) => None,
        Ok(kind @ darkmux_sandbox::BackendKind::Landlock) => Some(format!(
            "previews need `{key}` `{docker}` here for now: this machine's sandbox is `{}`, which \
             runs no preview yet. To run previews here: `darkmux config set {key} {docker}` \
             (Docker installed and running)",
            darkmux_sandbox::setting_value(*kind),
            key = darkmux_sandbox::SANDBOX_KEY,
        )),
        Err(why) => Some(format!("no preview can start: {why}")),
    }
}

fn preview_may_start(
    state: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
) -> Result<(darkmux_sandbox::BackendKind, PathBuf, crate::client_preview::RecipeSource), Refused> {
    let kind = previews_allowed(state)
        .and_then(|()| owned_workspace(state, client, name).map(|_| ()))
        .and_then(|()| previews_run_here(state))?;
    let (dir, source) = workspace_and_recipe_source(state, name)?;
    Ok((kind, dir, source))
}

fn previews_run_here(state: &ClientServerState) -> Result<darkmux_sandbox::BackendKind, Refused> {
    let selected = (state.preview_sandbox)();
    match (preview_sandbox_refusal(&selected), selected) {
        (None, Ok(kind)) => Ok(kind),
        (Some(why), _) | (None, Err(why)) => Err(refuse(StatusCode::FORBIDDEN, ClientCode::Forbidden, why)),
    }
}

/// (#3484) `POST /client/workspaces/{name}/preview`'s optional body.
#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreviewStartBody {
    /// Stop the preview, delete its install record and the recipe's
    /// `install.unless_exists` path in the workspace, then start it: a fresh
    /// install.
    #[serde(default)]
    clean: bool,
}

async fn preview_start_body(body: Body) -> Result<PreviewStartBody, Response> {
    optional_json_body(body).await
}

fn start_preview(state: &ClientServerState, client: &ApprovedClient, name: &str, clean: bool) -> Response {
    let (kind, dir, source) = match preview_may_start(state, client, name) {
        Ok(found) => found,
        Err(r) => return *r,
    };
    // A clean start reinstalls in the work copy, so it takes the copy's lock at once. Why: #3681.
    let holds = held_in_use(state, name).and_then(|held| Ok((held, if clean { copy_for_clean(state, name, &dir)? } else { copy_when_due(state, &dir) })));
    match holds {
        Ok(holds) => start_preview_held(state, name, (kind, &dir, &source), clean, holds),
        Err(r) => *r,
    }
}

/// An install of this preview's own is stopped for it, as a live preview is. Why: #3787.
fn copy_for_clean(state: &ClientServerState, name: &str, dir: &Path) -> Result<CopyLock, Refused> {
    state.previews.stop_installing(name);
    Ok(CopyLock::Held(Box::new(take_copy(state, dir, PREVIEW_INSTALL)?)))
}

/// Asked for on the preview's own thread, once it knows an install is due. Why: #3787.
fn copy_when_due(state: &ClientServerState, dir: &Path) -> CopyLock {
    let (state, dir) = (state.clone(), dir.to_path_buf());
    CopyLock::WhenDue(Box::new(move || match copy_for(&state, &dir, PREVIEW_INSTALL) {
        Ok(held) => Ok(Box::new(held)),
        Err(NotTaken::Stopping) => Err(NotYours { why: "darkmux client serve is stopping".to_string(), busy: None }),
        Err(NotTaken::HeldBy(holder, work_id)) => {
            Err(NotYours { why: held_by_words(&holder, work_id.as_deref()), busy: Some(GitBusy { holder, work_id }) })
        }
    }))
}

fn start_preview_held(
    state: &ClientServerState,
    name: &str,
    (kind, dir, source): (darkmux_sandbox::BackendKind, &Path, &crate::client_preview::RecipeSource),
    clean: bool,
    (held, copy): (crate::client_workspace::NameHold, CopyLock),
) -> Response {
    let started = if clean { state.previews.clean(name, dir, source) } else { Ok(()) }
        .and_then(|()| state.previews.start_holding(kind, name, dir, source, (held, copy)));
    match started {
        Ok((v, true)) => Json(v).into_response(),
        Ok((v, false)) => (StatusCode::ACCEPTED, Json(v)).into_response(),
        Err(e) => recipe_refusal(source, &no_recipe_in(source, e)),
    }
}

pub(crate) async fn preview_status_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let owned = authenticate(&state, &headers)
        .and_then(|client| previews_allowed(&state).map(|()| client))
        .and_then(|client| owned_workspace(&state, &client, &name));
    if let Err(r) = owned {
        return *r;
    }
    let status = state.previews.status(&name);
    let now = status
        .as_ref()
        .map(|v| v.status.clone())
        .unwrap_or_else(|| "none running (404)".to_string());
    // The app polls every second: log a status only when it changes.
    if PREVIEW_LOG_SEEN.changed(&name, &now) {
        eprintln!("{}", preview_log_line(&name, "status", &now));
    }
    match status {
        Some(v) => Json(v).into_response(),
        None => err(StatusCode::NOT_FOUND, ClientCode::NotFound, format!("no preview for {name}")),
    }
}

fn preview_log_line(workspace: &str, request: &str, outcome: &str) -> String {
    format!("darkmux client serve: preview {workspace}: {request} → {outcome}")
}

#[derive(Default)]
struct PreviewLogSeen(Mutex<HashMap<String, String>>);

impl PreviewLogSeen {
    fn changed(&self, workspace: &str, status: &str) -> bool {
        let mut seen = self.0.lock().unwrap();
        if seen.get(workspace).map(String::as_str) == Some(status) {
            return false;
        }
        seen.insert(workspace.to_string(), status.to_string());
        true
    }
}

static PREVIEW_LOG_SEEN: std::sync::LazyLock<PreviewLogSeen> =
    std::sync::LazyLock::new(PreviewLogSeen::default);

pub(crate) const PREVIEW_IDLE_CHECK_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(60);

/// While the setting is unreadable nothing is stopped, and that is said once. Why: #3459.
pub fn preview_idle_tick(state: &ClientServerState, skipped: &mut Option<String>) -> Vec<String> {
    let minutes = match (state.preview_idle_minutes)() {
        Ok(m) => m,
        Err(e) => {
            if skipped.as_deref() == Some(e.as_str()) {
                return Vec::new();
            }
            let line = format!(
                "darkmux client serve: preview idle check skipped, stopping nothing: clients.preview.idle_minutes \
                 could not be read ({e})"
            );
            *skipped = Some(e);
            return vec![line];
        }
    };
    *skipped = None;
    state
        .previews
        .stop_idle(minutes)
        .into_iter()
        .map(|name| {
            preview_log_line(
                &name,
                "idle",
                &format!("stopped: no app asked about it for {minutes} minutes (clients.preview.idle_minutes)"),
            )
        })
        .collect()
}

/// Watches the store's file between checks, so a `client revoke` ends its work within a moment. Why: #3526.
pub(crate) fn spawn_preview_idle_check(
    state: ClientServerState,
    interval: std::time::Duration,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        let mut skipped = None;
        let mut stamp = store_stamp(&state.store);
        let poll = interval.min(std::time::Duration::from_millis(200));
        loop {
            let mut slept = std::time::Duration::ZERO;
            while slept < interval {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(poll);
                slept += poll;
                let now = store_stamp(&state.store);
                if now != stamp {
                    stamp = now;
                    log_lines(unpaired_tick(&state));
                }
            }
            log_lines(preview_idle_tick(&state, &mut skipped));
            log_lines(unpaired_tick(&state));
        }
    })
}

fn log_lines(lines: Vec<String>) {
    for line in lines {
        eprintln!("{line}");
    }
}

pub(crate) async fn preview_stop_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authenticate(&state, &headers).and_then(|c| owned_workspace(&state, &c, &name)) {
        return *r;
    }
    let st = state.clone();
    let stopped = tokio::task::spawn_blocking(move || st.previews.stop(&name))
        .await
        .unwrap_or(false);
    if stopped {
        Json(StatusWord {
            status: "stopped".to_string(),
        })
        .into_response()
    } else {
        not_found()
    }
}

pub const MAX_CHANGES_BYTES: usize = 25 * 1024 * 1024;

/// For an app to open a PR with its own sign-in: darkmux doesn't author PRs. Why: #1463.
pub(crate) async fn workspace_changes_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || branch_changes(&st, &client, &name))
        .await
        .unwrap_or_else(|e| internal(anyhow!("changes panicked: {e}")))
}

fn branch_changes(st: &ClientServerState, client: &ApprovedClient, name: &str) -> Response {
    let dir = match owned_workspace(st, client, name) {
        Ok(d) => d,
        Err(r) => return *r,
    };
    let Some(dir) = work_copy_for(st, &dir) else {
        return err(StatusCode::CONFLICT, ClientCode::Conflict, "darkmux holds no repository for this workspace");
    };
    match branch_changes_of(st, name, &dir) {
        Ok(changes) => Json(changes).into_response(),
        Err(r) => *r,
    }
}

pub(crate) fn branch_changes_of(st: &ClientServerState, name: &str, dir: &WorkCopy) -> Result<BranchChanges, Refused> {
    let (default, base_branch) = changes_base(st, dir, name)?;
    let branch = git_line(dir, &["branch", "--show-current"]).unwrap_or_default();
    own_branch(name, &branch, &default)?;
    let (Some(base), Some(head)) = (git_line(dir, &["merge-base", "HEAD", &default]), git_line(dir, &["rev-parse", "HEAD"])) else {
        return Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, "couldn't find where this branch left the default branch"));
    };
    let files = crate::client_changes::branch_files(dir, &base, &head, MAX_CHANGES_BYTES).map_err(|e| Box::new(changes_refusal(e)))?;
    Ok(BranchChanges {
        base,
        base_branch,
        head,
        branch,
        files,
    })
}

pub(crate) fn changes_refusal(e: crate::client_changes::ChangesError) -> Response {
    use crate::client_changes::ChangesError;
    match e {
        ChangesError::Listing => internal(anyhow!("listing the branch's changes failed")),
        ChangesError::Unreadable(path) => internal(anyhow!("reading {path} failed")),
        ChangesError::TooLarge => {
            err(StatusCode::PAYLOAD_TOO_LARGE, ClientCode::PayloadTooLarge, "the branch's changes are too large to send")
        }
    }
}

/// A PR from the default branch would push its commits straight onto the user's. Why: #3513.
pub(crate) fn own_branch(name: &str, branch: &str, default: &str) -> Result<(), Refused> {
    if branch.is_empty() {
        return Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, "the work copy isn't on a branch"));
    }
    if default.starts_with("origin/") && !is_own_branch(branch) {
        return Err(refuse(
            StatusCode::CONFLICT, ClientCode::NoOwnBranch,
            format!(
                "workspace {name} is on {branch}, not a branch of its own, so a PR or backup from it \
                 would push onto {branch}; the next run in it moves it onto one, its commits included"
            ),
        ));
    }
    Ok(())
}

/// Why: #3480.
pub(crate) fn changes_base(state: &ClientServerState, dir: &WorkCopy, name: &str) -> Result<(String, String), Refused> {
    if let Some(d) = crate::client_workspace::remote_default_of(dir) {
        let branch = d.trim_start_matches("origin/").to_string();
        return Ok((d, branch));
    }
    let base = (state.worktrees_base)().map_err(|e| Box::new(internal(anyhow!(e))))?;
    crate::client_workspace::template_commit_of(&base, name)
        .map(|first| (first, TEMPLATE_BRANCH.to_string()))
        .ok_or_else(|| refuse(StatusCode::CONFLICT, ClientCode::Conflict, "this work copy has no origin default branch to compare with"))
}

pub(crate) async fn workspace_status_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || match owned_workspace(&st, &client, &name) {
        Ok(dir) => Json(workspace_json(&st, &name, &dir, false)).into_response(),
        Err(r) => *r,
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("workspace status panicked: {e}")))
}

pub(crate) async fn workspace_remove_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let ask: RemoveBody = match optional_json_body(body).await {
        Ok(ask) => ask,
        Err(r) => return r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        let reply = remove_owned(&st, &client, &name, ask.force);
        eprintln!("darkmux client serve: workspace {name}: remove: {}", reply.status().as_u16());
        reply
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("workspace removal panicked: {e}")))
}

#[derive(Deserialize, Default, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveBody {
    /// Also remove what holds commits nothing else does, or uncommitted work.
    #[serde(default)]
    force: bool,
}

const PREVIEW_LETGO_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Its folder may be gone while its repository still holds the name. Why: #3721.
fn owned_or_leftover(state: &ClientServerState, client: &ApprovedClient, name: &str) -> Result<PathBuf, Refused> {
    let base = (state.worktrees_base)().map_err(|e| internal(anyhow!(e)))?;
    let left = crate::client_workspace::leftover(&base, name).and_then(|_| crate::client_workspace::owner_of(&base, name));
    match left {
        Some(_) => Ok(base.join(name)),
        None => owned_workspace(state, client, name),
    }
}

fn remove_owned(state: &ClientServerState, client: &ApprovedClient, name: &str, force: bool) -> Response {
    try_remove(state, client, name, force).map_or_else(|refused| *refused, |removed| Json(removed).into_response())
}

fn try_remove(state: &ClientServerState, client: &ApprovedClient, name: &str, force: bool) -> Result<WorkspaceRemoved, Refused> {
    use crate::client_workspace as ws;
    let refused = |e: ws::Coded| refuse(status_of_code(e.code()), e.code(), e.message);
    let dir = owned_or_leftover(state, client, name)?;
    // Its own preview's install is stopped below, with the preview. Why: #3787.
    let held = holder_of(&state.works.lock().unwrap(), &state.holds, &dir);
    if let Some((holder, work_id)) = held.filter(|(h, _)| h != PREVIEW_INSTALL) {
        return Err(copy_conflict(holder, work_id));
    }
    let base = (state.worktrees_base)().map_err(|e| internal(anyhow!(e)))?;
    // Refused before anything is stopped: a refused removal leaves its preview running. Why: #3536.
    let checked = ws::check_removable(&base, name, force).map_err(refused)?;
    let preview_stopped = state.previews.stop(name);
    let wait = if preview_stopped { PREVIEW_LETGO_WAIT } else { std::time::Duration::ZERO };
    let r = ws::remove_checked(&base, name, force, wait, &checked).map_err(refused)?;
    Ok(WorkspaceRemoved {
        workspace: name.to_string(),
        kind: r.kind.word().to_string(),
        branch: r.branch,
        branch_removed: r.branch_removed,
        preview_stopped,
    })
}

pub(crate) fn status_of_code(code: ClientCode) -> StatusCode {
    match code {
        ClientCode::BadRequest => StatusCode::BAD_REQUEST,
        ClientCode::NotFound => StatusCode::NOT_FOUND,
        ClientCode::Forbidden => StatusCode::FORBIDDEN,
        ClientCode::Conflict | ClientCode::UnsavedCommits | ClientCode::Dirty => StatusCode::CONFLICT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn optional_json_body<T: serde::de::DeserializeOwned + Default>(body: Body) -> Result<T, Response> {
    let bytes = axum::body::to_bytes(body, MAX_BODY_BYTES).await.map_err(|_| body_too_large())?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(&bytes)
        .map_err(|e| err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("bad JSON body: {e}")))
}

pub(crate) async fn work_status_handler(
    State(state): State<ClientServerState>,
    ClientPath(work_id): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let entry = state.works.lock().unwrap().get(&work_id).cloned();
    match entry {
        Some(w) if may_see_run(&w, &client) => {
            let st = state.clone();
            tokio::task::spawn_blocking(move || Json(work_status_json(&st, &work_id, w)).into_response())
                .await
                .unwrap_or_else(|e| internal(anyhow!("work status panicked: {e}")))
        }
        _ => not_found(),
    }
}

/// Read again only past what was read, so a poll costs what was appended since. Why: #3467.
static WORK_ACTIVITY_RECORDS: crate::flow_window::FlowRecordStore =
    crate::flow_window::FlowRecordStore::new(feeds_work_activity);

pub(crate) fn feeds_work_activity(v: &Value) -> bool {
    use darkmux_flow::FlowAction as A;
    let adhoc = v.get("session_id").and_then(Value::as_str).is_some_and(|s| s.contains(".adhoc."));
    adhoc
        && matches!(
            darkmux_flow::reader::action_of(v),
            Some(
                A::DispatchStart
                    | A::DispatchModelStart
                    | A::DispatchModelLoading
                    | A::DispatchModelReady
                    | A::DispatchQueueWait
                    | A::DispatchQueueResume
                    | A::DispatchComplete
                    | A::DispatchError
            )
        )
}

pub(crate) fn work_activity_in(
    store: &crate::flow_window::FlowRecordStore,
    flows_dir: &Path,
    role: &str,
    work_id: &str,
) -> (Option<crate::runs::RunActivity>, Option<u64>) {
    let yesterday = crate::runs::day_string_from_epoch_ms(unix_now().saturating_sub(86_400) * 1_000);
    let records = store.read(flows_dir, &yesterday);
    crate::runs::running_session_activity(|fold| {
        records.for_each(|v| {
            if is_work_session(v, role, work_id) {
                fold(v);
            }
        })
    })
}

/// Through `SessionId::parse`, so a role id escaped on the wire is found too. Why: #3478.
pub(crate) fn is_work_session(v: &Value, role: &str, work_id: &str) -> bool {
    use darkmux_types::session_id::{SessionId, SessionKind};
    let Some(wire) = v.get("session_id").and_then(Value::as_str) else { return false };
    SessionId::parse(wire).is_ok_and(|s| matches!(s.kind(), SessionKind::Adhoc { role: r, nonce } if r == role && nonce == work_id))
}

pub(crate) fn dispatch_error_code_in(
    store: &crate::flow_window::FlowRecordStore,
    flows_dir: &Path,
    role: &str,
    work_id: &str,
) -> Option<String> {
    let yesterday = crate::runs::day_string_from_epoch_ms(unix_now().saturating_sub(86_400) * 1_000);
    let mut code = None;
    store.read(flows_dir, &yesterday).for_each(|v| {
        let ours = is_work_session(v, role, work_id);
        if ours && darkmux_flow::reader::action_of(v) == Some(darkmux_flow::FlowAction::DispatchError) {
            code = v.pointer("/payload/code").and_then(Value::as_str).map(str::to_string);
        }
    });
    code
}

fn work_status_json(state: &ClientServerState, work_id: &str, w: WorkEntry) -> WorkState {
    let left = left_behind(&w);
    match w.status {
        WorkStatus::Running if w.cancel.requested() => WorkState::Cancelling,
        WorkStatus::Running => {
            let (activity, activity_elapsed_ms) = (state.work_activity)(&w.role, work_id);
            WorkState::Running { activity, activity_elapsed_ms }
        }
        WorkStatus::Done {
            result,
            changes,
            changes_error,
        } => WorkState::Done {
            changes_error,
            result,
            changes,
            commit: w.commit.as_deref().map(short),
            branch: w.branch,
            commit_error: w.commit_error,
            undone: w.decided.is_some(),
        },
        WorkStatus::Error(e) => WorkState::Error {
            code: ClientCode::of_dispatch(e.code.as_deref()),
            error: e.error,
            reason: e.reason,
            left,
        },
        WorkStatus::Cancelled(e) => WorkState::Cancelled {
            reason: "cancelled".to_string(),
            error: e.map(|e| e.error),
            left,
        },
    }
}

fn left_behind(w: &WorkEntry) -> LeftBehind {
    LeftBehind {
        commit: w.commit.as_deref().map(short),
        branch: w.branch.clone(),
        files: w.files.clone(),
        commit_error: w.commit_error.clone(),
        undone: w.decided.is_some(),
    }
}

pub(crate) async fn cancel_handler(
    State(state): State<ClientServerState>,
    ClientPath(work_id): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let works = state.works.lock().unwrap();
    match works.get(&work_id) {
        Some(w) if may_see_run(w, &client) => match w.status {
            WorkStatus::Running => {
                w.cancel.request();
                (
                    StatusCode::ACCEPTED,
                    Json(StatusWord {
                        status: "cancelling".to_string(),
                    }),
                )
                    .into_response()
            }
            _ => err(StatusCode::CONFLICT, ClientCode::Conflict, "not running"),
        },
        _ => not_found(),
    }
}


pub const MAX_EDIT_OLD_CHARS: usize = 2_000;
pub const MAX_EDIT_NEW_CHARS: usize = 10_000;
const MAX_EDIT_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditBody {
    /// The text as the page shows it (whitespace is collapsed for the match).
    old: String,
    /// The text the page is to show instead: written as sent, except that
    /// in a markup file what would read as markup is written as text,
    /// escaped.
    new: String,
}

/// Why: #3533.
pub(crate) async fn workspace_edit_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let req: EditBody = match json_body(body).await {
        Ok(b) => b,
        Err(r) => return r,
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || hand_edit(&st, &client, &name, &req))
        .await
        .unwrap_or_else(|e| internal(anyhow!("edit panicked: {e}")))
}

fn hand_edit(
    st: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
    req: &EditBody,
) -> Response {
    match edit_checked(st, client, name, req) {
        Ok(reply) => Json(reply).into_response(),
        Err(r) => *r,
    }
}

fn edit_checked(
    st: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
    req: &EditBody,
) -> Result<EditReply, Refused> {
    let old = edit_input(req)?;
    let dir = owned_workspace(st, client, name)?;
    let wc = work_copy_for(st, &dir).ok_or_else(|| {
        refuse(
            StatusCode::CONFLICT,
            ClientCode::Conflict,
            "darkmux holds no repository for this workspace",
        )
    })?;
    // Held until the edit has committed, as a run holds it. Why: #3533.
    let _in_use = held_work_copy(st, Some(&wc))?;
    let work_id = format!("w-{}", random_hex(8).map_err(|e| Box::new(internal(e)))?);
    let held = hold_for_edit(st, client, &dir, &wc, &work_id, edit_title(&old, &req.new))?;
    let outcome = edit_in(st, &wc, &old, &req.new, &work_id);
    let landed = held.finish(outcome)?;
    Ok(EditReply {
        matches: 1,
        work_id: Some(landed.work_id),
        file: landed.files.into_iter().next(),
        commit: Some(landed.commit),
        branch: Some(landed.branch),
    })
}

struct Landed {
    work_id: String,
    files: Vec<String>,
    commit: String,
    branch: String,
}

/// Dropped without `finish` (a panic), its record ends as failed, so no ended edit holds the copy. Why: #3533.
struct EditHold {
    works: Arc<Mutex<HashMap<String, WorkEntry>>>,
    now: Arc<dyn Fn() -> u64 + Send + Sync>,
    id: String,
    ended: bool,
}

impl EditHold {
    fn finish(mut self, outcome: Result<EditDone, Refused>) -> Result<Landed, Refused> {
        let now = (self.now)();
        let mut works = self.works.lock().unwrap();
        self.ended = true;
        let done = match outcome {
            Ok(d) => d,
            Err(r) => {
                works.remove(&self.id);
                return Err(r);
            }
        };
        let reply = Landed {
            work_id: self.id.clone(),
            files: done.files.clone(),
            commit: short(&done.commit),
            branch: done.branch.clone(),
        };
        if let Some(e) = works.get_mut(&self.id) {
            record_edit(e, done, now);
        }
        Ok(reply)
    }
}

impl Drop for EditHold {
    fn drop(&mut self) {
        if self.ended {
            return;
        }
        let now = (self.now)();
        if let Some(e) = self.works.lock().unwrap().get_mut(&self.id) {
            e.status = WorkStatus::Error(RunError {
                reason: "panic".to_string(),
                error: "the hand edit panicked".to_string(),
                code: None,
            });
            e.finished = Some(now);
        }
    }
}

fn edit_input(req: &EditBody) -> Result<String, Refused> {
    let old = crate::client_edit::normalize(&req.old);
    if old.is_empty() || req.old.chars().count() > MAX_EDIT_OLD_CHARS {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            ClientCode::BadRequest,
            format!("`old` must hold text, at most {MAX_EDIT_OLD_CHARS} characters"),
        ));
    }
    if req.new.chars().count() > MAX_EDIT_NEW_CHARS || req.new.contains('\0') {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            ClientCode::BadRequest,
            format!("`new` must be text, at most {MAX_EDIT_NEW_CHARS} characters"),
        ));
    }
    Ok(old)
}

fn hold_for_edit(
    st: &ClientServerState,
    client: &ApprovedClient,
    dir: &Path,
    wc: &WorkCopy,
    work_id: &str,
    title: String,
) -> Result<EditHold, Refused> {
    let mut works = st.works.lock().unwrap();
    if st.previews.stopping() {
        return Err(Box::new(stopping_refusal()));
    }
    if let Some(r) = busy_copy(&works, &st.holds, dir) {
        return Err(r);
    }
    works.insert(
        work_id.to_string(),
        WorkEntry {
            client_id: client.id.clone(),
            created: (st.now)(),
            finished: None,
            status: WorkStatus::Running,
            cancel: Arc::new(CancelFlag::default()),
            git: Some(wc.clone()),
            workdir: Some(dir.to_path_buf()),
            baseline: None,
            decided: None,
            undoing: false,
            continues: None,
            title,
            role: HAND_EDIT_ROLE.to_string(),
            commit: None,
            files: Vec::new(),
            branch: None,
            commit_error: None,
        },
    );
    Ok(EditHold { works: st.works.clone(), now: st.now.clone(), id: work_id.to_string(), ended: false })
}

fn record_edit(e: &mut WorkEntry, done: EditDone, now: u64) {
    e.status = WorkStatus::Done {
        result: done.result,
        changes: done.changes,
        changes_error: done.changes_error,
    };
    e.finished = Some(now);
    e.baseline = Some(done.baseline);
    e.files = done.files;
    e.commit = Some(done.commit);
    e.branch = Some(done.branch);
}

struct EditDone {
    result: serde_json::Value,
    files: Vec<String>,
    commit: String,
    branch: String,
    baseline: String,
    changes: Option<RunChanges>,
    changes_error: Option<String>,
}

type EditHit = (String, (usize, usize), String);

type Finder = fn(&str, &str, &str, usize) -> Vec<(usize, usize)>;

fn hand_edit_words(_file: &str, text: &str, old: &str, limit: usize) -> Vec<(usize, usize)> {
    crate::client_edit::find(text, old, limit)
}

fn find_in_tracked(wc: &WorkCopy, old: &str, find: Finder) -> Result<Vec<EditHit>, Refused> {
    let listing = crate::client_git::run_or_why(wc, None, &["ls-files", "-z"]).map_err(|e| {
        Box::new(internal(anyhow!(
            "listing the workspace's files failed: {e}"
        )))
    })?;
    let mut hits: Vec<EditHit> = Vec::new();
    let paths = String::from_utf8_lossy(&listing.stdout).into_owned();
    for path in paths.split('\0').filter(|p| !p.is_empty()) {
        let Some(text) = tracked_text(wc, path) else {
            continue;
        };
        for span in find(path, &text, old, 2 - hits.len()) {
            hits.push((path.to_string(), span, text.clone()));
        }
        if hits.len() >= 2 {
            break;
        }
    }
    Ok(hits)
}

/// No link followed at any name on the way. Why: #3533.
fn tracked_text(wc: &WorkCopy, path: &str) -> Option<String> {
    use std::io::Read;
    let (file, _) = crate::client_preview::at::open_regular(&wc.work_tree, path).ok()?;
    if file.metadata().ok()?.len() > MAX_EDIT_FILE_BYTES {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_EDIT_FILE_BYTES + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= MAX_EDIT_FILE_BYTES).then_some(text)
}

fn edit_in(
    st: &ClientServerState,
    wc: &WorkCopy,
    old: &str,
    new: &str,
    work_id: &str,
) -> Result<EditDone, Refused> {
    let mut hits = find_in_tracked(wc, old, hand_edit_words)?;
    if hits.len() != 1 {
        return Err(Box::new(
            Json(EditReply {
                matches: hits.len() as u32,
                work_id: None,
                file: None,
                commit: None,
                branch: None,
            })
            .into_response(),
        ));
    }
    let (file, span, text) = hits.remove(0);
    refuse_unless_clean(wc, &file)?;
    onto_own_branch(st, Some(wc))?;
    let message = format!("hand-edit: {} (work {work_id})", edit_title(old, new));
    let new = crate::client_edit::as_source(&file, new);
    write_and_commit(wc, file, span, &text, &new, &message)
}

/// A status git could not read counts as a change: an edit never lands on changes it could not see. Why: #3533.
fn refuse_unless_clean(wc: &WorkCopy, file: &str) -> Result<(), Refused> {
    let status = crate::client_git::run_or_why(wc, None, &["--literal-pathspecs", "status", "--porcelain", "--", file]);
    let why = match status {
        Ok(out) if out.stdout.iter().all(u8::is_ascii_whitespace) => return Ok(()),
        Ok(_) => format!("{file} has changes that aren't committed, so darkmux won't edit it"),
        Err(e) => format!("darkmux couldn't read whether {file} has uncommitted changes ({e}), so it won't edit it"),
    };
    Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, why))
}

/// Never through a link; a failed commit puts the file back without clobbering a newer save. Why: #3533, #3984.
fn write_and_commit(
    wc: &WorkCopy,
    file: String,
    (start, end): (usize, usize),
    text: &str,
    new: &str,
    message: &str,
) -> Result<EditDone, Refused> {
    let before = snapshot_tree(wc)
        .map_err(|e| Box::new(internal(anyhow!("reading the work copy failed: {e}"))))?;
    let prior = index_entries(wc, &file)
        .map_err(|e| refuse(StatusCode::CONFLICT, ClientCode::Conflict, format!("darkmux didn't edit {file}: {e}")))?;
    let edited = format!("{}{}{}", &text[..start], new, &text[end..]);
    crate::client_preview::at::replace_regular(&wc.work_tree, &file, text.as_bytes(), edited.as_bytes()).map_err(|e| {
        refuse(StatusCode::CONFLICT, ClientCode::Conflict, format!("darkmux didn't edit {file}: {e}"))
    })?;
    let (changes, changes_error) = match changes_since(wc, &before.tree) {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(format!("reading the edit's changes failed: {e}"))),
    };
    #[cfg(test)]
    before_edit_commit(wc);
    let (commit, branch) = commit_run(wc, std::slice::from_ref(&file), message).map_err(|e| {
        let why = format!("couldn't commit the edit: {e}");
        let left = put_edit_back(wc, &file, text.as_bytes(), edited.as_bytes(), &prior);
        not_added(why, &left, &file)
    })?;
    Ok(EditDone {
        result: serde_json::json!({"hand_edit": {"file": file}}),
        files: vec![file],
        commit,
        branch,
        baseline: before.tree,
        changes,
        changes_error,
    })
}

/// Puts back darkmux's edit only while the file still holds darkmux's bytes, and restores the index separately. Why: #3984.
fn put_edit_back(
    wc: &WorkCopy,
    file: &str,
    original: &[u8],
    edited: &[u8],
    prior: &[IndexEntry],
) -> Vec<String> {
    let mut left = Vec::new();
    if let Err(e) = crate::client_preview::at::replace_regular(&wc.work_tree, file, edited, original) {
        left.push(format!("{file} was not put back as it was ({e})"));
    }
    left.extend(restore_index(wc, file, prior));
    left
}

#[cfg(test)]
type EditHook = (PathBuf, Arc<dyn Fn() + Send + Sync>);
#[cfg(test)]
pub(crate) static EDIT_HOOKS: Mutex<Vec<EditHook>> = Mutex::new(Vec::new());

/// Outside the lock, so a hook that panics leaves the list usable.
#[cfg(test)]
fn before_edit_commit(wc: &WorkCopy) {
    let hook = EDIT_HOOKS.lock().unwrap().iter().find(|(at, _)| *at == wc.work_tree).map(|(_, f)| f.clone());
    if let Some(f) = hook {
        f();
    }
}

fn edit_title(old: &str, new: &str) -> String {
    let cut = |s: &str| {
        let s = crate::client_edit::normalize(s);
        if s.chars().count() > 30 {
            format!("{}…", s.chars().take(30).collect::<String>())
        } else {
            s
        }
    };
    format!("\"{}\" to \"{}\"", cut(old), cut(new))
}


pub(crate) const IMAGE_ROUTE: &str = "/client/workspaces/:name/image";

/// Fits the largest decoded image however a client's JSON encodes it (Swift writes `/` as `\/`).
/// Why: #3545.
const MAX_IMAGE_BODY_BYTES: usize = {
    let base64 = crate::client_image::MAX_IMAGE_BYTES.div_ceil(3) * 4;
    base64 * 2 + base64.div_ceil(64) * 4 + 64 * 1024
};

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ImageBody {
    /// The picked file's name: only a hint for the name darkmux gives it.
    name: String,
    /// The image's bytes, base64.
    data: String,
    /// The image reference as the page reads it (an `<img>`'s `src`
    /// attribute): its one place in the tracked files is pointed at the new
    /// image, in the same commit.
    #[serde(default)]
    replace: Option<String>,
}

pub(crate) const MAX_WORKSPACE_FILE_BYTES: usize = 256 * 1024;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileBody {
    /// Where the file goes in the work copy: relative, plain folder names,
    /// never under `.git`.
    path: String,
    /// The file's bytes, base64.
    data: String,
}

/// Why: #3688.
pub(crate) async fn workspace_file_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let limit = MAX_WORKSPACE_FILE_BYTES.div_ceil(3) * 8 + 64 * 1024;
    let req: FileBody = match axum::body::to_bytes(body, limit).await {
        Ok(b) => match serde_json::from_slice(&b) {
            Ok(req) => req,
            Err(e) => return err(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("bad JSON body: {e}")),
        },
        Err(_) => return file_too_large(),
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || match file_checked(&st, &client, &name, &req) {
        Ok(reply) => Json(reply).into_response(),
        Err(r) => *r,
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("adding a file panicked: {e}")))
}

fn file_too_large() -> Response {
    err(
        StatusCode::PAYLOAD_TOO_LARGE,
        ClientCode::PayloadTooLarge,
        format!("a file may hold at most {} KB", MAX_WORKSPACE_FILE_BYTES / 1024),
    )
}

/// Why: #3688.
pub(crate) fn workspace_file_path(path: &str) -> Result<String, Refused> {
    let bad = |why: &str| refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, format!("`path` {why}"));
    if path.is_empty() || path.len() > 255 {
        return Err(bad("must be 1 to 255 bytes"));
    }
    if path.starts_with('/') || path.chars().any(|c| c.is_control() || c == '\\') {
        return Err(bad("must be relative, with no control characters or backslash"));
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.iter().any(|s| s.is_empty() || *s == "." || *s == "..") {
        return Err(bad("must be plain folder and file names"));
    }
    if segments.iter().any(|s| s.eq_ignore_ascii_case(".git")) {
        return Err(bad("may not be in `.git`"));
    }
    Ok(path.to_string())
}

fn file_checked(st: &ClientServerState, client: &ApprovedClient, name: &str, req: &FileBody) -> Result<FileReply, Refused> {
    let file = file_of(req)?;
    let dir = owned_workspace(st, client, name)?;
    let wc = work_copy_for(st, &dir)
        .ok_or_else(|| refuse(StatusCode::CONFLICT, ClientCode::Conflict, "darkmux holds no repository for this workspace"))?;
    let _in_use = held_work_copy(st, Some(&wc))?;
    let work_id = format!("w-{}", random_hex(8).map_err(|e| Box::new(internal(e)))?);
    let held = hold_for_edit(st, client, &dir, &wc, &work_id, format!("file {}", file.path))?;
    let landed = held.finish(file_in(st, (name, &wc), &file, &work_id).inspect(|_| approve_if_role(st, name, &file)))?;
    Ok(FileReply {
        path: landed.files.into_iter().next().unwrap_or(file.path),
        work_id: Some(landed.work_id),
        commit: Some(landed.commit),
        branch: Some(landed.branch),
    })
}

/// A project role's file saved here was approved by the person who saved it. Why: #4056.
fn approve_if_role(st: &ClientServerState, name: &str, file: &Image) {
    let Some(rest) = file.path.strip_prefix(darkmux_types::project_files::ROLES_DIR).and_then(|r| r.strip_prefix('/')) else {
        return;
    };
    if rest.contains('/') {
        return;
    }
    if let Ok(base) = (st.worktrees_base)() {
        let sha = darkmux_flow::sha256_hex(&file.bytes);
        crate::client_workspace::record_approved_role_file(&base, name, &file.path, &sha);
    }
}

fn file_of(req: &FileBody) -> Result<Image, Refused> {
    let path = workspace_file_path(&req.path)?;
    let bytes = crate::client_image::decode_base64(&req.data)
        .ok_or_else(|| refuse(StatusCode::BAD_REQUEST, ClientCode::BadRequest, "`data` must be base64"))?;
    if bytes.len() > MAX_WORKSPACE_FILE_BYTES {
        return Err(Box::new(file_too_large()));
    }
    Ok(Image { path, bytes })
}

fn file_in(st: &ClientServerState, (name, wc): (&str, &WorkCopy), file: &Image, work_id: &str) -> Result<EditDone, Refused> {
    onto_own_branch(st, Some(wc))?;
    if image_already_there(wc, file)? {
        approve_if_role(st, name, file);
        let same = FileReply { path: file.path.clone(), work_id: None, commit: None, branch: None };
        return Err(Box::new(Json(same).into_response()));
    }
    let before = snapshot_tree(wc).map_err(|e| Box::new(internal(anyhow!("reading the work copy failed: {e}"))))?;
    let mut placed = Placed::default();
    place_and_commit(wc, (file, "file"), false, None, &mut placed, before.tree, work_id)
        .map_err(|why| not_added(why, &put_image_back(wc, file, &placed), &file.path))
}

/// Bytes, never a path: darkmux never reads a file a client names. Why: #3545.
pub(crate) async fn workspace_image_handler(
    State(state): State<ClientServerState>,
    ClientPath(name): ClientPath<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let client = match authenticate(&state, &headers) {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let bytes = match axum::body::to_bytes(body, MAX_IMAGE_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => return image_too_large(),
    };
    let req: ImageBody = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(e) => {
            return err(
                StatusCode::BAD_REQUEST,
                ClientCode::BadRequest,
                format!("bad JSON body: {e}"),
            )
        }
    };
    let st = state.clone();
    tokio::task::spawn_blocking(move || match image_checked(&st, &client, &name, &req) {
        Ok(reply) => Json(reply).into_response(),
        Err(r) => *r,
    })
    .await
    .unwrap_or_else(|e| internal(anyhow!("adding an image panicked: {e}")))
}

fn image_input(req: &ImageBody) -> Result<(Vec<u8>, &'static str, Option<String>), Refused> {
    use crate::client_image::{decode_base64, sniff, MAX_IMAGE_BYTES};
    clean_text(&req.name, "name", 0, 255)?;
    let bytes = decode_base64(&req.data).ok_or_else(|| {
        refuse(
            StatusCode::BAD_REQUEST,
            ClientCode::BadRequest,
            "`data` must be base64",
        )
    })?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(Box::new(image_too_large()));
    }
    let kind = sniff(&bytes).ok_or_else(|| {
        refuse(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            ClientCode::UnsupportedMediaType,
            "`data` must be a PNG, JPEG, GIF or WebP image",
        )
    })?;
    let replace = match &req.replace {
        None => None,
        Some(r) => {
            let r = crate::client_edit::normalize(r);
            if r.is_empty() || r.chars().count() > MAX_EDIT_OLD_CHARS {
                return Err(refuse(
                    StatusCode::BAD_REQUEST,
                    ClientCode::BadRequest,
                    format!("`replace` must hold text, at most {MAX_EDIT_OLD_CHARS} characters"),
                ));
            }
            Some(r)
        }
    };
    Ok((bytes, kind, replace))
}

fn image_checked(
    st: &ClientServerState,
    client: &ApprovedClient,
    name: &str,
    req: &ImageBody,
) -> Result<ImageReply, Refused> {
    let (bytes, kind, replace) = image_input(req)?;
    let dir = owned_workspace(st, client, name)?;
    let wc = work_copy_for(st, &dir).ok_or_else(|| {
        refuse(
            StatusCode::CONFLICT,
            ClientCode::Conflict,
            "darkmux holds no repository for this workspace",
        )
    })?;
    let _in_use = held_work_copy(st, Some(&wc))?;
    let file_name = crate::client_image::file_name(&req.name, &bytes, kind);
    let image = Image { path: format!("{}/{file_name}", crate::client_image::IMAGE_FOLDER), bytes };
    let work_id = format!("w-{}", random_hex(8).map_err(|e| Box::new(internal(e)))?);
    let held = hold_for_edit(
        st,
        client,
        &dir,
        &wc,
        &work_id,
        format!("image {file_name}"),
    )?;
    let outcome = image_in(st, &wc, &image, replace.as_deref(), &work_id);
    let landed = held.finish(outcome)?;
    let path = landed.files.into_iter().next().unwrap_or(image.path);
    Ok(ImageReply {
        matches: replace.map(|_| 1),
        url: Some(image_url(&path)),
        path: Some(path),
        work_id: Some(landed.work_id),
        commit: Some(landed.commit),
        branch: Some(landed.branch),
    })
}

struct Image {
    path: String,
    bytes: Vec<u8>,
}

/// Without its first folder (a static site serves `public/` at `/`), keeping the folders' case. Why: #3545.
fn image_url(path: &str) -> String {
    format!("/{}", path.split_once('/').map_or(path, |(_, rest)| rest))
}

fn image_not_committed(matches: Option<u32>, path: Option<String>) -> Refused {
    Box::new(
        Json(ImageReply {
            matches,
            url: path.as_deref().map(image_url),
            path,
            work_id: None,
            commit: None,
            branch: None,
        })
        .into_response(),
    )
}

fn conflict(why: String) -> Refused {
    refuse(StatusCode::CONFLICT, ClientCode::Conflict, why)
}

fn image_in(
    st: &ClientServerState,
    wc: &WorkCopy,
    image: &Image,
    replace: Option<&str>,
    work_id: &str,
) -> Result<EditDone, Refused> {
    let hit = replace.map(|old| one_reference(wc, old)).transpose()?;
    onto_own_branch(st, Some(wc))?;
    let already = image_already_there(wc, image)?;
    if already && hit.is_none() {
        return Err(already_added(wc, image));
    }
    let before = snapshot_tree(wc)
        .map_err(|e| Box::new(internal(anyhow!("reading the work copy failed: {e}"))))?;
    let mut placed = Placed::default();
    place_and_commit(wc, (image, "image"), already, hit.as_ref(), &mut placed, before.tree, work_id)
        .map_err(|why| not_added(why, &put_image_back(wc, image, &placed), &image.path))
}

fn not_added(why: String, left: &[String], path: &str) -> Refused {
    if left.is_empty() {
        return conflict(why);
    }
    let left = left.join("; ");
    eprintln!("darkmux client serve: changing {path} failed ({why}), and its changes could not all be put back: {left}");
    conflict(format!(
        "{why}; darkmux could not put the work copy back as it was, so it needs attention: {left}"
    ))
}

fn already_added(wc: &WorkCopy, image: &Image) -> Refused {
    match index_entries(wc, &image.path) {
        Ok(entries) => {
            let path = entries.into_iter().next().map_or_else(|| image.path.clone(), |e| e.path);
            image_not_committed(None, Some(path))
        }
        Err(e) => Box::new(internal(anyhow!(e))),
    }
}

struct EditedFile {
    file: String,
    prior: Vec<IndexEntry>,
    original: Vec<u8>,
    edited: Vec<u8>,
}

#[derive(Default)]
struct Placed {
    wrote: bool,
    made: Vec<String>,
    prior: Option<Vec<IndexEntry>>,
    edited: Option<EditedFile>,
}

/// Puts `url` over the text the edit found, and records what it replaced.
fn place_link(wc: &WorkCopy, (file, (start, end), text): &EditHit, url: &str, placed: &mut Placed) -> Result<(), String> {
    let prior = index_entries(wc, file)
        .map_err(|e| format!("darkmux didn't edit {file}: {e}"))?;
    let edited = format!("{}{}{}", &text[..*start], url, &text[*end..]);
    crate::client_preview::at::replace_regular(&wc.work_tree, file, text.as_bytes(), edited.as_bytes())
        .map_err(|e| format!("darkmux didn't edit {file}: {e}"))?;
    placed.edited = Some(EditedFile {
        file: file.clone(),
        prior,
        original: text.as_bytes().to_vec(),
        edited: edited.into_bytes(),
    });
    Ok(())
}

fn place_and_commit(
    wc: &WorkCopy,
    (image, kind): (&Image, &str),
    already: bool,
    hit: Option<&EditHit>,
    placed: &mut Placed,
    baseline: String,
    work_id: &str,
) -> Result<EditDone, String> {
    use crate::client_preview::at;
    if !already {
        placed.made = at::write_new_making_folders(&wc.work_tree, &image.path, &image.bytes, 0o644)
            .map_err(|e| format!("darkmux didn't add {}: {e}", image.path))?;
        placed.wrote = true;
    }
    let path = stage_image(wc, image, placed)?;
    let url = image_url(&path);
    let mut files = vec![path.clone()];
    if let Some(hit) = hit {
        place_link(wc, hit, &url, placed)?;
        files.push(hit.0.clone());
    }
    let (changes, changes_error) = match changes_since(wc, &baseline) {
        Ok(c) => (Some(c), None),
        Err(e) => (None, Some(format!("reading the image's changes failed: {e}"))),
    };
    let message = format!("{kind}: {path} (work {work_id})");
    #[cfg(test)]
    before_edit_commit(wc);
    let (commit, branch) =
        commit_run(wc, &files, &message).map_err(|e| format!("couldn't commit the {kind}: {e}"))?;
    Ok(EditDone {
        result: serde_json::json!({kind: {"path": path, "url": url}}),
        files,
        commit,
        branch,
        baseline,
        changes,
        changes_error,
    })
}

/// Reads back the name git filed it under (`core.ignorecase`), so darkmux never guesses. Why: #3545.
fn stage_image(wc: &WorkCopy, image: &Image, placed: &mut Placed) -> Result<String, String> {
    let prior = index_entries(wc, &image.path)?;
    placed.prior = Some(prior.clone());
    git_quiet(wc, &["--literal-pathspecs", "add", "-A", "--", &image.path])
        .map_err(|e| format!("couldn't stage the image: {e}"))?;
    let after = index_entries(wc, &image.path)?;
    let staged = after
        .iter()
        .find(|e| !prior.contains(e))
        .or(after.first())
        .map(|e| e.path.clone())
        .ok_or_else(|| format!("git did not stage {}", image.path))?;
    if staged != image.path && !same_file(wc, &staged, &image.path) {
        return Err(format!(
            "git files the image as {staged}, which on this disk is not {}, where darkmux wrote it: \
             the repository sets core.ignorecase on a disk that tells case apart",
            image.path
        ));
    }
    Ok(staged)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexEntry {
    mode: String,
    sha: String,
    path: String,
}

fn index_entries(wc: &WorkCopy, path: &str) -> Result<Vec<IndexEntry>, String> {
    let spec = format!(":(literal,icase){path}");
    let out = crate::client_git::run_or_why(wc, None, &["ls-files", "--stage", "-z", "--", &spec])
        .map_err(|e| format!("reading the index failed: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    Ok(text
        .split('\0')
        .filter_map(|line| {
            let (meta, path) = line.split_once('\t')?;
            let mut meta = meta.split(' ');
            let (mode, sha, stage) = (meta.next()?, meta.next()?, meta.next()?);
            (stage == "0").then(|| IndexEntry { mode: mode.into(), sha: sha.into(), path: path.into() })
        })
        .collect())
}

fn same_file(wc: &WorkCopy, a: &str, b: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let id = |p: &str| {
        let (file, _) = crate::client_preview::at::open_regular(&wc.work_tree, p).ok()?;
        let meta = file.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    };
    id(a).is_some_and(|x| id(b) == Some(x))
}

/// Only a whole reference, never part of a longer URL or words in a page's text. Why: #3545.
fn one_reference(wc: &WorkCopy, old: &str) -> Result<EditHit, Refused> {
    let mut hits = find_in_tracked(wc, old, crate::client_image_ref::find_reference)?;
    if hits.len() != 1 {
        return Err(image_not_committed(Some(hits.len() as u32), None));
    }
    let hit = hits.remove(0);
    refuse_unless_clean(wc, &hit.0)?;
    Ok(hit)
}

fn image_already_there(wc: &WorkCopy, image: &Image) -> Result<bool, Refused> {
    use std::io::Read;
    let didnt = |e: std::io::Error| conflict(format!("darkmux didn't add {}: {e}", image.path));
    let file = match crate::client_preview::at::open_regular(&wc.work_tree, &image.path) {
        Ok((file, _)) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(didnt(e)),
    };
    let mut held = Vec::new();
    file.take(image.bytes.len() as u64 + 1).read_to_end(&mut held).map_err(didnt)?;
    if held != image.bytes {
        return Err(conflict(format!("{} already holds a different file", image.path)));
    }
    Ok(true)
}

/// Never removes an image that was already there. Why: #3545.
fn put_image_back(wc: &WorkCopy, image: &Image, placed: &Placed) -> Vec<String> {
    use crate::client_preview::at;
    let mut left = Vec::new();
    if let Some(prior) = &placed.prior {
        left.extend(restore_index(wc, &image.path, prior));
    }
    if placed.wrote {
        if let Err(e) = at::remove(&wc.work_tree, &image.path) {
            left.push(format!("{} is still in the work copy ({e})", image.path));
        }
    }
    for folder in placed.made.iter().rev() {
        match at::remove_empty_folder(&wc.work_tree, folder) {
            Err(e) if !matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty) => {
                left.push(format!("the folder {folder} is still there ({e})"));
            }
            _ => {}
        }
    }
    if let Some(e) = &placed.edited {
        left.extend(put_edit_back(wc, &e.file, &e.original, &e.edited, &e.prior));
    }
    left
}

fn restore_index(wc: &WorkCopy, path: &str, prior: &[IndexEntry]) -> Vec<String> {
    let now = match index_entries(wc, path) {
        Ok(now) => now,
        Err(e) => return vec![format!("the index's entry for {path} may not be as it was ({e})")],
    };
    let mut left = Vec::new();
    for e in now.iter().filter(|e| !prior.contains(e)) {
        if let Err(why) = git_quiet(wc, &["update-index", "--force-remove", "--", &e.path]) {
            left.push(format!("the index still stages {} ({why})", e.path));
        }
    }
    for e in prior.iter().filter(|e| !now.contains(e)) {
        let info = format!("{},{},{}", e.mode, e.sha, e.path);
        if let Err(why) = git_quiet(wc, &["update-index", "--add", "--cacheinfo", &info]) {
            left.push(format!("the index no longer stages {} as it did ({why})", e.path));
        }
    }
    left
}


fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn git_line(wc: &WorkCopy, args: &[&str]) -> Option<String> {
    crate::client_git::line(wc, args)
}

/// The repository darkmux holds, never one the run could write. Why: #3457, #3496.
fn git_quiet(wc: &WorkCopy, args: &[&str]) -> Result<(), String> {
    crate::client_git::quiet(wc, args)
}

/// Literal pathspecs: `[ab].txt` is that file, never a glob taking the owner's `b.txt`. Why: #3447.
pub(crate) fn commit_run(
    wd: &WorkCopy,
    paths: &[String],
    message: &str,
) -> Result<(String, String), String> {
    let branch = git_line(wd, &["branch", "--show-current"]).unwrap_or_default();
    if branch.is_empty() {
        return Err("the work copy isn't on a branch, so the run wasn't committed".to_string());
    }
    let submodules = submodule_paths(wd, paths)?;
    let inside = |p: &str| submodules.iter().any(|s| p == s || p.strip_prefix(s.as_str()).is_some_and(|r| r.starts_with('/')));
    let paths: Vec<&str> = paths.iter().map(String::as_str).filter(|p| !inside(p)).collect();
    if paths.is_empty() {
        return Err(format!(
            "the run changed only submodules ({}), which darkmux does not commit",
            submodules.join(", ")
        ));
    }
    let mut add = vec!["--literal-pathspecs", "add", "-A", "--"];
    add.extend(paths.iter().copied());
    git_quiet(wd, &add)?;
    let mut commit = vec!["--literal-pathspecs", "commit", "--quiet", "-m", message, "--"];
    commit.extend(paths.iter().copied());
    git_quiet(wd, &commit)?;
    let sha = git_line(wd, &["rev-parse", "HEAD"]).ok_or("reading the new commit failed")?;
    Ok((sha, branch))
}

/// `git add` on a populated submodule spawns git inside it, reading the run's config. Why: #3496.
fn submodule_paths(wd: &WorkCopy, paths: &[String]) -> Result<Vec<String>, String> {
    let mut ls = vec!["--literal-pathspecs", "ls-files", "-s", "-z", "--"];
    ls.extend(paths.iter().map(String::as_str));
    let out = crate::client_git::run_or_why(wd, None, &ls)?;
    let mut found: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .split('\0')
        .filter_map(|e| e.strip_prefix("160000 ")?.split_once('\t').map(|(_, p)| p.to_string()))
        .collect();
    for p in paths {
        let mut prefix = PathBuf::new();
        for part in Path::new(p).components() {
            prefix.push(part);
            if std::fs::symlink_metadata(wd.work_tree.join(&prefix).join(".git")).is_ok() {
                found.push(prefix.to_string_lossy().into_owned());
                break;
            }
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

fn committed_run(
    state: &ClientServerState,
    headers: &HeaderMap,
    work_id: &str,
) -> Result<WorkEntry, Refused> {
    let client = authenticate(state, headers)?;
    let entry = state.works.lock().unwrap().get(work_id).cloned();
    let Some(w) = entry.filter(|w| may_see_run(w, &client)) else {
        return Err(Box::new(not_found()));
    };
    if matches!(w.status, WorkStatus::Running) {
        return Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, "the run hasn't finished"));
    }
    if w.commit.is_none() {
        let why = w
            .commit_error
            .clone()
            .unwrap_or_else(|| "the run changed nothing".to_string());
        return Err(refuse(
            StatusCode::CONFLICT, ClientCode::Conflict,
            format!("{why}; there's nothing to undo"),
        ));
    }
    if w.decided.is_some() {
        return Err(refuse(StatusCode::CONFLICT, ClientCode::Conflict, "already undone"));
    }
    Ok(w)
}

/// A new commit: history is never rewritten. Why: #3916.
pub(crate) async fn undo_handler(
    State(state): State<ClientServerState>,
    ClientPath(work_id): ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let st = state.clone();
    tokio::task::spawn_blocking(move || undo_run(&st, &headers, &work_id))
        .await
        .unwrap_or_else(|e| internal(anyhow!("undo panicked: {e}")))
}

fn undo_run(st: &ClientServerState, headers: &HeaderMap, work_id: &str) -> Response {
    let w = match committed_run(st, headers, work_id) {
        Ok(w) => w,
        Err(r) => return *r,
    };
    let (Some(wd), Some(commit)) = (w.git.clone(), w.commit.clone()) else {
        return err(StatusCode::CONFLICT, ClientCode::Conflict, "the run has no git work copy");
    };
    let _held = match UndoHold::take(&st.works, &st.holds, work_id).and_then(|undo| Ok((undo, held_work_copy(st, Some(&wd))?))) {
        Ok(h) => h,
        Err(r) => return *r,
    };
    if let Some(by) = changed_later(st, &wd, &commit, &w.files) {
        return err(
            StatusCode::CONFLICT, ClientCode::Conflict,
            format!("{by} changed the same files later; undo that first"),
        );
    }
    if let Err(e) = git_quiet(&wd, &["revert", "--no-edit", &commit]) {
        let _ = git_quiet(&wd, &["revert", "--abort"]);
        return err(StatusCode::CONFLICT, ClientCode::Conflict, format!("couldn't undo it: {e}"));
    }
    let revert = git_line(&wd, &["rev-parse", "HEAD"]).unwrap_or_default();
    if let Some(e) = st.works.lock().unwrap().get_mut(work_id) {
        e.decided = Some(format!("undone by {revert}"));
    }
    Json(UndoReply {
        revert: short(&revert),
        files: w.files,
    })
    .into_response()
}

fn changed_later(st: &ClientServerState, wd: &WorkCopy, commit: &str, files: &[String]) -> Option<String> {
    let mut log = vec![
        "--literal-pathspecs".to_string(),
        "log".to_string(),
        "--format=%H".to_string(),
        format!("{commit}..HEAD"),
        "--".to_string(),
    ];
    log.extend(files.iter().cloned());
    let later = git(
        wd,
        None,
        &log.iter().map(String::as_str).collect::<Vec<_>>(),
    )
    .map(|o| {
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    // A later run that was itself undone leaves the files as they were. Why: #3916.
    let settled: std::collections::HashSet<String> = st
        .works
        .lock()
        .unwrap()
        .values()
        .filter_map(|e| {
            Some((
                e.commit.clone()?,
                e.decided.as_ref()?.strip_prefix("undone by ")?.to_string(),
            ))
        })
        .flat_map(|(c, r)| [c, r])
        .collect();
    let sha = later.into_iter().rfind(|sha| !settled.contains(sha))?;
    let by = st
        .works
        .lock()
        .unwrap()
        .iter()
        .find(|(_, e)| e.commit.as_deref() == Some(sha.as_str()))
        .map(|(id, _)| format!("run {id}"))
        .unwrap_or_else(|| format!("commit {}", short(&sha)));
    Some(by)
}

pub(crate) async fn keep_handler(
    State(state): State<ClientServerState>,
    ClientPath(work_id): ClientPath<String>,
    headers: HeaderMap,
    _body: Body,
) -> Response {
    match committed_run(&state, &headers, &work_id) {
        Ok(w) => Json(KeepReply {
            commit: w.commit.as_deref().map(short),
            branch: w.branch,
            files: w.files,
        })
        .into_response(),
        Err(r) => *r,
    }
}

pub(crate) async fn discard_handler(
    state: State<ClientServerState>,
    work_id: ClientPath<String>,
    headers: HeaderMap,
) -> Response {
    let reply = undo_handler(state, work_id, headers).await;
    if reply.status() != StatusCode::OK {
        return reply;
    }
    let bytes = axum::body::to_bytes(reply.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    let restored = v["files"]
        .as_array()
        .map(|f| f.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    Json(DiscardReply {
        restored,
        removed: Vec::new(),
    })
    .into_response()
}


/// The message goes on stdin: never in `ps`, never past ARG_MAX, never read as a flag. Why: #3916.
pub(crate) fn dispatch_args(spec: &WorkSpec) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "dispatch".into(),
        spec.role.clone().into(),
        "--profile".into(),
        spec.profile.clone().into(),
    ];
    if let Some(w) = &spec.workdir {
        args.push("--workdir".into());
        args.push(w.clone().into_os_string());
    }
    if let Some(commit) = &spec.project_commit {
        args.push("--project-role".into());
        args.push(commit.into());
    }
    args.extend([
        "--json".into(),
        "--name".into(),
        spec.work_id.clone().into(),
    ]);
    args
}

/// The grace is for a child stuck where it does not poll its interrupt flag. Why: #3916.
pub const CANCEL_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The envelope's `result` decides, never the exit code. Why: #3578.
pub(crate) fn run_dispatch_child(
    exe: &Path,
    spec: &WorkSpec,
    cancel: &CancelFlag,
    grace: std::time::Duration,
    teardown: &dyn HardKillTeardown,
) -> Result<Value, RunError> {
    let failed = |reason: &str, error: String| RunError {
        reason: reason.to_string(),
        error,
        code: None,
    };
    use std::process::{Command, Stdio};
    let mut child = Command::new(exe)
        .args(dispatch_args(spec))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            failed(
                "spawn failed",
                format!("could not start {}: {e}", exe.display()),
            )
        })?;
    let pid = child.id();
    let mut stdin = child.stdin.take().ok_or_else(|| {
        failed(
            "spawn failed",
            "no stdin for the dispatch child".to_string(),
        )
    })?;
    let message = spec.message.clone();
    let feeder = std::thread::spawn(move || {
        let _ = stdin.write_all(message.as_bytes());
    });
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out_reader = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let err_reader = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let (status, killed) = wait_cancellable(&mut child, cancel, grace).map_err(|e| {
        failed(
            "wait failed",
            format!("waiting for the dispatch child: {e}"),
        )
    })?;
    let _ = feeder.join();
    if killed {
        after_hard_kill(teardown, spec, pid);
    }
    let stdout_bytes = out_reader.join().unwrap_or_default();
    let stderr_bytes = err_reader.join().unwrap_or_default();
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    let (refused_code, envelope_error) = match read_envelope(&stdout) {
        Ok(v) => return Ok(v),
        Err(failed_with) => failed_with,
    };
    let tail = failure_tail(envelope_error, stderr_tail(&stderr_bytes));
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    let mut e = failed(&exit_reason(status.code(), signal), tail);
    e.code = refused_code.or_else(|| teardown.dispatch_error_code(spec));
    Err(e)
}

/// Why: #3505, #3578.
fn read_envelope(stdout: &str) -> Result<Value, (Option<String>, Option<String>)> {
    let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(stdout.trim()) else {
        return Err((None, None));
    };
    let field = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    match v.get("result").and_then(Value::as_str) {
        Some("refused") => Err((field("code"), field("error"))),
        Some("error") => Err((None, field("error"))),
        _ => Ok(v),
    }
}

fn failure_tail(envelope_error: Option<String>, stderr: String) -> String {
    match envelope_error {
        Some(e) if !e.is_empty() && !stderr.contains(&e) => format!("{e}\n{stderr}").trim_end().to_string(),
        _ => stderr,
    }
}

const STDERR_TAIL_CHARS: usize = 4000;

fn wait_cancellable(
    child: &mut std::process::Child,
    cancel: &CancelFlag,
    grace: std::time::Duration,
) -> std::io::Result<(std::process::ExitStatus, bool)> {
    use darkmux_types::child_registry::{kill_pid, SIGKILL, SIGTERM};
    let pid = child.id();
    let mut termed_at: Option<std::time::Instant> = None;
    let mut killed = false;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, killed));
        }
        if cancel.requested() {
            match termed_at {
                None => {
                    let _ = kill_pid(pid, SIGTERM);
                    termed_at = Some(std::time::Instant::now());
                }
                Some(t) if !killed && t.elapsed() >= grace => {
                    let _ = kill_pid(pid, SIGKILL);
                    killed = true;
                }
                Some(_) => {}
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

fn stderr_tail(bytes: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(bytes);
    let chars: Vec<char> = stderr.trim().chars().collect();
    chars[chars.len().saturating_sub(STDERR_TAIL_CHARS)..].iter().collect()
}

pub(crate) fn exit_reason(code: Option<i32>, signal: Option<i32>) -> String {
    let named = |what: &str, n: i32, sig: i32| match signal_name(sig) {
        Some(name) => format!("{what} {n}/{name}"),
        None => format!("{what} {n}"),
    };
    match (code, signal) {
        (Some(0), _) => "no output".to_string(),
        (Some(c), _) if c > 128 => named("exit", c, c - 128),
        (Some(c), _) => format!("exit {c}"),
        (None, Some(sig)) => named("signal", sig, sig),
        (None, None) => "no exit status".to_string(),
    }
}

fn signal_name(n: i32) -> Option<&'static str> {
    match n {
        1 => Some("SIGHUP"),
        2 => Some("SIGINT"),
        9 => Some("SIGKILL"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}


pub const MAX_DIFF_BYTES: usize = 32 * 1024;
pub const DIFF_TRUNCATED_MARKER: &str = "\n[diff truncated at 32 KiB]\n";

fn git(wd: &WorkCopy, index: Option<&Path>, args: &[&str]) -> Option<std::process::Output> {
    crate::client_git::run(wd, index, args)
}

/// A throwaway index, so the work copy's own index, branch and files are never touched. Why: #3236.
pub(crate) fn snapshot_tree(wd: &WorkCopy) -> Result<Snapshot, String> {
    let git = |index: Option<&Path>, args: &[&str]| crate::client_git::run_or_why(wd, index, args).map(|o| o.stdout);
    darkmux_crew::workspace_changes::git_tree::snapshot_tree(&wd.work_tree, &git)
}

pub(crate) use darkmux_crew::workspace_changes::git_tree::TreeSnapshot as Snapshot;

/// `Err` says why the copy could not be read: never "no changes". Why: #3447.
pub(crate) fn changes_since(wd: &WorkCopy, before: &str) -> Result<RunChanges, String> {
    let after = snapshot_tree(wd)?;
    let git = |index: Option<&Path>, args: &[&str]| crate::client_git::run_or_why(wd, index, args).map(|o| o.stdout);
    let files: Vec<FileChange> = darkmux_crew::workspace_changes::git_tree::numstat(&git, before, &after.tree)?
        .into_iter()
        .map(|f| FileChange { path: f.path, added: f.added, removed: f.removed })
        .collect();
    let patch = crate::client_git::run_or_why(
        wd,
        None,
        &["diff", "--no-renames", "--no-ext-diff", "--no-textconv", "--no-color", before, &after.tree],
    )?;
    Ok(RunChanges {
        files,
        diff: capped_diff(&String::from_utf8_lossy(&patch.stdout)),
        skipped: after.skipped,
    })
}

fn capped_diff(diff: &str) -> String {
    if diff.len() <= MAX_DIFF_BYTES {
        return diff.to_string();
    }
    let mut cut = MAX_DIFF_BYTES;
    while !diff.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}{DIFF_TRUNCATED_MARKER}", &diff[..cut])
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedRun {
    pub session: String,
    pub execution: String,
    pub role: String,
    pub model: Option<String>,
}

pub trait HardKillTeardown: Send + Sync {
    fn stop_containers(&self, host_pid: u32);
    fn find_start(&self, spec: &WorkSpec) -> Option<StartedRun>;
    fn has_terminal(&self, run: &StartedRun) -> bool;
    fn emit_cancelled(&self, run: &StartedRun);
    fn dispatch_error_code(&self, spec: &WorkSpec) -> Option<String>;
}

/// A killed child runs none of its own teardown, so this does it, once. Why: #3916.
pub(crate) fn after_hard_kill(teardown: &dyn HardKillTeardown, spec: &WorkSpec, host_pid: u32) {
    teardown.stop_containers(host_pid);
    if let Some(run) = teardown.find_start(spec) {
        if !teardown.has_terminal(&run) {
            teardown.emit_cancelled(&run);
        }
    }
}

pub struct ProductionTeardown;

impl HardKillTeardown for ProductionTeardown {
    fn stop_containers(&self, host_pid: u32) {
        // Only `host_pid` is judged gone, so no other run is touched. Why: #3200.
        let local = darkmux_crew::orphan_reaper::LocalHost::this_host();
        let _ = darkmux_crew::orphan_reaper::reap_tick(
            local.as_ref(),
            only_this_host_is_gone(host_pid),
        );
    }
    fn find_start(&self, spec: &WorkSpec) -> Option<StartedRun> {
        find_start_in(&darkmux_flow::flows_dir(), spec)
    }
    fn has_terminal(&self, run: &StartedRun) -> bool {
        terminal_in(&darkmux_flow::flows_dir(), &run.execution)
    }
    fn emit_cancelled(&self, run: &StartedRun) {
        if let Err(e) = write_cancelled(run, darkmux_flow::record) {
            eprintln!("darkmux client serve: {e}");
        }
    }
    fn dispatch_error_code(&self, spec: &WorkSpec) -> Option<String> {
        dispatch_error_code_in(&WORK_ACTIVITY_RECORDS, &darkmux_flow::flows_dir(), &spec.role, &spec.work_id)
    }
}

pub(crate) fn only_this_host_is_gone(
    host_pid: u32,
) -> impl Fn(u32) -> darkmux_crew::orphan_reaper::HostLiveness {
    use darkmux_crew::orphan_reaper::HostLiveness;
    move |pid| {
        if pid == host_pid {
            HostLiveness::Gone
        } else {
            HostLiveness::Running { start: None }
        }
    }
}

/// Today's and yesterday's: a run may have started before midnight.
const START_SEARCH_DAYS: usize = 2;

fn records_in(dir: &Path) -> impl Iterator<Item = Value> {
    darkmux_flow::reader::recent_day_files(dir, START_SEARCH_DAYS)
        .into_iter()
        .flat_map(|p| darkmux_flow::reader::day_file_records(&p))
}

pub(crate) fn find_start_in(dir: &Path, spec: &WorkSpec) -> Option<StartedRun> {
    records_in(dir).find_map(|r| {
        if darkmux_flow::reader::action_of(&r) != Some(darkmux_flow::FlowAction::DispatchStart) {
            return None;
        }
        let session = r.get("session_id")?.as_str()?;
        if !is_work_session(&r, &spec.role, &spec.work_id) {
            return None;
        }
        Some(StartedRun {
            session: session.to_string(),
            execution: r.get("execution_id")?.as_str()?.to_string(),
            role: spec.role.clone(),
            model: r.get("model").and_then(Value::as_str).map(str::to_string),
        })
    })
}

pub(crate) fn terminal_in(dir: &Path, execution: &str) -> bool {
    use darkmux_flow::FlowAction;
    records_in(dir).any(|r| {
        r.get("execution_id").and_then(Value::as_str) == Some(execution)
            && matches!(
                darkmux_flow::reader::action_of(&r),
                Some(FlowAction::DispatchComplete | FlowAction::DispatchError)
            )
    })
}

pub(crate) fn write_cancelled(
    run: &StartedRun,
    sink: impl FnOnce(darkmux_flow::FlowRecord) -> anyhow::Result<()>,
) -> Result<(), String> {
    let rec = cancelled_record(run)?;
    sink(rec).map_err(|e| format!("writing the cancelled terminal for {}: {e:#}", run.execution))
}

pub(crate) fn cancelled_record(run: &StartedRun) -> Result<darkmux_flow::FlowRecord, String> {
    let session =
        darkmux_types::session_id::SessionId::parse(&run.session).map_err(|e| e.to_string())?;
    let execution = darkmux_types::execution_id::ExecutionId::parse(&run.execution)
        .map_err(|e| e.to_string())?;
    let mut payload = darkmux_flow::payload::DispatchEndPayload::aborted(None);
    payload.error =
        Some("cancelled by the client that started it (SIGKILL after the grace)".to_string());
    payload.stop_reason = Some("cancelled".to_string());
    Ok(darkmux_crew::dispatch::build_dispatch_record(
        darkmux_flow::Level::Error,
        &run.role,
        &session,
        &execution,
        run.model.as_deref(),
        None,
        darkmux_flow::Payload::DispatchError(payload),
    ))
}

#[cfg(test)]
#[path = "client_pairing_tests.rs"]
mod tests;
