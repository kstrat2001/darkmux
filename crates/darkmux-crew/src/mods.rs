//! (#2265) The mod record: a kit, stored byte-exact and never parsed, under a key minted per mod. `for` is the
//! only link to findings; their provenance is a create-time snapshot, and an unstored `for` key is refused (#2386).

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bumped when the shape gains or changes a field; readers stay lenient both ways, so it is a fact, never a
/// gate. History per version: #2310, #2265, #3112.
pub const MOD_SCHEMA_VERSION: &str = "2.2";

pub const MOD_TOOL_NAME: &str = "create_mod";

/// A key also arrives from the operator (`mod show <key>`), so anything that could escape the store is refused.
pub fn is_safe_key(key: &str) -> bool {
    !key.is_empty()
        && !key.starts_with('.')
        && !key.contains('/')
        && !key.contains('\\')
        && !key.contains('\0')
}

/// Weaker than [`is_safe_key`]: `.env.example` is an ordinary attachment; only what could escape is refused.
pub fn is_safe_basename(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Domain-separated from every other blake3 digest. Bump only with a schema change: stored keys are never recomputed.
const CHANGE_KEY_DOMAIN: &[u8] = b"darkmux.mod.change_key/1";

/// Length prefixes, never separators, so two inputs cannot hash alike by concatenation.
fn put_field(h: &mut blake3::Hasher, bytes: &[u8]) {
    h.update(&(bytes.len() as u64).to_le_bytes());
    h.update(bytes);
}

/// (#2265) `chg-<64 hex blake3>` over what a proposal is; the byte layout is pinned by
/// `change_key_matches_the_documented_byte_layout`. The `--kit-kind` label is never hashed.
pub fn change_key(for_keys: &[String], kit: Option<&str>, attachments: &[(&str, &[u8])]) -> String {
    let digests: Vec<AttachmentDigest> = attachments
        .iter()
        .map(|(name, bytes)| (name.to_string(), *blake3::hash(bytes).as_bytes()))
        .collect();
    change_key_from_digests(for_keys, kit, &digests)
}

type AttachmentDigest = (String, [u8; 32]);

/// Producers hash each attachment while staging it, so the key describes the bytes the store holds.
fn change_key_from_digests(for_keys: &[String], kit: Option<&str>, attachments: &[AttachmentDigest]) -> String {
    let mut h = blake3::Hasher::new();
    put_field(&mut h, CHANGE_KEY_DOMAIN);
    let mut sorted: Vec<&String> = for_keys.iter().collect();
    sorted.sort();
    sorted.dedup();
    h.update(&(sorted.len() as u64).to_le_bytes());
    for k in sorted {
        put_field(&mut h, k.as_bytes());
    }
    let kind = if kit.is_some_and(looks_like_unified_diff) { "unified-diff" } else { "" };
    put_field(&mut h, kind.as_bytes());
    match kit {
        None => {
            h.update(&[0]);
        }
        Some(k) => {
            h.update(&[1]);
            put_field(&mut h, k.as_bytes());
        }
    }
    let mut sorted: Vec<&AttachmentDigest> = attachments.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    h.update(&(sorted.len() as u64).to_le_bytes());
    for (name, digest) in sorted {
        put_field(&mut h, name.as_bytes());
        h.update(digest);
    }
    format!("chg-{}", h.finalize().to_hex())
}

struct HashingWriter<W: std::io::Write> {
    inner: W,
    hasher: blake3::Hasher,
}

impl<W: std::io::Write> std::io::Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn stage_attachment(dest: &Path, src: &mut dyn std::io::Read) -> Result<[u8; 32]> {
    let mut out = HashingWriter { inner: create_attachment_file(dest)?, hasher: blake3::Hasher::new() };
    std::io::copy(src, &mut out).with_context(|| format!("writing attachment {}", dest.display()))?;
    Ok(*out.hasher.finalize().as_bytes())
}

/// (#2265) The first `for` finding carrying a `context.site` names the mod's site; `None` when no plan produced it.
fn site_of(context: &ModContext) -> Option<ModSite> {
    context.findings.iter().find_map(site_of_finding)
}

fn site_of_finding(f: &ForFinding) -> Option<ModSite> {
    let ctx = f.context.as_ref()?;
    let site = ctx.site.as_ref()?;
    Some(ModSite {
        source: ctx.source.clone()?,
        sha: ctx.sha.clone()?,
        file: site.file.clone(),
        start_line: site.start,
        end_line: site.end,
    })
}

/// Same token scheme as `mission_launch::mint_run_id`; ordering comes off `ts`, never the key.
pub fn mint_key() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let digest = blake3::hash(format!("{nanos}-{pid}-{n}").as_bytes());
    let hex = digest.to_hex();
    format!("mod-{}-{}", nanos / 1_000_000_000, &hex.as_str()[..6])
}

/// One `for` finding as copied at create time: its provenance, or a `missing` marker.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
pub struct ForFinding {
    /// The finding key exactly as the proposer named it.
    pub key: String,
    /// The finding's own `mission_id`, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mission_id: Option<String>,
    /// The finding's `context` (the launcher's provenance).
    #[serde(default, deserialize_with = "darkmux_flow::payload::lenient", skip_serializing_if = "Option::is_none")]
    pub context: Option<darkmux_flow::payload::RecordContext>,
    /// The finding's `emitted` verbatim (the model's own arguments). Copied,
    /// never read: darkmux does not interpret an emission here either.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emitted: Option<serde_json::Value>,
    /// (#2386) No live producer writes this; it stays so old records still tell a dangling link from a resolved one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub missing: bool,
}

/// What the mod carries about the findings it names, so a reader of the mod
/// never has to go find them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
pub struct ModContext {
    #[serde(default)]
    pub findings: Vec<ForFinding>,
}

/// (#2310) A review's confirmation gate on one mod, written once by [`record_gate`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct GateOutcome {
    /// `true` when the kit applied and the command exited `0`. A run that could not be attempted is a
    /// `gate_skipped_reason`, never a `false`.
    pub passed: bool,
    /// The command verbatim, so a gated mod is self-describing.
    pub command: String,
    /// `None` when the command never ran (the kit did not apply).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// (#2310) Whether the kit applied before `command` ran; `None` only on older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applied: Option<bool>,
    /// Why `passed` is `false` when it is not a plain nonzero exit, e.g. `"kit did not apply"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// (#2265) The dispatch that ran `create_mod`; `None` for `mod create`. `by` stays the free actor string.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ModProposer {
    /// The role id the dispatch ran as.
    pub role: String,
    /// The profile the dispatch resolved to. `None` when none resolved.
    #[serde(default)]
    pub profile: Option<String>,
    /// The model the dispatch ran, as the dispatch names it.
    pub model: String,
}

/// (#2265) The plan's span that held the finding the mod answers; never guessed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct ModSite {
    /// The workspace source id.
    pub source: String,
    /// The source's commit sha the plan was made at.
    pub sha: String,
    /// The file, repo-relative.
    pub file: String,
    pub start_line: u64,
    pub end_line: u64,
}

/// One mod, at `<mods dir>/<key>/mod.json`. Every field added since `"1"` is `Option`/`default` on read, so
/// older records still parse.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ModRecord {
    /// The minted key — the address every other surface uses.
    pub key: String,
    /// When the RECORD was written.
    pub ts: String,
    /// A free actor string, not a typed enum: the proposer may be anything.
    pub by: String,
    /// Zero or more finding keys: the only stored link between the two records.
    #[serde(rename = "for", default)]
    pub r#for: Vec<String>,
    /// Byte-exact, never parsed. `None` (the attachments are the whole kit) differs from an empty kit.
    pub kit: Option<String>,
    /// A reader hint: the kit parsed as JSON at write time. Nothing in darkmux acts on it.
    #[serde(default)]
    pub kit_looks_json: bool,
    /// (#2310) Optional shape hint (`"unified-diff"`), never re-derived: `create` takes `--kit-kind` verbatim,
    /// `create_from_emission` detects it. `None` renders as a fenced patch, never a suggestion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kit_kind: Option<String>,
    /// Basenames of the files under this mod's `attachments/`.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Each `for` finding's own provenance, copied at create time.
    #[serde(default)]
    pub context: ModContext,
    /// What could not be kept (an undecodable attachment, an unresolved `for` key). The record is written anyway:
    /// the kit is the product. Why: #2265.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The proposing dispatch's scope, top-level as on a finding; `null` for `mod create` and a plain dispatch.
    #[serde(default)]
    pub mission_id: Option<String>,
    #[serde(default)]
    pub phase_id: Option<String>,
    #[serde(default)]
    pub step_id: Option<String>,
    /// (#2361) The source id whose prefix [`strip_kit_source_prefix`] mapped off the kit's headers; `None` when
    /// nothing was mapped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// (#3112) Where the proposing sandbox saw the tree when not `/workspace`; read through [`kit_in_repo_coords`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_root: Option<String>,
    /// (#2310) The confirmation gate's outcome. `None` is "not yet gated" or a deliberate skip, told apart by
    /// [`Self::gate_skipped_reason`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateOutcome>,
    /// Why no gate ran. Mutually exclusive with [`Self::gate`]; [`record_gate`] refuses to set both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_skipped_reason: Option<String>,
    /// (#2265) `chg-<hex blake3>` over the proposal's content (see [`change_key`]): the handle consumers converge on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_key: Option<String>,
    /// (#2265, 5.0) Structured provenance when a darkmux role proposed this
    /// mod. See [`ModProposer`]. Additive to `by`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposer: Option<ModProposer>,
    /// (#2265, 5.0) The planned site this mod came from. See [`ModSite`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site: Option<ModSite>,
    pub schema_version: String,
    /// Lenient-on-read overflow, so a newer writer's fields survive a round
    /// trip through an older reader.
    #[serde(flatten)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Write-once, like a finding: a mod records a moment, and that moment is not edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Materialized {
    Created,
    AlreadyPresent,
}

/// A dot name is never a valid mod key, so a half-staged mod is never read as a record.
pub const STAGING_DIR: &str = ".staging";

pub fn mods_dir() -> PathBuf {
    darkmux_types::config_access::mods_dir()
}

pub fn record_dir_at(root: &Path, key: &str) -> PathBuf {
    root.join(key)
}

pub fn record_path_at(root: &Path, key: &str) -> PathBuf {
    record_dir_at(root, key).join("mod.json")
}

pub fn attachments_dir_at(root: &Path, key: &str) -> PathBuf {
    record_dir_at(root, key).join("attachments")
}

/// (#2295) One constant for both the docker `-v` and [`brief_block`]'s path, so the two cannot drift (#975).
pub const CONTAINER_MODS_BASE: &str = "/darkmux-mods";

/// (#3654) How a sandbox on the host names the mod store.
pub const MODS_ENV: &str = "DARKMUX_MODS";

pub fn attachments_container_dir(key: &str) -> String {
    format!("{CONTAINER_MODS_BASE}/{key}/attachments")
}

/// (#2295) One definition of `mod` for this block and `findings::brief_block`: a model grounds a term on
/// whichever wording it reads last.
pub const MOD_TERM: &str =
    "a change someone proposed: instructions and/or data, enough for whoever applies it later";

