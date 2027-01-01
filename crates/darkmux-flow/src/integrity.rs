//! The BLAKE3 audit chain behind `AuditFileSink` and `darkmux flow integrity-check`: #163.
//! Why each line hashes its raw on-disk bytes, never a re-serialization: #1769.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::schema::{FlowRecord, FLOW_SCHEMA_VERSION};

/// Bump it when the on-disk line shape changes; a reader that does not know it reports a
/// break at line 1: #1769.
pub(crate) const AUDIT_HASH_FORMAT: &str = "prefix-blake3-v1";

fn is_blake3_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The bytes verbatim, never a parse and re-serialize: #1769.
pub(crate) fn audit_hash_of_bytes(record_json: &[u8]) -> String {
    blake3::hash(record_json).to_hex().to_string()
}

/// Write path only (`hash` excluded, `prev_hash` included); never call it to verify: #1769.
pub(crate) fn audit_hash_of(record: &FlowRecord) -> Result<String> {
    let mut to_hash = record.clone();
    to_hash.hash = None;
    let bytes = serde_json::to_vec(&to_hash).context("serializing record for hash")?;
    Ok(audit_hash_of_bytes(&bytes))
}

pub(crate) fn audit_seed_hash(header_line: &str) -> String {
    blake3::hash(header_line.as_bytes()).to_hex().to_string()
}

/// Cross-process safe via `flock(2)`; a fresh file's header and first record go out under
/// one lock, so no header-only file is left: #163.
#[cfg(unix)]
pub(crate) fn audit_record_at(record: &FlowRecord, path: &Path) -> Result<()> {
    darkmux_types::flock::with_locked_file(path, |file| {
        audit_record_at_locked(record, path, file)
    })
}

/// Size of the trailing window read to recover the chain's tail hash (#3073).
const TAIL_WINDOW_BYTES: u64 = 64 * 1024;

#[cfg(unix)]
fn read_first_line(path: &Path, file: &mut std::fs::File) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    file.seek(SeekFrom::Start(0))
        .with_context(|| format!("seek to start of {}", path.display()))?;
    let mut buf = [0u8; 4096];
    let n = file
        .read(&mut buf)
        .with_context(|| format!("reading header from {}", path.display()))?;
    let slice = &buf[..n];
    let newline_pos = slice.iter().position(|&b| b == b'\n').unwrap_or(n);
    let line_str = std::str::from_utf8(&slice[..newline_pos])
        .with_context(|| format!("header in {} is not valid UTF-8", path.display()))?;
    Ok(line_str.trim().to_string())
}

#[cfg(unix)]
fn resolve_prev_hash_from_contents(raw: &[u8], path: &Path) -> Result<(String, Option<String>)> {
    let contents = String::from_utf8(raw.to_vec())
        .with_context(|| format!("audit log {} is not valid UTF-8", path.display()))?;

    if contents.is_empty() {
        let header = audit_schema_header_line()?;
        let seed = audit_seed_hash(&header);
        return Ok((seed, Some(header)));
    }

    let non_empty: Vec<&str> =
        contents.lines().filter(|l| !l.trim().is_empty()).collect();
    if non_empty.is_empty() {
        let header = audit_schema_header_line()?;
        Ok((audit_seed_hash(&header), Some(header)))
    } else if non_empty.len() == 1 {
        // Recover only from a genuine byte-hash schema header: no re-seeding from a truncated log
        // (#899), and no other format (#1769).
        let last_line = non_empty[0];
        let is_schema_header = serde_json::from_str::<serde_json::Value>(last_line)
            .ok()
            .and_then(|v| v.get("_type").and_then(|t| t.as_str()).map(str::to_string))
            .as_deref()
            == Some("schema");
        if is_schema_header && header_is_byte_hash_format(last_line) {
            Ok((audit_seed_hash(last_line), None))
        } else {
            Err(anyhow::anyhow!(
                "audit log {} cannot be safely extended: its sole surviving line is not a \
                 byte-hash-format schema header (#1769) — refusing to re-seed a chain from \
                 unverified content. If this is a file from before 2.6.0, archive it \
                 (move/rename so a fresh chain can start); if the file was truncated, this \
                 is the intended fail-closed response.",
                path.display()
            ))
        }
    } else {
        // An older-format header is never extended in the new format: #1769.
        let header_line = non_empty[0];
        if !header_is_byte_hash_format(header_line) {
            return Err(anyhow::anyhow!(
                "audit log {} is not in the byte-hash format (a file from before 2.6.0, or \
                 another format) and cannot be safely extended (#1769) — archive this file \
                 (move/rename it) so a fresh chain can start",
                path.display()
            ));
        }

        let last_line = *non_empty.last().expect("non_empty has >1 element per this branch");
        match last_line.split_once(' ') {
            Some((hash, _json)) if is_blake3_hex(hash) => Ok((hash.to_string(), None)),
            _ => Err(anyhow::anyhow!(
                "audit log {} last line lacks a valid `<hash> <json>` prefix — chain \
                 corrupted (refusing to re-seed)",
                path.display()
            )),
        }
    }
}

