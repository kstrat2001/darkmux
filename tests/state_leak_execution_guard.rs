//! A source scan can pass with no isolation behind it; this counts the files each unit writes. Why: #2717.
//! The audit sink is off here, so a leak into it is not caught. Why: #2730.

use darkmux_types::test_isolation::StateLeakSentinel;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Unit {
    IntegrationTarget(String),
    PackageLib(String),
    /// The root package has no library: `--lib` runs nothing, and an empty census reads as clean. Why: #2733.
    PackageBins(String),
    /// A member's own `tests/*.rs`, which `--lib` neither builds nor runs. Why: #2736.
    PackageTest(String, String),
}

impl Unit {
    fn label(&self) -> String {
        match self {
            Unit::IntegrationTarget(t) => {
                let features = required_features_of(t);
                if features.is_empty() {
                    format!("test --test {t}")
                } else {
                    format!("test --test {t} --features {}", features.join(","))
                }
            }
            Unit::PackageLib(p) => format!("test -p {p} --lib"),
            Unit::PackageBins(p) => format!("test -p {p} --bins"),
            Unit::PackageTest(p, t) => format!("test -p {p} --test {t}"),
        }
    }

    fn cargo_args(&self) -> Vec<String> {
        match self {
            Unit::IntegrationTarget(t) => {
                let mut args = vec!["test".into(), "--test".into(), t.clone()];
                // Without a target's `required-features`, cargo exits 101 and no test binary runs.
                let features = required_features_of(t);
                if !features.is_empty() {
                    args.push("--features".into());
                    args.push(features.join(","));
                }
                args.extend(["--".into(), "--test-threads=4".into()]);
                args
            }
            Unit::PackageLib(p) => vec![
                "test".into(),
                "-p".into(),
                p.clone(),
                "--lib".into(),
                "--".into(),
                "--test-threads=4".into(),
            ],
            Unit::PackageBins(p) => vec![
                "test".into(),
                "-p".into(),
                p.clone(),
                "--bins".into(),
                "--".into(),
                "--test-threads=4".into(),
            ],
            Unit::PackageTest(p, t) => vec![
                "test".into(),
                "-p".into(),
                p.clone(),
                "--test".into(),
                t.clone(),
                "--".into(),
                "--test-threads=4".into(),
            ],
        }
    }
}

/// Read from the manifest, since a hardcoded list rots silently; whole blocks, so key order does not matter.
fn required_features(manifest: &str, target: &str) -> Vec<String> {
    let mut in_test = false;
    let (mut name, mut features): (Option<String>, Vec<String>) = (None, Vec::new());
    // `None` marks the end of the manifest: it closes the last block.
    for line in manifest.lines().map(Some).chain(std::iter::once(None)) {
        let trimmed = line.map(str::trim);
        if trimmed.is_none_or(|l| l.starts_with('[')) {
            if in_test && name.as_deref() == Some(target) {
                return features;
            }
            in_test = trimmed == Some("[[test]]");
            (name, features) = (None, Vec::new());
            continue;
        }
        if !in_test {
            continue;
        }
        let Some((key, value)) = trimmed.and_then(|l| l.split_once('=')) else { continue };
        match key.trim() {
            "name" => name = Some(value.trim().trim_matches('"').to_string()),
            "required-features" => {
                features = value
                    .split_once('[')
                    .and_then(|(_, rest)| rest.split_once(']'))
                    .map(|(inside, _)| inside)
                    .unwrap_or_default()
                    .split(',')
                    .map(|f| f.trim().trim_matches('"').to_string())
                    .filter(|f| !f.is_empty())
                    .collect();
            }
            _ => {}
        }
    }
    Vec::new()
}

fn required_features_of(target: &str) -> Vec<String> {
    let manifest = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .unwrap_or_else(|e| panic!("reading Cargo.toml: {e}"));
    required_features(&manifest, target)
}