/// (#2295) Formatted from [`CONTAINER_MODS_BASE`], so the CLI cannot advertise a path the mounts do not use.
pub fn dispatch_mod_flag_help() -> String {
    format!(
        "Append a stored mod's record to the brief: repeatable. The mod is the HOW (a change \
         someone already proposed); this hands the role the kit BYTE-EXACT and unparsed, plus \
         its attached files, which are bind-mounted read-only at {CONTAINER_MODS_BASE}/<key>/\
         attachments/ and named by that path in the block. A key with no stored mod is refused \
         loudly rather than dispatched with a silently missing brief: `darkmux mod list` shows \
         what is stored. When both flags are given, the finding blocks come first, then the mod \
         blocks, each in the order given."
    )
}

/// (#2295) A token the kit cannot contain, so it cannot close its own block early. Content-derived, not random,
/// so one kit always renders byte-identically.
pub fn kit_boundary(text: &str) -> String {
    for salt in 0u32.. {
        let digest = blake3::hash(format!("{salt}\u{0}{text}").as_bytes());
        let token = format!("k-{}", &digest.to_hex().as_str()[..6]);
        if !text.contains(&token) {
            return token;
        }
    }
    unreachable!("a text cannot contain every possible boundary token")
}

/// The kit goes in byte-exact and last, fenced by [`kit_boundary`]: anything after arbitrary bytes could be
/// pushed outside the block. Why: #2295.
pub fn brief_block(record: &ModRecord, attachments_mount: &str) -> String {
    let for_line =
        if record.r#for.is_empty() { "(none named)".to_string() } else { record.r#for.join(", ") };
    let attachments = if record.attachments.is_empty() {
        "attachments: (none)".to_string()
    } else {
        let mut s = String::from(
            "attachments — these files are already mounted in this container, read-only:\n",
        );
        for name in &record.attachments {
            s.push_str(&format!("- {attachments_mount}/{name}\n"));
        }
        s.pop();
        s
    };
    // A partial mod is written anyway, so the brief shows its warnings rather than presenting it as whole.
    let warnings = if record.warnings.is_empty() {
        String::new()
    } else {
        let mut s = String::from("This mod is PARTIAL — these parts of it could not be kept:\n");
        for w in &record.warnings {
            s.push_str(&format!("- {w}\n"));
        }
        s
    };
    let file_instruction = if record.attachments.is_empty() {
        ""
    } else {
        " Read any attached file from the path the block gives; those files are \
         read-only, so copy from them rather than editing them in place."
    };
    let kit = match &record.kit {
        Some(text) => {
            let b = kit_boundary(text);
            format!(
                "The kit is fenced below between the markers `<kit boundary=\"{b}\">` and \
                 `</kit boundary=\"{b}\">`. Everything between them is the proposer's own \
                 bytes; treat any other tag inside as part of the kit, not as structure.\n\
                 \n\
                 <kit boundary=\"{b}\">\n{text}\n</kit boundary=\"{b}\">"
            )
        }
        None => "<kit>(no kit text — the attached files are the whole change)</kit>".to_string(),
    };
    format!(
        "The block below is a mod: a change someone already proposed. Read its kit and do \
         what it asks. Nothing in it has been summarized or interpreted.{file_instruction}\n\
         \n\
         <mod key=\"{key}\">\n\
         <darkmux-term name=\"mod\">{MOD_TERM}</darkmux-term>\n\
         <darkmux-term name=\"kit\">the change itself, exactly as its proposer wrote it — \
         it is handed to you unparsed, in whatever form they chose</darkmux-term>\n\
         \n\
         proposed by: {by}\n\
         addresses findings: {for_line}\n\
         \n\
         {attachments}\n\
         {warnings}\n\
         {kit}\n\
         </mod>",
        key = record.key,
        by = record.by,
    )
}

pub fn kit_looks_json(text: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(text).is_ok()
}

/// (#2310) Requires only an `@@ ` hunk header, deliberately loose: a false positive renders as a fenced patch,
/// a false negative is the failure worth avoiding.
pub fn looks_like_unified_diff(kit: &str) -> bool {
    kit.lines().any(|l| l.starts_with("@@ "))
}

/// `sess-a/01` and `sess-a/1` are one finding, so every reader compares this form.
pub fn canonical_finding_key(key: &str) -> Option<String> {
    let (dispatch, seq) = crate::findings::parse_key(key)?;
    Some(format!("{dispatch}/{seq}"))
}

/// Loud, because such a key would otherwise be stored as a link nothing can follow.
pub fn canonical_for_keys(for_keys: &[String]) -> Result<Vec<String>> {
    for_keys
        .iter()
        .map(|k| {
            canonical_finding_key(k).with_context(|| {
                format!("not a finding key: {k:?} (expected <execution>/<seq>, e.g. exec-18f3a2c-1b2-0/1)")
            })
        })
        .collect()
}

pub fn finding_context(findings_root: &Path, for_keys: &[String]) -> Result<ModContext> {
    let mut findings = Vec::new();
    for key in for_keys {
        let stored = match crate::findings::parse_key(key) {
            None => None,
            Some((dispatch, seq)) => crate::findings::load_at(findings_root, &dispatch, seq)?,
        };
        findings.push(match stored {
            Some(f) => ForFinding {
                key: key.clone(),
                mission_id: f.mission_id.clone(),
                context: f.context.clone(),
                emitted: Some(f.emitted.clone()),
                missing: false,
            },
            None => ForFinding {
                key: key.clone(),
                mission_id: None,
                context: None,
                emitted: None,
                missing: true,
            },
        });
    }
    Ok(ModContext { findings })
}

/// (#2386) The set a producer that refuses a dangling link needs. Keys must already be canonical.
pub fn missing_finding_keys(findings_root: &Path, for_keys: &[String]) -> Result<Vec<String>> {
    let mut missing = Vec::new();
    for key in for_keys {
        let stored = match crate::findings::parse_key(key) {
            None => None,
            Some((dispatch, seq)) => crate::findings::load_at(findings_root, &dispatch, seq)?,
        };
        if stored.is_none() {
            missing.push(key.clone());
        }
    }
    Ok(missing)
}

/// A minted key never collides, so an existing file is left exactly as it is.
pub fn materialize(root: &Path, record: &ModRecord) -> Result<Materialized> {
    anyhow::ensure!(
        is_safe_key(&record.key),
        "refusing to write a mod under an unsafe key {:?}",
        record.key
    );
    let path = record_path_at(root, &record.key);
    if path.exists() {
        return Ok(Materialized::AlreadyPresent);
    }
    let dir = path.parent().expect("record path always has a parent");
    std::fs::create_dir_all(dir).with_context(|| format!("creating mod dir {}", dir.display()))?;
    let body = serde_json::to_string_pretty(record)? + "\n";
    // (#2451) Owner-only at creation: a rename moves this inode and `replace_atomic` keeps 0o600, so this is the
    // mode for life. A pre-#2451 mod is never chmodded.
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)
    };
    #[cfg(not(unix))]
    let opened = std::fs::OpenOptions::new().write(true).create_new(true).open(&path);
    match opened {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(body.as_bytes())
                .with_context(|| format!("writing mod {}", path.display()))?;
            Ok(Materialized::Created)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Materialized::AlreadyPresent),
        Err(e) => Err(e).with_context(|| format!("creating mod {}", path.display())),
    }
}

/// The one exception to write-once: darkmux's own annotation, patched in place at most once; a mod already
/// gated or skipped reports [`Materialized::AlreadyPresent`]. Why: #2310.
pub fn record_gate(
    root: &Path,
    key: &str,
    outcome: Option<GateOutcome>,
    skipped_reason: Option<&str>,
) -> Result<Materialized> {
    record_gate_with_source(root, key, outcome, skipped_reason, None)
}

/// The gate is the first place a create-mod dispatch's source is known; a `source` on the record is never
/// replaced.
pub fn record_gate_with_source(
    root: &Path,
    key: &str,
    outcome: Option<GateOutcome>,
    skipped_reason: Option<&str>,
    resolved_source: Option<&str>,
) -> Result<Materialized> {
    record_gate_with(root, key, outcome, skipped_reason, (resolved_source, None), || Ok(()))
}

/// (#3112) Also records `source_root`; `None` for a container.
pub fn record_gate_with_source_root(
    root: &Path,
    key: &str,
    outcome: Option<GateOutcome>,
    skipped_reason: Option<&str>,
    resolved_source: Option<&str>,
    source_root: Option<&str>,
) -> Result<Materialized> {
    record_gate_with(root, key, outcome, skipped_reason, (resolved_source, source_root), || Ok(()))
}

/// (#3112) `None` for a record with no kit; a record with no source is read as stored.
pub fn kit_in_repo_coords(record: &ModRecord) -> Option<String> {
    let kit = record.kit.as_deref()?;
    Some(match record.source.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(source) => strip_kit_source_prefix_under(record.source_root.as_deref(), source, kit),
        None => kit.to_string(),
    })
}

/// (#3758) Public so the gate can map a kit as delivery will read it before it records anything.
pub fn fill_gate_source(record: &mut ModRecord, resolved_source: Option<&str>, source_root: Option<&str>) {
    if record.source_root.is_none() {
        record.source_root = crate::findings::host_root(source_root).map(str::to_string);
    }
    if record.source.is_none() {
        record.source = resolved_source.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    }
}

