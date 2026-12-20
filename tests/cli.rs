//! Integration tests for the darkmux CLI.
//!
//! These spawn the compiled binary and assert its observable surface:
//! exit codes, stdout/stderr shape, and behavior across the basic
//! subcommands. Tests that need a real `lms` are skipped when the
//! `DARKMUX_LMS_BIN` is unset (i.e., not in CI without LMStudio).

use assert_cmd::Command;
use darkmux_types::test_isolation::neutralize_state_vars;
use predicates::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use tempfile::TempDir;

#[path = "e2e/fixture_port.rs"]
mod fixture_port;

/// (#2898) A port for a daemon this file spawns (`serve`, `client serve`)
/// to bind. Chosen here and bound by the child a moment later, so it must
/// not be an OS ephemeral port: in that gap any `bind(0)` or outgoing
/// connection's source port can take one, and the child then exits with
/// "Address already in use". From the fleet harness's allocator.
fn daemon_port() -> u16 {
    fixture_port::pick_fixture_port().expect("a free fixture port")
}

#[test]
fn every_port_handed_to_a_spawned_daemon_is_outside_the_os_ephemeral_range() {
    let ephemeral = fixture_port::os_ephemeral_range().expect("reading the OS ephemeral port range");
    for _ in 0..8 {
        let port = daemon_port();
        assert!(
            !ephemeral.contains(&port),
            "port {port} is in the OS ephemeral range {ephemeral:?}: a bind(0) or an outgoing connection can take it before the daemon binds"
        );
    }
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2184) ==========================
//
// The only place this file names the darkmux binary. Every child process
// this file starts goes through `darkmux_cmd()` or `darkmux_std_cmd()`,
// and both scope the child to a FRESH, empty pair of roots by setting
// `DARKMUX_HOME` AND `HOME` (see `isolated_roots` for why one is not
// enough, and why they are siblings rather than nested).
//
// Why that is load-bearing and not hygiene: these spawn a real
// subprocess, so nothing about being launched FROM a test makes the
// child read a test-shaped configuration. `DARKMUX_HOME` is the FIRST
// tier of `paths::resolve` (`crates/darkmux-types/src/paths.rs`);
// without it the child resolves the developer's
// actual `~/.darkmux`, and every accessor that has no test-build guard
// of its own (`fleet_file`,
// `identity_path_override`) then reads and WRITES
// the operator's real state. Measured 2026-09-07 against this file's own
// binary: with `DARKMUX_HOME` unset, `darkmux machine add` created
// `$HOME/.darkmux/fleet.json`.
//
// The incident that named this (#2184) is the same failure one crate
// over: during an ordinary `cargo test` sweep on 2026-08-31, five flow
// records were POSTed to a live crawl-tracker on 127.0.0.1:8790, because
// `hooks.enabled` and its rules were read out of the operator's real
// `~/.darkmux/config.json`. That particular vector happens to be closed
// for THIS file by an unrelated mechanism: `cargo test` feature-unifies
// `darkmux-types/test-support` (root `[dev-dependencies]`) into the bin
// target, so `config_access::config()` is empty by construction in the
// spawned child. Measured 2026-09-07, same `config.json` both ways:
// `flow status --json` reports `hooks.enabled: false` from the `cargo
// test` binary and `true` from a plain `cargo build` one. That is a
// side effect of a feature-resolution rule nobody stated as a guarantee,
// and it does nothing for the path tiers above. Isolate at the spawn.
//
// `every_darkmux_spawn_in_the_tests_dir_goes_through_an_isolating_helper`
// (below) is the structural half: it fails if a raw spawn is ever
// reintroduced anywhere outside a marker-fenced block — in this file or
// in any other integration target under `tests/` (#2710).

/// The darkmux binary under test. `CARGO_BIN_EXE_darkmux` is cargo's own
/// compile-time path to the bin target built for this integration test:
/// exact, and one source for both helpers below.
fn darkmux_bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_darkmux")
}

/// A fresh `(HOME, DARKMUX_HOME)` pair for ONE spawned command.
///
/// Per-call rather than per-file so two tests running concurrently in
/// this process can never collide on `fleet.json` / `missions/`; plain
/// `PathBuf`s rather than a `TempDir` because a `TempDir` returned from
/// here would be dropped (and its directory deleted) at the end of the
/// caller's expression, typically before the child has even run. Both
/// live under one pid-named parent so a leftover tree is obviously this
/// test binary's.
///
/// (#2707) That parent is now `test_isolation::process_scratch_dir`'s, so
/// it is removed when this process ends instead of kept forever. The name
/// is unchanged — `$TMPDIR/darkmux-cli-tests-<pid>`, with the same
/// `spawn-NNNN` children under it. Measured before: 297 of these on one
/// developer machine, each holding a spawn-numbered tree of isolated
/// `HOME`s, which is the `fleet.json` / `missions/` / `audit/` shape
/// written out once per spawned command and never collected.
///
/// They are SIBLINGS, not `<home>/.darkmux`, and that is load-bearing.
/// Six accessors in `config_access` (`lab_dir_default`,
/// `flows_dir_default`, `hooks_outbox_dir_default`,
/// `findings_dir_default`, `mods_dir_default`, `liveness_dir_default`)
/// carry a test-build guard that reads "if the resolved root IS
/// `dirs::home_dir()/.darkmux`, this test forgot to isolate itself" and
/// redirects to `<test-isolated root>/...`. Nesting `DARKMUX_HOME`
/// under `HOME` makes a properly isolated child look exactly like an
/// un-isolated one to that check, and it fires: measured 2026-09-07,
/// `lab notebook draft` (since retired, #2913) then resolved its run dir to
/// `<test-isolated root>/runs` and could not see the fixture the
/// test had just written. Sibling roots keep the two distinguishable.
fn isolated_roots() -> (std::path::PathBuf, std::path::PathBuf) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let base = darkmux_types::test_isolation::process_scratch_dir("darkmux-cli-tests")
        .join(format!("spawn-{n:04}"));
    let home = base.join("home");
    let darkmux_home = base.join("darkmux");
    for d in [&home, &darkmux_home] {
        fs::create_dir_all(d)
            .unwrap_or_else(|e| panic!("creating isolated root {}: {e}", d.display()));
    }
    (home, darkmux_home)
}

/// (#2707) Point a spawned child's `TMPDIR` at its own isolated root.
///
/// Every temp path darkmux builds resolves through
/// `std::env::temp_dir()`, which honors `TMPDIR`. Two of them are
/// PRODUCTION paths a real dispatch takes and keeps ON PURPOSE — the
/// out-dir `darkmux-out-<role>-<micros>`, which holds that run's prompt,
/// trajectory and checkpoint, and the auto workspace
/// `darkmux-dispatch-<role>-<micros>`. Keeping them is right for an
/// operator's dispatch and wrong for a test's, and the test side cannot
/// fix that by asking the production path to clean up after itself.
///
/// So the child is given a temp root of its own, inside the tree
/// `isolated_roots` already hands out. A production path that keeps its
/// directory still keeps it; the directory is simply inside something
/// this process removes on its way out.
///
/// Measured before this line, one `cargo nextest run --test cli`:
/// `darkmux-out-coder-1789474353075448` and
/// `darkmux-dispatch-coder-1789474353075448` left in the developer's own
/// temp root, one pair per run, collected by nothing.
///
/// Structural rather than per-site on purpose: it covers a temp path
/// some future child builds as well as the two that exist today.
fn pin_child_tmpdir(cmd: &mut std::process::Command, home: &std::path::Path) {
    let tmp = home.parent().unwrap_or(home).join("tmp");
    fs::create_dir_all(&tmp)
        .unwrap_or_else(|e| panic!("creating the child TMPDIR {}: {e}", tmp.display()));
    cmd.env("TMPDIR", tmp);
}

/// A `std::process::Command` for the darkmux binary, isolated. Use when
/// the test needs `.spawn()` / `Stdio` plumbing that
/// `assert_cmd::Command` does not offer.
///
/// TWO env vars, because `DARKMUX_HOME` alone does not actually contain
/// the child. It is the first tier of `paths::resolve`, and most darkmux
/// directories route through that — but several accessors reach for
/// `dirs::home_dir()` directly and never consult it:
/// `config_access::fleet_file`, `config_access::cache_dir`,
/// `residency_lease`'s root, `dispatch_liveness`'s root, and
/// `crew::dispatch`'s `identity.md`. Measured 2026-09-07: with
/// `DARKMUX_HOME` pointed at a tempdir, `darkmux machine add` still wrote
/// `$HOME/.darkmux/fleet.json`. `dirs::home_dir()` honors `$HOME` on
/// unix, so setting BOTH closes the whole family at once instead of
/// enumerating the leaks (and re-enumerating them every time a new one is
/// written). They point at the same tree, so a child sees one coherent
/// root either way it resolves.
///
/// (#2704 fix-pass, MUST FIX 4) And now EVERY other state variable, taken
/// from `test_isolation`'s two lists rather than one at a time. Hand-
/// maintaining this helper's own little set is the bug class #2697
/// filed, reproduced here: one variable was cleared because someone
/// hit it, and the others were inherited straight from the ambient
/// shell. `DARKMUX_AUDIT_DIR` is the one that mattered. Measured at this
/// head with the dir set exported to a sentinel and a fake `$HOME`:
/// `cargo test --test cli -- machine_ flow_ init_ config_` returned
/// EXIT=0, 27 passed, while writing `sentinel/audit/2026-09-12.jsonl`
/// with 26 BLAKE3-chained records — `mission start`, `phase start`,
/// `step start` and `dispatch start` for a fabricated mission, with
/// `model: stub-model`, carrying the operator's real `machine_id` and
/// `machine_uid`. A green suite, and #2697's stated harm exactly:
/// hash-chained records cannot be removed without breaking the chain.
///
/// They are REMOVED rather than pinned, so each falls back to a default
/// derived from the `DARKMUX_HOME` this helper pins below — which keeps
/// `darkmux_cmd_in_project`'s single `.env("DARKMUX_HOME", …)` override
/// sufficient to move the whole set at once. A later `.env` still wins
/// over an `env_remove`, so the handful of tests that exercise a specific
/// override are untouched.
///
/// (#2710) `neutralize_state_vars` no longer lives in this file. It was
/// private to this test BINARY, which exports nothing, so the four other
/// integration targets that spawn darkmux could not call it and did not
/// copy it — they pinned `HOME`, removed `DARKMUX_HOME`, and inherited the
/// other twelve. It now sits beside `IsolatedState` in
/// `darkmux_types::test_isolation`, one call away from every target.
///
/// Two consequences here. The helper clears `DARKMUX_HOME` too (no
/// exception, so a caller whose point is default resolution gets a removal
/// rather than the ambient shell's value), and therefore the ORDER
/// inverted: neutralize FIRST, pin SECOND. `Command` applies `.env` and
/// `.env_remove` in call order, so the two pins below would be erased if
/// they came first. `the_spawn_helper_neutralizes_every_variable_the_
/// isolation_guard_knows_about` reads the built `Command` back and holds
/// both halves — the removals AND that `DARKMUX_HOME` survives as a
/// tempdir path — so getting the order wrong is a RED test, not a silent
/// fallback to defaults under an unpinned `HOME`.
fn darkmux_std_cmd() -> std::process::Command {
    let (home, darkmux_home) = isolated_roots();
    let mut cmd = std::process::Command::new(darkmux_bin_path());
    neutralize_state_vars(&mut cmd);
    pin_child_tmpdir(&mut cmd, &home);
    cmd.env("HOME", home).env("DARKMUX_HOME", darkmux_home);
    // (#2923) Every spawn resolves `docker` to a shim that refuses loudly,
    // so no CLI test can pull, build, tag or run a real image on a
    // developer machine or in CI. A test that needs Docker behavior puts
    // its own fake `docker` earlier on PATH (`fake_docker_for_runtime_image`).
    let real_path = std::env::var("PATH").unwrap_or_default();
    cmd.env("PATH", format!("{}:{real_path}", docker_shim_dir().display()));
    // (#3112) Every spawn runs under the Docker sandbox, whatever this host's
    // default (Seatbelt on a Mac), so no CLI test's outcome depends on the
    // machine it runs on: the same rule as the `test-support` build. A test
    // about another sandbox, or the host's default, sets or removes it.
    cmd.env("DARKMUX_SANDBOX", "docker");
    cmd
}

/// Exit code of the refusing `docker` shim; distinctive so a failure that
/// came from it is recognizable.
const DOCKER_SHIM_EXIT: i32 = 97;

/// A directory holding only a `docker` that refuses every call, written
/// once per test run under cargo's per-target temp dir (never the shared
/// temp root, #2707).
fn docker_shim_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-docker-shim");
        fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("docker");
        let tmp = dir.join(format!("docker.{}", std::process::id()));
        fs::write(
            &tmp,
            format!(
                "#!/bin/sh\n\
                 echo \"tests/cli.rs docker shim: refused \\`docker $*\\`; CLI tests never reach \
                 the host's Docker (#2923). Put a fake docker on PATH for this test.\" >&2\n\
                 exit {DOCKER_SHIM_EXIT}\n"
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Atomic publish: nextest runs each test in its own process, and a
        // half-written shim would be an exec failure, not a refusal.
        fs::rename(&tmp, &shim).unwrap();
        dir
    })
    .clone()
}

/// (#2923) The guard itself: through the spawn helper's own PATH, an
/// accidental `docker pull` (or any other docker call) fails loudly instead
/// of reaching the host's Docker. Before this, `mission launch review`
/// tests ran the real image resolver, and one pulled a GHCR image onto a
/// developer machine.
#[test]
fn cli_spawns_cannot_reach_the_hosts_docker() {
    use std::ffi::OsStr;
    let cmd = darkmux_std_cmd();
    let path = cmd
        .get_envs()
        .find(|(k, _)| *k == OsStr::new("PATH"))
        .and_then(|(_, v)| v)
        .expect("the spawn helper must pin PATH")
        .to_owned();
    for args in [["pull", "ghcr.io/kstrat2001/darkmux-runtime:0.0.0"], ["version", "--format"]] {
        let out = std::process::Command::new("docker")
            .args(args)
            .env("PATH", &path)
            .output()
            .expect("`docker` must resolve to the shim");
        assert_eq!(out.status.code(), Some(DOCKER_SHIM_EXIT), "docker {args:?} reached a real docker");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("docker shim: refused"),
            "the refusal must say what happened: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// (#2707) The child's temp root is pinned under this spawn's own tree.
///
/// Read back off the built `Command`, like the neutralization assertions
/// below, so it costs nothing and cannot be satisfied by coincidence.
///
/// The variable matters because two PRODUCTION darkmux paths resolve
/// through `std::env::temp_dir()` and deliberately keep what they create
/// — a dispatch's out-dir and its auto workspace. Unpinned, a test that
/// exercises either one writes into the developer's shared temp root and
/// leaves it there: measured as one `darkmux-out-coder-*` +
/// `darkmux-dispatch-coder-*` pair per `--test cli` run, forever.
#[test]
fn the_spawn_helper_gives_the_child_its_own_temp_root() {
    use std::ffi::OsStr;

    let cmd = darkmux_std_cmd();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();

    let tmpdir = envs
        .get(OsStr::new("TMPDIR"))
        .and_then(|v| *v)
        .expect("the spawn helper must pin TMPDIR — an unpinned child writes its dispatch \
                 out-dir into the developer's shared temp root and leaves it there");
    let tmpdir = std::path::Path::new(tmpdir);

    let root = envs
        .get(OsStr::new("DARKMUX_HOME"))
        .and_then(|v| *v)
        .map(std::path::Path::new)
        .expect("the spawn helper must pin DARKMUX_HOME");
    let spawn_base = root.parent().expect("the spawn roots are siblings under one base");

    assert!(
        tmpdir.starts_with(spawn_base),
        "the child's TMPDIR must live under THIS spawn's own base ({}), not somewhere shared; \
         got {}",
        spawn_base.display(),
        tmpdir.display()
    );
    assert_ne!(
        tmpdir,
        std::env::temp_dir(),
        "pinning TMPDIR to the ambient temp root would satisfy the check above while changing \
         nothing"
    );
    assert!(tmpdir.is_dir(), "the child's TMPDIR must exist before the child runs");
}

/// The helper above, asserted — cheaply, without spawning anything.
///
/// `darkmux_std_cmd`'s isolation is a property of the `Command` it
/// returns, so it can be read back from `get_envs()`. That makes the
/// contract enforceable in-process: every variable `test_isolation` knows
/// about must be either pinned under this spawn's own root or explicitly
/// removed, with nothing left to inherit from the ambient shell.
///
/// Self-maintaining off the two lists, which is the point: a destination
/// added to `PINNED_STATE_VARS` later is covered here the moment it lands,
/// rather than waiting for someone to notice a fourth hand-rolled copy.
#[test]
fn the_spawn_helper_neutralizes_every_variable_the_isolation_guard_knows_about() {
    use darkmux_types::test_isolation::{CLEARED_STATE_VARS, PINNED_STATE_VARS};
    use std::ffi::OsStr;

    let cmd = darkmux_std_cmd();
    let envs: BTreeMap<&OsStr, Option<&OsStr>> = cmd.get_envs().collect();

    let root = envs
        .get(OsStr::new("DARKMUX_HOME"))
        .and_then(|v| *v)
        .expect("the spawn helper must pin DARKMUX_HOME");
    assert!(
        std::path::Path::new(root).starts_with(std::env::temp_dir()),
        "the spawn root must be a throwaway, got {root:?}"
    );

    for (var, _) in PINNED_STATE_VARS {
        if *var == "DARKMUX_HOME" {
            continue;
        }
        assert_eq!(
            envs.get(OsStr::new(*var)),
            Some(&None),
            "{var} is a darkmux write destination and this helper spawns the REAL binary, so \
             leaving it to be inherited points a child at whatever the ambient shell names — \
             the operator's own tree in an ordinary terminal. It must be removed (so it \
             derives from the pinned DARKMUX_HOME) or pinned under the spawn root."
        );
    }
    for var in CLEARED_STATE_VARS {
        assert_eq!(
            envs.get(OsStr::new(*var)),
            Some(&None),
            "{var}'s PRESENCE changes behavior, so an inherited value is not merely a \
             misplaced write. DARKMUX_AUDIT_DIR is the sharp one: it turns the hash-chained \
             audit sink on, and chained records cannot be removed without breaking the chain."
        );
    }
}

/// The default: an `assert_cmd::Command` for the darkmux binary,
/// isolated. Same idiom as the e2e harness's `FleetNode::cmd()`
/// (`tests/e2e/harness.rs`): one constructor owns the isolation env, so
/// no call site can forget it.
///
/// A test that needs a SPECIFIC root (one it seeds, or one it later
/// asserts against) still comes through here and overrides with its own
/// `.env("DARKMUX_HOME", ...)`. A later `.env` wins, so the override is
/// explicit and the default is never a raw inherit.
fn darkmux_cmd() -> Command {
    Command::from_std(darkmux_std_cmd())
}

/// The one named override: a spawn scoped to a PROJECT-LOCAL darkmux
/// root at `<dir>/.darkmux`, with `<dir>` as the child's cwd.
///
/// The `lab fixture` / `lab doctor` / `lab run` tests
/// below seed a tempdir, create `<tempdir>/.darkmux`, and then assert
/// against that root (or run a SECOND command that has to see what the
/// first one wrote). They cannot take `darkmux_cmd()`'s per-call root:
/// each spawn would get a fresh one, so a `fixture register` in spawn 1
/// is invisible to a `fixture list` in spawn 2.
///
/// This is the override shape `darkmux_cmd()`'s doc describes — the root
/// is NAMED, not inherited — and the `HOME` half of the isolation from
/// `darkmux_std_cmd()` is untouched, so the `dirs::home_dir()` accessors
/// (`fleet_file` and friends) still cannot reach the operator.
///
/// `DARKMUX_HOME` is the one relocation (a `./.darkmux` is never adopted on
/// its own), and an explicit value can't be defeated by an inherited one.
fn darkmux_cmd_in_project(dir: &std::path::Path) -> Command {
    let mut cmd = darkmux_cmd();
    cmd.current_dir(dir).env("DARKMUX_HOME", dir.join(".darkmux"));
    cmd
}

/// (#2184) The BEHAVIORAL half. The structural guard below proves every
/// spawn is ROUTED through the helper; it cannot tell whether the helper
/// still isolates anything.
///
/// So: read the root the helper picked straight off the command it built,
/// then RUN that command and prove the operator state landed THERE and
/// nowhere near this process's own home. `machine add` is the probe on
/// purpose. Its roster path (`config_access::fleet_file`) is one of the
/// accessors that reaches `dirs::home_dir()` WITHOUT consulting
/// `DARKMUX_HOME`, so a helper that kept only the `DARKMUX_HOME` half
/// fails here rather than passing.
///
/// The child's cwd is a fresh tempdir, so a write that fell through to the cwd
/// shows up as a `./.darkmux` there.
#[test]
fn darkmux_cmd_keeps_a_child_out_of_the_process_home() {
    let mut cmd = darkmux_std_cmd();
    let env: BTreeMap<std::ffi::OsString, Option<std::ffi::OsString>> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(|v| v.to_owned())))
        .collect();
    let child_home = env
        .get(std::ffi::OsStr::new("HOME"))
        .cloned()
        .flatten()
        .map(std::path::PathBuf::from)
        .expect("(#2184) the spawn helper must set HOME on every child; several darkmux paths \
                 (fleet_file, cache_dir, residency_lease, dispatch_liveness, identity.md) \
                 resolve through dirs::home_dir() and never look at DARKMUX_HOME");
    let child_darkmux_home = env
        .get(std::ffi::OsStr::new("DARKMUX_HOME"))
        .cloned()
        .flatten()
        .map(std::path::PathBuf::from)
        .expect("(#2184) the spawn helper must set DARKMUX_HOME on every child");

    assert_ne!(
        child_darkmux_home,
        child_home.join(".darkmux"),
        "(#2184) DARKMUX_HOME must NOT be nested at `<HOME>/.darkmux` — see `isolated_roots`: \
         six config_access test-build guards read that exact equality as `this test forgot to \
         isolate itself` and silently redirect to the test-isolated root"
    );
    assert_ne!(
        Some(child_home.clone()),
        std::env::var_os("HOME").map(std::path::PathBuf::from),
        "(#2184) the helper handed the child THIS process's own home — in a real `cargo test` \
         run that is the operator's, and every roster/mission/notebook write is theirs"
    );

    let empty_cwd = TempDir::new().unwrap();
    let out = cmd
        .current_dir(empty_cwd.path())
        .args(["machine", "add", "spawn-isolation-probe", "--address", "127.0.0.1:1", "--allow-loopback"])
        .output()
        .expect("running `darkmux machine add`");
    assert!(
        out.status.success(),
        "machine add failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Anti-vacuity: the negative assertions below mean nothing unless this
    // command really does write a roster somewhere.
    //
    // (#2450) Under EITHER helper root, not `HOME`'s specifically. Before
    // #2450 the roster came from `dirs::home_dir()`, so it could only land
    // under `<child_home>/.darkmux`; now `fleet_file` resolves through
    // `paths::resolve`, whose first branch is `DARKMUX_HOME` — so it
    // correctly lands under `child_darkmux_home` instead. Pinning the HOME
    // root specifically would make this guard fail on a fix that is working,
    // which is exactly what it did when the two branches first met. What the
    // guard is actually for is unchanged: the child wrote its state inside
    // the helper's own tree rather than into the operator's.
    let roster_under_home = child_home.join(".darkmux").join("fleet.json");
    let roster_under_darkmux_home = child_darkmux_home.join("fleet.json");
    assert!(
        roster_under_home.is_file() || roster_under_darkmux_home.is_file(),
        "(#2184/#2450) `machine add` wrote no roster under either of the helper's own roots \
         ({} or {}) — either the isolation is pointing somewhere unexpected, or this probe no \
         longer writes state and the assertions below are vacuous",
        roster_under_home.display(),
        roster_under_darkmux_home.display()
    );
    assert!(
        !empty_cwd.path().join(".darkmux").exists(),
        "(#2184) the child wrote a `./.darkmux` in its cwd instead of the \
         helper's root"
    );
}

/// Every `.rs` file under `rel` (a path relative to this crate's root),
/// recursively. Sorted, so a failure message is stable run to run.
fn rust_sources_under(rel: &str) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let entries = fs::read_dir(dir)
            .unwrap_or_else(|e| panic!("reading {}: {e}", dir.display()));
        for entry in entries {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    let mut out = Vec::new();
    walk(&root, &mut out);
    out.sort();
    out
}

/// Every `.rs` file under `tests/`, recursively.
fn rust_sources_under_tests() -> Vec<std::path::PathBuf> {
    rust_sources_under("tests")
}

/// (#2184/#2710) The structural half of the fix: a source-scanning
/// conformance test, in the shape this repo already uses elsewhere.
///
/// Before #2184, `tests/cli.rs` named the binary at 135 sites and set
/// `DARKMUX_HOME` at 55 of them. Nothing made the other 80 visible, and
/// nothing stopped site 136 from being written the same way tomorrow. So
/// the invariant is asserted against the source: the binary may be named
/// ONLY inside a marker-fenced helper block, and that block must call
/// `neutralize_state_vars`.
///
/// (#2710) The scan now WALKS `tests/` instead of reading one hardcoded
/// path. The old version pinned `concat!(env!("CARGO_MANIFEST_DIR"),
/// "/tests/cli.rs")`, so it was blind to all ten other integration targets
/// **by construction** — and that blindness is the whole reason #2710
/// existed. Four of those targets were spawning the real binary with
/// nothing neutralized; two of them wrote `fleet.json` into a sentinel
/// root, and one wrote a BLAKE3-chained `mission start` into the audit
/// chain. A guard that can only see the file it was written in cannot
/// catch a sixth copy anywhere else; it guarantees the sixth copy goes
/// somewhere it cannot look.
///
/// Two assertions, because "fenced" and "isolated" are different claims:
///
/// 1. Every spawn token outside a fenced block is an offender. A new test
///    file that spawns darkmux with no markers at all fails here, named by
///    file and line.
/// 2. Every fenced block that CONTAINS a spawn token must also CALL
///    `neutralize_state_vars`. Without this, fencing a raw spawn would
///    silence the guard while changing nothing — the markers would become
///    a way to opt OUT of isolation rather than into it.
///
/// The blocks are the trusted region, deliberately: each is short, fenced
/// by two markers, and is where a reviewer looking for "how does this
/// target isolate itself" already has to look.
///
/// # What this guard does NOT hold
///
/// (#2710 review round 1, MUST FIX 2) Stated plainly, because an
/// overclaim here is what makes the next reviewer skip the check.
///
/// This is a TEXT SCAN. What it holds is narrower than "a sixth copy
/// cannot be added quietly": **a sixth copy written in one of the four
/// recognized textual forms in `SPAWN_TOKENS` cannot be added quietly,
/// unless its fence contains any textual occurrence of the call form that
/// does not execute.** The scan checks that the call APPEARS on a
/// non-`//` line inside the fence; it never checks that it RUNS.
/// Everything outside that set is invisible to it, and no amount of
/// further token-matching closes the gap — each of these was demonstrated
/// against this guard, not imagined:
///
/// * A call that appears but never executes satisfies the rule. All three
///   of these were measured with a real spawn through a recognized token
///   in the same fence — guard EXIT=0, target EXIT=0 and green, two files
///   leaked:
///
///   ```ignore
///   /* removed for speed: neutralize_state_vars(&mut cmd); */
///   const HOWTO: &str = "remember to neutralize_state_vars(&mut cmd) first";
///   #[cfg(any())] fn unused() { neutralize_state_vars(&mut cmd); }
///   ```
///
///   The first is the one that matters, because it is an ACCIDENT rather
///   than an evasion: `is_code` excludes `//` but not `/* */`, and
///   commenting out a SELECTION with a block comment is what most editors
///   do by default. Someone temporarily disabling the call while chasing
///   an unrelated failure leaves the guard green and the leak live — this
///   issue's own harm, re-entering through the mechanism built to prevent
///   it. Presence is not effect; catching it belongs to an
///   execution-side check, not to more matching here.
/// * A fenced block that spawns darkmux RAW while calling the helper on an
///   unrelated decoy `Command` passes both assertions. Guard green, target
///   green, two files leaked. That is exactly the green-and-leaking shape
///   this whole change argues the fix must be structural to prevent, and
///   text matching cannot reach it.
/// * `SPAWN_TOKENS` is an allowlist of SPELLINGS. A resolver named
///   anything other than `darkmux_release_binary` is invisible, and both a
///   path-built `Command::new(<pathbuf>)` and a PATH-resolved
///   `Command::new("darkmux")` pass while leaking.
/// * The `fenced_spawn_blocks >= 2` floor tolerates single-token drift:
///   deleting the one token that caught four of the five original
///   offenders leaves the guard green with a raw unfenced spawn present.
/// * The walk stops at this crate's `tests/`. `crates/*/tests/`,
///   `runtime/tests/` and `examples/` are out of scope — nothing there
///   spawns darkmux today, and nothing prevents it tomorrow.
///
/// (#2717) None of these is closed by more tokens or a wider walk, so the
/// durable answer was built beside this one rather than folded into it:
/// `tests/state_leak_execution_guard.rs` runs each test unit under a
/// sentinel state tree and asserts the file census is empty. That observes
/// the EFFECT, so every shape above collapses into one check — and it
/// reaches shapes this scan cannot see at all, including in-process
/// writers that spawn nothing (#2718) and destinations in directories
/// nobody thought to walk.
///
/// It is NOT a superset, and it shares the boundary named in the last
/// bullet above: its units are the ROOT `tests/*.rs` plus `-p <member>
/// --lib`, and `--lib` never builds a package's own integration targets,
/// so `crates/*/tests/` is outside BOTH checks. Its own module doc
/// carries the decoy measurement that proves it.
///
/// This scan is KEPT as the fast pre-check, because it earns its keep on
/// one axis the execution check cannot reach: a text scan names the
/// offending FILE AND LINE and costs milliseconds on every `cargo test`,
/// where a file census can only name the target and has to re-run it.
/// Measured against the same tree, with a new target spawning the binary
/// off a path derived from `current_exe()` — a spelling none of the four
/// tokens recognizes: this scan was EXIT=0, and the execution check named
/// `cargo test --test w34a_decoy_spawn` with 2 leaked files
/// (`fleet.json`, `fleet.json.lock`) while the child itself exited 0.
#[test]
fn every_darkmux_spawn_in_the_tests_dir_goes_through_an_isolating_helper() {
    // Split with `concat!` on purpose: written as one literal, these two
    // lines would themselves contain the markers, and the scan below would
    // find the END marker HERE instead of at the real end of the block,
    // silently shrinking the trusted region to nothing.
    const BEGIN: &str = concat!("DARKMUX-SPAWN-", "HELPERS: BEGIN");
    const END: &str = concat!("DARKMUX-SPAWN-", "HELPERS: END");
    // The tokens that can only mean "this line resolves or spawns the
    // darkmux binary": `assert_cmd`'s `Command::cargo_bin` /
    // `assert_cmd::cargo::cargo_bin`, cargo's own `CARGO_BIN_EXE_darkmux`
    // env, and — for the e2e harness, which deliberately runs a plain
    // `cargo build --release` artifact rather than a `cargo test` one —
    // `darkmux_release_binary`, the resolver that names
    // `target/release/darkmux`.
    //
    // The fourth is narrower on purpose. `run_wait_command` spawns `sh`,
    // not darkmux — but hands the child the binary in `DARKMUX_BIN` and
    // the script calls it, so the grandchild is a darkmux process that
    // inherits whatever the `sh` got. Nothing on those lines named the
    // binary, so the guard could not see them, and that blind spot
    // produced a real red while #2710 was being written: reordering
    // `neutralize_state_vars` to run first (it clears `DARKMUX_HOME` now)
    // silently erased the caller's pin at those two sites, and
    // `the_wait_command_returns_at_once…` burned its full 60-second bound.
    // Matching the `.env("DARKMUX_BIN"` form rather than the bare name
    // keeps the prose and assertion lists that merely MENTION the variable
    // from reading as spawn sites.
    const SPAWN_TOKENS: [&str; 4] = [
        "cargo_bin",
        "CARGO_BIN_EXE_darkmux",
        "darkmux_release_binary",
        ".env(\"DARKMUX_BIN\"",
    ];
    // The CALL form, not the bare name — and split with `concat!` for the
    // same reason the markers are: written as one literal, this very line
    // would contain the token and satisfy the requirement for the block it
    // sits in.
    //
    // (#2710 review round 1, MUST FIX 1) Both details are load-bearing,
    // and both were wrong first. Matching the bare name meant the `use`
    // IMPORT satisfied the rule, and in four of the five converted files
    // that import sits INSIDE the fence — so each was one deleted line
    // from silently regressing. Measured before this fix, deleting ONLY
    // the call (1 line): `fleet_concurrent_add_no_lost_writes.rs:50` and
    // `state_files_owner_only_mode.rs:52` each left the guard at EXIT=0
    // while the target went EXIT=101 and leaked `fleet.json` + its lock
    // into a sentinel. Separately, this const written as a plain literal
    // was itself a code line carrying the bare name — the guard's own
    // token declaration satisfying the guard's own assertion.
    const NEUTRALIZER: &str = concat!("neutralize_state_vars", "(");

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = rust_sources_under_tests();

    // Anti-vacuity: a walk that silently returned nothing (a renamed
    // directory, a permissions change) would make every assertion below
    // pass while checking no source at all.
    assert!(
        files.len() >= 10,
        "the tests/ walk found only {} .rs file(s); this guard is scanning an empty or wrong \
         tree and proves nothing",
        files.len()
    );
    for expected in ["tests/cli.rs", "tests/e2e/harness.rs"] {
        assert!(
            files.iter().any(|p| p.ends_with(expected)),
            "the tests/ walk did not reach {expected}, which is one of the files this guard \
             exists to cover"
        );
    }

    let mut offenders: Vec<String> = Vec::new();
    let mut unisolated_blocks: Vec<String> = Vec::new();
    // Anti-vacuity again, one level down: at least one fenced block must
    // actually match a spawn token, or the token list has drifted away
    // from how this repo names the binary and the scan matches nothing.
    let mut fenced_spawn_blocks = 0usize;

    for path in &files {
        let rel = path.strip_prefix(manifest).unwrap_or(path).display().to_string();
        let src = fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
        let lines: Vec<&str> = src.lines().collect();

        // Pair the markers up. Multiple blocks per file are allowed: the
        // e2e harness resolves its binary in one place and spawns from
        // two, and forcing those into one contiguous region would mean
        // moving unrelated code to satisfy a guard.
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        let mut open: Option<usize> = None;
        for (i, line) in lines.iter().enumerate() {
            if line.contains(BEGIN) {
                assert!(
                    open.is_none(),
                    "{rel}:{}: a second `{BEGIN}` marker opened while one was still open at \
                     line {}; nested blocks would make the trusted region ambiguous",
                    i + 1,
                    open.unwrap_or(0) + 1
                );
                open = Some(i);
            } else if line.contains(END) {
                let begin = open.take().unwrap_or_else(|| {
                    panic!("{rel}:{}: `{END}` with no matching `{BEGIN}` above it", i + 1)
                });
                blocks.push((begin, i));
            }
        }
        assert!(
            open.is_none(),
            "{rel}:{}: `{BEGIN}` is never closed by `{END}`; an unterminated block would \
             swallow the rest of the file into the trusted region",
            open.unwrap_or(0) + 1
        );

        let is_code = |l: &str| !l.trim_start().starts_with("//");
        let has_spawn = |l: &&str| is_code(l) && SPAWN_TOKENS.iter().any(|t| l.contains(t));

        for (begin, end) in &blocks {
            let body = &lines[*begin..=*end];
            if !body.iter().any(has_spawn) {
                continue;
            }
            fenced_spawn_blocks += 1;
            // A `use` line can never BE the call, only name it, so it is
            // excluded explicitly as well as by the call-form token above.
            // Belt and braces on purpose: the token shape is what actually
            // held in the red-prove, and this makes the intent readable
            // without having to reason about substrings.
            let is_call = |l: &&str| {
                is_code(l) && !l.trim_start().starts_with("use ") && l.contains(NEUTRALIZER)
            };
            if !body.iter().any(is_call) {
                unisolated_blocks.push(format!("  {rel}:{}", begin + 1));
            }
        }

        for (i, line) in lines.iter().enumerate() {
            if !has_spawn(line) {
                continue;
            }
            if blocks.iter().any(|(b, e)| i >= *b && i <= *e) {
                continue;
            }
            offenders.push(format!("  {rel}:{}: {}", i + 1, line.trim()));
        }
    }

    assert!(
        fenced_spawn_blocks >= 2,
        "only {fenced_spawn_blocks} fenced block(s) under tests/ contain a spawn token. This \
         guard's token list has drifted away from how the binary is actually named, so its \
         scan is matching nothing and its green is meaningless"
    );

    assert!(
        offenders.is_empty(),
        "(#2184/#2710) {} spawn site(s) under tests/ name the darkmux binary outside a \
         `{BEGIN}` / `{END}` block. A raw spawn inherits the developer's environment, so the \
         child resolves the operator's REAL `~/.darkmux` — reading and writing their actual \
         roster, missions and notebook, and, with `DARKMUX_AUDIT_DIR` exported, appending \
         records to a hash chain they cannot be removed from. Put the spawn inside a fenced \
         helper that calls `{NEUTRALIZER}` first, then pin whatever roots this target \
         needs:\n{}",
        offenders.len(),
        offenders.join("\n")
    );

    assert!(
        unisolated_blocks.is_empty(),
        "(#2710) {} fenced spawn-helper block(s) never call `{NEUTRALIZER}`. Fencing a raw \
         spawn silences the offender check above while changing nothing about what the child \
         inherits — the markers must mean `isolation lives here`, not `exempt from the \
         guard`:\n{}",
        unisolated_blocks.len(),
        unisolated_blocks.join("\n")
    );
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2184) ============================

/// The source roots whose tests never get `CARGO_BIN_EXE_darkmux`: the
/// root crate's `src/` (unit tests), and every workspace crate's
/// `crates/<name>/src/` and `crates/<name>/tests/` (cargo sets the variable
/// only for the package that owns the binary, and only in its integration
/// targets, which are the root `tests/`).
fn sources_without_the_darkmux_binary() -> Vec<String> {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut roots = vec!["src".to_string()];
    for entry in fs::read_dir(manifest.join("crates")).expect("reading crates/") {
        let name = entry.expect("dir entry").file_name().to_string_lossy().to_string();
        for sub in ["src", "tests"] {
            if manifest.join("crates").join(&name).join(sub).is_dir() {
                roots.push(format!("crates/{name}/{sub}"));
            }
        }
    }
    roots.sort();
    roots
}

/// The code lines (comments skipped) of `src` that contain any of `tokens`,
/// as `rel:line: text`.
fn code_lines_naming(rel: &str, src: &str, tokens: &[&str]) -> Vec<String> {
    src.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//") && tokens.iter().any(|t| l.contains(t)))
        .map(|(i, l)| format!("  {rel}:{}: {}", i + 1, l.trim()))
        .collect()
}

/// (#2513) No test outside the root `tests/` resolves the darkmux binary
/// through cargo. Cargo sets `CARGO_BIN_EXE_darkmux` only for this
/// package's integration targets, so a unit test, or a workspace crate's
/// own test, that asks for it gets `assert_cmd`'s fallback: a lookup of
/// `target/debug/darkmux` that passes or panics on whether an earlier
/// build happened to leave that file behind. Such a test drives the code
/// in process; a test that needs the binary lives under the root `tests/`.
///
/// What this text scan does NOT catch, stated rather than discovered:
/// - A literal path lookup (`target/debug/darkmux`,
///   `target/release/darkmux`) or a `Command::new("darkmux")` resolved
///   from `PATH`. Both have the same ambient dependence, but matching them
///   as text also matches strings that only mention such a path (a
///   fixture answer in `src/radio_answer.rs` does), so they are not tokens
///   here. The one known path lookup is the `#[ignore]`d
///   `fleet_snapshot_cli_end_to_end_matches_a_bare_invocation` in
///   `crates/darkmux-serve/src/lib_tests.rs`, which skips when the release
///   binary is missing.
/// - Only lines whose first characters are `//` are skipped as comments.
///   A token inside a block comment, after code on the same line, or in a
///   string literal is reported, so a false positive is possible; reword
///   or split the token with `concat!` as the constant below does.
#[test]
fn no_test_outside_the_root_tests_dir_resolves_the_darkmux_binary() {
    // Split with `concat!` so these lines do not name the binary
    // themselves and trip the spawn guard above.
    const TOKENS: [&str; 2] = [concat!("cargo", "_bin"), concat!("CARGO_BIN_EXE_", "darkmux")];
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = sources_without_the_darkmux_binary();
    let files: Vec<std::path::PathBuf> = roots.iter().flat_map(|r| rust_sources_under(r)).collect();
    // Anti-vacuity: the walk must reach the root crate, a workspace crate's
    // source and a workspace crate's integration tests.
    for expected in [
        "src/acp_panel.rs",
        "crates/darkmux-types/src/test_isolation.rs",
        "crates/darkmux-crew/tests/mock_dispatch_proof.rs",
    ] {
        assert!(files.iter().any(|p| p.ends_with(expected)), "the walk over {roots:?} missed {expected}");
    }
    // Positive control: the scan fires on each form it exists to catch, so a
    // typo in a token cannot switch the guard off.
    for planted in [
        concat!("    let mut cmd = Command::", "cargo", "_bin(\"dark", "mux\").unwrap();"),
        concat!("    let bin = env!(\"CARGO_BIN_EXE_", "darkmux\");"),
    ] {
        assert_eq!(code_lines_naming("planted.rs", planted, &TOKENS).len(), 1, "the scan missed: {planted}");
    }
    let offenders: Vec<String> = files
        .iter()
        .flat_map(|path| {
            let rel = path.strip_prefix(manifest).unwrap_or(path).display().to_string();
            let src = fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
            code_lines_naming(&rel, &src, &TOKENS)
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "(#2513) {} line(s) outside the root tests/ resolve the darkmux binary. Those tests \
         never get `{}`, so this passes or fails on whether `target/debug/darkmux` happens to \
         exist. Drive the code in process, or move the test under the root tests/:\n{}",
        offenders.len(),
        TOKENS[1],
        offenders.join("\n")
    );
}

fn fixture_json() -> &'static str {
    r#"{
        "profiles": {
            "fast": {
                "description": "bounded tasks",
                "models": [
                    {"id": "model-a", "n_ctx": 32000}
                ]
            },
            "deep": {
                "description": "long tasks",
                "models": [
                    {"id": "model-a", "n_ctx": 100000},
                    {"id": "model-b", "n_ctx": 50000, "role": "compactor"}
                ]
            }
        },
        "default_profile": "fast"
    }"#
}

#[test]
fn version_outputs_semver() {
    let mut cmd = darkmux_cmd();
    cmd.arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("darkmux"));
}

#[test]
fn help_lists_subcommands() {
    let mut cmd = darkmux_cmd();
    cmd.arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("machine"))
        .stdout(predicate::str::contains("profile"))
        .stdout(predicate::str::contains("lab"));
}

// (#1426) The top-level `profiles` verb retired into `profile list`.
#[test]
fn profile_list_lists_from_explicit_config() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let mut cmd = darkmux_cmd();
    cmd.args(["profile", "list", "--profiles-file", p.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("fast"))
        .stdout(predicate::str::contains("deep"))
        .stdout(predicate::str::contains("(default)"));
}

// (#2902 step 4) `profile list` shows an `endpoints` section only when the
// registry defines endpoints, and says what each one is.
#[test]
fn profile_list_omits_the_endpoints_section_when_none_are_defined() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let out = darkmux_cmd()
        .args(["profile", "list", "--profiles-file", p.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("endpoints"),
        "no endpoints header without endpoints:\n{stdout}"
    );
}

#[test]
fn profile_list_names_each_defined_endpoint() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    let mut reg: serde_json::Value = serde_json::from_str(fixture_json()).unwrap();
    reg["endpoints"] = serde_json::json!({ "hosted": { "url": "https://h.example/v1" } });
    fs::write(&p, reg.to_string()).unwrap();
    darkmux_cmd()
        .args(["profile", "list", "--profiles-file", p.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("endpoints"))
        .stdout(predicate::str::contains("hosted: unmanaged @ h.example"));
}

/// (#3466) `profile list --json` lists each profile model's availability:
/// a stopped Tensorfold server whose engine is verified and has the model is
/// `startable`, a model on LM Studio while LM Studio does not answer is
/// `unknown`, and an unmanaged endpoint is `external`. The registry is still
/// printed as before. Fakes stand in for `lms` and `tensorfold-native`, and
/// each logs its calls: the listing loads and starts nothing, and asks LM
/// Studio's server only for its status (`lms server status --json`, #3578),
/// never to start. (#3574) A
/// model the engine does not list is `unavailable` with its dispatch code.
#[test]
fn profile_list_json_reports_each_models_availability() {
    let tmp = TempDir::new().unwrap();
    let calls = tmp.path().join("calls.log");
    let script = |name: &str, body: &str| {
        let path = tmp.path().join(name);
        fs::write(&path, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n{body}", calls.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        // A freshly written script's first exec can take seconds on a loaded
        // Mac; run it once (logged as `--version`, a read-only question) so
        // the listing's bound measures the listing.
        let _ = std::process::Command::new(&path).arg("--version").output();
        path
    };
    let lms = script("lms", "echo 'LM Studio is not running' >&2\nexit 1\n");
    let tf = script(
        "tensorfold-native",
        "case \"$1\" in\n  --version) echo 'tensorfold-native 1.2.4';;\n  \
         capabilities) echo '{\"schema\":1,\"serve\":{\"flags\":{}}}';;\n  \
         models) echo '{\"schema\":1,\"models\":[{\"repo\":\"TF/m\"}]}';;\n  *) exit 9;;\nesac\n",
    );
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let port2 = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let p = tmp.path().join("profiles.json");
    fs::write(
        &p,
        format!(
            r#"{{"profiles":{{
                "a-lms":{{"models":[{{"id":"qwen","n_ctx":8192}}]}},
                "b-tf":{{"models":[{{"id":"TF/m","n_ctx":8192,"endpoint":"tf"}}]}},
                "c-api":{{"models":[{{"id":"gpt","endpoint":"api"}}]}},
                "d-tf":{{"models":[{{"id":"TF/other","n_ctx":8192,"endpoint":"tf2"}}]}}
            }},"endpoints":{{"tf":{{"managed":"tensorfold","port":{port}}},"tf2":{{"managed":"tensorfold","port":{port2}}},
                "api":{{"url":"https://h.example/v1"}}}}}}"#
        ),
    )
    .unwrap();
    let out = darkmux_cmd()
        .args(["profile", "list", "--json", "--profiles-file", p.to_str().unwrap()])
        .env("DARKMUX_LMS_BIN", &lms)
        .env("DARKMUX_TENSORFOLD_BIN", &tf)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["registry"]["profiles"]["b-tf"].is_object(), "the registry is printed as before: {v}");
    let rows = v["availability"].as_array().expect("an availability list");
    let row = |profile: &str| rows.iter().find(|r| r["profile"] == profile).unwrap_or_else(|| panic!("{profile}: {v}"));
    assert_eq!(row("a-lms")["state"], "unknown", "{v}");
    assert!(row("a-lms")["reason"].as_str().unwrap().contains("LM Studio did not answer"), "{v}");
    assert_eq!((row("a-lms")["engine"].as_str(), row("a-lms")["endpoint"].as_str()), (Some("lmstudio"), None));
    assert_eq!(row("b-tf")["state"], "startable", "{v}");
    assert_eq!(row("b-tf")["reason"], serde_json::Value::Null);
    assert_eq!((row("b-tf")["engine"].as_str(), row("b-tf")["endpoint"].as_str()), (Some("tensorfold"), Some("tf")));
    assert_eq!(row("b-tf")["model"], "TF/m");
    assert_eq!(row("c-api")["state"], "external", "{v}");
    assert_eq!(row("c-api")["engine"], serde_json::Value::Null);
    // (#3574) An `unavailable` carries its dispatch code; no other state does.
    assert_eq!((row("d-tf")["state"].as_str(), row("d-tf")["code"].as_str()), (Some("unavailable"), Some("model_start_failed")), "{v}");
    for profile in ["a-lms", "b-tf", "c-api"] {
        assert!(row(profile).get("code").is_none(), "{profile}: {v}");
    }
    let log = fs::read_to_string(&calls).unwrap();
    for line in log.lines() {
        let read_only = ["lms ps", "lms ls", "lms --version", "lms server status --json", "tensorfold-native --version", "tensorfold-native capabilities", "tensorfold-native models"];
        // `serve --help` prints the usage and exits; `serve <model>` would start a server.
        let usage = line.trim_end() == "tensorfold-native serve --help";
        assert!(usage || read_only.iter().any(|r| line.starts_with(r)), "a listing asks only read-only questions: {line}");
    }
}

/// (#3466 review) `profile list --json` reads the dispatch preflight: a
/// registry it refuses (an `engine_args` flag darkmux sets itself) makes
/// every model `unavailable`, naming why.
#[test]
fn profile_list_json_reads_the_dispatch_preflight() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(
        &p,
        r#"{"profiles":{"a":{"models":[{"id":"qwen","n_ctx":8192}]},
            "t":{"models":[{"id":"TF/m","n_ctx":8192,"endpoint":"tf","engine_args":["--port","9"]}]}},
            "endpoints":{"tf":{"managed":"tensorfold","port":18095}}}"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .args(["profile", "list", "--json", "--profiles-file", p.to_str().unwrap()])
        .env("DARKMUX_LMS_BIN", "/nonexistent/lms")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for row in v["availability"].as_array().unwrap() {
        assert_eq!(row["state"], "unavailable", "{row}");
        assert!(row["reason"].as_str().unwrap().contains("engine_args"), "{row}");
    }
}

/// (#3466 review) `profile list --json` leaves no probe behind: an `lms`
/// that never answers is killed when the listing stops waiting for it, and
/// the CLI exits only after that, so no child outlives the command.
#[test]
fn profile_list_json_leaves_no_probe_running() {
    let tmp = TempDir::new().unwrap();
    let pids = tmp.path().join("pids");
    let lms = tmp.path().join("lms");
    fs::write(&lms, format!("#!/bin/sh\necho $$ >> '{}'\nexec sleep 37\n", pids.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&lms, fs::Permissions::from_mode(0o755)).unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, r#"{"profiles":{"a":{"models":[{"id":"qwen","n_ctx":8192}]}}}"#).unwrap();
    // The kill and the exit race, so one run proves little: five do.
    for _ in 0..5 {
        let out = darkmux_cmd()
            .args(["profile", "list", "--json", "--profiles-file", p.to_str().unwrap()])
            .env("DARKMUX_LMS_BIN", &lms)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["availability"][0]["state"], "unknown", "{v}");
    }
    let started: Vec<String> = fs::read_to_string(&pids).unwrap_or_default().lines().map(str::to_string).collect();
    assert!(!started.is_empty(), "the fake lms ran");
    for pid in started {
        let alive = std::process::Command::new("kill").args(["-0", &pid]).status().unwrap().success();
        assert!(!alive, "lms probe {pid} outlived `profile list --json`");
    }
}

// `lab loop` rejects an out-of-range adaptive-trigger ratio before any
// dispatch, loudly (a trust-the-bench surface). No model is touched.
#[test]
fn lab_loop_rejects_an_out_of_range_compact_threshold_ratio() {
    darkmux_cmd()
        .args(["lab", "loop", "quick-q", "--compact-threshold-ratio", "5"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--compact-threshold-ratio 5 is out of range"));
}

/// `--execution` takes the `exec-...` id `dispatch` prints. A session-shaped
/// value is a usage error (exit 2) on every verb that has the flag, naming
/// what the flag wants; it never reaches the flow trail.
#[test]
fn execution_flags_refuse_a_session_shaped_value() {
    let session = "run-a.adhoc.coder.x";
    let cases: [&[&str]; 5] = [
        &["flow", "tail", "--execution", session],
        &["finding", "list", "--execution", session],
        &["flow", "note", "--text", "t", "--execution", session],
        &["memory", "correction", "list", "--execution", session],
        &["flow", "tier-decision", "--decision", "direct", "--reasoning", "r", "--execution", session],
    ];
    for args in cases {
        darkmux_cmd()
            .args(args)
            .assert()
            .code(2)
            .stderr(
                predicate::str::contains("is not a role execution id")
                    .and(predicate::str::contains("pass the `exec-...` id that `darkmux dispatch` prints")),
            );
    }
}

/// (#2954) A non-UTF-8 argument alongside a bad flag is clap's usage error
/// (exit 2), never a panic (101) from decoding argv.
#[cfg(unix)]
#[test]
fn a_non_utf8_argument_with_a_bad_flag_is_a_usage_error_not_a_panic() {
    use std::os::unix::ffi::OsStrExt;
    let bad = std::ffi::OsStr::from_bytes(b"m\xff");
    darkmux_cmd()
        .arg("dispatch")
        .arg("coder")
        .arg(bad)
        .arg("--bogus")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("panicked").not());
}

/// `profile scan` lists the LM Studio LLMs no profile covers, each with a
/// suggested task class and a draft command, and exits 0. A model whose
/// size LM Studio does not report is suggested the `fast` class. Driven
/// against a fake `lms`; nothing here touches the operator's LM Studio.
#[test]
fn profile_scan_lists_uncovered_llms_and_exits_zero() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let fake = tmp.path().join("fake-lms");
    fs::write(
        &fake,
        r#"#!/bin/sh
[ "$1" = "ls" ] || exit 1
cat <<'EOF'
[{"modelKey":"model-a","type":"llm","paramsString":"7B","sizeBytes":4000000000},
 {"modelKey":"mystery-model","type":"llm"},
 {"modelKey":"nomic-embed","type":"embedding"}]
EOF
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", &fake)
        .args(["profile", "scan", "--profiles-file", p.to_str().unwrap()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("2 model(s) in LMStudio, 1 not yet in any profile"), "{stdout}");
    assert!(stdout.contains("--model mystery-model --task-class fast"), "{stdout}");
    assert!(!stdout.contains("--model model-a"), "a covered model is not suggested: {stdout}");
    assert!(!stdout.contains("nomic-embed"), "a non-LLM is not listed: {stdout}");
}

/// (#316 stage 3.3) `profile scan`'s whole stdout, byte for byte, from a
/// catalog that reaches every branch of each uncovered model's block: a
/// display name, an id without one, a derived-name collision, a MoE that
/// draws a compactor, and a model not trained for tool use. Pinned before
/// its listing moved behind the engine facade, so the move is proven to
/// print exactly what the direct `lms ls` call printed.
#[test]
fn profile_scan_prints_each_catalog_entry_exactly() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let fake = tmp.path().join("fake-lms");
    fs::write(
        &fake,
        r#"#!/bin/sh
[ "$1" = "ls" ] || exit 1
cat <<'EOF'
[{"modelKey":"model-a","type":"llm","paramsString":"7B","sizeBytes":4000000000},
 {"modelKey":"unsloth/Qwen-7B","displayName":"Qwen 7B","publisher":"unsloth","type":"llm","paramsString":"7B","architecture":"qwen2","sizeBytes":5368709120,"maxContextLength":32768,"trainedForToolUse":true},
 {"modelKey":"lmstudio-community/Qwen-7B","type":"llm","paramsString":"7B","architecture":"qwen2","sizeBytes":5368709120,"maxContextLength":131072,"trainedForToolUse":true},
 {"modelKey":"big-moe-35b-a3b","type":"llm","paramsString":"35B-A3B","architecture":"qwen3moe","sizeBytes":21474836480,"maxContextLength":32000,"trainedForToolUse":true},
 {"modelKey":"mystery-model","type":"llm"},
 {"modelKey":"nomic-embed","type":"embedding"}]
EOF
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", &fake)
        .args(["profile", "scan", "--profiles-file", p.to_str().unwrap()])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let moe = darkmux_profiles::engine::ModelMeta {
        model_key: "big-moe-35b-a3b".into(),
        display_name: String::new(),
        publisher: String::new(),
        size_bytes: 21474836480,
        params_string: Some("35B-A3B".into()),
        architecture: Some("qwen3moe".into()),
        max_context_length: Some(32000),
        trained_for_tool_use: true,
        model_type: "llm".into(),
        load_names: Vec::new(),
    };
    let moe_compactor = darkmux_heuristics::suggest_profile(&moe, darkmux_heuristics::TaskClass::Long)
        .compactor
        .map(|c| format!("{} @ {}", c.model_id, c.n_ctx))
        .unwrap_or_else(|| "none".into());
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let collides = "    ⚠ derived name `qwen-7b-fast` collides with another uncovered model — \
                    customize the name when drafting (publisher prefix gets stripped)\n";
    let expected = [
        "darkmux profile scan — 5 model(s) in LMStudio, 4 not yet in any profile\n",
        "\n",
        "✓ Qwen 7B\n",
        "    id=unsloth/Qwen-7B  params=7B  arch=Dense  size=5.0GB  maxCtx=32768\n",
        "    suggested task class: `fast` (n_ctx=32000, compactor=none)\n",
        collides,
        "    draft: `darkmux profile draft qwen-7b-fast --model unsloth/Qwen-7B --task-class fast`\n",
        "\n",
        "✓ lmstudio-community/Qwen-7B\n",
        "    id=lmstudio-community/Qwen-7B  params=7B  arch=Dense  size=5.0GB  maxCtx=131072\n",
        "    suggested task class: `fast` (n_ctx=32000, compactor=none)\n",
        collides,
        "    draft: `darkmux profile draft qwen-7b-fast --model lmstudio-community/Qwen-7B --task-class fast`\n",
        "\n",
        "✓ big-moe-35b-a3b\n",
        "    id=big-moe-35b-a3b  params=35B-A3B  arch=Moe  size=20.0GB  maxCtx=32000\n",
        // The model's own 32000 cap binds on every host: the heuristics'
        // RAM-sized context (262144 on a 128 GB Mac, 64000 on a CI runner)
        // would otherwise make this line machine-dependent. The compactor
        // pairing is the host's heuristics provider's call (a 128 GB Apple
        // Silicon Mac pairs one, a Linux runner does not), so it is asked of
        // that provider rather than written in.
        &format!("    suggested task class: `long` (n_ctx=32000, compactor={moe_compactor})\n"),
        "    draft: `darkmux profile draft big-moe-35b-a3b-long --model big-moe-35b-a3b --task-class long`\n",
        "\n",
        "⚠ mystery-model\n",
        "    id=mystery-model  params=?  arch=Unknown  size=0.0GB  maxCtx=0\n",
        "    suggested task class: `fast` (n_ctx=32000, compactor=none)\n",
        "    ⚠ NOT marked trainedForToolUse — agentic dispatch may be unreliable\n",
        "    draft: `darkmux profile draft mystery-model-fast --model mystery-model --task-class fast`\n",
        "\n",
    ]
    .concat();
    assert_eq!(stdout, expected);
}

#[test]
fn profile_list_errors_when_config_missing() {
    let mut cmd = darkmux_cmd();
    cmd.args(["profile", "list", "--profiles-file", "/no/such/path.json"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("registry not found")
                .or(predicate::str::contains("no profile registry")),
        );
}

// (#2664) A relative DARKMUX_HOME names a different root in every directory,
// so a command refuses to start, naming the absolute form it meant here;
// `config` is refused too (it would write config.json under that root).
#[test]
fn a_relative_darkmux_home_refuses_to_start() {
    let tmp = tempfile::TempDir::new().unwrap();
    for args in [&["run", "list"][..], &["config", "get", "runtime.inactivity_timeout_seconds"][..]] {
        let mut cmd = darkmux_cmd();
        cmd.current_dir(tmp.path())
            .env("DARKMUX_HOME", ".dmrel")
            .args(args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("DARKMUX_HOME is a relative path (.dmrel)"));
    }
    assert!(!tmp.path().join(".dmrel").exists(), "nothing was written under the relative root");
}

// (#1426) The retired top-level spellings now fail with an unknown-subcommand
// error (no compat alias — pre-2.0 clean removal).
#[test]
fn retired_top_level_profiles_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("profiles")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

#[test]
fn retired_top_level_scan_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("scan")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

#[test]
fn retired_top_level_pr_review_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("pr-review")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

#[test]
fn retired_top_level_notebook_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("notebook")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

/// (4.0) `mission migrate` (the pre-#148 flat-layout migration) is gone, with
/// no alias: an operator on the flat layout runs it on 3.x before upgrading.
#[test]
fn retired_mission_migrate_verb_is_unknown() {
    let tmp = TempDir::new().unwrap();
    darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .args(["mission", "migrate"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand 'migrate'"));
}

/// (#1426 phase 2) The `skills` top-level verb retired — `init` is the one
/// setup/refresh verb (it refreshes the bundled darkmux-* skills on re-run,
/// and `darkmux doctor` flags stale ones). The spelling has NO compat alias,
/// so clap rejects it as an unknown subcommand.
#[test]
fn retired_top_level_skills_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("skills")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

/// (#1426 ship-2) The `crew` family retired ENTIRELY: phase 2 promoted
/// `dispatch` to a top-level verb, and the crew REGISTRY dissolved (a crew is
/// a derived view of a mission's resourcing), taking the registry-read verbs
/// (`crew list`/`show`/`index`) with it. Every crew spelling — the bare family
/// and each old sub-verb — is now an unknown TOP-LEVEL verb with no compat
/// alias (pre-2.0 clean removal).
#[test]
fn retired_crew_family_is_unknown_entirely() {
    for args in [
        vec!["crew"],
        vec!["crew", "dispatch", "code-reviewer"],
        vec!["crew", "list"],
        vec!["crew", "show", "review-deep"],
        vec!["crew", "index", "status"],
    ] {
        let mut cmd = darkmux_cmd();
        cmd.args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("unrecognized subcommand").or(
                predicate::str::contains("unexpected argument"),
            ));
    }
}

/// (#1426, decision 17) The replacement surface EXISTS: `memory` carries both
/// kinds, `memory lesson` keeps all seven of the retired family's sub-verbs
/// (behavior + flags unchanged — the verb moved, nothing else), and
/// `memory correction` is read-only (a `list` and no write verb, since
/// corrections are recorded by the review path, never hand-authored).
/// The retirement test above only proves the OLD spelling is gone; this proves
/// the new one landed, so a rename that dropped a sub-verb can't pass both.
#[test]
fn memory_family_carries_both_kinds() {
    let help = |args: &[&str]| -> String {
        let out = darkmux_cmd()
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let memory = help(&["memory"]);
    for kind in ["lesson", "correction"] {
        assert!(memory.contains(kind), "memory --help lists `{kind}`: {memory}");
    }

    let lesson = help(&["memory", "lesson"]);
    for sub in ["add", "list", "edit", "remove", "export", "import", "recall"] {
        assert!(
            lesson.contains(sub),
            "memory lesson --help keeps the retired family's `{sub}`: {lesson}"
        );
    }

    let correction = help(&["memory", "correction"]);
    assert!(correction.contains("list"), "{correction}");
    // Read-only by construction (#849): the review path records corrections as
    // flow notes, so a write verb here would be inventing a surface.
    for write_verb in ["add", "edit", "remove", "import"] {
        assert!(
            !correction.contains(&format!("  {write_verb} ")),
            "memory correction stays read-only — no `{write_verb}`: {correction}"
        );
    }
}

/// (#1465) The `lab` second-level surface regrouped: the flat plural-noun
/// leaves (`lab runs`/`lab workloads`/`lab fixtures`), the flat run leaves
/// (`lab inspect`/`lab compare`), the flat fixture-mutation leaves
/// (`lab register`/`lab unregister`), and the role-scoped snowflake
/// (`lab review-bench`) all retired into kind-families (`lab run {list,
/// inspect,compare}`, `lab workload list`, `lab fixture {list,register,
/// unregister}`). `lab` survives, so each is an
/// unknown SUB-verb within the surviving family. No compat alias (pre-2.0
/// clean removal).
#[test]
fn retired_lab_flat_subverbs_are_unknown() {
    for args in [
        vec!["lab", "runs"],
        vec!["lab", "workloads"],
        vec!["lab", "fixtures"],
        vec!["lab", "inspect", "some-run"],
        vec!["lab", "compare", "a", "b"],
        vec!["lab", "register", "/some/path"],
        vec!["lab", "unregister", "some-name"],
        vec!["lab", "review-bench"],
    ] {
        let mut cmd = darkmux_cmd();
        cmd.args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("unrecognized subcommand").or(
                predicate::str::contains("unexpected argument"),
            ));
    }
}

/// (#1465) The replacement `lab` surface EXISTS: `lab --help` lists the new
/// kind-families, and each family's `--help` keeps its members. The retirement
/// test above only proves the OLD spellings are gone; this proves the new ones
/// landed, so a regroup that dropped a member can't pass both.
#[test]
fn lab_kind_families_carry_their_members() {
    let help = |args: &[&str]| -> String {
        let out = darkmux_cmd()
            .args(args)
            .arg("--help")
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    let lab = help(&["lab"]);
    for family in ["run", "workload", "fixture"] {
        assert!(lab.contains(family), "lab --help lists `{family}`: {lab}");
    }

    // `lab run` is the launcher only; the recorded-run verbs are `run`'s.
    let lab_run = help(&["lab", "run"]);
    assert!(
        lab_run.to_lowercase().contains("workload"),
        "lab run --help names the workload positional: {lab_run}"
    );
    for sub in ["inspect", "compare", "stats"] {
        assert!(!lab_run.contains(&format!("  {sub} ")), "lab run --help has no `{sub}` sub-verb: {lab_run}");
    }
    let run = help(&["run"]);
    for sub in ["list", "inspect", "stats", "compare"] {
        assert!(run.contains(sub), "run --help carries `{sub}`: {run}");
    }

    let workload = help(&["lab", "workload"]);
    assert!(workload.contains("list"), "lab workload --help has `list`: {workload}");

    let fixture = help(&["lab", "fixture"]);
    for sub in ["list", "register", "unregister"] {
        assert!(fixture.contains(sub), "lab fixture --help keeps `{sub}`: {fixture}");
    }
}

/// (#1463) The `phase` top-level verb family retired ENTIRELY: `estimate` +
/// `review` + the `start`/`complete`/`abandon` lifecycle trio. Every spelling —
/// the bare family and each old sub-verb — is now an unknown TOP-LEVEL verb with
/// no compat alias (pre-2.0 clean removal).
#[test]
fn retired_phase_family_is_unknown_entirely() {
    for args in [
        vec!["phase"],
        vec!["phase", "estimate", "spec.json"],
        vec!["phase", "review"],
        vec!["phase", "start", "s1"],
        vec!["phase", "complete", "s1"],
        vec!["phase", "abandon", "s1"],
    ] {
        let mut cmd = darkmux_cmd();
        cmd.args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("unrecognized subcommand").or(
                predicate::str::contains("unexpected argument"),
            ));
    }
}

/// (#1463) `mission ship` retired (the frontier does git/gh by hand, then
/// `mission finalize`) and `mission close` renamed to `mission finalize`. Both
/// old spellings are now unknown SUB-verbs within the surviving `mission`
/// family. No compat alias (pre-2.0 clean removal).
#[test]
fn retired_mission_ship_and_close_subverbs_are_unknown() {
    for args in [
        vec!["mission", "ship", "some-mission"],
        vec!["mission", "close", "some-mission"],
    ] {
        let mut cmd = darkmux_cmd();
        cmd.args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains("unrecognized subcommand").or(
                predicate::str::contains("unexpected argument"),
            ));
    }
}

/// (#1463, #2954) The replacement surface EXISTS: the `mission` family lists
/// `launch` and the two whole-mission terminals `finalize` and `abort`, while
/// `ship`/`close` (#1463) and the hand-built verbs `add-phase`/`dispatch`/
/// `start`/`pause`/`resume` (#2954) are gone. A change that dropped a
/// terminal or re-added a retired verb can't pass both this and the
/// retirement tests above.
#[test]
fn mission_family_has_launch_finalize_abort_but_no_retired_verb() {
    let out = darkmux_cmd()
        .args(["mission", "--help"])
        .output()
        .expect("mission --help runs");
    let help = String::from_utf8_lossy(&out.stdout);
    let mut verbs: Vec<String> = Vec::new();
    let mut in_commands = false;
    for line in help.lines() {
        if line.trim_start().starts_with("Commands:") {
            in_commands = true;
            continue;
        }
        if !in_commands {
            continue;
        }
        if line.trim().is_empty() || line.starts_with("Options:") {
            break;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 || indent > 3 {
            continue; // section header or a wrapped description line
        }
        if let Some(tok) = line.split_whitespace().next() {
            if tok.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                verbs.push(tok.to_string());
            }
        }
    }
    for present in ["launch", "finalize", "abort"] {
        assert!(
            verbs.iter().any(|v| v == present),
            "mission help must list `{present}`; parsed verbs: {verbs:?}"
        );
    }
    for gone in ["ship", "close", "add-phase", "dispatch", "start", "pause", "resume"] {
        assert!(
            !verbs.iter().any(|v| v == gone),
            "the `mission {gone}` verb must stay retired; parsed verbs: {verbs:?}"
        );
    }
}

/// (#1426 ship-4) VERBPAT drift guard: the `mission` family exposes NO `run`
/// subcommand after the collapse, but DOES keep `launch`. Anchored on the exact
/// command-column token so it never false-matches `mission launch` (the
/// two-word `mission run` anchor the ship-4 coverage directive names). Re-adding
/// `MissionCmd::Run` would list `run` in the help and fail this.
#[test]
fn mission_run_verb_absent_from_help_but_launch_present() {
    let out = darkmux_cmd()
        .args(["mission", "--help"])
        .output()
        .expect("mission --help runs");
    let help = String::from_utf8_lossy(&out.stdout);
    // Collect the command-name column under the "Commands:" section — the
    // verb token sits at a shallow (<=3 space) indent; wrapped description
    // lines sit deeper and are skipped, so we never read a description word.
    let mut in_commands = false;
    let mut verbs: Vec<String> = Vec::new();
    for line in help.lines() {
        if line.trim_start().starts_with("Commands:") {
            in_commands = true;
            continue;
        }
        if !in_commands {
            continue;
        }
        if line.trim().is_empty() || line.starts_with("Options:") {
            break;
        }
        let indent = line.len() - line.trim_start().len();
        if indent == 0 || indent > 3 {
            continue; // section header or a wrapped description line
        }
        if let Some(tok) = line.split_whitespace().next() {
            if tok.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
                verbs.push(tok.to_string());
            }
        }
    }
    assert!(
        verbs.iter().any(|v| v == "launch"),
        "mission help must list `launch`; parsed verbs: {verbs:?}"
    );
    assert!(
        !verbs.iter().any(|v| v == "run"),
        "the `mission run` verb must stay retired (#1426 ship-4); parsed verbs: {verbs:?}"
    );
}

// (#1860) `mission config list`/`show` wiring — help-level presence plus one
// real end-to-end invocation of each, isolated via `DARKMUX_HOME` so the
// user tier is empty and deterministic (the on-disk `templates/builtin/`
// tier still resolves from cwd, and the two embedded built-ins always
// resolve regardless of either).

#[test]
fn mission_help_lists_config() {
    let out = darkmux_cmd()
        .args(["mission", "--help"])
        .output()
        .expect("mission --help runs");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(
        help.lines().any(|l| l.trim_start().starts_with("config")),
        "mission help must list `config` (#1860); got:\n{help}"
    );
}

#[test]
fn mission_config_help_lists_list_and_show() {
    let out = darkmux_cmd()
        .args(["mission", "config", "--help"])
        .output()
        .expect("mission config --help runs");
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("list"), "got:\n{help}");
    assert!(help.contains("show"), "got:\n{help}");
}

#[test]
fn mission_config_list_json_includes_the_two_embedded_builtins() {
    let tmp = TempDir::new().unwrap();
    let out = darkmux_cmd()
        // (merge-gate CONSIDER 5) `DARKMUX_HOME` isolates config.json +
        // profiles.json + mission-configs all at once (never the
        // operator's real `~/.darkmux`); `DARKMUX_LMS_BIN=/usr/bin/true`
        // means `lms ps --json` never shells to a real LMStudio.
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "config", "list", "--json"])
        .output()
        .expect("mission config list --json runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    let configs = v["configs"].as_array().expect("configs is an array");
    let ids: Vec<&str> = configs.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"review"), "got ids: {ids:?}");
    assert!(ids.contains(&"coder-phase"), "got ids: {ids:?}");
    for c in configs {
        assert!(c.get("error").is_some(), "every row must carry an `error` key even when null");
    }
}

#[test]
fn mission_config_show_review_names_every_phase_and_flags_unconstructible_kinds() {
    let tmp = TempDir::new().unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "config", "show", "review", "--json"])
        .output()
        .expect("mission config show review --json runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let v: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(v["id"], "review");
    let phase_ids: Vec<&str> =
        v["phases"].as_array().unwrap().iter().map(|p| p["id"].as_str().unwrap()).collect();
    assert_eq!(phase_ids, vec!["plan", "review", "summarize", "create-mods", "deliver"]);
    // Every step review.json declares is a real registered kind (Tier 1 +
    // the review Tier 3 kinds) — none should be flagged unconstructible.
    for phase in v["phases"].as_array().unwrap() {
        for task in phase["tasks"].as_array().unwrap() {
            for step in task["steps"].as_array().unwrap() {
                assert_eq!(
                    step["constructible"], true,
                    "step {:?} in the built-in review config must be constructible",
                    step
                );
            }
        }
    }
}

/// (#316 stage 3.2) `mission config show`'s residency reads what LM Studio
/// reports: a fake `lms ps` with the profile's model resident under its
/// darkmux identifier at a sufficient window shows the reviewer `loaded`,
/// and an `lms` that cannot run shows the residency block unavailable,
/// never an empty listing.
#[test]
fn mission_config_show_residency_reads_the_engines_listing() {
    let tmp = TempDir::new().unwrap();
    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{"profiles":{"work":{"models":[{"id":"m","n_ctx":4096}]}},"default_profile":"work"}"#,
    )
    .unwrap();
    let fake = write_fake_lms_ps(
        tmp.path(),
        r#"[{"identifier":"darkmux:m","modelKey":"m","status":"idle","contextLength":8192}]"#,
    );
    let show = |lms: &std::path::Path| {
        let out = darkmux_cmd()
            .env("DARKMUX_HOME", tmp.path())
            .env("DARKMUX_LMS_BIN", lms)
            .args(["mission", "config", "show", "review", "--json", "--profiles-file"])
            .arg(&profiles_path)
            .output()
            .expect("mission config show review --json runs");
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
        let reviewer = v["phases"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["tasks"].as_array().unwrap())
            .find_map(|t| (t["role"]["role_id"] == "reviewer").then(|| t["role"].clone()))
            .expect("a reviewer task must be present");
        (v["residency"]["available"].clone(), reviewer["residency"].clone())
    };
    let (available, reviewer) = show(&fake);
    assert_eq!(available, true);
    assert_eq!(reviewer, "loaded");

    let (available, reviewer) = show(&tmp.path().join("no-such-lms"));
    assert_eq!(available, false);
    assert_eq!(reviewer, "unavailable");
}

/// (#2310 P4c-2 review item 3 — proven; #2404 P4d round 3: `bundler`, the
/// shipped `review.json` input this test originally used, was removed
/// outright, so the test was retargeted to review's `mode` input; the
/// post-#2431 fix loop then deleted `mode` too — see review.json's own
/// `inputs` doc — once nothing turned out to pass it. Retargeting a THIRD
/// time to some other shipped config's ignored input would just repeat the
/// same fragility, so this test now plants its OWN synthetic config with
/// one `ignored: true` input, same as `an_ignored_input_no_step_references_
/// is_clean` does at the unit level in `mission_config/inputs.rs` — the
/// rendering this proves has nothing to do with WHICH config declares the
/// input.) `mission config show` must render an ignored input's
/// `ignored`/`ignored_reason` — both in `--json` (typed fields, always
/// present) and in the text form (`(optional, ignored: <reason>)`), so an
/// operator sees the same signal launch-time gives without having to
/// launch first.
#[test]
fn mission_config_show_renders_an_ignored_input() {
    let tmp = TempDir::new().unwrap();
    let config_dir = tmp.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "ignored-input-test",
        "name": "Ignored Input Test",
        "schema_version": "3.1",
        "inputs": [
            {
                "name": "legacy_flag",
                "description": "kept for CLI-surface parity; nothing in this document reads it",
                "required": false,
                "ignored": true,
                "ignored_reason": "no step in this document consumes it"
            },
            {"name": "message", "description": "the noop step's own config value", "required": true}
        ],
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{"id": "s1", "kind": "procedural.noop", "config": {"output": "{{message}}"}}]
            }]
        }]
    }"#;
    fs::write(config_dir.join("ignored-input-test.json"), config_json).unwrap();

    let json_out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .args(["mission", "config", "show", "ignored-input-test", "--json"])
        .output()
        .expect("mission config show ignored-input-test --json runs");
    assert!(json_out.status.success(), "stderr: {}", String::from_utf8_lossy(&json_out.stderr));
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&json_out.stdout)).expect("valid JSON");
    let legacy = v["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == serde_json::json!("legacy_flag"))
        .expect("the legacy_flag input is listed");
    assert_eq!(legacy["ignored"], serde_json::json!(true), "{legacy}");
    let reason = legacy["ignored_reason"].as_str().expect("a reason string");
    assert!(!reason.is_empty(), "{legacy}");

    let text_out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .args(["mission", "config", "show", "ignored-input-test"])
        .output()
        .expect("mission config show ignored-input-test runs");
    assert!(text_out.status.success(), "stderr: {}", String::from_utf8_lossy(&text_out.stderr));
    let text = String::from_utf8_lossy(&text_out.stdout);
    assert!(
        text.contains(&format!("legacy_flag (optional, ignored: {reason})")),
        "text output must render the ignored form:\n{text}"
    );

    // A LIVE (non-ignored) input on the same config must NOT get the
    // ignored suffix.
    assert!(
        text.contains("message (required)\n") || text.contains("message (required,"),
        "a live input keeps the plain form:\n{text}"
    );
    assert!(
        !text.contains("message (required, ignored"),
        "a live input must never render an ignored suffix:\n{text}"
    );
}

#[test]
fn mission_config_show_unknown_id_exits_nonzero_with_hint() {
    let tmp = TempDir::new().unwrap();
    darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "config", "show", "totally-not-a-real-config"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not found"));
}

/// (merge-gate MUST-FIX 3; #2310 P4d) `--param <role>=<profile>` no longer
/// applies as a launch binding on ANY route — the review route was the only
/// launcher that did, and it retired with the bespoke funnel. `show` must
/// mirror that: the override is reported as ignored, with a warning, and the
/// role still resolves through the registry's own binding.
#[test]
fn mission_config_show_review_param_override_is_reported_ignored_with_a_warning() {
    let tmp = TempDir::new().unwrap();
    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{"profiles":{"deep":{"models":[{"id":"m-deep","n_ctx":8000}]}},"default_profile":"deep"}"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "config",
            "show",
            "review",
            "--json",
            "--profiles-file",
            profiles_path.to_str().unwrap(),
            "--param",
            "reviewer=deep",
        ])
        .output()
        .expect("runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let warnings = v["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("ignored")),
        "an override no launcher applies must be reported, not silently honored: {warnings:?}"
    );
    let reviewer_role = v["phases"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["tasks"].as_array().unwrap())
        .find_map(|t| {
            let r = &t["role"];
            (r["role_id"] == "reviewer").then(|| r.clone())
        })
        .expect("a reviewer task must be present");
    assert_ne!(
        reviewer_role["provenance"], "overridden",
        "no launcher applies --param role overrides any more: {reviewer_role}"
    );
}

/// (merge-gate MUST-FIX 3, end to end) `mission launch` never converts
/// `--param <role>=<profile>` into a binding for a NON-review-route config
/// (coder-phase's `--param role=<id>` is a different knob entirely). `show`
/// must neuter the override and warn, not silently apply it.
#[test]
fn mission_config_show_coder_phase_param_is_neutered_with_warning() {
    let tmp = TempDir::new().unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "config",
            "show",
            "coder-phase",
            "--json",
            "--param",
            "coder=deep",
        ])
        .output()
        .expect("runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let warnings = v["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap().contains("ignored")),
        "got warnings: {warnings:?}"
    );
    let coder_role = v["phases"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["tasks"].as_array().unwrap())
        .find_map(|t| {
            let r = &t["role"];
            (r["role_id"] == "coder").then(|| r.clone())
        })
        .expect("coder task must be present");
    assert_ne!(
        coder_role["provenance"], "overridden",
        "a non-review-route config must never claim the overridden provenance from --param"
    );
}

/// (merge-gate CONSIDER 7) Mirrors `machine_status_explicit_bad_profiles_file_errors_loudly`:
/// an EXPLICIT `--profiles-file` that fails to load errors loudly. Only
/// the no-arg default degrades.
#[test]
fn mission_config_show_explicit_bad_profiles_file_errors_loudly() {
    let tmp = TempDir::new().unwrap();
    darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "config",
            "show",
            "review",
            "--profiles-file",
            "/no/such/path.json",
        ])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("registry not found")
                .or(predicate::str::contains("no profile registry"))
                .or(predicate::str::contains("profiles-file")),
        );
}

// (#1426 phase 3) `swap`, `status`, `model`, `fleet`, and `recommendations`
// all retired as top-level verbs with NO compat alias (pre-2.0 clean removal).
// `swap` (the second residency writer) is gone entirely; `status`/`model`/
// `fleet` folded into the `machine` family.
#[test]
fn retired_top_level_recommendations_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("recommendations").assert().failure().stderr(
        predicate::str::contains("unrecognized subcommand")
            .or(predicate::str::contains("unexpected argument")),
    );
}

// (#1426) The `machine` family is present. `machine status` (absorbs the
// retired `status`) shows the matching-profile line; bare `machine` routes to
// `machine status` (one code path, no separate overview render).
#[test]
fn machine_status_runs_with_explicit_profiles() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let mut cmd = darkmux_cmd();
    cmd.env("DARKMUX_LMS_BIN", "/usr/bin/true");
    cmd.args(["machine", "status", "--profiles-file", p.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("darkmux-managed"))
        .stdout(predicate::str::contains("matches"));
}

#[test]
fn bare_machine_routes_to_status() {
    let mut cmd = darkmux_cmd();
    cmd.env("DARKMUX_LMS_BIN", "/usr/bin/true");
    cmd.arg("machine")
        .assert()
        .success()
        .stdout(predicate::str::contains("darkmux-managed"));
}

/// (#1426) `machine status --json` emits the machine-readable shape the
/// frontier orchestrator parses: ownership groups plus the absorbed `status`
/// verb's `matching_profiles` + `registry` provenance keys.
#[test]
fn machine_status_json_carries_matching_profiles_and_registry_keys() {
    let tmp = TempDir::new().unwrap();
    let p = tmp.path().join("profiles.json");
    fs::write(&p, fixture_json()).unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "machine",
            "status",
            "--json",
            "--profiles-file",
            p.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    for key in ["managed", "user_state", "matching_profiles", "registry"] {
        assert!(json.get(key).is_some(), "missing `{key}` in: {json}");
    }
    assert!(json["matching_profiles"].is_array());
}

/// (#1426 gate fix) An EXPLICIT `--profiles-file` that doesn't load errors
/// loudly — the retired `status` verb's behavior. Only the no-arg default
/// degrades to residents-without-match.
#[test]
fn machine_status_explicit_bad_profiles_file_errors_loudly() {
    let mut cmd = darkmux_cmd();
    cmd.env("DARKMUX_LMS_BIN", "/usr/bin/true");
    cmd.args(["machine", "status", "--profiles-file", "/no/such/path.json"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("registry not found")
                .or(predicate::str::contains("no profile registry"))
                .or(predicate::str::contains("profiles-file")),
        );
}

/// Serve `count` canned HTTP responses on an ephemeral loopback port,
/// then stop. Returns the bound `host:port`.
fn canned_http_peer(status_line: &'static str, body: &'static str, count: usize) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        for _ in 0..count {
            let Ok((mut stream, _)) = listener.accept() else { break };
            use std::io::{Read, Write};
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    addr
}

/// Register `id` at `addr` in a roster under a per-test DARKMUX_FLEET_FILE,
/// via the real `machine add` verb. Returns the roster file path.
fn roster_with_peer(tmp: &TempDir, id: &str, addr: &str) -> std::path::PathBuf {
    let fleet_file = tmp.path().join("fleet.json");
    darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        // Loopback fixtures stand in for peers here (#2924).
        .args(["machine", "add", id, "--address", addr, "--allow-loopback"])
        .assert()
        .success();
    fleet_file
}

/// (#2924) `machine add` refuses a loopback address end to end: argv parse,
/// the refusal on stderr, exit 2, and an untouched roster. The documented
/// self-registration recipe (`machine add <me> --address 127.0.0.1:8765`)
/// is what put a loopback entry in the Studio's roster, where no peer could
/// use it. `--allow-loopback` still writes it, for same-host test fleets.
#[test]
fn machine_add_refuses_a_loopback_address_unless_allowed() {
    let tmp = TempDir::new().unwrap();
    let fleet_file = tmp.path().join("fleet.json");
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .args(["machine", "add", "studio", "--address", "127.0.0.1:8765"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert_eq!(out.status.code(), Some(2), "refused add exits 2: {stderr}");
    assert!(
        stderr.contains("darkmux machine add studio --address <tailnet-dns-name>"),
        "the refusal names the fix: {stderr}"
    );
    assert!(!fleet_file.exists(), "a refused add must not write the roster");

    let out2 = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .args(["machine", "add", "studio", "--address", "127.0.0.1:8765", "--allow-loopback"])
        .output()
        .unwrap();
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    let roster = std::fs::read_to_string(&fleet_file).unwrap();
    assert!(roster.contains("127.0.0.1:8765"), "{roster}");
}

/// (#2924 MF-3) `machine list` builds this machine's own row from a local
/// card, never by dialing its roster address. The roster address is the
/// peer-facing DNS name, which in the hub guide's default topology (daemon on
/// loopback behind `tailscale serve --https=443`) answers nothing at :8765,
/// so the hub's own row used to read unreachable. Runs the real verb: the
/// roster address here is an unresolvable name, and the row still carries a
/// card.
#[test]
fn machine_list_builds_this_machines_row_from_a_local_card_and_never_dials_its_address() {
    let tmp = TempDir::new().unwrap();
    let fleet_file = tmp.path().join("fleet.json");
    std::fs::write(
        &fleet_file,
        r#"{"version":"2","machines":{"self-host":{"id":"self-host","address":"self-host.invalid","added_unix_ms":1}}}"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .env("DARKMUX_MACHINE_ID", "self-host")
        .env_remove("DARKMUX_REDIS_URL")
        .env("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9")
        .env("DARKMUX_LMS_BIN", "/nonexistent/lms")
        .args(["machine", "list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = &v["machines"][0];
    assert_eq!(row["entry"]["address"], "self-host.invalid", "the roster keeps the peer-facing name");
    assert_eq!(row["is_this_machine"], true);
    assert_eq!(row["liveness"], "live");
    assert_eq!(row["card"]["state"], "available", "{row}");
    assert_eq!(row["card"]["card"]["card_schema_version"], "1.5");
    assert_eq!(v["cache_ttl_ms"], 0, "the CLI's gather is not cached");
}

/// (#2924) `darkmux doctor` actually appends the fleet-roster rows. The
/// evaluators and the row builder are tested as pure functions; deleting the
/// one `report.checks.extend(fleet_cli::roster_doctor_checks())` line in
/// `cmd_doctor` would leave all of those green, so this runs the real verb
/// against a roster holding the Studio's loopback self entry.
#[test]
fn doctor_reports_a_loopback_roster_entry() {
    let tmp = TempDir::new().unwrap();
    let fleet_file = tmp.path().join("fleet.json");
    std::fs::write(
        &fleet_file,
        r#"{"version":"2","machines":{"studio":{"id":"studio","address":"127.0.0.1:8765","added_unix_ms":1}}}"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .env_remove("DARKMUX_REDIS_URL")
        .env("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9")
        .env("DARKMUX_LMS_BIN", "/nonexistent/lms")
        // The identity row is a note here (nothing is known against
        // `studio`), and a passing row prints only under --verbose.
        .args(["doctor", "--verbose"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("roster addresses"), "{stdout}");
    assert!(stdout.contains("`studio` at 127.0.0.1:8765"), "{stdout}");
    assert!(stdout.contains("roster identity"), "{stdout}");
}

/// (#2782 C4) The brew wrapper passes NO `--bind` / `--port`.
///
/// `packaging/homebrew/darkmux-serve-wrapped` is read by no test and no CI
/// job, so a later edit re-adding either flag would reintroduce #2765
/// invisibly, on the RECOMMENDED install path: a flag outranks every other
/// tier, so the wrapper would pin the built-in default on every launch and
/// `darkmux config set serve.port` could never take effect under `brew
/// services` — healthy daemon, silent wrong port, no error anywhere.
///
/// Asserts on the EXEC line rather than the whole file, because the flag
/// names appear throughout the comment block that explains why they are
/// gone, and a guard that forbade the strings outright would forbid the
/// explanation too.
#[test]
fn the_brew_wrapper_passes_no_bind_or_port_flag() {
    let wrapper = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packaging/homebrew/darkmux-serve-wrapped");
    let body = std::fs::read_to_string(&wrapper)
        .unwrap_or_else(|e| panic!("reading {}: {e}", wrapper.display()));
    let exec_lines: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("exec ") && l.contains("serve"))
        .collect();
    assert_eq!(
        exec_lines.len(),
        1,
        "exactly one exec line hands off to the daemon: {exec_lines:?}"
    );
    let exec = exec_lines[0];
    assert!(
        !exec.contains("--bind") && !exec.contains("--port"),
        "the wrapper must let `darkmux serve` resolve its own address (#2765): {exec}"
    );
    assert_eq!(
        exec, "exec \"$DARKMUX_BIN\" serve",
        "the handoff is the bare verb: {exec}"
    );
}

/// (#1426 gate fix) A peer whose daemon answers but can't reach LMStudio
/// (`lms_unreachable: true`) must NOT render as a healthy-empty machine —
/// residents are UNKNOWN, not zero. Loud message, exit 2.
#[test]
fn machine_status_remote_degraded_peer_is_not_healthy_empty() {
    let addr = canned_http_peer("200 OK", r#"{"models":[],"lms_unreachable":true,"generated_at_ms":1}"#, 1);
    let tmp = TempDir::new().unwrap();
    let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .args(["machine", "status", "peer1"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "degraded peer must exit 2");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("UNKNOWN"), "must say residents unknown: {stderr}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("exclusively darkmux's"),
        "must NOT render the healthy-empty view: {stdout}"
    );
}

/// (#316 stage 4.5) A peer whose engine does not report what it holds is
/// said to be so, exit 0: not unreachable (exit 2) and not an empty machine.
#[test]
fn machine_status_remote_engine_that_does_not_report_residency_says_so() {
    let body = r#"{"models":[],"lms_unreachable":true,"engine":{"name":"local-8080","reports_residency":false,"usable":true},"generated_at_ms":1}"#;
    let tmp = TempDir::new().unwrap();
    for json in [false, true] {
        let addr = canned_http_peer("200 OK", body, 1);
        let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
        let mut cmd = darkmux_cmd();
        cmd.env("DARKMUX_FLEET_FILE", &fleet_file).args(["machine", "status", "peer1"]);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(0), "stdout: {stdout} stderr: {}", String::from_utf8_lossy(&out.stderr));
        if json {
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(v["engine"]["reports_residency"], false, "{v}");
            assert_eq!(v["lms_unreachable"], true, "unknown, never empty: {v}");
        } else {
            assert!(stdout.contains("`local-8080` does not report which models it has loaded"), "{stdout}");
            assert!(!stdout.contains("exclusively darkmux's"), "not the empty-machine view: {stdout}");
        }
    }
}

/// (#316 review) A peer whose `engine` does not parse is refused, never read
/// as an LM Studio with nothing loaded.
#[test]
fn machine_status_remote_unreadable_engine_is_refused() {
    let body = r#"{"models":[],"lms_unreachable":false,"engine":{"name":7},"generated_at_ms":1}"#;
    let addr = canned_http_peer("200 OK", body, 1);
    let tmp = TempDir::new().unwrap();
    let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
    let out = darkmux_cmd().env("DARKMUX_FLEET_FILE", &fleet_file).args(["machine", "status", "peer1"]).output().unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("an engine this darkmux does not read"), "{stderr}");
}

/// (#316 review F1, F2) A residency that is not known for any reason but
/// "the engine does not report it" is a failure, exit 2: a setting that names
/// no usable engine here, and a peer whose engine read failed.
#[test]
fn machine_status_unknown_residents_that_are_not_by_design_exit_2() {
    let tmp = TempDir::new().unwrap();
    let registry = tmp.path().join("profiles.json");
    std::fs::write(&registry, r#"{"profiles":{"p":{"models":[{"id":"m"}]}},"endpoints":{"mlx":{"url":"http://127.0.0.1:1/v1"}}}"#).unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_PROFILES", &registry)
        .env("DARKMUX_DEFAULT_ENGINE", "nope")
        .args(["machine", "status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!((v["engine"]["usable"].clone(), v["lms_unreachable"].clone()), (serde_json::json!(false), serde_json::json!(true)), "{v}");

    // The daemon's answer when its engine read failed.
    let body = r#"{"models":[],"lms_unreachable":true,"engine":{"name":"lmstudio","reports_residency":true,"usable":true},"generated_at_ms":1}"#;
    let addr = canned_http_peer("200 OK", body, 1);
    let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
    let out = darkmux_cmd().env("DARKMUX_FLEET_FILE", &fleet_file).args(["machine", "status", "peer1"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("UNKNOWN"), "{}", String::from_utf8_lossy(&out.stderr));
}

/// (#316 stage 4.5) This machine on an engine that does not report what it
/// holds: exit 0, the engine named, not `lms_unreachable`.
#[test]
fn machine_status_local_engine_that_does_not_report_residency_says_so() {
    let tmp = TempDir::new().unwrap();
    let registry = tmp.path().join("profiles.json");
    std::fs::write(&registry, r#"{"profiles":{"p":{"models":[{"id":"m"}]}},"endpoints":{"mlx":{"url":"http://127.0.0.1:1/v1"}}}"#).unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_PROFILES", &registry)
        .env("DARKMUX_DEFAULT_ENGINE", "mlx")
        .args(["machine", "status", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["engine"], serde_json::json!({ "name": "mlx", "reports_residency": false, "usable": true }), "{v}");
    assert_eq!(v["lms_unreachable"], true, "unknown, never empty: {v}");
    assert_eq!(v["managed"], serde_json::json!([]), "{v}");
}

/// (#1426) A healthy peer read renders its residents partitioned by
/// ownership; `--json` carries the `machine_id` provenance key.
#[test]
fn machine_status_remote_happy_path_json_carries_machine_id() {
    let body = r#"{"models":[{"identifier":"darkmux:qwen-x","model":"qwen-x","status":"loaded","size":"4 GB","context":32000}],"lms_unreachable":false,"generated_at_ms":1}"#;
    let addr = canned_http_peer("200 OK", body, 1);
    let tmp = TempDir::new().unwrap();
    let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .args(["machine", "status", "peer1", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["machine_id"], "peer1");
    assert_eq!(json["managed"][0]["identifier"], "darkmux:qwen-x");
}

/// (#2774 round-9 review C1) The LOCAL branch must answer an unreachable
/// LMStudio the SAME way the remote branch above does.
///
/// `lms::list_loaded` now distinguishes "nothing is loaded" from "I could
/// not tell", and a bare `?` on the local path turned the second into an
/// anyhow chain with rc 1 and — the part that actually breaks a caller —
/// ZERO bytes on stdout in `--json` mode, where the identical condition on
/// a PEER hands back a parseable object and rc 2. Driven through the real
/// binary against a fake `lms` that fails; nothing here touches the
/// operator's LMStudio.
#[test]
fn machine_status_local_unreachable_lms_matches_the_remote_shape() {
    let tmp = TempDir::new().unwrap();
    let fake = tmp.path().join("fake-lms");
    std::fs::write(&fake, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", &fake)
        .args(["machine", "status", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "same exit code the remote branch uses for the same condition; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "`--json` must emit a parseable object, not empty stdout ({e}); stdout was {:?}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(json["lms_unreachable"], true);
    assert_eq!(json["managed"], serde_json::json!([]));
    assert_eq!(json["user_state"], serde_json::json!([]));
    // `machine_id` is present and may be null — this host need not have
    // declared one, and inventing a name would be worse than saying so.
    assert!(json.get("machine_id").is_some(), "{json}");

    // Non-JSON mode says the same thing in a sentence, on stderr, with the
    // same exit code.
    let plain = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", &fake)
        .args(["machine", "status"])
        .output()
        .unwrap();
    assert_eq!(plain.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&plain.stderr);
    assert!(
        stderr.contains("UNKNOWN"),
        "must say residents are unknown rather than empty: {stderr}"
    );
}

/// A peer payload whose shape this darkmux does not read (an older or newer
/// daemon) is never printed raw and never rendered as an empty machine. The
/// verbs that fail say what was observed (the peer's own versions, when it
/// gives any) and claim no version mismatch that was not; `--json` prints only
/// its output type, so a refusal leaves stdout empty. `machine resources` in
/// text mode degrades to a note instead, exit 0.
#[test]
fn a_peer_answering_in_another_shape_is_refused_not_printed_raw() {
    for (args, why) in [
        (vec!["machine", "status", "peer1"], "text status"),
        (vec!["machine", "status", "peer1", "--json"], "json status"),
        (vec!["machine", "resources", "peer1", "--json"], "json resources"),
    ] {
        let addr = canned_http_peer("200 OK", r#"{"future_shape":{"models_v2":[]},"darkmux_version":"9.9.9"}"#, 1);
        let tmp = TempDir::new().unwrap();
        let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
        let out = darkmux_cmd().env("DARKMUX_FLEET_FILE", &fleet_file).args(&args).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{why}: a shape mismatch must fail: {stdout}{stderr}");
        assert!(stdout.is_empty(), "{why}: nothing is printed to stdout: {stdout}");
        assert!(stderr.contains("does not read") && stderr.contains("darkmux_version 9.9.9"), "{why}: {stderr}");
        assert!(!stderr.contains("differs"), "{why}: claims a mismatch nobody observed: {stderr}");
    }
}

/// `machine resources <peer>` in text mode, against a body it cannot read:
/// a note naming the peer and what it reported, not a bare failure.
#[test]
fn an_unreadable_peer_ledger_reads_as_a_note_in_text_mode() {
    let addr = canned_http_peer("200 OK", r#"{"future_shape":true,"schema_version":"9.0"}"#, 1);
    let tmp = TempDir::new().unwrap();
    let fleet_file = roster_with_peer(&tmp, "peer1", &addr);
    let out = darkmux_cmd()
        .env("DARKMUX_FLEET_FILE", &fleet_file)
        .args(["machine", "resources", "peer1"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("peer1") && stdout.contains("resources unreadable") && stdout.contains("schema_version 9.0"), "{stdout}");
}

#[test]
fn unknown_command_exits_nonzero() {
    let mut cmd = darkmux_cmd();
    cmd.arg("nonexistent-command").assert().failure();
}

#[test]
fn lab_with_no_subcommand_reports() {
    let mut cmd = darkmux_cmd();
    cmd.args(["lab"])
        .assert()
        .stderr(predicate::str::contains("not yet wired").or(predicate::str::contains("lab")));
}

/// `lab submit` refuses before reading anything: no runs named, no token
/// stored for the site (before any weights are hashed), a token that is not one.
#[test]
fn lab_submit_refuses_early_and_plainly() {
    darkmux_cmd()
        .args(["lab", "submit"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("name the lab runs to share"));
    // (#3400) A site no one has logged in to, so the refusal is the same on
    // every machine and a maintainer's evals.darkmux.com token is never read.
    darkmux_cmd()
        .args(["lab", "submit", "no-such-run", "--site", "https://no-token.invalid"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "no upload token for https://no-token.invalid: run `darkmux lab submit login --site https://no-token.invalid`",
        ));
    darkmux_cmd()
        .args(["lab", "submit", "login", "--site", "http://127.0.0.1:9"])
        .write_stdin("not-a-token\n")
        .assert()
        .failure()
        .stderr(predicate::str::contains("not an upload token"));
    darkmux_cmd()
        .args(["lab", "submit", "--dry-run", "no-such-run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("no-such-run").or(predicate::str::contains("Apple Silicon")));
}

/// End-to-end: `darkmux lab run quick-q` works from a non-source CWD using the
/// embedded built-in workload. This is the headline guarantee of the embedded
/// approach — `cargo install --path .` produces a binary that doesn't need
/// the source tree at runtime.
///
/// **Requires Docker** (#1405 removed the legacy openclaw shell-out runtime,
/// which this test previously mocked via `--runtime-cmd /usr/bin/true` to
/// avoid needing a real backend in CI). The internal runtime is now the only
/// dispatch path and it always spawns a real container, so this test needs
/// `darkmux-runtime:latest` built locally — matches the
/// `mock_dispatch_proof` test's "Docker required → `#[ignore]`d by default"
/// convention so `cargo test --workspace` never requires Docker. Run
/// explicitly with:
///
/// ```sh
/// cargo test --test cli lab_run_quick_q_from_clean_cwd_uses_embedded_workload -- --ignored
/// ```
#[test]
#[ignore]
fn lab_run_quick_q_from_clean_cwd_uses_embedded_workload() {
    let tmp = TempDir::new().unwrap();
    // Profile registry with `deep` as default.
    let cfg = tmp.path().join("profiles.json");
    fs::write(
        &cfg,
        r#"{
            "profiles": {
                "deep": {
                    "description": "test deep stack",
                    "models": [
                        {"id": "model-a", "n_ctx": 100000}
                    ]
                }
            },
            "default_profile": "deep"
        }"#,
    )
    .unwrap();

    // Pre-create the project dir; `darkmux_cmd_in_project` points DARKMUX_HOME
    // at it so the test writes to the tempdir, not the user's home.
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    let mut cmd = darkmux_cmd_in_project(tmp.path());
    // Force an empty templates dir so on-disk lookup doesn't accidentally
    // resolve before the embedded fallback. This proves the embedded path.
    cmd.env(
        "DARKMUX_TEMPLATES_DIR",
        tmp.path().join("nope").to_str().unwrap(),
    );
    cmd.args([
        "lab",
        "run",
        "quick-q",
        "--profiles-file",
        cfg.to_str().unwrap(),
        "--quiet",
    ])
    .assert()
    .success();

    // The run dir should exist under .darkmux/lab/<id>/ in the tempdir,
    // and contain a v2 manifest with the right run_id.
    let runs_dir = tmp.path().join(".darkmux").join("lab");
    assert!(
        runs_dir.is_dir(),
        "expected {} to exist",
        runs_dir.display()
    );
    let entries: Vec<_> = fs::read_dir(&runs_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_dir())
        .collect();
    assert_eq!(entries.len(), 1, "expected exactly one run dir");
    let run_dir = entries[0].path();
    let run_id = run_dir.file_name().unwrap().to_str().unwrap().to_string();
    assert!(
        run_id.starts_with("quick-q-deep-"),
        "expected run_id to start with workload-profile-, got: {run_id}"
    );

    let manifest_raw = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&manifest_raw).unwrap();
    // (#487, #489) Phase 2 of the lab cluster: lab/run.rs's
    // enrich_manifest_with_fixture_info adds the `fixture` section
    // post-provider and bumps schema_version to 4. Pre-Phase-1 was v2;
    // Phase 1 (coding-task only) was v3; Phase 2 brings v4 to ALL
    // providers via the enrich step.
    assert_eq!(manifest["schema_version"].as_u64(), Some(4));
    assert_eq!(manifest["workload"].as_str(), Some("quick-q"));
    assert_eq!(manifest["provider"].as_str(), Some("prompt"));
    assert_eq!(manifest["profile"].as_str(), Some("deep"));
    assert_eq!(manifest["run_id"].as_str(), Some(run_id.as_str()));
    assert_eq!(manifest["ok"].as_bool(), Some(true));
    // Phase 2 fixture section: for a self-contained workload (quick-q
    // has no source sandbox) BOTH baseline_hash and source_path are
    // null — the #496 resolution records an explicit "no source" signal
    // rather than a non-canonical raw-path fallback that would
    // spuriously mismatch a canonicalized run under `dm lab compare`.
    assert!(
        manifest["fixture"].is_object(),
        "expected fixture section, got: {}",
        manifest["fixture"]
    );
    assert!(
        manifest["fixture"]["baseline_hash"].is_null(),
        "expected null baseline_hash for self-contained workload, got: {}",
        manifest["fixture"]["baseline_hash"]
    );
    assert!(
        manifest["fixture"]["source_path"].is_null(),
        "expected null source_path for self-contained workload, got: {}",
        manifest["fixture"]["source_path"]
    );
}

/// (#1426) `external` retired entirely — the pipe was the interface (any text
/// on stdin). The old top-level verb now fails with an
/// unknown-subcommand error (no compat alias — pre-2.0 clean removal).
#[test]
fn retired_top_level_external_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("external")
        .arg("pull")
        .arg("--stdin")
        .assert()
        .failure()
        .stderr(predicate::str::contains("unrecognized subcommand").or(
            predicate::str::contains("unexpected argument"),
        ));
}

/// (#2912, 4.0) `mission propose` retired outright with the mission-compiler
/// role — no compat alias, so clap rejects `propose` as an unknown
/// subcommand of `mission`.
#[test]
fn retired_mission_propose_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("mission")
        .arg("propose")
        .arg("plan a trip")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("propose").and(
                predicate::str::contains("unrecognized subcommand")
                    .or(predicate::str::contains("unexpected argument")),
            ),
        );
}

/// (#2913, 4.0) `lab notebook draft`/`list` retired outright with the scribe
/// role; the bundled `darkmux-lab-notebook` skill replaces them. No compat
/// alias, so clap rejects `notebook` as an unknown subcommand of `lab`.
#[test]
fn retired_lab_notebook_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("lab")
        .arg("notebook")
        .arg("list")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("notebook").and(
                predicate::str::contains("unrecognized subcommand")
                    .or(predicate::str::contains("unexpected argument")),
            ),
        );
}

/// (#2912 review M1) The upgrade repro: a pre-4.0 user-tier
/// `roles/mission-compiler.json` names the `mission-compiling` skill 4.0
/// deleted. Before the fix, the crew index rebuild failed its deferred FK at
/// COMMIT and EVERY `role list` / `role show` exited with `FOREIGN KEY
/// constraint failed`. Now the dangling link is skipped with a warning and
/// both verbs work.
#[test]
fn role_verbs_survive_a_leftover_role_naming_a_deleted_skill() {
    let tmp = TempDir::new().unwrap();
    let roles = tmp.path().join(".darkmux").join("roles");
    fs::create_dir_all(&roles).unwrap();
    fs::write(
        roles.join("mission-compiler.json"),
        r#"{
          "id": "mission-compiler",
          "description": "Leftover pre-4.0 role.",
          "skills": ["mission-compiling"],
          "tool_palette": {"allow": ["read"], "deny": ["edit", "write", "exec", "process"]},
          "escalation_contract": "bail-with-explanation",
          "role_family": "utility"
        }"#,
    )
    .unwrap();

    darkmux_cmd_in_project(tmp.path())
        .args(["role", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("coder"))
        .stderr(
            predicate::str::contains("mission-compiling")
                .and(predicate::str::contains("FOREIGN KEY").not()),
        );
    darkmux_cmd_in_project(tmp.path())
        .args(["role", "show", "coder"])
        .assert()
        .success();
}

// ─── (#491) Phase 4 lab CLI verbs: register / unregister / fixtures / doctor ──

/// Operator runs `dm lab fixture register <path>` against a fixture dir with
/// a valid `.fixture.json`. Registry file is created at
/// `{paths.root}/lab-registry.json` with one entry.
#[test]
fn lab_register_creates_registry_entry() {
    let tmp = TempDir::new().unwrap();
    // Create the fixture dir + manifest.
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(
        fixture_dir.join(".fixture.json"),
        r#"{"name": "demo", "satisfies": "tiny@1.0"}"#,
    )
    .unwrap();
    fs::write(fixture_dir.join("a.txt"), "alpha").unwrap();

    // Force project-scope so registry lands in tmp.
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    let mut cmd = darkmux_cmd_in_project(tmp.path());
    cmd.args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Registered fixture `demo`"));

    let reg_path = tmp.path().join(".darkmux/lab-registry.json");
    assert!(reg_path.exists(), "registry should exist at {}", reg_path.display());
    let raw = fs::read_to_string(&reg_path).unwrap();
    assert!(raw.contains("\"demo\""));
    assert!(raw.contains("\"tiny@1.0\""));
    assert!(raw.contains("\"content_hash\""));
}

/// `dm lab fixtures` shows the registered entry after a register.
#[test]
fn lab_fixtures_shows_registered_entries() {
    let tmp = TempDir::new().unwrap();
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(fixture_dir.join(".fixture.json"), r#"{"name": "demo"}"#).unwrap();
    fs::write(fixture_dir.join("a.txt"), "x").unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    // Register first.
    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();

    // Now list.
    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo"))
        .stdout(predicate::str::contains("1 fixture"));
}

/// `dm lab unregister` removes the entry without touching the dir.
#[test]
fn lab_unregister_removes_entry_but_not_dir() {
    let tmp = TempDir::new().unwrap();
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(fixture_dir.join(".fixture.json"), r#"{"name": "demo"}"#).unwrap();
    fs::write(fixture_dir.join("a.txt"), "x").unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "unregister", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Unregistered"));

    // Dir still on disk (operator-sovereignty).
    assert!(fixture_dir.join(".fixture.json").exists());
    // Registry no longer has the entry.
    let raw = fs::read_to_string(tmp.path().join(".darkmux/lab-registry.json")).unwrap();
    assert!(!raw.contains("\"demo\""));
}

/// (#2613) A fixture registered from one directory must be visible from
/// ANOTHER directory — including one that has its own project-local
/// `.darkmux/`, which is exactly the state that made them diverge. Unlike
/// every other fixture test in this file, this one deliberately does NOT
/// go through `darkmux_cmd_in_project` (which pins the root via an
/// explicit `DARKMUX_HOME` override — the override wins identically
/// whether the registry resolves `Auto` or `ForceUser`, so it can't
/// exercise this divergence at all). Instead: `DARKMUX_HOME` is removed
/// entirely and only `HOME` is isolated, so `paths::resolve` has to make
/// its own Auto-vs-ForceUser decision from the real cwd.
#[test]
fn fixture_registered_from_one_cwd_is_visible_from_a_project_local_cwd() {
    let fake_home = TempDir::new().unwrap();
    let plain_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    // A GENUINE project-local `.darkmux/` — pre-existing, not created by
    // this test's own commands — is what makes `Auto` resolution diverge
    // from the home tier.
    fs::create_dir_all(project_dir.path().join(".darkmux")).unwrap();

    let fixture_dir = plain_dir.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(
        fixture_dir.join(".fixture.json"),
        r#"{"name": "demo", "satisfies": "tiny@1.0"}"#,
    )
    .unwrap();
    fs::write(fixture_dir.join("a.txt"), "x").unwrap();

    let home_registry = fake_home.path().join(".darkmux").join("lab-registry.json");

    // Register from a PLAIN directory (no project-local `.darkmux/`
    // anywhere in cwd) — lands at the home tier.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(plain_dir.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Registered fixture `demo`"))
        .stdout(predicate::str::contains(home_registry.display().to_string()));
    assert!(home_registry.exists(), "registry should exist at {}", home_registry.display());

    // `lab fixture list` from the PROJECT directory — its own `.darkmux/`
    // exists — must still show the fixture, from the SAME home-rooted
    // registry, not a fresh empty one.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo"))
        .stdout(predicate::str::contains("1 fixture"))
        .stdout(predicate::str::contains(home_registry.display().to_string()));

    // The project-local root never received a registry of its own.
    assert!(
        !project_dir.path().join(".darkmux").join("lab-registry.json").exists(),
        "the project-local .darkmux/ must NOT get its own registry — the fixture registry is \
         always home-tier"
    );

    // `lab doctor` from the project directory agrees: it's looking at the
    // SAME populated registry, not reporting an empty/missing one.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 fixture"));

    // (#2613 MUST FIX 1) Register a SECOND fixture with cwd ITSELF set to
    // the project directory (its own `.darkmux/` exists) — this is the
    // leg the read-side assertions above cannot cover. `plain_dir` has no
    // project-local `.darkmux/` anywhere in cwd, so for the FIRST register
    // above `Auto` and `ForceUser` resolve identically and a `cmd_register`
    // reverted back to `Auto` would still pass every assertion in this
    // test up to this point. Only a register issued FROM a directory whose
    // own `.darkmux/` exists can catch that regression.
    let fixture_dir_2 = plain_dir.path().join("my-fixture-2");
    fs::create_dir_all(&fixture_dir_2).unwrap();
    fs::write(
        fixture_dir_2.join(".fixture.json"),
        r#"{"name": "demo2", "satisfies": "tiny@2.0"}"#,
    )
    .unwrap();
    fs::write(fixture_dir_2.join("a.txt"), "x").unwrap();

    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "register", fixture_dir_2.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Registered fixture `demo2`"))
        .stdout(predicate::str::contains(home_registry.display().to_string()));

    assert!(
        !project_dir.path().join(".darkmux").join("lab-registry.json").exists(),
        "registering FROM a project-local cwd must NOT create a project-local registry — \
         cmd_register itself must resolve to the home tier, at {}",
        project_dir.path().join(".darkmux").join("lab-registry.json").display()
    );

    // And it actually RESOLVES from elsewhere — not just fails to create
    // a stray project-local file.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(plain_dir.path())
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo2"))
        .stdout(predicate::str::contains("2 fixtures"));

    // And unregistering from the project directory removes it from the
    // SAME home-tier registry a later `list` from the plain directory
    // would also read.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "unregister", "demo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Unregistered"))
        .stdout(predicate::str::contains(home_registry.display().to_string()));
    let raw = fs::read_to_string(&home_registry).unwrap();
    assert!(!raw.contains("\"demo\""), "unregister from the project cwd must remove the entry \
        from the home-tier registry: {raw}");
}

/// (#2613 CONSIDER 3) `lab fixture list` and `lab doctor`, run from a
/// directory whose OWN `.darkmux/lab-registry.json` still holds a
/// populated registry (left behind by a pre-#2613 build, or hand-crafted),
/// must say so — not just report "no registry" / empty at the home tier
/// and go silent about the populated file sitting right there in cwd. The
/// file itself is never touched (operator-sovereignty); this only tests
/// the DISCLOSURE half.
#[test]
fn lab_list_and_doctor_signpost_an_orphaned_project_local_registry() {
    let fake_home = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    let project_darkmux = project_dir.path().join(".darkmux");
    fs::create_dir_all(&project_darkmux).unwrap();

    let fixture_dir = project_dir.path().join("orphaned-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(
        fixture_dir.join(".fixture.json"),
        r#"{"name": "orphan", "satisfies": "tiny@1.0"}"#,
    )
    .unwrap();
    fs::write(fixture_dir.join("a.txt"), "x").unwrap();

    // Populate `project_dir/.darkmux/lab-registry.json` DIRECTLY — pointing
    // `DARKMUX_HOME` straight at it — mimicking a registry that predates
    // (or was hand-written outside) this fix, sitting in a directory's own
    // `.darkmux/` rather than the home tier.
    darkmux_cmd()
        .env("DARKMUX_HOME", &project_darkmux)
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();
    let project_registry = project_darkmux.join("lab-registry.json");
    assert!(project_registry.exists());

    let expected_home_registry = fake_home.path().join(".darkmux").join("lab-registry.json");

    // `lab fixture list` from that SAME directory, but with the real home
    // tier empty (no registry there at all) — must name the orphaned
    // project-local file, not just report "no registry" and stop.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "No registry at {}",
            expected_home_registry.display()
        )))
        .stdout(predicate::str::contains(project_registry.display().to_string()))
        .stdout(predicate::str::contains("never consulted"));

    // `lab doctor` from the same directory agrees.
    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "doctor"])
        .assert()
        .stdout(predicate::str::contains(project_registry.display().to_string()))
        .stdout(predicate::str::contains("never consulted"));

    // The orphaned file itself was never touched by either read.
    let raw = fs::read_to_string(&project_registry).unwrap();
    assert!(raw.contains("\"orphan\""), "orphaned registry content must survive untouched: {raw}");
}

/// `dm lab doctor` with no registry exits non-zero + emits a warning
/// with the three options for the operator.
#[test]
fn lab_doctor_warns_when_no_registry() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    let output = darkmux_cmd_in_project(tmp.path())
        .args(["lab", "doctor"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "doctor should exit non-zero on warnings");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("no registry found"), "got: {stdout}");
    assert!(stdout.contains("lab-init.sh") || stdout.contains("dm lab fixture register"), "got: {stdout}");
}

/// `dm lab doctor` passes when a registered fixture is unchanged.
#[test]
fn lab_doctor_passes_for_clean_fixture() {
    let tmp = TempDir::new().unwrap();
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(fixture_dir.join(".fixture.json"), r#"{"name": "demo"}"#).unwrap();
    fs::write(fixture_dir.join("source.txt"), "baseline").unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[ok]"))
        .stdout(predicate::str::contains("demo"));
}

/// `dm lab doctor` warns + exits non-zero when a registered fixture's
/// content has drifted (hash mismatch).
#[test]
fn lab_doctor_warns_on_hash_drift() {
    let tmp = TempDir::new().unwrap();
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(fixture_dir.join(".fixture.json"), r#"{"name": "demo"}"#).unwrap();
    fs::write(fixture_dir.join("source.txt"), "baseline").unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();

    // Mutate the fixture → drift.
    fs::write(fixture_dir.join("source.txt"), "MUTATED").unwrap();

    let output = darkmux_cmd_in_project(tmp.path())
        .args(["lab", "doctor"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "drift should exit non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("content drift"), "got: {stdout}");
    assert!(
        stdout.contains("dm lab fixture register --force"),
        "expected recovery hint: {stdout}"
    );
}

// ─── (#492) Phase 5: built-in fixture + lab-init.sh + demo-quickstart workload ──

/// The built-in `demo-tiny-py` fixture ships with a valid
/// `.fixture.json` that registers successfully.
#[test]
fn lab_register_builtin_demo_tiny_py_succeeds() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    // Resolve the in-tree built-in fixture path from CARGO_MANIFEST_DIR.
    let repo_root = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo");
    let fixture_path = format!(
        "{}/templates/builtin/lab-fixtures/demo-tiny-py",
        repo_root
    );

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", &fixture_path])
        .assert()
        .success()
        .stdout(predicate::str::contains("Registered fixture `demo-tiny-py`"))
        .stdout(predicate::str::contains("tiny-python-suite@1.0"));
}

/// `darkmux lab doctor` passes against the freshly-registered
/// Recursively copy `src` → `dst`, skipping run-artifact dirs (the
/// `crates/darkmux-lab` `RUN_ARTIFACT_DIRS` set). (#613) A dev machine that has
/// run a dispatch against the in-repo builtin fixture leaves `__pycache__/` /
/// `coverage/` / `.darkmux-runtime/` under it; registering that raw source
/// would trip `lab doctor`'s cleanliness check (warn → exit 1) and fail the
/// test below locally, though CI (fresh checkout) stays green. Registering a
/// pruned copy gives the test the same isolation the real lab flow gets from
/// its COW clone (#609), so the result no longer depends on dev-machine cruft.
fn copy_pruned(src: &std::path::Path, dst: &std::path::Path) {
    const PRUNE: &[&str] = &[
        ".darkmux-runtime",
        ".darkmux-agent",
        "coverage",
        ".coverage",
        "target",
        "__pycache__",
        ".git",
    ];
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if entry.file_type().unwrap().is_dir() {
            if PRUNE.contains(&name.to_string_lossy().as_ref()) {
                continue;
            }
            copy_pruned(&entry.path(), &dst.join(&name));
        } else {
            fs::copy(entry.path(), dst.join(&name)).unwrap();
        }
    }
}

/// `demo-tiny-py` built-in — schema check, required_files present,
/// hash matches. Registers a pruned copy (not the raw in-repo source) so
/// dev-machine artifact cruft can't trip the cleanliness check (#613).
#[test]
fn lab_doctor_passes_for_builtin_demo_tiny_py() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();
    let repo_root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let fixture_src = format!(
        "{}/templates/builtin/lab-fixtures/demo-tiny-py",
        repo_root
    );
    // Copy to an isolated, artifact-pruned location and register THAT, so the
    // test is hermetic regardless of cruft under the in-repo fixture (#613).
    let fixture_dir = tmp.path().join("demo-tiny-py");
    copy_pruned(std::path::Path::new(&fixture_src), &fixture_dir);
    let fixture_path = fixture_dir.to_string_lossy().to_string();
    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "fixture", "register", &fixture_path])
        .assert()
        .success();

    darkmux_cmd_in_project(tmp.path())
        .args(["lab", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo-tiny-py"))
        // (#3830) The fixture's row and the workloads' row against the
        // sandbox in effect (Docker in every CLI test).
        .stdout(predicate::str::contains("workloads checked against the docker sandbox"))
        .stdout(predicate::str::contains("2 pass, 0 warn"));
}

/// (#1426 / #386) `darkmux dispatch <role> [MESSAGE]` sources the message
/// from a positional argument, `--message-from-file`, or stdin. The positional
/// and the file flag are mutually exclusive, and the file is resolved at the
/// top of the handler — all before any container work, so these need no
/// docker / model.
#[test]
fn dispatch_message_source_contract() {
    // Mutual exclusion: positional MESSAGE AND --message-from-file → clap
    // rejects. (Proves the positional exists and conflicts with the file flag.)
    darkmux_cmd()
        .args([
            "dispatch",
            "code-reviewer",
            "inline",
            "--message-from-file",
            "/tmp/whatever",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("cannot be used with"));

    // Missing --message-from-file → resolved early, fails loud BEFORE any
    // dispatch setup (the message is resolved at the top of the handler, ahead
    // of out-dir creation / container spawn).
    darkmux_cmd()
        .args([
            "dispatch",
            "code-reviewer",
            "--message-from-file",
            "/nonexistent/darkmux-1426/brief.md",
        ])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("message-from-file")
                .and(predicate::str::contains("out-dir").not())
                .and(predicate::str::contains("spawning").not()),
        );
}

/// (#2265) `dispatch --finding <key>` refuses a key that addresses no stored
/// finding, BEFORE any dispatch setup — a silently missing brief would send
/// the role to work on an observation it never saw. The refusal names the
/// second producer that can fill the store.
#[test]
fn dispatch_finding_refuses_a_key_with_no_stored_record() {
    let store = TempDir::new().unwrap(); // empty store
    darkmux_cmd()
        .env("DARKMUX_FINDINGS_DIR", store.path())
        .args(["dispatch", "coder", "--finding", "sess-x/9", "smoke"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("no finding sess-x/9")
                .and(predicate::str::contains("darkmux finding sync"))
                // Refused ahead of the dispatch: the seat classification never ran,
                // and nothing reached docker.
                .and(predicate::str::contains("claims a LOCAL model seat").not())
                .and(predicate::str::contains("docker").not()),
        );

    // A key of the wrong SHAPE is refused with the form it should have.
    darkmux_cmd()
        .env("DARKMUX_FINDINGS_DIR", store.path())
        .args(["dispatch", "coder", "--finding", "not-a-key", "smoke"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<execution>/<seq>"));
}

/// (#2295) The same refusal rule for the second record kind: `dispatch --mod
/// <key>` with a key that addresses no stored mod refuses BEFORE any dispatch
/// setup. Proven by ABSENCE — the seat classification, which this dispatch would
/// otherwise reach, and any docker work, must both be unreached.
#[test]
fn dispatch_mod_refuses_a_key_with_no_stored_record() {
    let store = TempDir::new().unwrap(); // empty store
    darkmux_cmd()
        .env("DARKMUX_MODS_DIR", store.path())
        .args(["dispatch", "coder", "--mod", "mod-1-nope", "smoke"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("no mod mod-1-nope")
                .and(predicate::str::contains("darkmux mod list"))
                .and(predicate::str::contains("claims a LOCAL model seat").not())
                .and(predicate::str::contains("docker").not()),
        );

    // A key that could escape the store is refused as a key, never read.
    darkmux_cmd()
        .env("DARKMUX_MODS_DIR", store.path())
        .args(["dispatch", "coder", "--mod", "../etc", "smoke"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not a mod key"));
}

/// (#2265) A key that DOES address a stored finding is loaded and the dispatch
/// proceeds — proven at the scheduler's seat classification (no profile
/// registry in the scratch home, so the step's placement cannot resolve),
/// which runs before any Docker work.
/// `--finding` is repeatable, and both keys resolve.
#[test]
fn dispatch_finding_loads_a_stored_record_and_proceeds() {
    let store = TempDir::new().unwrap();
    for (dispatch, seq) in [("sess-x", 1u64), ("sess-y", 2)] {
        let dir = store.path().join(dispatch).join(seq.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("finding.json"),
            serde_json::json!({
                "key": format!("{dispatch}/{seq}"),
                "dispatch": dispatch,
                "seq": seq,
                "ts": "2026-09-03T00:00:00Z",
                "tool_name": "create_finding",
                "proposer": {"handle": "crawler", "model": "m"},
                "context": {"unit": "u7"},
                "emitted": {"file": "src/x.ts", "line": 82, "why": "three unnamed operands"},
                "schema_version": "1"
            })
            .to_string(),
        )
        .unwrap();
    }
    darkmux_cmd()
        .env("DARKMUX_FINDINGS_DIR", store.path())
        .args([
            "dispatch", "coder", "--finding", "sess-x/1", "--finding", "sess-y/2", "smoke",
        ])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("claims a LOCAL model seat but its placement could not be resolved")
                .and(predicate::str::contains("no finding").not()),
        );
}

/// (#2265 review, IMPORTANT 4 + CRITICAL 8) The END-TO-END pin for
/// `--finding`, through the path a real `darkmux dispatch` takes: the CLI ->
/// the crew-of-one graph (`dispatch_as_crew_of_one::build_graph`) -> the step
/// kind -> `dispatch_internal`, with the assertions made on the `dispatch
/// start` FLOW RECORD that dispatch actually wrote.
///
/// Both halves matter and neither was covered before. The earlier CLI tests
/// asserted only that a good key reaches the seat classification and a bad one is refused
/// — nothing about the brief or the record — so the append could be deleted
/// and they stayed green, and the crew-of-one graph could drop the keys (it
/// did) with nothing to catch it. Here: `prompt_chars` must exceed the
/// operator's own message, proving the finding block was appended, and
/// `brief_refs` must name the records, proving the hand-off survived every
/// hop.
///
/// (#2295) Extended to BOTH record kinds in one dispatch: a finding and a mod,
/// in the order given, with the mod's attachment named by the container path
/// it is mounted at.
#[test]
fn dispatch_finding_reaches_the_flow_record_with_the_brief_and_the_keys() {
    let stub = RespondingStubServer::start();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let findings = TempDir::new().unwrap();
    let mods = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, responding_endpoint_profiles_json(stub.port)).unwrap();

    // A finding in the store, with a distinctive marker the brief must carry.
    let dir = findings.path().join("sess-pin").join("4");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("finding.json"),
        serde_json::json!({
            "key": "sess-pin/4", "dispatch": "sess-pin", "seq": 4,
            "ts": "2026-09-03T00:00:00Z", "tool_name": "create_finding",
            "proposer": {"handle": "crawler", "model": "m"},
            "context": {"unit": "u7"},
            "emitted": {"file": "src/x.ts", "line": 82, "why": "MARKER-three-unnamed-operands"},
            "schema_version": "1"
        })
        .to_string(),
    )
    .unwrap();

    // A mod in the store, with its own distinctive kit and one attachment.
    let mod_dir = mods.path().join("mod-9-pin");
    fs::create_dir_all(mod_dir.join("attachments")).unwrap();
    fs::write(mod_dir.join("attachments").join("fix.patch"), b"body").unwrap();
    fs::write(
        mod_dir.join("mod.json"),
        serde_json::json!({
            "key": "mod-9-pin", "ts": "2026-09-04T00:00:00Z", "by": "sonnet",
            "for": ["sess-pin/4"],
            "kit": "MARKER-name-the-three-operands",
            "kit_looks_json": false,
            "attachments": ["fix.patch"],
            "context": {"findings": []},
            "schema_version": "1"
        })
        .to_string(),
    )
    .unwrap();

    let message = "fix it";
    // `pr-reviewer` is TOOL-LESS, so this takes the light single-shot
    // hosted path (a host `curl` to the stub) rather than a
    // `darkmux-runtime` container — no Docker, no image, no model.
    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_FINDINGS_DIR", findings.path())
        .env("DARKMUX_MODS_DIR", mods.path())
        .env("DARKMUX_REDIS_URL", "")
        .args([
            "dispatch", "pr-reviewer", "--finding", "sess-pin/4", "--mod", "mod-9-pin",
            "--skip-preflight", message,
        ])
        .assert()
        .success();

    let mut start: Option<serde_json::Value> = None;
    for entry in fs::read_dir(flows.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        for line in fs::read_to_string(&path).unwrap().lines() {
            let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if rec["action"] == "dispatch.start" {
                start = Some(rec);
            }
        }
    }
    let start = start.expect("a `dispatch start` flow record");
    let payload = &start["payload"];
    assert_eq!(
        payload["brief_refs"],
        serde_json::json!([
            {"kind": "finding", "key": "sess-pin/4"},
            {"kind": "mod", "key": "mod-9-pin"},
        ]),
        "both refs must survive the CLI -> crew-of-one -> step-kind hand-off, \
         in the order given: {start}"
    );
    let prompt_chars = payload["prompt_chars"].as_u64().expect("prompt_chars");
    assert!(
        prompt_chars > message.chars().count() as u64 + 200,
        "the finding block must be IN the brief (prompt_chars {prompt_chars} is barely \
         longer than the operator's own {} chars): {start}",
        message.chars().count()
    );
    let prompt = payload["prompt"].as_str().unwrap_or_default();
    assert!(
        prompt.contains("MARKER-three-unnamed-operands"),
        "the record's own prompt carries the finding's emission verbatim: {start}"
    );
    assert!(
        prompt.contains("MARKER-name-the-three-operands"),
        "and the mod's kit, byte-exact: {start}"
    );
    assert!(
        prompt.find("MARKER-three-unnamed-operands") < prompt.find("MARKER-name-the-three-operands"),
        "the blocks follow the order the refs were given: {start}"
    );
    assert!(
        prompt.contains("/darkmux-mods/mod-9-pin/attachments/fix.patch"),
        "the mod block names its attachment by the container path it is mounted at: {start}"
    );
    // (#2295 review, CRITICAL 1) EXACTLY once. Resolution moved from the CLI
    // down to the step kind so a mission graph gets its blocks too; if the CLI
    // kept appending as well, a `darkmux dispatch --finding` would send the
    // model the same record twice and nothing above would notice.
    assert_eq!(
        prompt.matches("MARKER-three-unnamed-operands").count(),
        1,
        "the finding block is appended exactly once: {start}"
    );
    assert_eq!(
        prompt.matches("MARKER-name-the-three-operands").count(),
        1,
        "and the mod block exactly once: {start}"
    );
    assert_eq!(
        prompt.matches("<mod key=\"mod-9-pin\">").count(),
        1,
        "one mod block, not two: {start}"
    );
}

/// (#2295 review, CRITICAL 1) The refs cannot ride the fleet work queue — its
/// job shape has no field for them and the peer's stores are its own — so a
/// remote `--machine` dispatch that names one is refused rather than routed
/// with its blocks silently missing. Refused BEFORE the seat classification, like every
/// other brief-ref refusal.
#[test]
fn dispatch_refuses_a_record_ref_routed_to_another_machine() {
    let store = TempDir::new().unwrap();
    let dir = store.path().join("sess-r").join("1");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("finding.json"),
        serde_json::json!({
            "key": "sess-r/1", "dispatch": "sess-r", "seq": 1,
            "ts": "2026-09-04T00:00:00Z", "tool_name": "create_finding",
            "proposer": {"handle": "h", "model": "m"},
            "context": {}, "emitted": {"why": "x"}, "schema_version": "1"
        })
        .to_string(),
    )
    .unwrap();

    darkmux_cmd()
        .env("DARKMUX_FINDINGS_DIR", store.path())
        .env("DARKMUX_MACHINE_ID", "this-one")
        .args([
            "dispatch", "coder", "--finding", "sess-r/1", "--profile", "host@some-other-mac",
            "smoke",
        ])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("cannot be routed to another machine")
                .and(predicate::str::contains("claims a LOCAL model seat").not()),
        );
}

/// (#2916 stage 2) `dispatch --machine` is gone, with no alias: the
/// profile names its machine (`--profile <p>@<machine>`).
#[test]
fn dispatch_has_no_machine_flag() {
    darkmux_cmd()
        .args(["dispatch", "coder", "--machine", "studio", "hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument '--machine'"));
}

/// (#2916 stage 2) A malformed profile address is refused by name, before
/// the message is read or anything is routed.
#[test]
fn dispatch_refuses_a_malformed_profile_address() {
    darkmux_cmd()
        .args(["dispatch", "coder", "--profile", "host@stu.dio", "hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("profile address `host@stu.dio`").and(predicate::str::contains("contains '.'")));
}

/// (#1426) The POSITIONAL message reaches the dispatch path. With no profile
/// registry in the scratch home, the step's seat cannot resolve, which is
/// reported before any Docker work: a CI-safe way to prove the positional message was
/// accepted and routed without a real model.
#[test]
fn dispatch_positional_message_reaches_the_seat_classification() {
    darkmux_cmd()
        .args(["dispatch", "coder", "smoke"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("claims a LOCAL model seat but its placement could not be resolved")
                // The positional was consumed: no "no message given" guard.
                .and(predicate::str::contains("no message given").not())
                .and(predicate::str::contains("docker run").not()),
        );
}

/// (#1426) When the positional MESSAGE is omitted, the message is read from
/// stdin (pipe composition: `git diff | darkmux dispatch pr-reviewer`). Piping
/// a message to `coder` proves the stdin channel drives the message (no
/// TTY-absent error fires) and the dispatch reaches the seat classification,
/// which runs before Docker. CI-safe: `write_stdin` makes stdin a non-TTY pipe, the
/// path the byte-faithful `read_to_string` consumes.
#[test]
fn dispatch_stdin_message_reaches_the_seat_classification() {
    darkmux_cmd()
        .args(["dispatch", "coder"])
        .write_stdin("smoke from stdin")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("claims a LOCAL model seat but its placement could not be resolved")
                // The TTY-absent guard did NOT fire (stdin was a pipe with
                // content), and no docker work happened.
                .and(predicate::str::contains("no message given").not())
                .and(predicate::str::contains("docker run").not()),
        );
}

/// (#1426) Empty piped stdin bails LOUDLY with its own error — distinct from
/// the terminal-guard's "no message given" text — instead of dispatching a
/// blank brief (an empty `git diff |` is the most common accident). The
/// dispatch never starts: no model selection, no docker.
#[test]
fn dispatch_empty_stdin_bails_loudly() {
    darkmux_cmd()
        .args(["dispatch", "coder"])
        .write_stdin("") // empty pipe → loud bail, not a blank dispatch
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stdin was empty")
                // Distinct from the TTY-absent guard's error.
                .and(predicate::str::contains("no message given").not())
                // Bailed before any dispatch machinery.
                .and(predicate::str::contains("claims a LOCAL model seat").not())
                .and(predicate::str::contains("docker").not()),
        );
}

/// (#1426) A whitespace-only pipe (`echo |` produces a lone "\n" — the second
/// most common accident) gets the same loud empty-stdin bail. The emptiness
/// check trims for the CHECK only; a message with real content is still
/// delivered byte-faithfully (covered by dispatch_stdin_message_reaches_the_seat_classification).
#[test]
fn dispatch_whitespace_only_stdin_bails_loudly() {
    darkmux_cmd()
        .args(["dispatch", "coder"])
        .write_stdin("\n")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stdin was empty")
                .and(predicate::str::contains("claims a LOCAL model seat").not()),
        );
}

/// (#1426) An empty (or whitespace-only) --message-from-file gets the same
/// trim-empty bail for consistency, with a distinct error naming the file
/// path — resolved at the top of the handler, before any dispatch setup.
#[test]
fn dispatch_empty_message_file_bails_loudly() {
    let tmp = TempDir::new().unwrap();
    let brief = tmp.path().join("blank-brief.md");
    fs::write(&brief, "  \n\n").unwrap();
    darkmux_cmd()
        .args([
            "dispatch",
            "code-reviewer",
            "--message-from-file",
            brief.to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("is empty")
                .and(predicate::str::contains("blank-brief.md"))
                .and(predicate::str::contains("docker").not()),
        );
}

/// (#3036) The persona roles (health, legal, fitness, trip, logistics,
/// editing, lab-manager) were removed in 5.0, so a dispatch to one of their
/// ids fails with the ordinary unknown-role error, never a leftover consent
/// prompt. Run against a runtime image the fake docker reports as current, so
/// the dispatch gets as far as resolving the role.
#[test]
fn dispatch_to_a_removed_persona_role_fails_with_the_unknown_role_error() {
    let tmp = TempDir::new().unwrap();
    let (fake_bin, _log) = fake_docker_for_runtime_image(
        tmp.path(),
        &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))],
    );
    for role in [
        "fitness-coach",
        "health-research",
        "legal-research",
        "trip-researcher",
        "logistics-coordinator",
        "voice-editor",
        "lab-manager",
    ] {
        dispatch_role_with_fake_docker(tmp.path(), &fake_bin, role, &["--skip-preflight"])
            .failure()
            .stderr(
                predicate::str::contains(format!("role not found: {role}"))
                    .and(predicate::str::contains("acknowledg").not()),
            );
    }
}


/// (Second review round, MUST FIX 1 follow-up: "neither disclosure call
/// site is test-covered") Pins the HOST-side half of the unset-compactor
/// disclosure (`CompactionDispatchArgs::unset_compactor_warning`, wired at
/// its call site in `dispatch_internal.rs`'s compactor-residency block) at
/// the real CLI boundary — the runtime half already gets an equivalent
/// integration assertion (`runtime/tests/`, spawning `darkmux-runtime`
/// directly). Before this, `dispatch_internal.rs`'s own comment on that call
/// site said plainly: "Still NOT covered ... deleting this whole call
/// compiles and stays green ... covering it needs a dispatch()-level
/// integration test this crate does not have" — `darkmux-crew` cannot spawn
/// `CARGO_BIN_EXE_darkmux` (that binary belongs to a different workspace
/// member, so Cargo never sets the env var there); this file's own package
/// IS that binary's package, so it can.
///
/// Fully hermetic, no `#[ignore]` needed: `DARKMUX_LMS_BIN` and `PATH` point
/// at fake `lms`/`docker` stand-ins (`install_fake_docker`'s idiom in
/// `crates/darkmux-crew/src/dispatch_internal_tests.rs`, reproduced here
/// since a cross-crate `dev-dependency` on that test-only helper would be
/// backwards). The fake `lms ps --json` reports `model-a` already resident
/// under its namespaced identifier (`darkmux:model-a`) at a context >= the
/// profile's declared `n_ctx`, so `ensure_model_resident` takes its early
/// `return Ok(())` and never calls `lms load` — no real model dispatch, no
/// real LMStudio contact, anywhere on this path (per the standing "do not
/// dispatch local models" guardrail). The fixture profile registry declares
/// no `internal.utility` binding and a real `n_ctx`, so the host reaches its
/// compactor-residency block with `compactor_model: None` and
/// `context_window: Some(32000)` — exactly `unset_compactor_warning`'s
/// firing condition. `--skip-preflight` is the CLI's own existing debug
/// escape hatch (already used this way in `darkmux-crew`'s own
/// `dispatch_preflight_probe_opts`) and only skips the SEPARATE
/// `check_docker_preflight` reachability/pull check; the fake `docker` on
/// `PATH` stands in for the `docker run` the dispatch still performs right
/// after — this test only cares what printed BEFORE that point, so the fake
/// docker just exits 0 immediately.
#[test]
fn dispatch_host_side_unset_compactor_disclosure_fires_on_the_local_path() {
    let tmp = TempDir::new().unwrap();

    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{
            "profiles": {
                "fast": {
                    "description": "no compactor bound, a real context window",
                    "models": [
                        {"id": "model-a", "n_ctx": 32000}
                    ]
                }
            },
            "default_profile": "fast"
        }"#,
    )
    .unwrap();

    // The stable fakes (#2923): `lms ps` reports the model resident; `docker
    // image inspect` answers with a runtime image built for this darkmux,
    // since `--skip-preflight` skips only the daemon probe.
    fs::write(
        tmp.path().join("lms-ps.json"),
        r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000}]"#,
    )
    .unwrap();
    let (fake_bin, _log) = fake_docker_for_runtime_image(
        tmp.path(),
        &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))],
    );
    let fake_lms = fake_bin.join("lms");

    let real_path = std::env::var("PATH").unwrap_or_default();

    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .env("FAKE_DOCKER_STATE_DIR", tmp.path())
        .env(
            "PATH",
            format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()),
        )
        .args(["dispatch", "coder", "--skip-preflight", "smoke"])
        .assert()
        .stderr(
            predicate::str::contains("no compactor is bound for this dispatch")
                .and(predicate::str::contains("compaction is OFF"))
                .and(predicate::str::contains("32000")),
        );
}

/// (#3461) Through the real binary, a `--workdir` checkout whose `.git` is a
/// real directory gets that `.git` bound read-only over the writable
/// workspace, and `dispatch.start` says so; `--workdir-git-writable` binds
/// none and says `read_write`. The fake `docker` records the argv.
#[test]
fn a_workdir_checkouts_git_dir_is_mounted_read_only_unless_opted_in() {
    for writable in [false, true] {
        let tmp = TempDir::new().unwrap();
        let profiles_path = tmp.path().join("profiles.json");
        fs::write(
            &profiles_path,
            r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"fast"}"#,
        )
        .unwrap();
        fs::write(
            tmp.path().join("lms-ps.json"),
            r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000}]"#,
        )
        .unwrap();
        let checkout = tmp.path().join("checkout");
        fs::create_dir_all(checkout.join(".git")).unwrap();
        let checkout = checkout.canonicalize().unwrap();
        let flows = tmp.path().join("flows");
        let (fake_bin, docker_log) =
            fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))]);
        let real_path = std::env::var("PATH").unwrap_or_default();
        let workdir = checkout.to_str().unwrap();
        let mut args = vec!["dispatch", "coder", "--skip-preflight", "--workdir", workdir];
        if writable {
            args.push("--workdir-git-writable");
        }
        args.push("smoke");
        darkmux_cmd()
            .env("DARKMUX_PROFILES", &profiles_path)
            .env("DARKMUX_LMS_BIN", fake_bin.join("lms"))
            .env("DARKMUX_FLOWS_DIR", &flows)
            .env("DARKMUX_REDIS_URL", "")
            .env("FAKE_DOCKER_STATE_DIR", tmp.path())
            .env("PATH", format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()))
            .args(&args)
            .output()
            .expect("darkmux runs");
        let log = fs::read_to_string(&docker_log).unwrap_or_default();
        let run = &log[log.find("run --rm").unwrap_or_else(|| panic!("no `docker run` in {log}"))..];
        let bind = format!("{}/.git:/workspace/.git:ro", checkout.display());
        assert_eq!(run.contains(&bind), !writable, "writable={writable}: {run}");
        let mut start = None;
        for entry in fs::read_dir(&flows).unwrap() {
            for line in fs::read_to_string(entry.unwrap().path()).unwrap_or_default().lines() {
                let Ok(rec) = serde_json::from_str::<serde_json::Value>(line) else { continue };
                if rec["action"] == "dispatch.start" {
                    start = Some(rec);
                }
            }
        }
        let start = start.expect("a `dispatch.start` record");
        let want = if writable { "read_write" } else { "read_only" };
        assert_eq!(start["payload"]["workdir_git"], want, "{start}");
    }
}

/// (#3207) A utility binding on an UNMANAGED endpoint compacts there: the/// (#3207) A utility binding on an UNMANAGED endpoint compacts there: the
/// container's compactor gets the bare id, the endpoint's chat URL (as the
/// container reaches this machine) and its dialect, and darkmux never asks
/// `lms` about the utility model (no load, no `ps` match, no eject). The work
/// model stays on LM Studio, so `lms` still runs for IT.
#[test]
fn a_utility_binding_on_an_unmanaged_endpoint_compacts_there_and_never_loads_it() {
    let tmp = TempDir::new().unwrap();
    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{
            "schema_version": "2.1",
            "profiles": { "fast": { "models": [ {"id": "model-a", "n_ctx": 32000} ] } },
            "default_profile": "fast",
            "endpoints": {
                "mlx-local": { "url": "http://127.0.0.1:8080/v1", "dialect": "chat-completions-max-tokens" }
            },
            "internal": { "utility": { "id": "mlx-util", "n_ctx": 16384, "endpoint": "mlx-local" } }
        }"#,
    )
    .unwrap();
    fs::write(
        tmp.path().join("lms-ps.json"),
        r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000}]"#,
    )
    .unwrap();
    let (fake_bin, docker_log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))]);
    let real_path = std::env::var("PATH").unwrap_or_default();
    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMS_BIN", fake_bin.join("lms"))
        .env("FAKE_DOCKER_STATE_DIR", tmp.path())
        .env("PATH", format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()))
        .args(["dispatch", "coder", "--skip-preflight", "smoke"])
        .output()
        .expect("darkmux runs");
    let log = fs::read_to_string(&docker_log).unwrap_or_default();
    // The argv spans several log lines (the system prompt has newlines), so
    // read from `run` to the end of the log.
    let run = &log[log.find("run --rm").unwrap_or_else(|| panic!("no `docker run` in {log}"))..];
    for want in [
        "--compactor-model mlx-util ",
        "--compactor-chat-url http://host.docker.internal:8080/v1/chat/completions ",
        "--compactor-dialect chat-completions-max-tokens",
        "--compactor-context-window 16384",
    ] {
        assert!(run.contains(want), "`{want}` missing from the container argv: {run}");
    }
    assert!(!run.contains("darkmux:mlx-util"), "the unmanaged utility model is never namespaced: {run}");
    assert!(!run.contains("--compactor-auth-header-stdin"), "this endpoint declares no auth: {run}");
    let lms = fs::read_to_string(tmp.path().join("lms.log")).unwrap_or_default();
    assert!(!lms.contains("mlx-util"), "darkmux ran `lms` for the unmanaged utility model: {lms}");
    assert!(!lms.lines().any(|l| l.starts_with("load") || l.starts_with("unload")), "no load or eject at all: {lms}");
}

/// (#3207 review F2) The unmanaged utility endpoint's credential reaches the
/// container: `-i` and `--compactor-auth-header-stdin` on its argv, and the
/// header in the stdin blob under `compactor`, the pipe then closed (the fake
/// `docker run` reads stdin to EOF; an unclosed pipe hangs and times out).
#[test]
fn an_unmanaged_utility_endpoints_auth_is_piped_to_the_container() {
    let tmp = TempDir::new().unwrap();
    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{
            "schema_version": "2.1",
            "profiles": { "fast": { "models": [ {"id": "model-a", "n_ctx": 32000} ] } },
            "default_profile": "fast",
            "endpoints": {
                "mlx-local": { "url": "http://127.0.0.1:8080/v1", "dialect": "chat-completions-max-tokens",
                               "auth": { "type": "bearer", "key_env": "DARKMUX_TEST_3207_UTIL_KEY" } }
            },
            "internal": { "utility": { "id": "mlx-util", "n_ctx": 16384, "endpoint": "mlx-local" } }
        }"#,
    )
    .unwrap();
    fs::write(
        tmp.path().join("lms-ps.json"),
        r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000}]"#,
    )
    .unwrap();
    let (fake_bin, docker_log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))]);
    let real_path = std::env::var("PATH").unwrap_or_default();
    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMS_BIN", fake_bin.join("lms"))
        .env("DARKMUX_TEST_3207_UTIL_KEY", "util-secret")
        .env("FAKE_DOCKER_STATE_DIR", tmp.path())
        .env("PATH", format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()))
        .args(["dispatch", "coder", "--skip-preflight", "smoke"])
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .expect("darkmux runs");
    let log = fs::read_to_string(&docker_log).unwrap_or_default();
    let run = &log[log.find("run --rm").unwrap_or_else(|| panic!("no `docker run` in {log}"))..];
    let fence = run.find(" -- ").expect("the image fence");
    assert!(run[..fence].contains(" -i "), "stdin is kept open for the compactor's header: {run}");
    assert!(run.contains("--compactor-auth-header-stdin"), "{run}");
    assert!(!run.contains("--auth-header-stdin "), "the brain is on LM Studio and has no header: {run}");
    let blob = fs::read_to_string(tmp.path().join("docker.stdin")).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&blob).unwrap_or_else(|e| panic!("the stdin blob is not JSON ({e}): {blob:?}"));
    assert_eq!(v["compactor"]["header"], "Authorization", "{blob}");
    assert_eq!(v["compactor"]["value"], "Bearer util-secret", "{blob}");
    assert!(v.get("header").is_none(), "no brain header: {blob}");
}

/// (#3207) With no `endpoint` on the binding, the container's compactor
/// argv is today's: the namespaced id, and none of the unmanaged flags.
#[test]
fn a_utility_binding_with_no_endpoint_keeps_the_lm_studio_compactor_argv() {
    let tmp = TempDir::new().unwrap();
    let profiles_path = tmp.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"fast",
            "internal":{"utility":{"id":"util-4b","n_ctx":16384}}}"#,
    )
    .unwrap();
    fs::write(
        tmp.path().join("lms-ps.json"),
        r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000},
            {"identifier":"darkmux:util-4b","modelKey":"util-4b","status":"loaded","sizeBytes":1000000000,"contextLength":16384}]"#,
    )
    .unwrap();
    let (fake_bin, docker_log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))]);
    let real_path = std::env::var("PATH").unwrap_or_default();
    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMS_BIN", fake_bin.join("lms"))
        .env("FAKE_DOCKER_STATE_DIR", tmp.path())
        .env("PATH", format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()))
        .args(["dispatch", "coder", "--skip-preflight", "smoke"])
        .output()
        .expect("darkmux runs");
    let log = fs::read_to_string(&docker_log).unwrap_or_default();
    // The argv spans several log lines (the system prompt has newlines), so
    // read from `run` to the end of the log.
    let run = &log[log.find("run --rm").unwrap_or_else(|| panic!("no `docker run` in {log}"))..];
    assert!(run.contains("--compactor-model darkmux:util-4b "), "{run}");
    for absent in ["--compactor-chat-url", "--compactor-dialect", "--compactor-auth-header-stdin", "--auth-header-stdin"] {
        assert!(!run.contains(absent), "`{absent}` on an LM Studio compactor's argv: {run}");
    }
    let fence = run.find(" -- ").expect("the image fence");
    assert!(!run[..fence].contains(" -i "), "no stdin is kept open when no header rides it: {run}");
    assert!(!tmp.path().join("docker.stdin").exists(), "nothing was piped to the container");
}

/// (#3164) Runs a full local dispatch through the stable fakes, the model
/// resident and the runtime image built for this darkmux. The fake `docker
/// run` exits 0 with empty stdout, which is not an envelope: exactly what the
/// host's enrichment warns about when it reads one.
fn dispatch_through_fakes(extra: &[&str]) -> assert_cmd::assert::Assert {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("lms-ps.json"),
        r#"[{"identifier":"darkmux:model-a","modelKey":"model-a","status":"loaded","sizeBytes":1000000000,"contextLength":32000}]"#,
    )
    .unwrap();
    let (fake_bin, _log) = fake_docker_for_runtime_image(
        tmp.path(),
        &[("darkmux-runtime:latest", env!("CARGO_PKG_VERSION"))],
    );
    let mut args = vec!["--skip-preflight"];
    args.extend_from_slice(extra);
    let out = dispatch_with_fake_docker(tmp.path(), &fake_bin, &args);
    drop(tmp);
    out
}

/// (#3164) A text-mode dispatch never reads the runtime's stdout as an
/// envelope, so it never warns that it is not one. The pair below proves the
/// dispatch reached the enrichment point at all: with `--json` the same fake
/// output does draw the warning. Pins the call site in `dispatch()`, which
/// the helper's own unit tests cannot see (a falsification review proved
/// `runtime_stdout_for_caller(true, ...)` there left them green).
#[test]
fn a_text_mode_dispatch_does_not_warn_that_its_output_is_not_an_envelope() {
    dispatch_through_fakes(&[]).stderr(predicate::str::contains("not an envelope").not());
}

#[test]
fn a_json_dispatch_still_warns_when_its_output_is_not_an_envelope() {
    dispatch_through_fakes(&["--json"]).stderr(predicate::str::contains("not an envelope"));
}

// ─── #2923: a runtime image built for another darkmux is refused before it runs ──

/// Stable fake `docker` and `lms`, shared by every test in this binary and
/// parameterized by `$FAKE_DOCKER_STATE_DIR` (a per-test directory):
/// - `docker` appends its argv to `<state>/docker.log`; answers `version`;
///   answers `image inspect <ref>` from `<state>/docker-labels` (lines of
///   `<ref>=<label>`, empty label = present but unlabeled; an unlisted ref is
///   absent) in the `{{.Id}}|<label>` shape dispatch asks for; fails `pull`;
///   exits 0 for everything else.
/// - `lms` prints `<state>/lms-ps.json` for `ps` (or `[]`).
///
/// (#2923) Written ONCE per build at a stable path, never per test. macOS
/// runs an XProtect assessment on the first exec of every newly written
/// executable and those assessments serialize: measured, 48 concurrent
/// first-execs took up to 10.4s and 200 up to 21.2s, against 0.02s for
/// re-execs of an assessed file. A per-test fake under load therefore read
/// as a `docker image inspect` that did not answer within
/// `runtime_image::INSPECT_TIMEOUT` (15s), failing the test for a reason
/// that had nothing to do with it.
fn stable_cli_fakes() -> std::path::PathBuf {
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-fake-bin");
    fs::create_dir_all(&dir).unwrap();
    let docker = "#!/bin/sh\n\
        state=\"${FAKE_DOCKER_STATE_DIR:?the fake docker needs FAKE_DOCKER_STATE_DIR}\"\n\
        echo \"$*\" >> \"$state/docker.log\"\n\
        if [ \"$1\" = version ]; then echo 27.0.0; exit 0; fi\n\
        if [ \"$1\" = image ] && [ \"$2\" = inspect ]; then\n\
        for last; do :; done\n\
        if [ -f \"$state/docker-labels\" ]; then\n\
        while IFS= read -r entry; do\n\
        case \"$entry\" in \"$last=\"*) echo \"sha256:id-of-$last|${entry#\"$last=\"}\"; exit 0 ;; esac\n\
        done < \"$state/docker-labels\"\n\
        fi\n\
        echo \"Error response from daemon: No such image: $last\" >&2; exit 1\n\
        fi\n\
        if [ \"$1\" = pull ]; then echo 'pull denied' >&2; exit 1; fi\n\
        if [ \"$1\" = run ]; then case \" $* \" in *\" -i \"*) cat > \"$state/docker.stdin\" ;; esac; fi\n\
        exit 0\n";
    let lms = "#!/bin/sh\n\
        if [ -n \"$FAKE_DOCKER_STATE_DIR\" ]; then echo \"$*\" >> \"$FAKE_DOCKER_STATE_DIR/lms.log\"; fi\n\
        if [ \"$1\" = ps ] && [ -f \"$FAKE_DOCKER_STATE_DIR/lms-ps.json\" ]; then cat \"$FAKE_DOCKER_STATE_DIR/lms-ps.json\"; exit 0; fi\n\
        echo '[]'\nexit 0\n";
    for (name, body) in [("docker", docker), ("lms", lms)] {
        let path = dir.join(name);
        if fs::read_to_string(&path).ok().as_deref() == Some(body) {
            continue;
        }
        // Same-directory temp + atomic rename: parallel test processes never
        // exec a half-written file, and an unchanged fake is never re-created
        // (a re-created file is a new file to XProtect).
        let tmp = dir.join(format!("{name}.tmp.{}", std::process::id()));
        fs::write(&tmp, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::rename(&tmp, &path).unwrap();
    }
    dir
}

/// Pins the #2923 fix: asking for the fakes again must not re-create them.
#[test]
fn the_cli_fakes_are_written_once_not_per_test() {
    let first = stable_cli_fakes();
    let modified = |d: &std::path::Path| fs::metadata(d.join("docker")).unwrap().modified().unwrap();
    let before = modified(&first);
    std::thread::sleep(std::time::Duration::from_millis(20));
    let second = stable_cli_fakes();
    assert_eq!(first, second);
    assert_eq!(before, modified(&second), "an unchanged fake must not be rewritten");
}

/// Set up the stable fakes for one test: `labels` maps an image ref to the
/// version label its fake reports (`""` = present but unlabeled). Returns
/// (fake-bin dir, docker log path). Use with [`dispatch_with_fake_docker`],
/// which points the fakes at `tmp`.
fn fake_docker_for_runtime_image(
    tmp: &std::path::Path,
    labels: &[(&str, &str)],
) -> (std::path::PathBuf, std::path::PathBuf) {
    let lines: String = labels.iter().map(|(image, label)| format!("{image}={label}\n")).collect();
    fs::write(tmp.join("docker-labels"), lines).unwrap();
    (stable_cli_fakes(), tmp.join("docker.log"))
}

fn dispatch_with_fake_docker(
    tmp: &std::path::Path,
    fake_bin: &std::path::Path,
    extra: &[&str],
) -> assert_cmd::assert::Assert {
    dispatch_role_with_fake_docker(tmp, fake_bin, "coder", extra)
}

fn dispatch_role_with_fake_docker(
    tmp: &std::path::Path,
    fake_bin: &std::path::Path,
    role: &str,
    extra: &[&str],
) -> assert_cmd::assert::Assert {
    let profiles_path = tmp.join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{"profiles":{"fast":{"models":[{"id":"model-a","n_ctx":32000}]}},"default_profile":"fast"}"#,
    )
    .unwrap();
    let real_path = std::env::var("PATH").unwrap_or_default();
    let mut args = vec!["dispatch", role];
    args.extend_from_slice(extra);
    args.push("smoke");
    darkmux_cmd()
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMS_BIN", fake_bin.join("lms"))
        .env("FAKE_DOCKER_STATE_DIR", tmp)
        .env(
            "PATH",
            format!("{}:{}:{real_path}", fake_bin.display(), docker_shim_dir().display()),
        )
        .args(&args)
        .assert()
}

/// Nothing beyond inspecting images may have happened: no container, no
/// extraction. (A pull may be attempted on the default path; it fails here.)
fn assert_no_container_ran(log: &std::path::Path) {
    let calls = fs::read_to_string(log).unwrap_or_default();
    for line in calls.lines() {
        assert!(
            !(line.starts_with("run ") || line.starts_with("create ")),
            "a container was started before the refusal: {line}\nall calls:\n{calls}"
        );
    }
}

#[test]
fn dispatch_refuses_an_explicit_unlabeled_darkmux_runtime_tag_before_running() {
    // The operator's side-by-side case: `--image darkmux-runtime:4.0-rc`,
    // built with no DARKMUX_VERSION build-arg. It must be checked (not treated
    // as a BYO image and injected), and refused naming the image and the fix.
    let tmp = TempDir::new().unwrap();
    let (fake_bin, log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:4.0-rc", "")]);
    let version = env!("CARGO_PKG_VERSION");
    dispatch_with_fake_docker(tmp.path(), &fake_bin, &["--image", "darkmux-runtime:4.0-rc"])
        .failure()
        .stderr(
            predicate::str::contains("refusing to dispatch")
                .and(predicate::str::contains("`darkmux-runtime:4.0-rc`"))
                .and(predicate::str::contains("no version label"))
                .and(predicate::str::contains(format!(
                    "docker build --build-arg DARKMUX_VERSION={version} -f runtime/Dockerfile -t darkmux-runtime:4.0-rc ."
                ))),
        );
    assert_no_container_ran(&log);
    let calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !calls.contains("pull"),
        "an explicit tag is never replaced by a pull:\n{calls}"
    );
}

#[test]
fn dispatch_refuses_an_explicit_mismatched_darkmux_runtime_tag_naming_both_versions() {
    let tmp = TempDir::new().unwrap();
    let (fake_bin, log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:4.0-rc", "0.0.1")]);
    let version = env!("CARGO_PKG_VERSION");
    dispatch_with_fake_docker(tmp.path(), &fake_bin, &["--image", "darkmux-runtime:4.0-rc"])
        .failure()
        .stderr(
            predicate::str::contains("built for darkmux 0.0.1")
                .and(predicate::str::contains(format!("this darkmux is {version}"))),
        );
    assert_no_container_ran(&log);
}

#[test]
fn dispatch_skips_a_stale_unlabeled_latest_and_refuses_when_the_pin_cannot_be_pulled() {
    // The Studio's shape (#2923): an unlabeled local `darkmux-runtime:latest`
    // and no pinned image. The local image must not run; with the pull
    // failing, the refusal names the skipped image, this version, and the fix.
    let tmp = TempDir::new().unwrap();
    let (fake_bin, log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", "")]);
    let version = env!("CARGO_PKG_VERSION");
    let pinned = format!("ghcr.io/kstrat2001/darkmux-runtime:{version}");
    dispatch_with_fake_docker(tmp.path(), &fake_bin, &[])
        .failure()
        .stderr(
            predicate::str::contains("`darkmux-runtime:latest` carries no version label")
                .and(predicate::str::contains(format!("this darkmux is {version}")))
                .and(predicate::str::contains(format!("DARKMUX_VERSION={version}")))
                .and(predicate::str::contains("failed to pull")),
        );
    let calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(calls.contains(&format!("pull {pinned}")), "the pin was tried:\n{calls}");
    assert_no_container_ran(&log);
}

#[test]
fn dispatch_skip_preflight_still_refuses_a_stale_unlabeled_latest() {
    // (#2923 review C1) `--skip-preflight` (and the `skip_preflight` mission
    // step key) skips the daemon probe only. It used to return
    // `darkmux-runtime:latest` unchecked, so the Studio's stale image ran.
    let tmp = TempDir::new().unwrap();
    let (fake_bin, log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", "")]);
    dispatch_with_fake_docker(tmp.path(), &fake_bin, &["--skip-preflight"])
        .failure()
        .stderr(predicate::str::contains("`darkmux-runtime:latest` carries no version label"));
    let calls = fs::read_to_string(&log).unwrap_or_default();
    assert!(
        !calls.lines().any(|l| l.starts_with("version")),
        "the daemon probe is what --skip-preflight skips:\n{calls}"
    );
    assert_no_container_ran(&log);
}

#[test]
fn dispatch_says_pulling_the_pinned_image_not_that_none_is_local_after_a_skip() {
    // (#2923 review C8) Right after "local `darkmux-runtime:latest` … not
    // using it", the pull line must not claim there is no local image.
    let tmp = TempDir::new().unwrap();
    let (fake_bin, _log) =
        fake_docker_for_runtime_image(tmp.path(), &[("darkmux-runtime:latest", "0.0.1")]);
    dispatch_with_fake_docker(tmp.path(), &fake_bin, &[])
        .failure()
        .stderr(
            predicate::str::contains("pulling the version-pinned runtime image")
                .and(predicate::str::contains("no local runtime image").not()),
        );
}

#[test]
fn dispatch_byo_image_takes_its_injected_runtime_from_the_matching_image_not_a_stale_latest() {
    // (#703 + #2923) `--image rust:slim` injects darkmux's runtime binary,
    // extracted from a darkmux image. That source must be the image built
    // for this darkmux, not a stale local `:latest`, or the injected runtime
    // is stale and the #1730 cache stamps it as current.
    let tmp = TempDir::new().unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let pinned = format!("ghcr.io/kstrat2001/darkmux-runtime:{version}");
    let (fake_bin, log) = fake_docker_for_runtime_image(
        tmp.path(),
        &[("darkmux-runtime:latest", ""), (pinned.as_str(), version)],
    );
    // The fake `docker create` prints no container id, so extraction stops
    // right there; what matters is which image it was asked to extract from.
    let _ = dispatch_with_fake_docker(tmp.path(), &fake_bin, &["--image", "rust:slim"]);
    let calls = fs::read_to_string(&log).unwrap_or_default();
    // By the id the gate checked (#2923 review C6), never by a tag.
    assert!(
        calls.contains(&format!("create -- sha256:id-of-{pinned}")),
        "the injected runtime comes from the pinned image:\n{calls}"
    );
    assert!(
        !calls.contains("create -- darkmux-runtime:latest")
            && !calls.contains("create -- sha256:id-of-darkmux-runtime:latest"),
        "never from the stale local tag:\n{calls}"
    );
}

// ─── #2124: SIGTERM mid-probe leaves a terminal record + no orphaned curl ──

/// A tiny local server that ACCEPTS every connection and never responds —
/// makes a review probe's remote `curl` call (`darkmux-crew`'s
/// `remote_chat_attempt`) hang exactly the way a live LLM endpoint that
/// stopped answering would. Each accepted connection gets its own thread
/// that DRAINS whatever the peer sends (curl's request line, headers, and
/// body all arrive before curl blocks waiting for a response) and keeps
/// the socket open across every `Ok(n > 0)` read — the connection is only
/// released, and the stream only dropped, once a read returns `Ok(0)`
/// (peer sent FIN) or `Err` (peer reset). That is the instant `curl`
/// itself actually dies, which is what [`Self::wait_for_a_connection_to_close`]
/// below waits on.
///
/// (#2461) An earlier version of this handler read exactly ONE byte and
/// then let `stream` fall out of scope — which itself closed the
/// server's end of the socket right after curl's very first byte
/// (`'P'` of `POST`) landed. Two bugs from that one line: the stub never
/// actually held a connection open (curl got an immediate empty reply and
/// exited in milliseconds, so there was never a long-lived process for
/// `assert_no_surviving_remote_curl` to find), and the "closed" signal
/// fired on the request ARRIVING rather than on a real peer close. The
/// loop below fixes both: nothing closes this end until the peer does.
///
/// This is a more precise proof of reaping than polling `ps`/`pgrep` for a
/// process that might not exist yet: it observes the OS actually tearing
/// the connection down, not just a name disappearing from a process list.
struct HangingStubServer {
    port: u16,
    accepted_rx: std::sync::mpsc::Receiver<()>,
    closed_rx: std::sync::mpsc::Receiver<()>,
}

impl HangingStubServer {
    fn start() -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the stub listener");
        let port = listener.local_addr().unwrap().port();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel::<()>();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = accepted_tx.send(());
                let closed_tx = closed_tx.clone();
                // (#2461) This reader thread's own lifetime is bounded by
                // the PEER, never by this process: it only returns once
                // curl's socket actually closes (curl exits, whether from
                // the production SIGKILL reap, its own `-m` bound, or the
                // whole test binary exiting and tearing down every fd on
                // the way out). Every caller that blocks on
                // `closed_rx`/`accepted_rx` already bounds ITS OWN wait
                // with `recv_timeout`, so a peer that never closes fails
                // that caller's assertion instead of hanging the suite.
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut buf = [0u8; 8192];
                    loop {
                        match stream.read(&mut buf) {
                            // The peer is still sending (or handed back a
                            // short read) — keep draining without closing
                            // our end. This server never writes a
                            // response, so curl blocks waiting for one
                            // until it is killed or its own `-m` bound
                            // fires.
                            Ok(n) if n > 0 => continue,
                            // (#2461 review) EINTR is NOT a peer close --
                            // it is a signal landing on THIS process while
                            // the read was parked. `std`'s bare
                            // `Read::read` does not retry it (only
                            // `read_exact`/`read_to_end` do), so without
                            // this arm a stray signal would fire the
                            // "closed" signal while curl is still very much
                            // alive -- re-opening exactly the false-`closed`
                            // hole this loop exists to close.
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            // Ok(0): peer sent FIN. Err: peer reset.
                            // Either way this is a REAL close, not the
                            // request merely arriving.
                            _ => break,
                        }
                    }
                    let _ = closed_tx.send(());
                    // `stream` drops here, AFTER the real peer close —
                    // never before it.
                });
            }
        });
        Self { port, accepted_rx, closed_rx }
    }

    /// Block until curl has actually connected — the precise "now it's
    /// mid-probe" signal this test sends SIGTERM against, in place of a
    /// fixed sleep that would either race a slow CI runner or waste time
    /// on a fast one.
    fn wait_for_a_connection(&self, timeout: std::time::Duration) -> bool {
        self.accepted_rx.recv_timeout(timeout).is_ok()
    }

    /// Block until SOME accepted connection's read returned — i.e. some
    /// `curl` this test's review dispatch spawned has been torn down.
    fn wait_for_a_connection_to_close(&self, timeout: std::time::Duration) -> bool {
        self.closed_rx.recv_timeout(timeout).is_ok()
    }
}

/// (#2265 review) A stub endpoint that ANSWERS — the counterpart to
/// `HangingStubServer`, for tests that need a dispatch to run to completion
/// and leave its flow records behind rather than to hang mid-probe. Replies
/// to every request with one minimal chat completion. No model, no Docker: the
/// role it serves is tool-less, so `dispatch_internal` takes the light
/// single-shot hosted path (a plain host `curl`).
struct RespondingStubServer {
    port: u16,
}

impl RespondingStubServer {
    fn start() -> Self {
        Self::start_with(|_| "ack".to_string())
    }

    /// The same stub, replying with the content `reply` picks from the full
    /// request text (head and body). `lab loop --ab` uses it so the injected
    /// context can move the verdict.
    fn start_with(reply: fn(&str) -> String) -> Self {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("binding the stub listener");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                std::thread::spawn(move || {
                    use std::io::Write;
                    let request = read_http_request(&mut stream);
                    let body = serde_json::json!({
                        "choices": [{ "message": { "content": reply(&request) } }],
                        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                    })
                    .to_string();
                    let _ = stream.write_all(
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    );
                    let _ = stream.flush();
                });
            }
        });
        Self { port }
    }
}

/// Read one HTTP request: the head, then as many body bytes as its
/// `Content-Length` names (curl waits for the response, so this terminates).
/// Answers an `Expect: 100-continue` so a large body is sent at once.
fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::{Read, Write};
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut continued = false;
    loop {
        let text = String::from_utf8_lossy(&buf).to_string();
        if let Some(head_end) = text.find("\r\n\r\n") {
            let head = text[..head_end].to_ascii_lowercase();
            if !continued && head.contains("expect: 100-continue") {
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                continued = true;
            }
            let want = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if buf.len() >= head_end + 4 + want {
                return text;
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&buf).to_string(),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn responding_endpoint_profiles_json(port: u16) -> String {
    format!(
        r#"{{
            "profiles": {{
                "stub": {{
                    "models": [
                        {{"id": "stub-model", "n_ctx": 8000, "endpoint": "stub"}}
                    ]
                }}
            }},
            "endpoints": {{"stub": {{"url": "http://127.0.0.1:{port}"}}}},
            "default_profile": "stub"
        }}"#
    )
}

/// (#2914) A registry whose ONLY model is the machine utility binding: the
/// radio routing seat runs on it, over the LMStudio URL the test points at
/// its stub (`DARKMUX_LMSTUDIO_URL`), with `DARKMUX_LMS_BIN=/usr/bin/true`
/// so the residency preflight never shells to a real LMStudio. `n_ctx`
/// small on purpose: nothing here loads anything.
fn utility_binding_profiles_json() -> String {
    r#"{
        "profiles": { "work": { "models": [ {"id": "stub-worker", "n_ctx": 8000} ] } },
        "default_profile": "work",
        "internal": { "utility": { "id": "stub-util", "n_ctx": 8000 } }
    }"#
    .to_string()
}

fn hanging_endpoint_profiles_json(port: u16) -> String {
    format!(
        r#"{{
            "profiles": {{
                "hang": {{
                    "models": [
                        {{"id": "stub-model", "n_ctx": 8000, "endpoint": "hang"}}
                    ]
                }}
            }},
            "endpoints": {{"hang": {{"url": "http://127.0.0.1:{port}"}}}},
            "default_profile": "hang"
        }}"#
    )
}

/// Assert that no `curl` spawned by the darkmux child `pid` outlives it.
/// Polls the process table for that child's own `darkmux-remote-<pid>-`
/// config-file marker (see `remote_chat_attempt`) for up to 30s: the OS
/// tears the table down asynchronously after SIGKILL, and instrumented
/// (coverage) builds and loaded hosts are slower than a fixed settle delay
/// allows for. A clean table returns on the first poll, so the bound costs
/// nothing unless a curl really survives (#2976).
/// Scoped to `pid` so a sibling test's live curl is never mistaken for a
/// survivor of this one.
fn assert_no_surviving_remote_curl(pid: u32, label: &str) {
    let marker = format!("darkmux-remote-{pid}-");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let survivors = loop {
        let Ok(out) = std::process::Command::new("pgrep").args(["-f", &marker]).output() else {
            return; // no `pgrep` on this image — the socket-close proof already covers it
        };
        let survivors = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if survivors.is_empty() || std::time::Instant::now() >= deadline {
            break survivors;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(
        survivors.is_empty(),
        "a darkmux {label} curl process is still running after the parent exited: {survivors}"
    );
}

/// (#2476 review round 2, MUST FIX 4) `darkmux acp`'s own OS-signal
/// wiring (`acp::run()`'s `tokio::spawn(host_shutdown_reap_loop(
/// reap_on_host_shutdown))`, installed unconditionally before the ACP
/// stdio loop starts serving) has NEVER been constructed by any test —
/// every existing `acp.rs` signal test proves a piece of the mechanism
/// in-process (`wait_for_host_shutdown_signal_ready` reacts to a real
/// SIGTERM, `host_shutdown_reap_loop` calls its `on_signal` callback,
/// `child_registry::kill_all` kills a real registered pid), but nothing
/// spawns the REAL `darkmux acp` binary and signals it. `src/acp.rs`'s
/// own production closure (`reap_on_host_shutdown`, wired into `run()`)
/// was consequently silently deletable — deleting the `tokio::spawn(...)`
/// call in `run()` leaves every existing unit test green, since none of
/// them construct `acp::run()` itself.
///
/// This spawns the real binary in `acp` mode with piped stdio (stdin
/// held open by this test so the ACP stdio loop never sees an EOF that
/// would exit the process on its own, independent of signal handling —
/// this test needs the process to still be alive when SIGTERM lands, not
/// racing an unrelated early exit), waits for it to be observably
/// running, sends a real SIGTERM, and asserts it exits within a bound at
/// the documented exit code (143, 128 + SIGTERM: `reap_on_host_shutdown`'s own
/// `std::process::exit(shutdown_exit_code(..))`, matching the mission-launch SIGTERM
/// precedent's exit code elsewhere in this file).
///
/// RED-PROVED by hand: commenting out the `tokio::spawn(host_shutdown_
/// reap_loop(reap_on_host_shutdown));` line in `acp::run()` makes this
/// test fail — the process then has no signal handler installed at all,
/// SIGTERM takes default disposition (process-terminated-by-signal, no
/// exit code), and `exit_status.code()` reports `None` instead of
/// `Some(143)`, so the process also never got the chance to reap
/// anything it might have had in flight.
///
/// **Retries, growing the pre-signal wait, rather than one fixed sleep.**
/// There is no in-process readiness latch reachable from OUTSIDE a spawned
/// BINARY the way `acp.rs`'s own `wait_for_host_shutdown_signal_ready`
/// tests use one — a fixed sleep is the only pre-signal readiness signal
/// available here, and measured directly on this machine under real
/// concurrent load (multiple live `darkmux` processes + other cargo
/// activity, `uptime` load average in the 20s), even 2.5s was
/// insufficient often enough to make a single fixed-sleep attempt
/// unreliable — a genuinely loaded box can push a debug binary's tokio
/// runtime startup + first task scheduling round past that. Retrying
/// with a longer wait on each attempt (rather than one long wait
/// up-front) keeps the common case fast while still tolerating a
/// once-in-a-while slow scheduling round without flaking outright.
#[test]
fn acp_sigterm_reaps_children_and_exits_143() {
    const WAITS_MS: [u64; 4] = [1_000, 3_000, 6_000, 10_000];
    let mut last_debug = String::new();

    for (attempt, wait_ms) in WAITS_MS.iter().enumerate() {
        let mut child = darkmux_std_cmd()
            .args(["acp"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawning darkmux acp");
        let pid = child.id();
        // Held so the child's stdin never sees EOF — an ACP agent seeing
        // EOF on stdin is a legitimate "the client disconnected" exit on
        // its own, which would race this test's SIGTERM instead of
        // proving anything about signal handling. Never written to; the
        // ACP protocol handshake is irrelevant here —
        // `host_shutdown_reap_loop` is spawned independently of (and
        // before) the stdio-driven `serve()` loop.
        let _stdin_holder = child.stdin.take();

        std::thread::sleep(std::time::Duration::from_millis(*wait_ms));

        assert!(
            child.try_wait().expect("polling darkmux acp before SIGTERM").is_none(),
            "darkmux acp must still be running before SIGTERM — an early exit here would prove \
             nothing about signal handling"
        );

        let kill_status = std::process::Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status()
            .expect("running kill -TERM");
        assert!(kill_status.success(), "kill -TERM itself must succeed");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let exit_status = loop {
            if let Some(status) = child.try_wait().expect("polling darkmux acp after SIGTERM") {
                break status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "darkmux acp did not exit within 5s of SIGTERM (#2476 review round 2 regression)"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        };

        if exit_status.code() == Some(143) {
            return; // PASS — the documented signal-handling contract held.
        }

        // A signal-terminated exit (no code at all) with a SHORT wait
        // behind it is exactly the "listener wasn't installed yet on a
        // loaded box" outcome this retry loop exists to tolerate — but
        // ONLY on the shortest attempt; a longer wait still landing here
        // stops looking like scheduling noise. Any OTHER exit code (a
        // real crash / clean-but-wrong exit) is never worth retrying —
        // that is a genuine finding, reported immediately.
        use std::io::Read;
        let mut out = String::new();
        let mut err = String::new();
        let _ = child.stdout.take().unwrap().read_to_string(&mut out);
        let _ = child.stderr.take().unwrap().read_to_string(&mut err);
        last_debug = format!(
            "attempt {} (wait={wait_ms}ms): exit_status={exit_status:?} stdout={out:?} stderr={err:?}",
            attempt + 1
        );
        if exit_status.code().is_some() {
            panic!(
                "darkmux acp exited with an unexpected but well-formed code (not a signal-\
                 disposition race — not worth retrying): {last_debug}"
            );
        }
    }

    panic!(
        "darkmux acp never reached its documented SIGTERM exit code (143) across {} attempts \
         with growing pre-signal waits (up to {}ms) — this is no longer plausibly scheduling \
         noise. Last attempt: {last_debug}",
        WAITS_MS.len(),
        WAITS_MS.last().unwrap()
    );
}

/// Poll `GET /health` on `port` until it answers or `timeout` elapses —
/// a real observable readiness signal for `darkmux serve`, not a fixed
/// sleep.
fn wait_for_serve_health(port: u16, timeout: std::time::Duration) {
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(200)).is_ok() {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "darkmux serve on :{port} never became reachable");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// (#2476 review round 2, MUST FIX 4) `darkmux_serve::run()`'s own
/// shutdown wiring — specifically the `reap_dispatch_children_on_
/// shutdown()` call inside `run()`'s shutdown task — has NEVER been
/// constructed by any test. `lib_tests.rs`'s own
/// `reap_dispatch_children_on_shutdown_kills_a_real_registered_child`
/// calls that function DIRECTLY (its own doc concedes "no OS signal
/// needed HERE") — proving the function's own behavior, never that
/// `run()` actually CALLS it on a real SIGTERM. Deleting the call site
/// (`crates/darkmux-serve/src/lib.rs`'s `reap_dispatch_children_on_
/// shutdown();` inside `run()`) leaves every existing `darkmux-serve`
/// unit test green.
///
/// This spawns a real `darkmux serve` daemon with a `DARKMUX_PROFILES`
/// registry naming a HANGING endpoint (the same `HangingStubServer` +
/// `hanging_endpoint_profiles_json` fixture the SIGTERM-mid-dispatch tests
/// above use — no model dispatch required), SUBMITS one job for a tool-less
/// role to the daemon's fleet listener (#2916: the Redis work queue this
/// test used to publish onto is retired) so the daemon runs it and blocks
/// on a real `curl` to the hanging stub — a REAL in-flight dispatch child
/// registered in `child_registry` — then sends a real SIGTERM and asserts:
/// the daemon exits within a bound, and the `curl` child is torn down
/// rather than orphaned past the parent's exit.
///
/// The submission goes through the production gate end to end: the fleet
/// token, then the identity provider's real command-line adapter (a fake
/// `tailscale` script first on `PATH`, answering `status`/`whois` for this
/// machine's own non-loopback address, which is what the listener binds),
/// then the allow-list read from `config.json`.
///
/// **Scope, stated honestly.** The hosted/curl path (a tool-less role,
/// which this test uses) needs only `kill_all`'s SIGKILL to reap
/// cleanly. So this test proves the production wiring is exercised and
/// that a real curl child does not orphan past `darkmux serve`'s exit — it
/// does NOT reach the container-specific `docker kill <container>` window,
/// which needs Docker + the runtime image.
///
/// RED-PROVED by hand: commenting out the `reap_dispatch_children_on_
/// shutdown();` call inside `darkmux-serve/src/lib.rs`'s `run()` makes
/// this test fail — the job's `curl` child is never signaled.
#[test]
fn serve_sigterm_reaps_the_fleet_runners_curl_child() {
    let stub = HangingStubServer::start();
    let Some(daemon) = spawn_fleet_daemon(&hanging_endpoint_profiles_json(stub.port), None) else {
        eprintln!("skipping: this machine has no non-loopback address to bind the fleet listener to");
        return;
    };
    let FleetDaemon { child: mut serve_child, serve_port: _, fleet_addr } = daemon;
    let serve_pid = serve_child.id();

    let job = darkmux_fleet::build_work_job(
        "cli-test-serve-node".to_string(),
        "pr-reviewer".to_string(),
        "hang please".to_string(),
        darkmux_types::session_id::SessionId::adhoc(
            darkmux_types::session_id::RunId::mission("cli-test").unwrap(),
            "pr-reviewer",
            "cli-test-serve-sigterm-session",
        ),
        None,
        None,
        None,
        // (#2976) The job's own timeout (curl's `-m`) must far outlast
        // FLEET_TEST_HANG_BOUND: a curl that gives up on its own also closes
        // its connection, and the close-wait below could no longer tell a
        // reaped child from a timed-out one.
        600,
        None,
    );
    let url = format!("http://{fleet_addr}{}", darkmux_fleet::SUBMISSION_PATH);
    let (code, reply) = darkmux_fleet::post_submission(
        &url,
        "cli-test-fleet-token",
        &darkmux_fleet::WorkSubmission::new(job, false),
        std::time::Duration::from_secs(10),
    )
    .expect("submitting the job to the fleet listener");
    assert_eq!(code, 202, "the listener must accept the job: {reply:?}");
    assert_eq!(reply.profile.as_deref(), Some("hang"));

    // A REAL observable readiness signal, not a fixed sleep: the job's
    // dispatch `curl` has actually reached the hanging stub.
    assert!(
        stub.wait_for_a_connection(FLEET_TEST_HANG_BOUND),
        "the submitted job never reached a dispatch call to the stub server within {FLEET_TEST_HANG_BOUND:?}"
    );

    let kill_status = std::process::Command::new("kill")
        .args(["-TERM", &serve_pid.to_string()])
        .status()
        .expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    loop {
        if let Some(status) = serve_child.try_wait().expect("polling darkmux serve after SIGTERM") {
            eprintln!("darkmux serve exited with {status:?}");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "darkmux serve did not exit within {FLEET_TEST_HANG_BOUND:?} of SIGTERM (#2476 review round 2 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }

    assert!(
        stub.wait_for_a_connection_to_close(FLEET_TEST_HANG_BOUND),
        "no curl connection to the stub server was ever torn down: the submitted job's dispatch \
         child survived the daemon's own exit (#2476 review round 2 regression)"
    );
    assert_no_surviving_remote_curl(serve_pid, "serve");
}

/// (#2916) A running `darkmux serve` with its fleet listener on, the gate
/// wired end to end: the fleet token, then a fake `tailscale` tool first on
/// PATH (its `status` reports this machine at its own non-loopback address,
/// `whois` of that address names a PEER node, `nPEERTEST`), then the
/// allow-list (`config.json`) trusting that node for profile `hang` and role
/// `pr-reviewer`. `nofile` pins the daemon's open-file limit (soft AND
/// hard) before exec. `None` when the machine has no non-loopback address.
struct FleetDaemon {
    child: DirectChildGuard,
    serve_port: u16,
    fleet_addr: std::net::SocketAddr,
}

/// (#2976) The bound on every wait in the fleet-daemon tests below. Each is
/// a polled condition that returns the moment it holds, so the bound only
/// decides how long a REAL hang takes to fail; it is not the claim. The old
/// 3s to 20s bounds failed on a loaded host with nothing wrong.
const FLEET_TEST_HANG_BOUND: std::time::Duration = std::time::Duration::from_secs(60);

fn spawn_fleet_daemon(profiles_json: &str, nofile: Option<u64>) -> Option<FleetDaemon> {
    // A UDP `connect` sends nothing; it only picks the outbound address.
    let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("192.0.2.1:9").map(|_| s))
        .and_then(|s| s.local_addr())
        .map(|a| a.ip())
        .ok()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())?;
    let (home, darkmux_home) = isolated_roots();
    let profiles_path = darkmux_home.join("profiles.json");
    fs::write(&profiles_path, profiles_json).unwrap();
    let flows_dir = darkmux_home.join("flows");
    fs::create_dir_all(&flows_dir).unwrap();
    fs::write(
        darkmux_home.join("config.json"),
        r#"{"fleet":{"accept_work":{"peer-test":{"node_id":"nPEERTEST","profiles":["hang"],"roles":["pr-reviewer"]}}}}"#,
    )
    .unwrap();
    let fake_bin = darkmux_home.join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let tool = fake_bin.join("tailscale");
    fs::write(
        &tool,
        format!(
            "#!/bin/sh\ncase \"$1\" in\n  status) echo '{{\"BackendState\":\"Running\",\"Self\":{{\"ID\":\"nSELFTEST\",\"DNSName\":\"studio.tailnet-example.ts.net.\",\"TailscaleIPs\":[\"{lan_ip}\"]}},\"Peer\":{{}}}}' ;;\n  whois) case \"$3\" in {lan_ip}*) echo '{{\"Node\":{{\"StableID\":\"nPEERTEST\",\"Name\":\"peer.tailnet-example.ts.net.\",\"Addresses\":[\"{lan_ip}/32\"]}}}}' ;; *) echo 'peer not found' >&2; exit 1 ;; esac ;;\n  *) exit 2 ;;\nesac\n"
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // (#2976) Exec the fake tool once before the daemon can. On macOS the
    // first exec of a freshly written executable can take tens of seconds on
    // a loaded host (measured 2.4s to 32s; the second takes milliseconds),
    // which would land inside the daemon's bounded identity lookup. An
    // unknown subcommand is a side-effect-free `exit 2`.
    let _ = std::process::Command::new(&tool).arg("warm-up").status();
    let path = format!(
        "{}:{}:{}",
        fake_bin.display(),
        docker_shim_dir().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let serve_port = daemon_port();
    let fleet_port = daemon_port();
    let mut cmd = darkmux_std_cmd();
    cmd.env("HOME", &home)
        .env("DARKMUX_HOME", &darkmux_home)
        .env("PATH", &path)
        .env("DARKMUX_MACHINE_ID", "cli-test-serve-node")
        .env("DARKMUX_SERVE_TOKEN", "cli-test-fleet-token")
        .env("DARKMUX_FLEET_LISTENER_ENABLED", "true")
        .env("DARKMUX_FLEET_LISTENER_PORT", fleet_port.to_string())
        .env("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0")
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_FLOWS_DIR", &flows_dir)
        .args(["serve", "--bind", "127.0.0.1", "--port", &serve_port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(n) = nofile {
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let lim = libc::rlimit { rlim_cur: n as libc::rlim_t, rlim_max: n as libc::rlim_t };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let child = DirectChildGuard(cmd.spawn().expect("spawning darkmux serve"));
    // (#2976) Readiness waits are hang guards, sized for a loaded host: a
    // freshly built binary's first exec alone can take seconds on a busy Mac.
    wait_for_serve_health(serve_port, FLEET_TEST_HANG_BOUND);
    let fleet_addr = std::net::SocketAddr::new(lan_ip, fleet_port);
    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    while std::net::TcpStream::connect_timeout(&fleet_addr, std::time::Duration::from_millis(200)).is_err() {
        assert!(std::time::Instant::now() < deadline, "the fleet listener never came up on {fleet_addr}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Some(FleetDaemon { child, serve_port, fleet_addr })
}

/// (#2916 re-review C3) `darkmux serve` raises its open-file soft limit at
/// start: started at 256 (launchd's default) with a higher hard limit, the
/// running daemon reports a soft limit well above 256.
#[test]
fn serve_raises_its_open_file_soft_limit_at_start() {
    let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: getrlimit on a stack struct.
    unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
    #[allow(clippy::unnecessary_cast)] // `rlim_t` is not u64 on every target
    let hard = lim.rlim_max as u64;
    if hard <= 1024 {
        eprintln!("skipping: this process's hard open-file limit ({hard}) leaves no room to raise");
        return;
    }
    let (home, darkmux_home) = isolated_roots();
    let port = daemon_port();
    let mut cmd = darkmux_std_cmd();
    cmd.env("HOME", &home)
        .env("DARKMUX_HOME", &darkmux_home)
        .env("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0")
        .args(["serve", "--bind", "127.0.0.1", "--port", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only setrlimit between fork and exec.
        unsafe {
            cmd.pre_exec(move || {
                let lim = libc::rlimit { rlim_cur: 256, rlim_max: hard as libc::rlim_t };
                if libc::setrlimit(libc::RLIMIT_NOFILE, &lim) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let _child = DirectChildGuard(cmd.spawn().expect("spawning darkmux serve"));
    // (#3100) A hang guard sized for a loaded host, like the fleet daemon's.
    wait_for_serve_health(port, FLEET_TEST_HANG_BOUND);
    let body = ureq::get(&format!("http://127.0.0.1:{port}/health")).call().unwrap().into_string().unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let soft = v["open_file_limit"].as_u64().expect("the daemon reports its open-file limit to loopback");
    assert!(soft >= 1024, "the daemon's soft open-file limit stayed at {soft}");
}

/// (#3007) A daemon started with `--port N` (a port config never heard of) is found
/// by every client on the machine: doctor's `daemon reachable` row names the
/// record as its source, the `fleet token` row asks THAT daemon (token set in
/// its environment only) and passes, and a clean shutdown removes the record.
#[test]
fn a_daemon_started_with_a_port_flag_is_found_by_doctor_and_unrecorded_on_exit() {
    let port = daemon_port();
    assert_ne!(port, 8765, "the test needs a port the built-in default does not name");
    let mut cmd = darkmux_std_cmd();
    let env_of = |cmd: &std::process::Command, key: &str| {
        cmd.get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(key))
            .and_then(|(_, v)| v.map(std::ffi::OsStr::to_os_string))
            .unwrap_or_else(|| panic!("{key} is set on the spawn"))
    };
    let (home, darkmux_home) = (env_of(&cmd, "HOME"), env_of(&cmd, "DARKMUX_HOME"));
    cmd.env("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0")
        .env("DARKMUX_SERVE_TOKEN", "test-only-fleet-token")
        .args(["serve", "--bind", "127.0.0.1", "--port", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = DirectChildGuard(cmd.spawn().expect("spawning darkmux serve"));
    // (#3100) Hang guards sized for a loaded host, like the fleet daemon's:
    // each poll returns the moment the daemon answers.
    wait_for_serve_health(port, FLEET_TEST_HANG_BOUND);
    let record = std::path::Path::new(&darkmux_home).join("run/daemon.json");
    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    while !record.exists() {
        assert!(std::time::Instant::now() < deadline, "the daemon never recorded where it bound");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let out = darkmux_std_cmd()
        .env("HOME", &home)
        .env("DARKMUX_HOME", &darkmux_home)
        .env("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9")
        .env("DARKMUX_LMS_BIN", "/nonexistent/lms")
        .env_remove("DARKMUX_SERVE_TOKEN")
        // The `fleet token` row prints only on a machine that takes or sends
        // fleet work; the daemon above was not told, doctor is.
        .env("DARKMUX_FLEET_LISTENER_ENABLED", "true")
        .args(["doctor", "--verbose"])
        .output()
        .unwrap();
    // Doctor wraps long rows: compare on single-spaced text.
    let stdout = String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(stdout.contains(&format!("daemon reachable reachable · viewer http://127.0.0.1:{port}/")), "{stdout}");
    assert!(stdout.contains("address from the running daemon's record"), "{stdout}");
    assert!(stdout.contains("fleet token set in the running daemon's environment only"), "{stdout}");

    // SAFETY: SIGTERM to our own child.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let _ = child.wait();
    assert!(!record.exists(), "a clean shutdown removes the record");
}

/// (#2916 review M1) A tokenless peer flooding the fleet listener with
/// half-sent requests must not take the daemon down: under an open-file
/// limit of 256 (launchd's default; pinned soft AND hard so the daemon
/// cannot raise it), 300 half-open connections leave the VIEWER port
/// answering `/health`, and the listener closes a half-sent request once
/// its header deadline passes.
#[test]
fn a_flooded_fleet_listener_leaves_the_viewer_answering() {
    use std::io::{Read, Write};
    let Some(daemon) = spawn_fleet_daemon(&hanging_endpoint_profiles_json(1), Some(256)) else {
        eprintln!("skipping: this machine has no non-loopback address to bind the fleet listener to");
        return;
    };
    let mut held = Vec::new();
    for _ in 0..300 {
        match std::net::TcpStream::connect_timeout(&daemon.fleet_addr, std::time::Duration::from_secs(5)) {
            Ok(mut s) => {
                let _ = s.write_all(b"POST /fleet/work HTTP/1.1\r\nHost: x\r\n");
                held.push(s);
            }
            Err(_) => break,
        }
    }
    // The viewer still answers while the flood is held open. (#2976) "While"
    // is checked as an ordering, not a 3s timeout that failed on a loaded
    // host: the viewer answers, and only THEN is the first flood connection
    // confirmed still open. A viewer that only answered once the header
    // deadline had released the flood fails the second check.
    let health = ureq::AgentBuilder::new()
        .timeout(FLEET_TEST_HANG_BOUND)
        .build()
        .get(&format!("http://127.0.0.1:{}/health", daemon.serve_port))
        .call();
    assert!(health.is_ok(), "the viewer's /health stopped answering under a listener flood: {health:?}");
    held[0].set_nonblocking(true).unwrap();
    let still_held = matches!(held[0].read(&mut [0u8; 1]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock);
    held[0].set_nonblocking(false).unwrap();
    assert!(still_held, "the viewer answered only after the flood had already been released");
    // The first half-sent connection (holding a slot) is closed by the
    // header deadline (10s in production), not held forever.
    let first = &mut held[0];
    first.set_read_timeout(Some(FLEET_TEST_HANG_BOUND)).unwrap();
    let mut b = [0u8; 64];
    let closed = match first.read(&mut b) {
        Ok(0) => true,
        Err(e) => e.kind() == std::io::ErrorKind::ConnectionReset,
        Ok(_) => false,
    };
    assert!(closed, "a half-sent request was not closed by the header deadline");
    drop(held);
    drop(daemon);
}

/// Best-effort cleanup for a `Child` this test spawned and holds
/// DIRECTLY — always kill-then-wait on drop, regardless of which exit
/// path (normal return, an early `assert!` panic mid-test) got there.
/// Safe unconditionally, unlike the pid-remembering `KillOnDrop` above:
/// this guard always holds the ORIGINAL `Child` handle rather than a
/// bare pid, so there is no window in which the underlying pid could
/// have been reaped and recycled onto an unrelated process before this
/// fires — killing (or re-killing an already-exited) `Child` through its
/// own handle is always safe (`std::process::Child::kill`'s own doc: an
/// already-exited child is simply a no-op-ish `Err`, ignored here).
///
/// (#2476 review round 2 — cleanup gap caught during development, see
/// `serve_sigterm_reaps_the_fleet_runners_curl_child`'s own comment)
/// `Deref`/`DerefMut` to `Child` so call sites read exactly like they
/// would against a bare `Child` (`.id()`, `.try_wait()`).
struct DirectChildGuard(std::process::Child);

impl std::ops::Deref for DirectChildGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for DirectChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for DirectChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// ─── #2131: the shared LaunchFinalizeGuard, ported to crawl + generic ─────
//
// (#2131, historical) When this proof was written, `src/crawl_launch.rs` was a
// separate literal-routed launcher sharing the `LaunchFinalizeGuard`; it and
// `crawl_launch_tests.rs` were DELETED in #2301 — crawl now runs through the
// generic launcher this file proves, and its finalize/interrupt coverage lives
// in `crates/darkmux-lab/src/crawl/unit_step_tests.rs` (the scheduler-level
// probe that runs plan → unit → summary through `run_step_graph` with an
// injected dispatch). The paragraph that follows describes the situation as
// it was, kept because it explains why the live test below exercises the
// tool-less hosted path rather than a container:
// (then) `crawl_launch.rs` gained the same `LaunchFinalizeGuard` + SIGTERM/SIGHUP
// this file adds a live binary-level proof for below (the generic-graph/
// coder-phase launcher), but does NOT get an equivalent live-dispatch
// integration test here: crawl's role_id is hardcoded to `"crawler"`
// (tool-granting), so its dispatch always goes through the agentic
// `darkmux-runtime` CONTAINER path (`dispatch_internal.rs`'s docker spawn,
// #2114's own concurrent surface) rather than the tool-less light
// single-shot HOSTED path (a plain host `curl`) the test below exercises —
// and that container path's child pid isn't registered into
// `darkmux_types::child_registry` yet, so a real "no lingering container"
// proof isn't reachable without either Docker + the runtime image
// (unavailable in this environment; the release-gate doctrine reserves
// that kind of real-container run for dogfood, not `cargo test`) or wiring
// `child_registry` into the docker spawn site — deliberately left
// untouched here per this task's own boundary. Crawl's coverage instead
// rests on: `crawl_launch_tests.rs`'s
// `a_panic_mid_loop_still_finalizes_via_the_raii_guard` (proves the
// Drop-abort-writer shape survived the guard extraction) and
// `interrupted_at_readback_reports_interrupted_not_error` (proves the
// interrupt-flag read path), both passing unchanged against the shared
// guard, plus `crate::launch_guard::arm()` replacing the old SIGINT-only
// `darkmux_types::interrupt::install()` call (verified by `cargo check` +
// the module's own doc). Follow-up: wire `child_registry` into the docker
// spawn path, then add crawl's own live SIGTERM+reap test the same shape
// as the one below.

/// (#2131) `kill <pid>` (SIGTERM) on `mission launch <generic-graph-config>`
/// blocked mid-dispatch (a real `curl` call to an endpoint that never
/// answers) must: exit within 5s, leave the mission `finalized` with the
/// phase `abandoned` (never stuck `active`), and leave no `curl` process
/// still holding the stub connection open. This is the launcher #2131's own
/// issue named as having NO guard at all before this PR — a minimal
/// user-tier config with a single `dispatch.internal` step exercises the
/// SAME generic-graph path `coder-phase` and every hand-written
/// config also run through.
#[test]
fn mission_launch_generic_sigterm_mid_dispatch_finalizes_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // (#2131) `pr-reviewer` is deliberately TOOL-LESS
    // (`tool_palette.allow: []`) — `dispatch_internal.rs` routes a
    // tool-less role's remote dispatch through the light single-shot
    // HOSTED path (a plain host-side `curl`, already `child_registry`-
    // wired) rather than spinning up a `darkmux-runtime` container, which
    // this test environment has neither Docker nor the image for. A
    // tool-granting role (e.g. `crawler`) would instead need a real
    // container.
    let config_json = r#"{
        "id": "sigterm-generic-test",
        "name": "SIGTERM Generic Test",
        "schema_version": "2.3",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{
                    "id": "s1",
                    "kind": "dispatch.internal",
                    "config": { "role_id": "pr-reviewer", "message": "hang please" }
                }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("sigterm-generic-test.json"), config_json).unwrap();

    let mut child = darkmux_std_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .args(["mission", "launch", "sigterm-generic-test", "--timeout", "60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawning darkmux mission launch sigterm-generic-test");
    let pid = child.id();

    assert!(
        stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "the generic-graph dispatch never reached a dispatch call to the stub server within 20s"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the generic launcher must still be running (blocked on the hanging dispatch) before SIGTERM"
    );

    let kill_status =
        std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status().expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mission launch (generic) did not exit within 5s of SIGTERM (#2131 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit_status.success(), "a signal-interrupted generic-graph run must not exit 0");

    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "no `curl` connection to the stub server was ever torn down — a child process survived \
         the parent (#2131 regression)"
    );

    assert_no_surviving_remote_curl(child.id(), "generic-graph");

    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted");

    let mission_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("mission.json")).unwrap())
            .unwrap();
    assert_eq!(
        mission_json["status"], "finalized",
        "an interrupted generic-graph run must reach a terminal mission status, never stay active: {mission_json}"
    );

    let phases_dir = missions_dir.join(&mission_id).join("phases");
    let mut saw_a_phase = false;
    for entry in fs::read_dir(&phases_dir).unwrap().filter_map(|e| e.ok()) {
        let phase_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap();
        assert_eq!(
            phase_json["status"], "abandoned",
            "a signal-interrupted generic-graph run must abandon its phase, never complete one: {phase_json}"
        );
        saw_a_phase = true;
    }
    assert!(saw_a_phase, "the mint must have produced at least one phase to check");

    // The operator's rule (2026-10-07): a run's status is decided once, where
    // it ends, and every view renders it. The SIGTERM is named on the
    // envelope (the row's source), the run's `run.error` and its execution's
    // `dispatch.error` (what a view with only the flow reads), and the row
    // reads aborted, the word a dispatch or lab run stopped the same way
    // reads. Before, the run read "error" on every view.
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("envelope.json")).unwrap()).unwrap();
    assert_eq!(envelope["stop_reason"], "SIGTERM", "{envelope}");
    let records = flow_actions(&flows);
    assert_eq!(stops_named(&records, "run.error"), [serde_json::json!("SIGTERM")], "the run's own terminal names the stop");
    let execution_stops = stops_named(&records, "dispatch.error");
    assert!(!execution_stops.is_empty() && execution_stops.iter().all(|s| s == "SIGTERM"), "{execution_stops:?}");
    let row = run_list_row(&home, &flows, &mission_id);
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&serde_json::json!("abandoned"), &serde_json::json!("aborted")), "{row}");
    assert_eq!(row["dispatch_id"], format!("{mission_id}.run"), "a mission row names its own run session: {row}");

    // Step and task nodes read the same decided word (operator, 2026-10-07).
    // The step the signal cut off read "error" in `mission show`, its `--json`
    // (the mission graph's own payload) and the debrief, under a run whose row
    // read aborted. It is abandoned with the aborted reason, as a run's row
    // is, and its task and phase roll up from it.
    assert_eq!(stops_named(&records, "step.error"), [serde_json::json!("SIGTERM")], "the step's own terminal names the stop");
    let cli = |args: &[&str]| {
        let out = darkmux_cmd()
            .args(args)
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .env_remove("DARKMUX_REDIS_URL")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let show: serde_json::Value = serde_json::from_str(&cli(&["mission", "show", &mission_id, "--json"])).unwrap();
    let nodes = show["graph"]["nodes"].as_array().expect("the graph's nodes");
    let node = |kind: &str| nodes.iter().find(|n| n["kind"] == kind).unwrap_or_else(|| panic!("no {kind} node: {show}"));
    let word = |v: &serde_json::Value| (v["status"].clone(), v["abandonedReason"].clone());
    let aborted = (serde_json::json!("abandoned"), serde_json::json!("aborted"));
    assert_eq!(word(&node("task")["steps"][0]), aborted, "the step: {show}");
    assert_eq!(word(node("task")), aborted, "the task rolls up from it: {show}");
    assert_eq!(word(node("phase")), aborted, "the phase rolls up from it: {show}");
    let text = cli(&["mission", "show", &mission_id]);
    for line in ["s1 [dispatch.internal] aborted", "t1 aborted", "-p1 aborted"] {
        assert!(text.contains(line), "`mission show` text names {line:?}:\n{text}");
    }
    assert!(!text.contains(" error"), "no node reads error:\n{text}");
    let debrief: serde_json::Value = serde_json::from_str(&cli(&["mission", "debrief", &mission_id, "--json"])).unwrap();
    let phase = &debrief["phases"][0];
    assert_eq!((phase["status"].clone(), phase["abandoned_reason"].clone()), aborted, "the debrief's phase: {debrief}");
    let debrief_text = cli(&["mission", "debrief", &mission_id]);
    assert!(debrief_text.contains("[aborted]"), "the debrief text reads aborted:\n{debrief_text}");
}

/// Spawns `mission launch` on a one-step hanging-dispatch graph with
/// `DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS` set to `bound_seconds` (#2678),
/// returning the stub endpoint, the temp dirs and the child.
fn spawn_wall_clock_launch(
    bound_seconds: &str,
) -> (HangingStubServer, TempDir, TempDir, std::process::Child) {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "wall-clock-generic-test",
        "name": "Wall Clock Generic Test",
        "schema_version": "2.3",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{
                    "id": "s1",
                    "kind": "dispatch.internal",
                    "config": { "role_id": "pr-reviewer", "message": "hang please" }
                }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("wall-clock-generic-test.json"), config_json).unwrap();

    let child = darkmux_std_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        // (#2678) The bound under test — deliberately short so the test
        // stays fast, and deliberately shorter than `--timeout` below so
        // the WALL-CLOCK bound is what fires, not the per-dispatch
        // inactivity cap.
        .env("DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS", bound_seconds)
        .args(["mission", "launch", "wall-clock-generic-test", "--timeout", "60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawning darkmux mission launch wall-clock-generic-test");
    (stub, home, flows, child)
}

/// (#2678) `runtime.mission_wall_clock_timeout_seconds` (here set via its
/// `DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS` env override) must stop a
/// grinding `mission launch <generic-graph-config>` on ITS OWN, with NO
/// external signal ever sent — the exact scenario #2678 exists for: a CI
/// job's `timeout-minutes` killing the whole process tree with nothing
/// rendered. Bound to an explicit deadline throughout (this test sends no
/// real signal and starts no thread of its own that could hang the suite).
///
/// Distinguishes itself from
/// `mission_launch_generic_sigterm_mid_dispatch_finalizes_and_reaps_curl`
/// (above) in the one place that matters: a REAL operator signal still
/// finalizes `error`, but the run's OWN bound must finalize `degraded`
/// with a reason naming the bound — an honest partial outcome the
/// operator opted into, not a failure (darkmux describes, never
/// adjudicates: it never asserts why the run was slow).
#[test]
fn mission_launch_wall_clock_bound_self_terminates_and_renders_degraded() {
    let (stub, home, flows, mut child) = spawn_wall_clock_launch("1");

    // NO signal is ever sent here: the process must stop itself. The 1s
    // bound is measured from process start, so on a slow host it fires
    // during the mint and no wave ever starts; on a fast one the step
    // connects first. Either is a valid run for this test, so the wait is
    // on the exit, and the connection is checked afterwards (#3074).
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mission launch did not self-terminate within 60s of its 1s wall-clock bound (#2678 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    // The bound is not an operator signal: the run finalizes `degraded`, and a
    // degraded generic run exits 0 (`mission_launch::launch`'s exit-code map).
    // It exited 130, the code for an operator's SIGINT, because the reap at
    // the end of the launch read the raised interrupt flag as a signal.
    assert_eq!(exit_status.code(), Some(0), "a run its own wall-clock bound ended exits as its decided status (degraded) says");

    let records = flow_actions(&flows);
    let step_starts = records.iter().filter(|r| r["action"] == "step.start").count();
    if stub.wait_for_a_connection(std::time::Duration::ZERO) {
        assert!(
            stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
            "no `curl` connection to the stub server was ever torn down: the wall-clock watchdog \
             must reap it the same way a real signal's watchdog does (#2678 regression)"
        );
    } else {
        assert_eq!(
            step_starts, 0,
            "the bound fired before any dispatch connected, so no wave may have started (#3074)"
        );
    }

    assert_no_surviving_remote_curl(child.id(), "wall-clock");

    // (#3074) The bound is a Degraded outcome, not a failure: the whole-run
    // bookend closes `run.complete` naming Degraded, never `run.error`.
    let run_closes: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["action"] == "run.complete" || r["action"] == "run.error")
        .collect();
    assert_eq!(run_closes.len(), 1, "exactly one terminal run record: {run_closes:#?}");
    assert_eq!(run_closes[0]["action"], "run.complete", "{run_closes:#?}");
    assert_eq!(run_closes[0]["payload"]["status"], "Degraded", "{run_closes:#?}");

    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted");

    let envelope_path = missions_dir.join(&mission_id).join("envelope.json");
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&envelope_path).unwrap_or_else(|e| {
            panic!("reading {}: {e}", envelope_path.display())
        }))
        .unwrap();
    assert_eq!(
        envelope["status"], "degraded",
        "a wall-clock-bound abort is a real, honest partial outcome, not an error: {envelope}"
    );
    let reason = envelope["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("wall-clock bound"),
        "the reason must name the bound, never assert why the run was slow: {envelope}"
    );

    let mission_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("mission.json")).unwrap())
            .unwrap();
    assert_eq!(
        mission_json["status"], "finalized",
        "a wall-clock-bound run must reach a terminal mission status, never stay active: {mission_json}"
    );
}

/// (#2678) The mid-dispatch half of the wall-clock bound. The 1s test above
/// may fire before the stub is ever contacted (slow host), so it cannot pin the
/// reap. Here the test first WAITS for the stub to see a connection, so the
/// bound provably fires mid-dispatch: the watchdog must tear the `curl` down,
/// and the run must still close `run.complete` Degraded.
///
/// (#3100) The bound is measured from process start, and the mint before the
/// dispatch took more than 5s on a loaded host, so a 6s bound left the test at
/// the host's mercy. The bound is now far above any realistic mint, and the
/// wait for the connection runs until shortly before it: a run whose dispatch
/// connects at all connects inside that window, and one that never connects
/// still fails here rather than passing without the bound firing mid-dispatch.
#[test]
fn mission_launch_wall_clock_bound_fires_mid_dispatch_and_reaps_curl() {
    const BOUND: std::time::Duration = std::time::Duration::from_secs(30);
    const MARGIN: std::time::Duration = std::time::Duration::from_secs(5);
    let started = std::time::Instant::now();
    let (stub, home, flows, mut child) = spawn_wall_clock_launch(&BOUND.as_secs().to_string());

    assert!(
        stub.wait_for_a_connection((BOUND - MARGIN).saturating_sub(started.elapsed())),
        "the dispatch never connected within {:?} of a {BOUND:?} bound, so the bound cannot be \
         shown to fire mid-dispatch",
        BOUND - MARGIN
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the launch must still be running, blocked on the dispatch, when the stub sees it"
    );
    let deadline = std::time::Instant::now() + BOUND + std::time::Duration::from_secs(60);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "mission launch did not self-terminate within 60s past its {BOUND:?} wall-clock bound (#2678 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(exit_status.code(), Some(0), "a run its own wall-clock bound ended exits as its decided status (degraded) says");
    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "the `curl` connection opened mid-dispatch was never torn down: the wall-clock watchdog \
         must reap it (#2678 regression)"
    );
    assert_no_surviving_remote_curl(child.id(), "wall-clock-mid-dispatch");

    let records = flow_actions(&flows);
    let closes: Vec<&serde_json::Value> = records
        .iter()
        .filter(|r| r["action"] == "run.complete" || r["action"] == "run.error")
        .collect();
    assert_eq!(closes.len(), 1, "exactly one terminal run record: {closes:#?}");
    assert_eq!(closes[0]["action"], "run.complete", "{closes:#?}");
    assert_eq!(closes[0]["payload"]["status"], "Degraded", "{closes:#?}");

    // The bound is not the operator's stop ("aborted" means a human tore it
    // down, #2462): the execution the bound cut names none, so it reads as
    // the error it was, never aborted; and the run reads degraded on its row
    // as its `run.complete` says.
    let execution_stops = stops_named(&records, "dispatch.error");
    assert!(!execution_stops.is_empty(), "the bound cut the execution mid-dispatch: {records:#?}");
    assert!(execution_stops.iter().all(serde_json::Value::is_null), "the bound named as a stop: {execution_stops:?}");
    let mission_id = closes[0]["mission_id"].as_str().unwrap().to_string();
    let row = run_list_row(&home, &flows, &mission_id);
    assert_eq!(row["status"], "degraded", "{row}");
    assert_eq!(row["dispatch_id"], format!("{mission_id}.run"), "a mission row names its own run session: {row}");
}

/// (#2262) `kill <pid>` (SIGTERM) on a plain `darkmux dispatch <role>`
/// blocked mid-dispatch (a real `curl` call to an endpoint that never
/// answers) must: exit within 5s, leave a terminal `dispatch.error`
/// bookend behind (surfaced here via the crew-of-one mission this dispatch
/// mints — `dispatch_as_crew_of_one.rs`'s `finalize`/`reconcile_on_error`
/// reach the SAME `finalize_mission` a `mission launch` run does), and
/// leave no `curl` process still holding the stub connection open. Before
/// #2262's fix, `dispatch` installed no signal handling at all — the
/// same gap `mission launch` had before #2131, just never closed here —
/// so a SIGTERM killed the process outright (default disposition), no
/// `Drop` ran, and the container/curl child was orphaned.
#[test]
fn dispatch_sigterm_mid_dispatch_finalizes_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // (#2262 review) The spawned binary gets an isolated OS `HOME` as well as
    // an isolated `DARKMUX_HOME` — a SIBLING temp root, never a parent of it.
    // `DARKMUX_HOME` only covers darkmux's OWN root (`paths::resolve` returns
    // early on it); anything the dispatch shells out to still resolves the
    // real `$HOME`. Measured on the `lab run` twin below, which writes
    // `$HOME/.lmstudio-home-pointer` on every run; done here too so the two
    // proofs isolate identically rather than one of them relying on the
    // dispatch path happening not to reach an `lms` shell-out today.
    let os_home = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    // (#2262, matching #2131's own test) `pr-reviewer` is a built-in,
    // deliberately TOOL-LESS role (`tool_palette.allow: []`) — so
    // `dispatch_internal.rs` routes its remote dispatch through the light
    // single-shot HOSTED path (a plain host-side `curl`, already
    // `child_registry`-wired) rather than a `darkmux-runtime` container,
    // which this test environment has neither Docker nor the image for.
    // (#2184) Through the isolating helper, not a raw spawn — the structural
    // guard in this file refuses the latter. Both overrides below are the
    // helper's own documented escape: a later `.env` wins, so this test still
    // gets the specific roots it seeds and asserts against, while the DEFAULT
    // is isolation rather than a raw inherit.

    // (#2462 review) stderr goes to a FILE, not `/dev/null` — the operator's
    // whole diagnosis lives there, and sending it to the void is exactly why
    // the first cut of this fix shipped a force-exit that discarded the
    // message the fix exists to produce (see `launch_guard::
    // report_reap_and_exit_on_signal`). A file rather than a pipe on
    // purpose: this test polls `try_wait` instead of reading the child, so a
    // pipe could fill and deadlock the very process it is timing.
    let stderr_path = home.path().join("dispatch-stderr.log");
    let stderr_file = fs::File::create(&stderr_path).unwrap();
    let mut child = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .args(["dispatch", "pr-reviewer", "hang please", "--timeout", "60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()
        .expect("spawning darkmux dispatch pr-reviewer");
    let pid = child.id();

    assert!(
        stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "the dispatch never reached a dispatch call to the stub server within 20s"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the dispatch must still be running (blocked on the hanging dispatch) before SIGTERM"
    );

    let kill_status =
        std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status().expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "darkmux dispatch did not exit within 5s of SIGTERM (#2262 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit_status.success(), "a signal-interrupted dispatch must not exit 0");
    // (#2462, #3073-P3-1) The terminal mission record is already durable by the time
    // `dispatch_as_crew_of_one::dispatch` returns its `Err` (asserted via
    // `mission_json["status"]` below) — `main.rs`'s `cmd_dispatch` then
    // calls `launch_guard::reap_and_exit_on_signal()` on that `Err`, which
    // force-exits 143 (128 + SIGTERM 15), the SAME code
    // `mission launch` already exits with on a caught SIGTERM. Before this
    // fix, the `Err` just propagated up to the default error handler,
    // which exits 1 — indistinguishable from a real endpoint failure to
    // any wrapper script reading the exit code alone.
    assert_eq!(
        exit_status.code(),
        Some(143),
        "a signal-interrupted dispatch must exit 143 (like `mission launch`), not the generic \
         error code 1 — a wrapper script can't otherwise tell an operator's Ctrl-C from a real \
         failure: {exit_status:?}"
    );

    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "no `curl` connection to the stub server was ever torn down — a child process survived \
         the parent (#2262 regression)"
    );

    assert_no_surviving_remote_curl(child.id(), "dispatch");

    // `darkmux dispatch` routes through `dispatch_as_crew_of_one`, which
    // mints a real (cardinality-one) mission for every dispatch — its
    // `finalize`/`reconcile_on_error` reach the same `finalize_mission`
    // a `mission launch` run does, so the terminal-record shape is
    // directly comparable to the #2131 test above.
    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted");

    let mission_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("mission.json")).unwrap())
            .unwrap();
    assert_eq!(
        mission_json["status"], "finalized",
        "an interrupted dispatch must reach a terminal mission status, never stay active: {mission_json}"
    );

    // (#2462) `envelope.json`'s `reason` is what an operator actually reads
    // to find out WHY a dispatch didn't finish. Before this fix it came
    // straight from `describe_curl_failure`'s bare "chat request to ...
    // failed (curl exit -1): " — no stderr (SIGKILL leaves none), reading
    // exactly like the endpoint broke. It didn't; darkmux killed its own
    // curl because the operator sent a signal.
    let envelope_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("envelope.json")).unwrap())
            .unwrap();
    let reason = envelope_json["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("interrupted by an operator signal"),
        "an interrupted dispatch's envelope reason must name the signal as the cause, not read \
         as an endpoint failure: {reason:?}"
    );

    // (#2462 review) The record on disk being right is not enough — the
    // OPERATOR'S SCREEN is the surface this fix is about, and the exit-130
    // path force-exits before `main`'s own `Error: ...` printing ever runs.
    // Measured on the real binary: with the bare `reap_and_exit_on_signal()`
    // call, this file held the interrupt banner and nothing else. Both
    // halves are asserted — that stderr names the signal, and that it does
    // NOT read as an endpoint failure — because the pre-fix message
    // (`describe_curl_failure`'s "chat request to ... failed (curl exit
    // -1): ") would satisfy a looser "something was printed" check.
    let stderr_text = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        stderr_text.contains("interrupted by an operator signal"),
        "a signal-interrupted dispatch must PRINT why it stopped, not exit 130 in silence — the \
         force-exit runs before `main`'s error printing, so the call site has to print first: \
         {stderr_text:?}"
    );
    assert!(
        !stderr_text.contains("curl exit -1"),
        "stderr must not blame the endpoint for darkmux killing its own child: {stderr_text:?}"
    );

    // The operator's rule (2026-10-07): a run's status is decided once and
    // every view renders it. The execution's `dispatch.error` (what a view
    // with only the flow reads) and the envelope (the row's source) name the
    // same stop, so the row reads aborted as the flow does. Before, the row
    // read "error" while the flow read "aborted": the run page and timeline
    // bar answered differently with the row and without it.
    assert_eq!(envelope_json["stop_reason"], "SIGTERM", "{envelope_json}");
    assert_eq!(stops_named(&flow_actions(&flows), "dispatch.error"), [serde_json::json!("SIGTERM")]);
    let row = run_list_row(&home, &flows, &mission_id);
    assert_eq!(row["kind"], "dispatch", "{row}");
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&serde_json::json!("abandoned"), &serde_json::json!("aborted")), "{row}");
}

/// (#2262) `kill <pid>` (SIGTERM) on `darkmux lab run <workload>` blocked
/// mid-dispatch (a real `curl` call to an endpoint that never answers)
/// must: exit within 5s, leave the run's `lifecycle.json` in a TERMINAL
/// status (never stuck `running`), and leave no `curl` process still
/// holding the stub connection open. Mirrors the `dispatch` proof above —
/// `lab run`'s dispatch goes through the same `crew::dispatch::dispatch`
/// primitive, one layer further from the mission machinery (no mission is
/// minted for a lab run at all — see `crates/darkmux-lab/src/lab/
/// lifecycle.rs`'s own `RunLifecycle`), so the terminal record this test
/// checks is the lab run's own lifecycle bookend, not a mission envelope.
#[test]
fn lab_run_sigterm_mid_dispatch_finalizes_lifecycle_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // (#2262 review) See the `dispatch` twin above. Load-bearing HERE
    // specifically: measured, this run reaches an `lms` shell-out, which
    // writes `$HOME/.lmstudio-home-pointer` — so without this the test wrote
    // into the developer's (and CI's) REAL home directory on every run.
    let os_home = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    // A user-tier workload (the `prompt` provider — no sandbox, no Docker
    // seed) bound to the same tool-less `pr-reviewer` role the
    // `dispatch` proof above uses, so this run ALSO takes the light
    // single-shot HOSTED `curl` path rather than a container.
    let workloads_dir = home.path().join("workloads");
    fs::create_dir_all(&workloads_dir).unwrap();
    let workload_json = r#"{
        "workload": {
            "id": "sigterm-lab-hang-test",
            "provider": "prompt",
            "description": "SIGTERM lab-run regression fixture (#2262)",
            "role": "pr-reviewer",
            "prompt": "hang please"
        }
    }"#;
    fs::write(workloads_dir.join("sigterm-lab-hang-test.json"), workload_json).unwrap();

    // (#2184) Through the isolating helper, not a raw spawn — the structural
    // guard in this file refuses the latter. Both overrides below are the
    // helper's own documented escape: a later `.env` wins, so this test still
    // gets the specific roots it seeds and asserts against, while the DEFAULT
    // is isolation rather than a raw inherit.

    // (#2462 review) stderr to a FILE, not `/dev/null` — see the `dispatch`
    // twin above for why (the force-exit runs before `main` prints the
    // error, and `/dev/null` is what hid that) and for why a file rather
    // than a pipe (this test polls `try_wait`; a full pipe would deadlock).
    let stderr_path = home.path().join("lab-run-stderr.log");
    let stderr_file = fs::File::create(&stderr_path).unwrap();
    let mut child = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .args(["lab", "run", "sigterm-lab-hang-test", "--profile", "hang", "--profiles-file"])
        .arg(&profiles_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(stderr_file))
        .spawn()
        .expect("spawning darkmux lab run sigterm-lab-hang-test");
    let pid = child.id();

    assert!(
        stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "the lab run never reached a dispatch call to the stub server within 20s"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "the lab run must still be running (blocked on the hanging dispatch) before SIGTERM"
    );

    let kill_status =
        std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status().expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "darkmux lab run did not exit within 5s of SIGTERM (#2262 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit_status.success(), "a signal-interrupted lab run must not exit 0");
    // (#2462, #3073-P3-1) `lab_run`'s own `lifecycle.json` terminal write is already
    // durable by the time it returns its `Err` (asserted via
    // `lifecycle_json["status"]` below) — `lab_cli.rs`'s `cmd_lab` then
    // calls `launch_guard::reap_and_exit_on_signal()` on that `Err`, which
    // force-exits 143 (128 + SIGTERM 15), the SAME code `mission launch`/`dispatch` exit with
    // on a caught SIGTERM. Before this fix the `Err` just propagated to the
    // default error handler (exit 1) — indistinguishable from a real
    // failure to any wrapper script reading the exit code alone.
    assert_eq!(
        exit_status.code(),
        Some(143),
        "a signal-interrupted lab run must exit 143, not the generic error code 1 — a wrapper \
         script can't otherwise tell an operator's Ctrl-C from a real failure: {exit_status:?}"
    );

    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "no `curl` connection to the stub server was ever torn down — a child process survived \
         the parent (#2262 regression)"
    );

    assert_no_surviving_remote_curl(child.id(), "lab-run");

    let runs_dir = home.path().join("lab");
    let run_id = fs::read_dir(&runs_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", runs_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one lab run dir must have been minted");

    let lifecycle_json: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(runs_dir.join(&run_id).join("lifecycle.json"))
            .unwrap_or_else(|e| panic!("reading lifecycle.json for run {run_id}: {e}")),
    )
    .unwrap();
    assert_ne!(
        lifecycle_json["status"], "running",
        "an interrupted lab run must reach a terminal lifecycle status, never stay `running`: \
         {lifecycle_json}"
    );
    // (#2462) The whole point: a signal-caused failure must not be
    // archived as `error` — that is the "the endpoint broke" misattribution
    // the issue is about. It must read `interrupted`, and the `error` field
    // must say WHY in terms of the signal, not `describe_curl_failure`'s
    // bare "chat request to ... failed (curl exit -1): " (empty stderr,
    // since SIGKILL leaves none).
    assert_eq!(
        lifecycle_json["status"], "interrupted",
        "a signal-caused lab run failure must be archived as `interrupted`, not `error` — \
         recording `error` here is exactly the wrong-cause bug #2462 is about: {lifecycle_json}"
    );
    let error = lifecycle_json["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("operator signal"),
        "the lifecycle record's `error` must name the operator's signal as the cause, not an \
         endpoint failure: {error:?}"
    );

    // (#2462 review) And the same message must reach the OPERATOR'S SCREEN,
    // not only the archive. The exit-130 path force-exits before `main`'s
    // own `Error: ...` printing runs, so a correct `lifecycle.json` next to
    // a blank stderr is a real, measured failure mode — it is what the first
    // cut of this fix actually shipped.
    let stderr_text = fs::read_to_string(&stderr_path).unwrap();
    assert!(
        stderr_text.contains("operator signal"),
        "a signal-interrupted lab run must PRINT why it stopped, not exit 130 in silence: \
         {stderr_text:?}"
    );
    assert!(
        !stderr_text.contains("curl exit -1"),
        "stderr must not blame the endpoint for darkmux killing its own child: {stderr_text:?}"
    );

    // The operator's rule (2026-10-07): the lab record (the row's source) and
    // the execution's flow terminal name the same stop, so the row and a view
    // with only the flow both read aborted.
    assert_eq!(stops_named(&flow_actions(&flows), "dispatch.error"), [serde_json::json!("SIGTERM")]);
    let row = run_list_row(&home, &flows, &run_id);
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&serde_json::json!("abandoned"), &serde_json::json!("aborted")), "{row}");
}

/// (#2463) `kill <pid>` (SIGTERM) on `darkmux radio "<text>"` blocked
/// mid-dispatch (a real `curl` call to an endpoint that never answers)
/// must: exit within 5s and leave no `curl` process still holding the
/// stub connection open. `darkmux radio` is a genuinely different
/// dispatch shape from `dispatch`/`lab run` above: its
/// routing seat (`radio::dispatch_router_call`) goes through
/// `dispatch_local_single_shot` — the container-free direct-HTTP primitive
/// (#1698 Packet B), not `crew::dispatch::dispatch`'s container-or-remote
/// fork — which still falls through to the SAME `dispatch_unmanaged` light
/// single-shot hosted `curl` call when the resolved profile targets a
/// remote endpoint (`radio-router`'s own role manifest is already
/// tool-less, `tool_palette.allow: []`, so no role override is needed).
/// Before #2463, this path
/// had no signal handling at all — a caught SIGTERM here just killed the
/// process outright (default disposition) and orphaned the `curl` child.
#[test]
fn radio_sigterm_mid_dispatch_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // (#2914) The routing seat runs on the machine's utility model over the
    // LOCAL LMStudio path, so the hanging stub is reached as the LMStudio
    // URL and the binding (not a profile) names the model; a fake `lms`
    // keeps the residency preflight off any real LMStudio.
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();

    let mut child = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{}", stub.port))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["radio", "reboot the router please"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawning darkmux radio");
    let pid = child.id();

    assert!(
        stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "darkmux radio never reached a dispatch call to the stub server within 20s"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "darkmux radio must still be running (blocked on the hanging router dispatch) before SIGTERM"
    );

    let kill_status =
        std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status().expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let exit_status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "darkmux radio did not exit within 5s of SIGTERM (#2463 regression)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit_status.success(), "a signal-interrupted radio dispatch must not exit 0");

    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "no `curl` connection to the stub server was ever torn down — a child process survived \
         the parent (#2463 regression)"
    );

    assert_no_surviving_remote_curl(child.id(), "radio");
}

/// (#2477) A best-effort SIGKILL, at drop time, on a `mission launch`
/// child this test spawned only INDIRECTLY (`darkmux radio` spawns it,
/// never this test) and drives against a stub server that never answers —
/// so if the forwarding under proof here regresses, the child keeps
/// running against that hang for its own default (3600s) step timeout. A
/// live pid at drop time, whether from a genuine regression or a panicked
/// assertion mid-test, must not sit in the background for an hour.
/// Cleanup only, never part of the proof (the proof is the mission's own
/// terminal record, read before this guard ever drops).
///
/// **Why it re-checks the command line before signalling.** This test does
/// not own the pid the way `Child::id()` owns one: by drop time `darkmux
/// radio` has exited, so the launcher is an orphan reparented to `launchd`
/// — which reaps it the moment it exits, freeing the pid for reuse. A bare
/// `kill -KILL <remembered pid>` here could therefore land on an unrelated
/// process on the developer's own machine, with their privileges. Killing
/// only a pid whose CURRENT command line still names this test's unique
/// config id closes that to a window in which a recycled pid would have to
/// be running a command containing `radio-forward-signal-test`.
struct KillOnDrop {
    pid: Option<u32>,
    marker: &'static str,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some(pid) = self.pid else { return };
        if !cmdline_of(pid).is_some_and(|c| c.contains(self.marker)) {
            return;
        }
        let _ = std::process::Command::new("kill").args(["-KILL", &pid.to_string()]).status();
    }
}

/// The current command line of `pid`, or `None` if it is gone. `ps` prints
/// nothing (and a non-zero status) for a pid that does not exist, which is
/// the "already gone" answer every caller here wants.
fn cmdline_of(pid: u32) -> Option<String> {
    let out = std::process::Command::new("ps").args(["-o", "command=", "-p", &pid.to_string()]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Poll for the direct child of `parent_pid` whose command line contains
/// `marker` — the `mission launch` process `darkmux radio` spawns, which
/// this test never gets a `Child` handle to directly (only `radio_cli.rs`'s
/// own `spawn_mission_launch` does).
///
/// **Parentage first, marker second, and the order matters.** An earlier
/// cut searched by `pgrep -f <marker>` alone. That finds a matching process
/// anywhere on the machine — including one belonging to a SIBLING checkout
/// of this repo running this same test concurrently, which is an ordinary
/// state on this developer's machine. It would then have been that other
/// run's launcher this test measured and (via [`KillOnDrop`]) killed.
/// `pgrep -P` restricts the search to processes this test's own `darkmux
/// radio` actually forked, so the answer can only ever be ours.
fn find_child_pid_of(parent_pid: u32, marker: &str, timeout: std::time::Duration) -> Option<u32> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        if let Ok(out) = std::process::Command::new("pgrep").args(["-P", &parent_pid.to_string()]).output() {
            let s = String::from_utf8_lossy(&out.stdout);
            let found = s
                .lines()
                .filter_map(|l| l.trim().parse::<u32>().ok())
                .find(|pid| cmdline_of(*pid).is_some_and(|c| c.contains(marker)));
            if found.is_some() {
                return found;
            }
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Poll `mission.json` until its `status` reaches `want`, or `timeout`
/// elapses; returns the LAST value read either way, so a failing assertion
/// can print what was actually on disk.
///
/// **Why a poll and not a single read.** The child's finalize is
/// deliberately asynchronous to radio's own exit (`radio_cli.rs`'s
/// `forward_signal_and_wait` bounds only how long RADIO waits, and never
/// forces the child down when that bound expires — a `SIGKILL` there would
/// destroy the very finalize this test asserts). On a loaded machine the
/// child's `save_json` fsyncs can outlast radio's grace window, so reading
/// once at the instant radio exits races a finalize that is still in
/// flight. Polling asserts the CONTRACT (the child was told to stop and
/// therefore finalizes) rather than an incidental ordering between two
/// processes.
fn wait_for_mission_status(mission_json_path: &std::path::Path, want: &str, timeout: std::time::Duration) -> serde_json::Value {
    let deadline = std::time::Instant::now() + timeout;
    let mut last = serde_json::Value::Null;
    loop {
        if let Ok(text) = fs::read_to_string(mission_json_path) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                if v["status"] == want {
                    return v;
                }
                last = v;
            }
        }
        if std::time::Instant::now() >= deadline {
            return last;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// (#2477) The routing seat's own stub — distinct from `RespondingStubServer`
/// (a fixed "ack") because the shape it must produce is dictated by
/// `radio.rs`'s own parser (`validate_router_output`): a fenced ```json
/// block naming a `command` the catalog advertises. Always answers the SAME
/// canned decision, regardless of what's asked — this test only ever routes
/// one message to one command.
fn start_route_decision_stub(command: &str) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the route-decision stub");
    let port = listener.local_addr().unwrap().port();
    let content = format!("```json\n{{\"command\": \"{command}\", \"args\": \"\"}}\n```");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let content = content.clone();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": content } }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            });
        }
    });
    port
}

/// (#2477) `kill <pid>` (SIGTERM), TARGETED at `darkmux radio`'s OWN pid —
/// never the foreground process group — while it has already routed and
/// spawned `darkmux mission launch <config>` as a child, and that child is
/// itself blocked mid-dispatch (a real `curl` call to a stub endpoint that
/// never answers).
///
/// This is the exact gap #2463 named and left for its own test: #2463 made
/// radio itself honor a targeted kill (exit within 5s instead of hanging
/// for the launch's whole duration), but the LAUNCHED CHILD was left to its
/// own signal handling — a targeted kill on radio's pid never reaches it
/// (unlike a real Ctrl-C, which hits the whole foreground group), so the
/// mission kept running and finalized on its own schedule, long after radio
/// itself had already exited.
///
/// The behavior this proves: radio forwards its own caught signal to the
/// child BEFORE exiting, so the child's own `LaunchFinalizeGuard`
/// (`launch_guard.rs`) runs and writes a terminal record — the mission
/// reaches `finalized` (never left `active`), with its phase `abandoned`
/// (never left `active` either). Two DIFFERENT paths keep the routing call
/// (the utility binding over the LMStudio URL, #2914) and the launched
/// dispatch (`pr-reviewer`, pinned via the step's OWN `profile_name`)
/// pointed at two DIFFERENT stub servers, so the router call can answer
/// immediately (routing this test's message to the launch target) while the
/// LAUNCHED dispatch hangs (giving this test a real mid-dispatch window to
/// signal against) — without either dispatch racing the other's server.
#[test]
fn radio_sigterm_forwards_to_the_launched_child_which_finalizes() {
    let route_port = start_route_decision_stub("radio-forward-signal-test");
    let hang = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // (#2914) The routing seat runs on the machine's utility binding over
    // the LOCAL LMStudio path (`DARKMUX_LMSTUDIO_URL` = the route stub, a
    // fake `lms` for the residency preflight); the LAUNCHED dispatch keeps
    // its own hosted pin at the hang stub. Two servers, two paths, no race.
    let profiles_path = home.path().join("profiles.json");
    fs::write(
        &profiles_path,
        format!(
            r#"{{
                "profiles": {{
                    "hang-stub": {{
                        "models": [
                            {{"id": "stub-model", "n_ctx": 8000, "endpoint": "hang"}}
                        ]
                    }}
                }},
                "endpoints": {{"hang": {{"url": "http://127.0.0.1:{}"}}}},
                "default_profile": "hang-stub",
                "internal": {{ "utility": {{ "id": "stub-util", "n_ctx": 8000 }} }}
            }}"#,
            hang.port
        ),
    )
    .unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // Launchable (so radio's catalog names it) and classified
    // `Launch` (so it spawns a `mission launch` subprocess, not an
    // in-process ephemeral run) by having a `dispatch.internal` step — the
    // SAME shape `mission_launch_generic_sigterm_mid_dispatch_finalizes_and_reaps_curl`
    // above proves finalizes correctly on a direct SIGTERM. `pr-reviewer`
    // is tool-less, so it takes the light single-shot hosted `curl` path
    // (no Docker, no image). Its OWN `profile_name` pins it to the "hang"
    // stub, independent of `default_profile` (which the routing call uses).
    let config_json = r#"{
        "id": "radio-forward-signal-test",
        "name": "Radio Forward Signal Test",
        "schema_version": "3.4",
        "description": "Test-only launch target for the signal-forwarding proof.",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{
                    "id": "s1",
                    "kind": "dispatch.internal",
                    "config": { "role_id": "pr-reviewer", "message": "hang please", "profile_name": "hang-stub" }
                }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("radio-forward-signal-test.json"), config_json).unwrap();

    let mut radio_cmd = darkmux_std_cmd();
    radio_cmd
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["radio", "please help me with something"]);
    // Radio confirms the routed launch on a terminal, so this one has one.
    let (mut radio_child, _pty) = spawn_answering_yes_on_a_pty(&mut radio_cmd);
    let radio_pid = radio_child.id();

    assert!(
        hang.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "the launched mission's dispatch never reached the hang stub within 20s — either \
         routing never resolved to a Launch, or the launched child never dispatched"
    );

    // Belt-and-suspenders cleanup from here on, regardless of how the rest
    // of this test ends (a passing assertion, a panicking one, or a
    // deliberate RED run with the forwarding fix reverted).
    let launched_pid =
        find_child_pid_of(radio_pid, "radio-forward-signal-test", std::time::Duration::from_secs(5));
    let _cleanup = KillOnDrop { pid: launched_pid, marker: "radio-forward-signal-test" };
    assert!(
        launched_pid.is_some(),
        "no `mission launch radio-forward-signal-test` child of radio (pid {radio_pid}) was found \
         \u{2014} the rest of this test would be measuring nothing"
    );

    assert!(
        radio_child.try_wait().unwrap().is_none(),
        "darkmux radio must still be running (waiting on the launched child) before SIGTERM"
    );

    let kill_status =
        std::process::Command::new("kill").args(["-TERM", &radio_pid.to_string()]).status().expect("running kill -TERM");
    assert!(kill_status.success(), "kill -TERM itself must succeed");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let exit_status = loop {
        if let Some(status) = radio_child.try_wait().unwrap() {
            break status;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "darkmux radio did not exit within 10s of a TARGETED SIGTERM on its own pid \
             (#2477 regression — it must forward the signal and wait a bounded grace \
             window, not hang indefinitely)"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!exit_status.success(), "a signal-interrupted radio invocation must not exit 0");

    // The core assertion: the LAUNCHED CHILD's own terminal record exists —
    // never provable by radio's own exit code, which #2463 already made
    // well-behaved without any forwarding at all.
    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted by the launched child");

    let mission_json = wait_for_mission_status(
        &missions_dir.join(&mission_id).join("mission.json"),
        "finalized",
        std::time::Duration::from_secs(30),
    );
    assert_eq!(
        mission_json["status"], "finalized",
        "a targeted SIGTERM on radio's own pid must be FORWARDED to the launched child so \
         its own LaunchFinalizeGuard runs — the mission must never be left `active` just \
         because radio itself already exited (#2477): {mission_json}"
    );

    let phases_dir = missions_dir.join(&mission_id).join("phases");
    let mut saw_a_phase = false;
    for entry in fs::read_dir(&phases_dir).unwrap().filter_map(|e| e.ok()) {
        // The same filter every production reader applies (`crew::loader`):
        // an interrupted `save_json` can leave a `<id>.json.tmp` behind,
        // which is not a phase record and must not be parsed as one.
        if entry.path().extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let phase_json: serde_json::Value = serde_json::from_str(&fs::read_to_string(entry.path()).unwrap()).unwrap();
        assert_eq!(
            phase_json["status"], "abandoned",
            "the launched child's phase must be abandoned, never left active or completed: {phase_json}"
        );
        saw_a_phase = true;
    }
    assert!(saw_a_phase, "the mint must have produced at least one phase to check");
}

/// (#2477 review) A stub endpoint that ANSWERS with an error-shaped body —
/// `dispatch_internal.rs::parse_hosted_response`'s documented contract:
/// curl exits 0 on an HTTP body carrying `{"error": {...}}` (no `-f` flag),
/// so the endpoint's own JSON is what turns this into a failed dispatch,
/// never the HTTP status line. Used below to give the launched mission's
/// step a genuine non-zero outcome without Docker or a real model.
fn start_hosted_error_stub() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the error stub");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let body = serde_json::json!({ "error": { "message": "boom (test, #2477)" } }).to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            });
        }
    });
    port
}

/// The controlling side of a pseudo-terminal a test hands a child as its
/// stdin and stdout. Dropping it hangs the terminal up, so a test keeps it
/// alive until the child has exited.
#[cfg(unix)]
struct PtyMaster {
    _file: fs::File,
}

/// Start `cmd` with a pseudo-terminal as stdin and stdout (stderr null) and
/// type `y` + Enter at it, the way a user answers radio's "Run it? [y/N]".
/// Radio only asks on a real terminal, so a test that needs a routed launch
/// to RUN has to give it one. A thread drains the terminal's output so the
/// child never blocks writing to it.
#[cfg(unix)]
fn spawn_answering_yes_on_a_pty(cmd: &mut std::process::Command) -> (std::process::Child, PtyMaster) {
    spawn_on_a_pty(cmd, b"y\n")
}

/// [`spawn_answering_yes_on_a_pty`] with `typed` written to the terminal
/// instead of a `y` (nothing when it is empty), for a test that answers
/// something else or never answers.
#[cfg(unix)]
fn spawn_on_a_pty(cmd: &mut std::process::Command, typed: &[u8]) -> (std::process::Child, PtyMaster) {
    use std::io::{Read, Write};
    use std::os::fd::FromRawFd;
    let (mut master_fd, mut slave_fd) = (0, 0);
    // SAFETY: both out-pointers are valid; the null pointers are the
    // documented "default termios / window size".
    let rc = unsafe {
        libc::openpty(&mut master_fd, &mut slave_fd, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: openpty returned two fresh descriptors this function owns.
    let (master, slave) = unsafe { (fs::File::from_raw_fd(master_fd), fs::File::from_raw_fd(slave_fd)) };
    cmd.stdin(std::process::Stdio::from(slave.try_clone().unwrap()))
        .stdout(std::process::Stdio::from(slave))
        .stderr(std::process::Stdio::null());
    let child = cmd.spawn().expect("spawning on a pty");
    // Drop the command's copies of the slave, so the master sees the hangup
    // when the child (and anything it spawned) exits.
    *cmd = std::process::Command::new("true");
    let mut typing = master.try_clone().unwrap();
    typing.write_all(typed).expect("answering the confirmation");
    let mut draining = master.try_clone().unwrap();
    std::thread::spawn(move || {
        let mut sink = [0u8; 4096];
        while matches!(draining.read(&mut sink), Ok(n) if n > 0) {}
    });
    (child, PtyMaster { _file: master })
}

/// One `darkmux radio "<text>"` invocation that routes to `mission launch
/// <config_id>` (the routing seat on the utility binding, answered by the
/// route stub standing in as LMStudio, #2914), is NEVER signaled, and runs
/// to natural completion against `dispatch_port` (pr-reviewer's own
/// `profile_name` pin, same shape as the SIGTERM test above). Returns
/// radio's own exit status.
fn run_radio_launch_to_completion(config_id: &str, dispatch_port: u16) -> (std::process::ExitStatus, TempDir) {
    let route_port = start_route_decision_stub(config_id);

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // (#2914) The routing seat runs on the utility binding over the local
    // LMStudio path (the route stub); the launched dispatch pins its own
    // hosted profile. See `radio_sigterm_forwards_to_the_launched_child_
    // which_finalizes` for the same split.
    let profiles_path = home.path().join("profiles.json");
    fs::write(
        &profiles_path,
        format!(
            r#"{{
                "profiles": {{
                    "dispatch-stub": {{
                        "models": [{{"id": "stub-model", "n_ctx": 8000, "endpoint": "dispatch"}}]
                    }}
                }},
                "endpoints": {{"dispatch": {{"url": "http://127.0.0.1:{dispatch_port}"}}}},
                "default_profile": "dispatch-stub",
                "internal": {{ "utility": {{ "id": "stub-util", "n_ctx": 8000 }} }}
            }}"#
        ),
    )
    .unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = format!(
        r#"{{
            "id": "{config_id}",
            "name": "Radio Forward Signal Completion Test",
            "schema_version": "3.4",
            "description": "Test-only launch target for the inverted-direction proof.",
            "phases": [{{
                "id": "p1",
                "tasks": [{{
                    "id": "t1",
                    "steps": [{{
                        "id": "s1",
                        "kind": "dispatch.internal",
                        "config": {{ "role_id": "pr-reviewer", "message": "hi", "profile_name": "dispatch-stub" }}
                    }}]
                }}]
            }}]
        }}"#
    );
    fs::write(config_dir.join(format!("{config_id}.json")), config_json).unwrap();

    let mut cmd = darkmux_std_cmd();
    cmd.env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["radio", "please help me with something unrelated"]);
    let (mut child, _pty) = spawn_answering_yes_on_a_pty(&mut cmd);
    let status = child.wait().expect("running darkmux radio to completion");
    (status, home)
}

/// (#2918) A fake `lms` that records every argv it is called with to
/// `argv_log` (one line per call) and answers `ps --json` with ONE
/// darkmux-managed resident, whose `status` is `status`. Everything else
/// exits 0 silently. The status word is a parameter because #2917's busy
/// check reads exactly that field: `idle` is the resting shape, and the
/// non-idle words are LM Studio's own (`generating`, `processingPrompt`).
fn write_recording_fake_lms(dir: &std::path::Path, argv_log: &std::path::Path, status: &str) -> std::path::PathBuf {
    let fake = dir.join("lms");
    fs::write(
        &fake,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> '{}'\n\
             if [ \"$1\" = \"ps\" ]; then\n\
             echo '[{{\"identifier\":\"darkmux:stub-worker\",\"modelKey\":\"stub-worker\",\"status\":\"{status}\",\"sizeBytes\":1000000000,\"contextLength\":8000,\"parallel\":1}}]'\n\
             fi\n\
             exit 0\n",
            argv_log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake, perms).unwrap();
    }
    fake
}

/// (#2918) "Which models are loaded on this machine right now?" used to be
/// REFUSED: the catalog radio hands its router had no machine command in it,
/// so the question fell through to the answering seat. The built-in
/// `machine-status` config is now offered like any other launchable config:
/// the router (mocked, answering `machine-status`) is OFFERED it in its
/// catalog, and radio then prints the exact command and asks before running
/// it. Here there is no terminal, so it prints the command, says it was not
/// run, and exits 1 without touching `lms ps`. No model, no LM Studio, no
/// Docker.
#[test]
fn radio_routes_a_loaded_models_question_to_machine_status_and_confirms_before_running_it() {
    let (route_port, router_requests) = start_capturing_route_decision_stub("machine-status");

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
    let argv_log = home.path().join("lms-argv.log");
    let fake_lms = write_recording_fake_lms(home.path(), &argv_log, "idle");

    let output = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .args(["radio", "which models are loaded on this machine right now?"])
        .output()
        .expect("running darkmux radio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // The catalog OFFERED to the router carried the command — read off the
    // router's own request body, not inferred from the route it returned
    // (the stub answers `machine-status` whatever it is asked).
    let offered = router_requests.lock().unwrap().join("\n");
    assert!(
        offered.contains("- machine-status:"),
        "the router's catalog must list the built-in machine-status command (#2918):\n{offered}"
    );

    // The router's pick is never the consent: with no terminal to confirm on,
    // radio prints the exact command, says it did not run it, and exits 1.
    assert_eq!(output.status.code(), Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("routing to `mission launch machine-status`"), "{stdout}");
    assert!(stdout.contains("    darkmux mission launch machine-status\n"), "the exact command is printed:\n{stdout}");
    assert!(stdout.contains("not run") && stdout.contains("no interactive terminal"), "{stdout}");
    // Nothing ran: `machine status` would have rendered the fake's one
    // resident. (The recorded argv cannot tell: the ROUTER's own residency
    // preflight, #2914, also calls `lms ps --json`.)
    assert!(!stdout.contains("darkmux-managed"), "the routed command must not have run:\n{stdout}");
    let argv = fs::read_to_string(&argv_log).expect("the fake lms must have been called");
    assert!(!argv.contains("unload"), "{argv}");
}

/// Count the `lms ps` calls a recording fake `lms` logged.
fn count_lms_ps_calls(argv_log: &std::path::Path) -> usize {
    fs::read_to_string(argv_log).unwrap_or_default().lines().filter(|l| l.trim().starts_with("ps")).count()
}

/// A routed `machine-status` pick, with the isolated env every radio test
/// here uses, run either on a terminal that answers `y` or with no terminal.
/// Returns the child's exit code and how many times `lms ps` ran.
fn run_radio_machine_status(answer_yes_on_a_pty: bool) -> (Option<i32>, usize) {
    let route_port = start_route_decision_stub("machine-status");
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
    let argv_log = home.path().join("lms-argv.log");
    let fake_lms = write_recording_fake_lms(home.path(), &argv_log, "idle");
    let mut cmd = darkmux_std_cmd();
    cmd.env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .args(["radio", "which models are loaded on this machine right now?"]);
    let code = if answer_yes_on_a_pty {
        let (mut child, _pty) = spawn_answering_yes_on_a_pty(&mut cmd);
        child.wait().expect("waiting for darkmux radio").code()
    } else {
        cmd.output().expect("running darkmux radio").status.code()
    };
    (code, count_lms_ps_calls(&argv_log))
}

/// The other half of the consent gate: an APPROVED routed ephemeral launch
/// really runs. `machine status` shells to `lms ps` itself, so the approved
/// run makes strictly more `lms ps` calls than the unapproved one (the router's
/// own residency preflight makes the same call in both).
#[cfg(unix)]
#[test]
fn radio_runs_an_approved_ephemeral_pick() {
    let (unanswered_code, unanswered_ps) = run_radio_machine_status(false);
    let (approved_code, approved_ps) = run_radio_machine_status(true);
    assert_eq!(unanswered_code, Some(1), "no terminal: not run, exit 1");
    assert_eq!(approved_code, Some(0), "an approved run of machine-status exits 0");
    assert!(
        approved_ps > unanswered_ps,
        "the approved run must have run `machine status` (lms ps calls: approved {approved_ps}, unanswered {unanswered_ps})"
    );
}

/// A fresh git repo with two commits on `main`, so `review` has a diff to
/// synthesize inputs from.
fn two_commit_repo() -> TempDir {
    let repo = TempDir::new().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git").args(args).current_dir(repo.path()).output().expect("git runs");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "t"]);
    for i in 0..2 {
        fs::write(repo.path().join("a.rs"), format!("fn f{i}() {{}}\n")).unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", &format!("c{i}")]);
    }
    repo
}

/// `review` is the main free-text target and a shell launch never synthesizes
/// its `diff_file`, so the confirmation has to show the inputs that WILL run
/// and, with no terminal, say the printed command is not runnable as it stands.
#[test]
fn radio_review_pick_shows_the_synthesized_inputs_and_qualifies_the_advice() {
    let route_port = start_route_decision_stub("review");
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let repo = two_commit_repo();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
    let tmp = TempDir::new().unwrap();

    let output = darkmux_std_cmd()
        .current_dir(repo.path())
        .env("TMPDIR", tmp.path())
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["radio", "review this branch"])
        .output()
        .expect("running darkmux radio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "stdout:\n{stdout}");
    for key in ["--param diff_file=", "--param workspace=", "--param head_sha="] {
        assert!(stdout.contains(key), "the confirmation must show `{key}`:\n{stdout}");
    }
    assert!(
        stdout.contains("diff_file, workspace above name temporary files"),
        "the advice must say the synthesized FILE values do not outlive the process, and only those:\n{stdout}"
    );
    assert!(stdout.contains("darkmux mission config show <config>"), "{stdout}");
    assert_eq!(dir_entries(tmp.path()), Vec::<String>::new(), "the synthesized inputs must be removed on exit");
}

/// The names in `dir`, sorted (empty when it is empty).
fn dir_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// A Ctrl-C at radio's `Run it? [y/N]` prompt must end the prompt at once,
/// run nothing, and leave no synthesized input behind. The SIGINT handler is
/// installed with SA_RESTART, so a plain blocking read used to keep waiting
/// (and a third signal killed the process past every destructor, leaking the
/// temp dir).
#[cfg(unix)]
#[test]
fn radio_ctrl_c_at_the_prompt_ends_it_promptly_and_removes_the_synthesized_inputs() {
    let route_port = start_route_decision_stub("review");
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let repo = two_commit_repo();
    let tmp = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();

    let mut cmd = darkmux_std_cmd();
    cmd.current_dir(repo.path())
        .env("TMPDIR", tmp.path())
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{route_port}"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["radio", "review this branch"]);
    let (mut child, _pty) = spawn_on_a_pty(&mut cmd, b"");

    // The temp dir appearing means the launch was prepared, so radio is at
    // (or a moment from) the prompt.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while dir_entries(tmp.path()).is_empty() {
        assert!(std::time::Instant::now() < deadline, "radio never prepared the review inputs");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let pid = child.id().to_string();
    assert!(std::process::Command::new("kill").args(["-INT", &pid]).status().unwrap().success());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("radio was still waiting at the prompt 5s after a SIGINT");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1), "an interrupted prompt is not-run, exit 1");
    assert_eq!(dir_entries(tmp.path()), Vec::<String>::new(), "the synthesized inputs must be removed after an interrupt");
}

/// (#2917) One LM Studio instance serves one request at a time, so a radio
/// request from another process used to queue inside LM Studio, silently,
/// until the 300s ceiling. Radio now checks the instance its ANSWERING seat
/// would send to BEFORE sending: here the fake `lms ps --json` reports the
/// seat's instance (`darkmux:stub-worker`, the default profile's model)
/// `generating`, so radio answers at once that the model is busy, names
/// what LM Studio reports, and never opens a connection for the answer —
/// the stub sees exactly ONE request, the router's. No lease and no live
/// run name the occupant, so the copy says the work is not darkmux's.
/// Exit 1: the question was not answered, and a script must be able to
/// tell that from an answer.
#[test]
fn radio_answers_at_once_that_the_answering_model_is_busy_instead_of_queueing() {
    let (port, connections) = start_counting_refusal_stub();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
    let argv_log = home.path().join("lms-argv.log");
    let fake_lms = write_recording_fake_lms(home.path(), &argv_log, "generating");

    let output = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{port}"))
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .args(["radio", "what's the weather like on mars?"])
        .output()
        .expect("running darkmux radio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(
        connections.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the ROUTER may reach the stub; a busy answering seat is never sent to (#2917)\n\
         stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(stdout.contains("busy"), "radio must say the model is busy:\n{stdout}\n{stderr}");
    assert!(stdout.contains("darkmux:stub-worker"), "…naming the instance:\n{stdout}");
    assert!(stdout.contains("generating"), "…with what LM Studio reports:\n{stdout}");
    assert!(
        stdout.contains(
            "darkmux found no live run on it in the last day of its records, and no darkmux process it can verify holds it"
        ),
        "no lease and no live run name the occupant, so the copy says exactly that: and never claims whose \
         work it is:\n{stdout}"
    );
    assert!(stdout.contains("generating a reply"), "LM Studio's word in plain English:\n{stdout}");
    assert_eq!(output.status.code(), Some(1), "a busy answer is not an answer: exit 1\n{stdout}\n{stderr}");
}

/// (#2917) A fake `lms` whose `ps --json` prints `ps_json` verbatim —
/// several residents, each with LM Studio's own `status` and `queued`.
fn write_fake_lms_ps(dir: &std::path::Path, ps_json: &str) -> std::path::PathBuf {
    let ps_file = dir.join("ps.json");
    fs::write(&ps_file, ps_json).unwrap();
    let fake = dir.join("lms");
    fs::write(
        &fake,
        format!("#!/bin/sh\nif [ \"$1\" = \"ps\" ]; then cat '{}'; fi\nexit 0\n", ps_file.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake, perms).unwrap();
    }
    fake
}

/// (#2917 review C2) The busy check reads the instance the answering
/// dispatch would ACTUALLY use. With `radio.answerer_profile` naming a
/// second profile, only that profile's instance is busy (the default
/// profile's model is idle), so radio must answer at once that
/// `darkmux:stub-answer` is busy and never send: were the check to read the
/// default profile's instance instead, it would find it idle and send.
#[test]
fn the_busy_check_reads_the_instance_radio_answerer_profile_points_at() {
    let (port, connections) = start_counting_refusal_stub();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(
        &profiles_path,
        r#"{
            "profiles": {
                "work": { "models": [ {"id": "stub-worker", "n_ctx": 8000} ] },
                "answer": { "models": [ {"id": "stub-answer", "n_ctx": 8000} ] }
            },
            "default_profile": "work",
            "internal": { "utility": { "id": "stub-util", "n_ctx": 8000 } }
        }"#,
    )
    .unwrap();
    let fake_lms = write_fake_lms_ps(
        home.path(),
        r#"[{"identifier":"darkmux:stub-worker","modelKey":"stub-worker","status":"idle","queued":0,"sizeBytes":1,"contextLength":8000},
            {"identifier":"darkmux:stub-answer","modelKey":"stub-answer","status":"generating","queued":0,"sizeBytes":1,"contextLength":8000},
            {"identifier":"darkmux:stub-util","modelKey":"stub-util","status":"idle","queued":0,"sizeBytes":1,"contextLength":8000}]"#,
    );
    let output = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{port}"))
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .env("DARKMUX_RADIO_ANSWERER_PROFILE", "answer")
        .args(["radio", "what's the weather like on mars?"])
        .output()
        .expect("running darkmux radio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("`darkmux:stub-answer`, is busy"), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(
        connections.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "only the router is sent to; the busy answering seat is not\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stdout}\n{stderr}");
}

/// (#2917 review M1 + C3) The router-wait notice on the CLI surface, the
/// review's case A: the routing call is slow and the ONLY request on the
/// utility instance is radio's own (LM Studio reports it generating,
/// nothing queued). Past the notice bound (shortened by the test hook)
/// radio says so on stderr — and says that no other request is ahead,
/// never that the work is someone else's. The routing call still
/// completes and radio carries on to an answer.
#[test]
fn a_slow_router_notice_on_the_cli_does_not_call_its_own_call_other_work() {
    let (port, connections) = start_slow_first_refusal_stub(std::time::Duration::from_millis(1500));
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
    let fake_lms = write_fake_lms_ps(
        home.path(),
        r#"[{"identifier":"darkmux:stub-worker","modelKey":"stub-worker","status":"idle","queued":0,"sizeBytes":1,"contextLength":8000},
            {"identifier":"darkmux:stub-util","modelKey":"stub-util","status":"generating","queued":0,"sizeBytes":1,"contextLength":8000}]"#,
    );
    let output = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{port}"))
        .env("DARKMUX_LMS_BIN", &fake_lms)
        .env("DARKMUX_TEST_RADIO_NOTICE_AFTER_MS", "100")
        .args(["radio", "what's the weather like on mars?"])
        .output()
        .expect("running darkmux radio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("radio: still routing after")
            && stderr.contains("`darkmux:stub-util` generating a reply with nothing waiting, so no other request is ahead of this call"),
        "the notice must print, and say only what LM Studio reported:\nstderr:\n{stderr}\nstdout:\n{stdout}"
    );
    assert!(!stderr.contains("did not start") && !stderr.contains("sharing"), "{stderr}");
    assert!(!stdout.contains("still routing"), "the notice is stderr only; stdout carries the answer:\n{stdout}");
    assert_eq!(
        connections.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "router once, then the (idle) answering seat once\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

/// (#2917) [`start_counting_refusal_stub`] whose FIRST request (the
/// router's) is held for `delay` before it answers.
fn start_slow_first_refusal_stub(delay: std::time::Duration) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the slow refusal stub");
    let port = listener.local_addr().unwrap().port();
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let nth = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = vec![0u8; 64 * 1024];
                let _ = stream.read(&mut buf);
                if nth == 0 {
                    std::thread::sleep(delay);
                }
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "```json\n{\"refuse\": \"outside my scope\"}\n```" } }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            });
        }
    });
    (port, connections)
}

/// (#2917) A stub LM Studio whose every chat completion is a router-shaped
/// REFUSAL (`{"refuse": …}`), counting the connections it accepts. Both
/// seats share one `DARKMUX_LMSTUDIO_URL`, so the count is the number of
/// model calls radio actually made: 1 = the router only; 2 = the answering
/// seat was sent to as well.
fn start_counting_refusal_stub() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the refusal stub");
    let port = listener.local_addr().unwrap().port();
    let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = connections.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = vec![0u8; 64 * 1024];
                let _ = stream.read(&mut buf);
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": "```json\n{\"refuse\": \"outside my scope\"}\n```" } }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            });
        }
    });
    (port, connections)
}

/// (#2918) [`start_route_decision_stub`], additionally capturing every
/// request body it receives so a test can assert on the CATALOG the router
/// was offered (the `Available commands:` block of the user message), not
/// only on the decision the stub hands back.
fn start_capturing_route_decision_stub(command: &str) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the route-decision stub");
    let port = listener.local_addr().unwrap().port();
    let content = format!("```json\n{{\"command\": \"{command}\", \"args\": \"\"}}\n```");
    let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let requests_for_thread = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let content = content.clone();
            let requests = requests_for_thread.clone();
            std::thread::spawn(move || {
                use std::io::{Read, Write};
                let mut buf = vec![0u8; 64 * 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                requests.lock().unwrap().push(String::from_utf8_lossy(&buf[..n]).to_string());
                let body = serde_json::json!({
                    "choices": [{ "message": { "content": content } }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string();
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            });
        }
    });
    (port, requests)
}

/// (#2477 review) Inverted-direction proof for the fix above: an
/// UNSIGNALLED `darkmux radio` invocation whose launched child completes on
/// its own must still return exactly the CHILD's exit code, unchanged by
/// the new forwarding branch — which must fire ONLY when `darkmux radio`
/// itself catches a signal (`darkmux_types::interrupt::is_set()`), never on
/// the ordinary `try_wait` = `Some(status)` path a clean exit already takes.
/// Two shapes, both against the SAME light single-shot hosted `curl` path
/// the SIGTERM test above uses (no Docker, no model): a dispatch that
/// SUCCEEDS (the launched mission finalizes clean, `mission launch` itself
/// exits 0) and one that FAILS (`start_hosted_error_stub`'s error-shaped
/// body, `mission launch` itself exits 1) — proving the pass-through
/// carries the real code both ways, not just a hardcoded "0 unless
/// signaled."
#[test]
fn radio_normal_run_returns_the_launched_childs_exit_code_unchanged() {
    let respond = RespondingStubServer::start();
    let (status, home) = run_radio_launch_to_completion("radio-forward-signal-completion-ok", respond.port);
    // The headline assertion FIRST. It used to sit below the mission-record
    // reads, so a mutation that made the forwarding branch fire
    // unconditionally reddened this test by panicking on a missing
    // `missions/` directory (the child was signalled before it minted
    // anything) instead of printing the exit-code message written to
    // explain exactly that failure. A red that does not say what broke is
    // most of a test's value thrown away.
    assert!(
        status.success(),
        "an unsignalled `darkmux radio` whose launched child dispatched successfully must \
         exit 0 (#2477: the forwarding branch must never fire on a clean try_wait): {status:?}"
    );
    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted");
    let mission_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("mission.json")).unwrap())
            .unwrap();
    assert_eq!(mission_json["status"], "finalized", "a normal run must finalize cleanly: {mission_json}");

    let error_port = start_hosted_error_stub();
    let (status, _home) = run_radio_launch_to_completion("radio-forward-signal-completion-err", error_port);
    assert_eq!(
        status.code(),
        Some(1),
        "an unsignalled `darkmux radio` whose launched child's dispatch FAILED must exit \
         with that SAME non-zero code (`mission launch` itself exits 1 on an errored step), \
         not the signal-path's 130 and not a swallowed 0 (#2477): {status:?}"
    );
}

/// (#2345 C2) `outcome_from` names the task whose last step's output the
/// launcher promotes as the `mission close` record's payload. Before this
/// fix, a typo'd `outcome_from` was refused only AFTER the whole run — the
/// close-time check in `run_summary_payload` — so a config-authoring
/// mistake on a long-running mission surfaced only once every step had
/// already dispatched. `MissionConfig::validate` now catches it
/// statically, and `mission_launch::launch` runs `validate` (and `bail!`s
/// on any `Error` finding) BEFORE minting a mission at all — so a bad
/// `outcome_from` must fail loud with NO `missions/` entry ever created.
/// `procedural.noop` needs no model/network/Docker — purely hermetic.
#[test]
fn mission_launch_outcome_from_unknown_task_refused_before_minting() {
    let home = TempDir::new().unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "outcome-from-typo-test",
        "name": "Outcome From Typo Test",
        "schema_version": "3.3",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{ "id": "s1", "kind": "procedural.noop" }]
            }]
        }],
        "outcome_from": "no-such-task"
    }"#;
    fs::write(config_dir.join("outcome-from-typo-test.json"), config_json).unwrap();

    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["mission", "launch", "outcome-from-typo-test"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("outcome_from"))
        .stderr(predicate::str::contains("no-such-task"));

    let missions_dir = home.path().join("missions");
    assert!(
        !missions_dir.is_dir() || fs::read_dir(&missions_dir).unwrap().next().is_none(),
        "a refused outcome_from must never mint a mission: no missions/ entry may exist"
    );
}

/// (#2359) `mission launch` must never leak flow records into the *process*
/// `HOME`'s `.darkmux/flows` — the actual incident (2026-09-05): four
/// synthetic reviewer-probe missions landed in the operator's real
/// `~/.darkmux/flows` because a `DARKMUX_HOME=<tmp>` launch with no
/// `DARKMUX_FLOWS_DIR` override still resolved the flows default via
/// `dirs::home_dir()` directly (`config_access::flows_dir_default`, fixed
/// alongside this test to derive from `paths::resolve(Auto)` instead —
/// see `crates/darkmux-types/src/config_access.rs`'s
/// NOTE (#2363 review): `flows_dir_honors_darkmux_home` pins the cfg(test) twin body,
/// not the production `flows_dir_default`; the production fix has NO automated pin here.
/// Its evidence is the manual run of a non-test-support binary recorded in PR #2363;
/// the available real pin is an `#[ignore]`d test (or a CI step) that builds and runs
/// the release-cfg binary with DARKMUX_HOME set and a fake HOME.
/// that fix). `HOME` is pointed at a SEPARATE tempdir here (never the
/// operator's real home) so this test can prove the negative without ever
/// touching a real machine's state.
///
/// This test runs the SAME hermetic launch twice, split into what each half
/// can actually observe through a `cargo test`-compiled binary:
///
///   - **Half 1 (`DARKMUX_FLOWS_DIR` unset)** proves the negative this
///     incident is about: nothing lands under the fake HOME's
///     `.darkmux/flows`. It can't additionally assert records DO land
///     under `<DARKMUX_HOME>/flows`, because `LocalFileSink::
///     local_sink_dir()` has its OWN older, even more defensive test-cfg
///     guard (#1355): when `DARKMUX_FLOWS_DIR` is unset, a `cfg(any(test,
///     test-support))` build (which `cargo test`'s `CARGO_BIN_EXE_darkmux`
///     always is, via feature unification with this crate's dev-deps)
///     redirects LocalFileSink to a per-PID ephemeral temp dir and never
///     calls `flows_dir()` at all — so the production default-resolution
///     fix is provably unreachable from an integration test in this shape,
///     by DESIGN, not by gap. That's *stronger* isolation than this issue
///     needs, so it's a feature, not something to route around.
///   - **Half 2 (`DARKMUX_FLOWS_DIR` explicitly set under `DARKMUX_HOME`)**
///     forces `LocalFileSink` through the real `flows_dir()` resolution and
///     proves records land exactly where told, end to end — the closest a
///     subprocess test can get to exercising the real write path.
///
/// `procedural.noop` needs no model/network/Docker — both runs are
/// hermetic and near-instant.
#[test]
fn mission_launch_flows_never_leak_into_process_home() {
    fn write_flows_root_test_config(darkmux_home: &std::path::Path) {
        let config_dir = darkmux_home.join("mission-configs");
        fs::create_dir_all(&config_dir).unwrap();
        let config_json = r#"{
            "id": "flows-root-test",
            "name": "Flows Root Test",
            "schema_version": "3.4",
            "phases": [{
                "id": "p1",
                "tasks": [{
                    "id": "t1",
                    "steps": [{ "id": "s1", "kind": "procedural.noop" }]
                }]
            }]
        }"#;
        fs::write(config_dir.join("flows-root-test.json"), config_json).unwrap();
    }

    // ── Half 1: DARKMUX_FLOWS_DIR unset — the actual incident shape ──
    {
        let darkmux_home = TempDir::new().unwrap();
        let fake_home = TempDir::new().unwrap();

        // The shape of the leak this test guards against: if `flows_dir`'s
        // default ever reaches for `dirs::home_dir()` again (and the
        // #1355 LocalFileSink test-cfg guard is ever weakened too),
        // records land here.
        let leak_target = fake_home.path().join(".darkmux").join("flows");
        fs::create_dir_all(&leak_target).unwrap();

        write_flows_root_test_config(darkmux_home.path());

        darkmux_cmd()
            .env("DARKMUX_HOME", darkmux_home.path())
            .env("HOME", fake_home.path())
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .env_remove("DARKMUX_FLOWS_DIR")
            .args(["mission", "launch", "flows-root-test"])
            .assert()
            .success();

        assert!(
            fs::read_dir(&leak_target).unwrap().next().is_none(),
            "no flow day-file may land under the process HOME's .darkmux/flows \
             when DARKMUX_HOME scopes the root elsewhere"
        );
    }

    // ── Half 2: DARKMUX_FLOWS_DIR set under DARKMUX_HOME — records land
    // exactly where told, proving the write path end to end ──
    {
        let darkmux_home = TempDir::new().unwrap();
        let fake_home = TempDir::new().unwrap();
        let flows_dir = darkmux_home.path().join("flows");

        write_flows_root_test_config(darkmux_home.path());

        darkmux_cmd()
            .env("DARKMUX_HOME", darkmux_home.path())
            .env("HOME", fake_home.path())
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .env("DARKMUX_FLOWS_DIR", &flows_dir)
            .args(["mission", "launch", "flows-root-test"])
            .assert()
            .success();

        assert!(
            flows_dir.is_dir() && fs::read_dir(&flows_dir).unwrap().next().is_some(),
            "flow records must land under DARKMUX_FLOWS_DIR, got: {}",
            flows_dir.display()
        );
        let leak_target = fake_home.path().join(".darkmux").join("flows");
        assert!(
            !leak_target.exists(),
            "no flow day-file may land under the process HOME's .darkmux/flows"
        );
    }
}

#[test]
fn mission_launch_run_on_unknown_value_refused_before_minting() {
    // (#2310 P4a review M3) The CLI-refuse-before-mint twin of
    // `mission_launch_outcome_from_unknown_task_refused_before_minting`
    // above — a `run_on` validate Error (unknown value) must refuse the
    // SAME way, before anything is minted.
    let home = TempDir::new().unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "run-on-typo-test",
        "name": "Run On Typo Test",
        "schema_version": "3.4",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "run_on": ["complete", "maybe"],
                "steps": [{ "id": "s1", "kind": "procedural.noop" }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("run-on-typo-test.json"), config_json).unwrap();

    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["mission", "launch", "run-on-typo-test"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("run_on"))
        .stderr(predicate::str::contains("maybe"));

    let missions_dir = home.path().join("missions");
    assert!(
        !missions_dir.is_dir() || fs::read_dir(&missions_dir).unwrap().next().is_none(),
        "a refused run_on must never mint a mission: no missions/ entry may exist"
    );
}

// ── `darkmux radio` (#1698 Packet A) ─────────────────────────────────────
//
// No assert_cmd binary-level test exists for `radio`'s live routing path,
// for a reason worth recording: the built-in `review` mission config
// (`templates/builtin/mission-configs/review.json`) is launchable, so it is
// ALWAYS merged into `radio::compile_catalog`'s output
// regardless of `DARKMUX_HOME` — built-ins are embedded at compile
// time, independent of the user-tier root an isolated TempDir can
// override. There is therefore no environment override that produces a
// genuinely EMPTY catalog (the fail-closed short-circuit
// `radio::route_with_empty_catalog_refuses_without_invoking_call` covers),
// and every non-empty-catalog path — a real route OR a real refusal —
// requires an actual dispatch to the `radio-router` role through a live
// LMStudio instance, which a deterministic test must never depend on
// (verified empirically while writing these tests: a real local run here
// dispatched successfully and routed `"review this for me"` to `/review`
// end-to-end — reassuring, but not something a test suite can rely on
// being true on every machine/CI run). This mirrors the codebase's
// existing precedent: the other CLI verbs built on the same
// `crate::fleet::dispatch_routed` mechanism likewise have no
// assert_cmd-level test of their own live dispatch — only their pure
// parsing/validation functions are unit tested.
// `radio`'s full contract (catalog compilation, the frozen prompt
// assembly, all five fail-closed validation paths, the dry-run decision
// shape) is covered at the function level instead, with an injected
// canned model call — see `src/radio.rs::tests` and
// `src/radio_cli.rs::tests`.

/// (#1769, 5.0) A day file whose header carries no `hash_format` marker (every
/// file written before 2.6.0) is not verified: through the real binary,
/// `flow integrity-check` exits 2 and names a break at line 1, and `--json`
/// reports 0 records checked with none of the removed `legacy_format` / `note`
/// fields.
#[test]
fn integrity_check_reports_a_header_without_the_marker_as_a_break_at_line_1() {
    let audit = TempDir::new().unwrap();
    let header = serde_json::json!({"_type": "schema", "version": "1.19.0", "darkmux_version": "2.5.0"});
    fs::write(
        audit.path().join("2024-01-01.jsonl"),
        format!("{header}\n{{\"action\":\"x\",\"hash\":\"deadbeef\"}}\n"),
    )
    .unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_AUDIT_DIR", audit.path())
        .args(["flow", "integrity-check"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{stdout}");
    assert!(stdout.contains("BROKEN") && stdout.contains("line 1"), "{stdout}");

    let out = darkmux_cmd()
        .env("DARKMUX_AUDIT_DIR", audit.path())
        .args(["flow", "integrity-check", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let r = &v["reports"][0];
    assert_eq!(r["chain_valid"], false, "{v}");
    assert_eq!(r["break_at_line"], 1, "{v}");
    assert_eq!(r["records_checked"], 0, "{v}");
    assert!(r.get("legacy_format").is_none() && r.get("note").is_none(), "{v}");

    // The retired flag is rejected by clap.
    let out = darkmux_cmd().env("DARKMUX_AUDIT_DIR", audit.path()).args(["flow", "integrity-check", "--strict"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--strict"));
}

/// Through the real binary: a day file cut to 0 bytes, and a dropped audit
/// write the local flow files recorded on an earlier day, each make
/// `flow integrity-check` exit 3 (chains verify, the trail is incomplete),
/// and `--json` names the dropped writes.
#[test]
fn integrity_check_exits_3_for_an_emptied_day_file_and_for_a_dropped_write() {
    let audit = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let check = |args: &[&str]| {
        darkmux_cmd()
            .env("DARKMUX_AUDIT_DIR", audit.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .args(["flow", "integrity-check"])
            .args(args)
            .output()
            .unwrap()
    };
    let emptied = audit.path().join("2026-01-02.jsonl");
    fs::write(&emptied, "x").unwrap();
    // Emptied after it was born, as a real cut file is: Linux stamps files
    // from a coarse clock (one tick, at most 10 ms), and a file created and
    // emptied within one tick reads as just created.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::File::create(&emptied).unwrap();
    let out = check(&[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(stdout.contains("chain restarted"), "{stdout}");
    assert_eq!(check(&["--path", emptied.to_str().unwrap()]).status.code(), Some(3), "one file, walked alone");
    let fresh = audit.path().join("2026-01-03.jsonl");
    fs::File::create(&fresh).unwrap();
    assert_eq!(check(&["--path", fresh.to_str().unwrap()]).status.code(), Some(0), "another file's restart is not this one's");

    fs::remove_file(&emptied).unwrap();
    assert_eq!(check(&[]).status.code(), Some(0), "an empty audit dir with no breadcrumbs is clean");
    fs::write(audit.path().join("2026-01-01.jsonl"), "").unwrap();
    fs::write(
        flows.path().join("2026-01-02.jsonl"),
        "{\"ts\":\"2026-01-02T00:00:00Z\",\"action\":\"audit.write_failed\",\"category\":\"audit\",\"level\":\"error\"}\n",
    )
    .unwrap();
    let out = check(&[]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(3), "{stdout}");
    assert!(stdout.contains("1 audit write(s) dropped on 2026-01-02"), "{stdout}");
    let out = check(&["--json"]);
    assert_eq!(out.status.code(), Some(3));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["dropped_writes"][0]["day"], "2026-01-02", "{v}");
    assert_eq!(v["dropped_writes"][0]["count"], 1, "{v}");
    let one_day = audit.path().join("2026-01-01.jsonl");
    assert_eq!(check(&["--path", one_day.to_str().unwrap()]).status.code(), Some(0), "another day's drop is not this file's");
}

/// Through the real binary: a flows dir that cannot be written is said on
/// stderr, naming the day file and the OS error. The default sink setup (no
/// audit, Redis or hooks) is the bare local sink.
#[test]
fn an_unwritable_flows_dir_is_said_on_stderr() {
    let tmp = TempDir::new().unwrap();
    let blocker = tmp.path().join("a-regular-file");
    fs::write(&blocker, "").unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_FLOWS_DIR", blocker.join("flows"))
        .args(["flow", "note", "--text", "probe"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let said: Vec<&str> = stderr.lines().filter(|l| l.contains("flow records cannot be written to")).collect();
    assert_eq!(said.len(), 1, "{stderr}");
    assert!(said[0].contains(&blocker.display().to_string()) && said[0].contains("os error"), "{stderr}");
}

/// (#2093, folded into `flow status` by #1959's flow-hooks-family
/// retirement) `darkmux flow status` wires the hooks section end-to-end:
/// parses, dispatches, and prints valid JSON naming the resolved
/// (disabled-by-default) state — a fresh `DARKMUX_HOME` has no
/// config.json, so hooks are off and no rules are configured.
#[test]
fn flow_status_json_reports_hooks_disabled_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .args(["flow", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON on stdout");
    assert_eq!(v["hooks"]["enabled"], serde_json::Value::Bool(false));
    assert_eq!(v["hooks"]["rules"], serde_json::json!([]));
}

/// The human-formatted form names the disabled state too, without needing
/// `--json`.
#[test]
fn flow_status_human_reports_hooks_disabled_by_default() {
    let tmp = tempfile::tempdir().unwrap();
    darkmux_cmd()
        .env("DARKMUX_HOME", tmp.path())
        .args(["flow", "status"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Hooks"))
        .stdout(predicate::str::contains("enabled:      false"));
}

/// Sets a process-global env var and restores its previous value on drop.
///
/// Same shape as `crates/darkmux-serve/src/lib_tests.rs`'s `CrewDirGuard`.
/// Process env is shared by every test in this binary AND inherited by
/// every `assert_cmd` subprocess it spawns, so a test that sets one
/// without restoring it is an order-dependent flake waiting for the next
/// test to be appended below it.
struct EnvVarGuard {
    key: &'static str,
    prev: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let prev = std::env::var_os(key);
        unsafe { std::env::set_var(key, value) };
        Self { key, prev }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var(self.key, v),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

/// (#3467) `run list --json` shows a dispatch that is starting its model as
/// running with `activity: "starting_model"` and the latest `.loading`'s
/// elapsed time, the reading `GET /runs` takes (one union, one lifecycle).
#[test]
#[serial_test::serial]
fn run_list_json_shows_a_dispatch_starting_its_model() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let day = darkmux_flow::day_utc_now();
    let now = darkmux_flow::ts_utc_now();
    let rec = |action: &str, payload: serde_json::Value| {
        serde_json::json!({"ts": now, "action": action, "session_id": "tf-sess", "execution_id": "exec-tf",
            "handle": "coder", "model": "TF/m", "payload": payload})
    };
    let model = |ms: u64| serde_json::json!({"engine": "tensorfold", "endpoint": "tf", "model": "TF/m", "elapsed_ms": ms});
    let lines = [
        rec("dispatch.start", serde_json::json!({})),
        rec("dispatch.model.start", model(0)),
        rec("dispatch.model.loading", model(20_000)),
    ];
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    fs::write(flows.path().join(format!("{day}.jsonl")), body).unwrap();
    let out = darkmux_cmd()
        .args(["run", "list", "--json", "--all"])
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env_remove("DARKMUX_REDIS_URL")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = v["runs"].as_array().unwrap().iter().find(|r| r["id"] == "tf-sess").unwrap_or_else(|| panic!("{v}"));
    assert_eq!(row["status"], "running", "{row}");
    assert_eq!(row["activity"], "starting_model", "{row}");
    assert_eq!(row["activity_elapsed_ms"], 20_000, "{row}");
}

/// (#1905) End-to-end conformance for `runs.rs`'s "Two callers, one union"
/// contract: the `darkmux run list` BINARY and a direct
/// `darkmux_serve::build_runs` call must report the same runs for the same
/// on-disk state.
///
/// This is the half `crates/darkmux-serve/src/lib_tests.rs`'s
/// `run_list_verb_and_runs_handler_agree_on_the_same_fixture` explicitly
/// cannot cover: that test proves the HTTP handler does not transform rows
/// on the way out, but it never invokes the verb, so it stays green if the
/// verb stops calling the shared union and starts computing its own. This
/// test spawns the real binary, so a verb that grew a private aggregation,
/// a private filter, or a different input triple fails HERE.
///
/// Every input is pinned by env so both sides read the SAME state: the
/// subprocess gets them as env vars, and the in-process side gets them via
/// `set_var` (hence `#[serial]` — this mutates process-global env).
/// `DARKMUX_HOME` isolates config.json, and `DARKMUX_REDIS_URL` is removed
/// on both sides so the fleet input is an empty slice for each.
#[test]
#[serial_test::serial]
fn run_list_binary_agrees_with_the_shared_union_it_calls() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let lab = TempDir::new().unwrap();
    let crew = TempDir::new().unwrap();

    // A lab run is any directory carrying one of the three marker files
    // `scan_lab_runs` matches on (`funnels.json` / `funnel-events.jsonl` /
    // `scores.json`). One is enough to make the union non-empty, which is
    // what stops this test from passing vacuously on two empty lists.
    let run_dir = lab.path().join("case-a/run1");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(run_dir.join("scores.json"), r#"{"cases":[]}"#).unwrap();

    // A MISSION too, so the fixture spans two kinds. With a single-kind
    // fixture this comparison discriminates on only one axis: a verb-side
    // filter that dropped every mission row would leave both sides at the
    // same lone lab row and pass. `spec.config_id` is deliberately not
    // `"dispatch"` (which is how a crew-of-one dispatch is distinguished,
    // #1509), so this lands as `kind: "mission"`.
    let mission_dir = crew.path().join("missions/conformance-m1");
    fs::create_dir_all(&mission_dir).unwrap();
    fs::write(
        mission_dir.join("mission.json"),
        r#"{
            "id": "conformance-m1",
            "description": "run-list conformance fixture",
            "status": "finalized",
            "phase_ids": [],
            "created_ts": 1700000000,
            "started_ts": 1700000000,
            "finalized_ts": 1700000060,
            "spec": {"config_id": "review", "inputs_fingerprint": "conformance"}
        }"#,
    )
    .unwrap();

    let out = darkmux_cmd()
        .args(["run", "list", "--json", "--all"])
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LAB_DIR", lab.path())
        .env("DARKMUX_HOME", crew.path())
        .env_remove("DARKMUX_REDIS_URL")
        .output()
        .unwrap();
    assert!(out.status.success(), "run list --json failed: {}", String::from_utf8_lossy(&out.stderr));

    let json: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("run list --json emitted non-JSON ({e}): {}", String::from_utf8_lossy(&out.stdout)));
    let mut verb_ids: Vec<String> = json["runs"]
        .as_array()
        .expect("run list --json always emits a runs array")
        .iter()
        .map(|r| format!("{}/{}/{}", r["kind"].as_str().unwrap(), r["status"].as_str().unwrap(), r["id"].as_str().unwrap()))
        .collect();
    verb_ids.sort();

    // Only ONE env var is load-bearing on the in-process side, and it is
    // restored rather than leaked. `build_runs` takes the flows and lab
    // paths as ARGUMENTS, so `DARKMUX_FLOWS_DIR`/`DARKMUX_LAB_DIR` would
    // be inert here; `darkmux-types` is compiled with `test-support` in
    // this binary, so `config()` is empty;
    // and the fleet slice is literally `&[]`, so Redis is never consulted.
    // That leaves `DARKMUX_HOME`, which `user_state_root()` feeds to
    // `load_missions()` — without it the in-process half would read the
    // developer's REAL `~/.darkmux` missions and this comparison would be
    // an accident.
    //
    // The restore is not hygiene theater. This process's env is shared by
    // every test in this binary, and `#[serial]` orders this test against
    // the file's other `#[serial]` tests only — the rest run concurrently
    // in this same process. A leaked var pointing at a `TempDir` that has
    // since been deleted turns green tests red depending on declaration
    // order.
    //
    // (#2184) The CHILD side of that same problem is now handled one layer
    // down instead of per-site: every spawn in this file goes through
    // `darkmux_cmd()`, which stamps a fresh `DARKMUX_HOME` on the child.
    // Before that, this file named the binary at 135 sites and set
    // `DARKMUX_HOME` at 55 of them, so the rest inherited whatever the
    // developer's shell had (usually nothing, which resolves their real
    // `~/.darkmux`).
    let _crew_guard = EnvVarGuard::set("DARKMUX_HOME", crew.path());
    let direct = darkmux_serve::build_runs(flows.path(), Some(lab.path()), &[]);
    let mut direct_ids: Vec<String> = direct
        .iter()
        .map(|r| {
            format!(
                "{}/{}/{}",
                serde_json::to_value(r.kind).unwrap().as_str().unwrap(),
                serde_json::to_value(r.status).unwrap().as_str().unwrap(),
                r.id
            )
        })
        .collect();
    direct_ids.sort();

    // Anti-vacuity, on the axis this test actually names: the fixture must
    // produce BOTH kinds, or a same-kind filter on either side would be
    // invisible and the comparison would pass by accident.
    assert!(
        direct_ids.iter().any(|s| s.starts_with("lab/")),
        "fixture produced no lab run: the marker file is no longer recognized, and this test \
         would now pass vacuously on the lab axis: {direct_ids:?}"
    );
    assert!(
        direct_ids.iter().any(|s| s.starts_with("mission/")),
        "fixture produced no mission run: the mission record shape or crew-dir layout changed, \
         and this test would now pass vacuously on the mission axis: {direct_ids:?}"
    );
    assert_eq!(
        verb_ids, direct_ids,
        "`darkmux run list` and darkmux_serve::build_runs disagree on the SAME fixture: the \
         \"one union\" contract (#1905) is broken: the verb is aggregating, filtering, or \
         reading different inputs instead of rendering what the shared union returned"
    );
}

/// (#2902 step 2b) The verb end to end: the TOKENS column, `--usage`'s
/// breakdown (text and `--json`), `--since` as a duration and as a date,
/// and a bad `--since` refused by name. Two dispatch sessions in today's
/// day file: one with usage records (its complete is NOT read), one pre-5.0
/// with tokens only on its complete (no usage record: nothing measured).
#[test]
fn run_list_usage_breakdown_end_to_end() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let lab = TempDir::new().unwrap();
    let crew = TempDir::new().unwrap();
    let day = darkmux_flow::day_utc_now();
    let now = darkmux_flow::ts_utc_now();
    let usage = |sid: &str, payload: serde_json::Value| {
        serde_json::json!({ "ts": now, "action": "telemetry.tokens", "category": "telemetry", "source": "tokens", "session_id": sid, "handle": "coder", "payload": payload })
    };
    let records = [
        serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "sess-modern", "handle": "coder" }),
        usage("sess-modern", serde_json::json!({ "call_kind": "turn", "purpose": "work", "requested_model": "qwen-a", "reported_model": "qwen-a-served", "endpoint": "http://127.0.0.1:1234/v1", "token_source": "provider", "prompt_tokens": 1000, "completion_tokens": 200, "total_tokens": 1200, "cached_tokens": 300 })),
        usage("sess-modern", serde_json::json!({ "call_kind": "compaction", "purpose": "utility", "requested_model": "util-4b", "endpoint": "http://127.0.0.1:1234/v1", "token_source": "provider", "prompt_tokens": 80, "completion_tokens": 10, "total_tokens": 90 })),
        serde_json::json!({ "ts": now, "action": "dispatch.complete", "session_id": "sess-modern", "handle": "coder", "payload": { "total_tokens": 99_999 } }),
        serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "sess-legacy", "handle": "reviewer" }),
        serde_json::json!({ "ts": now, "action": "dispatch.complete", "session_id": "sess-legacy", "handle": "reviewer", "payload": { "total_tokens": 700, "prompt_tokens": 600, "completion_tokens": 100 } }),
    ];
    let body: String = records.iter().map(|r| format!("{r}\n")).collect();
    fs::write(flows.path().join(format!("{day}.jsonl")), body).unwrap();

    let run = |args: &[&str]| {
        darkmux_cmd()
            .args(args)
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .env("DARKMUX_LAB_DIR", lab.path())
            .env("DARKMUX_HOME", crew.path())
            .env_remove("DARKMUX_REDIS_URL")
            .output()
            .unwrap()
    };

    // --json --usage: every row's tokens plus the breakdown.
    let out = run(&["run", "list", "--json", "--usage", "--all"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let tokens = |id: &str| json["runs"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap_or_else(|| panic!("{id} in {json}"))["tokens"].clone();
    assert_eq!(tokens("sess-modern"), 1290, "work + utility; the complete's 99,999 is never read");
    assert!(tokens("sess-legacy").is_null(), "a complete carries no tokens: nothing measured");
    let usage = &json["usage"];
    assert_eq!(usage["default_window"], true);
    assert_eq!(usage["overall"]["total"], 1290);
    assert_eq!(usage["overall"]["cached"], 300);
    assert_eq!(usage["overall"]["utility"], 90);
    let groups = usage["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "{groups:#?}");
    assert_eq!(groups[0]["work"]["total"], 1200);
    assert_eq!(groups[0]["reported_model"], "qwen-a-served");
    assert_eq!(groups[1]["utility"]["total"], 90);

    // Text: the TOKENS column and the breakdown under the table.
    let out = run(&["run", "list", "--usage", "--all"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("TOKENS"), "{text}");
    assert!(text.contains("1.29k"), "{text}");
    assert!(text.contains("usage since ") && text.contains("the default 14-day window"), "{text}");
    assert!(text.contains("reported model: qwen-a-served"), "{text}");
    assert!(text.contains("1,290"), "{text}");

    // --since as a duration keeps today's rows; as a far-future date it
    // keeps none and the breakdown is empty.
    let out = run(&["run", "list", "--json", "--usage", "--since", "1h"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["total"], 2, "{json}");
    assert_eq!(json["usage"]["default_window"], false);
    assert_eq!(json["usage"]["overall"]["total"], 1290);
    let out = run(&["run", "list", "--json", "--usage", "--since", "2999-01-01"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["total"], 0, "{json}");
    assert_eq!(json["usage"]["overall"]["total"], 0);
    assert_eq!(json["since"], "2999-01-01T00:00:00Z");
    // (review CONSIDER 5/6) --since without --usage still names its bound,
    // in JSON and in the text empty state.
    let out = run(&["run", "list", "--json", "--since", "2999-01-01"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["since"], "2999-01-01T00:00:00Z", "{json}");
    assert!(json.get("usage").is_none(), "{json}");
    let out = run(&["run", "list", "--since", "2999-01-01"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("no run activity since 2999-01-01T00:00:00Z"), "{text}");

    // A bound the verb cannot read is refused by name, not defaulted.
    let out = run(&["run", "list", "--since", "yesterday"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--since") && err.contains("24h") && err.contains("YYYY-MM-DD"), "{err}");
}

/// (#3067) The verb end to end over two machines' records that name the
/// same `localhost` endpoint and model: two rows, each with its machine, in
/// `--json` and in the text MACHINE column; the overall sums both.
#[test]
fn run_list_usage_keys_rows_on_the_executing_machine() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let lab = TempDir::new().unwrap();
    let day = darkmux_flow::day_utc_now();
    let now = darkmux_flow::ts_utc_now();
    let usage = |machine: &str, uid: &str, total: u64| {
        serde_json::json!({
            "ts": now, "action": "telemetry.tokens", "category": "telemetry", "source": "tokens",
            "session_id": format!("s-{machine}"), "execution_id": format!("exec-{machine}"), "handle": "coder",
            "machine_id": machine, "machine_uid": uid,
            "payload": { "call_kind": "turn", "purpose": "work", "requested_model": "phi-4", "endpoint": "http://localhost:1234/v1", "token_source": "provider", "prompt_tokens": total - 1, "completion_tokens": 1, "total_tokens": total }
        })
    };
    let body: String = [usage("laptop", "UID-A", 100), usage("studio", "UID-B", 30)].iter().map(|r| format!("{r}\n")).collect();
    fs::write(flows.path().join(format!("{day}.jsonl")), body).unwrap();
    let run = |args: &[&str]| {
        darkmux_cmd()
            .args(args)
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .env("DARKMUX_LAB_DIR", lab.path())
            .env_remove("DARKMUX_REDIS_URL")
            .output()
            .unwrap()
    };
    let out = run(&["run", "list", "--json", "--usage", "--all"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let groups = json["usage"]["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 2, "{groups:#?}");
    assert_eq!((groups[0]["machine"].as_str(), groups[0]["work"]["total"].as_u64()), (Some("laptop"), Some(100)));
    assert_eq!((groups[1]["machine"].as_str(), groups[1]["work"]["total"].as_u64()), (Some("studio"), Some(30)));
    assert_eq!(json["usage"]["overall"]["total"], 130);
    let out = run(&["run", "list", "--usage", "--all"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("MACHINE"), "{text}");
    assert_eq!(text.matches("http://localhost:1234/v1").count(), 2, "one row per machine: {text}");
}

// ── crawl --dry-run (#1959) ──
//
// Migrated from the retired `darkmux crawl plan` verb (deleted alongside
// the standalone CLI family — see `src/cli.rs`'s Crawl retirement commit).
// The equivalent surface today is `darkmux mission launch crawl
// --dry-run`: it resolves + plans exactly the same way, mints nothing,
// and either prints the human plan table (the default) or writes the
// full plan JSON to `--param plan_out=<path>` when the assertion needs
// structured data. `--param workspace=<spec.json>` replaces the old
// positional manifest arg; the manifest/spec JSON SHAPE is unchanged
// (`SourceSpec`/`EdgeSpec` are wire-compatible with the retired
// `CorpusManifest`'s own fields).

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("running git {args:?} in {}: {e}", dir.display()));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_repo(dir: &std::path::Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "user.name", "test"]);
}

fn commit_all(dir: &std::path::Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}

/// Build the `app` consumer repo: a `.ts` file with two well-separated
/// `catch` blocks (so their windows don't merge into one site — the
/// prefilter is mechanical and must find both), a `package.json` pinning
/// `@org/lib` to `pin_range`, and a `src/uses-lib.ts` that imports it.
fn write_app_repo(dir: &std::path::Path, pin_range: &str) {
    init_repo(dir);
    fs::write(
        dir.join("package.json"),
        serde_json::json!({"name": "app", "dependencies": {"@org/lib": pin_range}}).to_string(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();

    // Two catch sites separated by far more than 2x the built-in rule's
    // window (30 lines each side), so they land as two DISTINCT sites
    // rather than merging into one span.
    let mut lines = vec!["function a() {".to_string(), "  try { risky(); }".to_string(), "  catch (e) { console.error(e); }".to_string(), "}".to_string()];
    for _ in 0..80 {
        lines.push(String::new());
    }
    lines.push("function b() {".to_string());
    lines.push("  try { risky(); }".to_string());
    lines.push("  catch (e) { }".to_string()); // the bare swallow the model would flag
    lines.push("}".to_string());
    fs::write(dir.join("src/x.ts"), lines.join("\n")).unwrap();

    fs::write(
        dir.join("src/uses-lib.ts"),
        "import { thing } from '@org/lib';\nthing();\n",
    )
    .unwrap();

    commit_all(dir, "app: initial");
}

fn write_lib_repo(dir: &std::path::Path, version: &str) {
    init_repo(dir);
    fs::write(
        dir.join("package.json"),
        serde_json::json!({"name": "@org/lib", "version": version, "types": "index.d.ts"}).to_string(),
    )
    .unwrap();
    // A resolvable entry point — #1959 second-round CONSIDER 5 stops
    // emitting an edge unit when `library_surface` is empty, so a stale
    // edge test needs the library to actually have one. `.d.ts` (not
    // `.js`/`.ts`) deliberately: every built-in rule's `exclude` already
    // drops `**/*.d.ts`, so this stays invisible to the site/read rules
    // and doesn't perturb the unit counts those tests assert.
    fs::write(dir.join("index.d.ts"), "export {};\n").unwrap();
    commit_all(dir, "lib: initial");
}

/// (#1959) `SourceSpec`/`EdgeSpec`'s wire shape is unchanged from the
/// retired `CorpusManifest`'s own fields — only the file's ROLE changed
/// (a generic `WorkspaceSpec` any mission can take, not a crawl-only
/// manifest).
fn write_workspace_spec(path: &std::path::Path, root: &std::path::Path, app: &std::path::Path, lib: &std::path::Path) {
    let spec = serde_json::json!({
        "schema_version": "1.0",
        "name": "test-workspace",
        "root": root.to_string_lossy(),
        "sources": [
            {"id": "app", "path": app.to_string_lossy(), "ref": "main"},
            {"id": "lib", "path": lib.to_string_lossy(), "ref": "main"}
        ],
        "edges": [{"consumer": "app", "library": "lib", "package": "@org/lib"}],
        "rules": ["swallowed-error", "doc-contradicts-code", "stale-consumer"]
    });
    fs::write(path, spec.to_string()).unwrap();
}

/// (#2430) A config naming a retired step kind id is refused before anything
/// is minted, and the refusal names the id that replaced it. Not aliased:
/// the same config with the new id launches.
#[test]
fn a_config_naming_a_retired_step_kind_is_refused_naming_the_new_one() {
    let home = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    std::fs::create_dir_all(&config_dir).unwrap();
    let config = |kind: &str| {
        serde_json::json!({
            "id": "retired-kind-test", "name": "retired kind", "schema_version": "4.0",
            "phases": [{"id": "p", "tasks": [{"id": "t", "steps": [{"id": "s", "kind": kind}]}]}]
        })
        .to_string()
    };
    std::fs::write(config_dir.join("retired-kind-test.json"), config("crawl.unit")).unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["mission", "launch", "retired-kind-test", "--dry-run"])
        .output()
        .expect("mission launch runs");
    assert!(!out.status.success(), "a retired kind id must be refused");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("crawl.unit") && stderr.contains("dispatch.unit") && stderr.contains("renamed"),
        "the refusal names the old id and the new one: {stderr}"
    );
    // The upgrade path is explicit: the file to edit, and BOTH replacements.
    assert!(stderr.contains("retired-kind-test.json"), "names the file: {stderr}");
    assert!(
        stderr.contains("rename `crawl.unit` to `dispatch.unit` and `crawl.summary` to `dispatch.summary`"),
        "names both replacements: {stderr}"
    );
    assert!(!home.path().join("missions").exists(), "a refused launch mints nothing");
}

/// (#2312) A config wiring a task to a producer that provides the wrong kind
/// of output is refused by `mission launch` before anything is minted, and
/// `mission config show` reports the same finding.
#[test]
fn a_task_wired_to_a_producer_of_the_wrong_kind_is_refused_before_minting() {
    let home = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(
        config_dir.join("wiring-test.json"),
        serde_json::json!({
            "id": "wiring-test", "name": "wiring", "schema_version": "4.0",
            "phases": [
                {"id": "p1", "tasks": [
                    {"id": "producer", "steps": [{"id": "ps", "kind": "procedural.shell", "config": {"command": "echo hi"}}]}
                ]},
                {"id": "p2", "tasks": [
                    {"id": "consumer", "grow": {"from": "producer", "items": "units", "id": "{{item.id}}",
                        "config": {"plan": "{{from.output}}", "unit": "{{item.id}}"}},
                     "steps": [{"id": "cs", "kind": "dispatch.unit", "config": {}}]}
                ]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let launch = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["mission", "launch", "wiring-test", "--dry-run"])
        .output()
        .expect("mission launch runs");
    assert!(!launch.status.success(), "a mis-wired config must be refused");
    let stderr = String::from_utf8_lossy(&launch.stderr);
    for part in ["consumer", "dispatch.unit", "plan.sites", "producer", "procedural.shell", "text"] {
        assert!(stderr.contains(part), "the refusal names `{part}`: {stderr}");
    }
    assert!(!home.path().join("missions").exists(), "a refused launch mints nothing");

    let show = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["mission", "config", "show", "wiring-test", "--json"])
        .output()
        .expect("mission config show runs");
    let shown = String::from_utf8_lossy(&show.stdout);
    assert!(shown.contains("config validation") && shown.contains("plan.sites"), "show reports the finding: {shown}");
}

/// (#2301) `mission launch crawl --dry-run` on the REAL built-in config.
///
/// The retired launcher's own dry run planned in-process and printed a plan
/// table; the six tests that asserted on that table went with it (their
/// subject — the plan shape — is covered directly by `darkmux-lab`'s
/// `crawl::plan` unit tests, which run the same planner without a
/// subprocess). What a dry run proves NOW is the generic thing: which
/// graph this launch would mint.
fn crawl_dry_run(home: &TempDir, spec_path: &std::path::Path, extra: &[&str]) -> std::process::Output {
    let mut args: Vec<String> = vec![
        "mission".into(),
        "launch".into(),
        "crawl".into(),
        "--dry-run".into(),
        "--param".into(),
        format!("workspace={}", spec_path.display()),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    darkmux_cmd()
        .args(&args)
        .env("DARKMUX_HOME", home.path())
        .output()
        .expect("mission launch crawl --dry-run runs")
}

#[test]
fn crawl_dry_run_prints_the_graph_the_launch_would_mint() {
    let workdir = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    let lib = workdir.path().join("lib");
    write_app_repo(&app, "^1.0.0");
    write_lib_repo(&lib, "1.2.0");
    let spec_path = workdir.path().join("workspace.json");
    write_workspace_spec(&spec_path, workdir.path(), &app, &lib);

    let out = crawl_dry_run(&workdir, &spec_path, &[]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The document IS the crawl now: its three phases and its per-rule
    // tracks are what a dry run shows.
    for want in ["Plan", "Crawl", "Summarize", "crawl.plan", "dispatch.unit", "dispatch.summary"] {
        assert!(stdout.contains(want), "dry run never mentioned `{want}`:\n{stdout}");
    }
    // (#2302) The create-mods phase ships OFF, so it is PRUNED at mint and
    // the default graph ends at Summarize — never drawn gray.
    assert!(
        !stdout.contains("Create mods"),
        "the create-mod task is `enabled: false`, so its phase is pruned:\n{stdout}"
    );
    assert!(
        stdout.trim_end().ends_with("[dispatch.summary]"),
        "and the default graph still ENDS at the summary, whose output is the close payload:\n{stdout}"
    );
    // Nothing was minted, and nothing was planned.
    assert!(!workdir.path().join("missions").exists(), "a dry run mints nothing");
}

/// (#2302) The same document with the create-mod task turned ON — a
/// user-tier copy of `crawl.json`, which is exactly how an operator enables
/// it — shows the template in the graph it would mint.
#[test]
fn crawl_dry_run_shows_the_create_mod_template_when_a_user_tier_copy_enables_it() {
    let workdir = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    let lib = workdir.path().join("lib");
    write_app_repo(&app, "^1.0.0");
    write_lib_repo(&lib, "1.2.0");
    let spec_path = workdir.path().join("workspace.json");
    write_workspace_spec(&spec_path, workdir.path(), &app, &lib);

    // The built-in document, copied to the user tier with ONE field flipped.
    let mut doc: serde_json::Value = serde_json::from_str(include_str!(
        "../templates/builtin/mission-configs/crawl.json"
    ))
    .expect("the built-in crawl config parses");
    let phases = doc["phases"].as_array_mut().unwrap();
    let create_mods = phases.last_mut().expect("the create-mods phase");
    assert_eq!(create_mods["id"], serde_json::json!("create-mods"));
    create_mods["tasks"][0]["enabled"] = serde_json::json!(true);
    let config_dir = workdir.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("crawl.json"), doc.to_string()).unwrap();

    let out = crawl_dry_run(&workdir, &spec_path, &[]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Create mods"), "the enabled phase is in the graph:\n{stdout}");
    assert!(stdout.contains("dispatch.internal"), "and its step is a coder dispatch:\n{stdout}");
}

#[test]
fn crawl_dry_run_prunes_the_rules_the_launch_did_not_select() {
    let workdir = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    let lib = workdir.path().join("lib");
    write_app_repo(&app, "^1.0.0");
    write_lib_repo(&lib, "1.2.0");
    let spec_path = workdir.path().join("workspace.json");
    write_workspace_spec(&spec_path, workdir.path(), &app, &lib);

    let all = crawl_dry_run(&workdir, &spec_path, &[]);
    let one = crawl_dry_run(&workdir, &spec_path, &["--param", "rules=swallowed-error"]);
    assert!(one.status.success(), "stderr: {}", String::from_utf8_lossy(&one.stderr));
    let all_out = String::from_utf8_lossy(&all.stdout).to_string();
    let one_out = String::from_utf8_lossy(&one.stdout).to_string();

    assert!(all_out.contains("unnamed-predicate"), "the full graph has every rule:\n{all_out}");
    assert!(one_out.contains("swallowed-error"), "the selected rule survives:\n{one_out}");
    assert!(
        !one_out.contains("unnamed-predicate"),
        "a deselected rule is PRUNED, never drawn gray:\n{one_out}"
    );
    // Mutation guard: if the selection stopped pruning, these would match.
    assert_ne!(all_out, one_out, "`--param rules=` must change the minted graph");
}

/// (#3631) A `rules=` name the document declares no task for is refused at
/// preflight, naming the input, the unknown value and the closest declared
/// rule. Before this, the name pruned every rule task silently and the dry
/// run exited 0 with nothing planned.
#[test]
fn crawl_dry_run_refuses_a_rule_the_document_does_not_declare() {
    let workdir = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    let lib = workdir.path().join("lib");
    write_app_repo(&app, "^1.0.0");
    write_lib_repo(&lib, "1.2.0");
    let spec_path = workdir.path().join("workspace.json");
    write_workspace_spec(&spec_path, workdir.path(), &app, &lib);

    let out = crawl_dry_run(&workdir, &spec_path, &["--param", "rules=swallowed-eror"]);
    assert!(!out.status.success(), "an unknown rule must refuse the dry run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`rules`"), "the refusal names the input:\n{stderr}");
    assert!(stderr.contains("`swallowed-eror`"), "and the unknown value:\n{stderr}");
    assert!(stderr.contains("`swallowed-error`"), "and the closest declared rule:\n{stderr}");
    assert!(!workdir.path().join("missions").exists(), "a refused dry run mints nothing");
}

/// The review document's own launch, as the ACP panel synthesizes it.
fn review_launch_with_rules(home: &TempDir, workdir: &TempDir, rules: &str, dry_run: bool) -> std::process::Output {
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-unknown-rule",
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, "").unwrap();
    let mut args = vec![
        "mission".to_string(),
        "launch".to_string(),
        "review".to_string(),
        "--param".to_string(),
        format!("workspace={}", spec_path.display()),
        "--param".to_string(),
        format!("diff_file={}", diff_path.display()),
        "--param".to_string(),
        format!("rules={rules}"),
    ];
    if dry_run {
        args.push("--dry-run".to_string());
    }
    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", home.path().join("flows"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/false")
        .env("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9")
        .args(&args)
        .output()
        .expect("mission launch review runs")
}

#[test]
fn review_dry_run_refuses_an_unknown_rule_naming_the_closest_one() {
    let home = TempDir::new().unwrap();
    let workdir = TempDir::new().unwrap();
    let out = review_launch_with_rules(&home, &workdir, "test-gap,no-such-rule", true);
    assert!(!out.status.success(), "an unknown rule must refuse the dry run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`rules`") && stderr.contains("`no-such-rule`"), "{stderr}");
    assert!(stderr.contains("the closest is `"), "the refusal suggests a declared rule:\n{stderr}");
    assert!(!stderr.contains("`test-gap` is"), "a declared rule beside it is not refused:\n{stderr}");
    assert_nothing_minted(&home);
}

/// The real launch is refused at the same preflight, before anything mints.
#[test]
fn review_real_launch_refuses_an_unknown_rule_before_any_mint() {
    let home = TempDir::new().unwrap();
    let workdir = TempDir::new().unwrap();
    let out = review_launch_with_rules(&home, &workdir, "test-gapp", false);
    assert!(!out.status.success(), "an unknown rule must refuse the real launch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("`test-gapp`") && stderr.contains("`test-gap`"), "{stderr}");
    assert_nothing_minted(&home);
}

/// Every declared rule, and the explicitly empty selection (the operator's
/// own no-op), still pass the preflight.
#[test]
fn review_dry_run_accepts_declared_rules_and_an_empty_selection() {
    for rules in ["swallowed-error,test-gap", ""] {
        let home = TempDir::new().unwrap();
        let workdir = TempDir::new().unwrap();
        let out = review_launch_with_rules(&home, &workdir, rules, true);
        assert!(out.status.success(), "rules={rules:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// (#2310 P4c-2 item 4 — proven structurally) A SYNTHETIC config (not
/// `review`, not any name the launcher's source recognizes) proves the
/// `"ignored": true` input-declaration flag is honored by ANY config, not
/// detected by matching `config.id`. Both legs: an ignored input supplied
/// warns naming the input and reason; a LIVE (non-ignored) input supplied
/// never warns, even on the same launch.
#[test]
fn an_ignored_input_flag_warns_on_any_config_never_by_id() {
    let home = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("synthetic-ignored-test.json"),
        serde_json::json!({
            "id": "synthetic-ignored-test",
            "name": "Synthetic ignored-input test",
            "schema_version": "3.4",
            "inputs": [
                {"name": "legacy_flag", "required": false, "ignored": true, "ignored_reason": "kept for CLI parity only, never read"},
                {"name": "live_flag", "required": false}
            ],
            // (#2386 MF1) `live_flag` must be genuinely LIVE — referenced by
            // a step — or `check_supplied_inert_inputs` refuses a launch
            // that supplies it, which is exactly the behavior this test's
            // OTHER half (`with_ignored`) exists to prove is now wired up.
            // An empty `phases: []` predates that refusal and made this
            // test's own `live_flag` inert by construction.
            "phases": [{"id": "p", "tasks": [{
                "id": "t",
                "steps": [{"id": "t-step", "kind": "procedural.noop", "config": {"output": "{{live_flag}}"}}]
            }]}]
        })
        .to_string(),
    )
    .unwrap();

    let with_ignored = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args([
            "mission",
            "launch",
            "synthetic-ignored-test",
            "--dry-run",
            "--param",
            "legacy_flag=anything",
        ])
        .output()
        .expect("mission launch synthetic-ignored-test --dry-run runs");
    assert!(with_ignored.status.success(), "stderr: {}", String::from_utf8_lossy(&with_ignored.stderr));
    let stderr = String::from_utf8_lossy(&with_ignored.stderr);
    assert!(
        stderr.contains("legacy_flag") && stderr.contains("ignored") && stderr.contains("never read"),
        "an ignored input supplied must warn, naming the input and its reason: {stderr}"
    );

    let with_live = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args([
            "mission",
            "launch",
            "synthetic-ignored-test",
            "--dry-run",
            "--param",
            "live_flag=anything",
        ])
        .output()
        .expect("mission launch synthetic-ignored-test --dry-run runs");
    assert!(with_live.status.success(), "stderr: {}", String::from_utf8_lossy(&with_live.stderr));
    let live_stderr = String::from_utf8_lossy(&with_live.stderr);
    assert!(
        !live_stderr.contains("ignored"),
        "a LIVE (non-ignored) input must never warn: {live_stderr}"
    );
}

// ─── (#2310 P4c-2 review MUST FIX) placeholder typos refused before
// minting, on both --dry-run and a real (stubbed) launch ─────────────────

/// No `missions/` dir at all, OR one with zero entries — either is "nothing
/// minted".
fn assert_nothing_minted(home: &TempDir) {
    let missions = home.path().join("missions");
    if !missions.exists() {
        return;
    }
    let entries: Vec<_> = fs::read_dir(&missions).unwrap().filter_map(|e| e.ok()).collect();
    assert!(entries.is_empty(), "expected nothing minted, found: {entries:?}");
}

fn write_synthetic_static_typo_config(home: &TempDir) {
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("synthetic-static-typo.json"),
        serde_json::json!({
            "id": "synthetic-static-typo",
            "name": "Synthetic static-typo test",
            "schema_version": "3.4",
            "inputs": [{"name": "workspace", "required": true}],
            "phases": [{"id": "p", "tasks": [{
                "id": "t",
                "steps": [{"id": "t-step", "kind": "procedural.noop", "config": {"output": "{{workspac}}"}}]
            }]}]
        })
        .to_string(),
    )
    .unwrap();
}

fn write_synthetic_grow_typo_config(home: &TempDir) {
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("synthetic-grow-typo.json"),
        serde_json::json!({
            "id": "synthetic-grow-typo",
            "name": "Synthetic grow-typo test",
            "schema_version": "3.4",
            "inputs": [{"name": "workspace", "required": true}, {"name": "intent_file", "required": false}],
            "phases": [
                {"id": "produce", "tasks": [{
                    "id": "producer",
                    "steps": [{"id": "producer-step", "kind": "procedural.noop", "config": {}}]
                }]},
                {"id": "consume", "tasks": [{
                    "id": "consumer",
                    "depends_on": ["producer"],
                    "grow": {"from": "producer", "items": "units", "id": "{{item.id}}",
                             "config": {"output": "{{intent_fle}}"}},
                    "steps": [{"id": "consumer-step", "kind": "procedural.noop", "config": {}}]
                }]}
            ]
        })
        .to_string(),
    )
    .unwrap();
}

/// A STATIC step's typo, `--dry-run`. Before the MUST FIX, `--dry-run`
/// never called `interpret` at all and exited 0 regardless.
#[test]
fn a_static_placeholder_typo_is_refused_on_dry_run() {
    let home = TempDir::new().unwrap();
    write_synthetic_static_typo_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args([
            "mission",
            "launch",
            "synthetic-static-typo",
            "--dry-run",
            "--param",
            "workspace=/tmp/ws.json",
        ])
        .output()
        .expect("mission launch synthetic-static-typo --dry-run runs");
    assert!(!out.status.success(), "a typo'd placeholder must refuse the dry run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("workspac") && stderr.contains("t-step"), "{stderr}");
    assert_nothing_minted(&home);
}

/// The SAME static typo, a REAL launch (stubbed before dispatch — the
/// config dispatches nothing regardless, `procedural.noop`). Before the
/// MUST FIX, `interpret` refused this, but only AFTER the mission
/// directory (mission.json, phase records) was already written.
#[test]
fn a_static_placeholder_typo_is_refused_before_any_mint_on_a_real_launch() {
    let home = TempDir::new().unwrap();
    write_synthetic_static_typo_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "synthetic-static-typo", "--param", "workspace=/tmp/ws.json"])
        .output()
        .expect("mission launch synthetic-static-typo runs");
    assert!(!out.status.success(), "a typo'd placeholder must refuse the real launch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("workspac") && stderr.contains("t-step"), "{stderr}");
    assert_nothing_minted(&home);
}

/// A `grow.config` typo, `--dry-run`.
#[test]
fn a_grow_config_placeholder_typo_is_refused_on_dry_run() {
    let home = TempDir::new().unwrap();
    write_synthetic_grow_typo_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args([
            "mission",
            "launch",
            "synthetic-grow-typo",
            "--dry-run",
            "--param",
            "workspace=/tmp/ws.json",
        ])
        .output()
        .expect("mission launch synthetic-grow-typo --dry-run runs");
    assert!(!out.status.success(), "a typo'd grow.config placeholder must refuse the dry run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("intent_fle") && stderr.contains("grow.config"), "{stderr}");
    assert_nothing_minted(&home);
}

/// The SAME `grow.config` typo, a REAL launch. Before the MUST FIX, this
/// typo was refused only AFTER the ENTIRE `produce` phase had already run
/// for real (a real `producer-step` dispatch), at the `consume` phase's
/// growth boundary — abandoning a mission that had already done real work.
#[test]
fn a_grow_config_placeholder_typo_is_refused_before_any_mint_on_a_real_launch() {
    let home = TempDir::new().unwrap();
    write_synthetic_grow_typo_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "synthetic-grow-typo", "--param", "workspace=/tmp/ws.json"])
        .output()
        .expect("mission launch synthetic-grow-typo runs");
    assert!(!out.status.success(), "a typo'd grow.config placeholder must refuse the real launch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("intent_fle") && stderr.contains("grow.config"), "{stderr}");
    assert_nothing_minted(&home);
}

/// (#2310 P4c-2 review round 2, item a) An EMBEDDED placeholder naming a
/// DECLARED but UNCOLLECTED OPTIONAL input — `"label": "run-{{tag}}"` where
/// `tag` is optional and the operator never set it. `interpret`'s own
/// `substitute_step_config` already refuses this (round-1's item 2), but
/// only from `interpret`, which runs AFTER `--dry-run`'s short-circuit and
/// AFTER minting — the exact "caught too late" shape the MUST FIX closed
/// for an undeclared name. This config declares `tag` and never sets it.
fn write_synthetic_embedded_optional_config(home: &TempDir) {
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("synthetic-embedded-optional.json"),
        serde_json::json!({
            "id": "synthetic-embedded-optional",
            "name": "Synthetic embedded-optional test",
            "schema_version": "3.4",
            "inputs": [
                {"name": "workspace", "required": true},
                {"name": "tag", "required": false}
            ],
            "phases": [{"id": "p", "tasks": [{
                "id": "t",
                "steps": [{"id": "t-step", "kind": "procedural.noop",
                           "config": {"output": "{{workspace}} run-{{tag}}"}}]
            }]}]
        })
        .to_string(),
    )
    .unwrap();
}

/// `--dry-run`. Before this fix: `--dry-run` never called `interpret` at
/// all, so an embedded reference to an unset optional input exited 0,
/// silent — the same gap `--dry-run` had for an undeclared name before the
/// MUST FIX.
#[test]
fn an_embedded_placeholder_naming_an_unset_optional_input_is_refused_on_dry_run() {
    let home = TempDir::new().unwrap();
    write_synthetic_embedded_optional_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args([
            "mission",
            "launch",
            "synthetic-embedded-optional",
            "--dry-run",
            "--param",
            "workspace=/tmp/ws.json",
        ])
        .output()
        .expect("mission launch synthetic-embedded-optional --dry-run runs");
    assert!(!out.status.success(), "an embedded reference to an unset optional input must refuse the dry run");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("tag") && stderr.contains("t-step"), "{stderr}");
    assert_nothing_minted(&home);
}

/// The SAME config, a REAL launch. Before this fix: `interpret` refused
/// this — but only AFTER the mission directory (mission.json, phase
/// records) was already minted, exactly the shape the MUST FIX closed for
/// an undeclared name.
#[test]
fn an_embedded_placeholder_naming_an_unset_optional_input_is_refused_before_any_mint_on_a_real_launch() {
    let home = TempDir::new().unwrap();
    write_synthetic_embedded_optional_config(&home);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "synthetic-embedded-optional", "--param", "workspace=/tmp/ws.json"])
        .output()
        .expect("mission launch synthetic-embedded-optional runs");
    assert!(!out.status.success(), "an embedded reference to an unset optional input must refuse the real launch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("tag") && stderr.contains("t-step"), "{stderr}");
    assert_nothing_minted(&home);
}

/// (#2310 P4c-2 item 0 — the P4c-1 BLOCKER, proven) A REAL (non-dry-run)
/// `review` launch — stubbed before dispatch via `DARKMUX_LMS_BIN=/usr/
/// bin/true`, so this proves MINTING, not model behavior — must leave no
/// literal `{{` in ANY minted step's config, in both the statically
/// declared `plan-<rule>-step`s (`{{workspace}}`/`{{diff_file}}`) and the
/// GROWN `unit-<rule>-step`s (`{{intent_file}}`, wired into `grow.config`
/// by this same packet). Before this packet, `crawl_plan_step_overrides`
/// only ever substituted `{{workspace}}`, and only for `kind ==
/// "crawl.plan"` — `review.json`'s `plan.sites` steps got NO
/// substitution on a real launch, so this is the fix's own regression
/// test, not incidental coverage.
#[test]
fn review_real_launch_leaves_no_literal_braces_in_any_minted_step_config() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    // A real `git diff` between the empty tree and the fully-populated
    // `write_app_repo` state — the tree materializes at HEAD (the "after"
    // state), and the diff's added lines are exactly that content, so
    // `DiffSource`'s tree-agreement check passes and the bare
    // `catch (e) { }` in `src/x.ts` is a genuine `swallowed-error` hit.
    let empty_tree = std::process::Command::new("git")
        .current_dir(&app)
        .args(["hash-object", "-t", "tree", "/dev/null"])
        .output()
        .unwrap();
    let empty_tree_sha = String::from_utf8_lossy(&empty_tree.stdout).trim().to_string();
    let diff_out = std::process::Command::new("git")
        .current_dir(&app)
        .args(["diff", &empty_tree_sha, "HEAD"])
        .output()
        .unwrap();
    assert!(diff_out.status.success(), "{}", String::from_utf8_lossy(&diff_out.stderr));
    let diff_text = String::from_utf8_lossy(&diff_out.stdout).to_string();
    assert!(
        diff_text.contains("catch (e) { }"),
        "the fixture's bare (swallowed) catch must appear in the diff: {diff_text}"
    );

    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-real-launch",
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, &diff_text).unwrap();
    let intent_path = workdir.path().join("intent.md");
    fs::write(&intent_path, "Fix the swallowed catch in src/x.ts.").unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--param",
            "rules=swallowed-error",
            "--param",
            &format!("intent_file={}", intent_path.display()),
        ])
        .output()
        .expect("mission launch review runs");
    let combined =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    let mission_dir = one_mission_dir(&home);
    let steps_dir = mission_dir.join("steps");
    assert!(steps_dir.exists(), "no steps/ dir was written:\n{combined}");

    let mut all_configs: Vec<(String, serde_json::Value)> = Vec::new();
    let mut saw_plan_step = false;
    let mut saw_grown_unit_step = false;
    for phase_entry in fs::read_dir(&steps_dir).unwrap() {
        let phase_dir = phase_entry.unwrap().path();
        if !phase_dir.is_dir() {
            continue;
        }
        for step_entry in fs::read_dir(&phase_dir).unwrap() {
            let path = step_entry.unwrap().path();
            let step: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            // Keyed on `kind`, not `id` — the id carries the composed real
            // PHASE id as its prefix (`substitute_id`), not the document's
            // bare `plan-`/`unit-` prefix.
            if step["kind"] == serde_json::json!("plan.sites") {
                saw_plan_step = true;
                assert_eq!(
                    step["config"]["workspace"],
                    serde_json::json!(spec_path.to_string_lossy()),
                    "the plan step's `{{{{workspace}}}}` must resolve to the real path: {step}"
                );
                assert_eq!(
                    step["config"]["diff_file"],
                    serde_json::json!(diff_path.to_string_lossy()),
                    "the plan step's `{{{{diff_file}}}}` must resolve to the real path: {step}"
                );
                assert!(
                    step["config"].get("head_sha").is_none(),
                    "an unset optional input's placeholder key must be OMITTED, not an empty string: {step}"
                );
            }
            if step["kind"] == serde_json::json!("dispatch.unit") && step["config"].get("grown_from").is_some() {
                saw_grown_unit_step = true;
                assert_eq!(
                    step["config"]["intent_file"],
                    serde_json::json!(intent_path.to_string_lossy()),
                    "a GROWN unit step's `{{{{intent_file}}}}` must resolve too, not just static tasks: {step}"
                );
            }
            all_configs.push((path.to_string_lossy().to_string(), step["config"].clone()));
        }
    }
    assert!(saw_plan_step, "no `plan-*` step was minted:\n{combined}");
    assert!(
        saw_grown_unit_step,
        "the fixture's bare catch must have grown at least one `unit-swallowed-error-*` step:\n{combined}"
    );

    let mut braces: Vec<String> = Vec::new();
    for (path, config) in &all_configs {
        darkmux_crew::mission_config::find_unsubstituted_braces(config, path, &mut braces);
    }
    assert!(braces.is_empty(), "literal `{{{{` survived minting:\n{}", braces.join("\n"));
}

/// (#2310 P4c-2b self-QA) A REAL (non-dry-run) `review` launch — stubbed
/// before dispatch via `DARKMUX_LMS_BIN=/usr/bin/true`, same discipline the
/// sibling brace test above uses — proving the `deliver` phase this packet
/// adds actually MINTS and RUNS to completion end to end through the real
/// CLI, and that the `--param emit=<path>` this packet wires reaches
/// `deliver.github_review`'s config and gets a real file written to it. A
/// stub dispatch produces no real findings AND makes the grown unit step
/// end `Error` (`/usr/bin/true`'s trivial reply isn't the JSON envelope
/// the runtime expects), so the payload's own `mode` is `"degraded"`
/// (#2310 P4c-2b PR #2357 review MUST FIX D) — this test is about the
/// WIRING (the phase existing, running, and writing its file) and about
/// the mode being HONEST about the error, not about model behavior;
/// `crates/darkmux-lab/src/crawl/plan.rs`'s own
/// `review_fixture_plans_every_rule_and_delivers_one_comment_per_form`
/// unit test is what proves the full RENDER with real (stubbed) records.
#[test]
fn review_real_launch_runs_the_deliver_phase_and_writes_the_emit_file() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    let empty_tree = std::process::Command::new("git")
        .current_dir(&app)
        .args(["hash-object", "-t", "tree", "/dev/null"])
        .output()
        .unwrap();
    let empty_tree_sha = String::from_utf8_lossy(&empty_tree.stdout).trim().to_string();
    let diff_out = std::process::Command::new("git")
        .current_dir(&app)
        .args(["diff", &empty_tree_sha, "HEAD"])
        .output()
        .unwrap();
    assert!(diff_out.status.success(), "{}", String::from_utf8_lossy(&diff_out.stderr));
    let diff_text = String::from_utf8_lossy(&diff_out.stdout).to_string();

    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-deliver-launch",
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, &diff_text).unwrap();
    let emit_path = workdir.path().join("review-payload.json");

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--param",
            "rules=swallowed-error",
            "--param",
            &format!("emit={}", emit_path.display()),
            "--param",
            "attribution=darkmux review self-QA proof",
        ])
        .output()
        .expect("mission launch review runs");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    let mission_dir = one_mission_dir(&home);
    let steps_dir = mission_dir.join("steps");
    assert!(steps_dir.exists(), "no steps/ dir was written:\n{combined}");

    let mut saw_gather_step = false;
    let mut saw_deliver_step = false;
    for phase_entry in fs::read_dir(&steps_dir).unwrap() {
        let phase_dir = phase_entry.unwrap().path();
        if !phase_dir.is_dir() {
            continue;
        }
        for step_entry in fs::read_dir(&phase_dir).unwrap() {
            let path = step_entry.unwrap().path();
            let step: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            if step["kind"] == serde_json::json!("records.gather") {
                saw_gather_step = true;
                assert_eq!(
                    step["status"], serde_json::json!("complete"),
                    "records.gather must have run to completion: {step}"
                );
            }
            if step["kind"] == serde_json::json!("deliver.github_review") {
                saw_deliver_step = true;
                assert_eq!(
                    step["status"], serde_json::json!("complete"),
                    "deliver.github_review must have run to completion: {step}"
                );
                assert_eq!(
                    step["config"]["emit"],
                    serde_json::json!(emit_path.to_string_lossy()),
                    "the deliver step's `{{{{emit}}}}` must resolve to the real path: {step}"
                );
                assert_eq!(
                    step["config"]["attribution"],
                    serde_json::json!("darkmux review self-QA proof"),
                    "the deliver step's `{{{{attribution}}}}` must resolve too: {step}"
                );
            }
        }
    }
    assert!(saw_gather_step, "no `records.gather` step was minted or run:\n{combined}");
    assert!(saw_deliver_step, "no `deliver.github_review` step was minted or run:\n{combined}");

    assert!(emit_path.exists(), "deliver.github_review must have written its emit file:\n{combined}");
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&emit_path).unwrap()).expect("the emit file is valid DeliverOutcome JSON");
    // (#2310 P4c-2b PR #2357 review MUST FIX D, fixed here per the
    // review's own instruction: "fix the CLI test that accepts noop ||
    // review to assert the exact mode per scenario") `DARKMUX_LMS_BIN=
    // /usr/bin/true` stubs the unit's dispatch to a trivial, non-JSON
    // reply, so the grown `unit-swallowed-error` step ends `Error` — a
    // run with zero findings AND a real error is `"degraded"`, never the
    // `"noop"` a clean run gets. The scope line names the errored unit.
    assert_eq!(payload["mode"], serde_json::json!("degraded"), "{payload}");
    let body = payload["review"]["body"].as_str().unwrap();
    assert!(body.contains("Did not finish:") && body.contains("unit-swallowed-error"), "{payload}");

    // (#2310 fix-loop C2 / C2-4) `review.json` declares
    // `outcome_from: "deliver"`, which is what gives the
    // exit-1-on-delivery-failure rule a production subscriber (the rule is
    // scoped to an EXPLICIT declaration, never the positional guess).
    // THIS run is the other side of that pair: the units errored, so the
    // run is `Degraded` — but the DELIVERY itself succeeded, and a
    // partially-constrained run that still shipped its review exits 0.
    // (`review_real_launch_exits_non_zero_when_the_deliver_step_errors`
    // is the failing half.)
    assert_eq!(out.status.code(), Some(0), "{combined}");
    let close = flow_actions(&flows)
        .into_iter()
        .find(|r| r["action"] == serde_json::json!("mission.close"))
        .expect("a mission close record");
    // (#2310 fix-loop E2) The close payload IS the delivery's verdict. The
    // deliver step's output is a `{mode, summary, emit}` object — declaring
    // `outcome_from: "deliver"` and then emitting a bare PATH promoted
    // nothing, so a run whose whole purpose is to deliver a review closed
    // with a null payload and the verdict was reachable only by opening the
    // emit file. Pinned here because this is the seam where the kind's
    // output contract meets `outcome_from`.
    assert_eq!(
        close["payload"]["mode"],
        serde_json::json!("degraded"),
        "the run's verdict is promoted into the close payload: {close}"
    );
    assert_eq!(
        close["payload"]["emit"],
        serde_json::json!(emit_path.to_string_lossy()),
        "and the emit destination is still carried, as a field: {close}"
    );
    assert!(
        close["payload"]["summary"].as_str().unwrap_or_default().contains("rules reviewed"),
        "the scope line rides it too: {close}"
    );
    let deliver_output = probe_steps(&mission_dir)
        .into_iter()
        .find(|(id, _)| id.contains("deliver") && !id.contains("gather"))
        .map(|(_, (_, output))| output)
        .expect("a deliver step");
    let deliver_output: serde_json::Value =
        serde_json::from_str(&deliver_output).expect("the deliver step's output is a promotable JSON object");
    assert_eq!(
        deliver_output["emit"],
        serde_json::json!(emit_path.to_string_lossy()),
        "the deliver step's output names its emit destination"
    );
}

/// (#2310 fix-loop C2 / C2-4) The other half of declaring `outcome_from`:
/// when the DELIVERING task itself errors, the run exits non-zero even
/// though earlier steps completed. An `emit` path under a directory that
/// does not exist makes `deliver.github_review`'s own write fail, which is
/// the narrowest way to fail exactly that step.
#[test]
fn review_real_launch_exits_non_zero_when_the_deliver_step_errors() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let missing_source = workdir.path().join("does-not-exist");
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-deliver-error",
            "sources": [{"id": "app", "path": missing_source.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(
        &diff_path,
        "diff --git a/src/x.ts b/src/x.ts\n--- a/src/x.ts\n+++ b/src/x.ts\n@@ -1,2 +1,3 @@\n function f() {\n+  g();\n }\n",
    )
    .unwrap();
    // Under a directory that was never created — `fs::write` fails.
    let emit_path = workdir.path().join("no-such-dir").join("review-payload.json");

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--param",
            "rules=swallowed-error",
            "--param",
            &format!("emit={}", emit_path.display()),
        ])
        .output()
        .expect("mission launch review runs");
    let combined =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    assert!(!emit_path.exists(), "precondition: the emit write must have failed\n{combined}");
    let mission_dir = one_mission_dir(&home);
    let steps = probe_steps(&mission_dir);
    let deliver = steps
        .iter()
        .find(|(id, _)| id.ends_with("deliver-step-2") || id.contains("deliver-github"))
        .map(|(id, v)| (id.clone(), v.clone()));
    assert!(
        steps.values().any(|(status, _)| status == "error"),
        "the deliver step must end Error: {steps:#?}\n{combined}"
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "a failed DELIVERY must not exit 0 — deliver step: {deliver:?}\n{combined}"
    );
}

/// (#2310 P4c-2b PR #2357 review MUST FIX C, the reviewer's own live
/// probe reproduced) A `workspace` naming a source path that does not
/// exist makes the `plan-swallowed-error` STEP itself end `Error` (the
/// materialize fails before any hunk is ever read) — before this fix,
/// `src/mission_launch.rs::grow_phase` `bail!`ed the WHOLE launch the
/// moment `unit-swallowed-error`'s grow tried to read that errored plan
/// step's output, so `summarize`/`create-mods`/`deliver` never even
/// minted and no `emit` file was ever written: "an errored run renders
/// nothing", the exact defect DESIGN.md's own retirement finding names.
/// After the fix: `unit-swallowed-error` grows ZERO copies (not an
/// abort), the phase loop continues, and `deliver` — `run_on:
/// ["complete","error"]`, no `depends_on` at all (naming a grow TEMPLATE
/// in `depends_on` is refused at validation) — runs regardless, off
/// phase-ordering alone (the same mechanism `crawl.json`'s `summarize`
/// phase already relies on). Its scope line names the failed rule via
/// `not_attempted`, and `mode` is `"degraded"` (MUST FIX D) since the
/// plan step itself errored.
#[test]
fn review_real_launch_survives_a_plan_phase_error_and_still_delivers() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // Deliberately a path that does not exist — `workspace_spec::
    // materialize` fails on it, so `plan-swallowed-error-step` (a STATIC,
    // always-minted task — not a grow template) ends `Error`.
    let missing_source = workdir.path().join("does-not-exist");
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-plan-error-launch",
            "sources": [{"id": "app", "path": missing_source.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    // A diff naming the same (nonexistent) source — `plan.sites` reads
    // `diff_file` before it ever needs the tree, but `materialize` runs
    // first and is what actually fails.
    let diff_path = workdir.path().join("d.diff");
    fs::write(
        &diff_path,
        "diff --git a/src/x.ts b/src/x.ts\n--- a/src/x.ts\n+++ b/src/x.ts\n@@ -1,2 +1,3 @@\n function f() {\n+  g();\n }\n",
    )
    .unwrap();
    let emit_path = workdir.path().join("review-payload.json");

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--param",
            "rules=swallowed-error",
            "--param",
            &format!("emit={}", emit_path.display()),
        ])
        .output()
        .expect("mission launch review runs");
    let combined = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    // MUST FIX C's own claim: the launch does NOT abort — `deliver` still
    // mints and runs, and the emit file still exists.
    assert!(
        emit_path.exists(),
        "the deliver phase must still run and write its emit file even though the plan step errored:\n{combined}"
    );
    let payload: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&emit_path).unwrap()).expect("the emit file is valid DeliverOutcome JSON");
    assert_eq!(payload["mode"], serde_json::json!("degraded"), "{payload}");
    let body = payload["review"]["body"].as_str().unwrap();
    assert!(
        body.contains("Not attempted:") && body.contains("swallowed-error"),
        "the scope line must name the rule whose plan step failed: {payload}"
    );

    // (#2310 P4c-2b PR #2357 round-2 review item 3) The `review` phase
    // owns `unit-swallowed-error`'s grow template, whose producer
    // (`plan-swallowed-error`) errored — the phase must close `Abandoned`,
    // never `Complete` ("nothing failed" would be a lie here), and the
    // `mission.grow` record for that template must carry the DISTINCT
    // `producer_errored` reason, never the legit-zero `grew_nothing`.
    let mission_dir = one_mission_dir(&home);
    let mission_id = mission_dir.file_name().unwrap().to_string_lossy().to_string();
    let review_phase = phase_record(&mission_dir, &format!("{mission_id}-review"));
    assert_eq!(
        review_phase["status"],
        serde_json::json!("abandoned"),
        "a phase whose grow producer errored must close Abandoned, not Complete: {review_phase}"
    );

    let grow_records: Vec<serde_json::Value> = flow_actions(&flows)
        .into_iter()
        .filter(|r| r["action"] == serde_json::json!("mission.grow") && r["payload"]["task_template"] == serde_json::json!("unit-swallowed-error"))
        .collect();
    assert!(!grow_records.is_empty(), "no mission.grow record for unit-swallowed-error's template");
    assert!(
        grow_records.iter().any(|r| r["payload"]["reason"] == serde_json::json!("producer_errored")
            && r["payload"]["producer_step"].as_str().is_some_and(|s| s.contains("plan-swallowed-error"))),
        "expected a producer_errored mission.grow record naming the plan step: {grow_records:?}"
    );
    // (#2310 swarm F / S2-2) `producer_status` is the STABLE lowercase
    // `NodeStatus` vocabulary — the same strings a persisted `Step.status`
    // carries — never a `Debug` rendering (`"Error"`), and `source` is the
    // producing STEP's id, never an absolute host path on the fleet stream.
    let errored_grow = grow_records
        .iter()
        .find(|r| r["payload"]["reason"] == serde_json::json!("producer_errored"))
        .expect("a producer_errored mission.grow record");
    let status = errored_grow["payload"]["producer_status"].as_str().unwrap_or("");
    assert!(
        matches!(status, "error" | "abandoned"),
        "producer_status must be the stable lowercase NodeStatus string, got {status:?}: {errored_grow}"
    );
    let source = errored_grow["payload"]["source"].as_str().unwrap_or("");
    assert_eq!(
        source,
        errored_grow["payload"]["producer_step"].as_str().unwrap_or(""),
        "`source` names the producing step, the same id `producer_step` carries: {errored_grow}"
    );
    assert!(
        !source.is_empty() && !source.starts_with('/'),
        "`mission.grow.source` must never be an absolute host path (lab/fleet boundary): {errored_grow}"
    );
}

#[test]
fn a_real_crawl_plan_step_grows_one_task_per_planned_unit() {
    // (#2301) The whole plan→grow seam end to end through the CLI, with a
    // REAL `crawl.plan` step over a real git fixture and a
    // `procedural.noop` standing in for the unit dispatch (no model, no
    // container — the live crawl is the operator's own proof).
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let app = home.path().join("app");
    write_app_repo(&app, "^1.0.0");

    let spec_path = home.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "grow-e2e",
            "root": home.path().join("ws").to_string_lossy(),
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("crawl-e2e.json"),
        serde_json::json!({
            "id": "crawl-e2e",
            "name": "Crawl E2E",
            "schema_version": "3.2",
            "inputs": [
                {"name": "workspace", "required": true},
                {"name": "no_fetch", "required": false}
            ],
            "phases": [
                {"id": "plan", "tasks": [{
                    "id": "plan-swallowed-error",
                    "steps": [{"id": "plan-swallowed-error-step", "kind": "crawl.plan",
                               "config": {"rule": "swallowed-error", "workspace": "{{workspace}}", "no_fetch": "{{no_fetch}}"}}]
                }]},
                {"id": "units", "tasks": [{
                    "id": "unit",
                    "depends_on": ["plan-swallowed-error"],
                    "grow": {"from": "plan-swallowed-error", "items": "units", "id": "{{item.id}}",
                             "config": {"output": "{{from.output}} {{item.id}}"}},
                    "steps": [{"id": "unit-step", "kind": "procedural.noop", "config": {}}]
                }]}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "crawl-e2e",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            "no_fetch=true",
        ])
        .output()
        .expect("mission launch crawl-e2e runs");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("grew"), "the plan's units grew into tasks:\n{stdout}");

    // The plan landed under the run, WRAPPED, and the graph report says
    // what grew from it.
    let mission_dir = one_mission_dir(&home);
    let plan_path = mission_dir.join("plan").join("swallowed-error.json");
    let plan: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&plan_path).expect("the plan was written")).unwrap();
    assert_eq!(plan["kind"], serde_json::json!("plan.sites"), "the plan is a typed output envelope");
    assert!(!plan["hash"].as_str().unwrap_or("").is_empty(), "and carries its body's digest");
    let units = plan["body"]["units"].as_array().expect("the body holds the units");
    assert!(!units.is_empty(), "the fixture's swallowed catch was planned: {plan}");

    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mission_dir.join("graph-report.json")).unwrap()).unwrap();
    let grown = report["grown"].as_array().expect("growth is recorded");
    assert_eq!(grown[0]["items"].as_u64().unwrap() as usize, units.len());
    assert_eq!(grown[0]["minted"].as_array().unwrap().len(), units.len(), "one task per unit");
    assert_eq!(grown[0]["from"], serde_json::json!("plan-swallowed-error"));

    // (#2310 P4c-2 review item 6 — proven) `--param no_fetch=true` must
    // actually REACH the step now that this config declares it and wires
    // it via `{{no_fetch}}` — before this fix the param was a silent
    // no-op (undeclared, unreferenced), a regression the old
    // `crawl_plan_step_overrides` masked by injecting it unconditionally.
    let plan_step_path = fs::read_dir(mission_dir.join("steps"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().ends_with("-plan"))
        .expect("a plan phase dir under steps/")
        .join(format!("{}-plan-swallowed-error-step.json", mission_dir.file_name().unwrap().to_string_lossy()));
    let plan_step: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&plan_step_path).unwrap()).unwrap();
    assert_eq!(
        plan_step["config"]["no_fetch"],
        serde_json::json!("true"),
        "the declared `{{{{no_fetch}}}}` placeholder must resolve to the real param: {plan_step}"
    );
}

/// (#2302) `mission config show crawl --json` says which tasks the mint
/// would prune. The create-mod task ships OFF; every other task in the document
/// declares no gate at all and runs.
#[test]
fn mission_config_show_names_the_create_mod_task_as_disabled() {
    let home = TempDir::new().unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "config", "show", "crawl", "--json"])
        .output()
        .expect("mission config show crawl --json runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("--json is JSON");
    let phases = v["phases"].as_array().expect("phases");
    let create_mods = phases.last().expect("the create-mods phase");
    assert_eq!(create_mods["id"], serde_json::json!("create-mods"));
    assert_eq!(
        create_mods["tasks"][0]["enabled"],
        serde_json::json!(false),
        "the gate is VISIBLE, not inferred from the description: {create_mods}"
    );
    for phase in &phases[..phases.len() - 1] {
        for task in phase["tasks"].as_array().unwrap() {
            assert_eq!(
                task["enabled"],
                serde_json::Value::Null,
                "a task that declares no gate reports none: {task}"
            );
        }
    }
}

/// (#2302) The FOLLOW-ON seam end to end through the CLI: a producer whose
/// wrapped output names findings, and a template that grows one
/// `dispatch.internal` step per finding carrying that finding's key in
/// `config.brief_refs`.
///
/// The finding store is left EMPTY on purpose. `brief_refs` resolution
/// refuses a key that addresses no stored record, and it refuses BEFORE any
/// model or container work, so the refusal is both the proof that the
/// substituted ref reached `dispatch.internal` and the proof of the
/// readiness guard the create-mods phase leans on — with no docker, no model
/// and no dispatch anywhere in this test.
#[test]
#[serial_test::serial]
fn a_template_grows_one_dispatch_per_finding_carrying_its_key_in_brief_refs() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let findings = TempDir::new().unwrap();

    // The producer's output: the SAME envelope `dispatch.summary` writes — a
    // wrapped body whose top-level `finding_refs` is the array to map over.
    let summary_body = serde_json::json!({
        "findings": 2,
        "finding_refs": [
            {"key": "sess-a/1", "id": "sess-a-1", "file": "src/a.ts", "line": 7,
             "rule": "unnamed-predicate", "tree_root": home.path().to_string_lossy()},
            {"key": "sess-a/2", "id": "sess-a-2", "file": "src/b.ts", "line": 9,
             "rule": "unnamed-predicate", "tree_root": home.path().to_string_lossy()},
        ],
    });
    let summary_output = serde_json::json!({
        "schema_version": "1.0",
        "kind": "dispatch.summary",
        "producer": {"mission": "m", "task": "summary", "step": "summary-step", "machine_id": "t"},
        "produced_at": "2026-09-04T00:00:00Z",
        "body": summary_body,
    })
    .to_string();

    // An ENDPOINT profile, so nothing here is a local placement and the
    // scheduler never tries to make a model resident. Nothing is ever
    // called at this URL: `brief_refs` resolution refuses first.
    let profiles = home.path().join("profiles.json");
    fs::write(
        &profiles,
        serde_json::json!({
            "schema_version": "1.5",
            "default_profile": "stub",
            "profiles": {"stub": {"models": [
                {"id": "stub-model", "n_ctx": 8000, "endpoint": "stub"}
            ]}},
            "endpoints": {"stub": {"url": "http://127.0.0.1:9"}}
        })
        .to_string(),
    )
    .unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("follow-on-e2e.json"),
        serde_json::json!({
            "id": "follow-on-e2e",
            "name": "Follow-on E2E",
            "schema_version": "3.2",
            "inputs": [],
            "phases": [
                {"id": "summarize", "tasks": [{
                    "id": "summary",
                    "steps": [{"id": "summary-step", "kind": "procedural.noop",
                               "config": {"output": summary_output}}]
                }]},
                {"id": "follow-on", "tasks": [{
                    "id": "follow-on",
                    "role_id": "coder",
                    "depends_on": ["summary"],
                    "grow": {"from": "summary", "items": "finding_refs", "id": "{{item.id}}",
                             "config": {
                                 "workdir": "{{item.tree_root}}",
                                 "brief_refs": [{"kind": "finding", "key": "{{item.key}}"}],
                                 "message": "make the change the finding describes",
                                 "profile_name": "stub",
                                 "skip_preflight": true
                             }},
                    "steps": [{"id": "follow-on-step", "kind": "dispatch.internal", "config": {}}]
                }]}
            ]
        })
        .to_string(),
    )
    .unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_FINDINGS_DIR", findings.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_PROFILES", &profiles)
        .args(["mission", "launch", "follow-on-e2e"])
        .output()
        .expect("mission launch follow-on-e2e runs");
    let combined =
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));

    // Two tasks grew, from the summary, one per finding.
    let mission_dir = one_mission_dir(&home);
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mission_dir.join("graph-report.json")).unwrap()).unwrap();
    let grown = report["grown"].as_array().expect("growth is recorded");
    assert_eq!(grown.len(), 1, "{report}");
    assert_eq!(grown[0]["from"], serde_json::json!("summary"), "grown from the SUMMARY: {report}");
    assert_eq!(grown[0]["items"].as_u64().unwrap(), 2);
    let minted: Vec<&str> = grown[0]["minted"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
    assert_eq!(minted.len(), 2, "{report}");
    assert!(minted[0].ends_with("follow-on-sess-a-1"), "the id is `/`-free: {report}");
    assert!(minted[1].ends_with("follow-on-sess-a-2"), "the id is `/`-free: {report}");
    assert!(minted.iter().all(|m| !m.contains('/')), "a task id is one segment: {report}");

    // Each grown step config carries the SUBSTITUTED ref and its provenance.
    let steps_dir = mission_dir.join("steps");
    let phase_dir = fs::read_dir(&steps_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().ends_with("-follow-on"))
        .expect("a follow-on phase dir under steps/");
    let mut seen: Vec<String> = Vec::new();
    let mut refusals: Vec<String> = Vec::new();
    for entry in fs::read_dir(&phase_dir).unwrap() {
        let step: serde_json::Value = serde_json::from_str(&fs::read_to_string(entry.unwrap().path()).unwrap()).unwrap();
        assert_eq!(step["kind"], serde_json::json!("dispatch.internal"));
        assert_eq!(step["status"], serde_json::json!("error"), "an unresolvable ref refuses the step: {step}");
        refusals.push(step["output"].as_str().unwrap_or_default().to_string());
        assert_eq!(step["config"]["grown_from"]["task"], serde_json::json!("summary"));
        let refs = step["config"]["brief_refs"].as_array().expect("the grown ref");
        assert_eq!(refs.len(), 1, "{step}");
        assert_eq!(refs[0]["kind"], serde_json::json!("finding"));
        seen.push(refs[0]["key"].as_str().unwrap().to_string());
        assert_eq!(
            step["config"]["workdir"],
            serde_json::json!(home.path().to_string_lossy()),
            "the finding's own tree is the follow-on's workdir: {step}"
        );
    }
    seen.sort();
    assert_eq!(seen, vec!["sess-a/1".to_string(), "sess-a/2".to_string()], "one step per finding, keyed");

    // And with nothing in the store, each step REFUSES BY NAME — before any
    // container work, which is the readiness guard stated out loud.
    assert!(
        combined.contains("2 errored"),
        "both follow-on steps must refuse, and the run must say so:\n{combined}"
    );
    let all = refusals.join("\n");
    for key in ["sess-a/1", "sess-a/2"] {
        assert!(all.contains(key), "the refusal names the key it could not resolve:\n{all}");
    }
    assert!(all.contains("no finding"), "and names the STORE it looked in:\n{all}");
    let lower = all.to_lowercase();
    assert!(!lower.contains("docker"), "nothing downstream of resolution was reached:\n{all}");
}

// ─── `finding` family (#2265) ────────────────────────────────────────────
//
// The finding record is what was observed: an event, keyed `<execution>/<seq>`,
// written once and never rewritten. `finding sync` is the SECOND producer —
// it replays the flow stream for anything the live tailer missed (an older
// binary, a killed process) and must be idempotent, because the tailer and it
// race by design.

/// One flow day file holding the three shapes `sync` has to tell apart: an
/// accepted `create_finding` with an emission, the pre-2026-09-03
/// `report_finding` name (historical records carry it; the stream is
/// append-only), and an accepted call from a runtime that predates FLOW
/// 1.33.0 and therefore carried no `emitted` at all.
fn write_finding_day_file(flows: &std::path::Path) {
    fs::create_dir_all(flows).unwrap();
    // `mission_id` / `phase_id` are TOP-LEVEL on a flow record; the crawl's
    // `context` is the launcher's blob (workspace / source / sha / rule / unit)
    // and carries no mission. A fixture that put the mission inside `context`
    // would test a shape the producer never emits.
    let rec = |ts: &str, sess: &str, tool: &str, seq: u64, mission: &str, emitted: Option<serde_json::Value>| {
        let mut payload = serde_json::json!({
            "tool_seq": 1, "tool_calls_so_far": 1, "tool_name": tool, "ok": true, "args": "{}",
            "args_chars": 2, "result_chars": 0, "result": "",
            "context": {"unit": "u1", "rule": "unnamed-predicate", "source": "acme"},
        });
        if let Some(e) = emitted {
            payload["emitted"] = e;
            payload["emit_seq"] = serde_json::json!(seq);
        }
        serde_json::json!({
            "ts": ts, "level": "info", "category": "work", "tier": "local",
            "stage": "dispatch", "action": "dispatch.tool", "handle": "crawler",
            "session_id": sess, "execution_id": sess, "model": "darkmux:qwen3.6", "machine_id": "test-machine",
            "mission_id": mission, "phase_id": format!("{mission}-crawl"),
            "payload": payload,
        })
        .to_string()
    };
    let lines = [
        rec("2026-09-03T01:00:00Z", "sess-a", "create_finding", 1, "crawl-1",
            Some(serde_json::json!({"file": "a.ts", "line": 4, "why": "unnamed operands"}))),
        rec("2026-09-03T02:00:00Z", "sess-b", "report_finding", 2, "crawl-2",
            Some(serde_json::json!({"file": "b.ts", "line": 9}))),
        // Pre-FLOW-1.33.0: no `emitted` key at all — in the stream, not a record.
        rec("2026-09-03T03:00:00Z", "sess-c", "create_finding", 3, "crawl-1", None),
    ];
    fs::write(flows.join("2026-09-03.jsonl"), lines.join("\n") + "\n").unwrap();
}

/// (F4) `finding list --execution` takes the minted `exec-...` id and narrows
/// to that execution's findings. Unpinned, the filter could be
/// `.filter(|_| true)` and nothing would notice.
#[test]
fn finding_list_execution_narrows_to_one_minted_execution() {
    let home = TempDir::new().unwrap();
    let flows = home.path().join("flows");
    fs::create_dir_all(&flows).unwrap();
    let (exec_a, exec_b) = ("exec-65c8243026c00-1a2b-0", "exec-65c8243026c01-1a2b-0");
    let rec = |exec: &str, seq: u64| {
        serde_json::json!({
            "ts": "2026-09-03T01:00:00Z", "level": "info", "category": "work", "tier": "local",
            "stage": "dispatch", "action": "dispatch.tool", "handle": "crawler",
            "session_id": "sess-x", "execution_id": exec, "model": "darkmux:qwen3.6",
            "machine_id": "test-machine", "mission_id": "crawl-1",
            "payload": {
                "tool_seq": 1, "tool_calls_so_far": 1, "tool_name": "create_finding", "ok": true,
                "args": "{}", "args_chars": 2, "result_chars": 0, "result": "",
                "context": {"unit": "u1", "rule": "unnamed-predicate", "source": "acme"},
                "emitted": {"file": "a.ts", "line": 4}, "emit_seq": seq,
            },
        })
        .to_string()
    };
    fs::write(flows.join("2026-09-03.jsonl"), [rec(exec_a, 1), rec(exec_b, 2)].join("\n") + "\n").unwrap();
    let dm = |args: &[&str]| {
        let out = darkmux_cmd()
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", &flows)
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .args(args)
            .output()
            .expect("darkmux runs");
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    dm(&["finding", "sync"]);
    let keys = |exec: &str| -> Vec<String> {
        let v: serde_json::Value =
            serde_json::from_str(&dm(&["finding", "list", "--execution", exec, "--json"])).unwrap();
        v["findings"].as_array().unwrap().iter().map(|f| f["key"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(keys(exec_b), vec![format!("{exec_b}/2")]);
    assert!(keys("exec-65c8243026c02-1a2b-0").is_empty(), "an unknown execution returns none");
}

#[test]
fn finding_sync_materializes_then_is_idempotent_and_list_show_read_the_store() {
    let home = TempDir::new().unwrap();
    let flows = home.path().join("flows");
    write_finding_day_file(&flows);

    let dm = |args: &[&str]| {
        darkmux_cmd()
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", &flows)
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .args(args)
            .output()
            .expect("darkmux runs")
    };

    // First pass: two records made, one call that cannot become one.
    let out = dm(&["finding", "sync", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout))
        .expect("finding sync --json emits JSON");
    assert_eq!(v["created"], 2, "got: {v}");
    assert_eq!(v["present"], 0, "got: {v}");
    assert_eq!(v["skipped_no_emission"], 1, "the pre-1.33.0 call cannot become a record: {v}");
    assert_eq!(v["scanned"], 3, "got: {v}");

    // On disk where the key says, one file per finding.
    assert!(home.path().join("findings/sess-a/1/finding.json").exists());
    assert!(home.path().join("findings/sess-b/2/finding.json").exists());
    assert!(!home.path().join("findings/sess-c").exists());

    // Second pass: idempotent. Nothing new, both already present.
    let out = dm(&["finding", "sync", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(v["created"], 0, "a second sync must create nothing: {v}");
    assert_eq!(v["present"], 2, "got: {v}");

    // The human output NAMES the calls that cannot become records, rather
    // than dropping them silently.
    let out = dm(&["finding", "sync"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no emission"), "human output must name the skip: {stdout}");

    // `finding list` reads the STORE, one line per finding, ts-ascending.
    let out = dm(&["finding", "list"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<&str> = stdout.lines().filter(|l| l.contains("sess-")).collect();
    assert_eq!(rows.len(), 2, "one line per finding: {stdout}");
    assert!(rows[0].contains("sess-a/1"), "ts-ascending, keyed: {stdout}");
    assert!(rows[0].contains("crawler"), "the proposer is named: {stdout}");

    let out = dm(&["finding", "list", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let arr = v["findings"].as_array().expect("findings array");
    assert_eq!(arr.len(), 2, "got: {v}");
    assert_eq!(arr[0]["emitted"]["file"], "a.ts", "the emission rides whole: {v}");

    // The record carries the mission the dispatch ran under as its OWN field —
    // never read out of the launcher's context blob, which has no mission in it.
    assert_eq!(arr[0]["mission_id"], "crawl-1", "got: {v}");
    assert_eq!(arr[0]["phase_id"], "crawl-1-crawl", "got: {v}");
    assert!(
        arr[0]["context"].get("mission_id").is_none(),
        "the launcher's context stays verbatim — no mission injected into it: {v}"
    );

    // `--mission` selects on that field. THE #2288 live-proof gap: sync made
    // every record, `--rule` matched them all, and `--mission` matched none,
    // because the filter read a key `context` never holds.
    let mission_ids = |args: &[&str]| -> Vec<String> {
        let out = dm(args);
        let v: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
        v["findings"]
            .as_array()
            .expect("findings array")
            .iter()
            .map(|f| f["key"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        mission_ids(&["finding", "list", "--mission", "crawl-1", "--json"]),
        vec!["sess-a/1".to_string()],
        "--mission must return exactly that mission's findings"
    );
    assert_eq!(
        mission_ids(&["finding", "list", "--mission", "crawl-2", "--json"]),
        vec!["sess-b/2".to_string()],
    );
    assert!(
        mission_ids(&["finding", "list", "--mission", "no-such-mission", "--json"]).is_empty(),
        "an unknown mission returns none"
    );

    // …and the three filters compose rather than replacing each other.
    assert!(
        mission_ids(&["finding", "list", "--mission", "crawl-1", "--rule", "no-such-rule", "--json"]).is_empty(),
        "filters compose: crawl-1 has no finding under that rule"
    );

    // A filter that matches nothing must not read like an EMPTY STORE — the
    // remedy for the two is different ("your filter matched nothing" vs "run
    // sync").
    let out = dm(&["finding", "list", "--mission", "no-such-mission"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no findings match"), "got:\n{stdout}");
    assert!(
        !stdout.contains("finding sync"),
        "the store is NOT empty — do not tell the operator to sync: {stdout}"
    );

    // A malformed --since would match no day file and exit clean, which reads
    // exactly like "there are no findings". It must refuse instead.
    let out = dm(&["finding", "sync", "--since", "last-tuesday"]);
    assert_ne!(out.status.code(), Some(0), "a non-date --since must not exit clean");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("YYYY-MM-DD"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A key that would escape the store is refused, not resolved — proved
    // against a record that DOES exist at the escaped path. The store is
    // `<home>/findings`, so `../x/1` addresses `<home>/x/1`, the store's own
    // parent. Without the key check this read would succeed and print a file
    // from outside the store; an assertion that planted nothing there would
    // have passed on the absence instead of on the refusal.
    fs::create_dir_all(home.path().join("x/1")).unwrap();
    fs::write(
        home.path().join("x/1/finding.json"),
        serde_json::json!({
            "key": "x/1", "dispatch": "x", "seq": 1, "ts": "2026-09-03T00:00:00Z",
            "tool_name": "create_finding",
            "proposer": {"handle": "outside-the-store", "model": "m"},
            "context": serde_json::Value::Null,
            "emitted": {"file": "ESCAPED-THE-STORE.ts"},
            "schema_version": "1",
        })
        .to_string(),
    )
    .unwrap();
    let out = dm(&["finding", "show", "../x/1"]);
    assert_eq!(out.status.code(), Some(1), "a traversal key must not resolve");
    let escaped_stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        escaped_stdout.is_empty(),
        "nothing from outside the store is printed: {escaped_stdout}"
    );
    let escaped_stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        escaped_stderr.contains("not a finding key"),
        "the key is INVALID, not merely missing — a 'no finding <key>' message would mean \
the key was ACCEPTED and only the file happened to be absent: {escaped_stderr}"
    );
    assert!(!escaped_stderr.contains("ESCAPED-THE-STORE"), "got: {escaped_stderr}");

    // The human list names the mission when the finding has one.
    let out = dm(&["finding", "list", "--mission", "crawl-1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("crawl-1"), "the mission is shown: {stdout}");

    // Filters otherwise read the record's own context — never the emission.
    let out = dm(&["finding", "list", "--rule", "nope", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert!(v["findings"].as_array().unwrap().is_empty(), "got: {v}");

    // `finding show` prints ONE record, addressed by its key.
    let out = dm(&["finding", "show", "sess-a/1"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("sess-a/1"), "got:\n{stdout}");
    assert!(stdout.contains("a.ts"), "the emission is shown: {stdout}");
    assert!(stdout.contains("crawl-1"), "show names the mission: {stdout}");
    assert!(!stdout.contains("sess-b"), "show is ONE record: {stdout}");

    // A missing key is an error with a clear message, not an empty success.
    let out = dm(&["finding", "show", "sess-a/99"]);
    assert_eq!(out.status.code(), Some(1), "a missing finding exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("sess-a/99"), "the message names the key: {stderr}");
}

// ─── `mod` family (#2265) ────────────────────────────────────────────────
//
// A mod is how something COULD change: a KIT of instructions plus data, in
// whatever form the proposer chose. darkmux never types a kit and never opens
// it. The key is MINTED per mod, never derived from a finding, so two agents
// proposing for one observation produce two records rather than one
// overwriting the other. The view from a finding to its mods is DERIVED by
// scanning mods — nothing is written back onto the finding.

#[test]
fn mod_create_mints_per_call_copies_attachments_and_finding_show_lists_the_mods() {
    let home = TempDir::new().unwrap();
    let flows = home.path().join("flows");
    write_finding_day_file(&flows);

    let dm = |args: &[&str]| {
        darkmux_cmd()
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", &flows)
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .args(args)
            .output()
            .expect("darkmux runs")
    };
    // Same invocation, with a kit piped on stdin.
    let dm_stdin = |args: &[&str], stdin: &str| {
        darkmux_cmd()
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", &flows)
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .args(args)
            .write_stdin(stdin)
            .output()
            .expect("darkmux runs")
    };

    // The findings the mods will name have to exist first.
    assert!(dm(&["finding", "sync"]).status.success());

    // ── create, from stdin ────────────────────────────────────────────────
    let out = dm_stdin(
        &["mod", "create", "--by", "sonnet", "--for", "sess-a/1", "--kit", "-"],
        "rename the predicate, then add a test\n",
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // stdout is the KEY, alone, on the last line — the orchestrator pipes it
    // straight into `mod show <key>` / `--for`. Anything else it has to say
    // (the path it wrote, a missing `for`) goes to stderr, so `$(...)` around
    // this command captures a key and never a path.
    let key_a = String::from_utf8_lossy(&out.stdout).lines().last().unwrap().trim().to_string();
    assert!(key_a.starts_with("mod-"), "create prints the minted key: {key_a}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        key_a,
        "stdout is the key ALONE — a path on it would be captured by `$(darkmux mod create …)`"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("mod.json"),
        "the path it wrote is still reported, on stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The captured line is directly usable as an address.
    let out_show = dm(&["mod", "show", &key_a]);
    assert!(
        out_show.status.success(),
        "`mod show $(darkmux mod create …)` must work: {}",
        String::from_utf8_lossy(&out_show.stderr)
    );
    let shown = String::from_utf8_lossy(&out_show.stdout).into_owned();
    assert!(shown.contains("change    chg-"), "`mod show` names the change key: {shown}");
    let rec: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("mods").join(&key_a).join("mod.json")).unwrap(),
    )
    .expect("the record is on disk where the key says");
    assert_eq!(rec["schema_version"], "2.2");
    assert!(rec["change_key"].as_str().is_some_and(|k| k.starts_with("chg-") && k.len() == 68), "{rec}");
    assert!(rec.get("proposer").is_none(), "a CLI mod names no darkmux role");
    assert_eq!(rec["by"], "sonnet");
    assert_eq!(rec["for"], serde_json::json!(["sess-a/1"]));
    // The kit is kept VERBATIM — prose stays the prose that was written.
    assert_eq!(rec["kit"], "rename the predicate, then add a test\n");
    // The named finding's own provenance is copied on, so a reader of the mod
    // never has to go find the finding.
    assert_eq!(rec["context"]["findings"][0]["mission_id"], "crawl-1");
    assert_eq!(rec["context"]["findings"][0]["emitted"]["file"], "a.ts");

    // ── create, from a file, with two attachments ─────────────────────────
    let src = home.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // Duplicate keys and an integer past f64 — both survive a byte-exact
    // store and neither survives a parse/re-serialize round trip.
    let kit_text = "{\n  \"diff\": \"--- a\",\n  \"diff\": \"+++ b\",\n  \"n\": 12345678901234567890123\n}\n";
    fs::write(src.join("kit.json"), kit_text).unwrap();
    fs::write(src.join("patch.diff"), b"--- a\n+++ b\n").unwrap();
    fs::write(src.join("shot.png"), [0x89u8, 0x50, 0x4e, 0x47, 0x0d]).unwrap();
    let out = dm(&[
        "mod", "create", "--by", "kain", "--for", "sess-b/2",
        "--kit", src.join("kit.json").to_str().unwrap(),
        "--attach", src.join("patch.diff").to_str().unwrap(),
        "--attach", src.join("shot.png").to_str().unwrap(),
    ]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let key_b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let attach_dir = home.path().join("mods").join(&key_b).join("attachments");
    assert_eq!(
        fs::read(attach_dir.join("patch.diff")).unwrap(),
        b"--- a\n+++ b\n",
        "an attachment is copied byte for byte"
    );
    assert_eq!(fs::read(attach_dir.join("shot.png")).unwrap(), [0x89u8, 0x50, 0x4e, 0x47, 0x0d]);
    // A JSON-looking kit is stored as the RAW TEXT, byte for byte — parsing
    // and re-serializing it would collapse duplicate keys and round large
    // integers, so a kit is never parsed on write.
    let rec_b: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("mods").join(&key_b).join("mod.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rec_b["kit"].as_str().expect("the kit is ALWAYS a string"),
        kit_text,
        "byte-exact: the file's own bytes, not a re-serialization"
    );
    assert_eq!(rec_b["kit_looks_json"], true, "a reader hint, computed once at write time");
    assert_eq!(rec_b["attachments"], serde_json::json!(["patch.diff", "shot.png"]));

    // ── two creates for ONE finding are two mods ──────────────────────────
    let out = dm_stdin(
        &["mod", "create", "--by", "kain", "--for", "sess-a/1", "--kit", "-"],
        "just add a comment",
    );
    let key_a2 = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_ne!(key_a, key_a2, "the key is MINTED per mod — the second must not overwrite the first");
    assert!(home.path().join("mods").join(&key_a).join("mod.json").exists());
    assert!(home.path().join("mods").join(&key_a2).join("mod.json").exists());

    // (#2386) A `for` key with no stored finding is REFUSED — it would be a
    // link nothing can follow, and the usual cause is a typo or a copied
    // example. The refusal names the key and the escape hatch.
    let out = dm_stdin(
        &["mod", "create", "--by", "kain", "--for", "sess-z/9", "--kit", "-"],
        "for something not in the store",
    );
    assert!(!out.status.success(), "a dangling `for` key is refused");
    let refusal = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(refusal.contains("sess-z/9"), "the refusal names it: {refusal}");
    assert!(refusal.contains("--allow-missing-finding"), "and the hatch: {refusal}");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "and nothing goes to stdout, which is the key channel"
    );

    // The hatch itself: the operator asked for the link anyway, so it is
    // recorded — and still NAMED on stderr, so stdout stays pipeable.
    let out = dm_stdin(
        &["mod", "create", "--by", "kain", "--for", "sess-z/9", "--allow-missing-finding", "--kit", "-"],
        "for something not in the store",
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let key_z = stdout.trim().to_string();
    assert!(key_z.starts_with("mod-"), "stdout is still the key alone: {stdout}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("sess-z/9"),
        "a missing finding is named, not silent — on stderr, so stdout stays pipeable: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // `--json` is where the path lives, beside the record itself.
    let out = dm_stdin(
        &["mod", "create", "--by", "kain", "--kit", "-", "--json"],
        "a standalone kit",
    );
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).expect("--json emits JSON");
    let key_j = v["record"]["key"].as_str().expect("the key").to_string();
    let path_j = home.path().join("mods").join(&key_j).join("mod.json");
    assert_eq!(v["path"].as_str().expect("--json carries the path"), path_j.to_str().unwrap());
    assert_eq!(v["record"]["by"], "kain", "the whole record is there: {v}");
    // `path` sits BESIDE the record, never inside it: the printed record has
    // to carry exactly the stored record's fields and nothing darkmux added.
    // Compared as VALUES (both parsed) — this pins the field set, not the
    // formatting, which pretty-printing changes either way.
    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path_j).unwrap()).unwrap();
    assert_eq!(v["record"], on_disk, "the printed record has the stored record's fields");

    // A non-canonical finding key is CANONICALIZED on create, so one finding
    // has one address: `sess-a/01` must be findable as `sess-a/1` by both the
    // filter and the finding's own derived section.
    let out = dm_stdin(
        &["mod", "create", "--by", "zero-padded", "--for", "sess-a/01", "--kit", "-"],
        "same finding, padded key",
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let key_pad = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let rec_pad: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(home.path().join("mods").join(&key_pad).join("mod.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(rec_pad["for"], serde_json::json!(["sess-a/1"]), "stored canonical");

    // A key that can address no finding is refused loudly, not stored as a
    // link nothing can follow.
    let out = dm_stdin(&["mod", "create", "--by", "kain", "--for", "no-slash", "--kit", "-"], "x");
    assert_ne!(out.status.code(), Some(0), "an unaddressable --for must not be stored");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("finding key"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // A mod with neither instructions nor data is not a kit.
    let out = dm(&["mod", "create", "--by", "kain"]);
    assert_ne!(out.status.code(), Some(0), "a mod needs a kit or an attachment");

    // ── list ──────────────────────────────────────────────────────────────
    let keys = |args: &[&str]| -> Vec<String> {
        let out = dm(args);
        let v: serde_json::Value =
            serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).expect("--json emits JSON");
        v["mods"].as_array().unwrap().iter().map(|m| m["key"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(keys(&["mod", "list", "--json"]).len(), 6, "every mod, ts-ascending");
    let for_a = keys(&["mod", "list", "--for", "sess-a/1", "--json"]);
    assert_eq!(for_a.len(), 3, "one observation can attract competing changes");
    assert!(
        for_a.contains(&key_pad),
        "the canonicalized `sess-a/01` mod is found under `sess-a/1`: {for_a:?}"
    );
    // The QUERY is canonicalized too. Canonicalizing only on write left one
    // finding with two addresses from the reader's side: the mod created with
    // `--for sess-a/01` was invisible to `--for sess-a/01`.
    assert_eq!(
        keys(&["mod", "list", "--for", "sess-a/01", "--json"]),
        for_a,
        "a non-canonical query returns exactly what the canonical one does"
    );
    // An unaddressable query is refused loudly — an empty result would read
    // as "no mods for that finding" when the key names no finding at all.
    let out = dm(&["mod", "list", "--for", "no-slash", "--json"]);
    assert_ne!(out.status.code(), Some(0), "an unaddressable --for must not exit clean");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("finding key"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(keys(&["mod", "list", "--for", "sess-b/2", "--json"]), vec![key_b.clone()]);
    // `--mission` matches through the `for` finding's OWN recorded mission.
    assert_eq!(keys(&["mod", "list", "--mission", "crawl-2", "--json"]), vec![key_b.clone()]);
    assert_eq!(keys(&["mod", "list", "--mission", "crawl-1", "--json"]).len(), 3);
    assert!(
        !keys(&["mod", "list", "--mission", "crawl-1", "--json"]).contains(&key_z),
        "a mod whose finding is not in the store belongs to no mission"
    );
    assert!(keys(&["mod", "list", "--mission", "no-such-mission", "--json"]).is_empty());
    assert!(keys(&["mod", "list", "--for", "sess-nope/1", "--json"]).is_empty());

    // A filter that matches nothing must not read like an EMPTY STORE.
    let out = dm(&["mod", "list", "--for", "sess-nope/1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no mods match — 6 in the store"), "got:\n{stdout}");
    assert!(!stdout.contains("mod create"), "the store is NOT empty: {stdout}");

    // The human list previews the RAW kit and names the mod's findings.
    let out = dm(&["mod", "list", "--for", "sess-a/1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rename the predicate"), "the raw kit is previewed: {stdout}");
    assert!(stdout.contains("sess-a/1"), "the `for` keys are shown: {stdout}");

    // ── show ──────────────────────────────────────────────────────────────
    let out = dm(&["mod", "show", &key_b]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&key_b) && stdout.contains("kain"), "got:\n{stdout}");
    assert!(stdout.contains("sess-b/2"), "show names the findings: {stdout}");
    assert!(stdout.contains("patch.diff") && stdout.contains("bytes"), "attachments + sizes: {stdout}");
    assert!(
        stdout.contains("\"diff\": \"--- a\",\n  \"diff\": \"+++ b\""),
        "the kit is printed as its own bytes, duplicate keys and all: {stdout}"
    );
    assert!(
        stdout.contains("12345678901234567890123"),
        "an integer past f64 survives, because nothing parsed it: {stdout}"
    );
    // Nothing is appended to the kit. The fixture ends in a newline, so the
    // output ends in exactly one — a second would be a byte darkmux invented.
    assert!(stdout.ends_with("}\n"), "the kit's own bytes end the output: {stdout:?}");
    assert!(!stdout.contains(&key_a), "show is ONE record: {stdout}");

    let out = dm(&["mod", "show", "mod-nope"]);
    assert_eq!(out.status.code(), Some(1), "a missing mod exits 1");
    assert!(String::from_utf8_lossy(&out.stderr).contains("mod-nope"), "the message names the key");

    // A key that would escape the store is refused, proved against a record
    // that DOES exist at the escaped path — the store is `<home>/mods`, so
    // `../x-mod` addresses `<home>/x-mod`, its parent.
    fs::create_dir_all(home.path().join("x-mod")).unwrap();
    fs::write(
        home.path().join("x-mod/mod.json"),
        serde_json::json!({
            "key": "x-mod", "ts": "2026-09-03T00:00:00Z", "by": "outside-the-store",
            "for": [], "kit": "ESCAPED-THE-STORE", "attachments": [],
            "context": {"findings": []}, "schema_version": "1",
        })
        .to_string(),
    )
    .unwrap();
    let out = dm(&["mod", "show", "../x-mod"]);
    assert_eq!(out.status.code(), Some(1), "a traversal key must not resolve");
    assert!(String::from_utf8_lossy(&out.stdout).is_empty(), "nothing outside the store is printed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a mod key"),
        "the key is INVALID, not merely missing — the two need different remedies: {stderr}"
    );
    assert!(!stderr.contains("ESCAPED-THE-STORE"), "got: {stderr}");

    // ── the derived view: `finding show` lists the mods that name it ──────
    let out = dm(&["finding", "show", "sess-a/1"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\nmods\n"), "the section is present: {stdout}");
    assert!(
        stdout.contains(&key_a) && stdout.contains(&key_a2) && stdout.contains(&key_pad),
        "every mod naming this finding is listed, canonicalized one included: {stdout}"
    );
    assert!(!stdout.contains(&key_b), "only the mods naming THIS finding: {stdout}");
    // Nothing is written back onto the finding — the view is derived.
    let on_disk = fs::read_to_string(home.path().join("findings/sess-a/1/finding.json")).unwrap();
    assert!(!on_disk.contains("mod-"), "the finding record is never rewritten: {on_disk}");

    // A finding with no mods prints no section at all.
    let out = dm(&["finding", "show", "sess-b/2"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&key_b), "sess-b/2's own mod is listed: {stdout}");
    let out = dm(&["finding", "list", "--json"]);
    assert!(out.status.success(), "the finding verbs still read the store unchanged");
}

/// (#2265) A mod the host recorded PARTIALLY — a dropped attachment, an
/// unaddressable `for` key — carries `warnings`. `mod show` must print them:
/// the field exists so the record is honest about being partial, and a
/// rendering that hides it makes the record look whole again.
#[test]
fn mod_show_prints_the_warnings_of_a_partial_mod() {
    let home = TempDir::new().unwrap();
    let dir = home.path().join("mods").join("mod-1788430000-abc123");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("mod.json"),
        r#"{"schema_version":"1","key":"mod-1788430000-abc123","ts":"2026-09-03T10:00:00Z","by":"coder (qwen)",
            "for":["sess-a/1"],"kit":"apply mod.diff\n","attachments":[],
            "warnings":["dropped attachment \"mod.diff\": no path/bytes pair"]}"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mod", "show", "mod-1788430000-abc123"])
        .output()
        .expect("darkmux runs");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("warnings"), "a partial mod says so: {stdout}");
    assert!(stdout.contains("dropped attachment \"mod.diff\""), "and names the part: {stdout}");
    // The kit still ends the output byte-exact — the warnings print ABOVE it.
    assert!(stdout.ends_with("apply mod.diff\n"), "got: {stdout:?}");
}

/// (#2299) `enabled: false` is honored at mint: the disabled step never exists
/// in the run, the config snapshot keeps the flag, `graph-report.json` names
/// what was pruned and why, the `mission start` record carries the same
/// report, and `mission status` counts it. No CLI override exists: the config
/// is the only place the run's shape comes from.
#[test]
fn mission_launch_prunes_disabled_steps_at_mint_and_reports_them() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // 4 steps declared, 1 disabled; a task that depends only on the disabled
    // task goes with it; the freeform phase stays.
    let config_json = r#"{
        "id": "enabled-test",
        "name": "Enabled Test",
        "schema_version": "3.1",
        "phases": [{
            "id": "p1",
            "tasks": [
                {"id": "t-off", "enabled": false, "steps": [{"id": "s-off", "kind": "procedural.noop"}]},
                {"id": "t-on", "steps": [
                    {"id": "s-on-1", "kind": "procedural.noop"},
                    {"id": "s-on-2", "kind": "procedural.noop", "enabled": false}
                ]},
                {"id": "t-orphan", "depends_on": ["t-off"], "steps": [{"id": "s-orphan", "kind": "procedural.noop"}]}
            ]
        }]
    }"#;
    fs::write(config_dir.join("enabled-test.json"), config_json).unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "enabled-test", "--timeout", "60"])
        .output()
        .expect("darkmux mission launch runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("graph: 1 of 4 steps minted (3 left out by config)"), "got:\n{stdout}");

    // One mission on disk; its report and snapshot say what happened.
    let missions_dir = home.path().join("missions");
    let mission_dir = fs::read_dir(&missions_dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .find(|p| p.is_dir())
        .expect("one mission dir");
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mission_dir.join("graph-report.json")).unwrap()).unwrap();
    assert_eq!(report["steps_in_config"], 4);
    assert_eq!(report["steps_minted"], 1);
    assert_eq!(report["tasks_minted"], 1);
    let pruned: Vec<(String, String)> = report["pruned"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap().to_string(), p["reason"].as_str().unwrap().to_string()))
        .collect();
    assert!(pruned.contains(&("t-off".into(), "disabled".into())), "{pruned:?}");
    assert!(pruned.contains(&("s-on-2".into(), "disabled".into())), "{pruned:?}");
    assert!(pruned.contains(&("t-orphan".into(), "all_dependencies_pruned".into())), "{pruned:?}");
    assert!(pruned.contains(&("s-orphan".into(), "parent_pruned".into())), "{pruned:?}");
    let snapshot: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mission_dir.join("config-snapshot.json")).unwrap()).unwrap();
    assert_eq!(snapshot["phases"][0]["tasks"][0]["enabled"], false, "the snapshot keeps the DECLARED config");
    assert_eq!(snapshot["phases"][0]["tasks"].as_array().unwrap().len(), 3);
    // The pruned items left no task record behind — nothing gray on disk.
    // Task records live under `tasks/<phase-id>/`; walk one level down.
    let task_files: Vec<String> = fs::read_dir(mission_dir.join("tasks"))
        .map(|d| {
            d.filter_map(|e| e.ok())
                .flat_map(|phase_dir| {
                    fs::read_dir(phase_dir.path())
                        .map(|dd| dd.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();
    assert!(task_files.iter().any(|f| f.contains("t-on")), "{task_files:?}");
    assert!(!task_files.iter().any(|f| f.contains("t-off") || f.contains("t-orphan")), "{task_files:?}");

    // The `mission start` record carries the same report.
    let mut day = String::new();
    for e in fs::read_dir(flows.path()).unwrap().filter_map(|e| e.ok()) {
        day.push_str(&fs::read_to_string(e.path()).unwrap());
    }
    let start = day
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|r| r["action"] == "mission.start")
        .expect("a mission start record");
    assert_eq!(start["payload"]["graph"]["steps_minted"], 1, "{start}");
    assert_eq!(start["payload"]["graph"]["steps_in_config"], 4);

    // `mission status` counts it, human and JSON.
    let status = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json"])
        .output()
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&status.stdout)).unwrap();
    assert_eq!(v["missions"][0]["graph"]["steps_in_config"], 4, "{v}");
    assert_eq!(v["missions"][0]["graph"]["steps_minted"], 1);
    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(human_out.contains("1 of 4 steps minted (3 left out by config)"), "got:\n{human_out}");
}

// ── (#2682 fix-pass MUST FIX 3) `running-phase-execution-dead` end-to-end ────
//
// The unit tests inside `src/mission_status.rs` (`detect_drift`,
// `running_phase_session_drift`) all hand-type the `local_status`/
// `local_evidence` values `run()` is supposed to compute — none of them go
// through `run()` itself, and `tests/cli.rs` had NO `mission status`
// invocation that touched this rule at all. Mutation-proven per the review:
// replacing `run()`'s own `local_dispatch_status.get(&m.id)` lookup with a
// constant `(None, None)` left `cargo test -p darkmux --bin darkmux
// mission_status::` at 93/93 green — nothing proved the CLI's own wiring
// was connected to the rule the unit tests were exercising. These two tests
// go through the REAL `darkmux mission status --json` subprocess.

/// Writes a bare-minimum `mission.json` + one `phases/<id>.json` directly
/// (no `mission launch`, no dispatch, no container — pure static JSON, so
/// this never touches a model or the network). `started_ts` is a caller-
/// supplied Unix-seconds value so each test can place it however far in
/// the past its scenario needs.
fn write_running_mission(home: &std::path::Path, mission_id: &str, phase_id: &str, started_ts: u64) {
    let mission_dir = home.join("missions").join(mission_id);
    fs::create_dir_all(mission_dir.join("phases")).unwrap();
    fs::write(
        mission_dir.join("mission.json"),
        serde_json::json!({
            "id": mission_id,
            "description": "fix-pass e2e fixture",
            "status": "active",
            "phase_ids": [phase_id],
            "created_ts": started_ts,
            "started_ts": started_ts,
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        mission_dir.join("phases").join(format!("{phase_id}.json")),
        serde_json::json!({
            "id": phase_id,
            "mission_id": mission_id,
            "description": "fix-pass e2e phase",
            "status": "running",
            "created_ts": started_ts,
            "started_ts": started_ts,
            "task_ids": [],
        })
        .to_string(),
    )
    .unwrap();
}

fn mission_drift<'a>(board: &'a serde_json::Value, mission_id: &str) -> &'a serde_json::Value {
    board["missions"]
        .as_array()
        .unwrap_or_else(|| panic!("no missions array in board: {board}"))
        .iter()
        .find(|m| m["id"] == mission_id)
        .unwrap_or_else(|| panic!("mission {mission_id} not on the board: {board}"))
}

/// (#2682 fix-pass MUST FIX 1) Probe A: an Active mission whose Running
/// phase has NEVER dispatched anything at all — no flow records exist for
/// it — but `started_ts` is old enough that `mission_run_status_and_evidence`
/// reads it `Abandoned` on the mission's own AGE
/// (`DispatchSessionEvidence::NoAttributableSession`).
///
/// (round 2, MUST FIX 1) The board must stay SILENT here. That shape is the
/// ordinary state of a mission parked at a sign-off gate, and the permanent
/// state of every Active mission whose dispatches aged out of
/// `RUNS_FLOW_SCAN_WINDOW_DAYS` — round 1 fired a drift on it (re-worded,
/// but still firing), which removed the board's clean checkmark forever.
///
/// Deliberately NOT vacuous: it first proves `darkmux run list` really does
/// read this fixture `abandoned`, so the assertion below is measuring a
/// KNOWN disagreement the board declines to render, not an empty board.
///
/// (MUST FIX 2) `DARKMUX_INACTIVITY_TIMEOUT_SECONDS` is pinned. The verdict
/// is the mission's 25-minute age measured against `stale_after_ms()` —
/// twice that knob — so without the pin an operator with the documented
/// `7200` exported turns the budget into 4 hours and the fixture's own
/// premise (that `run list` reads it `abandoned` at all) evaporates.
#[test]
fn mission_status_running_phase_with_no_dispatch_ever_stays_silent() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap(); // deliberately left empty
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_running_mission(home.path(), "never-dispatched-e2e", "p1", now - 25 * 60);

    // 60s knob → a 120s staleness budget: 25 minutes is unambiguously past
    // it, whatever the environment running this suite has exported.
    let run_list = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["run", "list", "--json", "--all"])
        .output()
        .unwrap();
    assert!(run_list.status.success(), "{}", String::from_utf8_lossy(&run_list.stderr));
    let runs: serde_json::Value = serde_json::from_slice(&run_list.stdout).unwrap();
    let row = runs["runs"]
        .as_array()
        .expect("run list --json always emits a runs array")
        .iter()
        .find(|r| r["id"] == "never-dispatched-e2e")
        .unwrap_or_else(|| panic!("no run row for the fixture: {runs}"));
    assert_eq!(
        row["status"], "abandoned",
        "fixture premise: `run list` must genuinely read this mission abandoned, or the board's \
         silence below proves nothing: {row}"
    );

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let m = mission_drift(&board, "never-dispatched-e2e");
    let drifts = m["drift"].as_array().unwrap();
    assert!(
        !drifts.iter().any(|d| d["kind"] == "running-phase-execution-dead"),
        "a mission with no attributable dispatch session must not be flagged as one whose \
         dispatch session died — this is the sign-off-gate false alarm round 2 removed: {m}"
    );
}

/// (#2682 fix-pass MUST FIX 5) darkmux POSITIVELY recorded this mission's
/// one dispatch session ENDING (a `session.end` crash/kill/timeout
/// close-edge, attributed via the record's own `mission_id` field). The
/// board must describe that as an observation, never as "no evidence of
/// life", and it may still offer `mission abort`.
#[test]
fn mission_status_recorded_session_end_describes_an_observation_not_an_absence() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_running_mission(home.path(), "recorded-end-e2e", "p1", now - 25 * 60);

    let day = darkmux_flow::day_utc_now();
    fs::write(
        flows.path().join(format!("{day}.jsonl")),
        serde_json::json!({
            "ts": "2024-01-01T09:00:00Z",
            "action": "session.end",
            "session_id": "e2e-crashed-session",
            "mission_id": "recorded-end-e2e",
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .args(["mission", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let m = mission_drift(&board, "recorded-end-e2e");
    let drifts = m["drift"].as_array().unwrap();
    let hit = drifts
        .iter()
        .find(|d| d["kind"] == "running-phase-execution-dead")
        .unwrap_or_else(|| panic!("no running-phase-execution-dead drift for a recorded session.end: {m}"));
    let detail = hit["detail"].as_str().unwrap().to_lowercase();
    assert!(
        detail.contains("recorded") && detail.contains("ending"),
        "must describe the POSITIVE observation: {detail}"
    );
    assert!(
        !detail.contains("no evidence of life"),
        "a recorded end is a fact, not the same claim as silence: {detail}"
    );
    let suggest: Vec<&str> = hit["suggest"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    assert!(
        // flow-action-guard:allow — the CLI verb, not an action
        suggest.iter().any(|s| s.contains("mission abort")),
        "a positively recorded end is a reasonable abort case: {suggest:?}"
    );
}

/// (#2682 fix-pass round 2, CONSIDER) The third evidence variant,
/// `StaleNoTerminal` — a session that really did start and never announced
/// an ending, past the staleness budget. It had unit coverage only; the
/// other two were pinned end-to-end. This is also the ONE variant that is
/// genuinely the "SIGKILLed mission still reads clean" shape #2682 was
/// filed over, so its end-to-end absence was the least comfortable of the
/// three.
///
/// Doubles as the HUMAN-RENDER assertion (round 2's second CONSIDER):
/// every other assertion in this family reads `--json`, and mutating
/// `src/mission_status.rs`'s drift-render loop to print nothing left the
/// whole suite green. The second half of this test runs the same fixture
/// WITHOUT `--json` and requires the warning line and the copy-pasteable
/// command to actually reach stdout.
///
/// (MUST FIX 2) Budget pinned like its siblings, though this one would
/// survive without it: the verdict is an idle distance measured against
/// `stale_after_ms()`, and the pin says so — the 2024 stamp below happens
/// to be past any budget a person would set, which is luck, not a property
/// the fixture states.
#[test]
fn mission_status_stale_session_with_no_terminal_drifts_and_renders_for_a_human() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_running_mission(home.path(), "stale-session-e2e", "p1", now - 25 * 60);

    // A `dispatch start` bookend with NO terminal ever landing, stamped far
    // enough back that it is stale under any budget — a fixed past stamp
    // rather than arithmetic on `now`, so nothing here can land on the
    // wrong side of a UTC midnight while the suite runs.
    let day = darkmux_flow::day_utc_now();
    fs::write(
        flows.path().join(format!("{day}.jsonl")),
        serde_json::json!({
            "ts": "2024-01-01T09:00:00Z",
            "action": "dispatch.start",
            "session_id": "e2e-stale-session",
            "mission_id": "stale-session-e2e",
            "handle": "coder",
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    let m = mission_drift(&board, "stale-session-e2e");
    let drifts = m["drift"].as_array().unwrap();
    let hit = drifts
        .iter()
        .find(|d| d["kind"] == "running-phase-execution-dead")
        .unwrap_or_else(|| panic!("no running-phase-execution-dead drift for a started, never-terminated session: {m}"));
    let detail = hit["detail"].as_str().unwrap().to_lowercase();
    assert!(
        detail.contains("no evidence of life") || detail.contains("no terminal record"),
        "the one variant the fixed wording was always accurate for: {detail}"
    );
    let suggest: Vec<&str> = hit["suggest"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    assert!(
        // flow-action-guard:allow — the CLI verb, not an action
        suggest.iter().any(|s| s.contains("mission abort")),
        "a genuinely stale session is a real abort case: {suggest:?}"
    );

    // ── the human board, same fixture ──────────────────────────────────
    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{}", String::from_utf8_lossy(&human.stderr));
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_out.contains("no terminal record seen"),
        "the drift's own sentence must reach the human board, not just --json:\n{human_out}"
    );
    assert!(
        human_out.contains("darkmux mission abort stale-session-e2e"),
        "the copy-pasteable reconcile command must reach the human board:\n{human_out}"
    );
}

// ── (#2682 round 4) the three row-groups this round closed, end-to-end ───
//
// Same discipline as the block above, for the same reason: every rule here
// is ALSO covered by unit tests inside `src/mission_status.rs` /
// `crates/darkmux-serve/src/runs.rs` that hand-build their inputs, and
// #2689 measured that disconnecting `run()`'s own lookup entirely left 93
// of those green. These go through the REAL subprocess. Each one asserts
// the OTHER surface's reading first, so what follows measures a known
// disagreement rather than an empty board.

/// Writes `mission.json` + one `phases/<id>.json` per entry, at any mission
/// status and any phase statuses — the general form of
/// `write_running_mission` above. Pure static JSON: no `mission launch`, no
/// dispatch, no container, no model, no network.
fn write_mission_with_phases(
    home: &std::path::Path,
    mission_id: &str,
    mission_status: &str,
    phases: &[(&str, &str)],
    started_ts: u64,
) {
    let mission_dir = home.join("missions").join(mission_id);
    fs::create_dir_all(mission_dir.join("phases")).unwrap();
    fs::write(
        mission_dir.join("mission.json"),
        serde_json::json!({
            "id": mission_id,
            "description": "round-4 e2e fixture",
            "status": mission_status,
            "phase_ids": phases.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
            "created_ts": started_ts,
            "started_ts": started_ts,
        })
        .to_string(),
    )
    .unwrap();
    for (phase_id, phase_status) in phases {
        fs::write(
            mission_dir.join("phases").join(format!("{phase_id}.json")),
            serde_json::json!({
                "id": phase_id,
                "mission_id": mission_id,
                "description": "round-4 e2e phase",
                "status": phase_status,
                "created_ts": started_ts,
                "started_ts": started_ts,
                "task_ids": [],
            })
            .to_string(),
        )
        .unwrap();
    }
}

/// The `status` field of `darkmux run list --json --all`'s row for `id`.
fn run_list_status(home: &std::path::Path, flows: &std::path::Path, id: &str) -> String {
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_FLOWS_DIR", flows)
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["run", "list", "--json", "--all"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let runs: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    runs["runs"]
        .as_array()
        .expect("run list --json always emits a runs array")
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no run row for {id}: {runs}"))["status"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The drift `kind`s `darkmux mission status --json` renders for `id`.
fn board_drift_kinds(home: &std::path::Path, flows: &std::path::Path, id: &str) -> Vec<String> {
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_FLOWS_DIR", flows)
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    mission_drift(&board, id)["drift"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["kind"].as_str().unwrap().to_string())
        .collect()
}

/// (#2682 round 4) A CLOSED mission still holding a `Running` phase — ten
/// of the disagreement rows. `run list` reads it `abandoned`; the board used
/// to say nothing, on #1463's "no longer a reachable state" claim, which is
/// true of the happy path only (`reconcile_mission_phases_terminal` swallows
/// every failure and the mission is saved `Finalized` regardless).
#[test]
fn mission_status_names_a_closed_mission_that_still_holds_an_open_phase() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap(); // no flow records needed
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_mission_with_phases(
        home.path(),
        "closed-open-phase-e2e",
        "finalized",
        &[("p1", "running")],
        now - 25 * 60,
    );

    assert_eq!(
        run_list_status(home.path(), flows.path(), "closed-open-phase-e2e"),
        "abandoned",
        "fixture premise: `run list` must genuinely disagree, or the board's new drift below \
         proves nothing"
    );
    assert_eq!(
        board_drift_kinds(home.path(), flows.path(), "closed-open-phase-e2e"),
        vec!["mission-terminal-open-phase"],
    );

    // The human board, same fixture: the sentence AND the copy-pasteable
    // per-phase reconcile command both have to reach it.
    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{}", String::from_utf8_lossy(&human.stderr));
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_out.contains("never reached a terminal status"),
        "the drift's own sentence must reach the human board:\n{human_out}"
    );
    assert!(
        human_out.contains("darkmux mission abort closed-open-phase-e2e --phase p1"),
        "the copy-pasteable reconcile command must reach the human board:\n{human_out}"
    );

    // The healthy neighbor, one field away: the same closed mission with its
    // phase reconciled draws nothing at all.
    let ok = TempDir::new().unwrap();
    write_mission_with_phases(
        ok.path(),
        "closed-reconciled-e2e",
        "finalized",
        &[("p1", "complete")],
        now - 25 * 60,
    );
    assert!(
        board_drift_kinds(ok.path(), flows.path(), "closed-reconciled-e2e").is_empty(),
        "a properly reconciled Finalized mission must stay clean"
    );
}

/// (#2682 round 4) An ACTIVE mission whose phases are ALL terminal and none
/// completed — three of the disagreement rows. `done-not-finalized`
/// deliberately excludes it (its sentence is "the mission looks done", which
/// this shape is not), so nothing said anything at all.
#[test]
fn mission_status_names_an_open_mission_whose_phases_all_ended_without_completing() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_mission_with_phases(
        home.path(),
        "nothing-complete-e2e",
        "active",
        &[("p1", "abandoned"), ("p2", "abandoned")],
        now - 25 * 60,
    );

    assert_eq!(
        run_list_status(home.path(), flows.path(), "nothing-complete-e2e"),
        "abandoned",
        "fixture premise: `run list` must genuinely disagree with the board's old silence"
    );
    assert_eq!(
        board_drift_kinds(home.path(), flows.path(), "nothing-complete-e2e"),
        vec!["all-phases-terminal-none-complete"],
    );

    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "60")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    assert!(human.status.success(), "{}", String::from_utf8_lossy(&human.stderr));
    let human_out = String::from_utf8_lossy(&human.stdout);
    assert!(
        human_out.contains("none completed (2 of 2 abandoned)"),
        "the drift's own sentence must reach the human board:\n{human_out}"
    );
    assert!(
        !human_out.contains("looks done"),
        "and it must NOT borrow `done-not-finalized`'s wording:\n{human_out}"
    );

    // The healthy neighbor: ONE completed phase moves the mission to the
    // rule whose sentence actually fits it, and the two never both fire.
    let mixed = TempDir::new().unwrap();
    write_mission_with_phases(
        mixed.path(),
        "mixed-outcome-e2e",
        "active",
        &[("p1", "abandoned"), ("p2", "complete")],
        now - 25 * 60,
    );
    assert_eq!(
        board_drift_kinds(mixed.path(), flows.path(), "mixed-outcome-e2e"),
        vec!["done-not-finalized"],
    );
}

// ── (#2300) growth: a step's OUTPUT grows tasks into the graph ───────────
//
// The invariant under test is the SEAM, not any one mission: phase 1 writes
// a JSON artifact and returns its path as the step's `output`; phase 2
// declares a `grow` template naming phase 1's task; the launcher reads that
// artifact at the phase boundary and mints one copy of the template per
// item. Everything here is `procedural.shell`/`procedural.noop`, so no
// model, no container and no network is involved.

/// Writes a two-phase config where `plan-task` emits `units` and
/// `unit-task` grows over them. Returns (home, flows) tempdirs.
fn grow_fixture(units_json: &str, config_extra: &str) -> (TempDir, TempDir, std::path::PathBuf) {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let plan_path = home.path().join("plan.json");
    fs::write(&plan_path, units_json).unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // `procedural.shell`'s output is the command's stdout, so echoing the
    // path IS "the step's output is a path to a JSON file" — the contract
    // every producing step honors (`crawl.plan` writes `plan/<rule>.json`
    // and returns that path).
    let config_json = format!(
        r#"{{
        "id": "grow-test",
        "name": "Grow Test",
        "schema_version": "3.2",
        "phases": [
          {{
            "id": "plan",
            "tasks": [{{
              "id": "plan-task",
              "steps": [{{
                "id": "plan-step",
                "kind": "procedural.shell",
                "config": {{ "command": "echo {plan}" }}
              }}]
            }}]
          }},
          {{
            "id": "units",
            "tasks": [{{
              "id": "unit-task",
              "depends_on": ["plan-task"],
              "grow": {{
                "from": "plan-task",
                "items": "units",
                "id": "{{{{item.id}}}}",
                "config": {{ "output": "{{{{item.rule}}}}:{{{{item.id}}}}" }}
              }},
              "steps": [{{ "id": "unit-step", "kind": "procedural.noop", "config": {{}} }}]
            }}]
          }}
        ]{extra}
    }}"#,
        plan = plan_path.display(),
        extra = config_extra,
    );
    fs::write(config_dir.join("grow-test.json"), config_json).unwrap();
    (home, flows, plan_path)
}

fn launch_grow(home: &TempDir, flows: &TempDir) -> std::process::Output {
    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "grow-test"])
        .output()
        .unwrap()
}

fn one_mission_dir(home: &TempDir) -> std::path::PathBuf {
    let missions = home.path().join("missions");
    let mut entries: Vec<_> = fs::read_dir(&missions)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    entries.sort();
    assert_eq!(entries.len(), 1, "expected exactly one minted mission: {entries:?}");
    entries.pop().unwrap()
}

fn phase_record(mission_dir: &std::path::Path, phase_id: &str) -> serde_json::Value {
    let path = mission_dir.join("phases").join(format!("{phase_id}.json"));
    serde_json::from_str(
        &fs::read_to_string(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display())),
    )
    .unwrap()
}

fn flow_actions(flows: &TempDir) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for entry in fs::read_dir(flows.path()).unwrap().filter_map(|e| e.ok()) {
        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                out.push(v);
            }
        }
    }
    out
}

/// The run's row as `darkmux run list --json` (and the runs board, the same
/// `build_runs`) states it, over the run's own darkmux root and flows.
fn run_list_row(home: &TempDir, flows: &TempDir, id: &str) -> serde_json::Value {
    let out = darkmux_cmd()
        .args(["run", "list", "--json", "--all"])
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env_remove("DARKMUX_REDIS_URL")
        .output()
        .unwrap();
    assert!(out.status.success(), "run list --json failed: {}", String::from_utf8_lossy(&out.stderr));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    json["runs"]
        .as_array()
        .expect("run list --json always emits a runs array")
        .iter()
        .find(|r| r["id"] == id)
        .cloned()
        .unwrap_or_else(|| panic!("no run list row for {id}: {json}"))
}

/// The `stop_reason` each `action` record names (`Null` where none).
fn stops_named(records: &[serde_json::Value], action: &str) -> Vec<serde_json::Value> {
    records.iter().filter(|r| r["action"] == action).map(|r| r["payload"]["stop_reason"].clone()).collect()
}

#[test]
fn mission_launch_grows_one_task_per_plan_unit_with_provenance() {
    let (home, flows, plan_path) = grow_fixture(
        r#"{"units":[{"id":"u-1","rule":"r"},{"id":"u-2","rule":"r"}]}"#,
        "",
    );
    let out = launch_grow(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "launch failed\nstdout:\n{stdout}\nstderr:\n{stderr}");

    let dir = one_mission_dir(&home);
    // Phase ids are composed from the real mission id at mint, so the
    // grown phase's directory name is `<mission id>-units`, not `units`.
    let mission_id = dir.file_name().unwrap().to_string_lossy().to_string();
    let grown_phase = format!("{mission_id}-units");
    // Two grown tasks on disk, in the GROWN phase, one per unit.
    for unit in ["u-1", "u-2"] {
        let task = dir.join("tasks").join(&grown_phase).join(format!("unit-task-{unit}.json"));
        assert!(task.is_file(), "missing grown task record {}\n{stdout}", task.display());
        let step_path = dir.join("steps").join(&grown_phase).join(format!("unit-step-{unit}.json"));
        let step: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&step_path).unwrap()).unwrap();
        assert_eq!(step["config"]["output"], serde_json::json!(format!("r:{unit}")), "step: {step}");
        assert_eq!(step["config"]["grown_from"]["task"], serde_json::json!("plan-task"));
        assert_eq!(step["config"]["grown_from"]["item"], serde_json::json!(unit));
        assert_eq!(step["status"], serde_json::json!("complete"), "the grown step must RUN: {step}");
    }
    // The template itself is never minted.
    assert!(
        !dir.join("tasks").join(&grown_phase).join("unit-task.json").is_file(),
        "the `grow` template must not be minted as a task of its own"
    );

    // (#2300) The phase record names the tasks it owns — the declared ids
    // at mint, the grown ids appended at the boundary. `crawl_launch.rs`
    // has always written this field; the generic launcher does now too.
    let plan_phase = phase_record(&dir, &format!("{mission_id}-plan"));
    assert_eq!(
        plan_phase["task_ids"],
        // The placeholder-prefix rule rewrites `plan-task` (prefixed by the
        // document phase id `plan`) into `<real phase id>-task`.
        serde_json::json!([format!("{mission_id}-plan-task")]),
        "the producing phase lists its declared task: {plan_phase}"
    );
    let units_phase = phase_record(&dir, &grown_phase);
    let listed = units_phase["task_ids"].as_array().expect("task_ids is a list");
    assert_eq!(
        listed.len(),
        2,
        "the grown phase lists exactly its grown tasks (the template is not one): {units_phase}"
    );
    for unit in ["u-1", "u-2"] {
        assert!(
            listed.contains(&serde_json::json!(format!("unit-task-{unit}"))),
            "missing grown id in task_ids: {units_phase}"
        );
    }
    assert!(
        !listed.contains(&serde_json::json!("unit-task")),
        "the `grow` template must never be listed as a task: {units_phase}"
    );

    // graph-report.json carries the growth event.
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("graph-report.json")).unwrap()).unwrap();
    let grown = report["grown"].as_array().expect("graph-report has a `grown` section");
    assert_eq!(grown.len(), 1, "report: {report}");
    assert_eq!(grown[0]["from"], serde_json::json!("plan-task"));
    assert_eq!(grown[0]["task_template"], serde_json::json!("unit-task"));
    assert_eq!(grown[0]["items"], serde_json::json!(2));
    // (#2310 swarm F / S2-2) `source` is the PRODUCING STEP's id — one
    // meaning on every arm, and never the absolute host path #2301 put
    // here (this same struct rides the fleet stream as
    // `mission.grow.source`). `plan_path` is still reachable: it is that
    // step's own `output`.
    let grown_source = grown[0]["source"].as_str().expect("`source` is a string");
    assert!(
        !grown_source.starts_with('/') && grown_source != plan_path.display().to_string(),
        "`source` must be a step id, not a host path: {grown_source}"
    );
    assert!(grown_source.contains("plan-step"), "`source` names the producing STEP: {grown_source}");
    assert!(grown[0]["source_path"].is_null(), "the old key is renamed, not aliased");
    assert_eq!(grown[0]["minted"].as_array().unwrap().len(), 2);

    // One `mission.grow` flow record naming the same facts.
    let records = flow_actions(&flows);
    let grow_records: Vec<_> = records.iter().filter(|r| r["action"] == "mission.grow").collect();
    assert_eq!(grow_records.len(), 1, "records: {records:?}");
    let payload = &grow_records[0]["payload"];
    assert_eq!(payload["from"], serde_json::json!("plan-task"));
    assert_eq!(payload["items"], serde_json::json!(2));
    assert_eq!(payload["minted"].as_array().unwrap().len(), 2);
    assert!(
        payload.get("reason").is_none(),
        "`reason` is omitted, never null, when the growth minted something: {payload}"
    );

    // `mission status` names the growth.
    let status = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .args(["mission", "status"])
        .output()
        .unwrap();
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_out.contains("grew 2 task(s) from `plan-task`"),
        "mission status must name the growth, got:\n{status_out}"
    );
}

#[test]
fn mission_launch_grows_nothing_from_an_empty_plan_and_still_completes() {
    let (home, flows, _) = grow_fixture(r#"{"units":[]}"#, "");
    let out = launch_grow(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "an empty plan is a real outcome, not a failure:\n{stdout}");
    assert!(
        stdout.contains("grew nothing") && stdout.contains("grew_nothing"),
        "the zero-item outcome must be named, got:\n{stdout}"
    );
    let dir = one_mission_dir(&home);
    let mission_id = dir.file_name().unwrap().to_string_lossy().to_string();
    let grown_dir = dir.join("tasks").join(format!("{mission_id}-units"));
    assert!(
        !grown_dir.exists() || fs::read_dir(&grown_dir).unwrap().next().is_none(),
        "zero items must mint zero tasks"
    );
    // (#2300) The phase must read `complete`, not `abandoned`. A phase with
    // no steps is invisible to the step-driven lazy start/close, so without
    // an explicit completion it sits Planned all run and the #1504 finalize
    // backstop sweeps it to Abandoned — recording a failure where the plan
    // simply planned nothing.
    let units_phase = phase_record(&dir, &format!("{mission_id}-units"));
    assert_eq!(
        units_phase["status"],
        serde_json::json!("complete"),
        "a phase that grew nothing must COMPLETE: {units_phase}"
    );
    assert!(
        !stdout.contains("reconciled to Abandoned"),
        "no backstop reconcile warning may print for a phase that legitimately grew nothing:\n{stdout}"
    );
    let records = flow_actions(&flows);
    let grow = records.iter().find(|r| r["action"] == "mission.grow").expect("a grow record");
    assert_eq!(grow["payload"]["reason"], serde_json::json!("grew_nothing"), "{grow}");
    assert_eq!(grow["payload"]["items"], serde_json::json!(0));
}

#[test]
fn mission_launch_fails_loudly_when_the_producer_output_is_not_a_json_path() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // The producing step completes fine — it just echoes a path that does
    // not exist. A silent zero-task growth here is exactly the failure the
    // retired `expand` primitive shipped; this must be an error naming the
    // task AND the path.
    let config_json = r#"{
        "id": "grow-test",
        "name": "Grow Test",
        "schema_version": "3.2",
        "phases": [
          { "id": "plan", "tasks": [{ "id": "plan-task", "steps": [
              { "id": "plan-step", "kind": "procedural.shell",
                "config": { "command": "echo /nope/not-a-plan.json" } }]}]},
          { "id": "units", "tasks": [{ "id": "unit-task", "depends_on": ["plan-task"],
              "grow": { "from": "plan-task", "items": "units", "id": "{{item.id}}", "config": {} },
              "steps": [{ "id": "unit-step", "kind": "procedural.noop", "config": {} }]}]}
        ]
    }"#;
    fs::write(config_dir.join("grow-test.json"), config_json).unwrap();

    let out = launch_grow(&home, &flows);
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.status.success(), "a missing artifact must fail the run, got:\n{combined}");
    assert!(
        combined.contains("unit-task") && combined.contains("/nope/not-a-plan.json"),
        "the error must name the task and the path, got:\n{combined}"
    );
}

/// (F10, 5.0 dogfood) Every planning step errored, so no unit grew and nothing
/// was done, yet a later `deliver` step still completed. That ended `degraded`
/// with exit 0; a run that did none of its work is an error.
#[test]
fn a_run_whose_planning_errored_and_grew_nothing_is_an_error_not_degraded() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("plan-fails.json"),
        r#"{
        "id": "plan-fails",
        "name": "Plan Fails",
        "schema_version": "3.2",
        "outcome_from": "deliver",
        "phases": [
          { "id": "plan", "tasks": [{ "id": "plan-task", "steps": [
              { "id": "plan-step", "kind": "procedural.shell", "config": { "command": "exit 3" } }]}]},
          { "id": "units", "tasks": [{ "id": "unit-task", "depends_on": ["plan-task"],
              "grow": { "from": "plan-task", "items": "units", "id": "{{item.id}}", "config": {} },
              "steps": [{ "id": "unit-step", "kind": "procedural.noop", "config": {} }]}]},
          { "id": "report", "tasks": [{ "id": "deliver", "steps": [
              { "id": "deliver-step", "kind": "procedural.noop", "config": {} }]}]}
        ]
    }"#,
    )
    .unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "plan-fails"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let dir = one_mission_dir(&home);
    let steps = probe_steps(&dir);
    // Step ids carry the minted mission id as a prefix.
    let status_of = |suffix: &str| {
        steps.iter().find(|(id, _)| id.ends_with(suffix)).map(|(_, v)| v.0.clone()).unwrap_or_default()
    };
    assert_eq!(status_of("plan-step"), "error", "precondition: {steps:#?}\n{stdout}");
    assert_eq!(status_of("deliver-step"), "complete", "precondition: delivery still ran: {steps:#?}\n{stdout}");
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    assert_eq!(envelope["status"], serde_json::json!("error"), "nothing was done: {envelope}");
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(stdout.contains("finished error"), "the summary names the decided status:\n{stdout}");
}

// ── (#2310 fix-loop packet C) scheduler semantics under failure ─────────
//
// The probe config the #2310 backend review (findings S4-1/S4-2/S4-3,
// C1/C4) reproduced its end state from, as a fixture. Three phases, a
// deliberate failure in the first, and dependents in the SECOND that reach
// back across the phase boundary into it — the shape every built-in config
// (`review.json`, `crawl.json`) actually has, and the one the per-phase
// scheduler split (#2300) broke. Everything is `procedural.shell` /
// `procedural.noop`: no model, no container, no network.
//
//   p1  t-fail    s-fail (`exit 3`) → s-after            (two steps)
//   p2  t-dep     depends_on t-fail                       (default run_on)
//       t-chain   depends_on t-dep                        (default run_on)
//       t-dep2    depends_on t-fail, run_on complete+error
//       t-chain-err depends_on t-dep2 AND t-chain, run_on complete+error
//   p3  t-deliver (no depends_on)
//
// Expected AFTER the packet: t-chain-err RUNS; s-dep/s-chain are Abandoned
// naming s-fail; s-dep2 receives s-fail's reason as its input; no step is
// left Planned/Running under a terminal mission; p1/p2 close Abandoned on
// disk AND in the envelope.

/// `deliver_command` is the shell body of p3's delivering step — `"true"`
/// for the ordinary probe, `"exit 1"` for the C5 exit-code case.
fn fail_probe_fixture(deliver_command: &str) -> (TempDir, TempDir) {
    fail_probe_fixture_with(deliver_command, "")
}

/// `deliver_extra` is spliced into p3's `t-deliver` object — the
/// review shape is `"depends_on": [...], "run_on": ["complete","error"],`
/// naming a task in an EARLIER phase.
fn fail_probe_fixture_with(deliver_command: &str, deliver_extra: &str) -> (TempDir, TempDir) {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = format!(
        r#"{{
        "id": "fail-probe",
        "name": "Fail Probe",
        "schema_version": "3.4",
        "outcome_from": "t-deliver",
        "phases": [
          {{
            "id": "p1",
            "tasks": [{{
              "id": "t-fail",
              "steps": [
                {{ "id": "s-fail", "kind": "procedural.shell", "config": {{ "command": "echo boom >&2; exit 3" }} }},
                {{ "id": "s-after", "kind": "procedural.noop", "config": {{}} }}
              ]
            }}]
          }},
          {{
            "id": "p2",
            "tasks": [
              {{ "id": "t-dep", "depends_on": ["t-fail"],
                 "steps": [{{ "id": "s-dep", "kind": "procedural.noop", "config": {{}} }}] }},
              {{ "id": "t-chain", "depends_on": ["t-dep"],
                 "steps": [{{ "id": "s-chain", "kind": "procedural.noop", "config": {{}} }}] }},
              {{ "id": "t-dep2", "depends_on": ["t-fail"], "run_on": ["complete", "error"],
                 "steps": [{{ "id": "s-dep2", "kind": "procedural.shell",
                              "config": {{ "command": "echo dep2-saw:${{DARKMUX_STEP_INPUT_T_FAIL:-none}}" }} }}] }},
              {{ "id": "t-chain-err", "depends_on": ["t-dep2", "t-chain"], "run_on": ["complete", "error"],
                 "steps": [{{ "id": "s-chain-err", "kind": "procedural.shell",
                              "config": {{ "command": "echo chain-err-ran" }} }}] }}
            ]
          }},
          {{
            "id": "p3",
            "tasks": [{{
              "id": "t-deliver", {deliver_extra}
              "steps": [{{ "id": "s-deliver", "kind": "procedural.shell",
                           "config": {{ "command": "{deliver}" }} }}]
            }}]
          }}
        ]
    }}"#,
        deliver = deliver_command,
        deliver_extra = deliver_extra,
    );
    fs::write(config_dir.join("fail-probe.json"), config_json).unwrap();
    (home, flows)
}

fn launch_fail_probe(home: &TempDir, flows: &TempDir) -> std::process::Output {
    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "fail-probe"])
        .output()
        .unwrap()
}

/// Every persisted step of the mission, keyed by step id (ids are unique
/// across phases in this fixture), as `(status, output)`.
fn probe_steps(dir: &std::path::Path) -> BTreeMap<String, (String, String)> {
    let mut out = BTreeMap::new();
    let steps_root = dir.join("steps");
    for phase_dir in fs::read_dir(&steps_root).unwrap().filter_map(|e| e.ok()) {
        if !phase_dir.path().is_dir() {
            continue;
        }
        for f in fs::read_dir(phase_dir.path()).unwrap().filter_map(|e| e.ok()) {
            let Ok(text) = fs::read_to_string(f.path()) else { continue };
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            out.insert(
                v["id"].as_str().unwrap().to_string(),
                (
                    v["status"].as_str().unwrap_or("?").to_string(),
                    v["output"].as_str().unwrap_or("").to_string(),
                ),
            );
        }
    }
    out
}

fn probe_mission_and_phases(
    home: &TempDir,
) -> (std::path::PathBuf, String, serde_json::Value, BTreeMap<String, String>) {
    let dir = one_mission_dir(home);
    let mission_id = dir.file_name().unwrap().to_string_lossy().to_string();
    let mission: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("mission.json")).unwrap()).unwrap();
    let mut phases = BTreeMap::new();
    for p in ["p1", "p2", "p3"] {
        let path = dir.join("phases").join(format!("{mission_id}-{p}.json"));
        if let Ok(text) = fs::read_to_string(&path) {
            let v: serde_json::Value = serde_json::from_str(&text).unwrap();
            phases.insert(p.to_string(), v["status"].as_str().unwrap_or("?").to_string());
        }
    }
    (dir, mission_id, mission, phases)
}

/// (#2310 swarm F, from the C2 post-merge review) A run whose declared
/// work was ABANDONED — never ran, and never will — must not read
/// "clean, 0 errored". `t-forward` sits in p1 and depends FORWARD on
/// `t-late` in p2 with `run_on: ["error"]`; `t-late` completes, so
/// `t-forward`'s condition can never be met and the phase-exit sweep
/// abandons it. Nothing errors, so before this fix `build_envelope`
/// reported `status: clean`, `errored_steps: []` and a summary line
/// saying `1 step(s) complete, 0 errored` on a run that silently dropped
/// half of what the config declared.
fn forward_edge_fixture() -> (TempDir, TempDir) {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("forward-probe.json"),
        r#"{
        "id": "forward-probe",
        "name": "Forward Probe",
        "schema_version": "3.4",
        "phases": [
          {
            "id": "p1",
            "tasks": [{
              "id": "t-forward",
              "depends_on": ["t-late"],
              "run_on": ["error"],
              "steps": [{ "id": "s-forward", "kind": "procedural.noop", "config": {} }]
            }]
          },
          {
            "id": "p2",
            "tasks": [{
              "id": "t-late",
              "steps": [{ "id": "s-late", "kind": "procedural.shell",
                          "config": { "command": "echo late-ran" } }]
            }]
          }
        ]
    }"#,
    )
    .unwrap();
    (home, flows)
}

#[test]
fn an_abandoned_declared_step_makes_the_run_degraded_never_clean() {
    let (home, flows) = forward_edge_fixture();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "forward-probe"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let dir = one_mission_dir(&home);
    let steps = probe_steps(&dir);

    // Precondition — the fixture must actually produce the shape under
    // test: one completed step, one ABANDONED step, nothing errored.
    assert_eq!(steps["s-late"].0, "complete", "steps: {steps:#?}\n{stdout}");
    assert_eq!(
        steps["s-forward"].0, "abandoned",
        "the forward edge's run_on can never be met, so its step must abandon: {steps:#?}\n{stdout}"
    );
    assert!(
        steps.values().all(|(status, _)| status != "error"),
        "the fixture must contain NO errored step, or it proves nothing: {steps:#?}"
    );

    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    assert_eq!(
        envelope["status"],
        serde_json::json!("degraded"),
        "declared work that never ran is not a clean run: {envelope}"
    );
    let abandoned = envelope["payload"]["abandoned_steps"]
        .as_array()
        .unwrap_or_else(|| panic!("the envelope must name its abandoned steps: {envelope}"));
    assert!(
        abandoned.iter().any(|v| v.as_str().is_some_and(|s| s.contains("s-forward"))),
        "the abandoned step must be named: {envelope}"
    );
    let warnings = envelope["warnings"].as_array().cloned().unwrap_or_default();
    assert!(
        warnings.iter().any(|w| w.as_str().is_some_and(|s| s.contains("never ran"))),
        "the warning must count the steps that never ran: {envelope}"
    );
    assert!(
        stdout.contains("1 never ran"),
        "the run summary line must count what never ran, got:\n{stdout}"
    );
}

/// The fail probe's own envelope: it abandons three steps (`s-after`,
/// `s-dep`, `s-chain`) alongside its errored one, and every one of them
/// must be counted rather than silently dropped from the tally.
#[test]
fn fail_probe_envelope_counts_its_abandoned_steps_too() {
    let (home, flows) = fail_probe_fixture("true");
    let _ = launch_fail_probe(&home, &flows);
    let dir = one_mission_dir(&home);
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    let abandoned: Vec<&str> = envelope["payload"]["abandoned_steps"]
        .as_array()
        .expect("abandoned_steps")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    for want in ["s-after", "s-dep", "s-chain"] {
        assert!(
            abandoned.iter().any(|id| id.contains(want)),
            "`{want}` abandoned on disk but missing from the envelope: {envelope}"
        );
    }
    assert_eq!(envelope["status"], serde_json::json!("degraded"), "{envelope}");
}

/// (#2310 fix-loop C1 / S4-2) A later phase's task that declares
/// `run_on: ["complete","error"]` on a dependency that errored in an
/// EARLIER phase RUNS, and its default-`run_on` siblings are
/// cascade-abandoned with the originating step named. Before this packet
/// `run_step_graph` ran once per phase over only the phases entered so
/// far, so `cascade_abandon` never reached p2 and
/// `dependency_satisfies_run_on` saw a still-`Planned` t-fail: s-dep,
/// s-chain, s-dep2 and s-chain-err all sat `Planned` forever (s-dep2 ran
/// only because its OWN readiness came from a Planned dependency it never
/// waited on — and t-chain-err never ran at all).
#[test]
fn fail_probe_cross_phase_cascade_and_run_on_error() {
    let (home, flows) = fail_probe_fixture("true");
    let out = launch_fail_probe(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (_dir, _mid, _mission, _phases) = probe_mission_and_phases(&home);
    let steps = probe_steps(&one_mission_dir(&home));

    assert_eq!(steps["s-fail"].0, "error", "steps: {steps:#?}");
    // The run_on-error chain gets a real chance to run, across the phase
    // boundary, both hops.
    assert_eq!(steps["s-dep2"].0, "complete", "s-dep2 must run\n{stdout}\n{stderr}");
    assert_eq!(
        steps["s-chain-err"].0, "complete",
        "t-chain-err must run once its own run_on-error dependency reaches a terminal \
         status\nsteps: {steps:#?}\n{stdout}\n{stderr}"
    );
    // The errored task's OWN later step is stranded, never abandoned by the
    // cascade (that is deliberately outside its domain — see
    // `cascade_abandon`'s doc) — the phase-exit sweep terminalizes it, and
    // names the task's own failure so the operator reads the cause off the
    // step itself rather than a bare "never started".
    assert_eq!(steps["s-after"].0, "abandoned", "steps: {steps:#?}");
    assert!(
        steps["s-after"].1.contains("s-fail"),
        "the stranded step must name its own task's failure: {:?}",
        steps["s-after"].1
    );

    // The default-run_on chain is abandoned, naming the ORIGINATING step.
    for id in ["s-dep", "s-chain"] {
        assert_eq!(steps[id].0, "abandoned", "{id} must be Abandoned\nsteps: {steps:#?}");
        assert!(
            steps[id].1.contains("s-fail"),
            "{id}'s output must name the originating step: {:?}",
            steps[id].1
        );
    }
}

/// (#2310 fix-loop C3 / S4-3 / #2352 item 2) An errored MULTI-step task
/// forwards the output of the step that made it terminal — not
/// `step_ids.last()`, which for `t-fail` is the never-run `s-after`.
#[test]
fn fail_probe_forwards_the_errored_steps_output_to_a_run_on_error_dependent() {
    let (home, flows) = fail_probe_fixture("true");
    let out = launch_fail_probe(&home, &flows);
    let steps = probe_steps(&one_mission_dir(&home));
    let dep2_output = &steps["s-dep2"].1;
    assert!(
        dep2_output.contains("exited with") || dep2_output.contains("boom"),
        "s-dep2 must receive s-fail's own failure text as its `t-fail` input, got {dep2_output:?}\n\
         stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// (#2310 fix-loop C2 / S4-1) The whole-run invariant: a terminal mission
/// never persists a non-terminal step, and the envelope's per-phase
/// outcomes equal the phase records on disk.
#[test]
fn fail_probe_terminal_mission_has_no_non_terminal_step_and_envelope_matches_disk() {
    let (home, flows) = fail_probe_fixture("true");
    let _ = launch_fail_probe(&home, &flows);
    let (dir, _mid, mission, phases) = probe_mission_and_phases(&home);
    let steps = probe_steps(&dir);

    assert_eq!(mission["status"], serde_json::json!("finalized"), "mission: {mission}");
    let live: Vec<_> = steps
        .iter()
        .filter(|(_, (status, _))| status == "planned" || status == "running")
        .collect();
    assert!(live.is_empty(), "terminal mission still holds non-terminal steps: {live:#?}");

    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    for phase in envelope["phases"].as_array().unwrap() {
        let real_id = phase["phase_id"].as_str().unwrap();
        let short = real_id.rsplit('-').next().unwrap().to_string();
        // (#2406) `Degraded` drives the SAME lifecycle terminal `Complete`
        // does — `PhaseStatus` has no third terminal to persist it as (see
        // `crew::envelope::PhaseOutcomeKind`'s own doc). Before #2406 this
        // match only knew Complete/else-Abandoned, which is exactly the
        // over-collapse the fixture below caught: p2 has a genuine mix (2
        // of 4 steps completed, 2 cascade-abandoned) that the pre-#2406
        // rule read straight to Abandoned on disk — this real end-to-end
        // fixture is independent proof the bug was reachable outside the
        // review pipeline too.
        let want = match phase["outcome"].as_str().unwrap() {
            "Complete" | "complete" | "Degraded" | "degraded" => "complete",
            _ => "abandoned",
        };
        assert_eq!(
            phases.get(&short).map(String::as_str),
            Some(want),
            "envelope says {want} for `{short}` but disk says {:?}\nenvelope: {envelope}",
            phases.get(&short)
        );
    }
    // p1 errored with nothing else completing in it: Abandoned, unchanged
    // by #2406 (the "nothing complete" case).
    assert_eq!(phases.get("p1").map(String::as_str), Some("abandoned"), "{phases:#?}");
    // (#2406) p2's default `run_on` chain cascade-abandoned TWO steps, but
    // TWO OTHER steps in the same phase completed for real
    // (`s-chain-err`/`s-deliver` — see the envelope's own `payload.
    // completed_steps`) — a genuine terminal mix. Before #2406 this read
    // "abandoned" on disk, discarding the fact real work shipped; the
    // envelope's own per-phase outcome is the more precise assertion (it
    // must say `degraded`, not merely "not abandoned"), and the disk
    // status is its lifecycle-terminal consequence.
    let p2_outcome = envelope["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["phase_id"].as_str().unwrap().ends_with("-p2"))
        .and_then(|p| p["outcome"].as_str())
        .unwrap();
    assert_eq!(p2_outcome, "degraded", "p2 has 2 complete + 2 abandoned steps — a mix, not a clean abandon");
    assert_eq!(phases.get("p2").map(String::as_str), Some("complete"), "{phases:#?}");

    // …and the BOARD agrees. `mission status` reported "board is clean,
    // drift: []" through the whole S4-1/S4-2 class because every rule
    // stopped at the phase; now that the step-level rules exist (#2310
    // fix-loop C4), a clean board is evidence rather than a blind spot —
    // this assertion is red the moment either half regresses.
    let board = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    let board_json: serde_json::Value =
        serde_json::from_slice(&board.stdout).expect("mission status --json must be JSON");
    let drift = &board_json["missions"][0]["drift"];
    assert_eq!(
        drift.as_array().map(Vec::len),
        Some(0),
        "the board must be genuinely clean after a failed-but-fully-reconciled run, \
         got {drift}"
    );
}

/// (#2310 fix-loop C2 / C2-2) The two step-level drift kinds suggest
/// `darkmux mission finalize <id>` — so that command has to be a REMEDY,
/// not a no-op. `mission_terminal_*` bails "already Finalized" BEFORE its
/// #1504 reconcile runs, so on an already-closed mission (which is every
/// mission these two rules can fire on) the row was permanent: the board
/// told the operator to run a command that changed nothing, forever.
///
/// Builds the exact shape by hand — a `Planned` step persisted under a
/// Finalized mission's Complete phase, the residue a SIGKILLed run leaves —
/// then asserts drift fires, `mission finalize` clears it, and the step is
/// Abandoned on disk with a reason naming why.
///
/// This is also the disk→rule wiring pin for `live_steps_for` (C2-3):
/// mutating it to return an empty map turns this test red.
#[test]
fn finalize_reconciles_a_planned_step_under_an_already_terminal_phase() {
    let (home, flows) = forward_dep_fixture();
    let launched = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "forward-dep"])
        .output()
        .unwrap();
    assert_eq!(launched.status.code(), Some(0));
    let (dir, mission_id, mission, phases) = probe_mission_and_phases(&home);
    assert_eq!(mission["status"], serde_json::json!("finalized"));
    assert_eq!(phases.get("p1").map(String::as_str), Some("complete"));

    // Seed the residue: one more step, `Planned`, under p1 (Complete).
    let p1_dir = fs::read_dir(dir.join("steps"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.file_name().unwrap().to_string_lossy().ends_with("-p1"))
        .expect("p1 steps dir");
    let mut seeded: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(p1_dir.join("s-early.json")).unwrap(),
    )
    .unwrap();
    seeded["id"] = serde_json::json!("s-orphan");
    seeded["status"] = serde_json::json!("planned");
    seeded["output"] = serde_json::Value::Null;
    seeded["completed_ts"] = serde_json::Value::Null;
    fs::write(p1_dir.join("s-orphan.json"), serde_json::to_string(&seeded).unwrap()).unwrap();

    let board = |label: &str| -> serde_json::Value {
        let out = darkmux_cmd()
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .args(["mission", "status", "--json", "--all"])
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("{label}: mission status --json must be JSON: {e}"))
    };

    let before = board("before");
    let kinds: Vec<&str> = before["missions"][0]["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["kind"].as_str())
        .collect();
    assert!(
        kinds.contains(&"phase-terminal-live-step"),
        "the seeded residue must drift, got {kinds:?} — board: {before}"
    );
    let suggest = before["missions"][0]["drift"][0]["suggest"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(suggest.contains("mission finalize"), "got {suggest:?}");

    // Run the command the board itself suggested.
    let fixed = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "finalize", &mission_id])
        .output()
        .unwrap();
    assert_eq!(
        fixed.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&fixed.stdout),
        String::from_utf8_lossy(&fixed.stderr)
    );

    let after_steps = probe_steps(&dir);
    assert_eq!(
        after_steps["s-orphan"].0, "abandoned",
        "the remedy must terminalize the step: {after_steps:#?}"
    );
    assert!(
        after_steps["s-orphan"].1.contains("already terminal"),
        "the reason must say why it was reconciled, got {:?}",
        after_steps["s-orphan"].1
    );

    let after = board("after");
    let after_kinds: Vec<&str> = after["missions"][0]["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["kind"].as_str())
        .collect();
    assert!(
        after_kinds.is_empty(),
        "the drift must CLEAR after running its own suggested remedy, got {after_kinds:?} — \
         board: {after}"
    );
}

/// (#2310 fix-loop, S4-4 — NOT this packet) The SIGKILL / hang shape: a
/// `procedural.shell` step running `sleep` has no deadline and no child
/// registration today, so SIGTERM/SIGINT do nothing until the command
/// returns and a SIGKILL leaves the mission Active, the phase running, an
/// orphan `sh`/`sleep`, and — before C4 — a board that called that clean.
///
/// `#[ignore]`d because the bounded-execution helper it asserts against
/// belongs to fix-loop packet D (`mods.gate` + `procedural.shell` timeout +
/// child registration) and has not merged. The assertions are written
/// against the shape D will produce, so the test flips to live by deleting
/// the attribute once D lands rather than being invented from scratch then
/// — the "assertion written now and skipped, naming what is missing and who
/// owns it" discipline. What THIS packet already guarantees, and what the
/// test therefore also asserts, is the C4 half: whatever state the kill
/// leaves behind, the board NAMES it instead of reporting clean.
#[test]
#[ignore = "needs fix-loop packet D: procedural.shell bounded deadline + child registration (S4-4)"]
fn hung_shell_step_is_bounded_and_the_board_names_what_the_kill_left() {
    let (home, flows) = fail_probe_fixture("sleep 600");
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        // Packet D's knob: the per-step bounded-execution deadline.
        .env("DARKMUX_STEP_EXEC_TIMEOUT_SECONDS", "2")
        .args(["mission", "launch", "fail-probe"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("timeout") || stderr.contains("deadline"),
        "the hung step must be killed at its deadline and say so, got:\n{stderr}"
    );

    // Whatever the kill left, no step stays non-terminal under a terminal
    // mission — and if one somehow does, the board says so rather than
    // reporting clean (#2310 fix-loop C4).
    let dir = one_mission_dir(&home);
    let steps = probe_steps(&dir);
    let live: Vec<_> = steps
        .iter()
        .filter(|(_, (status, _))| status == "planned" || status == "running")
        .collect();
    let board = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    let board_json: serde_json::Value = serde_json::from_slice(&board.stdout).unwrap();
    let kinds: Vec<&str> = board_json["missions"][0]["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|d| d["kind"].as_str())
        .collect();
    if live.is_empty() {
        assert!(!kinds.iter().any(|k| k.ends_with("live-step")), "{kinds:?}");
    } else {
        assert!(
            kinds.iter().any(|k| k.ends_with("live-step")),
            "steps left live by the kill ({live:#?}) must be NAMED on the board, got {kinds:?}"
        );
    }
}

/// (#2310 fix-loop C5 / S4-C1) A run whose DELIVERING task — the one
/// `outcome_from` names — itself ended Error exits non-zero, even though
/// earlier steps completed and the run-level status is therefore
/// `Degraded`. Nothing was delivered; a workflow consumer must not read
/// that as success.
#[test]
fn fail_probe_errored_delivery_task_exits_non_zero() {
    let (home, flows) = fail_probe_fixture("exit 1");
    let out = launch_fail_probe(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "a run whose delivery task errored must exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    // The status has ONE owner (`MissionOutcomeStatus::decide`): the exit code
    // is derived from it, so the envelope (which `run list` and the runs board
    // read) must agree and say `error`, never `degraded` over an exit 1.
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(one_mission_dir(&home).join("envelope.json")).unwrap()).unwrap();
    assert_eq!(
        envelope["status"],
        serde_json::json!("error"),
        "a failed delivery is an error in the envelope too: {envelope}"
    );
}

/// (#2310 fix-loop C1 / S4-2) The review / crawl shape specifically: a
/// DELIVERY task in the last phase whose `depends_on` reaches back into an
/// earlier phase (`deliver` ← `create-mod` / `records-gather`) and which
/// declares `run_on: ["complete","error"]` so it survives an upstream
/// failure. Every edge in both built-in configs crosses a phase boundary,
/// which is exactly the set the per-phase scheduler split (#2300) made the
/// `run_on` contract inert over: `deliver` works there today only because
/// it happens to declare NO `depends_on`. Wire one up and, before this
/// packet, it never ran at all — its dependency sat `Planned` forever
/// instead of reaching the `Abandoned` its `run_on` accepts.
#[test]
fn fail_probe_cross_phase_delivery_task_runs_on_an_upstream_error() {
    let (home, flows) = fail_probe_fixture_with(
        "echo delivered:${DARKMUX_STEP_INPUT_T_DEP:-none}",
        r#""depends_on": ["t-dep"], "run_on": ["complete", "error"],"#,
    );
    let out = launch_fail_probe(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let dir = one_mission_dir(&home);
    let steps = probe_steps(&dir);

    assert_eq!(
        steps["s-deliver"].0, "complete",
        "the delivery task must still run when its cross-phase dependency died\n\
         steps: {steps:#?}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    // …and it delivers KNOWING WHY: the cascade's origin text reaches it
    // through `t-dep`, two hops and two phase boundaries from `s-fail`.
    assert!(
        steps["s-deliver"].1.contains("s-fail"),
        "the delivery task must receive the ORIGINATING failure's reason as its input, \
         got {:?}",
        steps["s-deliver"].1
    );
    // And the whole-run invariant holds on this shape too.
    let live: Vec<_> = steps
        .iter()
        .filter(|(_, (status, _))| status == "planned" || status == "running")
        .collect();
    assert!(live.is_empty(), "terminal mission still holds non-terminal steps: {live:#?}");
}

// ─── forward-dependency probe (#2310 fix-loop C2 / C2-1) ───────────────
//
// The A/B the post-merge review of #2368 proved. `depends_on` ids are
// DOCUMENT-WIDE (see `TaskConfig::depends_on`), so a task in phase 1 may
// legally name a task in phase 2 — the per-phase scheduler split (#2300)
// runs every pass over the CUMULATIVE maps, so phase 2's pass runs it.
//
//   p1  t-early                                (no deps)
//       t-forward  depends_on ["t-late"]       (a FORWARD edge)
//   p2  t-late
//
// The first cut of the phase-exit sweep abandoned `t-forward` "not
// started" at p1's exit: declared work dropped, p1 closed Abandoned, exit
// 0, "0 errored". The whole shape must survive instead.
fn forward_dep_fixture() -> (TempDir, TempDir) {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "forward-dep",
        "name": "Forward Dep Probe",
        "schema_version": "3.4",
        "phases": [
          {
            "id": "p1",
            "tasks": [
              { "id": "t-early",
                "steps": [{ "id": "s-early", "kind": "procedural.shell",
                            "config": { "command": "echo early-ran" } }] },
              { "id": "t-forward", "depends_on": ["t-late"],
                "steps": [{ "id": "s-forward", "kind": "procedural.shell",
                            "config": { "command": "echo forward-ran" } }] }
            ]
          },
          {
            "id": "p2",
            "tasks": [
              { "id": "t-late",
                "steps": [{ "id": "s-late", "kind": "procedural.shell",
                            "config": { "command": "echo late-ran" } }] }
            ]
          }
        ]
    }"#;
    fs::write(config_dir.join("forward-dep.json"), config_json).unwrap();
    (home, flows)
}

/// A forward `depends_on` still RUNS — and the phase that declared it
/// closes `Complete`, on disk and in the envelope.
#[test]
fn forward_dep_task_runs_in_the_later_phases_pass() {
    let (home, flows) = forward_dep_fixture();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "forward-dep"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (dir, _mid, mission, phases) = probe_mission_and_phases(&home);
    let steps = probe_steps(&dir);

    assert_eq!(
        steps["s-forward"].0, "complete",
        "a forward `depends_on` must still run\nsteps: {steps:#?}\n{stdout}\n{stderr}"
    );
    assert!(
        steps["s-forward"].1.contains("forward-ran"),
        "the forward step's own work must actually happen, got {:?}\n{stdout}\n{stderr}",
        steps["s-forward"].1
    );
    for id in ["s-early", "s-late"] {
        assert_eq!(steps[id].0, "complete", "steps: {steps:#?}");
    }
    assert_eq!(steps.len(), 3, "steps: {steps:#?}");
    assert!(
        stdout.contains("finished clean: 3 step(s) complete, 0 errored"),
        "the summary must count all three\n{stdout}"
    );
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");

    // The phase that DECLARED the forward edge earned Complete — it is not
    // "abandoned" for having held a step its own pass could not run.
    assert_eq!(phases.get("p1").map(String::as_str), Some("complete"), "{phases:#?}");
    assert_eq!(phases.get("p2").map(String::as_str), Some("complete"), "{phases:#?}");
    assert_eq!(mission["status"], serde_json::json!("finalized"), "mission: {mission}");
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    for phase in envelope["phases"].as_array().unwrap() {
        assert_eq!(
            phase["outcome"].as_str().map(str::to_ascii_lowercase).as_deref(),
            Some("complete"),
            "envelope: {envelope}"
        );
    }
}

/// (#2310 fix-loop C2 / S4-1) The same whole-run invariant on a CLEAN run:
/// persisting every minted step at mint time must not leave a `Planned`
/// file behind on a run where everything completed.
#[test]
fn clean_generic_run_leaves_no_non_terminal_step_behind() {
    let (home, flows, _plan) = grow_fixture(r#"{"units":[{"id":"u-1","rule":"r"}]}"#, "");
    let out = launch_grow(&home, &flows);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let steps = probe_steps(&one_mission_dir(&home));
    let live: Vec<_> = steps
        .iter()
        .filter(|(_, (status, _))| status != "complete")
        .collect();
    assert!(live.is_empty(), "a clean run must persist only Complete steps: {live:#?}");
}

/// (live proof 2026-09-05, frontier control) The create-mod message is the
/// one lever left after the gate learned to absorb three kit shapes
/// mechanically: local coder seats wrote kits in container coordinates, with
/// miscounted hunk headers, in code fences, and without a terminating
/// newline — a clean-context frontier seat given the SAME message wrote
/// four of four kits that applied raw.
///
/// (#2310 P4e) This test used to assert the message was byte-identical in
/// `crawl.json` and `review.json`. P4e made review's create-mods task a
/// bounded WAIT with no local seat and no message at all, so for one packet
/// the message was `crawl.json`'s alone.
///
/// (#2310 P4f) It is SHARED again, by a different task: review now also
/// ships `create-mod-dispatch`, off by default, which staffs the same seat
/// with a `coder` on a HOSTED ENDPOINT profile for the unattended runner.
/// That template does read a message, and it must be the same one, because
/// it is the same job — read the finding, write the smallest applying diff,
/// call `create_mod`. Its kit-shape clauses are what the measurement found
/// local seats failing and a frontier-class seat passing; a divergence
/// between the two configs would mean two different specifications of the
/// artifact `mods.gate` has to `git apply`, drifting silently.
///
/// The WAIT template still carries no message and must not grow one — that
/// would mean a local seat came back into the attended path.
#[test]
fn the_create_mod_message_names_the_kit_shape_and_is_shared_by_both_configs() {
    fn create_mod_messages(doc: &str) -> Vec<String> {
        let v: serde_json::Value = serde_json::from_str(doc).expect("built-in config parses");
        let mut found = Vec::new();
        fn walk(x: &serde_json::Value, out: &mut Vec<String>) {
            match x {
                serde_json::Value::Object(m) => {
                    if let Some(serde_json::Value::String(s)) = m.get("message") {
                        if s.contains("PROPOSE the change") {
                            out.push(s.clone());
                        }
                    }
                    m.values().for_each(|v| walk(v, out));
                }
                serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, out)),
                _ => {}
            }
        }
        walk(&v, &mut found);
        found
    }
    let mut crawl = create_mod_messages(include_str!("../templates/builtin/mission-configs/crawl.json"));
    assert_eq!(crawl.len(), 1, "exactly one create-mod message in crawl.json: {crawl:?}");
    let crawl = crawl.remove(0);
    // (#2310 P4f) The review config carries EXACTLY ONE, and it is the
    // `create-mod-dispatch` template's — the endpoint seat. The WAIT
    // template must still carry none.
    let mut review =
        create_mod_messages(include_str!("../templates/builtin/mission-configs/review.json"));
    assert_eq!(
        review.len(),
        1,
        "exactly one create-mod message in review.json — the `create-mod-dispatch` template's; the \
         attended `create-mod` template WAITS for a frontier mod and must never grow a message of its \
         own: {review:?}"
    );
    let review = review.remove(0);
    assert_eq!(
        review, crawl,
        "the create-mod message must be BYTE-IDENTICAL in crawl.json and review.json — same job, \
         same specification of the kit `mods.gate` has to `git apply`"
    );
    // And it must hang off `create-mod-dispatch`, not off the wait
    // template: the message reaching the wrong task would pass the
    // byte-identity assertion above while meaning the opposite thing.
    let doc: serde_json::Value =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    let tasks = doc["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == serde_json::json!("create-mods"))
        .expect("the create-mods phase")["tasks"]
        .as_array()
        .unwrap();
    let dispatch = tasks
        .iter()
        .find(|t| t["id"] == serde_json::json!("create-mod-dispatch"))
        .expect("the create-mod-dispatch template");
    // On the dispatch step itself: `grow.config` reaches the gate step too.
    assert_eq!(dispatch["steps"][0]["config"]["message"], serde_json::json!(review));
    let wait = tasks
        .iter()
        .find(|t| t["id"] == serde_json::json!("create-mod"))
        .expect("the create-mod wait template");
    assert!(
        wait["grow"]["config"]["message"].is_null()
            && wait["steps"].as_array().unwrap().iter().all(|s| s["config"]["message"].is_null()),
        "the wait template carries no message"
    );
    for needle in [
        "relative to the repository root",
        "exactly as they appear",
        "not inside a code fence",
        "end with a newline",
        // (#3112) Expanded where the dispatch's sandbox sees the workdir.
        "mounted at `${WORKSPACE_ROOT}/<source>`",
        "A diff written into your reply is not a mod",
    ] {
        assert!(crawl.contains(needle), "the message must name the kit shape ({needle:?}):\n{crawl}");
    }
}

// ─── #2310 P4f: the unattended cloud seat, off by default ──────────────
//
// `create-mod-dispatch` is the SECOND way to staff the create-mods seat: a
// `coder` on a hosted-endpoint profile, for the self-hosted runner where no
// orchestrator session exists to receive the create_finding hook and a
// bounded wait therefore waits for nothing. It ships `enabled: false` and
// `excludes: ["create-mod"]`.

/// The document as SHIPPED validates clean — the new input and the new
/// template add no findings, including on the inputs path (`{{mod_seat_
/// profile}}` is a declared, optional, whole-value placeholder, so neither
/// the undeclared-placeholder check nor the embedded-optional warning has
/// anything to say about it).
#[test]
fn review_ships_both_mod_seat_templates_and_validates_clean() {
    let cfg: darkmux_crew::mission_config::MissionConfig =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    let findings = cfg.validate(&[]);
    assert!(findings.is_empty(), "review as shipped must validate clean: {findings:?}");

    // Defaults: the wait template is live, the endpoint template is not.
    let tasks: Vec<_> = cfg
        .phases
        .iter()
        .find(|p| p.id == "create-mods")
        .expect("the create-mods phase")
        .tasks
        .iter()
        .collect();
    let wait = tasks.iter().find(|t| t.id == "create-mod").expect("the wait template");
    let seat = tasks
        .iter()
        .find(|t| t.id == "create-mod-dispatch")
        .expect("the endpoint template");
    assert!(wait.is_enabled(), "the attended wait template stays the default");
    assert!(!seat.is_enabled(), "the endpoint seat ships OFF");
    assert_eq!(seat.excludes, vec!["create-mod".to_string()]);
    assert_eq!(seat.role_id.as_deref(), Some("coder"));
    // The seat is pinned by the step's own `profile_name` override — the
    // key `dispatch.internal` reads (`builtins::task_or_config_str`) — fed
    // from the `mod_seat_profile` input.
    // It lives on that step, not in `grow.config`, which every step of the
    // copy gets and the gate step would refuse.
    let dispatch_step = seat.steps.iter().find(|s| s.kind == "dispatch.internal").expect("the dispatch step");
    assert_eq!(
        dispatch_step.config["profile_name"],
        serde_json::json!("{{mod_seat_profile}}"),
        "the endpoint seat pins its profile through the step config `dispatch.internal` reads"
    );
    assert!(
        cfg.inputs.iter().any(|i| i.name == "mod_seat_profile" && i.required != Some(true)),
        "and `mod_seat_profile` is a declared, optional input"
    );
    // Mutation guard for the `default: 0` the P4e packet set: the endpoint
    // seat must not have changed the wait's own default out from under an
    // attended operator.
    let wait_default = cfg
        .inputs
        .iter()
        .find(|i| i.name == "mod_wait_seconds")
        .and_then(|i| i.default.clone());
    assert_eq!(wait_default, Some(serde_json::json!("0")), "the wait's `0 = skip` default is untouched");
}

/// Both seats enabled is a validate-time `Error` naming BOTH tasks — two
/// mod-writing tasks per finding is not a degraded run, it is a duplicated
/// seat, and the operator's fix is one `enabled` field.
#[test]
fn enabling_both_mod_seat_templates_is_a_validate_error_naming_them() {
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    let phase = doc["phases"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|p| p["id"] == serde_json::json!("create-mods"))
        .expect("the create-mods phase");
    let tasks = phase["tasks"].as_array_mut().unwrap();
    for t in tasks.iter_mut() {
        t["enabled"] = serde_json::json!(true);
    }
    let cfg: darkmux_crew::mission_config::MissionConfig =
        serde_json::from_value(doc).expect("the edited document parses");
    let errors: Vec<_> = cfg
        .validate(&[])
        .into_iter()
        .filter(|f| f.severity == darkmux_crew::mission_config::FindingSeverity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "exactly one finding for the one conflicting pair: {errors:?}");
    let hit = &errors[0];
    assert!(hit.path.ends_with("excludes"), "path names the field to fix: {}", hit.path);
    assert!(
        hit.message.contains("create-mod\"") && hit.message.contains("create-mod-dispatch"),
        "the finding names BOTH templates: {}",
        hit.message
    );
}

/// The shared fixture for the endpoint-seat tests: a `DARKMUX_HOME` holding
/// a user-tier `review.json` with the two `enabled` fields flipped
/// (exactly how a runner opts in), a workspace spec, an empty diff, and a
/// profile registry defining `grok-endpoint`.
///
/// The registry is written to a temp file and reached through
/// `DARKMUX_PROFILES` deliberately: `profiles::default_locations()` does
/// NOT honor `DARKMUX_HOME` — it searches the cwd and the REAL `$HOME` —
/// so a test that merely sets `DARKMUX_HOME` and names a profile would read
/// whatever registry the developer happens to have, and pass or fail on
/// their machine's contents.
struct EndpointSeatFixture {
    _workdir: TempDir,
    home: TempDir,
    spec_path: std::path::PathBuf,
    diff_path: std::path::PathBuf,
    profiles_path: std::path::PathBuf,
}

fn endpoint_seat_fixture() -> EndpointSeatFixture {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let workspace_root = workdir.path().join("tree");
    fs::create_dir_all(&workspace_root).unwrap();
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-fixture",
            "sources": [{"id": "app", "path": workspace_root.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, "").unwrap();

    // An ENDPOINT profile, so nothing here is a local placement. Nothing is
    // ever called at this URL — every test using this fixture stops at the
    // dry run.
    let profiles_path = workdir.path().join("profiles.json");
    fs::write(
        &profiles_path,
        serde_json::json!({
            "schema_version": "1.5",
            "default_profile": "local-default",
            "profiles": {
                "local-default": {"models": [{"id": "local-model", "n_ctx": 8000}]},
                "grok-endpoint": {"models": [
                    {"id": "grok-model", "n_ctx": 8000, "endpoint": "grok"}
                ]}
            },
            "endpoints": {"grok": {"url": "http://127.0.0.1:9"}}
        })
        .to_string(),
    )
    .unwrap();

    // The built-in document, copied to the user tier with TWO fields
    // flipped — the whole opt-in.
    let mut doc: serde_json::Value =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    {
        let phase = doc["phases"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|p| p["id"] == serde_json::json!("create-mods"))
            .expect("the create-mods phase");
        for t in phase["tasks"].as_array_mut().unwrap() {
            t["enabled"] = serde_json::json!(t["id"] == serde_json::json!("create-mod-dispatch"));
        }
    }
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("review.json"), doc.to_string()).unwrap();

    EndpointSeatFixture { _workdir: workdir, home, spec_path, diff_path, profiles_path }
}

fn endpoint_seat_dry_run(fx: &EndpointSeatFixture, seat: &str) -> std::process::Output {
    darkmux_cmd()
        .args([
            "mission",
            "launch",
            "review",
            "--dry-run",
            "--param",
            &format!("workspace={}", fx.spec_path.display()),
            "--param",
            &format!("diff_file={}", fx.diff_path.display()),
            "--param",
            &format!("mod_seat_profile={seat}"),
        ])
        .env("DARKMUX_HOME", fx.home.path())
        .env("DARKMUX_FLOWS_DIR", fx.home.path().join("flows"))
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_PROFILES", &fx.profiles_path)
        .output()
        .expect("mission launch review --dry-run runs")
}

/// A user-tier copy with the two `enabled` fields flipped — exactly how a
/// runner opts in — mints the coder dispatch and NOT the wait. The
/// dry-run graph is where the operator sees which seat is live: the other
/// template is pruned at mint, never drawn gray.
#[test]
fn review_dry_run_shows_the_endpoint_seat_when_a_user_tier_copy_enables_it() {
    let fx = endpoint_seat_fixture();
    let out = endpoint_seat_dry_run(&fx, "grok-endpoint");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);

    assert!(stdout.contains("Create mods"), "the phase is in the graph:\n{stdout}");
    assert!(
        stdout.contains("dispatch.internal"),
        "and its step is the coder dispatch:\n{stdout}"
    );
    // `procedural.shell` appears exactly once in this document — the wait
    // step — so its ABSENCE is the proof the wait template was pruned.
    assert!(
        !stdout.contains("procedural.shell"),
        "the wait template is pruned at mint, so no wait step is drawn:\n{stdout}"
    );
    assert!(!fx.home.path().join("missions").exists(), "a dry run mints nothing");
}

/// (#2310 P4f review, CONSIDER 3) A typo'd `mod_seat_profile` is REFUSED,
/// naming the value and pointing at `darkmux profile list`.
///
/// Without this the launch proceeded and the seat silently became the
/// machine's local default: `ProfileRegistry::resolve_active` falls back to
/// `default_profile` when the requested name is undefined — deliberately,
/// and documented as such, so a machine-agnostic caller can name a profile
/// each machine may or may not define. That contract's own doc says the
/// caller "can detect a fallback (resolved name != requested name) and
/// surface it"; nothing on this path did. The operator asked for a cloud
/// seat, got a local model, and every flow record still read
/// `handle: coder` — a substitution with no signal anywhere (#44: never
/// silently substitute the operator's stated intent).
#[test]
fn a_mod_seat_profile_naming_no_defined_profile_refuses_the_launch() {
    let fx = endpoint_seat_fixture();
    let out = endpoint_seat_dry_run(&fx, "grok-endpiont");
    assert!(
        !out.status.success(),
        "a mod_seat_profile naming nothing must refuse, not fall back to the default profile.\n\
         stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("grok-endpiont"), "the refusal names the typo verbatim: {stderr}");
    assert!(
        stderr.contains("mod_seat_profile"),
        "and names the input it came from: {stderr}"
    );
    assert!(
        stderr.contains("darkmux profile list"),
        "and points at the command that lists the real names: {stderr}"
    );
    // The silent-substitution tell: the refusal must not read as if the
    // default were an acceptable stand-in.
    assert!(
        !out.status.success() && !stderr.contains("falling back"),
        "a fallback is exactly what this refuses to do: {stderr}"
    );
}

/// The positive leg: a DEFINED name proceeds. Without it the test above
/// would pass against a check that refused every launch.
#[test]
fn a_mod_seat_profile_naming_a_defined_profile_proceeds() {
    let fx = endpoint_seat_fixture();
    let out = endpoint_seat_dry_run(&fx, "grok-endpoint");
    assert!(
        out.status.success(),
        "a defined profile must launch: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("dispatch.internal"),
        "and still reaches the endpoint seat's dispatch step"
    );
}

// ─── #2310 P4e: review's create-mods waits for a frontier mod ────────
//
// The seat that writes a mod moved off the local tier (see the config's own
// `create-mods` phase description). What ships in `review.json` is
// therefore not a coder dispatch but a shell command, and a shell command in
// a JSON document is exactly the kind of artifact that rots silently. These
// tests execute the SHIPPED BYTES: `create_mod_wait_command` pulls the
// command out of the embedded config and sets the two variables the step's
// `env` would have set, so a change to the command text is a change these
// tests see.

/// The `create-mod` task's wait command, as shipped, run with the finding key
/// and bound in the environment the way the step's `env` provides them.
fn create_mod_wait_command(finding_key: &str, bound: &str) -> String {
    let doc: serde_json::Value =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    let phase = doc["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == serde_json::json!("create-mods"))
        .expect("a create-mods phase");
    let raw = phase["tasks"][0]["steps"][0]["config"]["command"]
        .as_str()
        .expect("the create-mod task's wait step carries a shell command");
    // The shipped command reads both values from the environment the step's
    // `env` sets (#3074), so the test sets them the same way: quoted, and
    // exported ahead of the unchanged command text.
    format!("export DARKMUX_FINDING_KEY='{finding_key}' DARKMUX_MOD_WAIT_SECONDS='{bound}'\n{raw}")
}

/// Record a mod naming `finding_key` through the real `mod create` verb, in
/// the store `home` roots — the same call the `darkmux-mod-create` skill's
/// subagent makes.
fn record_mod_for(home: &std::path::Path, workdir: &std::path::Path, finding_key: &str) {
    let kit = workdir.join(format!("kit-{}.diff", finding_key.replace('/', "-")));
    fs::write(&kit, "--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1 +1 @@\n-old\n+new\n").unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home)
        .args([
            "mod",
            "create",
            "--by",
            "frontier",
            "--for",
            finding_key,
            "--kit-kind",
            "unified-diff",
            // (#2386) These fixtures seed a mod for a finding key they never
            // store — exactly the case the flag exists for. Without it the
            // seed is refused, which is the new contract working.
            "--allow-missing-finding",
            "--kit",
            &kit.to_string_lossy(),
        ])
        .output()
        .expect("mod create runs");
    assert!(
        out.status.success(),
        "seeding a mod failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================
//
// (#2710) The `sh` spawns are fenced too. The child is a shell, but the
// script it runs calls `$DARKMUX_BIN`, so the grandchild is a darkmux
// process inheriting everything the shell inherited — and until this
// fence the structural guard had no way to see either site.

/// Run the shipped wait command with a real store behind it.
fn run_wait_command(home: &std::path::Path, command: &str) -> std::process::Output {
    // (#2184) The child here is `sh`, not darkmux — but the shell script it
    // runs invokes `$DARKMUX_BIN`, so the isolation still has to be applied,
    // and the structural guard cannot see it (nothing on this line names the
    // binary except through the helper). `DARKMUX_HOME` is the caller's on
    // purpose: these tests seed a mod store there and the command must read
    // the same one. `HOME` is a throwaway so the accessors that resolve
    // through `dirs::home_dir()` instead (see `darkmux_std_cmd`'s doc) can't
    // reach the operator either.
    // (#2704 fix-pass) Same neutralization as `darkmux_std_cmd`. Measured
    // before this line: with `DARKMUX_MODS_DIR` exported, the seeding side
    // (`record_mod_for`, which goes through `darkmux_cmd()`) wrote to
    // `<home>/mods` while THIS child inherited the ambient store and read
    // somewhere else, so `the_wait_command_returns_at_once…` polled the
    // full 60-second bound and failed. They agreed before only because
    // BOTH inherited — agreement by coincidence, not isolation.
    //
    // (#2710) FIRST, not last. `neutralize_state_vars` now clears
    // `DARKMUX_HOME` along with the rest, so the caller's pin below has to
    // come after it. Measured while making that change: with the call left
    // where it used to sit, the pin was erased, this child read a different
    // mod store than `record_mod_for` wrote, and
    // `the_wait_command_returns_at_once…` burned its full 60-second bound
    // again — the identical symptom, from the opposite cause.
    let mut cmd = std::process::Command::new("sh");
    neutralize_state_vars(&mut cmd);
    let child_home = isolated_roots().0;
    // (#2707) The grandchild is darkmux, so it builds darkmux temp paths.
    pin_child_tmpdir(&mut cmd, &child_home);
    cmd.arg("-c")
        .arg(command)
        .env("HOME", child_home)
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_BIN", darkmux_bin_path());
    cmd.output().expect("the wait command runs")
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

/// (#2310 P4e) The SHAPE of the change: no local seat is staffed for mod
/// creation any more. Red-proved by restoring `dispatch.internal` as the
/// first step — every assertion below fails.
#[test]
fn review_create_mods_waits_for_a_mod_instead_of_dispatching_a_coder() {
    let doc: serde_json::Value =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");

    let input = doc["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["name"] == serde_json::json!("mod_wait_seconds"))
        .expect("review declares mod_wait_seconds");
    assert_eq!(input["required"], serde_json::json!(false));
    // The unattended path (the self-hosted runner) has no orchestrator
    // session to receive the hook and no frontier seat, so the DEFAULT must
    // be "do not wait".
    assert_eq!(
        input["default"],
        serde_json::json!("0"),
        "the default must be 0: a CI runner waiting per finding is pure wall-clock"
    );

    let phase = doc["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == serde_json::json!("create-mods"))
        .expect("a create-mods phase");
    let task = &phase["tasks"][0];
    assert!(
        task.get("role_id").is_none(),
        "the create-mod task staffs no seat: {task}"
    );
    let configs = std::iter::once(&task["grow"]["config"])
        .chain(task["steps"].as_array().unwrap().iter().map(|s| &s["config"]));
    for config in configs {
        assert!(
            config.get("message").is_none() && config.get("brief_refs").is_none(),
            "a dispatch brief here would mean a local coder is still being asked to write the kit: {task}"
        );
    }
    let kinds: Vec<&str> =
        task["steps"].as_array().unwrap().iter().map(|s| s["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        vec!["procedural.shell", "mods.gate"],
        "wait then gate: no dispatch step: {task}"
    );
    // The wait's keys live on the wait step: `grow.config` reaches the gate
    // step too, which refuses them.
    let wait_config = &task["steps"][0]["config"];
    let command = wait_config["command"].as_str().unwrap();
    let env = &wait_config["env"];
    assert_eq!(env["DARKMUX_FINDING_KEY"], serde_json::json!("{{item.key}}"), "{env}");
    assert_eq!(env["DARKMUX_MOD_WAIT_SECONDS"], serde_json::json!("{{mod_wait_seconds}}"), "{env}");
    for needle in ["$DARKMUX_FINDING_KEY", "$DARKMUX_MOD_WAIT_SECONDS", "mod list --for", "DARKMUX_BIN"] {
        assert!(command.contains(needle), "the wait command must name {needle:?}:\n{command}");
    }
}

/// (#2310 P4e) A mod already in the store when the step starts: the wait
/// returns at once. Red-proved by inverting `grep -q` to `grep -qv` — the
/// command then runs the full bound and exits 1.
#[test]
fn the_wait_command_returns_at_once_when_a_mod_already_names_the_finding() {
    let home = TempDir::new().unwrap();
    let workdir = TempDir::new().unwrap();
    record_mod_for(home.path(), workdir.path(), "sess-already/1");

    let started = std::time::Instant::now();
    let out = run_wait_command(home.path(), &create_mod_wait_command("sess-already/1", "60"));
    let elapsed = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "stdout: {stdout}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("\"waited\":true"), "{stdout}");
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "an already-recorded mod must not cost a poll cycle, took {elapsed:?}"
    );
}

/// (#2310 P4e) The real shape of the loop: the mod does not exist when the
/// step starts and the frontier records it while the step is waiting.
/// Red-proved by deleting the `while` loop's `sleep`/re-check (a single
/// probe then exit) — the mod lands after the probe and the step errors.
#[test]
fn the_wait_command_completes_when_the_mod_appears_mid_wait() {
    let home = TempDir::new().unwrap();
    let workdir = TempDir::new().unwrap();
    let home_path = home.path().to_path_buf();
    let workdir_path = workdir.path().to_path_buf();

    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        record_mod_for(&home_path, &workdir_path, "sess-midwait/3");
    });

    let out = run_wait_command(home.path(), &create_mod_wait_command("sess-midwait/3", "60"));
    writer.join().unwrap();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "the wait must see a mod recorded after it started: stdout {stdout}\nstderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("\"waited\":true"), "{stdout}");
    assert!(stdout.contains("sess-midwait/3"), "the output names the finding it waited for: {stdout}");
}

/// (#2310 P4e review, item 8) No mod inside the bound is a CLEAN outcome,
/// not an error. A frontier that read the finding and declined to write a
/// mod — because it is a search-form finding, or because the finding does
/// not hold — is the correct behavior, and the skill instructs it
/// explicitly. Exiting non-zero there made every decline an Error step and
/// finalized the run Degraded, which reads as "darkmux broke" for the one
/// path the design calls right. So the bound-exhausted branch exits 0 with
/// `found: false`; the gate then records its ordinary no-mod skip and the
/// deliverer renders the finding as a question. A non-numeric bound is
/// still exit 2 (a real config defect), and an infra failure still errors.
///
/// The store is deliberately NOT empty: it holds a mod for a DIFFERENT
/// finding, because the probe's whole job is `mod list --for <this key>`
/// and an empty store would pass just as well with the filter dropped.
/// Red-proved three ways: change the terminal `exit 1`/`exit 0` back to
/// `exit 1` (the status assertion fails); delete `--for "$key"` from the
/// command (the unrelated mod satisfies this finding's wait and `found`
/// comes back true); flip the terminal `"found":false` to `"found":true`.
#[test]
fn the_wait_command_completes_with_found_false_when_no_mod_appears_within_the_bound() {
    let home = TempDir::new().unwrap();
    let workdir = TempDir::new().unwrap();
    record_mod_for(home.path(), workdir.path(), "sess-someone-else/2");
    let out = run_wait_command(home.path(), &create_mod_wait_command("sess-never/9", "3"));

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "a decline is a clean outcome, never a step error: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        stdout.contains("\"found\":false"),
        "and it says so in its output, so the gate and the deliverer can tell: {stdout}"
    );
    assert!(
        stdout.contains("\"waited\":true"),
        "the wait DID run: `waited` reports that, `found` reports the outcome: {stdout}"
    );
    assert!(stdout.contains("sess-never/9"), "naming the finding it waited for: {stdout}");
    assert!(stderr.contains("sess-never/9"), "the note names the finding: {stderr}");
    assert!(stderr.contains("3s"), "and the bound it waited: {stderr}");
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#2710) ==========================

/// Run the shipped wait command with `DARKMUX_BIN` overridden — for tests
/// that need the `mod list` call itself to fail, rather than the real
/// binary under test.
fn run_wait_command_with_bin(
    home: &std::path::Path,
    command: &str,
    darkmux_bin: &str,
) -> std::process::Output {
    // (#2710) Neutralize FIRST, pin SECOND — see `run_wait_command`.
    let mut cmd = std::process::Command::new("sh");
    neutralize_state_vars(&mut cmd);
    let child_home = isolated_roots().0;
    // (#2707) See `run_wait_command`.
    pin_child_tmpdir(&mut cmd, &child_home);
    cmd.arg("-c")
        .arg(command)
        .env("HOME", child_home)
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_BIN", darkmux_bin);
    cmd.output().expect("the wait command runs")
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

/// (#2552) `mod list` never runs at all — the binary the step calls back
/// into does not exist (a worktree build not yet installed, a `PATH` a
/// launcher forgot to carry). Before the fix, this poll's own `if ... |
/// grep -q '"key"'` collapsed a 127 (command not found) into the same
/// branch as "no mod yet" — silently discarded by `2>/dev/null` — and the
/// step polled for the FULL bound before reporting `found: false`, naming
/// no cause. Now it must fail on the FIRST probe, naming the exit code and
/// what the shell said, so an operator debugging a stuck wait is pointed at
/// the binary rather than at the mod-writing step.
///
/// Red-proved: reverting this poll to the shipped
/// `... 2>/dev/null | grep -q '"key"'` shape turns this red — the step
/// exits 0 with `found:false` after burning the whole bound instead of
/// failing on the first probe.
#[test]
fn the_wait_command_fails_fast_when_the_darkmux_binary_is_missing() {
    let home = TempDir::new().unwrap();
    let started = std::time::Instant::now();
    let out = run_wait_command_with_bin(
        home.path(),
        &create_mod_wait_command("sess-nobinary/1", "60"),
        "/nonexistent/path/darkmux",
    );
    let elapsed = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "a missing binary must fail the step, not report a clean no-mod outcome: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        stderr.contains("mod list failed"),
        "the failure names WHICH command failed, not just that something did: {stderr}"
    );
    assert!(
        stderr.contains("exit"),
        "and the exit status, so a missing binary (127) reads differently from a real error: {stderr}"
    );
    // The word "exit" alone would still pass a regression to a flat
    // `exit 1` with a generic message — assert the real shell "command not
    // found" code the wait command's `exit "$rc"` actually propagates.
    assert_eq!(
        out.status.code(),
        Some(127),
        "a missing binary is shell exit 127 (command not found), not a made-up 1: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        !stdout.contains("\"found\":false"),
        "must not report the clean-decline shape for an infra failure: {stdout}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "a missing binary is diagnosable on the FIRST probe: it must not burn the 60s bound: {elapsed:?}"
    );
}

/// (#2552) `mod list` runs and errors (here: a `--for` key that cannot
/// address any finding, refused by `canonical_finding_key` before the
/// store is even read) — a real infra/config failure, distinct from both
/// "no mod yet" and "the binary is missing". Same collapse as the test
/// above: the shipped poll's `2>/dev/null | grep -q` swallowed this error
/// and treated it exactly like "not found yet", polling for the full bound.
///
/// Uses a STUB rather than the real `mod list` invocation, on purpose: the
/// real anyhow-based failure for an invalid key happens to exit 1 — the
/// SAME number a hardcoded `exit "$rc"` -> `exit 1` regression would also
/// produce, so pinning `Some(1)` against the real invocation cannot tell a
/// genuinely propagated code from a flattened one; both read as 1 (a
/// frontier review of this file found exactly that: mutating the
/// propagation to a literal `exit 1` left this test green, because 1 == 1
/// by coincidence — only the missing-binary test's 127 caught it). The
/// stub exits 42, a number nothing in this command's normal operation
/// produces, so the assertion below can only pass if `$rc` genuinely
/// reaches `exit "$rc"` unmodified.
///
/// Red-proved two ways: (1) reverting to the shipped `2>/dev/null | grep
/// -q` shape turns this red (burns the full 60s bound instead of failing
/// fast); (2) flattening `exit "$rc"` to a literal `exit 1` ALSO turns this
/// red now (`Some(42)` != `Some(1)`) — the coincidence-pass window this
/// test used to have is closed.
#[test]
fn the_wait_command_fails_fast_when_mod_list_itself_errors() {
    let home = TempDir::new().unwrap();
    let stub_dir = TempDir::new().unwrap();
    let stub = stub_dir.path().join("fake-darkmux");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf 'not a finding key: \"not-a-valid-key\" (expected <execution>/<seq>, e.g. sess-abc/1)\\n' >&2\nexit 42\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let started = std::time::Instant::now();
    // Not `<execution>/<seq>` — real `mods::canonical_finding_key` would
    // refuse this before the store is even read; the stub mirrors that
    // shape with a distinctive exit code instead of the real one (see doc
    // comment above for why).
    let out = run_wait_command_with_bin(
        home.path(),
        &create_mod_wait_command("not-a-valid-key", "60"),
        &stub.to_string_lossy(),
    );
    let elapsed = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "a real `mod list` error must fail the step: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        stderr.contains("mod list failed"),
        "the failure names WHICH command failed: {stderr}"
    );
    assert!(
        stderr.contains("not a finding key") || stderr.contains("not-a-valid-key"),
        "and carries the real command's own error text, not a generic message: {stderr}"
    );
    assert_eq!(
        out.status.code(),
        Some(42),
        "the stub's distinctive exit code must reach here unmodified: a hardcoded `exit 1` \
         regression would report 1, not 42, and this is the assertion that would catch it: \
         stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        !stdout.contains("\"found\":false"),
        "must not report the clean-decline shape for a real error: {stdout}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(10),
        "a config/infra error is diagnosable on the FIRST probe: it must not burn the 60s bound: {elapsed:?}"
    );
}

/// A `mod list --for` that exits 0 with an empty `{"mods": []}` on stdout
/// but happens to write a line containing the five bytes `"key"` to
/// stderr (a wrapper's startup warning, loader noise — `DARKMUX_BIN` is
/// not guaranteed to be darkmux itself, see `builtins.rs`'s
/// `current_exe()` default) must NOT be reported as `found: true`. The
/// probe now redirects `mod list`'s stderr to a temp file and greps only
/// stdout — before that fix the probe merged stderr into the string it
/// grepped (`2>&1`), so this exact stub produced `found: true` with
/// nothing ever generated.
///
/// Red-proved: reverting the probe's `2>"$errf"` back to `2>&1` (and the
/// grepped variable back to the merged one) turns this red — the stub's
/// stderr line satisfies the `grep -q '"key"'` check on the FIRST probe.
#[test]
fn the_wait_command_does_not_false_positive_on_key_text_in_mod_list_stderr() {
    let home = TempDir::new().unwrap();
    let stub_dir = TempDir::new().unwrap();
    let stub = stub_dir.path().join("fake-darkmux");
    fs::write(
        &stub,
        "#!/bin/sh\nprintf 'warning: unrecognized \"key\" in config\\n' >&2\nprintf '{\"mods\": []}\\n'\nexit 0\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let started = std::time::Instant::now();
    let out = run_wait_command_with_bin(
        home.path(),
        &create_mod_wait_command("sess-falsepos/1", "3"),
        &stub.to_string_lossy(),
    );
    let elapsed = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        out.status.success(),
        "an exit-0 mod list, however noisy on stderr, is not a step failure: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        !stdout.contains("\"found\":true"),
        "nothing was generated: `\"key\"` landing on stderr must not read as a match: stdout {stdout}\nstderr {stderr}"
    );
    assert!(
        stdout.contains("\"found\":false"),
        "the honest outcome for an empty store is the clean decline: {stdout}"
    );
    assert!(
        elapsed >= std::time::Duration::from_secs(3) && elapsed < std::time::Duration::from_secs(15),
        "the poll burns its full 3s bound rather than false-matching on the first probe: {elapsed:?}"
    );
}

/// (#2310 P4e, operator refinement) `mod_wait_seconds=0` — the DEFAULT, and
/// the unattended path's behavior — is "do not wait", not "wait zero
/// seconds and then check". It completes immediately with an honest output
/// saying no frontier monitor was expected, so the gate finds no mod and
/// the deliverer renders the finding as a question exactly as today.
///
/// Red-proved by deleting the `if [ "$bound" -eq 0 ]` early return: the loop
/// then probes the store once, finds nothing, and exits 1, so a CI run's
/// every finding would surface a step error instead of a detection.
#[test]
fn the_wait_command_does_not_wait_at_all_when_the_bound_is_zero() {
    let home = TempDir::new().unwrap();
    let started = std::time::Instant::now();
    let out = run_wait_command(home.path(), &create_mod_wait_command("sess-unattended/1", "0"));
    let elapsed = started.elapsed();

    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "0 must complete the step, never error it: stdout {stdout}\nstderr {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("\"waited\":false"), "{stdout}");
    assert!(stdout.contains("no frontier monitor expected"), "the reason is in the output: {stdout}");
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "0 must not consult the store or sleep, took {elapsed:?}"
    );
}

/// (#2310 P4e) The document default reaches a real launch. `--dry-run`
/// prints the resolved inputs, which is the surface an operator reads to
/// see what a launch will use — so this proves both the new
/// `MissionInput::default` plumbing and that `review` ships `0`.
/// Red-proved by removing `apply_input_defaults`'s call site: the line
/// disappears from the dry-run output and a real launch is refused for an
/// uncollected embedded placeholder.
#[test]
fn review_dry_run_resolves_mod_wait_seconds_to_the_documents_default() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-default-inputs",
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, "").unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--dry-run",
        ])
        .output()
        .expect("mission launch review --dry-run runs");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        stdout.contains("mod_wait_seconds = 0"),
        "the document's default must resolve into the launch's own inputs:\n{stdout}"
    );
}

/// (#2310 P4e) An operator-supplied value beats the document default —
/// the launcher must never substitute its own judgment for a typed one.
#[test]
fn a_supplied_mod_wait_seconds_beats_the_documents_default() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    let spec_path = workdir.path().join("workspace.json");
    fs::write(
        &spec_path,
        serde_json::json!({
            "name": "review-supplied-input",
            "sources": [{"id": "app", "path": app.to_string_lossy(), "ref": "main"}]
        })
        .to_string(),
    )
    .unwrap();
    let diff_path = workdir.path().join("d.diff");
    fs::write(&diff_path, "").unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args([
            "mission",
            "launch",
            "review",
            "--param",
            &format!("workspace={}", spec_path.display()),
            "--param",
            &format!("diff_file={}", diff_path.display()),
            "--param",
            "mod_wait_seconds=45",
            "--dry-run",
        ])
        .output()
        .expect("mission launch review --dry-run runs");
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("mod_wait_seconds = 45"), "{stdout}");
}

/// (#2406) END-TO-END: a phase that ships some tasks and cascade-abandons
/// others reaches the OPERATOR's board as `degraded`, not silently folded
/// into `complete`.
///
/// The fail-probe's p2 is exactly the shape the finding names — `t-dep2`
/// and `t-chain-err` run and complete (`run_on: ["complete","error"]`),
/// while `t-dep` and `t-chain` cascade-abandon off the errored `t-fail`.
/// Two completed tasks, two abandoned ones, all terminal.
///
/// This covers the wiring no unit test can: launcher → `envelope.json` →
/// `mission_status::degraded_phase_ids`'s real disk read → the `--json`
/// payload. `Degraded` drives `lifecycle::phase_complete` on purpose, so
/// disk says `complete` for this phase and always will — the board can only
/// tell the difference by reading the envelope back.
#[test]
fn fail_probe_board_reports_the_mixed_phase_as_degraded_not_complete() {
    let (home, flows) = fail_probe_fixture("true");
    let _ = launch_fail_probe(&home, &flows);

    let dir = one_mission_dir(&home);
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    let p2_outcome = envelope["phases"]
        .as_array()
        .expect("phases")
        .iter()
        .find(|p| p["phase_id"].as_str().is_some_and(|id| id.ends_with("-p2")))
        .expect("p2 in the envelope")
        .clone();
    assert_eq!(
        p2_outcome["outcome"],
        serde_json::json!("degraded"),
        "2 completed tasks + 2 cascade-abandoned ones is a MIX: {envelope}"
    );

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    let board: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let phases = &board["missions"][0]["phases"];
    assert_eq!(
        phases["degraded"], 1,
        "the mixed phase must land in its OWN bucket, not inside `complete`: {phases}"
    );
    assert_eq!(
        phases["complete"], 1,
        "three phases: p1 abandoned, p2 degraded, p3 complete: so exactly ONE clean: {phases}"
    );
    assert_eq!(phases["abandoned"], 1, "{phases}");
    assert_eq!(phases["total"], 3, "{phases}");

    // …and the human board says the word, not just the JSON.
    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("degraded"), "the board never says `degraded`:\n{text}");
}

// ─── #1711: `mission status` is no longer fleet-blind ──────────────────
//
// The daemon (#1705) fixed this by rolling missions up from the merged
// flow record set — local day-files PLUS the shared Redis stream — rather
// than from durable per-machine JSON alone. `mission status` reuses that
// EXACT aggregation (`darkmux_serve::build_runs`, already `pub` and
// already called by `darkmux run list` — #1905) rather than a second
// implementation.
//
// These tests never touch Redis (no `DARKMUX_REDIS_URL` is set, so the
// fleet half resolves to `SourceState::Off`) — they simulate "a peer's
// mission" the same way `build_runs`'s own aggregation is source-agnostic:
// a flow record naming a `mission_id` this machine has no durable JSON
// for, stamped with a foreign `machine_id`. That is exactly the shape a
// record arriving over the shared Redis stream would have once it reaches
// `build_flow_mission_index` — the function does not care whether the
// `Vec<serde_json::Value>` it folds came from a local day-file or a fleet
// read. This is "test against fakes", never a real peer.
//
// `mission status` calls `darkmux_serve::peer_mission_runs` — the NARROW
// half of #1705's aggregation (#1711 review finding: the full
// `darkmux_serve::build_runs`, also used by `darkmux run list`, redundantly
// reloads `Mission`/`Phase` JSON and rebuilds a `Run` for every local
// mission this board never uses).

/// One flow day-file with a mission this machine never launched — a
/// `mission start`/`mission close` (or no terminal record at all) pair
/// stamped with `machine_id: "peer-host"`, and zero corresponding
/// `~/.darkmux/missions/<id>/mission.json` on this machine.
fn write_peer_mission_day_file(
    flows: &std::path::Path,
    mission_id: &str,
    machine_id: &str,
    terminal_action: Option<&str>,
) {
    fs::create_dir_all(flows).unwrap();
    let rec = |ts: &str, action: &str| {
        serde_json::json!({
            "ts": ts, "level": "info", "category": "work", "tier": "local",
            "stage": "dispatch", "action": action, "handle": "review",
            "session_id": format!("{mission_id}-s1"), "machine_id": machine_id,
            "mission_id": mission_id,
        })
        .to_string()
    };
    // Dated one hour ago, not a fixed day: `mission status` reads only the
    // last `RUNS_FLOW_SCAN_WINDOW_DAYS` (14) of flow days, so a fixed
    // 2026-09-10 fixture silently fell out of the window on 2026-09-25 and
    // both tests below went red on every branch at once.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let start = now - 3600;
    let (day, start_ts) = utc_day_and_ts(start);
    let (_, close_ts) = utc_day_and_ts(start + 300);
    let mut lines = vec![rec(&start_ts, "mission.start")];
    if let Some(action) = terminal_action {
        lines.push(rec(&close_ts, action));
    }
    fs::write(flows.join(format!("{day}.jsonl")), lines.join("\n") + "\n").unwrap();
}

/// `(YYYY-MM-DD, YYYY-MM-DDTHH:MM:SSZ)` for a Unix time in UTC, without a
/// date crate: the days-to-civil-date conversion (Howard Hinnant's
/// `civil_from_days`).
fn utc_day_and_ts(unix_secs: i64) -> (String, String) {
    let days = unix_secs.div_euclid(86_400);
    let secs = unix_secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    let day = format!("{y:04}-{m:02}-{d:02}");
    let ts = format!("{day}T{:02}:{:02}:{:02}Z", secs / 3600, (secs % 3600) / 60, secs % 60);
    (day, ts)
}

#[test]
fn utc_day_and_ts_matches_known_dates() {
    assert_eq!(utc_day_and_ts(0), ("1970-01-01".into(), "1970-01-01T00:00:00Z".into()));
    // 2026-09-10T01:00:00Z, the fixture's old fixed date.
    assert_eq!(utc_day_and_ts(1_789_002_000), ("2026-09-10".into(), "2026-09-10T01:00:00Z".into()));
    // A leap day.
    assert_eq!(utc_day_and_ts(1_709_208_000).0, "2024-02-29");
}

#[test]
fn mission_status_json_surfaces_a_peer_mission_seen_only_via_the_flow_stream() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    write_peer_mission_day_file(flows.path(), "review-peer-1711", "peer-host", Some("mission.close"));

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("mission status --json must be JSON: {e}"));

    // Never in the local `missions` array — this machine has no durable
    // record for it, and #1711's whole point is that the OLD behavior
    // (silently absent everywhere) must not be replaced by a NEW bug
    // (silently merged into the local array as if it were owned here).
    assert_eq!(
        board["missions"].as_array().map(Vec::len),
        Some(0),
        "a peer mission must never land in the local `missions` array: {board}"
    );
    let peer = board["peer_missions"].as_array().expect("peer_missions must be an array");
    assert_eq!(peer.len(), 1, "the peer mission must surface exactly once: {board}");
    assert_eq!(peer[0]["id"], "review-peer-1711");
    assert_eq!(peer[0]["machine"], "peer-host");
    assert_eq!(peer[0]["tracked"], false, "an observed-not-owned row must say so on the wire");
    assert_eq!(peer[0]["status"], "complete", "a seen `mission close` must read as complete");
    assert_eq!(board["fleet"]["state"], "off", "no DARKMUX_REDIS_URL was set: this is a real Off");
    assert_eq!(board["summary"]["fleet_complete"], true, "`Off` is a correct, complete answer");
}

#[test]
fn mission_status_text_shows_a_rostered_but_silent_peer_distinctly_from_a_running_one() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // No terminal record at all, and the one session is far in the past —
    // this is the "rostered but silent" case: seen once, gone quiet, never
    // torn down on purpose. Must NOT read as "abandoned" (a verdict this
    // board cannot support) or "running" (it is not live).
    write_peer_mission_day_file(flows.path(), "review-peer-silent", "peer-2", None);

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("OBSERVED ON THE FLEET"),
        "a peer mission must get its own labeled section:\n{text}"
    );
    assert!(text.contains("peer-2"), "the row must name the machine that ran it:\n{text}");
    assert!(
        text.contains("silent") && !text.contains("aborted"),
        "a mission with no terminal record must read as silent, never as an aborted verdict:\n{text}"
    );
    // The board must not hang and must not crash — this is the exact
    // "degraded case" the issue asks for: a peer that went quiet, not one
    // that answered cleanly.
    assert!(out.status.success());
}

#[test]
fn mission_status_degrades_legibly_when_the_fleet_stream_could_not_be_read() {
    // (#1711 hard requirement) An unreachable-fleet simulation: point
    // `DARKMUX_REDIS_URL` at a host that refuses the connection outright
    // (loopback, a port nothing listens on) — bounded by
    // `REDIS_CONNECT_TIMEOUT`, so this must return promptly, never hang.
    // This is a fake unreachable service, never a real peer or a real
    // operator credential.
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_REDIS_URL", "redis://127.0.0.1:1/")
        .args(["mission", "status", "--json", "--all"])
        .timeout(std::time::Duration::from_secs(15))
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("mission status --json must be JSON: {e}"));
    assert_eq!(
        board["fleet"]["state"], "unavailable",
        "an unreachable Redis with nothing cached must read as unavailable: {board}"
    );
    assert_eq!(board["summary"]["fleet_complete"], false);
    assert_eq!(board["missions"].as_array().map(Vec::len), Some(0));
    assert_eq!(
        board["peer_missions"].as_array().map(Vec::len),
        Some(0),
        "no cached snapshot exists, so peer_missions must be empty, never fabricated: {board}"
    );

    // …and the human board admits it, never a false "board is clean".
    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_REDIS_URL", "redis://127.0.0.1:1/")
        .args(["mission", "status", "--all"])
        .timeout(std::time::Duration::from_secs(15))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        !text.contains("✓ board is clean"),
        "an incomplete fleet read must never render the unqualified green checkmark:\n{text}"
    );
    assert!(
        text.to_lowercase().contains("fleet"),
        "the board must name that the fleet-wide read did not complete:\n{text}"
    );
}

#[test]
fn mission_status_is_byte_identical_on_a_standalone_machine_with_no_peers() {
    // (#1711 hard requirement) The local-only case is UNCHANGED: a real
    // mission, launched and finalized exactly as before #1711, with no
    // flow records for any other mission and no Redis configured, must
    // still print the exact pre-#1711 clean-board line — no new section,
    // no new caveat.
    let (home, flows) = forward_dep_fixture();
    let launched = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "forward-dep"])
        .output()
        .unwrap();
    assert_eq!(launched.status.code(), Some(0));

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        !text.contains("OBSERVED ON THE FLEET"),
        "a standalone board with no peers must show no fleet section:\n{text}"
    );
    assert!(
        !text.to_lowercase().contains("fleet:"),
        "a standalone board must show no fleet-scope warning:\n{text}"
    );
    assert!(
        text.trim_end().ends_with("✓ board is clean: every mission's phases are reconciled"),
        "the exact pre-#1711 clean-board line must be unchanged:\n{text}"
    );

    let json_out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    let board: serde_json::Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(board["peer_missions"].as_array().map(Vec::len), Some(0));
    assert_eq!(board["fleet"]["state"], "off");
    assert_eq!(board["summary"]["fleet_complete"], true);
}

/// (#1711 review finding, PROVEN against real operator data) A mission with
/// no durable `Mission` JSON here, but whose flow records carry THIS
/// machine's OWN resolved id, is an ORPHAN — not a peer. Mislabeling it
/// "OBSERVED ON THE FLEET ... not owned by this machine" is actively wrong
/// when it IS this machine (a deleted mission dir, a malformed
/// `mission.json` the loader silently skips, or a subsystem that stamped
/// `mission_id` without minting under `missions_dir()`). This pins the
/// fix end to end through the real binary, not just the unit-level
/// aggregation.
#[test]
fn mission_status_never_labels_a_same_machine_orphan_as_observed_on_the_fleet() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // Same shape `write_peer_mission_day_file` uses, but `machine_id`
    // matches the child's OWN `DARKMUX_MACHINE_ID` below — that is the
    // whole point of this test.
    write_peer_mission_day_file(flows.path(), "orphan-local-1711", "this-machine", Some("mission.close"));

    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_MACHINE_ID", "this-machine")
        .args(["mission", "status", "--json", "--all"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let board: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("mission status --json must be JSON: {e}"));
    assert_eq!(
        board["peer_missions"].as_array().map(Vec::len),
        Some(0),
        "a same-machine orphan must never surface as a peer row: {board}"
    );
    assert_eq!(
        board["missions"].as_array().map(Vec::len),
        Some(0),
        "an orphan has no durable JSON, so it cannot be a local `missions` row either: {board}"
    );

    let human = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_MACHINE_ID", "this-machine")
        .args(["mission", "status", "--all"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        !text.contains("OBSERVED ON THE FLEET"),
        "a same-machine orphan must not spawn a fleet section at all:\n{text}"
    );
}

/// (#2678) A finished run records its own wall-clock in the envelope, so the
/// number that decides whether a CI job's `timeout-minutes` needs raising is
/// readable off the run's own artifact instead of inferred from workflow logs.
///
/// `procedural.noop` needs no model, network, or Docker — purely hermetic.
///
/// The assertion is that the field is PRESENT, which is the whole property:
/// `wall_ms` is `skip_serializing_if = "Option::is_none"`, so a launcher that
/// never stamps it writes no key at all and this goes red. A value assertion
/// is not available — the real duration is whatever the machine took — so the
/// bounds below only reject a value that could not be a measurement of this
/// run (a stamped zero-that-means-unmeasured, or a clock-derived absurdity).
#[test]
fn mission_launch_records_the_run_wall_clock_in_the_envelope() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "wall-clock-test",
        "name": "Wall Clock Test",
        "schema_version": "3.3",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{ "id": "s1", "kind": "procedural.noop" }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("wall-clock-test.json"), config_json).unwrap();

    darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .args(["mission", "launch", "wall-clock-test"])
        .assert()
        .success();

    let missions_dir = home.path().join("missions");
    let mission_dir = fs::read_dir(&missions_dir)
        .expect("missions/ must exist after a successful launch")
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.join("envelope.json").is_file())
        .expect("the launch must have persisted an envelope.json");

    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(mission_dir.join("envelope.json")).unwrap())
            .expect("envelope.json must be JSON");

    let wall_ms = envelope
        .get("wall_ms")
        .unwrap_or_else(|| panic!("envelope must record the run's wall-clock: {envelope}"))
        .as_u64()
        .unwrap_or_else(|| panic!("wall_ms must be a whole number of ms: {envelope}"));

    // A real elapsed measurement of a process that started, loaded a config,
    // ran a step and finalized. An hour would mean the clock, not the run.
    assert!(
        wall_ms < 3_600_000,
        "wall_ms must be this run's duration, not a clock artifact: {wall_ms}"
    );

    assert_eq!(
        envelope.get("schema_version").and_then(|v| v.as_str()),
        Some("1.6"),
        "the envelope's current schema (1.5 added wall_ms, 1.6 stop_reason; each additive ⇒ minor): {envelope}"
    );
}

// ---------------------------------------------------------------------------
// (#2855) `lab run stats`: which view prints, and the exit code. The text
// itself is tested in darkmux-lab (`stats_render_tests.rs`); these spawn the
// real binary because routing and exit codes exist only in the CLI, and CI's
// mutation job showed nothing else could catch them.
// ---------------------------------------------------------------------------

/// A minimal lab run directory: one billed 3 s stream of 300 tokens.
fn stats_run_dir(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
    let d = parent.join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(
        d.join("trajectory.jsonl"),
        concat!(
            r#"{"type":"dispatch.start","ts":1000,"model":"m"}"#, "\n",
            r#"{"type":"model.streaming.start","seq":1,"ts":1000}"#, "\n",
            r#"{"type":"model.streaming.end","seq":1,"ts":4000}"#, "\n",
            r#"{"type":"model.completed","seq":1,"usage":{"completion_tokens":300}}"#, "\n",
            r#"{"type":"dispatch.complete","ts":11000,"result":"stop","wall_ms":10000}"#, "\n",
        ),
    )
    .unwrap();
    d
}

fn stats_cmd(flows: &std::path::Path) -> Command {
    let mut c = darkmux_cmd();
    c.env("DARKMUX_FLOWS_DIR", flows);
    c
}

#[test]
fn lab_run_stats_one_run_prints_the_single_run_view() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    let out = stats_cmd(tmp.path()).args(["run", "stats"]).arg(&a).assert().success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(text.contains("stream gate") && text.contains("100 tok/s"), "{text}");
    assert!(!text.contains("cost per successful run"), "one run is not a set: {text}");
}

#[test]
fn lab_run_stats_one_run_json_is_the_run_record() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    let out = stats_cmd(tmp.path()).args(["run", "stats", "--json"]).arg(&a).assert().success();
    let v: serde_json::Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    assert_eq!(v["run"], "run-a");
    assert_eq!(v["tok_per_s"], 100.0);
}

#[test]
fn lab_run_stats_several_runs_print_the_set_view() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    let b = stats_run_dir(tmp.path(), "run-b");
    let out = stats_cmd(tmp.path()).args(["run", "stats"]).arg(&a).arg(&b).assert().success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(text.contains("cost per successful run") && text.contains("run-b"), "{text}");
}

#[test]
fn lab_run_stats_one_run_with_a_baseline_prints_the_comparison() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    let b = stats_run_dir(tmp.path(), "run-b");
    let out = stats_cmd(tmp.path())
        .args(["run", "stats"])
        .arg(&a)
        .arg("--baseline")
        .arg(&b)
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    assert!(text.contains("candidate") && text.contains("moved"), "{text}");
}

/// (4.0) `--json` is a contract and the verb MOVED (`lab run stats` -> `run
/// stats`): the whole document is pinned, not two fields of it. The goldens
/// were captured from the moved code, which is the pre-move handler verbatim.
#[test]
fn run_stats_json_shapes_are_pinned_by_golden() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    let b = stats_run_dir(tmp.path(), "run-b");
    let json = |args: &[&std::path::Path], baseline: Option<&std::path::Path>| -> serde_json::Value {
        let mut c = stats_cmd(tmp.path());
        c.args(["run", "stats", "--json"]).args(args);
        if let Some(bl) = baseline {
            c.arg("--baseline").arg(bl);
        }
        serde_json::from_slice(&c.assert().success().get_output().stdout).unwrap()
    };
    let golden = |g: &str| -> serde_json::Value { serde_json::from_str(g).unwrap() };
    // `gather_ms` is pinned present and an integer; its reading is the runner's.
    let clock_free = |mut v: serde_json::Value| {
        each_gather_ms(&mut v, &mut |x| {
            assert!(x.is_u64(), "gather_ms is a whole number of ms: {x}");
            *x = 0.into();
        });
        v
    };
    // A slow runner's reading, made deterministic: the comparison must not see it.
    let slow = |mut v: serde_json::Value| {
        each_gather_ms(&mut v, &mut |x| *x = 7.into());
        v
    };
    let single_golden = golden(include_str!("fixtures/run-stats-single.golden.json"));
    let set_golden = golden(include_str!("fixtures/run-stats-set.golden.json"));
    let single = json(&[&a], None);
    let set = json(&[&a, &b], Some(&b));
    assert_eq!(clock_free(slow(single.clone())), single_golden);
    assert_eq!(clock_free(slow(set.clone())), set_golden);
    assert_eq!(clock_free(single), single_golden);
    assert_eq!(clock_free(set), set_golden);
}

/// Every `gather_ms` in a `run stats` document: the flow scan's own
/// wall-clock cost, so a slow runner reads 1 ms or more where a fast one
/// reads 0.
fn each_gather_ms(v: &mut serde_json::Value, f: &mut impl FnMut(&mut serde_json::Value)) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                if k == "gather_ms" {
                    f(x);
                } else {
                    each_gather_ms(x, f);
                }
            }
        }
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| each_gather_ms(x, f)),
        _ => {}
    }
}

/// A lab run dir the scanner recognizes: a lifecycle record (the marker) and a
/// manifest carrying the given `verify`.
fn lab_run_with_manifest(dir: &std::path::Path, workload: &str, verify: serde_json::Value) {
    fs::create_dir_all(dir).unwrap();
    let id = dir.file_name().unwrap().to_string_lossy().to_string();
    let lifecycle = serde_json::json!({
        "schema_version": "1.1", "run_id": id, "kind": "lab", "workload": workload,
        "profile": "default", "started_at_ms": 1_700_000_000_000u64, "status": "complete",
    });
    fs::write(dir.join("lifecycle.json"), lifecycle.to_string()).unwrap();
    let manifest = serde_json::json!({
        "schema_version": 5, "run_id": id, "workload": workload, "ok": true, "verify": verify,
    });
    fs::write(dir.join("manifest.json"), manifest.to_string()).unwrap();
}

/// (#2494) The verify outcome is visible in `run list` itself: a run that
/// dispatched fine and failed its tests must not read as a clean one.
#[test]
fn run_list_shows_a_failed_verify_beside_a_good_dispatch() {
    let home = tempfile::TempDir::new().unwrap();
    let lab = home.path().join("lab");
    let failed = serde_json::json!({"passed": false, "details": "2 tests failed"});
    lab_run_with_manifest(&lab.join("quick-coding-1"), "quick-coding", failed);
    lab_run_with_manifest(&lab.join("quick-q-1"), "quick-q", serde_json::Value::Null);
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", home.path().join("flows"))
        .args(["run", "list", "--kind", "lab"])
        .assert()
        .success();
    let text = String::from_utf8_lossy(&out.get_output().stdout).to_string();
    let line = |id: &str| text.lines().find(|l| l.contains(id)).unwrap_or_else(|| panic!("{id} listed: {text}")).to_string();
    assert!(line("quick-coding-1").contains("verify FAIL"), "{text}");
    assert!(line("quick-coding-1").contains("complete"), "status stays the dispatch result: {text}");
    assert!(line("quick-q-1").contains("verify \u{2014}"), "not checked is not a pass: {text}");
    assert!(!line("quick-q-1").contains("FAIL"), "{text}");
}

/// A set with a run that cannot be read fails, so a script cannot mistake a
/// partial set for a whole one.
#[test]
fn lab_run_stats_a_set_with_an_unreadable_run_exits_1() {
    let tmp = tempfile::TempDir::new().unwrap();
    let a = stats_run_dir(tmp.path(), "run-a");
    stats_cmd(tmp.path())
        .args(["run", "stats"])
        .arg(&a)
        .arg(tmp.path().join("no-such-run"))
        .assert()
        .code(1);
}

// ===== (#2947) bad enum config refuses at every entry point =============

/// For every registered enum setting with an env var, and every CLI entry
/// point its `scopes` names, spawn that entry point with an unregistered
/// value and assert it refuses, naming the raw value, the env var, and
/// every valid value. This is the half the in-process conformance test
/// (`config_cmd::every_enum_setting_obeys_the_rule_on_every_surface`)
/// cannot prove: that the entry point actually CALLS the preflight.
///
/// `PATH` is emptied for the child, so if a preflight were ever removed the
/// command still cannot reach Docker, `lms` or any model: it fails for some
/// other reason, and the assertions on the refusal text turn it red. The
/// config-file tier is not exercised here: under `cargo test` the child's
/// config tier is empty by construction (see the spawn helpers' doc), so
/// that tier is covered in-process instead.
#[test]
fn every_enum_setting_is_refused_by_every_cli_entry_point_that_consumes_it() {
    use darkmux_types::config_enum::{Scope, ENUM_SETTINGS};
    let empty_path = TempDir::new().unwrap();
    let mut exercised = 0;
    for s in ENUM_SETTINGS {
        let Some(var) = s.env else { continue };
        for scope in s.scopes {
            let cases: &[&[&str]] = match scope {
                // `--skip-preflight` too: it skips the Docker/daemon probe,
                // never the bad-config refusal.
                Scope::Dispatch => &[
                    &["dispatch", "code-reviewer", "hello"],
                    &["dispatch", "--skip-preflight", "code-reviewer", "hello"],
                ],
                Scope::MissionLaunch => &[&["mission", "launch", "review", "--dry-run"]],
                Scope::LabRun => &[&["lab", "run", "quick-q"]],
                // No CLI verb starts fleet submission on its own; covered
                // by darkmux-fleet's `configured_provider` test.
                Scope::FleetSubmission => continue,
                // `serve` is not a spawnable no-model verb: it binds a
                // port. Its enum refusals (`fleet.busy_policy`,
                // `fleet.identity.provider`) are covered in-process by
                // darkmux-types' `the_serve_preflight_refuses_a_bad_fleet_listener_enum`.
                Scope::Serve => continue,
                // `client serve` binds a port too, so a missing preflight
                // would hang here rather than fail. Its enum refusals
                // (`runtime.sandbox`, `clients.remote`) are covered
                // in-process: `config_cmd::every_enum_setting_obeys_the_rule_on_every_surface`
                // runs its preflight, and darkmux-serve's
                // `clients_remote_is_read_at_the_start_and_a_bad_value_refuses`
                // the read at its start.
                Scope::ClientServe => continue,
            };
            for args in cases {
                let mut cmd = darkmux_std_cmd();
                cmd.env("PATH", empty_path.path()).env(var, "zz-bad-env").args(*args);
                // The isolated roots the helper picked, read off the
                // command it built, so what the refused run WROTE can be
                // checked.
                let roots: Vec<std::path::PathBuf> = cmd
                    .get_envs()
                    .filter(|(k, _)| *k == "HOME" || *k == "DARKMUX_HOME")
                    .filter_map(|(_, v)| v.map(std::path::PathBuf::from))
                    .collect();
                assert_eq!(roots.len(), 2, "the spawn helper no longer sets both roots");
                let out = cmd.output().unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success(), "{args:?} with {var}=zz-bad-env succeeded: {stderr}");
                // The ENTRY POINT's own refusal, by its label: a refusal
                // from a primitive further down (`dispatch:` under `lab
                // run`) would mean the entry point minted first.
                let lead = format!("{}: refusing to start: bad config", scope.label());
                assert!(
                    stderr.contains(&lead) && stderr.contains("`zz-bad-env`"),
                    "{args:?} did not refuse at its own preflight ({lead}) for {var}: {stderr}"
                );
                assert!(stderr.contains(var), "{args:?}: the refusal must name {var}: {stderr}");
                for (t, _) in s.values {
                    assert!(stderr.contains(t), "{args:?}: valid value `{t}` missing: {stderr}");
                }
                // Nothing minted: the only file a refused entry point may
                // leave is its process-start liveness marker.
                let mut written = Vec::new();
                for root in &roots {
                    collect_files(root, &mut written);
                }
                written.retain(|p| !p.components().any(|c| c.as_os_str() == "liveness"));
                assert!(written.is_empty(), "{args:?} wrote state before refusing: {written:?}");
                exercised += 1;
            }
        }
    }
    assert!(exercised >= 12, "only {exercised} (setting, entry point) pairs exercised");
}

/// (#2902 step 5) An unregistered endpoint budget `policy` in
/// `profiles.json` is refused at preflight by every CLI entry point that
/// dispatches, naming the raw value, where it was set (the profiles.json
/// path) and the valid values, before anything is minted. `PATH` is empty,
/// so a missing preflight fails for some other reason and the text
/// assertions turn red.
#[test]
fn an_unregistered_endpoint_budget_policy_is_refused_by_every_dispatching_entry_point() {
    let empty_path = TempDir::new().unwrap();
    let reg_dir = TempDir::new().unwrap();
    let profiles = reg_dir.path().join("profiles.json");
    std::fs::write(
        &profiles,
        r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":4096}]}},
            "endpoints":{"azure":{"url":"https://h.example/v1",
                "limits":{"policy":"stop","window":{"period":"1d","tokens":5}}}}}"#,
    )
    .unwrap();
    let cases: &[(&str, &[&str])] = &[
        ("dispatch", &["dispatch", "code-reviewer", "hello"]),
        ("dispatch", &["dispatch", "--skip-preflight", "code-reviewer", "hello"]),
        ("mission launch", &["mission", "launch", "review", "--dry-run"]),
        ("lab run", &["lab", "run", "quick-q"]),
    ];
    for (label, args) in cases {
        let out = darkmux_std_cmd()
            .env("PATH", empty_path.path())
            .env("DARKMUX_PROFILES", &profiles)
            .args(*args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded: {stderr}");
        assert!(stderr.contains(&format!("{label}: refusing to start: bad config")), "{args:?}: {stderr}");
        assert!(stderr.contains("`stop`"), "{args:?} names the raw value: {stderr}");
        assert!(stderr.contains("endpoints.azure.limits.policy"), "{args:?} names where: {stderr}");
        for v in ["off", "warn", "wait"] {
            assert!(stderr.contains(v), "{args:?}: valid value `{v}` missing: {stderr}");
        }
    }
    // (review M2) A typo elsewhere in `limits` (here a quoted number) makes
    // the whole value unreadable; it is refused by path, never run as no
    // budget.
    std::fs::write(
        &profiles,
        r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":4096}]}},
            "endpoints":{"azure":{"url":"https://h.example/v1",
                "limits":{"window":{"period":"1d","tokens":"2M"}}}}}"#,
    )
    .unwrap();
    let out = darkmux_std_cmd()
        .env("PATH", empty_path.path())
        .env("DARKMUX_PROFILES", &profiles)
        .args(["dispatch", "code-reviewer", "hello"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("dispatch: refusing to start: bad config"), "{stderr}");
    assert!(stderr.contains("endpoints.azure.limits") && stderr.contains("2M"), "{stderr}");
    // A registered policy passes the preflight (the command then fails for
    // its own reasons, never with the bad-config refusal).
    std::fs::write(
        &profiles,
        r#"{"profiles":{"p":{"models":[{"id":"m","n_ctx":4096}]}},
            "endpoints":{"azure":{"url":"https://h.example/v1",
                "limits":{"policy":"wait","window":{"period":"1d","tokens":5}}}}}"#,
    )
    .unwrap();
    let out = darkmux_std_cmd()
        .env("PATH", empty_path.path())
        .env("DARKMUX_PROFILES", &profiles)
        .args(["dispatch", "code-reviewer", "hello"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&out.stderr).contains("refusing to start: bad config"));
}

/// (#3035) Endpoint limits that cannot work are refused at preflight by every
/// dispatching entry point, naming the endpoint and the reason: a `wait`
/// policy with no rolling window (a dispatch's own cap has nothing that frees
/// room), and `concurrent_calls` on a managed endpoint (the scheduler owns
/// its parallelism).
#[test]
fn endpoint_limits_that_cannot_work_are_refused_at_preflight() {
    let empty_path = TempDir::new().unwrap();
    let reg_dir = TempDir::new().unwrap();
    let profiles = reg_dir.path().join("profiles.json");
    let cases: &[(&str, &str, &str)] = &[
        (
            r#"{"url":"https://h.example/v1","limits":{"tokens_per_dispatch":5,"policy":"wait"}}"#,
            "endpoints.azure.limits",
            "window",
        ),
        (r#"{"managed":"lmstudio","limits":{"concurrent_calls":2}}"#, "endpoints.azure.limits", "scheduler"),
    ];
    for (endpoint, where_, why) in cases {
        std::fs::write(
            &profiles,
            format!(r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":4096}}]}}}},"endpoints":{{"azure":{endpoint}}}}}"#),
        )
        .unwrap();
        for args in [&["dispatch", "code-reviewer", "hello"][..], &["mission", "launch", "review", "--dry-run"][..]] {
            let out = darkmux_std_cmd()
                .env("PATH", empty_path.path())
                .env("DARKMUX_PROFILES", &profiles)
                .args(args)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?}: {stderr}");
            assert!(stderr.contains("refusing to start: bad config"), "{args:?}: {stderr}");
            assert!(stderr.contains(where_) && stderr.contains(why), "{args:?} ({endpoint}): {stderr}");
        }
    }
}

/// (#3035) The retired `remote.*` keys are refused by `config set`, naming the
/// `endpoints.<id>.limits` field that replaced each, through the real binary.
#[test]
fn config_set_refuses_the_retired_remote_keys_naming_the_endpoint_limit() {
    for (key, field) in [
        ("remote.max_tokens_per_execution", "limits.tokens_per_dispatch"),
        ("remote.max_tokens_per_step", "limits.tokens_per_dispatch"),
        ("remote.step_budget_policy", "limits.policy"),
        ("remote.concurrent_cap", "limits.concurrent_calls"),
    ] {
        let out = darkmux_cmd().args(["config", "set", key, "5000"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{key}: {stderr}");
        assert!(stderr.contains(key) && stderr.contains(field), "{key}: {stderr}");
    }
}

/// A retired setting's env var whose silent loss would change behavior, still
/// set, is refused at CLI entry like any other bad config: `DARKMUX_CREW_DIR`
/// names its replacement.
#[test]
fn a_leftover_retired_env_var_is_refused_at_preflight_naming_the_replacement() {
    let cases = [
        ("DARKMUX_CREW_DIR", "env var DARKMUX_CREW_DIR (/x) is refused: removed in 5.0"),
        // (#3035) Ignoring a spend cap would remove the cap, so these refuse.
        ("DARKMUX_REMOTE_MAX_TOKENS_PER_STEP", "env var DARKMUX_REMOTE_MAX_TOKENS_PER_STEP (/x) is refused: removed in 5.0"),
        (
            "DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION",
            "env var DARKMUX_REMOTE_MAX_TOKENS_PER_EXECUTION (/x) is refused: removed in 5.0",
        ),
    ];
    for (var, says) in cases {
        let empty_path = TempDir::new().unwrap();
        let value = "/x";
        let out = darkmux_std_cmd()
            .env("PATH", empty_path.path())
            .env(var, value)
            .args(["dispatch", "code-reviewer", "hello"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{var} must refuse: {stderr}");
        assert!(stderr.contains("refusing to start: bad config"), "{var}: {stderr}");
        assert!(stderr.contains(says), "{var}: {stderr}");
    }
}

/// (operator, 2026-10-01) A retired env var that nothing reads and whose
/// absence loses nothing (`DARKMUX_NOTEBOOK_DIR`, `DARKMUX_RADIO_ROUTER_PROFILE`)
/// is a warning, not a refusal: the command runs and says once, on stderr,
/// that the variable is ignored and what to do (the `DARKMUX_REMOTE_*` limits
/// 5.0 moved to each endpoint are among them, #3035). A leftover whose silent
/// loss would change behavior (the state-location `DARKMUX_CREW_DIR`) still
/// refuses (the tests above and below).
#[test]
fn a_harmless_retired_env_var_warns_and_the_command_runs() {
    for var in [
        "DARKMUX_NOTEBOOK_DIR",
        "DARKMUX_RADIO_ROUTER_PROFILE",
        "DARKMUX_REMOTE_STEP_BUDGET_POLICY",
        "DARKMUX_REMOTE_CONCURRENT_CAP",
    ] {
        let out = darkmux_std_cmd().env(var, "/x").args(["role", "list"]).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{var} must not refuse: {stderr}");
        assert!(!stderr.contains("refusing to start"), "{var}: {stderr}");
        assert!(stderr.contains(&format!("warning: env var {var} (/x) is ignored")), "{var}: {stderr}");
        assert_eq!(stderr.matches(&format!("env var {var}")).count(), 1, "warned once: {stderr}");
    }
}

/// A retired setting's env var is refused by EVERY command, through the one
/// check at CLI entry: a read-only verb (`mission status`, `role list`, a
/// lesson read) that uses the darkmux root refuses as loudly as a dispatch.
#[test]
fn a_retired_env_var_is_refused_by_read_only_commands_too() {
    let cases: [&[&str]; 4] =
        [&["mission", "status"], &["role", "list"], &["memory", "lesson", "list"], &["machine", "status"]];
    for args in cases {
        let out = darkmux_std_cmd().env("DARKMUX_CREW_DIR", "/x").args(args).output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} must refuse: {stderr}");
        assert!(stderr.contains("refusing to start"), "{args:?}: {stderr}");
        assert!(stderr.contains("DARKMUX_CREW_DIR"), "{args:?}: {stderr}");
    }
}

/// `serve` refuses too, before it binds anything. Spawned with a deadline: a
/// daemon that does start would otherwise hang this test.
#[test]
fn serve_refuses_a_retired_env_var_before_binding() {
    let mut cmd = darkmux_std_cmd();
    let mut child = cmd
        .env("DARKMUX_CREW_DIR", "/x")
        .args(["serve", "--bind", "127.0.0.1", "--port", "38917"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break Some(s);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    let status = status.expect("`serve` started with a retired env var set instead of refusing");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(!status.success(), "{stderr}");
    assert!(stderr.contains("refusing to start") && stderr.contains("DARKMUX_CREW_DIR"), "{stderr}");
}

/// The exemptions: `doctor` and `config` still run with a retired env var
/// set, because they are how the operator finds and fixes it. Doctor reports
/// it; neither refuses to start.
#[test]
fn doctor_and_config_run_with_a_retired_env_var_set() {
    for args in [&["config", "list"][..], &["doctor"][..]] {
        let out = darkmux_std_cmd().env("DARKMUX_CREW_DIR", "/x").args(args).output().unwrap();
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!text.contains("refusing to start"), "{args:?} must not refuse: {text}");
    }
    let doctor = darkmux_std_cmd().env("DARKMUX_CREW_DIR", "/x").arg("doctor").output().unwrap();
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("DARKMUX_CREW_DIR"), "doctor names the leftover");
}

fn collect_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else {
            out.push(p);
        }
    }
}

/// (#2947) `config set <key>` with no value prints that key's values with
/// their meanings (and exits 2, review C7: a forgotten value still fails a
/// script). `config list` prints its value help only to a terminal, so a
/// captured run (a pipe, or the daemon's config-list console panel, which
/// shows stderr as a warning; review C5) has EMPTY stderr.
#[test]
fn bare_config_set_lists_every_enum_value_and_config_list_keeps_captured_stderr_empty() {
    use darkmux_types::config_enum::ENUM_SETTINGS;
    for panel in [None, Some("config-list")] {
        let mut cmd = darkmux_cmd();
        cmd.args(["config", "list"]);
        if let Some(p) = panel {
            cmd.env("DARKMUX_PANEL", p);
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty(), "captured `config list` wrote stderr: {}", String::from_utf8_lossy(&out.stderr));
    }
    // Scalar settings: a per-item one (`hooks.rules[].match.level`) has no
    // `config set` key of its own.
    for s in ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()) {
        let out = darkmux_cmd().args(["config", "set", s.key]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(2), "`config set {}` with no value must exit 2", s.key);
        for (t, m) in s.values {
            assert!(stdout.contains(t) && stdout.contains(m), "`config set {}` lacks {t}: {stdout}", s.key);
        }
    }
}

/// (#2947 review C4) `darkmux radio` refuses bad enum config up front, under
/// its own label, rather than degrading into an answering-seat fallback.
#[test]
fn radio_refuses_bad_enum_config_before_routing() {
    let empty_path = TempDir::new().unwrap();
    let out = darkmux_cmd()
        .env("PATH", empty_path.path())
        .env("DARKMUX_THERMAL_PAUSE_AT", "seroius")
        .args(["radio", "what is running"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("radio: dispatch: refusing to start: bad config"), "{stderr}");
    assert!(!stdout.contains("falling back") && !stderr.contains("falling back"), "{stdout}{stderr}");
}

// ─── `darkmux lab` characterization (lab_cli split) ────────────────────
//
// These pin what `darkmux lab …` prints and exits with, end to end, for the
// paths that need a dispatch: `lab loop` (every override flag, the A/B
// arms), `lab run` and its recorded-run sub-verbs, `characterize`, `tune`.
// No model and no Docker: each workload is a `prompt` workload bound to the
// tool-less `pr-reviewer` role, staffed by a `RespondingStubServer`
// endpoint, so the dispatch is a host `curl` to the stub.

/// Marker a recorded lesson carries into the `--ab` treatment arm's prompt.
const LAB_LESSON_MARKER: &str = "LABCHAR-LESSON-MARKER";

/// One isolated lab root: a stub endpoint, a profiles registry staffing it,
/// and three user-tier `prompt` workloads (no verify, a verify the stub's
/// "ack" passes, a verify it fails).
struct LabStub {
    home: TempDir,
    flows: TempDir,
    profiles: std::path::PathBuf,
}

impl LabStub {
    fn new(stub: &RespondingStubServer) -> Self {
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        fs::write(&profiles, responding_endpoint_profiles_json(stub.port)).unwrap();
        let workloads = home.path().join("workloads");
        fs::create_dir_all(&workloads).unwrap();
        for (id, verify) in [
            ("labchar", serde_json::Value::Null),
            ("labchar-pass", serde_json::json!({ "must_contain": ["ack"] })),
            ("labchar-fail", serde_json::json!({ "must_contain": ["zzz-never"] })),
        ] {
            let mut w = serde_json::json!({
                "id": id,
                "provider": "prompt",
                "description": "lab_cli characterization fixture",
                "role": "pr-reviewer",
                "prompt": "say ack"
            });
            if !verify.is_null() {
                w["verify"] = verify;
            }
            fs::write(
                workloads.join(format!("{id}.json")),
                serde_json::json!({ "workload": w }).to_string(),
            )
            .unwrap();
        }
        Self { home, flows, profiles }
    }

    fn cmd(&self) -> Command {
        let mut cmd = darkmux_cmd();
        cmd.current_dir(self.home.path())
            .env("DARKMUX_HOME", self.home.path())
            .env("DARKMUX_FLOWS_DIR", self.flows.path())
            .env("DARKMUX_REDIS_URL", "");
        cmd
    }

    fn profiles(&self) -> &str {
        self.profiles.to_str().unwrap()
    }

    fn run_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = fs::read_dir(self.home.path().join("lab"))
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        ids.sort();
        ids
    }

    fn record_lesson(&self) {
        self.cmd()
            .args(["memory", "lesson", "add", "--title", "labchar rule", "--body"])
            .arg(format!("{LAB_LESSON_MARKER} because it is characterized"))
            .assert()
            .success();
    }
}

fn out_text(out: &std::process::Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

/// Every `lab loop` override flag reaches the report's `loop_config`, in
/// the documented order, with its own spelling and unit.
#[test]
fn lab_loop_every_flag_reaches_the_loop_config_in_order() {
    let stub = RespondingStubServer::start();
    let lab = LabStub::new(&stub);
    let out = lab
        .cmd()
        .args(["lab", "loop", "labchar", "--profile", "stub", "--profiles-file", lab.profiles()])
        .args(["--max-turns", "7", "--max-tokens", "900", "--timeout", "33"])
        .args(["--compact-threshold-tokens", "4000", "--compact-threshold-ratio", "0.5"])
        .args(["--compact-strategy", "narrative", "--bail-after-compactions", "2"])
        .args(["--context-window", "16000", "--json"])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    let report: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} / {stderr}"));
    assert_eq!(
        report["loop_config"],
        serde_json::json!([
            "profile=stub",
            format!("profiles-file={}", lab.profiles()),
            "max-turns=7",
            "max-tokens=900",
            "timeout=33s",
            "compact-threshold-tokens=4000",
            "compact-threshold-ratio=0.5",
            "compact-strategy=narrative",
            "bail-after-compactions=2",
            "context-window=16000",
        ])
    );
    // (#2982) A prompt workload with no verify spec checked nothing, so its
    // verify is null and zero tool calls read as a failure, not a pass.
    assert_eq!(report["verdict"], "failed", "{stdout}");
    assert_eq!(report["verify_passed"], serde_json::Value::Null, "{stdout}");
    assert!(report["run_id"].as_str().unwrap().starts_with("labchar-stub-"), "{stdout}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// No override at all reads as "profile defaults"; the profile then comes
/// from the registry's default, not a flag.
#[test]
fn lab_loop_without_overrides_reports_profile_defaults() {
    let stub = RespondingStubServer::start();
    let lab = LabStub::new(&stub);
    let out = lab
        .cmd()
        .env("DARKMUX_PROFILES", &lab.profiles)
        .args(["lab", "loop", "labchar-pass", "--json"])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    let report: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} / {stderr}"));
    assert_eq!(report["loop_config"], serde_json::json!(["profile defaults (no overrides)"]));
    assert_eq!(report["verdict"], "inert-false-pass", "{stdout}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// The human report prints the verdict line and the joined loop config.
#[test]
fn lab_loop_human_report_renders_the_loop_config_line() {
    let stub = RespondingStubServer::start();
    let lab = LabStub::new(&stub);
    let out = lab
        .cmd()
        .args(["lab", "loop", "labchar-pass", "--profile", "stub", "--profiles-file", lab.profiles()])
        .args(["--max-turns", "3", "--compact-strategy", "Structured_Slot"])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert!(stdout.contains("loop verdict: INERT-FALSE-PASS"), "{stdout}");
    let want = format!(
        "  loop config:  profile=stub, profiles-file={}, max-turns=3, compact-strategy=Structured_Slot\n",
        lab.profiles()
    );
    assert!(stdout.contains(&want), "{stdout}");
    assert!(!stderr.contains("… A/B"), "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// `--compact-strategy` is parsed before any dispatch; an unknown value is
/// refused by name. The adaptive ratio is range-checked at both ends.
#[test]
fn lab_loop_refuses_bad_compaction_values_before_dispatch() {
    let lab = LabStub::new(&RespondingStubServer::start());
    let base = ["lab", "loop", "labchar", "--profile", "stub"];
    lab.cmd()
        .args(base)
        .args(["--profiles-file", lab.profiles(), "--compact-strategy", "bogus"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "unknown --compact-strategy `bogus` (expected `narrative` or `structured-slot`)",
        ));
    for bad in ["0.09", "0.95"] {
        lab.cmd()
            .args(base)
            .args(["--profiles-file", lab.profiles(), "--compact-threshold-ratio", bad])
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "--compact-threshold-ratio {bad} is out of range (expected 0.1–0.9)"
            )));
    }
    assert!(lab.run_ids().is_empty(), "a refused value dispatches nothing: {:?}", lab.run_ids());
    for ok in ["0.1", "0.9"] {
        let out = lab
            .cmd()
            .args(base)
            .args(["--profiles-file", lab.profiles(), "--compact-threshold-ratio", ok, "--json"])
            .output()
            .unwrap();
        let (stdout, stderr) = out_text(&out);
        assert!(stdout.contains(&format!("compact-threshold-ratio={ok}")), "{stdout} / {stderr}");
    }
}

/// `--ab` with nothing to inject refuses before dispatching, and names the
/// remedy that fits whether a mission was given.
#[test]
fn lab_loop_ab_with_nothing_to_inject_names_the_remedy() {
    let lab = LabStub::new(&RespondingStubServer::start());
    lab.cmd()
        .args(["lab", "loop", "labchar", "--profile", "stub", "--profiles-file", lab.profiles(), "--ab"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--ab: nothing to inject: no authored lessons for this repo. Record a lesson \
             (`darkmux memory lesson add`) or pass --inject-from-mission <id> to add a \
             mission's cautions, then retry.",
        ));
    lab.cmd()
        .args(["lab", "loop", "labchar", "--profile", "stub", "--profiles-file", lab.profiles()])
        .args(["--ab", "--inject-from-mission", "m-char"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--ab: nothing to inject: no authored lessons for this repo and no detected \
             cautions for mission `m-char`. Record a lesson (`darkmux memory lesson add`), \
             then retry.",
        ));
    assert!(lab.run_ids().is_empty(), "{:?}", lab.run_ids());
}

/// Replies "ack" only when the request carries the recorded lesson, so the
/// WITH arm passes verify and the WITHOUT arm does not.
fn ack_only_with_lesson(request: &str) -> String {
    if request.contains(LAB_LESSON_MARKER) { "ack" } else { "nope" }.to_string()
}

/// The inverse: the lesson makes the reply fail verify.
fn ack_only_without_lesson(request: &str) -> String {
    if request.contains(LAB_LESSON_MARKER) { "nope" } else { "ack" }.to_string()
}

fn run_ab(reply: fn(&str) -> String, json: bool) -> (std::process::Output, LabStub) {
    let stub = RespondingStubServer::start_with(reply);
    let lab = LabStub::new(&stub);
    lab.record_lesson();
    let mut cmd = lab.cmd();
    cmd.args(["lab", "loop", "labchar-pass", "--profile", "stub", "--profiles-file", lab.profiles()])
        .args(["--max-turns", "4", "--ab"]);
    if json {
        cmd.arg("--json");
    }
    (cmd.output().unwrap(), lab)
}

/// `--ab --json`: one object with both arms, the injected size, and the
/// verdict shift; the exit code follows the WITH arm; no progress lines.
#[test]
fn lab_loop_ab_json_reports_both_arms_and_an_improvement() {
    let (out, lab) = run_ab(ack_only_with_lesson, true);
    let (stdout, stderr) = out_text(&out);
    let v: serde_json::Value =
        serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout} / {stderr}"));
    assert_eq!(v["ab"], true);
    assert_eq!(v["verdict_shift"], "improved", "{stdout}");
    assert_eq!(v["without"]["verdict"], "failed");
    assert_eq!(v["with"]["verdict"], "inert-false-pass");
    assert!(v["injected_context_chars"].as_u64().unwrap() > LAB_LESSON_MARKER.len() as u64);
    for arm in ["with", "without"] {
        assert_eq!(v[arm]["loop_config"], serde_json::json!([
            "profile=stub",
            format!("profiles-file={}", lab.profiles()),
            "max-turns=4",
        ]));
    }
    assert_ne!(v["with"]["run_id"], v["without"]["run_id"]);
    assert_eq!(lab.run_ids().len(), 2);
    assert!(!stderr.contains("… A/B"), "{stderr}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// `--ab` human render: both progress lines on stderr, then the A/B block.
#[test]
fn lab_loop_ab_human_render_shows_a_regression() {
    let (out, _lab) = run_ab(ack_only_without_lesson, false);
    let (stdout, stderr) = out_text(&out);
    assert!(stderr.contains("… A/B: baseline run (WITHOUT engagement-context)\n"), "{stderr}");
    let chars: String = stderr
        .split("… A/B: treatment run (WITH ")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .unwrap_or_else(|| panic!("{stderr}"))
        .to_string();
    assert!(stderr.contains(&format!("(WITH {chars} chars of engagement-context)\n")), "{stderr}");
    let block = format!(
        "\n── engagement-context A/B (#1004) ──\n  without context: inert-false-pass\n  \
         with context:    failed ({chars} chars injected)\n  verdict shift:   regressed\n"
    );
    assert!(stdout.ends_with(&block), "{stdout}");
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// `lab run <w>`: the summary block, the exit code gated on verify, and
/// `--quiet` suppressing the summary. No workload and no sub-verb refuses.
#[test]
fn lab_run_dispatch_summary_and_exit_code() {
    let lab = LabStub::new(&RespondingStubServer::start());
    let out = lab
        .cmd()
        .args(["lab", "run", "labchar-pass", "--profile", "stub", "--profiles-file", lab.profiles()])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout} / {stderr}");
    let id = lab.run_ids().pop().unwrap();
    assert!(stdout.contains(&format!("\n1 run(s): 1 completed, 0 errored\n  {id}: ")), "{stdout}");

    let out = lab
        .cmd()
        .args(["lab", "run", "labchar-fail", "--profile", "stub", "--profiles-file", lab.profiles(), "-q"])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(1), "a failed verify exits 1: {stderr}");
    assert!(!stdout.contains("run(s) complete"), "{stdout}");

    lab.cmd()
        .args(["lab", "run"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("required arguments were not provided").and(predicate::str::contains("<WORKLOAD>")));
}

/// `run inspect`/`list`/`compare` over runs this test recorded.
#[test]
fn lab_run_inspect_list_and_compare_render_recorded_runs() {
    let lab = LabStub::new(&RespondingStubServer::start());
    for w in ["labchar", "labchar-pass", "labchar-fail"] {
        lab.cmd()
            .args(["lab", "run", w, "--profile", "stub", "--profiles-file", lab.profiles(), "-q"])
            .output()
            .unwrap();
    }
    let ids = lab.run_ids();
    assert_eq!(ids.len(), 3, "{ids:?}");
    let id_of = |w: &str| ids.iter().find(|i| i.starts_with(&format!("{w}-stub-"))).unwrap().clone();

    for (w, verify) in [
        ("labchar", "verify:      not checked\n"),
        ("labchar-pass", "verify:      ok\n"),
        ("labchar-fail", "verify:      FAILED: "),
    ] {
        let id = id_of(w);
        let out = lab.cmd().args(["run", "inspect", &id]).output().unwrap();
        let (stdout, stderr) = out_text(&out);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        let head = format!("run:         {id}\nworkload:    {w}\nwall:        ");
        assert!(stdout.starts_with(&head), "{stdout}");
        assert!(stdout.contains("\nturns:       1\ncompactions: 0\nverify:      "), "{stdout}");
        assert!(stdout.contains(verify), "{w}: {stdout}");
        assert!(!stdout.contains("rest:"), "{stdout}");
        assert!(!stdout.contains("mode:"), "{stdout}");
        assert!(stdout.contains("\nnotes:\n  - "), "{stdout}");
    }
    lab.cmd().args(["run", "inspect", &id_of("labchar"), "--summary"]).assert().failure();
    lab.cmd().args(["run", "inspect", "no-such-run"]).assert().failure();

    let out = lab.cmd().args(["run", "list", "--kind", "lab", "--all"]).output().unwrap();
    let (stdout, _) = out_text(&out);
    for id in &ids {
        assert!(stdout.contains(id.as_str()), "{stdout}");
    }
    let out = lab.cmd().args(["run", "list", "--kind", "lab", "--limit", "1"]).output().unwrap();
    let (stdout, _) = out_text(&out);
    assert_eq!(ids.iter().filter(|i| stdout.contains(i.as_str())).count(), 1, "{stdout}");

    let out = lab
        .cmd()
        .args(["run", "compare", &id_of("labchar-pass"), &id_of("labchar-fail")])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!stdout.is_empty());
}

/// (#2986) A run whose provider errored is still inspectable: `lab run
/// inspect` shows the error its lifecycle recorded, which is where the
/// characterize and tune reports point.
#[test]
fn lab_run_inspect_shows_an_errored_runs_error() {
    let lab = LabStub::new(&RespondingStubServer::start());
    fs::write(
        lab.home.path().join("workloads").join("labchar-noprov.json"),
        r#"{"workload":{"id":"labchar-noprov","provider":"no-such-provider","prompt":"x"}}"#,
    )
    .unwrap();
    let out = lab
        .cmd()
        .args(["lab", "run", "labchar-noprov", "--profile", "stub", "--profiles-file", lab.profiles()])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(1), "{stdout} / {stderr}");
    let id = lab.run_ids().pop().unwrap();
    assert!(stderr.contains(&format!("[lab] run {id} failed: unknown workload provider")), "{stderr}");
    let out = lab.cmd().args(["run", "inspect", &id]).output().unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(stdout.contains("verify:      not checked\n"), "{stdout}");
    assert!(stdout.contains("  - status: error\n  - error: unknown workload provider: \"no-such-provider\""), "{stdout}");
}

/// `lab characterize` and `lab tune` print their reports and exit on the
/// dispatch outcome.
#[test]
fn lab_characterize_and_tune_run_and_report() {
    let lab = LabStub::new(&RespondingStubServer::start());
    let out = lab
        .cmd()
        .args(["lab", "characterize", "labchar", "--profile", "stub", "--profiles-file", lab.profiles()])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout} / {stderr}");
    assert!(stdout.starts_with("darkmux characterize: workload `labchar`\n"), "{stdout}");
    let out = lab
        .cmd()
        .args(["lab", "tune", "labchar", "--profile", "stub", "-n", "2", "--profiles-file", lab.profiles()])
        .output()
        .unwrap();
    let (stdout, stderr) = out_text(&out);
    assert_eq!(out.status.code(), Some(0), "{stdout} / {stderr}");
    assert!(stdout.contains("│  total:  ") && stdout.contains("across 2 run(s)\n"), "{stdout}");
    // (#2981) Every run claims a dir of its own, even within one second.
    assert_eq!(lab.run_ids().len(), 3, "{:?}", lab.run_ids());
}

/// (#2982) `lab characterize` and `lab tune` exit 1 on a failed verify,
/// through the same gate as `lab run`, even though every dispatch completed.
#[test]
fn lab_characterize_and_tune_exit_1_on_a_failed_verify() {
    let lab = LabStub::new(&RespondingStubServer::start());
    for args in [
        vec!["lab", "characterize", "labchar-fail"],
        vec!["lab", "tune", "labchar-fail", "-n", "2"],
    ] {
        let out = lab
            .cmd()
            .args(&args)
            .args(["--profile", "stub", "--profiles-file", lab.profiles()])
            .output()
            .unwrap();
        let (stdout, stderr) = out_text(&out);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {stdout} / {stderr}");
    }
}

/// (#2462, #2982) Every lab verb that runs a workload exits 130 on SIGTERM
/// mid-dispatch, like `lab run`, so a wrapper can tell "stopped" from
/// "failed".
#[test]
fn lab_verbs_exit_130_on_sigterm_mid_dispatch() {
    for verb in [
        vec!["characterize", "sigterm-verb-hang"],
        vec!["tune", "sigterm-verb-hang", "-n", "2"],
        vec!["loop", "sigterm-verb-hang"],
    ] {
        let stub = HangingStubServer::start();
        let home = TempDir::new().unwrap();
        let flows = TempDir::new().unwrap();
        let os_home = TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        fs::write(&profiles, hanging_endpoint_profiles_json(stub.port)).unwrap();
        fs::create_dir_all(home.path().join("workloads")).unwrap();
        fs::write(
            home.path().join("workloads").join("sigterm-verb-hang.json"),
            r#"{"workload":{"id":"sigterm-verb-hang","provider":"prompt","role":"pr-reviewer","prompt":"hang"}}"#,
        )
        .unwrap();
        let stderr_path = home.path().join("stderr.log");
        let mut child = darkmux_std_cmd()
            .env("HOME", os_home.path())
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .arg("lab")
            .args(&verb)
            .args(["--profile", "hang", "--profiles-file"])
            .arg(&profiles)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::from(fs::File::create(&stderr_path).unwrap()))
            .spawn()
            .unwrap();
        assert!(
            stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
            "{verb:?}: never reached the stub: {}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        let pid = child.id().to_string();
        assert!(std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break st;
            }
            assert!(std::time::Instant::now() < deadline, "{verb:?} did not exit within 5s of SIGTERM");
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(
            status.code(),
            Some(143),
            "{verb:?}: {}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
    }
}

/// `lab workload list` prints one id per line, built-ins and user-tier.
#[test]
fn lab_workload_list_prints_ids_one_per_line() {
    let lab = LabStub::new(&RespondingStubServer::start());
    let out = lab.cmd().args(["lab", "workload", "list"]).output().unwrap();
    let (stdout, _) = out_text(&out);
    assert_eq!(out.status.code(), Some(0));
    let lines: Vec<&str> = stdout.lines().collect();
    for id in ["quick-q", "labchar", "labchar-pass", "labchar-fail"] {
        assert!(lines.contains(&id), "{stdout}");
    }
}

/// (#2463) SIGTERM mid-dispatch for a lab verb other than `lab run`: the
/// verb must have armed the signal handlers, so the blocked `curl` is reaped,
/// the process exits non-zero, and the run's `lifecycle.json` is finalized
/// `interrupted` rather than left `running` (which is what an unarmed
/// process, killed by the default disposition, leaves behind).
fn assert_lab_verb_sigterm_finalizes_interrupted(verb_args: &[&str], label: &str) {
    let stub = HangingStubServer::start();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();
    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();
    let workloads_dir = home.path().join("workloads");
    fs::create_dir_all(&workloads_dir).unwrap();
    fs::write(
        workloads_dir.join("sigterm-lab-verb.json"),
        r#"{"workload": {"id": "sigterm-lab-verb", "provider": "prompt",
            "description": "SIGTERM lab-verb fixture (#2463)",
            "role": "pr-reviewer", "prompt": "hang please"}}"#,
    )
    .unwrap();

    let stderr_path = home.path().join("stderr.log");
    let mut child = darkmux_std_cmd()
        .env("HOME", os_home.path())
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_PROFILES", &profiles_path)
        .env("DARKMUX_REDIS_URL", "")
        .args(verb_args)
        .args(["sigterm-lab-verb", "--profile", "hang", "--profiles-file"])
        .arg(&profiles_path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(fs::File::create(&stderr_path).unwrap()))
        .spawn()
        .unwrap_or_else(|e| panic!("spawning darkmux {label}: {e}"));
    let pid = child.id();

    assert!(
        stub.wait_for_a_connection(std::time::Duration::from_secs(20)),
        "{label} never reached a dispatch call to the stub server within 20s"
    );
    assert!(child.try_wait().unwrap().is_none(), "{label} must still be blocked before SIGTERM");
    let kill = std::process::Command::new("kill").args(["-TERM", &pid.to_string()]).status().unwrap();
    assert!(kill.success());

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(std::time::Instant::now() < deadline, "{label} did not exit within 5s of SIGTERM");
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    assert!(!status.success(), "a signal-interrupted {label} must not exit 0");
    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "{label}: the blocked curl was never torn down"
    );
    assert_no_surviving_remote_curl(pid, label);

    let runs_dir = home.path().join("lab");
    let run_id = fs::read_dir(&runs_dir)
        .unwrap_or_else(|e| panic!("{label}: reading {}: {e}", runs_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .unwrap_or_else(|| panic!("{label}: no run dir was minted"));
    let lifecycle: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(runs_dir.join(&run_id).join("lifecycle.json"))
            .unwrap_or_else(|e| panic!("{label}: reading lifecycle.json: {e}")),
    )
    .unwrap();
    assert_eq!(
        lifecycle["status"], "interrupted",
        "{label}: a signal-ended run must be archived `interrupted`: {lifecycle} / stderr: {}",
        fs::read_to_string(&stderr_path).unwrap_or_default()
    );
}

#[test]
fn lab_loop_sigterm_mid_dispatch_finalizes_lifecycle_interrupted() {
    assert_lab_verb_sigterm_finalizes_interrupted(&["lab", "loop"], "lab loop");
}

#[test]
fn lab_characterize_sigterm_mid_dispatch_finalizes_lifecycle_interrupted() {
    assert_lab_verb_sigterm_finalizes_interrupted(&["lab", "characterize"], "lab characterize");
}

#[test]
fn lab_tune_sigterm_mid_dispatch_finalizes_lifecycle_interrupted() {
    assert_lab_verb_sigterm_finalizes_interrupted(&["lab", "tune"], "lab tune");
}

/// Where a spawn built by [`darkmux_std_cmd`] puts its darkmux root.
fn darkmux_home_of(cmd: &std::process::Command) -> std::path::PathBuf {
    cmd.get_envs()
        .find(|(k, _)| *k == "DARKMUX_HOME")
        .and_then(|(_, v)| v.map(std::path::PathBuf::from))
        .expect("the spawn helper sets DARKMUX_HOME")
}

/// A command that runs no preflight (a read such as `mission status`, or
/// `darkmux acp`'s idle timer) reads a numeric env var that does not parse
/// as unset. It still starts, but says so on stderr, naming the variable
/// and the accepted form and never the value, as it does for a bad
/// `config.json`; a command that starts work refuses instead.
#[test]
fn a_command_with_no_preflight_warns_about_an_unreadable_numeric_env_var() {
    let out = darkmux_cmd().env("DARKMUX_MISSION_STALE_ACTIVE_DAYS", "2w").args(["mission", "status"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "a read still runs: {stderr}");
    assert!(
        stderr.contains("warning: env var DARKMUX_MISSION_STALE_ACTIVE_DAYS: set to text that is not a non-negative integer"),
        "{stderr}"
    );
    assert!(stderr.contains("a command that starts work refuses"), "{stderr}");
    assert!(!stderr.contains("2w"), "never the value: {stderr}");
    let clean = darkmux_cmd().args(["mission", "status"]).output().unwrap();
    assert!(!String::from_utf8_lossy(&clean.stderr).contains("env var DARKMUX_"), "no warning when every var reads");
}

/// On a command that starts work the same warning precedes the refusal, so
/// it must not claim the var is read as unset there: it says what each kind
/// of command does, and the refusal follows. Never the value.
#[test]
fn a_command_that_starts_work_refuses_and_its_warning_agrees() {
    let out = darkmux_cmd().env("DARKMUX_RUNTIME_MAX_TOKENS", "secret50k").args(["dispatch", "coder", "hi"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "refused: {stderr}");
    assert!(stderr.contains("refusing to start"), "{stderr}");
    assert!(stderr.contains("warning: env var DARKMUX_RUNTIME_MAX_TOKENS"), "{stderr}");
    assert!(!stderr.contains("read as unset here"), "the warning must not contradict the refusal: {stderr}");
    assert!(!stderr.contains("secret50k"), "never the value: {stderr}");
}

/// (4.0) A user file with a key its schema does not know is refused at
/// preflight by every CLI entry point that consumes it, naming the file,
/// the key and the closest valid key, before anything is minted. `PATH` is
/// empty, so an entry point that skipped the gate fails for some other
/// reason and the text assertions turn red.
#[test]
fn an_unknown_key_in_a_user_file_is_refused_by_every_consuming_entry_point() {
    let empty_path = TempDir::new().unwrap();
    // (file under DARKMUX_HOME, its text, the key path, the closest key, the entry points that consume it)
    let role = r#"{"id":"probe-role","description":"d","tool_palette":{"allow":[]},"escalation_contract":"bail-with-explanation","skils":[]}"#;
    let mission = r#"{"id":"probe-mc","name":"P","phase":[]}"#;
    let workload = r#"{"workload":{"id":"probe-wl","provider":"prompt","promt":"hi"}}"#;
    let dispatch: &[&str] = &["dispatch", "code-reviewer", "hello"];
    let launch: &[&str] = &["mission", "launch", "review", "--dry-run"];
    let lab: &[&str] = &["lab", "run", "quick-q"];
    // `config.json` is not among them: this binary's test build reads an
    // empty config tier by construction (#811), so its file is covered by
    // `darkmux-types`' `user_files` tests against the same check.
    type EntryPoints<'a> = &'a [&'a [&'a str]];
    let cases: &[(&str, &str, &str, &str, EntryPoints)] = &[
        ("roles/probe-role.json", role, "skils", "skills", &[dispatch, launch, lab]),
        ("mission-configs/probe-mc.json", mission, "phase", "phases", &[launch]),
        ("workloads/probe-wl.json", workload, "workload.promt", "workload.prompt", &[lab]),
    ];
    let mut exercised = 0;
    for (file, text, key, closest, entry_points) in cases {
        for args in *entry_points {
            let mut cmd = darkmux_std_cmd();
            cmd.env("PATH", empty_path.path()).args(*args);
            let home = darkmux_home_of(&cmd);
            let path = home.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            let out = cmd.output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{args:?} with a bad {file} succeeded: {stderr}");
            assert!(stderr.contains("refusing to start: bad config"), "{args:?}: {stderr}");
            assert!(stderr.contains(&path.display().to_string()), "{args:?}: names the file: {stderr}");
            assert!(
                stderr.contains(&format!("unknown key `{key}`: did you mean `{closest}`?")),
                "{args:?}: names the key and the closest: {stderr}"
            );
            let mut written = Vec::new();
            collect_files(&home, &mut written);
            written.retain(|p| p != &path && !p.components().any(|c| c.as_os_str() == "liveness"));
            assert!(written.is_empty(), "{args:?} wrote state before refusing: {written:?}");
            exercised += 1;
        }
    }
    assert_eq!(exercised, 5);
}

/// `darkmux doctor` runs to completion against a user file that is not JSON
/// and one with an unknown key, reporting each as a Fail row with the
/// preflight's message. (A role manifest stands in for `config.json`, which
/// this binary's test build does not read, #811.)
#[test]
fn doctor_runs_to_completion_against_broken_user_files() {
    for (text, expect) in [
        (r#"{"id": "#, "not valid JSON"),
        (
            r#"{"id":"probe-role","description":"d","tool_palette":{"alow":[]},"escalation_contract":"bail-with-explanation"}"#,
            "unknown key `tool_palette.alow`: did you mean `tool_palette.allow`?",
        ),
    ] {
        let mut cmd = darkmux_std_cmd();
        cmd.args(["doctor", "-v"]);
        let home = darkmux_home_of(&cmd);
        fs::create_dir_all(home.join("roles")).unwrap();
        fs::write(home.join("roles/probe-role.json"), text).unwrap();
        let out = cmd.output().unwrap();
        // Rows wrap to the terminal width; compare with whitespace folded.
        let stdout = String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(stdout.contains("user file keys: probe-role.json"), "the row is present: {stdout}");
        assert!(stdout.contains(expect), "{expect}: {stdout}");
        assert!(stdout.contains("✓ build"), "doctor ran to completion: {stdout}");
    }
}

/// A user role with one mistyped value would be skipped by the loader and
/// silently replaced by the builtin of the same id. Every consuming entry
/// point refuses it instead, naming the file, the path, the expected type
/// and what it got, before minting anything.
#[test]
fn a_mistyped_value_in_a_user_file_is_refused_by_every_consuming_entry_point() {
    let empty_path = TempDir::new().unwrap();
    let role = r#"{"id":"code-reviewer","description":"d","tool_palette":{"allow":[]},"escalation_contract":"bail-with-explanation","skills":"code-reviewing"}"#;
    for args in [
        &["dispatch", "code-reviewer", "hello"][..],
        &["mission", "launch", "review", "--dry-run"][..],
        &["lab", "run", "quick-q"][..],
    ] {
        let mut cmd = darkmux_std_cmd();
        cmd.env("PATH", empty_path.path()).args(args);
        let home = darkmux_home_of(&cmd);
        let path = home.join("roles/code-reviewer.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, role).unwrap();
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{args:?} succeeded: {stderr}");
        assert!(stderr.contains("refusing to start: bad config") && stderr.contains(&path.display().to_string()), "{args:?}: {stderr}");
        assert!(stderr.contains("`skills` must be a list, got a string"), "{args:?}: {stderr}");
        let mut written = Vec::new();
        collect_files(&home, &mut written);
        written.retain(|p| p != &path && !p.components().any(|c| c.as_os_str() == "liveness"));
        assert!(written.is_empty(), "{args:?} wrote state before refusing: {written:?}");
    }
}

/// (review C5) The workspace spec a launch input names is read by the plan
/// steps, after the mission is minted. The launch preflight checks it first,
/// so a bad spec refuses before anything exists (a dry run too).
#[test]
fn a_bad_workspace_spec_is_refused_before_the_launch_mints() {
    let mut cmd = darkmux_std_cmd();
    let home = darkmux_home_of(&cmd);
    fs::create_dir_all(&home).unwrap();
    let spec = home.join("spec.json");
    fs::write(&spec, r#"{"name": "w", "sources": [{"id": "a", "path": "/x"}], "sourcs": []}"#).unwrap();
    cmd.args(["mission", "launch", "crawl", "--param"]).arg(format!("workspace={}", spec.display())).arg("--dry-run");
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains("mission launch: refusing to start: bad config"), "{stderr}");
    assert!(stderr.contains("workspace spec") && stderr.contains("unknown key `sourcs`: did you mean `sources`?"), "{stderr}");
    let mut written = Vec::new();
    collect_files(&home, &mut written);
    written.retain(|p| p != &spec && !p.components().any(|c| c.as_os_str() == "liveness"));
    assert!(written.is_empty(), "wrote state before refusing: {written:?}");
}

/// (F7) A resume refusal carries ONE `darkmux dispatch:` prefix, not the
/// flag's and the step's context stacked in front of it.
#[test]
fn resume_refusal_carries_one_clear_prefix() {
    let home = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap(); // no checkpoint.json
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .args(["dispatch", "coder", "--resume-from"])
        .arg(out_dir.path())
        .output()
        .expect("darkmux runs");
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("RESUME CHECKPOINT NOT FOUND"), "{stderr}");
    assert_eq!(stderr.matches("darkmux dispatch").count(), 1, "one prefix only: {stderr}");
    assert!(!stderr.contains("--resume-from: darkmux dispatch"), "{stderr}");
}

/// (#3035) A lessons store a newer darkmux wrote is refused by `list`, `export`
/// and `recall` with the upgrade message. It must never read as "no lessons
/// recorded yet" (and `export` must never write an empty envelope over it).
#[test]
fn a_lessons_store_from_a_newer_darkmux_is_refused_not_read_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".darkmux")).unwrap();
    darkmux_cmd_in_project(dir.path())
        .args(["memory", "lesson", "add", "--title", "keep me", "--body", "b"])
        .assert()
        .success();
    let db = dir.path().join(".darkmux").join("lessons.db");
    rusqlite::Connection::open(&db).unwrap().execute_batch("PRAGMA user_version = 99;").unwrap();
    for args in [vec!["list"], vec!["list", "--json"], vec!["export"], vec!["recall", "--term", "keep"]] {
        let out = darkmux_cmd_in_project(dir.path()).args(["memory", "lesson"]).args(&args).output().unwrap();
        let (so, se) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(!out.status.success(), "{args:?} must refuse: {so}{se}");
        assert!(se.contains("written by a newer darkmux") && se.contains("Upgrade darkmux."), "{args:?}: {se}");
        assert!(!so.contains("no lessons recorded yet") && !so.contains("\"lessons\": []"), "{args:?}: {so}");
    }
}

/// Run `cmd` with its stderr on a pseudo-terminal and return what it wrote
/// there. The child sees an interactive stderr; stdin and stdout stay null.
#[cfg(unix)]
fn stderr_on_a_pty(mut cmd: std::process::Command) -> String {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty fills both fds on success; each is wrapped exactly once.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) };
    assert_eq!(rc, 0, "openpty failed");
    let (master, slave) = unsafe { (std::fs::File::from_raw_fd(master), std::fs::File::from_raw_fd(slave)) };
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(slave));
    // Drain the master while the child runs: macOS discards what a closed
    // slave still holds, so reading after the exit would lose the output.
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        // EIO at hangup is the normal end of a pty read.
        let _ = (&master).read_to_string(&mut out);
        out
    });
    let mut child = cmd.spawn().unwrap();
    drop(cmd); // closes the parent's copy of the slave so the read ends
    child.wait().unwrap();
    reader.join().unwrap()
}

/// (5.0) Diagnostic lines go quiet on an interactive terminal and stay in
/// logs. One refused launch, three stderr kinds: a pipe (a CI log) keeps the
/// `[darkmux-liveness]` marker, a terminal drops it but still prints the
/// refusal, `--verbose` on a terminal brings it back, and the heartbeat file
/// is written in every case.
#[cfg(unix)]
#[test]
fn liveness_markers_stay_out_of_a_terminal_but_not_out_of_logs() {
    let args = ["mission", "launch", "no-such-config-for-quiet-test"];
    let heartbeat_written = |cmd: &std::process::Command| {
        let dir = darkmux_home_of(cmd).join("liveness");
        std::fs::read_dir(dir).map(|d| d.count() > 0).unwrap_or(false)
    };

    let mut piped = darkmux_std_cmd();
    piped.args(args);
    let out = piped.output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(log.contains("[darkmux-liveness]") && log.contains("process-start"), "a pipe keeps the markers: {log}");
    assert!(heartbeat_written(&piped));

    let mut tty = darkmux_std_cmd();
    tty.args(args);
    let probe = darkmux_home_of(&tty);
    let screen = stderr_on_a_pty({
        let mut c = darkmux_std_cmd();
        c.args(args).env("DARKMUX_HOME", &probe);
        c
    });
    assert!(!screen.contains("[darkmux-liveness]"), "a terminal gets no markers: {screen}");
    assert!(screen.contains("no-such-config-for-quiet-test"), "the refusal still prints on a terminal: {screen}");
    assert!(heartbeat_written(&tty), "the heartbeat file is written on a terminal too");

    let mut loud = darkmux_std_cmd();
    loud.args(args).arg("--verbose");
    let screen = stderr_on_a_pty(loud);
    assert!(screen.contains("[darkmux-liveness]"), "--verbose brings the markers back: {screen}");

    let mut env_on = darkmux_std_cmd();
    env_on.args(args).env("DARKMUX_VERBOSE", "1");
    let screen = stderr_on_a_pty(env_on);
    assert!(screen.contains("[darkmux-liveness]"), "DARKMUX_VERBOSE=1 brings the markers back: {screen}");
}

/// (5.0) A sink-enabled banner follows the same rule as the liveness marker:
/// a pipe keeps it, a terminal does not, `--verbose` restores it.
#[cfg(unix)]
#[test]
fn sink_banners_stay_out_of_a_terminal_but_not_out_of_logs() {
    // Under a fixed temp root, not `$TMPDIR`: a test build writes the audit
    // trail only under one (#2730), and the mutation lanes point `$TMPDIR`
    // at a runner scratch directory that is not.
    let audit = tempfile::Builder::new().tempdir_in("/tmp").unwrap();
    let args = ["flow", "note", "--text", "quiet-banner-probe", "--source", "orchestrator"];
    let build = |extra: &[&str]| {
        let mut c = darkmux_std_cmd();
        c.args(args).args(extra).env("DARKMUX_AUDIT_DIR", audit.path());
        c
    };
    let out = build(&[]).output().unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(log.contains("flow: AuditFileSink enabled"), "a pipe keeps the banner: {log}");
    let screen = stderr_on_a_pty(build(&[]));
    assert!(!screen.contains("AuditFileSink enabled"), "a terminal gets no banner: {screen}");
    let screen = stderr_on_a_pty(build(&["--verbose"]));
    assert!(screen.contains("flow: AuditFileSink enabled"), "--verbose restores it: {screen}");
}

// ── (#3074) An interrupted launch never closes as a success ──────────────

/// A real SIGINT lands while phase one's shell step runs. The run must end
/// as an error (never `run.complete`), phase two must never start (its
/// marker file stays absent), and the process exits 130.
#[test]
#[cfg(unix)]
fn mission_launch_sigint_closes_the_run_as_an_error_and_starts_no_later_phase() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let marker = home.path().join("phase-two-ran");
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config = format!(
        r#"{{
        "id": "sigint-test", "name": "Sigint Test", "schema_version": "3.2",
        "phases": [
          {{"id": "one", "tasks": [{{"id": "t1", "steps": [{{"id": "s1", "kind": "procedural.shell", "config": {{"command": "sleep 30"}}}}]}}]}},
          {{"id": "two", "tasks": [{{"id": "t2", "steps": [{{"id": "s2", "kind": "procedural.shell", "config": {{"command": "touch {marker}"}}}}]}}]}}
        ]
    }}"#,
        marker = marker.display()
    );
    fs::write(config_dir.join("sigint-test.json"), config).unwrap();

    let mut child = darkmux_std_cmd();
    let mut child = child
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "sigint-test"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Wait until phase one's step is actually running before signaling.
    let started = std::time::Instant::now();
    while !flow_actions(&flows).iter().any(|r| r["action"] == "step.start") {
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "the step never started");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let status = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
    let exit = child.wait().unwrap();

    assert_eq!(exit.code(), Some(130), "exit: {exit:?}");
    assert!(!marker.exists(), "phase two must not start after the signal");
    let actions: Vec<String> =
        flow_actions(&flows).iter().filter_map(|r| r["action"].as_str().map(str::to_string)).collect();
    let step_starts = actions.iter().filter(|a| *a == "step.start").count();
    assert_eq!(step_starts, 1, "no step may start after the signal: {actions:?}");
    assert!(actions.iter().any(|a| a == "run.error"), "expected run.error in {actions:?}");
    assert!(!actions.iter().any(|a| a == "run.complete"), "an interrupted run must not complete: {actions:?}");
}

/// (#3074) A signal that lands just AFTER the only step exited 0 is still an
/// interrupted run: it must close `run.error`, never `run.complete`. The
/// launcher pauses at that window when `DARKMUX_TEST_SIGNAL_AFTER_STEPS`
/// names a path, so the signal is delivered there rather than racing the
/// process exit.
#[test]
#[cfg(unix)]
// The seam this drives is compiled out of a release binary (#3074).
#[cfg(debug_assertions)]
fn mission_launch_signal_after_a_clean_step_closes_run_error_not_complete() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let ready = home.path().join("signal-ready");
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config_json = r#"{
        "id": "late-signal-test",
        "name": "Late Signal Test",
        "schema_version": "3.2",
        "phases": [{
            "id": "p1",
            "tasks": [{
                "id": "t1",
                "steps": [{
                    "id": "s1",
                    "kind": "procedural.shell",
                    "config": { "command": "true" }
                }]
            }]
        }]
    }"#;
    fs::write(config_dir.join("late-signal-test.json"), config_json).unwrap();

    let mut child = darkmux_std_cmd();
    let mut child = child
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_TEST_SIGNAL_AFTER_STEPS", &ready)
        .args(["mission", "launch", "late-signal-test"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !ready.exists() {
        assert!(started.elapsed() < std::time::Duration::from_secs(60), "the close window never opened");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let status = std::process::Command::new("kill").args(["-INT", &child.id().to_string()]).status().unwrap();
    assert!(status.success());
    let signaled = std::time::Instant::now();
    let exit = child.wait().unwrap();
    assert_eq!(exit.code(), Some(130), "exit: {exit:?}");
    // The seam releases the launch as soon as the signal is observed, not at
    // its 30s bound: one that sat out the bound would still close run.error,
    // but by timing out rather than by reacting to the signal.
    let closed_after = signaled.elapsed();
    assert!(closed_after < std::time::Duration::from_secs(20), "the run closed {closed_after:?} after the signal");

    let mut all = String::new();
    for e in walkdir_files(flows.path()) {
        all.push_str(&fs::read_to_string(e).unwrap_or_default());
    }
    assert!(all.contains("\"run.error\""), "the interrupted run must close run.error: {all}");
    assert!(!all.contains("\"run.complete\""), "an interrupted run must never close run.complete");
}

// Same gate as its one caller, so a release-profile build has no dead code.
#[cfg(all(unix, debug_assertions))]
fn walkdir_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walkdir_files(&p));
        } else {
            out.push(p);
        }
    }
    out
}

// ─── (#3136) `darkmux init`: what it prints, run the way an operator runs it ──
//
// `src/init_tests.rs` drives `init::init` in-process; these read the
// child's stdout, which is the only place `cmd_init`'s report exists.
// Every spawn names its own `HOME` and `DARKMUX_HOME` (the pair
// `isolated_roots` hands out, so a second spawn can see what the first
// wrote) and a stub `lms`, so no run can reach the operator's home or a
// real LM Studio.

/// A stub `lms` in `dir` that answers `ls --json` with `catalog` and
/// `ps --json` with nothing loaded.
#[cfg(unix)]
fn init_lms_stub(dir: &std::path::Path, catalog: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("ls.json"), catalog).unwrap();
    let lms = dir.join("lms");
    fs::write(
        &lms,
        "#!/bin/sh\ncase \"$1\" in\n  ls) cat \"$(dirname \"$0\")/ls.json\" ;;\n  ps) echo '[]' ;;\n  *) exit 2 ;;\nesac\n",
    )
    .unwrap();
    fs::set_permissions(&lms, fs::Permissions::from_mode(0o755)).unwrap();
    lms
}

#[cfg(unix)]
/// `darkmux init <args>` against a fixed `(home, darkmux_home)` and `lms`.
fn init_in(home: &std::path::Path, darkmux_home: &std::path::Path, lms: &std::path::Path, args: &[&str]) -> std::process::Output {
    init_with(home, darkmux_home, lms, args, &[])
}

/// [`init_in`] with extra environment for the spawn.
#[cfg(unix)]
fn init_with(
    home: &std::path::Path,
    darkmux_home: &std::path::Path,
    lms: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    // (#3020) `init` sizes the utility window from this machine's AI headroom.
    // Pinned at 62 GiB (64 GiB reclaimable less doctor's 2 GiB margin) through
    // the test hook, so these tests read the same on a 12 GB Linux CI runner
    // as on a 128 GB laptop: a `vm_stat` stub on PATH covered macOS only.
    let mut cmd = darkmux_cmd();
    cmd.env("HOME", home).env("DARKMUX_HOME", darkmux_home).env("DARKMUX_LMS_BIN", lms);
    cmd.env("DARKMUX_TEST_AI_HEADROOM_BYTES", (62u64 << 30).to_string());
    // (#316) `init` probes OpenAI-compatible servers on this machine; none
    // answers here, so a server the host runs on 8080 cannot change a result.
    cmd.env("DARKMUX_TEST_INIT_SERVERS", "").env_remove("DARKMUX_DEFAULT_ENGINE").env_remove("DARKMUX_PROFILES");
    cmd.envs(env.iter().copied());
    cmd.arg("init").args(args).output().unwrap()
}

#[cfg(unix)]
fn stdout_of(out: &std::process::Output) -> String {
    assert!(
        out.status.success(),
        "init exited {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn init_first_run_reports_what_it_created_and_the_models_it_chose() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let claude_md = home.join("proj").join("CLAUDE.md");
    let agents_md = home.join("proj").join("AGENTS.md");
    let out = stdout_of(&init_in(
        &home,
        &dm,
        &lms,
        &["--with-hook", "--with-claude-md", claude_md.to_str().unwrap(), "--with-agents-md", agents_md.to_str().unwrap()],
    ));
    let reg = dm.join("profiles.json");
    for want in [
        format!("profile registry: created at {}\n", reg.display()),
        format!("worker model: `only-llm` (LM Studio has it; every worker profile now names it, edit {} to change)\n", reg.display()),
        format!("utility model: `only-llm` (the registry named one LM Studio does not have; this is the closest downloaded match, edit {} to change)\n", reg.display()),
        format!("config: created at {} (machine_id seeded", dm.join("config.json").display()),
        format!("skills targets: {}\n", home.join(".claude").join("skills").display()),
        "  installed (".to_string(),
        format!("hook: added to {}\n", home.join(".claude").join("settings.json").display()),
        format!("CLAUDE.md: integration section appended to {}\n", claude_md.display()),
        format!("AGENTS.md: integration section appended to {}\n", agents_md.display()),
        "\nNext steps:\n  1. First answer, no Docker needed".to_string(),
        "  2. Check the setup: `darkmux doctor`\n".to_string(),
        "  3. With Docker running, a first dispatch".to_string(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in:\n{out}");
    }
    // The worker was filled, so there is no "edit the registry" step.
    assert!(!out.contains("Edit ~/.darkmux/profiles.json"), "{out}");
    assert!(!out.contains("[DRY RUN"), "{out}");
    assert!(!out.contains("already"), "{out}");
    assert!(fs::read_to_string(&reg).unwrap().contains("\"only-llm\""));
    assert!(home.join(".claude").join("settings.json").is_file());
}

/// (#3112) Under Seatbelt, `init`'s next steps ask for no Docker: the first
/// dispatch runs in macOS's own sandbox. (Seatbelt is refused off macOS.)
#[cfg(unix)]
#[test]
fn init_under_seatbelt_asks_for_no_docker() {
    if !std::path::Path::new("/usr/bin/sandbox-exec").is_file() {
        return;
    }
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let out = init_with(&home, &dm, &lms, &[], &[("DARKMUX_SANDBOX", "seatbelt")]);
    let out = stdout_of(&out);
    assert!(out.contains("  3. A first dispatch, in macOS's own sandbox (no Docker needed): `darkmux dispatch code-reviewer"), "{out}");
    let steps = &out[out.find("Next steps:").unwrap()..];
    assert!(!steps.contains("Docker running") && !steps.contains("image"), "{steps}");
}

/// (#3112) Under Landlock, `init`'s next steps ask for no Docker either:
/// the first dispatch runs in the kernel's own sandbox.
#[cfg(unix)]
#[test]
fn init_under_landlock_asks_for_no_docker() {
    if darkmux_sandbox::LandlockBackend::available().is_err() {
        return;
    }
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let out = init_with(&home, &dm, &lms, &[], &[("DARKMUX_SANDBOX", "landlock")]);
    let out = stdout_of(&out);
    assert!(out.contains("  3. A first dispatch, in the kernel's own sandbox (no Docker needed): `darkmux dispatch code-reviewer"), "{out}");
    let steps = &out[out.find("Next steps:").unwrap()..];
    assert!(!steps.contains("Docker running") && !steps.contains("image"), "{steps}");
}

/// (#3112) Under a sandbox that cannot run here (Seatbelt off a Mac,
/// Landlock on one), `init` offers no first dispatch in it: it says the
/// setting cannot run here and names the way to Docker.
#[cfg(unix)]
#[test]
fn init_under_a_sandbox_that_cannot_run_here_offers_no_dispatch_in_it() {
    let refused = if std::path::Path::new("/usr/bin/sandbox-exec").is_file() { "landlock" } else { "seatbelt" };
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let out = init_with(&home, &dm, &lms, &[], &[("DARKMUX_SANDBOX", refused)]);
    let out = stdout_of(&out);
    let steps = &out[out.find("Next steps:").unwrap()..];
    let want = format!("  3. No first dispatch yet: `runtime.sandbox` `{refused}` cannot run here (`darkmux doctor` says why); `darkmux config set runtime.sandbox docker` uses Docker");
    assert!(steps.contains(&want), "{steps}");
    assert!(!steps.contains("own sandbox"), "{steps}");
}

#[cfg(unix)]
#[test]
fn init_re_run_reports_every_piece_already_present() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let claude_md = home.join("CLAUDE.md");
    let agents_md = home.join("AGENTS.md");
    let args = ["--with-hook", "--with-claude-md", claude_md.to_str().unwrap(), "--with-agents-md", agents_md.to_str().unwrap()];
    stdout_of(&init_in(&home, &dm, &lms, &args));
    let reg_before = fs::read_to_string(dm.join("profiles.json")).unwrap();

    let out = stdout_of(&init_in(&home, &dm, &lms, &args));

    for want in [
        format!("profile registry: already present at {}\n", dm.join("profiles.json").display()),
        format!("config: already present at {}\n", dm.join("config.json").display()),
        "  overwritten (".to_string(),
        format!("hook: already present in {}\n", home.join(".claude").join("settings.json").display()),
        format!("CLAUDE.md: already integrated at {}\n", claude_md.display()),
        format!("AGENTS.md: already integrated at {}\n", agents_md.display()),
        "Next steps:".to_string(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in:\n{out}");
    }
    for absent in ["worker model:", "utility model:", "created at", "  installed (", "kept as-is"] {
        assert!(!out.contains(absent), "unexpected {absent:?} in:\n{out}");
    }
    assert_eq!(fs::read_to_string(dm.join("profiles.json")).unwrap(), reg_before);
}

#[cfg(unix)]
#[test]
fn init_dry_run_says_so_and_writes_nothing() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let claude_md = home.join("CLAUDE.md");

    let out = stdout_of(&init_in(&home, &dm, &lms, &["--dry-run", "--with-hook", "--with-claude-md", claude_md.to_str().unwrap()]));

    for want in [
        format!("profile registry: created at {}\n", dm.join("profiles.json").display()),
        format!("config: created at {}", dm.join("config.json").display()),
        format!("hook: added to {}\n", home.join(".claude").join("settings.json").display()),
        format!("CLAUDE.md: integration section appended to {}\n", claude_md.display()),
        "[DRY RUN — nothing was written]\n".to_string(),
    ] {
        assert!(out.contains(&want), "missing {want:?} in:\n{out}");
    }
    assert!(!out.contains("Next steps"), "{out}");
    assert!(!out.contains("worker model:"), "a dry run never asks LM Studio: {out}");
    for p in [dm.join("profiles.json"), dm.join("config.json"), home.join(".claude"), claude_md] {
        assert!(!p.exists(), "dry run wrote {}", p.display());
    }
}

#[cfg(unix)]
#[test]
fn init_without_a_usable_model_says_why_and_tells_the_operator_to_edit_the_registry() {
    // No `lms` at all: the worker reason, and the "edit the registry" step.
    let (home, dm) = isolated_roots();
    let out = stdout_of(&init_in(&home, &dm, &home.join("no-such-lms"), &[]));
    assert!(out.contains("worker model: not set. could not ask LM Studio what is downloaded"), "{out}");
    assert!(!out.contains("utility model:"), "the worker line already reported lms: {out}");
    // (#3143 item 1) The step names the registry this run wrote, which
    // DARKMUX_HOME moved, not a fixed `~/.darkmux`.
    let edit_step = format!("Next steps:\n  1. Edit {} to point at a downloaded model", dm.join("profiles.json").display());
    assert!(out.contains(&edit_step), "{out}");
    assert!(out.contains("  2. First answer, no Docker needed"), "{out}");
    // (#3143 item 3) A re-run over the registry still holding the
    // placeholder gives the same step, not just the reason.
    let out = stdout_of(&init_in(&home, &dm, &home.join("no-such-lms"), &[]));
    assert!(out.contains("worker model: not set."), "{out}");
    assert!(out.contains(&edit_step), "{out}");

    // The worker is set, but only a toy is downloaded for the utility seat.
    let (home, dm) = isolated_roots();
    let example = fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles.example.json")).unwrap();
    fs::write(dm.join("profiles.json"), example.replace("<your-worker-model-id>", "mine")).unwrap();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"toy","sizeBytes":500000000,"type":"llm"}]"#);
    let out = stdout_of(&init_in(&home, &dm, &lms, &[]));
    // (#3020) The shipped binding is removed, not left pointing at a model
    // that is not there.
    assert!(out.contains("utility model: not registered. the registry's utility model `"), "{out}");
    assert!(out.contains("is not downloaded and no LLM of at least 1 GB is"), "{out}");
    assert!(!out.contains("worker model:"), "{out}");
    assert!(!out.contains("Next steps:\n  1. Edit "), "the worker is set, so there is nothing to edit: {out}");
}

#[cfg(unix)]
#[test]
fn init_names_an_edited_skill_it_kept_and_says_what_force_discarded() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    stdout_of(&init_in(&home, &dm, &lms, &[]));
    let skills = home.join(".claude").join("skills");
    let name = fs::read_dir(&skills)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("darkmux-"))
        .min()
        .unwrap();
    fs::write(skills.join(&name).join("SKILL.md"), "my edit\n").unwrap();

    let kept = stdout_of(&init_in(&home, &dm, &lms, &[]));
    assert!(kept.contains(&format!("  kept as-is, not refreshed (1): {name}\n")), "{kept}");
    assert!(kept.contains("    to take this binary's version: `darkmux init --force`"), "{kept}");
    assert!(!kept.contains("--force overwrote"), "{kept}");

    let forced = stdout_of(&init_in(&home, &dm, &lms, &["--force"]));
    assert!(forced.contains(&format!("  --force overwrote without proof they were unmodified (1): {name}\n")), "{forced}");
    assert!(forced.contains("    any local edit in those is gone."), "{forced}");
    assert!(!forced.contains("kept as-is"), "{forced}");
}

#[cfg(unix)]
#[test]
fn init_force_over_a_malformed_block_fails_and_names_the_missing_marker() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), "[]");
    let doc = home.join("CLAUDE.md");
    fs::write(&doc, "mine\n<!-- darkmux:integration:start -->\nno end\n").unwrap();
    let out = init_in(&home, &dm, &lms, &["--force", "--with-claude-md", doc.to_str().unwrap()]);
    assert!(!out.status.success(), "a malformed block must fail init");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("the end marker `<!-- darkmux:integration:end -->` is missing"), "{stderr}");
    assert_eq!(fs::read_to_string(&doc).unwrap(), "mine\n<!-- darkmux:integration:start -->\nno end\n");
}

#[cfg(unix)]
#[test]
fn init_lists_a_skill_that_is_not_darkmux_s_as_not_installed_and_leaves_it_alone() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), "[]");
    // A skills source holding one skill that is not a `darkmux-*` name, and the
    // operator's own copy of it already installed. (#3795) Only `darkmux-*`
    // names are installed from any source, so `init` names it as not installed.
    let source = home.join("skills-src");
    fs::create_dir_all(source.join("my-skill")).unwrap();
    fs::write(source.join(".darkmux-skills"), "").unwrap();
    fs::write(source.join("my-skill").join("SKILL.md"), "bundled\n").unwrap();
    let installed = home.join(".claude").join("skills").join("my-skill").join("SKILL.md");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, "the operator's\n").unwrap();

    let mut cmd = darkmux_cmd();
    cmd.env("HOME", &home).env("DARKMUX_HOME", &dm).env("DARKMUX_LMS_BIN", &lms).env("DARKMUX_SKILLS_DIR", &source);
    cmd.env("DARKMUX_TEST_INIT_SERVERS", "").env_remove("DARKMUX_DEFAULT_ENGINE").env_remove("DARKMUX_PROFILES");
    let out = stdout_of(&cmd.arg("init").output().unwrap());

    assert!(out.contains("  not installed, outside the darkmux-* namespace (1): my-skill\n"), "{out}");
    assert!(!out.contains("skipped"), "{out}");
    assert_eq!(fs::read_to_string(&installed).unwrap(), "the operator's\n");
}

// ── (5.0) what a console panel shows a viewer that is not this machine ──

/// Every fact in the console fixture that a viewer who is not this machine
/// must not read through a console panel: addresses, a tailnet name, paths, an
/// endpoint URL, credential pointers, and the fleet's execution surface (the
/// listener's port, an allow-list entry's node id, images and repos). All
/// fake. A test build of darkmux reads settings from the environment, never
/// from `config.json` (#811), so the settings a verb resolves come in through
/// [`console_env`], and `config.json` carries what readers of the raw file
/// show (`config list`, the allow-list).
const CONSOLE_SECRETS: &[&str] = &[
    "100.64.77.9",
    "tailnet-example",
    "100.64.88.3",
    "srv-fakeflows",
    "/srv/fakeoutbox",
    "/opt/fake",
    "hooks.example.com",
    "my-hook-signing",
    "nFAKENODE",
    "fake-image",
    "private-repo",
    "Tailscale.app",
    "myres-secret",
    "azure-key-item",
    "8766",
    "/Volumes/FakeWork",
    "hosted-secret",
];

/// Write a config, a roster and a profile registry that name the fixture's
/// secrets.
fn write_console_fixture(darkmux_home: &std::path::Path) {
    fs::write(
        darkmux_home.join("config.json"),
        r#"{
  "schema_version": "2.0",
  "machine_id": "studio",
  "lms_bin": "/opt/fake/bin/lms",
  "dirs": { "flows": "/srv/fakeflows" },
  "redis": { "enabled": false, "host": "100.64.77.9", "port": 6379 },
  "runtime": { "daemon_cors_origins": "https://studio.tailnet-example.ts.net", "max_turns": "/opt/fake-wrongtype-path" },
  "future_key": "/opt/fake-unknown-value",
  "fleet": {
    "mode": "standalone",
    "identity": { "provider": "tailscale", "bin": "/Applications/Tailscale.app/Contents/MacOS/Tailscale" },
    "listener": { "enabled": true, "port": 8766 },
    "busy_policy": "queue",
    "accept_work": { "laptop": { "node_id": "nFAKENODE123", "profiles": ["fast"], "roles": ["coder"], "images": ["fake-image:latest"], "workspace": true, "repos": ["git@github.com:someone/private-repo.git"] } }
  },
  "hooks": { "enabled": true, "outbox_dir": "/srv/fakeoutbox", "rules": [ { "match": { "action": "run.complete" }, "http": "https://hooks.example.com/secret-path/abc123", "signing_secret_keychain_item": "my-hook-signing" } ] }
}"#,
    )
    .unwrap();
    fs::write(
        darkmux_home.join("fleet.json"),
        r#"{"version":"2","machines":{"laptop":{"id":"laptop","address":"laptop.tailnet-example.ts.net","added_unix_ms":1},"peer2":{"id":"peer2","address":"100.64.88.3","added_unix_ms":2}}}"#,
    )
    .unwrap();
    fs::write(
        darkmux_home.join("profiles.json"),
        r#"{"profiles":{"fast":{"description":"fast","models":[{"id":"qwen-fake","n_ctx":32768}]},"cloud":{"description":"cloud","models":[{"id":"gpt-fake","endpoint":"hosted"}]},"relayed":{"description":"relayed","models":[{"id":"gpt-fake","endpoint":"relay"}]}},"endpoints":{"azure":{"url":"https://myres-secret.openai.azure.com/v1","auth":{"type":"api-key","keychain":"azure-key-item"}},"hosted":{"url":"https://hosted-secret.example.com/v1","auth":{"type":"bearer","keychain":"hosted"}},"relay":{"url":"https://hosted-secret.example.com/relay","auth":{"type":"bearer","key_env":"laptop"}}}}"#,
    )
    .unwrap();
    // Two registered lab fixtures, at absolute paths outside every home.
    fs::write(
        darkmux_home.join("lab-registry.json"),
        r#"{"fixtures":{"alpha":{"path":"/opt/fake-fixtures/alpha","content_hash":"h1","hashed_at":"2026-01-01T00:00:00Z","manifest_version":"1"},"beta":{"path":"/Volumes/FakeWork/beta","content_hash":"h2","hashed_at":"2026-01-01T00:00:00Z","manifest_version":"2"}}}"#,
    )
    .unwrap();
}

/// Settings that exist only in the environment (no `config.json` key, or a
/// directory override), each pointing outside every home directory.
const CONSOLE_ENV_ONLY: &[(&str, &str)] = &[
    ("DARKMUX_HOST_SOURCE_SCRIPT", "/opt/fake-hostsrc/scenario.json"),
    ("DARKMUX_FINDINGS_DIR", "/opt/fake-findings"),
    ("DARKMUX_MODS_DIR", "/opt/fake-mods"),
    ("DARKMUX_TEMPLATES_DIR", "/opt/fake-templates"),
    ("DARKMUX_SKILLS_DIR", "/opt/fake-skills"),
    ("DARKMUX_IDENTITY_PATH", "/opt/fake-identity/identity.md"),
];

/// The value of `key` a built spawn sets.
fn spawn_env(cmd: &std::process::Command, key: &str) -> std::path::PathBuf {
    cmd.get_envs()
        .find(|(k, _)| *k == std::ffi::OsStr::new(key))
        .and_then(|(_, v)| v.map(std::path::PathBuf::from))
        .unwrap_or_else(|| panic!("{key} is set on the spawn"))
}

/// Point `cmd` at the console fixture: its files, the settings it resolves
/// from the environment, and a fake `tailscale` first on PATH that answers
/// nothing, so no verb asks the host's real tailnet who it is (a test build
/// cannot point `fleet.identity.bin` anywhere, and the default lookup would
/// otherwise find the real tool).
fn console_env(cmd: &mut std::process::Command) {
    let (home, darkmux_home) = (spawn_env(cmd, "HOME"), spawn_env(cmd, "DARKMUX_HOME"));
    write_console_fixture(&darkmux_home);
    let flows = home.parent().unwrap().join("srv-fakeflows");
    fs::create_dir_all(&flows).unwrap();
    // Residue in the child's temp directory, so doctor's `temp residue` row
    // prints that directory's path.
    fs::create_dir_all(spawn_env(cmd, "TMPDIR").join("darkmux-out-coder-1")).unwrap();
    let fake_bin = home.parent().unwrap().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let tool = fake_bin.join("tailscale");
    fs::write(&tool, "#!/bin/sh\necho 'fake tailscale: not running' >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // (#2976) The first exec of a fresh executable can take seconds on macOS.
    let _ = std::process::Command::new(&tool).arg("warm-up").status();
    let path = format!("{}:{}", fake_bin.display(), spawn_env(cmd, "PATH").display());
    cmd.env("PATH", path)
        .env("DARKMUX_LMS_BIN", "/opt/fake/bin/lms")
        .env("DARKMUX_FLOWS_DIR", &flows)
        .env("DARKMUX_DAEMON_CORS_ORIGINS", "https://studio.tailnet-example.ts.net")
        .env("DARKMUX_MACHINE_ID", "studio")
        .envs(CONSOLE_ENV_ONLY.iter().copied());
}

/// Escape sequences out: a check for a fact must not be split by a color.
fn strip_escapes(text: &str) -> String {
    let mut plain = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

/// A console-panel run of `args` over the fixture: what a viewer on this
/// machine sees (`remote = false`) or one elsewhere (`true`). `extra` adds
/// environment settings.
fn console_run(args: &[&str], remote: bool, extra: &[(&str, &str)]) -> String {
    let mut cmd = darkmux_std_cmd();
    console_env(&mut cmd);
    cmd.env("DARKMUX_PANEL", args.join("-")).env("COLUMNS", "120").args(args);
    for (k, v) in extra {
        cmd.env(k, v);
    }
    if remote {
        cmd.env("DARKMUX_PANEL_AUDIENCE", "remote");
    }
    let out = cmd.output().unwrap();
    strip_escapes(&String::from_utf8_lossy(&out.stdout))
}

fn assert_no_console_secret(what: &str, text: &str) {
    for s in CONSOLE_SECRETS {
        assert!(!shows_secret(text, s), "{what} shows `{s}` to a remote viewer:\n{text}");
    }
}

/// Whether `text` shows the fixture secret `s`. A number (the fixture's
/// port) counts only as a whole number: doctor prints the daemon's pid, and
/// a pid like 18766 is not the port 8766.
fn shows_secret(text: &str, s: &str) -> bool {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return text.contains(s);
    }
    let digit_at = |i: Option<usize>| {
        i.and_then(|i| text.as_bytes().get(i))
            .is_some_and(u8::is_ascii_digit)
    };
    text.match_indices(s)
        .any(|(at, _)| !digit_at(at.checked_sub(1)) && !digit_at(Some(at + s.len())))
}

#[test]
fn a_numeric_console_secret_is_matched_only_as_a_whole_number() {
    assert!(!shows_secret("pid\n  18766", "8766"), "a pid that contains the port");
    assert!(!shows_secret("87660 bytes", "8766"));
    assert!(shows_secret("listening on 8766", "8766"));
    assert!(shows_secret("http://127.0.0.1:8766/", "8766"));
    assert!(shows_secret("8766", "8766"));
    assert!(shows_secret("a tailnet-example b", "tailnet-example"));
}

/// `config list` for a remote viewer: every value that names an address, a
/// path, a URL or a credential pointer, and the fleet listener and allow-list
/// entries, read "(shown on this machine only)"; the keys and the plain
/// settings stay. This machine reads the file as it is.
#[test]
fn config_list_withholds_addresses_paths_and_the_execution_surface_from_a_remote_viewer() {
    let remote = console_run(&["config", "list"], true, &[]);
    assert_no_console_secret("config list", &remote);
    assert!(!remote.contains("/srv/fakeflows"), "{remote}");
    assert!(remote.contains("\"busy_policy\": \"(shown on this machine only)\""), "{remote}");
    assert!(remote.contains("\"laptop\": \"(shown on this machine only)\""), "the allow-list keeps its machine names only: {remote}");
    assert!(remote.contains("\"machine_id\": \"studio\""), "a plain setting stays: {remote}");
    assert!(remote.contains("\"enabled\": true"), "{remote}");
    let local = console_run(&["config", "list"], false, &[]);
    for s in ["100.64.77.9", "tailnet-example", "/srv/fakeflows", "/srv/fakeoutbox", "/opt/fake", "hooks.example.com", "my-hook-signing", "nFAKENODE", "fake-image", "private-repo", "Tailscale.app", "8766", "\"queue\""] {
        assert!(local.contains(s), "this machine reads `{s}` in config list:\n{local}");
    }
}

/// `doctor` for a remote viewer runs every check and keeps every row and
/// remedy, while the fleet listener, identity and allow-list rows withhold
/// their detail and no row names a configured address, path, URL or
/// credential pointer.
#[test]
fn doctor_keeps_its_rows_and_withholds_the_execution_surface_from_a_remote_viewer() {
    let listener = [("DARKMUX_FLEET_LISTENER_ENABLED", "true"), ("DARKMUX_FLEET_LISTENER_PORT", "8766"), ("DARKMUX_FLEET_BUSY_POLICY", "queue")];
    // `-v` prints every row, passing ones included, so each row's remote form
    // is on screen (the panel runs plain `doctor`, which prints a subset).
    let remote = console_run(&["doctor", "-v"], true, &listener);
    assert_no_console_secret("doctor", &remote);
    // The temp directory (outside HOME here, as `/var/folders/...` is on
    // macOS) is withheld; the residue row itself stays.
    let names_tmpdir = |t: &str| t.match_indices("spawn-").any(|(i, _)| t[i + "spawn-0000".len()..].starts_with("/tmp"));
    assert!(remote.contains("temp residue") && !names_tmpdir(&remote), "{remote}");
    for row in ["fleet listener", "fleet trust", "fleet identity"] {
        let is_row = |l: &&str| {
            let t = l.trim_start();
            ["✓", "⚠", "✗"].iter().any(|m| t.strip_prefix(m).is_some_and(|r| r.trim_start().starts_with(&format!("{row} "))))
        };
        let line = remote.lines().find(is_row).unwrap_or_else(|| panic!("the `{row}` row stays: {remote}"));
        assert!(line.contains("(shown on this machine only)"), "{row} withholds its detail: {line}");
    }
    assert!(remote.contains("lms binary"), "{remote}");
    assert!(remote.contains("→"), "remedies stay: {remote}");
    let local = console_run(&["doctor", "-v"], false, &listener);
    for s in ["8766", "/opt/fake"] {
        assert!(local.contains(s), "this machine reads `{s}` in doctor:\n{local}");
    }
    // The fixture's wrong-typed `runtime.max_turns` makes config.json fail
    // the typed load, and the `fleet trust` row names that parse error by
    // type and position, never the value, on this machine too: a
    // wrong-typed value may be a pasted credential.
    assert!(local.contains("does not parse"), "{local}");
    assert!(!local.contains("/opt/fake-wrongtype-path"), "the wrong-typed value is quoted nowhere:\n{local}");
    assert!(names_tmpdir(&local), "this machine reads its temp directory:\n{local}");
}

/// `flow status` for a remote viewer: its directories are withheld; the
/// health lines stay.
#[test]
fn flow_status_withholds_its_directories_from_a_remote_viewer() {
    let remote = console_run(&["flow", "status"], true, &[]);
    assert_no_console_secret("flow status", &remote);
    assert!(remote.contains("flows_dir:    (shown on this machine only)"), "{remote}");
    assert!(remote.contains("outbox_dir:   (shown on this machine only)"), "{remote}");
    assert!(remote.contains("day_files:"), "{remote}");
    let local = console_run(&["flow", "status"], false, &[]);
    assert!(local.contains("srv-fakeflows"), "this machine reads its flows dir:\n{local}");
}

/// Through the real daemon and the real verbs: EVERY registered console panel
/// (the list is the generated panel table, so a new panel is in it) answers a
/// viewer that is not this machine with 200, never a refusal for being remote,
/// and none of its output names a fixture secret, a tailnet name or a home
/// path. Where something was withheld the response says so, calmly, in
/// `withheld`. A panel's diagnostics on stderr reach the remote viewer
/// redacted, so a failed panel still says why. The public names (machines,
/// endpoints, profiles, fixtures) stay readable even where a credential
/// pointer is spelled the same.
#[test]
fn every_console_panel_serves_a_remote_viewer_redacted_and_this_machine_in_full() {
    let port = daemon_port();
    let mut cmd = darkmux_std_cmd();
    console_env(&mut cmd);
    let home = spawn_env(&cmd, "HOME");
    cmd.env("DARKMUX_HOST_SAMPLER_INTERVAL_MS", "0")
        .args(["serve", "--bind", "127.0.0.1", "--port", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let _child = DirectChildGuard(cmd.spawn().expect("spawning darkmux serve"));
    wait_for_serve_health(port, FLEET_TEST_HANG_BOUND);

    let get = |id: &str, remote: bool| -> (u16, serde_json::Value) {
        let mut req = ureq::get(&format!("http://127.0.0.1:{port}/panel/{id}?cols=120"))
            .timeout(std::time::Duration::from_secs(60))
            .set("x-darkmux-panel", "1");
        if remote {
            // A request proxied to loopback is not this machine.
            req = req.set("X-Forwarded-For", "100.64.0.7");
        }
        let (code, body) = match req.call() {
            Ok(r) => (r.status(), r.into_string().unwrap()),
            Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap()),
            Err(e) => panic!("panel {id}: {e}"),
        };
        (code, serde_json::from_str(&body).unwrap_or(serde_json::Value::String(body)))
    };
    let text_of = |body: &serde_json::Value| strip_escapes(body["ansi_text"].as_str().unwrap_or_default());

    let table: Vec<serde_json::Value> = serde_json::from_str(
        &fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("ui/src/lenses/console/panel-table.generated.json"))
            .unwrap(),
    )
    .unwrap();
    let ids: Vec<String> = table.iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
    assert!(ids.len() >= 10 && ids.iter().any(|i| i == "doctor"), "{ids:?}");
    let scratch = home.parent().unwrap().to_string_lossy().to_string();
    let mut failures = Vec::new();
    let mut remote_bodies = std::collections::BTreeMap::new();
    for id in &ids {
        let (code, body) = get(id, true);
        if code != 200 {
            failures.push(format!("panel {id} refused a remote viewer: {code} {body}"));
            continue;
        }
        let shown = strip_escapes(&format!(
            "{}\n{}\n{}",
            body["ansi_text"].as_str().unwrap(),
            body["stderr_tail"].as_str().unwrap(),
            body["withheld"].as_str().unwrap_or_default()
        ));
        for s in CONSOLE_SECRETS.iter().chain(&[".ts.net", "/Users/", scratch.as_str()]) {
            if shows_secret(&shown, s) {
                failures.push(format!("panel {id} shows `{s}` to a remote viewer:\n{shown}"));
            }
        }
        remote_bodies.insert(id.clone(), body);
    }
    // A failed panel still says why: its stderr reaches the remote viewer
    // redacted, not dropped (`machine status` cannot run the fixture's `lms`).
    if let Some(body) = remote_bodies.get("machine-status") {
        let (_, local) = get("machine-status", false);
        let (local_err, remote_err) = (local["stderr_tail"].as_str().unwrap_or_default(), body["stderr_tail"].as_str().unwrap_or_default());
        if local_err.is_empty() || remote_err.is_empty() {
            failures.push(format!("machine-status: the reason it failed is not shown to a remote viewer: local {local_err:?}, remote {remote_err:?}"));
        }
    }
    // Public names stay readable, even where a credential pointer is spelled
    // the same (`hosted`'s Keychain item is `hosted`; `relay`'s key variable
    // is `laptop`, a roster machine's name).
    for (id, names) in [("profile-list", &["cloud", "relayed", "hosted", "relay"][..]), ("machine-list", &["laptop", "peer2"][..]), ("lab-fixture-list", &["alpha", "beta"][..])] {
        let text = remote_bodies.get(id).map(text_of).unwrap_or_default();
        for name in names {
            if !text.split(|c: char| !(c.is_alphanumeric() || c == '-')).any(|w| w == *name) {
                failures.push(format!("{id}: the public name `{name}` is not shown to a remote viewer:\n{text}"));
            }
        }
    }
    // This machine reads the fixtures' paths.
    let (_, local_fixtures) = get("lab-fixture-list", false);
    for s in ["/opt/fake-fixtures/alpha", "/Volumes/FakeWork/beta"] {
        if !text_of(&local_fixtures).contains(s) {
            failures.push(format!("this machine does not read `{s}`: {local_fixtures}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    // A panel that withheld something says so, calmly, naming the command.
    let (_, config) = get("config-list", true);
    let notice = config["withheld"].as_str().unwrap_or_default();
    assert!(notice.contains("shown on this machine only") && notice.contains("darkmux config list") && notice.contains("studio"), "{config}");
    // This machine still reads everything.
    let (code, local) = get("config-list", false);
    assert_eq!(code, 200);
    let text = local["ansi_text"].as_str().unwrap();
    for s in ["100.64.77.9", "8766", "nFAKENODE", "/srv/fakeoutbox"] {
        assert!(text.contains(s), "this machine reads `{s}`: {text}");
    }
    assert_eq!(local["withheld"].as_str().unwrap_or_default(), "", "nothing is withheld from this machine");
}

/// (5.0 security re-review N1) `run list --usage` for a remote viewer: an
/// endpoint darkmux called is an address whatever its value, so a usage row
/// with no `endpoint_id` withholds its ENDPOINT cell, and a run's route
/// (`kind:host/model`) is withheld; a named endpoint still reads as its
/// registry id. The records come from a PEER, so no value here is in this
/// machine's configuration: only the field's meaning can withhold it.
#[test]
fn run_list_usage_withholds_every_endpoint_address_from_a_remote_viewer() {
    let run = |remote: bool| {
        let mut cmd = darkmux_std_cmd();
        console_env(&mut cmd);
        let flows = spawn_env(&cmd, "DARKMUX_FLOWS_DIR");
        let now = darkmux_flow::ts_utc_now();
        let usage = |sid: &str, endpoint: &str, endpoint_id: Option<&str>| {
            let mut payload = serde_json::json!({ "call_kind": "turn", "purpose": "work", "requested_model": "fake-model", "endpoint": endpoint, "token_source": "provider", "prompt_tokens": 9, "completion_tokens": 1, "total_tokens": 10 });
            if let Some(id) = endpoint_id {
                payload["endpoint_id"] = serde_json::json!(id);
            }
            serde_json::json!({ "ts": now, "action": "telemetry.tokens", "category": "telemetry", "source": "tokens", "session_id": sid, "execution_id": format!("exec-{sid}"), "handle": "coder", "machine_id": "peer2", "machine_uid": "UID-FAKE-PEER", "payload": payload })
        };
        let records = [
            serde_json::json!({ "ts": now, "action": "dispatch.start", "session_id": "sess-peer", "execution_id": "exec-sess-peer", "handle": "coder", "machine_id": "peer2", "payload": { "endpoint": "openai:gpubox.corp-fake.example/fake-model" } }),
            usage("sess-peer", "http://gpubox.corp-fake.example:1234", None),
            usage("sess-peer", "azure:named-fake.example.com/fake-model", Some("azure")),
        ];
        let body: String = records.iter().map(|r| format!("{r}\n")).collect();
        fs::write(flows.join(format!("{}.jsonl", darkmux_flow::day_utc_now())), body).unwrap();
        cmd.env("DARKMUX_PANEL", "run-list").env("COLUMNS", "200").args(["run", "list", "--usage", "--all"]);
        if remote {
            cmd.env("DARKMUX_PANEL_AUDIENCE", "remote");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        strip_escapes(&String::from_utf8_lossy(&out.stdout))
    };
    let remote = run(true);
    assert!(!remote.contains("gpubox") && !remote.contains("corp-fake") && !remote.contains("named-fake"), "{remote}");
    assert!(remote.contains("(shown on this machine only)"), "the cell says it was withheld: {remote}");
    assert!(remote.contains("azure"), "a named endpoint reads as its registry id: {remote}");
    let local = run(false);
    assert!(local.contains("http://gpubox.corp-fake.example:1234"), "this machine reads the endpoint: {local}");
    assert!(local.contains("via openai:gpubox.corp-fake.example/fake-model"), "this machine reads the route: {local}");
}

/// (5.0 security re-review N1, the same shape elsewhere) `profile list`
/// prints where each unmanaged endpoint's requests go, by host. For a remote
/// viewer that host is withheld as an address whatever it is spelled like,
/// even a public machine name the value scrub spares.
#[test]
fn profile_list_withholds_an_endpoint_host_from_a_remote_viewer() {
    let run = |remote: bool| {
        let mut cmd = darkmux_std_cmd();
        console_env(&mut cmd);
        fs::write(
            spawn_env(&cmd, "DARKMUX_HOME").join("profiles.json"),
            r#"{"profiles":{"lan":{"description":"lan","models":[{"id":"gpt-fake","endpoint":"onpeer"}]}},"endpoints":{"onpeer":{"url":"http://peer2:1234/v1","auth":{"type":"bearer","key_env":"FAKE_KEY_VAR"}}}}"#,
        )
        .unwrap();
        cmd.env("DARKMUX_PANEL", "profile-list").env("COLUMNS", "120").args(["profile", "list"]);
        if remote {
            cmd.env("DARKMUX_PANEL_AUDIENCE", "remote");
        }
        let out = cmd.output().unwrap();
        strip_escapes(&String::from_utf8_lossy(&out.stdout))
    };
    let remote = run(true);
    assert!(remote.contains("onpeer: unmanaged @ (shown on this machine only)"), "{remote}");
    assert!(run(false).contains("onpeer: unmanaged @ peer2:1234"), "this machine reads the host");
}

// ===== `machine eject` and `profile` at the boundary (#3198) ===========
//
// Characterization tests for `cmd_model_eject` and `cmd_profile`, ahead of
// the engine facade (docs/architecture/ENGINES.md, stage 0): each pins what
// the operator sees and the exit code, through the real binary, against a
// fake `lms` (`DARKMUX_LMS_BIN`). Nothing here reaches LM Studio.

/// A fake `lms` with a state dir: `ps --json` lists `<state>/loaded/*`,
/// `unload <id>` appends to `<state>/unload.log` and removes the load, except
/// an identifier containing `stuck`, which fails with stderr `boom`.
fn fake_lms_with_loads(tmp: &TempDir, loads: &[(&str, u64)]) -> std::path::PathBuf {
    let state = tmp.path().join("lms-state");
    fs::create_dir_all(state.join("loaded")).unwrap();
    for (id, ctx) in loads {
        fs::write(
            state.join("loaded").join(id.replace(':', "_")),
            format!(r#"{{"identifier":"{id}","modelKey":"{}","status":"idle","contextLength":{ctx}}}"#, id.trim_start_matches("darkmux:")),
        )
        .unwrap();
    }
    let s = state.display();
    let script = format!(
        r#"#!/bin/sh
case "$1" in
  ps)
    [ "$2" = "--json" ] || exit 1
    printf '['; sep=''
    for f in "{s}"/loaded/*; do [ -e "$f" ] || continue; printf '%s' "$sep"; cat "$f"; sep=','; done
    printf ']'; exit 0 ;;
  unload)
    echo "$2" >> "{s}/unload.log"
    case "$2" in *stuck*) echo "boom" >&2; exit 1 ;; *sticky*) exit 0 ;; esac
    rm -f "{s}/loaded/$(echo "$2" | tr ':' '_')"; exit 0 ;;
esac
exit 1
"#
    );
    let fake = tmp.path().join("fake-lms");
    fs::write(&fake, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fake
}

fn unload_log(tmp: &TempDir) -> String {
    fs::read_to_string(tmp.path().join("lms-state").join("unload.log")).unwrap_or_default()
}

/// `(exit code, stdout, stderr)` of `darkmux <args>` against `lms`. The
/// daemon address is a closed port and Redis is unset, so a verb that would
/// ask a local daemon or the fleet stream for the fleet view (`profile list
/// --remote`) gathers it from the child's own empty roster instead.
fn run_with_lms(lms: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = darkmux_cmd()
        .env("DARKMUX_LMS_BIN", lms)
        .env("DARKMUX_SERVE_BIND", "127.0.0.1")
        .env("DARKMUX_SERVE_PORT", "9")
        .env_remove("DARKMUX_REDIS_URL")
        .args(args)
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn machine_eject_with_nothing_loaded_says_so_and_exits_zero() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "no darkmux-managed loads to eject\n", "no user-load line when there are none");
    assert_eq!(unload_log(&tmp), "");
}

#[test]
fn machine_eject_with_only_user_loads_touches_none_and_counts_them() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("user-model", 4096)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "no darkmux-managed loads to eject\n\
         (1 user-loaded model(s) untouched — use `lms unload <identifier>` for those)\n"
    );
    assert_eq!(unload_log(&tmp), "", "a user load is never unloaded");
}

#[test]
fn machine_eject_dry_run_lists_what_it_would_eject_and_unloads_nothing() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192), ("darkmux:b", 4096), ("user-model", 2048)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject", "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        "would eject darkmux:a (ctx=8192)\n\
         would eject darkmux:b (ctx=4096)\n\
         would eject 2 model(s), respected 1 user-loaded model(s) [DRY RUN]\n"
    );
    assert_eq!(unload_log(&tmp), "", "a dry run unloads nothing");
}

#[test]
fn machine_eject_unloads_every_managed_load() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192), ("darkmux:b", 4096)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "eject darkmux:a (ctx=8192)\neject darkmux:b (ctx=4096)\nejected 2 model(s)\n");
    assert_eq!(stderr, "", "no failure is reported");
    assert_eq!(unload_log(&tmp), "darkmux:a\ndarkmux:b\n");
}

#[test]
fn machine_eject_reports_a_stuck_load_and_exits_one() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192), ("darkmux:stuck", 4096), ("user-model", 2048)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(1), "an eject that left a load behind did not fully happen");
    assert!(stderr.contains("could not eject darkmux:stuck — ") && stderr.contains("boom"), "{stderr}");
    assert_eq!(
        stdout,
        "eject darkmux:a (ctx=8192)\nejected 1 model(s), respected 1 user-loaded model(s), 1 FAILED to eject\n"
    );
}

#[test]
fn machine_eject_where_every_load_fails_is_not_nothing_to_eject() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:stuck", 4096)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(stderr.contains("could not eject darkmux:stuck"), "{stderr}");
    assert_eq!(stdout, "ejected 0 model(s), 1 FAILED to eject\n");
}

/// `lms unload` can exit 0 and leave the model resident; the eject reads
/// `lms ps` again afterward and reports that load as not ejected.
#[test]
fn machine_eject_reports_a_load_still_resident_after_a_clean_unload() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192), ("darkmux:sticky", 4096)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_eq!(code, Some(1), "{stdout}");
    assert!(
        stderr.contains("could not eject darkmux:sticky — model still resident after unload"),
        "{stderr}"
    );
    assert_eq!(stdout, "eject darkmux:a (ctx=8192)\nejected 1 model(s), 1 FAILED to eject\n");
    assert_eq!(unload_log(&tmp), "darkmux:a\ndarkmux:sticky\n");
}

#[test]
fn machine_eject_fails_when_lms_cannot_say_what_is_loaded() {
    let tmp = TempDir::new().unwrap();
    let lms = tmp.path().join("fake-lms");
    fs::write(&lms, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&lms, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "eject"]);
    assert_ne!(code, Some(0), "an unknown resident set is not \"nothing to eject\"");
    assert_eq!(stdout, "", "{stdout}");
    assert!(stderr.contains("cannot tell whether any models are loaded"), "{stderr}");
}

/// (#3450) A process standing in for a server darkmux started, leading its
/// own group, killed with it when dropped.
struct StandInServer(std::process::Child);

impl Drop for StandInServer {
    fn drop(&mut self) {
        let _ = darkmux_types::child_registry::kill_group(self.0.id(), darkmux_types::child_registry::SIGKILL);
        let _ = self.0.wait();
    }
}

impl StandInServer {
    fn start() -> Self {
        let mut cmd = std::process::Command::new("sleep");
        cmd.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        StandInServer(cmd.spawn().unwrap())
    }

    /// Whether it still runs (not a zombie).
    fn alive(&self) -> bool {
        let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &self.0.id().to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
    }

    /// darkmux's record of it on `endpoint` under `home`, with its real start
    /// stamp, or `stamp` in its place (a record its process no longer matches).
    fn record(&self, home: &std::path::Path, endpoint: &str, stamp: Option<u64>) {
        let real = (0..50).find_map(|_| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            darkmux_platform::current().process_start_stamp(self.0.id())
        });
        let rec = darkmux_types::engine_record::EngineRecord {
            schema: darkmux_types::engine_record::ENGINE_RECORD_SCHEMA,
            endpoint: endpoint.into(),
            engine: "tensorfold".into(),
            model: format!("TensorFold/{endpoint}"),
            n_ctx: 8192,
            port: 1,
            pid: self.0.id(),
            start_stamp: stamp.or(real).expect("a start stamp"),
            owner_pid: std::process::id(),
            argv: vec!["tensorfold-native".into(), "--name".into(), format!("darkmux:TensorFold/{endpoint}")],
            log: home.join("logs").join(format!("{endpoint}.log")),
            started_at_ms: 1_000,
            engine_version: "tensorfold-native 1.2.4".into(),
        };
        darkmux_types::engine_record::write_in(&home.join("run").join("engines"), &rec).unwrap();
    }
}

/// `darkmux <args>` against `lms`, with `home` as darkmux's home.
fn run_with_lms_at(home: &std::path::Path, lms: &std::path::Path, args: &[&str]) -> (Option<i32>, String, String) {
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_LMS_BIN", lms)
        .env("DARKMUX_SERVE_BIND", "127.0.0.1")
        .env("DARKMUX_SERVE_PORT", "9")
        .env_remove("DARKMUX_REDIS_URL")
        .args(args)
        .output()
        .unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// (#3450) `machine eject` stops the servers darkmux started, before its
/// LM Studio loads, and never a process its record no longer matches.
#[test]
fn machine_eject_stops_darkmuxs_engine_servers_and_no_other_process() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ours = StandInServer::start();
    let stranger = StandInServer::start();
    ours.record(&home, "tf", None);
    stranger.record(&home, "zz", Some(7));
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192)]);
    let (code, stdout, stderr) = run_with_lms_at(&home, &lms, &["machine", "eject", "--dry-run"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with(&format!("would stop engine server `tf` (TensorFold/tf, pid {})\n", ours.0.id())), "{stdout}");
    assert!(ours.alive(), "a dry run stops nothing");
    let (code, stdout, stderr) = run_with_lms_at(&home, &lms, &["machine", "eject"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        format!(
            "stop engine server `tf` (TensorFold/tf, pid {})\nstopped 1 engine server(s)\n\
             eject darkmux:a (ctx=8192)\nejected 1 model(s)\n",
            ours.0.id()
        )
    );
    assert!(!ours.alive(), "darkmux's server is stopped");
    assert!(stranger.alive(), "a process its record does not match is never signaled");
}

/// (#3450) `machine status` lists darkmux's servers beside its LM Studio
/// loads, in the table and in `--json`.
#[test]
fn machine_status_lists_darkmuxs_engine_servers() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let ours = StandInServer::start();
    ours.record(&home, "tf", None);
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192)]);
    let (code, stdout, stderr) = run_with_lms_at(&home, &lms, &["machine", "status", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let json: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["engine_servers"][0]["endpoint"], "tf", "{json}");
    assert_eq!(json["engine_servers"][0]["model"], "TensorFold/tf");
    assert_eq!(json["engine_servers"][0]["pid"], ours.0.id());
    assert_eq!(json["managed"][0]["identifier"], "darkmux:a");
    let (code, stdout, stderr) = run_with_lms_at(&home, &lms, &["machine", "status"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("darkmux engine servers (1):"), "{stdout}");
    let line = stdout.lines().find(|l| l.contains("TensorFold/tf")).expect(&stdout);
    assert!(line.contains("endpoint `tf`") && line.contains(&format!("pid {}", ours.0.id())), "{line}");
}

/// `machine resources` reads the local engine's ledger: every resident
/// `lms ps` reports is a row, and the JSON carries it.
#[test]
fn machine_resources_lists_each_resident_the_engine_reports() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_with_loads(&tmp, &[("darkmux:a", 8192), ("user-model", 4096)]);
    let (code, stdout, stderr) = run_with_lms(&lms, &["machine", "resources", "--json"]);
    assert_eq!(code, Some(0), "{stderr}");
    let v: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    let mut ids: Vec<&str> = v["models"].as_array().unwrap().iter().map(|m| m["identifier"].as_str().unwrap()).collect();
    ids.sort();
    assert_eq!(ids, vec!["darkmux:a", "user-model"]);
}

/// A fake `lms` whose `ls --json` lists one 7B model with a 32K window.
fn fake_lms_catalog(tmp: &TempDir) -> std::path::PathBuf {
    let fake = tmp.path().join("fake-lms");
    fs::write(
        &fake,
        r#"#!/bin/sh
[ "$1" = "ls" ] || exit 1
echo '[{"modelKey":"known-7b","type":"llm","paramsString":"7B","sizeBytes":4000000000,"maxContextLength":32768}]'
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fake
}

/// The draft's comment lines, from the JSON `profile draft` prints.
fn draft_notes(stdout: &str, name: &str) -> String {
    let v: serde_json::Value = serde_json::from_str(stdout).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    v[name]["_comment"].to_string()
}

#[test]
fn profile_draft_of_a_listed_model_reads_its_catalog_entry() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    let (code, stdout, stderr) =
        run_with_lms(&lms, &["profile", "draft", "p", "--model", "known-7b", "--task-class", "fast"]);
    assert_eq!(code, Some(0), "{stderr}");
    let notes = draft_notes(&stdout, "p");
    assert!(notes.contains("bucket=Tiny"), "the 7B catalog entry sizes it: {notes}");
    assert!(!notes.contains("does not declare maxContextLength"), "the catalog gives the window: {notes}");
    assert!(!stderr.contains("note:"), "no override was given, so none is ignored: {stderr}");
    assert!(stderr.contains("Copy the above into the `profiles` block"), "{stderr}");
}

#[test]
fn profile_draft_of_a_listed_model_ignores_params_and_max_ctx_overrides() {
    for flag in [["--params", "70B"], ["--max-ctx", "4096"]] {
        let tmp = TempDir::new().unwrap();
        let lms = fake_lms_catalog(&tmp);
        let mut args = vec!["profile", "draft", "p", "--model", "known-7b", "--task-class", "fast"];
        args.extend(flag);
        let (code, stdout, stderr) = run_with_lms(&lms, &args);
        assert_eq!(code, Some(0), "{stderr}");
        assert!(stderr.contains("--params/--max-ctx overrides ignored"), "{flag:?}: {stderr}");
        let notes = draft_notes(&stdout, "p");
        assert!(notes.contains("bucket=Tiny"), "{flag:?}: the catalog sizes it, not --params: {notes}");
        let v: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_ne!(v["p"]["models"][0]["n_ctx"], 4096, "{flag:?}: the catalog's window, not --max-ctx, caps it: {v}");
    }
}

#[test]
fn profile_draft_of_an_unlisted_model_needs_params() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    let (code, stdout, stderr) =
        run_with_lms(&lms, &["profile", "draft", "p", "--model", "not-downloaded"]);
    assert_ne!(code, Some(0));
    assert_eq!(stdout, "");
    assert!(stderr.contains("model `not-downloaded` not found in `lms ls`"), "{stderr}");
    assert!(stderr.contains("Re-run with `--params <NB>`"), "{stderr}");
}

#[test]
fn profile_draft_of_an_unlisted_model_drafts_from_params_and_max_ctx() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    let base = ["profile", "draft", "p", "--model", "not-downloaded", "--params", "70B"];
    let (code, stdout, stderr) = run_with_lms(&lms, &base);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stderr.contains("not found in `lms ls`; using --params=70B"), "{stderr}");
    let notes = draft_notes(&stdout, "p");
    assert!(notes.contains("bucket=Large"), "--params sizes it: {notes}");
    assert!(notes.contains("does not declare maxContextLength"), "no --max-ctx, no window: {notes}");

    let mut with_ctx = base.to_vec();
    with_ctx.extend(["--max-ctx", "65536"]);
    let (code, stdout, stderr) = run_with_lms(&lms, &with_ctx);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(!draft_notes(&stdout, "p").contains("does not declare maxContextLength"), "--max-ctx gives the window: {stdout}");
}

#[test]
fn profile_draft_treats_a_failed_lms_listing_as_not_listed() {
    let tmp = TempDir::new().unwrap();
    let lms = tmp.path().join("fake-lms");
    fs::write(&lms, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&lms, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let (code, _, stderr) = run_with_lms(&lms, &["profile", "draft", "p", "--model", "m"]);
    assert_ne!(code, Some(0));
    assert!(stderr.contains("model `m` not found in `lms ls`"), "{stderr}");
    let (code, stdout, stderr) =
        run_with_lms(&lms, &["profile", "draft", "p", "--model", "m", "--params", "7B"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(draft_notes(&stdout, "p").contains("bucket=Tiny"), "{stdout}");
}

#[test]
fn profile_draft_refuses_an_unknown_task_class() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    let (code, stdout, stderr) =
        run_with_lms(&lms, &["profile", "draft", "p", "--model", "known-7b", "--task-class", "huge"]);
    assert_ne!(code, Some(0));
    assert_eq!(stdout, "");
    assert!(stderr.contains("unknown task-class 'huge'. Try: fast | mid | long"), "{stderr}");
}

#[test]
fn profile_list_remote_answers_from_the_roster_not_the_local_list() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    // An empty roster: `--remote` answers for the peers (there are none),
    // never with this machine's own list, and exits 0.
    let (code, stdout, stderr) = run_with_lms(&lms, &["profile", "list", "--remote"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("no peers in the roster"), "{stdout}");
}

#[test]
fn profile_list_machine_names_an_unknown_peer() {
    let tmp = TempDir::new().unwrap();
    let lms = fake_lms_catalog(&tmp);
    let (code, stdout, stderr) = run_with_lms(&lms, &["profile", "list", "--machine", "no-such-peer"]);
    assert_ne!(code, Some(0));
    assert_eq!(stdout, "");
    assert!(stderr.contains("no machine named `no-such-peer` in the roster"), "{stderr}");
}

/// `client serve` (launchd stops it with SIGTERM; a closed terminal sends
/// SIGHUP) shuts down the way Ctrl-C does: it says which signal, runs its
/// cleanup (every preview container stopped) and exits 0, rather than dying
/// where it stood. Isolated HOME, its own
/// port, a `docker` that refuses every call.
#[test]
fn client_serve_shuts_down_cleanly_on_sigterm_sighup_and_sigint() {
    for (signal, name) in [(libc::SIGTERM, "SIGTERM"), (libc::SIGHUP, "SIGHUP"), (libc::SIGINT, "SIGINT")] {
        let port = daemon_port();
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = darkmux_std_cmd();
        cmd.args(["client", "serve", "--port", &port.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(log.reopen().unwrap());
        let mut child = DirectChildGuard(cmd.spawn().expect("spawning darkmux client serve"));
        let said = || std::fs::read_to_string(log.path()).unwrap_or_default();
        let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
        while !said().contains("listening on") {
            assert!(child.try_wait().unwrap().is_none(), "{name}: client serve exited early: {}", said());
            assert!(std::time::Instant::now() < deadline, "{name}: client serve never listened: {}", said());
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        // SAFETY: signalling the child this test spawned.
        unsafe { libc::kill(child.id() as i32, signal) };
        let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break s;
            }
            assert!(std::time::Instant::now() < deadline, "{name}: client serve did not exit: {}", said());
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert_eq!(status.code(), Some(0), "{name}: {status:?}, not a clean exit: {}", said());
        assert!(said().contains(&format!("stopping ({name})")), "{name}: {}", said());
        assert!(said().contains("previews stopped"), "{name}: the cleanup ran: {}", said());
    }
}

/// (#3560) The fake `tailscale` for `client serve`'s tailnet tests
/// (`crates/darkmux-serve/tests/fixtures/fake_tailscale.py`, whose `serve`
/// changes follow Tailscale 1.102.4's own code), installed in `dir` as a
/// running, logged-in machine with HTTPS whose serve configuration starts
/// with the operator's own viewer entry on :80. A publish is refused unless
/// darkmux's record for `port` under `home` is already on disk. Returns
/// `dir` (put it first on `PATH`).
fn fake_tailnet_tool(dir: &std::path::Path, home: &std::path::Path, port: u16) -> std::path::PathBuf {
    fs::create_dir_all(dir).unwrap();
    fs::write(dir.join("operator.json"), FAKE_TAILNET_OPERATOR).unwrap();
    fs::write(dir.join("serve.json"), FAKE_TAILNET_OPERATOR).unwrap();
    fs::write(
        dir.join("status.json"),
        r#"{"BackendState":"Running","Self":{"ID":"nSTUDIO","DNSName":"studio.example.ts.net.","UserID":1},"User":{"1":{"LoginName":"sam@example.com"}},"Peer":{"nodekey:phone":{"ID":"nPHONE1CNTRL","DNSName":"peer.example.ts.net.","TailscaleIPs":["100.64.1.2"],"UserID":1}},"CertDomains":["studio.example.ts.net"]}"#,
    )
    .unwrap();
    let record = home.join("client-remote").join(format!("{port}.json"));
    fs::write(dir.join("record_path"), record.to_string_lossy().as_bytes()).unwrap();
    // (#3560) Sam's phone, at the address every forwarded request below comes from.
    fs::write(
        dir.join("whois.json"),
        r#"{"100.64.1.2":{"Node":{"StableID":"nPHONE1CNTRL","Name":"peer.example.ts.net.","Addresses":["100.64.1.2/32"],"Hostinfo":{"Hostname":"Sam's iPhone"}},"UserProfile":{"LoginName":"sam@example.com","DisplayName":"Sam"}}}"#,
    )
    .unwrap();
    let tool = dir.join("tailscale");
    fs::write(&tool, include_str!("../crates/darkmux-serve/tests/fixtures/fake_tailscale.py")).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    dir.to_path_buf()
}

/// The operator's own serve configuration the fake starts with.
const FAKE_TAILNET_OPERATOR: &str =
    r#"{"TCP":{"80":{"HTTP":true}},"Web":{"studio.example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8765"}}}}}"#;

/// (#3560) `client serve` with `clients.remote` = `tailscale` publishes its
/// port on the tailnet through `tailscale serve` (a fake, first on `PATH`;
/// nothing here reaches the real tool), removes exactly that entry on
/// Ctrl-C, and the entry a SIGKILLed one left is reaped by the next start,
/// with the setting off (which never publishes) or on. With the setting off
/// and no record, the tool is never run. The operator's own entry is never
/// changed.
#[test]
fn client_serve_publishes_on_the_tailnet_removes_it_on_ctrl_c_and_reaps_a_killed_ones() {
    let tmp = TempDir::new().unwrap();
    let port = daemon_port();
    let home = tmp.path().join("darkmux-home");
    fs::create_dir_all(&home).unwrap();
    let fake = fake_tailnet_tool(&tmp.path().join("fake"), &home, port);
    let read = |f: &str| fs::read_to_string(fake.join(f)).unwrap_or_default();
    let config = || serde_json::from_str::<serde_json::Value>(&read("serve.json")).unwrap();
    let operator: serde_json::Value = serde_json::from_str(FAKE_TAILNET_OPERATOR).unwrap();
    let changes = || read("args.log").lines().filter(|l| !l.starts_with("serve status") && l.starts_with("serve ")).map(str::to_string).collect::<Vec<_>>();
    let spawn = |remote: &str| {
        let log = tempfile::NamedTempFile::new().unwrap();
        let mut cmd = darkmux_std_cmd();
        let path = cmd.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v).unwrap().to_owned();
        let mut with_fake = std::ffi::OsString::from(fake.as_os_str());
        with_fake.push(":");
        with_fake.push(path);
        cmd.args(["client", "serve", "--port", &port.to_string()])
            .env("PATH", with_fake)
            .env("DARKMUX_HOME", &home)
            .env("DARKMUX_CLIENTS_REMOTE", remote)
            // No real pairing dialog on the machine running the tests.
            .env("DARKMUX_CLIENTS_PAIRING_DIALOG", "false")
            .stdout(std::process::Stdio::null())
            .stderr(log.reopen().unwrap());
        let mut child = DirectChildGuard(cmd.spawn().expect("spawning darkmux client serve"));
        let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
        while !fs::read_to_string(log.path()).unwrap_or_default().contains("listening on") {
            assert!(child.try_wait().unwrap().is_none(), "client serve exited early: {}", fs::read_to_string(log.path()).unwrap());
            assert!(std::time::Instant::now() < deadline, "client serve never listened");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        (child, log)
    };
    let said = |log: &tempfile::NamedTempFile| fs::read_to_string(log.path()).unwrap_or_default();
    let url = format!("https://studio.example.ts.net:{port}/");
    let publish = format!("serve --bg --https={port} http://127.0.0.1:{port}");
    let off = format!("serve --https={port} --set-path=/ off");

    // (#3560) A paired device whose pairing recorded its tailnet user: a
    // request as `tailscale serve` forwards it, sent straight to loopback
    // (no real tool runs), with that device's token.
    let token = "ab".repeat(32);
    let clients = serde_json::json!({
        "schema_version": "1.3",
        "clients": [{"name": "phone", "id": "c-0000000000000001", "created": 1,
                     "token_hash": blake3::hash(token.as_bytes()).to_hex().to_string(),
                     "tailnet": {"login": "sam@example.com", "device": {"id": "nPHONE1CNTRL", "name": "peer"}}}],
    });
    fs::write(home.join("clients.json"), clients.to_string()).unwrap();
    // A request as `tailscale serve` forwards one from Sam's phone.
    let through = |method: &str, path: &str, extra: &str, body: &str| {
        use std::io::{Read, Write};
        let host = format!("studio.example.ts.net:{port}");
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        let typed = if body.is_empty() { String::new() } else { format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()) };
        write!(
            s,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nX-Forwarded-Host: {host}\r\nX-Forwarded-Proto: https\r\n\
             X-Forwarded-For: 100.64.1.2\r\nTailscale-User-Login: sam@example.com\r\n{extra}{typed}Connection: close\r\n\r\n{body}"
        )
        .unwrap();
        s.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
        let mut reply = String::new();
        let _ = s.read_to_string(&mut reply);
        reply
    };
    let whoami = |bearer: Option<&str>| {
        let auth = bearer.map(|t| format!("Authorization: Bearer {t}\r\n")).unwrap_or_default();
        through("GET", "/client/whoami", &auth, "")
    };
    let reply_json = |reply: &str| serde_json::from_str::<serde_json::Value>(reply.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap_or_default();

    // Off: the tool is never run, and the tailnet request is not this machine's.
    let (mut child, log) = spawn("off");
    let reply = whoami(Some(&token));
    assert!(reply.starts_with("HTTP/1.1 403") && reply.contains(r#""code":"not_local""#), "{reply}");
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert_eq!(read("args.log"), "", "off ran the tool: {}", said(&log));

    // On: published; the paired device is answered through it, never
    // without its token; then removed on Ctrl-C.
    let (mut child, log) = spawn("tailscale");
    assert!(said(&log).contains(&format!("on the tailnet at {url}")), "{}", said(&log));
    assert_eq!(changes(), std::slice::from_ref(&publish), "{}", said(&log));
    let reply = whoami(Some(&token));
    assert!(reply.starts_with("HTTP/1.1 200") && reply.contains(r#""via":"tailnet""#), "{reply}\n{}", said(&log));
    let reply = whoami(None);
    assert!(reply.starts_with("HTTP/1.1 401") && reply.contains(r#""code":"unauthorized""#), "{reply}");
    // (#3560) The phone pairs through the entry: it waits for the operator,
    // who approves it with `client approve` on this machine; the token it
    // then collects works through the entry.
    let secret = "phone-secret-0123456789";
    let body = format!(r#"{{"device_name":"Sam's iPhone","code":"R3M-0TE","pair_secret":"{secret}"}}"#);
    let reply = through("POST", "/client/pair", "", &body);
    assert!(reply.starts_with("HTTP/1.1 202"), "{reply}\n{}", said(&log));
    let request_id = reply_json(&reply)["request_id"].as_str().unwrap().to_string();
    let poll = || through("GET", &format!("/client/pair/{request_id}"), &format!("X-Pair-Secret: {secret}\r\n"), "");
    assert_eq!(reply_json(&poll())["status"], "pending", "never approved on its own");
    assert!(said(&log).contains("through the tailnet entry naming tailnet user sam@example.com, device peer (Sam's iPhone)"), "{}", said(&log));
    assert!(!said(&log).contains(secret), "the pair secret is never logged");
    let mut approve = darkmux_std_cmd();
    approve.args(["client", "approve", "--code", "R3M-0TE"]).env("DARKMUX_HOME", &home).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped());
    let mut approving = approve.spawn().unwrap();
    std::io::Write::write_all(approving.stdin.as_mut().unwrap(), b"y\n").unwrap();
    let out = approving.wait_with_output().unwrap();
    let shown = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && shown.contains("tailnet: tailnet user sam@example.com, device peer") && shown.contains("approve only if peer itself shows code R3M-0TE"), "{shown}");
    let collected = reply_json(&poll());
    let phone_token = collected["token"].as_str().unwrap_or_else(|| panic!("{collected}")).to_string();
    let reply = whoami(Some(&phone_token));
    assert!(reply.starts_with("HTTP/1.1 200") && reply.contains(r#""via":"tailnet""#) && reply.contains("remote_requests"), "{reply}");
    // Whois runs only for requests through the entry, never to change anything.
    assert!(read("args.log").lines().filter(|l| l.starts_with("whois")).all(|l| l == "whois --json 100.64.1.2"), "{}", read("args.log"));
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert!(said(&log).contains(&format!("removed its tailnet entry ({url})")), "{}", said(&log));
    assert_eq!(changes(), [publish.clone(), off.clone()]);
    assert_eq!(config(), operator, "only darkmux's entry was removed");

    // Killed: its entry stays, with its record; the next start reaps it.
    let (mut child, _log) = spawn("tailscale");
    unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
    exits_within(&mut child, std::time::Duration::from_secs(20)).expect("killed");
    assert_eq!(
        config()["Web"][format!("studio.example.ts.net:{port}")]["Handlers"]["/"]["Proxy"],
        format!("http://127.0.0.1:{port}"),
        "a killed client serve leaves its entry"
    );
    assert!(home.join("client-remote").join(format!("{port}.json")).is_file(), "and its record");
    // Off reaps it: one status read, one removal, no publish.
    let (mut child, log) = spawn("off");
    assert!(said(&log).contains("removed the tailnet entry a stopped client serve left"), "{}", said(&log));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert_eq!(config(), operator, "off removed only its own leftover");
    assert_eq!(changes(), [publish.clone(), off.clone(), publish.clone(), off.clone()]);
    // On reaps it too, then publishes again.
    let (mut child, _log) = spawn("tailscale");
    unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
    exits_within(&mut child, std::time::Duration::from_secs(20)).expect("killed");
    let (mut child, log) = spawn("tailscale");
    assert!(said(&log).contains("removed the tailnet entry a stopped client serve left"), "{}", said(&log));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert_eq!(
        changes(),
        [publish.clone(), off.clone(), publish.clone(), off.clone(), publish.clone(), off.clone(), publish, off]
    );
    assert_eq!(config(), operator);
    assert!(!home.join("client-remote").join(format!("{port}.json")).exists(), "no record left");
}

/// (#3560) A signal that arrives while `client serve` is still starting
/// (here, while `tailscale serve` is publishing its entry, held open by the
/// fake) runs the normal stop once the start is done: exit 0, the entry
/// removed, its record gone. The handlers are in place before `client
/// serve` prints, reaps or publishes anything, so no point after its start
/// is one where a signal kills it with its entry left up.
#[test]
fn a_signal_while_client_serve_is_starting_still_runs_its_cleanup() {
    let tmp = TempDir::new().unwrap();
    let port = daemon_port();
    let home = tmp.path().join("darkmux-home");
    fs::create_dir_all(&home).unwrap();
    let fake = fake_tailnet_tool(&tmp.path().join("fake"), &home, port);
    fs::write(fake.join("hold_publish"), "").unwrap();
    let log = tempfile::NamedTempFile::new().unwrap();
    let mut cmd = darkmux_std_cmd();
    let path = cmd.get_envs().find(|(k, _)| *k == "PATH").and_then(|(_, v)| v).unwrap().to_owned();
    let mut with_fake = std::ffi::OsString::from(fake.as_os_str());
    with_fake.push(":");
    with_fake.push(path);
    cmd.args(["client", "serve", "--port", &port.to_string()])
        .env("PATH", with_fake)
        .env("DARKMUX_HOME", &home)
        .env("DARKMUX_CLIENTS_REMOTE", "tailscale")
        .stdout(std::process::Stdio::null())
        .stderr(log.reopen().unwrap());
    let mut child = DirectChildGuard(cmd.spawn().expect("spawning darkmux client serve"));
    let said = || fs::read_to_string(log.path()).unwrap_or_default();
    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    while !fake.join("publishing").exists() {
        assert!(child.try_wait().unwrap().is_none(), "client serve exited early: {}", said());
        assert!(std::time::Instant::now() < deadline, "client serve never published: {}", said());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    // SAFETY: signalling the child this test spawned.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    // Give a signal with no handler time to take its default action.
    std::thread::sleep(std::time::Duration::from_millis(300));
    fs::remove_file(fake.join("hold_publish")).unwrap();
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "killed by the signal instead of stopping: {status:?}\n{}", said());
    assert!(said().contains("stopping (SIGTERM)"), "{}", said());
    assert!(said().contains(&format!("removed its tailnet entry (https://studio.example.ts.net:{port}/)")), "{}", said());
    let operator: serde_json::Value = serde_json::from_str(FAKE_TAILNET_OPERATOR).unwrap();
    let config: serde_json::Value = serde_json::from_str(&fs::read_to_string(fake.join("serve.json")).unwrap()).unwrap();
    assert_eq!(config, operator, "its entry is gone");
    assert!(!home.join("client-remote").join(format!("{port}.json")).exists(), "and its record");
}

/// Spawns `client serve` on an isolated HOME and its own port; returns the
/// child, its port and its stderr log once it listens.
fn a_listening_client_serve() -> (DirectChildGuard, u16, tempfile::NamedTempFile) {
    let port = daemon_port();
    let log = tempfile::NamedTempFile::new().unwrap();
    let mut cmd = darkmux_std_cmd();
    cmd.args(["client", "serve", "--port", &port.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(log.reopen().unwrap());
    let mut child = DirectChildGuard(cmd.spawn().expect("spawning darkmux client serve"));
    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    while !std::fs::read_to_string(log.path()).unwrap_or_default().contains("listening on") {
        assert!(child.try_wait().unwrap().is_none(), "client serve exited early");
        assert!(std::time::Instant::now() < deadline, "client serve never listened");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    (child, port, log)
}

/// How long `child` took to exit after now, or `None` past `bound`.
fn exits_within(child: &mut DirectChildGuard, bound: std::time::Duration) -> Option<(std::time::Duration, std::process::ExitStatus)> {
    let started = std::time::Instant::now();
    while started.elapsed() < bound {
        if let Some(s) = child.try_wait().unwrap() {
            return Some((started.elapsed(), s));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    None
}

/// A connection holding half a request (one a container can open through
/// `host.docker.internal`) does not hold `client serve`'s shutdown open: the
/// drain is bounded, cleanup runs, and it exits 0 well inside launchd's
/// own wait. A second signal stops it at once.
#[test]
fn client_serve_shutdown_is_bounded_by_a_half_open_request_and_a_second_signal_is_now() {
    use std::io::Write;
    let half_open = |port: u16| {
        let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(format!("GET /client/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n").as_bytes()).unwrap();
        s
    };
    let (mut child, port, log) = a_listening_client_serve();
    let _held = half_open(port);
    std::thread::sleep(std::time::Duration::from_millis(300));
    // SAFETY: signalling the child this test spawned.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let said = || std::fs::read_to_string(log.path()).unwrap_or_default();
    let (took, status) = exits_within(&mut child, std::time::Duration::from_secs(20))
        .unwrap_or_else(|| panic!("client serve did not exit within 20s of SIGTERM with a half-open request: {}", said()));
    assert_eq!(status.code(), Some(0), "{status:?}: {}", said());
    assert!(took < std::time::Duration::from_secs(12), "took {took:?}: {}", said());
    assert!(said().contains("previews stopped"), "the cleanup ran after the bounded drain: {}", said());

    let (mut child, port, log) = a_listening_client_serve();
    let _held = half_open(port);
    std::thread::sleep(std::time::Duration::from_millis(300));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    std::thread::sleep(std::time::Duration::from_millis(300));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let said = || std::fs::read_to_string(log.path()).unwrap_or_default();
    let (took, status) = exits_within(&mut child, std::time::Duration::from_secs(20))
        .unwrap_or_else(|| panic!("client serve did not exit after a second SIGTERM: {}", said()));
    assert_eq!(status.code(), Some(0), "{status:?}: {}", said());
    assert!(took < std::time::Duration::from_secs(3), "a second signal took {took:?}: {}", said());
}

/// A request whose body arrives after the stop began is refused, not acted
/// on: here a pairing request (it writes the store) finished while the
/// server drains. Before, it was handled as if nothing were stopping, and
/// a preview start sent the same way could create a container the shutdown
/// had already stopped looking for. The shutdown still stops every preview
/// and says so.
#[test]
fn client_serve_refuses_a_request_finished_after_the_stop_began() {
    use std::io::{Read, Write};
    let (mut child, port, log) = a_listening_client_serve();
    let body = r#"{"device_name":"probe","code":"ABC123","pair_secret":"0123456789abcdef0123"}"#;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let head = format!(
        "POST /client/pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(&body.as_bytes()[..10]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    // SAFETY: signalling the child this test spawned.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    std::thread::sleep(std::time::Duration::from_millis(1000));
    s.write_all(&body.as_bytes()[10..]).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(15))).unwrap();
    let mut reply = String::new();
    let _ = s.read_to_string(&mut reply);
    let said = || std::fs::read_to_string(log.path()).unwrap_or_default();
    let status_line = reply.lines().next().unwrap_or("").to_string();
    assert!(status_line.contains(" 503 ") && reply.contains("\"unavailable\""), "acted on after the stop began: {reply}\n{}", said());
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said());
    assert!(said().contains("previews stopped"), "the shutdown cleanup ran: {}", said());
}