/// Never a hardcoded list: one goes blind to new targets silently. Why: #2717.
fn enumerate_units() -> Vec<Unit> {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut units = Vec::new();

    // Subdirectories are modules of these targets, not targets.
    let entries = std::fs::read_dir(manifest_dir.join("tests"))
        .unwrap_or_else(|e| panic!("reading tests/: {e}"));
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|e| e == "rs") {
            continue;
        }
        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            units.push(Unit::IntegrationTarget(stem.to_string()));
        }
    }

    // Unit-test targets count too: an in-process write needs no spawn. Why: #2718.
    let root_manifest = std::fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .unwrap_or_else(|e| panic!("reading Cargo.toml: {e}"));
    // Sliced between the brackets, so a one-line and a multi-line array both work.
    let members = root_manifest
        .split_once("members")
        .and_then(|(_, rest)| rest.split_once('['))
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(inside, _)| inside.to_string())
        .unwrap_or_default();
    for raw in members.split(',') {
        let path = raw.trim().trim_matches('"').trim();
        if path.is_empty() || path == "." {
            continue;
        }
        let member_dir = manifest_dir.join(path);

        // The package's own name, never the directory's: the two may differ. Why: #2736.
        let member_manifest = std::fs::read_to_string(member_dir.join("Cargo.toml")).ok();
        let pkg_name = member_manifest
            .as_deref()
            .and_then(|m| {
                m.lines().find_map(|l| {
                    let (key, value) = l.split_once('=')?;
                    (key.trim() == "name").then(|| value.trim().trim_matches('"').to_string())
                })
            })
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| path.rsplit('/').next().unwrap_or("").to_string());
        if pkg_name.is_empty() {
            continue;
        }

        // A bin-only member needs `--bins`; a library with `test = false` has no unit tests to run.
        // Why: #2736, #3112.
        if member_manifest.as_deref().is_some_and(lib_tests_off) {
            // Nothing to census for the library; its `tests/` still are.
        } else if member_dir.join("src/lib.rs").exists() {
            units.push(Unit::PackageLib(pkg_name.clone()));
        } else {
            units.push(Unit::PackageBins(pkg_name.clone()));
        }

        if let Ok(entries) = std::fs::read_dir(member_dir.join("tests")) {
            for entry in entries.flatten() {
                let test_path = entry.path();
                if !test_path.extension().is_some_and(|e| e == "rs") {
                    continue;
                }
                if let Some(stem) = test_path.file_stem().and_then(|s| s.to_str()) {
                    units.push(Unit::PackageTest(pkg_name.clone(), stem.to_string()));
                }
            }
        }
    }
    // `members` names the root package as ".", which the loop above skips.
    units.push(Unit::PackageBins("darkmux".to_string()));

    units.sort();
    units.dedup();
    units
}

fn lib_tests_off(manifest: &str) -> bool {
    let mut in_lib = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_lib = line == "[lib]";
            continue;
        }
        if in_lib {
            if let Some((key, value)) = line.split_once('=') {
                if key.trim() == "test" && value.split('#').next().unwrap_or("").trim() == "false" {
                    return true;
                }
            }
        }
    }
    false
}

/// A measured file cap per unit that still leaks, and why. An entry fails once its unit is clean or over the cap,
/// so none outlives its leak. Why: #2732.
const KNOWN_UNISOLATED_UNITS: &[(&str, usize, &str)] = &[];

/// Why: #3112.
#[test]
fn a_library_with_its_tests_off_gets_no_unit() {
    let units = enumerate_units();
    let linked = units
        .iter()
        .filter(|u| matches!(u, Unit::PackageLib(p) | Unit::PackageBins(p) if p == "darkmux-runtime-linked"))
        .count();
    assert_eq!(linked, 0, "{units:?}");
    assert!(lib_tests_off("[package]\nname = \"x\"\n[lib]\npath = \"a.rs\"\ntest = false # theirs\n"));
    assert!(!lib_tests_off("[lib]\ntest = true\n[dev-dependencies]\ntest = false\n"));
    assert!(!lib_tests_off("[package]\ntest = false\n"));
}

