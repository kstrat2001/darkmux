//! (#3831) The runtimes a lab workload declares (`workload.runtimes`,
//! `{"node": "24", "python": "3.13"}`), and the pinned build each one names.
//!
//! **The version rule.** A version is one to three dot-separated numbers:
//! a major (`24`), a major and minor (`3.13`), or an exact release
//! (`24.22.3`). It names the newest pinned build whose version starts with
//! those numbers. Nothing else is read (no range, no `v` prefix, no `lts`,
//! no `latest`), and a version no pin matches is refused naming the pinned
//! ones: only a pinned build is ever fetched, and a declared runtime is
//! never replaced by another version or by the host's.
//!
//! **Where it applies.** In a sandbox on the host (Seatbelt, Landlock) and
//! for tests run on the host (`runtime.tests_on_host`): the declared build
//! is installed and first on PATH, and a project's own files (`.nvmrc`) are
//! not read for that runtime. In a container the workload's `image` supplies
//! its runtimes and the declaration is not used.

use super::pins::{Pin, Version};
use super::{Runtime, RUNTIMES};
use std::collections::BTreeMap;

/// A workload's declared runtimes: each runtime's name (a [`Runtime::name`])
/// and the version it asks for, as the workload wrote it.
pub type Declarations = BTreeMap<String, String>;

/// No declared runtimes: what every caller that is not a lab run passes.
pub static NONE_DECLARED: Declarations = BTreeMap::new();

/// The managed runtime named `name`.
pub fn runtime_named(name: &str) -> Option<&'static Runtime> {
    RUNTIMES.iter().copied().find(|r| r.name == name)
}

/// `text`'s numbers, when it is one to three dot-separated runs of digits.
fn parts(text: &str) -> Option<Vec<u32>> {
    let parts: Vec<&str> = text.split('.').collect();
    let digits = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    if parts.len() > 3 || !parts.iter().all(digits) {
        return None;
    }
    parts.iter().map(|p| p.parse().ok()).collect()
}

/// Whether `version` starts with `parts`.
fn starts_with(version: Version, parts: &[u32]) -> bool {
    [version.major, version.minor, version.patch]
        .iter()
        .zip(parts)
        .all(|(v, p)| v == p)
}

/// The pinned versions in `pins`, newest first, without repeats.
fn pinned(pins: &[Pin]) -> String {
    let mut versions: Vec<Version> = pins.iter().map(|p| p.version).collect();
    versions.sort_by(|a, b| b.cmp(a));
    versions.dedup();
    versions
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The newest of `pins` that `version` of `runtime` names, or why none is:
/// a version darkmux does not read, or one no pin matches.
pub fn pick_declared<'p>(
    runtime: &Runtime,
    version: &str,
    pins: &'p [Pin],
) -> Result<&'p Pin, String> {
    let Some(parts) = parts(version) else {
        return Err(format!(
            "the workload declares {} `{version}`, which darkmux does not read as a version: write a major \
             (`24`), a major and minor (`3.13`) or an exact release (`24.22.3`), each naming a build darkmux pins",
            runtime.display
        ));
    };
    let newest = pins
        .iter()
        .filter(|p| starts_with(p.version, &parts))
        .max_by_key(|p| p.version);
    newest.ok_or_else(|| {
        format!(
            "the workload declares {} {version}, and darkmux pins no {} {version} build (it pins {}). Declare a \
             pinned version, or run under Docker, where the workload's `image` supplies its runtimes",
            runtime.display,
            runtime.display,
            pinned(pins)
        )
    })
}

/// Why darkmux cannot supply `name` at `version` on any machine (a runtime
/// it does not manage, a version it does not read or does not pin), or
/// `None` when it can on some platform.
pub fn declaration_problem(name: &str, version: &str) -> Option<String> {
    let Some(runtime) = runtime_named(name) else {
        let names: Vec<&str> = RUNTIMES.iter().map(|r| r.name).collect();
        let near = darkmux_types::user_files::closest(name, names.iter().copied())
            .map(|c| format!(" Did you mean `{c}`?"))
            .unwrap_or_default();
        return Some(format!(
            "the workload declares runtime `{name}`, which darkmux does not supply (it supplies {}).{near} Remove \
             it, or run under Docker, where the workload's `image` supplies its runtimes",
            names.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ")
        ));
    };
    pick_declared(runtime, version, runtime.pins).err()
}