#[cfg(unix)]
fn read_small_tail(path: &Path, file: &mut std::fs::File, file_len: u64) -> Result<(String, Option<String>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut raw = Vec::with_capacity(file_len as usize);
    file.seek(SeekFrom::Start(0))
        .with_context(|| format!("seek to start of {}", path.display()))?;
    file.read_to_end(&mut raw)
        .with_context(|| format!("reading audit log {}", path.display()))?;
    recover_torn_tail(path, file, 0, &mut raw)?;
    if holds_only_whitespace(&raw) {
        mark_restart(path, &raw)?;
    }
    resolve_prev_hash_from_contents(&raw, path)
}

#[cfg(unix)]
fn read_large_tail(path: &Path, file: &mut std::fs::File, file_len: u64) -> Result<(String, Option<String>)> {
    use std::io::{Read, Seek, SeekFrom};
    let header_line = read_first_line(path, file)?;
    if !header_is_byte_hash_format(&header_line) {
        return Err(anyhow::anyhow!(
            "audit log {} is not in the byte-hash format (a file from before 2.6.0, or \
             another format) and cannot be safely extended (#1769) — archive this file \
             (move/rename it) so a fresh chain can start",
            path.display()
        ));
    }

    let mut window_start = file_len - TAIL_WINDOW_BYTES;
    file.seek(SeekFrom::Start(window_start))
        .with_context(|| format!("seek to tail window of {}", path.display()))?;
    let mut raw = Vec::with_capacity(TAIL_WINDOW_BYTES as usize);
    file.read_to_end(&mut raw)
        .with_context(|| format!("reading audit log tail {}", path.display()))?;

    if raw.iter().filter(|&&b| b == b'\n').count() < 2 {
        file.seek(SeekFrom::Start(0))
            .with_context(|| format!("seek to start of {}", path.display()))?;
        raw.clear();
        file.read_to_end(&mut raw)
            .with_context(|| format!("reading audit log {}", path.display()))?;
        window_start = 0;
    }

    recover_torn_tail(path, file, window_start, &mut raw)?;
    if window_start == 0 {
        resolve_prev_hash_from_contents(&raw, path)
    } else {
        // The window can start inside a multibyte character, so its partial first line goes: #3088.
        let first_line_end = raw.iter().position(|&b| b == b'\n').map_or(0, |i| i + 1);
        let contents = String::from_utf8(raw.split_off(first_line_end))
            .with_context(|| format!("audit log {} tail is not valid UTF-8", path.display()))?;
        let non_empty: Vec<&str> =
            contents.lines().filter(|l| !l.trim().is_empty()).collect();
        let last_line = non_empty.last().ok_or_else(|| {
            anyhow::anyhow!(
                "audit log {} tail lacks records — chain corrupted",
                path.display()
            )
        })?;
        match last_line.split_once(' ') {
            Some((hash, _json)) if is_blake3_hex(hash) => Ok((hash.to_string(), None)),
            _ => Err(anyhow::anyhow!(
                "audit log {} last line lacks a valid `<hash> <json>` prefix — chain \
                 corrupted (refusing to re-seed)",
                path.display()
            )),
        }
    }
}