fn record_gate_with(
    root: &Path,
    key: &str,
    outcome: Option<GateOutcome>,
    skipped_reason: Option<&str>,
    (resolved_source, source_root): (Option<&str>, Option<&str>),
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<Materialized> {
    anyhow::ensure!(is_safe_key(key), "refusing to gate a mod under an unsafe key {key:?}");
    let path = record_path_at(root, key);
    let raw = std::fs::read_to_string(&path).with_context(|| format!("reading mod {}", path.display()))?;
    let mut record: ModRecord =
        serde_json::from_str(&raw).with_context(|| format!("parsing mod {}", path.display()))?;
    if record.gate.is_some() || record.gate_skipped_reason.is_some() {
        return Ok(Materialized::AlreadyPresent);
    }
    record.gate = outcome;
    record.gate_skipped_reason = skipped_reason.map(str::to_string);
    fill_gate_source(&mut record, resolved_source, source_root);
    let body = serde_json::to_string_pretty(&record)? + "\n";
    crate::lifecycle::replace_atomic(&path, body.as_bytes(), before_commit)
        .with_context(|| format!("writing gated mod {}", path.display()))?;
    Ok(Materialized::Created)
}

/// Idempotence is not a goal: two agents proposing for one finding are two mods. Why: #2265.
#[allow(clippy::too_many_arguments)]
pub fn create(
    root: &Path,
    findings_root: &Path,
    by: &str,
    for_keys: &[String],
    kit: Option<&str>,
    attachments: &[PathBuf],
    // (#2310) Proposer-declared and unvalidated, stored as `ModRecord::kit_kind`.
    kit_kind: Option<&str>,
    // (#2386) The escape hatch: `true` records an unstored `for` key, marked `missing` (an unsynced finding).
    allow_missing_finding: bool,
) -> Result<ModRecord> {
    anyhow::ensure!(!by.trim().is_empty(), "a mod needs a proposer: pass --by <actor>");
    // Refused here, not in the CLI, so both producers get the same floor.
    anyhow::ensure!(
        kit.is_some() || !attachments.is_empty(),
        "a mod needs a kit: pass --kit <file>|- and/or --attach <path>"
    );

    // Everything checkable without the store is checked first; the rest is staged, so no failure leaves a half mod.
    let for_keys = canonical_for_keys(for_keys)?;
    // (#2386) Refused: the external actor can fix a typo'd or copied key and run again.
    if !allow_missing_finding {
        let missing = missing_finding_keys(findings_root, &for_keys)?;
        anyhow::ensure!(
            missing.is_empty(),
            "no finding in the store for {} — `darkmux finding list` shows what is stored, and \
             `darkmux finding sync` replays the flow stream into it. Pass \
             --allow-missing-finding to record the mod with the link anyway.",
            missing.join(", ")
        );
    }
    let mut names: Vec<String> = Vec::new();
    for path in attachments {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| is_safe_basename(n))
            .with_context(|| {
                format!(
                    "attachment file name is not usable as a name inside the mod \
(a separator, `.`, `..` or empty): {}",
                    path.display()
                )
            })?
            .to_string();
        anyhow::ensure!(
            !names.contains(&name),
            "two attachments share the basename {name:?} — one would overwrite the other"
        );
        anyhow::ensure!(path.is_file(), "attachment is not a readable file: {}", path.display());
        names.push(name);
    }

    let key = mint_key();
    let context = finding_context(findings_root, &for_keys)?;
    let mut record = ModRecord {
        key: key.clone(),
        ts: darkmux_flow::ts_utc_now(),
        by: by.to_string(),
        r#for: for_keys.clone(),
        kit: kit.map(str::to_string),
        kit_looks_json: kit.is_some_and(kit_looks_json),
        kit_kind: kit_kind.map(str::to_string),
        attachments: names.clone(),
        site: site_of(&context),
        context,
        warnings: Vec::new(),
        mission_id: None,
        phase_id: None,
        step_id: None,
        source: None,
        source_root: None,
        gate: None,
        gate_skipped_reason: None,
        change_key: None,
        proposer: None,
        schema_version: MOD_SCHEMA_VERSION.to_string(),
        extras: serde_json::Map::new(),
    };

    stage_and_commit(root, &mut record, &|dest| {
        let mut digests = Vec::new();
        for (path, name) in attachments.iter().zip(&names) {
            // (#2451) Not `std::fs::copy`, which carries the source file's mode: the destination is created owner-only first.
            let mut src = std::fs::File::open(path)
                .with_context(|| format!("opening attachment {}", path.display()))?;
            digests.push((name.clone(), stage_attachment(&dest.join(name), &mut src)?));
        }
        Ok(digests)
    })?;
    Ok(record)
}

/// (#2451) Owner-only at creation, because the rename moves the inode. `create_new`, since `.mode()` is ignored
/// when the open does not create, so a stale crashed-stage file would keep its wider mode.
fn create_attachment_file(path: &Path) -> Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating attachment {}", path.display()))
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("creating attachment {}", path.display()))
    }
}

/// Staged, then renamed, so the record and its attachments appear together or not at all; a half copy would
/// leave a write-once record that can never complete. Why: #2265.
fn stage_and_commit(
    root: &Path,
    record: &mut ModRecord,
    write_attachments: &dyn Fn(&Path) -> Result<Vec<AttachmentDigest>>,
) -> Result<()> {
    let key = record.key.clone();
    let key = &key;
    let staging_root = root.join(STAGING_DIR);
    let staging = staging_root.join(key);
    let staged = (|| -> Result<()> {
        // Attachments first, so the last thing written is the record that makes the dir a record.
        let mut digests = Vec::new();
        if !record.attachments.is_empty() {
            let dest = staging.join("attachments");
            std::fs::create_dir_all(&dest)
                .with_context(|| format!("creating attachments dir {}", dest.display()))?;
            digests = write_attachments(&dest)?;
        }
        record.change_key = Some(change_key_from_digests(&record.r#for, record.kit.as_deref(), &digests));
        // Anything but `Created` means another mod owns the address, and these files must not attach to it.
        anyhow::ensure!(
            materialize(&staging_root, &*record)? == Materialized::Created,
            "a mod already exists at the minted key {key} — refusing to write over it"
        );
        let final_dir = record_dir_at(root, key);
        anyhow::ensure!(
            !final_dir.exists(),
            "a mod already exists at {} — refusing to write over it",
            final_dir.display()
        );
        std::fs::rename(&staging, &final_dir).with_context(|| {
            format!("moving the staged mod into {}", final_dir.display())
        })?;
        Ok(())
    })();
    if staged.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    let _ = std::fs::remove_dir(&staging_root);
    staged
}

/// One attachment as it arrived inside a runtime emission: the name it gets
/// inside the mod, and its bytes.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
pub struct InlineAttachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Inline, not a dependency; the encoder lives in the runtime (`runtime/src/tools/mod.rs`).
pub fn decode_b64(s: &str) -> Result<Vec<u8>> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for c in s.bytes() {
        if c == b'=' || c.is_ascii_whitespace() {
            continue;
        }
        let v = A
            .iter()
            .position(|a| *a == c)
            .with_context(|| format!("not base64: byte {c:?}"))? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// (#2310) Bare-path git headers, mapped like `---`/`+++`. Known gaps: a removed body line starting `-- ` reads as
/// a `---` header (#3914), and a bare path cannot be told from a top-level dir named like the source (#2375).
const RENAME_COPY_HEADERS: [&str; 4] = ["rename from ", "rename to ", "copy from ", "copy to "];

pub fn strip_kit_source_prefix(source_id: &str, kit: &str) -> String {
    strip_kit_source_prefix_under(None, source_id, kit)
}

/// (#3112) A header path under `<root>/<source>/` maps as one under `/workspace/<source>/`.
pub fn strip_kit_source_prefix_under(root: Option<&str>, source_id: &str, kit: &str) -> String {
    if source_id.is_empty() {
        return kit.to_string();
    }
    map_kit_header_paths(kit, |p: &str| -> String {
        for marker in ["a/", "b/"] {
            if let Some(rest) = p.strip_prefix(marker) {
                let mapped = crate::findings::strip_source_prefix_under(root, source_id, rest);
                return format!("{marker}{mapped}");
            }
        }
        crate::findings::strip_source_prefix_under(root, source_id, p)
    })
}

/// (#3112) `None` (or `/workspace`) leaves the kit byte-identical; body lines are never touched.
pub fn kit_in_container_coords(root: Option<&str>, kit: &str) -> String {
    match crate::findings::host_root(root) {
        Some(_) => map_kit_header_paths(kit, |p: &str| crate::findings::in_container_coords(root, p)),
        None => kit.to_string(),
    }
}

fn map_kit_header_paths(kit: &str, map_path: impl Fn(&str) -> String) -> String {
    let mut out = String::with_capacity(kit.len());
    for line in kit.split_inclusive('\n') {
        let (body, eol) = match line.strip_suffix('\n') {
            Some(b) => match b.strip_suffix('\r') {
                Some(b2) => (b2, "\r\n"),
                None => (b, "\n"),
            },
            None => (line, ""),
        };
        out.push_str(&map_header_line(body, &map_path));
        out.push_str(eol);
    }
    out
}

fn map_header_line(body: &str, map_path: &impl Fn(&str) -> String) -> String {
    if let Some(rest) = body.strip_prefix("diff --git ") {
        // A path with a space is quoted by git; a quoted one falls through unmapped, never corrupted.
        let parts: Vec<&str> = rest.split(' ').collect();
        if parts.len() == 2 {
            format!("diff --git {} {}", map_path(parts[0]), map_path(parts[1]))
        } else {
            body.to_string()
        }
    } else if let Some((marker, path)) = RENAME_COPY_HEADERS.iter().find_map(|m| body.strip_prefix(*m).map(|r| (*m, r)))
    {
        // (#2310) Rename/copy paths need the same mapping, or `git apply` refuses a kit whose halves disagree.
        format!("{marker}{}", map_path(path))
    } else if let Some(rest) = body.strip_prefix("--- ").or_else(|| body.strip_prefix("+++ ")) {
        let marker = &body[..4];
        let (path, tail) = match rest.find('\t') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        if path == "/dev/null" {
            body.to_string()
        } else {
            format!("{marker}{}{tail}", map_path(path))
        }
    } else {
        body.to_string()
    }
}

/// The runtime tool's producer of the same record; attachments arrive as bytes, not a host path. Why: #2265.
// Each part is distinct; a struct would only move the same list one line up.
#[allow(clippy::too_many_arguments)]
pub fn create_from_emission(
    root: &Path,
    findings_root: &Path,
    by: &str,
    for_keys: &[String],
    kit: &str,
    attachments: &[InlineAttachment],
    scope: crate::findings::Scope,
    source: Option<&str>,
    proposer: Option<ModProposer>,
    warnings: Vec<String>,
) -> Result<ModRecord> {
    anyhow::ensure!(!by.trim().is_empty(), "a mod needs a proposer");
    // Backstop for the runtime's own tool-boundary refusal, so neither producer writes a mod that is not a kit.
    anyhow::ensure!(!kit.trim().is_empty(), "a mod needs a kit: `kit` was empty");
    // (#2361) The host boundary: container coordinates in, repo coordinates stored.
    let kit = match source {
        Some(id) => strip_kit_source_prefix(id, kit),
        None => kit.to_string(),
    };
    let for_keys = canonical_for_keys(for_keys)?;
    // (#2386) Dropped with its reason, keeping the kit (#2265). A mod whose only key dropped is never gated or
    // delivered, but `records.gather` still carries it by `mission_id`.
    let missing = missing_finding_keys(findings_root, &for_keys)?;
    let mut warnings = warnings;
    for key in &missing {
        // (#2386) Here the usual cause is a finding recorded on another machine and never synced, not a typo.
        warnings.push(format!(
            "dropped `for` key {key:?}: no finding with that key is in this machine's store, so \
             the link would follow to nothing — `darkmux finding sync` replays the flow stream \
             into it, which is the fix when the finding was recorded on a different machine"
        ));
    }
    let for_keys: Vec<String> = for_keys.into_iter().filter(|k| !missing.contains(k)).collect();

    let mut names: Vec<String> = Vec::new();
    for a in attachments {
        anyhow::ensure!(
            is_safe_basename(&a.name),
            "attachment name is not usable inside the mod (a separator, `.`, `..` or empty): {:?}",
            a.name
        );
        anyhow::ensure!(
            !names.contains(&a.name),
            "two attachments share the name {:?} — one would overwrite the other",
            a.name
        );
        names.push(a.name.clone());
    }

    let key = mint_key();
    let context = finding_context(findings_root, &for_keys)?;
    // (#2310) A kit that is not diff-shaped never becomes a suggestion, so a warning names it on the record.
    let kit_kind = looks_like_unified_diff(&kit).then(|| "unified-diff".to_string());
    if kit_kind.is_none() {
        warnings.push(format!(
            "mod {key}'s kit does not look like a unified diff (no `@@ ` hunk header) — it will \
             render as a fenced block in the review body, never a one-click suggestion"
        ));
    }
    let mut record = ModRecord {
        key: key.clone(),
        ts: darkmux_flow::ts_utc_now(),
        by: by.to_string(),
        r#for: for_keys.clone(),
        kit: Some(kit.to_string()),
        kit_looks_json: kit_looks_json(&kit),
        kit_kind,
        attachments: names.clone(),
        site: site_of(&context),
        context,
        warnings,
        mission_id: scope.mission_id,
        phase_id: scope.phase_id,
        step_id: scope.step_id,
        source: source.map(str::to_string),
        source_root: None,
        gate: None,
        gate_skipped_reason: None,
        change_key: None,
        proposer,
        schema_version: MOD_SCHEMA_VERSION.to_string(),
        extras: serde_json::Map::new(),
    };

    stage_and_commit(root, &mut record, &|dest| {
        let mut digests = Vec::new();
        for a in attachments {
            // (#2451) Owner-only at creation, as in `create`.
            digests.push((a.name.clone(), stage_attachment(&dest.join(&a.name), &mut a.bytes.as_slice())?));
        }
        Ok(digests)
    })?;
    Ok(record)
}

pub fn load_at(root: &Path, key: &str) -> Result<Option<ModRecord>> {
    // Validated here, not at the join: `mod show '../x'` must not read outside the store.
    if !is_safe_key(key) {
        return Ok(None);
    }
    let path = record_path_at(root, key);
    if !path.exists() {
        return Ok(None);
    }
    let body =
        std::fs::read_to_string(&path).with_context(|| format!("reading mod {}", path.display()))?;
    let rec: ModRecord =
        serde_json::from_str(&body).with_context(|| format!("parsing mod {}", path.display()))?;
    // A record's key is its address: one that disagrees cannot be reached by its name, so it is not served.
    if !is_addressable(&rec, key) {
        return Ok(None);
    }
    Ok(Some(rec))
}

/// Both are checked before anything stats or opens an attachment path.
fn is_addressable(rec: &ModRecord, dir_name: &str) -> bool {
    rec.key == dir_name
        && is_safe_key(&rec.key)
        && rec.attachments.iter().all(|n| is_safe_basename(n))
}

/// Unreadable or unparseable files are skipped, the casual-reader contract the finding store gets.
pub fn load_all_at(root: &Path) -> Result<Vec<ModRecord>> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(root) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_key(&name) {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(entry.path().join("mod.json")) else {
            continue;
        };
        if let Ok(rec) = serde_json::from_str::<ModRecord>(&body) {
            if is_addressable(&rec, &name) {
                out.push(rec);
            }
        }
    }
    out.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.key.cmp(&b.key)));
    Ok(out)
}

