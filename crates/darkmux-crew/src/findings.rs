//! (#2265) The finding record: an event, written once and never rewritten, keyed `<execution>/<seq>`. darkmux
//! keeps the model's arguments verbatim; the tailer and `finding sync` both write through [`materialize`].

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Bumped only when the shape changes; readers stay lenient (unknown fields ride in `extras`).
pub const FINDING_SCHEMA_VERSION: &str = "1";

/// `report_finding` is the old name: the append-only stream still carries it, so it stays readable. Why: #2265.
pub const FINDING_TOOL_NAMES: [&str; 2] = ["create_finding", "report_finding"];

/// Untrusted input off the flow stream: anything that could resolve outside the store is refused, never
/// rewritten, since a rewritten id no longer addresses its finding. Why: #2265.
pub fn is_safe_execution_segment(execution: &str) -> bool {
    !execution.is_empty()
        && !execution.starts_with('.')
        && !execution.contains('/')
        && !execution.contains('\\')
        && !execution.contains('\0')
}

pub fn is_finding_tool(tool_name: &str) -> bool {
    FINDING_TOOL_NAMES.contains(&tool_name)
}

/// Who proposed a finding. Named at write time from the dispatch's own
/// identity — the role handle, the model that ran it, and the machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema)]
pub struct Proposer {
    /// The role handle (the flow record's `handle`).
    pub handle: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
}

/// One struct, so the two producers cannot pass the three ids in different orders. Why: #2265.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scope {
    pub mission_id: Option<String>,
    pub phase_id: Option<String>,
    pub step_id: Option<String>,
}

impl FindingRecord {
    /// A pre-4.0 record's empty `execution` is derived from the key, never written back. Why: #3036.
    pub fn settled(mut self) -> Self {
        if self.execution.is_empty() {
            if let Some((execution, _)) = self.key.split_once('/') {
                self.execution = execution.to_string();
            }
        }
        self
    }
}

/// One finding, as stored at `<findings dir>/<execution>/<seq>/finding.json`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FindingRecord {
    /// `<execution>/<seq>` — the address every other surface uses.
    pub key: String,
    /// The role execution that recorded it. A pre-4.0 record has `dispatch` instead, and
    /// [`FindingRecord::settled`] derives this from the key on load. Why: #3036.
    #[serde(default)]
    pub execution: String,
    /// The accepted call's `emit_seq` within that execution.
    pub seq: u64,
    /// When the RECORD was written (not when the dispatch started).
    pub ts: String,
    pub tool_name: String,
    pub proposer: Proposer,
    /// The dispatch's own scope, top-level on the flow record and not part of `context`; `null` for a plain
    /// `darkmux dispatch`. Additive, so the schema version does not move.
    #[serde(default)]
    pub mission_id: Option<String>,
    #[serde(default)]
    pub phase_id: Option<String>,
    #[serde(default)]
    pub step_id: Option<String>,
    /// The dispatch's `record_context`, else `null`; the one key added here is `site` ([`stamp_site`]).
    #[serde(default, deserialize_with = "darkmux_flow::payload::lenient")]
    pub context: Option<darkmux_flow::payload::RecordContext>,
    /// The model's arguments verbatim, free-form by contract (#3035). One exception: a `file` in container
    /// coordinates is mapped to the repo path (#2361, see [`build_record`]).
    pub emitted: serde_json::Value,
    /// (#2361) The source id whose prefix was mapped off `emitted`'s path, so the container path stays
    /// reconstructible. Additive, so the schema version does not move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    pub schema_version: String,
    /// Lenient-on-read overflow, so a newer writer's fields survive a round
    /// trip through an older reader.
    #[serde(flatten)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

/// Write-once makes "already there" a normal outcome: both producers race by design.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Materialized {
    Created,
    AlreadyPresent,
}

pub fn findings_dir() -> PathBuf {
    darkmux_types::config_access::findings_dir()
}

pub fn record_dir_at(root: &Path, execution: &str, seq: u64) -> PathBuf {
    root.join(execution).join(seq.to_string())
}

pub fn record_path_at(root: &Path, execution: &str, seq: u64) -> PathBuf {
    record_dir_at(root, execution, seq).join("finding.json")
}

/// (#2361, #3654) Maps the absolute `/workspace/<source>/`, bare `<source>/` and `./<source>/` forms; anything
/// else is unchanged. `darkmux_lab::crawl::unit_step` shares it, so the run-local file and the store agree.
pub fn strip_source_prefix_under(root: Option<&str>, source_id: &str, raw: &str) -> String {
    let container = in_container_coords(root, raw);
    let mapped = strip_source_prefix(source_id, &container);
    if mapped == container { strip_source_prefix(source_id, raw) } else { mapped }
}

/// (#3112) The host-seen workspace root (`context.root`), trimmed; `None` for none or for `/workspace`.
pub fn host_root(root: Option<&str>) -> Option<&str> {
    root.map(|r| r.trim_end_matches('/')).filter(|r| !r.is_empty() && *r != "/workspace")
}

/// (#3112) A leading host-seen `root` rewritten to `/workspace`; anything else is returned unchanged.
pub fn in_container_coords(root: Option<&str>, raw: &str) -> String {
    match host_root(root).and_then(|r| raw.strip_prefix(r)).filter(|rest| rest.starts_with('/')) {
        Some(rest) => format!("/workspace{rest}"),
        None => raw.to_string(),
    }
}

pub fn strip_source_prefix(source_id: &str, raw: &str) -> String {
    if source_id.is_empty() {
        return raw.to_string();
    }
    if let Some(rel) = raw.strip_prefix(&format!("/workspace/{source_id}/")) {
        return rel.to_string();
    }
    // (#3654) A sandbox on the host's brief names the tree as the cwd, so its model cites `./<source>/<rel>`.
    let raw = raw.strip_prefix("./").filter(|rest| rest.starts_with(&format!("{source_id}/"))).unwrap_or(raw);
    if let Some(rel) = raw.strip_prefix(&format!("{source_id}/")) {
        return rel.to_string();
    }
    raw.to_string()
}

