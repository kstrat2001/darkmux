//! (#3831) Python, a managed runtime darkmux supplies only where a lab
//! workload declares it (`workload.runtimes`, `{"python": "3.13"}`): its
//! pins and nothing else. It has no project-file reader and no default: a
//! sandbox whose workload declares no Python gets none from darkmux (the
//! host's own `python3`, if any, is what its PATH finds), and nothing is
//! fetched for it. It has no extras: a sandbox gets its release folder
//! read-only and its `bin` first on PATH, and no other grant.
//!
//! **Which builds.** python-build-standalone (github.com/astral-sh/
//! python-build-standalone), the relocatable CPython builds uv and others
//! install, in the `install_only_stripped` variant: the same install tree as
//! `install_only` (a `python/` folder holding `bin`, `lib` and `include`) with
//! debug symbols stripped, about half the download, and what uv installs by
//! default. A lab run needs the interpreter, not its debug info. One build
//! per platform darkmux already pins Node for, except Intel Macs: Apple
//! Silicon (`aarch64-apple-darwin`) and glibc Linux on ARM and x86-64
//! (`aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu`, the baseline
//! x86-64 build). `platform` is named as
//! `darkmux_platform::Platform::node_release_platform` names the host, so one
//! platform key selects every runtime's build.
//!
//! **Where the hashes come from.** The release's own `SHA256SUMS` asset
//! (`https://github.com/astral-sh/python-build-standalone/releases/download/<release>/SHA256SUMS`),
//! read when the rows were written. Each archive is installed only when it
//! hashes to its row.
//!
//! **Updating the pins.** The newest 3.13.x in the newest release, for the
//! three platforms below. A version dropped from here is removed from
//! `~/.darkmux/toolchains/` by a later Python install once nobody has used it
//! for 7 days.

use super::pins::{Pin, Version};
use super::Runtime;

/// The python-build-standalone release the pins come from.
pub const RELEASE: &str = "20261215";

/// One row of [`PINS`]: CPython `$v` from [`RELEASE`] for `$platform`
/// (darkmux's name) built for `$triple` (the release's).
macro_rules! python_pin {
    ($v:literal, ($maj:literal, $min:literal, $pat:literal), $line:literal, $platform:literal, $triple:literal, $sha:literal) => {
        Pin {
            runtime: "python",
            version: Version::new($maj, $min, $pat),
            line: $line,
            platform: $platform,
            url: concat!(
                "https://github.com/astral-sh/python-build-standalone/releases/download/20261215/cpython-",
                $v,
                "+20261215-",
                $triple,
                "-install_only_stripped.tar.gz"
            ),
            sha256: $sha,
            top: "python",
            program: concat!("python", $line),
        }
    };
}

/// Every pinned Python build.
pub const PINS: &[Pin] = &[
    python_pin!(
        "3.13.18",
        (3, 13, 18),
        "3.13",
        "darwin-arm64",
        "aarch64-apple-darwin",
        "d48c41b0e03bb060c3a87e18b00e4b1947671fb0286fa6c9066e1637f40c82c8"
    ),
    python_pin!(
        "3.13.18",
        (3, 13, 18),
        "3.13",
        "linux-arm64",
        "aarch64-unknown-linux-gnu",
        "6ba18019c976442543df14609e3c8d32943a85dff417900cea3fc9290a61748d"
    ),
    python_pin!(
        "3.13.18",
        (3, 13, 18),
        "3.13",
        "linux-x64",
        "x86_64-unknown-linux-gnu",
        "ff74eb4cbfedf13968cb04545b4626bbcd1c05bf976f7dbaa625cb5143ef44b7"
    ),
];

/// Python.
pub const PYTHON: Runtime = Runtime {
    name: "python",
    display: "Python",
    pins: PINS,
    // Asked only for a status row: the newest pin. A sandbox never picks
    // Python from a project's files (`declares` is false and `by_default`
    // is off), only from a workload's declaration.
    pick: |_, pins| {
        pins.iter()
            .max_by_key(|p| p.version)
            .ok_or_else(|| "darkmux pins no Python build here".to_string())
    },
    declares: |_| false,
    notice: |_| None,
    extras: &[],
    by_default: false,
    version_command: "python3 --version",
    series_parts: 2,
    printed_parts: 3,
    local_server: false,
};