#[cfg(unix)]
fn determine_tail_hash(path: &Path, file: &mut std::fs::File, file_len: u64) -> Result<(String, Option<String>)> {
    if file_len == 0 {
        let header = audit_schema_header_line()?;
        let seed = audit_seed_hash(&header);
        Ok((seed, Some(header)))
    } else if file_len <= TAIL_WINDOW_BYTES {
        read_small_tail(path, file, file_len)
    } else {
        read_large_tail(path, file, file_len)
    }
}

/// Marks a restart for an emptied file, so the reseeding write does not read as a fresh day: #3650.
#[cfg(unix)]
fn settled_len(path: &Path, file: &std::fs::File) -> Result<u64> {
    let metadata = file
        .metadata()
        .with_context(|| format!("reading metadata of {}", path.display()))?;
    if metadata.len() == 0 && emptied_after_creation(&metadata) {
        mark_restart(path, b"")?;
    }
    Ok(metadata.len())
}

#[cfg(unix)]
fn audit_record_at_locked(record: &FlowRecord, path: &Path, file: &mut std::fs::File) -> Result<()> {
    let file_len = settled_len(path, file)?;

    let (prev_hash, write_header) = determine_tail_hash(path, file, file_len)?;

    // `hash` is never embedded in the JSON body; hashing here is safe because nothing
    // round-trips: #1769.
    let mut to_write = record.clone();
    to_write.prev_hash = Some(prev_hash);
    to_write.hash = None;
    let record_json = serde_json::to_string(&to_write).context("serializing audit record")?;
    let hash_hex = audit_hash_of(&to_write).context("computing audit hash")?;
    let line = format!("{hash_hex} {record_json}");

    let mut out = String::new();
    if let Some(header) = write_header {
        out.push_str(&header);
        out.push('\n');
    }
    out.push_str(&line);
    out.push('\n');
    append_synced(path, file, &out)
}

/// Header and record go out in one `write_all`, so a crash never leaves a complete line
/// without its terminator: #3073.
#[cfg(unix)]
fn append_synced(path: &Path, file: &mut std::fs::File, out: &str) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write as _};
    file.seek(SeekFrom::End(0))
        .with_context(|| format!("seek to end of {}", path.display()))?;
    file.write_all(out.as_bytes())
        .with_context(|| format!("appending record to audit log {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing audit log {}", path.display()))
}

fn tail_is_whole_line(tail: &[u8], first_line: bool) -> bool {
    let Ok(text) = std::str::from_utf8(tail) else {
        return false;
    };
    if first_line {
        return serde_json::from_str::<serde_json::Value>(text)
            .ok()
            .and_then(|v| v.get("_type").and_then(|t| t.as_str()).map(|t| t == "schema"))
            .unwrap_or(false);
    }
    match text.split_once(' ') {
        Some((hash, json)) => {
            is_blake3_hex(hash)
                && audit_hash_of_bytes(json.as_bytes()) == hash
                && serde_json::from_str::<serde_json::Value>(json).is_ok()
        }
        None => false,
    }
}

fn header_shaped(tail: &[u8]) -> bool {
    const HEADER_START: &[u8] = b"{\"_type\":\"schema\"";
    tail.starts_with(HEADER_START) || HEADER_START.starts_with(tail)
}

/// Sidecar-name marker for bytes set aside from offset 0: the whole file went,
/// so the chain restarts (#3074).
const RESTART_SIDECAR_MARK: &str = ".torn-restart-";

/// An emptied day file is a cut chain; a just-created or birthtime-less one is not: #3650.
fn emptied_after_creation(metadata: &fs::Metadata) -> bool {
    matches!((metadata.created(), metadata.modified()), (Ok(born), Ok(modified)) if modified > born)
}

fn holds_only_whitespace(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.iter().all(u8::is_ascii_whitespace)
}

