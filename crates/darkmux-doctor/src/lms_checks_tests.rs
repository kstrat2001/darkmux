//! Pins the rows that read LM Studio's state against the profile registry, with the registry, `lms` and
//! free memory all faked: nothing here reaches LM Studio: #3198.

use super::*;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

const PROFILES: &str = r#"{
    "profiles": {
        "p": {"models": [{"id": "big", "n_ctx": 8192}, {"id": "helper", "n_ctx": 4096}, {"id": "extra", "n_ctx": 4096}]},
        "q": {"models": [{"id": "other", "n_ctx": 8192}]}
    },
    "default_profile": "p"
}"#;

/// `lms ps --json` prints `ps.json` and `lms ls --json` prints `ls.json`; a missing file fails that call.
struct Fakes {
    dir: tempfile::TempDir,
    platform: darkmux_platform::FakePlatform,
    saved: Vec<(&'static str, Option<OsString>)>,
}

fn exe(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// macOS scans a fresh executable on its first exec, for seconds on a loaded host: pay it here, outside every
/// bounded call. Writing over the file keeps it scanned: #2976, #3444.
fn warm(path: &Path) {
    exe(path, "#!/bin/sh\n: > \"$0.warm\"\n");
    let ran = std::process::Command::new(path).status().expect("warming the fake lms");
    assert!(ran.success(), "the warm-up no-op exits 0");
}

impl Fakes {
    fn new(profiles: Option<&str>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        warm(&bin.join("lms"));
        exe(
            &bin.join("lms"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in\n  ps) f=\"{d}/ps.json\" ;;\n  ls) f=\"{d}/ls.json\" ;;\n  *) exit 1 ;;\nesac\n[ -f \"$f\" ] || exit 1\ncat \"$f\"\n"
            ),
        );
        let registry: PathBuf = dir.path().join("profiles.json");
        if let Some(text) = profiles {
            std::fs::write(&registry, text).unwrap();
        }
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
        let vars: [(&'static str, OsString); 3] = [
            ("DARKMUX_PROFILES", registry.into_os_string()),
            ("DARKMUX_LMS_BIN", bin.join("lms").into_os_string()),
            ("PATH", path.into()),
        ];
        let saved = vars.iter().map(|(k, _)| (*k, std::env::var_os(k))).collect();
        // SAFETY: every test using `Fakes` is #[serial].
        unsafe {
            for (k, v) in &vars {
                std::env::set_var(k, v);
            }
        }
        Fakes { dir, platform: darkmux_platform::FakePlatform::default(), saved }
    }

    fn loaded(self, ps: &str) -> Self {
        std::fs::write(self.dir.path().join("ps.json"), ps).unwrap();
        self
    }

    fn catalog(self, ls: &str) -> Self {
        std::fs::write(self.dir.path().join("ls.json"), ls).unwrap();
        self
    }

    /// In GiB, as the platform reports it.
    fn free_gb(mut self, free_gb: u64) -> Self {
        self.platform.reclaimable_memory_bytes = Some(free_gb * 1024 * 1024 * 1024);
        self
    }

    fn projection(&self) -> Check {
        check_ram_headroom_load_projection(&self.platform)
    }
}

impl Drop for Fakes {
    fn drop(&mut self) {
        // SAFETY: every test using `Fakes` is #[serial].
        unsafe {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn row(identifier: &str, model: &str) -> String {
    row_at(identifier, model, 8192)
}

fn row_at(identifier: &str, model: &str, context: u64) -> String {
    format!(r#"{{"identifier":"{identifier}","modelKey":"{model}","status":"idle","contextLength":{context}}}"#)
}

fn ps(rows: &[(&str, &str)]) -> String {
    format!("[{}]", rows.iter().map(|(i, m)| row(i, m)).collect::<Vec<_>>().join(","))
}


#[serial_test::serial]
#[test]
fn profile_match_warns_when_the_registry_does_not_load() {
    let _f = Fakes::new(None).loaded(&ps(&[("big", "big")]));
    let c = check_profile_loaded_match();
    assert_eq!((c.name.as_str(), c.status), ("profile match", Status::Warn));
    assert!(c.message.contains("the profile registry did not load"), "{}", c.message);
}

#[serial_test::serial]
#[test]
fn profile_match_warns_when_lms_cannot_list_loads() {
    let _f = Fakes::new(Some(PROFILES));
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.message, "could not enumerate loaded models");
}

#[serial_test::serial]
#[test]
fn profile_match_warns_when_nothing_is_loaded() {
    let _f = Fakes::new(Some(PROFILES)).loaded("[]");
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Warn);
    assert_eq!(c.message, "no models loaded — nothing to match against");
}

#[serial_test::serial]
#[test]
fn profile_match_passes_naming_every_profile_whose_default_model_is_loaded() {
    let _f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("darkmux:big", "big"), ("darkmux:other", "other")]));
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Pass, "{}", c.message);
    assert_eq!(c.message, "loaded state matches profile(s): p, q");
    assert!(c.hint.is_none());
}