/// An enumeration that found nothing would let the gated check pass while measuring nothing. Why: #2717.
#[test]
fn every_test_unit_the_leak_check_would_run_is_enumerated_from_disk() {
    let units = enumerate_units();

    let targets: Vec<&String> = units
        .iter()
        .filter_map(|u| match u {
            Unit::IntegrationTarget(t) => Some(t),
            _ => None,
        })
        .collect();
    let packages: Vec<&String> = units
        .iter()
        .filter_map(|u| match u {
            Unit::PackageLib(p) | Unit::PackageBins(p) => Some(p),
            _ => None,
        })
        .collect();
    let package_tests: Vec<(&String, &String)> = units
        .iter()
        .filter_map(|u| match u {
            Unit::PackageTest(p, t) => Some((p, t)),
            _ => None,
        })
        .collect();

    for (label, _, _) in KNOWN_UNISOLATED_UNITS {
        assert!(
            units.iter().any(|u| u.label() == *label),
            "KNOWN_UNISOLATED_UNITS names `{label}`, which is not a unit this check runs. \
             A stale exemption is an exemption nobody re-measures."
        );
    }

    assert!(
        targets.len() >= 10,
        "only {} integration target(s) enumerated; this check is looking at an empty or \
         wrong tree and its green proves nothing: {targets:?}",
        targets.len()
    );
    assert!(
        packages.len() >= 8,
        "only {} workspace package(s) scraped from Cargo.toml's `members`; the scrape has \
         broken and every in-process writer is now invisible to this check: {packages:?}",
        packages.len()
    );
    for expected in ["cli", "state_files_owner_only_mode", "state_leak_execution_guard"] {
        assert!(
            targets.iter().any(|t| *t == expected),
            "the tests/ walk did not reach `{expected}`, one of the targets this check \
             exists to cover"
        );
    }
    assert!(
        packages.iter().any(|p| *p == "darkmux-crew"),
        "`darkmux-crew` is not in the enumerated packages; it is the package whose `--lib` \
         run was measured writing a findings file, 29 flow records and a liveness log into \
         a pinned root (#2718)"
    );
    // Looser than the real count on purpose: it catches a walk gone blind, not each new target. Why: #2736.
    assert!(
        package_tests.len() >= 10,
        "only {} package-scoped integration target(s) enumerated under crates/*/tests/; the \
         walk is looking at an empty or wrong set of member directories and its green proves \
         nothing: {package_tests:?}",
        package_tests.len()
    );
    assert!(
        package_tests.iter().any(|(p, _)| **p == "darkmux-crew"),
        "no `crates/darkmux-crew/tests/*.rs` target was enumerated; that member's own \
         integration tests are exactly what `-p darkmux-crew --lib` never runs (#2736 item 1)"
    );
}

/// Summed over every summary line: `--bins` can print more than one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct LibtestSummary {
    passed: usize,
    failed: usize,
    ignored: usize,
}

/// `None`: no summary line, so no test binary ran. `failed` and `ignored` tell a broken fixture from a target
/// whose tests are all ignored. Why: #2735, #2736.
fn parse_libtest_summary(stdout: &str, stderr: &str) -> Option<LibtestSummary> {
    fn field_before(tokens: &[&str], marker: &str) -> Option<usize> {
        let pos = tokens.iter().position(|t| t.starts_with(marker))?;
        tokens.get(pos.checked_sub(1)?)?.parse::<usize>().ok()
    }

    let mut total: Option<LibtestSummary> = None;
    for text in [stdout, stderr] {
        for line in text.lines() {
            if !line.contains("test result:") {
                continue;
            }
            let tokens: Vec<&str> = line.split_whitespace().collect();
            let acc = total.get_or_insert_with(LibtestSummary::default);
            acc.passed += field_before(&tokens, "passed").unwrap_or(0);
            acc.failed += field_before(&tokens, "failed").unwrap_or(0);
            acc.ignored += field_before(&tokens, "ignored").unwrap_or(0);
        }
    }
    total
}

/// Drops the ` - should panic` tag. Why: #3674.
fn failed_test_names(stdout: &str) -> Vec<&str> {
    stdout
        .lines()
        .filter_map(|l| l.strip_prefix("test ")?.strip_suffix(" ... FAILED"))
        .map(|name| name.strip_suffix(" - should panic").unwrap_or(name))
        .collect()
}

fn failed_tests_note(failed: &[&str]) -> String {
    if failed.is_empty() {
        return String::new();
    }
    format!("; failed tests: {}", failed.join(", "))
}

#[test]
fn the_offender_line_names_the_tests_libtest_reported_failed() {
    let stdout = "running 3 tests\ntest a::ok ... ok\ntest ownership::tests::held ... FAILED\n\
                  test b::slow ... FAILED\ntest c::sp - should panic ... FAILED\n\nfailures:\n\ntest result: FAILED. 1 passed; 2 failed";
    assert_eq!(failed_test_names(stdout), ["ownership::tests::held", "b::slow", "c::sp"]);
    assert_eq!(failed_tests_note(&failed_test_names(stdout)), "; failed tests: ownership::tests::held, b::slow, c::sp");
    assert_eq!(failed_tests_note(&failed_test_names("test a::ok ... ok\n")), "");
}

#[test]
fn parse_libtest_summary_reports_none_when_no_summary_line_ever_printed() {
    assert_eq!(
        parse_libtest_summary("", "error: linking with `cc` failed: exit status: 1"),
        None
    );
}