/// Judged again under a shared lock: on Linux a write moves the mtime before the size grows:
/// #3650.
fn lineless_file_is_cut(path: &Path) -> bool {
    #[cfg(unix)]
    let Ok(Some(_shared)) = darkmux_types::flock::lock_shared_existing(path) else { return false };
    let stat = fs::metadata(path).ok();
    fs::read(path).is_ok_and(|contents| lineless_file_was_cut(stat.as_ref(), &contents))
}

/// `stat` is taken before the read and its size must agree with it, so a file growing under
/// the reader is not a cut: #3650.
pub(crate) fn lineless_file_was_cut(stat: Option<&fs::Metadata>, contents: &[u8]) -> bool {
    let Some(stat) = stat.filter(|md| md.len() == contents.len() as u64) else { return false };
    holds_only_whitespace(contents) || (contents.is_empty() && emptied_after_creation(stat))
}

#[cfg(unix)]
fn mark_restart(path: &Path, bytes: &[u8]) -> Result<()> {
    let sidecar = torn_sidecar_path(path, true);
    write_synced(&sidecar, bytes).with_context(|| format!("writing restart sidecar {}", sidecar.display()))
}

fn torn_sidecar_path(path: &Path, restart: bool) -> PathBuf {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let infix = if restart { "restart-" } else { "" };
    let base = format!("{}.torn-{infix}{millis}", path.display());
    let mut candidate = PathBuf::from(&base);
    let mut n = 1u32;
    while candidate.exists() {
        candidate = PathBuf::from(format!("{base}-{n}"));
        n += 1;
    }
    candidate
}

/// A whole line that lost its `\n` gets it back; anything else is torn and goes to a sidecar:
/// #3073.
#[cfg(unix)]
fn recover_torn_tail(
    path: &Path,
    file: &mut std::fs::File,
    window_start: u64,
    raw: &mut Vec<u8>,
) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write as _};
    let local_tail_start = raw.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    let abs_tail_start = window_start + local_tail_start as u64;
    let tail = &raw[local_tail_start..];
    if tail.is_empty() {
        return Ok(());
    }
    // At offset 0 only a header-shaped tail may be set aside: #899.
    if abs_tail_start == 0 && !header_shaped(tail) && !tail_is_whole_line(tail, true) {
        return Ok(());
    }
    if tail_is_whole_line(tail, abs_tail_start == 0) {
        file.seek(SeekFrom::End(0))
            .with_context(|| format!("seek to end of {}", path.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("restoring newline in {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("syncing audit log {}", path.display()))?;
        raw.push(b'\n');
        return Ok(());
    }
    if !tail.iter().all(|b| b.is_ascii_whitespace()) {
        let sidecar = torn_sidecar_path(path, abs_tail_start == 0);
        // The sidecar is durable before the truncation, so a power loss cannot lose the bytes: #3073.
        write_synced(&sidecar, tail)
            .with_context(|| format!("writing torn-tail sidecar {}", sidecar.display()))?;
    }
    file.set_len(abs_tail_start)
        .with_context(|| format!("truncating torn tail of {}", path.display()))?;
    file.sync_all()
        .with_context(|| format!("syncing audit log {}", path.display()))?;
    raw.truncate(local_tail_start);
    Ok(())
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    #[cfg(unix)]
    {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

fn torn_sidecars_of(path: &Path) -> Vec<String> {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}.torn-", name.to_string_lossy());
    let mut found: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&prefix))
        })
        .map(|p| p.display().to_string())
        .collect();
    found.sort();
    found
}

pub(crate) fn schema_header_line() -> Result<String> {
    let header = serde_json::json!({
        "_type": "schema",
        "version": FLOW_SCHEMA_VERSION,
        "darkmux_version": env!("CARGO_PKG_VERSION"),
    });
    serde_json::to_string(&header).context("serializing schema header")
}

