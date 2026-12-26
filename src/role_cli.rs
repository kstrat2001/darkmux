use crate::crew::index::{default_index_path, read_fresh};
use crate::cli_json;
use anyhow::{Context, Result, bail};
use darkmux_crew::types::{EscalationKind, ToolPalette};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use std::path::Path;

/// One role in `role list --json`, with its full, untruncated description.
#[derive(Serialize, schemars::JsonSchema)]
pub struct RoleListRow {
    pub id: String,
    pub description: String,
    pub skill_count: u32,
    pub escalation: EscalationKind,
}

/// `role list --json`.
#[derive(Serialize, schemars::JsonSchema)]
pub struct RoleList {
    pub roles: Vec<RoleListRow>,
}

/// `role show --json`. `escalation_target` is `null` for a role that does not
/// hand off and for a hand-off with no recorded target (index drift).
#[derive(Serialize, schemars::JsonSchema)]
pub struct RoleShow {
    pub id: String,
    pub description: String,
    pub prompt_path: Option<String>,
    pub skills: Vec<String>,
    pub tool_palette: ToolPalette,
    pub escalation: EscalationKind,
    pub escalation_target: Option<String>,
}

/// The index constrains the column to three tags, so an unknown one means the index is not darkmux's.
fn escalation_of(tag: &str) -> Result<EscalationKind> {
    EscalationKind::from_tag(tag)
        .with_context(|| format!("the role index holds an unknown escalation contract `{tag}`"))
}

pub fn role_list(json: bool) -> Result<i32> {
    role_list_at(&default_index_path(), json)
}

pub fn role_show(role_id: &str, json: bool) -> Result<i32> {
    role_show_at(&default_index_path(), role_id, json)
}

/// The text table truncates the description; `--json` does not. Why: #907.
fn load_role_rows(conn: &rusqlite::Connection) -> Result<Vec<RoleListRow>> {
    let mut stmt = conn.prepare(
        "SELECT r.id, r.description, \
         COALESCE(rc.skill_count, 0), \
         r.escalation_contract_tag \
         FROM roles r \
         LEFT JOIN (SELECT role_id, COUNT(*) AS skill_count FROM role_skills GROUP BY role_id) rc \
         ON r.id = rc.role_id \
         ORDER BY r.id"
    )?;

    let mut rows: Vec<RoleListRow> = Vec::new();
    let stmt_rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, u32>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in stmt_rows {
        let (id, description, skill_count, tag) = row?;
        rows.push(RoleListRow { id, description, skill_count, escalation: escalation_of(&tag)? });
    }
    Ok(rows)
}

fn print_role_table(rows: &[RoleListRow]) {
    let truncate = |d: &str| -> String {
        if d.chars().count() > 60 {
            format!("{}…", d.chars().take(57).collect::<String>())
        } else {
            d.to_string()
        }
    };

    let display: Vec<(String, String, u32, &str)> = rows
        .iter()
        .map(|r| (r.id.clone(), truncate(&r.description), r.skill_count, r.escalation.tag()))
        .collect();

    let mut id_w: usize = 2;
    let mut desc_w: usize = 12;
    let mut skill_w: usize = 11;

    for (id, desc, skills, _esc) in &display {
        id_w = id_w.max(id.len());
        desc_w = desc_w.max(desc.len());
        skill_w = skill_w.max(skills.to_string().len());
    }

    println!(
        "{:<id_w$}  {:<desc_w$}  {:<skill_w$}  escalation",
        "id", "description", "skills"
    );

    for (id, desc, skills, esc) in &display {
        println!(
            "{:<id_w$}  {:<desc_w$}  {:<skill_w$}  {}",
            id, desc, skills, esc
        );
    }
}

pub(crate) fn role_list_at(path: &Path, json: bool) -> Result<i32> {
    // Built on demand when missing or stale. Why: #914.
    let rows = read_fresh(path, load_role_rows)?;

    if json {
        cli_json::emit(&RoleList { roles: rows })?;
        return Ok(0);
    }

    if rows.is_empty() {
        println!("(no roles in index)");
        return Ok(0);
    }

    print_role_table(&rows);
    Ok(0)
}

pub(crate) fn role_show_at(path: &Path, role_id: &str, json: bool) -> Result<i32> {
    let show = read_fresh(path, |conn| load_role_show(conn, role_id))?;
    if json {
        cli_json::emit(&show)?;
        return Ok(0);
    }
    print_role_show(&show);
    Ok(0)
}

/// `(description, prompt path, escalation tag, tool palette JSON)`
type RoleRow = (String, Option<String>, String, String);

fn find_role(conn: &rusqlite::Connection, role_id: &str) -> rusqlite::Result<Option<RoleRow>> {
    conn.query_row(
        "SELECT description, prompt_path, escalation_contract_tag, tool_palette_json FROM roles WHERE id = ?1",
        params![role_id],
        |r| r.try_into(),
    )
    .optional()
}

