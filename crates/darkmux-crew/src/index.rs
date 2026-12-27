//! (#45) SQLite index derived from crew manifests: `rebuild()` refills it from disk, `status()` reports drift. The
//! schema choices (composite phase key, deferred FKs, the hand-off targets table) and their reasons are in #3914.

use crate::loader;
use crate::types::*;
use darkmux_types::paths::{resolve, ResolveScope};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Bump on every derived-table shape change: the bump is the read path's staleness signal ([`ensure_fresh_index`]),
/// and each rebuild recreates `REBUILD_TABLES` (#914). Per-version history: #448, #914, #999, #2142, #2954, #3796.
const SCHEMA_VERSION: i32 = 10;

/// (#2142) The one list of `missions.status` wire values the CHECK is generated from; a test keeps it in step with
/// `mission_status_str`.
const MISSION_STATUS_VALUES: &[&str] = &["active", "finalized", "aborted"];

fn mission_status_check_sql() -> String {
    MISSION_STATUS_VALUES
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// A plain `str::replace` rather than `format!`, so the DDL's literal braces need no escaping.
fn rendered_schema_sql() -> String {
    SCHEMA_SQL.replace("{MISSION_STATUS_LIST}", &mission_status_check_sql())
}

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS source_files (
    path          TEXT PRIMARY KEY,
    kind          TEXT NOT NULL CHECK (kind IN ('role','role-prompt','skill','crew','mission','phase')),
    mtime         INTEGER NOT NULL,
    content_hash  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS roles (
    id                      TEXT PRIMARY KEY,
    description             TEXT NOT NULL,
    prompt_path             TEXT,
    tool_palette_json       TEXT NOT NULL,
    escalation_contract_tag TEXT NOT NULL CHECK (
        escalation_contract_tag IN ('bail-with-explanation','retry-with-hint','hand-off-to')
    )
);

CREATE TABLE IF NOT EXISTS role_escalation_targets (
    role_id        TEXT PRIMARY KEY REFERENCES roles(id) ON DELETE CASCADE,
    target_role_id TEXT NOT NULL REFERENCES roles(id)
);

CREATE TABLE IF NOT EXISTS skills (
    id          TEXT PRIMARY KEY,
    description TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS role_skills (
    role_id       TEXT NOT NULL REFERENCES roles(id) ON DELETE CASCADE,
    skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
    PRIMARY KEY (role_id, skill_id)
);
CREATE INDEX IF NOT EXISTS idx_role_skills_skill_id ON role_skills(skill_id);

CREATE TABLE IF NOT EXISTS skill_keywords (
    skill_id TEXT NOT NULL REFERENCES skills(id) ON DELETE CASCADE,
    keyword       TEXT NOT NULL,
    weight        REAL NOT NULL,
    PRIMARY KEY (skill_id, keyword)
);

CREATE VIRTUAL TABLE IF NOT EXISTS skill_keywords_fts USING fts5(
    keyword,
    skill_id UNINDEXED,
    weight        UNINDEXED
);

CREATE TRIGGER IF NOT EXISTS skill_keywords_ai
AFTER INSERT ON skill_keywords
BEGIN
    INSERT INTO skill_keywords_fts(keyword, skill_id, weight)
    VALUES (NEW.keyword, NEW.skill_id, NEW.weight);
END;

CREATE TRIGGER IF NOT EXISTS skill_keywords_ad
AFTER DELETE ON skill_keywords
BEGIN
    DELETE FROM skill_keywords_fts
    WHERE keyword = OLD.keyword AND skill_id = OLD.skill_id;
END;

CREATE TRIGGER IF NOT EXISTS skill_keywords_au
AFTER UPDATE ON skill_keywords
BEGIN
    DELETE FROM skill_keywords_fts
    WHERE keyword = OLD.keyword AND skill_id = OLD.skill_id;
    INSERT INTO skill_keywords_fts(keyword, skill_id, weight)
    VALUES (NEW.keyword, NEW.skill_id, NEW.weight);
END;

CREATE TABLE IF NOT EXISTS crews (
    id          TEXT PRIMARY KEY,
    description TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS crew_members (
    crew_id  TEXT NOT NULL REFERENCES crews(id) ON DELETE CASCADE,
    role_id  TEXT NOT NULL REFERENCES roles(id),
    position TEXT NOT NULL CHECK (position IN ('lead','support')),
    PRIMARY KEY (crew_id, role_id)
);

CREATE TABLE IF NOT EXISTS missions (
    id           TEXT PRIMARY KEY,
    description  TEXT NOT NULL,
    status       TEXT NOT NULL CHECK (status IN ({MISSION_STATUS_LIST})),
    created_ts   INTEGER NOT NULL,
    started_ts   INTEGER,  -- Active transition; #95
    finalized_ts INTEGER   -- Finalized transition (terminal); #95, renamed from closed_ts (#1463 lineage)
);

CREATE TABLE IF NOT EXISTS phases (
    id              TEXT NOT NULL,
    mission_id      TEXT NOT NULL REFERENCES missions(id) ON DELETE CASCADE,
    description     TEXT NOT NULL,
    status          TEXT NOT NULL CHECK (status IN ('planned','running','complete','abandoned')),
    depends_on_json TEXT NOT NULL DEFAULT '[]',
    created_ts      INTEGER NOT NULL,
    started_ts      INTEGER,  -- Running transition; #95
    completed_ts    INTEGER,  -- Complete transition (terminal); #95
    abandoned_ts    INTEGER,  -- Abandoned transition (cleared on restart); #95
    PRIMARY KEY (id, mission_id)
);

-- Allocator territory (#46). Empty in Phase B; defined here for FK compatibility.
CREATE TABLE IF NOT EXISTS allocations (
    id                    INTEGER PRIMARY KEY AUTOINCREMENT,
    mission_id            TEXT,
    phase_id             TEXT,
    ticket_text           TEXT,
    ticket_hash           TEXT,
    suggested_crew_json   TEXT,
    confidence            REAL,
    operator_override_json TEXT,
    final_crew_json       TEXT,
    ts                    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS outcomes (
    allocation_id     INTEGER PRIMARY KEY REFERENCES allocations(id) ON DELETE CASCADE,
    phase_id         TEXT,
    mission_id        TEXT,
    wall_seconds      INTEGER,
    success           INTEGER NOT NULL CHECK (success IN (0,1)),
    postmortem_notes  TEXT,
    ts                INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS unmatched_terms (
    term      TEXT PRIMARY KEY,
    count     INTEGER NOT NULL DEFAULT 0,
    last_seen INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS meta_kv (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

-- (#994) cautions: DERIVED from the flow stream (a row per detector firing).
-- The mistakes the local crew has already made, keyed (when known) to the file
-- they happened in, so the retrieve slice can feed the relevant ones into the
-- next dispatch's brief. In REBUILD_TABLES → dropped + re-derived every rebuild
-- (the flow JSONL is the source of truth; this is a queryable index of it).
-- `file` is NULL for engagement-level firings (turn-level detectors, or a
-- cycle on a non-file tool). `code_hash` is the firing-time file hash for
-- staleness ranking: NULL until the runtime-side capture slice 2 emits it.
CREATE TABLE IF NOT EXISTS cautions (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    file        TEXT,
    kind        TEXT NOT NULL,
    severity    TEXT NOT NULL,
    detail      TEXT NOT NULL,
    code_hash   TEXT,
    mission_id  TEXT,
    phase_id   TEXT,
    session_id  TEXT,
    role        TEXT,
    model       TEXT,
    ts          TEXT NOT NULL   -- RFC3339 (lexicographic == chronological)
);
CREATE INDEX IF NOT EXISTS idx_cautions_file ON cautions(file);

-- (#999) The operator-authored engagement context (conventions, constraints,
-- decisions + the "why") lives in its own durable `lessons.db` store now
-- (`darkmux memory lesson`), NOT in this derived crew index. The scaffolded
-- `knowledge` table that briefly lived here (#998) is dropped by the `< 5`
-- migration in `init_schema`.
"#;

/// Dropped and refilled by a rebuild: derived from manifests, and `cautions` from the flow stream (#994). Allocator
/// tables and `meta_kv` hold runtime state and are preserved.
const REBUILD_TABLES: &[&str] = &[
    "source_files",
    "role_escalation_targets",
    "role_skills",
    "skill_keywords",
    "crew_members",
    "phases",
    "missions",
    "crews",
    "roles",
    "skills",
    CAUTIONS_TABLE,
];

/// Its refill reads every flow file, so a rebuild for an edited manifest keeps it. Why: #3801.
const CAUTIONS_TABLE: &str = "cautions";

/// `<paths.root>/index.db`, stable across releases: changing it silently invalidates every operator's index. Derived
/// from user-scope state, so a bare `<cwd>/.darkmux/` does not relocate it; `DARKMUX_HOME` still wins.
pub fn default_index_path() -> PathBuf {
    resolve(ResolveScope::ForceUser).root.join("index.db")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// FNV-1a 64, not cryptographic: it only tells an mtime change from a real edit.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce4_84222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn content_hash_hex(bytes: &[u8]) -> String {
    format!("{:016x}", fnv1a_64(bytes))
}

fn file_mtime(path: &Path) -> Result<i64> {
    let md = fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?;
    let modified = md
        .modified()
        .with_context(|| format!("mtime {}", path.display()))?;
    Ok(modified
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0))
}

fn escalation_tag(contract: &EscalationContract) -> &'static str {
    contract.kind().tag()
}

fn position_str(p: Position) -> &'static str {
    match p {
        Position::Lead => "lead",
        Position::Support => "support",
    }
}

fn mission_status_str(s: MissionStatus) -> &'static str {
    match s {
        MissionStatus::Active => "active",
        MissionStatus::Finalized => "finalized",
        MissionStatus::Aborted => "aborted",
        MissionStatus::Unknown => "unknown",
    }
}

fn phase_status_str(s: PhaseStatus) -> &'static str {
    match s {
        PhaseStatus::Planned => "planned",
        PhaseStatus::Running => "running",
        PhaseStatus::Complete => "complete",
        PhaseStatus::Abandoned => "abandoned",
        PhaseStatus::Unknown => "unknown",
    }
}

/// A full rebuild reads every flow file under the lock, and what waits for it must outlast that. Why: #3801.
const REBUILD_WAIT: Duration = Duration::from_secs(120);

fn create_parent(path: &Path) -> Result<()> {
    match path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(parent) => fs::create_dir_all(parent).with_context(|| format!("creating index parent {}", parent.display())),
        None => Ok(()),
    }
}

pub fn open_index(path: &Path) -> Result<Connection> {
    create_parent(path)?;
    set_up(Connection::open(path).with_context(|| format!("opening index db at {}", path.display()))?)
}

fn set_up(conn: Connection) -> Result<Connection> {
    conn.busy_timeout(REBUILD_WAIT)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    Ok(conn)
}

/// (#914) Drops `tables` first: `CREATE TABLE IF NOT EXISTS` cannot add a column to a table that is there.
fn init_schema(conn: &Connection, tables: &[&str]) -> Result<()> {
    let drops: String = tables.iter().map(|table| format!("DROP TABLE IF EXISTS {table};")).collect();
    conn.execute_batch(&drops).context("dropping derived tables for a clean rebuild (#914)")?;
    conn.execute_batch(&rendered_schema_sql()).context("applying index schema")?;
    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};")).context("setting user_version")
}

/// Every kind of operator file the index is built from, and its extension.
const SOURCE_KINDS: &[(&str, &str)] =
    &[("role", ".json"), (ROLE_PROMPT, ".md"), ("skill", ".json"), ("crew", ".json"), ("mission", ".json"), ("phase", ".json")];

/// Only its path is indexed, so an edit to one is no drift. Why: #3796.
const ROLE_PROMPT: &str = "role-prompt";

/// User-side files only: builtins are excluded so drift detection covers operator-owned state.
fn source_files(kind: &str, ext: &str) -> Result<Vec<(PathBuf, String)>> {
    let dir = kind_to_dir(kind);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let entries = fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
    let named = |p: &PathBuf| p.is_file() && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(ext));
    let files = entries.filter_map(|e| e.ok().map(|e| e.path())).filter(named);
    let hashed = |path: PathBuf| {
        let hash = source_hash(kind, &path);
        (path, hash)
    };
    Ok(files.map(hashed).collect())
}

/// An unreadable file has a state of its own: the loader warns and skips it, and becoming readable is a change.
fn source_hash(kind: &str, path: &Path) -> String {
    if kind == ROLE_PROMPT {
        return "present".to_string();
    }
    fs::read(path).map_or_else(|_| "unreadable".to_string(), |bytes| content_hash_hex(&bytes))
}

/// Through the loader's helpers, so `populate` and `status_at` read exactly the loader's directories.
fn kind_to_dir(kind: &str) -> PathBuf {
    match kind {
        "role" | ROLE_PROMPT => loader::roles_dir(),
        "skill" => loader::skills_dir(),
        "crew" => loader::crews_dir(),
        "mission" => loader::missions_dir(),
        "phase" => loader::phases_dir(),
        _ => unreachable!("unknown index kind: {kind}"),
    }
}

/// (#2912) A role's `skills` entry naming no defined skill, reachable on upgrade: 4.0 deleted the builtin
/// `mission-compiling` that a pre-4.0 user-tier role still names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DanglingSkillRef {
    pub role_id: String,
    pub skill_id: String,
    /// The user-tier manifest the operator edits; `None` for a builtin role.
    pub manifest: Option<PathBuf>,
}

/// Pure, so `populate` and [`dangling_skill_refs`] cannot disagree.
fn dangling_pairs<'a>(roles: &'a [Role], skills: &[Skill]) -> Vec<(&'a str, &'a str)> {
    let known: std::collections::HashSet<&str> = skills.iter().map(|s| s.id.as_str()).collect();
    roles
        .iter()
        .flat_map(|r| r.skills.iter().map(move |s| (r.id.as_str(), s.as_str())))
        .filter(|(_, s)| !known.contains(s))
        .collect()
}

/// (#2912) The index skips these links rather than failing the rebuild; `darkmux doctor` reports them.
pub fn dangling_skill_refs() -> Result<Vec<DanglingSkillRef>> {
    let roles = loader::load_roles()?;
    let skills = loader::load_skills()?;
    Ok(dangling_pairs(&roles, &skills)
        .into_iter()
        .map(|(role_id, skill_id)| DanglingSkillRef {
            role_id: role_id.to_string(),
            skill_id: skill_id.to_string(),
            manifest: loader::user_role_manifest_path(role_id),
        })
        .collect())
}

/// Refills every table derived from the manifests, and returns the warnings about what it left out.
fn populate(tx: &Connection) -> Result<Vec<String>> {
    populate_from(tx, load_manifests)
}

type Manifests = (Vec<Role>, Vec<Skill>, Vec<(PathBuf, Crew)>, Vec<Mission>, Vec<Phase>);

fn load_manifests() -> Result<Manifests> {
    Ok((loader::load_roles()?, loader::load_skills()?, loader::load_crews()?, loader::load_missions()?, loader::load_phases()?))
}

fn populate_from(tx: &Connection, load: impl FnOnce() -> Result<Manifests>) -> Result<Vec<String>> {
    // Hashed before they are loaded: an edit in between then reads as drift, not as already indexed.
    insert_source_files(tx)?;
    let manifests = load()?;
    insert_manifests(tx, &manifests)
}

fn insert_manifests(tx: &Connection, (roles, skills, crews, missions, phases): &Manifests) -> Result<Vec<String>> {
    let warnings = insert_team(tx, skills, roles, crews)?;
    insert_missions(tx, missions, phases)?;
    check_links(tx).and_then(|()| record_rebuild(tx)).map(|()| warnings)
}

/// Each in the order that what it names is there. Returns the warnings about what was left out.
fn insert_team(tx: &Connection, skills: &[Skill], roles: &[Role], crews: &[(PathBuf, Crew)]) -> Result<Vec<String>> {
    let mut warnings = Vec::new();
    // A dropped table fires no delete trigger, so the FTS mirror still holds the old rows.
    tx.execute_batch("DELETE FROM skill_keywords_fts;")?;
    insert_skills(tx, skills, &mut warnings)?;
    insert_roles(tx, roles, skills, &mut warnings)?;
    insert_crews(tx, crews, roles, &mut warnings).map(|()| warnings)
}

/// `PRAGMA foreign_keys` cannot be turned back on inside the rebuild's transaction. Why: #3801.
fn check_links(tx: &Connection) -> Result<()> {
    for table in REBUILD_TABLES {
        let broken = tx.query_row(&format!("PRAGMA foreign_key_check({table})"), [], |r| r.get::<_, String>(2)).optional()?;
        if let Some(parent) = broken {
            anyhow::bail!("a row of `{table}` names one that `{parent}` does not hold");
        }
    }
    Ok(())
}

fn record_rebuild(conn: &Connection) -> Result<()> {
    let facts = [
        ("last_rebuild_ts", now_unix().to_string()),
        ("darkmux_version", env!("CARGO_PKG_VERSION").to_string()),
        ("schema_version", SCHEMA_VERSION.to_string()),
    ];
    facts.iter().try_for_each(|(key, value)| upsert_meta(conn, key, value))
}

/// `items` without a repeated `key`: the first is kept, and each repeat goes to `repeat`. Why: #3798.
fn without_repeats<'a, T>(items: impl IntoIterator<Item = &'a T>, key: impl Fn(&'a T) -> &'a str, mut repeat: impl FnMut(&'a T)) -> Vec<&'a T> {
    let mut seen = std::collections::HashSet::new();
    let (first, repeats): (Vec<_>, Vec<_>) = items.into_iter().partition(|item| seen.insert(key(item)));
    repeats.into_iter().for_each(&mut repeat);
    first
}

/// Where the operator edits it, for a warning; a builtin has no file of theirs.
fn in_file(path: Option<PathBuf>) -> String {
    path.map_or_else(|| "a built-in manifest".to_string(), |p| p.display().to_string())
}

fn insert_skills(tx: &Connection, skills: &[Skill], warnings: &mut Vec<String>) -> Result<()> {
    for skill in skills {
        tx.execute(
            "INSERT INTO skills (id, description) VALUES (?1, ?2)",
            params![skill.id, skill.description],
        )?;
        let keywords = without_repeats(&skill.keywords, |kw| &kw.keyword, |kw| {
            let file = in_file(loader::user_skill_manifest_path(&skill.id));
            warnings.push(format!("warning: {file}: keyword '{}' is listed twice: the first is used (#3798)", kw.keyword));
        });
        for kw in keywords {
            tx.execute(
                "INSERT INTO skill_keywords (skill_id, keyword, weight) VALUES (?1, ?2, ?3)",
                params![skill.id, kw.keyword, kw.weight as f64],
            )?;
        }
    }
    Ok(())
}

/// (#906) Checked before inserting, so a dangling `HandOffTo` fails naming the role, not as an opaque deferred-FK
/// abort. Checked against the full role set, so forward references work.
fn check_hand_offs(roles: &[Role]) -> Result<()> {
    let known: std::collections::HashSet<&str> = roles.iter().map(|r| r.id.as_str()).collect();
    for role in roles {
        if let EscalationContract::HandOffTo(target) = &role.escalation_contract {
            if !known.contains(target.as_str()) {
                anyhow::bail!(
                    "role `{}` declares an escalation hand-off to `{}`, but no role with \
                     that id exists — fix the `escalation_contract` hand-off target or add \
                     the missing role",
                    role.id,
                    target
                );
            }
        }
    }
    Ok(())
}

fn insert_roles(tx: &Connection, roles: &[Role], skills: &[Skill], warnings: &mut Vec<String>) -> Result<()> {
    check_hand_offs(roles)?;
    // (#2912) A dangling skill link would fail the deferred FK and roll back the whole rebuild: skip the link, keep the
    // role, warn; doctor names the fix (contract 7).
    let dangling = dangling_pairs(roles, skills);
    for (role_id, skill_id) in &dangling {
        let file = in_file(loader::user_role_manifest_path(role_id));
        warnings.push(format!(
            "warning: {file}: role '{role_id}' names skill '{skill_id}', which no skill manifest defines: link skipped (#2912)"
        ));
    }
    let dangling: std::collections::HashSet<(&str, &str)> = dangling.into_iter().collect();
    for role in roles {
        insert_role(tx, role)?;
        let linked = role.skills.iter().filter(|s| !dangling.contains(&(role.id.as_str(), s.as_str())));
        let linked = without_repeats(linked, |s| s, |s| {
            let file = in_file(loader::user_role_manifest_path(&role.id));
            warnings.push(format!("warning: {file}: skill '{s}' is listed twice: the repeat is ignored (#3798)"));
        });
        for skill_id in linked {
            tx.execute("INSERT INTO role_skills (role_id, skill_id) VALUES (?1, ?2)", params![role.id, skill_id])?;
        }
    }
    Ok(())
}

fn insert_role(tx: &Connection, role: &Role) -> Result<()> {
    let tool_palette_json = serde_json::to_string(&role.tool_palette)?;
    let tag = escalation_tag(&role.escalation_contract);
    let prompt_path = role.prompt_path.as_ref().map(|p| p.to_string_lossy().into_owned());
    tx.execute(
        "INSERT INTO roles (id, description, prompt_path, tool_palette_json, escalation_contract_tag)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![role.id, role.description, prompt_path, tool_palette_json, tag],
    )?;
    if let EscalationContract::HandOffTo(target) = &role.escalation_contract {
        tx.execute(
            "INSERT INTO role_escalation_targets (role_id, target_role_id) VALUES (?1, ?2)",
            params![role.id, target],
        )?;
    }
    Ok(())
}

fn insert_crews(tx: &Connection, crews: &[(PathBuf, Crew)], roles: &[Role], warnings: &mut Vec<String>) -> Result<()> {
    let known: std::collections::HashSet<&str> = roles.iter().map(|r| r.id.as_str()).collect();
    let kept = without_repeats(crews, |(_, c)| &c.id, |(path, c)| {
        warnings.push(format!("warning: {}: crew id '{}' is already defined by another file: this one is skipped (#3798)", path.display(), c.id));
    });
    for (path, crew) in kept {
        let file = path.display();
        tx.execute(
            "INSERT INTO crews (id, description) VALUES (?1, ?2)",
            params![crew.id, crew.description],
        )?;
        let (members, unknown): (Vec<_>, Vec<_>) = crew.members.iter().partition(|m| known.contains(m.role_id.as_str()));
        for m in unknown {
            warnings.push(format!("warning: {file}: role '{}' does not exist: member skipped (#3798)", m.role_id));
        }
        let members = without_repeats(members, |m| &m.role_id, |m| {
            warnings.push(format!("warning: {file}: role '{}' is a member twice: the first is used (#3798)", m.role_id));
        });
        for m in members {
            tx.execute(
                "INSERT INTO crew_members (crew_id, role_id, position) VALUES (?1, ?2, ?3)",
                params![crew.id, m.role_id, position_str(m.position)],
            )?;
        }
    }
    Ok(())
}

fn insert_missions(tx: &Connection, missions: &[Mission], phases: &[Phase]) -> Result<()> {
    // (#2142) One mission's failed INSERT must not take down the rebuild: an ABORT conflict unwinds only the statement, so
    // warn and continue.
    let mut skipped_mission_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for mission in missions {
        let status_str = mission_status_str(mission.status);
        let inserted = tx.execute(
            "INSERT INTO missions (id, description, status, created_ts, started_ts, finalized_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                mission.id,
                mission.description,
                status_str,
                mission.created_ts as i64,
                mission.started_ts.map(|t| t as i64),
                mission.finalized_ts.map(|t| t as i64),
            ],
        );
        if let Err(e) = inserted {
            eprintln!(
                "warning: failed to index mission '{}' (status \"{status_str}\"): {e} — \
                 skipped, rebuild continuing (#2142)",
                mission.id
            );
            skipped_mission_ids.insert(mission.id.as_str());
        }
    }

    // (#2142, #3675) A phase whose mission is not indexed is skipped, since its deferred FK would fail the whole rebuild.
    let indexed_mission_ids = indexed_missions(missions, &skipped_mission_ids);
    for phase in phases {
        if skip_unindexed_phase(phase, &indexed_mission_ids, &skipped_mission_ids) {
            continue;
        }
        // (#1341) Phases are linear now; the column stays for schema stability and is always `[]`.
        let depends_on_json = "[]";
        tx.execute(
            "INSERT INTO phases (id, mission_id, description, status, depends_on_json, created_ts, started_ts, completed_ts, abandoned_ts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                phase.id,
                phase.mission_id,
                phase.description,
                phase_status_str(phase.status),
                depends_on_json,
                phase.created_ts as i64,
                phase.started_ts.map(|t| t as i64),
                phase.completed_ts.map(|t| t as i64),
                phase.abandoned_ts.map(|t| t as i64),
            ],
        )?;
    }
    Ok(())
}

fn insert_source_files(tx: &Connection) -> Result<()> {
    // User-side files only: builtins are gated by `meta_kv.darkmux_version`, not per-file mtime.
    for (kind, ext) in SOURCE_KINDS {
        for (path, hash) in source_files(kind, ext)? {
            let mtime = file_mtime(&path)?;
            tx.execute(
                "INSERT INTO source_files (path, kind, mtime, content_hash) VALUES (?1, ?2, ?3, ?4)",
                params![path.to_string_lossy(), *kind, mtime, hash],
            )?;
        }
    }
    Ok(())
}

fn indexed_missions<'a>(
    missions: &'a [Mission],
    skipped: &std::collections::HashSet<&str>,
) -> std::collections::HashSet<&'a str> {
    missions.iter().map(|m| m.id.as_str()).filter(|id| !skipped.contains(id)).collect()
}

