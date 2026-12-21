//! Repo-level, not engagement-level: the branch shape belongs to the repository, and engagement never
//! enters the CLI (#49). Lenient schema: a malformed file warns and behaves as absent. Why: #816.

use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Conventions {
    #[serde(default)]
    pub branch_template: Option<String>,
}

pub fn load(repo_root: &Path) -> Option<Conventions> {
    let path = repo_root.join(".darkmux").join("conventions.json");
    let raw = std::fs::read_to_string(&path).ok()?;
    match serde_json::from_str::<Conventions>(&raw) {
        Ok(c) => Some(c),
        Err(e) => {
            eprintln!(
                "darkmux: warning — {} is not valid conventions JSON ({e}); \
                 using darkmux defaults",
                path.display()
            );
            None
        }
    }
}

pub struct Vars<'a> {
    pub ticket: Option<&'a str>,
    pub phase: &'a str,
    pub mission: &'a str,
    pub subject: &'a str,
}

/// `None` when the template needs `{ticket}` and none is set; unknown placeholders pass through. Why: #816.
pub fn expand(template: &str, vars: &Vars) -> Option<String> {
    if template.contains("{ticket}") && vars.ticket.is_none() {
        return None;
    }
    Some(
        template
            .replace("{ticket}", vars.ticket.unwrap_or(""))
            .replace("{phase}", vars.phase)
            .replace("{mission}", vars.mission)
            .replace("{subject}", vars.subject),
    )
}

/// Conservative: a refused name falls back to the default shape rather than handing git a hostile ref. Why: #816.
pub fn valid_branch(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '.' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars<'a>(ticket: Option<&'a str>) -> Vars<'a> {
        Vars { ticket, phase: "s1-fix", mission: "m1", subject: "fix the page copy" }
    }

    #[test]
    fn expand_fills_all_vars() {
        let out = expand("{ticket}/{phase}", &vars(Some("SAMPLE-4101"))).unwrap();
        assert_eq!(out, "SAMPLE-4101/s1-fix");
        let out = expand("{ticket}: {subject}", &vars(Some("SAMPLE-4101"))).unwrap();
        assert_eq!(out, "SAMPLE-4101: fix the page copy");
    }

    #[test]
    fn expand_signals_fallback_on_missing_ticket() {
        assert!(expand("{ticket}/{phase}", &vars(None)).is_none());
        assert_eq!(expand("wip/{phase}", &vars(None)).unwrap(), "wip/s1-fix");
    }

    #[test]
    fn unknown_placeholders_pass_through_visibly() {
        assert_eq!(expand("{tikcet}/{phase}", &vars(Some("S-1"))).unwrap(), "{tikcet}/s1-fix");
    }

    #[test]
    fn valid_branch_accepts_and_rejects() {
        assert!(valid_branch("SAMPLE-4101/s1-fix"));
        assert!(valid_branch("darkmux/s1"));
        assert!(!valid_branch(""));
        assert!(!valid_branch("-rev"));
        assert!(!valid_branch("/abs"));
        assert!(!valid_branch("a..b"));
        assert!(!valid_branch("has space"));
    }

    #[test]
    fn load_handles_absent_and_malformed() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(load(tmp.path()).is_none(), "absent file → None");
        std::fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();
        std::fs::write(tmp.path().join(".darkmux/conventions.json"), "{not json").unwrap();
        assert!(load(tmp.path()).is_none(), "malformed → None (warn)");
        std::fs::write(
            tmp.path().join(".darkmux/conventions.json"),
            r#"{"branch_template":"{ticket}/{phase}","pr_labels":["agent-work"],"unknown_key":1}"#,
        )
        .unwrap();
        let c = load(tmp.path()).expect("valid file loads");
        assert_eq!(c.branch_template.as_deref(), Some("{ticket}/{phase}"));
    }
}
