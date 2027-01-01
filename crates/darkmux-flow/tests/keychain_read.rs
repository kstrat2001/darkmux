//! A Keychain read against the real `security` and a throwaway keychain file; the login keychain is never
//! touched, and a host with no such tool has nothing to run. Why: #4026.
#![cfg(unix)]

use darkmux_flow::{read_keychain_bounded, KeychainRead};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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

/// Every `security` this process runs then looks in the throwaway keychain alone.
fn put_first_on_path(dir: &Path, keychain: &ThrowawayKeychain) {
    let shim = dir.join("security");
    std::fs::write(&shim, format!("#!/bin/sh\nexec {SECURITY} \"$@\" '{}'\n", keychain.0.display())).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    unsafe { std::env::set_var("PATH", format!("{}:{path}", dir.display())) };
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
    put_first_on_path(dir.path(), &keychain);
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
