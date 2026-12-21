
use super::*;

/// Two corrections in one mission, a duplicate, a hyphen-extension sibling (#849) and a wrong-source note.
const DAY: &str = concat!(
    r#"{"ts":"2026-06-21T10:00:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s1","handle":"Do not rename the field."}"#, "\n",
    r#"{"ts":"2026-06-21T11:00:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s2","handle":"Use cargo test -p foo."}"#, "\n",
    r#"{"ts":"2026-06-21T11:30:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s1","handle":"Do not rename the field."}"#, "\n",
    r#"{"ts":"2026-06-21T11:45:00Z","action":"operator.note","source":"adjudication","session_id":"auth-v2.phase.s1","handle":"Belongs to auth-v2 ONLY."}"#, "\n",
    r#"{"ts":"2026-06-21T12:00:00Z","action":"operator.note","source":"orchestrator","session_id":"auth.phase.s1","handle":"crew shipped it!"}"#, "\n",
    r#"{"ts":"2026-06-21T12:30:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s1","handle":"   "}"#, "\n",
    r#"{"ts":"2026-06-21T12:40:00Z","action":"operator.note","source":"adjudication","session_id":"auth.phase.s2","handle":"Also this mission."}"#, "\n",
    r#"{"ts":"2026-06-21T12:50:00Z","action":"operator.note","source":"adjudication","session_id":"auth-v2.phase.s1","handle":"Also auth-v2 ONLY."}"#, "\n",
    "{not json at all", "\n",
);

/// Callers are `#[serial]`: this mutates a process-wide env var the reader resolves per access.
fn with_flows<T>(f: impl FnOnce() -> T) -> T {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("2026-06-21.jsonl"), DAY).unwrap();
    let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
    // SAFETY: serialized via #[serial]; restored below.
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
    let out = f();
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    out
}

#[test]
#[serial_test::serial]
fn scan_exact_set_scopes_to_the_mission_family_and_excludes_siblings() {
    let got = with_flows(|| {
        scan(
            ADJUDICATION_LOOKBACK_DAYS,
            Scope::Phases(&PhaseSessions::new("auth", ["s1", "s2"].map(String::from))),
        )
    });
    assert_eq!(got.len(), 4, "three unique + one verbatim duplicate, undeduped: {got:?}");
    assert!(
        !got.iter().any(|c| c.text.contains("auth-v2")),
        "sibling mission auth-v2 must NOT bleed into auth (#849 prefix-bleed regression): {got:?}"
    );
    assert!(
        !got.iter().any(|c| c.text.contains("crew shipped")),
        "an orchestrator-source note is not a correction: {got:?}"
    );
    assert!(
        !got.iter().any(|c| c.text.trim().is_empty()),
        "an empty-text note is not a correction: {got:?}"
    );
    assert_eq!(got[0].ts, "2026-06-21T10:00:00Z", "{got:?}");
    assert_eq!(got[0].text, "Do not rename the field.");
    assert_eq!(got[2].ts, "2026-06-21T11:30:00Z", "{got:?}");
}

#[test]
#[serial_test::serial]
fn scan_unscoped_reads_every_session() {
    let got = with_flows(|| scan(ADJUDICATION_LOOKBACK_DAYS, Scope::All));
    assert_eq!(got.len(), 6, "four auth + two auth-v2, undeduped: {got:?}");
    assert!(
        got.iter().any(|c| c.text.contains("auth-v2")),
        "unscoped includes the sibling mission: {got:?}"
    );
}

#[test]
#[serial_test::serial]
fn scan_empty_scope_reads_as_none() {
    let got = with_flows(|| scan(ADJUDICATION_LOOKBACK_DAYS, Scope::Phases(&PhaseSessions::new("auth", []))));
    assert!(got.is_empty(), "an empty session-id set reads as none: {got:?}");
}

