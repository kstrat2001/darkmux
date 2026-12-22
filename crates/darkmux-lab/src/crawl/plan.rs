//! Crawl planning: a materialized workspace becomes a deterministic plan of work units with token
//! estimates. No model dispatch happens here. Why: #1959.

use darkmux_crew::workspace_spec::{glob, Materialized, MaterializedSource};
use darkmux_crew::rules::{Rule, RuleKind};
use darkmux_crew::step_config::PlanCommon;
use darkmux_crew::step_kinds::patterns::plan_sites;
use crate::crawl::semver::{prerelease_tag, range_admits};
use anyhow::{Context, Result};
use regex::Regex;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Stays 1.1 although `source_kind` was added: tree plans omit that field, and the crawl-plan golden
/// pins this string. Why: #2310.
pub const PLAN_SCHEMA_VERSION: &str = "1.1";

/// Owned by `darkmux-trajectory` so the hosted budget and a crawl unit estimate tokens the same way. Why: #3953.
pub use darkmux_trajectory::{estimate_tokens, CHARS_PER_TOKEN};

/// Larger files are skipped and recorded, never truncated. Why: #1959.
pub const MAX_FILE_BYTES: u64 = 512 * 1024;

/// Defaults for `PlanParams`; `mission launch crawl` can override them with `--param`. Why: #2190.
pub const MAX_SITES_PER_UNIT: usize = 40;
pub const MAX_SITE_TOKENS_PER_UNIT: usize = 16_000;
/// Not operator-settable: only `site` units were seen to stall on a large read (#2190). Why: #3953.
pub const MAX_EDGE_SITES_PER_UNIT: usize = 80;

/// Sizing for `site` units: whichever limit is reached first starts a new unit. Why: #2190.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanParams {
    pub max_sites_per_unit: usize,
    pub max_est_tokens_per_unit: usize,
}

impl Default for PlanParams {
    fn default() -> Self {
        Self { max_sites_per_unit: MAX_SITES_PER_UNIT, max_est_tokens_per_unit: MAX_SITE_TOKENS_PER_UNIT }
    }
}

/// Shared by `crawl.plan` and `plan.sites` so both read `--param` text values the same way. Why: #2310.
pub fn plan_params(common: &PlanCommon, step_id: &str, kind: &str) -> Result<(PlanParams, bool)> {
    let mut params = PlanParams::default();
    if let Some(sizing) = &common.sizing {
        let (sites, tokens) = sizing.limits().map_err(|v| anyhow::anyhow!("step `{step_id}`: `{kind}` {v}"))?;
        params.max_sites_per_unit = sites.unwrap_or(params.max_sites_per_unit);
        params.max_est_tokens_per_unit = tokens.unwrap_or(params.max_est_tokens_per_unit);
    }
    Ok((params, !common.no_fetch.is_some_and(|f| f.0)))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Site {
    pub file: String,
    pub line: usize,
    pub start: usize,
    pub end: usize,
    /// Every 1-indexed hit line that merged into this span, in ascending
    /// order — `line` is always `hits[0]`. Overlapping/adjacent windows
    /// merge into one site (see `merge_windows`), which used to discard
    /// every hit but the first; a reviewer (or the model) reading `sites`
    /// alone had no way to tell "one hit, wide window" from "several hits,
    /// merged span" (#1959 finding 9). Additive field — every existing
    /// reader of `line`/`start`/`end` is unaffected.
    pub hits: Vec<usize>,
}

/// A read unit's file list entry: a whole file (serializes as a bare
/// string) or a line range within one oversized file (serializes as an
/// object). `untagged` gives exactly the two JSON shapes the packet-1
/// contract specifies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(untagged)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum ReadFileEntry {
    Whole(String),
    Range { file: String, start: usize, end: usize },
}

/// One work unit. Internally tagged on `kind` — serializes as a flat
/// object, e.g. `{"kind":"site","id":"u-0001",...}`, matching the
/// packet-1 plan.json contract exactly.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub enum Unit {
    Site {
        id: String,
        rule: String,
        source: String,
        sites: Vec<Site>,
        est_tokens: usize,
    },
    Read {
        id: String,
        rules: Vec<String>,
        source: String,
        files: Vec<ReadFileEntry>,
        est_tokens: usize,
    },
    Edge {
        id: String,
        rule: String,
        source: String,
        library: String,
        package: String,
        pinned: String,
        library_version: String,
        range_admits: bool,
        sites: Vec<Site>,
        /// The library source's tree root the surface below was resolved
        /// against — lets a downstream dispatch open the exact files
        /// `library_surface` names without re-deriving the path (#1959
        /// finding 4).
        library_tree: PathBuf,
        /// The library's package.json entry points (`main`, `module`,
        /// `types`/`typings`, every string reachable under `exports`) plus
        /// any top-level `CHANGELOG*` file, relative to `library_tree`,
        /// filtered to paths that actually exist and deduplicated. This —
        /// not the library's whole tree — is what the model is asked to
        /// read alongside the consumer's import sites; see the
        /// `stale-consumer` rule prose for why the `no_match`/`why_hint`
        /// wording is scoped to exactly these files.
        library_surface: Vec<String>,
        /// Set when `library_surface` came back empty — names why, so an
        /// operator reading the plan doesn't mistake "found nothing" for
        /// "didn't look".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        est_tokens: usize,
    },
}

