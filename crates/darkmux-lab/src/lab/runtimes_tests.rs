//! (#3831) A lab run's preflight over a workload's declared runtimes.

use super::*;
use crate::workloads::types::{WorkloadManifest, WorkloadSource};
use darkmux_sandbox::BackendKind;

fn loaded(runtimes: serde_json::Value) -> LoadedWorkload {
    let manifest: WorkloadManifest = serde_json::from_value(serde_json::json!({
        "schema_version": "1.3",
        "workload": {"id": "w", "provider": "coding-task", "runtimes": runtimes}
    }))
    .unwrap();
    LoadedWorkload {
        manifest,
        base_dir: std::path::PathBuf::from("/nowhere"),
        source: WorkloadSource::User,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
    }
}

/// A fake image resolution: the pinned image, else darkmux's runtime image by name.
fn pinned_or_runtime(pinned: Option<&str>, _: &RunPlacement) -> anyhow::Result<String> {
    Ok(pinned.unwrap_or("darkmux-runtime").to_string())
}

/// A fake image that has Node 24.22.3 and Python 3.13.1.
fn image_with_24_and_313(_image: &str, command: &str) -> std::result::Result<String, String> {
    match command {
        "node --version" => Ok("v24.22.3\n".into()),
        "python3 --version" => Ok("Python 3.13.1\n".into()),
        other => Err(format!("no {other}")),
    }
}

fn placed(kind: BackendKind, tests_on_host: bool) -> RunPlacement {
    RunPlacement {
        sandbox: Ok(kind),
        tests_on_host,
        read: None,
    }
}

/// The install folder of `runtime` at `version` on this host, in the test
/// build's isolated toolchains folder.
fn install_of(runtime: &str, version: &str) -> Option<std::path::PathBuf> {
    let platform = darkmux_platform::current().node_release_platform()?;
    Some(
        darkmux_types::config_access::toolchains_dir()
            .join(format!("{runtime}-{version}-{platform}")),
    )
}