/// Contract 4.
#[serial_test::serial]
#[test]
fn profile_match_never_counts_a_user_copy_or_an_undersized_instance() {
    let user = Fakes::new(Some(PROFILES)).loaded(&format!("[{}]", row_at("big", "big", 8192)));
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Warn, "a user copy is never dispatched to: {}", c.message);
    assert!(c.message.contains("`big`") && c.message.contains("never uses"), "{}", c.message);
    assert!(c.hint.as_deref().is_some_and(|h| h.contains("--identifier darkmux:big")), "{:?}", c.hint);
    drop(user);
    let small = Fakes::new(Some(PROFILES)).loaded(&format!("[{}]", row_at("darkmux:big", "big", 4096)));
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Warn, "an undersized instance is reloaded: {}", c.message);
    assert!(c.message.contains("4096") && c.message.contains("8192"), "{}", c.message);
    let hint = c.hint.unwrap_or_default();
    assert!(hint.contains("`lms unload darkmux:big`, then `lms load big --context-length 8192 --identifier darkmux:big`"), "{hint}");
    drop(small);
    let _big = Fakes::new(Some(PROFILES)).loaded(&format!("[{}]", row_at("darkmux:big", "big", 16384)));
    let c = check_profile_loaded_match();
    assert_eq!((c.status, c.message.as_str()), (Status::Pass, "loaded state matches profile(s): p"));
}

#[serial_test::serial]
#[test]
fn profile_match_warns_when_only_a_non_default_model_is_loaded() {
    let _f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("darkmux:helper", "helper")]));
    let c = check_profile_loaded_match();
    assert_eq!(c.status, Status::Warn, "a profile matches on its default model only: {}", c.message);
    assert_eq!(c.message, "loaded models don't match any profile");
    assert!(c.hint.as_deref().is_some_and(|h| h.contains("primary model id matches")), "{:?}", c.hint);
}


const PROJECTION: &str = "RAM headroom (load projection)";

fn skipped(c: &Check) -> &str {
    assert_eq!((c.name.as_str(), c.status), (PROJECTION, Status::Pass), "{}", c.message);
    c.message.strip_prefix("(skipped: ").and_then(|m| m.strip_suffix(')')).unwrap_or_else(|| panic!("not a skip: {}", c.message))
}

#[serial_test::serial]
#[test]
fn projection_skips_when_the_registry_does_not_load() {
    let f = Fakes::new(None).loaded(&ps(&[("big", "big")])).free_gb(64);
    let c = f.projection();
    assert!(skipped(&c).starts_with("the profile registry did not load"), "{}", c.message);
}

#[serial_test::serial]
#[test]
fn projection_skips_when_lms_cannot_list_loads() {
    let f = Fakes::new(Some(PROFILES)).free_gb(64);
    assert_eq!(skipped(&f.projection()), "could not query lms");
}

#[serial_test::serial]
#[test]
fn projection_skips_when_nothing_is_loaded() {
    let f = Fakes::new(Some(PROFILES)).loaded("[]").free_gb(64);
    assert_eq!(skipped(&f.projection()), "no models loaded — nothing to project against");
}

#[serial_test::serial]
#[test]
fn projection_skips_when_no_profile_matches() {
    let f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("someone-elses", "someone-elses")])).free_gb(64);
    assert_eq!(skipped(&f.projection()), "no profile matches loaded state");
}

#[serial_test::serial]
#[test]
fn projection_passes_when_the_active_profile_is_fully_resident_as_darkmuxs_own_instances() {
    let f = Fakes::new(Some(PROFILES))
        .loaded(&ps(&[("darkmux:big", "big"), ("darkmux:helper", "helper"), ("darkmux:extra", "extra")]))
        .free_gb(64);
    let c = f.projection();
    assert_eq!(c.status, Status::Pass, "{}", c.message);
    assert_eq!(c.message, "active profile `p` fully resident");
}

/// Contract 4: a dispatch loads darkmux's own copy beside the user's, so it is still to load.
#[serial_test::serial]
#[test]
fn projection_counts_a_user_copy_as_still_to_load() {
    let f = Fakes::new(Some(PROFILES))
        .loaded(&ps(&[("darkmux:big", "big"), ("helper", "helper"), ("my-extra", "extra")]))
        .free_gb(64);
    let c = f.projection();
    assert!(c.message.contains("(helper (size unknown), extra (size unknown))"), "{}", c.message);
    drop(f);
    let f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("big", "big")])).free_gb(64);
    assert_eq!(skipped(&f.projection()), "no profile matches loaded state");
}

