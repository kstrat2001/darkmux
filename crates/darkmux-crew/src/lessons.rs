//! (#994) The operator-authored lessons store, in SQLite so writes land safely while runs run. Two tiers,
//! per-repo ([`repo_db_path`]) and user-global ([`global_db_path`]): a dispatch in repo X never sees repo Y's.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, Row};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use darkmux_types::paths::{resolve, ResolveScope, Scope};

/// Independent of darkmux's version: bump it and add a migration when the table shape changes. Why: #3035.
pub const LESSONS_SCHEMA_VERSION: i32 = 1;

const LESSONS_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS lessons (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    title       TEXT NOT NULL,
    body        TEXT NOT NULL,
    file        TEXT,
    source      TEXT,
    created_ts  INTEGER NOT NULL,
    updated_ts  INTEGER NOT NULL
);

-- What an edit or a removal took out, as digests of its words, so a copy from an older store cannot bring it back (#3801).
CREATE TABLE IF NOT EXISTS replaced_lessons (digest TEXT PRIMARY KEY);
"#;

/// One authored lesson; the why lives in `body`. Zero timestamps read as "stamp now" on [`import_json`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
pub struct Lesson {
    /// DB rowid — `None` for a lesson being constructed for insert, `Some` when
    /// read back. [`edit`]/[`remove`] target it; [`import_json`] upserts on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// Short statement of the rule / decision.
    pub title: String,
    /// The detail — explains the WHY, not just the rule.
    pub body: String,
    /// `None` is engagement-level; `Some(path)` scopes to a file, though every lesson is injected today.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Who authored it (`"operator"`, `"orchestrator"`): the authority signal retrieval ranks on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub created_ts: i64,
    #[serde(default)]
    pub updated_ts: i64,
}

impl Lesson {
    /// Tells two stores' lessons apart by what they say: an id names a row only in the store that gave it out.
    /// Why: #3800.
    fn digest(&self) -> String {
        let words = serde_json::json!([self.title, self.body, self.file]);
        blake3::hash(words.to_string().as_bytes()).to_hex().to_string()
    }
}

/// The [`export_json`]/[`import_json`] envelope: the schema version rides with the rows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
pub struct LessonsExport {
    pub schema_version: i32,
    pub lessons: Vec<Lesson>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, PartialEq)]
pub struct ImportStats {
    pub inserted: usize,
    pub updated: usize,
}

/// In the repository's one checkout, so every folder and worktree of it shares a store; the working directory
/// outside a repository. `$DARKMUX_HOME` wins. Why: #994, #3800.
pub fn repo_db_path() -> Result<PathBuf> {
    match one_store_for_both_tiers() {
        Some(store) => Ok(store),
        None => repo_db_path_from(&std::env::current_dir().context("reading the current directory")?),
    }
}

/// [`repo_db_path`], refused in the one folder whose own store is the global one. Why: #3800.
pub fn repo_db_path_to_change() -> Result<PathBuf> {
    let path = repo_db_path()?;
    if path == global_db_path() && one_store_for_both_tiers().is_none() {
        anyhow::bail!(
            "{} is the store that every repository reads: pass --global to use it, or run this from a project's folder",
            path.display()
        );
    }
    Ok(path)
}

fn one_store_for_both_tiers() -> Option<PathBuf> {
    let root = resolve(ResolveScope::ForceProject);
    (root.scope == Scope::User).then(|| root.root.join("lessons.db"))
}

/// The store that lessons for work in `here` go to, with no `$DARKMUX_HOME`. A repository at `$HOME` has its
/// `.darkmux` where the global store is, so there each folder keeps its own. Why: #3800.
pub(crate) fn repo_db_path_from(here: &Path) -> Result<PathBuf> {
    let checkout = darkmux_types::checkout::repo_checkout(here);
    if checkout.is_none() && darkmux_types::checkout::inside_git_dir(here) {
        anyhow::bail!(
            "{} is inside a git directory, which holds no lessons: run this from a checkout of the repository",
            here.display()
        );
    }
    let global = global_db_path();
    let mut stores = checkout.as_deref().into_iter().chain([here]).map(store_in);
    Ok(stores.find(|store| real_path(store) != real_path(&global)).unwrap_or(global))
}