/// Why: #2735.
#[test]
fn parse_libtest_summary_reports_zero_passed_for_the_2735_all_tests_failed_shape() {
    let stdout = "running 7 tests\n\
                  test fleet_status_deep_reports_all_nodes ... FAILED\n\
                  test harness_smoke ... FAILED\n\n\
                  failures:\n\n\
                  ---- fleet_status_deep_reports_all_nodes stdout ----\n\
                  thread 'fleet_status_deep_reports_all_nodes' panicked at 'spawning darkmux: \
                  No such file or directory (os error 2)'\n\n\
                  test result: FAILED. 0 passed; 7 failed; 0 ignored; 0 measured; 0 filtered out; \
                  finished in 0.31s\n\n";
    assert_eq!(
        parse_libtest_summary(stdout, ""),
        Some(LibtestSummary { passed: 0, failed: 7, ignored: 0 })
    );
}

/// Why: #2736.
#[test]
fn parse_libtest_summary_reports_zero_passed_zero_failed_for_an_all_ignored_target() {
    let stdout = "running 4 tests\n\
                  test dispatch_i2596_forwards_the_cli_timeout_override_into_the_container ... \
                  ignored, requires Docker + a local darkmux-runtime:latest image\n\n\
                  test result: ok. 0 passed; 0 failed; 4 ignored; 0 measured; 0 filtered out; \
                  finished in 0.00s\n";
    assert_eq!(
        parse_libtest_summary(stdout, ""),
        Some(LibtestSummary { passed: 0, failed: 0, ignored: 4 })
    );
}

#[test]
fn parse_libtest_summary_sums_every_summary_line_present() {
    let stdout = "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; \
                  finished in 0.01s\n\n\
                  test result: ok. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; \
                  finished in 0.02s\n";
    assert_eq!(
        parse_libtest_summary(stdout, ""),
        Some(LibtestSummary { passed: 5, failed: 1, ignored: 1 })
    );
}

#[test]
fn parse_libtest_summary_finds_a_summary_line_in_stderr_too() {
    let stderr = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; \
                  finished in 0.00s\n";
    assert_eq!(
        parse_libtest_summary("", stderr),
        Some(LibtestSummary { passed: 1, failed: 0, ignored: 0 })
    );
}

/// Runs in the sweep's own job too, so a runner the redirect fails on goes red there. Why: #2717.
#[test]
fn a_childs_write_is_counted_whether_it_follows_the_pinned_root_or_home() {
    for (written, script) in [
        ("under_root", "mkdir -p \"$DARKMUX_HOME/flows\" && echo x > \"$DARKMUX_HOME/flows/a.jsonl\""),
        ("under_home", "[ \"$HOME\" != \"$REAL_HOME\" ] && mkdir -p ~/.darkmux && echo x > ~/.darkmux/fleet.json"),
    ] {
        let sentinel = StateLeakSentinel::new();
        let mut child = std::process::Command::new("sh");
        // Never into the real home, even with the redirect broken.
        child.args(["-c", script]).env("REAL_HOME", std::env::var_os("HOME").unwrap_or_default());
        sentinel.apply(&mut child);
        assert!(child.status().expect("sh runs").success(), "{written}");
        let census = sentinel.census();
        let found = (census.under_root.len(), census.under_home.len());
        assert_eq!(found, if written == "under_root" { (1, 0) } else { (0, 1) }, "{written}");
    }
}

