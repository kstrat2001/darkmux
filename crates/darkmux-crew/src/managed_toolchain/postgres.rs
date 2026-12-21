//! (#3834) PostgreSQL 17 from theseus-rs/postgresql-binaries 17.12.0, supplied only where a lab
//! workload declares it; layout, hashes and version rules: #3834.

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
