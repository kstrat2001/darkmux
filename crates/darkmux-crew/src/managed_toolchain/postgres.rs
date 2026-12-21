//! (#3834) PostgreSQL, a managed runtime darkmux supplies only where a lab
//! workload declares it (`workload.runtimes`, `{"postgres": "17"}`), as
//! Python is: its pins and nothing else. It has no project-file reader and
//! no default, so nothing is fetched for a workload that does not declare
//! it, and it has no extras. A sandbox that gets it gets its release folder
//! read-only and its `bin` first on PATH, and, because PostgreSQL runs a
//! server of its own, is a local server's
//! (`darkmux_sandbox::SandboxPolicy::local_server`): System V IPC, Unix
//! sockets in its own tmp and a `TMPDIR` short enough to hold one.
//!
//! **Which builds.** theseus-rs/postgresql-binaries (github.com/theseus-rs/
//! postgresql-binaries), relocatable builds of PostgreSQL that carry their
//! own libraries, ICU and time zone data, release 17.12.0: PostgreSQL 17.12,
//! the project's build 0 of it (its versions are
//! `<major>.<minor>.<build>`). One build per platform darkmux pins Python
//! for: Apple Silicon (`aarch64-apple-darwin`) and glibc Linux on ARM and
//! x86-64 (`aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`). Intel
//! Macs have no pin: a workload that declares PostgreSQL is refused there.
//!
//! **The layout read, not executed.** Each archive's top folder is
//! `postgresql-17.12.0-<triple>/`, holding `bin/` (`postgres`, `initdb`,
//! `pg_ctl`, `psql`), `lib/` and `share/`, as the project's own release test
//! (`scripts/test-archive.sh`, `scripts/test.sh`) unpacks and runs it. An
//! archive without `<top>/bin/postgres` as a regular file is refused at
//! install, naming the path it looked for, and nothing is installed; one
//! whose `share/` is elsewhere fails at `initdb`, which names the file it
//! could not find.
//!
//! **Where the hashes come from.** The release's own per-archive
//! `.sha256` files, which match the digests GitHub lists for the assets.
//! Each archive is installed only when it hashes to its row.
//!
//! **Version and series.** A pin's version is the release's
//! (`17.12.0`); what a Docker image's `postgres --version` prints is the
//! server's two numbers (`17.7`), so a printed version has two parts. The
//! series is the major (`17`).

use super::pins::{Pin, Version};
use super::Runtime;

/// The theseus-rs/postgresql-binaries release the pins come from.
pub const RELEASE: &str = "17.12.0";

/// One row of [`PINS`]: release [`RELEASE`] for `$platform` (darkmux's
/// name) built for `$triple` (the release's).
macro_rules! postgres_pin {
    ($platform:literal, $triple:literal, $sha:literal) => {
        Pin {
            runtime: "postgres",
            version: Version::new(17, 12, 0),
            line: "17",
            platform: $platform,
            url: concat!(
                "https://github.com/theseus-rs/postgresql-binaries/releases/download/17.12.0/postgresql-17.12.0-",
                $triple,
                ".tar.gz"
            ),
            sha256: $sha,
            top: concat!("postgresql-17.12.0-", $triple),
            program: "postgres",
        }
    };
}

/// Every pinned PostgreSQL build.
pub const PINS: &[Pin] = &[
    postgres_pin!(
        "darwin-arm64",
        "aarch64-apple-darwin",
        "2f752033b208f9a6a12ef64a9ee23bf19149cff160841980db1e221bf7d24809"
    ),
    postgres_pin!(
        "linux-arm64",
        "aarch64-unknown-linux-gnu",
        "9b3ca376cbdecb297711f9b09bfe834ae0f7c231042de58b7cb4bb2c0a526301"
    ),
    postgres_pin!(
        "linux-x64",
        "x86_64-unknown-linux-gnu",
        "af316b6e42266ec0a153bdc9194e0b1b5f12c9ce4f0b13d9a96dfca77d9aaecc"
    ),
];

/// PostgreSQL.
pub const POSTGRES: Runtime = Runtime {
    name: "postgres",
    display: "PostgreSQL",
    pins: PINS,
    // Asked only for a status row: the newest pin. A sandbox never picks
    // PostgreSQL from a project's files, only from a workload's declaration.
    pick: |_, pins| {
        pins.iter()
            .max_by_key(|p| p.version)
            .ok_or_else(|| "darkmux pins no PostgreSQL build here".to_string())
    },
    declares: |_| false,
    notice: |_| None,
    extras: &[],
    by_default: false,
    version_command: "postgres --version",
    series_parts: 1,
    printed_parts: 2,
    local_server: true,
};
