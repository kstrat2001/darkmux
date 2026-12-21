//! (#3834) PostgreSQL as a managed runtime: its pins, its version as an
//! image prints it, and a declared install that makes its sandbox a local
//! server's. Every download is from a local `file://` fixture with its own
//! pinned hashes; no test reaches the network.

use super::*;
use std::path::PathBuf;

/// A platform every runtime pins, whatever this host is.
const PLATFORM: &str = "darwin-arm64";

fn a_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::TempDir::new().unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, root)
}

/// The PostgreSQL table: theseus-rs/postgresql-binaries release 17.12.0
/// for Apple Silicon and glibc Linux on ARM and x86-64 (the platforms
/// Python is pinned for), each hash the release's own, the release folder
/// the archive's `postgresql-17.12.0-<triple>` and its proof `postgres`.
/// It has no default, runs a server of its own, and its series is its
/// major.
#[test]
fn the_postgres_pins_are_the_17_12_0_release_for_three_platforms() {
    let rows = [
        (
            "darwin-arm64",
            "aarch64-apple-darwin",
            "2f752033b208f9a6a12ef64a9ee23bf19149cff160841980db1e221bf7d24809",
        ),
        (
            "linux-arm64",
            "aarch64-unknown-linux-gnu",
            "9b3ca376cbdecb297711f9b09bfe834ae0f7c231042de58b7cb4bb2c0a526301",
        ),
        (
            "linux-x64",
            "x86_64-unknown-linux-gnu",
            "af316b6e42266ec0a153bdc9194e0b1b5f12c9ce4f0b13d9a96dfca77d9aaecc",
        ),
    ];
    assert_eq!(POSTGRES.pins.len(), rows.len());
    for (pin, (platform, triple, sha)) in POSTGRES.pins.iter().zip(rows) {
        assert_eq!(
            (pin.runtime, pin.version, pin.line, pin.platform),
            ("postgres", Version::new(17, 12, 0), "17", platform)
        );
        assert_eq!(
            pin.url,
            format!("https://github.com/theseus-rs/postgresql-binaries/releases/download/{0}/postgresql-{0}-{triple}.tar.gz", postgres::RELEASE)
        );
        assert_eq!(pin.sha256, sha);
        assert_eq!(
            (pin.top, pin.program),
            (format!("postgresql-17.12.0-{triple}").as_str(), "postgres")
        );
        assert_eq!(pin.dir_name(), format!("postgres-17.12.0-{platform}"));
    }
    let shape: Vec<(&str, bool, bool)> = RUNTIMES
        .iter()
        .map(|r| (r.name, r.by_default, r.local_server))
        .collect();
    assert_eq!(
        shape,
        [
            ("node", true, false),
            ("python", false, false),
            ("postgres", false, true)
        ]
    );
    assert_eq!(
        (
            POSTGRES.version_command,
            POSTGRES.series_parts,
            POSTGRES.printed_parts
        ),
        ("postgres --version", 1, 2)
    );
}

/// What a Docker image's `postgres --version` prints is the server's two
/// numbers, then its packaging; darkmux reads the first, names it by the
/// declaration and splits its series on the major. Two numbers are no
/// version for Node or Python, and three are none for PostgreSQL.
#[test]
fn an_images_postgres_version_is_its_two_numbers() {
    let printed = "postgres (PostgreSQL) 17.7 (Debian 17.7-3.pgdg120+1)\n";
    assert_eq!(
        declared::version_printed(&POSTGRES, printed).as_deref(),
        Some("17.7")
    );
    assert_eq!(
        declared::version_printed(&POSTGRES, "postgres (PostgreSQL) 17.12.0"),
        None
    );
    assert_eq!(declared::version_printed(&NODE, "v24.22"), None);
    // A banner ahead of the version is not the version: the last match is.
    assert_eq!(
        declared::version_printed(&NODE, "welcome to shell 1.2.3\nv24.22.3\n").as_deref(),
        Some("24.22.3")
    );
    assert_eq!(
        declared::version_printed(
            &POSTGRES,
            "server 9.6 says hi\npostgres (PostgreSQL) 17.7\n"
        )
        .as_deref(),
        Some("17.7")
    );
    assert!(declared::names_version("17", "17.7"));
    assert!(declared::names_version("17.7", "17.7"));
    assert!(
        declared::names_version("17.12", "17.12.0"),
        "darkmux's own build, by its release"
    );
    assert!(!declared::names_version("17", "16.4"));
    assert!(
        !declared::names_version("17.7.0", "17.7"),
        "more precise than what was found names nothing"
    );
    assert_eq!(
        declared::series_of("postgres", "17.7").as_deref(),
        Some("17")
    );
    assert_eq!(
        declared::series_of("postgres", "17.12.0").as_deref(),
        Some("17")
    );
}

