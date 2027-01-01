
use assert_cmd::Command;
use darkmux_types::test_isolation::neutralize_state_vars;
use predicates::prelude::*;
use std::collections::BTreeMap;
use std::fs;
use tempfile::TempDir;

#[path = "e2e/fixture_port.rs"]
mod fixture_port;

/// Not an OS ephemeral port: an outgoing connection could take one before the child binds it. Why: #2898.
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
// The only place this file names the darkmux binary: a raw spawn reads the developer's real state. Why: #2184.

fn darkmux_bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_darkmux")
}

/// Fresh per call, and siblings: a nested pair reads as un-isolated to the test-build path guards (#3953).
/// Plain paths, since a `TempDir` returned from here would be dropped before the child runs.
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

/// A dispatch keeps its out-dir and workspace on purpose, so they must land in this process's own tree (#2707).
fn pin_child_tmpdir(cmd: &mut std::process::Command, home: &std::path::Path) {
    let tmp = home.parent().unwrap_or(home).join("tmp");
    fs::create_dir_all(&tmp)
        .unwrap_or_else(|e| panic!("creating the child TMPDIR {}: {e}", tmp.display()));
    cmd.env("TMPDIR", tmp);
}

/// Pins both roots, since some accessors read the home directory directly (#3953). The state variables are
/// removed first: a `Command` applies env calls in order, so a later removal would erase a pin. Why: #2710.
fn darkmux_std_cmd() -> std::process::Command {
    let (home, darkmux_home) = isolated_roots();
    let mut cmd = std::process::Command::new(darkmux_bin_path());
    neutralize_state_vars(&mut cmd);
    pin_child_tmpdir(&mut cmd, &home);
    cmd.env("HOME", home).env("DARKMUX_HOME", darkmux_home);
    // Every spawn resolves `docker` to a refusing shim, so no test reaches the host's Docker. Why: #2923.
    let real_path = std::env::var("PATH").unwrap_or_default();
    cmd.env("PATH", format!("{}:{real_path}", docker_shim_dir().display()));
    // Pinned so no test's outcome depends on the host's default sandbox. Why: #3112.
    cmd.env("DARKMUX_SANDBOX", "docker");
    cmd
}

/// Distinctive, so a failure that came from the shim is recognizable.
const DOCKER_SHIM_EXIT: i32 = 97;

/// Under cargo's per-target temp dir, never the shared temp root. Why: #2707.
fn docker_shim_dir() -> std::path::PathBuf {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-docker-shim");
        fs::create_dir_all(&dir).unwrap();
        let shim = format!(
            "#!/bin/sh\n\
             echo \"tests/cli.rs docker shim: refused \\`docker $*\\`; CLI tests never reach \
             the host's Docker (#2923). Put a fake docker on PATH for this test.\" >&2\n\
             exit {DOCKER_SHIM_EXIT}\n"
        );
        darkmux_types::test_isolation::publish_executable(&dir, "docker", &shim);
        dir
    })
    .clone()
}

/// Why: #2923.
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

/// Why: #2707.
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

/// Why: #2697, #2710.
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

/// A test that needs a specific root overrides it with a later `.env`, which wins.
fn darkmux_cmd() -> Command {
    Command::from_std(darkmux_std_cmd())
}

/// For tests whose commands must share one root: `darkmux_cmd` hands each spawn a fresh one.
fn darkmux_cmd_in_project(dir: &std::path::Path) -> Command {
    let mut cmd = darkmux_cmd();
    cmd.current_dir(dir).env("DARKMUX_HOME", dir.join(".darkmux"));
    cmd
}

/// The behavioral half of the spawn guard below: it runs a command the helper built. Why: #2184.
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

    // Anti-vacuity: the command must really write a roster, under either root (#2450).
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

fn rust_sources_under_tests() -> Vec<std::path::PathBuf> {
    rust_sources_under("tests")
}

/// A text scan over known spellings: it checks that the neutralizer call appears, not that it runs (#2710).
/// It names the file and line; `state_leak_execution_guard.rs` checks the effect. Why: #2717.
#[test]
fn every_darkmux_spawn_in_the_tests_dir_goes_through_an_isolating_helper() {
    // `concat!` keeps these two lines from containing the markers the scan looks for.
    const BEGIN: &str = concat!("DARKMUX-SPAWN-", "HELPERS: BEGIN");
    const END: &str = concat!("DARKMUX-SPAWN-", "HELPERS: END");
    // The last token is a shell script handed the binary: its darkmux grandchild inherits that env. Why: #2710.
    const SPAWN_TOKENS: [&str; 4] = [
        "cargo_bin",
        "CARGO_BIN_EXE_darkmux",
        "darkmux_release_binary",
        ".env(\"DARKMUX_BIN\"",
    ];
    // The call form, so a `use` import does not satisfy it; `concat!`, so this line does not either. Why: #2710.
    const NEUTRALIZER: &str = concat!("neutralize_state_vars", "(");

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = rust_sources_under_tests();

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
    let mut fenced_spawn_blocks = 0usize;

    for path in &files {
        let rel = path.strip_prefix(manifest).unwrap_or(path).display().to_string();
        let src = fs::read_to_string(path).unwrap_or_else(|e| panic!("reading {rel}: {e}"));
        let lines: Vec<&str> = src.lines().collect();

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

fn code_lines_naming(rel: &str, src: &str, tokens: &[&str]) -> Vec<String> {
    src.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim_start().starts_with("//") && tokens.iter().any(|t| l.contains(t)))
        .map(|(i, l)| format!("  {rel}:{}: {}", i + 1, l.trim()))
        .collect()
}

/// Cargo gives these tests no binary, only a lookup of whatever an earlier build left behind. Why: #2513.
/// Not caught: a literal path or a `PATH` lookup. Why: #3628.
#[test]
fn no_test_outside_the_root_tests_dir_resolves_the_darkmux_binary() {
    // `concat!` keeps these lines from tripping the spawn guard above.
    const TOKENS: [&str; 2] = [concat!("cargo", "_bin"), concat!("CARGO_BIN_EXE_", "darkmux")];
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let roots = sources_without_the_darkmux_binary();
    let files: Vec<std::path::PathBuf> = roots.iter().flat_map(|r| rust_sources_under(r)).collect();
    for expected in [
        "src/acp_panel.rs",
        "crates/darkmux-types/src/test_isolation.rs",
        "crates/darkmux-crew/tests/mock_dispatch_proof.rs",
    ] {
        assert!(files.iter().any(|p| p.ends_with(expected)), "the walk over {roots:?} missed {expected}");
    }
    // Positive control: the scan fires on each form it exists to catch.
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

/// Why: #3466, #3574, #3578.
#[test]
fn profile_list_json_reports_each_models_availability() {
    let tmp = TempDir::new().unwrap();
    let calls = tmp.path().join("calls.log");
    let script = |name: &str, body: &str| {
        let path = tmp.path().join(name);
        fs::write(&path, format!("#!/bin/sh\necho \"{name} $*\" >> '{}'\n{body}", calls.display())).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        // A new script's first exec can take seconds on a loaded Mac; run once so only the listing is timed (#3953).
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

/// Why: #3466.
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

/// Why: #3466.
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

#[test]
fn lab_loop_rejects_an_out_of_range_compact_threshold_ratio() {
    darkmux_cmd()
        .args(["lab", "loop", "quick-q", "--compact-threshold-ratio", "5"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--compact-threshold-ratio 5 is out of range"));
}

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

/// Why: #2954.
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

/// Why: #316.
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
        // The model's own 32000 cap binds on every host; the compactor pairing depends on the host, so it is asked for.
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

// Why: #2664.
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

// Why: #1426.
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

/// Why: #1426.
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

/// Why: #1426.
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

/// The retirement tests prove only that the old spelling is gone; this proves the new one landed. Why: #1426.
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
    // Read-only: the review path records corrections. Why: #849.
    for write_verb in ["add", "edit", "remove", "import"] {
        assert!(
            !correction.contains(&format!("  {write_verb} ")),
            "memory correction stays read-only — no `{write_verb}`: {correction}"
        );
    }
}

/// Why: #1465.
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

/// The retirement test proves only that the old spellings are gone; this proves the new ones landed. Why: #1465.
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

/// Why: #1463.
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

/// Why: #1463.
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

/// Why: #1463, #2954.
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

/// Why: #1426.
#[test]
fn mission_run_verb_absent_from_help_but_launch_present() {
    let out = darkmux_cmd()
        .args(["mission", "--help"])
        .output()
        .expect("mission --help runs");
    let help = String::from_utf8_lossy(&out.stdout);
    // Verb tokens sit at a shallow indent; deeper lines are wrapped descriptions.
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

/// `DARKMUX_HOME` is the one relocation of the root, and a file under it still overrides a built-in. Why: #3726.
#[test]
fn a_relocated_root_reads_no_template_from_the_real_home() {
    let (home, root) = isolated_roots();
    let plant = |templates: &std::path::Path, tag: &str| {
        for (dir, text) in [
            ("mission-configs", format!(r#"{{"id":"{tag}","name":"{tag}","schema_version":"1.0","phases":[]}}"#)),
            ("workloads", format!(r#"{{"workload":{{"id":"{tag}","provider":"prompt","prompt":"{tag}"}}}}"#)),
        ] {
            fs::create_dir_all(templates.join(dir)).unwrap();
            fs::write(templates.join(dir).join(format!("{tag}.json")), text).unwrap();
        }
    };
    plant(&home.join(".darkmux/templates/builtin"), "real-home");
    plant(&root.join("templates/builtin"), "relocated");
    let shown = |root: Option<&std::path::Path>, args: &[&str]| {
        let mut cmd = darkmux_std_cmd();
        cmd.env("HOME", &home).env_remove("DARKMUX_HOME").args(args);
        if let Some(root) = root {
            cmd.env("DARKMUX_HOME", root);
        }
        let out = cmd.output().unwrap();
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    for args in [&["mission", "config", "list"][..], &["lab", "workload", "list"]] {
        let moved = shown(Some(&root), args);
        assert!(moved.contains("relocated") && !moved.contains("real-home"), "{args:?}: {moved}");
        let usual = shown(None, args);
        assert!(usual.contains("real-home") && !usual.contains("relocated"), "{args:?}: {usual}");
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

/// Why: #316.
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

/// A synthetic config, so the test does not depend on a shipped config keeping an ignored input. Why: #2310.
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

/// Why: #2310.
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

// Why: #1426.
#[test]
fn retired_top_level_recommendations_verb_is_unknown() {
    let mut cmd = darkmux_cmd();
    cmd.arg("recommendations").assert().failure().stderr(
        predicate::str::contains("unrecognized subcommand")
            .or(predicate::str::contains("unexpected argument")),
    );
}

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

/// Why: #2924.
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

/// In the hub's default topology its own roster address answers nothing locally. Why: #2924.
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

/// Pins the call in `cmd_doctor`, which the pure-function tests cannot see. Why: #2924.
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
        // A passing row prints only under `--verbose`.
        .args(["doctor", "--verbose"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(stdout.contains("roster addresses"), "{stdout}");
    assert!(stdout.contains("`studio` at 127.0.0.1:8765"), "{stdout}");
    assert!(stdout.contains("roster identity"), "{stdout}");
}

/// A flag outranks every other tier, so a wrapper that passed one would override the configured port. Why: #2765.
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

/// The wrapper, run with a stand-in `security` and a stand-in daemon that prints the Redis URL it was given.
#[cfg(unix)]
fn brew_wrapper_given(dir: &std::path::Path, security: &str) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    let daemon = dir.join("darkmux");
    let wrapper = dir.join("wrapper");
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/homebrew/darkmux-serve-wrapped");
    let body = std::fs::read_to_string(source).unwrap();
    let body = ["/opt/homebrew/bin/darkmux", "/usr/local/bin/darkmux"]
        .iter()
        .fold(body, |body, installed| body.replace(installed, &daemon.display().to_string()));
    assert!(!body.contains("=/opt/homebrew") && !body.contains("=/usr/local"), "never the installed darkmux");
    for (path, text) in [
        (&daemon, "#!/bin/sh\nprintf '%s' \"$DARKMUX_REDIS_URL\"\n"),
        (&dir.join("security"), security),
        (&wrapper, body.as_str()),
    ] {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", dir.display(), std::env::var("PATH").unwrap());
    std::process::Command::new("zsh")
        .arg("-f")
        .arg(&wrapper)
        .env("PATH", path)
        .env("USER", "nobody")
        .env_remove("DARKMUX_REDIS_URL")
        .output()
        .unwrap()
}

/// `security`'s answers, as recorded from a throwaway keychain. Why: #4026.
#[cfg(unix)]
#[test]
fn the_brew_wrapper_passes_the_redis_password_as_it_was_stored() {
    if std::process::Command::new("zsh").arg("-fc").arg(":").status().is_err() {
        return;
    }
    let stored = |w: &str, g: &str| {
        format!("#!/bin/sh\ncase \" $* \" in\n*' -w '*) echo '{w}';;\n*) echo 'keychain: \"k\"'; echo 'password: {g}' >&2;;\nesac\n")
    };
    let hex = "42656172657220636166c3a9";
    let tmp = TempDir::new().unwrap();
    for (security, url) in [
        (stored("plain", "\"plain\""), "redis://:plain@127.0.0.1:6379".to_string()),
        (stored(hex, &format!("\"{hex}\"")), format!("redis://:{hex}@127.0.0.1:6379")),
        (stored("636166c3a9", "0x636166C3A9  \"caf\\303\\251\""), "redis://:caf\u{e9}@127.0.0.1:6379".to_string()),
        ("#!/bin/sh\necho 'security: not found' >&2\nexit 44\n".to_string(), String::new()),
    ] {
        let out = brew_wrapper_given(tmp.path(), &security);
        let changed = url.contains('\u{e9}');
        assert_eq!((out.status.code(), String::from_utf8(out.stdout).unwrap()), (Some(0), url), "{security}");
        // An older setup step wrote such a password to redis.conf as the hex that `-w` prints.
        let says = String::from_utf8(out.stderr).unwrap();
        assert_eq!(says.contains("WRONGPASS") && says.contains("requirepass") && says.contains("openssl rand"), changed, "{says}");
        assert!(!says.contains("caf") && !says.contains("636166"), "{says}");
    }
    let broken = brew_wrapper_given(tmp.path(), &stored("610a62", "0x610A62  \"a\\012b\""));
    assert_eq!(broken.status.code(), Some(78), "a line break cannot go in a URL");
    let says = String::from_utf8(broken.stderr).unwrap();
    let store = r#"printf 'add-generic-password -U -a "%s" -s darkmux-redis -w "%s"\n' "$USER" "$PASS" | security -i"#;
    assert!(says.contains(store), "the fix as it is typed: {says}");
}

/// `ps` shows a command line to every process of this user. Why: #3793.
#[test]
fn the_redis_password_steps_put_it_on_no_command_line() {
    for file in ["docs/guide/always-on-hub.html", "packaging/homebrew/darkmux-serve-wrapped"] {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file)).unwrap();
        for line in text.lines().map(|l| l.replace("\\\"", "\"")).filter(|l| l.contains("\"$PASS\"") || l.contains("\"\\$PASS\"")) {
            let (before, _) = line.split_once("$PASS").unwrap();
            assert!(before.contains("printf") || before.contains("REDISCLI_AUTH="), "{file}: {line}");
        }
    }
}

/// Why: #1426.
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

/// Why: #316.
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

/// Why: #316.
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

/// Why: #316.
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

/// Why: #316.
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

/// Why: #2774.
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
    // May be null: this host need not have declared one.
    assert!(json.get("machine_id").is_some(), "{json}");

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

/// Why: #3000.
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

#[test]
fn lab_submit_refuses_early_and_plainly() {
    darkmux_cmd()
        .args(["lab", "submit"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("name the lab runs to share"));
    // A site no one has logged in to, so a maintainer's real token is never read. Why: #3400.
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

/// Needs Docker and a locally built runtime image, so it is ignored by default. Why: #1405.
#[test]
#[ignore]
fn lab_run_quick_q_from_clean_cwd_uses_embedded_workload() {
    let tmp = TempDir::new().unwrap();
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

    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

    let mut cmd = darkmux_cmd_in_project(tmp.path());
    // An empty templates dir, so only the embedded workload can resolve.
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
    assert_eq!(manifest["schema_version"].as_u64(), Some(4));
    assert_eq!(manifest["workload"].as_str(), Some("quick-q"));
    assert_eq!(manifest["provider"].as_str(), Some("prompt"));
    assert_eq!(manifest["profile"].as_str(), Some("deep"));
    assert_eq!(manifest["run_id"].as_str(), Some(run_id.as_str()));
    assert_eq!(manifest["ok"].as_bool(), Some(true));
    // A workload with no source sandbox records an explicit null, never a raw path. Why: #496.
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

/// Why: #1426.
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

/// Why: #2912.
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

/// Why: #2913.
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

/// Why: #2912.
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


#[test]
fn lab_register_creates_registry_entry() {
    let tmp = TempDir::new().unwrap();
    let fixture_dir = tmp.path().join("my-fixture");
    fs::create_dir_all(&fixture_dir).unwrap();
    fs::write(
        fixture_dir.join(".fixture.json"),
        r#"{"name": "demo", "satisfies": "tiny@1.0"}"#,
    )
    .unwrap();
    fs::write(fixture_dir.join("a.txt"), "alpha").unwrap();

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

#[test]
fn lab_fixtures_shows_registered_entries() {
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
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo"))
        .stdout(predicate::str::contains("1 fixture"));
}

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

    assert!(fixture_dir.join(".fixture.json").exists());
    let raw = fs::read_to_string(tmp.path().join(".darkmux/lab-registry.json")).unwrap();
    assert!(!raw.contains("\"demo\""));
}

/// Not `darkmux_cmd_in_project`: pinning the root would hide the cwd-dependent resolution under test. Why: #2613.
#[test]
fn fixture_registered_from_one_cwd_is_visible_from_a_project_local_cwd() {
    let fake_home = TempDir::new().unwrap();
    let plain_dir = TempDir::new().unwrap();
    let project_dir = TempDir::new().unwrap();
    // A project-local root that already exists is what makes the two resolutions differ.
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

    assert!(
        !project_dir.path().join(".darkmux").join("lab-registry.json").exists(),
        "the project-local .darkmux/ must NOT get its own registry — the fixture registry is \
         always home-tier"
    );

    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1 fixture"));

    // Registering from inside the project dir is the only leg that catches a cwd-based registry root. Why: #2613.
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

    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(plain_dir.path())
        .args(["lab", "fixture", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("demo2"))
        .stdout(predicate::str::contains("2 fixtures"));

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

/// Why: #2613.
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

    // Points the root at the project dir, to mimic a registry left there by an older build.
    darkmux_cmd()
        .env("DARKMUX_HOME", &project_darkmux)
        .current_dir(project_dir.path())
        .args(["lab", "fixture", "register", fixture_dir.to_str().unwrap()])
        .assert()
        .success();
    let project_registry = project_darkmux.join("lab-registry.json");
    assert!(project_registry.exists());

    let expected_home_registry = fake_home.path().join(".darkmux").join("lab-registry.json");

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

    darkmux_cmd()
        .env_remove("DARKMUX_HOME")
        .env("HOME", fake_home.path())
        .current_dir(project_dir.path())
        .args(["lab", "doctor"])
        .assert()
        .stdout(predicate::str::contains(project_registry.display().to_string()))
        .stdout(predicate::str::contains("never consulted"));

    let raw = fs::read_to_string(&project_registry).unwrap();
    assert!(raw.contains("\"orphan\""), "orphaned registry content must survive untouched: {raw}");
}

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
    assert!(stdout.contains("`darkmux lab fixture register "), "got: {stdout}");
}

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

    fs::write(fixture_dir.join("source.txt"), "MUTATED").unwrap();

    let output = darkmux_cmd_in_project(tmp.path())
        .args(["lab", "doctor"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "drift should exit non-zero");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("content drift"), "got: {stdout}");
    assert!(
        stdout.contains("`darkmux lab fixture register --force"),
        "expected recovery hint: {stdout}"
    );
}


#[test]
fn lab_register_builtin_demo_tiny_py_succeeds() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();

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

/// Skips run artifacts: a dev machine's leftovers in the in-repo fixture fail the cleanliness check. Why: #613.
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

#[test]
fn lab_doctor_passes_for_builtin_demo_tiny_py() {
    let tmp = TempDir::new().unwrap();
    fs::create_dir_all(tmp.path().join(".darkmux")).unwrap();
    let repo_root = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let fixture_src = format!(
        "{}/templates/builtin/lab-fixtures/demo-tiny-py",
        repo_root
    );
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
        // Docker is the sandbox in effect in every CLI test (#3830).
        .stdout(predicate::str::contains("workloads checked against the docker sandbox"))
        .stdout(predicate::str::contains("2 pass, 0 warn"));
}

/// Every refusal here comes before any container work, so no Docker or model is needed. Why: #1426.
#[test]
fn dispatch_message_source_contract() {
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

/// Why: #2265.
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
                // Absent output: the dispatch never reached the seat classification or Docker.
                .and(predicate::str::contains("claims a LOCAL model seat").not())
                .and(predicate::str::contains("docker").not()),
        );

    darkmux_cmd()
        .env("DARKMUX_FINDINGS_DIR", store.path())
        .args(["dispatch", "coder", "--finding", "not-a-key", "smoke"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("<execution>/<seq>"));
}

/// Why: #2295.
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

    darkmux_cmd()
        .env("DARKMUX_MODS_DIR", store.path())
        .args(["dispatch", "coder", "--mod", "../etc", "smoke"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not a mod key"));
}

/// Proven at the seat classification, which fails without a registry and runs before any Docker work. Why: #2265.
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

/// End to end through the crew-of-one graph, where the keys were once dropped unseen. Why: #2265, #2295.
#[test]
fn dispatch_finding_reaches_the_flow_record_with_the_brief_and_the_keys() {
    let stub = RespondingStubServer::start();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let findings = TempDir::new().unwrap();
    let mods = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, responding_endpoint_profiles_json(stub.port)).unwrap();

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
    // `pr-reviewer` is tool-less, so this takes the hosted `curl` path to the stub: no Docker, no model.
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
    // Exactly once: the step kind resolves the blocks, so the CLI must not append them too. Why: #2295.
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

/// The remote job shape has no field for record refs. Why: #2295.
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

/// Why: #2916.
#[test]
fn dispatch_has_no_machine_flag() {
    darkmux_cmd()
        .args(["dispatch", "coder", "--machine", "studio", "hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("unexpected argument '--machine'"));
}

/// Why: #2916.
#[test]
fn dispatch_refuses_a_malformed_profile_address() {
    darkmux_cmd()
        .args(["dispatch", "coder", "--profile", "host@stu.dio", "hello"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("profile address `host@stu.dio`").and(predicate::str::contains("contains '.'")));
}

/// With no profile registry the seat cannot resolve, which proves the message was routed without a model. Why: #1426.
#[test]
fn dispatch_positional_message_reaches_the_seat_classification() {
    darkmux_cmd()
        .args(["dispatch", "coder", "smoke"])
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("claims a LOCAL model seat but its placement could not be resolved")
                .and(predicate::str::contains("no message given").not())
                .and(predicate::str::contains("docker run").not()),
        );
}

/// Why: #1426.
#[test]
fn dispatch_stdin_message_reaches_the_seat_classification() {
    darkmux_cmd()
        .args(["dispatch", "coder"])
        .write_stdin("smoke from stdin")
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("claims a LOCAL model seat but its placement could not be resolved")
                .and(predicate::str::contains("no message given").not())
                .and(predicate::str::contains("docker run").not()),
        );
}

/// Why: #1426.
#[test]
fn dispatch_empty_stdin_bails_loudly() {
    darkmux_cmd()
        .args(["dispatch", "coder"])
        .write_stdin("") // empty pipe → loud bail, not a blank dispatch
        .assert()
        .failure()
        .stderr(
            predicate::str::contains("stdin was empty")
                .and(predicate::str::contains("no message given").not())
                .and(predicate::str::contains("claims a LOCAL model seat").not())
                .and(predicate::str::contains("docker").not()),
        );
}

/// Only the emptiness check trims; a real message is delivered byte for byte. Why: #1426.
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

/// Why: #1426.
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

/// Why: #3036.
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


/// Lives here because `darkmux-crew`'s own tests cannot spawn this binary. Why: #2604.
/// The fake `lms` reports the model resident, so nothing loads.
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

    // `--skip-preflight` skips only the daemon probe, so the fake must still answer the image check (#2923).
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

/// Why: #3461.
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

/// Why: #3207.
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
    // The argv spans several log lines: the system prompt has newlines.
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

/// The fake run reads stdin to EOF, so a pipe left open hangs and times out. Why: #3207.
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

/// Why: #3207.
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
    // The argv spans several log lines: the system prompt has newlines.
    let run = &log[log.find("run --rm").unwrap_or_else(|| panic!("no `docker run` in {log}"))..];
    assert!(run.contains("--compactor-model darkmux:util-4b "), "{run}");
    for absent in ["--compactor-chat-url", "--compactor-dialect", "--compactor-auth-header-stdin", "--auth-header-stdin"] {
        assert!(!run.contains(absent), "`{absent}` on an LM Studio compactor's argv: {run}");
    }
    let fence = run.find(" -- ").expect("the image fence");
    assert!(!run[..fence].contains(" -i "), "no stdin is kept open when no header rides it: {run}");
    assert!(!tmp.path().join("docker.stdin").exists(), "nothing was piped to the container");
}

/// The fake run exits 0 with empty stdout, which is not an envelope. Why: #3164.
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

/// The `--json` half is the control: the same output does draw the warning there. Why: #3164.
#[test]
fn a_text_mode_dispatch_does_not_warn_that_its_output_is_not_an_envelope() {
    dispatch_through_fakes(&[]).stderr(predicate::str::contains("not an envelope").not());
}

#[test]
fn a_json_dispatch_still_warns_when_its_output_is_not_an_envelope() {
    dispatch_through_fakes(&["--json"]).stderr(predicate::str::contains("not an envelope"));
}


/// Written once per build at a stable path: macOS assesses every new executable on its first exec, slowly
/// enough under load to time out the image check. Why: #3953.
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
        darkmux_types::test_isolation::publish_executable(&dir, name, body);
    }
    dir
}

/// Why: #3953.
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

/// An empty label means the image is present but unlabeled.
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

/// A pull may be attempted on the default path; the fake fails it.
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
    // A darkmux tag with no version label is checked, not treated as a bring-your-own image. Why: #2923.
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
    // Why: #2923.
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
    // `--skip-preflight` skips the daemon probe only, never the image check. Why: #2923.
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
    // Why: #2923.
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
    // The injected binary must come from the image built for this darkmux, not a stale local one. Why: #2923.
    let tmp = TempDir::new().unwrap();
    let version = env!("CARGO_PKG_VERSION");
    let pinned = format!("ghcr.io/kstrat2001/darkmux-runtime:{version}");
    let (fake_bin, log) = fake_docker_for_runtime_image(
        tmp.path(),
        &[("darkmux-runtime:latest", ""), (pinned.as_str(), version)],
    );
    // The fake prints no container id, so extraction stops here; only the source image matters.
    let _ = dispatch_with_fake_docker(tmp.path(), &fake_bin, &["--image", "rust:slim"]);
    let calls = fs::read_to_string(&log).unwrap_or_default();
    // By the id the gate checked, never by a tag (#2923).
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


/// Accepts and never answers. The socket stays open until the peer closes it, so a closed connection
/// proves the `curl` is gone. Why: #2461.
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
                // Bounded by the peer, not here: every caller waits with `recv_timeout`.
                std::thread::spawn(move || {
                    use std::io::Read;
                    let mut buf = [0u8; 8192];
                    loop {
                        match stream.read(&mut buf) {
                            Ok(n) if n > 0 => continue,
                            // EINTR is a signal to this process, not a peer close, and a bare `read` does not retry it.
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            _ => break,
                        }
                    }
                    let _ = closed_tx.send(());
                    // `stream` drops only here, after the real peer close.
                });
            }
        });
        Self { port, accepted_rx, closed_rx }
    }

    fn wait_for_a_connection(&self, timeout: std::time::Duration) -> bool {
        self.accepted_rx.recv_timeout(timeout).is_ok()
    }

    fn wait_for_a_connection_to_close(&self, timeout: std::time::Duration) -> bool {
        self.closed_rx.recv_timeout(timeout).is_ok()
    }
}

struct RespondingStubServer {
    port: u16,
}

impl RespondingStubServer {
    fn start() -> Self {
        Self::start_with(|_| "ack".to_string())
    }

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

/// Answers an `Expect: 100-continue`, so `curl` sends a large body at once.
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

/// The only model is the utility binding the radio routing seat runs on. Why: #2914.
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

/// Polls because the process table clears asynchronously after a SIGKILL. Scoped to `pid` so a sibling
/// test's live `curl` is not counted as a survivor. Why: #2976.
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

/// The only test that drives `acp::run()`'s own signal wiring. Why: #2476.
/// Retries with a longer wait: nothing outside the process says the listener is installed (#3953).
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
        // Held open: EOF on stdin is a normal exit, which would race the SIGTERM.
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

        // No exit code means the listener was not installed yet, so retry. Any other code is a real failure.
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

/// `darkmux acp` as an editor drives it, over its own home and flow directory. Why: #3794.
struct EditorHost {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<serde_json::Value>,
    home: tempfile::TempDir,
}

impl EditorHost {
    fn start(configs: &[serde_json::Value], profiles: &str) -> Self {
        Self::start_with(configs, profiles, &[])
    }

    fn start_with(configs: &[serde_json::Value], profiles: &str, env: &[(&str, &str)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        for config in configs {
            std::fs::write(dir.join(format!("{}.json", config["id"].as_str().unwrap())), config.to_string()).unwrap();
        }
        std::fs::write(home.path().join("profiles.json"), profiles).unwrap();
        let mut child = darkmux_std_cmd()
            .arg("acp")
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", home.path().join("flows"))
            .envs(env.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        let stdin = child.stdin.take();
        Self { child, stdin, lines, home }
    }

    fn send(&mut self, id: u32, method: &str, params: serde_json::Value) {
        use std::io::Write;
        let request = serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
    }

    fn next_where(&self, what: &str, wanted: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        loop {
            let line = self.lines.recv_timeout(std::time::Duration::from_secs(60)).unwrap_or_else(|e| panic!("{what}: {e}"));
            if wanted(&line) {
                return line;
            }
        }
    }

    fn prompt(&mut self, text: &str) {
        self.send(1, "initialize", serde_json::json!({ "protocolVersion": 1, "clientCapabilities": {} }));
        self.next_where("initialize", |l| l["id"] == 1);
        self.prompt_in_a_new_thread(2, text);
    }

    /// Uses the request ids `id` and the next one.
    fn prompt_in_a_new_thread(&mut self, id: u32, text: &str) {
        self.send(id, "session/new", serde_json::json!({ "cwd": self.home.path(), "mcpServers": [] }));
        let session = self.next_where("session/new", |l| l["id"] == id)["result"]["sessionId"].clone();
        self.send(id + 1, "session/prompt", serde_json::json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] }));
    }

    fn records(&self) -> Vec<serde_json::Value> {
        flow_records_in(&self.home.path().join("flows"))
    }

    fn wait_for_record(&self, action: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while !self.records().iter().any(|r| r["action"] == action) {
            assert!(std::time::Instant::now() < deadline, "no {action}: {:?}", self.records());
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    /// The exit code, how long the stop took, and the records left behind.
    fn stop(mut self) -> (Option<i32>, std::time::Duration, Vec<serde_json::Value>) {
        let asked = std::time::Instant::now();
        signal_to(&self.child, libc::SIGTERM);
        let code = self.child.wait().unwrap().code();
        (code, asked.elapsed(), self.records())
    }
}

impl Drop for EditorHost {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn panel_config(step: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": "panel-wait", "name": "Panel wait",
        "phases": [{ "id": "p", "tasks": [{ "id": "t", "steps": [step] }] }],
    })
}

/// Why: #3794.
#[test]
fn stopping_the_editors_agent_ends_its_panel_run_as_stopped() {
    let step = serde_json::json!({ "id": "s", "kind": "procedural.shell", "config": { "command": "sleep 60" } });
    let mut host = EditorHost::start(&[panel_config(step)], "{\"profiles\":{}}");
    host.prompt("/mission launch panel-wait");
    host.wait_for_record("step.start");
    let (code, took, records) = host.stop();
    assert_eq!(code, Some(143));
    assert_eq!(stops_named(&records, "run.error"), ["interrupted"], "{records:?}");
    assert_eq!(stops_named(&records, "step.error").len(), 1, "{records:?}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// Why: #3794.
#[test]
fn stopping_the_editors_agent_ends_a_panel_run_that_waits_for_sign_off() {
    let gated = serde_json::json!({ "id": "s", "kind": "procedural.shell", "gate": "operator", "config": { "command": "true" } });
    let mut host = EditorHost::start(&[panel_config(gated)], "{\"profiles\":{}}");
    host.prompt("/mission launch panel-wait");
    host.next_where("the sign-off request", |l| l["method"] == "session/request_permission");
    let (code, took, records) = host.stop();
    assert_eq!(code, Some(143));
    assert_eq!(stops_named(&records, "run.error"), ["interrupted"], "{records:?}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// Why: #3794.
#[test]
fn an_agent_whose_editor_is_gone_still_ends_its_panel_run_on_a_signal() {
    let step = serde_json::json!({ "id": "s", "kind": "procedural.shell", "config": { "command": "sleep 60" } });
    let mut host = EditorHost::start(&[panel_config(step)], "{\"profiles\":{}}");
    host.prompt("/mission launch panel-wait");
    host.wait_for_record("step.start");
    drop(host.stdin.take());
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert!(host.child.try_wait().unwrap().is_none(), "a run the editor left goes on");
    let (code, took, records) = host.stop();
    assert_eq!(code, Some(143));
    assert_eq!(stops_named(&records, "run.error"), ["interrupted"], "{records:?}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

/// Nobody is left to read the reply, and a hosted call goes on costing. Why: #3794.
fn assert_radios_call_ends_with_its_editor(configs: &[serde_json::Value], terminal: &str) {
    let stub = HangingStubServer::start();
    let mut profiles: serde_json::Value = serde_json::from_str(&hanging_endpoint_profiles_json(stub.port)).unwrap();
    profiles["internal"]["utility"] = serde_json::json!({ "id": "stub-util", "n_ctx": 8000, "endpoint": "hang" });
    let mut host = EditorHost::start(configs, &profiles.to_string());
    host.prompt("how do I launch a mission?");
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(60)));
    drop(host.stdin.take());
    let soon = std::time::Duration::from_secs(10);
    assert!(stub.wait_for_a_connection_to_close(soon), "the call outlived its editor");
    let deadline = std::time::Instant::now() + soon;
    let ended = loop {
        match host.child.try_wait().unwrap() {
            Some(ended) => break ended,
            None => assert!(std::time::Instant::now() < deadline, "the agent outlived its editor"),
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(ended.code(), Some(0));
    let records = host.records();
    assert_eq!(records.iter().filter(|r| r["action"] == terminal).count(), 1, "{records:?}");
    assert!(!stub.wait_for_a_connection(std::time::Duration::ZERO), "no other call was made");
}

#[test]
fn an_agent_whose_editor_is_gone_ends_radios_answer_at_once() {
    let stale = serde_json::json!({ "id": "stale", "name": "Stale", "no_such_key": true, "phases": [] });
    assert_radios_call_ends_with_its_editor(&[stale], "dispatch.error");
}

#[test]
fn an_agent_whose_editor_is_gone_ends_radios_routing_call_at_once() {
    assert_radios_call_ends_with_its_editor(&[], "utility.error");
}

/// Why: #3794.
#[test]
fn a_panel_run_the_editor_left_does_not_keep_radios_answer() {
    let stub = HangingStubServer::start();
    let stale = serde_json::json!({ "id": "stale", "name": "Stale", "no_such_key": true, "phases": [] });
    let step = serde_json::json!({ "id": "s", "kind": "procedural.shell", "config": { "command": "sleep 60" } });
    let mut host = EditorHost::start(&[panel_config(step)], &hanging_endpoint_profiles_json(stub.port));
    host.prompt("/mission launch panel-wait");
    host.wait_for_record("step.start");
    fs::write(host.home.path().join("mission-configs/stale.json"), stale.to_string()).unwrap();
    host.prompt_in_a_new_thread(4, "how do I launch a mission?");
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(60)));
    drop(host.stdin.take());
    assert!(stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(10)), "the call outlived its editor");
    assert!(host.child.try_wait().unwrap().is_none(), "the panel run goes on");
    assert_eq!(host.stop().0, Some(143));
}

/// A config that no longer loads sends the text to the answering seat with no routing call. Why: #3794.
#[test]
fn stopping_the_editors_agent_ends_radios_answer_as_stopped() {
    let stub = HangingStubServer::start();
    let stale = serde_json::json!({ "id": "stale", "name": "Stale", "no_such_key": true, "phases": [] });
    let mut host = EditorHost::start(&[stale], &hanging_endpoint_profiles_json(stub.port));
    host.prompt("how do I launch a mission?");
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(60)));
    let (code, took, records) = host.stop();
    assert_eq!(code, Some(143));
    let actions: Vec<_> = records.iter().map(|r| &r["action"]).collect();
    assert_eq!(stops_named(&records, "dispatch.error"), ["interrupted"], "{actions:?}");
    assert!(took < std::time::Duration::from_secs(5), "{took:?}");
}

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

/// The only test that drives `run()`'s own reap on SIGTERM. Why: #2476.
/// It covers the hosted `curl` child only, not the container path.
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
        // Must outlast the hang bound: a `curl` that times out on its own also closes its connection (#2976).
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

/// `nofile` pins the soft and hard open-file limits. `None` without a non-loopback address. Why: #2916.
struct FleetDaemon {
    child: DirectChildGuard,
    serve_port: u16,
    fleet_addr: std::net::SocketAddr,
}

/// A hang guard, not the claim: every wait polls and returns the moment its condition holds. Why: #2976.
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
    // A new executable's first exec can take tens of seconds on a loaded Mac; spend it here (#3953).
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
    wait_for_serve_health(serve_port, FLEET_TEST_HANG_BOUND);
    let fleet_addr = std::net::SocketAddr::new(lan_ip, fleet_port);
    let deadline = std::time::Instant::now() + FLEET_TEST_HANG_BOUND;
    while std::net::TcpStream::connect_timeout(&fleet_addr, std::time::Duration::from_millis(200)).is_err() {
        assert!(std::time::Instant::now() < deadline, "the fleet listener never came up on {fleet_addr}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    Some(FleetDaemon { child, serve_port, fleet_addr })
}

/// 256 is launchd's default soft limit. Why: #2916.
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
    wait_for_serve_health(port, FLEET_TEST_HANG_BOUND);
    let body = ureq::get(&format!("http://127.0.0.1:{port}/health")).call().unwrap().into_string().unwrap();
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let soft = v["open_file_limit"].as_u64().expect("the daemon reports its open-file limit to loopback");
    assert!(soft >= 1024, "the daemon's soft open-file limit stayed at {soft}");
}

/// Why: #3007.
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
        // The `fleet token` row prints only on a machine that takes or sends fleet work.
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

/// 256 is launchd's default limit, pinned soft and hard so the daemon cannot raise it. Why: #2916.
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
    // An ordering, not a timeout: the viewer answers, and only then is the flood confirmed still open (#2976).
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

/// Holds the original `Child`, so its pid cannot be recycled before the kill, unlike `KillOnDrop`'s.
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


/// Why: #2131.
#[test]
fn mission_launch_generic_sigterm_mid_dispatch_finalizes_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // `pr-reviewer` is tool-less, so its dispatch is a host `curl`: no Docker, no image.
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
        mission_json["status"], "aborted",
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

    // The status is decided once, where the run ends, and every view reads the same word. Why: #3158.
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

    // Step and task nodes read the run's decided word too. Why: #3158.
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

struct AbortableLaunch {
    home: TempDir,
    flows: TempDir,
    repo: TempDir,
    child: std::process::Child,
    mission_id: String,
}

impl Drop for AbortableLaunch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl AbortableLaunch {
    fn start(phases: serde_json::Value) -> Self {
        Self::start_with(phases, |_, _| {})
    }

    fn start_with(phases: serde_json::Value, set: impl FnOnce(&mut std::process::Command, &std::path::Path)) -> Self {
        let launch = Self::launching(phases, set);
        launch.wait_for("a step to start", |l| !l.ran().is_empty());
        launch.minted()
    }

    fn launching(phases: serde_json::Value, set: impl FnOnce(&mut std::process::Command, &std::path::Path)) -> Self {
        let (home, flows, repo) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
        let git = std::process::Command::new("git").args(["init", "-q"]).current_dir(repo.path()).status().unwrap();
        assert!(git.success());
        let configs = home.path().join("mission-configs");
        fs::create_dir_all(&configs).unwrap();
        let config = serde_json::json!({
            "id": "abort-test", "name": "Abort Test", "schema_version": "2.3", "phases": phases,
        });
        fs::write(configs.join("abort-test.json"), config.to_string()).unwrap();
        Self::spawn(home, flows, repo, &["mission", "launch", "abort-test"], set)
    }

    fn spawn(
        home: TempDir,
        flows: TempDir,
        repo: TempDir,
        args: &[&str],
        set: impl FnOnce(&mut std::process::Command, &std::path::Path),
    ) -> Self {
        let mut command = darkmux_std_cmd();
        command
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", flows.path())
            .env("ABORT_TEST_RAN", home.path().join("ran"))
            .args(args)
            .current_dir(repo.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        set(&mut command, home.path());
        let child = command.spawn().unwrap_or_else(|e| panic!("spawning darkmux {args:?}: {e}"));
        Self { home, flows, repo, child, mission_id: String::new() }
    }

    fn minted(mut self) -> Self {
        self.mission_id = one_mission_dir(&self.home).file_name().unwrap().to_string_lossy().to_string();
        self
    }

    fn wait_for(&self, what: &str, mut is_so: impl FnMut(&Self) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !is_so(self) {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn ran(&self) -> Vec<String> {
        let text = fs::read_to_string(self.home.path().join("ran")).unwrap_or_default();
        text.lines().map(str::to_string).collect()
    }

    fn cli(&self, args: &[&str]) -> String {
        let out = darkmux_cmd()
            .args(args)
            .env("DARKMUX_HOME", self.home.path())
            .env("DARKMUX_FLOWS_DIR", self.flows.path())
            .current_dir(self.repo.path())
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "{args:?} failed: {said}");
        said
    }

    fn exit_code(&mut self) -> Option<i32> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code();
            }
            assert!(std::time::Instant::now() < deadline, "the launch did not end");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    fn json(&self, path: &str) -> serde_json::Value {
        let path = one_mission_dir(&self.home).join(path);
        serde_json::from_str(&fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))).unwrap()
    }

    fn phase_id(&self, phase: &str) -> String {
        format!("{}-{phase}", self.mission_id)
    }

    fn phase_status(&self, phase: &str) -> serde_json::Value {
        self.json(&format!("phases/{}-{phase}.json", self.mission_id))["status"].clone()
    }

    fn step(&self, phase: &str, step: &str) -> (String, Option<String>) {
        let s = self.json(&format!("steps/{}-{phase}/{step}.json", self.mission_id));
        (s["status"].as_str().unwrap().to_string(), s["stop_reason"].as_str().map(str::to_string))
    }

    fn handles_of(&self, action: &str) -> Vec<String> {
        let mut handles: Vec<String> = flow_actions(&self.flows)
            .iter()
            .filter(|r| r["action"] == action)
            .map(|r| r["handle"].as_str().unwrap().to_string())
            .collect();
        handles.sort();
        handles
    }
}

fn shell_task(id: &str, depends_on: &[&str], then: &str) -> serde_json::Value {
    let command = format!("echo {id} >> \"$ABORT_TEST_RAN\"; {then}");
    serde_json::json!({
        "id": id, "depends_on": depends_on,
        "steps": [{ "id": format!("{id}-step"), "kind": "procedural.shell", "config": { "command": command } }],
    })
}

fn summary_task(after: &str) -> serde_json::Value {
    serde_json::json!({
        "id": "summary", "depends_on": [after], "run_on": ["complete", "error"],
        "steps": [{ "id": "summary-step", "kind": "dispatch.summary", "config": {} }],
    })
}

fn stopped(by: &str) -> (String, Option<String>) {
    ("abandoned".to_string(), Some(by.to_string()))
}

#[test]
fn aborting_a_mission_stops_its_launch_and_every_record_says_so() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "sleep 60"), shell_task("b", &["a"], "true"), summary_task("a")] },
        { "id": "two", "tasks": [shell_task("c", &[], "true")] },
    ]));

    let said = launch.cli(&["mission", "abort", &launch.mission_id.clone()]);
    assert_eq!(launch.exit_code(), Some(130), "an aborted launch exits as an interrupted one does: {said}");

    assert_eq!(launch.ran(), ["a"], "no later step started: {said}");
    assert_eq!(launch.json("mission.json")["status"], "aborted");
    assert_eq!((launch.phase_status("one"), launch.phase_status("two")), ("abandoned".into(), "abandoned".into()));
    for (phase, step) in [("one", "a-step"), ("one", "b-step"), ("two", "c-step")] {
        assert_eq!(launch.step(phase, step), stopped("darkmux mission abort"), "{step}");
    }
    assert_eq!(launch.step("one", "summary-step").0, "complete", "the record-only step still ran, as after Ctrl-C");
    let envelope = launch.json("envelope.json");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &"darkmux mission abort".into()), "{envelope}");
    for phase in envelope["phases"].as_array().unwrap() {
        assert_eq!(phase["outcome"], "abandoned", "{envelope}");
    }
    assert!(!envelope["reason"].as_str().unwrap().contains("signal"), "{envelope}");

    assert_eq!(launch.handles_of("step.start"), ["a-step", "summary-step"]);
    let records = flow_actions(&launch.flows);
    assert_eq!(stops_named(&records, "run.error"), [serde_json::json!("darkmux mission abort")]);
    assert_eq!(stops_named(&records, "step.error"), [serde_json::json!("darkmux mission abort")]);
    assert!(launch.handles_of("run.complete").is_empty() && launch.handles_of("mission.close").is_empty());
    assert_eq!(launch.handles_of("mission.abort"), [launch.mission_id.clone()]);
    let row = run_list_row(&launch.home, &launch.flows, &launch.mission_id);
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&"abandoned".into(), &"aborted".into()), "{row}");
}