#[derive(Debug, PartialEq, Eq)]
enum PhaseFate {
    Index,
    /// Its mission's INSERT was skipped, and already warned about (#2142).
    SkipQuietly,
    /// Its mission never loaded (#3675): warn once.
    SkipOrphan,
}

fn phase_fate(
    mission: &str,
    indexed: &std::collections::HashSet<&str>,
    skipped: &std::collections::HashSet<&str>,
) -> PhaseFate {
    if indexed.contains(mission) {
        PhaseFate::Index
    } else if skipped.contains(mission) {
        PhaseFate::SkipQuietly
    } else {
        PhaseFate::SkipOrphan
    }
}

fn skip_unindexed_phase(
    phase: &Phase,
    indexed: &std::collections::HashSet<&str>,
    skipped: &std::collections::HashSet<&str>,
) -> bool {
    let fate = phase_fate(&phase.mission_id, indexed, skipped);
    if fate == PhaseFate::SkipOrphan {
        let mission_file = crate::lifecycle::mission_path(&phase.mission_id);
        eprintln!("{}", orphan_phase_warning(phase, &mission_file, mission_file.is_file()));
    }
    fate != PhaseFate::Index
}

/// "Remove it" is advice only for a missing `mission.json`; a refused one holds a real mission, already warned about.
fn orphan_phase_warning(phase: &Phase, mission_file: &Path, exists: bool) -> String {
    let why = if exists {
        format!("whose {} could not be read (see the warning above)", mission_file.display())
    } else {
        format!(
            "which has no {}. If that directory is left over (for example from a test), remove it",
            mission_file.display()
        )
    };
    format!(
        "warning: phase '{}' names mission '{}', {why}. The phase is skipped and the rebuild \
         continues. (#3675)",
        phase.id, phase.mission_id
    )
}

