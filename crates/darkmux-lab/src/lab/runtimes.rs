//! (#3831) A workload's declared runtimes (`workload.runtimes`) in a lab
//! run: checked and installed at `lab run`'s preflight, before any model
//! loads, and recorded by exact version in the run's manifest
//! (`isolation.runtimes`).
//!
//! The declaration is read once, with the rest of the workload document,
//! before the run; every dispatch and every contained command of the run
//! gets it from there (`DispatchOpts::declared_runtimes`, `TestRunner`), so
//! nothing a run writes can change which runtime it gets. The document lives
//! in the eval, so its hash (`fixture.workload_sha256`, the registry's
//! `content_hash`) covers the declaration.
//!
//! Where it applies: in a sandbox on the host (Seatbelt, Landlock) and for
//! tests on the host (`runtime.tests_on_host`), darkmux supplies each pinned
//! build, first on PATH; one it cannot supply refuses the run, naming the
//! runtime, the version and the way out. Under Docker the workload's `image`
//! supplies the runtimes, and the declaration is only checked for what no
//! machine could supply (a runtime darkmux does not manage, a version it does
//! not read or pin).

use crate::providers::coding_task::RunPlacement;
use crate::workloads::types::LoadedWorkload;
use anyhow::{bail, Result};
use darkmux_crew::managed_toolchain::{self, declared, Declarations};
use std::collections::BTreeMap;

/// Whether a run placed by `placement` gets darkmux's runtimes: its sandbox
/// is on the host, or its tests run on the host.
pub(crate) fn supplied_here(placement: &RunPlacement) -> bool {
    placement.tests_on_host || placement.sandbox.as_ref().is_ok_and(|k| k.on_host())
}

/// The preflight: refuse a declaration no machine could supply, then, where
/// `placement` gets darkmux's runtimes, install each declared build (a stat
/// once it is there), so a runtime that cannot be had here refuses the run
/// before any model loads. Each refusal names the workload, the runtime, the
/// version and the way out.
pub(crate) fn preflight(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<()> {
    let workload = &loaded.manifest.workload;
    let problems = declared::problems(&workload.runtimes);
    if !problems.is_empty() {
        bail!("workload \"{}\": {}", workload.id, problems.join("; "));
    }
    if workload.runtimes.is_empty() || !supplied_here(placement) {
        return Ok(());
    }
    let say = &mut |n: &managed_toolchain::Note| {
        if let Some(line) = managed_toolchain::said(n) {
            eprintln!("darkmux lab: {line}");
        }
    };
    match managed_toolchain::declared_on_host(
        &workload.runtimes,
        darkmux_flow::payload::ToolchainUse::Dispatch,
        say,
    ) {
        Ok(_) => Ok(()),
        Err(why) => bail!(
            "workload \"{}\": darkmux cannot supply its declared runtimes here: {why}",
            workload.id
        ),
    }
}

/// What the run's manifest records as `isolation.runtimes`: the exact version
/// of each runtime in `declared` on this host, where `on_host` says the run
/// got darkmux's runtimes; empty otherwise (Docker: the image supplies them).
pub(crate) fn supplied(declared: &Declarations, on_host: bool) -> BTreeMap<String, String> {
    if !on_host {
        return BTreeMap::new();
    }
    declared::exact_versions(
        declared,
        darkmux_platform::current().node_release_platform(),
    )
}

#[cfg(test)]
#[path = "runtimes_tests.rs"]
mod tests;