/// Gated because it re-runs the suite. The `_ONLY` variable narrows it to one unit; `_JOBS` sets how many run at once.
#[test]
fn no_test_unit_writes_into_a_sentinel_state_tree() {
    if std::env::var_os("DARKMUX_LEAK_CHECK").is_none() {
        eprintln!(
            "skipped: set DARKMUX_LEAK_CHECK=1 to run the execution-side leak check \
             (DARKMUX_LEAK_CHECK_ONLY=<substring> narrows it to one unit)"
        );
        return;
    }
    let only = std::env::var("DARKMUX_LEAK_CHECK_ONLY").ok();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    let units: Vec<Unit> = enumerate_units()
        .into_iter()
        // Running this target inside itself would recurse.
        .filter(|u| !matches!(u, Unit::IntegrationTarget(t) if t == "state_leak_execution_guard"))
        .filter(|u| only.as_ref().is_none_or(|o| u.label().contains(o.as_str())))
        .collect();
    assert!(
        !units.is_empty(),
        "no unit matched DARKMUX_LEAK_CHECK_ONLY={only:?}; a filter that matches nothing \
         passes this test while measuring nothing"
    );

    // Each child has its own sentinel tree, counted when it exits, so concurrent units cannot mix. Why: #2896.
    let jobs = std::env::var("DARKMUX_LEAK_CHECK_JOBS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get()));
    let run_unit = |unit: &Unit| {
        let sentinel = StateLeakSentinel::new();
        let mut cmd = std::process::Command::new(&cargo);
        cmd.current_dir(manifest_dir).args(unit.cargo_args());
        sentinel.apply(&mut cmd);
        // An inherited sweep flag would start another sweep in every unit.
        cmd.env_remove("DARKMUX_LEAK_CHECK");
        cmd.env_remove("DARKMUX_LEAK_CHECK_ONLY");
        cmd.env_remove("DARKMUX_LEAK_CHECK_JOBS");
        // The parent's jobserver descriptors do not survive into the child, and cargo warns on every unit.
        cmd.env_remove("CARGO_MAKEFLAGS");

        let out = cmd.output().unwrap_or_else(|e| panic!("spawning `cargo {}`: {e}", unit.label()));
        let census = sentinel.census();
        (out, census)
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<_>>> = units.iter().map(|_| std::sync::Mutex::new(None)).collect();
    let started = std::time::Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..jobs.min(units.len()) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(unit) = units.get(i) else { break };
                let result = run_unit(unit);
                *slots[i].lock().expect("a result slot") = Some(result);
            });
        }
    });
    eprintln!(
        "ran {} unit(s), {jobs} at a time, in {:.0}s",
        units.len(),
        started.elapsed().as_secs_f64()
    );

    let mut offenders: Vec<String> = Vec::new();
    let mut inconclusive: Vec<String> = Vec::new();
    let mut clean = 0usize;
    for (unit, slot) in units.iter().zip(slots) {
        let (out, census) = slot
            .into_inner()
            .expect("a result slot")
            .unwrap_or_else(|| panic!("`cargo {}` never ran: its worker died first", unit.label()));
        let stdout_text = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr_text = String::from_utf8_lossy(&out.stderr).into_owned();

        // A unit that ran nothing leaves no files, which would read as clean. Why: #2735.
        let summary = parse_libtest_summary(&stdout_text, &stderr_text);
        assert!(
            summary.is_some(),
            "`cargo {}` produced no libtest summary line, so no test binary ran and its \
             empty census proves nothing. A unit that cannot execute must fail loudly, \
             not pass quietly.\nstderr:\n{}",
            unit.label(),
            stderr_text.chars().take(2000).collect::<String>(),
        );
        let summary = summary.expect("checked above");

        if summary.passed == 0 {
            if summary.failed == 0 && summary.ignored > 0 {
                // All ignored: nothing ran, so no `clean` credit. Why: #2736.
                // Known gap: a leaking test marked ignored looks the same. Why: #3953.
                eprintln!(
                    "skipped (all {} test(s) #[ignore]d, none ran): cargo {}",
                    summary.ignored,
                    unit.label()
                );
                continue;
            }
            // Zero completed tests prove nothing about leaks either way. Why: #2735.
            inconclusive.push(format!(
                "  cargo {} — ran (child exit {:?}) but 0 tests passed to completion ({} \
                 failed, {} ignored); an empty census from a unit that never executed its own \
                 tests is INCONCLUSIVE, not clean\n{}",
                unit.label(),
                out.status.code(),
                summary.failed,
                summary.ignored,
                stderr_text.chars().take(2000).collect::<String>(),
            ));
            continue;
        }

        // The child's status is context, never the verdict: a unit can leak and stay green. Why: #2710.
        if let Some((_, cap, why)) = KNOWN_UNISOLATED_UNITS.iter().find(|(l, _, _)| *l == unit.label())
        {
            let n = census.leaked_files();
            assert!(
                n > 0,
                "`cargo {}` is on KNOWN_UNISOLATED_UNITS but leaked NOTHING. If it has \
                 been fixed, delete its entry — an exemption nobody removes is how a \
                 measured list turns back into a list of excuses.",
                unit.label()
            );
            assert!(
                n <= *cap,
                "`cargo {}` leaked {n} file(s), above its recorded ceiling of {cap} \
                 ({why}). The exemption records a MEASURED residual, not a licence to \
                 grow:\n{}",
                unit.label(),
                census.report(12),
            );
            eprintln!("known residual: cargo {} — {n}/{cap} file(s) ({why})", unit.label());
            clean += 1;
            continue;
        }
        if census.leaked_files() == 0 {
            clean += 1;
            eprintln!("clean: cargo {} (child exit {:?})", unit.label(), out.status.code());
            continue;
        }
        offenders.push(format!(
            "  cargo {} — {} file(s) reached a darkmux state destination (child exit {:?}){}\n{}",
            unit.label(),
            census.leaked_files(),
            out.status.code(),
            failed_tests_note(&failed_test_names(&stdout_text)),
            census.report(12),
        ));
    }

    // Names the release-binary resolver in prose: the spawn guard in `tests/cli.rs` matches its symbol even inside
    // a string, so writing it here fails that guard.
    assert!(
        inconclusive.is_empty(),
        "(#2735) {} of {} test unit(s) printed a libtest summary but completed ZERO tests, so \
         their empty census is INCONCLUSIVE rather than evidence of cleanliness — a unit whose \
         tests never reach their own bodies cannot report `clean`. The known cause is a harness \
         that ignores `CARGO_TARGET_DIR` while `run_cargo_build_release` honors it (fixed in \
         the e2e harness's release-binary resolver), but treat this as \"investigate \
         why\", not \"assume that\":\n{}",
        inconclusive.len(),
        units.len(),
        inconclusive.join("\n"),
    );
    assert!(
        offenders.is_empty(),
        "(#2717) {} of {} test unit(s) wrote darkmux state outside their own fixtures. \
         Run in an ordinary terminal these writes land in the operator's REAL `~/.darkmux` \
         — their actual roster, missions, findings and flow stream — and, for the audit \
         chain, as records that cannot be removed without breaking it. The fix is for the \
         test to bring `darkmux_types::test_isolation::IsolatedState` (in-process) or to \
         spawn through a helper that calls `neutralize_state_vars` first (subprocess):\n{}",
        offenders.len(),
        units.len(),
        offenders.join("\n"),
    );
    assert!(clean > 0, "no unit was actually measured; this green is vacuous");
}

