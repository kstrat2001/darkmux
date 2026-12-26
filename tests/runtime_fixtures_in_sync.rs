//! A scoped mutation run copies only `runtime/`, so the runtime vendors these fixtures. Why: #2544.
//! Known gap: a fixture emptied on both sides still passes. Why: #3953.
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::Path;

const KNOWN_VENDORED_FIXTURES: &[&str] = &["create_mod_wire.json", "finding_key_cases.json"];

/// By name, never by count: two unrelated matching pairs would satisfy a count. Why: #2602.
fn check_known_fixtures_present(checked: &[OsString]) -> Result<(), String> {
    for name in KNOWN_VENDORED_FIXTURES {
        if !checked.iter().any(|c| c.as_os_str() == OsStr::new(name)) {
            return Err(format!(
                "expected {name} among the vendored wire fixtures actually found under \
                 runtime/tests/fixtures/; found {checked:?} — did the vendored copy get \
                 renamed or removed, or did tests/fixtures/ itself move?"
            ));
        }
    }
    Ok(())
}

#[test]
fn runtime_vendored_wire_fixtures_match_the_canonical_copies() {
    let canonical_dir = Path::new("tests/fixtures");
    let vendored_dir = Path::new("runtime/tests/fixtures");
    let entries = fs::read_dir(vendored_dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", vendored_dir.display()));

    let mut checked = Vec::new();
    for entry in entries {
        let entry =
            entry.unwrap_or_else(|e| panic!("read_dir entry in {}: {e}", vendored_dir.display()));
        let vendored = entry.path();
        if !vendored.is_file() {
            continue; // subdirectories (cycle-traces/, promoter-emissions/, ...) aren't vendored copies
        }
        let name = entry.file_name();
        let canonical = canonical_dir.join(&name);
        if !canonical.is_file() {
            continue; // not vendored from the repo root (README.md, compactor_*, ...)
        }
        let canonical_text = fs::read_to_string(&canonical)
            .unwrap_or_else(|e| panic!("read {}: {e}", canonical.display()));
        let vendored_text = fs::read_to_string(&vendored)
            .unwrap_or_else(|e| panic!("read {}: {e}", vendored.display()));
        assert_eq!(
            canonical_text, vendored_text,
            "{} has drifted from {} — runtime/'s copy is vendored (#2544) because \
             cargo-mutants' `--manifest-path runtime/Cargo.toml` copy scope cannot \
             reach the repo-root original; regenerate the vendored copy from the \
             canonical one, don't hand-edit either into agreement",
            vendored.display(),
            canonical.display(),
        );
        checked.push(name);
    }

    if let Err(msg) = check_known_fixtures_present(&checked) {
        panic!("{msg}");
    }
}

#[test]
fn known_fixture_check_rejects_two_unrelated_same_named_matches() {
    let checked = vec![
        OsString::from("unrelated_a.json"),
        OsString::from("unrelated_b.json"),
    ];
    assert!(
        check_known_fixtures_present(&checked).is_err(),
        "a checked list missing both real vendored fixtures must be rejected, \
         even though it has >= 2 entries from unrelated same-named files"
    );
}

#[test]
fn known_fixture_check_rejects_one_of_the_two_missing() {
    let checked = vec![
        OsString::from(KNOWN_VENDORED_FIXTURES[0]),
        OsString::from("unrelated.json"),
    ];
    assert!(check_known_fixtures_present(&checked).is_err());
}

#[test]
fn known_fixture_check_accepts_the_real_pair() {
    let checked = vec![
        OsString::from(KNOWN_VENDORED_FIXTURES[0]),
        OsString::from(KNOWN_VENDORED_FIXTURES[1]),
    ];
    assert!(check_known_fixtures_present(&checked).is_ok());
}

fn reads_fixtures(dir: &Path) -> bool {
    fs::read_dir(dir).unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display())).flatten().any(|e| {
        let path = e.path();
        match path.is_dir() {
            true => e.file_name() != "node_modules" && reads_fixtures(&path),
            false => fs::read_to_string(&path).is_ok_and(|t| t.contains("tests/fixtures/") || t.contains("'fixtures'")),
        }
    })
}

/// A job skipped by its path filter reports green, so its filter names every fixture it reads. Why: #3802.
#[test]
fn a_path_filtered_viewer_job_runs_when_a_fixture_it_reads_changes() {
    let ci = fs::read_to_string(".github/workflows/ci.yml").expect("ci.yml");
    for (filter, reader) in [("viewer", "tests/e2e"), ("ui", "ui/src")] {
        assert!(reads_fixtures(Path::new(reader)), "{reader} reads no fixture: drop it from this test");
        let head = format!("            {filter}:\n");
        let (_, rest) = ci.split_once(&head).unwrap_or_else(|| panic!("no `{filter}` filter in ci.yml"));
        let paths = rest.split("\n\n").next().unwrap_or_default();
        assert!(paths.contains("tests/fixtures/**"), "the `{filter}` filter omits tests/fixtures/**:\n{paths}");
    }
}