fn upsert_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO meta_kv (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn read_meta(conn: &Connection, key: &str) -> Result<Option<String>> {
    let v = conn
        .query_row("SELECT value FROM meta_kv WHERE key = ?1", params![key], |r| r.get::<_, String>(0))
        .optional()?;
    Ok(v)
}

/// (#994, #1002) Mirrors the value-based `coder_phase::mission_cautions`; a change to `source` or `category` semantics
/// must update both.
fn is_detector_caution(rec: &darkmux_flow::FlowRecord) -> bool {
    matches!(rec.category, darkmux_flow::Category::Telemetry)
        && rec.source == Some(darkmux_flow::FlowSource::Detector)
}

/// (#994) Defaults are defensive: a malformed payload still yields a storable row rather than dropping the firing.
fn caution_fields(
    rec: &darkmux_flow::FlowRecord,
) -> (String, String, String, Option<String>, Option<String>) {
    let Some(darkmux_flow::Payload::TelemetryDetector(p)) = rec.payload.as_ref() else {
        return ("unknown".to_string(), "warn".to_string(), String::new(), None, None);
    };
    let file = p.area.as_ref().and_then(|a| a.files.first().cloned());
    let code_hash = p.area.as_ref().and_then(|a| a.code_hash.clone());
    (p.kind.as_str().to_string(), p.severity.as_str().to_string(), p.detail.clone(), file, code_hash)
}

/// (#994) Lines that do not parse (the schema header, a partial tail) are skipped. The scan is unbounded, acceptable
/// while rebuilds are occasional (#996).
fn derive_cautions(tx: &Connection) -> Result<()> {
    let dir = darkmux_flow::flows_dir();
    if !dir.exists() {
        return Ok(());
    }
    let mut insert = tx.prepare(
        "INSERT INTO cautions
            (file, kind, severity, detail, code_hash, mission_id, phase_id, session_id, role, model, ts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    for entry in
        fs::read_dir(&dir).with_context(|| format!("reading flows dir {}", dir.display()))?
    {
        let path = match entry {
            Ok(e) => e.path(),
            Err(_) => continue,
        };
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let mut stored = Ok(());
        let _ = darkmux_flow::reader::for_each_utf8_line(&path, |line| {
            stored = darkmux_flow::reader::parse_record(line).map_or(Ok(()), |rec| insert_caution(&mut insert, &rec));
            if stored.is_err() { std::ops::ControlFlow::Break(()) } else { std::ops::ControlFlow::Continue(()) }
        });
        stored?;
    }
    Ok(())
}

fn insert_caution(insert: &mut rusqlite::Statement<'_>, rec: &darkmux_flow::FlowRecord) -> Result<()> {
    if !is_detector_caution(rec) {
        return Ok(());
    }
    let (kind, severity, detail, file, code_hash) = caution_fields(rec);
    // (#2887, #2799) `repetition` is a signal about this run's own output, not a caution; one list serves both copies.
    if darkmux_flow::payload::DARKMUX_INTERNAL_DETECTOR_KINDS.contains(&kind.as_str()) {
        return Ok(());
    }
    insert.execute(params![
        file,
        kind,
        severity,
        detail,
        code_hash,
        rec.mission_id,
        rec.phase_id,
        rec.session_id,
        rec.handle,
        rec.model,
        rec.ts,
    ])?;
    Ok(())
}

/// Damage a fresh file cures. A lock, a full disk or a read-only folder is not. Why: #3797.
fn is_damage(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    e.chain()
        .filter_map(|cause| cause.downcast_ref::<rusqlite::Error>())
        .any(|cause| matches!(cause.sqlite_error_code(), Some(DatabaseCorrupt | NotADatabase)))
}

fn remove_index_files(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut file = path.as_os_str().to_os_string();
        file.push(suffix);
        match fs::remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("the crew index is damaged and {} could not be removed", Path::new(&file).display()));
            }
            _ => {}
        }
    }
    Ok(())
}

/// SQLite's words for a file another process removed, or whose tables an older darkmux dropped, while this one used it.
/// A failing disk says some of them too.
fn changed_meanwhile(e: &anyhow::Error) -> bool {
    let codes = |cause: &rusqlite::Error| cause.sqlite_error().map(|found| (found.code, found.extended_code));
    e.chain().filter_map(|cause| cause.downcast_ref().and_then(codes)).any(|(code, extended)| {
        matches!(code, rusqlite::ErrorCode::SystemIoFailure | rusqlite::ErrorCode::SchemaChanged) || extended == rusqlite::ffi::SQLITE_READONLY_DBMOVED
    })
}

/// More than two processes can get in each other's way at once.
const INDEX_TRIES: usize = 5;

/// Runs `op`, again on a fresh file when the index turns out damaged: it only holds what is on disk elsewhere. And again
/// when another process changed the file meanwhile. Why: #3797, #3801.
fn replacing_damage<T>(path: &Path, op: impl Fn() -> Result<T>) -> Result<T> {
    let mut replaced = false;
    for _ in 1..INDEX_TRIES {
        match op() {
            Err(e) if is_damage(&e) && !replaced => {
                replace_damaged(path, &e)?;
                replaced = true;
            }
            Err(e) if changed_meanwhile(&e) => {}
            done => return named_if(replaced, path, done),
        }
    }
    named_if(replaced, path, op())
}

fn replace_damaged(path: &Path, damage: &anyhow::Error) -> Result<()> {
    remove_index_files(path)?;
    eprintln!("warning: the crew index {} was damaged ({}), so it was replaced and is rebuilt from your files (#3797)", path.display(), damage.root_cause());
    Ok(())
}

fn named_if<T>(replaced: bool, path: &Path, done: Result<T>) -> Result<T> {
    match replaced {
        true => done.with_context(|| format!("the crew index {} is still damaged after it was replaced", path.display())),
        false => done,
    }
}

fn check_index_healthy(conn: &Connection) -> Result<()> {
    let found: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if found != "ok" {
        let corrupt = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT);
        return Err(rusqlite::Error::SqliteFailure(corrupt, Some(found)).into());
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rebuild {
    /// Everything, the cautions included.
    Full,
    /// What the index needs once the lock is held: another process may have rebuilt it meanwhile. Why: #3801.
    IfStale,
}

/// The tables to drop and refill; empty for an index that is up to date.
fn tables_to_refill(rebuild: Rebuild, conn: &Connection) -> Vec<&'static str> {
    if rebuild == Rebuild::Full || !stamp_is_current(conn) {
        return REBUILD_TABLES.to_vec();
    }
    if !user_manifests_drifted(conn) {
        return Vec::new();
    }
    REBUILD_TABLES.iter().copied().filter(|table| *table != CAUTIONS_TABLE).collect()
}

/// One transaction, so another process reads the old index until the new one is whole. Why: #3801.
fn rebuild_in_place(path: &Path, rebuild: Rebuild) -> Result<Vec<String>> {
    let mut conn = open_to_rebuild(path)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let warnings = refill(&tx, &tables_to_refill(rebuild, &tx))?;
    Ok(tx.commit().map(|()| warnings)?)
}

fn open_to_rebuild(path: &Path) -> Result<Connection> {
    let conn = open_index(path)?;
    check_index_healthy(&conn)?;
    // Without `cache_spill = OFF` a large rebuild shuts readers out before its commit.
    conn.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA cache_spill = OFF;")?;
    Ok(conn)
}

fn refill(tx: &Connection, tables: &[&str]) -> Result<Vec<String>> {
    if tables.is_empty() {
        return Ok(Vec::new());
    }
    init_schema(tx, tables)?;
    if tables.contains(&CAUTIONS_TABLE) {
        derive_cautions(tx)?;
    }
    populate(tx)
}

fn rebuild_warning_at(path: &Path, rebuild: Rebuild) -> Result<()> {
    let warnings = replacing_damage(path, || rebuild_in_place(path, rebuild))?;
    warnings.iter().for_each(|line| eprintln!("{line}"));
    Ok(())
}

pub fn rebuild_at(path: &Path) -> Result<()> {
    rebuild_warning_at(path, Rebuild::Full)
}

/// Reads an up to date index. The read itself can be what finds the damage. Why: #3797.
pub fn read_fresh<T>(path: &Path, read: impl Fn(&Connection) -> Result<T>) -> Result<T> {
    replacing_damage(path, || match read_when(path, up_to_date, &read)? {
        Some(found) => Ok(found),
        None => read_rebuilt(path, || refresh(path), &read),
    })
}

/// An older darkmux can empty the index again right after `rebuild`, so what is read is checked too. Why: #3801.
fn read_rebuilt<T>(path: &Path, rebuild: impl Fn() -> Result<()>, read: impl Fn(&Connection) -> Result<T>) -> Result<T> {
    for _ in 0..INDEX_TRIES {
        rebuild()?;
        if let Some(found) = read_when(path, stamp_is_current, &read)? {
            return Ok(found);
        }
    }
    anyhow::bail!("another darkmux version keeps rebuilding the crew index {}: run this again when it has ended", path.display())
}

/// `None` unless `ready`, asked of the same snapshot as every query of `read`, whatever another process commits
/// meanwhile. Why: #3801.
fn read_when<T>(path: &Path, ready: impl Fn(&Connection) -> bool, read: impl Fn(&Connection) -> Result<T>) -> Result<Option<T>> {
    if !path.exists() {
        return Ok(None);
    }
    let conn = open_index(path)?;
    let snapshot = conn.unchecked_transaction()?;
    if ready(&snapshot) { read(&snapshot).map(Some) } else { Ok(None) }
}