/// The operator's side of a terminal that a launch runs in. It is read all along: a program that exits first waits
/// for its output to be taken.
struct Terminal {
    keys: fs::File,
    shown: std::sync::Arc<std::sync::Mutex<String>>,
}

impl Terminal {
    /// Makes `command`'s session and controlling terminal one of its own, so a typed Ctrl-C signals it. `by_name`
    /// opens its stdin as `</dev/tty` does.
    fn around(command: &mut std::process::Command, by_name: bool) -> Self {
        use std::os::unix::process::CommandExt;
        let (ours, theirs) = open_pty();
        command.stdin(theirs.try_clone().unwrap()).stdout(theirs.try_clone().unwrap());
        // SAFETY: async-signal-safe calls only.
        unsafe {
            command.pre_exec(move || {
                libc::setsid();
                let mut made = libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                if made == 0 && by_name {
                    made = libc::dup2(libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR), 0);
                }
                match made {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        let shown = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let (mut screen, seen) = (ours.try_clone().unwrap(), shown.clone());
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = screen.read(&mut buf) {
                seen.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Self { keys: ours, shown }
    }

    fn type_in(&mut self, keys: &str) {
        use std::io::Write;
        self.keys.write_all(keys.as_bytes()).unwrap();
    }

    fn wait_for(&self, text: &str) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !self.shown.lock().unwrap().contains(text) {
            assert!(std::time::Instant::now() < deadline, "`{text}` never appeared:\n{}", self.shown.lock().unwrap());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}

/// A launch whose first step waits at the sign-off prompt, and one phase after it.
fn launch_at_the_sign_off_prompt() -> (AbortableLaunch, Terminal) {
    launch_at_the_sign_off_prompt_with(&[])
}

fn launch_at_the_sign_off_prompt_with(env: &[(&str, &str)]) -> (AbortableLaunch, Terminal) {
    launch_at_the_sign_off_prompt_on(false, env)
}

fn launch_at_the_sign_off_prompt_on(by_name: bool, env: &[(&str, &str)]) -> (AbortableLaunch, Terminal) {
    let mut gated = shell_task("a", &[], "true");
    gated["steps"][0]["gate"] = "operator".into();
    let phases = serde_json::json!([
        { "id": "one", "tasks": [gated, shell_task("b", &["a"], "true")] },
        { "id": "two", "tasks": [shell_task("c", &[], "true")] },
    ]);
    let mut terminal = None;
    let launch = AbortableLaunch::launching(phases, |command, _| {
        terminal = Some(Terminal::around(command.envs(env.iter().copied()), by_name));
    });
    let terminal = terminal.unwrap();
    terminal.wait_for("Approve? [y/N]");
    (launch.minted(), terminal)
}

/// As the same stop ends a step that is running.
fn assert_ended_at_the_prompt_by(launch: &mut AbortableLaunch, exit: i32, stop: &str) {
    assert_eq!(launch.exit_code(), Some(exit), "{stop}");
    assert!(launch.ran().is_empty(), "nothing was approved: {:?}", launch.ran());
    assert_eq!(launch.json("mission.json")["status"], "aborted", "{stop}");
    assert_eq!(launch.handles_of("mission.abort"), std::slice::from_ref(&launch.mission_id), "{stop}: one terminal record");
    assert!(launch.handles_of("mission.close").is_empty(), "{stop}");
    assert_eq!((launch.phase_status("one"), launch.phase_status("two")), ("abandoned".into(), "abandoned".into()));
    assert_eq!(launch.step("one", "a-step"), stopped(stop));
    let envelope = launch.json("envelope.json");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &stop.into()), "{envelope}");
    assert_eq!(stops_named(&flow_actions(&launch.flows), "run.error"), [serde_json::json!(stop)]);
    let row = run_list_row(&launch.home, &launch.flows, &launch.mission_id);
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&"abandoned".into(), &"aborted".into()), "{row}");
}

#[test]
fn one_ctrl_c_at_the_sign_off_prompt_stops_the_mission_and_records_it() {
    let (mut launch, mut terminal) = launch_at_the_sign_off_prompt();
    terminal.type_in("\u{3}");
    assert_ended_at_the_prompt_by(&mut launch, 130, "SIGINT");
}

fn outcomes_of(envelope: &serde_json::Value) -> Vec<&str> {
    envelope["phases"].as_array().unwrap().iter().map(|p| p["outcome"].as_str().unwrap()).collect()
}

/// Why: #4045.
#[test]
fn ctrl_c_abandons_the_phase_it_stopped_and_keeps_the_ones_that_had_completed() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "true")] },
        { "id": "two", "tasks": [shell_task("b", &[], "true"), shell_task("c", &["b"], "sleep 60")] },
        { "id": "three", "tasks": [shell_task("d", &[], "true")] },
    ]));
    launch.wait_for("the held step", |l| l.ran().len() == 3);
    // SAFETY: the launch this test started, still its unreaped child.
    assert_eq!(unsafe { libc::kill(launch.child.id() as i32, libc::SIGINT) }, 0);
    assert_eq!(launch.exit_code(), Some(130));

    assert_eq!(launch.json("mission.json")["status"], "aborted");
    let phases = ["one", "two", "three"].map(|p| launch.phase_status(p));
    assert_eq!(phases, ["complete", "abandoned", "abandoned"].map(serde_json::Value::from));
    let envelope = launch.json("envelope.json");
    assert_eq!(outcomes_of(&envelope), ["complete", "abandoned", "abandoned"], "{envelope}");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &"SIGINT".into()), "{envelope}");
    assert_eq!(envelope["phases"][1]["reason"], "stopped by the operator (SIGINT)", "{envelope}");
    assert_eq!((launch.handles_of("mission.abort").len(), launch.handles_of("mission.close").len()), (1, 0));

    let board = launch.cli(&["mission", "status"]);
    assert!(board.contains("ABORTED (1)") && !board.contains("FINALIZED"), "{board}");
    assert!(!board.contains("degraded"), "{board}");
}

/// Why: #4045.
#[test]
fn an_abort_that_overlaps_a_signal_ends_every_open_phase_without_a_warning() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "sleep 60")] },
        { "id": "two", "tasks": [shell_task("b", &[], "true")] },
    ]));
    launch.wait_for("the held step", |l| l.ran().len() == 1);
    // Held, so it meets both at once, and may name either.
    signal_to(&launch.child, libc::SIGSTOP);
    std::thread::scope(|s| {
        let abort = s.spawn(|| launch.cli(&["mission", "abort", &launch.mission_id]));
        launch.wait_for("the abort", |l| l.json("mission.json")["status"] == "aborted");
        signal_to(&launch.child, libc::SIGINT);
        signal_to(&launch.child, libc::SIGCONT);
        let said = abort.join().unwrap();
        assert!(!said.contains("failed") && said.contains("→ Abandoned"), "{said}");
    });
    assert_eq!(launch.exit_code(), Some(130));
    assert_eq!(["one", "two"].map(|p| launch.phase_status(p)), ["abandoned", "abandoned"].map(serde_json::Value::from));
    assert_eq!((launch.handles_of("mission.abort").len(), launch.handles_of("mission.close").len()), (1, 0));
}

/// The abort read the phases as open, and the signal ended them before the abort was recorded. Why: #4045.
#[test]
fn an_abort_that_lost_to_a_signal_says_the_phases_had_ended() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "sleep 60")] },
        { "id": "two", "tasks": [shell_task("b", &[], "true")] },
    ]));
    let held = launch.home.path().to_path_buf();
    let mut abort = darkmux_std_cmd();
    abort.args(["mission", "abort", &launch.mission_id]).current_dir(launch.repo.path());
    abort.env("DARKMUX_HOME", &held).env("DARKMUX_FLOWS_DIR", launch.flows.path());
    hold_its_git(&mut abort, &held);
    let abort = piped(abort);
    launch.wait_for("the abort to read the phases", |_| held.join("asked").exists());
    signal_to(&launch.child, libc::SIGINT);
    assert_eq!(launch.exit_code(), Some(130));
    fs::write(held.join("go-on"), "").unwrap();
    let (_, said) = ended_saying(abort);
    assert_eq!(said.matches("not by this command").count(), 2, "{said}");
    assert!(!said.contains("failed"), "{said}");
    assert_eq!((launch.handles_of("mission.abort").len(), launch.handles_of("mission.close").len()), (1, 0));
}

/// The next phase starts, and closes this one, only once its first step is approved. Why: #4045.
#[test]
fn ctrl_c_at_the_sign_off_prompt_of_a_later_phase_keeps_the_phase_that_had_completed() {
    let mut gated = shell_task("b", &[], "true");
    gated["steps"][0]["gate"] = "operator".into();
    let phases = serde_json::json!([{ "id": "one", "tasks": [shell_task("a", &[], "true")] }, { "id": "two", "tasks": [gated] }]);
    let mut terminal = None;
    let launch = AbortableLaunch::launching(phases, |command, _| terminal = Some(Terminal::around(command, false)));
    let mut terminal = terminal.unwrap();
    terminal.wait_for("Approve? [y/N]");
    let mut launch = launch.minted();
    terminal.type_in("\u{3}");
    assert_eq!((launch.exit_code(), launch.ran()), (Some(130), vec!["a".to_string()]));
    assert_eq!(launch.json("mission.json")["status"], "aborted");
    assert_eq!((launch.phase_status("one"), launch.phase_status("two")), ("complete".into(), "abandoned".into()));
}

#[test]
fn a_kill_at_the_sign_off_prompt_stops_the_mission_and_records_it() {
    for (signal, exit, stop) in [(libc::SIGTERM, 143, "SIGTERM"), (libc::SIGHUP, 129, "SIGHUP")] {
        let (mut launch, _terminal) = launch_at_the_sign_off_prompt();
        // SAFETY: the launch this test started, still its unreaped child.
        assert_eq!(unsafe { libc::kill(launch.child.id() as i32, signal) }, 0);
        assert_ended_at_the_prompt_by(&mut launch, exit, stop);
    }
}

#[test]
fn aborting_a_mission_that_waits_for_sign_off_needs_no_answer() {
    let (mut launch, _terminal) = launch_at_the_sign_off_prompt();
    launch.cli(&["mission", "abort", &launch.mission_id.clone()]);
    assert_ended_at_the_prompt_by(&mut launch, 130, "darkmux mission abort");
}

#[test]
fn aborting_the_phase_that_waits_for_sign_off_needs_no_answer() {
    let (mut launch, _terminal) = launch_at_the_sign_off_prompt();
    let phase = format!("{}-one", launch.mission_id);
    launch.cli(&["mission", "abort", &launch.mission_id.clone(), "--phase", &phase]);
    assert_eq!(launch.exit_code(), Some(0));
    assert_eq!(launch.ran(), ["c"], "only the phase that was aborted stopped");
    assert_eq!(launch.step("one", "a-step"), stopped("darkmux mission abort --phase"));
}

/// The CPU time a process has used, in seconds, from `ps`'s `[[hh:]mm:]ss[.cc]`.
fn cpu_seconds(pid: u32) -> f64 {
    let out = std::process::Command::new("ps").args(["-o", "time=", "-p", &pid.to_string()]).output().unwrap();
    let time = String::from_utf8(out.stdout).unwrap();
    time.trim().split(':').fold(0.0, |total, part| total * 60.0 + part.parse::<f64>().unwrap_or_else(|_| panic!("{time:?}")))
}

/// `</dev/tty` is how a git hook gets a terminal. Why: #4037.
#[test]
fn the_sign_off_prompt_works_on_dev_tty_and_rests_while_it_waits() {
    for (keys, exit, ran) in [("y\n", 0, &["a", "b", "c"][..]), ("\u{3}", 130, &[])] {
        let (mut launch, mut terminal) = launch_at_the_sign_off_prompt_on(true, &[]);
        let before = cpu_seconds(launch.child.id());
        std::thread::sleep(std::time::Duration::from_secs(3));
        let used = cpu_seconds(launch.child.id()) - before;
        assert!(used < 1.0, "waiting used {used}s of CPU in 3s");
        terminal.type_in(keys);
        assert_eq!((launch.exit_code(), launch.ran()), (Some(exit), ran.iter().map(|s| s.to_string()).collect()), "{keys:?}");
    }
}

#[test]
fn an_answer_at_the_sign_off_prompt_is_still_read_from_the_terminal() {
    // `y` then Ctrl-D sends the letter without ending the line.
    for (keys, ran) in [("y\n", &["a", "b", "c"][..]), ("y\u{4}\n", &["a", "b", "c"]), ("n\n", &["c"]), ("\u{4}", &["c"])] {
        let (mut launch, mut terminal) = launch_at_the_sign_off_prompt();
        terminal.type_in(keys);
        assert_eq!(launch.exit_code(), Some(0), "{keys:?}");
        assert_eq!(launch.ran(), ran, "{keys:?}");
    }
}