pub fn source_id_of(context: Option<&darkmux_flow::payload::RecordContext>) -> Option<String> {
    context?
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn map_emitted_paths(source_id: &str, root: Option<&str>, mut emitted: serde_json::Value) -> serde_json::Value {
    let Some(obj) = emitted.as_object_mut() else { return emitted };
    let Some(raw) = obj.get("file").and_then(|v| v.as_str()).map(str::to_string) else {
        return emitted;
    };
    let mapped = strip_source_prefix_under(root, source_id, &raw);
    if mapped != raw {
        obj.insert("file".to_string(), serde_json::Value::from(mapped));
    }
    emitted
}

/// (#2361) The host boundary where a container path becomes a repo path, keyed on the launcher-stamped
/// `context.source`, never inferred from the path.
#[allow(clippy::too_many_arguments)]
pub fn build_record(
    execution: &str,
    seq: u64,
    ts: String,
    tool_name: &str,
    proposer: Proposer,
    scope: Scope,
    context: Option<darkmux_flow::payload::RecordContext>,
    emitted: serde_json::Value,
) -> FindingRecord {
    let source = source_id_of(context.as_ref());
    // (#3112) A finding under a host sandbox's `context.root` maps like one under `/workspace`.
    let root = context.as_ref().and_then(|c| c.root.clone());
    let emitted = match source.as_deref() {
        Some(id) => map_emitted_paths(id, root.as_deref(), emitted),
        None => emitted,
    };
    FindingRecord {
        key: format!("{execution}/{seq}"),
        execution: execution.to_string(),
        seq,
        ts,
        tool_name: tool_name.to_string(),
        proposer,
        mission_id: scope.mission_id,
        phase_id: scope.phase_id,
        step_id: scope.step_id,
        context,
        emitted,
        source,
        schema_version: FINDING_SCHEMA_VERSION.to_string(),
        extras: serde_json::Map::new(),
    }
}

fn span_around(span: &serde_json::Value, file: &str, line: u64) -> Option<(u64, u64)> {
    let (start, end) = (span.get("start")?.as_u64()?, span.get("end")?.as_u64()?);
    (span.get("file")?.as_str()? == file && (start..=end).contains(&line)).then_some((start, end))
}

/// (#2265) A finding with no file or line, outside every span, or with no context is left as it was.
pub fn stamp_site(record: &mut FindingRecord, sites: &serde_json::Value) {
    let (Some(file), Some(line)) = (
        record.emitted.get("file").and_then(|v| v.as_str()),
        record.emitted.get("line").and_then(|v| v.as_u64()),
    ) else {
        return;
    };
    let Some((start, end)) =
        sites.as_array().and_then(|a| a.iter().find_map(|s| span_around(s, file, line)))
    else {
        return;
    };
    let site = darkmux_flow::payload::ContextSite { file: file.to_string(), start, end };
    if let Some(ctx) = record.context.as_mut() {
        ctx.site = Some(site);
    }
}

/// An existing file is never overwritten: the first writer's version is the one that happened. Why: #2265.
pub fn materialize(root: &Path, record: &FindingRecord) -> Result<Materialized> {
    materialize_with(root, record, || Ok(()))
}

fn materialize_with(
    root: &Path,
    record: &FindingRecord,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<Materialized> {
    // Backstop for `parse_key`'s check: the execution comes off the stream, so it is validated here too.
    anyhow::ensure!(
        is_safe_execution_segment(&record.execution),
        "refusing to write a finding under an unsafe execution id {:?}",
        record.execution
    );
    let path = record_path_at(root, &record.execution, record.seq);
    if path.exists() {
        return Ok(Materialized::AlreadyPresent);
    }
    let dir = path.parent().expect("record path always has a parent");
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating finding dir {}", dir.display()))?;
    let body = serde_json::to_string_pretty(record)? + "\n";
    // (#3074) Temp file, fsync, link: finding.json is never written in place and
    // never replaced, so a reader sees no record or a whole one.
    match crate::lifecycle::commit_write_once(&path, body.as_bytes(), before_commit)? {
        crate::lifecycle::Committed::Created => Ok(Materialized::Created),
        crate::lifecycle::Committed::AlreadyPresent => Ok(Materialized::AlreadyPresent),
    }
}

pub fn load_at(root: &Path, execution: &str, seq: u64) -> Result<Option<FindingRecord>> {
    let path = record_path_at(root, execution, seq);
    if !path.exists() {
        return Ok(None);
    }
    let body = std::fs::read_to_string(&path)
        .with_context(|| format!("reading finding {}", path.display()))?;
    let rec: FindingRecord = serde_json::from_str(&body)
        .with_context(|| format!("parsing finding {}", path.display()))?;
    Ok(Some(rec.settled()))
}

/// Nothing is summarized or interpreted: `context` and `emitted` go in verbatim, with an inline definition
/// of `finding` and `mod` for a model with no darkmux history. Why: #2265.
pub fn brief_block(record: &FindingRecord) -> String {
    let pretty = |v: &serde_json::Value| serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    // (#3654) `root` names the user's home, so it is never handed to a model.
    let context = record.context.as_ref().map(|c| darkmux_flow::payload::RecordContext { root: None, ..c.clone() });
    let context = serde_json::to_value(&context).unwrap_or(serde_json::Value::Null);
    format!(
        "<finding key=\"{key}\">\n\
         <darkmux-term name=\"finding\">something an earlier agent observed and \
         recorded; it is an event, and it is never rewritten</darkmux-term>\n\
         <darkmux-term name=\"mod\">{mod_term}</darkmux-term>\n\
         \n\
         Below is that record, verbatim and in full. `context` is what the run \
         that produced it recorded about where it was looking; `emitted` is the \
         reporting agent's own arguments. Nothing here has been summarized \
         or interpreted.\n\
         \n\
         context:\n{context}\n\
         \n\
         emitted:\n{emitted}\n\
         </finding>\n\
         \n\
         If your work produces a change for this, record it with the \
         `create_mod` tool and name \"{key}\" in `for`.",
        key = record.key,
        mod_term = crate::mods::MOD_TERM,
        context = pretty(&context),
        emitted = pretty(&record.emitted),
    )
}

/// A key that addresses no stored finding is an error, not a skip: the role would work on an observation
/// it never saw. Why: #2265.
pub fn append_to_brief(
    message: &str,
    keys: &[String],
    root: &Path,
) -> Result<(String, Vec<String>)> {
    let mut brief = message.to_string();
    let mut appended = Vec::new();
    for key in keys {
        let (execution, seq) = parse_key(key).with_context(|| {
            format!(
                "--finding {key:?} is not a finding key. A key is `<execution>/<seq>`, \
                 e.g. `exec-18f3a2c-1b2-0/1`: `darkmux finding list` shows what is stored."
            )
        })?;
        let record = load_at(root, &execution, seq)?.with_context(|| {
            format!(
                "no finding {key} under {}\n  `darkmux finding sync` replays the flow \
                 stream into the store.",
                root.display()
            )
        })?;
        brief.push_str("\n\n");
        brief.push_str(&brief_block(&record));
        appended.push(record.key.clone());
    }
    Ok((brief, appended))
}

/// Split on the last separator: session ids never contain a slash. Why: #2265.
pub fn parse_key(key: &str) -> Option<(String, u64)> {
    let (execution, seq) = key.rsplit_once('/')?;
    // Validated here, not at the join: `finding show '../x/1'` must not read outside the store.
    if !is_safe_execution_segment(execution) {
        return None;
    }
    Some((execution.to_string(), seq.parse().ok()?))
}

/// Unreadable or unparseable files are skipped, the casual-reader contract the flow day files get.
pub fn load_all_at(root: &Path) -> Result<Vec<FindingRecord>> {
    let mut out = Vec::new();
    if !root.exists() {
        return Ok(out);
    }
    let execution_dirs = match std::fs::read_dir(root) {
        Ok(d) => d,
        Err(_) => return Ok(out),
    };
    for execution_entry in execution_dirs.flatten() {
        let seq_dirs = match std::fs::read_dir(execution_entry.path()) {
            Ok(d) => d,
            Err(_) => continue,
        };
        for seq_entry in seq_dirs.flatten() {
            let path = seq_entry.path().join("finding.json");
            let Ok(body) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(rec) = serde_json::from_str::<FindingRecord>(&body) {
                out.push(rec.settled());
            }
        }
    }
    out.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.key.cmp(&b.key)));
    Ok(out)
}