#[serial_test::serial]
#[test]
fn projection_counts_each_unloaded_model_by_its_catalog_size_or_says_unknown() {
    let f = Fakes::new(Some(PROFILES))
        .loaded(&ps(&[("darkmux:big", "big")]))
        .catalog(r#"[{"modelKey":"helper","type":"llm","sizeBytes":5000000000}]"#)
        .free_gb(64);
    let c = f.projection();
    // `extra` has no size, so ~5.0 GB is a lower bound: #3780.
    assert_eq!(c.status, Status::Warn, "{}", c.message);
    assert!(c.message.contains("loading rest of profile `p` would consume ~5.0 GB (helper ~5.0 GB, extra (size unknown))"), "{}", c.message);
    assert!(c.message.contains("could not size 1 model"), "{}", c.message);
}

#[serial_test::serial]
#[test]
fn projection_reports_every_size_unknown_when_the_catalog_fails() {
    let f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("darkmux:big", "big")])).free_gb(64);
    let c = f.projection();
    // A failed catalog is a partial picture, not a missing row, and a ~0.0 GB projection that sized nothing
    // never passes: #3780.
    assert_eq!(c.status, Status::Warn, "{}", c.message);
    assert!(c.message.contains("~0.0 GB (helper (size unknown), extra (size unknown))"), "{}", c.message);
    assert!(c.message.contains("could not size 2 models"), "{}", c.message);
}

#[serial_test::serial]
#[test]
fn projection_fails_when_the_rest_of_the_profile_would_not_fit() {
    let f = Fakes::new(Some(PROFILES))
        .loaded(&ps(&[("darkmux:big", "big")]))
        .catalog(r#"[{"modelKey":"helper","type":"llm","sizeBytes":40000000000}]"#)
        .free_gb(16);
    let c = f.projection();
    assert_eq!(c.status, Status::Fail, "{}", c.message);
    assert!(c.message.ends_with("— load would swap or OOM"), "{}", c.message);
}

fn row_holding(identifier: &str, model: &str, context: u64, size_bytes: u64) -> String {
    format!(
        r#"{{"identifier":"{identifier}","modelKey":"{model}","status":"idle","contextLength":{context},"sizeBytes":{size_bytes}}}"#
    )
}

/// A dispatch unloads the undersized instance first, so its memory comes back before the new load.
#[serial_test::serial]
#[test]
fn projection_credits_an_undersized_instance_with_the_memory_its_reload_frees() {
    let tight = |held: u64| {
        Fakes::new(Some(PROFILES))
            .loaded(&format!(
                "[{},{}]",
                row_holding("darkmux:big", "big", 8192, 1_000_000_000),
                row_holding("darkmux:helper", "helper", 2048, held)
            ))
            .catalog(r#"[{"modelKey":"helper","type":"llm","sizeBytes":40000000000}]"#)
            .free_gb(16)
    };
    let f = tight(40_000_000_000);
    let c = f.projection();
    assert_ne!(c.status, Status::Fail, "the reload frees what the instance holds: {}", c.message);
    assert!(c.message.contains("reloads `darkmux:helper`, freeing ~40.0 GB"), "{}", c.message);
    drop(f);
    let f = tight(4_000_000_000);
    let c = f.projection();
    assert_eq!(c.status, Status::Fail, "a reload that is too big still fails: {}", c.message);
}

#[serial_test::serial]
#[test]
fn projection_skips_when_free_memory_cannot_be_read() {
    let f = Fakes::new(Some(PROFILES)).loaded(&ps(&[("darkmux:big", "big")]));
    assert_eq!(skipped(&f.projection()), "could not read reclaimable memory on this machine");
}


/// A first exec inside the ledger's 5 s bound read as "residents unknown", so the row passed: #3444.
#[serial_test::serial]
#[test]
fn the_fake_lms_has_run_once_before_a_test_reads_through_it() {
    let f = Fakes::new(None);
    assert!(f.dir.path().join("bin").join("lms.warm").exists(), "the first exec is left to the bounded call under test");
}

/// Why: #316.
#[serial_test::serial]
#[test]
fn unpriceable_residents_names_a_resident_the_ledger_cannot_price() {
    let _f = Fakes::new(None).loaded(&ps(&[("darkmux:zz-unpriceable", "zz-unpriceable")]));
    let c = check_unpriceable_residents();
    assert_eq!((c.name.as_str(), c.status), ("resident pricing", Status::Warn));
    assert!(c.message.contains("1 resident model(s) genuinely unpriceable") && c.message.contains("zz-unpriceable"), "{}", c.message);
}