/// Every problem with `declared`, one line each, in name order (empty when
/// darkmux can supply every one on some platform).
pub fn problems(declared: &Declarations) -> Vec<String> {
    declared
        .iter()
        .filter_map(|(name, version)| declaration_problem(name, version))
        .collect()
}

/// (#3834) Why a sandbox of `kind` cannot get a runtime `declared` names
/// that runs a server of its own ([`Runtime::local_server`]: PostgreSQL),
/// naming it and the way out, or `None` (none runs one, or `kind` can
/// hold one).
pub fn local_server_problem(declared: &Declarations, kind: darkmux_sandbox::BackendKind) -> Option<String> {
    let runtime = declared.keys().filter_map(|n| runtime_named(n)).find(|r| r.local_server)?;
    darkmux_sandbox::local_server_refusal(kind)
        .map(|why| format!("the workload declares {}, which runs a server of its own, and {why}", runtime.display))
}

/// The build of each declared runtime for `platform` (this host's, as
/// `darkmux_platform::Platform::node_release_platform` names it), or why one
/// cannot be had there.
pub fn resolve(
    declared: &Declarations,
    platform: Option<&str>,
) -> Result<Vec<(&'static Runtime, Pin)>, String> {
    declared
        .iter()
        .map(|(name, version)| resolve_one(name, version, platform))
        .collect()
}

/// [`resolve`] for one declaration.
fn resolve_one(
    name: &str,
    version: &str,
    platform: Option<&str>,
) -> Result<(&'static Runtime, Pin), String> {
    if let Some(problem) = declaration_problem(name, version) {
        return Err(problem);
    }
    let runtime = runtime_named(name).ok_or_else(|| format!("no runtime `{name}`"))?;
    let pins: Vec<Pin> = runtime
        .pins
        .iter()
        .filter(|p| Some(p.platform) == platform)
        .copied()
        .collect();
    if pins.is_empty() {
        return Err(format!(
            "the workload declares {} {version}, and darkmux pins no {} build for this machine ({}). Run it on a \
             machine darkmux pins one for, or under Docker, where the workload's `image` supplies its runtimes",
            runtime.display,
            runtime.display,
            platform.unwrap_or("a CPU or C library, such as musl, that no pinned build runs on"),
        ));
    }
    pick_declared(runtime, version, &pins).map(|p| (runtime, *p))
}

/// The exact version of each declared runtime on `platform`, by name: what a
/// run's manifest records (`isolation.runtimes`). Empty when one cannot be
/// had (the run is refused before it starts).
pub fn exact_versions(declared: &Declarations, platform: Option<&str>) -> BTreeMap<String, String> {
    resolve(declared, platform)
        .map(|got| {
            got.iter()
                .map(|(r, p)| (r.name.to_string(), p.version.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// (#3832) The exact release `runtime`'s `--version` printed (`v24.22.3`,
/// `Python 3.13.1`, #3834 `postgres (PostgreSQL) 17.7 (Debian 17.7-1)`):
/// its last word that, less a leading `v`, is exactly
/// [`Runtime::printed_parts`] dot-separated numbers (the last, as before
/// #3834, so a banner printed ahead of the version is never read as it).
pub fn version_printed(runtime: &Runtime, output: &str) -> Option<String> {
    output.split_whitespace().rev().find_map(|word| {
        let exact = word.strip_prefix('v').unwrap_or(word);
        (parts(exact)?.len() == runtime.printed_parts).then(|| exact.to_string())
    })
}

/// (#3832) Whether `declared`, a workload's version, names `exact` (two
/// or three numbers, #3834): the pin rule, held against a version found
/// rather than a pin. A declaration more precise than what was found names
/// nothing.
pub fn names_version(declared: &str, exact: &str) -> bool {
    match (parts(declared), parts(exact)) {
        (Some(d), Some(e)) if e.len() >= 2 => e.starts_with(&d),
        _ => false,
    }
}

/// (#3832) The series of `exact` for the runtime `name` (its first
/// [`Runtime::series_parts`] numbers): `24` for Node 24.22.3, `3.13` for
/// Python 3.13.1. `None` for a runtime darkmux does not know or a version
/// less precise than a series.
pub fn series_of(name: &str, exact: &str) -> Option<String> {
    let want = runtime_named(name)?.series_parts;
    let numbers = parts(exact)?;
    (numbers.len() >= want).then(|| numbers[..want].iter().map(u32::to_string).collect::<Vec<_>>().join("."))
}