fn str_field(v: &serde_json::Value, field: &str) -> Option<String> {
    v.get(field).and_then(|x| x.as_str()).map(String::from)
}

/// A pre-4.0 record names no execution and has no address to replay at (#3036).
fn store_address_of(rec: &serde_json::Value) -> Option<String> {
    str_field(rec, "execution_id")
}

/// What one `finding sync` pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct SyncReport {
    /// Flow records inspected that named a finding tool and succeeded.
    pub scanned: usize,
    pub created: usize,
    pub present: usize,
    /// Accepted finding calls that cannot become records: no `emitted` (before FLOW 1.33.0) or no usable key.
    pub skipped_no_emission: usize,
}

/// Idempotent: materialize is write-once, so a second pass reports all-present. `since` filters on the day
/// file's own name.
pub fn sync_at(flows_dir: &Path, store_root: &Path, since: Option<&str>) -> Result<SyncReport> {
    // A malformed `--since` would scan nothing and read like "no findings", so it is refused.
    if let Some(since) = since {
        let shaped = since.len() == 10
            && since.as_bytes().iter().enumerate().all(|(i, b)| match i {
                4 | 7 => *b == b'-',
                _ => b.is_ascii_digit(),
            });
        anyhow::ensure!(shaped, "--since must be a date of the form YYYY-MM-DD, got {since:?}");
    }
    let mut report = SyncReport::default();
    if !flows_dir.exists() {
        return Ok(report);
    }
    let mut day_files: Vec<PathBuf> = std::fs::read_dir(flows_dir)
        .with_context(|| format!("reading flows dir {}", flows_dir.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .filter(|p| match since {
            None => true,
            Some(since) => p
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|stem| stem >= since)
                .unwrap_or(false),
        })
        .collect();
    day_files.sort();

    for path in day_files {
        let mut stored = Ok(());
        let _ = darkmux_flow::reader::for_each_record(&path, |rec| {
            stored = sync_call(store_root, rec, &mut report);
            if stored.is_err() { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
        });
        stored?;
    }
    Ok(report)
}

/// Stores one record's finding, when it is an accepted finding call.
fn sync_call(store_root: &Path, rec: &serde_json::Value, report: &mut SyncReport) -> Result<()> {
    if darkmux_flow::reader::action_of(rec) != Some(darkmux_flow::FlowAction::DispatchTool) {
        return Ok(());
    }
    let Some(darkmux_flow::Payload::DispatchTool(payload)) = darkmux_flow::reader::payload_of(rec) else {
        return Ok(());
    };
    if !is_finding_tool(&payload.tool_name) || payload.ok != Some(true) {
        return Ok(());
    }
    report.scanned += 1;
    let Some(emitted) = payload.emitted.as_ref() else {
        report.skipped_no_emission += 1;
        return Ok(());
    };
    let (Some(execution), Some(seq)) = (
        store_address_of(rec)
            .filter(|d| is_safe_execution_segment(d)),
        payload.emit_seq,
    ) else {
        // No usable `<execution>/<seq>`: counted in the same bucket as a pre-1.33.0 call, never silently dropped.
        report.skipped_no_emission += 1;
        return Ok(());
    };
    let record = build_record(
        &execution,
        seq,
        rec.get("ts").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        payload.tool_name.as_str(),
        Proposer {
            handle: rec.get("handle").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            model: rec.get("model").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
            machine_id: rec
                .get("machine_id")
                .and_then(|v| v.as_str())
                .map(String::from),
        },
        Scope {
            // Top-level on the flow record, never in `payload.context` (#2288); `step_id` is stamped into the payload
            // (#1483), with the top level as fallback.
            mission_id: str_field(rec, "mission_id"),
            phase_id: str_field(rec, "phase_id"),
            step_id: payload.step_id.clone().or_else(|| str_field(rec, "step_id")),
        },
        payload.context.clone(),
        emitted.clone(),
    );
    match materialize(store_root, &record)? {
        Materialized::Created => report.created += 1,
        Materialized::AlreadyPresent => report.present += 1,
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// (#2265) One table, read by both crates' tests, keeps the host's key predicate and the runtime's in step.
    #[test]
    fn parse_key_agrees_with_the_runtimes_predicate_on_the_shared_table() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/finding_key_cases.json");
        let fx: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the key fixture")).unwrap();
        for case in fx["cases"].as_array().unwrap() {
            let key = case["key"].as_str().unwrap();
            let valid = case["valid"].as_bool().unwrap();
            assert_eq!(parse_key(key).is_some(), valid, "the host's verdict on {key:?}");
            assert_eq!(
                crate::mods::canonical_finding_key(key).is_some(),
                valid,
                "canonicalization must agree about {key:?}"
            );
        }
    }

    #[test]
    fn append_to_brief_puts_each_record_after_the_operators_message_and_refuses_an_absent_key() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path();
        for (d, seq, why) in [("sess-a", 1u64, "first observation"), ("sess-b", 2, "second")] {
            let rec = build_record(
                d,
                seq,
                "2026-09-03T00:00:00Z".into(),
                "create_finding",
                Proposer { handle: "crawler".into(), model: "m".into(), machine_id: None },
                Scope::default(),
                None,
                serde_json::json!({"why": why}),
            );
            materialize(root, &rec).unwrap();
        }
        let keys = vec!["sess-a/01".to_string(), "sess-b/2".to_string()];
        let (brief, appended) = append_to_brief("fix this", &keys, root).unwrap();
        assert!(brief.starts_with("fix this"), "the operator's message comes first: {brief}");
        assert!(brief.contains("first observation"), "the record is appended: {brief}");
        assert!(
            brief.find("first observation") < brief.find("second"),
            "in the order the operator named them: {brief}"
        );
        assert_eq!(appended, vec!["sess-a/1".to_string(), "sess-b/2".to_string()]);

        let err = append_to_brief("fix this", &["sess-a/9".to_string()], root).unwrap_err();
        assert!(format!("{err:#}").contains("finding sync"), "{err:#}");
        let shape = append_to_brief("fix this", &["nope".to_string()], root).unwrap_err();
        assert!(format!("{shape:#}").contains("<execution>/<seq>"), "{shape:#}");
    }

    #[test]
    fn a_container_path_in_an_emission_is_mapped_back_to_the_repo_relative_one() {
        let rec = build_record(
            "sess-fix",
            1,
            "2026-09-05T00:00:00Z".into(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
            Scope::default(),
            Some(ctx(serde_json::json!({"source": "app", "rule": "unnamed-predicate"}))),
            serde_json::json!({"file": "/workspace/app/src/auth.ts", "line": 3, "why": "w"}),
        );
        assert_eq!(rec.emitted["file"], "src/auth.ts");
        assert_eq!(rec.source.as_deref(), Some("app"));
        let bare = build_record(
            "sess-fix",
            2,
            "2026-09-05T00:00:00Z".into(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
            Scope::default(),
            Some(ctx(serde_json::json!({"source": "app"}))),
            serde_json::json!({"file": "app/src/auth.ts"}),
        );
        assert_eq!(bare.emitted["file"], "src/auth.ts");
    }

    #[test]
    fn a_finding_under_the_host_seen_root_is_stored_like_one_under_workspace() {
        let rec = |context: serde_json::Value, file: &str| {
            build_record(
                "sess-fix",
                1,
                "2026-09-05T00:00:00Z".into(),
                "create_finding",
                Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
                Scope::default(),
                Some(ctx(context)),
                serde_json::json!({"file": file, "line": 3}),
            )
        };
        let docker = rec(serde_json::json!({"source": "app"}), "/workspace/app/src/auth.ts");
        let host = rec(serde_json::json!({"source": "app", "root": "/Users/op/tree"}), "/Users/op/tree/app/src/auth.ts");
        assert_eq!(host.emitted, docker.emitted);
        assert_eq!(docker.emitted["file"], "src/auth.ts");
        let outside = rec(serde_json::json!({"source": "app", "root": "/Users/op/tree"}), "/Users/op/tree/lib/x.ts");
        assert_eq!(outside.emitted["file"], "/Users/op/tree/lib/x.ts");
        let unnamed = rec(serde_json::json!({"source": "app"}), "/Users/op/tree/app/src/auth.ts");
        assert_eq!(unnamed.emitted["file"], "/Users/op/tree/app/src/auth.ts");
        assert_eq!(strip_source_prefix_under(Some("/Users/op/tree/"), "app", "/Users/op/tree/app/x"), "x", "a trailing slash on the root");
        assert_eq!(strip_source_prefix_under(Some("/tmp/ws"), "app", "/tmp/ws2/app/x"), "/tmp/ws2/app/x");
        assert_eq!(in_container_coords(Some("/tmp/ws"), "/tmp/ws2/app/x"), "/tmp/ws2/app/x");
        assert_eq!(in_container_coords(Some("/tmp/ws"), "/tmp/ws/app/x"), "/workspace/app/x");
    }

    #[test]
    fn an_emission_is_untouched_without_a_source_id_or_a_matching_prefix() {
        let no_source = build_record(
            "sess-fix",
            1,
            "2026-09-05T00:00:00Z".into(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
            Scope::default(),
            None,
            serde_json::json!({"file": "/workspace/app/src/auth.ts"}),
        );
        assert_eq!(no_source.emitted["file"], "/workspace/app/src/auth.ts");
        assert_eq!(no_source.source, None);
        let other_source = build_record(
            "sess-fix",
            2,
            "2026-09-05T00:00:00Z".into(),
            "create_finding",
            Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
            Scope::default(),
            Some(ctx(serde_json::json!({"source": "lib"}))),
            serde_json::json!({"file": "/workspace/app/src/auth.ts"}),
        );
        assert_eq!(other_source.emitted["file"], "/workspace/app/src/auth.ts");
    }

    #[test]
    fn a_brief_block_carries_the_record_verbatim_and_names_the_key_for_a_mod() {
        let rec = build_record(
            "sess-a",
            7,
            "2026-09-03T00:00:00Z".into(),
            "create_finding",
            Proposer { handle: "crawler".into(), model: "m".into(), machine_id: None },
            Scope::default(),
            Some(ctx(serde_json::json!({"unit": "u7", "rule": "unnamed-predicate"}))),
            serde_json::json!({"file": "src/x.ts", "line": 82, "why": "three unnamed operands"}),
        );
        let block = brief_block(&rec);
        assert!(block.contains("sess-a/7"), "names the key: {block}");
        assert!(block.contains("three unnamed operands"), "the emission is present whole: {block}");
        assert!(block.contains("unnamed-predicate"), "the launcher's context is present: {block}");
        assert!(block.contains("create_mod"), "tells the model how to record a change: {block}");
        assert!(block.contains("in `for`"), "and which field names this finding: {block}");
    }

    #[test]
    fn a_finding_cited_from_the_current_directory_is_stored_as_the_repo_path() {
        let rec = |context: serde_json::Value, file: &str| {
            build_record(
                "sess-dot",
                1,
                "2026-09-05T00:00:00Z".into(),
                "create_finding",
                Proposer { handle: "reviewer".into(), model: "m".into(), machine_id: None },
                Scope::default(),
                Some(ctx(context)),
                serde_json::json!({"file": file, "line": 3}),
            )
        };
        let host = rec(serde_json::json!({"source": "app", "root": "/Users/op/tree"}), "./app/src/auth.ts");
        assert_eq!(host.emitted["file"], "src/auth.ts");
        assert_eq!(rec(serde_json::json!({"source": "app"}), "./app/src/auth.ts").emitted["file"], "src/auth.ts");
        assert_eq!(rec(serde_json::json!({"source": "app"}), "./lib/x.ts").emitted["file"], "./lib/x.ts");
        assert_eq!(strip_source_prefix("app", "./app/x"), "x");
    }

    #[test]
    fn a_brief_block_never_carries_the_host_root_a_finding_was_recorded_under() {
        let record = |context: serde_json::Value| {
            build_record(
                "sess-a",
                7,
                "2026-09-03T00:00:00Z".into(),
                "create_finding",
                Proposer { handle: "crawler".into(), model: "m".into(), machine_id: None },
                Scope::default(),
                Some(ctx(context)),
                serde_json::json!({"file": "src/x.ts", "line": 82}),
            )
        };
        let hosted = brief_block(&record(serde_json::json!({"source": "app", "root": "/Users/op/tree"})));
        assert!(!hosted.contains("/Users/op") && !hosted.contains("\"root\""), "{hosted}");
        assert!(hosted.contains("\"source\": \"app\""), "{hosted}");
        let contained = brief_block(&record(serde_json::json!({"source": "app"})));
        assert_eq!(hosted, contained, "the root is the only difference");
    }

    use super::*;
    use crate::ctx;
    use darkmux_flow::payload::ContextSite;
    use tempfile::TempDir;

    fn proposer() -> Proposer {
        Proposer {
            handle: "crawler".into(),
            model: "darkmux:qwen3.6".into(),
            machine_id: Some("studio".into()),
        }
    }

    fn rec_at(execution: &str, seq: u64, ts: &str) -> FindingRecord {
        build_record(
            execution,
            seq,
            ts.to_string(),
            "create_finding",
            proposer(),
            Scope::default(),
            None,
            serde_json::json!({"file": "x.ts"}),
        )
    }

    #[test]
    fn both_tool_names_are_finding_tools_and_nothing_else_is() {
        assert!(is_finding_tool("create_finding"));
        assert!(is_finding_tool("report_finding"));
        assert!(!is_finding_tool("read"));
        assert!(!is_finding_tool("create_mod"));
        assert!(!is_finding_tool(""));
    }

    #[test]
    fn parse_key_takes_the_last_separator_and_refuses_traversal() {
        assert_eq!(parse_key("sess-a/1"), Some(("sess-a".into(), 1)));
        assert_eq!(parse_key("sess-a/0"), Some(("sess-a".into(), 0)));
        assert_eq!(parse_key("no-slash"), None);
        assert_eq!(parse_key("sess-a/notanumber"), None);
        assert_eq!(parse_key("/1"), None, "an empty execution is not a key");
        assert_eq!(parse_key("../x/1"), None, "traversal must not resolve");
        assert_eq!(parse_key("a/b/1"), None, "a nested execution is not a key");
        assert_eq!(parse_key("../1"), None);
        assert_eq!(parse_key("./1"), None);
        assert_eq!(parse_key(".hidden/1"), None, "a leading dot is refused");
    }

    #[test]
    fn materialize_writes_once_and_leaves_an_existing_record_alone() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let rec = rec_at("sess-a", 1, "2026-09-03T01:00:00Z");

        assert_eq!(materialize(root, &rec).unwrap(), Materialized::Created);
        let path = record_path_at(root, "sess-a", 1);
        assert!(path.exists());

        std::fs::write(&path, "{\"key\":\"sentinel\"}").unwrap();
        assert_eq!(materialize(root, &rec).unwrap(), Materialized::AlreadyPresent);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"key\":\"sentinel\"}");
    }

    #[test]
    fn materialize_refuses_a_dispatch_id_that_could_escape_the_store() {
        let tmp = TempDir::new().unwrap();
        for bad in ["../escape", "a/b", ".hidden", "", "."] {
            let rec = rec_at(bad, 1, "2026-09-03T01:00:00Z");
            assert!(
                materialize(tmp.path(), &rec).is_err(),
                "an unsafe execution id must be refused, not joined: {bad:?}"
            );
        }
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    }

    #[test]
    fn materialize_surfaces_a_real_io_error_rather_than_swallowing_it() {
        let tmp = TempDir::new().unwrap();
        // A file where the dispatch directory must be, so `create_dir_all` fails.
        std::fs::write(tmp.path().join("sess-a"), b"not a directory").unwrap();
        let err = materialize(tmp.path(), &rec_at("sess-a", 1, "2026-09-03T01:00:00Z"));
        assert!(err.is_err(), "a genuine IO failure must not read as AlreadyPresent");
    }

    #[test]
    fn load_at_round_trips_and_reports_absence_as_none() {
        let tmp = TempDir::new().unwrap();
        let rec = rec_at("sess-a", 7, "2026-09-03T01:00:00Z");
        materialize(tmp.path(), &rec).unwrap();

        let back = load_at(tmp.path(), "sess-a", 7).unwrap().expect("round trips");
        assert_eq!(back.key, "sess-a/7");
        assert_eq!(back.emitted, serde_json::json!({"file": "x.ts"}));
        assert!(back.context.is_none());
        assert!(back.mission_id.is_none());
        assert_eq!(back.schema_version, FINDING_SCHEMA_VERSION);

        assert!(load_at(tmp.path(), "sess-a", 8).unwrap().is_none());
        assert!(load_at(tmp.path(), "nope", 7).unwrap().is_none());
    }

    #[test]
    fn load_all_at_sorts_by_ts_and_skips_what_it_cannot_read() {
        let tmp = TempDir::new().unwrap();
        assert!(load_all_at(tmp.path()).unwrap().is_empty(), "an absent store is empty, not an error");

        materialize(tmp.path(), &rec_at("sess-c", 1, "2026-09-03T03:00:00Z")).unwrap();
        materialize(tmp.path(), &rec_at("sess-a", 1, "2026-09-03T01:00:00Z")).unwrap();
        materialize(tmp.path(), &rec_at("sess-b", 1, "2026-09-03T02:00:00Z")).unwrap();
        std::fs::create_dir_all(tmp.path().join("sess-x").join("1")).unwrap();
        std::fs::write(tmp.path().join("sess-x").join("1").join("finding.json"), "{ not json").unwrap();

        let keys: Vec<String> = load_all_at(tmp.path()).unwrap().into_iter().map(|r| r.key).collect();
        assert_eq!(keys, vec!["sess-a/1", "sess-b/1", "sess-c/1"], "ts-ascending");
    }

    fn write_day(dir: &std::path::Path, name: &str, lines: &[String]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), lines.join("\n") + "\n").unwrap();
    }

    fn flow_line(sess: &str, tool: &str, ok: bool, emitted: Option<serde_json::Value>, seq: Option<u64>) -> String {
        let mut payload = serde_json::json!({
            "tool_seq": 1, "tool_calls_so_far": 1, "tool_name": tool, "args": "{}", "args_chars": 2,
            "result_chars": 0, "result": "", "ok": ok,
        });
        if let Some(e) = emitted {
            payload["emitted"] = e;
        }
        if let Some(s) = seq {
            payload["emit_seq"] = serde_json::json!(s);
        }
        serde_json::json!({
            "ts": "2026-09-03T01:00:00Z", "action": "dispatch.tool",
            "handle": "crawler", "session_id": sess, "execution_id": sess, "model": "m",
            "mission_id": "crawl-1", "payload": payload,
        })
        .to_string()
    }

    /// Why: #3988.
    #[test]
    fn sync_at_stores_the_findings_around_an_undecodable_line() {
        let tmp = TempDir::new().unwrap();
        let (flows, store) = (tmp.path().join("flows"), tmp.path().join("findings"));
        let found = |sess: &str| flow_line(sess, "create_finding", true, Some(serde_json::json!({"file": "a.ts"})), Some(1));
        std::fs::create_dir_all(&flows).unwrap();
        let body = [found("sess-a").as_bytes(), b"\n\xff\xfe\n", found("sess-b").as_bytes(), b"\n"].concat();
        std::fs::write(flows.join("2026-09-03.jsonl"), body).unwrap();
        let r = sync_at(&flows, &store, None).unwrap();
        assert_eq!((r.scanned, r.created), (2, 2), "{r:?}");
    }

    /// Why: #3988.
    #[test]
    fn sync_at_reports_a_store_it_cannot_write() {
        let tmp = TempDir::new().unwrap();
        let flows = tmp.path().join("flows");
        write_day(&flows, "2026-09-03.jsonl", &[flow_line("sess-a", "create_finding", true, Some(serde_json::json!({"file": "a.ts"})), Some(1))]);
        let store = tmp.path().join("a-file");
        std::fs::write(&store, "").unwrap();
        assert!(sync_at(&flows, &store, None).is_err());
    }

    #[test]
    fn sync_at_buckets_every_shape_and_is_idempotent() {
        let tmp = TempDir::new().unwrap();
        let flows = tmp.path().join("flows");
        let store = tmp.path().join("findings");
        let emitted = || Some(serde_json::json!({"file": "a.ts"}));
        write_day(
            &flows,
            "2026-09-03.jsonl",
            &[
                "# a schema header line, not a record".to_string(),
                "{ not json at all".to_string(),
                flow_line("sess-a", "create_finding", true, emitted(), Some(1)),
                flow_line("sess-b", "report_finding", true, emitted(), Some(2)),
                // Accepted, but pre-FLOW-1.33.0: no emission to store.
                flow_line("sess-c", "create_finding", true, None, None),
                // Rejected citation: a FAILED call is not a finding.
                flow_line("sess-d", "create_finding", false, emitted(), Some(4)),
                // An emission with no ordinal: unaddressable, so unrecordable.
                flow_line("sess-e", "create_finding", true, emitted(), None),
                flow_line("sess-f", "read", true, emitted(), Some(6)),
                // An explicit null emission from a current runtime.
                flow_line("sess-g", "create_finding", true, Some(serde_json::Value::Null), Some(7)),
                // A dispatch id that would escape the store: never joined.
                flow_line("../escape", "create_finding", true, emitted(), Some(8)),
            ],
        );

        let r = sync_at(&flows, &store, None).unwrap();
        assert_eq!(r.created, 2, "only the two accepted, emitting, addressable calls: {r:?}");
        assert_eq!(r.present, 0, "{r:?}");
        assert_eq!(r.scanned, 6, "accepted finding calls only — not `read`, not the rejected one: {r:?}");
        assert_eq!(r.skipped_no_emission, 4, "no-emission, null, no-seq, unsafe-id: {r:?}");
        assert!(store.join("sess-a").join("1").exists());
        assert!(store.join("sess-b").join("2").exists());
        assert!(!store.join("sess-d").exists(), "a rejected call makes no record");
        assert!(!tmp.path().join("escape").exists(), "traversal never resolves");

        let back = load_at(&store, "sess-a", 1).unwrap().unwrap();
        assert_eq!(back.mission_id.as_deref(), Some("crawl-1"));

        let again = sync_at(&flows, &store, None).unwrap();
        assert_eq!((again.created, again.present), (0, 2), "{again:?}");
    }

    fn exec_line(sess: &str, exec: &str, seq: u64) -> String {
        let mut v: serde_json::Value = serde_json::from_str(&flow_line(sess, "create_finding", true, Some(serde_json::json!({"file": "a.ts"})), Some(seq))).unwrap();
        v["execution_id"] = serde_json::json!(exec);
        v.to_string()
    }

    #[test]
    fn two_executions_in_one_session_file_two_findings() {
        let tmp = TempDir::new().unwrap();
        let (flows, store) = (tmp.path().join("flows"), tmp.path().join("findings"));
        write_day(&flows, "2026-09-03.jsonl", &[exec_line("m.task.t", "exec-a", 1), exec_line("m.task.t", "exec-b", 1)]);
        let r = sync_at(&flows, &store, None).unwrap();
        assert_eq!((r.created, r.present), (2, 0), "{r:?}");
        assert!(store.join("exec-a").join("1").exists() && store.join("exec-b").join("1").exists());
        assert!(!store.join("m.task.t").exists(), "the session is not the address");
        assert_eq!(load_at(&store, "exec-b", 1).unwrap().unwrap().key, "exec-b/1");
    }

    #[test]
    fn a_record_naming_no_execution_is_not_replayed() {
        let tmp = TempDir::new().unwrap();
        let (flows, store) = (tmp.path().join("flows"), tmp.path().join("findings"));
        let mut nameless: serde_json::Value =
            serde_json::from_str(&flow_line("sess-old", "create_finding", true, Some(serde_json::json!({"file": "a.ts"})), Some(3))).unwrap();
        nameless.as_object_mut().unwrap().remove("execution_id");
        write_day(&flows, "2026-09-03.jsonl", &[nameless.to_string()]);
        materialize(&store, &rec_at("sess-old", 3, "2026-09-03T01:00:00Z")).unwrap();
        let r = sync_at(&flows, &store, None).unwrap();
        assert_eq!((r.created, r.present, r.skipped_no_emission), (0, 0, 1), "{r:?}");
        assert_eq!(load_at(&store, "sess-old", 3).unwrap().unwrap().key, "sess-old/3", "the stored finding is untouched");
    }

    #[test]
    fn a_pre_4_0_finding_record_still_reads() {
        let tmp = TempDir::new().unwrap();
        let old = r#"{"key":"sess-x/2","dispatch":"sess-x","seq":2,"ts":"t","tool_name":"create_finding",
            "proposer":{"handle":"h","model":"m"},"context":null,"emitted":{},"schema_version":"1"}"#;
        let dir = tmp.path().join("sess-x/2");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("finding.json"), old).unwrap();
        let by_load = load_at(tmp.path(), "sess-x", 2).unwrap().unwrap();
        assert_eq!((by_load.execution.as_str(), by_load.key.as_str()), ("sess-x", "sess-x/2"));
        assert_eq!(load_all_at(tmp.path()).unwrap()[0].execution, "sess-x");
        assert_eq!(std::fs::read_to_string(dir.join("finding.json")).unwrap(), old, "nothing is written back");
    }

    #[test]
    fn sync_at_filters_day_files_by_since_and_refuses_a_non_date() {
        let tmp = TempDir::new().unwrap();
        let flows = tmp.path().join("flows");
        let store = tmp.path().join("findings");
        let emitted = || Some(serde_json::json!({"file": "a.ts"}));
        write_day(&flows, "2026-09-01.jsonl", &[flow_line("sess-old", "create_finding", true, emitted(), Some(1))]);
        write_day(&flows, "2026-09-03.jsonl", &[flow_line("sess-new", "create_finding", true, emitted(), Some(1))]);

        let r = sync_at(&flows, &store, Some("2026-09-02")).unwrap();
        assert_eq!(r.created, 1, "only the day files at or after --since: {r:?}");
        assert!(store.join("sess-new").exists() && !store.join("sess-old").exists());

        let err = sync_at(&flows, &store, Some("last tuesday")).unwrap_err();
        assert!(format!("{err:#}").contains("YYYY-MM-DD"), "the error names the shape: {err:#}");

        assert_eq!(sync_at(&tmp.path().join("nope"), &store, None).unwrap(), SyncReport::default());
    }


    fn finding_at(file: &str, line: u64) -> FindingRecord {
        build_record(
            "exec-1",
            1,
            "2026-09-05T01:00:00Z".to_string(),
            "create_finding",
            proposer(),
            Scope::default(),
            Some(ctx(serde_json::json!({"source": "app"}))),
            serde_json::json!({"file": file, "line": line}),
        )
    }

    fn spans() -> serde_json::Value {
        serde_json::json!([
            {"file": "src/a.ts", "start": 1, "end": 20},
            {"file": "src/b.ts", "start": 30, "end": 60}
        ])
    }

    fn site_of(file: &str, line: u64) -> Option<ContextSite> {
        let mut r = finding_at(file, line);
        stamp_site(&mut r, &spans());
        r.context.and_then(|c| c.site)
    }

    #[test]
    fn a_finding_inside_a_span_gets_that_span_as_its_site() {
        assert_eq!(
            site_of("src/b.ts", 42),
            Some(ContextSite { file: "src/b.ts".into(), start: 30, end: 60 })
        );
    }

    #[test]
    fn the_span_bounds_are_inclusive_at_both_ends() {
        assert!(site_of("src/b.ts", 30).is_some(), "line == start");
        assert!(site_of("src/b.ts", 60).is_some(), "line == end");
        assert!(site_of("src/b.ts", 29).is_none(), "one before start");
        assert!(site_of("src/b.ts", 61).is_none(), "one past end");
    }

    #[test]
    fn the_file_has_to_match_not_only_the_line() {
        assert_eq!(site_of("src/c.ts", 42), None);
    }

    #[test]
    fn a_finding_with_no_location_or_no_context_is_left_alone() {
        let mut r = finding_at("src/b.ts", 42);
        r.emitted = serde_json::json!({"file": "src/b.ts"});
        stamp_site(&mut r, &spans());
        assert!(r.context.and_then(|c| c.site).is_none(), "no line, no site");
        let mut r = finding_at("src/b.ts", 42);
        r.context = None;
        stamp_site(&mut r, &spans());
        assert!(r.context.is_none(), "an absent context is not turned into one");
    }

    #[test]
    fn a_finding_with_a_wrong_typed_context_still_loads() {
        let tmp = TempDir::new().unwrap();
        for (seq, context) in [(1, serde_json::json!({"unit": 7, "source": "app"})), (2, serde_json::json!("odd"))] {
            let mut raw = serde_json::to_value(rec_at("sess-ctx", seq, "2026-09-03T01:00:00Z")).unwrap();
            raw["context"] = context;
            let dir = tmp.path().join("sess-ctx").join(seq.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("finding.json"), raw.to_string()).unwrap();
        }
        let all = load_all_at(tmp.path()).unwrap();
        assert_eq!(all.len(), 2, "both findings load");
        assert_eq!(all[0].context.as_ref().and_then(|c| c.source.as_deref()), Some("app"), "the good key survives");
        assert!(all[0].context.as_ref().is_some_and(|c| c.unit.is_none()));
        assert!(all[1].context.is_none());
    }

    /// Operator-run, ignored in CI: `DARKMUX_ROUNDTRIP_FINDINGS=~/.darkmux/findings cargo nextest run
    /// -p darkmux-crew --run-ignored only real_findings`.
    #[test]
    #[ignore = "reads an operator's own findings store: set DARKMUX_ROUNDTRIP_FINDINGS"]
    fn real_findings_round_trip_through_the_typed_record() {
        let root = std::env::var("DARKMUX_ROUNDTRIP_FINDINGS").expect("names a findings directory");
        let (mut n, mut with_context, mut bad) = (0, 0, Vec::new());
        for exec in std::fs::read_dir(&root).unwrap().flatten() {
            for seq in std::fs::read_dir(exec.path()).into_iter().flatten().flatten() {
                let Ok(body) = std::fs::read_to_string(seq.path().join("finding.json")) else { continue };
                let raw: serde_json::Value = serde_json::from_str(&body).unwrap();
                let rec: FindingRecord = serde_json::from_str(&body).unwrap_or_else(|e| panic!("{}: {e}", seq.path().display()));
                n += 1;
                with_context += usize::from(rec.context.is_some());
                // An old record has no `execution` and the loader derives one, so only `context` is compared.
                if serde_json::to_value(&rec).unwrap()["context"] != raw["context"] {
                    bad.push(seq.path().display().to_string());
                }
            }
        }
        println!("findings {n}, with a context {with_context}, mismatches {}", bad.len());
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(n > 0);
    }

    #[test]
    fn materialize_crash_before_commit_leaves_no_record_then_retry_creates() {
        let tmp = TempDir::new().unwrap();
        let rec = rec_at("sess-crash", 1, "2026-09-03T01:00:00Z");
        let path = record_path_at(tmp.path(), "sess-crash", 1);
        let err = materialize_with(tmp.path(), &rec, || anyhow::bail!("injected crash")).unwrap_err();
        assert!(format!("{err:#}").contains("injected crash"), "{err:#}");
        assert!(!path.exists(), "a crashed write must not leave finding.json");
        assert!(std::fs::read_dir(path.parent().unwrap()).unwrap().next().is_none(), "temp orphan left");
        assert_eq!(materialize(tmp.path(), &rec).unwrap(), Materialized::Created);
        let loaded = load_at(tmp.path(), "sess-crash", 1).unwrap().unwrap();
        assert_eq!(loaded.seq, rec.seq);
    }

    #[test]
    fn materialize_refuses_second_write_and_keeps_original() {
        let tmp = TempDir::new().unwrap();
        let first = rec_at("sess-once", 1, "2026-09-03T01:00:00Z");
        assert_eq!(materialize(tmp.path(), &first).unwrap(), Materialized::Created);
        let path = record_path_at(tmp.path(), "sess-once", 1);
        let original = std::fs::read(&path).unwrap();
        let mut other = rec_at("sess-once", 1, "2026-09-03T02:00:00Z");
        other.emitted = "different".into();
        assert_eq!(materialize(tmp.path(), &other).unwrap(), Materialized::AlreadyPresent);
        // The race: the target appears after the pre-check; the commit must refuse.
        let body = serde_json::to_string_pretty(&other).unwrap();
        let committed = crate::lifecycle::commit_write_once(&path, body.as_bytes(), || Ok(())).unwrap();
        assert_eq!(committed, crate::lifecycle::Committed::AlreadyPresent);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "temp orphan left");
    }

    #[test]
    fn materialize_concurrent_writers_do_not_share_a_temp_file() {
        let tmp = TempDir::new().unwrap();
        let rec = rec_at("sess-race", 1, "2026-09-03T01:00:00Z");
        let created = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    let r = materialize_with(tmp.path(), &rec, || {
                        std::thread::yield_now();
                        Ok(())
                    })
                    .unwrap();
                    if r == Materialized::Created {
                        created.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                });
            }
        });
        assert_eq!(created.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(load_at(tmp.path(), "sess-race", 1).unwrap().is_some());
        let path = record_path_at(tmp.path(), "sess-race", 1);
        assert_eq!(std::fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn link_unsupported_is_only_unsupported_or_denied() {
        use std::io::{Error, ErrorKind};
        assert!(crate::lifecycle::link_unsupported(&Error::from(ErrorKind::Unsupported)));
        assert!(!crate::lifecycle::link_unsupported(&Error::from(ErrorKind::AlreadyExists)));
        assert!(!crate::lifecycle::link_unsupported(&Error::from(ErrorKind::NotFound)));
    }

    #[test]
    fn create_new_fallback_refuses_existing_target() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("finding.json");
        assert_eq!(crate::lifecycle::create_new_in_place(&p, b"first").unwrap(), crate::lifecycle::Committed::Created);
        assert_eq!(crate::lifecycle::create_new_in_place(&p, b"second").unwrap(), crate::lifecycle::Committed::AlreadyPresent);
        assert_eq!(std::fs::read(&p).unwrap(), b"first");
    }

    #[test]
    fn create_new_fallback_reports_a_failed_write_as_an_error_not_already_present() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("no-such-dir").join("finding.json");
        let err = crate::lifecycle::create_new_in_place(&p, b"first").unwrap_err();
        assert!(format!("{err:#}").contains("creating"), "{err:#}");
        assert!(!p.exists());
    }

    #[test]
    fn link_less_filesystem_falls_back_and_stays_write_once() {
        use std::io::{Error, ErrorKind};
        for kind in [ErrorKind::Unsupported, ErrorKind::PermissionDenied] {
            let tmp = TempDir::new().unwrap();
            let p = tmp.path().join("finding.json");
            let refuse = |_: &std::path::Path, _: &std::path::Path| Err(Error::from(kind));
            let first = crate::lifecycle::commit_write_once_with(&p, b"first", || Ok(()), refuse).unwrap();
            assert_eq!(first, crate::lifecycle::Committed::Created, "{kind:?}");
            assert_eq!(std::fs::read(&p).unwrap(), b"first", "{kind:?}");
            let refuse = |_: &std::path::Path, _: &std::path::Path| Err(Error::from(kind));
            let second = crate::lifecycle::commit_write_once_with(&p, b"second", || Ok(()), refuse).unwrap();
            assert_eq!(second, crate::lifecycle::Committed::AlreadyPresent, "{kind:?}");
            assert_eq!(std::fs::read(&p).unwrap(), b"first", "{kind:?}");
            assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1, "temp file left behind");
        }
    }

    #[test]
    fn other_link_errors_do_not_fall_back() {
        use std::io::{Error, ErrorKind};
        let tmp = TempDir::new().unwrap();
        let p = tmp.path().join("finding.json");
        let boom = |_: &std::path::Path, _: &std::path::Path| Err(Error::from(ErrorKind::NotFound));
        assert!(crate::lifecycle::commit_write_once_with(&p, b"x", || Ok(()), boom).is_err());
        assert!(!p.exists());
    }
}