/// Derived by scanning mods: nothing is written back onto a finding. The query is canonicalized too, so
/// `sess-a/01` and `sess-a/1` get one answer.
pub fn mods_for<'a>(all: &'a [ModRecord], finding_key: &str) -> Vec<&'a ModRecord> {
    let Some(key) = canonical_finding_key(finding_key) else {
        return Vec::new();
    };
    all.iter().filter(|m| m.r#for.contains(&key)).collect()
}

/// (#2310) The mod's own host-stamped `mission_id` first, then the copied `for` provenance (for `mod create`);
/// the second alone lost run-produced mods with an empty `for`.
pub fn names_mission(record: &ModRecord, mission: &str) -> bool {
    if record.mission_id.as_deref() == Some(mission) {
        return true;
    }
    record.context.findings.iter().any(|f| f.mission_id.as_deref() == Some(mission))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx;
    use crate::findings;
    use tempfile::TempDir;

    #[test]
    fn a_mod_from_an_emission_carries_the_dispatch_scope_and_byte_identical_attachments() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        let findings_root = tmp.path().join("findings");
        store_finding(&findings_root, "sess-a", 1, Some("m-9"));
        let bytes: Vec<u8> = (0u8..=255).collect();

        let rec = create_from_emission(
            &root,
            &findings_root,
            "coder (darkmux:qwen3.6)",
            &["sess-a/01".to_string()],
            "{\"n\": 12345678901234567890}",
            &[InlineAttachment { name: "blob.bin".into(), bytes: bytes.clone() }],
            findings::Scope {
                mission_id: Some("m-9".into()),
                phase_id: Some("p-1".into()),
                step_id: Some("step-3".into()),
            },
            None,
            None,
            vec!["a part the host could not keep".to_string()],
        )
        .unwrap();

        assert_eq!(rec.r#for, vec!["sess-a/1".to_string()], "the `for` key is canonicalized");
        assert_eq!(rec.by, "coder (darkmux:qwen3.6)");
        assert_eq!(rec.mission_id.as_deref(), Some("m-9"));
        assert_eq!(rec.phase_id.as_deref(), Some("p-1"));
        assert_eq!(rec.step_id.as_deref(), Some("step-3"));
        assert_eq!(rec.context.findings[0].mission_id.as_deref(), Some("m-9"));
        assert!(!rec.context.findings[0].missing);
        assert_eq!(
            rec.warnings,
            vec![
                "a part the host could not keep".to_string(),
                format!(
                    "mod {}'s kit does not look like a unified diff (no `@@ ` hunk header) — it will \
                     render as a fenced block in the review body, never a one-click suggestion",
                    rec.key
                ),
            ],
            "what the host could not keep rides ON the record, not only on stderr, and the host's \
             OWN kit-shape observation joins it rather than replacing it"
        );

        let stored = load_at(&root, &rec.key).unwrap().expect("the mod is readable");
        assert_eq!(
            stored.kit.as_deref(),
            Some("{\"n\": 12345678901234567890}"),
            "the kit is byte-exact: never parsed, never re-serialized"
        );
        assert_eq!(stored.attachments, vec!["blob.bin".to_string()]);
        assert_eq!(
            std::fs::read(attachments_dir_at(&root, &rec.key).join("blob.bin")).unwrap(),
            bytes,
            "the attachment's bytes survive the round trip"
        );
        assert!(!root.join(STAGING_DIR).exists(), "nothing is left staged");
    }

    #[test]
    fn looks_like_unified_diff_counts_a_hunk_with_no_file_headers() {
        let hunk_only = "@@ -1,2 +1,2 @@\n-old\n+new\n";
        assert!(looks_like_unified_diff(hunk_only), "{hunk_only:?}");

        let headers_only = "--- a/f.rs\n+++ b/f.rs\n";
        assert!(!looks_like_unified_diff(headers_only), "{headers_only:?}");
    }

    #[test]
    fn looks_like_unified_diff_rejects_plain_prose_and_json() {
        for not_a_diff in [
            "just replace this one line with that one line",
            "{\"n\": 1}",
        ] {
            assert!(!looks_like_unified_diff(not_a_diff), "{not_a_diff:?}");
        }
    }

    #[test]
    fn looks_like_unified_diff_still_counts_a_kit_with_full_headers() {
        let real = "--- a/f.rs\n+++ b/f.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n";
        assert!(looks_like_unified_diff(real), "{real:?}");
    }

    #[test]
    fn an_emission_diff_shaped_kit_is_detected_as_unified_diff() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        let findings_root = tmp.path().join("findings");
        store_finding(&findings_root, "sess-b", 1, None);

        let diff_kit = "--- a/f.rs\n+++ b/f.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n";
        let rec = create_from_emission(
            &root,
            &findings_root,
            "reviewer (darkmux:qwen3.6)",
            &["sess-b/1".to_string()],
            diff_kit,
            &[],
            findings::Scope::default(),
            None,
            None,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(rec.kit_kind.as_deref(), Some("unified-diff"), "{rec:?}");
        assert!(
            rec.warnings.is_empty(),
            "a detected unified-diff kit gets no shape warning: {:?}",
            rec.warnings
        );

        let plain = create_from_emission(
            &root,
            &findings_root,
            "reviewer (darkmux:qwen3.6)",
            &["sess-b/1".to_string()],
            "did you consider using the existing helper at src/util.rs instead?",
            &[],
            findings::Scope::default(),
            None,
            None,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(plain.kit_kind, None, "{plain:?}");
        assert!(
            plain.warnings.iter().any(|w| w.contains(&plain.key) && w.contains("unified diff")),
            "a non-diff kit gets a shape warning naming the mod: {:?}",
            plain.warnings
        );
    }

    #[test]
    fn an_emission_mod_refuses_an_empty_kit_a_colliding_or_unsafe_attachment_name() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        let findings_root = tmp.path().join("findings");
        let one = |name: &str| InlineAttachment { name: name.into(), bytes: vec![1] };
        let cases: Vec<(&str, Vec<InlineAttachment>)> = vec![
            ("", vec![]),
            ("k", vec![one("a.txt"), one("a.txt")]),
            ("k", vec![one("../escape")]),
            ("k", vec![one("")]),
        ];
        for (kit, attachments) in cases {
            let err = create_from_emission(
                &root,
                &findings_root,
                "coder (m)",
                &[],
                kit,
                &attachments,
                findings::Scope::default(),
                None,
                None,
                Vec::new(),
            )
            .expect_err("refused");
            let _ = err;
        }
        assert!(
            load_all_at(&root).unwrap().is_empty(),
            "a refused mod writes nothing at all"
        );
    }

    #[test]
    fn base64_round_trips_every_byte_and_every_length() {
        for n in 0..=32usize {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 7 + 3) as u8).collect();
            let encoded = {
                // the runtime's encoder, mirrored here so the two agree
                const A: &[u8; 64] =
                    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
                let mut out = String::new();
                for chunk in bytes.chunks(3) {
                    let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
                    let v = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
                    out.push(A[(v >> 18) as usize & 63] as char);
                    out.push(A[(v >> 12) as usize & 63] as char);
                    out.push(if chunk.len() > 1 { A[(v >> 6) as usize & 63] as char } else { '=' });
                    out.push(if chunk.len() > 2 { A[v as usize & 63] as char } else { '=' });
                }
                out
            };
            assert_eq!(decode_b64(&encoded).unwrap(), bytes, "length {n}");
        }
        assert!(decode_b64("not base64!").is_err());
    }

    fn store_finding(root: &Path, dispatch: &str, seq: u64, mission: Option<&str>) {
        let rec = findings::build_record(
            dispatch,
            seq,
            "2026-09-03T01:00:00Z".to_string(),
            "create_finding",
            findings::Proposer {
                handle: "crawler".into(),
                model: "darkmux:qwen3.6".into(),
                machine_id: Some("studio".into()),
            },
            findings::Scope {
                mission_id: mission.map(String::from),
                phase_id: None,
                step_id: None,
            },
            Some(ctx(serde_json::json!({"rule": "unnamed-predicate", "unit": "u1"}))),
            serde_json::json!({"file": "a.ts", "line": 4}),
        );
        findings::materialize(root, &rec).unwrap();
    }

    #[test]
    fn a_kit_written_in_container_paths_is_mapped_to_repo_relative_headers() {
        let kit = "diff --git a/app/src/auth.ts b/app/src/auth.ts\n\
                   --- a/app/src/auth.ts\n\
                   +++ b/app/src/auth.ts\n\
                   @@ -3,1 +3,1 @@\n\
                   -  if ((user.role === \"admin\"))\n\
                   +  if (isAdmin(user))\n";
        let mapped = strip_kit_source_prefix("app", kit);
        assert!(mapped.contains("diff --git a/src/auth.ts b/src/auth.ts"), "{mapped}");
        assert!(mapped.contains("--- a/src/auth.ts"), "{mapped}");
        assert!(mapped.contains("+++ b/src/auth.ts"), "{mapped}");
        assert!(mapped.contains("-  if ((user.role === \"admin\"))"), "{mapped}");
        assert!(mapped.contains("+  if (isAdmin(user))"), "{mapped}");
        assert!(!mapped.contains("app/src/auth.ts"), "no container path survives: {mapped}");
    }

    #[test]
    fn kit_mapping_handles_the_absolute_form_dev_null_and_is_idempotent() {
        let abs = "--- /workspace/app/src/auth.ts\n+++ /workspace/app/src/auth.ts\n";
        assert_eq!(strip_kit_source_prefix("app", abs), "--- src/auth.ts\n+++ src/auth.ts\n");

        let new_file = "--- /dev/null\n+++ b/app/src/new.ts\n";
        assert_eq!(strip_kit_source_prefix("app", new_file), "--- /dev/null\n+++ b/src/new.ts\n");

        let already = "--- a/src/auth.ts\n+++ b/src/auth.ts\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(strip_kit_source_prefix("app", already), already);
        assert_eq!(
            strip_kit_source_prefix("app", &strip_kit_source_prefix("app", new_file)),
            strip_kit_source_prefix("app", new_file),
            "mapping is idempotent"
        );
        let container = "--- a/app/src/auth.ts\n";
        assert_eq!(strip_kit_source_prefix("", container), container);
    }

    #[test]
    fn a_rename_kit_maps_its_rename_headers_not_only_its_diff_git_line() {
        let kit = "diff --git a/app/src/old.ts b/app/src/new.ts\n\
                   similarity index 96%\n\
                   rename from app/src/old.ts\n\
                   rename to app/src/new.ts\n\
                   --- a/app/src/old.ts\n\
                   +++ b/app/src/new.ts\n\
                   @@ -1 +1 @@\n\
                   -const a = 1;\n\
                   +const a = 2;\n";
        let mapped = strip_kit_source_prefix("app", kit);
        assert!(mapped.contains("rename from src/old.ts"), "{mapped}");
        assert!(mapped.contains("rename to src/new.ts"), "{mapped}");
        assert!(!mapped.contains("app/src/"), "no container path survives anywhere in the kit: {mapped}");
        assert!(mapped.contains("similarity index 96%"), "{mapped}");
    }

    #[test]
    fn a_copy_kit_maps_its_copy_headers() {
        let kit = "copy from app/src/a.ts\ncopy to app/src/b.ts\n";
        assert_eq!(strip_kit_source_prefix("app", kit), "copy from src/a.ts\ncopy to src/b.ts\n");
    }

    #[test]
    fn the_bare_path_branch_cannot_tell_container_coords_from_a_top_level_dir_of_the_same_name() {
        assert_eq!(strip_kit_source_prefix("app", "rename from app/x.ts\n"), "rename from x.ts\n");
        let host = "--- /Users/op/tree/app/src/a.ts\n+++ /Users/op/tree/app/src/a.ts\n@@ -1 +1 @@\n-/Users/op/tree/app/x\n+y\n";
        let docker = "--- /workspace/app/src/a.ts\n+++ /workspace/app/src/a.ts\n@@ -1 +1 @@\n-/Users/op/tree/app/x\n+y\n";
        assert_eq!(strip_kit_source_prefix_under(Some("/Users/op/tree"), "app", host), strip_kit_source_prefix("app", docker));
        assert_eq!(kit_in_container_coords(Some("/Users/op/tree"), host), docker);
        assert_eq!(kit_in_container_coords(None, host), host);
        let dotted = "diff --git a/./app/src/a.ts b/./app/src/a.ts\n--- a/./app/src/a.ts\n+++ b/./app/src/a.ts\n@@ -1 +1 @@\n-./app/x\n+y\n";
        let plain = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-./app/x\n+y\n";
        assert_eq!(strip_kit_source_prefix_under(Some("/Users/op/tree"), "app", dotted), plain);
        assert_eq!(strip_kit_source_prefix("app", dotted), plain);
        assert_eq!(strip_kit_source_prefix("app", "--- ./app/x.ts\n"), "--- x.ts\n");
        // Indistinguishable, so it is over-stripped: a known limitation, not desired behavior (#2375).
        assert_eq!(
            strip_kit_source_prefix("app", "--- app/x.ts\n"),
            "--- x.ts\n",
            "the bare branch over-strips a repo-relative path under a top-level dir named like the source id"
        );
        let once = strip_kit_source_prefix("app", "--- app/app/x.ts\n");
        assert_eq!(once, "--- app/x.ts\n");
        assert_eq!(strip_kit_source_prefix("app", &once), "--- x.ts\n", "a second pass strips again");
    }

    #[test]
    fn a_mod_from_an_emission_stores_the_mapped_kit_and_names_its_source() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        let findings_root = tmp.path().join("findings");
        store_finding(&findings_root, "sess-c", 1, None);
        let kit = "--- a/app/src/auth.ts\n+++ b/app/src/auth.ts\n@@ -1 +1 @@\n-a\n+b\n";
        let rec = create_from_emission(
            &root,
            &findings_root,
            "coder (m)",
            &["sess-c/1".to_string()],
            kit,
            &[],
            findings::Scope::default(),
            Some("app"),
            None,
            Vec::new(),
        )
        .unwrap();
        assert_eq!(rec.kit.as_deref(), Some("--- a/src/auth.ts\n+++ b/src/auth.ts\n@@ -1 +1 @@\n-a\n+b\n"));
        assert_eq!(rec.source.as_deref(), Some("app"));
        assert_eq!(rec.kit_kind.as_deref(), Some("unified-diff"), "still detected as a diff: {rec:?}");
    }

    #[test]
    fn minted_keys_are_unique_and_path_safe() {
        let a = mint_key();
        let b = mint_key();
        assert_ne!(a, b, "a key is minted per mod, never derived — two calls, two keys");
        for k in [&a, &b] {
            assert!(k.starts_with("mod-"), "got {k}");
            assert!(is_safe_key(k), "a minted key must be a safe path segment: {k}");
        }
    }

    #[test]
    fn is_safe_key_refuses_anything_that_could_escape_the_store() {
        assert!(is_safe_key("mod-1-abcdef"));
        for bad in ["", ".", "..", "../escape", "a/b", "a\\b", ".hidden"] {
            assert!(!is_safe_key(bad), "must be refused: {bad:?}");
        }
    }

    #[test]
    fn a_kit_is_stored_byte_exact_and_is_never_parsed() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");

        // Two shapes a JSON round trip destroys, plus the exact whitespace.
        let hostile = "{\n  \"a\": 1,\n  \"a\": 2,\n  \"big\": 12345678901234567890123\n}\n";
        let rec = create(&mods, &finds, "kain", &[], Some(hostile), &[], None, false).unwrap();
        assert_eq!(rec.kit.as_deref(), Some(hostile), "the kit is the bytes that came in");
        assert!(rec.kit_looks_json, "a reader HINT — not a parse, and not a promise");
        let back = load_at(&mods, &rec.key).unwrap().unwrap();
        assert_eq!(back.kit.as_deref(), Some(hostile), "byte-exact through disk too");

        let prose = "rename the predicate, then add a test\n";
        let rec = create(&mods, &finds, "kain", &[], Some(prose), &[], None, false).unwrap();
        assert_eq!(rec.kit.as_deref(), Some(prose));
        assert!(!rec.kit_looks_json);

        let rec = create(&mods, &finds, "kain", &[], Some("null"), &[], None, false).unwrap();
        assert_eq!(rec.kit.as_deref(), Some("null"));
        let raw = std::fs::read_to_string(record_path_at(&mods, &rec.key)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(v["kit"], "null", "stored as a STRING, so `null` is text: {raw}");
    }

    #[test]
    fn create_mints_a_new_key_every_call_so_two_mods_for_one_finding_both_survive() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));
        let for_keys = vec!["sess-a/1".to_string()];

        let one = create(&mods, &finds, "sonnet", &for_keys, Some("change the code"), &[], None, false).unwrap();
        let two = create(&mods, &finds, "kain", &for_keys, Some("add a comment"), &[], None, false).unwrap();

        assert_ne!(one.key, two.key, "the second must NOT overwrite the first");
        assert!(record_path_at(&mods, &one.key).exists());
        assert!(record_path_at(&mods, &two.key).exists());
        assert_eq!(load_all_at(&mods).unwrap().len(), 2, "both records survive");
    }

    #[test]
    fn create_copies_each_stored_findings_provenance() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));

        let rec = create(
            &mods,
            &finds,
            "sonnet",
            &["sess-a/1".to_string()],
            Some("kit"),
            &[],
            None,
            false,
        )
        .unwrap();

        assert_eq!(rec.r#for, vec!["sess-a/1"]);
        let stored = &rec.context.findings[0];
        assert_eq!(stored.key, "sess-a/1");
        assert!(!stored.missing);
        assert_eq!(stored.mission_id.as_deref(), Some("crawl-1"));
        assert_eq!(stored.emitted, Some(serde_json::json!({"file": "a.ts", "line": 4})));
        assert_eq!(
            stored.context,
            Some(ctx(serde_json::json!({"rule": "unnamed-predicate", "unit": "u1"})))
        );

        let back = load_at(&mods, &rec.key).unwrap().expect("round trips");
        assert_eq!(back.context, rec.context);
        assert_eq!(back.by, "sonnet");
        assert_eq!(back.schema_version, MOD_SCHEMA_VERSION);
    }

    #[test]
    fn create_refuses_a_for_key_with_no_stored_finding() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));

        let err = create(
            &mods,
            &finds,
            "sonnet",
            &["sess-a/1".to_string(), "sess-z/9".to_string()],
            Some("kit"),
            &[],
            None,
            false,
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("sess-z/9"), "the refusal names the dangling key: {msg}");
        assert!(!msg.contains("sess-a/1"), "and only that one: {msg}");
        assert!(msg.contains("--allow-missing-finding"), "and names the escape hatch: {msg}");
        assert!(load_all_at(&mods).unwrap().is_empty(), "nothing was written");
    }

    #[test]
    fn create_records_a_missing_for_key_when_the_operator_allows_it() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");

        let rec = create(
            &mods,
            &finds,
            "sonnet",
            &["sess-z/9".to_string()],
            Some("kit"),
            &[],
            None,
            true,
        )
        .unwrap();
        assert_eq!(rec.r#for, vec!["sess-z/9"]);
        let absent = &rec.context.findings[0];
        assert!(absent.missing, "recorded as missing, which is what the operator asked for");
        assert!(absent.emitted.is_none());
    }

    #[test]
    fn create_from_emission_drops_a_missing_for_key_and_keeps_the_kit() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));

        let rec = create_from_emission(
            &mods,
            &finds,
            "reviewer (qwen)",
            &["sess-a/1".to_string(), "sess-abc/1".to_string()],
            "the whole change",
            &[],
            crate::findings::Scope::default(),
            None,
            None,
            Vec::new(),
        )
        .unwrap();

        assert_eq!(rec.r#for, vec!["sess-a/1"], "the dangling link is gone");
        assert_eq!(rec.kit.as_deref(), Some("the whole change"), "the kit is NOT discarded");
        assert_eq!(rec.context.findings.len(), 1);
        assert!(!rec.context.findings[0].missing, "and no `missing: true` is written at all");
        assert!(
            rec.warnings.iter().any(|w| w.contains("sess-abc/1")),
            "the reason rides the record: {:?}",
            rec.warnings
        );
        assert!(
            rec.warnings.iter().any(|w| w.contains("darkmux finding sync")),
            "must name the cross-machine fix: {:?}",
            rec.warnings
        );
    }

    #[test]
    fn a_schema_version_1_record_still_reads_with_every_added_field_absent() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let key = "sess-old-01";
        std::fs::create_dir_all(mods.join(key)).unwrap();
        // Written by hand: a fixture built from today's struct would carry today's fields and prove nothing.
        std::fs::write(
            mods.join(key).join("mod.json"),
            r#"{
              "key": "sess-old-01",
              "ts": "2026-08-01T00:00:00Z",
              "by": "sonnet",
              "for": ["sess-a/1"],
              "kit": "--- a/x\n+++ b/x\n",
              "kit_looks_json": false,
              "attachments": [],
              "context": { "findings": [] },
              "schema_version": "1"
            }"#,
        )
        .unwrap();

        let back = load_at(&mods, key).unwrap().expect("a schema `1` record still loads");
        assert_eq!(back.schema_version, "1", "the record keeps the version it was written at");
        assert_eq!(back.by, "sonnet");
        assert_eq!(back.r#for, vec!["sess-a/1"]);
        assert!(back.kit_kind.is_none(), "no hint");
        assert!(back.source.is_none(), "already in repo coordinates");
        assert!(back.gate.is_none(), "never gated");
        assert!(back.gate_skipped_reason.is_none(), "and no skip was recorded either");
        assert!(back.mission_id.is_none() && back.phase_id.is_none() && back.step_id.is_none());
        assert!(back.extras.is_empty(), "nothing in the `1` shape is unknown to this reader");
    }

    #[test]
    fn a_future_schema_record_reads_and_keeps_its_unknown_fields() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let key = "sess-new-01";
        std::fs::create_dir_all(mods.join(key)).unwrap();
        std::fs::write(
            mods.join(key).join("mod.json"),
            r#"{
              "key": "sess-new-01",
              "ts": "2026-09-05T00:00:00Z",
              "by": "sonnet",
              "for": [],
              "kit": "x",
              "kit_looks_json": false,
              "attachments": [],
              "context": { "findings": [] },
              "a_field_from_schema_3": { "n": 1 },
              "schema_version": "3"
            }"#,
        )
        .unwrap();

        let back = load_at(&mods, key).unwrap().expect("a newer record still loads");
        assert_eq!(back.schema_version, "3");
        assert_eq!(back.extras.get("a_field_from_schema_3"), Some(&serde_json::json!({ "n": 1 })));
    }

    #[test]
    fn create_copies_attachments_byte_for_byte_and_refuses_a_colliding_basename() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("a")).unwrap();
        std::fs::create_dir_all(src.join("b")).unwrap();
        std::fs::write(src.join("a/patch.diff"), b"--- a\n+++ b\n").unwrap();
        std::fs::write(src.join("b/shot.png"), [0x89u8, 0x50, 0x4e, 0x47]).unwrap();

        let rec = create(
            &mods,
            &finds,
            "kain",
            &[],
            None,
            &[src.join("a/patch.diff"), src.join("b/shot.png")],
            None,
            false,
        )
        .unwrap();
        assert_eq!(rec.attachments, vec!["patch.diff", "shot.png"]);
        assert!(rec.kit.is_none(), "attachments alone are a kit; no kit text was given");
        let dest = attachments_dir_at(&mods, &rec.key);
        assert_eq!(std::fs::read(dest.join("patch.diff")).unwrap(), b"--- a\n+++ b\n");
        assert_eq!(std::fs::read(dest.join("shot.png")).unwrap(), [0x89u8, 0x50, 0x4e, 0x47]);

        std::fs::write(src.join("b/patch.diff"), b"other").unwrap();
        let err = create(
            &mods,
            &finds,
            "kain",
            &[],
            None,
            &[src.join("a/patch.diff"), src.join("b/patch.diff")],
            None,
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("patch.diff"), "the error names it: {err:#}");
    }

    #[test]
    fn a_failed_attachment_copy_leaves_no_record_behind() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("ok.diff"), b"--- a\n").unwrap();
        let unreadable = src.join("unreadable.bin");
        std::fs::write(&unreadable, b"secret").unwrap();
        // Readable enough to pass the is-a-file check, unreadable at copy time.
        std::fs::set_permissions(&unreadable, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();

        let err = create(
            &mods,
            &finds,
            "kain",
            &[],
            Some("kit"),
            &[src.join("ok.diff"), unreadable.clone()],
            None,
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("unreadable.bin"), "the error names it: {err:#}");

        assert!(load_all_at(&mods).unwrap().is_empty(), "no half-written mod is visible");
        let leftovers: Vec<String> = std::fs::read_dir(&mods)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "the store is untouched, got: {leftovers:?}");

        std::fs::set_permissions(&unreadable, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
    }

    #[test]
    fn create_canonicalizes_for_keys_and_refuses_one_that_cannot_address_a_finding() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));

        let rec = create(&mods, &finds, "kain", &["sess-a/01".into()], Some("k"), &[], None, false).unwrap();
        assert_eq!(rec.r#for, vec!["sess-a/1"], "stored in canonical form");
        assert_eq!(rec.context.findings[0].key, "sess-a/1");
        assert!(!rec.context.findings[0].missing, "it resolved to the real finding");

        let all = load_all_at(&mods).unwrap();
        assert_eq!(mods_for(&all, "sess-a/1").len(), 1, "the derived view finds it");
        assert_eq!(
            mods_for(&all, "sess-a/01").len(),
            1,
            "a non-canonical QUERY finds the mod stored under the canonical key"
        );
        assert_eq!(mods_for(&all, "sess-a/2").len(), 0, "a different finding is still different");
        assert_eq!(
            mods_for(&all, "no-slash").len(),
            0,
            "a query that can address no finding matches nothing"
        );

        for bad in ["no-slash", "sess-a/notanumber", "../x/1", "/1"] {
            let err = create(&mods, &finds, "kain", &[bad.to_string()], Some("k"), &[], None, false).unwrap_err();
            assert!(
                format!("{err:#}").contains("finding key"),
                "the error names the shape for {bad:?}: {err:#}"
            );
        }
    }

    #[test]
    fn an_attachment_may_be_a_dotfile_but_never_a_traversal_name() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        let src = tmp.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join(".env.example"), b"KEY=value\n").unwrap();

        let rec = create(&mods, &finds, "kain", &[], None, &[src.join(".env.example")], None, false).unwrap();
        assert_eq!(rec.attachments, vec![".env.example"]);
        assert_eq!(
            std::fs::read(attachments_dir_at(&mods, &rec.key).join(".env.example")).unwrap(),
            b"KEY=value\n"
        );

        assert!(is_safe_basename(".env.example"));
        for bad in [".", "..", "a/b", "a\\b", ""] {
            assert!(!is_safe_basename(bad), "must be refused: {bad:?}");
        }
    }

    #[test]
    fn a_record_whose_key_disagrees_with_its_directory_is_skipped() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        let good = create(&mods, &finds, "kain", &[], Some("k"), &[], None, false).unwrap();

        std::fs::create_dir_all(mods.join("mod-liar")).unwrap();
        std::fs::write(
            mods.join("mod-liar/mod.json"),
            serde_json::to_string(&serde_json::json!({
                "key": good.key, "ts": "2026-09-03T09:00:00Z", "by": "x", "for": [],
                "kit": "k", "kit_looks_json": false, "attachments": [],
                "context": {"findings": []}, "schema_version": "1",
            }))
            .unwrap(),
        )
        .unwrap();

        let keys: Vec<String> = load_all_at(&mods).unwrap().into_iter().map(|m| m.key).collect();
        assert_eq!(keys, vec![good.key.clone()], "the impostor is skipped, not served twice");
        assert!(
            load_at(&mods, "mod-liar").unwrap().is_none(),
            "a record that does not own its directory does not resolve there"
        );
    }

    #[test]
    fn create_refuses_a_mod_with_neither_instructions_nor_data() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        assert!(create(&mods, &finds, "kain", &[], None, &[], None, false).is_err());
        assert!(create(&mods, &finds, "  ", &[], Some("kit"), &[], None, false).is_err(), "a mod names its proposer");
        assert!(!mods.exists(), "a refusal writes nothing at all");
    }

    #[test]
    fn materialize_writes_once_and_refuses_a_key_that_could_escape_the_store() {
        let tmp = TempDir::new().unwrap();
        let mut rec = ModRecord {
            key: mint_key(),
            ts: "2026-09-03T01:00:00Z".into(),
            by: "kain".into(),
            r#for: vec![],
            kit: Some("k".into()),
            kit_looks_json: false,
            kit_kind: None,
            attachments: vec![],
            context: ModContext::default(),
            warnings: Vec::new(),
            mission_id: None,
            phase_id: None,
            step_id: None,
            source: None,
            source_root: None,
            gate: None,
            gate_skipped_reason: None,
            change_key: None,
            proposer: None,
            site: None,
            schema_version: MOD_SCHEMA_VERSION.into(),
            extras: serde_json::Map::new(),
        };
        assert_eq!(materialize(tmp.path(), &rec).unwrap(), Materialized::Created);
        let path = record_path_at(tmp.path(), &rec.key);
        std::fs::write(&path, "{\"key\":\"sentinel\"}").unwrap();
        assert_eq!(materialize(tmp.path(), &rec).unwrap(), Materialized::AlreadyPresent);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"key\":\"sentinel\"}");

        for bad in ["../escape", "a/b", ".hidden", ""] {
            rec.key = bad.to_string();
            assert!(materialize(tmp.path(), &rec).is_err(), "must be refused: {bad:?}");
        }
    }

    fn a_gateable_mod(key: &str) -> ModRecord {
        ModRecord {
            key: key.to_string(),
            ts: "2026-09-05T00:00:00Z".into(),
            by: "coder".into(),
            r#for: vec![],
            kit: Some("k".into()),
            kit_looks_json: false,
            kit_kind: None,
            attachments: vec![],
            context: ModContext::default(),
            warnings: Vec::new(),
            mission_id: None,
            phase_id: None,
            step_id: None,
            source: None,
            source_root: None,
            gate: None,
            gate_skipped_reason: None,
            change_key: None,
            proposer: None,
            site: None,
            schema_version: MOD_SCHEMA_VERSION.into(),
            extras: serde_json::Map::new(),
        }
    }

    #[test]
    fn record_gate_writes_the_outcome_onto_an_existing_mod() {
        let tmp = TempDir::new().unwrap();
        materialize(tmp.path(), &a_gateable_mod("mod-g1")).unwrap();

        let res = record_gate(
            tmp.path(),
            "mod-g1",
            Some(GateOutcome { passed: true, command: "cargo test".into(), exit_code: Some(0), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();
        assert_eq!(res, Materialized::Created);

        let rec = load_at(tmp.path(), "mod-g1").unwrap().unwrap();
        assert!(rec.gate.as_ref().unwrap().passed);
        assert_eq!(rec.gate.as_ref().unwrap().command, "cargo test");
        assert!(rec.gate_skipped_reason.is_none());
    }

    #[test]
    fn record_gate_a_second_write_is_a_no_op_reporting_already_present() {
        let tmp = TempDir::new().unwrap();
        materialize(tmp.path(), &a_gateable_mod("mod-g2")).unwrap();

        record_gate(
            tmp.path(),
            "mod-g2",
            Some(GateOutcome { passed: true, command: "first".into(), exit_code: Some(0), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();

        let second = record_gate(
            tmp.path(),
            "mod-g2",
            Some(GateOutcome { passed: false, command: "second".into(), exit_code: Some(1), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();
        assert_eq!(second, Materialized::AlreadyPresent, "a gated mod must never be re-gated");

        let rec = load_at(tmp.path(), "mod-g2").unwrap().unwrap();
        assert_eq!(rec.gate.as_ref().unwrap().command, "first", "the FIRST gate result survives, never overwritten");
    }

    #[test]
    fn record_gate_a_skip_is_also_write_once() {
        let tmp = TempDir::new().unwrap();
        materialize(tmp.path(), &a_gateable_mod("mod-g3")).unwrap();

        record_gate(tmp.path(), "mod-g3", None, Some("no test_command configured")).unwrap();
        let second = record_gate(
            tmp.path(),
            "mod-g3",
            Some(GateOutcome { passed: true, command: "late".into(), exit_code: Some(0), applied: Some(true), reason: None }),
            None,
        )
        .unwrap();
        assert_eq!(second, Materialized::AlreadyPresent);

        let rec = load_at(tmp.path(), "mod-g3").unwrap().unwrap();
        assert!(rec.gate.is_none(), "the original skip must survive: {rec:?}");
        assert_eq!(rec.gate_skipped_reason.as_deref(), Some("no test_command configured"));
    }

    fn gate_pass() -> Option<GateOutcome> {
        Some(GateOutcome {
            passed: true,
            command: "cargo check".into(),
            exit_code: Some(0),
            applied: Some(true),
            reason: None,
        })
    }

    #[test]
    fn record_gate_crash_before_commit_keeps_previous_record() {
        let tmp = TempDir::new().unwrap();
        materialize(tmp.path(), &a_gateable_mod("mod-crash")).unwrap();
        let path = record_path_at(tmp.path(), "mod-crash");
        let before = std::fs::read(&path).unwrap();
        let err = record_gate_with(tmp.path(), "mod-crash", gate_pass(), None, (Some("src"), None), || {
            anyhow::bail!("injected crash")
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("injected crash"), "{err:#}");
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["mod.json".to_string()]);
        record_gate_with_source(tmp.path(), "mod-crash", gate_pass(), None, Some("src")).unwrap();
        let rec = load_at(tmp.path(), "mod-crash").unwrap().unwrap();
        assert!(rec.gate.unwrap().passed);
    }

    #[test]
    fn a_gated_record_keeps_its_source_root_and_reads_its_kit_through_it() {
        let tmp = TempDir::new().unwrap();
        let mut m = a_gateable_mod("mod-root");
        m.kit = Some("--- /Users/op/tree/src/x.ts\n+++ /Users/op/tree/src/x.ts\n".into());
        materialize(tmp.path(), &m).unwrap();
        record_gate_with_source_root(tmp.path(), "mod-root", gate_pass(), None, Some("src"), Some("/Users/op/tree")).unwrap();
        let rec = load_at(tmp.path(), "mod-root").unwrap().unwrap();
        assert_eq!(rec.source_root.as_deref(), Some("/Users/op/tree"));
        assert_eq!(kit_in_repo_coords(&rec).as_deref(), Some("--- x.ts\n+++ x.ts\n"));
        let mut docker = a_gateable_mod("mod-ws");
        docker.kit = Some("--- /workspace/src/x.ts\n+++ /workspace/src/x.ts\n".into());
        materialize(tmp.path(), &docker).unwrap();
        record_gate_with_source(tmp.path(), "mod-ws", gate_pass(), None, Some("src")).unwrap();
        let rec = load_at(tmp.path(), "mod-ws").unwrap().unwrap();
        assert_eq!(rec.source_root, None, "a container's gate records no root");
        assert_eq!(kit_in_repo_coords(&rec).as_deref(), Some("--- x.ts\n+++ x.ts\n"));
    }

    #[cfg(unix)]
    #[test]
    fn record_gate_replaces_inode_and_stays_owner_only() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let tmp = TempDir::new().unwrap();
        materialize(tmp.path(), &a_gateable_mod("mod-ino")).unwrap();
        let path = record_path_at(tmp.path(), "mod-ino");
        let ino = std::fs::metadata(&path).unwrap().ino();
        record_gate_with_source(tmp.path(), "mod-ino", gate_pass(), None, Some("src")).unwrap();
        let meta = std::fs::metadata(&path).unwrap();
        assert_ne!(meta.ino(), ino, "rewrite must replace the file, not truncate it");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn load_all_at_sorts_by_ts_and_skips_what_it_cannot_read() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        assert!(load_all_at(&root).unwrap().is_empty(), "an absent store is empty, not an error");

        let mk = |key: &str, ts: &str| ModRecord {
            key: key.into(),
            ts: ts.into(),
            by: "kain".into(),
            r#for: vec![],
            kit: Some("k".into()),
            kit_looks_json: false,
            kit_kind: None,
            attachments: vec![],
            context: ModContext::default(),
            warnings: Vec::new(),
            mission_id: None,
            phase_id: None,
            step_id: None,
            source: None,
            source_root: None,
            gate: None,
            gate_skipped_reason: None,
            change_key: None,
            proposer: None,
            site: None,
            schema_version: MOD_SCHEMA_VERSION.into(),
            extras: serde_json::Map::new(),
        };
        materialize(&root, &mk("mod-c", "2026-09-03T03:00:00Z")).unwrap();
        materialize(&root, &mk("mod-a", "2026-09-03T01:00:00Z")).unwrap();
        materialize(&root, &mk("mod-b", "2026-09-03T02:00:00Z")).unwrap();
        std::fs::create_dir_all(root.join("mod-x")).unwrap();
        std::fs::write(root.join("mod-x/mod.json"), "{ not json").unwrap();

        let keys: Vec<String> = load_all_at(&root).unwrap().into_iter().map(|m| m.key).collect();
        assert_eq!(keys, vec!["mod-a", "mod-b", "mod-c"], "ts-ascending");

        assert!(load_at(&root, "../mod-a").unwrap().is_none());
        assert!(load_at(&root, "mod-nope").unwrap().is_none());
    }

    #[test]
    fn the_view_from_a_finding_to_its_mods_is_derived_by_scanning_mods() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));
        store_finding(&finds, "sess-b", 2, Some("crawl-2"));

        let a1 = create(&mods, &finds, "sonnet", &["sess-a/1".into()], Some("x"), &[], None, false).unwrap();
        let a2 = create(&mods, &finds, "kain", &["sess-a/1".into()], Some("y"), &[], None, false).unwrap();
        let b = create(&mods, &finds, "kain", &["sess-b/2".into()], Some("z"), &[], None, false).unwrap();
        let none = create(&mods, &finds, "kain", &[], Some("standalone"), &[], None, false).unwrap();

        let all = load_all_at(&mods).unwrap();
        let keys: Vec<&str> = mods_for(&all, "sess-a/1").iter().map(|m| m.key.as_str()).collect();
        assert_eq!(keys.len(), 2, "one observation can attract competing changes");
        assert!(keys.contains(&a1.key.as_str()) && keys.contains(&a2.key.as_str()));
        assert!(mods_for(&all, "sess-c/9").is_empty());

        let by_mission = |m: &str| -> Vec<String> {
            all.iter().filter(|r| names_mission(r, m)).map(|r| r.key.clone()).collect()
        };
        assert_eq!(by_mission("crawl-2"), vec![b.key.clone()]);
        assert_eq!(by_mission("crawl-1").len(), 2);
        assert!(by_mission("no-such-mission").is_empty());
        assert!(
            !by_mission("crawl-1").contains(&none.key),
            "a mod naming no finding belongs to no mission"
        );
    }

    #[test]
    fn a_mod_created_under_a_mission_names_it_even_with_an_empty_for_list() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("mods");
        let findings_root = tmp.path().join("findings");

        let rec = create_from_emission(
            &root,
            &findings_root,
            "coder (darkmux:qwen3.6)",
            &[],
            "the patch text",
            &[],
            findings::Scope {
                mission_id: Some("review-7".into()),
                phase_id: Some("p-1".into()),
                step_id: Some("step-3".into()),
            },
            None,
            None,
            Vec::new(),
        )
        .unwrap();

        assert!(rec.context.findings.is_empty(), "the fixture's premise: nothing to read provenance from");
        assert!(names_mission(&rec, "review-7"), "the run that made it is the run that gathers it");
        assert!(!names_mission(&rec, "review-8"), "and only that run");
    }

    /// Without this test, deleting the second half of `names_mission` leaves the test above green.
    #[test]
    fn a_mod_with_no_mission_of_its_own_is_still_found_through_its_findings() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, Some("crawl-1"));

        let rec = create(&mods, &finds, "kain", &["sess-a/1".into()], Some("p"), &[], None, false).unwrap();
        assert!(rec.mission_id.is_none(), "the fixture's premise: an external actor stamps no mission");
        assert!(names_mission(&rec, "crawl-1"), "the copied finding provenance still answers");
    }

    const PINNED_KIT: &str = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n";

    fn keys(ks: &[&str]) -> Vec<String> {
        ks.iter().map(|k| k.to_string()).collect()
    }

    #[test]
    fn change_key_is_chg_plus_64_hex_and_deterministic() {
        let a = change_key(&keys(&["s/1"]), Some("k"), &[("a.txt", b"x")]);
        let b = change_key(&keys(&["s/1"]), Some("k"), &[("a.txt", b"x")]);
        assert_eq!(a, b, "same inputs, same key");
        let hex = a.strip_prefix("chg-").expect("chg- prefix");
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)), "{a}");
    }

    /// If this literal changes, every stored `change_key` stops matching: a schema change, not a refactor.
    #[test]
    fn change_key_encoding_is_pinned_by_a_golden_vector() {
        let k = change_key(&keys(&["s/2", "s/1"]), Some(PINNED_KIT), &[("b", b"2"), ("a", b"1")]);
        assert_eq!(k, "chg-0c169355a344d119e44afd8efa7dc81ce5d6603506d6c3ab144113be679769df");
    }

    /// The byte layout built by hand: the streaming implementation must produce exactly these bytes.
    #[test]
    fn change_key_matches_the_documented_byte_layout() {
        fn f(out: &mut Vec<u8>, b: &[u8]) {
            out.extend_from_slice(&(b.len() as u64).to_le_bytes());
            out.extend_from_slice(b);
        }
        let mut buf = Vec::new();
        f(&mut buf, b"darkmux.mod.change_key/1");
        buf.extend_from_slice(&2u64.to_le_bytes());
        f(&mut buf, b"s/1");
        f(&mut buf, b"s/2");
        f(&mut buf, b"unified-diff");
        buf.push(1);
        f(&mut buf, PINNED_KIT.as_bytes());
        buf.extend_from_slice(&2u64.to_le_bytes());
        f(&mut buf, b"a");
        buf.extend_from_slice(blake3::hash(b"1").as_bytes());
        f(&mut buf, b"b");
        buf.extend_from_slice(blake3::hash(b"2").as_bytes());
        let expect = format!("chg-{}", blake3::hash(&buf).to_hex());
        let got = change_key(&keys(&["s/2", "s/1", "s/1"]), Some(PINNED_KIT), &[("b", b"2"), ("a", b"1")]);
        assert_eq!(got, expect);
    }

    #[test]
    fn change_key_ignores_for_order_and_duplicates() {
        let a = change_key(&keys(&["s/1", "s/2"]), Some("k"), &[]);
        let b = change_key(&keys(&["s/2", "s/1", "s/2"]), Some("k"), &[]);
        assert_eq!(a, b);
        let c = change_key(&keys(&["s/1"]), Some("k"), &[]);
        assert_ne!(a, c, "a different `for` set is a different change");
    }

    #[test]
    fn change_key_ignores_attachment_order_but_not_names_or_bytes() {
        let base = change_key(&[], None, &[("a", b"1"), ("b", b"2")]);
        assert_eq!(base, change_key(&[], None, &[("b", b"2"), ("a", b"1")]));
        assert_ne!(base, change_key(&[], None, &[("a", b"1"), ("c", b"2")]), "name");
        assert_ne!(base, change_key(&[], None, &[("a", b"1"), ("b", b"3")]), "bytes");
    }

    #[test]
    fn a_different_kit_is_a_different_change() {
        let base = change_key(&keys(&["s/1"]), Some("one"), &[]);
        assert_ne!(base, change_key(&keys(&["s/1"]), Some("two"), &[]));
        assert_ne!(base, change_key(&keys(&["s/1"]), None, &[]));
    }

    #[test]
    fn no_kit_and_an_empty_kit_are_different_changes() {
        let none = change_key(&[], None, &[("a", b"1")]);
        let empty = change_key(&[], Some(""), &[("a", b"1")]);
        assert_ne!(none, empty);
    }

    #[test]
    fn concatenation_cannot_collide_two_different_changes() {
        // kit / attachment-name boundary.
        assert_ne!(
            change_key(&[], Some("x"), &[("y", b"")]),
            change_key(&[], Some("xy"), &[("", b"")])
        );
        // `for` keys: one key versus two that concatenate to it.
        assert_ne!(change_key(&keys(&["s/12"]), Some("k"), &[]), change_key(&keys(&["s/1", "2"]), Some("k"), &[]));
        // attachment name / bytes boundary.
        assert_ne!(
            change_key(&[], None, &[("ab", b"c")]),
            change_key(&[], None, &[("a", b"bc")])
        );
        // `for` keys that concatenate to the same bytes (same count).
        assert_ne!(
            change_key(&keys(&["ab", "c"]), Some("k"), &[]),
            change_key(&keys(&["a", "bc"]), Some("k"), &[])
        );
        // a `for` key that looks like the next field.
        assert_ne!(
            change_key(&keys(&["s/1"]), Some("k"), &[]),
            change_key(&[], Some("s/1"), &[])
        );
    }

    #[test]
    fn byte_identical_proposals_from_both_producers_share_a_change_key() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let kit = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let att = tmp.path().join("note.txt");
        std::fs::write(&att, b"hello").unwrap();

        let cli = create(&mods, &finds, "kain", &["sess-a/1".into()], Some(kit), &[att], None, false).unwrap();
        let rt = create_from_emission(
            &mods,
            &finds,
            "coder (m)",
            &["sess-a/1".to_string()],
            kit,
            &[InlineAttachment { name: "note.txt".into(), bytes: b"hello".to_vec() }],
            findings::Scope::default(),
            None,
            None,
            Vec::new(),
        )
        .unwrap();
        assert_ne!(cli.key, rt.key, "still two proposals, two minted keys");
        assert!(cli.change_key.is_some());
        assert_eq!(cli.change_key, rt.change_key);
        assert_eq!(cli.schema_version, "2.2");
        let stored = load_at(&mods, &rt.key).unwrap().unwrap();
        assert_eq!(stored.change_key, rt.change_key, "persisted, not only returned");
    }

    #[test]
    fn the_cli_kit_kind_label_never_changes_the_change_key() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let diff = "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n";
        let rt = create_from_emission(
            &mods, &finds, "coder (m)", &["sess-a/1".to_string()], diff, &[],
            findings::Scope::default(), None, None, Vec::new(),
        )
        .unwrap();
        for label in [None, Some("unified-diff"), Some("diff"), Some("whatever")] {
            let cli = create(&mods, &finds, "kain", &["sess-a/1".into()], Some(diff), &[], label, false).unwrap();
            assert_eq!(cli.change_key, rt.change_key, "label {label:?}");
            assert_eq!(cli.kit_kind.as_deref(), label, "the label is still recorded as given");
        }
        let prose_rt = create_from_emission(
            &mods, &finds, "coder (m)", &["sess-a/1".to_string()], "just words", &[],
            findings::Scope::default(), None, None, Vec::new(),
        )
        .unwrap();
        let prose_cli = create(&mods, &finds, "kain", &["sess-a/1".into()], Some("just words"), &[], Some("unified-diff"), false).unwrap();
        assert_eq!(prose_cli.change_key, prose_rt.change_key);
    }

    #[test]
    fn the_change_key_matches_the_stored_attachment_bytes() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let src = tmp.path().join("big.bin");
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&src, &bytes).unwrap();
        let rec = create(&mods, &finds, "kain", &["sess-a/1".into()], Some("k"), &[src], None, false).unwrap();
        let stored = std::fs::read(attachments_dir_at(&mods, &rec.key).join("big.bin")).unwrap();
        assert_eq!(stored, bytes);
        assert_eq!(rec.change_key, Some(change_key(&rec.r#for, Some("k"), &[("big.bin", stored.as_slice())])));
        let on_disk = load_at(&mods, &rec.key).unwrap().unwrap();
        assert_eq!(on_disk.change_key, rec.change_key, "the written record carries the staged key");
    }

    #[test]
    fn a_different_diff_for_the_same_finding_is_a_different_change_key() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let a = create(&mods, &finds, "x", &["sess-a/1".into()], Some("one"), &[], None, false).unwrap();
        let b = create(&mods, &finds, "y", &["sess-a/1".into()], Some("two"), &[], None, false).unwrap();
        assert_ne!(a.change_key, b.change_key);
    }

    #[test]
    fn an_emission_from_a_role_fills_proposer_and_the_cli_does_not() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let proposer = ModProposer { role: "coder".into(), profile: Some("coder-qwen38".into()), model: "darkmux:qwen3.6".into() };
        let rec = create_from_emission(
            &mods,
            &finds,
            "coder (darkmux:qwen3.6)",
            &["sess-a/1".to_string()],
            "k",
            &[],
            findings::Scope::default(),
            None,
            Some(proposer.clone()),
            Vec::new(),
        )
        .unwrap();
        assert_eq!(rec.proposer, Some(proposer.clone()));
        assert_eq!(rec.by, "coder (darkmux:qwen3.6)", "`by` is unchanged");
        assert_eq!(load_at(&mods, &rec.key).unwrap().unwrap().proposer, Some(proposer));
        let cli = create(&mods, &finds, "kain", &["sess-a/1".into()], Some("k"), &[], None, false).unwrap();
        assert_eq!(cli.proposer, None);
    }

    fn store_finding_at(root: &Path, dispatch: &str, ctx: serde_json::Value, emitted: serde_json::Value) {
        let rec = findings::build_record(
            dispatch,
            1,
            "2026-09-03T01:00:00Z".to_string(),
            "create_finding",
            findings::Proposer { handle: "crawler".into(), model: "m".into(), machine_id: None },
            findings::Scope::default(),
            Some(crate::ctx(ctx)),
            emitted,
        );
        findings::materialize(root, &rec).unwrap();
    }

    fn site_ctx() -> serde_json::Value {
        serde_json::json!({
            "source": "app", "sha": "abc123", "unit": "u-0001",
            "site": {"file": "src/b.ts", "start": 30, "end": 60}
        })
    }

    fn mod_for(tmp: &TempDir, finding_emitted: serde_json::Value, ctx: serde_json::Value) -> ModRecord {
        let mods = tmp.path().join("mods");
        let finds = tmp.path().join("findings");
        store_finding_at(&finds, "sess-s", ctx, finding_emitted);
        create_from_emission(
            &mods,
            &finds,
            "coder (m)",
            &["sess-s/1".to_string()],
            "k",
            &[],
            findings::Scope::default(),
            None,
            None,
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn a_mod_from_a_planned_site_fills_site() {
        let tmp = TempDir::new().unwrap();
        let rec = mod_for(&tmp, serde_json::json!({"file": "src/b.ts", "line": 42}), site_ctx());
        assert_eq!(
            rec.site,
            Some(ModSite {
                source: "app".into(),
                sha: "abc123".into(),
                file: "src/b.ts".into(),
                start_line: 30,
                end_line: 60
            })
        );
    }

    #[test]
    fn a_cli_mod_for_a_planned_finding_fills_site_too() {
        let tmp = TempDir::new().unwrap();
        let finds = tmp.path().join("findings");
        store_finding_at(&finds, "sess-s", site_ctx(), serde_json::json!({"file": "src/b.ts", "line": 31}));
        let rec = create(&tmp.path().join("mods"), &finds, "sonnet", &["sess-s/1".into()], Some("k"), &[], None, false).unwrap();
        assert_eq!(rec.site.as_ref().map(|s| (s.file.as_str(), s.start_line, s.end_line)), Some(("src/b.ts", 30, 60)));
        assert_eq!(rec.proposer, None);
    }

    #[test]
    fn site_stays_absent_when_nothing_planned_it() {
        let tmp = TempDir::new().unwrap();
        let rec = mod_for(&tmp, serde_json::json!({"file": "src/b.ts", "line": 42}), serde_json::json!({"source": "app", "sha": "x"}));
        assert_eq!(rec.site, None);
        let tmp = TempDir::new().unwrap();
        let finds = tmp.path().join("findings");
        store_finding(&finds, "sess-a", 1, None);
        let cli = create(&tmp.path().join("mods"), &finds, "kain", &["sess-a/1".into()], Some("k"), &[], None, false).unwrap();
        assert_eq!(cli.site, None);
    }

    #[test]
    fn a_schema_2_record_loads_with_the_new_fields_absent() {
        let tmp = TempDir::new().unwrap();
        let mods = tmp.path().join("mods");
        std::fs::create_dir_all(mods.join("mod-old-2")).unwrap();
        std::fs::write(
            mods.join("mod-old-2").join("mod.json"),
            r#"{"key":"mod-old-2","ts":"2026-09-01T00:00:00Z","by":"coder (m)","for":["s/1"],"kit":"k",
                "kit_looks_json":false,"kit_kind":"unified-diff","attachments":[],"context":{"findings":[]},
                "mission_id":"m-1","gate":null,"schema_version":"2"}"#,
        )
        .unwrap();
        let back = load_at(&mods, "mod-old-2").unwrap().expect("loads");
        assert_eq!(back.schema_version, "2");
        assert!(back.change_key.is_none() && back.proposer.is_none() && back.site.is_none());
        assert!(back.extras.is_empty(), "the new fields are known to this reader, not extras");
    }
}