impl Unit {
    pub fn id(&self) -> &str {
        match self {
            Unit::Site { id, .. } | Unit::Read { id, .. } | Unit::Edge { id, .. } => id,
        }
    }
    pub fn est_tokens(&self) -> usize {
        match self {
            Unit::Site { est_tokens, .. }
            | Unit::Read { est_tokens, .. }
            | Unit::Edge { est_tokens, .. } => *est_tokens,
        }
    }
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PlanSource {
    pub id: String,
    pub sha: String,
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub tree: PathBuf,
    /// Total regular files found under this source's tree (before any
    /// rule's glob filtering) — the CLI table's `files_walked` column.
    pub files_walked: usize,
    /// Files the workspace spec's include/exclude left out of this source —
    /// out of scope, counted, never listed (#1959).
    #[serde(default)]
    pub out_of_scope: usize,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct SkippedEntry {
    pub reason: String,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Every manifest edge this plan attempted, whether or not it produced a
/// unit — the ledger that shows an edge WAS checked even when its range
/// admits the library version (or the check was inconclusive).
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct EdgeLedgerEntry {
    pub consumer: String,
    pub library: String,
    pub package: String,
    pub pinned: Option<String>,
    pub library_version: Option<String>,
    /// `Some(false)` -> a unit was produced. `Some(true)` -> the range
    /// admits the library version, no unit. `None` -> unsupported range
    /// syntax, an unresolved package/version, or an unsupported ecosystem —
    /// see `note`.
    pub range_admits: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct RuleTotal {
    pub units: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sites: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<usize>,
    /// True when at least one of this rule's `read` units is SHARED with
    /// another active read rule (the single combined read pass groups
    /// files by their exact ruleset — see `collect_read_units` — so two
    /// rules matching the same file share its unit, and thus its
    /// `est_tokens`). Surfaced so the CLI table's per-rule sums don't read
    /// as double-counting the plan's own `totals.est_tokens` (#1959
    /// finding 17). Always `false` for `site`/`edge` rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    pub est_tokens: usize,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, Default)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Totals {
    pub units: usize,
    pub est_tokens: usize,
    pub by_rule: BTreeMap<String, RuleTotal>,
    pub skipped: Vec<SkippedEntry>,
    pub edges: Vec<EdgeLedgerEntry>,
}

/// `Deserialize` (#1959 packet 2) covers this struct and every type it
/// contains (`PlanSource`/`SkippedEntry`/`EdgeLedgerEntry`/`RuleTotal`/
/// `Totals`), so a plan a `crawl.plan` step wrote reads back: each
/// `dispatch.unit` step reads the plan its config names
/// (`Output::<Plan>::read`, which checks the content id before the body),
/// and the run's summary reads every `plan/<rule>.json` the run wrote. No
/// wire-format change: every field this crate writes reads back unchanged.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct Plan {
    pub schema_version: String,
    pub workspace: String,
    pub planned_at: String,
    pub sources: Vec<PlanSource>,
    pub units: Vec<Unit>,
    pub totals: Totals,
    /// (#2298, plan schema 1.1) The rule ids this plan was cut for — one
    /// entry when a `crawl.plan` step planned a single rule, the whole set
    /// when the launcher planned them together. Lenient on read: a 1.0 plan
    /// has none recorded.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    /// (#2298, plan schema 1.1) The sizing knobs the units were packed
    /// under, so a plan is self-describing for later comparison. Lenient on
    /// read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<PlanParamsRecord>,
    /// (#2310 P4c — additive, NOT a `PLAN_SCHEMA_VERSION` bump; see that
    /// constant's own doc for why) Which [`plan_sites_step`]
    /// (`crate::crawl::plan_sites_step`) strategy produced this plan —
    /// `"diff"` from `plan::plan_diff_rule`. `None`/omitted from every
    /// `plan()`/`plan_with_params` plan (the tree-walk path `crawl.plan`
    /// and `plan.sites`'s own `"source": "tree"` both still call), so a
    /// reader cannot distinguish "planned by the tree strategy" from "this
    /// plan predates the field" — which is fine, because nothing needs to
    /// today: `dispatch.unit` reads a `Plan` the same way regardless of what
    /// planned it. A future consumer that DOES need to tell tree from
    /// pre-field-tree apart is the moment this earns its own real minor
    /// bump, together with a deliberate golden update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_kind: Option<String>,
}

/// (#2298) The serialized form of [`PlanParams`] a plan records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(export, export_to = "../../../ui/src/types/generated/"))]
pub struct PlanParamsRecord {
    pub max_sites_per_unit: usize,
    pub max_est_tokens_per_unit: usize,
}

impl From<PlanParams> for PlanParamsRecord {
    fn from(p: PlanParams) -> Self {
        Self { max_sites_per_unit: p.max_sites_per_unit, max_est_tokens_per_unit: p.max_est_tokens_per_unit }
    }
}

/// Asks git itself, so nested `.gitattributes` and pattern rules resolve as they do on GitHub. Why: #3180.
fn linguist_generated(tree: &Path, all: &[String]) -> HashSet<String> {
    use std::io::Write;
    use std::process::Stdio;
    if all.is_empty() {
        return HashSet::new();
    }
    let child = darkmux_types::host_git::HostGit::trusted(tree)
        .command(&["check-attr", "-z", "--stdin", "linguist-generated"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return HashSet::new() };
    // Written from a thread: a large tree would otherwise deadlock on git's output pipe. Why: #3180.
    let input = all.join("\0") + "\0";
    let writer = child.stdin.take().map(|mut stdin| std::thread::spawn(move || stdin.write_all(input.as_bytes())));
    let Ok(out) = child.wait_with_output() else { return HashSet::new() };
    if !writer.is_some_and(|w| matches!(w.join(), Ok(Ok(())))) {
        return HashSet::new();
    }
    if !out.status.success() {
        return HashSet::new();
    }
    // `-z` output: `<path> NUL <attribute> NUL <value> NUL`, per path.
    let fields: Vec<&[u8]> = out.stdout.split(|b| *b == 0).collect();
    fields
        .chunks_exact(3)
        .filter(|f| matches!(f[2], b"set" | b"true"))
        .map(|f| String::from_utf8_lossy(f[0]).into_owned())
        .collect()
}

/// Each file is read from disk once, however many rules match it. Why: #1959.
struct SourceFiles {
    tree: PathBuf,
    all: Vec<String>,
    content: HashMap<String, Option<Rc<String>>>,
    /// `None` reads any size: a diff plan keeps only windows around the hunks. Why: #3171.
    max_bytes: Option<u64>,
    /// Marked `linguist-generated`, so a diff plan skips them. Empty for a tree walk. Why: #3180.
    generated: HashSet<String>,
}

impl SourceFiles {
    /// `all` is already filtered by the workspace spec; a rule's own globs filter on top of it. Why: #1959.
    fn new(tree: &Path, all: Vec<String>) -> Self {
        Self {
            tree: tree.to_path_buf(),
            all,
            content: HashMap::new(),
            max_bytes: Some(MAX_FILE_BYTES),
            generated: HashSet::new(),
        }
    }

    /// No size cap, because it dropped changed files from reviews (#3171). Generated files are skipped:
    /// reading bundles dominated the cost of a review (#3180).
    fn for_diff(tree: &Path, all: Vec<String>) -> Self {
        let generated = linguist_generated(tree, &all);
        Self { max_bytes: None, generated, ..Self::new(tree, all) }
    }

    fn matching(&self, applies_to: &[String], exclude: &[String]) -> Vec<String> {
        self.all
            .iter()
            .filter(|f| glob::applies(applies_to, exclude, f))
            .cloned()
            .collect()
    }

    fn skip_generated(&mut self, rel: &str, skipped: &mut Vec<SkippedEntry>, source_id: &str) -> bool {
        if !self.generated.contains(rel) {
            return false;
        }
        skipped.push(SkippedEntry {
            reason: "generated (`linguist-generated` in .gitattributes)".to_string(),
            file: rel.to_string(),
            source: Some(source_id.to_string()),
        });
        self.content.insert(rel.to_string(), None);
        true
    }

    fn read_whole(&self, rel: &str) -> Result<String, String> {
        let full = self.tree.join(rel);
        let meta = fs::metadata(&full).map_err(|e| format!("stat error: {e}"))?;
        if self.max_bytes.is_some_and(|max| meta.len() > max) {
            return Err(format!("exceeds {MAX_FILE_BYTES} bytes ({} bytes)", meta.len()));
        }
        let bytes = fs::read(&full).map_err(|e| format!("read error: {e}"))?;
        String::from_utf8(bytes).map_err(|_| "not valid UTF-8".to_string())
    }

    fn get(&mut self, rel: &str, skipped: &mut Vec<SkippedEntry>, source_id: &str) -> Option<Rc<String>> {
        if let Some(v) = self.content.get(rel) {
            return v.clone();
        }
        if self.skip_generated(rel, skipped, source_id) {
            return None;
        }
        let result = match self.read_whole(rel) {
            Ok(text) => Some(Rc::new(text)),
            Err(reason) => {
                skipped.push(SkippedEntry { reason, file: rel.to_string(), source: Some(source_id.to_string()) });
                None
            }
        };
        self.content.insert(rel.to_string(), result.clone());
        result
    }
}

/// `hits` must be sorted ascending; a merged span keeps every hit line, not only the first. Why: #1959.
fn merge_windows(hits: &[usize], window: usize, total_lines: usize) -> Vec<(usize, usize, usize, Vec<usize>)> {
    let clamp_end = total_lines.max(1);
    let mut spans: Vec<(usize, usize, usize, Vec<usize>)> = Vec::new();
    for &h in hits {
        let s = h.saturating_sub(window).max(1);
        let e = (h + window).min(clamp_end);
        match spans.last_mut() {
            Some(last) if s <= last.1 + 1 => {
                last.1 = last.1.max(e);
                last.3.push(h);
            }
            _ => spans.push((s, e, h, vec![h])),
        }
    }
    spans
}

fn window_text(lines: &[&str], start: usize, end: usize) -> String {
    lines[start.saturating_sub(1)..end.min(lines.len())].join("\n")
}

fn next_unit_id(seq: &mut usize) -> String {
    let id = format!("u-{seq:04}");
    *seq += 1;
    id
}

/// Deterministic for a fixed set of trees: files come sorted and unit ids follow a fixed pass order.
/// Why: #1959.
pub fn plan(materialized: &Materialized, rules: &[Rule]) -> Result<Plan> {
    plan_with_params(materialized, rules, PlanParams::default())
}

pub fn plan_with_params(materialized: &Materialized, rules: &[Rule], params: PlanParams) -> Result<Plan> {
    // Size and read-error skips are added below: `materialize` never reads file contents. Why: #1959.
    let mut skipped: Vec<SkippedEntry> = materialized
        .skipped
        .iter()
        .map(|sf| SkippedEntry {
            reason: sf.reason.clone(),
            file: sf.relative_path.clone(),
            source: Some(sf.source_id.clone()),
        })
        .collect();
    let mut files_by_id: BTreeMap<String, SourceFiles> = BTreeMap::new();
    for s in &materialized.sources {
        let files = materialized.files.get(&s.id).cloned().unwrap_or_default();
        files_by_id.insert(s.id.clone(), SourceFiles::new(&s.tree, files));
    }

    let mut units: Vec<Unit> = Vec::new();
    let mut unit_seq: usize = 1;

    for rule in rules.iter().filter(|r| r.kind == RuleKind::Site) {
        for source in &materialized.sources {
            let files = files_by_id.get_mut(&source.id).expect("source resolved");
            units.extend(collect_site_units(rule, source, files, &mut skipped, &mut unit_seq, &params)?);
        }
    }

    let read_rules: Vec<&Rule> = rules.iter().filter(|r| r.kind == RuleKind::Read).collect();
    if !read_rules.is_empty() {
        for source in &materialized.sources {
            let files = files_by_id.get_mut(&source.id).expect("source resolved");
            units.extend(collect_read_units(&read_rules, source, files, &mut skipped, &mut unit_seq)?);
        }
    }

    let mut edge_ledger: Vec<EdgeLedgerEntry> = Vec::new();
    let sources_by_id: BTreeMap<String, &MaterializedSource> =
        materialized.sources.iter().map(|s| (s.id.clone(), s)).collect();
    for rule in rules.iter().filter(|r| r.kind == RuleKind::Edge) {
        for edge in &materialized.edges {
            let (Some(_consumer), Some(_library)) =
                (sources_by_id.get(&edge.consumer), sources_by_id.get(&edge.library))
            else {
                // Reached only when a caller passes fewer sources than the edges name.
                continue;
            };
            let library = sources_by_id[&edge.library];

            let ecosystem = rule.edge.as_ref().map(|e| e.ecosystem.as_str()).unwrap_or("npm");
            if ecosystem != "npm" {
                edge_ledger.push(EdgeLedgerEntry {
                    consumer: edge.consumer.clone(),
                    library: edge.library.clone(),
                    package: edge.package.clone(),
                    pinned: None,
                    library_version: None,
                    range_admits: None,
                    note: Some(format!(
                        "ecosystem '{ecosystem}' not supported by rule '{}' — only the npm ecosystem is supported",
                        rule.id
                    )),
                });
                continue;
            }

            let consumer_pkg = read_package_json(&sources_by_id[&edge.consumer].tree);
            let library_pkg = read_package_json(&library.tree);
            let pinned = consumer_pkg.as_ref().ok().and_then(|v| pinned_range(v, &edge.package));
            let lib_version = library_pkg.as_ref().ok().and_then(package_version);

            let (admits, mut note) = match (&pinned, &lib_version) {
                (Some(p), Some(v)) => match range_admits(p, v) {
                    Some(b) => (Some(b), None),
                    None => (None, Some(format!("unsupported range syntax '{p}' — skipped"))),
                },
                (None, _) => (
                    None,
                    Some(format!(
                        "package '{}' not found in {}'s dependencies/devDependencies/peerDependencies/optionalDependencies",
                        edge.package, edge.consumer
                    )),
                ),
                (_, None) => (
                    None,
                    Some(format!("no `version` found in {}'s package.json", edge.library)),
                ),
            };
            // The range check reads a prerelease as its release-line core version; the note says so. Why: #1959.
            if note.is_none() {
                if let Some(v) = &lib_version {
                    if let Some(tag) = prerelease_tag(v) {
                        note = Some(format!("prerelease `{tag}` ignored for the range check"));
                    }
                }
            }

            edge_ledger.push(EdgeLedgerEntry {
                consumer: edge.consumer.clone(),
                library: edge.library.clone(),
                package: edge.package.clone(),
                pinned: pinned.clone(),
                library_version: lib_version.clone(),
                range_admits: admits,
                note,
            });

            if admits != Some(false) {
                continue;
            }

            // The model reads the library's entry surface, not its whole tree. Resolved once and reused by every
            // batch of this edge. Why: #1959.
            let (surface_rels, surface_note) = resolve_library_surface(&library.tree, &mut skipped, &edge.library);

            if surface_rels.is_empty() {
                // Nothing to compare, so no unit: the edge still counts as checked, with the reason in its note.
                // Why: #1959.
                if let Some(entry) = edge_ledger.last_mut() {
                    const NO_UNIT: &str = "no unit emitted: nothing to compare against";
                    let mut parts: Vec<String> = Vec::new();
                    if let Some(existing) = entry.note.take() {
                        parts.push(existing);
                    }
                    if let Some(sn) = &surface_note {
                        parts.push(sn.clone());
                    }
                    parts.push(NO_UNIT.to_string());
                    entry.note = Some(parts.join("; "));
                }
                continue;
            }

            let mut surface_tokens = 0usize;
            {
                let lib_files = files_by_id.get_mut(&edge.library).expect("library resolved");
                for rel in &surface_rels {
                    if let Some(text) = lib_files.get(rel, &mut skipped, &edge.library) {
                        surface_tokens += estimate_tokens(&text);
                    }
                }
            }

            let files = files_by_id.get_mut(&edge.consumer).expect("consumer resolved");
            let hits = collect_edge_import_sites(rule, &edge.package, files, &mut skipped, &edge.consumer)?;
            for batch in hits.chunks(MAX_EDGE_SITES_PER_UNIT) {
                let est_tokens: usize = batch.iter().map(|(_, tok)| *tok).sum::<usize>() + surface_tokens;
                units.push(Unit::Edge {
                    id: next_unit_id(&mut unit_seq),
                    rule: rule.id.clone(),
                    source: edge.consumer.clone(),
                    library: edge.library.clone(),
                    package: edge.package.clone(),
                    pinned: pinned.clone().unwrap_or_default(),
                    library_version: lib_version.clone().unwrap_or_default(),
                    range_admits: false,
                    sites: batch.iter().map(|(s, _)| s.clone()).collect(),
                    library_tree: library.tree.clone(),
                    library_surface: surface_rels.clone(),
                    note: surface_note.clone(),
                    est_tokens,
                });
            }
        }
    }

    let plan_sources: Vec<PlanSource> = materialized
        .sources
        .iter()
        .map(|s| PlanSource {
            id: s.id.clone(),
            sha: s.sha.clone(),
            git_ref: s.git_ref.clone(),
            tree: s.tree.clone(),
            files_walked: files_by_id.get(&s.id).map(|f| f.all.len()).unwrap_or(0),
            out_of_scope: materialized.out_of_scope.get(&s.id).copied().unwrap_or(0),
        })
        .collect();

    let totals = compute_totals(rules, &units, skipped, edge_ledger);

    Ok(Plan {
        schema_version: PLAN_SCHEMA_VERSION.to_string(),
        workspace: materialized.name.clone(),
        planned_at: darkmux_flow::ts_utc_now(),
        sources: plan_sources,
        units,
        totals,
        rules: rules.iter().map(|r| r.id.clone()).collect(),
        params: Some(params.into()),
        source_kind: None,
    })
}

fn compute_totals(
    rules: &[Rule],
    units: &[Unit],
    skipped: Vec<SkippedEntry>,
    edges: Vec<EdgeLedgerEntry>,
) -> Totals {
    let mut by_rule: BTreeMap<String, RuleTotal> = BTreeMap::new();
    // Seeded at zero, so a rule that matched nothing is told apart from one that never ran. Why: #1959.
    for rule in rules {
        by_rule.entry(rule.id.clone()).or_default();
    }
    for unit in units {
        match unit {
            Unit::Site { rule, sites, est_tokens, .. } => {
                let t = by_rule.entry(rule.clone()).or_default();
                t.units += 1;
                *t.sites.get_or_insert(0) += sites.len();
                t.est_tokens += est_tokens;
            }
            Unit::Read { rules, files, est_tokens, .. } => {
                // A unit shared by several read rules adds its tokens to each, so the per-rule sums can exceed the
                // total. Why: #1959.
                let shared = rules.len() > 1;
                for rid in rules {
                    let t = by_rule.entry(rid.clone()).or_default();
                    t.units += 1;
                    *t.files.get_or_insert(0) += files.len();
                    t.est_tokens += est_tokens;
                    t.shared = t.shared || shared;
                }
            }
            Unit::Edge { rule, sites, est_tokens, .. } => {
                let t = by_rule.entry(rule.clone()).or_default();
                t.units += 1;
                *t.sites.get_or_insert(0) += sites.len();
                t.est_tokens += est_tokens;
            }
        }
    }
    Totals {
        units: units.len(),
        est_tokens: units.iter().map(|u| u.est_tokens()).sum(),
        by_rule,
        skipped,
        edges,
    }
}

/// Every line of every file the rule admits is a candidate. Why: #2310.
struct TreeSource<'a> {
    rule: &'a Rule,
    files: &'a mut SourceFiles,
    skipped: &'a mut Vec<SkippedEntry>,
    source_id: &'a str,
}

impl plan_sites::SiteSource for TreeSource<'_> {
    fn files(&mut self) -> Result<Vec<plan_sites::SiteSourceFile>> {
        let matching = self.files.matching(&self.rule.applies_to, &self.rule.exclude);
        let mut out = Vec::with_capacity(matching.len());
        for rel in matching {
            let Some(content) = self.files.get(&rel, self.skipped, self.source_id) else { continue };
            let total = content.lines().count();
            out.push(plan_sites::SiteSourceFile { file: rel, content, candidates: (1..=total).collect() });
        }
        Ok(out)
    }
}

/// An empty prefilter plans nothing here and reads no file; for a diff it admits every hunk line.
/// Why: #2310.
fn collect_site_units(
    rule: &Rule,
    source: &MaterializedSource,
    files: &mut SourceFiles,
    skipped: &mut Vec<SkippedEntry>,
    unit_seq: &mut usize,
    params: &PlanParams,
) -> Result<Vec<Unit>> {
    if rule.prefilter.is_empty() {
        return Ok(Vec::new());
    }
    let regexes: Vec<Regex> = rule
        .prefilter
        .iter()
        .map(|p| Regex::new(p).with_context(|| format!("compiling prefilter for rule '{}': {p}", rule.id)))
        .collect::<Result<_>>()?;
    let mut tree_source = TreeSource { rule, files, skipped, source_id: &source.id };
    let planned = plan_sites::plan_site_units(
        &mut tree_source,
        &|line| regexes.iter().any(|re| re.is_match(line)),
        &plan_sites::SiteUnitParams {
            window: rule.window_or_default(),
            max_sites_per_unit: params.max_sites_per_unit,
            max_est_tokens_per_unit: params.max_est_tokens_per_unit,
            max_span_lines: None,
        },
        &estimate_tokens,
    )?;
    Ok(planned
        .into_iter()
        .map(|u| Unit::Site {
            id: next_unit_id(unit_seq),
            rule: rule.id.clone(),
            source: source.id.clone(),
            sites: u
                .sites
                .into_iter()
                .map(|s| Site { file: s.file, line: s.line, start: s.start, end: s.end, hits: s.hits })
                .collect(),
            est_tokens: u.est_tokens,
        })
        .collect())
}

/// A rule with no prefilter makes every hunk line a hit, so an uncapped hunk would be one unbounded
/// site. The cap is the width a single hit gets at the default window. Why: #2310.
const DEFAULT_DIFF_SPAN_CAP: usize = 2 * darkmux_crew::rules::DEFAULT_WINDOW + 1;

/// The diff says where to look and the tree says what is there, so the tree must be checked out at the
/// diff's head. Why: #2310.
struct DiffSource<'a> {
    files: &'a mut SourceFiles,
    skipped: &'a mut Vec<SkippedEntry>,
    source_id: &'a str,
    /// Path to new-side line number to the text the diff expects there, which `files` checks. Why: #3953.
    by_file: BTreeMap<String, BTreeMap<u32, String>>,
    /// Files in the tree that the diff never mentions: a count, never a list. Why: #1959.
    out_of_scope: usize,
    /// Files the diff names without hunks: a pure rename or a binary file. Why: #2310.
    diff_entries_without_hunks: usize,
    /// Paths the diff names that the tree lacks. Uncounted, a delete-only diff would read as a clean review.
    /// Why: #3953.
    diff_entries_absent_from_tree: usize,
}

impl<'a> DiffSource<'a> {
    fn new(files: &'a mut SourceFiles, skipped: &'a mut Vec<SkippedEntry>, source_id: &'a str, diff_text: &str) -> Self {
        let parsed = crate::lab::bundle::diff::parse_diff(diff_text);
        let mut by_file: BTreeMap<String, BTreeMap<u32, String>> = BTreeMap::new();
        for (path, hunks) in &parsed {
            let entry = by_file.entry(path.clone()).or_default();
            for h in hunks {
                // Exact: `parse_diff` builds `new_start` and `new_block` in the same walk.
                for (offset, text) in h.new_block.iter().enumerate() {
                    entry.insert(h.new_start + offset as u32, text.clone());
                }
            }
        }
        let mentioned = diff_git_header_paths(diff_text);
        let out_of_scope =
            files.all.iter().filter(|f| !by_file.contains_key(f.as_str()) && !mentioned.contains(f.as_str())).count();
        let diff_entries_without_hunks =
            files.all.iter().filter(|f| !by_file.contains_key(f.as_str()) && mentioned.contains(f.as_str())).count();
        let in_tree: std::collections::BTreeSet<&str> = files.all.iter().map(String::as_str).collect();
        let diff_entries_absent_from_tree =
            mentioned.iter().filter(|m| !in_tree.contains(m.as_str()) && !by_file.contains_key(m.as_str())).count();
        Self { files, skipped, source_id, by_file, out_of_scope, diff_entries_without_hunks, diff_entries_absent_from_tree }
    }

    fn out_of_scope(&self) -> usize {
        self.out_of_scope
    }

    fn diff_entries_without_hunks(&self) -> usize {
        self.diff_entries_without_hunks
    }

    fn diff_entries_absent_from_tree(&self) -> usize {
        self.diff_entries_absent_from_tree
    }
}

/// Includes the paths with no hunks (renames, binary files), which `parse_diff` drops. Why: #2310.
fn diff_git_header_paths(diff_text: &str) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for ln in diff_text.lines() {
        let Some(rest) = ln.strip_prefix("diff --git ") else { continue };
        // `a/` and `b/` are a dialect, not part of the path. The new side keeps its `b/` so `header_path` strips
        // and unquotes it exactly as it does for `parse_diff`. Why: #3953.
        let new_side = match rest.strip_prefix("a/").and_then(|r| r.find(" b/").map(|i| &r[i + 1..])) {
            Some(p) => p,
            None => match no_prefix_new_side(rest) {
                Some(new_side) => new_side,
                None => continue,
            },
        };
        if let Some(p) = crate::lab::bundle::diff::header_path(new_side) {
            out.insert(p);
        }
    }
    out
}

/// Distinct paths that look quoted but that `header_path` refuses to decode. No other counter sees them.
/// Why: #2310.
fn undecodable_header_paths(diff_text: &str) -> usize {
    let mut bad: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    for ln in diff_text.lines() {
        let new_side = if let Some(rest) = ln.strip_prefix("+++ ") {
            rest
        } else if let Some(rest) = ln.strip_prefix("diff --git ") {
            match rest.strip_prefix("a/").and_then(|r| r.find(" b/").map(|i| &r[i + 1..])) {
                Some(p) => p,
                None => match no_prefix_new_side(rest) {
                    Some(p) => p,
                    None => continue,
                },
            }
        } else {
            continue;
        };
        let new_side = new_side.split('\t').next().unwrap_or(new_side);
        let new_side = new_side.strip_suffix('\r').unwrap_or(new_side);
        if new_side.starts_with('"') && crate::lab::bundle::diff::header_path(new_side).is_none() {
            bad.insert(new_side);
        }
    }
    bad.len()
}

/// Ambiguous when a path holds a space, so two equal halves (no rename) are tried before the last space.
/// Why: #3953.
fn no_prefix_new_side(rest: &str) -> Option<&str> {
    let mid = rest.len() / 2;
    if rest.len() % 2 == 1 && rest.is_char_boundary(mid) && rest.as_bytes()[mid] == b' ' && rest[..mid] == rest[mid + 1..] {
        return Some(&rest[mid + 1..]);
    }
    rest.rsplit_once(' ').map(|(_, new_side)| new_side)
}