/// A declared `{"postgres": "17"}` installs the pinned 17.12.0 (the test
/// build's fixture) and nothing else, its `bin` holding the server and its
/// tools, and makes the sandbox that gets it a local server's; Node's does
/// not. Declaring 16 is refused naming the pinned version.
#[test]
fn a_declared_postgres_is_installed_and_makes_its_sandbox_a_local_servers() {
    let (_d, root) = a_dir();
    let pg = fixture::build(&POSTGRES, &root.join("dist-postgres"), Some(PLATFORM));
    let node = fixture::build(&NODE, &root.join("dist-node"), Some(PLATFORM));
    let toolchains = root.join("toolchains");
    let source_for = |r: &Runtime| {
        if r.name == "postgres" {
            pg.clone()
        } else {
            node.clone()
        }
    };
    let supplied = |declared: &Declarations| {
        let ask = Supply {
            declared,
            platform: Some(PLATFORM),
            root: &toolchains,
            source: &source_for,
            needed_by: ToolchainUse::Command,
            session: None,
        };
        supply_declared(&ask, &mut |_| {}, &mut |_| {})
    };
    let want: Declarations = [("postgres".to_string(), "17".to_string())].into();
    let got = supplied(&want).unwrap();
    assert_eq!(
        got.iter()
            .map(|i| format!("{} {}", i.pin.runtime, i.pin.version))
            .collect::<Vec<_>>(),
        ["postgres 17.12.0"]
    );
    for tool in ["postgres", "initdb", "pg_ctl", "psql"] {
        assert!(got[0].bin().join(tool).is_file(), "{tool}");
    }
    assert!(
        got[0].managed().local_server,
        "PostgreSQL runs a server of its own"
    );
    let with_node: Declarations = [("node".to_string(), "24".to_string())].into();
    assert!(!supplied(&with_node).unwrap()[0].managed().local_server);
    let why = supplied(&[("postgres".to_string(), "16".to_string())].into()).unwrap_err();
    assert!(
        why.contains("PostgreSQL 16") && why.contains("17.12.0"),
        "{why}"
    );
}

/// An archive whose layout is not the one assumed (no `<top>/bin/postgres`)
/// installs nothing and says what it looked for.
#[test]
fn a_postgres_archive_without_its_server_installs_nothing() {
    let (_d, root) = a_dir();
    let pin = POSTGRES
        .pins
        .iter()
        .find(|p| p.platform == PLATFORM)
        .unwrap();
    let staging = root.join("staging");
    std::fs::create_dir_all(staging.join(pin.top).join("bin")).unwrap();
    std::fs::write(staging.join(pin.top).join("bin/psql"), "").unwrap();
    let archive = root.join("dist").join(pin.archive());
    fixture::pack(&staging, pin.top, &archive);
    let sha = darkmux_types::sha256::file_hex(&archive).unwrap();
    let wrong = Pin {
        url: fixture::leak(format!("file://{}", archive.display())),
        sha256: fixture::leak(sha),
        ..*pin
    };
    let source = Source { pins: vec![wrong] };
    let toolchains = root.join("toolchains");
    let why = ensure(&POSTGRES, &wrong, &toolchains, &source, &mut |_| {}).unwrap_err();
    assert!(
        why.contains(&format!("holds no `{}/bin/postgres`", pin.top))
            && why.contains("nothing was installed"),
        "{why}"
    );
    assert!(!toolchains.join(pin.dir_name()).exists());
}

/// A runtime that runs a server of its own cannot go where its sandbox
/// cannot hold one (Landlock today): named with the runtime and the way to
/// a container. Seatbelt and Docker can, and a workload that declares no
/// such runtime is never refused for it.
#[test]
fn a_local_server_runtime_is_refused_only_where_its_sandbox_cannot_hold_one() {
    use darkmux_sandbox::BackendKind;
    let pg: Declarations = [
        ("postgres".to_string(), "17".to_string()),
        ("node".to_string(), "24".to_string()),
    ]
    .into();
    let why = declared::local_server_problem(&pg, BackendKind::Landlock).unwrap();
    assert!(
        why.contains("PostgreSQL") && why.contains("runtime.sandbox docker"),
        "{why}"
    );
    assert_eq!(
        declared::local_server_problem(&pg, BackendKind::Seatbelt),
        None
    );
    assert_eq!(
        declared::local_server_problem(&pg, BackendKind::Docker),
        None
    );
    let node: Declarations = [("node".to_string(), "24".to_string())].into();
    assert_eq!(
        declared::local_server_problem(&node, BackendKind::Landlock),
        None
    );
}