pub(crate) fn store_in(folder: &Path) -> PathBuf {
    folder.join(".darkmux").join("lessons.db")
}

/// `path` with its links resolved, whether or not its last parts exist yet.
pub(crate) fn real_path(path: &Path) -> PathBuf {
    let of_parent = || Some(real_path(path.parent()?).join(path.file_name()?));
    path.canonicalize().ok().or_else(of_parent).unwrap_or_else(|| path.to_path_buf())
}

/// Injected alongside the repo's lessons; a `$DARKMUX_HOME` root collapses both tiers into one. Why: #994.
pub fn global_db_path() -> PathBuf {
    resolve(ResolveScope::ForceUser).root.join("lessons.db")
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

const WRITER_WAIT: std::time::Duration = std::time::Duration::from_millis(2000);

pub fn open_at(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating lessons dir {}", parent.display()))?;
        }
    }
    let conn =
        Connection::open(path).with_context(|| format!("opening lessons db {}", path.display()))?;
    // Wait out a concurrent writer instead of SQLITE_BUSY, or the inject silently reads no lessons; set before
    // the WAL pragma so that first lock waits too. Why: #994.
    conn.busy_timeout(WRITER_WAIT)
        .context("setting lessons db busy_timeout")?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .context("setting WAL journal mode")?;
    init_schema(&conn)?;
    Ok(conn)
}

/// `lessons` is a source table, never dropped, so each migration is an additive `ALTER`. A store that is only read
/// ([`read_store`]) is not migrated, so what reads a new column must cope without it. Why: #3035, #3801.
const LESSONS_MIGRATIONS: &[(i32, &str)] = &[];

fn init_schema(conn: &Connection) -> Result<()> {
    init_schema_with(conn, LESSONS_SCHEMA_VERSION, LESSONS_MIGRATIONS)
}

/// (#3035) A db stamped newer than `target` is refused, never re-stamped down over a shape this binary
/// does not know.
fn readable_version(conn: &Connection, target: i32) -> Result<i32> {
    let current: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).context("reading the lessons db")?;
    if current > target {
        anyhow::bail!(
            "lessons.db was written by a newer darkmux (v{current}; this binary reads v{target}). Upgrade darkmux."
        );
    }
    Ok(current)
}

fn init_schema_with(conn: &Connection, target: i32, migrations: &[(i32, &str)]) -> Result<()> {
    let current = readable_version(conn, target)?;
    conn.execute_batch(LESSONS_SCHEMA_SQL)
        .context("applying lessons schema")?;
    for (to, sql) in migrations.iter().filter(|(to, _)| *to > current) {
        conn.execute_batch(sql).with_context(|| format!("migrating lessons db to v{to}"))?;
    }
    if current != target {
        conn.execute_batch(&format!("PRAGMA user_version = {target};"))
            .context("stamping lessons schema version")?;
    }
    Ok(())
}

pub fn add(
    conn: &Connection,
    title: &str,
    body: &str,
    file: Option<&str>,
    source: Option<&str>,
) -> Result<i64> {
    let now = now_unix();
    conn.execute(
        "INSERT INTO lessons (title, body, file, source, created_ts, updated_ts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![title, body, file, source.unwrap_or("operator"), now, now],
    )
    .context("inserting lesson")?;
    Ok(conn.last_insert_rowid())
}

const SELECT_COLS: &str = "id, title, body, file, source, created_ts, updated_ts";

fn row_to_lesson(r: &Row) -> rusqlite::Result<Lesson> {
    Ok(Lesson {
        id: Some(r.get(0)?),
        title: r.get(1)?,
        body: r.get(2)?,
        file: r.get(3)?,
        source: r.get(4)?,
        created_ts: r.get(5)?,
        updated_ts: r.get(6)?,
    })
}

