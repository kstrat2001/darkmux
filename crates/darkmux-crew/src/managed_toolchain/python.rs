//! (#3831) CPython from python-build-standalone (`install_only_stripped`), supplied only where a lab workload declares
//! it: no project-file reader, no default, no extras. Hashes are from the release's `SHA256SUMS`; see #3844.

use super::pins::{Pin, Version};
use super::Runtime;

pub const RELEASE: &str = "20261215";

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

pub const PYTHON: Runtime = Runtime {
    name: "python",
    display: "Python",
    pins: PINS,
    // A sandbox gets Python only from a workload's declaration; the newest pin is only for a status row.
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