/// A repository of the test's own: no hooks, identity or signing of this machine's.
fn plain_git(dir: &std::path::Path, args: &[&str]) {
    let out = plain_git_output(dir, args);
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn plain_git_output(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_DIR")
        .env_remove("GIT_INDEX_FILE")
        .envs([("GIT_CONFIG_GLOBAL", "/dev/null"), ("GIT_CONFIG_NOSYSTEM", "1")])
        .envs([("GIT_AUTHOR_NAME", "t"), ("GIT_AUTHOR_EMAIL", "t@example.com")])
        .envs([("GIT_COMMITTER_NAME", "t"), ("GIT_COMMITTER_EMAIL", "t@example.com")])
        .output()
        .unwrap()
}

/// The shell lines of a hook that launches the mission `hook`, with the tests' own darkmux dirs.
fn hook_launch(home: &std::path::Path, flows: &std::path::Path) -> String {
    let mut launch = darkmux_std_cmd();
    launch.env("DARKMUX_HOME", home).env("DARKMUX_FLOWS_DIR", flows);
    let exports: String = launch
        .get_envs()
        .filter_map(|(k, v)| Some(format!("export {}='{}'\n", k.to_str()?, v?.to_str()?)))
        .collect();
    format!("{exports}exec '{}' mission launch hook </dev/null\n", launch.get_program().to_str().unwrap())
}

fn write_hook(hook: &std::path::Path, first: &str, launch: &str) {
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    fs::write(hook, format!("#!/bin/sh\n{first}\n{launch}")).unwrap();
    fs::set_permissions(hook, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

/// Why: #3457.
#[test]
fn a_pre_commit_check_sees_the_commit_wherever_its_hook_has_moved_to() {
    let (home, flows, root) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let root = root.path().canonicalize().unwrap();
    let [user, other, outside, shared, shared_repo] = ["user", "other", "outside", "shared", "shared-repo"].map(|d| root.join(d));
    for repo in [&user, &other, &shared_repo] {
        fs::create_dir_all(repo).unwrap();
        plain_git(repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("a"), "one\n").unwrap();
        plain_git(repo, &["add", "."]);
        plain_git(repo, &["commit", "-qm", "one"]);
    }
    fs::create_dir_all(&outside).unwrap();
    let configs = home.path().join("mission-configs");
    fs::create_dir_all(&configs).unwrap();
    let seen = home.path().join("other-sees");
    let steps = [
        ("user", &user, "! git diff --cached | grep -q SECRET".to_string()),
        ("other", &other, format!("echo $(git diff --cached --name-only) > '{}'", seen.display())),
    ].map(|(id, cwd, command)| serde_json::json!({ "id": id, "kind": "procedural.shell", "config": { "command": command, "cwd": cwd } }));
    let phases = serde_json::json!([{ "id": "p", "tasks": [{ "id": "t", "steps": steps }] }]);
    let config = serde_json::json!({ "id": "hook", "name": "Hook", "schema_version": "4.1", "phases": phases });
    fs::write(configs.join("hook.json"), config.to_string()).unwrap();
    let launch = hook_launch(home.path(), flows.path());
    let cd_to_itself = "cd \"$(dirname \"$0\")\"".to_string();

    for (hooks, first) in [
        (user.join(".git/hooks"), String::new()),
        (user.join(".git/hooks"), cd_to_itself.clone()),
        (user.join(".git/hooks"), format!("cd '{}'", outside.display())),
        (shared, cd_to_itself.clone()),
        (shared_repo, cd_to_itself),
    ] {
        write_hook(&hooks.join("pre-commit"), &first, &launch);
        plain_git(&user, &["config", "core.hooksPath", hooks.to_str().unwrap()]);
        for (content, commit) in [
            ("SECRET", &["commit", "-qm", "staged"][..]), ("SECRET", &["commit", "-qam", "all"]), ("SECRET", &["commit", "-qm", "named", "a"]),
            ("fine", &["commit", "-qm", "staged"]), ("fine", &["commit", "-qam", "all"]),
        ] {
            let at = format!("{} {first:?} {commit:?} {content}", hooks.display());
            fs::write(user.join("a"), &at).unwrap();
            if commit.contains(&"staged") {
                plain_git(&user, &["add", "a"]);
            }
            let out = plain_git_output(&user, commit);
            assert_eq!(out.status.success(), content == "fine", "{at}: {}", String::from_utf8_lossy(&out.stderr));
            if out.status.success() {
                assert_eq!(fs::read_to_string(&seen).unwrap_or_else(|e| panic!("{at}: {e}")), "\n", "{at}");
                fs::remove_file(&seen).unwrap();
            }
            plain_git(&user, &["reset", "-q", "--hard"]);
        }
    }
}

/// Real hooks of an ordinary clone and of a linked worktree. Why: #3457.
#[test]
fn a_mission_from_a_pre_commit_hook_sees_what_the_commit_holds_in_the_users_work_tree_only() {
    let (home, flows, root) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let root = root.path().canonicalize().unwrap();
    let (user, linked, other) = (root.join("user"), root.join("linked"), root.join("other"));
    for repo in [&user, &other] {
        fs::create_dir_all(repo.join("sub")).unwrap();
        plain_git(repo, &["init", "-q", "-b", "main"]);
        for file in ["a", "c", "sub/b"] {
            fs::write(repo.join(file), "one\n").unwrap();
        }
        plain_git(repo, &["add", "."]);
        plain_git(repo, &["commit", "-qm", "one"]);
    }
    plain_git(&user, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    fs::write(other.join("c"), "two\n").unwrap();

    let configs = home.path().join("mission-configs");
    fs::create_dir_all(&configs).unwrap();
    let hook = user.join(".git/hooks/pre-commit");
    write_hook(&hook, "", &hook_launch(home.path(), flows.path()));

    for (mine, another) in [(&user, &linked), (&linked, &user)] {
        let places = [
            ("none", None), ("dot", Some(".".into())), ("top", Some(mine.clone())), ("sub", Some(mine.join("sub"))),
            ("other", Some(other.clone())), ("tree", Some(another.clone())),
        ];
        let tasks: Vec<_> = places.iter().map(|(name, cwd)| {
            let sees = format!(
                "echo $(git rev-parse --show-toplevel): $(git diff --cached --name-only) - $(git diff --name-only) > '{}'",
                home.path().join(name).display()
            );
            let mut config = serde_json::json!({ "command": sees });
            if let Some(cwd) = cwd {
                config["cwd"] = cwd.to_str().unwrap().into();
            }
            serde_json::json!({ "id": name, "steps": [{ "id": format!("{name}-step"), "kind": "procedural.shell", "config": config }] })
        }).collect();
        let config = serde_json::json!({ "id": "hook", "name": "Hook", "schema_version": "2.3", "phases": [{ "id": "p", "tasks": tasks }] });
        fs::write(configs.join("hook.json"), config.to_string()).unwrap();

        for (commit, held, left) in [
            (&["commit", "-qm", "staged"][..], "a", "c sub/b"),
            (&["commit", "-qm", "named", "sub/b"], "sub/b", "c"),
            (&["commit", "-qam", "all"], "c", ""),
        ] {
            if held == "a" {
                for file in ["a", "c", "sub/b"] {
                    fs::write(mine.join(file), format!("{}\n", mine.display())).unwrap();
                }
                plain_git(mine, &["add", "a"]);
            }
            plain_git(mine, commit);
            let seen = |name: &str| fs::read_to_string(home.path().join(name)).unwrap().trim_end().trim_end_matches(" -").to_string();
            let mine_is = format!("{}: {held} - {left}", mine.display()).trim_end_matches(" - ").to_string();
            for name in ["none", "dot", "top", "sub"] {
                assert_eq!(seen(name), mine_is, "{name}, {commit:?}");
                fs::remove_file(home.path().join(name)).unwrap();
            }
            assert_eq!(seen("other"), format!("{}: - c", other.display()), "{commit:?}");
            assert_eq!(seen("tree"), format!("{}:", another.display()), "{commit:?}");
        }
    }
}

#[test]
fn aborting_one_phase_stops_only_that_phase() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "sleep 60"), shell_task("b", &["a"], "true"), summary_task("a")] },
        { "id": "two", "tasks": [shell_task("c", &[], "true")] },
        { "id": "three", "tasks": [shell_task("d", &["b"], "true")] },
    ]));

    let phase = format!("{}-one", launch.mission_id);
    let said = launch.cli(&["mission", "abort", &launch.mission_id.clone(), "--phase", &phase]);
    assert_eq!(launch.exit_code(), Some(0), "the rest of the mission ran to its end: {said}");

    assert_eq!(launch.ran(), ["a", "c"], "only the phase that was aborted stopped");
    assert_eq!(launch.json("mission.json")["status"], "finalized");
    let phases = ["one", "two", "three"].map(|p| launch.phase_status(p));
    assert_eq!(phases, ["abandoned", "complete", "abandoned"].map(serde_json::Value::from));
    assert_eq!(launch.step("one", "a-step"), stopped("darkmux mission abort --phase"));
    assert_eq!(launch.step("one", "b-step"), stopped("darkmux mission abort --phase"));
    assert_eq!(launch.step("one", "summary-step").0, "complete");
    assert_eq!(launch.step("two", "c-step"), ("complete".to_string(), None));
    assert_eq!(launch.step("three", "d-step"), ("abandoned".to_string(), None), "its dependency never ran");
    let envelope = launch.json("envelope.json");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"degraded".into(), &serde_json::Value::Null), "{envelope}");
    let outcomes: Vec<&str> = envelope["phases"].as_array().unwrap().iter().map(|p| p["outcome"].as_str().unwrap()).collect();
    assert_eq!(outcomes, ["abandoned", "complete", "abandoned"], "{envelope}");
    assert_eq!(launch.handles_of("step.start"), ["a-step", "c-step", "summary-step"]);
    assert_eq!(stops_named(&flow_actions(&launch.flows), "step.error"), [serde_json::json!("darkmux mission abort --phase")]);
    assert!(launch.handles_of("run.error").is_empty());
}

const GROW_ITEMS: &str = r#"echo '{"units":[{"id":"x"}]}'"#;

fn grows(id: &str, from: &str) -> serde_json::Value {
    let mut task = shell_task(id, &[], "true");
    task["grow"] = serde_json::json!({ "from": from, "items": "units", "id": "{{item.id}}", "config": {} });
    task
}

/// Aborts phase `one` once `held` steps ran; what the launch printed, and its exit code.
fn launched_with_one_aborted(phases: serde_json::Value, held: usize) -> (AbortableLaunch, String, Option<i32>) {
    let mut launch = AbortableLaunch::start_with(phases, |command, home| {
        command.stdout(fs::File::create(home.join("printed")).unwrap());
    });
    launch.wait_for("the held step", |l| l.ran().len() == held);
    launch.cli(&["mission", "abort", &launch.mission_id, "--phase", &format!("{}-one", launch.mission_id)]);
    let code = launch.exit_code();
    let printed = fs::read_to_string(launch.home.path().join("printed")).unwrap();
    (launch, printed, code)
}

/// Why: #4039.
#[test]
fn a_step_of_an_aborted_phase_that_waited_on_a_later_phase_ends_with_it() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "true"), shell_task("waits", &["b"], "true")] },
        { "id": "two", "tasks": [shell_task("b", &[], "sleep 3")] },
    ]));
    launch.wait_for("phase two", |l| l.ran().len() == 2);
    launch.cli(&["mission", "abort", &launch.mission_id, "--phase", &format!("{}-one", launch.mission_id)]);
    assert_eq!(launch.exit_code(), Some(0));
    assert_eq!(launch.step("one", "waits-step"), stopped("darkmux mission abort --phase"));
    assert_eq!(launch.step("two", "b-step"), ("complete".to_string(), None));
    let envelope = launch.json("envelope.json");
    assert_eq!((&envelope["status"], &envelope["payload"]["abandoned_steps"]), (&"degraded".into(), &serde_json::json!(["waits-step"])), "{envelope}");
}

/// Why: #4039.
#[test]
fn growing_from_a_phase_that_was_aborted_names_the_abort_and_fails_no_run() {
    let (launch, printed, code) = launched_with_one_aborted(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], GROW_ITEMS), shell_task("b", &["a"], "sleep 60")] },
        { "id": "two", "tasks": [grows("of-a", "a")] },
    ]), 2);
    let envelope = launch.json("envelope.json");
    assert_eq!((code, &envelope["status"]), (Some(0), &"degraded".into()), "{envelope}");
    assert_eq!(outcomes_of(&envelope), ["abandoned", "abandoned"], "{envelope}");
    assert!(printed.contains("the operator aborted the phase of step `a-step` (producer_aborted)"), "{printed}");
    assert!(!printed.contains("not Complete"), "{printed}");
}

/// Why: #4039.
#[test]
fn a_run_that_fails_with_no_failed_step_still_says_why() {
    let (launch, _, code) = launched_with_one_aborted(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "sleep 60")] },
        { "id": "two", "tasks": [shell_task("p", &["a"], GROW_ITEMS)] },
        { "id": "three", "tasks": [grows("of-p", "p")] },
    ]), 1);
    let envelope = launch.json("envelope.json");
    assert_eq!((code, &envelope["status"]), (Some(1), &"error".into()), "{envelope}");
    assert_eq!(envelope["reason"], "nothing was planned: no task that plans the work completed", "{envelope}");
    assert_eq!(outcomes_of(&envelope), ["abandoned", "abandoned", "abandoned"], "{envelope}");
}

/// `grow` names what it reads without a `depends_on`. Why: #3763.
#[test]
fn nothing_grows_from_what_an_aborted_phase_completed() {
    let items = GROW_ITEMS;
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "zero", "tasks": [shell_task("z", &[], items)] },
        { "id": "one", "tasks": [shell_task("a", &[], items), shell_task("b", &["a"], "sleep 60")] },
        { "id": "two", "tasks": [grows("of-a", "a")] },
        { "id": "three", "tasks": [grows("of-z", "z")] },
    ]));
    launch.wait_for("the held step", |l| l.ran().len() == 3);
    let phase = format!("{}-one", launch.mission_id);
    let said = launch.cli(&["mission", "abort", &launch.mission_id.clone(), "--phase", &phase]);
    assert_eq!(launch.exit_code(), Some(0), "{said}");

    assert_eq!(launch.ran(), ["z", "a", "b", "of-z"], "no copy grew from `a`, though it completed");
    assert_eq!(launch.step("one", "a-step").0, "complete");
    let phases = ["zero", "one", "two", "three"].map(|p| launch.phase_status(p));
    assert_eq!(phases, ["complete", "abandoned", "abandoned", "complete"].map(serde_json::Value::from));
    let records = flow_actions(&launch.flows);
    let grown = &records.iter().find(|r| r["action"] == "mission.grow").unwrap()["payload"];
    assert_eq!((&grown["reason"], &grown["producer_status"]), (&"producer_aborted".into(), &"complete".into()), "{grown}");
    assert_eq!(outcomes_of(&launch.json("envelope.json")), ["complete", "abandoned", "abandoned", "complete"]);
}

/// The bundled crawl's own `summarize` and `create-mods`, with the coder's dispatch as a shell step. The summary runs
/// although its phase was aborted, and names the finding. Why: #3763.
#[test]
fn aborting_the_summary_of_a_crawl_starts_no_coder() {
    for aborts in [false, true] {
        let mut crawl: serde_json::Value = serde_json::from_str(include_str!("../templates/builtin/mission-configs/crawl.json")).unwrap();
        let mut phases = crawl["phases"].as_array_mut().unwrap().split_off(2);
        assert_eq!((&phases[0]["id"], &phases[1]["id"]), (&"summarize".into(), &"create-mods".into()));
        phases[1]["tasks"][0]["enabled"] = true.into();
        phases[1]["tasks"][0]["grow"]["config"] = serde_json::json!({ "workdir": "{{item.tree_root}}" });
        phases[1]["tasks"][0]["steps"] = shell_task("coder", &[], "true")["steps"].clone();
        phases.insert(0, serde_json::json!({ "id": "crawl", "tasks": [shell_task("unit", &[], "until [ -e \"$ABORT_TEST_RAN.go\" ]; do sleep 0.05; done")] }));
        let mut launch = AbortableLaunch::start(phases.into());

        let outcome = serde_json::json!({
            "schema_version": "1.0", "kind": "dispatch.unit", "producer": {}, "produced_at": "2026-12-29T00:00:00Z",
            "body": { "schema_version": "1.0", "unit": "u1", "rule": "unnamed-predicate", "source": "app", "result": "stop",
                "findings": 1, "findings_rejected": 0, "wall_ms": 1, "prompt_tokens": 1, "completion_tokens": 1, "model": "m",
                "out_dir": "/o", "finding_refs": [{ "key": "crawl-u1/1", "id": "crawl-u1-1", "file": "a.ts", "line": 1,
                    "rule": "unnamed-predicate", "tree_root": launch.repo.path() }] },
        });
        let mission_id = launch.mission_id.clone();
        let phase = |id: &str| format!("{mission_id}-{id}");
        let planted = serde_json::json!({ "id": "u1", "task_id": "u1-task", "kind": "dispatch.unit", "status": "complete",
            "config": {}, "output": outcome.to_string() });
        fs::write(one_mission_dir(&launch.home).join(format!("steps/{}/u1.json", phase("crawl"))), planted.to_string()).unwrap();
        std::thread::scope(|s| {
            if aborts {
                s.spawn(|| launch.cli(&["mission", "abort", &mission_id, "--phase", &phase("summarize")]));
                launch.wait_for("the phase to be abandoned", |l| l.phase_status("summarize") == "abandoned");
            }
            fs::write(launch.home.path().join("ran.go"), "").unwrap();
        });
        launch.exit_code();

        let (status, _) = launch.step("summarize", "summary-step");
        assert_eq!(status, "complete", "the summary itself runs: {}", launch.json(&format!("steps/{}/summary-step.json", phase("summarize"))));
        let expected: &[&str] = if aborts { &["unit"] } else { &["unit", "coder"] };
        assert_eq!(launch.ran(), expected, "aborted: {aborts}; {}", launch.json("envelope.json"));
    }
}

fn call_hanging_endpoint(port: u16) -> impl FnOnce(&mut std::process::Command, &std::path::Path) {
    move |command, home| {
        let profiles = home.join("profiles.json");
        fs::write(&profiles, hanging_endpoint_profiles_json(port)).unwrap();
        command.env("DARKMUX_PROFILES", profiles);
    }
}

fn assert_the_abort_cut_its_one_call(mut launch: AbortableLaunch, stub: &HangingStubServer, ran: &[&str]) {
    launch.cli(&["mission", "abort", &launch.mission_id.clone()]);
    assert_eq!(launch.exit_code(), Some(130), "a call in flight does not hold up the stop");
    assert!(stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)), "the call was cut off");
    assert!(!stub.wait_for_a_connection(std::time::Duration::ZERO), "no second call was sent");
    assert_eq!(launch.ran(), ran, "no step after the call started");
    assert_eq!(launch.json("mission.json")["status"], "aborted");
    let envelope = launch.json("envelope.json");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &"darkmux mission abort".into()), "{envelope}");
    let stops = stops_named(&flow_actions(&launch.flows), "dispatch.error");
    assert_eq!(stops, [serde_json::json!("darkmux mission abort")]);
}

/// Why: #3763.
#[test]
fn aborting_a_mission_ends_a_model_call_in_flight_and_sends_no_other() {
    let stub = HangingStubServer::start();
    let mut call = shell_task("call", &["a"], "true");
    call["steps"][0]["kind"] = "dispatch.internal".into();
    call["steps"][0]["config"] = serde_json::json!({ "role_id": "pr-reviewer", "message": "hang please" });
    let phases = serde_json::json!([{ "id": "one", "tasks": [shell_task("a", &[], "true"), call, shell_task("b", &["call"], "true")] }]);
    let launch = AbortableLaunch::start_with(phases, call_hanging_endpoint(stub.port));
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(20)), "the model call never went out");
    assert_the_abort_cut_its_one_call(launch, &stub, &["a"]);
}

/// Why: #3763.
#[test]
fn aborting_the_mission_of_a_single_dispatch_ends_it_too() {
    let stub = HangingStubServer::start();
    let (home, flows, repo) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let args = ["dispatch", "pr-reviewer", "hang please"];
    let launch = AbortableLaunch::spawn(home, flows, repo, &args, call_hanging_endpoint(stub.port));
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(20)), "the model call never went out");
    assert_the_abort_cut_its_one_call(launch.minted(), &stub, &[]);
}

/// Why: #3763.
#[test]
fn a_dispatch_the_abort_failed_before_its_launcher_looked_again_still_exits_as_stopped() {
    use std::os::unix::fs::PermissionsExt;
    let (home, flows, repo) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let curl = "#!/bin/sh\nfor m in \"$DARKMUX_HOME\"/missions/*/mission.json; do\n\
                sed 's/\"active\"/\"aborted\"/' \"$m\" > \"$m.new\" && mv \"$m.new\" \"$m\"\ndone\nexit 7\n";
    let mut launch = AbortableLaunch::spawn(home, flows, repo, &["dispatch", "pr-reviewer", "hi"], |command, home| {
        call_hanging_endpoint(1)(command, home);
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("curl"), curl).unwrap();
        fs::set_permissions(bin.join("curl"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        command.env("PATH", format!("{}:{}:{path}", bin.display(), docker_shim_dir().display()));
    });
    assert_eq!(launch.exit_code(), Some(130));
    assert_eq!(launch.minted().json("mission.json")["status"], "aborted");
}

/// Nothing is left to close the run, so the abort records how it ended. Why: #4039.
#[test]
fn aborting_the_phase_of_a_killed_dispatch_reads_aborted_like_aborting_its_mission() {
    let stub = HangingStubServer::start();
    for phase_only in [false, true] {
        let (home, flows, repo) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
        assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(repo.path()).status().unwrap().success());
        let args = ["dispatch", "pr-reviewer", "hang please"];
        let mut launch = AbortableLaunch::spawn(home, flows, repo, &args, call_hanging_endpoint(stub.port));
        assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(20)), "the model call never went out");
        signal_to(&launch.child, libc::SIGKILL);
        launch.child.wait().unwrap();
        let launch = launch.minted();
        let phase = fs::read_dir(one_mission_dir(&launch.home).join("phases")).unwrap().next().unwrap().unwrap().path();
        let phase = phase.file_stem().unwrap().to_str().unwrap().to_string();
        let mut abort = vec!["mission", "abort", launch.mission_id.as_str()];
        if phase_only {
            abort.extend(["--phase", &phase]);
        }
        launch.cli(&abort);

        let row = run_list_row(&launch.home, &launch.flows, &launch.mission_id);
        assert_eq!((&row["status"], &row["abandoned_reason"]), (&"abandoned".into(), &"aborted".into()), "phase only: {phase_only}; {row}");
        if phase_only {
            let envelope = launch.json("envelope.json");
            let stop = "darkmux mission abort --phase";
            assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &stop.into()), "{envelope}");
            assert_eq!(envelope["phases"][0]["outcome"], "abandoned", "{envelope}");
        }
    }
}

// The seam this drives is compiled out of a release binary (#3074).
#[test]
#[cfg(debug_assertions)]
fn an_abort_after_the_last_step_still_ends_the_run_aborted() {
    let phases = serde_json::json!([{ "id": "one", "tasks": [shell_task("a", &[], "true")] }]);
    let mut launch = AbortableLaunch::start_with(phases, |command, home| {
        command.env("DARKMUX_TEST_SIGNAL_AFTER_STEPS", home.join("steps-done"));
    });
    launch.wait_for("the last step to end", |l| l.home.path().join("steps-done").exists());
    launch.cli(&["mission", "abort", &launch.mission_id.clone()]);
    assert_eq!(launch.exit_code(), Some(130));
    assert_eq!(launch.step("one", "a-step"), ("complete".to_string(), None), "it ended before the abort");
    assert_eq!(launch.phase_status("one"), "abandoned", "its phase was still open");
    let envelope = launch.json("envelope.json");
    assert_eq!(envelope["phases"][0]["outcome"], "abandoned", "{envelope}");
    assert_eq!((&envelope["status"], &envelope["stop_reason"]), (&"error".into(), &"darkmux mission abort".into()), "{envelope}");
    assert_eq!(launch.json("mission.json")["status"], "aborted");
    assert!(launch.handles_of("run.complete").is_empty() && launch.handles_of("run.error").len() == 1);
}

#[test]
fn a_phase_aborted_before_it_starts_never_runs() {
    let mut launch = AbortableLaunch::start(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "while [ ! -e \"$ABORT_TEST_RAN.go\" ]; do sleep 0.05; done")] },
        { "id": "two", "tasks": [shell_task("b", &[], "true")] },
        { "id": "three", "tasks": [shell_task("c", &[], "true")] },
    ]));
    let phase = format!("{}-two", launch.mission_id);
    let abort = darkmux_std_cmd()
        .args(["mission", "abort", &launch.mission_id, "--phase", &phase])
        .env("DARKMUX_HOME", launch.home.path())
        .env("DARKMUX_FLOWS_DIR", launch.flows.path())
        .current_dir(launch.repo.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    launch.wait_for("the phase to be abandoned", |l| l.phase_status("two") == "abandoned");
    fs::write(launch.home.path().join("ran.go"), "").unwrap();
    assert_eq!(launch.exit_code(), Some(0));
    assert!(abort.wait_with_output().unwrap().status.success());

    assert_eq!(launch.ran(), ["a", "c"]);
    let phases = ["one", "two", "three"].map(|p| launch.phase_status(p));
    assert_eq!(phases, ["complete", "abandoned", "complete"].map(serde_json::Value::from));
    assert_eq!(launch.step("two", "b-step"), stopped("darkmux mission abort --phase"));
    assert_eq!(launch.json("envelope.json")["status"], "degraded");
    let revived = launch.handles_of("phase.start").contains(&phase);
    assert!(!revived, "an aborted phase is never started again");
}

/// So many phases that the abort lands while the launch still writes them. Why: #3763.
#[test]
fn an_abort_while_the_mission_is_being_written_waits_for_the_launch_and_leaves_no_step_open() {
    let ids: Vec<usize> = (0..120).collect();
    let phase = |i: &usize| serde_json::json!({ "id": format!("p{i}"), "tasks": [shell_task(&format!("t{i}"), &[], "true")] });
    let launch = AbortableLaunch::launching(ids.iter().map(phase).collect(), |_, _| {});
    let missions = launch.home.path().join("missions");
    let minted = || fs::read_dir(&missions).ok()?.flatten().find(|d| d.path().join("mission.json").exists());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let dir = loop {
        assert!(std::time::Instant::now() < deadline, "no mission was minted");
        if let Some(dir) = minted() {
            break dir.path();
        }
    };
    assert!(dir.join("launch.lock").exists(), "an abort can see the launch as soon as it can see the mission");
    let mut launch = launch.minted();
    launch.wait_for("the mission file", |l| fs::metadata(one_mission_dir(&l.home).join("mission.json")).unwrap().len() > 0);

    let said = launch.cli(&["mission", "abort", &launch.mission_id.clone()]);
    assert!(said.contains("waiting up to 30s"), "{said}");
    assert_eq!(launch.exit_code(), Some(130), "{said}");
    assert_eq!(launch.json("mission.json")["status"], "aborted");
    assert_eq!(launch.json("envelope.json")["stop_reason"], "darkmux mission abort");
    let open: Vec<_> = walk_json(&one_mission_dir(&launch.home).join("phases")).into_iter().filter(|p| p["status"] == "planned" || p["status"] == "running").collect();
    assert_eq!(open, Vec::<serde_json::Value>::new());
    let steps = one_mission_dir(&launch.home).join("steps");
    let steps = if steps.exists() { walk_json(&steps) } else { vec![] };
    assert!(steps.iter().all(|s| s["status"] != "planned" && s["status"] != "running"), "{said}");
}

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
        // Shorter than `--timeout`, so the wall-clock bound is what fires (#2678).
        .env("DARKMUX_MISSION_WALL_CLOCK_TIMEOUT_SECONDS", bound_seconds)
        .args(["mission", "launch", "wall-clock-generic-test", "--timeout", "60"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawning darkmux mission launch wall-clock-generic-test");
    (stub, home, flows, child)
}

/// The run's own bound finalizes `degraded`, unlike an operator's signal. Why: #2678.
#[test]
fn mission_launch_wall_clock_bound_self_terminates_and_renders_degraded() {
    let (stub, home, flows, mut child) = spawn_wall_clock_launch("1");

    // The bound runs from process start, so on a slow host it can fire before any step connects. Why: #3074.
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
    // The bound is not an operator signal, so a degraded run exits 0. Why: #3158.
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

/// Why: #3744.
#[test]
fn a_run_that_fails_midway_lists_the_steps_of_the_phases_it_never_entered() {
    let launch = AbortableLaunch::launching(serde_json::json!([
        { "id": "one", "tasks": [shell_task("a", &[], "echo not json")] },
        { "id": "two", "tasks": [grows("of-a", "a"), shell_task("b", &[], "true")] },
        { "id": "three", "tasks": [shell_task("c", &[], "true"), shell_task("d", &["c"], "true")] },
    ]), |_, _| {});
    let mut launch = launch;
    assert_eq!(launch.exit_code(), Some(1));
    let launch = launch.minted();
    let envelope = launch.json("envelope.json");
    assert_eq!(envelope["payload"]["abandoned_steps"], serde_json::json!(["b-step", "c-step", "d-step"]), "{envelope}");
    assert!(envelope["warnings"].to_string().contains("3 of 4 step(s) never ran"), "{envelope}");
    assert_eq!(launch.step("three", "c-step").0, "abandoned");
}

/// Short enough that a few seconds outlast twice of it, as 20 minutes do by default. Why: #3762.
const QUIET: (&str, &str) = ("DARKMUX_INACTIVITY_TIMEOUT_SECONDS", "3");
const PAST_THE_QUIET_WINDOW: std::time::Duration = std::time::Duration::from_secs(9);

fn read_as_quiet(home: &std::path::Path, flows: &std::path::Path, args: &[&str]) -> String {
    let read = darkmux_cmd().args(args).env("DARKMUX_HOME", home).env("DARKMUX_FLOWS_DIR", flows).env(QUIET.0, QUIET.1).output();
    String::from_utf8(read.unwrap().stdout).unwrap()
}

fn run_list_rows(home: &std::path::Path, flows: &std::path::Path, more: &[&str]) -> Vec<serde_json::Value> {
    let listed = read_as_quiet(home, flows, &[&["run", "list", "--json", "--all"], more].concat());
    let listed: serde_json::Value = serde_json::from_str(&listed).unwrap();
    listed["runs"].as_array().unwrap().clone()
}

/// A launch that is still at work is listed as running; killed, it ages to abandoned with no completion time.
fn assert_running_until_killed(mut launch: AbortableLaunch) {
    let rows = |l: &AbortableLaunch, more: &[&str]| run_list_rows(l.home.path(), l.flows.path(), more);
    std::thread::sleep(PAST_THE_QUIET_WINDOW);
    let listed = rows(&launch, &["--since", "5s"]);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(listed[0]["status"], "running", "{:?}", launch.handles_of("step.heartbeat"));
    let board = read_as_quiet(launch.home.path(), launch.flows.path(), &["mission", "status"]);
    assert!(board.contains("board is clean"), "{board}");
    signal_to(&launch.child, libc::SIGKILL);
    launch.child.wait().unwrap();
    launch.wait_for("the dead launch to read abandoned", |l| rows(l, &[])[0]["status"] == "abandoned");
    let row = rows(&launch, &[]).remove(0);
    assert!(row.get("completed_ts").is_none_or(|t| t.is_null()), "{row}");
}

/// Why: #3762.
#[test]
fn a_shell_step_that_outlasts_the_quiet_window_keeps_its_mission_running_until_it_dies() {
    let phases = serde_json::json!([{ "id": "one", "tasks": [shell_task("z", &[], "true"), shell_task("a", &["z"], "sleep 60")] }]);
    let launch = AbortableLaunch::start_with(phases, |command, _| {
        command.env(QUIET.0, QUIET.1);
    });
    launch.wait_for("the long step to start", |l| l.ran().len() == 2);
    assert_running_until_killed(launch);
}

/// Why: #3762.
#[test]
fn a_mission_that_waits_for_sign_off_keeps_running_until_it_dies() {
    let (launch, _terminal) = launch_at_the_sign_off_prompt_with(&[QUIET]);
    assert_running_until_killed(launch);
}

/// Why: #3762.
#[test]
fn a_panel_run_that_waits_for_sign_off_keeps_running() {
    let gated = serde_json::json!({ "id": "s", "kind": "procedural.shell", "gate": "operator", "config": { "command": "true" } });
    let mut host = EditorHost::start_with(&[panel_config(gated)], "{\"profiles\":{}}", &[QUIET]);
    host.prompt("/mission launch panel-wait");
    host.next_where("the sign-off request", |l| l["method"] == "session/request_permission");
    std::thread::sleep(PAST_THE_QUIET_WINDOW);
    let rows = run_list_rows(host.home.path(), &host.home.path().join("flows"), &[]);
    assert_eq!(rows.iter().map(|r| &r["status"]).collect::<Vec<_>>(), ["running"], "{rows:?}");
}

/// Why: #4039.
#[test]
fn aborting_the_phase_of_a_hosted_call_ends_the_call() {
    let stub = HangingStubServer::start();
    let task = serde_json::json!({
        "id": "a", "role_id": "pr-reviewer",
        "steps": [{ "id": "a-step", "kind": "dispatch.internal", "config": { "message": "hang" } }],
    });
    let phases = serde_json::json!([{ "id": "one", "tasks": [task] }, { "id": "two", "tasks": [shell_task("c", &[], "true")] }]);
    let profiles = hanging_endpoint_profiles_json(stub.port);
    let launch = AbortableLaunch::launching(phases, |_, home| fs::write(home.join("profiles.json"), profiles).unwrap());
    assert!(stub.wait_for_a_connection(std::time::Duration::from_secs(60)));
    let mut launch = launch.minted();
    let phase = launch.phase_id("one");
    launch.cli(&["mission", "abort", &launch.mission_id, "--phase", &phase]);
    assert!(stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(10)), "the call outlived its phase");
    assert_eq!(launch.exit_code(), Some(0));
    assert_eq!(launch.step("one", "a-step"), stopped("darkmux mission abort --phase"));
    assert_eq!(launch.ran(), ["c"], "the next phase still runs");
    let records = flow_actions(&launch.flows);
    assert_eq!(stops_named(&records, "dispatch.error"), ["darkmux mission abort --phase"]);
    let failed = records.iter().find(|r| r["action"] == "dispatch.error").unwrap();
    assert!(failed.to_string().contains("interrupted by `darkmux mission abort --phase`: the request to"), "{failed}");
}

/// The waits are 30, 60 and 120 s, and an abort waits 30 s for the launch. Why: #4039.
#[test]
fn aborting_the_phase_of_a_rate_limited_call_ends_its_wait() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let profiles = hanging_endpoint_profiles_json(listener.local_addr().unwrap().port());
    let (refused, was_refused) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().map_while(Result::ok) {
            use std::io::Write;
            read_http_request(&mut stream);
            stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").unwrap();
            let _ = refused.send(());
        }
    });
    let task = serde_json::json!({
        "id": "a", "role_id": "pr-reviewer",
        "steps": [{ "id": "a-step", "kind": "dispatch.internal", "config": { "message": "wait" } }],
    });
    let phases = serde_json::json!([{ "id": "one", "tasks": [task] }]);
    let launch = AbortableLaunch::launching(phases, |_, home| fs::write(home.join("profiles.json"), profiles).unwrap());
    was_refused.recv_timeout(std::time::Duration::from_secs(60)).unwrap();
    let mut launch = launch.minted();
    let asked = std::time::Instant::now();
    launch.cli(&["mission", "abort", &launch.mission_id, "--phase", &launch.phase_id("one")]);
    launch.exit_code();
    assert!(asked.elapsed() < std::time::Duration::from_secs(20), "{:?}", asked.elapsed());
    assert_eq!(launch.step("one", "a-step"), stopped("darkmux mission abort --phase"));
    assert!(was_refused.try_recv().is_err(), "no retry was sent");
}