pub(crate) fn audit_schema_header_line() -> Result<String> {
    let header = serde_json::json!({
        "_type": "schema",
        "version": FLOW_SCHEMA_VERSION,
        "darkmux_version": env!("CARGO_PKG_VERSION"),
        "hash_format": AUDIT_HASH_FORMAT,
    });
    serde_json::to_string(&header).context("serializing audit schema header")
}

fn header_hash_format(header_line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(header_line)
        .ok()
        .and_then(|v| v.get("hash_format").and_then(|f| f.as_str()).map(str::to_string))
}

fn header_is_byte_hash_format(header_line: &str) -> bool {
    header_hash_format(header_line).as_deref() == Some(AUDIT_HASH_FORMAT)
}

/// Context only: it never excuses a hash divergence: #1769.
fn header_schema_version(header_line: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(header_line)
        .ok()
        .and_then(|v| v.get("version").and_then(|f| f.as_str()).map(str::to_string))
}

/// Content checks never parse JSON; only the `prev_hash` linkage reads a lenient `Value`: #1769.
pub fn integrity_check_file(path: &Path) -> Result<IntegrityReport> {
    let mut report = walk_chain(path)?;
    report.torn_tails = torn_sidecars_of(path);
    report.chain_restarted |= report.torn_tails.iter().any(|t| t.contains(RESTART_SIDECAR_MARK));
    Ok(report)
}

fn walk_chain(path: &Path) -> Result<IntegrityReport> {
    let contents = fs::read(path).with_context(|| format!("reading audit log {}", path.display()))?;
    let mut report = IntegrityReport::valid(path);
    let lines: Vec<&[u8]> = contents.split(|b| *b == b'\n').map(without_cr).filter(|l| !l.trim_ascii().is_empty()).collect();
    let Some((header_line, records)) = lines.split_first() else {
        report.chain_restarted = lineless_file_is_cut(path);
        return Ok(report);
    };
    let ends_mid_line = contents.rsplit(|b| *b == b'\n').next().is_some_and(|tail| !tail.trim_ascii().is_empty());
    if records.is_empty() && ends_mid_line && header_shaped(header_line) && !tail_is_whole_line(header_line, true) {
        (report.torn_last_line, report.chain_restarted) = (Some(1), true);
        return Ok(report);
    }
    let header_line = String::from_utf8_lossy(header_line);
    report.writer_schema_version = header_schema_version(&header_line);
    if !header_is_byte_hash_format(&header_line) {
        // Not byte-hash format: nothing is recomputed, and it reports as a break at the header: #1769.
        return Ok(report.broken_at(1, unverified_format_reason(&header_line)));
    }
    Ok(walk_records(report, audit_seed_hash(&header_line), records, ends_mid_line))
}

/// As `str::lines` splits.
fn without_cr(line: &[u8]) -> &[u8] {
    line.strip_suffix(b"\r").unwrap_or(line)
}

fn unverified_format_reason(header_line: &str) -> String {
    match header_hash_format(header_line).as_deref() {
        None => format!(
            "the header names no `hash_format` (a file from before 2.6.0, or its marker was \
             removed); this binary verifies only \"{AUDIT_HASH_FORMAT}\" files, so nothing \
             in this file was verified. Archive it so a fresh chain can start."
        ),
        Some(other) => format!(
            "the header names hash_format \"{other}\", which this binary does not recognize \
             (expected \"{AUDIT_HASH_FORMAT}\"); nothing in this file was verified. \
             Archive it so a fresh chain can start."
        ),
    }
}

fn walk_records(mut report: IntegrityReport, seed: String, records: &[&[u8]], ends_mid_line: bool) -> IntegrityReport {
    let mut expected_prev = seed;
    for (n, line) in records.iter().enumerate() {
        let at_line = n as u64 + 2; // 1-indexed, after the header
        let may_be_cut = ends_mid_line && n + 1 == records.len();
        if let Some(cut) = may_be_cut.then(|| cut_record(line)).flatten() {
            return cut_at(report, at_line, cut.check(&expected_prev));
        }
        report.records_checked += 1;
        match verified_hash(line, &expected_prev) {
            Ok(hash) => expected_prev = hash,
            Err(reason) => return report.broken_at(at_line, reason),
        }
    }
    report
}

