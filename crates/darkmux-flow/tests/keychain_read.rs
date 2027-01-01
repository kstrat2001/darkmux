//! Keychain reads, against the real `security` with a throwaway keychain file, and against a stand-in that never
//! answers. The login keychain is never touched. Why: #4026, #4022.
#![cfg(unix)]

use darkmux_flow::hooks::{summarize_configured_rules, HookSink, StallReason};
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
const COMMAND_URL: &str = "DARKMUX_TEST_4022_COMMAND_URL";

fn keychain_rule(url: &str) -> HookRule {
    serde_json::from_value(serde_json::json!({
        "match": {"action": "*"},
        "http": url,
        "signing_secret_keychain_item": "darkmux-stand-in",
        "headers": {"X-Key": {"keychain_item": "darkmux-stand-in-2"}},
    }))
    .unwrap()
}

/// Not a check of its own: the short command the next tests run, which ends without dropping its sink, as
/// `darkmux` does. Why: #4022.
#[test]
fn short_command() {
    let (Some(dir), Ok(url)) = (std::env::var_os(COMMAND_DIR).map(PathBuf::from), std::env::var(COMMAND_URL)) else { return };
    let started = Instant::now();
    let sink = HookSink::new(&[keychain_rule(&url)], dir.join("hooks"), Arc::new(LocalFileSink)).unwrap();
    let run = RunId::standalone("s-4022").unwrap();
    let session = SessionId::adhoc(run, "coder", "n");
    let note = FlowRecord::for_session(&session, Level::Info, Category::Work, Stage::Dispatch, FlowAction::OperatorNote, "h");
    for _ in 0..std::env::var("DARKMUX_TEST_4022_RECORDS").unwrap().parse().unwrap() {
        record_via(&sink, &note).unwrap();
    }
    std::fs::write(dir.join("took_ms"), started.elapsed().as_millis().to_string()).unwrap();
    std::process::exit(0);
}

fn run_short_command(dir: &Path, url: &str, records: usize, security: &str) {
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["short_command", "--exact", "--test-threads=1"])
        .env("PATH", path_with_security(dir, security))
        .env("USER", "nobody")
        .env(COMMAND_DIR, dir)
        .env(COMMAND_URL, url)
        .env("DARKMUX_TEST_4022_RECORDS", records.to_string())
        .env("DARKMUX_FLOWS_DIR", dir.join("flows"))
        .env("DARKMUX_HOME", dir.join("state"))
        .status()
        .unwrap();
    assert!(ended.success());
}

/// Each request's head, as a receiver that answers 200 sees it.
fn start_receiver() -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/events", listener.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().map_while(Result::ok) {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            while reader.read_line(&mut head).unwrap() > 2 {}
            let head = head.to_lowercase();
            let length = head.split("content-length: ").nth(1).and_then(|l| l.lines().next()).unwrap().parse().unwrap();
            reader.read_exact(&mut vec![0; length]).unwrap();
            (&stream).write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            let _ = tx.send(head);
        }
    });
    (url, rx)
}

/// A host so busy that the reads outlast the command's half second keeps the record instead. Why: #4022.
#[test]
fn a_short_command_delivers_its_record_when_the_keychain_answers_soon() {
    if !Path::new(SECURITY).exists() {
        return;
    }
    let (url, requests) = start_receiver();
    for run in 1..=5 {
        let dir = tempfile::tempdir().unwrap();
        run_short_command(dir.path(), &url, 1, "sleep 0.03; echo 'password: \"k\"' >&2");
        let rule = || summarize_configured_rules(&[keychain_rule(&url)], &dir.path().join("hooks")).remove(0);
        let Ok(head) = requests.recv_timeout(Duration::from_secs(5)) else {
            let took: u64 = std::fs::read_to_string(dir.path().join("took_ms")).unwrap().parse().unwrap();
            assert!(took >= 500, "run {run} delivered nothing and ended after {took} ms");
            assert_eq!(rule().undelivered, 1, "run {run}");
            continue;
        };
        assert!(head.contains("x-key: k\r\n") && head.contains("x-darkmux-signature"), "{head}");
        let rule = rule();
        assert_eq!((rule.undelivered, rule.last_error, rule.last_delivery_ts.is_some()), (0, None, true), "run {run}");
    }
}

#[test]
fn a_keychain_that_never_answers_delays_a_command_once_loses_no_record_and_leaves_no_process() {
    let dir = tempfile::tempdir().unwrap();
    let asked = dir.path().join("asked");
    let never = format!("echo $$ > '{0}.tmp' && mv '{0}.tmp' '{0}'\nexec sleep 60", asked.display());
    let url = "http://127.0.0.1:9/events";
    run_short_command(dir.path(), url, 25, &never);

    let took: u64 = std::fs::read_to_string(dir.path().join("took_ms")).unwrap().parse().unwrap();
    assert!(took < 10_000, "25 records were written {took} ms after the rules loaded");
    let rule = summarize_configured_rules(&[keychain_rule(url)], &dir.path().join("hooks")).remove(0);
    assert_eq!(rule.undelivered, 25);

    let Ok(pid) = std::fs::read_to_string(&asked) else {
        assert!(!Path::new(SECURITY).exists(), "a rule with a record to send asks the Keychain");
        return;
    };
    assert_eq!(rule.stall, Some(StallReason::SigningSecretUnreadable), "the status says why nothing was sent");
    let why = rule.last_error.unwrap_or_default();
    assert!(why.contains("`darkmux-stand-in` has not answered"), "{why}");
    let alive = || Command::new("kill").args(["-0", pid.trim()]).output().unwrap().status.success();
    let started = Instant::now();
    while alive() && started.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!alive(), "`security` outlived the command that started it");
}

/// Not a check of its own: what the next test runs. Why: #4026.
#[test]
fn a_command_that_wants_the_redis_password() {
    if std::env::var_os("DARKMUX_TEST_4026_READ").is_some() {
        assert!(!darkmux_flow::redis_keychain_password_present());
    }
}

#[test]
fn a_secret_that_is_not_text_is_named_and_not_used() {
    if !Path::new(SECURITY).exists() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (wrote, warned) in [(r#"password: 0x73FF  "s\\377""#, true), ("password: ", false)] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["a_command_that_wants_the_redis_password", "--exact", "--nocapture"])
            .env("PATH", path_with_security(dir.path(), &format!("echo '{wrote}' >&2")))
            .env("USER", "nobody")
            .env("DARKMUX_TEST_4026_READ", "1")
            .env("DARKMUX_HOME", dir.path().join("state"))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{said}");
        let warning = "WARNING: Keychain item `darkmux-redis` holds bytes that are not UTF-8 text";
        assert_eq!(said.contains(warning), warned, "{wrote}: {said}");
    }
}