impl plan_sites::SiteSource for DiffSource<'_> {
    /// Each hunk line is checked against the tree. A file that disagrees (wrong sha, stale mirror) is skipped
    /// by name, never planned. Why: #3953.
    fn files(&mut self) -> Result<Vec<plan_sites::SiteSourceFile>> {
        let mut out = Vec::with_capacity(self.by_file.len());
        for (rel, expected) in &self.by_file {
            if !self.files.all.iter().any(|f| f == rel) {
                self.skipped.push(SkippedEntry {
                    reason: "the diff names this file but the checked-out tree does not have it — wrong sha, or a rename the diff doesn't show?"
                        .to_string(),
                    file: rel.clone(),
                    source: Some(self.source_id.to_string()),
                });
                continue;
            }
            let Some(content) = self.files.get(rel, self.skipped, self.source_id) else { continue };
            // Line 0 is not a file line: indexing it panics in debug and loses every later file. Why: #3074.
            if expected.keys().any(|&line_no| line_no == 0) {
                self.skipped.push(SkippedEntry {
                    reason: "the diff numbers a hunk line at 0, which is not a file line — that hunk is malformed, so this file contributes no sites".to_string(),
                    file: rel.clone(),
                    source: Some(self.source_id.to_string()),
                });
                continue;
            }
            let lines: Vec<&str> = content.lines().collect();
            let mismatch = expected.iter().find(|(&line_no, text)| {
                let Some(idx) = (line_no as usize).checked_sub(1) else { return true };
                lines.get(idx).copied() != Some(text.as_str())
            });
            if let Some((line_no, _)) = mismatch {
                self.skipped.push(SkippedEntry {
                    reason: format!(
                        "the checked-out tree disagrees with the diff at line {line_no} — this looks like the wrong checkout (a different sha than the diff was cut against)"
                    ),
                    file: rel.clone(),
                    source: Some(self.source_id.to_string()),
                });
                continue;
            }
            let candidates: Vec<usize> = expected.keys().map(|&n| n as usize).collect();
            out.push(plan_sites::SiteSourceFile { file: rel.clone(), content, candidates });
        }
        Ok(out)
    }
}

/// Checks `exclude` on its own: `glob::applies` rejects every file when `applies_to` is empty, which here
/// means every file the diff touches. Why: #3953.
struct FilteredDiffSource<'a, 'b> {
    inner: &'a mut DiffSource<'b>,
    applies_to: &'a [String],
    exclude: &'a [String],
}

impl plan_sites::SiteSource for FilteredDiffSource<'_, '_> {
    fn files(&mut self) -> Result<Vec<plan_sites::SiteSourceFile>> {
        let all = self.inner.files()?;
        let excluded = |f: &plan_sites::SiteSourceFile| self.exclude.iter().any(|p| glob::matches(p, &f.file));
        if self.applies_to.is_empty() {
            return Ok(all.into_iter().filter(|f| !excluded(f)).collect());
        }
        Ok(all.into_iter().filter(|f| glob::applies(self.applies_to, self.exclude, &f.file)).collect())
    }
}

/// `materialized` must hold exactly one source (a diff matches one tree at one sha), and only a `site`
/// rule has a meaning for hunks. Why: #2310.
pub fn plan_diff_rule(materialized: &Materialized, rule: &Rule, diff_text: &str, params: PlanParams) -> Result<Plan> {
    anyhow::ensure!(
        materialized.sources.len() == 1,
        "a diff-scoped plan needs exactly one workspace source (got {}) — a diff correlates to \
         one tree at one sha, not several",
        materialized.sources.len()
    );
    anyhow::ensure!(
        rule.kind == RuleKind::Site,
        "rule '{}' is `{:?}`-kind; a diff-scoped plan only supports `site`-kind rules \
         (DESIGN.md \"Hunks are natural windows\") — every rule this review catalog reuses from \
         the crawl must declare `scope: [\"diff\"]` (or omit `scope`) only if it is site-kind",
        rule.id,
        rule.kind
    );
    if !rule.applies_to_scope(darkmux_crew::rules::RuleScope::Diff) {
        let scope = serde_json::to_string(rule.scope_or_default()).unwrap_or_default();
        anyhow::bail!(
            "rule '{}' declares scope {scope} — a rule with no `diff` scope cannot be planned \
             against a diff",
            rule.id
        );
    }
    let source = &materialized.sources[0];
    let mut skipped: Vec<SkippedEntry> = materialized
        .skipped
        .iter()
        .map(|sf| SkippedEntry { reason: sf.reason.clone(), file: sf.relative_path.clone(), source: Some(sf.source_id.clone()) })
        .collect();
    let all = materialized.files.get(&source.id).cloned().unwrap_or_default();
    let files_walked = all.len();
    let mut files = SourceFiles::for_diff(&source.tree, all);

    let regexes: Vec<Regex> = rule
        .prefilter
        .iter()
        .map(|p| Regex::new(p).with_context(|| format!("compiling prefilter for rule '{}': {p}", rule.id)))
        .collect::<Result<_>>()?;
    // An empty prefilter makes every hunk line a candidate, the opposite of a tree walk. Why: #2310.
    let is_hit = |line: &str| regexes.is_empty() || regexes.iter().any(|re| re.is_match(line));

    // Refused on header presence, not on zero parsed files: delete-only, rename-only and binary-only diffs
    // are readable and honestly plan zero units. Why: #3953.
    let names_a_file = diff_text.lines().any(|l| l.starts_with("+++ ") || l.starts_with("diff --git "));
    if !diff_text.trim().is_empty() && !names_a_file {
        anyhow::bail!(
            "the diff has content but names no file — check the diff's dialect. darkmux reads \
             unified diffs: a `+++ <path>` header (the `b/` prefix and a trailing tab+timestamp \
             are both optional, so `git diff`, `git diff --no-prefix`, `diff -u` and `diff -Naur` \
             all work) or a `diff --git` header. Neither appears here — a `diff -c` context diff \
             or an `ed` script looks like this. Planning it would have produced zero units, which \
             is indistinguishable from rule '{}' finding nothing.",
            rule.id
        );
    }
    // Recorded so an empty diff never reads as a clean review of a real one. Why: #3953.
    if diff_text.trim().is_empty() {
        skipped.push(SkippedEntry {
            reason: format!("the diff was empty (diff_bytes: {}) — no file was reviewed", diff_text.len()),
            file: String::new(),
            source: Some(source.id.clone()),
        });
    }
    let mut diff_source = DiffSource::new(&mut files, &mut skipped, &source.id, diff_text);
    let entries_without_hunks = diff_source.diff_entries_without_hunks();
    let entries_absent_from_tree = diff_source.diff_entries_absent_from_tree();
    let mut filtered = FilteredDiffSource { inner: &mut diff_source, applies_to: &rule.applies_to, exclude: &rule.exclude };
    let planned = plan_sites::plan_site_units(
        &mut filtered,
        &is_hit,
        &plan_sites::SiteUnitParams {
            window: rule.window_or_default(),
            max_sites_per_unit: params.max_sites_per_unit,
            max_est_tokens_per_unit: params.max_est_tokens_per_unit,
            max_span_lines: Some(DEFAULT_DIFF_SPAN_CAP),
        },
        &estimate_tokens,
    )?;
    let out_of_scope = diff_source.out_of_scope();
    if entries_without_hunks > 0 {
        skipped.push(SkippedEntry {
            reason: format!(
                "the diff mentions {entries_without_hunks} file(s) with no hunks (a pure rename \
                 or a binary file) — nothing to plan a site from"
            ),
            file: String::new(),
            source: Some(source.id.clone()),
        });
    }
    if entries_absent_from_tree > 0 {
        skipped.push(SkippedEntry {
            reason: format!(
                "the diff names {entries_absent_from_tree} file(s) that are not in the workspace \
                 tree (deleted by this diff) — nothing to plan a site from"
            ),
            file: String::new(),
            source: Some(source.id.clone()),
        });
    }
    // A path that does not decode is otherwise invisible, and the plan reads as a clean review. Why: #2310.
    let undecodable = undecodable_header_paths(diff_text);
    if undecodable > 0 {
        skipped.push(SkippedEntry {
            reason: format!(
                "{undecodable} diff path(s) could not be decoded (a git-quoted path whose escapes \
                 do not assemble into valid UTF-8) — no file was bound, so nothing was planned \
                 from them"
            ),
            file: String::new(),
            source: Some(source.id.clone()),
        });
    }

    let units: Vec<Unit> = {
        let mut unit_seq: usize = 1;
        planned
            .into_iter()
            .map(|u| Unit::Site {
                id: next_unit_id(&mut unit_seq),
                rule: rule.id.clone(),
                source: source.id.clone(),
                sites: u
                    .sites
                    .into_iter()
                    .map(|s| Site { file: s.file, line: s.line, start: s.start, end: s.end, hits: s.hits })
                    .collect(),
                est_tokens: u.est_tokens,
            })
            .collect()
    };

    let rules = std::slice::from_ref(rule);
    let plan_sources = vec![PlanSource {
        id: source.id.clone(),
        sha: source.sha.clone(),
        git_ref: source.git_ref.clone(),
        tree: source.tree.clone(),
        files_walked,
        out_of_scope,
    }];
    let totals = compute_totals(rules, &units, skipped, Vec::new());

    Ok(Plan {
        schema_version: PLAN_SCHEMA_VERSION.to_string(),
        workspace: materialized.name.clone(),
        planned_at: darkmux_flow::ts_utc_now(),
        sources: plan_sources,
        units,
        totals,
        rules: rules.iter().map(|r| r.id.clone()).collect(),
        params: Some(params.into()),
        source_kind: Some("diff".to_string()),
    })
}

fn collect_read_units(
    read_rules: &[&Rule],
    source: &MaterializedSource,
    files: &mut SourceFiles,
    skipped: &mut Vec<SkippedEntry>,
    unit_seq: &mut usize,
) -> Result<Vec<Unit>> {
    // Grouped by exact ruleset, so a unit's `rules` holds for every file in it. Why: #3953.
    let mut file_ruleset: HashMap<String, Vec<String>> = HashMap::new();
    for rel in &files.all {
        let mut rs: Vec<String> = read_rules
            .iter()
            .filter(|r| glob::applies(&r.applies_to, &r.exclude, rel))
            .map(|r| r.id.clone())
            .collect();
        if rs.is_empty() {
            continue;
        }
        rs.sort();
        file_ruleset.insert(rel.clone(), rs);
    }

    let mut partitions: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
    for rel in &files.all {
        if let Some(rs) = file_ruleset.get(rel) {
            partitions.entry(rs.clone()).or_default().push(rel.clone());
        }
    }

    let mut out = Vec::new();
    for (ruleset, rel_files) in &partitions {
        let chunk_tokens = ruleset
            .iter()
            .filter_map(|rid| read_rules.iter().find(|r| &r.id == rid))
            .map(|r| r.chunk_tokens_or_default())
            .min()
            .unwrap_or(darkmux_crew::rules::DEFAULT_READ_CHUNK_TOKENS);

        let mut cur_files: Vec<ReadFileEntry> = Vec::new();
        let mut cur_tokens = 0usize;

        for rel in rel_files {
            let Some(text) = files.get(rel, skipped, &source.id) else { continue };
            let file_tokens = estimate_tokens(&text);

            if file_tokens > chunk_tokens {
                flush_read_unit(&mut cur_files, &mut cur_tokens, &mut out, unit_seq, ruleset, &source.id);
                for (s, e, range_text) in split_into_ranges(&text, chunk_tokens) {
                    out.push(Unit::Read {
                        id: next_unit_id(unit_seq),
                        rules: ruleset.clone(),
                        source: source.id.clone(),
                        files: vec![ReadFileEntry::Range { file: rel.clone(), start: s, end: e }],
                        est_tokens: estimate_tokens(&range_text),
                    });
                }
                continue;
            }

            if !cur_files.is_empty() && cur_tokens + file_tokens > chunk_tokens {
                flush_read_unit(&mut cur_files, &mut cur_tokens, &mut out, unit_seq, ruleset, &source.id);
            }
            cur_files.push(ReadFileEntry::Whole(rel.clone()));
            cur_tokens += file_tokens;
        }
        flush_read_unit(&mut cur_files, &mut cur_tokens, &mut out, unit_seq, ruleset, &source.id);
    }

    Ok(out)
}

fn flush_read_unit(
    cur_files: &mut Vec<ReadFileEntry>,
    cur_tokens: &mut usize,
    out: &mut Vec<Unit>,
    unit_seq: &mut usize,
    ruleset: &[String],
    source_id: &str,
) {
    if cur_files.is_empty() {
        return;
    }
    out.push(Unit::Read {
        id: next_unit_id(unit_seq),
        rules: ruleset.to_vec(),
        source: source_id.to_string(),
        files: std::mem::take(cur_files),
        est_tokens: *cur_tokens,
    });
    *cur_tokens = 0;
}

/// Never splits a line: one line over the budget becomes its own range. Why: #1959.
fn split_into_ranges(text: &str, chunk_tokens: usize) -> Vec<(usize, usize, String)> {
    let budget_chars = chunk_tokens.saturating_mul(CHARS_PER_TOKEN).max(1);
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut start = 0usize; // 0-indexed
    let mut idx = 0usize;
    let mut char_count = 0usize;
    while idx < lines.len() {
        let line_chars = lines[idx].chars().count() + 1; // +1 for the line break
        if char_count > 0 && char_count + line_chars > budget_chars {
            out.push((start + 1, idx, lines[start..idx].join("\n")));
            start = idx;
            char_count = 0;
        }
        char_count += line_chars;
        idx += 1;
    }
    if start < lines.len() {
        out.push((start + 1, lines.len(), lines[start..].join("\n")));
    }
    out
}

fn collect_edge_import_sites(
    rule: &Rule,
    package: &str,
    files: &mut SourceFiles,
    skipped: &mut Vec<SkippedEntry>,
    source_id: &str,
) -> Result<Vec<(Site, usize)>> {
    let esc = regex::escape(package);
    // Every form must end in `/` or the closing quote, so `@org/lib-extra` never matches `@org/lib`.
    // Why: #3953.
    let pattern = format!(
        r#"from\s*['"]{esc}(?:/|['"])|import\(\s*['"]{esc}(?:/|['"])|import\s*['"]{esc}(?:/|['"])|require\(\s*['"]{esc}(?:/|['"])"#
    );
    let re = Regex::new(&pattern)
        .with_context(|| format!("compiling import-site regex for package '{package}'"))?;
    let window = rule.window_or_default();
    let matching = files.matching(&rule.applies_to, &rule.exclude);

    let mut out = Vec::new();
    for rel in matching {
        let Some(text) = files.get(&rel, skipped, source_id) else { continue };
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let mut hits = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            if re.is_match(line) {
                hits.push(i + 1);
            }
        }
        if hits.is_empty() {
            continue;
        }
        for (s, e, first, hit_list) in merge_windows(&hits, window, total) {
            let tokens = estimate_tokens(&window_text(&lines, s, e));
            out.push((Site { file: rel.clone(), line: first, start: s, end: e, hits: hit_list }, tokens));
        }
    }
    Ok(out)
}