fn cut_at(mut report: IntegrityReport, at_line: u64, checked: std::result::Result<(), String>) -> IntegrityReport {
    if let Err(reason) = checked {
        report.records_checked += 1;
        return report.broken_at(at_line, reason);
    }
    report.torn_last_line = Some(at_line);
    report
}

/// What is left of a last line that starts as a write does and stops before its end; `None` for any other line, one
/// whole but for its newline included, which is judged as every record is. Why: #3737.
fn cut_record(tail: &[u8]) -> Option<CutRecord> {
    const HASH_LEN: usize = 64;
    const RECORD_START: &[u8] = b" {\"ts\":\"";
    let (hash, rest) = tail.split_at(tail.len().min(HASH_LEN));
    let hex = hash.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b));
    let as_written = RECORD_START.starts_with(rest) || rest.starts_with(RECORD_START);
    if !hex || !as_written {
        return None;
    }
    cut_json(rest)
}

fn cut_json(json: &[u8]) -> Option<CutRecord> {
    let text = match std::str::from_utf8(json) {
        Ok(text) => text,
        Err(cut) if cut.error_len().is_none() => std::str::from_utf8(&json[..cut.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    let mut cut = CutRecord::default();
    let read = serde::Deserializer::deserialize_map(&mut serde_json::Deserializer::from_str(text), &mut cut);
    if cut.in_link {
        cut.half_link = text.rsplit_once(LINK_START).map(|(_, digits)| digits.to_string());
    }
    read.is_err_and(|e| e.is_eof()).then_some(cut)
}

const LINK_START: &str = "\"prev_hash\":\"";

/// Keeps what it read when the text then ends. Only the record's own `prev_hash`, never one inside its payload.
#[derive(Default)]
struct CutRecord {
    links: Vec<String>,
    in_link: bool,
    half_link: Option<String>,
    payload_unlinked: bool,
}

impl CutRecord {
    /// A write puts `prev_hash` before the payload, so a payload with none before it was not written so.
    fn check(&self, expected_prev: &str) -> std::result::Result<(), String> {
        if self.payload_unlinked {
            return Err("the record has no prev_hash before its payload, where darkmux writes one (audit log has been edited)".to_string());
        }
        self.links.iter().try_for_each(|link| check_link(link, expected_prev))?;
        match &self.half_link {
            Some(half) if !expected_prev.starts_with(half.as_str()) => check_link(half, expected_prev),
            _ => Ok(()),
        }
    }
}

impl<'de> serde::de::Visitor<'de> for &mut CutRecord {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a record")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut fields: A) -> std::result::Result<(), A::Error> {
        while let Some(key) = fields.next_key::<String>()? {
            self.in_link = key == "prev_hash";
            self.payload_unlinked |= key == "payload" && self.links.is_empty();
            match self.in_link {
                true => self.links.push(fields.next_value()?),
                false => fields.next_value::<serde_json::Value>().map(|_| ())?,
            }
            self.in_link = false;
        }
        Ok(())
    }
}

fn check_link(stored_prev: &str, expected_prev: &str) -> std::result::Result<(), String> {
    if stored_prev == expected_prev {
        return Ok(());
    }
    Err(format!(
        "prev_hash mismatch: stored `{stored_prev}` != expected `{expected_prev}` (audit log has been edited or a write was interleaved)"
    ))
}

/// The record's own hash once it links and holds, or why it does not.
fn verified_hash(line: &[u8], expected_prev: &str) -> std::result::Result<String, String> {
    let line = std::str::from_utf8(line).map_err(|e| format!("line is not UTF-8 text: {e}"))?;
    let (stored_hash, record_json) = line.split_once(' ').ok_or(
        "line has no `<hash> <json>` prefix — not produced by AuditFileSink under \
         the byte-hash format, or the chain is corrupted",
    )?;
    if !is_blake3_hex(stored_hash) {
        return Err("line's prefix is not a valid BLAKE3 hash — audit log corrupted or contains \
                    foreign content"
            .to_string());
    }
    let parsed: serde_json::Value = serde_json::from_str(record_json).map_err(|e| format!("unparseable JSON: {e}"))?;
    let stored_prev = parsed.get("prev_hash").and_then(|v| v.as_str()).unwrap_or_default();
    check_link(stored_prev, expected_prev)?;
    // THE content check: the literal bytes, and no excused-mismatch path, ever: #1769.
    let recomputed = audit_hash_of_bytes(record_json.as_bytes());
    if recomputed != stored_hash {
        return Err(format!(
            "hash mismatch: stored `{stored_hash}` != recomputed `{recomputed}` (record content has been edited)"
        ));
    }
    Ok(stored_hash.to_string())
}

/// Exit 0 clean, 2 a chain break, 3 an incomplete trail: #1775, #3650. A whole-file rewrite
/// still reaches 0, as SECURITY.md says.
pub fn integrity_exit_code(reports: &[IntegrityReport], dropped: &[DroppedAuditWrites]) -> i32 {
    if reports.iter().any(|r| !r.chain_valid) {
        2
    } else if reports.iter().any(|r| r.chain_restarted) || !dropped.is_empty() {
        3
    } else {
        0
    }
}

/// Auditing is on and left nothing to check, not even a dropped write: `flow integrity-check` exits 1: #3987.
pub fn audit_trail_missing(reports: &[IntegrityReport], dropped: &[DroppedAuditWrites], audit_enabled: bool) -> bool {
    audit_enabled && reports.is_empty() && dropped.is_empty()
}

/// The one sentence `flow integrity-check` and `doctor` both say over an empty audit folder: #3987.
pub fn no_audit_files_line(audit_enabled: bool, dir: &str) -> String {
    if audit_enabled {
        format!("auditing is enabled, but no audit files exist under {dir}")
    } else {
        format!("no audit files under {dir}")
    }
}

/// Audit writes one UTC day lost: the `audit.write_failed` breadcrumbs the
/// tee left in that day's local flow file (#877). The hash chain cannot show
/// such a gap (the next record links to the file's tail), so the breadcrumb
/// is the only record of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DroppedAuditWrites {
    /// The UTC day, `YYYY-MM-DD`.
    pub day: String,
    /// The local flow file holding the breadcrumbs.
    pub path: String,
    /// How many audit writes failed that day.
    pub count: u64,
}

/// Every day the audit trail covers, a day with no audit file of its own included: #3650.
pub fn dropped_audit_writes_in(flows_dir: &Path, audit_dir: &Path, today: &str) -> Vec<DroppedAuditWrites> {
    let oldest_audit_day = crate::reader::day_files(audit_dir).into_iter().next().map(|(day, _)| day);
    let since = oldest_audit_day.map_or_else(|| today.to_string(), |day| day.min(today.to_string()));
    crate::reader::day_files(flows_dir)
        .into_iter()
        .filter(|(day, _)| *day >= since)
        .filter_map(|(day, path)| {
            let count = audit_write_failures_in(&path);
            (count > 0).then(|| DroppedAuditWrites { day, path: path.display().to_string(), count })
        })
        .collect()
}

pub fn dropped_audit_writes() -> Vec<DroppedAuditWrites> {
    dropped_audit_writes_in(&crate::flows_dir(), &crate::audit_dir(), &crate::day_utc_now())
}

fn audit_write_failures_in(path: &Path) -> u64 {
    let wire = crate::FlowAction::AuditWriteFailed.as_str();
    let mut count = 0u64;
    let _ = crate::reader::for_each_utf8_line(path, |line| {
        if line.contains(wire) && crate::reader::action_field(line).as_deref() == Some(wire) {
            count += 1;
        }
        std::ops::ControlFlow::Continue(())
    });
    count
}

pub fn integrity_check_all() -> Result<Vec<IntegrityReport>> {
    let dir = crate::audit_dir();
    // Only NotFound means "no audit dir yet": #3987.
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(vec![]),
        Err(e) => {
            return Err(anyhow::Error::from(e))
                .with_context(|| format!("reading audit directory {}", dir.display()));
        }
    };
    let paths = audit_files_in(&dir, entries.map(|entry| entry.map(|e| e.path())))?;
    let mut reports = Vec::with_capacity(paths.len());
    for p in paths {
        reports.push(integrity_check_file(&p).unwrap_or_else(|e| IntegrityReport::unread(&p, &e)));
    }
    Ok(reports)
}