pub fn list(conn: &Connection) -> Result<Vec<Lesson>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {SELECT_COLS} FROM lessons ORDER BY updated_ts DESC, id DESC"
    ))?;
    let rows = stmt.query_map([], row_to_lesson)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn get(conn: &Connection, id: i64) -> Result<Option<Lesson>> {
    let mut stmt = conn.prepare(&format!("SELECT {SELECT_COLS} FROM lessons WHERE id = ?1"))?;
    let mut rows = stmt.query_map(params![id], row_to_lesson)?;
    match rows.next() {
        Some(r) => Ok(Some(r?)),
        None => Ok(None),
    }
}

/// `file` is tri-state: `None` leaves it, `Some(None)` clears it, `Some(Some(p))` re-scopes it.
pub fn edit(
    conn: &Connection,
    id: i64,
    title: Option<&str>,
    body: Option<&str>,
    file: Option<Option<&str>>,
    source: Option<&str>,
) -> Result<bool> {
    let Some(mut l) = get(conn, id)? else {
        return Ok(false);
    };
    if let Some(t) = title {
        l.title = t.to_owned();
    }
    if let Some(b) = body {
        l.body = b.to_owned();
    }
    if let Some(f) = file {
        l.file = f.map(str::to_owned);
    }
    if let Some(s) = source {
        l.source = Some(s.to_owned());
    }
    remember_replaced(conn, id)?;
    conn.execute(
        "UPDATE lessons SET title=?1, body=?2, file=?3, source=?4, updated_ts=?5 WHERE id=?6",
        params![l.title, l.body, l.file, l.source, now_unix(), id],
    )
    .context("updating lesson")?;
    Ok(true)
}

/// Called before the lesson changes. A digest, so that a removed lesson's words are not kept here. Why: #3801.
fn remember_replaced(conn: &Connection, id: i64) -> Result<()> {
    if let Some(lesson) = get(conn, id)? {
        conn.execute("INSERT OR IGNORE INTO replaced_lessons (digest) VALUES (?1)", params![lesson.digest()])
            .context("recording the replaced lesson")?;
    }
    Ok(())
}

pub fn remove(conn: &Connection, id: i64) -> Result<bool> {
    remember_replaced(conn, id)?;
    let n = conn
        .execute("DELETE FROM lessons WHERE id = ?1", params![id])
        .context("deleting lesson")?;
    Ok(n > 0)
}

/// Filtered in Rust, not SQL `LIKE`: the store is operator-small. Why: #1003.
pub fn recall(conn: &Connection, term: Option<&str>, file: Option<&str>) -> Result<Vec<Lesson>> {
    let term_lc = term.map(str::to_lowercase);
    Ok(list(conn)?
        .into_iter()
        .filter(|l| {
            let term_ok = term_lc.as_ref().is_none_or(|t| {
                l.title.to_lowercase().contains(t) || l.body.to_lowercase().contains(t)
            });
            let file_ok = file.is_none_or(|f| l.file.as_deref() == Some(f));
            term_ok && file_ok
        })
        .collect())
}

pub fn export_json(conn: &Connection) -> Result<String> {
    let env = LessonsExport {
        schema_version: LESSONS_SCHEMA_VERSION,
        lessons: list(conn)?,
    };
    serde_json::to_string_pretty(&env).context("serializing lessons export")
}

/// (#3035) An export a newer darkmux wrote is refused rather than half-imported.
fn parse_export(data: &str) -> Result<LessonsExport> {
    let env: LessonsExport = serde_json::from_str(data).context("parsing lessons export")?;
    if env.schema_version > LESSONS_SCHEMA_VERSION {
        anyhow::bail!(
            "this lessons export was written by a newer darkmux (v{}; this binary reads v{LESSONS_SCHEMA_VERSION}). Upgrade darkmux.",
            env.schema_version
        );
    }
    Ok(env)
}

/// The lessons a store holds, and those it held until they were edited or removed there.
#[derive(Debug, Default)]
pub(crate) struct KnownLessons {
    held: HashSet<String>,
    replaced: HashSet<String>,
}

impl KnownLessons {
    pub(crate) fn of(conn: &Connection) -> Result<Self> {
        let held = list(conn)?.iter().map(Lesson::digest).collect();
        let replaced = match has_table(conn, "replaced_lessons")? {
            true => conn.prepare("SELECT digest FROM replaced_lessons")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?,
            false => HashSet::new(),
        };
        Ok(Self { held, replaced })
    }