fn read_package_json(tree: &Path) -> Result<serde_json::Value> {
    let path = tree.join("package.json");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

/// All four are checked, and the not-found note names them, so a peer-only pin is not read as unpinned.
/// Why: #1959.
const DEPENDENCY_FIELDS: &[&str] =
    &["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"];

fn pinned_range(pkg: &serde_json::Value, package: &str) -> Option<String> {
    DEPENDENCY_FIELDS.iter().find_map(|field| {
        pkg.get(field)
            .and_then(|d| d.get(package))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    })
}

fn package_version(pkg: &serde_json::Value) -> Option<String> {
    pkg.get("version").and_then(|v| v.as_str()).map(|s| s.to_string())
}

const ENTRY_POINT_FIELDS: &[&str] = &["main", "module", "types", "typings"];

/// What an edge unit reads instead of the library's whole tree: declared entry points and changelogs.
/// The note says why the result is empty. Why: #1959.
fn resolve_library_surface(
    tree: &Path,
    skipped: &mut Vec<SkippedEntry>,
    library_id: &str,
) -> (Vec<String>, Option<String>) {
    let mut rels: Vec<String> = Vec::new();

    if let Ok(pkg) = read_package_json(tree) {
        for field in ENTRY_POINT_FIELDS {
            if let Some(v) = pkg.get(field).and_then(|v| v.as_str()) {
                push_surface_path_if_exists(tree, v, &mut rels, skipped, library_id);
            }
        }
        if let Some(exports) = pkg.get("exports") {
            let mut export_strings = Vec::new();
            collect_export_strings(exports, &mut export_strings);
            for v in export_strings {
                push_surface_path_if_exists(tree, &v, &mut rels, skipped, library_id);
            }
        }
    }

    if let Ok(entries) = fs::read_dir(tree) {
        let mut changelogs: Vec<String> = entries
            .flatten()
            .filter_map(|e| {
                let is_changelog = e
                    .file_name()
                    .to_str()
                    .is_some_and(|n| n.to_ascii_uppercase().starts_with("CHANGELOG"));
                (is_changelog && e.path().is_file()).then(|| e.file_name().to_string_lossy().into_owned())
            })
            .collect();
        changelogs.sort();
        for c in changelogs {
            if !rels.contains(&c) {
                rels.push(c);
            }
        }
    }

    if rels.is_empty() {
        let note = "no package.json entry point (main/module/types/typings/exports) or \
                     top-level CHANGELOG file resolved to an existing file in the library tree"
            .to_string();
        (rels, Some(note))
    } else {
        (rels, None)
    }
}

/// `rel` is third-party data: an absolute path, a `..`, a symlink or a target outside `tree` is refused
/// and recorded in `skipped`. Why: #1959.
fn push_surface_path_if_exists(
    tree: &Path,
    rel: &str,
    out: &mut Vec<String>,
    skipped: &mut Vec<SkippedEntry>,
    library_id: &str,
) {
    let rel = rel.strip_prefix("./").unwrap_or(rel);
    if rel.is_empty() || out.iter().any(|r| r == rel) {
        return;
    }

    let reject = |skipped: &mut Vec<SkippedEntry>| {
        skipped.push(SkippedEntry {
            reason: "library_surface_outside_tree".to_string(),
            file: rel.to_string(),
            source: Some(library_id.to_string()),
        });
    };

    let path = Path::new(rel);
    if path.is_absolute() || path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        reject(skipped);
        return;
    }

    let candidate = tree.join(rel);
    // `symlink_metadata`: a symlinked entry point is refused wherever it points. Why: #1959.
    let meta = match fs::symlink_metadata(&candidate) {
        Ok(m) => m,
        Err(_) => return, // doesn't exist — same leniency as before, no skip entry
    };
    if !meta.file_type().is_file() {
        reject(skipped);
        return;
    }

    // A directory in the middle of the path can still be a symlink out of `tree`. Why: #1959.
    let (Ok(canon_tree), Ok(canon_candidate)) = (tree.canonicalize(), candidate.canonicalize()) else {
        reject(skipped);
        return;
    };
    if !canon_candidate.starts_with(&canon_tree) {
        reject(skipped);
        return;
    }

    out.push(rel.to_string());
}

