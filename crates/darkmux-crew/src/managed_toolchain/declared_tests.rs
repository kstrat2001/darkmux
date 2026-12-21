
use super::*;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PLATFORM: &str = "darwin-arm64";

fn a_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

fn sources(root: &Path) -> (Source, Source, PathBuf) {
    (
        fixture::build(&NODE, &root.join("dist-node"), Some(PLATFORM)),
        fixture::build(&PYTHON, &root.join("dist-python"), Some(PLATFORM)),
        root.join("toolchains"),
    )
}

fn declared(pairs: &[(&str, &str)]) -> Declarations {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn supplied_with(
    declared: &Declarations,
    dirs: &[&Path],
    node: &Source,
    python: &Source,
    toolchains: &Path,
) -> (Result<Vec<Installed>, String>, Vec<String>) {
    let mut records = Vec::new();
    let source_for = |r: &Runtime| {
        if r.name == "python" {
            python.clone()
        } else {
            node.clone()
        }
    };
    let ask = Supply {
        declared,
        platform: Some(PLATFORM),
        root: toolchains,
        source: &source_for,
        needed_by: ToolchainUse::Command,
        session: None,
    };
    let got = supply(&ask, dirs, &mut |_| {}, &mut |r| {
        records.push(format!("{} {:?}", r.action, r.level).to_lowercase())
    });
    (got, records)
}

fn versions(got: &[Installed]) -> Vec<String> {
    got.iter()
        .map(|i| format!("{} {}", i.pin.runtime, i.pin.version))
        .collect()
}

#[test]
fn the_python_pins_are_stripped_install_only_builds_of_the_newest_3_13() {
    let triples = [
        ("darwin-arm64", "aarch64-apple-darwin"),
        ("linux-arm64", "aarch64-unknown-linux-gnu"),
        ("linux-x64", "x86_64-unknown-linux-gnu"),
    ];
    assert_eq!(PYTHON.pins.len(), triples.len());
    for (pin, (platform, triple)) in PYTHON.pins.iter().zip(triples) {
        assert_eq!(
            (pin.runtime, pin.version, pin.line, pin.platform),
            ("python", Version::new(3, 13, 18), "3.13", platform)
        );
        assert_eq!(
            pin.url,
            format!(
                "https://github.com/astral-sh/python-build-standalone/releases/download/{0}/cpython-3.13.18+{0}-{triple}-install_only_stripped.tar.gz",
                python::RELEASE
            )
        );
        assert!(
            pin.sha256.len() == 64
                && pin
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{pin:?}"
        );
        assert_eq!((pin.top, pin.program), ("python", "python3.13"));
        assert_eq!(pin.dir_name(), format!("python-3.13.18-{platform}"));
    }
    assert!(NODE.pins.iter().all(|p| p.program == "node"));
    assert!(RUNTIMES.iter().any(|r| r.name == "python"));
    let defaults: Vec<(&str, bool)> = RUNTIMES.iter().map(|r| (r.name, r.by_default)).collect();
    assert_eq!(defaults, [("node", true), ("python", false), ("postgres", false)]);
}

#[test]
fn a_declared_version_names_the_newest_pin_it_starts_with() {
    let pick =
        |r: &Runtime, v: &str| declared::pick_declared(r, v, r.pins).map(|p| p.version.to_string());
    for (version, want) in [
        ("24", "24.22.3"),
        ("24.22", "24.22.3"),
        ("24.22.3", "24.22.3"),
        ("22", "22.23.5"),
        ("26", "26.13.1"),
    ] {
        assert_eq!(pick(&NODE, version).as_deref(), Ok(want), "node {version}");
    }
    for version in ["3", "3.13", "3.13.18"] {
        assert_eq!(
            pick(&PYTHON, version).as_deref(),
            Ok("3.13.18"),
            "python {version}"
        );
    }
}

#[test]
fn an_unpinned_or_unread_declared_version_is_refused_by_name() {
    let refused = |r: &Runtime, v: &str| declared::pick_declared(r, v, r.pins).unwrap_err();
    for version in ["25", "24.21", "24.22.4", "20"] {
        let why = refused(&NODE, version);
        assert!(
            why.contains(&format!("Node {version}"))
                && why.contains("26.13.1, 24.22.3, 22.23.5")
                && why.contains("Docker"),
            "{why}"
        );
    }
    let why = refused(&PYTHON, "3.12");
    assert!(
        why.contains("Python 3.12") && why.contains("it pins 3.13.18"),
        "{why}"
    );
    for version in [
        "^24", "v24", ">=24", "lts/*", "latest", "", "24.", ".24", "24.x", "1.2.3.4", " 24", "24 ",
        "+24", "-1",
    ] {
        let why = refused(&NODE, version);
        assert!(
            why.contains("does not read") && why.contains("`3.13`"),
            "{version:?}: {why}"
        );
    }
}

#[test]
fn a_declaration_darkmux_cannot_supply_is_named() {
    let why = declared::declaration_problem("pyhton", "3.13").unwrap();
    assert!(
        why.contains("`pyhton`")
            && why.contains("`node`, `python`")
            && why.contains("Did you mean `python`?"),
        "{why}"
    );
    assert!(declared::declaration_problem("ruby", "3")
        .unwrap()
        .contains("does not supply"));
    assert_eq!(declared::declaration_problem("node", "24"), None);
    assert_eq!(declared::declaration_problem("python", "3.13"), None);
    assert_eq!(
        declared::problems(&declared(&[
            ("node", "24"),
            ("python", "3.12"),
            ("deno", "2")
        ]))
        .len(),
        2
    );
    let why = declared::resolve(&declared(&[("python", "3.13")]), Some("darwin-x64")).unwrap_err();
    assert!(
        why.contains("no Python build for this machine (darwin-x64)") && why.contains("Docker"),
        "{why}"
    );
    assert!(declared::resolve(&declared(&[("node", "24")]), None)
        .unwrap_err()
        .contains("no Node build for this machine"));
    let got = declared::exact_versions(
        &declared(&[("node", "24"), ("python", "3.13")]),
        Some(PLATFORM),
    );
    assert_eq!(got, declared(&[("node", "24.22.3"), ("python", "3.13.18")]));
    assert!(
        declared::exact_versions(&declared(&[("python", "3.13")]), Some("darwin-x64")).is_empty()
    );
}

#[test]
fn a_declared_runtime_is_the_pinned_build_it_names_over_the_projects_files() {
    let (_d, root) = a_dir();
    let (node, python, toolchains) = sources(&root);
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join(".nvmrc"), "22\n").unwrap();
    let (got, records) = supplied_with(&NONE_DECLARED, &[&ws], &node, &python, &toolchains);
    assert_eq!(
        versions(&got.unwrap()),
        ["node 22.23.5"],
        "undeclared: the project's Node, and no Python"
    );
    assert_eq!(
        records,
        ["toolchain.fetch info", "toolchain.ready info"],
        "only Node was fetched"
    );
    let both = declared(&[("node", "24"), ("python", "3.13")]);
    let (got, records) = supplied_with(&both, &[&ws], &node, &python, &toolchains);
    let got = got.unwrap();
    assert_eq!(versions(&got), ["node 24.22.3", "python 3.13.18"]);
    assert_eq!(
        got[1].dir,
        toolchains.join(format!("python-3.13.18-{PLATFORM}"))
    );
    assert!(
        got[1].dir.join("bin/python3").exists() && got[1].env.is_empty(),
        "{:?}",
        got[1]
    );
    assert_eq!(
        records
            .iter()
            .filter(|r| r.starts_with("toolchain.ready"))
            .count(),
        2,
        "{records:?}"
    );
}