/// (#914) `init_schema` drops and recreates the derived tables and `populate` refills them: idempotent and self-healing.
pub fn rebuild() -> Result<()> {
    let path = default_index_path();
    rebuild_at(&path)?;
    println!("crew index rebuilt at {}", path.display());
    Ok(())
}

/// (#914, #2144) Rebuilds when missing, stale, unreadable, or built from files that changed since (#3796). Also gates on
/// `darkmux_version`: a new builtin role ships with the same `SCHEMA_VERSION` and would otherwise stay invisible.
pub fn ensure_fresh_index(path: &Path) -> Result<()> {
    if is_fresh(path) { Ok(()) } else { refresh(path) }
}

fn is_fresh(path: &Path) -> bool {
    path.exists() && open_index(path).is_ok_and(|conn| up_to_date(&conn))
}

fn up_to_date(conn: &Connection) -> bool {
    stamp_is_current(conn) && !user_manifests_drifted(conn)
}

fn refresh(path: &Path) -> Result<()> {
    rebuild_warning_at(path, Rebuild::IfStale)
        .with_context(|| format!("the crew index {} is out of date and could not be refreshed", path.display()))
}

/// Whether a file the index was built from was added, edited or deleted. Why: #3796.
fn user_manifests_drifted(conn: &Connection) -> bool {
    match status_of(conn) {
        Ok(r) => !r.added.is_empty() || !r.modified.is_empty() || !r.deleted.is_empty(),
        Err(_) => true,
    }
}

/// (#914, #2144) Whether this darkmux filled the index: `record_rebuild` writes both rows with the refill itself. An
/// older darkmux empties the tables before it writes those rows, and sets `user_version` in between. Why: #3801.
fn stamp_is_current(conn: &Connection) -> bool {
    let version = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0));
    version.is_ok_and(|v| v == SCHEMA_VERSION) && rebuild_is_recorded(conn) && holds_a_builtin_role(conn)
}

fn holds_a_builtin_role(conn: &Connection) -> bool {
    let held = |id: &&str| conn.query_row("SELECT 1 FROM roles WHERE id = ?1", [id], |_| Ok(())).is_ok();
    loader::builtin_roles_ids().iter().any(held)
}

fn rebuild_is_recorded(conn: &Connection) -> bool {
    let stamped = |key: &str, now: &str| read_meta(conn, key).is_ok_and(|v| v.as_deref() == Some(now));
    stamped("schema_version", &SCHEMA_VERSION.to_string()) && stamped("darkmux_version", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, Default, PartialEq)]
struct StatusReport {
    last_rebuild_ts: Option<i64>,
    stored_darkmux_version: Option<String>,
    stored_schema_version: Option<i32>,
    per_kind_counts: Vec<(String, i64)>,
    caution_count: i64, // (#994) derived detector firings in the index
    added: Vec<(String, String)>,    // (kind, path)
    modified: Vec<(String, String)>, // (kind, path)
    deleted: Vec<(String, String)>,  // (kind, path)
}

fn status_at(path: &Path) -> Result<StatusReport> {
    if !path.exists() {
        anyhow::bail!(
            "no index at {} — it builds automatically on the next `darkmux role list` (#914)",
            path.display()
        );
    }
    status_of(&open_index(path)?)
}

fn status_of(conn: &Connection) -> Result<StatusReport> {
    let mut report = StatusReport {
        per_kind_counts: rows_of(conn, "SELECT kind, COUNT(*) FROM source_files GROUP BY kind ORDER BY kind", |r| r.try_into())?,
        caution_count: conn.query_row("SELECT COUNT(*) FROM cautions", [], |r| r.get(0)).unwrap_or(0),
        ..recorded_rebuild(conn)?
    };
    record_drift(&mut report, recorded_sources(conn)?).map(|()| report)
}

/// What [`record_rebuild`] wrote.
fn recorded_rebuild(conn: &Connection) -> Result<StatusReport> {
    Ok(StatusReport {
        last_rebuild_ts: read_meta(conn, "last_rebuild_ts")?.and_then(|s| s.parse().ok()),
        stored_darkmux_version: read_meta(conn, "darkmux_version")?,
        stored_schema_version: read_meta(conn, "schema_version")?.and_then(|s| s.parse().ok()),
        ..Default::default()
    })
}

fn rows_of<T, C: FromIterator<T>>(conn: &Connection, sql: &str, read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>) -> Result<C> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], read)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The kind and hash of each file the index was built from, by path.
type RecordedSources = std::collections::BTreeMap<String, (String, String)>;

/// Compares `recorded` with the files on disk now.
fn record_drift(report: &mut StatusReport, mut recorded: RecordedSources) -> Result<()> {
    for (kind, ext) in SOURCE_KINDS {
        for (path, hash) in source_files(kind, ext)? {
            let path = path.to_string_lossy().into_owned();
            match recorded.remove(&path) {
                None => report.added.push(((*kind).to_string(), path)),
                // (#891) By hash alone: an edit that does not advance mtime still changed the file.
                Some((_, was)) if was != hash => report.modified.push(((*kind).to_string(), path)),
                Some(_) => {}
            }
        }
    }
    report.deleted = recorded.into_iter().map(|(path, (kind, _))| (kind, path)).collect();
    report.added.sort();
    report.modified.sort();
    report.deleted.sort();
    Ok(())
}

fn recorded_sources(conn: &Connection) -> Result<RecordedSources> {
    rows_of(conn, "SELECT path, kind, content_hash FROM source_files", |r| r.try_into().map(|(path, kind, hash)| (path, (kind, hash))))
}