/// Waits for the stub's connection first, so the bound provably fires mid-dispatch. Why: #2678.
/// The bound sits far above the mint time of a loaded host. Why: #3100.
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

    // Aborted means a person stopped it, so an execution cut by the bound names no stop. Why: #2462.
    let execution_stops = stops_named(&records, "dispatch.error");
    assert!(!execution_stops.is_empty(), "the bound cut the execution mid-dispatch: {records:#?}");
    assert!(execution_stops.iter().all(serde_json::Value::is_null), "the bound named as a stop: {execution_stops:?}");
    let mission_id = closes[0]["mission_id"].as_str().unwrap().to_string();
    let row = run_list_row(&home, &flows, &mission_id);
    assert_eq!(row["status"], "degraded", "{row}");
    assert_eq!(row["dispatch_id"], format!("{mission_id}.run"), "a mission row names its own run session: {row}");
}

/// Why: #3760.
#[test]
fn a_freeform_mission_reads_running_on_its_own_machine_and_on_a_peer_until_it_is_finalized() {
    let (studio, laptop, flows) = (TempDir::new().unwrap(), TempDir::new().unwrap(), TempDir::new().unwrap());
    let configs = studio.path().join("mission-configs");
    fs::create_dir_all(&configs).unwrap();
    let config = r#"{"id": "by-hand", "name": "By hand", "schema_version": "3.4", "description": "worked by hand",
        "phases": [{"id": "p1", "description": "first"}]}"#;
    fs::write(configs.join("by-hand.json"), config).unwrap();
    let run = |machine: &str, home: &TempDir, args: &[&str]| {
        let mut cmd = darkmux_std_cmd();
        cmd.env("DARKMUX_HOME", home.path()).env("DARKMUX_FLOWS_DIR", flows.path()).env("DARKMUX_MACHINE_ID", machine);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    };
    run("studio", &studio, &["mission", "launch", "by-hand"]);
    let status_on = |machine: &str, home: &TempDir| {
        let list: serde_json::Value = serde_json::from_slice(&run(machine, home, &["run", "list", "--json", "--all"])).unwrap();
        let rows = list["runs"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{list}");
        (rows[0]["status"].as_str().unwrap().to_string(), rows[0]["id"].as_str().unwrap().to_string())
    };
    let (own, id) = status_on("studio", &studio);
    assert_eq!((own.as_str(), status_on("laptop", &laptop).0.as_str()), ("running", "running"));

    run("studio", &studio, &["mission", "finalize", &id]);
    let own = status_on("studio", &studio).0;
    assert_eq!(status_on("laptop", &laptop).0, own, "the two agree once it is finalized");
    assert_ne!(own, "running");
}

/// Why: #2262.
#[test]
fn dispatch_sigterm_mid_dispatch_finalizes_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // A sibling temp home: what a dispatch shells out to ignores the darkmux root. Why: #2467.
    let os_home = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    // `pr-reviewer` is tool-less, so its dispatch is a host `curl`: no Docker, no image.

    // A file, not a pipe: this test polls `try_wait`, so a full pipe would deadlock the child.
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
    // The code `mission launch` exits with on a caught SIGTERM. Why: #2462, #3073.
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

    // Every dispatch mints a crew-of-one mission, so it leaves the same terminal record.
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
        mission_json["status"], "aborted",
        "an interrupted dispatch must reach a terminal mission status, never stay active: {mission_json}"
    );

    // The reason names the signal, never an endpoint failure. Why: #2462.
    let envelope_json: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(missions_dir.join(&mission_id).join("envelope.json")).unwrap())
            .unwrap();
    let reason = envelope_json["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("interrupted by an operator signal"),
        "an interrupted dispatch's envelope reason must name the signal as the cause, not read \
         as an endpoint failure: {reason:?}"
    );

    // The force-exit runs before `main` prints its error, so stderr must carry the reason too. Why: #2462.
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

    // The flow and the envelope name the same stop. Why: #3158.
    assert_eq!(envelope_json["stop_reason"], "SIGTERM", "{envelope_json}");
    assert_eq!(stops_named(&flow_actions(&flows), "dispatch.error"), [serde_json::json!("SIGTERM")]);
    let row = run_list_row(&home, &flows, &mission_id);
    assert_eq!(row["kind"], "dispatch", "{row}");
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&serde_json::json!("abandoned"), &serde_json::json!("aborted")), "{row}");
}

/// A lab run mints no mission: its terminal record is `lifecycle.json`. Why: #2262.
#[test]
fn lab_run_sigterm_mid_dispatch_finalizes_lifecycle_and_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    // This run reaches an `lms` call that writes into the home directory. Why: #2467.
    let os_home = TempDir::new().unwrap();

    let profiles_path = home.path().join("profiles.json");
    fs::write(&profiles_path, hanging_endpoint_profiles_json(stub.port)).unwrap();

    // The `prompt` provider and a tool-less role: no sandbox, no Docker, a host `curl`.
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


    // A file, not a pipe: this test polls `try_wait`, so a full pipe would deadlock the child.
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
    // The code `mission launch` exits with on a caught SIGTERM. Why: #2462, #3073.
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
    // The record names the signal, never an endpoint failure. Why: #2462.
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

    // The force-exit runs before `main` prints its error, so stderr must carry the reason too. Why: #2462.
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

    // The lab record and the flow terminal name the same stop. Why: #3158.
    assert_eq!(stops_named(&flow_actions(&flows), "dispatch.error"), [serde_json::json!("SIGTERM")]);
    let row = run_list_row(&home, &flows, &run_id);
    assert_eq!((&row["status"], &row["abandoned_reason"]), (&serde_json::json!("abandoned"), &serde_json::json!("aborted")), "{row}");
}

/// A fleet listener that takes a submission and never answers it. Any other request is hung up on.
fn start_silent_fleet_listener() -> HangingStubServer {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the silent listener");
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted_rx) = std::sync::mpsc::channel::<()>();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (accepted_tx, closed_tx) = (accepted_tx.clone(), closed_tx.clone());
            std::thread::spawn(move || {
                use std::io::Read;
                if !read_http_request(&mut stream).starts_with("POST /fleet/work ") {
                    return;
                }
                let _ = accepted_tx.send(());
                let _ = stream.set_read_timeout(None);
                while matches!(stream.read(&mut [0u8; 64]), Ok(n) if n > 0) {}
                let _ = closed_tx.send(());
            });
        }
    });
    HangingStubServer { port, accepted_rx, closed_rx }
}

/// This machine, with `peer-b` in its roster at a [`start_silent_fleet_listener`]. Why: #3732.
struct SilentPeer {
    listener: HangingStubServer,
    home: TempDir,
    flows: TempDir,
    os_home: TempDir,
}

impl SilentPeer {
    fn new(profiles: &str) -> Self {
        let peer = Self {
            listener: start_silent_fleet_listener(),
            home: TempDir::new().unwrap(),
            flows: TempDir::new().unwrap(),
            os_home: TempDir::new().unwrap(),
        };
        fs::write(peer.home.path().join("profiles.json"), profiles).unwrap();
        fs::write(
            peer.home.path().join("fleet.json"),
            r#"{"version":"2","machines":{"peer-b":{"id":"peer-b","address":"127.0.0.1","added_unix_ms":1}}}"#,
        )
        .unwrap();
        let tool = peer.home.path().join("tailscale");
        let node = r#"{"Node":{"StableID":"nPEERB","Name":"peer-b.fleet.test.","Addresses":["127.0.0.1/32"]}}"#;
        fs::write(&tool, format!("#!/bin/sh\n[ \"$1\" = whois ] || exit 1\necho '{node}'\n")).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // Warm-up: the first exec of a fresh executable can take seconds on macOS. Why: #2976.
        let _ = std::process::Command::new(&tool).arg("warm-up").status();
        peer
    }

    /// `(exit code, stdout, stderr)` of `args`, sent `signal` once the peer holds its connection.
    fn signaled_while_waiting(&self, args: &[&str], env: &[(&str, &str)], signal: &str) -> (Option<i32>, String, String) {
        let home = self.home.path();
        let mut cmd = darkmux_std_cmd();
        let path = spawn_env(&cmd, "PATH");
        let (out, err) = (home.join("stdout.log"), home.join("stderr.log"));
        let mut child = cmd
            .env("PATH", format!("{}:{}", home.display(), path.display()))
            .env("HOME", self.os_home.path())
            .env("DARKMUX_HOME", home)
            .env("DARKMUX_FLOWS_DIR", self.flows.path())
            .env("DARKMUX_FLEET_FILE", home.join("fleet.json"))
            .env("DARKMUX_FLEET_LISTENER_PORT", self.listener.port.to_string())
            .env("DARKMUX_PROFILES", home.join("profiles.json"))
            .env("DARKMUX_MACHINE_ID", "local-a")
            .env("DARKMUX_SERVE_TOKEN", "test-token-3732")
            .envs(env.iter().copied())
            .args(args)
            .stdout(fs::File::create(&out).unwrap())
            .stderr(fs::File::create(&err).unwrap())
            .spawn()
            .unwrap();
        let said = || (fs::read_to_string(&out).unwrap(), fs::read_to_string(&err).unwrap());
        assert!(self.listener.wait_for_a_connection(std::time::Duration::from_secs(20)), "the peer was never asked: {:?}", said());
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none(), "it was not waiting on the peer: {:?}", said());
        assert!(std::process::Command::new("kill").args([signal, &child.id().to_string()]).status().unwrap().success());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("still waiting on the peer 5s after the signal: {:?}", said());
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        };
        assert!(
            self.listener.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
            "the peer still holds the connection, so it cannot drop a queued job"
        );
        let (stdout, stderr) = said();
        (status.code(), stdout, stderr)
    }
}

/// Why: #3732.
#[test]
fn a_signal_ends_a_dispatch_waiting_on_a_peer() {
    for (signal, exit) in [("-INT", 130), ("-TERM", 143)] {
        let peer = SilentPeer::new(&utility_binding_profiles_json());
        let args = ["dispatch", "pr-reviewer", "hang please", "--profile", "deep@peer-b"];
        let (code, _, stderr) = peer.signaled_while_waiting(&args, &[], signal);
        assert_eq!(code, Some(exit), "{stderr}");
        assert!(stderr.contains("interrupted by an operator signal"), "{stderr}");
        assert!(stderr.contains("may still be running on peer-b"), "{stderr}");

        // The peer's records open and close its run; this machine opened none, so none is left open.
        let records = flow_actions(&peer.flows);
        let actions: Vec<_> = records.iter().filter_map(|r| r["action"].as_str()).collect();
        assert_eq!(actions, ["dispatch.route"]);
        let runs = darkmux_cmd()
            .args(["run", "list", "--json", "--all"])
            .env("DARKMUX_HOME", peer.home.path())
            .env("DARKMUX_FLOWS_DIR", peer.flows.path())
            .env("DARKMUX_MACHINE_ID", "local-a")
            .output()
            .unwrap();
        let runs: serde_json::Value = serde_json::from_slice(&runs.stdout).unwrap();
        assert_eq!(runs["runs"], serde_json::json!([]), "{runs}");
    }
}

/// Why: #3732.
#[test]
fn a_signal_ends_a_radio_answer_waiting_on_a_peer_and_asks_no_other_seat() {
    let (router_port, asked_here) = start_counting_refusal_stub();
    let peer = SilentPeer::new(&utility_binding_profiles_json());
    let (code, stdout, stderr) = peer.signaled_while_waiting(
        &["radio", "what's the weather like on mars?"],
        &[
            ("DARKMUX_RADIO_ANSWERER_PROFILE", "deep@peer-b"),
            ("DARKMUX_LMSTUDIO_URL", &format!("http://127.0.0.1:{router_port}")),
            ("DARKMUX_LMS_BIN", "/usr/bin/true"),
        ],
        "-INT",
    );
    assert_eq!(code, Some(130), "{stdout}\n{stderr}");
    assert!(stdout.contains("interrupted by an operator signal"), "{stdout}\n{stderr}");
    assert!(!stdout.contains("this machine's own seat"), "a stopped question is not asked again here: {stdout}");
    assert_eq!(asked_here.load(std::sync::atomic::Ordering::SeqCst), 1, "only the router was asked here");
}

/// Radio's routing seat has its own container-free dispatch path, separate from `dispatch`'s. Why: #2463.
#[test]
fn radio_sigterm_mid_dispatch_reaps_curl() {
    let stub = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // The routing seat runs on the utility binding, so the stub stands in for LM Studio. Why: #2914.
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
    // Why: #3732.
    assert_eq!(exit_status.code(), Some(143), "as an interrupted `darkmux dispatch` exits");

    assert!(
        stub.wait_for_a_connection_to_close(std::time::Duration::from_secs(3)),
        "no `curl` connection to the stub server was ever torn down — a child process survived \
         the parent (#2463 regression)"
    );

    assert_no_surviving_remote_curl(child.id(), "radio");
}

/// Cleanup only. The launcher is orphaned by drop time and its pid may be recycled, so it is killed only
/// while its command line still names this test's config. Why: #2490.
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

/// This test's own children only: a machine-wide match could be a sibling checkout's run. Why: #2490.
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

/// Polls because the child finalizes asynchronously to radio's exit. Why: #2490.
/// Returns the last status read, for the failure message.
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

/// Replies in the one shape `validate_router_output` accepts: a fenced JSON block naming a command. Why: #2477.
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