    pub(crate) fn contains(&self, lesson: &Lesson) -> bool {
        let digest = lesson.digest();
        self.held.contains(&digest) || self.replaced.contains(&digest)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AddedAsNew {
    pub inserted: usize,
    pub already_here: usize,
    /// Edited or removed here since, so left out. Why: #3801.
    pub replaced_here: usize,
}

/// Another store's ids are ignored, so nothing here is overwritten and a second import adds nothing. Why: #3800.
pub fn import_as_new(conn: &mut Connection, data: &str) -> Result<AddedAsNew> {
    let mut known = KnownLessons::of(conn)?;
    let mut fresh = Vec::new();
    let mut stats = AddedAsNew::default();
    // An export is newest first; the oldest goes in first so ids keep that order.
    for lesson in parse_export(data)?.lessons.into_iter().rev() {
        let digest = lesson.digest();
        if known.held.contains(&digest) {
            stats.already_here += 1;
        } else if known.replaced.contains(&digest) {
            stats.replaced_here += 1;
        } else {
            known.held.insert(digest);
            fresh.push(Lesson { id: None, ..lesson });
        }
    }
    stats.inserted = insert_all(conn, fresh)?.inserted;
    Ok(stats)
}

pub fn import_json(conn: &mut Connection, data: &str) -> Result<ImportStats> {
    insert_all(conn, parse_export(data)?.lessons)
}

fn insert_all(conn: &mut Connection, lessons: Vec<Lesson>) -> Result<ImportStats> {
    let now = now_unix();
    let mut stats = ImportStats::default();
    let tx = conn.transaction().context("opening import transaction")?;
    // Explicit-id entries go first, so a no-id entry's AUTOINCREMENT lands above every preserved id.
    // Import is one transaction, upserts by id and never deletes. Why: #1003.
    let (with_id, without_id): (Vec<_>, Vec<_>) =
        lessons.into_iter().partition(|l| l.id.is_some());
    for l in with_id.into_iter().chain(without_id) {
        if import_one(&tx, l, now)? {
            stats.inserted += 1;
        } else {
            stats.updated += 1;
        }
    }
    tx.commit().context("committing import")?;
    Ok(stats)
}

/// Whether it was added: `false` when it replaced the lesson that had its id.
fn import_one(tx: &Connection, l: Lesson, now: i64) -> Result<bool> {
    let given = |ts: i64| if ts > 0 { ts } else { now };
    let (created, updated) = (given(l.created_ts), given(l.updated_ts));
    let source = l.source.unwrap_or_else(|| "operator".to_string());
    if let Some(id) = l.id {
        remember_replaced(tx, id)?;
    }
    let replaced = tx
        .execute(
            "UPDATE lessons SET title=?1, body=?2, file=?3, source=?4, created_ts=?5, updated_ts=?6 WHERE id=?7",
            params![l.title, l.body, l.file, source, created, updated, l.id],
        )
        .context("import-updating lesson")?;
    if replaced > 0 {
        return Ok(false);
    }
    // SQLite picks the id for a NULL one.
    tx.execute(
        "INSERT INTO lessons (id, title, body, file, source, created_ts, updated_ts) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![l.id, l.title, l.body, l.file, source, created, updated],
    )
    .context("import-inserting lesson")?;
    Ok(true)
}

/// A missing db reads as empty and is not created, but one that cannot be read is an error: reading a newer
/// darkmux's db as empty would let `export` overwrite the operator's store. Why: #3035.
pub fn load_entries(path: &Path) -> Result<Vec<Lesson>> {
    read_store(path, list)
}

/// Runs `read` on a store and changes nothing on disk, not even a file beside it: the store may be kept in git, in a
/// checkout the user is not in. Empty for a missing store or one with no lessons table. Why: #3801.
pub fn read_store<T: Default>(path: &Path, read: impl Fn(&Connection) -> Result<T>) -> Result<T> {
    if !path.exists() {
        return Ok(T::default());
    }
    let before = at_rest(path);
    if before.is_some() {
        let found = read_opened(path, "&immutable=1", &read);
        if at_rest(path) == before {
            return found;
        }
    }
    read_opened(path, "", &read)
}

/// The size and time of a store no process has open for writing, which can be read without SQLite's locks; reading a
/// WAL store with them creates files.
fn at_rest(path: &Path) -> Option<(u64, SystemTime)> {
    let beside = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    if beside("-wal").exists() || beside("-journal").exists() {
        return None;
    }
    let meta = path.metadata().ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn read_opened<T: Default>(path: &Path, mode: &str, read: impl Fn(&Connection) -> Result<T>) -> Result<T> {
    use rusqlite::OpenFlags;
    let uri = format!("file:{}?mode=ro{mode}", uri_escaped(path));
    let conn = Connection::open_with_flags(uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)
        .with_context(|| format!("opening lessons db {}", path.display()))?;
    conn.busy_timeout(WRITER_WAIT).context("setting lessons db busy_timeout")?;
    readable_version(&conn, LESSONS_SCHEMA_VERSION)?;
    if has_table(&conn, "lessons")? { read(&conn) } else { Ok(T::default()) }
}

/// `?`, `#` and `%` in a folder's name would end or change the path of a SQLite URI.
fn uri_escaped(path: &Path) -> String {
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b);
    let bytes = path.as_os_str().as_encoded_bytes();
    bytes.iter().map(|b| if plain(*b) { char::from(*b).to_string() } else { format!("%{b:02X}") }).collect()
}

fn has_table(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?.exists([name])
}

/// Best-effort: a missing or unreadable db degrades to empty rather than failing the dispatch. Why: #994.
pub fn load_entries_best_effort(path: &Path) -> Vec<Lesson> {
    if !path.exists() {
        return Vec::new();
    }
    load_entries(path).unwrap_or_else(|e| {
        eprintln!("darkmux: lessons are not injected this dispatch: {e:#}");
        Vec::new()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn open_creates_schema_and_stamps_version() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let v: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, LESSONS_SCHEMA_VERSION);
        let conn2 = open_at(&tmp.path().join("lessons.db")).unwrap();
        assert!(list(&conn2).unwrap().is_empty());
    }

    #[test]
    fn a_newer_db_is_refused_and_keeps_its_version() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        drop(open_at(&path).unwrap());
        let newer = LESSONS_SCHEMA_VERSION + 1;
        Connection::open(&path).unwrap().execute_batch(&format!("PRAGMA user_version = {newer};")).unwrap();
        let err = open_at(&path).unwrap_err().to_string();
        assert_eq!(
            err,
            format!(
                "lessons.db was written by a newer darkmux (v{newer}; this binary reads v{LESSONS_SCHEMA_VERSION}). Upgrade darkmux."
            )
        );
        let v: i32 = Connection::open(&path).unwrap().query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, newer, "the refusal must not stamp the version down");
        assert!(load_entries_best_effort(&path).is_empty(), "the inject read degrades, with a warning");
        let err = load_entries(&path).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux"), "list/export/recall refuse, not read empty: {err}");
        assert!(load_entries(&tmp.path().join("absent.db")).unwrap().is_empty(), "a missing db is empty");
    }

