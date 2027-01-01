//! Keychain reads, against the real `security` with a throwaway keychain file, and against a stand-in that never
//! answers. The login keychain is never touched. Why: #4026, #4022.
#![cfg(unix)]

use darkmux_flow::hooks::HookSink;
use darkmux_flow::{
    read_keychain_bounded, record_via, Category, FlowAction, FlowRecord, KeychainRead, Level, LocalFileSink, Stage,
};
use darkmux_types::config::HookRule;
use darkmux_types::session_id::{RunId, SessionId};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

const SECURITY: &str = "/usr/bin/security";

fn security(args: &[&OsStr]) {
    let out = Command::new(SECURITY).args(args).output().unwrap();
    assert!(out.status.success(), "security {:?}: {}", args[0], String::from_utf8_lossy(&out.stderr));
}

struct ThrowawayKeychain(PathBuf);

impl ThrowawayKeychain {
    fn create(dir: &Path) -> Self {
        let file = dir.join("throwaway.keychain-db");
        for verb in ["create-keychain", "unlock-keychain"] {
            security(&[verb.as_ref(), "-p".as_ref(), "pw".as_ref(), file.as_ref()]);
        }
        Self(file)
    }

    fn store(&self, item: &str, value: &[u8]) {
        let value = OsStr::from_bytes(value);
        security(&["add-generic-password", "-a", "probe", "-s", item, "-w"].map(OsStr::new).into_iter().chain([value, self.0.as_ref()]).collect::<Vec<_>>());
    }
}

impl Drop for ThrowawayKeychain {
    fn drop(&mut self) {
        let _ = Command::new(SECURITY).arg("delete-keychain").arg(&self.0).output();
    }
}

/// Every `security` started from a process with this `PATH` is `script`.
fn path_with_security(dir: &Path, script: &str) -> String {
    let stand_in = dir.join("security");
    std::fs::write(&stand_in, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
    format!("{}:{}", dir.display(), std::env::var("PATH").unwrap())
}

#[test]
fn a_stored_secret_arrives_exactly_as_it_was_stored() {
    darkmux_types::run_in_own_process!();
    if !Path::new(SECURITY).exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("HOME", dir.path()) };
    let keychain = ThrowawayKeychain::create(dir.path());
    let path = path_with_security(dir.path(), &format!("exec {SECURITY} \"$@\" '{}'", keychain.0.display()));
    unsafe { std::env::set_var("PATH", path) };
    let long = "0123456789abcdef".repeat(40);
    for (n, value) in [
        "plain-key_1",
        "42656172657220636166c3a9",
        "0x4265",
        "Bearer caf\u{e9}",
        "two\nlines",
        "ends in a line break\n",
        "a\tb",
        r#"qu"ote\d""#,
        " spaces ",
        "password: \"x\"",
        "",
        long.as_str(),
    ]
    .iter()
    .enumerate()
    {
        let item = format!("darkmux-throwaway-{n}");
        keychain.store(&item, value.as_bytes());
        match read_keychain_bounded(&item, Some("probe"), Duration::from_secs(15)) {
            KeychainRead::Found(read) => assert_eq!(&read, value),
            other => panic!("{value:?}: {other:?}"),
        }
    }
    let absent = read_keychain_bounded("darkmux-throwaway-none", None, Duration::from_secs(15));
    assert!(matches!(absent, KeychainRead::Absent), "{absent:?}");
}

const COMMAND_DIR: &str = "DARKMUX_TEST_4022_COMMAND_DIR";

/// Not a check of its own: the short command the next test runs, which ends without dropping its sink, as
/// `darkmux` does. Why: #4022.
#[test]
fn short_command() {
    let Some(dir) = std::env::var_os(COMMAND_DIR).map(PathBuf::from) else { return };
    let rule: HookRule = serde_json::from_value(serde_json::json!({
        "match": {"action": "*"},
        "http": "http://127.0.0.1:9/events",
        "signing_secret_keychain_item": "darkmux-stand-in",
        "headers": {"X-Key": {"keychain_item": "darkmux-stand-in-2"}},
    }))
    .unwrap();
    let started = Instant::now();
    let sink = HookSink::new(&[rule], dir.join("hooks"), Arc::new(LocalFileSink)).unwrap();
    let run = RunId::standalone("s-4022").unwrap();
    let session = SessionId::adhoc(run, "coder", "n");
    let note = FlowRecord::for_session(&session, Level::Info, Category::Work, Stage::Dispatch, FlowAction::OperatorNote, "h");
    record_via(&sink, &note).unwrap();
    std::fs::write(dir.join("took_ms"), started.elapsed().as_millis().to_string()).unwrap();
    while !dir.join("asked").exists() && Path::new(SECURITY).exists() && started.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(10));
    }
    std::process::exit(0);
}

#[test]
fn a_keychain_that_never_answers_delays_no_command_loses_no_record_and_leaves_no_process() {
    let dir = tempfile::tempdir().unwrap();
    let asked = dir.path().join("asked");
    let path = path_with_security(dir.path(), &format!("echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}'\nexec sleep 60", asked.display()));
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["short_command", "--exact", "--test-threads=1"])
        .env("PATH", path)
        .env("USER", "nobody")
        .env(COMMAND_DIR, dir.path())
        .status()
        .unwrap();
    assert!(ended.success());

    let took: u64 = std::fs::read_to_string(dir.path().join("took_ms")).unwrap().parse().unwrap();
    assert!(took < 10_000, "a record was written {took} ms after the rules loaded");
    let outbox = std::fs::read_dir(dir.path().join("hooks")).unwrap().map(|e| e.unwrap().path());
    let outbox: Vec<PathBuf> = outbox.filter(|p| p.to_string_lossy().ends_with(".outbox.jsonl")).collect();
    assert_eq!(std::fs::read_to_string(&outbox[0]).unwrap().lines().count(), 1);

    let Ok(pid) = std::fs::read_to_string(&asked) else {
        assert!(!Path::new(SECURITY).exists(), "a rule with a record to send asks the Keychain");
        return;
    };
    let alive = || Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success();
    let started = Instant::now();
    while alive() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(), "`security` outlived the command that started it");
}