fn collect_export_strings(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::String(s) => out.push(s.clone()),
        serde_json::Value::Object(map) => {
            for vv in map.values() {
                collect_export_strings(vv, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for vv in arr {
                collect_export_strings(vv, out);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    // Null guards and default chains pass the prefilter by design; the rule's `no_match` excludes them later.
    // Why: #2206.
    #[test]
    fn every_embedded_prefilter_compiles_and_unnamed_predicate_hits_its_shapes() {
        let (rules, warnings) = darkmux_crew::rules::load_all(None);
        assert!(warnings.is_empty(), "{warnings:?}");
        let mut compiled = 0;
        for rule in rules.values() {
            for p in &rule.prefilter {
                Regex::new(p).unwrap_or_else(|e| panic!("rule '{}' prefilter {p:?}: {e}", rule.id));
                compiled += 1;
            }
        }
        assert!(compiled >= 4, "expected the builtin prefilters to be present, compiled {compiled}");

        let up = &rules["unnamed-predicate"];
        let res: Vec<Regex> = up.prefilter.iter().map(|p| Regex::new(p).unwrap()).collect();
        assert_eq!(res.len(), 3);
        let hits = |line: &str| res.iter().any(|r| r.is_match(line));
        // Each positive matches only its own prefilter, so breaking any one of them fails here.
        let two_ops = r#"if (status === "active" && daysOverdue < 30 && balance > 0) {"#;
        assert!(res[0].is_match(two_ops) && !res[1].is_match(two_ops) && !res[2].is_match(two_ops), "p0 only");
        let long_if = "if (subscription.billingModel.effectiveRate.amountInMinorUnits === expectedRate.amountInMinorUnits) {";
        assert!(res[1].is_match(long_if) && !res[0].is_match(long_if) && !res[2].is_match(long_if), "p1 only");
        let long_tern = "const label = isEligible ? formatEligibilityLabel(subscription, locale, options) : fallback;";
        assert!(res[2].is_match(long_tern) && !res[0].is_match(long_tern) && !res[1].is_match(long_tern), "p2 only");
        assert!(hits("const cls = a && (b || c) ? x : y;"), "mixed && and ||");
        assert!(hits("if (x && x.y && x.y.z) {"), "a null guard passes the prefilter");
        assert!(hits(r#"const d = a || b || "default";"#), "a default chain passes the prefilter");
        assert!(!hits("if (a && b) return;"), "two operands, short: not a candidate");
        assert!(!hits("const n = items.length;"), "no operators at all");
        assert!(!hits("const t = ok ? a : b;"), "a short ternary is not a candidate");
    }

    use super::*;
    use darkmux_crew::rules::EdgeRuleConfig;
    use darkmux_crew::workspace_spec::EdgeSpec;
    use tempfile::TempDir;

    fn site_rule() -> Rule {
        Rule {
            schema_version: None,
            id: "swallowed-error".to_string(),
            kind: RuleKind::Site,
            title: None,
            applies_to: vec!["**/*.ts".to_string()],
            exclude: vec!["**/node_modules/**".to_string()],
            prefilter: vec![r"\bcatch\s*(\(|\{)".to_string(), r"\.catch\s*\(".to_string()],
            window: Some(5),
            chunk_tokens: None,
            edge: None,
            matches: None,
            no_match: None,
            evidence: None,
            why_hint: None,
            scope: Default::default(),
            confirm: Default::default(),
            search: None,
            compare: None,
            extras: Default::default(),
        }
    }

    fn read_rule() -> Rule {
        Rule {
            schema_version: None,
            id: "doc-contradicts-code".to_string(),
            kind: RuleKind::Read,
            title: None,
            applies_to: vec!["**/*.ts".to_string(), "**/README.md".to_string()],
            exclude: vec![],
            prefilter: vec![],
            window: None,
            chunk_tokens: Some(50),
            edge: None,
            matches: None,
            no_match: None,
            evidence: None,
            why_hint: None,
            scope: Default::default(),
            confirm: Default::default(),
            search: None,
            compare: None,
            extras: Default::default(),
        }
    }

    fn edge_rule() -> Rule {
        Rule {
            schema_version: None,
            id: "stale-consumer".to_string(),
            kind: RuleKind::Edge,
            title: None,
            applies_to: vec!["**/*.ts".to_string()],
            exclude: vec![],
            prefilter: vec![],
            window: Some(5),
            chunk_tokens: None,
            edge: Some(EdgeRuleConfig { ecosystem: "npm".to_string(), extras: Default::default() }),
            matches: None,
            no_match: None,
            evidence: None,
            why_hint: None,
            scope: Default::default(),
            confirm: Default::default(),
            search: None,
            compare: None,
            extras: Default::default(),
        }
    }

    fn resolved(id: &str, tree: &Path) -> MaterializedSource {
        MaterializedSource {
            id: id.to_string(),
            sha: "deadbeef".to_string(),
            git_ref: "main".to_string(),
            tree: tree.to_path_buf(),
        }
    }

    /// Mirrors how `materialize` skips symlinks, reason string included.
    fn walk_all(tree: &Path, source_id: &str) -> (Vec<String>, Vec<darkmux_crew::workspace_spec::SkippedFile>) {
        fn go(
            root: &Path,
            dir: &Path,
            out: &mut Vec<String>,
            skipped: &mut Vec<darkmux_crew::workspace_spec::SkippedFile>,
            source_id: &str,
        ) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.file_name().and_then(|n| n.to_str()) == Some(".git") {
                    continue;
                }
                let ft = entry.file_type().unwrap();
                let rel = || {
                    path.strip_prefix(root)
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .replace(std::path::MAIN_SEPARATOR, "/")
                };
                if ft.is_symlink() {
                    skipped.push(darkmux_crew::workspace_spec::SkippedFile {
                        source_id: source_id.to_string(),
                        relative_path: rel(),
                        reason: "symlink — never followed".to_string(),
                    });
                    continue;
                }
                if ft.is_dir() {
                    go(root, &path, out, skipped, source_id);
                } else if ft.is_file() {
                    out.push(rel());
                }
            }
        }
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        go(tree, tree, &mut out, &mut skipped, source_id);
        out.sort();
        (out, skipped)
    }

    fn materialized_for(sources: Vec<MaterializedSource>, edges: Vec<EdgeSpec>) -> Materialized {
        let mut files = BTreeMap::new();
        let mut skipped = Vec::new();
        for s in &sources {
            let (all, mut sk) = walk_all(&s.tree, &s.id);
            files.insert(s.id.clone(), all);
            skipped.append(&mut sk);
        }
        Materialized {
            name: "t".to_string(),
            root: PathBuf::new(),
            sources,
            edges,
            files,
            skipped,
            out_of_scope: Default::default(),
            lock: None,
        }
    }

    fn edge_spec(app: &str, lib: &str, package: &str) -> Vec<EdgeSpec> {
        vec![EdgeSpec {
            consumer: app.to_string(),
            library: lib.to_string(),
            package: package.to_string(),
            extras: Default::default(),
        }]
    }

    #[test]
    fn site_rule_produces_one_site_per_non_overlapping_catch() {
        let dir = TempDir::new().unwrap();
        // Far enough apart that the two windows (5) do not overlap.
        let mut lines = vec!["function a() {".to_string(), "  try {}".to_string(), "  catch (e) {}".to_string(), "}".to_string()];
        for _ in 0..20 {
            lines.push(String::new());
        }
        lines.push("function b() {".to_string());
        lines.push("  p().catch(e => {})".to_string());
        lines.push("}".to_string());
        fs::write(dir.path().join("x.ts"), lines.join("\n")).unwrap();

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let units = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &PlanParams::default()).unwrap();
        assert_eq!(units.len(), 1, "{units:?}");
        let Unit::Site { sites, .. } = &units[0] else { panic!("expected site unit") };
        assert_eq!(sites.len(), 2, "{sites:?}");
    }

    #[test]
    fn site_grouping_caps_at_40_sites_per_unit() {
        let dir = TempDir::new().unwrap();
        // Spaced so the windows (5) do not merge.
        let mut lines = Vec::new();
        for _ in 0..41 {
            lines.push("catch (e) {}".to_string());
            for _ in 0..12 {
                lines.push(String::new());
            }
        }
        fs::write(dir.path().join("x.ts"), lines.join("\n")).unwrap();

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let units = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &PlanParams::default()).unwrap();
        assert_eq!(units.len(), 2, "expected a 40 + 1 split: {units:?}");
        let Unit::Site { sites: s0, .. } = &units[0] else { panic!() };
        let Unit::Site { sites: s1, .. } = &units[1] else { panic!() };
        assert_eq!(s0.len(), 40);
        assert_eq!(s1.len(), 1);
    }

    fn write_n_catch_sites(dir: &Path, n: usize) {
        let mut lines = Vec::new();
        for _ in 0..n {
            lines.push("catch (e) {}".to_string());
            for _ in 0..12 {
                lines.push(String::new());
            }
        }
        fs::write(dir.join("x.ts"), lines.join("\n")).unwrap();
    }

    #[test]
    fn site_grouping_respects_operator_max_sites_per_unit() {
        let dir = TempDir::new().unwrap();
        write_n_catch_sites(dir.path(), 25);

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let params = PlanParams { max_sites_per_unit: 6, max_est_tokens_per_unit: MAX_SITE_TOKENS_PER_UNIT };
        let units = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &params).unwrap();
        assert_eq!(units.len(), 5, "expected ceil(25/6)=5 units: {units:?}");
        let sizes: Vec<usize> = units
            .iter()
            .map(|u| match u {
                Unit::Site { sites, .. } => sites.len(),
                _ => panic!("expected site unit"),
            })
            .collect();
        assert_eq!(sizes, vec![6, 6, 6, 6, 1]);
    }

    #[test]
    fn site_grouping_cap_larger_than_site_count_yields_one_unit() {
        let dir = TempDir::new().unwrap();
        write_n_catch_sites(dir.path(), 5);

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let params = PlanParams { max_sites_per_unit: 1000, max_est_tokens_per_unit: MAX_SITE_TOKENS_PER_UNIT };
        let units = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &params).unwrap();
        assert_eq!(units.len(), 1, "{units:?}");
        let Unit::Site { sites, .. } = &units[0] else { panic!("expected site unit") };
        assert_eq!(sites.len(), 5);
    }

    /// The tree at the diff's head. `src/untouched.ts` is the one file the diff does not mention.
    fn diff_fixture_tree(dir: &Path) {
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(
            dir.join("src/billing.ts"),
            "function computeTotal(start) {\n  const end = start.plus(30)\n  return end\n}\n",
        )
        .unwrap();
        fs::write(
            dir.join("src/auth.ts"),
            "function checkAccess(user) {\n  if (user.role = \"admin\") {\n    return true\n  }\n",
        )
        .unwrap();
        fs::write(dir.join("docs/setup.md"), "# Setup\nA new heading appears here\nmore docs\n").unwrap();
        fs::write(
            dir.join("src/config.ts"),
            "function loadPort(env) {\n  const port = env.PORT + 1\n  return port\n}\n",
        )
        .unwrap();
        fs::write(dir.join("src/untouched.ts"), "export const x = 1;\n").unwrap();
    }

    fn diff_fixture_text() -> String {
        fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/diff-source/diff.patch"),
        )
        .unwrap()
    }

    #[test]
    fn diff_source_yields_exactly_the_diffs_hunks_as_candidates_with_correct_line_ranges() {
        let dir = TempDir::new().unwrap();
        diff_fixture_tree(dir.path());
        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let diff_text = diff_fixture_text();
        let mut source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);

        let mut got = plan_sites::SiteSource::files(&mut source).unwrap();
        got.sort_by(|a, b| a.file.cmp(&b.file));
        let names: Vec<&str> = got.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(names, vec!["docs/setup.md", "src/auth.ts", "src/billing.ts", "src/config.ts"], "{names:?}");
        assert_eq!(got.len(), 4);

        let billing = got.iter().find(|f| f.file == "src/billing.ts").unwrap();
        assert_eq!(billing.candidates, vec![1, 2, 3, 4], "context + added lines, the whole hunk's span");
        let setup = got.iter().find(|f| f.file == "docs/setup.md").unwrap();
        assert_eq!(setup.candidates, vec![1, 2, 3]);
    }

    #[test]
    fn diff_source_counts_a_file_the_diff_never_touched_as_out_of_scope() {
        let dir = TempDir::new().unwrap();
        diff_fixture_tree(dir.path());
        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let diff_text = diff_fixture_text();
        let source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);
        assert_eq!(source.out_of_scope(), 1);
    }

    #[test]
    fn diff_source_skips_a_file_whose_tree_content_disagrees_with_the_diff() {
        // Why: #3953.
        let dir = TempDir::new().unwrap();
        // One line short of what the diff's hunk expects.
        std::fs::write(dir.path().join("x.ts"), "line one
line two
").unwrap();
        let diff_text = [
            "diff --git a/x.ts b/x.ts",
            "--- a/x.ts",
            "+++ b/x.ts",
            "@@ -1,2 +1,3 @@",
            " line one",
            "+line two",
            " line three",
            "",
        ]
        .join("
");

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let mut source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);
        let out = plan_sites::SiteSource::files(&mut source).unwrap();
        assert!(out.is_empty(), "a disagreeing file contributes NO candidates, got {} files", out.len());
        assert_eq!(skipped.len(), 1, "the disagreement is COUNTED, not silently dropped: {skipped:?}");
        assert_eq!(skipped[0].file, "x.ts");
        assert!(skipped[0].reason.contains('3'), "names the first mismatching line: {}", skipped[0].reason);
    }

    /// Why: #3074.
    #[test]
    fn a_hunk_numbered_at_line_zero_skips_that_file_and_keeps_the_rest() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("bad.ts"), "hello\n").unwrap();
        fs::write(dir.path().join("good.ts"), "line one\nline two\n").unwrap();
        let diff_text = [
            "diff --git a/bad.ts b/bad.ts",
            "--- a/bad.ts",
            "+++ b/bad.ts",
            "@@ -0,0 +0,1 @@",
            "+hello",
            "diff --git a/good.ts b/good.ts",
            "--- a/good.ts",
            "+++ b/good.ts",
            "@@ -1,1 +1,2 @@",
            " line one",
            "+line two",
            "",
        ]
        .join("\n");
        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let mut source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);
        let out = plan_sites::SiteSource::files(&mut source).unwrap();
        let names: Vec<&str> = out.iter().map(|f| f.file.as_str()).collect();
        assert_eq!(names, vec!["good.ts"], "the file after the malformed hunk still plans: {names:?}");
        assert!(skipped.iter().any(|s| s.file == "bad.ts"), "the malformed hunk is recorded: {skipped:?}");
    }

    #[test]
    fn diff_source_counts_a_pure_rename_separately_from_out_of_scope() {
        // A pure rename has a `diff --git` header and no hunks.
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("new_name.ts"), "export const x = 1;
").unwrap();
        std::fs::write(dir.path().join("untouched.ts"), "export const y = 1;
").unwrap();
        let diff_text = [
            "diff --git a/old_name.ts b/new_name.ts",
            "similarity index 100%",
            "rename from old_name.ts",
            "rename to new_name.ts",
            "",
        ]
        .join("
");

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);
        assert_eq!(source.diff_entries_without_hunks(), 1, "the rename target, counted separately");
        assert_eq!(source.out_of_scope(), 1, "only `untouched.ts` — the diff never mentions it at all");
    }

    #[test]
    fn diff_source_with_a_prefilter_windows_a_hit_inside_a_hunk_like_a_tree_walk_hit() {
        let dir = TempDir::new().unwrap();
        diff_fixture_tree(dir.path());
        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let diff_text = diff_fixture_text();
        let mut source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);

        let is_hit = |line: &str| line.contains("role");
        let out = plan_sites::plan_site_units(
            &mut source,
            &is_hit,
            &plan_sites::SiteUnitParams {
                window: 1,
                max_sites_per_unit: 40,
                max_est_tokens_per_unit: 16_000,
                max_span_lines: Some(DEFAULT_DIFF_SPAN_CAP),
            },
            &estimate_tokens,
        )
        .unwrap();
        let sites: Vec<&plan_sites::PlannedSite> = out.iter().flat_map(|u| u.sites.iter()).collect();
        assert_eq!(sites.len(), 1, "only auth.ts's line 2 matches 'role': {sites:?}");
        assert_eq!(sites[0].file, "src/auth.ts");
        assert_eq!((sites[0].start, sites[0].end, sites[0].line), (1, 3, 2), "windowed +/-1 around the hit");
    }

    #[test]
    fn diff_source_with_no_prefilter_makes_every_hunk_a_site_and_a_hunk_longer_than_the_cap_splits() {
        let dir = TempDir::new().unwrap();
        let mut post_image = Vec::new();
        for n in 1..=12 {
            post_image.push(format!("line{n}"));
        }
        fs::write(dir.path().join("wide.ts"), post_image.join("\n") + "\n").unwrap();

        let mut diff = vec!["diff --git a/wide.ts b/wide.ts".to_string(), "--- a/wide.ts".to_string(), "+++ b/wide.ts".to_string(), "@@ -1,12 +1,12 @@".to_string()];
        for n in 1..=12 {
            diff.push(format!(" line{n}"));
        }
        let diff_text = diff.join("\n") + "\n";

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let mut source = DiffSource::new(&mut files, &mut skipped, "app", &diff_text);

        let out = plan_sites::plan_site_units(
            &mut source,
            &|_| true,
            &plan_sites::SiteUnitParams { window: 0, max_sites_per_unit: 40, max_est_tokens_per_unit: 1_000_000, max_span_lines: Some(4) },
            &estimate_tokens,
        )
        .unwrap();
        let sites: Vec<&plan_sites::PlannedSite> = out.iter().flat_map(|u| u.sites.iter()).collect();
        assert_eq!(sites.len(), 3, "12 lines / cap 4 = 3 sites: {sites:?}");
        assert_eq!((sites[0].start, sites[0].end), (1, 4));
        assert_eq!((sites[1].start, sites[1].end), (5, 8));
        assert_eq!((sites[2].start, sites[2].end), (9, 12));
        let mut every_hit: Vec<usize> = sites.iter().flat_map(|s| s.hits.clone()).collect();
        every_hit.sort_unstable();
        assert_eq!(every_hit, (1..=12).collect::<Vec<_>>(), "no line lost or duplicated across the split");
    }

    fn diff_source_at(dir: &Path, source_id: &str, sha: &str) -> MaterializedSource {
        MaterializedSource { id: source_id.to_string(), sha: sha.to_string(), git_ref: "HEAD".to_string(), tree: dir.to_path_buf() }
    }

    /// Why: #3171.
    #[test]
    fn plan_diff_rule_reviews_a_changed_hunk_in_a_file_over_the_size_cap() {
        let dir = TempDir::new().unwrap();
        let padding = "// padding line to grow the file past the cap\n".repeat((MAX_FILE_BYTES as usize / 40) + 10);
        fs::write(dir.path().join("big.rs"), format!("fn changed() {{\n    let x = 1;\n}}\n{padding}")).unwrap();
        assert!(fs::metadata(dir.path().join("big.rs")).unwrap().len() > MAX_FILE_BYTES);
        let diff_text = [
            "diff --git a/big.rs b/big.rs",
            "--- a/big.rs",
            "+++ b/big.rs",
            "@@ -1,2 +1,3 @@",
            " fn changed() {",
            "+    let x = 1;",
            " }",
        ]
        .join("\n")
            + "\n";
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"c".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let plan = plan_diff_rule(&materialized, &rules["intent-vs-diff"].clone(), &diff_text, PlanParams::default()).unwrap();
        assert!(plan.totals.skipped.is_empty(), "the changed file is not skipped: {:?}", plan.totals.skipped);
        assert_eq!(plan.units.len(), 1, "{:?}", plan.units);
        let Unit::Site { sites, .. } = &plan.units[0] else { panic!("expected a Site unit") };
        assert_eq!(sites[0].file, "big.rs");
    }

    /// Why: #3180.
    #[test]
    fn plan_diff_rule_skips_a_linguist_generated_file() {
        let dir = TempDir::new().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(dir.path()).args(args).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        fs::create_dir_all(dir.path().join("assets")).unwrap();
        fs::write(dir.path().join(".gitattributes"), "assets/*.html linguist-generated\n").unwrap();
        fs::write(dir.path().join("assets/bundle.html"), "fn changed() {\n    let x = 1;\n}\n").unwrap();
        fs::write(dir.path().join("src.rs"), "fn changed() {\n    let x = 1;\n}\n").unwrap();
        let hunk = |path: &str| {
            [
                format!("diff --git a/{path} b/{path}"),
                format!("--- a/{path}"),
                format!("+++ b/{path}"),
                "@@ -1,2 +1,3 @@".to_string(),
                " fn changed() {".to_string(),
                "+    let x = 1;".to_string(),
                " }".to_string(),
            ]
            .join("\n")
                + "\n"
        };
        let diff_text = hunk("assets/bundle.html") + &hunk("src.rs");
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"c".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let plan = plan_diff_rule(&materialized, &rules["intent-vs-diff"].clone(), &diff_text, PlanParams::default()).unwrap();
        let files: Vec<&str> = plan
            .units
            .iter()
            .flat_map(|u| match u {
                Unit::Site { sites, .. } => sites.iter().map(|s| s.file.as_str()).collect::<Vec<_>>(),
                _ => Vec::new(),
            })
            .collect();
        assert_eq!(files, ["src.rs"], "only the hand-written file is reviewed: {:?}", plan.units);
        let skip = plan.totals.skipped.iter().find(|s| s.file == "assets/bundle.html").expect("the generated file is listed as skipped");
        assert!(skip.reason.contains("generated"), "{}", skip.reason);
    }

    /// Why: #3180.
    #[test]
    fn linguist_generated_reads_only_set_and_true() {
        let dir = TempDir::new().unwrap();
        let paths: Vec<String> = ["bare.js", "on.js", "off.js", "unset.js", "plain.js"].map(String::from).to_vec();
        assert!(linguist_generated(dir.path(), &paths).is_empty(), "not a git checkout: nothing is generated");
        let out = std::process::Command::new("git").current_dir(dir.path()).args(["init", "-q"]).output().unwrap();
        assert!(out.status.success());
        fs::write(
            dir.path().join(".gitattributes"),
            "bare.js linguist-generated\non.js linguist-generated=true\noff.js linguist-generated=false\nunset.js -linguist-generated\n",
        )
        .unwrap();
        let mut got: Vec<String> = linguist_generated(dir.path(), &paths).into_iter().collect();
        got.sort();
        assert_eq!(got, ["bare.js", "on.js"]);
        assert!(linguist_generated(dir.path(), &[]).is_empty());
    }

    #[test]
    fn plan_diff_rule_plans_one_site_kind_rule_over_a_diff() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("f.ts"),
            "function f() {\n  try {\n    risky();\n  } catch (e) {\n  }\n}\n",
        )
        .unwrap();
        let diff_text = [
            "diff --git a/f.ts b/f.ts",
            "--- a/f.ts",
            "+++ b/f.ts",
            "@@ -1,6 +1,6 @@",
            " function f() {",
            "   try {",
            "     risky();",
            "   } catch (e) {",
            "   }",
            " }",
        ]
        .join("\n")
            + "\n";
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"c".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let rule = rules["swallowed-error"].clone();

        let plan = plan_diff_rule(&materialized, &rule, &diff_text, PlanParams::default()).unwrap();
        assert_eq!(plan.rules, vec!["swallowed-error".to_string()]);
        assert_eq!(plan.sources.len(), 1);
        assert_eq!(plan.sources[0].sha, "c".repeat(40));
        assert_eq!(plan.units.len(), 1, "{:?}", plan.units);
        let Unit::Site { sites, .. } = &plan.units[0] else { panic!("expected a Site unit") };
        assert_eq!(sites.len(), 1, "{sites:?}");
        assert_eq!(sites[0].file, "f.ts");
    }

    /// Why: #2310.
    #[test]
    fn plan_diff_rule_still_honors_the_rules_own_applies_to_glob() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "  } catch (e) {\n  }\n").unwrap();
        fs::write(dir.path().join("f.py"), "  } catch (e) {\n  }\n").unwrap();
        let diff_text = [
            "diff --git a/f.ts b/f.ts",
            "--- a/f.ts",
            "+++ b/f.ts",
            "@@ -1,2 +1,2 @@",
            "   } catch (e) {",
            "   }",
            "diff --git a/f.py b/f.py",
            "--- a/f.py",
            "+++ b/f.py",
            "@@ -1,2 +1,2 @@",
            "   } catch (e) {",
            "   }",
        ]
        .join("\n")
            + "\n";
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"f".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let rule = rules["swallowed-error"].clone();
        assert!(!rule.applies_to.is_empty(), "the rule this test relies on must still declare applies_to");

        let plan = plan_diff_rule(&materialized, &rule, &diff_text, PlanParams::default()).unwrap();
        let files: Vec<&str> =
            plan.units.iter().flat_map(|u| if let Unit::Site { sites, .. } = u { sites.iter().map(|s| s.file.as_str()).collect() } else { vec![] }).collect();
        assert_eq!(files, vec!["f.ts"], "the .py file must be filtered out by the rule's own applies_to: {files:?}");
    }

    /// The planted file matches `applies_to` and `exclude` at once, which the test above does not cover.
    #[test]
    fn plan_diff_rule_honors_exclude_on_the_populated_applies_to_branch_too() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("tests")).unwrap();
        fs::write(dir.path().join("src/f.ts"), "  } catch (e) {\n  }\n").unwrap();
        fs::write(dir.path().join("tests/f.ts"), "  } catch (e) {\n  }\n").unwrap();
        let diff_text = [
            "diff --git a/src/f.ts b/src/f.ts",
            "--- a/src/f.ts",
            "+++ b/src/f.ts",
            "@@ -1,2 +1,2 @@",
            "   } catch (e) {",
            "   }",
            "diff --git a/tests/f.ts b/tests/f.ts",
            "--- a/tests/f.ts",
            "+++ b/tests/f.ts",
            "@@ -1,2 +1,2 @@",
            "   } catch (e) {",
            "   }",
        ]
        .join("\n")
            + "\n";
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"b".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let rule = rules["swallowed-error"].clone();
        assert!(!rule.applies_to.is_empty(), "the rule this test relies on must still declare applies_to");
        assert!(
            rule.exclude.iter().any(|p| p.contains("tests")),
            "the rule this test relies on must still exclude a tests/ path"
        );

        let plan = plan_diff_rule(&materialized, &rule, &diff_text, PlanParams::default()).unwrap();
        let files: Vec<&str> =
            plan.units.iter().flat_map(|u| if let Unit::Site { sites, .. } = u { sites.iter().map(|s| s.file.as_str()).collect() } else { vec![] }).collect();
        assert_eq!(
            files,
            vec!["src/f.ts"],
            "tests/f.ts matches applies_to but must still be filtered out by exclude, even on the \
             populated-applies_to branch: {files:?}"
        );
    }

    /// Why: #3953.
    #[test]
    fn plan_diff_rule_honors_exclude_even_when_applies_to_is_empty() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::create_dir_all(dir.path().join("tests")).unwrap();
        fs::write(dir.path().join("src/a.ts"), "function f() {\n  doThing();\n}\n").unwrap();
        fs::write(dir.path().join("tests/a.test.ts"), "function f() {\n  doThing();\n}\n").unwrap();
        let diff_text = [
            "diff --git a/src/a.ts b/src/a.ts",
            "--- a/src/a.ts",
            "+++ b/src/a.ts",
            "@@ -1,3 +1,3 @@",
            " function f() {",
            "   doThing();",
            " }",
            "diff --git a/tests/a.test.ts b/tests/a.test.ts",
            "--- a/tests/a.test.ts",
            "+++ b/tests/a.test.ts",
            "@@ -1,3 +1,3 @@",
            " function f() {",
            "   doThing();",
            " }",
        ]
        .join("\n")
            + "\n";
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"a".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        let rule = rules["test-gap"].clone();
        assert!(rule.applies_to.is_empty(), "test-gap declares no applies_to — that is the case this bug needs");
        assert!(!rule.exclude.is_empty(), "test-gap's exclude must be real for this test to mean anything");

        let plan = plan_diff_rule(&materialized, &rule, &diff_text, PlanParams::default()).unwrap();
        let files: Vec<&str> =
            plan.units.iter().flat_map(|u| if let Unit::Site { sites, .. } = u { sites.iter().map(|s| s.file.as_str()).collect() } else { vec![] }).collect();
        assert_eq!(files, vec!["src/a.ts"], "the excluded test file must never reach the planner: {files:?}");
    }

    /// Why: #2310.
    #[test]
    fn plan_diff_rule_refuses_a_non_site_rule() {
        let dir = TempDir::new().unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"d".repeat(40))], Vec::new());
        let err = plan_diff_rule(&materialized, &read_rule(), "", PlanParams::default()).unwrap_err();
        assert!(err.to_string().contains("site"), "{err}");
    }

    /// The text is a `diff -c` context diff, which has no `+++ ` and no `diff --git` line. Why: #3953.
    #[test]
    fn plan_diff_rule_refuses_a_diff_whose_dialect_names_no_file_at_all() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"f".repeat(40))], Vec::new());
        let diff_text = ["*** old/f.ts\t2026-09-05 08:45:23", "--- new/f.ts\t2026-09-05 08:45:23", "***************", "*** 1,3 ****", "! export const x = 1;", ""].join("\n");
        let err = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("names no file"), "names the outcome: {msg}");
        assert!(msg.contains("dialect"), "names the likely cause the operator can act on: {msg}");
    }

    /// Why: #3953.
    #[test]
    fn plan_diff_rule_plans_a_delete_only_diff_as_zero_units_not_an_error() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"f".repeat(40))], Vec::new());
        let diff_text = ["diff --git a/gone.ts b/gone.ts", "deleted file mode 100644", "index 1234567..0000000", "--- a/gone.ts", "+++ /dev/null", "@@ -1,2 +0,0 @@", "-one", "-two", ""].join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        assert!(plan.units.is_empty(), "nothing to review in a deletion: {:?}", plan.units);
        let note = plan
            .totals
            .skipped
            .iter()
            .find(|s| s.reason.contains("not in the workspace tree"))
            .unwrap_or_else(|| panic!("the deleted entry is recorded: {:?}", plan.totals.skipped));
        assert!(note.reason.contains('1'), "names how many: {}", note.reason);
    }

    /// Why: #3953.
    #[test]
    fn plan_diff_rule_plans_a_rename_only_diff_as_zero_units_not_an_error() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"f".repeat(40))], Vec::new());
        let diff_text =
            ["diff --git a/old.ts b/new.ts", "similarity index 100%", "rename from old.ts", "rename to new.ts", ""].join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        assert!(plan.units.is_empty(), "{:?}", plan.units);
    }

    /// Why: #3953.
    #[test]
    fn plan_diff_rule_allows_a_genuinely_empty_diff_and_records_it_as_a_fact() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"a".repeat(40))], Vec::new());
        let plan = plan_diff_rule(&materialized, &site_rule(), "", PlanParams::default()).unwrap();
        assert!(plan.units.is_empty(), "{:?}", plan.units);
        let note = plan.totals.skipped.iter().find(|s| s.reason.contains("diff_bytes")).expect("the empty diff is recorded");
        assert!(note.reason.contains("diff_bytes: 0"), "the byte count is a stated fact: {}", note.reason);
        let ws = plan_diff_rule(&materialized, &site_rule(), "  \n\n", PlanParams::default()).unwrap();
        assert!(ws.totals.skipped.iter().any(|s| s.reason.contains("diff_bytes: 4")), "{:?}", ws.totals.skipped);
    }

    /// Why: #2310.
    #[test]
    fn plan_diff_rule_records_a_path_it_could_not_decode() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"a".repeat(40))], Vec::new());
        // No `diff --git` header, and the only path ends in a truncated UTF-8 escape.
        let diff_text = ["--- \"a/caf\\303.ts\"", "+++ \"b/caf\\303.ts\"", "@@ -1,1 +1,2 @@", " one", "+two", ""].join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        assert!(plan.units.is_empty(), "an undecodable path binds no file: {:?}", plan.units);
        let note = plan
            .totals
            .skipped
            .iter()
            .find(|s| s.reason.contains("could not be decoded"))
            .unwrap_or_else(|| panic!("the undecodable path is a stated fact: {:?}", plan.totals.skipped));
        assert!(note.reason.contains('1'), "names how many: {}", note.reason);
    }

    #[test]
    fn one_undecodable_file_named_by_two_headers_counts_once() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "export const x = 1;\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"a".repeat(40))], Vec::new());
        let diff_text = [
            "diff --git \"a/caf\\303.ts\" \"b/caf\\303.ts\"",
            "--- \"a/caf\\303.ts\"",
            "+++ \"b/caf\\303.ts\"",
            "@@ -1,1 +1,2 @@",
            " one",
            "+two",
            "",
        ]
        .join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        let note = plan.totals.skipped.iter().find(|s| s.reason.contains("could not be decoded")).expect("recorded");
        assert!(note.reason.contains("1 diff path"), "one FILE, not one per header line: {}", note.reason);
    }

    #[test]
    fn a_decodable_diff_records_no_decode_failure() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("f.ts"), "function f() {\n  try {\n    risky();\n  } catch (e) {\n  }\n}\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"a".repeat(40))], Vec::new());
        let diff_text = ["diff --git a/f.ts b/f.ts", "--- a/f.ts", "+++ b/f.ts", "@@ -1,1 +1,2 @@", " one", "+two", ""].join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        assert!(
            !plan.totals.skipped.iter().any(|s| s.reason.contains("could not be decoded")),
            "{:?}",
            plan.totals.skipped
        );
    }

    /// Why: #3953.
    #[test]
    fn a_git_quoted_path_plans_its_unit_and_is_never_reported_as_absent_from_the_tree() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("café.ts"), "function f() {\n  try {\n    risky();\n  } catch (e) {\n  }\n}\n").unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"b".repeat(40))], Vec::new());
        let diff_text = [
            "diff --git \"a/caf\\303\\251.ts\" \"b/caf\\303\\251.ts\"",
            "--- \"a/caf\\303\\251.ts\"",
            "+++ \"b/caf\\303\\251.ts\"",
            "@@ -1,6 +1,6 @@",
            " function f() {",
            "   try {",
            "     risky();",
            "   } catch (e) {",
            "   }",
            " }",
            "",
        ]
        .join("\n");
        let plan = plan_diff_rule(&materialized, &site_rule(), &diff_text, PlanParams::default()).unwrap();
        assert_eq!(plan.units.len(), 1, "the quoted path plans like any other: {:?}", plan.units);
        assert!(
            !plan.totals.skipped.iter().any(|s| s.reason.contains("not in the workspace tree")),
            "no false deleted-file entry: {:?}",
            plan.totals.skipped
        );
    }

    #[test]
    fn diff_git_header_paths_decodes_a_quoted_path_like_the_plus_header_does() {
        let quoted = diff_git_header_paths("diff --git \"a/caf\\303\\251.ts\" \"b/caf\\303\\251.ts\"\n");
        assert_eq!(quoted.iter().cloned().collect::<Vec<_>>(), vec!["café.ts".to_string()]);
        // A real top-level directory named `b` must survive the prefix strip.
        let b_dir = diff_git_header_paths("diff --git a/b/foo.ts b/b/foo.ts\n");
        assert_eq!(b_dir.iter().cloned().collect::<Vec<_>>(), vec!["b/foo.ts".to_string()], "only the DIALECT prefix comes off");
    }

    /// `git diff --no-prefix` writes `diff --git old new`. Why: #2310.
    #[test]
    fn diff_git_header_paths_reads_the_no_prefix_form_too() {
        let prefixed = diff_git_header_paths("diff --git a/src/old.ts b/src/new.ts\n");
        let bare = diff_git_header_paths("diff --git src/old.ts src/new.ts\n");
        let spaced = diff_git_header_paths("diff --git src/a b.ts src/a b.ts\n");
        assert_eq!(spaced.iter().cloned().collect::<Vec<_>>(), vec!["src/a b.ts".to_string()], "equal halves split exactly");
        assert_eq!(prefixed.iter().cloned().collect::<Vec<_>>(), vec!["src/new.ts".to_string()]);
        assert_eq!(
            bare.iter().cloned().collect::<Vec<_>>(),
            vec!["src/new.ts".to_string()],
            "the NEW side, same as the prefixed form"
        );
    }

    /// Why: #2310.
    #[test]
    fn plan_diff_rule_refuses_a_rule_with_no_diff_scope() {
        let dir = TempDir::new().unwrap();
        let materialized = materialized_for(vec![diff_source_at(dir.path(), "app", &"e".repeat(40))], Vec::new());
        let mut tree_only = site_rule();
        tree_only.scope = vec![darkmux_crew::rules::RuleScope::Tree];
        let err = plan_diff_rule(&materialized, &tree_only, "", PlanParams::default()).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains(&tree_only.id), "{msg}");
        assert!(msg.contains("tree"), "the message must name the rule's actual declared scope: {msg}");
    }

    #[test]
    fn plan_diff_rule_refuses_anything_but_exactly_one_source() {
        let dir = TempDir::new().unwrap();
        let mut zero = materialized_for(vec![diff_source_at(dir.path(), "app", &"e".repeat(40))], Vec::new());
        zero.sources.clear();
        let err = plan_diff_rule(&zero, &site_rule(), "", PlanParams::default()).unwrap_err();
        assert!(err.to_string().contains("exactly one"), "{err}");

        let mut two = materialized_for(vec![diff_source_at(dir.path(), "app", &"e".repeat(40))], Vec::new());
        two.sources.push(two.sources[0].clone());
        let err = plan_diff_rule(&two, &site_rule(), "", PlanParams::default()).unwrap_err();
        assert!(err.to_string().contains("exactly one"), "{err}");
    }

    #[test]
    fn plan_with_default_params_matches_plan_byte_identical() {
        // Why: #2190.
        let dir = TempDir::new().unwrap();
        write_n_catch_sites(dir.path(), 45); // > 40, so the default cap actually bites
        fs::write(dir.path().join("README.md"), "docs\n").unwrap();

        let sources = vec![resolved("app", dir.path())];
        let materialized = materialized_for(sources, Vec::new());
        let rules = vec![site_rule(), read_rule()];

        let out1 = plan(&materialized, &rules).unwrap();
        let out2 = plan_with_params(&materialized, &rules, PlanParams::default()).unwrap();
        let units1 = serde_json::to_value(&out1.units).unwrap();
        let units2 = serde_json::to_value(&out2.units).unwrap();
        assert_eq!(units1, units2);
        assert_eq!(serde_json::to_value(&out1.totals).unwrap(), serde_json::to_value(&out2.totals).unwrap());
    }

    /// Sorted keys keep the written golden byte-stable with or without `serde_json`'s `preserve_order`.
    fn canonicalize(v: &serde_json::Value) -> serde_json::Value {
        match v {
            serde_json::Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_unstable();
                let mut out = serde_json::Map::new();
                for k in keys {
                    out.insert(k.clone(), canonicalize(&map[k]));
                }
                serde_json::Value::Object(out)
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(canonicalize).collect())
            }
            other => other.clone(),
        }
    }

    /// The fixture is sized so one rule splits once on the site cap and once on the token cap.
    /// Why: #2310.
    #[test]
    fn golden_tree_source_plan_matches_committed_fixture() {
        let fixture_dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/crawl-plan-golden");
        let sources = vec![resolved("app", &fixture_dir)];
        let materialized = materialized_for(sources, Vec::new());
        let rules = vec![site_rule()];
        let params = PlanParams { max_sites_per_unit: 2, max_est_tokens_per_unit: 300 };

        let plan = plan_with_params(&materialized, &rules, params).unwrap();
        let mut actual_value = serde_json::to_value(&plan).unwrap();
        actual_value["planned_at"] = serde_json::json!("<redacted: timestamp>");
        actual_value["sources"][0]["tree"] = serde_json::json!("<redacted: absolute checkout path>");
        let actual_canonical = canonicalize(&actual_value);
        let actual = serde_json::to_string_pretty(&actual_canonical).unwrap();

        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/crawl-plan-golden/tree-source-site-rule.json");
        if std::env::var("DARKMUX_CRAWL_PLAN_GOLDEN_UPDATE").is_ok() {
            fs::create_dir_all(golden_path.parent().unwrap()).unwrap();
            fs::write(&golden_path, format!("{actual}\n")).unwrap();
            return;
        }
        let expected = fs::read_to_string(&golden_path).unwrap_or_else(|_| {
            panic!(
                "read {} — run with DARKMUX_CRAWL_PLAN_GOLDEN_UPDATE=1 to generate it",
                golden_path.display()
            )
        });
        // Compared as values: the text's key order depends on `serde_json`'s `preserve_order`.
        let expected_value: serde_json::Value = serde_json::from_str(&expected)
            .unwrap_or_else(|e| panic!("golden at {} is not valid JSON: {e}", golden_path.display()));
        assert_eq!(
            actual_canonical,
            canonicalize(&expected_value),
            "TreeSource's plan output drifted from the committed golden at {}.\n\
             If this drift is an intended behavior change, regenerate with:\n\
             DARKMUX_CRAWL_PLAN_GOLDEN_UPDATE=1 cargo test -p darkmux-lab --lib \
             crawl::plan::tests::golden_tree_source_plan_matches_committed_fixture\n\
             then review the diff before committing.",
            golden_path.display()
        );
        assert_eq!(plan.units.len(), 3, "expected the sites-cap split AND the tokens-cap split to both fire: {:?}", plan.units.iter().map(|u| u.id()).collect::<Vec<_>>());
    }

    /// Reads the committed golden, not a `Plan` built in memory: only the on-disk shape shows a missing
    /// default. Why: #2540.
    #[test]
    fn golden_plan_still_deserializes() {
        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/crawl-plan-golden/tree-source-site-rule.json");
        let raw = fs::read_to_string(&golden_path)
            .unwrap_or_else(|e| panic!("read {}: {e}", golden_path.display()));
        let golden_value: serde_json::Value = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("golden at {} is not valid JSON: {e}", golden_path.display()));

        assert!(
            golden_value.get("source_kind").is_none(),
            "golden must omit Plan::source_kind (default None) or this test proves nothing about the omission path"
        );
        let by_rule = golden_value["totals"]["by_rule"]["swallowed-error"]
            .as_object()
            .expect("golden must have totals.by_rule.swallowed-error");
        assert!(
            !by_rule.contains_key("shared"),
            "golden must omit RuleTotal::shared (default false) or this test proves nothing about the omission path"
        );

        let plan: Plan = serde_json::from_value(golden_value)
            .unwrap_or_else(|e| panic!("a real on-disk plan.json must deserialize: {e}"));
        assert!(plan.source_kind.is_none());
        assert!(!plan.totals.by_rule["swallowed-error"].shared);
    }

    /// Add any new `Plan` or `RuleTotal` field the writer can omit to `minimal`: nothing enumerates them.
    /// Why: #2540.
    #[test]
    fn minimal_plan_round_trips_through_every_omitted_default() {
        let minimal = Plan {
            schema_version: PLAN_SCHEMA_VERSION.to_string(),
            workspace: "w".to_string(),
            planned_at: "2026-01-01T00:00:00Z".to_string(),
            sources: Vec::new(),
            units: Vec::new(),
            totals: Totals {
                units: 0,
                est_tokens: 0,
                by_rule: {
                    let mut m = BTreeMap::new();
                    m.insert("swallowed-error".to_string(), RuleTotal::default());
                    m
                },
                skipped: Vec::new(),
                edges: Vec::new(),
            },
            rules: Vec::new(),   // skip_serializing_if = Vec::is_empty
            params: None,        // skip_serializing_if = Option::is_none
            source_kind: None,   // skip_serializing_if = Option::is_none
        };

        let value = serde_json::to_value(&minimal).unwrap();
        assert!(value.get("rules").is_none(), "Vec::is_empty should have skipped Plan::rules");
        assert!(value.get("params").is_none(), "Option::is_none should have skipped Plan::params");
        assert!(value.get("source_kind").is_none(), "Option::is_none should have skipped Plan::source_kind");
        let rule_total = &value["totals"]["by_rule"]["swallowed-error"];
        assert!(
            rule_total.get("shared").is_none(),
            "std::ops::Not::not should have skipped RuleTotal::shared"
        );

        let round_tripped: Plan = serde_json::from_value(value.clone())
            .unwrap_or_else(|e| panic!("a Plan with every default omitted must still deserialize: {e}"));

        let round_tripped_value = serde_json::to_value(&round_tripped).unwrap();
        assert_eq!(value, round_tripped_value);
    }

    /// JSON equality stands in for `PartialEq`, which these types do not derive. Why: #2540.
    fn assert_omitted_defaults_read_back<T>(label: &str, value: &T)
    where
        T: serde::Serialize + serde::de::DeserializeOwned,
    {
        let written = serde_json::to_value(value).unwrap_or_else(|e| panic!("{label} must serialize: {e}"));
        let read_back: T = serde_json::from_value(written.clone()).unwrap_or_else(|e| {
            panic!("{label}: every field its own skip_serializing_if omitted must read back — add #[serde(default)] to the one this names: {e}")
        });
        let rewritten = serde_json::to_value(&read_back).unwrap_or_else(|e| panic!("{label} must re-serialize: {e}"));
        assert_eq!(written, rewritten, "{label} did not survive the round trip unchanged");
    }

    /// One line per type covers its future fields. Blind spot: a field whose default fails its own skip
    /// predicate passes vacuously, so give it a value in the test above. Why: #2540.
    #[test]
    fn every_crawl_plan_type_reads_back_what_it_omits() {
        assert_omitted_defaults_read_back("RuleTotal", &RuleTotal::default());
        assert_omitted_defaults_read_back("Totals", &Totals::default());
    }

    #[test]
    fn read_rule_groups_whole_files_and_splits_oversized_file() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("a.ts"), "x".repeat(20)).unwrap(); // 20 chars ~5 tokens
        fs::write(dir.path().join("README.md"), "y".repeat(400)).unwrap(); // 400 chars ~100 tokens > chunk_tokens=50

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let rule = read_rule();
        let read_rules: Vec<&Rule> = vec![&rule];
        let units = collect_read_units(&read_rules, &source, &mut files, &mut skipped, &mut seq).unwrap();

        // a.ts fits in one unit; README.md is over the chunk size and is split.
        let whole: Vec<&Unit> = units
            .iter()
            .filter(|u| matches!(u, Unit::Read { files, .. } if files.iter().any(|f| matches!(f, ReadFileEntry::Whole(f) if f == "a.ts"))))
            .collect();
        assert_eq!(whole.len(), 1, "{units:?}");

        let split: Vec<&Unit> = units
            .iter()
            .filter(|u| matches!(u, Unit::Read { files, .. } if files.iter().any(|f| matches!(f, ReadFileEntry::Range { file, .. } if file == "README.md"))))
            .collect();
        assert!(!split.is_empty(), "{units:?}");
    }

    #[test]
    fn stale_consumer_produces_unit_when_range_excludes_version() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^5.5.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1", "main": "index.js"}).to_string(),
        )
        .unwrap();
        fs::write(lib_dir.join("index.js"), "module.exports = {};\n").unwrap();
        fs::write(
            app_dir.join("uses-lib.ts"),
            "import { thing } from '@org/lib';\nthing();\n",
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];

        let out = plan(&materialized, &rules).unwrap();
        let edge_units: Vec<&Unit> = out.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        assert_eq!(edge_units.len(), 1, "{:?}", out.units);
        let Unit::Edge { range_admits, sites, pinned, library_version, .. } = edge_units[0] else { panic!() };
        assert!(!range_admits);
        assert_eq!(sites.len(), 1);
        assert_eq!(pinned, "^5.5.0");
        assert_eq!(library_version, "8.1.1");

        assert_eq!(out.totals.edges.len(), 1);
        assert_eq!(out.totals.edges[0].range_admits, Some(false));
    }

    #[test]
    fn stale_consumer_produces_no_unit_when_range_admits_version() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^8.0.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1"}).to_string(),
        )
        .unwrap();
        fs::write(app_dir.join("uses-lib.ts"), "import { thing } from '@org/lib';\n").unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];

        let out = plan(&materialized, &rules).unwrap();
        let edge_units: Vec<&Unit> = out.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        assert!(edge_units.is_empty(), "{:?}", out.units);
        assert_eq!(out.totals.edges.len(), 1);
        assert_eq!(out.totals.edges[0].range_admits, Some(true));
    }

    #[test]
    fn skipped_records_oversized_and_non_utf8_files() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("big.ts"), vec![b'a'; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        fs::write(dir.path().join("bad.ts"), [0xFFu8, 0xFE, 0x00]).unwrap();

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let _ = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &PlanParams::default()).unwrap();
        let reasons: Vec<&str> = skipped.iter().map(|s| s.reason.as_str()).collect();
        assert!(reasons.iter().any(|r| r.contains("exceeds")), "{reasons:?}");
        assert!(reasons.iter().any(|r| r.contains("UTF-8")), "{reasons:?}");
    }


    #[test]
    fn merge_windows_carries_every_hit_line_in_a_merged_span() {
        let spans = merge_windows(&[1, 62], 30, 1000);
        assert_eq!(spans.len(), 1, "{spans:?}");
        let (start, end, first, hits) = &spans[0];
        assert_eq!(*first, 1);
        assert_eq!(hits, &vec![1, 62]);
        assert_eq!(*start, 1);
        assert_eq!(*end, 92);
    }


    #[test]
    fn by_rule_seeds_a_rule_that_matched_nothing_at_zero() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("x.ts"), "const x = 1;\n").unwrap();

        let sources = vec![resolved("app", dir.path())];
        let materialized = materialized_for(sources, Vec::new());
        let rules = vec![site_rule()];

        let out = plan(&materialized, &rules).unwrap();
        assert_eq!(out.totals.units, 0);
        let t = out.totals.by_rule.get("swallowed-error").expect("rule seeded even with zero matches");
        assert_eq!(t.units, 0);
        assert_eq!(t.est_tokens, 0);
    }


    #[test]
    fn edge_import_regex_covers_every_import_shape_with_a_terminator() {
        let dir = TempDir::new().unwrap();
        let lines = [
            "const x = require('@org/lib-extra');", // must NOT match @org/lib
            "const y = require('@org/lib');",
            "const z = import('@org/lib');",
            "import '@org/lib';",
            "import type { X } from '@org/lib';",
            "import { Y } from '@org/lib/sub';",
            "import { Z } from '@org/lib-extra';", // must NOT match @org/lib
        ];
        fs::write(dir.path().join("x.ts"), lines.join("\n")).unwrap();

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let rule = edge_rule();
        let hits = collect_edge_import_sites(&rule, "@org/lib", &mut files, &mut skipped, "app").unwrap();
        let all_hit_lines: Vec<usize> = hits.iter().flat_map(|(s, _)| s.hits.clone()).collect();

        // Lines 1 and 7 are the `-extra` false positives.
        assert!(all_hit_lines.contains(&2), "{all_hit_lines:?}");
        assert!(all_hit_lines.contains(&3), "{all_hit_lines:?}");
        assert!(all_hit_lines.contains(&4), "{all_hit_lines:?}");
        assert!(all_hit_lines.contains(&5), "{all_hit_lines:?}");
        assert!(all_hit_lines.contains(&6), "{all_hit_lines:?}");
        assert!(!all_hit_lines.contains(&1), "{all_hit_lines:?}");
        assert!(!all_hit_lines.contains(&7), "{all_hit_lines:?}");
    }


    #[test]
    fn pinned_range_resolves_a_peer_only_pin() {
        let pkg = serde_json::json!({"peerDependencies": {"@org/lib": "^5.5.0"}});
        assert_eq!(pinned_range(&pkg, "@org/lib"), Some("^5.5.0".to_string()));
    }

    #[test]
    fn pinned_range_resolves_an_optional_only_pin() {
        let pkg = serde_json::json!({"optionalDependencies": {"@org/lib": "^5.5.0"}});
        assert_eq!(pinned_range(&pkg, "@org/lib"), Some("^5.5.0".to_string()));
    }

    #[test]
    fn pinned_range_ledger_note_names_all_four_fields_when_absent() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(app_dir.join("package.json"), serde_json::json!({}).to_string()).unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1"}).to_string(),
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];
        let out = plan(&materialized, &rules).unwrap();

        let note = out.totals.edges[0].note.as_deref().unwrap_or("");
        for field in ["dependencies", "devDependencies", "peerDependencies", "optionalDependencies"] {
            assert!(note.contains(field), "{note}");
        }
    }


    #[test]
    fn prerelease_library_version_notes_the_tag_in_the_ledger() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^5.5.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1-rc.1"}).to_string(),
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];
        let out = plan(&materialized, &rules).unwrap();

        assert_eq!(out.totals.edges.len(), 1);
        let note = out.totals.edges[0].note.as_deref().unwrap_or("");
        assert!(note.contains("prerelease"), "{note}");
        assert!(note.contains("rc.1"), "{note}");
    }


    #[test]
    fn edge_unit_carries_library_entry_points_and_changelog() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(lib_dir.join("dist")).unwrap();
        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^5.5.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1", "main": "dist/index.js"}).to_string(),
        )
        .unwrap();
        fs::write(lib_dir.join("dist/index.js"), "module.exports = {};\n").unwrap();
        fs::write(lib_dir.join("CHANGELOG.md"), "## 8.1.1\n- breaking change\n").unwrap();
        fs::write(
            app_dir.join("uses-lib.ts"),
            "import { thing } from '@org/lib';\nthing();\n",
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];
        let out = plan(&materialized, &rules).unwrap();

        let edge_units: Vec<&Unit> = out.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        assert_eq!(edge_units.len(), 1, "{:?}", out.units);
        let Unit::Edge { library_tree, library_surface, note, .. } = edge_units[0] else { panic!() };
        assert_eq!(library_tree, &lib_dir);
        assert!(library_surface.contains(&"dist/index.js".to_string()), "{library_surface:?}");
        assert!(library_surface.contains(&"CHANGELOG.md".to_string()), "{library_surface:?}");
        assert!(note.is_none(), "{note:?}");
    }


    #[test]
    fn edge_unit_rejects_library_surface_path_traversal() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        // Nested so that `../../../secret.txt` resolves to a real file outside the library.
        let lib_dir = workdir.path().join("nested").join("deep").join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(lib_dir.join("dist")).unwrap();
        fs::write(workdir.path().join("secret.txt"), "TOP SECRET, DO NOT LEAK\n").unwrap();

        // An entry point that is a symlink out of the library.
        let outside_dir = TempDir::new().unwrap();
        fs::write(outside_dir.path().join("evil.js"), "leak_everything();\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside_dir.path().join("evil.js"), lib_dir.join("evil-link.js")).unwrap();

        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^5.5.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({
                "version": "8.1.1",
                "main": "../../../secret.txt",
                "module": "dist/index.js",
                "types": "evil-link.js",
            })
            .to_string(),
        )
        .unwrap();
        fs::write(lib_dir.join("dist/index.js"), "module.exports = {};\n").unwrap();
        fs::write(
            app_dir.join("uses-lib.ts"),
            "import { thing } from '@org/lib';\nthing();\n",
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];
        let out = plan(&materialized, &rules).unwrap();

        let edge_units: Vec<&Unit> = out.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        assert_eq!(edge_units.len(), 1, "{:?}", out.units);
        let Unit::Edge { library_surface, est_tokens, .. } = edge_units[0] else { panic!() };
        assert!(!library_surface.iter().any(|s| s.contains("secret")), "{library_surface:?}");
        assert!(!library_surface.iter().any(|s| s.contains("evil")), "{library_surface:?}");
        assert_eq!(library_surface, &vec!["dist/index.js".to_string()], "{library_surface:?}");

        let traversal_skips: Vec<&SkippedEntry> = out
            .totals
            .skipped
            .iter()
            .filter(|s| s.reason == "library_surface_outside_tree")
            .collect();
        assert_eq!(traversal_skips.len(), 2, "{:?}", out.totals.skipped);
        assert!(
            traversal_skips.iter().any(|s| s.file == "../../../secret.txt"),
            "{traversal_skips:?}"
        );
        assert!(
            traversal_skips.iter().any(|s| s.file == "evil-link.js"),
            "{traversal_skips:?}"
        );
        assert!(
            traversal_skips.iter().all(|s| s.source.as_deref() == Some("lib")),
            "{traversal_skips:?}"
        );

        // The same library without the malicious fields: the estimate must not change.
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1", "module": "dist/index.js"}).to_string(),
        )
        .unwrap();
        let sources_clean = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized_clean = materialized_for(sources_clean, edge_spec("app", "lib", "@org/lib"));
        let out_clean = plan(&materialized_clean, &rules).unwrap();
        let clean_edge_units: Vec<&Unit> =
            out_clean.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        let Unit::Edge { est_tokens: clean_tokens, .. } = clean_edge_units[0] else { panic!() };
        assert_eq!(est_tokens, clean_tokens);
    }


    #[test]
    fn edge_with_no_library_surface_emits_no_unit_but_ledgers_the_reason() {
        let workdir = TempDir::new().unwrap();
        let app_dir = workdir.path().join("app");
        let lib_dir = workdir.path().join("lib");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&lib_dir).unwrap();
        fs::write(
            app_dir.join("package.json"),
            serde_json::json!({"dependencies": {"@org/lib": "^5.5.0"}}).to_string(),
        )
        .unwrap();
        fs::write(
            lib_dir.join("package.json"),
            serde_json::json!({"version": "8.1.1"}).to_string(),
        )
        .unwrap();
        fs::write(
            app_dir.join("uses-lib.ts"),
            "import { thing } from '@org/lib';\nthing();\n",
        )
        .unwrap();

        let sources = vec![resolved("app", &app_dir), resolved("lib", &lib_dir)];
        let materialized = materialized_for(sources, edge_spec("app", "lib", "@org/lib"));
        let rules = vec![edge_rule()];
        let out = plan(&materialized, &rules).unwrap();

        let edge_units: Vec<&Unit> = out.units.iter().filter(|u| matches!(u, Unit::Edge { .. })).collect();
        assert!(edge_units.is_empty(), "{:?}", out.units);

        assert_eq!(out.totals.edges.len(), 1, "{:?}", out.totals.edges);
        let note = out.totals.edges[0].note.as_deref().unwrap_or("");
        assert!(note.contains("no package.json entry point"), "{note}");
        assert!(note.contains("no unit emitted: nothing to compare against"), "{note}");
    }


    #[test]
    fn symlinks_are_recorded_in_skipped_and_never_followed() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("real.ts"), "const x = 1;\n").unwrap();

        let outside = TempDir::new().unwrap();
        fs::create_dir_all(outside.path().join("secret")).unwrap();
        fs::write(outside.path().join("secret/leak.ts"), "catch (e) {}").unwrap();
        fs::write(outside.path().join("file-leak.ts"), "catch (e) {}").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join("link-dir")).unwrap();
            std::os::unix::fs::symlink(
                outside.path().join("file-leak.ts"),
                dir.path().join("link-file.ts"),
            )
            .unwrap();
        }

        let sources = vec![resolved("app", dir.path())];
        let materialized = materialized_for(sources, Vec::new());
        let rules = vec![site_rule()];
        let out = plan(&materialized, &rules).unwrap();

        for unit in &out.units {
            if let Unit::Site { sites, .. } = unit {
                for s in sites {
                    assert!(!s.file.contains("leak"), "{s:?}");
                }
            }
        }
        let symlink_skips: Vec<&SkippedEntry> =
            out.totals.skipped.iter().filter(|s| s.reason.contains("symlink")).collect();
        assert_eq!(symlink_skips.len(), 2, "{:?}", out.totals.skipped);
        assert!(symlink_skips.iter().any(|s| s.file == "link-dir"), "{symlink_skips:?}");
        assert!(symlink_skips.iter().any(|s| s.file == "link-file.ts"), "{symlink_skips:?}");
    }


    #[test]
    fn plan_is_deterministic_across_repeated_runs() {
        let dir = TempDir::new().unwrap();
        let mut lines = vec!["function a() {".to_string(), "  try {}".to_string(), "  catch (e) {}".to_string(), "}".to_string()];
        for _ in 0..80 {
            lines.push(String::new());
        }
        lines.push("function b() {".to_string());
        lines.push("  p().catch(e => {})".to_string());
        fs::write(dir.path().join("x.ts"), lines.join("\n")).unwrap();
        fs::write(dir.path().join("README.md"), "docs\n").unwrap();

        let sources = vec![resolved("app", dir.path())];
        let materialized = materialized_for(sources, Vec::new());
        let rules = vec![site_rule(), read_rule()];

        let out1 = plan(&materialized, &rules).unwrap();
        let out2 = plan(&materialized, &rules).unwrap();
        let units1 = serde_json::to_value(&out1.units).unwrap();
        let units2 = serde_json::to_value(&out2.units).unwrap();
        assert_eq!(units1, units2);
    }

    #[test]
    fn glob_matcher_mutation_excludes_pattern_must_actually_filter() {
        let dir = TempDir::new().unwrap();
        fs::create_dir_all(dir.path().join("node_modules")).unwrap();
        fs::write(dir.path().join("node_modules/pkg.ts"), "catch (e) {}").unwrap();
        fs::write(dir.path().join("real.ts"), "catch (e) {}").unwrap();

        let mut skipped = Vec::new();
        let mut files = SourceFiles::new(dir.path(), walk_all(dir.path(), "app").0);
        let source = resolved("app", dir.path());
        let mut seq = 1usize;
        let units = collect_site_units(&site_rule(), &source, &mut files, &mut skipped, &mut seq, &PlanParams::default()).unwrap();
        let files_hit: Vec<&str> = units
            .iter()
            .flat_map(|u| match u {
                Unit::Site { sites, .. } => sites.iter().map(|s| s.file.as_str()).collect::<Vec<_>>(),
                _ => vec![],
            })
            .collect();
        assert_eq!(files_hit, vec!["real.ts"], "{files_hit:?}");
    }


    /// Also pins the findings and mods directories: with an ambient one, an earlier run's mods reached the
    /// golden comparison.
    struct ReviewV2HomeGuard {
        /// Held, never read: the guard IS its `Drop`, which restores every
        /// variable it displaced. `dead_code` reads that as a removable field.
        _isolated: darkmux_types::test_isolation::IsolatedState,
    }
    impl ReviewV2HomeGuard {
        fn set(p: &Path) -> Self {
            let isolated = darkmux_types::test_isolation::IsolatedState::new();
            std::env::set_var("DARKMUX_HOME", p);
            std::env::set_var("DARKMUX_FINDINGS_DIR", p.join("findings"));
            std::env::set_var("DARKMUX_MODS_DIR", p.join("mods"));
            Self { _isolated: isolated }
        }
    }

    fn review_fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/review")
    }

    fn review_diff_text() -> String {
        fs::read_to_string(review_fixture_dir().join("diff.patch")).unwrap()
    }

    /// Every rule plans for real; findings and mods are stubs (no model), then gathered and delivered.
    /// Why: #2310.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_HOME, a process-global
    fn review_fixture_plans_every_rule_and_delivers_one_comment_per_form() {
        use darkmux_crew::step_kinds::StepKind as _;
        let home = TempDir::new().unwrap();
        let _g = ReviewV2HomeGuard::set(home.path());
        const MISSION: &str = "review-2310-fixture";
        const PHASE: &str = "review-2310-fixture-deliver";
        darkmux_crew::lifecycle::save_phase(&darkmux_crew::types::Phase {
            id: PHASE.into(),
            mission_id: MISSION.into(),
            description: String::new(),
            display_name: None,
            status: darkmux_crew::types::PhaseStatus::Running,
            created_ts: 1,
            started_ts: None,
            completed_ts: None,
            abandoned_ts: None,
            task_ids: vec!["deliver".into()],
        })
        .unwrap();

        let tree = review_fixture_dir().join("tree");
        let diff_text = review_diff_text();
        let materialized = materialized_for(vec![diff_source_at(&tree, "app", &"f".repeat(40))], Vec::new());
        let (rules, _) = darkmux_crew::rules::load_all(None);
        for rule_id in ["existing-solution", "union-vs-enum", "shared-symbol-callers", "swallowed-error", "unnamed-predicate"] {
            let rule = rules.get(rule_id).unwrap_or_else(|| panic!("rule {rule_id} must be registered"));
            let plan = plan_diff_rule(&materialized, rule, &diff_text, PlanParams::default())
                .unwrap_or_else(|e| panic!("planning {rule_id}: {e:#}"));
            assert!(
                !plan.units.is_empty(),
                "rule {rule_id} must plan at least one site over the fixture diff — the mechanical prefilter/window step found nothing"
            );
            // One completed unit step per planned unit: `records.gather` counts coverage from steps, not from plans.
            // Why: #2361.
            let unit_ids: Vec<String> = plan.units.iter().map(|u| u.id().to_string()).collect();
            let wrapped = darkmux_crew::step_output::Output::wrap(
                darkmux_crew::step_output::labels::PLAN,
                plan,
                darkmux_crew::step_output::Producer::of(MISSION, "plan-task", "plan-step"),
            );
            let plan_path =
                darkmux_crew::loader::missions_dir().join(MISSION).join("plan").join(format!("{rule_id}.json"));
            crate::crawl::plan_step::write_plan(&plan_path, &wrapped).unwrap();
            for unit_id in unit_ids {
                darkmux_crew::lifecycle::save_step(
                    MISSION,
                    PHASE,
                    &darkmux_crew::types::Step {
                        id: format!("unit-{rule_id}-{unit_id}-step"),
                        task_id: format!("unit-{rule_id}-{unit_id}"),
                        kind: "dispatch.unit".into(),
                        gate: None,
                        status: darkmux_crew::types::NodeStatus::Complete,
                        config: serde_json::json!({ "rule": rule_id, "unit": unit_id }),
                        started_ts: None,
                        completed_ts: None,
                        output: None,
                        stop_reason: None,
                    },
                )
                .unwrap();
            }
        }

        let findings_root = darkmux_crew::findings::findings_dir();
        let mods_root = darkmux_crew::mods::mods_dir();
        let mk_finding = |dispatch: &str, seq: u64, rule: &str, confirm: Option<&str>, file: &str, line: u32, evidence: &str, why: &str| {
            // The launcher stamps `source`; without it a container path cannot be mapped to the repo's. Why: #2361.
            let mut context = serde_json::json!({ "rule": rule, "source": "app" });
            if let Some(c) = confirm {
                context["confirm"] = serde_json::json!(c);
            }
            let rec = darkmux_crew::findings::build_record(
                dispatch,
                seq,
                "2026-09-05T00:00:00Z".to_string(),
                "create_finding",
                darkmux_crew::findings::Proposer { handle: "reviewer".into(), model: "test".into(), machine_id: None },
                darkmux_crew::findings::Scope { mission_id: Some(MISSION.into()), phase_id: Some(PHASE.into()), step_id: None },
                Some(serde_json::from_value(context).unwrap()),
                serde_json::json!({ "file": file, "line": line, "pattern": rule, "evidence": evidence, "why": why }),
            );
            darkmux_crew::findings::materialize(&findings_root, &rec).unwrap();
            rec.key
        };

        // Gate passed and inside the diff, so it renders as an inline suggestion.
        let se_key = mk_finding(
            "sess-fix",
            1,
            "swallowed-error",
            None,
            "src/billing.ts",
            5,
            "} catch (e) {",
            "the catch block swallows the error",
        );
        // Gate failed. The file is the container's path, as the live run stored it. Why: #2361.
        let up_key = mk_finding(
            "sess-fix",
            2,
            "unnamed-predicate",
            None,
            "/workspace/app/src/auth.ts",
            3,
            "if ((user.role === \"admin\" ...",
            "the condition is hard to read at a glance",
        );
        let es_key = mk_finding(
            "sess-fix",
            3,
            "existing-solution",
            Some("question"),
            "src/retry.ts",
            3,
            "export function retryWithBackoff",
            "did you check for an existing retry helper",
        );
        let uve_key = mk_finding(
            "sess-fix",
            4,
            "union-vs-enum",
            Some("search"),
            "src/status.ts",
            3,
            "LogLevel in types.ts overlaps this new union",
            "a new string-literal union may duplicate an existing enum",
        );
        let ssc_key = mk_finding(
            "sess-fix",
            5,
            "shared-symbol-callers",
            Some("search"),
            "src/shared.ts",
            4,
            "3 callers found: caller_a.ts, caller_b.ts, caller_c.ts",
            "a shared function's signature changed",
        );

        // The kit carries the container's `a/<source-id>/` headers: unmapped, it does not apply. Why: #2361.
        const CLAMP_KIT: &str = "diff --git a/app/src/billing.ts b/app/src/billing.ts\n--- a/app/src/billing.ts\n+++ b/app/src/billing.ts\n@@ -5,1 +5,1 @@\n-  } catch (e) {\n+  } catch (e) {\n+    console.error(e);\n";
        // Goes through the real emission producer, so the container-to-repo path mapping is exercised.
        // Why: #2361.
        let mk_mod = |for_key: &str, kit: &str, gate: Option<bool>| -> String {
            let rec = darkmux_crew::mods::create_from_emission(
                &mods_root,
                &findings_root,
                "coder (test)",
                &[for_key.to_string()],
                kit,
                &[],
                darkmux_crew::findings::Scope {
                    mission_id: Some(MISSION.into()),
                    phase_id: Some(PHASE.into()),
                    step_id: None,
                },
                Some("app"),
                None,
                Vec::new(),
            )
            .unwrap();
            if let Some(passed) = gate {
                darkmux_crew::mods::record_gate(
                    &mods_root,
                    &rec.key,
                    Some(darkmux_crew::mods::GateOutcome { passed, command: "true".into(), exit_code: Some(if passed { 0 } else { 1 }), applied: Some(true), reason: None }),
                    None,
                )
                .unwrap();
            }
            rec.key
        };
        let se_mod = mk_mod(&se_key, CLAMP_KIT, Some(true));
        assert_eq!(
            darkmux_crew::mods::load_at(&mods_root, &se_mod).unwrap().unwrap().kit.as_deref(),
            Some("diff --git a/src/billing.ts b/src/billing.ts\n--- a/src/billing.ts\n+++ b/src/billing.ts\n@@ -5,1 +5,1 @@\n-  } catch (e) {\n+  } catch (e) {\n+    console.error(e);\n"),
            "the stored kit must be in the repo's coordinates, not the container's"
        );
        mk_mod(&up_key, "a proposed fix nobody sees", Some(false));

        let gather_step = darkmux_crew::types::Step {
            id: "records-gather-step".into(),
            task_id: "deliver".into(),
            kind: darkmux_crew::step_kinds::RECORDS_GATHER_KIND.into(),
            gate: None,
            status: darkmux_crew::types::NodeStatus::Planned,
            config: serde_json::json!({ "diff_file": review_fixture_dir().join("diff.patch").to_string_lossy() }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = darkmux_crew::types::Task {
            repo_root: None,
            branch: None,
            id: "deliver".into(),
            phase_id: PHASE.into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["records-gather-step".into(), "deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
            run_on: darkmux_crew::types::default_run_on(),
        };
        let gather_out =
            darkmux_crew::step_kinds::RecordsGatherStepKind.run(&gather_step, &task, &std::collections::BTreeMap::new(), &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission("m-test").unwrap())).unwrap();
        let mut input = std::collections::BTreeMap::new();
        input.insert("records-gather-step".to_string(), gather_out.output);

        let emit_path = home.path().join("review-payload.json");
        let deliver_step = darkmux_crew::types::Step {
            id: "deliver-step".into(),
            task_id: "deliver".into(),
            kind: darkmux_crew::step_kinds::DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: darkmux_crew::types::NodeStatus::Planned,
            config: serde_json::json!({
                "emit": emit_path.to_string_lossy(),
                "attribution": "darkmux — advisory, not a merge gate."
            }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        darkmux_crew::step_kinds::DeliverGithubReviewStepKind.run(&deliver_step, &task, &input, &darkmux_crew::step_kinds::StepRunCtx::solo(darkmux_types::session_id::RunId::mission("m-test").unwrap())).unwrap();
        let payload: darkmux_crew::step_kinds::DeliverOutcome =
            serde_json::from_str(&fs::read_to_string(&emit_path).unwrap()).unwrap();
        assert_eq!(payload.mode, "review");
        let review = payload.review.clone().unwrap();

        // Every anchored finding is an inline comment; the body is only a summary. Why: #2429.
        assert_eq!(review.comments.len(), 5, "1 suggestion (swallowed-error's gated mod) + 4 plain comments: {review:?}");
        // This fixture saves no config snapshot, so the denominator falls back to the rules that ran.
        assert!(review.body.contains("review ran: 5 of 5 rules reviewed"), "{}", review.body);
        assert!(
            review.body.contains("This review checks a fixed set of rules; it is not a full design review."),
            "the standing narrowness, in the author's frame: {}",
            review.body
        );
        // Each comment names its rule id, never darkmux's own finding key. Why: #2310.
        for key in [&se_key, &up_key, &es_key, &uve_key, &ssc_key] {
            assert!(!review.body.contains(key.as_str()), "the record key {key} must not render: {}", review.body);
            assert!(
                review.comments.iter().all(|c| !c.body.contains(key.as_str())),
                "the record key {key} must not render in a comment either: {review:?}"
            );
        }
        assert!(
            review.comments.iter().any(|c| c.path == "src/retry.ts" && c.line == 3 && c.body.contains("`existing-solution`")),
            "existing-solution's finding is a plain comment tagged with its rule id: {review:?}"
        );
        assert!(
            review.comments.iter().any(|c| c.body.contains("did you check for an existing retry helper")),
            "{review:?}"
        );
        assert!(!review.body.contains("Worth a double check"), "{}", review.body);
        for (claim, location, rule) in [
            ("the condition is hard to read at a glance", ("src/auth.ts", 3), "unnamed-predicate"),
            ("a new string-literal union may duplicate an existing enum", ("src/status.ts", 3), "union-vs-enum"),
            ("a shared function's signature changed", ("src/shared.ts", 4), "shared-symbol-callers"),
        ] {
            assert!(
                review.comments.iter().any(|c| {
                    c.path == location.0 && c.line == location.1 && c.body.contains(claim) && c.body.contains(&format!("`{rule}`"))
                }),
                "{claim:?} at {location:?} tagged `{rule}` must be a plain comment: {review:?}"
            );
        }
        // No renderer reads `evidence`. Why: #2429.
        assert!(
            !review.body.contains("3 callers found") && review.comments.iter().all(|c| !c.body.contains("3 callers found")),
            "`evidence` must not render anywhere: {review:?}"
        );
        // The author never sees darkmux's internal vocabulary; rule ids are the exception. Why: #2310.
        let mut spoken = review.body.clone();
        for c in &review.comments {
            spoken.push('\n');
            spoken.push_str(&c.body);
        }
        let spoken = spoken.to_lowercase();
        // Compound forms only: the bare words appear in ordinary review prose. Why: #2398.
        for word in ["search-confirmed", "mod-form", "question-form", "confirm form", "crawl unit", "the kit", "dispatch session"] {
            assert!(!spoken.contains(word), "the review speaks darkmux's own procedure word {word:?}: {spoken}");
        }

        // A minted mod key holds the wall clock, so keys are normalized first. Why: #2438.
        let actual = normalize_mod_keys(&serde_json::to_string_pretty(&payload).unwrap());
        let golden_path = review_fixture_dir().join("golden-payload.json");
        if std::env::var("DARKMUX_REVIEW_V2_GOLDEN_UPDATE").is_ok() {
            fs::write(&golden_path, format!("{actual}\n")).unwrap();
        } else {
            let expected = fs::read_to_string(&golden_path).unwrap_or_else(|_| {
                panic!("read {} — run with DARKMUX_REVIEW_V2_GOLDEN_UPDATE=1 to generate it", golden_path.display())
            });
            // Parsed, not textual: key order is a serde_json feature detail.
            let parse = |t: &str| serde_json::from_str::<serde_json::Value>(t).expect("golden is JSON");
            assert_eq!(
                parse(&actual),
                parse(&expected),
                "the rendered payload drifted from the committed golden at {}",
                golden_path.display()
            );
        }
    }

    fn normalize_mod_keys(text: &str) -> String {
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut i = 0;
        while i < bytes.len() {
            if text[i..].starts_with("mod-") {
                let rest = &text[i + 4..];
                let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
                if digits > 0 && rest[digits..].starts_with('-') {
                    let hex = rest[digits + 1..].chars().take_while(|c| c.is_ascii_hexdigit()).count();
                    if hex == 6 {
                        out.push_str("mod-<key>");
                        i += 4 + digits + 1 + 6;
                        continue;
                    }
                }
            }
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
        out
    }
}