/// Only radio's own pid is signaled, never the process group, so radio must forward it. Why: #2477.
#[test]
fn radio_sigterm_forwards_to_the_launched_child_which_finalizes() {
    let route_port = start_route_decision_stub("radio-forward-signal-test");
    let hang = HangingStubServer::start();

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // Two servers: the router answers from one while the launched dispatch hangs on the other (#2914).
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
    // A `dispatch.internal` step makes radio spawn a real launch; its own `profile_name` pins the hanging stub.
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

    // The launched child's own record: radio's exit code alone says nothing about forwarding. Why: #2477.
    let missions_dir = home.path().join("missions");
    let mission_id = fs::read_dir(&missions_dir)
        .unwrap_or_else(|e| panic!("reading {}: {e}", missions_dir.display()))
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .next()
        .expect("exactly one mission must have been minted by the launched child");

    let mission_json = wait_for_mission_status(
        &missions_dir.join(&mission_id).join("mission.json"),
        "aborted",
        std::time::Duration::from_secs(30),
    );
    assert_eq!(
        mission_json["status"], "aborted",
        "a targeted SIGTERM on radio's own pid must be FORWARDED to the launched child so \
         its own LaunchFinalizeGuard runs — the mission must never be left `active` just \
         because radio itself already exited (#2477): {mission_json}"
    );

    let phases_dir = missions_dir.join(&mission_id).join("phases");
    let mut saw_a_phase = false;
    for entry in fs::read_dir(&phases_dir).unwrap().filter_map(|e| e.ok()) {
        // An interrupted `save_json` can leave a `.json.tmp` behind, which is not a phase record.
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

/// `curl` exits 0 on an error body, so the endpoint's JSON is what fails the dispatch.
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

/// Dropping it hangs up the terminal, so keep it alive until the child has exited.
#[cfg(unix)]
struct PtyMaster {
    _file: fs::File,
}

/// Radio asks only on a real terminal. A thread drains the output so the child never blocks on a write.
#[cfg(unix)]
fn spawn_answering_yes_on_a_pty(cmd: &mut std::process::Command) -> (std::process::Child, PtyMaster) {
    spawn_on_a_pty(cmd, b"y\n")
}

#[cfg(unix)]
fn open_pty() -> (fs::File, fs::File) {
    use std::os::fd::FromRawFd;
    let (mut master_fd, mut slave_fd) = (0, 0);
    // SAFETY: both out-pointers are valid; the null pointers are the
    // documented "default termios / window size".
    let rc = unsafe {
        libc::openpty(&mut master_fd, &mut slave_fd, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
    };
    assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
    // SAFETY: openpty returned two fresh descriptors this function owns.
    unsafe { (fs::File::from_raw_fd(master_fd), fs::File::from_raw_fd(slave_fd)) }
}

#[cfg(unix)]
fn spawn_on_a_pty(cmd: &mut std::process::Command, typed: &[u8]) -> (std::process::Child, PtyMaster) {
    use std::io::{Read, Write};
    let (master, slave) = open_pty();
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

/// The unsignaled counterpart of the SIGTERM test above. Why: #2477.
fn run_radio_launch_to_completion(config_id: &str, dispatch_port: u16) -> (std::process::ExitStatus, TempDir) {
    let route_port = start_route_decision_stub(config_id);

    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let os_home = TempDir::new().unwrap();

    // Two servers: the router answers from one, the launched dispatch from the other (#2914).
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

/// `status` takes LM Studio's own words, since the busy check reads that field. Why: #2917.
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

/// Why: #2918.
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

    // Read off the router's request: the stub answers `machine-status` whatever it is asked.
    let offered = router_requests.lock().unwrap().join("\n");
    assert!(
        offered.contains("- machine-status:"),
        "the router's catalog must list the built-in machine-status command (#2918):\n{offered}"
    );

    assert_eq!(output.status.code(), Some(1), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(stdout.contains("routing to `mission launch machine-status`"), "{stdout}");
    assert!(stdout.contains("    darkmux mission launch machine-status\n"), "the exact command is printed:\n{stdout}");
    assert!(stdout.contains("not run") && stdout.contains("no interactive terminal"), "{stdout}");
    // The recorded argv cannot tell: the router's own preflight also calls `lms` (#2914).
    assert!(!stdout.contains("darkmux-managed"), "the routed command must not have run:\n{stdout}");
    let argv = fs::read_to_string(&argv_log).expect("the fake lms must have been called");
    assert!(!argv.contains("unload"), "{argv}");
}

fn count_lms_ps_calls(argv_log: &std::path::Path) -> usize {
    fs::read_to_string(argv_log).unwrap_or_default().lines().filter(|l| l.trim().starts_with("ps")).count()
}

/// The exit code, the engine calls, and the run statuses another machine reads off the records it left.
fn run_radio_machine_status(answer_yes_on_a_pty: bool) -> (Option<i32>, usize, Vec<String>) {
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
    let mut peer = darkmux_std_cmd();
    peer.env("DARKMUX_HOME", os_home.path()).env("DARKMUX_FLOWS_DIR", flows.path()).env("DARKMUX_MACHINE_ID", "laptop");
    let out = peer.args(["run", "list", "--json", "--all"]).output().unwrap();
    let list: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let seen = list["runs"].as_array().unwrap().iter().map(|r| r["status"].as_str().unwrap().to_string()).collect();
    (code, count_lms_ps_calls(&argv_log), seen)
}

/// An approved run makes strictly more calls: the router's own preflight makes the same one in both.
#[cfg(unix)]
#[test]
fn radio_runs_an_approved_ephemeral_pick() {
    let (unanswered_code, unanswered_ps, _) = run_radio_machine_status(false);
    let (approved_code, approved_ps, seen_by_a_peer) = run_radio_machine_status(true);
    assert_eq!(unanswered_code, Some(1), "no terminal: not run, exit 1");
    assert_eq!(approved_code, Some(0), "an approved run of machine-status exits 0");
    assert!(
        approved_ps > unanswered_ps,
        "the approved run must have run `machine status` (lms ps calls: approved {approved_ps}, unanswered {unanswered_ps})"
    );
    // Why: #3760.
    assert_eq!(seen_by_a_peer, ["complete"], "a finished command reads finished on another machine");
}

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

/// A shell launch never synthesizes `diff_file`, so the printed command is not runnable as it stands.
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

fn dir_entries(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> =
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

/// The SIGINT handler is installed with SA_RESTART, so a plain blocking read would keep waiting. Why: #3953.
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

    // The temp dir appears once the launch is prepared, so radio is at the prompt or a moment from it.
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

/// The one request at the stub is the router's: a busy answering seat is never sent to. Why: #2917.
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

/// Without the flag the same text reaches the answering seat, so its second request is what the flag withholds.
/// Why: #3733.
#[test]
fn radio_dry_run_names_the_answering_seat_and_sends_it_nothing() {
    let asked = |flags: &[&str]| {
        let (port, connections) = start_counting_refusal_stub();
        let home = TempDir::new().unwrap();
        let profiles_path = home.path().join("profiles.json");
        fs::write(&profiles_path, utility_binding_profiles_json()).unwrap();
        let output = darkmux_std_cmd()
            .env("HOME", home.path())
            .env("DARKMUX_HOME", home.path())
            .env("DARKMUX_FLOWS_DIR", home.path().join("flows"))
            .env("DARKMUX_PROFILES", &profiles_path)
            .env("DARKMUX_LMSTUDIO_URL", format!("http://127.0.0.1:{port}"))
            .env("DARKMUX_LMS_BIN", "/usr/bin/true")
            .env("DARKMUX_RADIO_ANSWERER_PROFILE", "work")
            .arg("radio")
            .args(flags)
            .arg("what's the weather like on mars?")
            .output()
            .expect("running darkmux radio");
        let said = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        (connections.load(std::sync::atomic::Ordering::SeqCst), output.status.code(), said)
    };
    let (requests, code, said) = asked(&["--dry-run"]);
    assert_eq!((requests, code), (1, Some(0)), "only the router is asked:\n{said}");
    assert!(said.contains("--dry-run") && said.contains("would send it to the answering seat (work, "), "{said}");
    assert!(asked(&[]).0 > 1, "the fixture must reach the answering seat without the flag");
}

/// Only the `answerer_profile` instance is busy; the default profile's is idle. Why: #2917.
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

/// Why: #2917.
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

/// Both seats share one URL, so the count is the calls radio made: 1 is the router alone (#2917).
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

/// Forwarding must fire only when radio itself caught a signal. Why: #2477.
#[test]
fn radio_normal_run_returns_the_launched_childs_exit_code_unchanged() {
    let respond = RespondingStubServer::start();
    let (status, home) = run_radio_launch_to_completion("radio-forward-signal-completion-ok", respond.port);
    // First, so a wrong exit code is what fails, not a panic on a missing `missions/` directory.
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

/// Why: #2345.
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

/// A test build redirects an unset flows dir (#1355), so half 1 can only prove the negative.
/// The production default is not pinned here; its proof was a manual run. Why: #2363.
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

    // Half 1: no flows override, the shape of the incident (#2359).
    {
        let darkmux_home = TempDir::new().unwrap();
        let fake_home = TempDir::new().unwrap();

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

    // Half 2: an explicit flows dir, through the real write path.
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
    // Why: #2310.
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


/// Why: #1769.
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

    let out = darkmux_cmd().env("DARKMUX_AUDIT_DIR", audit.path()).args(["flow", "integrity-check", "--strict"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--strict"));
}

/// Why: #3737.
#[test]
fn integrity_check_names_a_torn_last_line_and_exits_0_while_a_break_beside_it_exits_2() {
    // A test build writes the audit trail only under a fixed temp root, which a runner's is not. Why: #2730.
    let (audit, flows) = (tempfile::Builder::new().tempdir_in("/tmp").unwrap(), TempDir::new().unwrap());
    let run = |args: &[&str]| {
        let mut cmd = darkmux_cmd();
        cmd.env("DARKMUX_AUDIT_DIR", audit.path()).env("DARKMUX_FLOWS_DIR", flows.path()).arg("flow").args(args).output().unwrap()
    };
    let note = ["record", "--level", "info", "--category", "work", "--tier", "operator", "--stage", "ship", "--action", "operator.note", "--handle"];
    for handle in ["first", "second"] {
        assert!(run(&[&note[..], &[handle]].concat()).status.success());
    }
    let day = fs::read_dir(audit.path()).unwrap().map(|e| e.unwrap().path()).find(|p| p.extension().is_some_and(|x| x == "jsonl")).unwrap();
    let whole = fs::read_to_string(&day).unwrap();
    fs::remove_file(&day).unwrap();
    fs::write(audit.path().join("2026-01-01.jsonl"), &whole[..whole.len() - 20]).unwrap();

    let out = run(&["integrity-check"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("torn last line: line 3 looks like the start of an interrupted write, or was cut") && !stdout.contains("BROKEN"), "{stdout}");
    let v: serde_json::Value = serde_json::from_slice(&run(&["integrity-check", "--json"]).stdout).unwrap();
    assert_eq!((&v["reports"][0]["torn_last_line"], &v["reports"][0]["records_checked"]), (&3.into(), &1.into()), "{v}");

    fs::write(audit.path().join("2026-01-02.jsonl"), whole.replace("second", "edited")).unwrap();
    let out = run(&["integrity-check"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{stdout}");
    assert!(stdout.contains("torn last line: line 3 ") && stdout.contains("chain break at line 3"), "{stdout}");
}

/// Why: #3650.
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
    // Linux stamps files from a coarse clock: emptied within one tick, the file reads as just created.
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

/// Why: #3987.
#[test]
fn integrity_check_exits_1_only_when_auditing_is_on_and_nothing_was_recorded() {
    let home = TempDir::new().unwrap();
    let command = |args: &[&str]| {
        let mut cmd = darkmux_cmd();
        cmd.env("DARKMUX_HOME", home.path()).args(["flow", "integrity-check"]).args(args);
        cmd
    };
    // Set at all, the variable turns auditing on.
    let check = |args: &[&str]| command(args).env("DARKMUX_AUDIT_DIR", home.path().join("audit")).output().unwrap();
    let off = command(&[]).output().unwrap();
    assert_eq!(off.status.code(), Some(0), "auditing is off: {}", String::from_utf8_lossy(&off.stderr));
    assert!(String::from_utf8_lossy(&off.stdout).contains("no audit files under"));

    for args in [&[][..], &["--json"][..]] {
        let on = check(args);
        let stderr = String::from_utf8_lossy(&on.stderr);
        assert_eq!(on.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains("no audit files exist"), "{args:?}: {stderr}");
    }
    let v: serde_json::Value = serde_json::from_slice(&check(&["--json"]).stdout).unwrap();
    assert_eq!(v, serde_json::json!({"reports": [], "dropped_writes": []}));

    let today = darkmux_flow::day_utc_now();
    fs::create_dir_all(home.path().join("flows")).unwrap();
    let breadcrumb = format!("{{\"ts\":\"{today}T00:00:00Z\",\"action\":\"audit.write_failed\",\"category\":\"audit\",\"level\":\"error\"}}\n");
    fs::write(home.path().join("flows").join(format!("{today}.jsonl")), breadcrumb).unwrap();
    let dropped = check(&[]);
    assert_eq!(dropped.status.code(), Some(3), "a dropped write is an incomplete trail: {}", String::from_utf8_lossy(&dropped.stderr));
}

/// Why: #3650.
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

/// Why: #2093.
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

/// Every subprocess inherits this process's env, so an unrestored variable makes later tests order-dependent.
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

/// Why: #3467.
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

/// Spawns the real verb: the serve-side twin stays green if the verb computes its own list. Why: #1905.
#[test]
#[serial_test::serial]
fn run_list_binary_agrees_with_the_shared_union_it_calls() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let lab = TempDir::new().unwrap();
    let crew = TempDir::new().unwrap();

    // One marker file makes this a lab run, so the two lists cannot agree by both being empty.
    let run_dir = lab.path().join("case-a/run1");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(run_dir.join("scores.json"), r#"{"cases":[]}"#).unwrap();

    // A second kind, so a filter that dropped missions fails. A "dispatch" id would read as a crew of one (#1509).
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

    // The in-process half would otherwise read the developer's real missions.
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

/// Why: #2902.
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

    let out = run(&["run", "list", "--usage", "--all"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("TOKENS"), "{text}");
    assert!(text.contains("1.29k"), "{text}");
    assert!(text.contains("usage since ") && text.contains("the default 14-day window"), "{text}");
    assert!(text.contains("reported model: qwen-a-served"), "{text}");
    assert!(text.contains("1,290"), "{text}");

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
    let out = run(&["run", "list", "--json", "--since", "2999-01-01"]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["since"], "2999-01-01T00:00:00Z", "{json}");
    assert!(json.get("usage").is_none(), "{json}");
    let out = run(&["run", "list", "--since", "2999-01-01"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("no run activity since 2999-01-01T00:00:00Z"), "{text}");

    let out = run(&["run", "list", "--since", "yesterday"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--since") && err.contains("24h") && err.contains("YYYY-MM-DD"), "{err}");
}

/// Why: #3067.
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

fn write_app_repo(dir: &std::path::Path, pin_range: &str) {
    init_repo(dir);
    fs::write(
        dir.join("package.json"),
        serde_json::json!({"name": "app", "dependencies": {"@org/lib": pin_range}}).to_string(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("src")).unwrap();

    // Farther apart than twice the built-in rule's window, so these stay two sites.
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
    // An empty library surface emits no edge unit; every built-in rule excludes a `.d.ts`. Why: #1959.
    fs::write(dir.join("index.d.ts"), "export {};\n").unwrap();
    commit_all(dir, "lib: initial");
}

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

/// Why: #2430.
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
    assert!(stderr.contains("retired-kind-test.json"), "names the file: {stderr}");
    assert!(
        stderr.contains("rename `crawl.unit` to `dispatch.unit` and `crawl.summary` to `dispatch.summary`"),
        "names both replacements: {stderr}"
    );
    assert!(!home.path().join("missions").exists(), "a refused launch mints nothing");
}

/// Why: #2312.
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
    for want in ["Plan", "Crawl", "Summarize", "crawl.plan", "dispatch.unit", "dispatch.summary"] {
        assert!(stdout.contains(want), "dry run never mentioned `{want}`:\n{stdout}");
    }
    // The create-mods phase ships off, so it is pruned at mint. Why: #2302.
    assert!(
        !stdout.contains("Create mods"),
        "the create-mod task is `enabled: false`, so its phase is pruned:\n{stdout}"
    );
    assert!(
        stdout.trim_end().ends_with("[dispatch.summary]"),
        "and the default graph still ENDS at the summary, whose output is the close payload:\n{stdout}"
    );
    assert!(!workdir.path().join("missions").exists(), "a dry run mints nothing");
}

/// A user-tier copy is how an operator enables it. Why: #2302.
#[test]
fn crawl_dry_run_shows_the_create_mod_template_when_a_user_tier_copy_enables_it() {
    let workdir = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    let lib = workdir.path().join("lib");
    write_app_repo(&app, "^1.0.0");
    write_lib_repo(&lib, "1.2.0");
    let spec_path = workdir.path().join("workspace.json");
    write_workspace_spec(&spec_path, workdir.path(), &app, &lib);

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
    assert_ne!(all_out, one_out, "`--param rules=` must change the minted graph");
}

/// Why: #3631.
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

#[test]
fn review_dry_run_accepts_declared_rules_and_an_empty_selection() {
    for rules in ["swallowed-error,test-gap", ""] {
        let home = TempDir::new().unwrap();
        let workdir = TempDir::new().unwrap();
        let out = review_launch_with_rules(&home, &workdir, rules, true);
        assert!(out.status.success(), "rules={rules:?}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// A config name the launcher does not know: the flag is honored, not the id. Why: #2310.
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
            // A step must reference `live_flag`, or the launch is refused for an unused input. Why: #2402.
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

/// Why: #2355.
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

/// Why: #2355.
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

/// Why: #2355.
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

/// Why: #2355.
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

/// `tag` is declared, optional and never set. Why: #2355.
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

/// Why: #2355.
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

/// Why: #2355.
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

/// Covers the declared plan steps and the grown unit steps. Why: #2310.
#[test]
fn review_real_launch_leaves_no_literal_braces_in_any_minted_step_config() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let app = workdir.path().join("app");
    write_app_repo(&app, "^1.0.0");
    // The diff's added lines are exactly the tree's content, so the tree-agreement check passes.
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
            // Keyed on `kind`: a minted id carries the phase id as its prefix.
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

/// Proves the wiring and an honest `degraded` mode, not model behavior: the stub's reply fails the unit step.
/// Why: #2357.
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
    // The stubbed `lms` gives the unit a non-JSON reply, so its step errors: degraded, not noop. Why: #2310.
    assert_eq!(payload["mode"], serde_json::json!("degraded"), "{payload}");
    let body = payload["review"]["body"].as_str().unwrap();
    assert!(body.contains("Did not finish:") && body.contains("unit-swallowed-error"), "{payload}");

    // A degraded run whose delivery succeeded exits 0; only a failed `outcome_from` step exits 1. Why: #2310.
    assert_eq!(out.status.code(), Some(0), "{combined}");
    let close = flow_actions(&flows)
        .into_iter()
        .find(|r| r["action"] == serde_json::json!("mission.close"))
        .expect("a mission close record");
    // `outcome_from` promotes the deliver step's output, so it must emit the verdict, not a path. Why: #2310.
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

/// Why: #2310.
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

/// Why: #2310.
#[test]
fn review_real_launch_survives_a_plan_phase_error_and_still_delivers() {
    let workdir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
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

    let mission_dir = one_mission_dir(&home);
    let mission_id = mission_dir.file_name().unwrap().to_string_lossy().to_string();
    let review_phase = phase_record(&mission_dir, &format!("{mission_id}-review"));
    assert_eq!(
        review_phase["status"],
        serde_json::json!("abandoned"),
        "a phase whose grow producer errored must close Abandoned, not Complete: {review_phase}"
    );
    // Why: #4039.
    let envelope: serde_json::Value = serde_json::from_str(&fs::read_to_string(mission_dir.join("envelope.json")).unwrap()).unwrap();
    let listed = envelope["phases"].as_array().unwrap().iter().find(|p| p["phase_id"] == review_phase["id"]);
    assert_eq!(listed.map(|p| &p["outcome"]), Some(&"abandoned".into()), "{envelope}");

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
    // `producer_status` is the `NodeStatus` wire vocabulary; `source` is a step id, never a host path. Why: #2310.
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
    // `procedural.noop` stands in for the unit dispatch, so no model runs. Why: #2301.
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

    // Unless the config declares and wires `no_fetch`, the param is a silent no-op. Why: #2310.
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

/// Why: #2302.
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

/// The finding store is empty on purpose: `brief_refs` refuses an unknown key before any model work. Why: #2302.
#[test]
#[serial_test::serial]
fn a_template_grows_one_dispatch_per_finding_carrying_its_key_in_brief_refs() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let findings = TempDir::new().unwrap();

    // The envelope shape `dispatch.summary` writes.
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

    // Never called: an endpoint profile keeps the scheduler from making a model resident.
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


/// Three shapes: a call with an emission, the old `report_finding` name, one with no `emitted`. Why: #2265.
fn write_finding_day_file(flows: &std::path::Path) {
    fs::create_dir_all(flows).unwrap();
    // `mission_id` is top-level on a flow record, never inside `context`. Why: #2288.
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
        // A runtime older than flow schema 1.33.0 wrote no `emitted` key.
        rec("2026-09-03T03:00:00Z", "sess-c", "create_finding", 3, "crawl-1", None),
    ];
    fs::write(flows.join("2026-09-03.jsonl"), lines.join("\n") + "\n").unwrap();
}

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

    let out = dm(&["finding", "sync", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: serde_json::Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout))
        .expect("finding sync --json emits JSON");
    assert_eq!(v["created"], 2, "got: {v}");
    assert_eq!(v["present"], 0, "got: {v}");
    assert_eq!(v["skipped_no_emission"], 1, "the pre-1.33.0 call cannot become a record: {v}");
    assert_eq!(v["scanned"], 3, "got: {v}");

    assert!(home.path().join("findings/sess-a/1/finding.json").exists());
    assert!(home.path().join("findings/sess-b/2/finding.json").exists());
    assert!(!home.path().join("findings/sess-c").exists());

    // `sync` races the live tailer by design, so a second pass must add nothing. Why: #2265.
    let out = dm(&["finding", "sync", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(v["created"], 0, "a second sync must create nothing: {v}");
    assert_eq!(v["present"], 2, "got: {v}");

    let out = dm(&["finding", "sync"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no emission"), "human output must name the skip: {stdout}");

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

    assert_eq!(arr[0]["mission_id"], "crawl-1", "got: {v}");
    assert_eq!(arr[0]["phase_id"], "crawl-1-crawl", "got: {v}");
    assert!(
        arr[0]["context"].get("mission_id").is_none(),
        "the launcher's context stays verbatim — no mission injected into it: {v}"
    );

    // Why: #2288.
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

    assert!(
        mission_ids(&["finding", "list", "--mission", "crawl-1", "--rule", "no-such-rule", "--json"]).is_empty(),
        "filters compose: crawl-1 has no finding under that rule"
    );

    let out = dm(&["finding", "list", "--mission", "no-such-mission"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no findings match"), "got:\n{stdout}");
    assert!(
        !stdout.contains("finding sync"),
        "the store is NOT empty — do not tell the operator to sync: {stdout}"
    );

    let out = dm(&["finding", "sync", "--since", "last-tuesday"]);
    assert_ne!(out.status.code(), Some(0), "a non-date --since must not exit clean");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("YYYY-MM-DD"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Planted at the escaped path, so the refusal is what stops the read, not an absent file.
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

    let out = dm(&["finding", "list", "--mission", "crawl-1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("crawl-1"), "the mission is shown: {stdout}");

    let out = dm(&["finding", "list", "--rule", "nope", "--json"]);
    let v: serde_json::Value =
        serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert!(v["findings"].as_array().unwrap().is_empty(), "got: {v}");

    let out = dm(&["finding", "show", "sess-a/1"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("sess-a/1"), "got:\n{stdout}");
    assert!(stdout.contains("a.ts"), "the emission is shown: {stdout}");
    assert!(stdout.contains("crawl-1"), "show names the mission: {stdout}");
    assert!(!stdout.contains("sess-b"), "show is ONE record: {stdout}");

    let out = dm(&["finding", "show", "sess-a/99"]);
    assert_eq!(out.status.code(), Some(1), "a missing finding exits 1");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("sess-a/99"), "the message names the key: {stderr}");
}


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

    assert!(dm(&["finding", "sync"]).status.success());

    let out = dm_stdin(
        &["mod", "create", "--by", "sonnet", "--for", "sess-a/1", "--kit", "-"],
        "rename the predicate, then add a test\n",
    );
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    // stdout is the key alone, so `$(...)` captures it; everything else goes to stderr. Why: #2265.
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
    assert_eq!(rec["kit"], "rename the predicate, then add a test\n");
    assert_eq!(rec["context"]["findings"][0]["mission_id"], "crawl-1");
    assert_eq!(rec["context"]["findings"][0]["emitted"]["file"], "a.ts");

    let src = home.path().join("src");
    fs::create_dir_all(&src).unwrap();
    // Duplicate keys and an integer past f64: neither survives a parse and re-serialize.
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

    let out = dm_stdin(
        &["mod", "create", "--by", "kain", "--for", "sess-a/1", "--kit", "-"],
        "just add a comment",
    );
    let key_a2 = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert_ne!(key_a, key_a2, "the key is MINTED per mod — the second must not overwrite the first");
    assert!(home.path().join("mods").join(&key_a).join("mod.json").exists());
    assert!(home.path().join("mods").join(&key_a2).join("mod.json").exists());

    // Why: #2386.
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
    // Compared as values: this pins the field set, not the formatting.
    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&path_j).unwrap()).unwrap();
    assert_eq!(v["record"], on_disk, "the printed record has the stored record's fields");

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

    let out = dm_stdin(&["mod", "create", "--by", "kain", "--for", "no-slash", "--kit", "-"], "x");
    assert_ne!(out.status.code(), Some(0), "an unaddressable --for must not be stored");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("finding key"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = dm(&["mod", "create", "--by", "kain"]);
    assert_ne!(out.status.code(), Some(0), "a mod needs a kit or an attachment");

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
    assert_eq!(
        keys(&["mod", "list", "--for", "sess-a/01", "--json"]),
        for_a,
        "a non-canonical query returns exactly what the canonical one does"
    );
    let out = dm(&["mod", "list", "--for", "no-slash", "--json"]);
    assert_ne!(out.status.code(), Some(0), "an unaddressable --for must not exit clean");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("finding key"),
        "the error names the shape: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(keys(&["mod", "list", "--for", "sess-b/2", "--json"]), vec![key_b.clone()]);
    assert_eq!(keys(&["mod", "list", "--mission", "crawl-2", "--json"]), vec![key_b.clone()]);
    assert_eq!(keys(&["mod", "list", "--mission", "crawl-1", "--json"]).len(), 3);
    assert!(
        !keys(&["mod", "list", "--mission", "crawl-1", "--json"]).contains(&key_z),
        "a mod whose finding is not in the store belongs to no mission"
    );
    assert!(keys(&["mod", "list", "--mission", "no-such-mission", "--json"]).is_empty());
    assert!(keys(&["mod", "list", "--for", "sess-nope/1", "--json"]).is_empty());

    let out = dm(&["mod", "list", "--for", "sess-nope/1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("no mods match — 6 in the store"), "got:\n{stdout}");
    assert!(!stdout.contains("mod create"), "the store is NOT empty: {stdout}");

    let out = dm(&["mod", "list", "--for", "sess-a/1"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rename the predicate"), "the raw kit is previewed: {stdout}");
    assert!(stdout.contains("sess-a/1"), "the `for` keys are shown: {stdout}");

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
    assert!(stdout.ends_with("}\n"), "the kit's own bytes end the output: {stdout:?}");
    assert!(!stdout.contains(&key_a), "show is ONE record: {stdout}");

    let out = dm(&["mod", "show", "mod-nope"]);
    assert_eq!(out.status.code(), Some(1), "a missing mod exits 1");
    assert!(String::from_utf8_lossy(&out.stderr).contains("mod-nope"), "the message names the key");

    // Planted at the escaped path, so the refusal is what stops the read, not an absent file.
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

    let out = dm(&["finding", "show", "sess-a/1"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\nmods\n"), "the section is present: {stdout}");
    assert!(
        stdout.contains(&key_a) && stdout.contains(&key_a2) && stdout.contains(&key_pad),
        "every mod naming this finding is listed, canonicalized one included: {stdout}"
    );
    assert!(!stdout.contains(&key_b), "only the mods naming THIS finding: {stdout}");
    let on_disk = fs::read_to_string(home.path().join("findings/sess-a/1/finding.json")).unwrap();
    assert!(!on_disk.contains("mod-"), "the finding record is never rewritten: {on_disk}");

    let out = dm(&["finding", "show", "sess-b/2"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(&key_b), "sess-b/2's own mod is listed: {stdout}");
    let out = dm(&["finding", "list", "--json"]);
    assert!(out.status.success(), "the finding verbs still read the store unchanged");
}

/// Why: #2265.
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
    assert!(stdout.ends_with("apply mod.diff\n"), "got: {stdout:?}");
}

/// Why: #2299.
#[test]
fn mission_launch_prunes_disabled_steps_at_mint_and_reports_them() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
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

// These run the real `mission status`: the unit tests hand-type the values `run()` computes. Why: #2682.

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

/// A mission parked at a sign-off gate looks like this too, so the board stays silent
/// although `run list` reads it as abandoned. Why: #2682.
#[test]
fn mission_status_running_phase_with_no_dispatch_ever_stays_silent() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap(); // deliberately left empty
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_running_mission(home.path(), "never-dispatched-e2e", "p1", now - 25 * 60);

    // A 60s timeout makes the staleness budget 120s, whatever the environment sets.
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

/// Why: #2682.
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

/// Why: #2682.
#[test]
fn mission_status_stale_session_with_no_terminal_drifts_and_renders_for_a_human() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    write_running_mission(home.path(), "stale-session-e2e", "p1", now - 25 * 60);

    // A fixed past stamp, so no run lands on the wrong side of a UTC midnight.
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

/// Why: #2682.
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

    // Control: the same closed mission with its phase reconciled draws no drift.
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

/// Why: #2682.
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

    // Control: one completed phase moves the mission to the other rule, and the two never both fire.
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


fn grow_fixture(units_json: &str, config_extra: &str) -> (TempDir, TempDir, std::path::PathBuf) {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
    let plan_path = home.path().join("plan.json");
    fs::write(&plan_path, units_json).unwrap();

    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    // `procedural.shell`'s stdout is its output: here a path to a JSON file, the producer contract. Why: #2300.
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
    flow_records_in(flows.path())
}

fn flow_records_in(flows: &std::path::Path) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for entry in fs::read_dir(flows).into_iter().flatten().filter_map(|e| e.ok()) {
        let Ok(text) = fs::read_to_string(entry.path()) else { continue };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
                out.push(v);
            }
        }
    }
    out
}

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
    let mission_id = dir.file_name().unwrap().to_string_lossy().to_string();
    let grown_phase = format!("{mission_id}-units");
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
    assert!(
        !dir.join("tasks").join(&grown_phase).join("unit-task.json").is_file(),
        "the `grow` template must not be minted as a task of its own"
    );

    // A phase record names its tasks: declared ids at mint, grown ids at the boundary. Why: #2300.
    let plan_phase = phase_record(&dir, &format!("{mission_id}-plan"));
    assert_eq!(
        plan_phase["task_ids"],
        // Mint rewrites the `plan` prefix of `plan-task` to the real phase id.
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

    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("graph-report.json")).unwrap()).unwrap();
    let grown = report["grown"].as_array().expect("graph-report has a `grown` section");
    assert_eq!(grown.len(), 1, "report: {report}");
    assert_eq!(grown[0]["from"], serde_json::json!("plan-task"));
    assert_eq!(grown[0]["task_template"], serde_json::json!("unit-task"));
    assert_eq!(grown[0]["items"], serde_json::json!(2));
    // `source` is the producing step's id, never a host path: it rides the fleet stream. Why: #2310.
    let grown_source = grown[0]["source"].as_str().expect("`source` is a string");
    assert!(
        !grown_source.starts_with('/') && grown_source != plan_path.display().to_string(),
        "`source` must be a step id, not a host path: {grown_source}"
    );
    assert!(grown_source.contains("plan-step"), "`source` names the producing STEP: {grown_source}");
    assert!(grown[0]["source_path"].is_null(), "the old key is renamed, not aliased");
    assert_eq!(grown[0]["minted"].as_array().unwrap().len(), 2);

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
    // A phase with no steps needs an explicit completion, or the finalize backstop abandons it. Why: #2300, #1504.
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
    // Never a silent zero-task growth: the error names the task and the path. Why: #2300.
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

/// Why: #3039.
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


/// p1 fails, p2's tasks depend back on it across the phase boundary, p3 delivers. Why: #2310.
fn fail_probe_fixture(deliver_command: &str) -> (TempDir, TempDir) {
    fail_probe_fixture_with(deliver_command, "")
}

/// `deliver_extra` is spliced into p3's `t-deliver` object, to add a `depends_on` on an earlier phase.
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

/// `t-forward` waits on an error that `t-late` never has, so it is abandoned with nothing errored. Why: #2310.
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

/// `n-handler` runs only on an error `m-ok` never has, so what depends on it can never start. Why: #3742.
fn launch_undelivered(deliver: &str, phases: &str) -> (Option<i32>, serde_json::Value, BTreeMap<String, (String, String)>) {
    let (home, flows) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    let config_dir = home.path().join("mission-configs");
    fs::create_dir_all(&config_dir).unwrap();
    let config = format!(r#"{{"id":"und","name":"Und","schema_version":"3.4","outcome_from":"{deliver}","phases":{phases}}}"#);
    fs::write(config_dir.join("und.json"), config).unwrap();
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .args(["mission", "launch", "und"])
        .output()
        .unwrap();
    let dir = one_mission_dir(&home);
    let envelope = serde_json::from_str(&fs::read_to_string(dir.join("envelope.json")).unwrap()).unwrap();
    (out.status.code(), envelope, probe_steps(&dir))
}

const UNDELIVERED_REST: &str = r#"
    { "id": "m-ok", "steps": [{ "id": "s-ok", "kind": "procedural.noop", "config": {} }] },
    { "id": "n-handler", "depends_on": ["m-ok"], "run_on": ["error"],
      "steps": [{ "id": "s-handler", "kind": "procedural.noop", "config": {} }] }"#;

fn deliver_task(id: &str) -> String {
    format!(
        r#"{{ "id": "{id}", "depends_on": ["n-handler"],
              "steps": [{{ "id": "s-deliver", "kind": "procedural.noop", "config": {{}} }}] }}"#
    )
}

/// Why: #3742.
#[test]
fn a_mission_that_never_delivered_exits_1_however_its_task_ids_sort() {
    for deliver in ["a-deliver", "z-deliver"] {
        let phases = format!(r#"[{{ "id": "p1", "tasks": [{UNDELIVERED_REST}, {}] }}]"#, deliver_task(deliver));
        let (code, envelope, steps) = launch_undelivered(deliver, &phases);
        assert_eq!((code, &envelope["status"]), (Some(1), &serde_json::json!("error")), "{deliver}: {envelope}");
        let (status, why) = &steps["s-deliver"];
        assert_eq!(status, "abandoned", "{deliver}");
        assert!(why.starts_with("dependency `n-handler` ended Abandoned"), "{deliver}: {why}");
    }
}

/// The sweep covers one phase's tasks, so this delivery is still planned when the run ends. Why: #3742.
#[test]
fn a_delivery_waiting_on_a_later_phase_that_never_ran_exits_1() {
    let phases = format!(
        r#"[{{ "id": "p1", "tasks": [{}] }}, {{ "id": "p2", "tasks": [{UNDELIVERED_REST}] }}]"#,
        deliver_task("a-deliver")
    );
    let (code, envelope, _) = launch_undelivered("a-deliver", &phases);
    assert_eq!((code, &envelope["status"]), (Some(1), &serde_json::json!("error")), "{envelope}");
}

/// Why: #2310.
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

/// Why: #2310.
#[test]
fn fail_probe_cross_phase_cascade_and_run_on_error() {
    let (home, flows) = fail_probe_fixture("true");
    let out = launch_fail_probe(&home, &flows);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (_dir, _mid, _mission, _phases) = probe_mission_and_phases(&home);
    let steps = probe_steps(&one_mission_dir(&home));

    assert_eq!(steps["s-fail"].0, "error", "steps: {steps:#?}");
    assert_eq!(steps["s-dep2"].0, "complete", "s-dep2 must run\n{stdout}\n{stderr}");
    assert_eq!(
        steps["s-chain-err"].0, "complete",
        "t-chain-err must run once its own run_on-error dependency reaches a terminal \
         status\nsteps: {steps:#?}\n{stdout}\n{stderr}"
    );
    // Abandoned by the phase-exit sweep: the cascade never covers an errored task's own later steps. Why: #2310.
    assert_eq!(steps["s-after"].0, "abandoned", "steps: {steps:#?}");
    assert!(
        steps["s-after"].1.contains("s-fail"),
        "the stranded step must name its own task's failure: {:?}",
        steps["s-after"].1
    );

    for id in ["s-dep", "s-chain"] {
        assert_eq!(steps[id].0, "abandoned", "{id} must be Abandoned\nsteps: {steps:#?}");
        assert!(
            steps[id].1.contains("s-fail"),
            "{id}'s output must name the originating step: {:?}",
            steps[id].1
        );
    }
}

/// Why: #2310, #2352.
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

/// Why: #2310.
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
        // `Degraded` persists as `Complete`: `PhaseStatus` has no third terminal. Why: #2406.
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
    assert_eq!(phases.get("p1").map(String::as_str), Some("abandoned"), "{phases:#?}");
    // p2 is a real mix: two steps completed, the cascade abandoned two. Why: #2406.
    let p2_outcome = envelope["phases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["phase_id"].as_str().unwrap().ends_with("-p2"))
        .and_then(|p| p["outcome"].as_str())
        .unwrap();
    assert_eq!(p2_outcome, "degraded", "p2 has 2 complete + 2 abandoned steps — a mix, not a clean abandon");
    assert_eq!(phases.get("p2").map(String::as_str), Some("complete"), "{phases:#?}");

    // The step-level drift rules are what make a clean board evidence here. Why: #2310.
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

/// The residue a killed run leaves: a `Planned` step under a finalized mission. Why: #2310.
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

/// Why: #2310.
#[test]
#[ignore = "needs fix-loop packet D: procedural.shell bounded deadline + child registration (S4-4)"]
fn hung_shell_step_is_bounded_and_the_board_names_what_the_kill_left() {
    let (home, flows) = fail_probe_fixture("sleep 600");
    let out = darkmux_cmd()
        .env("DARKMUX_HOME", home.path())
        .env("DARKMUX_FLOWS_DIR", flows.path())
        .env("DARKMUX_LMS_BIN", "/usr/bin/true")
        .env("DARKMUX_STEP_EXEC_TIMEOUT_SECONDS", "2")
        .args(["mission", "launch", "fail-probe"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("timeout") || stderr.contains("deadline"),
        "the hung step must be killed at its deadline and say so, got:\n{stderr}"
    );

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

/// Why: #2310.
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
    // The exit code derives from the run status, so the envelope must say `error` too. Why: #3039.
    let envelope: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(one_mission_dir(&home).join("envelope.json")).unwrap()).unwrap();
    assert_eq!(
        envelope["status"],
        serde_json::json!("error"),
        "a failed delivery is an error in the envelope too: {envelope}"
    );
}

/// Why: #2310.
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
    // The cascade's origin text travels through `t-dep`, two hops and two phases from `s-fail`.
    assert!(
        steps["s-deliver"].1.contains("s-fail"),
        "the delivery task must receive the ORIGINATING failure's reason as its input, \
         got {:?}",
        steps["s-deliver"].1
    );
    let live: Vec<_> = steps
        .iter()
        .filter(|(_, (status, _))| status == "planned" || status == "running")
        .collect();
    assert!(live.is_empty(), "terminal mission still holds non-terminal steps: {live:#?}");
}

// `depends_on` ids are document-wide, so a p1 task may name a p2 task. Why: #2310.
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

/// Persisting every step at mint must not leave a `Planned` one behind. Why: #2310.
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

/// Both seats do the same job, so a divergence would give `mods.gate` two kit specifications. Why: #2391, #2395.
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
    // Only the endpoint seat's template carries it; one on the wait would mean a local seat came back. Why: #2310.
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
    // On the step itself: `grow.config` also reaches the gate step.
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
        // Expanded where the dispatch's sandbox sees the workdir. Why: #3112.
        "mounted at `${WORKSPACE_ROOT}/<source>`",
        "A diff written into your reply is not a mod",
    ] {
        assert!(crawl.contains(needle), "the message must name the kit shape ({needle:?}):\n{crawl}");
    }
}


#[test]
fn review_ships_both_mod_seat_templates_and_validates_clean() {
    let cfg: darkmux_crew::mission_config::MissionConfig =
        serde_json::from_str(include_str!("../templates/builtin/mission-configs/review.json"))
            .expect("review.json parses");
    let findings = cfg.validate(&[]);
    assert!(findings.is_empty(), "review as shipped must validate clean: {findings:?}");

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
    // On the step, not in `grow.config`, which also reaches the gate step and would be refused there.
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
    let wait_default = cfg
        .inputs
        .iter()
        .find(|i| i.name == "mod_wait_seconds")
        .and_then(|i| i.default.clone());
    assert_eq!(wait_default, Some(serde_json::json!("0")), "the wait's `0 = skip` default is untouched");
}

/// Why: #2395.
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

    // Never called: every test using this fixture stops at the dry run.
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
    // Only the wait step uses `procedural.shell`, so its absence proves the wait was pruned.
    assert!(
        !stdout.contains("procedural.shell"),
        "the wait template is pruned at mint, so no wait step is drawn:\n{stdout}"
    );
    assert!(!fx.home.path().join("missions").exists(), "a dry run mints nothing");
}

/// Never a silent fallback to the default profile: the operator asked for a cloud seat. Why: #44.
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
    assert!(
        !out.status.success() && !stderr.contains("falling back"),
        "a fallback is exactly what this refuses to do: {stderr}"
    );
}

/// Control: the check above must not refuse every launch.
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


/// The shipped command text, unchanged, so editing the config changes what these tests run. Why: #2310.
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
    // Set as the step's `env` sets them: quoted, ahead of the unchanged command text. Why: #3074.
    format!("export DARKMUX_FINDING_KEY='{finding_key}' DARKMUX_MOD_WAIT_SECONDS='{bound}'\n{raw}")
}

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
            // These fixtures never store the finding. Why: #2386.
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
// The child is a shell, but its script runs darkmux, which inherits the shell's environment.

fn run_wait_command(home: &std::path::Path, command: &str) -> std::process::Output {
    // Neutralize first: it clears the root the caller pins below. Why: #2710.
    let mut cmd = std::process::Command::new("sh");
    neutralize_state_vars(&mut cmd);
    let child_home = isolated_roots().0;
    // The grandchild is darkmux, so it builds darkmux temp paths. Why: #2707.
    pin_child_tmpdir(&mut cmd, &child_home);
    cmd.arg("-c")
        .arg(command)
        .env("HOME", child_home)
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_BIN", darkmux_bin_path());
    cmd.output().expect("the wait command runs")
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

/// Why: #2393.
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
    // An unattended run has no session to write the mod, so the default is not to wait. Why: #2310.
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
    // On the wait step: `grow.config` also reaches the gate step, which refuses these keys.
    let wait_config = &task["steps"][0]["config"];
    let command = wait_config["command"].as_str().unwrap();
    let env = &wait_config["env"];
    assert_eq!(env["DARKMUX_FINDING_KEY"], serde_json::json!("{{item.key}}"), "{env}");
    assert_eq!(env["DARKMUX_MOD_WAIT_SECONDS"], serde_json::json!("{{mod_wait_seconds}}"), "{env}");
    for needle in ["$DARKMUX_FINDING_KEY", "$DARKMUX_MOD_WAIT_SECONDS", "mod list --for", "DARKMUX_BIN"] {
        assert!(command.contains(needle), "the wait command must name {needle:?}:\n{command}");
    }
}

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

/// Declining to write a mod is a correct outcome, so an expired wait is not an error. Why: #2393.
/// The store holds a mod for another finding, so a dropped `--for` filter fails here.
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

fn run_wait_command_with_bin(
    home: &std::path::Path,
    command: &str,
    darkmux_bin: &str,
) -> std::process::Output {
    // Neutralize first, then pin. Why: #2710.
    let mut cmd = std::process::Command::new("sh");
    neutralize_state_vars(&mut cmd);
    let child_home = isolated_roots().0;
    // Why: #2707.
    pin_child_tmpdir(&mut cmd, &child_home);
    cmd.arg("-c")
        .arg(command)
        .env("HOME", child_home)
        .env("DARKMUX_HOME", home)
        .env("DARKMUX_BIN", darkmux_bin);
    cmd.output().expect("the wait command runs")
}

// ===== DARKMUX-SPAWN-HELPERS: END (#2710) ============================

/// Why: #2552.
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
    // 127 is the shell's "command not found", which a flattened `exit 1` would lose.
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

/// The stub exits 42 because the real failure is 1, which a hardcoded `exit 1` would match. Why: #2552.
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

/// Only stdout is searched for the key: stderr can hold wrapper or loader noise. Why: #2581.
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

/// Zero means do not wait, not one probe without a sleep. Why: #2310.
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

/// Why: #2310.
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

/// Disk says `complete` for a degraded phase, so the board must read the envelope. Why: #2406.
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


/// A peer is faked as local flow records with a foreign machine id; no test contacts one. Why: #1711.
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
    // `mission status` reads only the last 14 days of flow, so a fixed date would age out. Why: #2894.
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

/// Howard Hinnant's `civil_from_days`, to avoid a date crate.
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
    assert_eq!(utc_day_and_ts(1_789_002_000), ("2026-09-10".into(), "2026-09-10T01:00:00Z".into()));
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

    // A mission seen only on the fleet must never be merged in as if owned here. Why: #1711.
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
    // A silent peer is not abandoned, which this board cannot know, and not running. Why: #1711.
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
    assert!(out.status.success());
}

#[test]
fn mission_status_degrades_legibly_when_the_fleet_stream_could_not_be_read() {
    // A refused loopback connection stands in for an unreachable fleet. Why: #1711.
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
    // Why: #1711.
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

/// A mission with no local record but this machine's own id is an orphan, not a peer. Why: #1711.
#[test]
fn mission_status_never_labels_a_same_machine_orphan_as_observed_on_the_fleet() {
    let home = TempDir::new().unwrap();
    let flows = TempDir::new().unwrap();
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

/// Presence is the assertion: an unstamped run omits `wall_ms` from the envelope. Why: #2678.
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

    // The bound rejects a clock reading stamped as a duration.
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

/// `--json` is a contract, so the whole document is pinned, not single fields.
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
    // `gather_ms` is a wall-clock reading, so only its presence and type are pinned.
    let clock_free = |mut v: serde_json::Value| {
        each_gather_ms(&mut v, &mut |x| {
            assert!(x.is_u64(), "gather_ms is a whole number of ms: {x}");
            *x = 0.into();
        });
        v
    };
    // Stands in for a slow runner, whose reading the comparison must ignore.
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

/// The lifecycle record is the marker the scanner looks for.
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

/// Why: #2494.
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


/// The in-process conformance test cannot show that each entry point calls the preflight. Why: #2947.
/// The child's search path is empty, so a missing preflight still reaches no model.
#[test]
fn every_enum_setting_is_refused_by_every_cli_entry_point_that_consumes_it() {
    use darkmux_types::config_enum::{Scope, ENUM_SETTINGS};
    let empty_path = TempDir::new().unwrap();
    let mut exercised = 0;
    for s in ENUM_SETTINGS {
        // A test build's child reads no config.json (#811): `both_dispatch_primitives_refuse_bad_enum_config_first`,
        // `lab_run_refuses_…` and `a_launch_refuses_…` set such a setting in-process.
        let Some(var) = s.env else { continue };
        for scope in s.scopes {
            let cases: &[&[&str]] = match scope {
                // `--skip-preflight` skips the daemon probe, never the bad-config refusal.
                Scope::Dispatch => &[
                    &["dispatch", "code-reviewer", "hello"],
                    &["dispatch", "--skip-preflight", "code-reviewer", "hello"],
                ],
                Scope::MissionLaunch => &[&["mission", "launch", "review", "--dry-run"]],
                Scope::LabRun => &[&["lab", "run", "quick-q"]],
                // A verb that submits work is refused at its own scope; darkmux-fleet's `configured_provider` test covers this one.
                Scope::FleetSubmission => continue,
                // Binds a port; covered in-process by
                // `the_serve_preflight_refuses_a_bad_fleet_listener_enum`.
                Scope::Serve => continue,
                // Binds a port; covered by `every_enum_setting_obeys_the_rule_on_every_surface`
                // and `clients_remote_is_read_at_the_start_and_a_bad_value_refuses`.
                Scope::ClientServe => continue,
            };
            for args in cases {
                let mut cmd = darkmux_std_cmd();
                cmd.env("PATH", empty_path.path()).env(var, "zz-bad-env").args(*args);
                let roots: Vec<std::path::PathBuf> = cmd
                    .get_envs()
                    .filter(|(k, _)| *k == "HOME" || *k == "DARKMUX_HOME")
                    .filter_map(|(_, v)| v.map(std::path::PathBuf::from))
                    .collect();
                assert_eq!(roots.len(), 2, "the spawn helper no longer sets both roots");
                let out = cmd.output().unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(!out.status.success(), "{args:?} with {var}=zz-bad-env succeeded: {stderr}");
                // The entry point's own label: a refusal from deeper down would mean it minted first.
                let lead = format!("{}: refusing to start: bad config", scope.label());
                assert!(
                    stderr.contains(&lead) && stderr.contains("`zz-bad-env`"),
                    "{args:?} did not refuse at its own preflight ({lead}) for {var}: {stderr}"
                );
                assert!(stderr.contains(var), "{args:?}: the refusal must name {var}: {stderr}");
                for (t, _) in s.values {
                    assert!(stderr.contains(t), "{args:?}: valid value `{t}` missing: {stderr}");
                }
                // A process-start liveness marker is the only file a refused run may leave.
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

/// The registry a step names is checked before the dry run and the mint, like the default one. Why: #3771.
#[test]
fn a_bad_registry_named_by_a_step_is_refused_before_anything_is_minted() {
    let (_, root) = isolated_roots();
    let registry = |name: &str, policy: &str| {
        let path = root.join(name);
        let text = format!(
            r#"{{"profiles":{{"p":{{"models":[{{"id":"m","n_ctx":4096}}]}}}},
                "endpoints":{{"azure":{{"url":"https://h.example/v1","limits":{{"policy":"{policy}","window":{{"period":"1d","tokens":5}}}}}}}}}}"#
        );
        fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    let (bad, good) = (registry("bad.json", "stop"), registry("good.json", "warn"));
    let dispatch = |config_path: &str| serde_json::json!({"role_id": "scout", "message": "hi", "config_path": config_path});
    let step = |config: serde_json::Value| serde_json::json!([{"id": "s", "kind": "dispatch.internal", "config": config}]);
    let noop = serde_json::json!([{"id": "s0", "kind": "procedural.noop", "config": {}}]);
    let mission = |id: &str, tasks: serde_json::Value| {
        let doc = serde_json::json!({
            "id": id, "name": id, "schema_version": "1.0",
            "inputs": [{"name": "registry", "required": false}],
            "phases": [
                {"id": "first", "tasks": [{"id": "plan", "steps": noop}]},
                {"id": "then", "tasks": tasks},
            ],
        });
        fs::create_dir_all(root.join("mission-configs")).unwrap();
        fs::write(root.join("mission-configs").join(format!("{id}.json")), doc.to_string()).unwrap();
    };
    mission("by-param", serde_json::json!([{"id": "t", "steps": step(dispatch("{{registry}}"))}]));
    mission("by-grow", serde_json::json!([{
        "id": "t",
        "grow": {"from": "plan", "items": "items", "id": "{{item.id}}", "config": {"config_path": bad}},
        "steps": step(serde_json::json!({"role_id": "scout", "message": "hi"})),
    }]));
    let launch = |args: &[&str]| {
        let out = darkmux_std_cmd().env("DARKMUX_HOME", &root).args(["mission", "launch"]).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    let param = format!("registry={bad}");
    for args in [&["by-param", "--param", &param, "--dry-run"][..], &["by-param", "--param", &param], &["by-grow", "--dry-run"]] {
        let (ok, stderr) = launch(args);
        assert!(!ok && stderr.contains("mission launch: refusing to start: bad config"), "{args:?}: {stderr}");
        assert!(stderr.contains("endpoints.azure.limits.policy") && stderr.contains("bad.json"), "{args:?} names the file and key: {stderr}");
        assert!(!root.join("missions").exists(), "{args:?} minted a mission");
    }
    for args in [&["by-param", "--param", &format!("registry={good}"), "--dry-run"][..], &["by-param", "--dry-run"]] {
        let (ok, stderr) = launch(args);
        assert!(ok, "{args:?}: {stderr}");
    }
}

/// Why: #2902.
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
    // A quoted number makes the whole value unreadable: refused, never run as no budget. Why: #2902.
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
    // Control: a registered policy passes the preflight; the command then fails for other reasons.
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

/// Why: #3035.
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

/// Why: #3035.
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

#[test]
fn a_leftover_retired_env_var_is_refused_at_preflight_naming_the_replacement() {
    let cases = [
        ("DARKMUX_CREW_DIR", "env var DARKMUX_CREW_DIR (/x) is refused: removed in 5.0"),
        // Ignoring a spend cap would remove the cap, so these refuse. Why: #3035.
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

/// Warned, not refused, because ignoring it loses nothing. Why: #3037.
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

/// The deadline is there because a daemon that does start would hang this test.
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

/// Exempt because they are how the operator finds and fixes it.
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

/// Captured stderr must stay empty: the daemon's console panel shows it as a warning. Why: #2947.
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
    // A per-item setting has no `config set` key of its own.
    for s in ENUM_SETTINGS.iter().filter(|s| !s.is_per_item()) {
        let out = darkmux_cmd().args(["config", "set", s.key]).output().unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(2), "`config set {}` with no value must exit 2", s.key);
        for (t, m) in s.values {
            assert!(stdout.contains(t) && stdout.contains(m), "`config set {}` lacks {t}: {stdout}", s.key);
        }
    }
}

/// Why: #2947.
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


const LAB_LESSON_MARKER: &str = "LABCHAR-LESSON-MARKER";

/// The stub endpoint answers every dispatch, so no model or sandbox is used.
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
    // A workload with no verify checked nothing: null, so zero tool calls read as a failure. Why: #2982.
    assert_eq!(report["verdict"], "failed", "{stdout}");
    assert_eq!(report["verify_passed"], serde_json::Value::Null, "{stdout}");
    assert!(report["run_id"].as_str().unwrap().starts_with("labchar-stub-"), "{stdout}");
    // `lab submit` refuses a run by this mark. Why: #3775.
    let manifest = lab.home.path().join("lab").join(report["run_id"].as_str().unwrap()).join("manifest.json");
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest).unwrap()).unwrap();
    assert_eq!(
        manifest["loop_changes"],
        serde_json::json!([
            "max-turns", "max-tokens", "timeout", "compact-threshold-tokens", "compact-threshold-ratio",
            "compact-strategy", "bail-after-compactions", "context-window",
        ])
    );
    assert_eq!(out.status.code(), Some(1), "{stderr}");
}

/// Said before any model call, so a batch is not spent on runs that cannot be shared. Why: #3775.
#[test]
fn lab_run_warns_when_the_evals_folder_could_not_be_shared() {
    let stub = RespondingStubServer::start();
    let lab = LabStub::new(&stub);
    let eval = lab.home.path().join("eval-fx");
    fs::create_dir_all(eval.join("eval/workloads")).unwrap();
    fs::write(eval.join(".fixture.json"), r#"{"name":"x","satisfies":"x@1","eval_dir":"eval"}"#).unwrap();
    let doc = r#"{"workload":{"id":"x","provider":"prompt","role":"pr-reviewer","prompt":"say ack","requires_fixture":"x@1"}}"#;
    fs::write(eval.join("eval/workloads/x.json"), doc).unwrap();
    assert!(std::process::Command::new("git").args(["init", "-q"]).current_dir(&eval).status().unwrap().success());
    lab.cmd().args(["lab", "fixture", "register"]).arg(&eval).assert().success();
    let run = |quiet: &[&str]| {
        let args = ["lab", "run", "x", "--profile", "stub", "--profiles-file", lab.profiles()];
        out_text(&lab.cmd().args(args).args(quiet).output().unwrap())
    };
    let (stdout, stderr) = run(&[]);
    let warned = "the eval's folder has uncommitted changes: runs from it cannot be shared with `darkmux lab submit`";
    assert!(stderr.contains(warned), "{stdout}{stderr}");
    assert_eq!(lab.run_ids().len(), 1, "a warning, never a refusal: {stdout}{stderr}");
    assert!(!run(&["-q"]).1.contains(warned), "-q prints no warnings");
}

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

fn ack_only_with_lesson(request: &str) -> String {
    if request.contains(LAB_LESSON_MARKER) { "ack" } else { "nope" }.to_string()
}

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
    let ends = "\noutcome: dispatch completed, verify passed → dispatch completed, verify failed\n";
    assert!(stdout.contains(&format!("{ends}note: the runs did not end the same way")), "{stdout}");
}

/// Why: #2986.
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
    let out = lab.cmd().args(["run", "compare", &id, &id]).output().unwrap();
    let (stdout, _) = out_text(&out);
    assert!(stdout.contains("\noutcome: error: unknown workload provider: \"no-such-provider\""), "{stdout}");
}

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
    // Each run claims its own directory, even within one second. Why: #2981.
    assert_eq!(lab.run_ids().len(), 3, "{:?}", lab.run_ids());
}

/// Why: #2982.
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

/// Why: #2462, #2982.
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

/// Without armed signal handlers the default disposition leaves the lifecycle `running`. Why: #2463.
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

fn darkmux_home_of(cmd: &std::process::Command) -> std::path::PathBuf {
    cmd.get_envs()
        .find(|(k, _)| *k == "DARKMUX_HOME")
        .and_then(|(_, v)| v.map(std::path::PathBuf::from))
        .expect("the spawn helper sets DARKMUX_HOME")
}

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

/// The warning precedes the refusal, so it must not say the variable is read as unset. Why: #3655.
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

/// The search path is empty, so an entry point that skips the gate fails without the refusal text.
#[test]
fn an_unknown_key_in_a_user_file_is_refused_by_every_consuming_entry_point() {
    let empty_path = TempDir::new().unwrap();
    // (file under the darkmux root, its text, the key path, the closest key, the entry points that consume it)
    let role = r#"{"id":"probe-role","description":"d","tool_palette":{"allow":[]},"escalation_contract":"bail-with-explanation","skils":[]}"#;
    let mission = r#"{"id":"probe-mc","name":"P","phase":[]}"#;
    let workload = r#"{"workload":{"id":"probe-wl","provider":"prompt","promt":"hi"}}"#;
    let dispatch: &[&str] = &["dispatch", "code-reviewer", "hello"];
    let launch: &[&str] = &["mission", "launch", "review", "--dry-run"];
    let lab: &[&str] = &["lab", "run", "quick-q"];
    // `config.json` is absent here: this test build reads an empty config tier. Why: #811.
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

/// A role manifest stands in for `config.json`, which this test build does not read. Why: #811.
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
        // Rows wrap to the terminal width, so whitespace is folded.
        let stdout = String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(stdout.contains("user file keys: probe-role.json"), "the row is present: {stdout}");
        assert!(stdout.contains(expect), "{expect}: {stdout}");
        assert!(stdout.contains("✓ build"), "doctor ran to completion: {stdout}");
    }
}

/// The loader would skip the bad role, and the builtin of the same id would replace it silently. Why: #2993.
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

/// The plan steps read the spec only after the mint, so the launch preflight checks it first. Why: #3953.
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

/// Why: #3038.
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

/// Why: #3035.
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

/// Repositories under one `$HOME`, with `$DARKMUX_HOME` unset as on a real machine. Why: #3800.
#[cfg(unix)]
struct LessonHome {
    _tmp: TempDir,
    root: std::path::PathBuf,
    recorded: std::cell::Cell<i64>,
}

#[cfg(unix)]
impl LessonHome {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        Self { _tmp: tmp, root, recorded: std::cell::Cell::new(0) }
    }

    fn repo(&self, rel: &str) -> std::path::PathBuf {
        let repo = self.root.join(rel);
        std::fs::create_dir_all(&repo).unwrap();
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        repo
    }

    fn git(&self, dir: &std::path::Path, args: &[&str]) {
        darkmux_types::host_git::fixture::git(dir, args);
    }

    fn output(&self, dir: &std::path::Path, args: &[&str]) -> std::process::Output {
        let mut cmd = darkmux_cmd();
        cmd.current_dir(dir).env_remove("DARKMUX_HOME").env("HOME", &self.root).args(["memory", "lesson"]).args(args);
        cmd.output().unwrap()
    }

    /// stdout and stderr of a command that must succeed.
    fn run(&self, dir: &std::path::Path, args: &[&str]) -> (String, String) {
        let out = self.output(dir, args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    }

    /// As an older darkmux did, in the folder's own store, and each at a time of its own.
    fn record_in(&self, dir: &std::path::Path, title: &str) -> std::path::PathBuf {
        let store = dir.join(".darkmux");
        let mut cmd = darkmux_cmd();
        cmd.current_dir(dir).env("DARKMUX_HOME", &store).env("HOME", &self.root);
        cmd.args(["memory", "lesson", "add", "--title", title, "--body", "b"]).assert().success();
        self.recorded.set(self.recorded.get() + 1);
        let earlier = format!("UPDATE lessons SET created_ts = {} WHERE title = '{title}'", self.recorded.get());
        self.sql(&store.join("lessons.db"), &earlier);
        store.join("lessons.db")
    }

    /// A change that no digest records, as an older darkmux makes it.
    fn sql(&self, store: &std::path::Path, sql: &str) {
        rusqlite::Connection::open(store).unwrap().execute_batch(sql).unwrap();
    }

    fn launch(&self, dir: &std::path::Path) -> std::process::Command {
        let mut cmd = darkmux_std_cmd();
        cmd.current_dir(dir).env_remove("DARKMUX_HOME").env("HOME", &self.root).args(["lab", "loop", "quick-q", "--ab"]);
        cmd
    }

    /// What work that loads lessons says as it starts.
    fn said_at_launch(&self, dir: &std::path::Path) -> String {
        String::from_utf8(self.launch(dir).output().unwrap().stderr).unwrap()
    }

    fn sh(&self, dir: &std::path::Path, line: &str) -> String {
        let bin = std::path::PathBuf::from(darkmux_cmd().get_program());
        let mut path = bin.parent().unwrap().as_os_str().to_owned();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap());
        let mut sh = std::process::Command::new("sh");
        sh.args(["-c", line]).current_dir(dir).env_remove("DARKMUX_HOME").env("HOME", &self.root).env("PATH", path);
        let out = sh.output().unwrap();
        assert!(out.status.success(), "{line}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// The titles in each tier, and the notice.
    fn listed(&self, dir: &std::path::Path) -> (Vec<String>, Vec<String>, String) {
        let (json, note) = self.run(dir, &["list", "--json"]);
        let listed: serde_json::Value = serde_json::from_str(&json).expect("stdout stays JSON");
        let titles = |tier: &str| {
            let mut titles: Vec<String> =
                listed[tier].as_array().unwrap().iter().map(|l| l["title"].as_str().unwrap().to_string()).collect();
            titles.sort();
            titles
        };
        (titles("repo"), titles("global"), note)
    }

    fn id_of(&self, dir: &std::path::Path, title: &str) -> String {
        let listed: serde_json::Value = serde_json::from_str(&self.run(dir, &["list", "--json"]).0).unwrap();
        let found = listed["repo"].as_array().unwrap().iter().find(|l| l["title"] == title).unwrap();
        found["id"].to_string()
    }
}

/// The printed command is run as printed, with lessons of the same ids on both sides. Why: #3800.
#[cfg(unix)]
#[test]
fn lessons_left_in_a_linked_worktree_are_named_and_the_printed_command_carries_them_over() {
    let home = LessonHome::new();
    let (main, linked) = (home.repo("main"), home.root.join("it's linked"));
    home.git(&main, &["worktree", "add", "-q", "-b", "linked", linked.to_str().unwrap()]);
    let old = home.record_in(&linked, "old one");
    home.record_in(&linked, "old two");
    home.run(&main, &["add", "--title", "main one", "--body", "b"]);

    let (repo, _, note) = home.listed(&linked);
    assert_eq!(repo, ["main one"]);
    assert!(note.contains(&format!("{} holds lessons darkmux no longer reads: 2 are not in", old.display())), "{note}");
    assert!(note.contains(&format!("rename or delete {}", old.display())), "how to end it without copying: {note}");
    let (warning, command) = (note.find("you may have removed"), note.find("to copy them here"));
    assert!(warning.is_some() && warning < command, "said before the command: {note}");

    let printed = note.lines().find_map(|l| l.trim().strip_prefix("to copy them here: ")).expect("a command to run");
    home.sh(&linked, printed);
    let (repo, _, note) = home.listed(&main);
    assert_eq!(repo, ["main one", "old one", "old two"], "copied, and nothing overwritten");
    assert_eq!(note, "", "the notice ends");
    assert!(old.is_file(), "the old store is left alone");

    // The copies are the user's now: neither the notice nor its command brings the old text back.
    home.run(&main, &["edit", &home.id_of(&main, "old one"), "--title", "corrected"]);
    home.run(&main, &["remove", &home.id_of(&main, "old two")]);
    home.sh(&main, printed);
    let (repo, _, note) = home.listed(&main);
    assert_eq!((repo, note.as_str()), (vec!["corrected".to_string(), "main one".to_string()], ""));
}

/// The store is kept in git, so a worktree has it as it was before an older darkmux edited it. Why: #3801.
#[cfg(unix)]
#[test]
fn an_edit_an_older_darkmux_made_is_never_undone_and_a_removal_is_asked_about() {
    let home = LessonHome::new();
    let (main, linked) = (home.repo("main"), home.root.join("linked"));
    home.git(&main, &["worktree", "add", "-q", "-b", "linked", linked.to_str().unwrap()]);
    let store = home.record_in(&main, "edited");
    home.record_in(&main, "removed");
    home.sql(&store, "PRAGMA wal_checkpoint(TRUNCATE); DROP TABLE replaced_lessons;");
    let old = linked.join(".darkmux/lessons.db");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::copy(&store, &old).unwrap();
    home.sql(&store, "UPDATE lessons SET body = 'corrected' WHERE title = 'edited'; DELETE FROM lessons WHERE title = 'removed';");

    let note = home.listed(&main).2;
    assert!(note.contains("1 differs from yours: \"edited\""), "{note}");
    assert!(note.contains("1 is not in this repository's store: \"removed\"") && note.contains("you may have removed"), "{note}");
    let printed = note.lines().find_map(|l| l.trim().strip_prefix("to copy them here: ")).expect("a command to run");
    home.sh(&main, printed);
    let (repo, _, note) = home.listed(&main);
    assert_eq!((repo, note.as_str()), (vec!["edited".to_string(), "removed".to_string()], ""), "asked for, and settled");
    assert!(home.run(&main, &["export"]).0.contains("corrected"));

    // Copied by this darkmux, then edited and removed by an older one: that is recorded, and needs no question.
    home.sql(&store, "UPDATE lessons SET body = 'again' WHERE title = 'removed'; DELETE FROM lessons WHERE title = 'edited';");
    assert_eq!(home.listed(&main).2, "");
}

/// One lesson in two worktrees, edited in one; the first copy gives it a new id. Why: #3801.
#[cfg(unix)]
#[test]
fn two_wordings_of_one_lesson_are_not_both_copied() {
    let home = LessonHome::new();
    let main = home.repo("main");
    home.record_in(&main, "mine");
    let (one, two) = (home.root.join("one"), home.root.join("two"));
    for tree in [&one, &two] {
        let name = tree.file_name().unwrap().to_str().unwrap();
        home.git(&main, &["worktree", "add", "-q", "-b", name, tree.to_str().unwrap()]);
    }
    let first = home.record_in(&one, "first wording");
    home.sql(&first, "PRAGMA wal_checkpoint(TRUNCATE);");
    std::fs::create_dir_all(two.join(".darkmux")).unwrap();
    std::fs::copy(&first, two.join(".darkmux/lessons.db")).unwrap();
    home.sql(&two.join(".darkmux/lessons.db"), "UPDATE lessons SET title = 'second wording';");

    let note = home.listed(&main).2;
    let printed: Vec<&str> = note.lines().filter_map(|l| l.trim().strip_prefix("to copy them here: ")).collect();
    assert_eq!(printed.len(), 2, "{note}");
    assert!(home.sh(&main, printed[0]).contains("1 inserted"));
    let out = home.sh(&main, printed[1]);
    assert!(out.contains("0 inserted") && out.contains("1 left out that differs from yours: \"second wording\""), "{out}");
    assert_eq!(home.listed(&main), (vec!["first wording".to_string(), "mine".to_string()], vec![], String::new()));
}

/// With nothing to copy, the command only settles the difference. Why: #3801.
#[cfg(unix)]
#[test]
fn a_lesson_that_only_differs_is_kept_as_it_is_here() {
    let home = LessonHome::new();
    let main = home.repo("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    let store = home.record_in(&main, "mine");
    let old = home.record_in(&main.join("src"), "theirs");
    home.sql(&old, "UPDATE lessons SET created_ts = 1");
    let note = home.listed(&main.join("src")).2;
    assert!(note.contains("1 differs from yours: \"theirs\"") && !note.contains("you may have removed"), "{note}");
    let printed = note.lines().find_map(|l| l.trim().strip_prefix("to keep yours and end this notice: ")).expect("a command");
    let out = home.sh(&main.join("src"), printed);
    assert!(out.contains("1 left out that differs from yours: \"theirs\""), "{out}");
    assert_eq!(home.listed(&main.join("src")), (vec!["mine".to_string()], vec![], String::new()));
    assert!(store.is_file() && old.is_file());
}

/// Deleting a store nobody could read is never the advice. Why: #3801.
#[cfg(unix)]
#[test]
fn a_store_that_could_not_be_read_gets_the_remedy_for_its_own_reason() {
    use std::os::unix::fs::PermissionsExt;
    let home = LessonHome::new();
    let (main, src) = (home.repo("main"), home.root.join("main/src"));
    std::fs::create_dir_all(&src).unwrap();
    let old = home.record_in(&src, "older");
    let good = std::fs::read(&old).unwrap();
    let remedy = |expected: &str| {
        let note = home.listed(&src).2;
        assert!(note.contains("could not be read") && note.contains(expected), "{expected}: {note}");
        assert!(!note.contains("delete") && !note.contains("to copy them"), "{note}");
    };
    home.sql(&old, "PRAGMA user_version = 99;");
    remedy("upgrade darkmux");
    std::fs::write(&old, "not a database, and long enough to be read as a header").unwrap();
    remedy("rename it");
    std::fs::write(&old, &good).unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&old).is_err() {
        remedy("access");
    }
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o644)).unwrap();

    let writer = rusqlite::Connection::open(&old).unwrap();
    writer.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; DELETE FROM lessons;").unwrap();
    remedy("another process");
    let said = home.said_at_launch(&src);
    assert!(said.contains("nothing to inject") && !said.contains("no longer reads"), "a launch skips it: {said}");
    drop(writer);
    assert!(home.said_at_launch(&src).contains("no longer reads"));
    assert!(main.is_dir());
}

/// Counted, not timed: an old store costs a launch no git process, whatever it holds. Why: #3801.
#[cfg(unix)]
#[test]
fn old_stores_start_no_git_at_launch() {
    let home = LessonHome::new();
    let main = home.repo("main");
    let calls = home.root.join("calls");
    let shim = home.root.join("shim");
    std::fs::create_dir_all(&shim).unwrap();
    let real = std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join("git")).find(|g| g.is_file()).unwrap();
    std::fs::write(shim.join("git"), format!("#!/bin/sh\necho x >> '{}'\nexec '{}' \"$@\"\n", calls.display(), real.display())).unwrap();
    std::fs::set_permissions(shim.join("git"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let path = std::env::join_paths(std::iter::once(shim).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap()))).unwrap();
    let launch = || {
        let _ = std::fs::remove_file(&calls);
        let out = home.launch(&main).env("PATH", &path).output().unwrap();
        (std::fs::read_to_string(&calls).unwrap().lines().count(), String::from_utf8(out.stderr).unwrap())
    };
    for n in 0..4 {
        let linked = home.root.join(format!("linked{n}"));
        home.git(&main, &["worktree", "add", "-q", "-b", &format!("b{n}"), linked.to_str().unwrap()]);
    }
    let (none, _) = launch();
    for n in 0..4 {
        home.record_in(&home.root.join(format!("linked{n}")), &format!("old {n}"));
    }
    let (unsettled, said) = launch();
    assert!(said.contains("(and 3 more like it)"), "{said}");
    assert_eq!(unsettled, none);
}

/// `lab loop --ab` composes the brief's lessons, then stops here with none. Why: #3800.
#[cfg(unix)]
#[test]
fn work_that_loads_lessons_says_once_which_it_goes_without() {
    let home = LessonHome::new();
    let main = home.repo("main");
    std::fs::create_dir_all(main.join("src")).unwrap();
    let said = home.said_at_launch(&main.join("src"));
    assert!(said.contains("nothing to inject") && !said.contains("no longer reads"), "quiet when nothing is left out: {said}");
    let old = home.record_in(&main.join("src"), "older");
    let said = home.said_at_launch(&main.join("src"));
    assert_eq!(said.matches(&format!("{} is a lessons store darkmux no longer reads", old.display())).count(), 1, "{said}");
    assert!(said.contains("darkmux memory lesson list"), "{said}");
}

/// A dotfiles repository at `$HOME` has its `.darkmux` where the global store is. Why: #3800.
#[cfg(unix)]
#[test]
fn a_lesson_for_a_repository_at_home_never_goes_to_the_global_store() {
    let home = LessonHome::new();
    home.repo(".");
    let other = home.repo("code/other");
    let notes = home.root.join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    home.run(&notes, &["add", "--title", "for notes", "--body", "b"]);
    assert!(!home.root.join(".darkmux/lessons.db").exists(), "the global store is untouched");
    assert_eq!(home.listed(&notes), (vec!["for notes".to_string()], vec![], String::new()));
    assert_eq!(home.listed(&other), (vec![], vec![], String::new()));

    let refused = home.output(&home.root, &["add", "--title", "t", "--body", "b"]);
    let said = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success() && said.contains("--global"), "{said}");
    assert!(!home.root.join(".darkmux/lessons.db").exists());
    home.run(&home.root, &["add", "--global", "--title", "for all", "--body", "b"]);
    assert_eq!(home.listed(&other), (vec![], vec!["for all".to_string()], String::new()));

    // Only what could put a repository's lesson there by mistake is refused.
    let (export, _) = home.run(&home.root, &["export"]);
    assert!(export.contains("for all"));
    std::fs::write(home.root.join("export.json"), export).unwrap();
    let refused = home.output(&home.root, &["import", "--file", "export.json"]);
    assert!(!refused.status.success() && String::from_utf8_lossy(&refused.stderr).contains("--global"));
    assert!(home.run(&home.root, &["edit", "1", "--title", "for everyone"]).0.contains("(global)"));
    assert_eq!(home.listed(&home.root), (vec![], vec!["for everyone".to_string()], String::new()));
    home.run(&home.root, &["remove", "1"]);
}

/// With no repository at `$HOME`, all of it works there, on the global store. Why: #3801.
#[cfg(unix)]
#[test]
fn a_home_that_is_no_repository_works_on_the_global_store_and_says_so() {
    let home = LessonHome::new();
    assert!(home.run(&home.root, &["add", "--title", "one", "--body", "b"]).0.contains("(global)"));
    let (export, _) = home.run(&home.root, &["export"]);
    std::fs::write(home.root.join("export.json"), export).unwrap();
    assert!(home.run(&home.root, &["import", "--file", "export.json"]).0.contains("imported into global"));
    assert_eq!(home.listed(&home.root), (vec![], vec!["one".to_string()], String::new()));
    let (shown, _) = home.run(&home.root, &["list"]);
    assert!(shown.contains("global (all engagements)") && !shown.contains("this engagement"), "{shown}");
    assert!(home.run(&home.root, &["edit", "1", "--title", "uno"]).0.contains("(global)"));
    assert!(home.run(&home.root, &["remove", "1"]).0.contains("(global)"));
}

/// With a bare repository there is no main checkout, so each worktree keeps its own store. Why: #3800.
#[cfg(unix)]
#[test]
fn a_store_another_worktree_of_a_bare_repository_reads_is_not_called_unread() {
    let home = LessonHome::new();
    home.repo("seed");
    home.git(&home.root, &["clone", "-q", "--bare", "seed", "hub.git"]);
    let (one, two) = (home.root.join("one"), home.root.join("two"));
    for tree in [&one, &two] {
        let name = tree.file_name().unwrap().to_str().unwrap();
        home.git(&home.root.join("hub.git"), &["worktree", "add", "-q", "-b", name, tree.to_str().unwrap()]);
        home.run(tree, &["add", "--title", name, "--body", "b"]);
    }
    assert_eq!(home.listed(&one), (vec!["one".to_string()], vec![], String::new()));
    assert_eq!(home.listed(&two), (vec!["two".to_string()], vec![], String::new()));

    // One that no folder reads is still named.
    std::fs::create_dir_all(one.join("src")).unwrap();
    let old = home.record_in(&one.join("src"), "older");
    let note = home.listed(&one.join("src")).2;
    assert!(note.contains(&format!("{} holds lessons darkmux no longer reads", old.display())), "{note}");
}

/// A store may be kept in git, in a checkout the user is not in. Why: #3801.
#[cfg(unix)]
#[test]
fn looking_at_lessons_changes_no_store_in_any_worktree() {
    let home = LessonHome::new();
    let (main, linked) = (home.repo("main"), home.root.join("100% ?linked#"));
    home.git(&main, &["worktree", "add", "-q", "-b", "linked", linked.to_str().unwrap()]);
    let stores = [home.record_in(&main, "in use"), home.record_in(&linked, "old")];
    home.record_in(&linked, "in use");
    // The store in use as 5.15.1 leaves it, and one that is neither in WAL mode nor stamped with a version.
    let change = |store, sql| rusqlite::Connection::open(store).unwrap().execute_batch(sql).unwrap();
    change(&stores[0], "DROP TABLE replaced_lessons;");
    change(&stores[1], "PRAGMA journal_mode = DELETE; PRAGMA user_version = 0;");
    let files = || {
        let mut seen = Vec::new();
        for store in &stores {
            for entry in std::fs::read_dir(store.parent().unwrap()).unwrap() {
                let path = entry.unwrap().path();
                seen.push((path.clone(), std::fs::read(&path).unwrap()));
            }
        }
        seen.sort();
        seen
    };
    let before = files();
    for dir in [&main, &linked] {
        let (repo, _, note) = home.listed(dir);
        assert_eq!(repo, ["in use"]);
        assert!(note.contains("holds lessons darkmux no longer reads: 1 is not in"), "{note}");
        home.run(dir, &["recall", "--term", "use"]);
        home.run(dir, &["export"]);
    }
    assert!(files() == before, "a read changed a store, or left a file beside it");
}

/// The write end, once a process has the pipe open for reading.
#[cfg(unix)]
fn pipe_read_by_another(path: &std::path::Path) -> std::fs::File {
    use std::os::unix::fs::OpenOptionsExt;
    let open = || std::fs::OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open(path).ok();
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    std::iter::repeat_with(|| {
        std::thread::sleep(std::time::Duration::from_millis(10));
        open()
    })
    .take_while(|_| std::time::Instant::now() < until)
    .find_map(|opened| opened)
    .expect("nothing read the pipe")
}

/// A pipe in the flows folder holds the first process inside its rebuild for as long as the test wants. Why: #3801.
#[cfg(unix)]
#[test]
fn processes_that_read_roles_during_a_rebuild_all_see_every_role() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().join(".darkmux");
    std::fs::create_dir_all(home.join("flows")).unwrap();
    let start = |args: &[&str]| {
        let mut cmd = darkmux_std_cmd();
        cmd.current_dir(dir.path()).env("DARKMUX_HOME", &home).env("DARKMUX_FLOWS_DIR", home.join("flows")).args(args);
        cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
    };
    let finish = |child: std::process::Child| {
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let every_role = finish(start(&["role", "list", "--json"]));
    let one_role = finish(start(&["role", "show", "coder", "--json"]));
    assert!(every_role.contains("\"coder\""), "{every_role}");

    // As an upgrade leaves it: every process now finds the index out of date.
    let index = rusqlite::Connection::open(home.join("index.db")).unwrap();
    index.execute_batch("UPDATE meta_kv SET value = '0.0.0' WHERE key = 'darkmux_version'").unwrap();
    let pipe = home.join("flows/2026-01-01.jsonl");
    assert!(std::process::Command::new("mkfifo").arg(&pipe).status().unwrap().success());

    let rebuilding = start(&["role", "list", "--json"]);
    let hold = pipe_read_by_another(&pipe);
    let roles: i64 = index.query_row("SELECT COUNT(*) FROM roles", [], |r| r.get(0)).expect("a reader is not locked out");
    assert!(roles > 0, "the old rows stay until the new ones are in");
    let mut waiting: Vec<_> = (0..3)
        .flat_map(|_| [(start(&["role", "list", "--json"]), &every_role), (start(&["role", "show", "coder", "--json"]), &one_role)])
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(500));
    drop(hold);
    assert_eq!(finish(rebuilding), every_role);

    // One that rebuilt again would wait on the pipe, which nobody writes now.
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while waiting.iter_mut().any(|(child, _)| child.try_wait().unwrap().is_none()) {
        if std::time::Instant::now() > until {
            waiting.iter_mut().for_each(|(child, _)| drop(child.kill()));
            panic!("a waiting process rebuilt the index again");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    for (child, expected) in waiting {
        assert_eq!(&finish(child), expected);
    }
}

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
    // Drain while the child runs: macOS discards what a closed slave still holds.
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

/// Why: #3060.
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

/// Why: #3060.
#[cfg(unix)]
#[test]
fn sink_banners_stay_out_of_a_terminal_but_not_out_of_logs() {
    // A test build writes the audit trail only under a fixed temp root, which a runner's is not. Why: #2730.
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


/// Why: #3074.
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

/// The launcher pauses at this window through a test-only hook, so the signal cannot race the exit. Why: #3074.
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
    // At its 30s bound it would still close `run.error`, but by timing out, not by seeing the signal.
    let closed_after = signaled.elapsed();
    assert!(closed_after < std::time::Duration::from_secs(20), "the run closed {closed_after:?} after the signal");

    let mut all = String::new();
    for e in walkdir_files(flows.path()) {
        all.push_str(&fs::read_to_string(e).unwrap_or_default());
    }
    assert!(all.contains("\"run.error\""), "the interrupted run must close run.error: {all}");
    assert!(!all.contains("\"run.complete\""), "an interrupted run must never close run.complete");

    // The mission says what the run says, and its phase ended before the signal. Why: #4045.
    let mission = one_mission_dir(&home);
    let status = |path: &std::path::Path| {
        serde_json::from_str::<serde_json::Value>(&fs::read_to_string(path).unwrap()).unwrap()["status"].clone()
    };
    let phases: Vec<_> = walk_json(&mission.join("phases")).iter().map(|p| p["status"].clone()).collect();
    assert_eq!((status(&mission.join("mission.json")), phases), ("aborted".into(), vec!["complete".into()]));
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
fn init_in(home: &std::path::Path, darkmux_home: &std::path::Path, lms: &std::path::Path, args: &[&str]) -> std::process::Output {
    init_with(home, darkmux_home, lms, args, &[])
}

/// A named home pair lets a second spawn see what the first wrote. Why: #3136.
#[cfg(unix)]
fn init_with(
    home: &std::path::Path,
    darkmux_home: &std::path::Path,
    lms: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    init_std_cmd(home, darkmux_home, lms, args, env).output().unwrap()
}

#[cfg(unix)]
fn init_std_cmd(
    home: &std::path::Path,
    darkmux_home: &std::path::Path,
    lms: &std::path::Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Command {
    // Headroom is pinned at 62 GiB, so `init` sizes the utility window alike on every host. Why: #3020.
    let mut cmd = darkmux_std_cmd();
    cmd.env("HOME", home).env("DARKMUX_HOME", darkmux_home).env("DARKMUX_LMS_BIN", lms);
    cmd.env("DARKMUX_TEST_AI_HEADROOM_BYTES", (62u64 << 30).to_string());
    // No server answers, so one the host runs on 8080 cannot change a result. Why: #316.
    cmd.env("DARKMUX_TEST_INIT_SERVERS", "").env_remove("DARKMUX_DEFAULT_ENGINE").env_remove("DARKMUX_PROFILES");
    cmd.envs(env.iter().copied());
    cmd.arg("init").args(args);
    cmd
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
        format!("worker model: `only-llm` (LM Studio has it; now set in profiles `fast`, `balanced` and `deep`, edit {} to change)\n", reg.display()),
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
    assert!(!out.contains("Edit ~/.darkmux/profiles.json"), "{out}");
    assert!(!out.contains("[DRY RUN"), "{out}");
    assert!(!out.contains("already"), "{out}");
    assert!(fs::read_to_string(&reg).unwrap().contains("\"only-llm\""));
    assert!(home.join(".claude").join("settings.json").is_file());
}

/// Why: #3112.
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

/// Why: #3112.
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

/// Why: #3112.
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

/// Why: #3983.
#[cfg(unix)]
#[test]
fn init_says_it_repaired_an_entry_claude_code_skips() {
    let (home, dm) = isolated_roots();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
    let settings = home.join(".claude").join("settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let old = serde_json::json!({ "type": "command", "command": "# darkmux:session-start\necho old" });
    fs::write(&settings, serde_json::json!({ "hooks": { "SessionStart": [old] } }).to_string()).unwrap();

    let first = stdout_of(&init_in(&home, &dm, &lms, &["--with-hook"]));
    assert!(first.contains(&format!("hook: repaired in {}: Claude Code was skipping", settings.display())), "{first}");
    let second = stdout_of(&init_in(&home, &dm, &lms, &["--with-hook"]));
    assert!(second.contains(&format!("hook: already present in {}\n", settings.display())), "{second}");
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

/// Everything `init` prints with `typed` waiting at its terminal. Why: #3962.
#[cfg(unix)]
fn init_on_a_terminal(
    home: &std::path::Path,
    darkmux_home: &std::path::Path,
    lms: &std::path::Path,
    args: &[&str],
    typed: &[u8],
) -> String {
    on_a_terminal(init_std_cmd(home, darkmux_home, lms, args, &[]), typed, |cmd, terminal| {
        cmd.stdin(terminal()).stdout(terminal()).stderr(terminal());
    })
}

/// `wire` says which of the child's streams are the terminal; the terminal's text comes back. Why: #3962.
#[cfg(unix)]
fn on_a_terminal(
    mut cmd: std::process::Command,
    typed: &[u8],
    wire: impl FnOnce(&mut std::process::Command, &dyn Fn() -> fs::File),
) -> String {
    use std::io::{Read, Write};
    let (mut master, slave) = open_pty();
    wire(&mut cmd, &|| slave.try_clone().unwrap());
    let mut child = cmd.spawn().unwrap();
    drop((cmd, slave));
    master.write_all(typed).unwrap();
    let mut shown = Vec::new();
    let mut chunk = [0u8; 4096];
    while let Ok(n @ 1..) = master.read(&mut chunk) {
        shown.extend_from_slice(&chunk[..n]);
    }
    let shown = String::from_utf8_lossy(&shown).replace("\r\n", "\n");
    let status = child.wait().unwrap();
    assert!(status.success(), "init exited {status}:\n{shown}");
    shown
}

#[cfg(unix)]
const PARTIAL_CONFIG: &str = "{\"lms_bin\":   \"/opt/lms\", \"redis\": {\"port\": 7000}}";

#[cfg(unix)]
struct PartialInstall {
    home: std::path::PathBuf,
    dm: std::path::PathBuf,
    lms: std::path::PathBuf,
}

#[cfg(unix)]
impl PartialInstall {
    fn new() -> Self {
        let (home, dm) = isolated_roots();
        let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"only-llm","sizeBytes":2000000000,"type":"llm"}]"#);
        fs::write(dm.join("config.json"), PARTIAL_CONFIG).unwrap();
        Self { home, dm, lms }
    }

    fn config(&self) -> String {
        fs::read_to_string(self.dm.join("config.json")).unwrap()
    }

    fn cmd(&self, args: &[&str], servers: &str) -> std::process::Command {
        init_std_cmd(&self.home, &self.dm, &self.lms, args, &[("DARKMUX_TEST_INIT_SERVERS", servers)])
    }

    fn typing(&self, args: &[&str], servers: &str, typed: &[u8]) -> String {
        on_a_terminal(self.cmd(args, servers), typed, |cmd, terminal| {
            cmd.stdin(terminal()).stdout(terminal()).stderr(terminal());
        })
    }

    fn without_lm_studio(mut self) -> Self {
        self.lms = self.home.join("no-such-lms");
        self
    }

    fn engine(&self) -> serde_json::Value {
        serde_json::from_str::<serde_json::Value>(&self.config()).unwrap()["default_engine"].clone()
    }

    fn assert_skills_installed(&self, out: &str) {
        assert!(out.contains("  installed ("), "{out}");
        assert!(self.home.join(".claude/skills/darkmux-status/SKILL.md").is_file(), "{out}");
    }
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_without_a_terminal_leaves_an_existing_config_alone_and_says_how_to_complete_it() {
    for args in [&[][..], &["--force"]] {
        let at = PartialInstall::new();
        let out = stdout_of(&init_in(&at.home, &at.dm, &at.lms, args));
        assert_eq!(at.config(), PARTIAL_CONFIG, "{args:?}: {out}");
        let line = out.lines().find(|l| l.starts_with("config: ")).unwrap_or_else(|| panic!("{out}"));
        assert!(line.contains("lacks ") && line.contains(" default settings"), "{line}");
        assert!(line.contains("no terminal to ask on") && line.contains("Run `darkmux init` on a terminal"), "{line}");
        assert!(!out.contains("[y/N]"), "{out}");
        at.assert_skills_installed(&out);
    }
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_on_a_terminal_adds_missing_settings_only_after_a_yes() {
    for (typed, added) in [("y\n", true), ("n\n", false), ("\n", false)] {
        let at = PartialInstall::new();
        let out = init_on_a_terminal(&at.home, &at.dm, &at.lms, &[], typed.as_bytes());
        let question = out.lines().find(|l| l.contains("[y/N]")).unwrap_or_else(|| panic!("{typed:?} asked nothing:\n{out}"));
        for named in ["config.json", "`default_engine`", "`redis.enabled`", "`runtime.*`"] {
            assert!(question.contains(named), "{named} not in {question}");
        }
        assert!(!question.contains("`lms_bin`") && !question.contains("`redis.port`"), "{question}");
        if added {
            let cfg: serde_json::Value = serde_json::from_str(&at.config()).unwrap();
            assert_eq!((&cfg["lms_bin"], &cfg["redis"]["port"]), (&"/opt/lms".into(), &7000.into()));
            assert_eq!(cfg["redis"]["enabled"], false, "{out}");
        } else {
            assert_eq!(at.config(), PARTIAL_CONFIG, "{typed:?}: {out}");
        }
        at.assert_skills_installed(&out);
    }
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_dry_run_over_a_partial_config_says_what_it_would_ask_and_asks_nothing() {
    let at = PartialInstall::new();
    let out = init_on_a_terminal(&at.home, &at.dm, &at.lms, &["--dry-run"], b"y\n");
    assert!(!out.contains("[y/N]"), "{out}");
    let line = out.lines().find(|l| l.starts_with("config: ")).unwrap_or_else(|| panic!("{out}"));
    assert!(line.contains("would ask") && line.contains("`redis.enabled`"), "{line}");
    assert_eq!(at.config(), PARTIAL_CONFIG);
    assert!(out.contains("  installed ("), "the skills it would install are listed: {out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_on_a_terminal_writes_a_new_config_without_a_question() {
    let at = PartialInstall::new();
    fs::remove_file(at.dm.join("config.json")).unwrap();
    let out = init_on_a_terminal(&at.home, &at.dm, &at.lms, &[], b"n\n");
    assert!(!out.contains("[y/N]"), "{out}");
    let cfg: serde_json::Value = serde_json::from_str(&at.config()).unwrap();
    assert_eq!(cfg["redis"]["enabled"], false);
    at.assert_skills_installed(&out);
}

/// An OpenAI-compatible server listing one model, for as long as the test runs; its `/v1` root.
#[cfg(unix)]
fn serve_one_model() -> String {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let body = r#"{"object":"list","data":[{"id":"m/one","object":"model"}]}"#;
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    url
}

#[cfg(unix)]
fn config_line(out: &str) -> &str {
    out.lines().find(|l| l.starts_with("config: ")).unwrap_or_else(|| panic!("{out}"))
}

#[cfg(unix)]
fn first_step(out: &str) -> &str {
    out.lines().find(|l| l.starts_with("  1. ")).unwrap_or_else(|| panic!("{out}"))
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_that_set_only_the_engine_says_so_and_not_that_the_config_is_as_it_was() {
    let url = serve_one_model();
    let at = PartialInstall::new();
    let out = stdout_of(&at.cmd(&["--engine-url", &url], &url).output().unwrap());
    assert!(at.engine().as_str().is_some_and(|e| e.starts_with("local-")), "{out}");
    let line = config_line(&out);
    assert!(line.contains("set only `default_engine`") && line.contains("lacks 17 default settings"), "{line}");
    assert!(!line.contains("left as it is"), "{line}");

    let at = PartialInstall::new().without_lm_studio();
    let out = at.typing(&[], &url, b"n\ny\n");
    assert_eq!(out.matches("[y/N]").count(), 2, "{out}");
    assert!(at.engine().as_str().is_some_and(|e| e.starts_with("local-")), "{out}");
    let line = config_line(&out);
    assert!(line.contains("set only `default_engine`") && line.contains("17 default settings not added"), "{line}");
    assert!(!line.contains("left as it is"), "{line}");

    fs::write(at.dm.join("config.json"), PARTIAL_CONFIG).unwrap();
    let out = at.typing(&["--engine-url", &url], &url, b"y\n");
    let line = config_line(&out);
    assert!(line.contains("added 17 default settings") && line.contains("set `default_engine`"), "{line}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_without_a_terminal_sends_a_machine_without_lm_studio_to_the_engine_it_found() {
    let url = serve_one_model();
    let at = PartialInstall::new().without_lm_studio();
    let out = stdout_of(&at.cmd(&[], &url).output().unwrap());
    assert_eq!(at.config(), PARTIAL_CONFIG, "{out}");
    let command = format!("`darkmux init --engine-url {url}`");
    assert!(out.contains(&format!("{command} records it without asking")), "{out}");
    assert!(first_step(&out).contains(&command), "{out}");
    assert!(!out.contains("lms"), "no LM Studio advice: {out}");

    let (one, two) = (serve_one_model(), serve_one_model());
    let at = PartialInstall::new().without_lm_studio();
    let out = stdout_of(&at.cmd(&[], &format!("{one},{two}")).output().unwrap());
    for url in [&one, &two] {
        assert!(first_step(&out).contains(&format!("`darkmux init --engine-url {url}`")), "{out}");
    }
    assert!(!out.contains("lms bootstrap") && !out.contains("lms ls"), "{out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_without_a_terminal_points_at_the_dry_run_that_lists_the_missing_settings() {
    let at = PartialInstall::new();
    let out = stdout_of(&at.cmd(&[], "").output().unwrap());
    assert!(config_line(&out).contains("`darkmux init --dry-run` lists them"), "{out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_asks_only_when_both_the_question_and_the_answer_are_on_a_terminal() {
    use std::process::Stdio;
    let left_alone = |at: &PartialInstall, shown: &str, stdout: &str| {
        assert!(!shown.contains("[y/N]"), "{shown}");
        assert!(config_line(stdout).contains("no terminal to ask on"), "{stdout}");
        assert_eq!(at.config(), PARTIAL_CONFIG);
    };

    let at = PartialInstall::new();
    let (yes, log) = (at.home.join("yes"), at.home.join("log"));
    fs::write(&yes, "y\n").unwrap();
    let shown = on_a_terminal(at.cmd(&[], ""), b"", |cmd, terminal| {
        cmd.stdin(fs::File::open(&yes).unwrap()).stdout(terminal()).stderr(terminal());
    });
    left_alone(&at, &shown, &shown);

    let shown = on_a_terminal(at.cmd(&[], ""), b"y\n", |cmd, terminal| {
        cmd.stdin(terminal()).stdout(terminal()).stderr(fs::File::create(&log).unwrap());
    });
    left_alone(&at, &shown, &shown);
    assert!(!fs::read_to_string(&log).unwrap().contains("[y/N]"));

    let shown = on_a_terminal(at.cmd(&[], ""), b"y\n", |cmd, terminal| {
        cmd.stdin(terminal()).stdout(Stdio::from(fs::File::create(&log).unwrap())).stderr(terminal());
    });
    assert!(shown.contains("[y/N]"), "`init | tee` still asks: {shown}");
    assert!(config_line(&fs::read_to_string(&log).unwrap()).contains("added 18 default settings"));
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_reads_an_answer_that_is_not_text_as_a_no() {
    let at = PartialInstall::new();
    let out = at.typing(&[], "", b"\xff\n");
    assert_eq!(at.config(), PARTIAL_CONFIG);
    let line = config_line(&out);
    assert!(line.contains("18 default settings not added") && !line.contains("no terminal"), "{line}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_takes_a_pick_from_the_engine_menu_as_the_yes_and_enter_as_no_engine() {
    let url = serve_one_model();
    let id = format!("local-{}", url.rsplit(':').next().unwrap().trim_end_matches("/v1"));
    let at = PartialInstall::new();
    let out = at.typing(&[], &url, b"n\n2\n");
    assert_eq!(out.matches("[y/N]").count(), 1, "only the settings question: {out}");
    let menu = &out[out.find("more than one engine answers").unwrap_or_else(|| panic!("{out}"))..];
    for named in [&format!("set `default_engine` to `{id}`"), "add that endpoint", "`m/one`", "config.json", "profiles.json"] {
        assert!(menu.contains(named), "{named} not in {menu}");
    }
    assert_eq!(at.engine(), id.as_str(), "{out}");

    let (one, two) = (serve_one_model(), serve_one_model());
    let at = PartialInstall::new().without_lm_studio();
    let out = at.typing(&[], &format!("{one},{two}"), b"n\n\n");
    assert!(out.contains("more than one engine answers"), "{out}");
    assert_eq!(at.config(), PARTIAL_CONFIG, "{out}");
    assert!(!fs::read_to_string(at.dm.join("profiles.json")).unwrap().contains("\"local-"), "{out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_takes_a_menu_pick_as_the_yes_for_an_existing_registry_beside_a_new_config() {
    let url = serve_one_model();
    let at = PartialInstall::new();
    fs::remove_file(at.dm.join("config.json")).unwrap();
    fs::write(at.dm.join("profiles.json"), include_str!("../profiles.example.json")).unwrap();
    let out = at.typing(&[], &url, b"2\n");
    assert!(out.contains("more than one engine answers") && !out.contains("[y/N]"), "{out}");
    assert!(at.engine().as_str().is_some_and(|e| e.starts_with("local-")), "{out}");
    assert!(fs::read_to_string(at.dm.join("profiles.json")).unwrap().contains(&url), "{out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_promises_no_write_on_a_menu_line_whose_pick_is_refused() {
    let url = serve_one_model();
    let at = PartialInstall::new();
    let example = include_str!("../profiles.example.json");
    let elsewhere = at.home.join("other.json");
    for registry in [&at.dm.join("profiles.json"), &elsewhere] {
        fs::write(registry, example).unwrap();
    }
    let mut cmd = at.cmd(&[], &url);
    cmd.env("DARKMUX_PROFILES", &elsewhere);
    let out = on_a_terminal(cmd, b"n\n2\nn\n", |cmd, terminal| {
        cmd.stdin(terminal()).stdout(terminal()).stderr(terminal());
    });
    let line = out.lines().find(|l| l.contains(&format!("2) {url}"))).unwrap_or_else(|| panic!("{out}"));
    assert!(!line.contains("picking it will"), "{line}");
    assert!(out.contains("not recorded: DARKMUX_PROFILES points dispatch at"), "{out}");
    assert_eq!(at.config(), PARTIAL_CONFIG, "{out}");
    for registry in [&at.dm.join("profiles.json"), &elsewhere] {
        assert_eq!(fs::read_to_string(registry).unwrap(), example, "{out}");
    }
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_dry_run_with_engine_url_prints_what_the_run_changes_and_promises_no_question() {
    let url = serve_one_model();
    let at = PartialInstall::new();
    let example = include_str!("../profiles.example.json");
    fs::write(at.dm.join("profiles.json"), example.replace("<your-worker-model-id>", "m/one")).unwrap();
    let out = stdout_of(&at.cmd(&["--engine-url", &url, "--dry-run"], &url).output().unwrap());
    assert!(out.contains("a run would change its models without asking\n  it would remove the utility model binding (`"), "{out}");
    assert!(!out.contains("would ask before any change to its models"), "{out}");
}

/// Why: #3962.
#[cfg(unix)]
#[test]
fn init_dry_run_with_two_engines_answering_says_a_real_run_asks_which() {
    let url = serve_one_model();
    let at = PartialInstall::new();
    let out = stdout_of(&at.cmd(&["--dry-run"], &url).output().unwrap());
    assert!(out.contains("A run on a terminal asks which"), "{out}");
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
    let (home, dm) = isolated_roots();
    let out = stdout_of(&init_in(&home, &dm, &home.join("no-such-lms"), &[]));
    assert!(out.contains("worker model: not set. could not ask LM Studio what is downloaded"), "{out}");
    assert!(!out.contains("utility model:"), "the worker line already reported lms: {out}");
    // The step names the registry this run wrote, not the default path. Why: #3143.
    let edit_step = format!("Next steps:\n  1. Edit {} to point at a downloaded model", dm.join("profiles.json").display());
    assert!(out.contains(&edit_step), "{out}");
    assert!(out.contains("  2. First answer, no Docker needed"), "{out}");
    // Why: #3143.
    let out = stdout_of(&init_in(&home, &dm, &home.join("no-such-lms"), &[]));
    assert!(out.contains("worker model: not set."), "{out}");
    assert!(out.contains(&edit_step), "{out}");

    let (home, dm) = isolated_roots();
    let example = fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles.example.json")).unwrap();
    fs::write(dm.join("profiles.json"), example.replace("<your-worker-model-id>", "mine")).unwrap();
    let lms = init_lms_stub(&home.join("stub"), r#"[{"modelKey":"toy","sizeBytes":500000000,"type":"llm"}]"#);
    let out = stdout_of(&init_in(&home, &dm, &lms, &[]));
    // Named, not removed: a registry that already existed changes only after a yes. Why: #3020, #3962.
    assert!(out.contains("it already existed, and there is no terminal to ask on\n  init would remove the utility model binding (`"), "{out}");
    assert!(fs::read_to_string(dm.join("profiles.json")).unwrap().contains("\"utility\""));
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
    // Only `darkmux-*` skills are installed, from any source. Why: #3795.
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


/// All fake. A test build never reads `config.json`, so a verb's settings come from [`console_env`]. Why: #811.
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
    fs::write(
        darkmux_home.join("lab-registry.json"),
        r#"{"fixtures":{"alpha":{"path":"/opt/fake-fixtures/alpha","content_hash":"h1","hashed_at":"2026-01-01T00:00:00Z","manifest_version":"1"},"beta":{"path":"/Volumes/FakeWork/beta","content_hash":"h2","hashed_at":"2026-01-01T00:00:00Z","manifest_version":"2"}}}"#,
    )
    .unwrap();
}

const CONSOLE_ENV_ONLY: &[(&str, &str)] = &[
    ("DARKMUX_HOST_SOURCE_SCRIPT", "/opt/fake-hostsrc/scenario.json"),
    ("DARKMUX_FINDINGS_DIR", "/opt/fake-findings"),
    ("DARKMUX_MODS_DIR", "/opt/fake-mods"),
    ("DARKMUX_TEMPLATES_DIR", "/opt/fake-templates"),
    ("DARKMUX_SKILLS_DIR", "/opt/fake-skills"),
    ("DARKMUX_IDENTITY_PATH", "/opt/fake-identity/identity.md"),
];

fn spawn_env(cmd: &std::process::Command, key: &str) -> std::path::PathBuf {
    cmd.get_envs()
        .find(|(k, _)| *k == std::ffi::OsStr::new(key))
        .and_then(|(_, v)| v.map(std::path::PathBuf::from))
        .unwrap_or_else(|| panic!("{key} is set on the spawn"))
}

/// The fake `tailscale` shadows the host's real one, which a test build cannot be pointed away from.
fn console_env(cmd: &mut std::process::Command) {
    let (home, darkmux_home) = (spawn_env(cmd, "HOME"), spawn_env(cmd, "DARKMUX_HOME"));
    write_console_fixture(&darkmux_home);
    let flows = home.parent().unwrap().join("srv-fakeflows");
    fs::create_dir_all(&flows).unwrap();
    // Residue, so doctor's `temp residue` row prints the temp directory's path.
    fs::create_dir_all(spawn_env(cmd, "TMPDIR").join("darkmux-out-coder-1")).unwrap();
    let fake_bin = home.parent().unwrap().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let tool = fake_bin.join("tailscale");
    fs::write(&tool, "#!/bin/sh\necho 'fake tailscale: not running' >&2\nexit 1\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // Warm-up: the first exec of a fresh executable can take seconds on macOS. Why: #2976.
    let _ = std::process::Command::new(&tool).arg("warm-up").status();
    let path = format!("{}:{}", fake_bin.display(), spawn_env(cmd, "PATH").display());
    cmd.env("PATH", path)
        .env("DARKMUX_LMS_BIN", "/opt/fake/bin/lms")
        .env("DARKMUX_FLOWS_DIR", &flows)
        .env("DARKMUX_DAEMON_CORS_ORIGINS", "https://studio.tailnet-example.ts.net")
        .env("DARKMUX_MACHINE_ID", "studio")
        .envs(CONSOLE_ENV_ONLY.iter().copied());
}

/// A color escape could split the text a check looks for.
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

/// A port counts only as a whole number: doctor prints pids, and 18766 is not port 8766. Why: #3673.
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

#[test]
fn doctor_keeps_its_rows_and_withholds_the_execution_surface_from_a_remote_viewer() {
    let listener = [("DARKMUX_FLEET_LISTENER_ENABLED", "true"), ("DARKMUX_FLEET_LISTENER_PORT", "8766"), ("DARKMUX_FLEET_BUSY_POLICY", "queue")];
    // `-v` prints every row; plain `doctor` prints a subset.
    let remote = console_run(&["doctor", "-v"], true, &listener);
    assert_no_console_secret("doctor", &remote);
    // The temp directory is outside the home here, as it is on macOS.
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
    // The parse error names type and position only: a wrong-typed value may be a pasted credential. Why: #3642.
    // Doctor wraps long rows: compare on single-spaced text.
    assert!(local.split_whitespace().collect::<Vec<_>>().join(" ").contains("does not parse"), "{local}");
    assert!(!local.contains("/opt/fake-wrongtype-path"), "the wrong-typed value is quoted nowhere:\n{local}");
    assert!(names_tmpdir(&local), "this machine reads its temp directory:\n{local}");
}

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

/// The panel list is the generated table, so a new panel is covered. Why: #3157.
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
    // A failed panel still says why: its stderr is redacted, not dropped. Why: #3157.
    if let Some(body) = remote_bodies.get("machine-status") {
        let (_, local) = get("machine-status", false);
        let (local_err, remote_err) = (local["stderr_tail"].as_str().unwrap_or_default(), body["stderr_tail"].as_str().unwrap_or_default());
        if local_err.is_empty() || remote_err.is_empty() {
            failures.push(format!("machine-status: the reason it failed is not shown to a remote viewer: local {local_err:?}, remote {remote_err:?}"));
        }
    }
    // `hosted` and `laptop` also name credential pointers; as public names they stay readable. Why: #3157.
    for (id, names) in [("profile-list", &["cloud", "relayed", "hosted", "relay"][..]), ("machine-list", &["laptop", "peer2"][..]), ("lab-fixture-list", &["alpha", "beta"][..])] {
        let text = remote_bodies.get(id).map(text_of).unwrap_or_default();
        for name in names {
            if !text.split(|c: char| !(c.is_alphanumeric() || c == '-')).any(|w| w == *name) {
                failures.push(format!("{id}: the public name `{name}` is not shown to a remote viewer:\n{text}"));
            }
        }
    }
    let (_, local_fixtures) = get("lab-fixture-list", false);
    for s in ["/opt/fake-fixtures/alpha", "/Volumes/FakeWork/beta"] {
        if !text_of(&local_fixtures).contains(s) {
            failures.push(format!("this machine does not read `{s}`: {local_fixtures}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    let (_, config) = get("config-list", true);
    let notice = config["withheld"].as_str().unwrap_or_default();
    assert!(notice.contains("shown on this machine only") && notice.contains("darkmux config list") && notice.contains("studio"), "{config}");
    let (code, local) = get("config-list", false);
    assert_eq!(code, 200);
    let text = local["ansi_text"].as_str().unwrap();
    for s in ["100.64.77.9", "8766", "nFAKENODE", "/srv/fakeoutbox"] {
        assert!(text.contains(s), "this machine reads `{s}`: {text}");
    }
    assert_eq!(local["withheld"].as_str().unwrap_or_default(), "", "nothing is withheld from this machine");
}

/// The records come from a peer, so only the field's meaning can withhold the address. Why: #3157.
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

/// An endpoint's host is an address even when it is spelled like a public machine name. Why: #3157.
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


/// An identifier containing `stuck` fails to unload.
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

/// The daemon address is a closed port, so `--remote` reads the child's own empty roster instead.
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

/// `lms unload` can exit 0 with the model still resident, so the eject lists the loads again. Why: #3953.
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

/// Leads its own process group, as a server darkmux started does. Why: #3450.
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

    /// A zombie counts as gone.
    fn alive(&self) -> bool {
        let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &self.0.id().to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout);
        !stat.trim().is_empty() && !stat.trim_start().starts_with('Z')
    }

    /// `stamp` replaces the real start stamp, for a record its process no longer matches. Why: #3450.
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
            model_dir: None,
            model_files: None,
        };
        darkmux_types::engine_record::write_in(&home.join("run").join("engines"), &rec).unwrap();
    }
}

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

/// Why: #3450.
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

/// Why: #3450.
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
    // `--remote` answers for the peers only, never with this machine's own list.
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

/// launchd stops it with SIGTERM; a closed terminal sends SIGHUP. Why: #3496.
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

/// `fake_tailscale.py` follows Tailscale 1.102.4's own `serve` code. Why: #3560.
/// It refuses a publish unless darkmux's record for `port` is already on disk.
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
    // Sam's phone, the source address of every forwarded request below.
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

const FAKE_TAILNET_OPERATOR: &str =
    r#"{"TCP":{"80":{"HTTP":true}},"Web":{"studio.example.ts.net:80":{"Handlers":{"/":{"Proxy":"http://127.0.0.1:8765"}}}}}"#;

/// Why: #3560.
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

    // A paired device whose pairing recorded its tailnet user. Why: #3560.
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

    let (mut child, log) = spawn("off");
    let reply = whoami(Some(&token));
    assert!(reply.starts_with("HTTP/1.1 403") && reply.contains(r#""code":"not_local""#), "{reply}");
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert_eq!(read("args.log"), "", "off ran the tool: {}", said(&log));

    let (mut child, log) = spawn("tailscale");
    assert!(said(&log).contains(&format!("on the tailnet at {url}")), "{}", said(&log));
    assert_eq!(changes(), std::slice::from_ref(&publish), "{}", said(&log));
    let reply = whoami(Some(&token));
    assert!(reply.starts_with("HTTP/1.1 200") && reply.contains(r#""via":"tailnet""#), "{reply}\n{}", said(&log));
    let reply = whoami(None);
    assert!(reply.starts_with("HTTP/1.1 401") && reply.contains(r#""code":"unauthorized""#), "{reply}");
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
    assert!(read("args.log").lines().filter(|l| l.starts_with("whois")).all(|l| l == "whois --json 100.64.1.2"), "{}", read("args.log"));
    unsafe { libc::kill(child.id() as i32, libc::SIGINT) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert!(said(&log).contains(&format!("removed its tailnet entry ({url})")), "{}", said(&log));
    assert_eq!(changes(), [publish.clone(), off.clone()]);
    assert_eq!(config(), operator, "only darkmux's entry was removed");

    // Killed: its entry and record stay for the next start to reap.
    let (mut child, _log) = spawn("tailscale");
    unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
    exits_within(&mut child, std::time::Duration::from_secs(20)).expect("killed");
    assert_eq!(
        config()["Web"][format!("studio.example.ts.net:{port}")]["Handlers"]["/"]["Proxy"],
        format!("http://127.0.0.1:{port}"),
        "a killed client serve leaves its entry"
    );
    assert!(home.join("client-remote").join(format!("{port}.json")).is_file(), "and its record");
    let (mut child, log) = spawn("off");
    assert!(said(&log).contains("removed the tailnet entry a stopped client serve left"), "{}", said(&log));
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let (_, status) = exits_within(&mut child, std::time::Duration::from_secs(20)).expect("client serve exits");
    assert_eq!(status.code(), Some(0), "{}", said(&log));
    assert_eq!(config(), operator, "off removed only its own leftover");
    assert_eq!(changes(), [publish.clone(), off.clone(), publish.clone(), off.clone()]);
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

/// The handlers are installed before anything is printed, reaped or published. Why: #3560.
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

/// A container can hold such a connection open, so the drain is bounded inside launchd's own wait. Why: #3496.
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

/// A preview start finished during the drain could leave a container nothing stops. Why: #3496.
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

/// A repository and a state root for `mission launch coder-phase`, whose coder step fails: docker refuses it.
struct FailingCoder {
    _tmp: TempDir,
    root: std::path::PathBuf,
}

impl FailingCoder {
    fn new() -> Self {
        use darkmux_types::host_git::fixture::git;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let this = Self { _tmp: tmp, root };
        fs::create_dir_all(this.at("repo")).unwrap();
        fs::create_dir_all(this.at("state")).unwrap();
        git(&this.at("repo"), &["init", "-q"]);
        git(&this.at("repo"), &["commit", "-q", "--allow-empty", "-m", "init"]);
        fs::write(this.at("state/profiles.json"), responding_endpoint_profiles_json(9)).unwrap();
        this
    }

    fn at(&self, rel: &str) -> std::path::PathBuf {
        self.root.join(rel)
    }

    fn command(&self, args: &[&str]) -> std::process::Command {
        let mut cmd = darkmux_std_cmd();
        cmd.current_dir(self.at("repo"))
            .env("DARKMUX_HOME", self.at("state"))
            .env("DARKMUX_PROFILES", self.at("state/profiles.json"))
            .args(args);
        cmd
    }

    fn launch(&self) -> std::process::Command {
        self.launch_at(&self.at("wt").display().to_string())
    }

    /// `docker` first on `cmd`'s PATH.
    fn under(&self, mut cmd: std::process::Command, docker: &str) -> std::process::Command {
        use std::os::unix::fs::PermissionsExt;
        fs::create_dir_all(self.at("bin")).unwrap();
        fs::write(self.at("bin/docker"), docker.replace("@root@", &self.root.display().to_string()).replace("@version@", env!("CARGO_PKG_VERSION"))).unwrap();
        fs::set_permissions(self.at("bin/docker"), fs::Permissions::from_mode(0o755)).unwrap();
        cmd.env("PATH", format!("{}:{}", self.at("bin").display(), std::env::var("PATH").unwrap()));
        cmd
    }

    fn launch_under(&self, docker: &str) -> std::process::Command {
        let mut launch = self.under(self.launch(), docker);
        launch.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        launch
    }

    fn launch_at(&self, workdir: &str) -> std::process::Command {
        let workdir = format!("workdir={workdir}");
        self.command(&["mission", "launch", "coder-phase", "--param", "task=fix it", "--param", &workdir, "--param", "branch=feat/x", "--param", "base=main"])
    }

    fn mission(&self) -> String {
        fs::read_dir(self.at("state/missions")).unwrap().next().unwrap().unwrap().file_name().into_string().unwrap()
    }

    fn record(&self, file: &str) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.at("state/missions").join(self.mission()).join(file)).unwrap()).unwrap()
    }
}

fn ran(mut cmd: std::process::Command) -> (bool, String) {
    let out = cmd.output().unwrap();
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// Why: #3743.
#[test]
fn aborting_a_failed_coder_launch_removes_what_it_made_and_keeps_its_outcome() {
    use darkmux_types::host_git::fixture::git;
    for whole_mission in [false, true] {
        let f = FailingCoder::new();
        let (ok, said) = ran(f.launch());
        assert!(!ok && f.at("wt").exists(), "the coder failed in a worktree it made: {said}");
        let (mission, before) = (f.mission(), f.record("envelope.json"));
        assert_eq!(before["status"], "error", "{before}");
        let phase = before["phases"][0]["phase_id"].as_str().unwrap().to_string();
        assert_eq!(f.record(&format!("phases/{phase}.json"))["status"], "complete", "the launch closed it so: {said}");
        let abort = |args: &[&str]| {
            let all: Vec<&str> = ["mission", "abort", &mission].into_iter().chain(args.iter().copied()).collect();
            ran(f.command(&all))
        };
        let scope: Vec<&str> = if whole_mission { vec![] } else { vec!["--phase", &phase] };

        fs::write(f.at("wt/by-hand"), "x").unwrap();
        let (ok, said) = abort(&scope);
        assert!(ok && f.at("wt/by-hand").exists(), "work found nowhere else was deleted: {said}");
        let delete = said.split('`').find(|s| s.contains("worktree remove --force")).expect("the command that deletes it");
        assert!(delete.contains("branch -D feat/x"), "{said}");
        assert!(!said.contains("left to tear down"), "{said}");

        fs::remove_file(f.at("wt/by-hand")).unwrap();
        let tip = git(&f.at("repo"), &["rev-parse", "feat/x"]);
        let (ok, said) = abort(&scope);
        assert!(ok && !f.at("wt").exists(), "the worktree is still there: {said}");
        assert!(git(&f.at("repo"), &["branch", "--list", "feat/x"]).trim().is_empty(), "the branch is still there: {said}");
        assert!(said.contains(tip.trim()), "it names the commit the branch was at: {said}");
        assert_eq!(f.record("envelope.json"), before, "the mission's recorded outcome changed");
    }
}

/// Why: #4033.
#[test]
fn a_failed_coder_run_names_the_runtimes_error_in_the_terminal_and_in_mission_show() {
    let f = FailingCoder::new();
    let docker = "#!/bin/sh\ncase \"$1\" in\n  image) printf 'sha256:%064d|@version@\\n' 1 ;;\n  run) echo 'dispatching to model: m' >&2; \
                  printf 'dispatch failed: streaming request transport failure: refused\\033[2J\\na later note\\033[2J\\n' >&2; exit 1 ;;\nesac\n";
    let (ok, said) = ran(f.under(f.launch(), docker));
    assert!(!ok, "{said}");
    let why = "coder dispatch exited 1: dispatch failed: streaming request transport failure: refused";
    assert!(said.contains(why) && said.contains("a later note"), "the terminal does not name the reason: {said}");
    assert!(!said.contains("\u{1b}[2J"), "what the runtime printed reached the terminal raw: {said}");
    let (_, shown) = ran(f.command(&["mission", "show", &f.mission()]));
    assert!(shown.contains(&format!("error: {why}")), "{shown}");
}

/// A signal records the abort and deletes nothing; `mission abort` or `finalize` after it cleans up. Why: #4045.
#[test]
fn a_coder_launch_a_signal_stopped_keeps_its_worktree_until_the_mission_is_ended_by_command() {
    use darkmux_types::host_git::fixture::git;
    for verb in ["abort", "finalize"] {
        let f = FailingCoder::new();
        let mut child = f.launch_under(LASTING_DOCKER).spawn().unwrap();
        wait_for(|| f.at("listed").exists());
        fs::write(f.at("wt/by-hand"), "x").unwrap();
        // SAFETY: the launch this test started, still its unreaped child.
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
        assert_eq!(child.wait().unwrap().code(), Some(130));

        let before = f.record("envelope.json");
        let phase = before["phases"][0]["phase_id"].as_str().unwrap().to_string();
        let phase_file = format!("phases/{phase}.json");
        let recorded = || (f.record("mission.json")["status"].clone(), f.record(&phase_file)["status"].clone());
        assert_eq!(recorded(), ("aborted".into(), "abandoned".into()), "{before}");
        assert!(f.at("wt/by-hand").exists(), "Ctrl-C deletes nothing");

        let end = || ran(f.command(&["mission", verb, &f.mission()]));
        let (ok, said) = end();
        assert!(ok && f.at("wt/by-hand").exists(), "unsaved work was deleted: {said}");
        assert!(said.contains("kept worktree") && said.contains("branch -D feat/x"), "{said}");

        fs::remove_file(f.at("wt/by-hand")).unwrap();
        let (ok, said) = end();
        assert!(ok && !f.at("wt").exists(), "the worktree is still there: {said}");
        assert!(git(&f.at("repo"), &["branch", "--list", "feat/x"]).trim().is_empty(), "the branch is still there: {said}");
        assert_eq!(recorded(), ("aborted".into(), "abandoned".into()));
        assert_eq!(f.record("envelope.json"), before, "the recorded outcome changed");
    }
}

fn signal_to(child: &std::process::Child, signal: i32) {
    // SAFETY: a launch this test started, still its unreaped child.
    assert_eq!(unsafe { libc::kill(child.id() as i32, signal) }, 0);
}

/// `command` has read its mission's records and waits in its first git call, `asked` made, until `go-on`.
fn hold_its_git(command: &mut std::process::Command, root: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var("PATH").unwrap();
    let held = format!(
        "#!/bin/sh\nPATH='{path}'\n: > '{root}/asked'\ni=0; while [ ! -e '{root}/go-on' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done\nexec git \"$@\"\n",
        root = root.display()
    );
    let bin = root.join("held");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("git"), held).unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).unwrap();
    command.env("PATH", format!("{}:{}:{path}", bin.display(), docker_shim_dir().display()));
}

/// The abort is recorded while the phase is open and the launch still stops from the signal. Why: #4045.
#[test]
fn an_abort_that_overlaps_a_signal_removes_the_worktree_in_either_order() {
    use darkmux_types::host_git::fixture::git;
    let slow = LASTING_DOCKER.replace("  kill) ", "  kill) : > stopping; i=0; while [ ! -e let-go ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; ");
    for signal_first in [true, false] {
        let f = FailingCoder::new();
        let mut child = f.launch_under(&slow).spawn().unwrap();
        wait_for(|| f.at("listed").exists());
        fs::write(f.at("wt/by-hand"), "x").unwrap();
        let start_abort = || {
            let abort = piped(f.command(&["mission", "abort", &f.mission()]));
            wait_for(|| f.record("mission.json")["status"] == "aborted");
            abort
        };
        let abort = if signal_first {
            signal_to(&child, libc::SIGINT);
            wait_for(|| f.at("stopping").exists());
            start_abort()
        } else {
            // Held, so it meets both at once, and may name either.
            signal_to(&child, libc::SIGSTOP);
            let abort = start_abort();
            signal_to(&child, libc::SIGINT);
            signal_to(&child, libc::SIGCONT);
            wait_for(|| f.at("stopping").exists());
            abort
        };
        fs::write(f.at("let-go"), "").unwrap();
        let (ok, said) = ended_saying(abort);
        assert_eq!(child.wait().unwrap().code(), Some(130));

        let mission = f.at("state/missions").join(f.mission());
        let steps: String = walkdir_files(&mission.join("steps")).iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        assert!(!signal_first || steps.contains("SIGINT"), "the signal stopped the launch: {steps}");
        assert!(ok && !said.contains("failed"), "signal first: {signal_first}: {said}");
        assert!(!f.at("wt").exists(), "the worktree is still there (signal first: {signal_first}): {said}");
        assert!(git(&f.at("repo"), &["branch", "--list", "feat/x"]).trim().is_empty(), "the branch is still there: {said}");
        let flows: String = walkdir_files(&f.at("state/flows")).iter().map(|p| fs::read_to_string(p).unwrap()).collect();
        let count = |action: &str| flows.matches(&format!("\"{action}\"")).count();
        assert_eq!((count("mission.run.abort"), count("mission.abort"), count("mission.close")), (1, 1, 0), "signal first: {signal_first}: {said}");
    }
}

/// The abort read the phase as open, and the signal ended all of it before the abort was recorded. Why: #4045.
#[test]
fn an_abort_that_lost_to_a_signal_keeps_the_unsaved_work() {
    use darkmux_types::host_git::fixture::git;
    for committed in [false, true] {
        let f = FailingCoder::new();
        let mut child = f.launch_under(LASTING_DOCKER).spawn().unwrap();
        wait_for(|| f.at("listed").exists());
        fs::write(f.at("wt/by-hand"), "x").unwrap();
        if committed {
            git(&f.at("wt"), &["add", "by-hand"]);
            git(&f.at("wt"), &["commit", "-q", "-m", "by hand"]);
        }

        let mut abort = f.command(&["mission", "abort", &f.mission()]);
        hold_its_git(&mut abort, &f.root);
        let abort = piped(abort);
        wait_for(|| f.at("asked").exists());

        signal_to(&child, libc::SIGINT);
        assert_eq!(child.wait().unwrap().code(), Some(130));
        assert_eq!(f.record("mission.json")["status"], "aborted", "the signal recorded it, not the abort");
        fs::write(f.at("go-on"), "").unwrap();
        let (_, said) = ended_saying(abort);
        assert!(said.contains("not by this command") && !said.contains("failed"), "the abort had read the phase as open: {said}");
        assert!(f.at("wt/by-hand").exists(), "unsaved work was deleted (committed: {committed}): {said}");
        assert!(!git(&f.at("repo"), &["branch", "--list", "feat/x"]).trim().is_empty(), "its branch was deleted: {said}");
    }
}

/// Its launch, whose `git worktree add` is done and is held there until `go-on`.
fn launch_held_while_git_makes_the_worktree(f: &FailingCoder, mut launch: std::process::Command) -> std::process::Child {
    use std::os::unix::fs::PermissionsExt;
    let slow = format!(
        "#!/bin/sh\nPATH='{}'\ngit \"$@\"\ncode=$?\ncase \" $* \" in *' worktree add '*)\n  : > '{root}/made'\n  \
         i=0; while [ ! -e '{root}/go-on' ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done ;;\nesac\nexit $code\n",
        std::env::var("PATH").unwrap(),
        root = f.root.display()
    );
    fs::write(f.at("bin/git"), slow).unwrap();
    fs::set_permissions(f.at("bin/git"), fs::Permissions::from_mode(0o755)).unwrap();
    let child = launch.spawn().unwrap();
    wait_for(|| f.at("made").exists());
    child
}

/// git finished the checkout, and the abort lands before the step that ran it ends. Why: #3743, #3763.
#[test]
fn aborting_while_the_worktree_is_being_made_removes_it_and_its_branch() {
    use darkmux_types::host_git::fixture::git;
    for whole_mission in [true, false] {
        let f = FailingCoder::new();
        let mut child = launch_held_while_git_makes_the_worktree(&f, f.launch_under(LASTING_DOCKER));

        let mission = f.mission();
        let phase = f.record("mission.json")["phase_ids"][0].as_str().unwrap().to_string();
        let scope: Vec<&str> = if whole_mission { vec![] } else { vec!["--phase", &phase] };
        let args: Vec<&str> = ["mission", "abort", &mission].into_iter().chain(scope).collect();
        let abort = piped(f.command(&args));
        let (file, ended) = if whole_mission { ("mission.json".to_string(), "aborted") } else { (format!("phases/{phase}.json"), "abandoned") };
        wait_for(|| f.record(&file)["status"] == ended);
        fs::write(f.at("go-on"), "").unwrap();
        let (ok, said) = ended_saying(abort);
        assert!(!child.wait().unwrap().success());

        assert!(ok && !f.at("wt").exists(), "the worktree is still there: {said}");
        assert!(git(&f.at("repo"), &["branch", "--list", "feat/x"]).trim().is_empty(), "the branch is still there: {said}");
        assert!(!f.at("listed").exists(), "the coder never started: {said}");
        assert_eq!(f.record(&format!("phases/{phase}.json"))["status"], "abandoned");
        let stop = if whole_mission { "darkmux mission abort" } else { "darkmux mission abort --phase" };
        assert_eq!(f.record("envelope.json")["stop_reason"], stop, "the run reads as aborted");
    }
}

/// The worktree step is recorded complete, so that the abort can delete what it made. Why: #3763.
#[test]
fn a_step_that_needs_the_worktree_of_an_aborted_phase_never_starts() {
    let f = FailingCoder::new();
    let step = |id: &str, then: &str| {
        let command = format!("echo {id} >> '{root}/ran'; {then}", root = f.root.display());
        serde_json::json!([{ "id": format!("{id}-step"), "kind": "procedural.shell", "config": { "command": command } }])
    };
    let writes = format!(": > '{}/work'", f.at("wt").display());
    let mut config: serde_json::Value = serde_json::from_str(include_str!("../templates/builtin/mission-configs/coder-phase.json")).unwrap();
    config["id"] = "two-phases".into();
    config["phases"].as_array_mut().unwrap().push(serde_json::json!({ "id": "two", "tasks": [
        { "id": "needs", "depends_on": ["build-worktree"], "steps": step("needs", &writes) },
        { "id": "after", "depends_on": ["needs"], "steps": step("after", &writes) },
        { "id": "alone", "steps": step("alone", "true") },
    ] }));
    fs::create_dir_all(f.at("state/mission-configs")).unwrap();
    fs::write(f.at("state/mission-configs/two-phases.json"), config.to_string()).unwrap();
    let workdir = format!("workdir={}", f.at("wt").display());
    let launch = f.command(&["mission", "launch", "two-phases", "--param", "task=fix it", "--param", &workdir, "--param", "branch=feat/x", "--param", "base=main"]);
    let mut launch = f.under(launch, LASTING_DOCKER);
    launch.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    let mut child = launch_held_while_git_makes_the_worktree(&f, launch);

    let (mission, phases) = (f.mission(), f.record("mission.json")["phase_ids"].clone());
    let (one, two) = (phases[0].as_str().unwrap(), phases[1].as_str().unwrap());
    let abort = piped(f.command(&["mission", "abort", &mission, "--phase", one]));
    wait_for(|| f.record(&format!("phases/{one}.json"))["status"] == "abandoned");
    fs::write(f.at("go-on"), "").unwrap();
    let (ok, said) = ended_saying(abort);
    child.wait().unwrap();

    assert_eq!(fs::read_to_string(f.at("ran")).unwrap_or_default(), "alone\n", "only the step that needs nothing of the aborted phase ran: {said}");
    assert!(ok && !f.at("wt").exists() && !said.contains("uncommitted"), "nothing was written there, and it is gone: {said}");
    for id in ["needs", "after"] {
        let step = f.record(&format!("steps/{two}/{id}-step.json"));
        assert_eq!(step["status"], "abandoned", "{step}");
        assert!(step["output"].as_str().unwrap().contains("the operator aborted the phase of `"), "{step}");
    }
}

/// `two-phases`, whose first phase is aborted while it runs, and what its launch said.
fn coder_phase_after_an_aborted_one(needs_it: bool) -> (FailingCoder, String) {
    let f = FailingCoder::new();
    let command = format!(": > '{root}/started'; while [ ! -e '{root}/go-on' ]; do sleep 0.1; done", root = f.root.display());
    let mut config: serde_json::Value = serde_json::from_str(include_str!("../templates/builtin/mission-configs/coder-phase.json")).unwrap();
    config["id"] = "two-phases".into();
    config["phases"].as_array_mut().unwrap().insert(0, serde_json::json!({ "id": "before", "tasks": [
        { "id": "first", "steps": [{ "id": "first-step", "kind": "procedural.shell", "config": { "command": command } }] },
    ] }));
    if needs_it {
        config["phases"][1]["tasks"][0]["depends_on"] = serde_json::json!(["first"]);
    }
    fs::create_dir_all(f.at("state/mission-configs")).unwrap();
    fs::write(f.at("state/mission-configs/two-phases.json"), config.to_string()).unwrap();
    let workdir = format!("workdir={}", f.at("wt").display());
    let launch = f.command(&["mission", "launch", "two-phases", "--param", "task=fix it", "--param", &workdir, "--param", "branch=feat/x", "--param", "base=main"]);
    let coder = "#!/bin/sh\ncase \"$1\" in\n  image) printf 'sha256:%064d|@version@\\n' 1 ;;\n  \
        run) echo work > '@root@/wt/work'; echo '{\"result\":\"stop\",\"final_assistant\":\"done\",\"turns\":1}' ;;\nesac\n";
    let launch = piped(f.under(launch, coder));
    wait_for(|| f.at("started").exists());

    let (mission, phases) = (f.mission(), f.record("mission.json")["phase_ids"].clone());
    let (ok, said) = ran(f.command(&["mission", "abort", &mission, "--phase", phases[0].as_str().unwrap()]));
    assert!(ok, "{said}");
    fs::write(f.at("go-on"), "").unwrap();
    let (_, said) = ended_saying(launch);

    assert_eq!(f.record(&format!("phases/{}.json", phases[0].as_str().unwrap()))["status"], "abandoned", "{said}");
    (f, said)
}

/// Why: #3763.
#[test]
fn a_coder_phase_that_needs_an_aborted_phase_ends_naming_the_abort() {
    let (f, said) = coder_phase_after_an_aborted_one(true);
    assert!(said.contains("the operator aborted the phase") && !said.contains("internal error"), "{said}");
    assert_eq!(f.record("envelope.json")["stop_reason"], "darkmux mission abort --phase", "{said}");
    assert!(!f.at("wt").exists(), "nothing of it started: {said}");
}

/// Why: #3763.
#[test]
fn aborting_an_earlier_phase_leaves_the_coder_phase_its_sign_off() {
    let (f, said) = coder_phase_after_an_aborted_one(false);
    assert!(!said.contains("the operator aborted the phase"), "another phase's abort ended the coder phase: {said}");
    assert_eq!(f.record("mission.json")["status"], "active", "its work waits for sign-off: {said}");
    assert!(f.at("wt/work").exists(), "{said}");
}

fn piped(mut command: std::process::Command) -> std::process::Child {
    command.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap()
}

fn ended_saying(child: std::process::Child) -> (bool, String) {
    let out = child.wait_with_output().unwrap();
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

/// The coder fails while the abort asks Docker what still runs, so its launch ends the phase first. Why: #3763.
#[test]
fn an_abort_of_a_phase_that_ends_by_itself_first_keeps_its_unsaved_work() {
    let f = FailingCoder::new();
    let held_ps = "  ps) if [ -n \"$HOLD_PS\" ]; then touch asked; i=0; while [ ! -e ended ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done; fi\n     ";
    let docker = LASTING_DOCKER.replace("  ps) ", held_ps);
    let mut child = f.launch_under(&docker).spawn().unwrap();
    wait_for(|| f.at("listed").exists());
    fs::write(f.at("wt/work"), "x").unwrap();

    let phase = f.record("mission.json")["phase_ids"][0].as_str().unwrap().to_string();
    let mut abort = f.under(f.command(&["mission", "abort", &f.mission(), "--phase", &phase]), &docker);
    abort.env("HOLD_PS", "1");
    let abort = piped(abort);
    wait_for(|| f.at("asked").exists());
    fs::write(f.at("go"), "").unwrap();
    child.wait().unwrap();
    fs::write(f.at("ended"), "").unwrap();
    let (ok, said) = ended_saying(abort);

    assert_eq!(f.record(&format!("phases/{phase}.json"))["status"], "complete", "the launch had ended it: {said}");
    assert!(ok && f.at("wt/work").exists(), "it deleted the work of a phase it did not abort: {said}");
    assert!(said.contains("worktree remove --force"), "and says how to delete it: {said}");
}

/// Why: #3743.
#[test]
fn a_relative_workdir_is_recorded_as_the_one_path_the_worktree_is_at() {
    let f = FailingCoder::new();
    fs::create_dir(f.at("repo/src")).unwrap();
    let mut launch = f.launch_at("../../wt");
    launch.current_dir(f.at("repo/src"));
    let (_, said) = ran(launch);
    assert!(f.at("wt").exists(), "read from the folder the launch ran in: {said}");
    let mission = f.mission();
    let tasks = f.at("state/missions").join(&mission).join("tasks");
    let recorded: Vec<String> = walk_json(&tasks).iter().filter_map(|t| t["workdir"].as_str().map(String::from)).collect();
    assert!(!recorded.is_empty() && recorded.iter().all(|w| *w == f.at("wt").display().to_string()), "{recorded:?}");
    let mut abort = f.command(&["mission", "abort", &mission]);
    abort.current_dir(f.at("repo/src"));
    let (ok, said) = ran(abort);
    assert!(ok && !f.at("wt").exists(), "{said}");
}

fn walk_json(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let paths = fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    paths.flat_map(|p| if p.is_dir() { walk_json(&p) } else { vec![serde_json::from_slice(&fs::read(&p).unwrap()).unwrap()] }).collect()
}

/// `docker run` holds until `go`; `ps` lists what `run` started, with its labels, until `kill`. Why: #3743.
const LASTING_DOCKER: &str = r##"#!/bin/sh
cd '@root@' || exit 1
case "$1" in
  image) printf 'sha256:%064d|@version@\n' 1 ;;
  run)
    n= pid= start= machine= ns= last=
    for a in "$@"; do
      [ "$last" = --name ] && n=$a
      case "$a" in
        darkmux.dispatch.host-pid=*) pid=${a#*=} ;;
        darkmux.dispatch.host-start=*) start=${a#*=} ;;
        darkmux.dispatch.host-machine=*) machine=${a#*=} ;;
        darkmux.dispatch.host-pid-ns=*) ns=${a#*=} ;;
      esac
      last=$a
    done
    printf '%s\t%s\t%s\t%s\t%s\n' "$n" "$pid" "$start" "$machine" "$ns" > listed
    i=0; while [ ! -e go ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done
    exit 97 ;;
  ps) [ -e go ] || cat listed 2>/dev/null; exit 0 ;;
  kill) [ -e stubborn ] && exit 1; [ -d wt ] && echo "$2" >> killed-first; touch go ;;
esac
"##;

/// Its sandbox outlives a launch killed with -9, and would go on writing where the worktree was. Why: #3743.
#[test]
fn an_abort_after_a_killed_launch_stops_its_sandbox_before_it_deletes() {
    let f = FailingCoder::new();
    let mut child = f.launch_under(LASTING_DOCKER).spawn().unwrap();
    wait_for(|| f.at("listed").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    let mission = f.mission();
    let ours = fs::read_to_string(f.at("listed")).unwrap();
    fs::write(f.at("listed"), format!("{}{ours}", ours.replace(&mission, "another"))).unwrap();
    let (ok, said) = ran(f.under(f.command(&["mission", "abort", &mission]), LASTING_DOCKER));
    let killed = fs::read_to_string(f.at("killed-first")).expect("the sandbox was killed while the worktree was there");
    assert_eq!(killed.trim(), ours.split('\t').next().unwrap(), "only its own");
    assert!(ok && !f.at("wt").exists(), "{said}");
}

/// Why: #3743.
#[test]
fn an_abort_that_cannot_stop_the_sandbox_keeps_the_worktree() {
    let f = FailingCoder::new();
    let mut child = f.launch_under(LASTING_DOCKER).spawn().unwrap();
    wait_for(|| f.at("listed").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    fs::write(f.at("stubborn"), "").unwrap();
    let (ok, said) = ran(f.under(f.command(&["mission", "abort", &f.mission()]), LASTING_DOCKER));
    fs::write(f.at("go"), "").unwrap();
    assert!(ok && f.at("wt").exists() && said.contains("could not be stopped"), "{said}");
}

fn wait_for(there: impl Fn() -> bool) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !there() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(there(), "it never came");
}

/// The docker here waits for the test, so the launch is caught while its coder step runs. Why: #3743.
#[test]
fn a_launch_holds_its_lock_until_it_exits() {
    let f = FailingCoder::new();
    let mut child = f.launch_under(LASTING_DOCKER).spawn().unwrap();
    wait_for(|| f.at("listed").exists());
    let lock = f.at("state/missions").join(f.mission()).join("launch.lock");
    let while_running = darkmux_types::flock::try_lock_exclusive(&lock).unwrap().is_some();
    fs::write(f.at("go"), "").unwrap();
    assert!(!child.wait().unwrap().success());
    assert!(!while_running, "the lock was free while the launch ran");
    assert!(darkmux_types::flock::try_lock_exclusive(&lock).unwrap().is_some(), "the lock outlived the launch");
}