#[test]
#[serial_test::serial]
fn scan_missing_flows_dir_is_empty_not_an_error() {
    let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
    // SAFETY: serialized via #[serial]; restored below.
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", "/nonexistent/darkmux/flows/xyzzy") };
    let got = scan(ADJUDICATION_LOOKBACK_DAYS, Scope::All);
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    assert!(got.is_empty(), "{got:?}");
}

#[test]
#[serial_test::serial]
fn scan_day_window_bounds_the_read() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("2026-06-20.jsonl"),
        concat!(r#"{"ts":"2026-06-20T10:00:00Z","action":"operator.note","source":"adjudication","session_id":"s-old","handle":"older day"}"#, "\n"),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join("2026-06-21.jsonl"),
        concat!(r#"{"ts":"2026-06-21T10:00:00Z","action":"operator.note","source":"adjudication","session_id":"s-new","handle":"newer day"}"#, "\n"),
    )
    .unwrap();
    let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
    // SAFETY: serialized via #[serial]; restored below.
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
    let one = scan(1, Scope::All);
    let two = scan(2, Scope::All);
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    assert_eq!(one.len(), 1, "a 1-day window reads only the newest day-file: {one:?}");
    assert_eq!(one[0].text, "newer day");
    assert_eq!(two.len(), 2, "a 2-day window reads both, oldest→newest: {two:?}");
    assert_eq!(two[0].text, "older day", "oldest first: {two:?}");
}

#[test]
#[serial_test::serial]
fn scan_execution_scope_matches_the_execution_and_not_its_session() {
    let (mine, sibling) = (ExecutionId::mint(), ExecutionId::mint());
    let note = |exec: &ExecutionId, text: &str| {
        serde_json::json!({
            "ts": "2026-06-21T10:00:00Z", "action": "operator.note", "source": "adjudication",
            "session_id": "run-a.phase.p1", "execution_id": exec.as_str(), "handle": text,
        })
        .to_string()
    };
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(
        tmp.path().join("2026-06-21.jsonl"),
        [note(&mine, "mine"), note(&sibling, "same session, other execution")].join("\n"),
    )
    .unwrap();
    let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
    // SAFETY: serialized via #[serial]; restored below.
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
    let got = scan(ADJUDICATION_LOOKBACK_DAYS, Scope::Execution(&mine));
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    assert_eq!(got.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["mine"], "{got:?}");
}

#[test]
#[serial_test::serial]
fn a_correction_names_its_execution_and_an_old_one_names_none() {
    let mine = ExecutionId::mint();
    let with_exec = serde_json::json!({
        "ts": "2026-06-21T10:00:00Z", "action": "operator.note", "source": "adjudication",
        "session_id": "run-a.phase.p1", "execution_id": mine.as_str(), "handle": "new",
    });
    let old = serde_json::json!({
        "ts": "2026-06-21T11:00:00Z", "action": "operator.note", "source": "adjudication",
        "session_id": "mission-run-auth-s1", "handle": "old",
    });
    let foreign = serde_json::json!({
        "ts": "2026-06-21T12:00:00Z", "action": "operator.note", "source": "adjudication",
        "session_id": "mission-run-auth-s1", "execution_id": "someone-elses", "handle": "foreign",
    });
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("2026-06-21.jsonl"), format!("{with_exec}\n{old}\n{foreign}\n")).unwrap();
    let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
    // SAFETY: serialized via #[serial]; restored below.
    unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path()) };
    let got = scan(ADJUDICATION_LOOKBACK_DAYS, Scope::All);
    unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
            None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
        }
    }
    assert_eq!(got.len(), 3, "{got:?}");
    assert_eq!(got[0].execution_id.as_ref(), Some(&mine));
    assert_eq!(got[1].execution_id, None, "an old record has no execution to name");
    assert_eq!(got[2].execution_id, None, "an id that is not a minted one is not shown");
    let json = serde_json::to_string(&got).unwrap();
    assert!(!json.contains("session"), "no session in the serialized shape: {json}");
    assert!(json.contains(mine.as_str()), "{json}");
}