#[test]
fn a_declared_runtime_that_cannot_be_had_refuses_the_sandbox() {
    let (_d, root) = a_dir();
    let (node, python, toolchains) = sources(&root);
    let nowhere = fixture::leak(format!(
        "file://{}",
        root.join("nowhere/x.tar.gz").display()
    ));
    let gone = Source {
        pins: python
            .pins
            .iter()
            .map(|p| Pin { url: nowhere, ..*p })
            .collect(),
    };
    let (got, records) = supplied_with(
        &declared(&[("python", "3.13")]),
        &[],
        &node,
        &gone,
        &toolchains,
    );
    let why = got.unwrap_err();
    assert!(
        why.contains("could not download") && why.contains("runtime.sandbox docker"),
        "{why}"
    );
    assert!(
        records.contains(&"toolchain.error error".to_string()),
        "{records:?}"
    );
    let (got, records) = supplied_with(
        &declared(&[("node", "25")]),
        &[],
        &node,
        &python,
        &toolchains,
    );
    let why = got.unwrap_err();
    assert!(
        why.contains("Node 25") && why.contains("runtime.sandbox docker"),
        "{why}"
    );
    assert!(
        records.is_empty(),
        "a version no machine has a build of is refused before any fetch: {records:?}"
    );
    let mut records = Vec::new();
    let source_for = |_: &Runtime| python.clone();
    let intel = Supply {
        declared: &declared(&[("python", "3.13")]),
        platform: Some("darwin-x64"),
        root: &toolchains,
        source: &source_for,
        needed_by: ToolchainUse::Command,
        session: None,
    };
    let why = supply(&intel, &[], &mut |_| {}, &mut |r| {
        records.push(format!("{} {:?}", r.action, r.level).to_lowercase())
    })
    .unwrap_err();
    assert!(
        why.contains("no Python build for this machine (darwin-x64)")
            && why.contains("runtime.sandbox docker"),
        "{why}"
    );
    assert_eq!(
        records,
        ["toolchain.error warn", "toolchain.error error"],
        "undeclared Node is best effort; declared Python refuses once, at error level"
    );
    let (got, records) = supplied_with(
        &declared(&[("ruby", "3")]),
        &[],
        &node,
        &python,
        &toolchains,
    );
    assert!(got.unwrap_err().contains("`ruby`"));
    assert!(records.is_empty(), "nothing was fetched: {records:?}");
}

