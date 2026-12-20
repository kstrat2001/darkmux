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
    preflight(&both, &placed(BackendKind::Docker, false)).unwrap();
    assert!(
        !node.exists() && !python.exists(),
        "Docker: the image supplies the runtimes"
    );
    preflight(&both, &placed(BackendKind::Seatbelt, false)).unwrap();
    let marker = darkmux_crew::managed_toolchain::MARKER;
    assert!(node.join("bin/node").is_file() && python.join("bin/python3.13").is_file());
    assert!(node.join(marker).is_file() && python.join(marker).is_file());
    std::fs::remove_dir_all(&python).unwrap();
    preflight(
        &loaded(serde_json::json!({"python": "3.13"})),
        &placed(BackendKind::Docker, true),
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