fn load_role_show(conn: &rusqlite::Connection, role_id: &str) -> Result<RoleShow> {
    let Some((description, prompt_path, escalation_tag, tool_palette_json)) = find_role(conn, role_id)? else {
        bail!(
            "role '{role_id}' not found: no built-in role and no file in {} defines it",
            crate::crew::loader::user_roles_dir().display()
        );
    };
    let tool_palette: ToolPalette = serde_json::from_str(&tool_palette_json).context("parsing tool_palette_json")?;
    let escalation = escalation_of(&escalation_tag)?;
    Ok(RoleShow {
        id: role_id.to_string(),
        description,
        prompt_path,
        skills: load_role_skills(conn, role_id)?,
        tool_palette,
        escalation,
        escalation_target: load_hand_off_target(conn, role_id, escalation)?,
    })
}

fn load_role_skills(conn: &rusqlite::Connection, role_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT skill_id FROM role_skills WHERE role_id = ?1 ORDER BY skill_id")?;
    let skills = stmt.query_map(params![role_id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(skills)
}

/// A missing target row surfaces as a note, not a raw query error. Why: #894.
fn load_hand_off_target(conn: &rusqlite::Connection, role_id: &str, escalation: EscalationKind) -> Result<Option<String>> {
    if escalation != EscalationKind::HandOffTo {
        return Ok(None);
    }
    let sql = "SELECT target_role_id FROM role_escalation_targets WHERE role_id = ?1";
    Ok(conn.query_row(sql, params![role_id], |r| r.get(0)).optional()?)
}

fn print_role_show(show: &RoleShow) {
    println!("id: {}", show.id);
    println!("description: {}", show.description);

    if let Some(p) = &show.prompt_path {
        println!("prompt_path: {}", p);
    }

    println!("skills:");
    if show.skills.is_empty() {
        println!("  (none)");
    } else {
        for skill in &show.skills {
            println!("  - {}", skill);
        }
    }

    println!("tool_palette:");
    if show.tool_palette.allow.is_empty() && show.tool_palette.deny.is_empty() {
        println!("  (none)");
    } else {
        if !show.tool_palette.allow.is_empty() {
            let allow_str: Vec<String> = show.tool_palette.allow.iter().map(|s| format!("\"{}\"", s)).collect();
            println!("  allow: [{}]", allow_str.join(", "));
        }
        if !show.tool_palette.deny.is_empty() {
            let deny_str: Vec<String> = show.tool_palette.deny.iter().map(|s| format!("\"{}\"", s)).collect();
            println!("  deny: [{}]", deny_str.join(", "));
        }
    }

    println!("escalation: {}", show.escalation.tag());
    if show.escalation == EscalationKind::HandOffTo {
        match &show.escalation_target {
            Some(t) => println!("  target: {}", t),
            None => println!("  target: (unresolved: no target recorded for this role)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crew::index::{open_index, rebuild_at};
    use std::env;
    use tempfile::TempDir;

    struct CrewDirGuard {
        prev: Option<String>,
        tmp: TempDir,
    }

    impl CrewDirGuard {
        fn new() -> Self {
            let tmp = TempDir::new().unwrap();
            let prev = env::var("DARKMUX_HOME").ok();
            unsafe {
                env::set_var("DARKMUX_HOME", tmp.path());
            }
            Self { prev, tmp }
        }

        fn path(&self) -> &std::path::Path {
            self.tmp.path()
        }
    }

    impl Drop for CrewDirGuard {
        fn drop(&mut self) {
            unsafe {
                match &self.prev {
                    Some(v) => env::set_var("DARKMUX_HOME", v),
                    None => env::remove_var("DARKMUX_HOME"),
                }
            }
        }
    }

    fn write_role(
        crew_root: &std::path::Path,
        id: &str,
        description: &str,
        skills: &[&str],
        escalation: &str,
        handoff_to: Option<&str>,
    ) {
        let roles_dir = crew_root.join("roles");
        std::fs::create_dir_all(&roles_dir).unwrap();
        let esc = match (escalation, handoff_to) {
            (_, Some(target)) => serde_json::json!({"hand-off-to": target}),
            (tag, _) => serde_json::json!(tag),
        };
        let json = serde_json::json!({
            "id": id,
            "description": description,
            "skills": serde_json::Value::Array(
                skills.iter().map(|s| serde_json::Value::String(s.to_string())).collect()
            ),
            "tool_palette": {
                "allow": ["read"],
                "deny": []
            },
            "escalation_contract": esc
        }).to_string();
        std::fs::write(roles_dir.join(format!("{}.json", id)), json).unwrap();
    }

    fn index_path(root: &std::path::Path) -> std::path::PathBuf {
        root.join("index.db")
    }

    #[serial_test::serial]
    #[test]
    fn role_list_shows_custom_role() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "custom", "a custom role", &["coding"], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_list_at(&idx, false);
        assert!(result.is_ok(), "role_list_at should succeed: {:?}", result);
    }

    #[serial_test::serial]
    #[test]
    fn role_show_known_role() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "alpha", "an alpha role", &["coding"], "retry-with-hint", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_show_at(&idx, "alpha", false);
        assert!(result.is_ok(), "role_show_at should succeed for alpha: {:?}", result);
    }

    #[serial_test::serial]
    #[test]
    fn role_show_nonexistent_role_errors() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_show_at(&idx, "nonexistent", false);
        let err = result.unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[serial_test::serial]
    #[test]
    fn role_show_handoff_shows_target() {
        let guard = CrewDirGuard::new();
        // The target must exist in the roles table (foreign key); `coder` falls through from the bundled templates.
        write_role(
            guard.path(),
            "supervisor",
            "routes work",
            &[],
            "hand-off-to",
            Some("coder"),
        );
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_show_at(&idx, "supervisor", false);
        assert!(result.is_ok(), "expected ok, got: {:?}", result);

        let conn = open_index(&idx).unwrap();
        let stored: Option<String> = conn.query_row(
            "SELECT target_role_id FROM role_escalation_targets WHERE role_id = 'supervisor'",
            [],
            |r| r.get(0),
        ).optional().unwrap();
        assert_eq!(stored, Some("coder".to_string()));
    }

    #[serial_test::serial]
    #[test]
    fn role_list_lazy_rebuilds_when_index_missing() {
        // Why: #914.
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "lazy", "a lazily-indexed role", &["coding"], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        assert!(!idx.exists(), "precondition: no index built yet");

        let result = role_list_at(&idx, false);
        assert!(result.is_ok(), "role_list_at should lazily rebuild: {:?}", result);
        assert!(idx.exists(), "index must have been built on demand");
    }

    #[serial_test::serial]
    #[test]
    fn role_show_lazy_rebuilds_when_index_missing() {
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "shown", "shown role", &["coding"], "retry-with-hint", None);
        let idx = index_path(guard.path());
        assert!(!idx.exists());

        let result = role_show_at(&idx, "shown", false);
        assert!(result.is_ok(), "role_show_at should lazily rebuild + find the role: {:?}", result);
        assert!(idx.exists());
    }

    #[serial_test::serial]
    #[test]
    fn role_skills_are_populated_on_rebuild() {
        // Why: #914.
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "skilled", "has a declared skill", &["coding"], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let conn = open_index(&idx).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM role_skills WHERE role_id = 'skilled'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "the role's declared skill must land in role_skills");
    }

    #[serial_test::serial]
    #[test]
    fn role_show_handoff_without_target_row_does_not_crash() {
        // Why: #894.
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "supervisor",
            "routes work",
            &[],
            "hand-off-to",
            Some("coder"),
        );
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();
        {
            let conn = open_index(&idx).unwrap();
            conn.execute(
                "DELETE FROM role_escalation_targets WHERE role_id = 'supervisor'",
                [],
            )
            .unwrap();
        }

        let result = role_show_at(&idx, "supervisor", false);
        assert!(
            result.is_ok(),
            "role_show must not crash when the target row is missing: {:?}",
            result
        );
    }

    #[serial_test::serial]
    #[test]
    fn role_list_json_mode_succeeds() {
        // Why: #907.
        let guard = CrewDirGuard::new();
        write_role(guard.path(), "jsonrole", "a role", &["coding"], "bail-with-explanation", None);
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_list_at(&idx, true);
        assert!(result.is_ok(), "role_list_at json mode should succeed: {:?}", result);
    }

    #[serial_test::serial]
    #[test]
    fn role_show_json_mode_succeeds_with_handoff() {
        let guard = CrewDirGuard::new();
        write_role(
            guard.path(),
            "supervisor",
            "routes work",
            &["coding"],
            "hand-off-to",
            Some("coder"),
        );
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();

        let result = role_show_at(&idx, "supervisor", true);
        assert!(result.is_ok(), "role_show_at json mode should succeed: {:?}", result);
    }

    /// The file opens and reads as fresh, but its roles page is garbage. Why: #3797.
    #[serial_test::serial]
    #[test]
    fn role_verbs_recover_from_an_index_damaged_under_their_own_read() {
        use std::os::unix::fs::FileExt;
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        let damage = || {
            let conn = open_index(&idx).unwrap();
            let page: u32 = conn.query_row("SELECT rootpage FROM sqlite_master WHERE name = 'roles'", [], |r| r.get(0)).unwrap();
            let size: u32 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
            drop(conn);
            let file = std::fs::OpenOptions::new().write(true).open(&idx).unwrap();
            file.write_all_at(&vec![0xDE; size as usize], u64::from((page - 1) * size)).unwrap();
            assert!(load_role_rows(&open_index(&idx).unwrap()).is_err(), "the fixture is damaged");
        };
        rebuild_at(&idx).unwrap();
        damage();
        role_list_at(&idx, true).unwrap();
        damage();
        role_show_at(&idx, "coder", true).unwrap();
        assert!(load_role_rows(&open_index(&idx).unwrap()).unwrap().iter().any(|r| r.id == "coder"));
    }

    /// Why: #3796.
    #[serial_test::serial]
    #[test]
    fn a_missing_role_never_claims_a_rebuild_that_did_not_run() {
        let guard = CrewDirGuard::new();
        let idx = index_path(guard.path());
        rebuild_at(&idx).unwrap();
        let said = role_show_at(&idx, "nonexistent", false).unwrap_err().to_string();
        assert!(said.contains("not found") && !said.contains("rebuilt"), "{said}");
    }
}