/// The `.jsonl` files, sorted. An entry that cannot be read fails the walk, never a shorter list: #3987.
pub(crate) fn audit_files_in(dir: &Path, entries: impl Iterator<Item = std::io::Result<PathBuf>>) -> Result<Vec<PathBuf>> {
    let mut paths = entries
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("reading audit directory {}", dir.display()))?;
    paths.retain(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"));
    paths.sort();
    Ok(paths)
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IntegrityReport {
    pub path: String,
    /// (#906) Number of RECORDS verified — the schema header on line 1 is
    /// NOT counted, so this is a record count, not a file-line count. For
    /// a file whose header is not in the byte-hash format this is `0`:
    /// nothing in it was verified.
    pub records_checked: u64,
    pub chain_valid: bool,
    /// (#906) 1-indexed FILE LINE of the break (the header counts as line 1,
    /// so the first record is line 2). Deliberately a file line, not a record
    /// index, so an operator can jump straight to the offending line — but
    /// note it does NOT equal `records_checked` (which excludes the header).
    /// For a break on the first record: `records_checked == 1`, `break_at_line == 2`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub break_at_line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub break_reason: Option<String>,
    /// The `FLOW_SCHEMA_VERSION` the file's header names as its writer,
    /// for CONTEXT ONLY (e.g. "written under schema 1.18.0" in a human
    /// report) — never used to excuse a divergence. `None` when the
    /// header is missing or unparseable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub writer_schema_version: Option<String>,
    /// Sidecar files (`<day file>.torn-<ts>`) holding bytes of an
    /// incomplete last line that a later append set aside after a crash
    /// mid-write. Informational: the day file's chain verifies over the
    /// lines that remain, and the sidecar keeps what was cut so an operator
    /// can inspect it. Empty (and omitted) when nothing was set aside.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub torn_tails: Vec<String>,
    /// (#3074) A day file's chain starts over: its bytes were set aside whole
    /// and it was reseeded, or it was found emptied or cut to whitespace (now,
    /// or before a write that reseeded it), so `chain_valid` covers only what
    /// was written after the restart. The chain has no external anchor, so a
    /// day file cut to a header-shaped prefix is indistinguishable from a crash
    /// during the first write; this makes the restart visible instead of
    /// reading as plain valid, and `integrity_exit_code` exits 3 for it.
    /// A file cut to exactly its whole header line leaves no bytes to set
    /// aside and is not flagged.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chain_restarted: bool,
    /// (#3737) The 1-indexed file line of a last line that stops mid-record: a
    /// write that was interrupted, or a cut, which read the same. It is in no
    /// count and was not verified; the lines before it were. Not a break.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torn_last_line: Option<u64>,
}

impl IntegrityReport {
    fn valid(path: &Path) -> Self {
        Self {
            path: path.display().to_string(),
            records_checked: 0,
            chain_valid: true,
            break_at_line: None,
            break_reason: None,
            writer_schema_version: None,
            torn_tails: Vec::new(),
            chain_restarted: false,
            torn_last_line: None,
        }
    }

    fn broken_at(mut self, line: u64, reason: String) -> Self {
        (self.chain_valid, self.break_at_line, self.break_reason) = (false, Some(line), Some(reason));
        self
    }

    /// One unreadable file never hides the others, and never passes: #3737.
    fn unread(path: &Path, why: &anyhow::Error) -> Self {
        let reason = format!("the file could not be read, so nothing in it was verified: {}", why.root_cause());
        Self { chain_valid: false, break_reason: Some(reason), ..Self::valid(path) }
    }
}