    #[test]
    fn a_lessons_export_from_a_newer_darkmux_is_refused() {
        let tmp = TempDir::new().unwrap();
        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let json = format!(r#"{{"schema_version":{},"lessons":[{{"title":"t","body":"b"}}]}}"#, LESSONS_SCHEMA_VERSION + 1);
        let err = import_json(&mut conn, &json).unwrap_err().to_string();
        assert!(err.contains("written by a newer darkmux") && err.contains("Upgrade darkmux."), "{err}");
        assert!(list(&conn).unwrap().is_empty(), "nothing was imported");
    }

    #[test]
    fn an_older_db_runs_ordered_migrations_then_stamps() {
        let conn = Connection::open_in_memory().unwrap();
        init_schema_with(&conn, 1, &[]).unwrap();
        let migrations = [
            (2, "ALTER TABLE lessons ADD COLUMN m2 TEXT;"),
            (3, "ALTER TABLE lessons ADD COLUMN m3 TEXT; UPDATE lessons SET m3 = 'x';"),
        ];
        init_schema_with(&conn, 3, &migrations).unwrap();
        let cols: Vec<String> = conn
            .prepare("SELECT name FROM pragma_table_info('lessons')")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(cols.contains(&"m2".to_string()) && cols.contains(&"m3".to_string()), "{cols:?}");
        let v: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(v, 3);
        // Re-running at the same version is a no-op (an ALTER twice would fail).
        init_schema_with(&conn, 3, &migrations).unwrap();
    }

    #[test]
    fn open_sets_busy_timeout_so_reads_wait_out_a_writer() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let ms: i64 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0)).unwrap();
        assert!(ms >= 2000, "busy_timeout must be configured (got {ms})");
    }

    #[test]
    fn add_then_list_round_trips_and_defaults_source() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        let conn = open_at(&path).unwrap();
        add(
            &conn,
            "Bound the retry loop",
            "We cap retries because the loop entrenches its first answer (self-verification dilemma).",
            Some("runtime/src/loop_runner.rs"),
            None,
        )
        .unwrap();
        add(&conn, "American English", "House style across all engagements.", None, Some("operator")).unwrap();

        let entries = list(&conn).unwrap();
        assert_eq!(entries.len(), 2);
        // Both stamped this second, so id DESC breaks the tie.
        let retry = entries.iter().find(|e| e.title == "Bound the retry loop").unwrap();
        assert!(retry.body.contains("entrenches its first answer"));
        assert_eq!(retry.file.as_deref(), Some("runtime/src/loop_runner.rs"));
        assert_eq!(retry.source.as_deref(), Some("operator"), "CLI add defaults source");
        assert!(retry.id.is_some() && retry.created_ts > 0 && retry.updated_ts > 0);
        let style = entries.iter().find(|e| e.title == "American English").unwrap();
        assert_eq!(style.file, None, "engagement-level lesson has no file scope");
    }

    #[test]
    fn load_best_effort_on_missing_is_empty_and_does_not_create() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("absent.db");
        assert!(load_entries_best_effort(&path).is_empty());
        assert!(!path.exists(), "a read must not create the db file");
    }

    #[test]
    fn reopen_persists_entries_durably() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        {
            let conn = open_at(&path).unwrap();
            add(&conn, "t", "b", None, None).unwrap();
        } // connection dropped — the INSERT is committed (durable)
        let entries = load_entries_best_effort(&path);
        assert_eq!(entries.len(), 1, "committed lesson survives a reopen");
        assert_eq!(entries[0].title, "t");
    }

    #[test]
    fn get_returns_one_or_none() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let id = add(&conn, "t", "b", Some("src/x.rs"), None).unwrap();
        let got = get(&conn, id).unwrap().unwrap();
        assert_eq!(got.id, Some(id));
        assert_eq!(got.title, "t");
        assert!(get(&conn, id + 999).unwrap().is_none(), "absent id is None");
    }

    #[test]
    fn edit_updates_only_supplied_fields_and_handles_file_tristate() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let id = add(&conn, "orig title", "orig body", Some("src/a.rs"), Some("operator")).unwrap();
        let created = get(&conn, id).unwrap().unwrap().created_ts;

        assert!(edit(&conn, id, None, Some("new body"), None, None).unwrap());
        let after = get(&conn, id).unwrap().unwrap();
        assert_eq!(after.title, "orig title", "title left untouched");
        assert_eq!(after.body, "new body");
        assert_eq!(after.file.as_deref(), Some("src/a.rs"), "file left untouched");
        assert_eq!(after.created_ts, created, "created_ts preserved across edit");

        assert!(edit(&conn, id, None, None, Some(None), None).unwrap());
        assert_eq!(get(&conn, id).unwrap().unwrap().file, None, "Some(None) clears file");

        assert!(edit(&conn, id, None, None, Some(Some("src/b.rs")), None).unwrap());
        assert_eq!(get(&conn, id).unwrap().unwrap().file.as_deref(), Some("src/b.rs"));

        assert!(!edit(&conn, id + 999, Some("x"), None, None, None).unwrap());
    }

    #[test]
    fn remove_deletes_and_reports_match() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let id = add(&conn, "t", "b", None, None).unwrap();
        assert!(remove(&conn, id).unwrap(), "existing row removed");
        assert!(get(&conn, id).unwrap().is_none());
        assert!(!remove(&conn, id).unwrap(), "second remove finds nothing");
    }

    #[test]
    fn recall_filters_by_term_and_file() {
        let tmp = TempDir::new().unwrap();
        let conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        add(&conn, "Bound the retry loop", "self-verification dilemma", Some("runtime/src/loop_runner.rs"), None).unwrap();
        add(&conn, "American English", "house STYLE everywhere", None, None).unwrap();

        let hits = recall(&conn, Some("style"), None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].title, "American English");

        let scoped = recall(&conn, None, Some("runtime/src/loop_runner.rs")).unwrap();
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].title, "Bound the retry loop");

        assert_eq!(recall(&conn, None, None).unwrap().len(), 2);
        assert!(recall(&conn, Some("style"), Some("runtime/src/loop_runner.rs")).unwrap().is_empty());
    }

    #[test]
    fn export_import_roundtrips_idempotently() {
        let tmp = TempDir::new().unwrap();
        let src = open_at(&tmp.path().join("src.db")).unwrap();
        add(&src, "Rule A", "why A", Some("src/a.rs"), Some("operator")).unwrap();
        add(&src, "Rule B", "why B", None, Some("orchestrator")).unwrap();
        let dumped = export_json(&src).unwrap();
        assert!(dumped.contains("\"schema_version\""));

        let mut dst = open_at(&tmp.path().join("dst.db")).unwrap();
        let s1 = import_json(&mut dst, &dumped).unwrap();
        assert_eq!((s1.inserted, s1.updated), (2, 0));
        assert_eq!(list(&dst).unwrap().len(), 2);

        let s2 = import_json(&mut dst, &dumped).unwrap();
        assert_eq!((s2.inserted, s2.updated), (0, 2), "second import updates in place");
        assert_eq!(list(&dst).unwrap().len(), 2, "no duplicate rows on re-import");
    }

    #[test]
    fn import_hand_authored_entry_without_id_or_timestamps() {
        let tmp = TempDir::new().unwrap();
        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let json = r#"{"schema_version":1,"lessons":[{"title":"Hand","body":"authored"}]}"#;
        let stats = import_json(&mut conn, json).unwrap();
        assert_eq!((stats.inserted, stats.updated), (1, 0));
        let l = &list(&conn).unwrap()[0];
        assert_eq!(l.title, "Hand");
        assert_eq!(l.source.as_deref(), Some("operator"), "missing source defaults to operator");
        assert!(l.created_ts > 0 && l.updated_ts > 0, "missing timestamps stamped now");
    }

    #[test]
    fn import_mixed_authored_and_explicit_ids_does_not_collide() {
        let tmp = TempDir::new().unwrap();
        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        let json = r#"{"schema_version":1,"lessons":[
            {"title":"authored","body":"no id"},
            {"id":1,"title":"explicit","body":"id one"}
        ]}"#;
        let stats = import_json(&mut conn, json).unwrap();
        assert_eq!((stats.inserted, stats.updated), (2, 0));
        let all = list(&conn).unwrap();
        assert_eq!(all.len(), 2, "both rows persisted, no collision");
        assert!(all.iter().any(|l| l.title == "explicit" && l.id == Some(1)));
        assert!(all.iter().any(|l| l.title == "authored" && l.id != Some(1)));
    }

    #[test]
    fn import_is_atomic_on_malformed_input() {
        let tmp = TempDir::new().unwrap();
        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        add(&conn, "pre-existing", "b", None, None).unwrap();
        assert!(import_json(&mut conn, "{not json").is_err());
        assert_eq!(list(&conn).unwrap().len(), 1, "store unchanged after a failed import");
    }

    /// Why: #3800.
    #[test]
    fn importing_as_new_overwrites_nothing_and_adds_nothing_twice() {
        let tmp = TempDir::new().unwrap();
        let other = open_at(&tmp.path().join("other.db")).unwrap();
        add(&other, "theirs", "first", None, Some("orchestrator")).unwrap();
        add(&other, "shared", "same words", Some("a.rs"), None).unwrap();
        let export = export_json(&other).unwrap();

        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        add(&conn, "mine", "id 1 here too", None, None).unwrap();
        add(&conn, "shared", "same words", Some("a.rs"), None).unwrap();
        assert_eq!(import_as_new(&mut conn, &export).unwrap(), AddedAsNew { inserted: 1, already_here: 1, replaced_here: 0 });
        assert_eq!(import_as_new(&mut conn, &export).unwrap(), AddedAsNew { inserted: 0, already_here: 2, replaced_here: 0 });

        let all = list(&conn).unwrap();
        let titles: std::collections::BTreeSet<&str> = all.iter().map(|l| l.title.as_str()).collect();
        assert_eq!((all.len(), titles), (3, ["mine", "shared", "theirs"].into()));
        assert_eq!(all.iter().find(|l| l.title == "theirs").unwrap().source.as_deref(), Some("orchestrator"));
    }

    /// Why: #3801.
    #[test]
    fn importing_as_new_leaves_out_what_was_edited_or_removed_here() {
        let tmp = TempDir::new().unwrap();
        let mut conn = open_at(&tmp.path().join("lessons.db")).unwrap();
        for title in ["edited", "removed", "restored over", "added again"] {
            add(&conn, title, "secret words", None, None).unwrap();
        }
        let export = export_json(&conn).unwrap();
        let id = |title: &str| list(&conn).unwrap().iter().find(|l| l.title == title).unwrap().id.unwrap();
        edit(&conn, id("edited"), None, Some("better"), None, None).unwrap();
        remove(&conn, id("removed")).unwrap();
        remove(&conn, id("added again")).unwrap();
        add(&conn, "added again", "secret words", None, None).unwrap();
        let over = format!(r#"{{"schema_version":1,"lessons":[{{"id":{},"title":"other","body":"b"}}]}}"#, id("restored over"));
        import_json(&mut conn, &over).unwrap();

        assert_eq!(import_as_new(&mut conn, &export).unwrap(), AddedAsNew { inserted: 0, already_here: 1, replaced_here: 3 });
        let kept: Vec<String> = conn.prepare("SELECT digest FROM replaced_lessons").unwrap().query_map([], |r| r.get(0)).unwrap().map(Result::unwrap).collect();
        assert!(kept.iter().all(|d| !d.contains("secret")), "a removed lesson's words are not kept: {kept:?}");
    }

    /// A writer that is still open, or crashed, keeps its newest lessons in the `-wal` file. Why: #3801.
    #[test]
    fn a_read_sees_what_a_writer_has_not_yet_moved_into_the_store() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        let writer = open_at(&path).unwrap();
        assert!(at_rest(&path).is_none(), "its files are there while it is open");
        add(&writer, "newest", "b", None, None).unwrap();
        assert_eq!(load_entries(&path).unwrap().len(), 1);
        drop(writer);
        assert!(at_rest(&path).is_some());
        assert_eq!(load_entries(&path).unwrap().len(), 1);
    }

    /// Reading without locks is only right while the store stays as it was. Why: #3801.
    #[test]
    fn a_store_that_changes_during_a_read_is_read_again() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        add(&open_at(&path).unwrap(), "one", "b", None, None).unwrap();
        let reads = std::cell::Cell::new(0);
        let found = read_store(&path, |conn| {
            reads.set(reads.get() + 1);
            let found = list(conn)?.len();
            if reads.get() == 1 {
                add(&open_at(&path)?, "two", "b".repeat(9000).as_str(), None, None)?;
            }
            Ok(found)
        });
        assert_eq!((found.unwrap(), reads.get()), (2, 2));
    }

    #[test]
    fn a_file_with_no_lessons_table_holds_no_lessons() {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("lessons.db");
        std::fs::write(&path, "").unwrap();
        assert!(load_entries(&path).unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_real_path_follows_links_even_where_its_end_does_not_exist() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("real")).unwrap();
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
        assert_eq!(real_path(&root.join("link/.darkmux/lessons.db")), root.join("real/.darkmux/lessons.db"));
    }
}