#[test]
fn the_declared_only_supply_fetches_only_what_is_declared() {
    let (_d, root) = a_dir();
    let (node, python, toolchains) = sources(&root);
    let only = |d: &Declarations| {
        let source_for = |r: &Runtime| {
            if r.name == "python" {
                python.clone()
            } else {
                node.clone()
            }
        };
        let ask = Supply {
            declared: d,
            platform: Some(PLATFORM),
            root: &toolchains,
            source: &source_for,
            needed_by: ToolchainUse::Command,
            session: None,
        };
        supply_declared(&ask, &mut |_| {}, &mut |_| {})
    };
    assert_eq!(
        versions(&only(&declared(&[("python", "3.13")])).unwrap()),
        ["python 3.13.18"]
    );
    assert!(only(&NONE_DECLARED).unwrap().is_empty());
    assert!(only(&declared(&[("python", "2")]))
        .unwrap_err()
        .contains("Python 2"));
    let nowhere = fixture::leak(format!(
        "file://{}",
        root.join("nowhere/x.tar.gz").display()
    ));
    let gone = Source {
        pins: python
            .pins
            .iter()
            .map(|p| Pin { url: nowhere, ..*p })
            .collect(),
    };
    let source_for = |_: &Runtime| gone.clone();
    let fresh = root.join("fresh");
    let ask = Supply {
        declared: &declared(&[("python", "3.13")]),
        platform: Some(PLATFORM),
        root: &fresh,
        source: &source_for,
        needed_by: ToolchainUse::Command,
        session: None,
    };
    let why = supply_declared(&ask, &mut |_| {}, &mut |_| {}).unwrap_err();
    assert!(
        why.contains("could not download") && why.contains("runtime.sandbox docker"),
        "a declared runtime that cannot be had is the refusal: {why}"
    );
}