const GATED_MANIFEST: &str = r#"
[features]
alpha = []

[[test]]
name = "gated_name_first"
path = "tests/gated_name_first.rs"
required-features = ["alpha", "beta"]

[[test]]
required-features = ["gamma"]  # key order must not matter
name = "gated_features_first"

[[test]]
name = "ungated"
path = "tests/ungated.rs"

[[bin]]
name = "ungated"
required-features = ["not-a-test"]
"#;

#[test]
fn a_gated_target_is_given_every_feature_it_declares() {
    assert_eq!(required_features(GATED_MANIFEST, "gated_name_first"), ["alpha", "beta"]);
}

#[test]
fn the_features_are_found_whichever_key_comes_first() {
    assert_eq!(required_features(GATED_MANIFEST, "gated_features_first"), ["gamma"]);
}

#[test]
fn an_ungated_target_and_an_unknown_one_get_no_features() {
    assert!(required_features(GATED_MANIFEST, "ungated").is_empty(), "a [[bin]] of the same name must not leak in");
    assert!(required_features(GATED_MANIFEST, "no_such_target").is_empty());
}

/// Run without its features, a gated target cannot build and fails the whole check.
#[test]
fn every_gated_target_in_the_real_manifest_runs_with_its_features() {
    let manifest = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
        .expect("reading Cargo.toml");
    let mut gated = 0;
    for name in test_names(&manifest) {
        let wanted = required_features(&manifest, &name);
        if wanted.is_empty() {
            continue;
        }
        gated += 1;
        let args = Unit::IntegrationTarget(name.clone()).cargo_args();
        let at = args.iter().position(|a| a == "--features").unwrap_or_else(|| {
            panic!("`{name}` declares required-features {wanted:?} but its command line has no --features: {args:?}")
        });
        assert_eq!(args[at + 1], wanted.join(","), "`{name}` is run with the wrong features");
        assert!(at < args.iter().position(|a| a == "--").unwrap(), "--features must come before the `--` that starts test args");
    }
    assert!(gated > 0, "the real manifest has no gated [[test]] target, so this test proves nothing; update it if the last one was removed");
}

fn test_names(manifest: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_test = false;
    for line in manifest.lines().map(str::trim) {
        if line.starts_with('[') {
            in_test = line == "[[test]]";
        } else if in_test {
            if let Some(("name", v)) = line.split_once('=').map(|(k, v)| (k.trim(), v)) {
                names.push(v.trim().trim_matches('"').to_string());
            }
        }
    }
    names
}
