use super::*;
use std::os::unix::fs::PermissionsExt;

/// A stand-in `security`, first on `PATH`, that logs each call and then runs `body`.
struct FakeSecurity {
    dir: tempfile::TempDir,
    path: Option<std::ffi::OsString>,
}

impl FakeSecurity {
    fn new(body: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("security");
        std::fs::write(&bin, format!("#!/bin/sh\necho \"$*\" >> \"$0.calls\"\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var_os("PATH");
        let mut first = dir.path().as_os_str().to_owned();
        first.push(":");
        first.push(path.as_deref().unwrap_or_default());
        unsafe { std::env::set_var("PATH", first) };
        Self { dir, path }
    }

    fn calls(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.dir.path().join("security.calls")).unwrap_or_default();
        log.lines().map(str::to_string).collect()
    }
}

impl Drop for FakeSecurity {
    fn drop(&mut self) {
        match &self.path {
            Some(p) => unsafe { std::env::set_var("PATH", p) },
            None => unsafe { std::env::remove_var("PATH") },
        }
    }
}

/// One endpoint per item, each used by one model.
fn registry(items: &[&str]) -> ProfileRegistry {
    let ids: Vec<String> = (0..items.len()).map(|i| format!("e{i}")).collect();
    let models: Vec<_> = ids.iter().map(|id| serde_json::json!({ "id": format!("m-{id}"), "endpoint": id })).collect();
    let endpoints: serde_json::Map<String, serde_json::Value> = ids
        .iter()
        .zip(items)
        .map(|(id, item)| {
            let auth = serde_json::json!({ "type": "bearer", "keychain": item });
            (id.clone(), serde_json::json!({ "url": "http://127.0.0.1:9/v1", "auth": auth }))
        })
        .collect();
    serde_json::from_value(serde_json::json!({ "profiles": { "p": { "models": models } }, "endpoints": endpoints })).unwrap()
}

fn resolved(items: &[&str]) -> ProfileRegistry {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("profiles.json");
    std::fs::write(&file, serde_json::to_string(&registry(items)).unwrap()).unwrap();
    darkmux_profiles::profiles::load_registry(Some(file.to_str().unwrap())).unwrap().registry
}

const LONG: Duration = Duration::from_secs(30);

/// Why: #3781.
#[test]
#[serial_test::serial]
fn a_keychain_that_hangs_costs_one_budget_and_the_row_says_to_unlock_it() {
    let fake = FakeSecurity::new("exec sleep 60");
    let started = Instant::now();
    let row = credentials_check(&resolved(&["one", "two", "one"]), Duration::from_millis(1500));
    assert!(started.elapsed() < Duration::from_secs(20), "one budget for all: {:?}", started.elapsed());
    assert_eq!(fake.calls().len(), 1, "it stops asking: {:?}", fake.calls());
    assert_eq!(row.status, Status::Warn);
    assert!(row.message.contains("endpoint `e0`: looking for Keychain item `one` timed out"), "{}", row.message);
    assert!(row.message.contains("endpoint `e1`: Keychain item `two` was not looked for"), "{}", row.message);
    assert!(!row.message.contains("not found"), "{}", row.message);
    let hint = row.hint.unwrap();
    assert!(hint.contains("security unlock-keychain") && !hint.contains("add-generic-password"), "{hint}");
}

/// The console stops a `doctor` at 25 s. Why: #3781.
#[test]
fn the_budget_leaves_the_rest_of_doctor_its_time() {
    assert!(KEYCHAIN_BUDGET <= Duration::from_secs(10), "{KEYCHAIN_BUDGET:?}");
}

/// Why: #3781.
#[test]
#[serial_test::serial]
fn an_item_two_endpoints_share_is_asked_about_once_and_never_read() {
    let fake = FakeSecurity::new("exit 0");
    let row = credentials_check(&resolved(&["one", "two", "one"]), LONG);
    assert_eq!((row.status, row.hint), (Status::Pass, None));
    assert_eq!(fake.calls(), ["find-generic-password -s one", "find-generic-password -s two"]);
}

/// Why: #3781.
#[test]
#[serial_test::serial]
fn only_the_not_found_status_reads_as_a_missing_item() {
    for (body, says, remedy) in [
        ("exit 44", "`one` not found on this machine", "add-generic-password"),
        ("exit 36", "could not be read (`security` exited with status 36)", "unlock-keychain"),
        ("kill -KILL $$", "could not be read (`security` was stopped by a signal)", "unlock-keychain"),
    ] {
        let _fake = FakeSecurity::new(body);
        let row = credentials_check(&resolved(&["one"]), LONG);
        assert_eq!(row.status, Status::Warn, "{body}");
        assert!(row.message.contains(says), "{body}: {}", row.message);
        let hint = row.hint.unwrap();
        assert_eq!(hint.contains("add-generic-password"), remedy == "add-generic-password", "{body}: {hint}");
        assert!(hint.contains(remedy), "{body}: {hint}");
        assert_eq!(hint.contains("| security -i`"), remedy == "add-generic-password", "a prompt would cut a long key: {hint}");
    }
}

/// Why: #3781.
#[test]
fn an_interrupted_look_is_not_a_timeout() {
    let (text, remedy) = presence_problem("one", KeychainPresence::Interrupted).unwrap();
    assert!(text.contains("was interrupted") && !text.contains("timed out"), "{text}");
    assert!(remedy.hint().contains("run `darkmux doctor` again"));
}

/// Why: #3781.
#[test]
#[serial_test::serial]
fn a_machine_with_no_keychain_is_told_to_name_a_variable() {
    let fake = FakeSecurity::new("exit 0");
    let empty = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("PATH", empty.path()) };
    let row = credentials_check(&resolved(&["one"]), LONG);
    drop(fake);
    assert_eq!(row.status, Status::Warn);
    assert!(row.message.contains("`one` cannot be on this machine, which has no Keychain"), "{}", row.message);
    let hint = row.hint.unwrap();
    assert!(hint.contains("endpoint.auth.key_env") && !hint.contains("unlock"), "{hint}");
}

/// Why: #3781.
#[test]
fn a_security_tool_that_cannot_start_is_not_a_missing_keychain() {
    assert_eq!(did_not_start(&std::io::ErrorKind::NotFound.into()), KeychainPresence::NoKeychain);
    assert!(matches!(did_not_start(&std::io::ErrorKind::PermissionDenied.into()), KeychainPresence::Unreadable(why) if why.contains("could not run")));
}
