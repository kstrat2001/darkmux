//! (#3561) A local stand-in for a runtime's download host, for test
//! builds: every pinned version, for this host's platform, as a small
//! archive shaped like the official one (`<top>/bin/<program>`; for Node
//! `bin/npm` a link into `lib/node_modules/npm`, for Python (#3831)
//! `bin/python3` a link to `python3.<minor>`, as python-build-standalone
//! ships them; for PostgreSQL (#3834) `bin/postgres`, `initdb`, `pg_ctl`
//! and `psql` with `lib/` and `share/`, as theseus-rs ships them), pinned
//! by its own SHA-256 and served from a `file://` folder. A sandbox start in a test installs it through the same download,
//! hash check and atomic install production uses, and reaches no network.
//! Its program is a shell script printing its version: Node's `v<version>`
//! and then its `NODE_OPTIONS`, Python's `Python <version>`, PostgreSQL's
//! `postgres (PostgreSQL) <major>.<minor>`.

use super::{Pin, Runtime, Source};
use std::path::Path;
use std::sync::Mutex;

/// Write a release folder `top` under `into` for `runtime` at `version`:
/// its program, and what the official release links to it (Node's npm,
/// Python's `python3`).
pub fn release_tree(into: &Path, top: &str, runtime: &str, version: &str) {
    use std::os::unix::fs::PermissionsExt;
    let root = into.join(top);
    let exe = |path: &Path, text: &str| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let link = |target: &str, at: &str| {
        std::os::unix::fs::symlink(target, root.join("bin").join(at)).unwrap()
    };
    if runtime == "postgres" {
        postgres_tree(&root, version, &exe);
        return;
    }
    if runtime == "python" {
        let minor = version.split('.').take(2).collect::<Vec<_>>().join(".");
        let program = format!("python{minor}");
        exe(
            &root.join("bin").join(&program),
            &format!("#!/bin/sh\necho Python {version}\n"),
        );
        link(&program, "python3");
        return;
    }
    exe(
        &root.join("bin").join(runtime),
        &format!("#!/bin/sh\necho v{version}\necho \"$NODE_OPTIONS\"\n"),
    );
    exe(
        &root.join("lib/node_modules/npm/bin/npm-cli.js"),
        "#!/bin/sh\necho 11.0.0\n",
    );
    link("../lib/node_modules/npm/bin/npm-cli.js", "npm");
}

/// (#3834) A PostgreSQL release folder at `root`, shaped like
/// theseus-rs/postgresql-binaries' (`bin/`, `lib/`, `share/`): `postgres`
/// prints what the real server's `--version` does (its two numbers), and
/// `initdb`, `pg_ctl` and `psql` print their names.
fn postgres_tree(root: &Path, version: &str, exe: &dyn Fn(&Path, &str)) {
    let server = version.split('.').take(2).collect::<Vec<_>>().join(".");
    exe(
        &root.join("bin/postgres"),
        &format!("#!/bin/sh\necho 'postgres (PostgreSQL) {server}'\n"),
    );
    for tool in ["initdb", "pg_ctl", "psql"] {
        exe(
            &root.join("bin").join(tool),
            &format!("#!/bin/sh\necho {tool}\n"),
        );
    }
    for (dir, file) in [("lib", "libpq.5.dylib"), ("share", "postgres.bki")] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
        std::fs::write(root.join(dir).join(file), "").unwrap();
    }
}

/// The release folder `top` under `staging` packed as `archive`, the way
/// the official archives are (the folder at the archive's top).
pub fn pack(staging: &Path, top: &str, archive: &Path) {
    std::fs::create_dir_all(archive.parent().unwrap()).unwrap();
    // No AppleDouble `._` entries for extended attributes (bsdtar on a Mac).
    let ok = std::process::Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-czf")
        .arg(archive)
        .arg("-C")
        .arg(staging)
        .arg(top)
        .status()
        .unwrap();
    assert!(ok.success(), "tar -czf {}", archive.display());
}

/// `runtime`'s fixture for this host: built once per process under its
/// isolated scratch folder.
pub fn source(runtime: &Runtime) -> Source {
    static BUILT: Mutex<Vec<(&'static str, Source)>> = Mutex::new(Vec::new());
    let mut built = BUILT.lock().unwrap();
    if let Some((_, s)) = built.iter().find(|(n, _)| *n == runtime.name) {
        return s.clone();
    }
    let dir = darkmux_types::paths::test_isolated_dir("toolchain-dist").join(runtime.name);
    let s = build(
        runtime,
        &dir,
        darkmux_platform::current().node_release_platform(),
    );
    built.push((runtime.name, s.clone()));
    s
}

/// Every pin of `runtime` for `platform`, packed under `root` as
/// `<root>/<version>/<archive>`, and the source serving them, each at its
/// `file://` URL with its own archive's hash pinned.
pub fn build(runtime: &Runtime, root: &Path, platform: Option<&str>) -> Source {
    let staging = root.join("staging");
    let mut pins = Vec::new();
    for pin in runtime.pins.iter().filter(|p| Some(p.platform) == platform) {
        let archive = root.join(pin.version.to_string()).join(pin.archive());
        if !archive.exists() {
            let _ = std::fs::remove_dir_all(staging.join(pin.top));
            release_tree(&staging, pin.top, pin.runtime, &pin.version.to_string());
            pack(&staging, pin.top, &archive);
        }
        let sha = darkmux_types::sha256::file_hex(&archive).unwrap();
        let url = format!("file://{}", archive.display());
        pins.push(Pin {
            sha256: leak(sha),
            url: leak(url),
            ..*pin
        });
    }
    Source { pins }
}

/// A test build's string that lives as long as the pins it is in.
pub fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}