/// (#3831) A declaration no machine could supply refuses the run under any
/// sandbox, Docker included, naming the workload, the runtime, the version
/// and the way out; nothing is fetched for it.
#[test]
fn the_preflight_refuses_a_declaration_no_machine_could_supply() {
    darkmux_types::run_in_own_process!();
    for kind in [BackendKind::Docker, BackendKind::Seatbelt] {
        let why = preflight(
            &loaded(serde_json::json!({"node": "25"})),
            &placed(kind, false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            why.contains("workload \"w\"")
                && why.contains("Node 25")
                && why.contains("it pins")
                && why.contains("Docker"),
            "{why}"
        );
        let why = preflight(
            &loaded(serde_json::json!({"rubby": "3"})),
            &placed(kind, false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            why.contains("`rubby`") && why.contains("`node`, `python`"),
            "{why}"
        );
        let why = preflight(
            &loaded(serde_json::json!({"python": "^3.13"})),
            &placed(kind, false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            why.contains("does not read") && why.contains("`3.13`"),
            "{why}"
        );
    }
    let installs = std::fs::read_dir(darkmux_types::config_access::toolchains_dir())
        .map(|d| d.count())
        .unwrap_or(0);
    assert_eq!(installs, 0, "nothing was fetched");
}

/// (#3831) Where the run gets darkmux's runtimes (a sandbox on the host, or
/// tests on the host) the preflight installs each declared build, verified,
/// before any model loads; under Docker it installs nothing (the image
/// supplies the runtimes). A workload that declares nothing is untouched.
#[test]
fn the_preflight_installs_the_declared_builds_only_where_darkmux_supplies_them() {
    darkmux_types::run_in_own_process!();
    let both = loaded(serde_json::json!({"node": "24", "python": "3.13"}));
    let platform = darkmux_platform::current().node_release_platform();
    if darkmux_crew::managed_toolchain::declared::resolve(
        &both.manifest.workload.runtimes,
        platform,
    )
    .is_err()
    {
        return;
    }
    let (node, python) = (
        install_of("node", "24.22.3").unwrap(),
        install_of("python", "3.13.18").unwrap(),
    );
    preflight(
        &loaded(serde_json::json!({})),
        &placed(BackendKind::Seatbelt, false),
    )
    .unwrap();
    let measured = preflight_with(&both, &placed(BackendKind::Docker, false), &pinned_or_runtime, &image_with_24_and_313).unwrap();
    assert_eq!(measured.get("node").map(String::as_str), Some("24.22.3"), "measured in the image");
    assert!(
        !node.exists() && !python.exists(),
        "Docker: the image supplies the runtimes"
    );
    preflight(&both, &placed(BackendKind::Seatbelt, false)).unwrap();
    let marker = darkmux_crew::managed_toolchain::MARKER;
    assert!(node.join("bin/node").is_file() && python.join("bin/python3.13").is_file());
    assert!(node.join(marker).is_file() && python.join(marker).is_file());
    std::fs::remove_dir_all(&python).unwrap();
    preflight_with(
        &loaded(serde_json::json!({"python": "3.13"})),
        &placed(BackendKind::Docker, true),
        &pinned_or_runtime,
        &image_with_24_and_313,
    )
    .unwrap();
    assert!(
        python.join("bin/python3.13").is_file(),
        "tests on the host get it too"
    );
}

/// (#3831) The manifest's `isolation.runtimes`: each declared runtime's
/// exact version where darkmux supplied it, nothing elsewhere.
#[test]
fn the_record_is_the_exact_version_where_darkmux_supplies_it() {
    let Some(platform) = darkmux_platform::current().node_release_platform() else {
        return;
    };
    let declared: Declarations = [("node".to_string(), "24".to_string())].into();
    assert_eq!(
        supplied(&declared, true),
        [("node".to_string(), "24.22.3".to_string())].into(),
        "on {platform}"
    );
    assert!(supplied(&declared, false).is_empty());
    assert!(supplied(&Declarations::new(), true).is_empty());
    assert!(
        supplied_here(&placed(BackendKind::Seatbelt, false))
            && supplied_here(&placed(BackendKind::Landlock, false))
    );
    assert!(
        supplied_here(&placed(BackendKind::Docker, true))
            && !supplied_here(&placed(BackendKind::Docker, false))
    );
    assert!(!supplied_here(&RunPlacement {
        sandbox: Err("refused".into()),
        tests_on_host: false,
        read: None
    }));
}

/// (#3831, contract 7) `runtimes` is a known workload key: the unknown-key
/// gate passes a document that declares it, refuses a version that is not a
/// string (naming the path and the type) and a misspelled key (naming
/// `runtimes`), and a 1.3 workload is not newer than this darkmux.
#[test]
fn the_gate_knows_the_runtimes_key() {
    use darkmux_types::user_files::{check_text_and, no_retired, UserFileKind};
    let check = |doc: serde_json::Value| {
        check_text_and::<WorkloadManifest>(
            UserFileKind::Workload,
            std::path::Path::new("w.json"),
            &doc.to_string(),
            &no_retired,
            &|_| Vec::new(),
        )
        .map(|p| p.to_string())
    };
    let doc = |runtimes: serde_json::Value| serde_json::json!({"schema_version": "1.3", "workload": {"id": "w", "provider": "coding-task", "runtimes": runtimes}});
    assert_eq!(
        check(doc(serde_json::json!({"node": "24", "python": "3.13"}))),
        None
    );
    let why = check(doc(serde_json::json!({"node": 24}))).unwrap();
    assert!(
        why.contains("workload.runtimes.node") && why.contains("string"),
        "{why}"
    );
    let why = check(serde_json::json!({"workload": {"id": "w", "provider": "coding-task", "runtime": {"node": "24"}}})).unwrap();
    assert!(
        why.contains("`workload.runtime`") && why.contains("workload.runtimes"),
        "{why}"
    );
}

/// A workload pinning `image` and declaring `runtimes`.
fn pinned(image: Option<&str>, runtimes: serde_json::Value) -> LoadedWorkload {
    let mut l = loaded(runtimes);
    l.manifest.workload.image = image.map(str::to_string);
    l
}

/// (#3832) Under Docker each declared runtime is measured in the image the
/// run's work runs in, and a declaration that does not name what the image
/// has refuses the run before it starts, naming the workload, the declared
/// and found versions, the image and the command. The review's two cases:
/// no pinned image (darkmux's runtime image has Node 22) and a pinned
/// `node:22-bookworm`, each declaring Node 24.
#[test]
fn a_docker_runs_declared_runtime_is_measured_in_its_image_and_a_mismatch_is_refused() {
    let node22 = |_: &str, command: &str| match command {
        "node --version" => Ok("v22.21.1\n".to_string()),
        _ => Err("sh: python3: not found".to_string()),
    };
    let seen = std::cell::RefCell::new(Vec::new());
    let resolve = |pinned: Option<&str>, _: &RunPlacement| -> anyhow::Result<String> {
        seen.borrow_mut().push(pinned.map(str::to_string));
        Ok(pinned.map_or("sha256:runtime".to_string(), str::to_string))
    };
    for (image, label) in [(None, "darkmux-runtime"), (Some("node:22-bookworm"), "node:22-bookworm")] {
        let why = preflight_with(&pinned(image, serde_json::json!({"node": "24"})), &placed(BackendKind::Docker, false), &resolve, &node22)
            .unwrap_err()
            .to_string();
        for part in ["workload \"w\"", "Node 24", "Node 22.21.1", &format!("`{label}`"), "node --version"] {
            assert!(why.contains(part), "{part} not in {why}");
        }
    }
    assert_eq!(*seen.borrow(), vec![None, Some("node:22-bookworm".to_string())], "the run's own image, resolved once each");
    let measured = preflight_with(&pinned(Some("node:22-bookworm"), serde_json::json!({"node": "22"})), &placed(BackendKind::Docker, false), &resolve, &node22).unwrap();
    assert_eq!(measured, [("node".to_string(), "22.21.1".to_string())].into());
    let why = preflight_with(&pinned(Some("node:22-bookworm"), serde_json::json!({"python": "3.13"})), &placed(BackendKind::Docker, false), &resolve, &node22)
        .unwrap_err()
        .to_string();
    assert!(why.contains("python3 --version") && why.contains("not found") && why.contains("node:22-bookworm"), "{why}");
}

/// (#3832) Nothing is probed outside Docker, nor for a workload that
/// declares nothing; an image's output darkmux does not read as a version is
/// a refusal, never a guess.
#[test]
fn nothing_is_probed_outside_docker_and_unreadable_output_is_refused() {
    let probed = std::cell::Cell::new(0);
    let count = |_: &str, _: &str| {
        probed.set(probed.get() + 1);
        Ok("v24.22.3\n".to_string())
    };
    let none = preflight_with(&pinned(Some("node:24"), serde_json::json!({})), &placed(BackendKind::Docker, false), &pinned_or_runtime, &count).unwrap();
    assert!(none.is_empty());
    let _ = preflight_with(&pinned(Some("node:24"), serde_json::json!({"node": "24"})), &placed(BackendKind::Seatbelt, false), &pinned_or_runtime, &count);
    assert_eq!(probed.get(), 0, "no image to probe");
    let odd = |_: &str, _: &str| Ok("node version twenty-four\n".to_string());
    let why = measure_one("node", "24", "node:24", "node:24", &odd).unwrap_err();
    assert!(why.contains("node:24") && why.contains("node --version") && why.contains("twenty-four"), "{why}");
}

/// (#3832 re-review F3) The prompt provider places its dispatch by the
/// preflight's read. `lab_run` hands every run that read
/// (`every_run_of_a_batch_gets_the_placement_the_preflight_read`), and the
/// coding-task and tool-bench providers are held to it by running them
/// (`a_coding_task_run_places_its_work_by_the_preflights_read`,
/// `a_tool_bench_run_takes_the_preflights_placement`). A prompt run
/// dispatches for real right after its read, with no seam to stop it before,
/// so only its call site is held, by its source. That is weaker: a shadowing
/// read after it would pass.
#[test]
fn the_prompt_provider_reads_the_preflights_placement() {
    let prompt = include_str!("../providers/prompt.rs");
    assert!(
        prompt.contains("let sandbox = crate::providers::preflight_selection(loaded).unwrap_or_else(darkmux_sandbox::selection);"),
        "a prompt run takes the preflight's read"
    );
}

/// (#3832) What a probe of an image reads from each way its one contained
/// run can end: the stdout of a run that succeeded, else why not, in the
/// words a refusal carries.
#[test]
fn a_probes_outcome_is_its_stdout_or_why_not() {
    use darkmux_crew::bounded_command::Bounded;
    use darkmux_crew::contained_command::NotRun;
    let finished = |success, code, stdout: &str, stderr: &str| {
        Ok(Bounded::Finished { success, code, stdout: stdout.into(), stderr: stderr.into() })
    };
    assert_eq!(probe_outcome(finished(true, Some(0), "v24.22.3\n", "noise")), Ok("v24.22.3\n".to_string()));
    assert_eq!(
        probe_outcome(finished(false, Some(127), "", "  sh: node: not found\n")),
        Err("exit 127: sh: node: not found".to_string())
    );
    assert_eq!(probe_outcome(finished(false, None, "", "killed")), Err("exit by a signal: killed".to_string()));
    assert_eq!(
        probe_outcome(Ok(Bounded::TimedOut { seconds: 120 })),
        Err("it did not finish in 120s".to_string())
    );
    assert_eq!(probe_outcome(Ok(Bounded::Interrupted)), Err("interrupted".to_string()));
    let spawn = std::io::Error::new(std::io::ErrorKind::NotFound, "no docker");
    assert_eq!(probe_outcome(Ok(Bounded::SpawnFailed(spawn))), Err("no docker".to_string()));
    assert_eq!(
        probe_outcome(Err(NotRun("the mount check was not seen".into()))),
        Err("the mount check was not seen".to_string())
    );
}

/// (#3832) A probe's scratch dir is a fresh one per probe, under `base`,
/// holding the empty tree the command runs in; one that cannot be made is
/// refused naming the tree.
#[test]
fn a_probes_scratch_holds_an_empty_tree_and_a_failure_names_it() {
    let base = tempfile::TempDir::new().unwrap();
    let first = probe_scratch(base.path()).unwrap();
    let second = probe_scratch(base.path()).unwrap();
    assert_ne!(first, second, "each probe gets its own scratch");
    assert!(first.starts_with(base.path()));
    let name = first.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with(&format!("darkmux-probe-{}-", std::process::id())), "{name}");
    assert_eq!(std::fs::read_dir(first.join("tree")).unwrap().count(), 0, "an empty tree");
    let file = base.path().join("a-file");
    std::fs::write(&file, "").unwrap();
    let err = probe_scratch(&file).unwrap_err();
    assert!(err.starts_with(&format!("creating {}", file.display())), "{err}");
    assert!(err.contains("/tree: "), "{err}");
}

/// (#3834) A workload that declares a runtime running a server of its own
/// (PostgreSQL) is refused at the preflight where the run's sandbox cannot
/// hold one (Landlock today), naming the workload, the runtime and the way
/// to a container, and nothing is fetched; under Seatbelt its build is
/// installed (the test build's fixture) as any declared runtime's is.
#[test]
fn the_preflight_refuses_a_local_server_where_its_sandbox_cannot_hold_one() {
    darkmux_types::run_in_own_process!();
    let pg = loaded(serde_json::json!({"postgres": "17"}));
    let why = preflight(&pg, &placed(BackendKind::Landlock, false)).unwrap_err().to_string();
    assert!(why.contains("workload \"w\"") && why.contains("PostgreSQL") && why.contains("runtime.sandbox docker"), "{why}");
    if let Some(dir) = install_of("postgres", "17.12.0") {
        assert!(!dir.exists(), "nothing was fetched for a refused run");
        if darkmux_crew::managed_toolchain::POSTGRES.pins.iter().any(|p| Some(p.platform) == darkmux_platform::current().node_release_platform()) {
            preflight(&pg, &placed(BackendKind::Seatbelt, false)).unwrap();
            assert!(dir.join("bin/postgres").is_file(), "installed under Seatbelt");
        }
    }
}

/// (#3834) Under Docker a declared PostgreSQL is measured in the image as
/// its server prints it (`postgres (PostgreSQL) 17.7 (Debian ...)`, two
/// numbers): the order-migration image's 17 is what `"17"` names and what
/// the manifest records; a 16 image is refused naming both versions.
#[test]
fn a_docker_runs_postgres_is_measured_as_its_server_prints_it() {
    let image = |pg: &'static str| move |_: &str, command: &str| match command {
        "postgres --version" => Ok(format!("postgres (PostgreSQL) {pg} (Debian {pg}-1.pgdg120+1)\n")),
        other => Err(format!("no {other}")),
    };
    let workload = pinned(Some("order-migration-eval:local"), serde_json::json!({"postgres": "17"}));
    let measured = preflight_with(&workload, &placed(BackendKind::Docker, false), &pinned_or_runtime, &image("17.7")).unwrap();
    assert_eq!(measured, [("postgres".to_string(), "17.7".to_string())].into());
    let why = preflight_with(&workload, &placed(BackendKind::Docker, false), &pinned_or_runtime, &image("16.4")).unwrap_err().to_string();
    assert!(why.contains("PostgreSQL 17") && why.contains("PostgreSQL 16.4") && why.contains("postgres --version"), "{why}");
}