#[test]
fn a_runtimes_cleanup_never_removes_another_runtimes_install() {
    let (_d, root) = a_dir();
    let (node, python, toolchains) = sources(&root);
    let py = ensure(&PYTHON, &python.pins[0], &toolchains, &python, &mut |_| {}).unwrap();
    let later = SystemTime::now() + UNUSED_FOR + Duration::from_secs(3600);
    assert_eq!(
        remove_unpinned(&toolchains, &node.pins, later),
        Vec::<PathBuf>::new()
    );
    assert!(py.dir.exists(), "a Node cleanup removed Python's install");
    let old = toolchains.join(format!("python-3.12.0-{PLATFORM}"));
    std::fs::create_dir_all(&old).unwrap();
    std::fs::write(
        old.join(MARKER),
        format!("python 3.12.0 {PLATFORM} sha256 abc\n"),
    )
    .unwrap();
    assert_eq!(
        remove_unpinned(&toolchains, &python.pins, later),
        vec![old],
        "Python's own cleanup still removes its unpinned build"
    );
}

#[test]
fn a_runtime_with_no_default_is_supplied_when_declared() {
    let (_d, root) = a_dir();
    let (_node, python, toolchains) = sources(&root);
    let pin = python.pins[0];
    assert_eq!(
        status_in(&PYTHON, Some(PLATFORM), &toolchains, &python),
        Status::WhenDeclared(vec![(pin, None)])
    );
    let got = ensure(&PYTHON, &pin, &toolchains, &python, &mut |_| {}).unwrap();
    assert_eq!(
        status_in(&PYTHON, Some(PLATFORM), &toolchains, &python),
        Status::WhenDeclared(vec![(pin, Some(got))])
    );
    assert_eq!(
        status_in(&PYTHON, Some("darwin-x64"), &toolchains, &python),
        Status::WhenDeclared(Vec::new()),
        "no pin for this CPU is not a standing warning: only a workload that declares it is refused"
    );
    assert_eq!(
        status_in(&PYTHON, None, &toolchains, &python),
        Status::WhenDeclared(Vec::new())
    );
}

#[test]
fn a_declaration_names_an_exact_version_by_its_leading_numbers() {
    assert_eq!(declared::version_printed(&NODE, "v24.22.3\n").as_deref(), Some("24.22.3"));
    assert_eq!(declared::version_printed(&PYTHON, "Python 3.13.1\n").as_deref(), Some("3.13.1"));
    for none in ["", "v24", "node: not found", "Python 3.13", "24.22.3.1", "v24.x.3"] {
        assert_eq!(declared::version_printed(&PYTHON, none), None, "{none:?}");
    }
    assert!(declared::names_version("24", "24.22.3"));
    assert!(declared::names_version("3.13", "3.13.1"));
    assert!(declared::names_version("24.22.3", "24.22.3"));
    assert!(!declared::names_version("24", "22.21.1"));
    assert!(!declared::names_version("3.13", "3.12.9"));
    assert!(!declared::names_version("24.22.3", "24.22.4"));
    assert!(!declared::names_version("v24", "24.22.3"), "a declaration darkmux does not read names nothing");
}

#[test]
fn a_runtimes_series_is_its_major_or_its_major_and_minor() {
    assert_eq!(declared::series_of("node", "24.22.3").as_deref(), Some("24"));
    assert_eq!(declared::series_of("python", "3.13.1").as_deref(), Some("3.13"));
    assert_eq!(declared::series_of("python", "3").as_deref(), None, "less precise than a series");
    assert_eq!(declared::series_of("ruby", "3.3.0"), None, "a runtime darkmux does not know");
    assert_eq!(NODE.version_command, "node --version");
    assert_eq!(PYTHON.version_command, "python3 --version");
}