pub fn status() -> Result<()> {
    let path = default_index_path();
    let report = status_at(&path)?;

    println!("index: {}", path.display());
    match report.last_rebuild_ts {
        Some(ts) => println!("last_rebuild_ts: {ts}"),
        None => println!("last_rebuild_ts: (none — index has no rebuild record)"),
    }
    if let Some(v) = &report.stored_darkmux_version {
        let cur = env!("CARGO_PKG_VERSION");
        if v != cur {
            println!("darkmux_version: {v} (current binary is {cur} — re-run rebuild to refresh builtins)");
        } else {
            println!("darkmux_version: {v}");
        }
    }
    if let Some(sv) = report.stored_schema_version {
        if sv != SCHEMA_VERSION {
            println!("schema_version: {sv} (current binary expects {SCHEMA_VERSION} — re-run rebuild)");
        } else {
            println!("schema_version: {sv}");
        }
    }
    println!();
    println!("source counts (user-side files):");
    if report.per_kind_counts.is_empty() {
        println!("  (none — no user-side manifests; builtins are version-gated by darkmux_version above)");
    } else {
        for (kind, n) in &report.per_kind_counts {
            println!("  {kind:12} {n}");
        }
    }
    println!();
    println!("engagement context:");
    println!("  {:12} {} (derived from the flow stream)", "cautions", report.caution_count);
    println!();
    let drift = report.added.len() + report.modified.len() + report.deleted.len();
    if drift == 0 {
        println!("drift: none");
    } else {
        println!("drift: {drift} user-side change(s) since last rebuild");
        for (kind, p) in &report.added {
            println!("  + [{kind}] {p}");
        }
        for (kind, p) in &report.modified {
            println!("  ~ [{kind}] {p}");
        }
        for (kind, p) in &report.deleted {
            println!("  - [{kind}] {p}");
        }
        println!();
        println!("the index rebuilds automatically on the next `darkmux role list` to apply (#914).");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_flow::payload::{DetectorArea, DetectorKind, DetectorSeverity, TelemetryContextPayload, TelemetryDetectorPayload};
    use std::env;
    use tempfile::TempDir;

    fn finding(kind: DetectorKind, detail: &str, area: Option<DetectorArea>) -> darkmux_flow::Payload {
        darkmux_flow::Payload::TelemetryDetector(TelemetryDetectorPayload {
            area,
            ..TelemetryDetectorPayload::new(kind, DetectorSeverity::Warn, detail.to_string())
        })
    }

    /// (#994) Isolates `DARKMUX_HOME` and `DARKMUX_FLOWS_DIR` to a TempDir, since the caution derive scans the flow stream
    /// on every rebuild.
    struct CrewDirGuard {
        prev_crew: Option<String>,
        prev_flows: Option<String>,
        tmp: TempDir,
    }

    impl CrewDirGuard {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let prev_crew = env::var("DARKMUX_HOME").ok();
            let prev_flows = env::var("DARKMUX_FLOWS_DIR").ok();
            unsafe {
                env::set_var("DARKMUX_HOME", tmp.path());
                env::set_var("DARKMUX_FLOWS_DIR", tmp.path().join("flows"));
            }
            Self { prev_crew, prev_flows, tmp }
        }

        fn path(&self) -> &Path {
            self.tmp.path()
        }

        fn write_flow_day(&self, name: &str, lines: &[String]) {
            let dir = self.tmp.path().join("flows");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(name), lines.join("\n")).unwrap();
        }
    }

    impl Drop for CrewDirGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_crew {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
                match &self.prev_flows {
                    Some(v) => env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => env::remove_var("DARKMUX_FLOWS_DIR"),
                }
            }
        }
    }

    /// Built with the runtime's own `build_telemetry_record`, so the fixture cannot drift from what `derive_cautions` parses.
    fn detector_line(source: darkmux_flow::FlowSource, payload: darkmux_flow::Payload) -> String {
        let rec = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            source,
            "coder",
            &crate::mission_test_session("m1", "sess-1"), &darkmux_types::execution_id::ExecutionId::mint(),
            Some("test-model"),
            Some("s1"),
            payload,
        );
        serde_json::to_string(&rec).unwrap()
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_derives_cautions_from_flow_stream() {
        let crew = CrewDirGuard::new();
        crew.write_flow_day(
            "2026-06-22.jsonl",
            &[
                // The real schema-header line: skipped, never an error.
                r#"{"_type":"schema","version":"1.13.0","darkmux_version":"1.7.0"}"#.to_string(),
                detector_line(
                    darkmux_flow::FlowSource::Detector,
                    finding(DetectorKind::Cycle, "`edit` called 3×", Some(DetectorArea { files: vec!["src/x.rs".to_string()], code_hash: None })),
                ),
                detector_line(
                    darkmux_flow::FlowSource::Detector,
                    finding(DetectorKind::ReasoningLoop, "same reasoning 3×", None),
                ),
                detector_line(
                    darkmux_flow::FlowSource::Runtime,
                    darkmux_flow::Payload::TelemetryContext(TelemetryContextPayload {
                        used: 40,
                        max: Some(100),
                        threshold: None,
                        step_id: None,
                        context: None,
                    }),
                ),
            ],
        );

        let idx = index_path(crew.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cautions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "only the two detector firings become cautions");

        let (file, code_hash, mission, role): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT file, code_hash, mission_id, role FROM cautions WHERE kind='cycle'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!(file.as_deref(), Some("src/x.rs"));
        assert_eq!(code_hash, None, "code_hash is NULL until runtime slice 2");
        assert_eq!(mission.as_deref(), Some("m1"), "mission threaded through");
        assert_eq!(role.as_deref(), Some("coder"), "handle stored as role");

        let engagement_level: Option<String> = conn
            .query_row(
                "SELECT file FROM cautions WHERE kind='reasoning-loop'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(engagement_level, None, "engagement-level firing → NULL file");
    }

    /// Why: #3988.
    #[serial_test::serial]
    #[test]
    fn rebuild_derives_the_cautions_around_an_undecodable_line() {
        let crew = CrewDirGuard::new();
        let firing = detector_line(darkmux_flow::FlowSource::Detector, finding(DetectorKind::Cycle, "`edit` called 3x", None));
        crew.write_flow_day("2026-06-22.jsonl", &[]);
        let body = [firing.as_bytes(), b"\n\xff\xfe\n", firing.as_bytes(), b"\n"].concat();
        std::fs::write(crew.path().join("flows/2026-06-22.jsonl"), body).unwrap();
        let idx = index_path(crew.path());
        rebuild_at(&idx).unwrap();
        let count: i64 = open_index(&idx).unwrap().query_row("SELECT COUNT(*) FROM cautions", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 2);
    }

    #[serial_test::serial]
    #[test]
    fn a_caution_that_cannot_be_stored_fails_the_derive() {
        let crew = CrewDirGuard::new();
        crew.write_flow_day("2026-06-22.jsonl", &[detector_line(darkmux_flow::FlowSource::Detector, finding(DetectorKind::Cycle, "x", None))]);
        let conn = open_index(&index_path(crew.path())).unwrap();
        init_schema(&conn, REBUILD_TABLES).unwrap();
        conn.execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON cautions BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
        assert!(derive_cautions(&conn).is_err());
    }

    #[serial_test::serial]
    #[test]
    fn derive_cautions_excludes_repetition_kind() {
        let crew = CrewDirGuard::new();
        crew.write_flow_day(
            "2026-06-22.jsonl",
            &[
                detector_line(
                    darkmux_flow::FlowSource::Detector,
                    finding(DetectorKind::Cycle, "`edit` called 3×", Some(DetectorArea { files: vec!["src/x.rs".to_string()], code_hash: None })),
                ),
                detector_line(
                    darkmux_flow::FlowSource::Detector,
                    finding(
                        DetectorKind::Repetition,
                        "observation 17: tail_ratio=0.242 over 68000 characters: \
                         the degeneracy gate judged this repeating (#2836)",
                        None,
                    ),
                ),
                detector_line(
                    darkmux_flow::FlowSource::Detector,
                    finding(DetectorKind::CompactionSkipped, "compaction triggered at turn 7 and refused", None),
                ),
            ],
        );

        let idx = index_path(crew.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cautions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "only the cycle firing becomes a caution");
        let repetition_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM cautions WHERE kind='repetition'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(repetition_count, 0, "repetition must never reach the cautions store");
    }


    #[test]
    fn caution_fields_extracts_area_and_defaults() {
        let with_area = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("s"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            finding(DetectorKind::Cycle, "d", Some(DetectorArea { files: vec!["f.rs".to_string()], code_hash: Some("abc".to_string()) })),
        );
        let (kind, sev, detail, file, code_hash) = caution_fields(&with_area);
        assert_eq!((kind.as_str(), sev.as_str(), detail.as_str()), ("cycle", "warn", "d"));
        assert_eq!(file.as_deref(), Some("f.rs"));
        assert_eq!(code_hash.as_deref(), Some("abc"));

        let no_area = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("s"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            finding(DetectorKind::ReasoningLoop, "d2", None),
        );
        let (_, _, _, file2, hash2) = caution_fields(&no_area);
        assert_eq!(file2, None);
        assert_eq!(hash2, None);

        let malformed = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("s"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::settle(&darkmux_flow::FlowAction::TelemetryDetector, serde_json::json!({ "unexpected": true })),
        );
        let (k3, s3, d3, _, _) = caution_fields(&malformed);
        assert_eq!((k3.as_str(), s3.as_str(), d3.as_str()), ("unknown", "warn", ""));
    }

    #[test]
    fn is_detector_caution_keys_on_category_and_source() {
        let detector = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Detector,
            "coder",
            &crate::test_session("s"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            finding(DetectorKind::Cycle, "d", None),
        );
        assert!(is_detector_caution(&detector));

        let runtime = crate::dispatch::build_telemetry_record(
            darkmux_flow::Level::Info,
            darkmux_flow::FlowSource::Runtime,
            "coder",
            &crate::test_session("s"), &darkmux_types::execution_id::ExecutionId::mint(),
            None,
            None,
            darkmux_flow::Payload::TelemetryRuntime(darkmux_flow::payload::TelemetryRuntimePayload { turns: 1, step_id: None, context: None }),
        );
        assert!(!is_detector_caution(&runtime), "non-detector telemetry is not a caution");

        let work: darkmux_flow::FlowRecord = serde_json::from_str(
            r#"{"ts":"2026-06-22T00:00:00Z","level":"info","category":"work","tier":"local","stage":"dispatch","action":"dispatch.turn","handle":"coder","source":"detector"}"#,
        )
        .unwrap();
        assert!(!is_detector_caution(&work), "non-telemetry category is not a caution");
    }

    fn write_role(
        crew_root: &Path,
        id: &str,
        description: &str,
        skills: &[&str],
        escalation: &str,
        handoff_to: Option<&str>,
    ) {
        let roles_dir = crew_root.join("roles");
        fs::create_dir_all(&roles_dir).unwrap();
        let skills_json: String = skills
            .iter()
            .map(|c| format!("\"{c}\""))
            .collect::<Vec<_>>()
            .join(",");
        let escalation_json = match (escalation, handoff_to) {
            ("hand-off-to", Some(target)) => format!("{{\"hand-off-to\":\"{target}\"}}"),
            (tag, _) => format!("\"{tag}\""),
        };
        let json = format!(
            r#"{{
              "id": "{id}",
              "description": "{description}",
              "skills": [{skills_json}],
              "tool_palette": {{"allow": ["read"], "deny": []}},
              "escalation_contract": {escalation_json}
            }}"#
        );
        fs::write(roles_dir.join(format!("{id}.json")), json).unwrap();
    }

    fn write_skill(
        crew_root: &Path,
        id: &str,
        description: &str,
        keywords: &[(&str, f32)],
    ) {
        let skills_dir = crew_root.join("skills");
        fs::create_dir_all(&skills_dir).unwrap();
        let kws: String = keywords
            .iter()
            .map(|(k, w)| format!("{{\"keyword\":\"{k}\",\"weight\":{w}}}"))
            .collect::<Vec<_>>()
            .join(",");
        let json = format!(
            r#"{{
              "id": "{id}",
              "description": "{description}",
              "keywords": [{kws}]
            }}"#
        );
        fs::write(skills_dir.join(format!("{id}.json")), json).unwrap();
    }

    fn write_mission(crew_root: &Path, id: &str, description: &str) {
        let dir = crew_root.join("missions").join(id);
        fs::create_dir_all(&dir).unwrap();
        let json = format!(
            r#"{{
              "id": "{id}",
              "description": "{description}",
              "status": "active",
              "phase_ids": [],
              "created_ts": 1700000000
            }}"#
        );
        fs::write(dir.join("mission.json"), json).unwrap();
    }

    fn write_mission_with_status(crew_root: &Path, id: &str, status: &str) {
        let dir = crew_root.join("missions").join(id);
        fs::create_dir_all(&dir).unwrap();
        let json = format!(
            r#"{{
              "id": "{id}",
              "description": "mission in status {status}",
              "status": "{status}",
              "phase_ids": [],
              "created_ts": 1700000000
            }}"#
        );
        fs::write(dir.join("mission.json"), json).unwrap();
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_survives_every_mission_status_including_aborted() {
        let guard = CrewDirGuard::new();
        for (i, status) in MISSION_STATUS_VALUES.iter().enumerate() {
            write_mission_with_status(guard.path(), &format!("m-{status}-{i}"), status);
        }
        let idx = guard.path().join("index.db");

        rebuild_at(&idx).expect("rebuild must succeed on a store holding every mission status, aborted included (#2142)");

        let conn = open_index(&idx).unwrap();
        let mission_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM missions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            mission_count,
            MISSION_STATUS_VALUES.len() as i64,
            "every seeded mission — one per status — must be indexed, not silently dropped"
        );
        let role_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0))
            .unwrap();
        assert!(
            role_count > 0,
            "darkmux role list reads this table — an aborted mission must not empty it (#2142)"
        );
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_skips_a_phase_whose_mission_has_no_mission_json() {
        let guard = CrewDirGuard::new();
        write_mission_with_status(guard.path(), "m-real", "active");
        write_phase(guard.path(), "p-kept", "m-real", "kept");
        write_phase(guard.path(), "s5", "test-mission", "orphan");
        let idx = guard.path().join("index.db");

        rebuild_at(&idx).expect("an orphan phase file must not fail the rebuild (#3675)");

        let conn = open_index(&idx).unwrap();
        let phases: Vec<String> = conn
            .prepare("SELECT id FROM phases ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(phases, ["p-kept"], "the orphan is skipped and the real mission's phase is indexed");
        let role_count: i64 = conn.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0)).unwrap();
        assert!(role_count > 0, "darkmux role list reads this table");
    }

    #[test]
    fn a_phase_is_indexed_only_when_its_mission_is() {
        let indexed: std::collections::HashSet<&str> = ["m-real"].into_iter().collect();
        let skipped: std::collections::HashSet<&str> = ["m-bad"].into_iter().collect();
        assert_eq!(phase_fate("m-real", &indexed, &skipped), PhaseFate::Index);
        assert_eq!(phase_fate("m-bad", &indexed, &skipped), PhaseFate::SkipQuietly, "warned once already (#2142)");
        assert_eq!(phase_fate("test-mission", &indexed, &skipped), PhaseFate::SkipOrphan);
    }

    #[test]
    fn a_mission_whose_insert_was_skipped_is_not_indexed() {
        let mission = |id: &str| -> Mission {
            serde_json::from_str(&format!(
                r#"{{"id": "{id}", "description": "d", "status": "active", "phase_ids": [], "created_ts": 1}}"#
            ))
            .unwrap()
        };
        let missions = [mission("m-real"), mission("m-bad")];
        let skipped: std::collections::HashSet<&str> = ["m-bad"].into_iter().collect();
        let indexed = indexed_missions(&missions, &skipped);
        assert_eq!(indexed, ["m-real"].into_iter().collect());
    }

    #[test]
    fn the_orphan_warning_says_remove_only_when_the_mission_file_is_missing() {
        let phase: Phase = serde_json::from_str(
            r#"{"id": "s5", "mission_id": "test-mission", "description": "d", "created_ts": 1}"#,
        )
        .unwrap();
        let file = Path::new("/state/missions/test-mission/mission.json");
        let missing = orphan_phase_warning(&phase, file, false);
        assert!(missing.contains("'s5'") && missing.contains("'test-mission'"), "{missing}");
        assert!(missing.contains("has no /state/missions/test-mission/mission.json"), "{missing}");
        assert!(missing.contains("remove it"), "{missing}");
        let refused = orphan_phase_warning(&phase, file, true);
        assert!(refused.contains("could not be read"), "{refused}");
        assert!(!refused.contains("remove"), "a refused mission.json holds a real mission: {refused}");
    }


    #[test]
    fn mission_status_values_cover_every_mission_status_variant() {
        let variants = [
            MissionStatus::Active,
            MissionStatus::Finalized,
            MissionStatus::Aborted,
        ];
        let produced: Vec<&str> = variants.iter().map(|v| mission_status_str(*v)).collect();
        assert_eq!(
            produced, MISSION_STATUS_VALUES,
            "MISSION_STATUS_VALUES has drifted from mission_status_str's exhaustive match — \
             update MISSION_STATUS_VALUES (and, if a variant was added above, add it here too)"
        );
    }

    #[test]
    fn rendered_schema_sql_check_contains_every_mission_status_value() {
        let sql = rendered_schema_sql();
        for status in MISSION_STATUS_VALUES {
            assert!(
                sql.contains(&format!("'{status}'")),
                "missions.status CHECK is missing '{status}' — MISSION_STATUS_VALUES and the \
                 rendered CHECK have drifted"
            );
        }
    }

    fn write_phase(crew_root: &Path, id: &str, mission_id: &str, description: &str) {
        let dir = crew_root.join("missions").join(mission_id).join("phases");
        fs::create_dir_all(&dir).unwrap();
        let json = format!(
            r#"{{
              "id": "{id}",
              "mission_id": "{mission_id}",
              "description": "{description}",
              "status": "planned",
              "depends_on": [],
              "created_ts": 1700000000
            }}"#
        );
        fs::write(dir.join(format!("{id}.json")), json).unwrap();
    }

    fn index_path(root: &Path) -> PathBuf {
        root.join("index.db")
    }

    #[serial_test::serial]
    #[test]
    fn schema_applies_cleanly() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        let conn = open_index(&idx).unwrap();
        init_schema(&conn, REBUILD_TABLES).unwrap();
        init_schema(&conn, REBUILD_TABLES).unwrap();
        let v: i32 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_round_trips_custom_role_with_handoff() {
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "supervisor",
            "Routes work to others.",
            &[],
            "hand-off-to",
            Some("coder"),
        );

        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let (desc, tag): (String, String) = conn
            .query_row(
                "SELECT description, escalation_contract_tag FROM roles WHERE id = 'supervisor'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(desc, "Routes work to others.");
        assert_eq!(tag, "hand-off-to");

        let target: String = conn
            .query_row(
                "SELECT target_role_id FROM role_escalation_targets WHERE role_id = 'supervisor'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(target, "coder");
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_survives_a_role_naming_a_missing_skill() {
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "mission-compiler",
            "Leftover pre-5.0 role.",
            &["mission-compiling", "analyzing"],
            "bail-with-explanation",
            None,
        );
        let idx = index_path(guard.path());
        rebuild_at(&idx).expect("a dangling skill reference must not fail the rebuild");

        let conn = open_index(&idx).unwrap();
        let role_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles WHERE id = 'mission-compiler'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(role_rows, 1, "the role itself still indexes");
        let mut stmt = conn
            .prepare("SELECT skill_id FROM role_skills WHERE role_id = 'mission-compiler' ORDER BY skill_id")
            .unwrap();
        let linked: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(linked, vec!["analyzing".to_string()], "only the resolvable link is kept");
    }

    #[serial_test::serial]
    #[test]
    fn dangling_skill_refs_names_role_skill_and_manifest() {
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "mission-compiler",
            "Leftover pre-5.0 role.",
            &["mission-compiling", "analyzing"],
            "bail-with-explanation",
            None,
        );
        let refs = dangling_skill_refs().unwrap();
        assert_eq!(refs.len(), 1, "exactly the one missing skill: {refs:?}");
        assert_eq!(refs[0].role_id, "mission-compiler");
        assert_eq!(refs[0].skill_id, "mission-compiling");
        assert_eq!(
            refs[0].manifest.as_deref(),
            Some(guard.path().join("roles").join("mission-compiler.json").as_path()),
        );
    }

    #[serial_test::serial]
    #[test]
    fn dangling_skill_refs_is_empty_for_the_builtin_set() {
        let _guard = CrewDirGuard::new();
        let refs = dangling_skill_refs().unwrap();
        assert!(refs.is_empty(), "builtin roles must only name embedded skills: {refs:?}");
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_is_idempotent() {
        let _guard = CrewDirGuard::new();
        let idx = index_path(_guard.path());

        rebuild_at(&idx).unwrap();
        let counts_first: Vec<(String, i64)> = {
            let conn = open_index(&idx).unwrap();
            let mut s = conn
                .prepare("SELECT name, (SELECT COUNT(*) FROM roles) FROM sqlite_master WHERE type='table' AND name='roles'")
                .unwrap();
            s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        rebuild_at(&idx).unwrap();
        let counts_second: Vec<(String, i64)> = {
            let conn = open_index(&idx).unwrap();
            let mut s = conn
                .prepare("SELECT name, (SELECT COUNT(*) FROM roles) FROM sqlite_master WHERE type='table' AND name='roles'")
                .unwrap();
            s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        assert_eq!(
            counts_first, counts_second,
            "rebuilding twice should produce identical row counts"
        );
    }

    #[serial_test::serial]
    #[test]
    fn fts5_ranks_known_keyword() {
        let guard = CrewDirGuard::new();
        write_skill(
            guard.path(),
            "widget-engineering",
            "Designs widgets",
            &[("widget", 0.9), ("gadget", 0.4)],
        );
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let hit: String = conn
            .query_row(
                "SELECT skill_id FROM skill_keywords_fts WHERE keyword MATCH 'widget' LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hit, "widget-engineering");
    }

    #[serial_test::serial]
    #[test]
    fn composite_phase_pk_allows_same_id_across_missions() {
        let guard = CrewDirGuard::new();
        write_mission(guard.path(), "alpha", "First mission");
        write_mission(guard.path(), "beta", "Second mission");
        write_phase(guard.path(), "kickoff", "alpha", "Kickoff for alpha");
        write_phase(guard.path(), "kickoff", "beta", "Kickoff for beta");

        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM phases WHERE id = 'kickoff'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 2, "same phase id should coexist under different missions");
    }

    #[serial_test::serial]
    #[test]
    fn status_errors_when_index_missing() {
        let _guard = CrewDirGuard::new();
        let idx = index_path(_guard.path());
        let err = status_at(&idx).unwrap_err();
        assert!(err.to_string().contains("no index at"));
    }

    #[serial_test::serial]
    #[test]
    fn status_reports_clean_after_rebuild() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "alpha", "a role", &[], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let report = status_at(&idx).unwrap();
        assert!(report.last_rebuild_ts.is_some());
        assert_eq!(report.stored_schema_version, Some(SCHEMA_VERSION));
        assert!(report.added.is_empty(), "no additions expected, got {:?}", report.added);
        assert!(report.modified.is_empty(), "no modifications expected, got {:?}", report.modified);
        assert!(report.deleted.is_empty(), "no deletions expected, got {:?}", report.deleted);
    }

    #[serial_test::serial]
    #[test]
    fn index_does_not_read_a_legacy_crew_layout() {
        let guard = CrewDirGuard::new();
        let legacy_roles = guard.path().join("crew").join("roles");
        std::fs::create_dir_all(&legacy_roles).unwrap();
        std::fs::write(
            legacy_roles.join("alpha.json"),
            r#"{"id":"alpha","description":"legacy-layout role","skills":[],"tool_palette":{"allow":["read"],"deny":[]},"escalation_contract":"bail-with-explanation"}"#,
        )
        .unwrap();

        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM source_files WHERE kind = 'role'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "a legacy-layout role must not index");
    }

    #[serial_test::serial]
    #[test]
    fn status_detects_added_file() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        write_role(guard.path(), "newcomer", "new role", &[], "bail-with-explanation", None);

        let report = status_at(&idx).unwrap();
        assert_eq!(report.added.len(), 1, "expected one addition, got {:?}", report.added);
        assert_eq!(report.added[0].0, "role");
    }

    #[serial_test::serial]
    #[test]
    fn status_detects_deleted_file() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "doomed", "soon-deleted", &[], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        fs::remove_file(guard.path().join("roles").join("doomed.json")).unwrap();

        let report = status_at(&idx).unwrap();
        assert_eq!(report.deleted.len(), 1, "expected one deletion, got {:?}", report.deleted);
        assert_eq!(report.deleted[0].0, "role");
    }

    #[serial_test::serial]
    #[test]
    fn status_detects_modified_file() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "mutable", "v1", &[], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let path = guard.path().join("roles").join("mutable.json");
        // sleep briefly so mtime is guaranteed distinct on coarse FS clocks
        std::thread::sleep(std::time::Duration::from_millis(1100));
        write_role(guard.path(), "mutable", "v2-different-content", &[], "bail-with-explanation", None);

        let new_mt = file_mtime(&path).unwrap();
        let recorded_mt: i64 = {
            let conn = open_index(&idx).unwrap();
            conn.query_row(
                "SELECT mtime FROM source_files WHERE path = ?1",
                params![path.to_string_lossy()],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert!(new_mt > recorded_mt, "test setup didn't advance mtime: new={new_mt} recorded={recorded_mt}");

        let report = status_at(&idx).unwrap();
        assert_eq!(report.modified.len(), 1, "expected one modification, got {:?}", report.modified);
        assert_eq!(report.modified[0].0, "role");
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_heals_stale_table_missing_a_column() {
        // Isolates from this machine's live `~/.darkmux` (#2142).
        let _guard = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let idx = tmp.path().join("stale.db");
        {
            let conn = Connection::open(&idx).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 2;
                 CREATE TABLE missions (
                     id          TEXT PRIMARY KEY,
                     description TEXT NOT NULL,
                     status      TEXT NOT NULL,
                     created_ts  INTEGER NOT NULL
                 );
                 INSERT INTO missions (id, description, status, created_ts)
                   VALUES ('legacy', 'seed', 'active', 0);",
            )
            .unwrap();
        }

        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let has_started_ts: Option<()> = conn
            .query_row(
                "SELECT 1 FROM pragma_table_info('missions') WHERE name = 'started_ts'",
                [],
                |_| Ok(()),
            )
            .optional()
            .unwrap();
        assert!(
            has_started_ts.is_some(),
            "rebuild must heal the stale missions table to include the #95 columns"
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_fresh_rebuilds_when_populate_signal_absent() {
        let _guard = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let idx = tmp.path().join("half.db");
        {
            let conn = Connection::open(&idx).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
                .unwrap();
        }

        ensure_fresh_index(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let recorded: String = conn
            .query_row(
                "SELECT value FROM meta_kv WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(recorded, SCHEMA_VERSION.to_string());
        let role_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0))
            .unwrap();
        assert!(
            role_count > 0,
            "ensure_fresh_index must rebuild from builtin manifests, not trust the stale header"
        );
    }

    #[serial_test::serial]
    #[test]
    fn ensure_fresh_index_picks_up_new_builtin_role_after_binary_upgrade() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());

        rebuild_at(&idx).unwrap();

        // Rolled back to look minted by an older binary: crawler row gone, old `darkmux_version`, same `schema_version`.
        {
            let conn = open_index(&idx).unwrap();
            conn.execute("DELETE FROM roles WHERE id = 'crawler'", [])
                .unwrap();
            conn.execute(
                "UPDATE meta_kv SET value = '0.0.0-old-binary' WHERE key = 'darkmux_version'",
                [],
            )
            .unwrap();
        }

        ensure_fresh_index(&idx).unwrap();
        let conn = open_index(&idx).unwrap();
        for id in loader::builtin_roles_ids() {
            let found: Option<String> = conn
                .query_row("SELECT id FROM roles WHERE id = ?1", params![id], |r| {
                    r.get(0)
                })
                .optional()
                .unwrap();
            assert!(
                found.is_some(),
                "builtin role '{id}' missing after ensure_fresh_index following a binary upgrade"
            );
        }
    }

    fn write_mission_with_started_ts(crew_root: &std::path::Path, id: &str) {
        let dir = crew_root.join("missions").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mission = serde_json::json!({
            "id": id,
            "description": "mission carrying a started_ts",
            "phase_ids": [],
            "created_ts": 1_700_000_000u64,
            "started_ts": 1_700_000_100u64,
        });
        std::fs::write(
            dir.join("mission.json"),
            serde_json::to_string_pretty(&mission).unwrap(),
        )
        .unwrap();
    }

    fn column_names(conn: &Connection, table: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(&format!(
                "SELECT name FROM pragma_table_info('{table}') ORDER BY name"
            ))
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<String>>>()
            .unwrap()
    }

    /// (#914) Changing a derived table's columns means updating this snapshot and bumping `SCHEMA_VERSION`.
    #[serial_test::serial]
    #[test]
    fn derived_table_columns_match_versioned_snapshot() {
        let _guard = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let idx = tmp.path().join("snap.db");
        rebuild_at(&idx).unwrap();
        let conn = open_index(&idx).unwrap();

        let expected: &[(&str, &[&str])] = &[
            ("source_files", &["content_hash", "kind", "mtime", "path"]),
            (
                "roles",
                &[
                    "description",
                    "escalation_contract_tag",
                    "id",
                    "prompt_path",
                    "tool_palette_json",
                ],
            ),
            ("role_escalation_targets", &["role_id", "target_role_id"]),
            ("skills", &["description", "id"]),
            ("role_skills", &["role_id", "skill_id"]),
            ("skill_keywords", &["keyword", "skill_id", "weight"]),
            ("crews", &["description", "id"]),
            ("crew_members", &["crew_id", "position", "role_id"]),
            (
                "missions",
                &[
                    "created_ts",
                    "description",
                    "finalized_ts",
                    "id",
                    "started_ts",
                    "status",
                ],
            ),
            (
                "phases",
                &[
                    "abandoned_ts",
                    "completed_ts",
                    "created_ts",
                    "depends_on_json",
                    "description",
                    "id",
                    "mission_id",
                    "started_ts",
                    "status",
                ],
            ),
            (
                "cautions",
                &[
                    "code_hash",
                    "detail",
                    "file",
                    "id",
                    "kind",
                    "mission_id",
                    "model",
                    "phase_id",
                    "role",
                    "session_id",
                    "severity",
                    "ts",
                ],
            ),
        ];

        for (table, cols) in expected {
            let actual = column_names(&conn, table);
            let want: Vec<String> = cols.iter().map(|s| s.to_string()).collect();
            assert_eq!(
                actual, want,
                "column-set drift in `{table}` — update this snapshot AND bump SCHEMA_VERSION (#914 CONSIDER-2)"
            );
        }

        // (#994) The snapshot must cover exactly `REBUILD_TABLES`, or a new rebuild table slips past this guard.
        let snapshot_tables: std::collections::BTreeSet<&str> =
            expected.iter().map(|(t, _)| *t).collect();
        let rebuild_tables: std::collections::BTreeSet<&str> =
            REBUILD_TABLES.iter().copied().collect();
        assert_eq!(
            snapshot_tables, rebuild_tables,
            "snapshot must list EXACTLY the REBUILD_TABLES — add the new table's \
             column row above AND bump SCHEMA_VERSION (#914 CONSIDER-2 / #994)"
        );
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_heals_stale_table_then_inserts_mission_timestamps() {
        let guard = CrewDirGuard::new();
        write_mission_with_started_ts(guard.path(), "m1");
        let idx = guard.path().join("index.db");
        {
            let conn = Connection::open(&idx).unwrap();
            conn.execute_batch(
                "PRAGMA user_version = 2;
                 CREATE TABLE missions (
                     id          TEXT PRIMARY KEY,
                     description TEXT NOT NULL,
                     status      TEXT NOT NULL,
                     created_ts  INTEGER NOT NULL
                 );",
            )
            .unwrap();
        }

        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let started: Option<i64> = conn
            .query_row(
                "SELECT started_ts FROM missions WHERE id = 'm1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(started, Some(1_700_000_100));
    }

    #[serial_test::serial]
    #[test]
    fn rebuild_preserves_non_derived_runtime_state() {
        let _guard = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let idx = tmp.path().join("preserve.db");
        rebuild_at(&idx).unwrap();
        {
            let conn = open_index(&idx).unwrap();
            conn.execute(
                "INSERT INTO unmatched_terms (term, count, last_seen) VALUES ('keepme', 7, 123)",
                [],
            )
            .unwrap();
        }

        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let surviving: i64 = conn
            .query_row(
                "SELECT count FROM unmatched_terms WHERE term = 'keepme'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(surviving, 7, "non-derived runtime state must survive a rebuild");
        let role_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0))
            .unwrap();
        assert!(role_count > 0, "derived tables should be refilled from manifests");
    }

    #[serial_test::serial]
    #[test]
    fn fts_mirror_stays_consistent_across_repeated_rebuilds() {
        let _guard = CrewDirGuard::new();
        let tmp = TempDir::new().unwrap();
        let idx = tmp.path().join("fts.db");
        rebuild_at(&idx).unwrap();
        rebuild_at(&idx).unwrap();
        let conn = open_index(&idx).unwrap();
        let kw: i64 = conn
            .query_row("SELECT COUNT(*) FROM skill_keywords", [], |r| r.get(0))
            .unwrap();
        let fts: i64 = conn
            .query_row("SELECT COUNT(*) FROM skill_keywords_fts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kw, fts, "FTS mirror must match skill_keywords 1:1 after repeated rebuilds");
        assert!(kw > 0, "builtin skills declare keywords — otherwise this guard is vacuous");
    }

    #[serial_test::serial]
    #[test]
    fn drift_detects_content_edit_without_mtime_change() {
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "drifter",
            "v1 description",
            &[],
            "bail-with-explanation",
            None,
        );
        let idx = guard.path().join("index.db");
        rebuild_at(&idx).unwrap();

        {
            let conn = open_index(&idx).unwrap();
            conn.execute(
                "UPDATE source_files SET content_hash = 'stale-hash' WHERE kind = 'role'",
                [],
            )
            .unwrap();
        }

        let report = status_at(&idx).unwrap();
        assert!(
            report.modified.iter().any(|(kind, _)| kind == "role"),
            "status must flag the role modified when the content hash differs, regardless of mtime"
        );
    }

    /// Why: #3796.
    #[serial_test::serial]
    #[test]
    fn ensure_fresh_index_rebuilds_when_user_role_is_added_or_edited() {
        let guard = CrewDirGuard::new();
        let idx = guard.path().join("index.db");
        ensure_fresh_index(&idx).unwrap();

        write_role(guard.path(), "custom-added", "v1 desc", &[], "bail-with-explanation", None);
        ensure_fresh_index(&idx).unwrap();
        let conn = open_index(&idx).unwrap();
        let desc: String = conn
            .query_row("SELECT description FROM roles WHERE id = 'custom-added'", [], |r| r.get(0))
            .expect("newly added role must appear after ensure_fresh_index");
        assert_eq!(desc, "v1 desc");
        drop(conn);

        write_role(guard.path(), "custom-added", "v2 desc", &[], "bail-with-explanation", None);
        ensure_fresh_index(&idx).unwrap();
        let conn = open_index(&idx).unwrap();
        let desc: String = conn
            .query_row("SELECT description FROM roles WHERE id = 'custom-added'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(desc, "v2 desc", "edited role must be refreshed by ensure_fresh_index");
    }

    /// Why: #3797.
    #[serial_test::serial]
    #[test]
    fn ensure_fresh_index_recovers_from_corrupt_index_db() {
        let guard = CrewDirGuard::new();
        let idx = guard.path().join("index.db");
        std::fs::write(&idx, [0xDE; 8192]).unwrap();

        ensure_fresh_index(&idx).expect("corrupt index.db must be deleted and rebuilt");
        let conn = open_index(&idx).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0))
            .unwrap();
        assert!(count > 0, "rebuilt index must contain roles");
    }

    fn rows(idx: &Path, sql: &str) -> Vec<String> {
        let conn = open_index(idx).unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn write_manifest(root: &Path, kind_dir: &str, stem: &str, json: &str) -> PathBuf {
        let dir = root.join(kind_dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{stem}.json"));
        fs::write(&path, json).unwrap();
        path
    }

    /// Fills the first page of `table` with garbage; the file still opens.
    fn damage_table(idx: &Path, table: &str) {
        use std::os::unix::fs::FileExt;
        let conn = open_index(idx).unwrap();
        let page: u32 = conn.query_row("SELECT rootpage FROM sqlite_master WHERE name = ?1", [table], |r| r.get(0)).unwrap();
        let size: u32 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
        drop(conn);
        let file = fs::OpenOptions::new().write(true).open(idx).unwrap();
        file.write_all_at(&vec![0xDE; size as usize], u64::from((page - 1) * size)).unwrap();
    }

    /// Why: #3796.
    #[serial_test::serial]
    #[test]
    fn ensure_fresh_index_drops_a_deleted_role() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        write_role(guard.path(), "gone", "d", &[], "bail-with-explanation", None);
        ensure_fresh_index(&idx).unwrap();
        fs::remove_file(guard.path().join("roles/gone.json")).unwrap();
        ensure_fresh_index(&idx).unwrap();
        assert!(rows(&idx, "SELECT id FROM roles WHERE id = 'gone'").is_empty());
    }

    /// Dispatch uses `roles/<id>.md` at once, so the index must show it too. Why: #3796.
    #[serial_test::serial]
    #[test]
    fn ensure_fresh_index_sees_a_role_prompt_added_and_removed() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let prompt = guard.path().join("roles/coder.md");
        let shown = || rows(&idx, "SELECT prompt_path FROM roles WHERE id = 'coder' AND prompt_path IS NOT NULL");

        fs::create_dir_all(prompt.parent().unwrap()).unwrap();
        fs::write(&prompt, "mine").unwrap();
        ensure_fresh_index(&idx).unwrap();
        assert_eq!(shown(), [prompt.to_string_lossy()]);
        fs::write(&prompt, "mine, edited").unwrap();
        assert!(!user_manifests_drifted(&open_index(&idx).unwrap()), "only the path is indexed, so an edit needs no rebuild");
        fs::remove_file(&prompt).unwrap();
        ensure_fresh_index(&idx).unwrap();
        assert!(shown().is_empty());
    }

    /// Why: #3796.
    #[serial_test::serial]
    #[test]
    fn an_unreadable_role_file_does_not_fail_the_index_or_rebuild_it_every_time() {
        use std::os::unix::fs::PermissionsExt;
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        write_role(guard.path(), "mine", "d", &[], "bail-with-explanation", None);
        let locked = guard.path().join("roles/mine.json");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&locked).is_ok() {
            return; // root reads it anyway
        }
        ensure_fresh_index(&idx).unwrap();
        assert!(!user_manifests_drifted(&open_index(&idx).unwrap()), "still unreadable: nothing changed");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
        ensure_fresh_index(&idx).unwrap();
        assert_eq!(rows(&idx, "SELECT id FROM roles WHERE id = 'mine'"), ["mine"]);
    }

    /// Why: #3798.
    #[serial_test::serial]
    #[test]
    fn a_rebuild_keeps_the_first_of_each_repeat_and_names_the_file() {
        let guard = CrewDirGuard::new();
        let root = guard.path();
        let skill = write_manifest(root, "skills", "s", r#"{"id":"s","description":"d","keywords":[{"keyword":"rust","weight":1.0},{"keyword":"rust","weight":2.0}]}"#);
        write_role(root, "r", "d", &["s", "s", "no-such-skill"], "bail-with-explanation", None);
        let member = |role: &str, position: &str| format!(r#"{{"role_id":"{role}","position":"{position}"}}"#);
        let members = [member("r", "lead"), member("r", "support"), member("no-such-role", "support")].join(",");
        let crew = write_manifest(root, "crews", "team", &format!(r#"{{"id":"team","description":"kept","members":[{members}]}}"#));
        let loser = write_manifest(root, "crews", "a-copy", r#"{"id":"team","description":"skipped","members":[]}"#);

        let idx = index_path(root);
        let warnings = rebuild_in_place(&idx, Rebuild::Full).unwrap();
        assert_eq!(rows(&idx, "SELECT CAST(weight AS TEXT) FROM skill_keywords WHERE skill_id = 's'"), ["1.0"]);
        assert_eq!(rows(&idx, "SELECT skill_id FROM role_skills WHERE role_id = 'r'"), ["s"]);
        assert_eq!(rows(&idx, "SELECT description FROM crews"), ["kept"], "the file named after the id wins");
        assert_eq!(rows(&idx, "SELECT role_id || ' ' || position FROM crew_members"), ["r lead"]);

        let role = root.join("roles/r.json");
        for (path, about) in [(&skill, "keyword 'rust'"), (&role, "skill 's'"), (&role, "skill 'no-such-skill'"), (&crew, "role 'r'"), (&crew, "role 'no-such-role'"), (&loser, "crew id 'team'")] {
            let path = path.display().to_string();
            assert_eq!(warnings.iter().filter(|w| w.contains(&path) && w.contains(about)).count(), 1, "{about} in {path}: {warnings:#?}");
        }
        assert_eq!(warnings.len(), 6, "{warnings:#?}");
    }

    /// Why: #3797.
    #[serial_test::serial]
    #[test]
    fn a_rebuild_replaces_an_index_damaged_where_the_rebuild_never_looks() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        damage_table(&idx, "allocations");
        assert!(check_index_healthy(&open_index(&idx).unwrap()).is_err(), "the fixture is damaged");
        rebuild_at(&idx).unwrap();
        check_index_healthy(&open_index(&idx).unwrap()).unwrap();
    }

    fn sqlite_failure(code: std::os::raw::c_int) -> anyhow::Error {
        anyhow::Error::from(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)).context("rebuilding")
    }

    /// Why: #3797.
    #[test]
    fn only_damage_reads_as_damage() {
        use rusqlite::ffi::*;
        for code in [SQLITE_CORRUPT, SQLITE_CORRUPT_VTAB, SQLITE_NOTADB] {
            assert!(is_damage(&sqlite_failure(code)), "{code}");
        }
        for code in [SQLITE_BUSY, SQLITE_LOCKED, SQLITE_READONLY, SQLITE_IOERR, SQLITE_FULL, SQLITE_CANTOPEN, SQLITE_CONSTRAINT] {
            assert!(!is_damage(&sqlite_failure(code)), "{code}");
        }
        assert!(!is_damage(&anyhow::anyhow!("database disk image is malformed")), "a typed error decides, not its text");
    }

    /// A lock another darkmux holds must never cost it its file. Why: #3797.
    #[test]
    fn a_locked_index_is_reported_and_kept() {
        let tmp = TempDir::new().unwrap();
        let idx = index_path(tmp.path());
        fs::write(&idx, "in use").unwrap();
        let tries = std::cell::Cell::new(0);
        let done: Result<()> = replacing_damage(&idx, || {
            tries.set(tries.get() + 1);
            Err(sqlite_failure(rusqlite::ffi::SQLITE_BUSY))
        });
        assert!(done.is_err());
        assert_eq!((tries.get(), fs::read_to_string(&idx).unwrap().as_str()), (1, "in use"));
    }

    /// Why: #3797.
    #[test]
    fn damage_is_replaced_once_with_its_sidecars_and_then_reported() {
        let tmp = TempDir::new().unwrap();
        let idx = index_path(tmp.path());
        let files = ["index.db", "index.db-wal", "index.db-shm", "index.db-journal"].map(|n| tmp.path().join(n));
        for file in &files {
            fs::write(file, "old").unwrap();
        }
        let tries = std::cell::Cell::new(0);
        let done: Result<()> = replacing_damage(&idx, || {
            tries.set(tries.get() + 1);
            Err(sqlite_failure(rusqlite::ffi::SQLITE_CORRUPT))
        });
        let said = format!("{:#}", done.unwrap_err());
        assert!(said.contains("still damaged after it was replaced"), "{said}");
        assert_eq!(tries.get(), 2);
        assert!(files.iter().all(|f| !f.exists()), "{files:?}");
    }

    /// Why: #3797.
    #[test]
    fn a_damaged_index_that_cannot_be_removed_says_so() {
        let tmp = TempDir::new().unwrap();
        let idx = index_path(tmp.path());
        fs::create_dir(&idx).unwrap();
        let said = format!("{:#}", remove_index_files(&idx).unwrap_err());
        assert!(said.contains(&idx.display().to_string()) && said.contains("damaged"), "{said}");
    }

    /// Why: #3797.
    #[serial_test::serial]
    #[test]
    fn a_read_only_index_that_is_out_of_date_is_kept_and_not_called_damaged() {
        use std::os::unix::fs::PermissionsExt;
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        write_role(guard.path(), "new", "d", &[], "bail-with-explanation", None);
        fs::set_permissions(&idx, fs::Permissions::from_mode(0o444)).unwrap();
        if fs::OpenOptions::new().write(true).open(&idx).is_ok() {
            return; // root writes it anyway
        }
        let said = format!("{:#}", ensure_fresh_index(&idx).unwrap_err());
        assert!(said.contains("out of date and could not be refreshed") && said.contains("readonly"), "{said}");
        assert!(!said.contains("delete"), "{said}");
        assert!(idx.exists());
    }

    /// Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_rebuild_that_fails_leaves_the_old_index_whole() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let before = rows(&idx, "SELECT id FROM roles ORDER BY id");
        write_role(guard.path(), "bad", "d", &[], "hand-off-to", Some("no-such-role"));
        assert!(rebuild_at(&idx).is_err(), "the fixture stops the refill");
        assert_eq!(rows(&idx, "SELECT id FROM roles ORDER BY id"), before);
    }

    /// This one stops before the first role goes in, with the tables already dropped. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_manifest_that_does_not_load_leaves_the_old_index_whole() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let before = rows(&idx, "SELECT id FROM roles ORDER BY id");
        let role = r#"{"id":"bad","description":"d","skills":[],"tool_palette":{},"escalation_contract":"bail-with-explanation","role_family":"no-such-family"}"#;
        write_manifest(guard.path(), "roles", "bad", role);
        let said = format!("{:#}", ensure_fresh_index(&idx).unwrap_err());
        assert!(said.contains("no-such-family"), "{said}");
        assert_eq!(rows(&idx, "SELECT id FROM roles ORDER BY id"), before);
    }

    /// Only a changed darkmux or an explicit rebuild reads the flow files again. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_role_edit_keeps_the_cautions_and_does_not_read_the_flow_files() {
        let guard = CrewDirGuard::new();
        let line = detector_line(darkmux_flow::FlowSource::Detector, finding(DetectorKind::Cycle, "looped", None));
        guard.write_flow_day("2026-01-01.jsonl", std::slice::from_ref(&line));
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let count = || rows(&idx, "SELECT CAST(COUNT(*) AS TEXT) FROM cautions");
        assert_eq!(count(), ["1"]);

        guard.write_flow_day("2026-01-01.jsonl", &[line.clone(), line]);
        write_role(guard.path(), "new", "d", &[], "bail-with-explanation", None);
        ensure_fresh_index(&idx).unwrap();
        assert_eq!(rows(&idx, "SELECT id FROM roles WHERE id = 'new'"), ["new"]);
        assert_eq!(count(), ["1"], "kept from the last full rebuild");
        rebuild_at(&idx).unwrap();
        assert_eq!(count(), ["2"]);
    }

    /// What an index table of an older darkmux refers to can be gone for good. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_row_in_a_table_no_longer_used_does_not_stop_a_rebuild() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let conn = open_index(&idx).unwrap();
        conn.execute_batch("CREATE TABLE retired (role_id TEXT REFERENCES roles(id)); INSERT INTO roles VALUES ('gone', 'd', NULL, '{}', 'bail-with-explanation'); INSERT INTO retired VALUES ('gone');").unwrap();
        drop(conn);
        rebuild_at(&idx).unwrap();
        assert!(rows(&idx, "SELECT id FROM roles WHERE id = 'gone'").is_empty());
    }

    /// The rebuild runs with foreign keys off, so it looks for a broken link itself. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_link_to_a_missing_row_fails_the_rebuild() {
        let guard = CrewDirGuard::new();
        let conn = open_index(&index_path(guard.path())).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        init_schema(&conn, REBUILD_TABLES).unwrap();
        conn.execute_batch("CREATE TRIGGER stray AFTER INSERT ON crews BEGIN INSERT INTO role_skills VALUES ('r', 's'); END;").unwrap();
        write_manifest(guard.path(), "crews", "team", r#"{"id":"team","description":"d","members":[]}"#);
        let said = populate(&conn).unwrap_err().to_string();
        assert!(said.contains("role_skills"), "{said}");
    }

    /// Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_file_edited_while_the_index_is_filled_reads_as_changed_after() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "mine", "before", &[], "bail-with-explanation", None);
        let conn = open_index(&index_path(guard.path())).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
        init_schema(&conn, REBUILD_TABLES).unwrap();
        populate_from(&conn, || {
            write_role(guard.path(), "mine", "after", &[], "bail-with-explanation", None);
            load_manifests()
        })
        .unwrap();
        assert!(user_manifests_drifted(&conn));
    }

    /// 5.15.1 empties the tables before it fills them, and leaves the stamp. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn an_index_an_older_darkmux_left_empty_is_not_fresh() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        let whole = rows(&idx, "SELECT id FROM roles ORDER BY id");
        for left in [
            "PRAGMA foreign_keys = OFF; DELETE FROM roles; PRAGMA user_version = 9;",
            "PRAGMA foreign_keys = OFF; DELETE FROM roles;",
            "PRAGMA foreign_keys = OFF; DROP TABLE roles;",
            "PRAGMA user_version = 9;",
        ] {
            open_index(&idx).unwrap().execute_batch(left).unwrap();
            assert!(!is_fresh(&idx), "{left}");
            ensure_fresh_index(&idx).unwrap();
            assert_eq!(rows(&idx, "SELECT id FROM roles ORDER BY id"), whole, "{left}");
        }
    }

    /// An older darkmux can empty the index between this one's rebuild and its read. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_read_never_sees_an_index_emptied_since_the_rebuild() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        let empties = std::cell::Cell::new(2);
        let rebuild = || {
            rebuild_at(&idx)?;
            if empties.get() > 0 {
                empties.set(empties.get() - 1);
                open_index(&idx)?.execute_batch("PRAGMA foreign_keys = OFF; DELETE FROM roles;")?;
            }
            Ok(())
        };
        let count = |conn: &Connection| Ok(conn.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get::<_, i64>(0))?);
        assert!(read_rebuilt(&idx, rebuild, count).unwrap() > 0);
        assert_eq!(empties.get(), 0);

        fs::remove_file(&idx).unwrap();
        empties.set(usize::MAX);
        assert!(read_rebuilt(&idx, rebuild, count).unwrap_err().to_string().contains("another darkmux"));
    }

    /// Two processes that find the same damage each replace the file, one under the other. Why: #3801.
    #[test]
    fn a_file_replaced_by_another_process_is_tried_again() {
        let tmp = TempDir::new().unwrap();
        let idx = index_path(tmp.path());
        let failed = |code| Err(rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None).into());
        let run = |codes: &[i32]| {
            let left = std::cell::RefCell::new(codes.to_vec());
            replacing_damage(&idx, || left.borrow_mut().pop().map_or(Ok("read"), failed))
        };
        let (gone, moved, damaged) = (rusqlite::ffi::SQLITE_IOERR_DELETE_NOENT, rusqlite::ffi::SQLITE_READONLY_DBMOVED, rusqlite::ffi::SQLITE_NOTADB);
        assert_eq!(run(&[gone]).unwrap(), "read");
        assert_eq!(run(&[moved, damaged]).unwrap(), "read");
        assert_eq!(run(&[gone, damaged, gone]).unwrap(), "read");
        assert_eq!(run(&[rusqlite::ffi::SQLITE_SCHEMA]).unwrap(), "read");
        assert!(run(&[damaged, damaged]).unwrap_err().to_string().contains("still damaged"));
        assert!(run(&[gone; 50]).is_err(), "a disk that keeps failing is an error");
        assert!(run(&[rusqlite::ffi::SQLITE_READONLY]).is_err(), "a read-only file is not tried again");
    }

    /// Another process may have rebuilt it while this one waited for the lock. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn an_index_found_fresh_under_the_lock_is_left_alone() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        open_index(&idx).unwrap().execute("UPDATE roles SET description = 'marked'", []).unwrap();
        let marked = || rows(&idx, "SELECT description FROM roles WHERE id = 'coder'") == ["marked"];
        rebuild_in_place(&idx, Rebuild::IfStale).unwrap();
        assert!(marked());
        rebuild_in_place(&idx, Rebuild::Full).unwrap();
        assert!(!marked());
    }

    /// Why: #3801.
    #[serial_test::serial]
    #[test]
    fn what_a_reader_sees_cannot_change_between_its_queries() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        let refused = read_fresh(&idx, |conn| {
            conn.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get::<_, i64>(0))?;
            let other = Connection::open(&idx)?;
            other.busy_timeout(Duration::ZERO)?;
            Ok(other.execute("UPDATE roles SET description = 'x'", []).is_err())
        });
        assert!(refused.unwrap(), "a rebuild commits only between two reads");
    }

    /// More changed pages than SQLite keeps in memory, which it would write early under an exclusive lock. Why: #3801.
    #[serial_test::serial]
    #[test]
    fn a_large_rebuild_does_not_shut_readers_out_before_it_commits() {
        use std::io::Write;
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        ensure_fresh_index(&idx).unwrap();
        fs::create_dir_all(guard.path().join("flows")).unwrap();
        let pipe = guard.path().join("flows/2026-01-01.jsonl");
        assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());
        let line = detector_line(darkmux_flow::FlowSource::Detector, finding(DetectorKind::Cycle, &"x".repeat(4000), None));
        std::thread::scope(|scope| {
            let rebuild = scope.spawn(|| rebuild_at(&idx));
            let mut flows = fs::OpenOptions::new().write(true).open(&pipe).unwrap();
            for _ in 0..2000 {
                writeln!(flows, "{line}").unwrap();
            }
            let reader = Connection::open(&idx).unwrap();
            reader.busy_timeout(Duration::ZERO).unwrap();
            let roles: i64 = reader.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0)).expect("readers are let in");
            assert!(roles > 0);
            drop((reader, flows));
            rebuild.join().unwrap().unwrap();
        });
        assert_eq!(rows(&idx, "SELECT CAST(COUNT(*) AS TEXT) FROM cautions"), ["2000"]);
    }

    /// Longer than a real rebuild holds the lock; SQLite's Rust default of 5 seconds is not. Why: #3801.
    #[test]
    fn an_index_connection_waits_out_a_rebuild() {
        let tmp = TempDir::new().unwrap();
        let conn = open_index(&index_path(tmp.path())).unwrap();
        let ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert_eq!(ms, 120_000);
    }
}
