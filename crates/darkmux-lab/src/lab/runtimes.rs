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
//! supplies the runtimes: the declaration is checked for what no machine
//! could supply (a runtime darkmux does not manage, a version it does not
//! read or pin), and then (#3832) each declared runtime is measured in the
//! image, once, at the preflight (`<runtime> --version` in a contained run
//! of the image, before any model loads). A version the declaration does
//! not name refuses the run, naming the declared and found versions and the
//! image; the found version is what the run's manifest records
//! (`isolation.image_runtimes`). A declaration is never recorded as a
//! version: only a measured one is.

use crate::providers::coding_task::RunPlacement;
use crate::workloads::types::LoadedWorkload;
use anyhow::{bail, Result};
use darkmux_crew::managed_toolchain::{self, declared, Declarations};
use std::collections::BTreeMap;

/// (#3832) What a command prints in an image (its stdout), or why it could
/// not be read: one contained run of `image`. [`in_image`] in a run; a test
/// passes its own.
pub(crate) type Probe<'a> = &'a dyn Fn(&str, &str) -> std::result::Result<String, String>;

/// (#3832) The image a Docker run's work runs in, from the workload's pinned
/// image (`None`: darkmux's runtime image): [`run_image`] in a run.
pub(crate) type ImageOf<'a> = &'a dyn Fn(Option<&str>, &RunPlacement) -> Result<String>;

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
pub(crate) fn preflight(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<BTreeMap<String, String>> {
    preflight_with(loaded, placement, &run_image, &in_image)
}

/// The image the run's work and its tests run in under Docker: the
/// workload's pinned image, else darkmux's runtime image, resolved and
/// version-checked as the tests' is (`lab_test_image_in`).
fn run_image(pinned: Option<&str>, placement: &RunPlacement) -> Result<String> {
    darkmux_crew::contained_command::lab_test_image_in(darkmux_sandbox::BackendKind::Docker, pinned, placement.read_selection())
}

/// [`preflight`] with the image read by `probe`. Returns each declared
/// runtime's version as measured in a Docker run's image (empty for any
/// other sandbox, and for a workload that declares none).
pub(crate) fn preflight_with(loaded: &LoadedWorkload, placement: &RunPlacement, image_of: ImageOf, probe: Probe) -> Result<BTreeMap<String, String>> {
    let workload = &loaded.manifest.workload;
    let problems = declared::problems(&workload.runtimes);
    if !problems.is_empty() {
        bail!("workload \"{}\": {}", workload.id, problems.join("; "));
    }
    if workload.runtimes.is_empty() {
        return Ok(BTreeMap::new());
    }
    refuse_local_server(loaded, placement)?;
    let measured = match in_docker(placement) {
        true => measure_image(loaded, &image_of(loaded.manifest.workload.image.as_deref(), placement)?, probe)?,
        false => BTreeMap::new(),
    };
    install_here(loaded, placement)?;
    Ok(measured)
}

/// (#3834) Refuse a workload whose declared runtime runs a server of its own
/// (PostgreSQL) when the run's sandbox cannot hold one (Landlock today),
/// before anything is fetched or any model loads.
fn refuse_local_server(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<()> {
    let workload = &loaded.manifest.workload;
    let Ok(kind) = placement.sandbox else { return Ok(()) };
    match declared::local_server_problem(&workload.runtimes, kind) {
        Some(why) => bail!("workload \"{}\": {why}", workload.id),
        None => Ok(()),
    }
}

/// Whether a run placed by `placement` does its model's work in an image.
pub(crate) fn in_docker(placement: &RunPlacement) -> bool {
    placement.sandbox == Ok(darkmux_sandbox::BackendKind::Docker)
}

/// (#3832) Each declared runtime's version in the run's image, read by
/// `probe`; the run is refused, every runtime named, when one cannot be read
/// or the declaration does not name what the image has.
fn measure_image(loaded: &LoadedWorkload, image: &str, probe: Probe) -> Result<BTreeMap<String, String>> {
    let workload = &loaded.manifest.workload;
    let label = image_label(loaded);
    let mut found = BTreeMap::new();
    let mut refused = Vec::new();
    for (name, version) in &workload.runtimes {
        match measure_one(name, version, image, label, probe) {
            Ok(exact) => {
                found.insert(name.clone(), exact);
            }
            Err(why) => refused.push(why),
        }
    }
    if !refused.is_empty() {
        bail!("workload \"{}\": {}", workload.id, refused.join("; "));
    }
    Ok(found)
}

/// (#3832 re-review F2) Each declared runtime measured in the image a
/// Docker placement runs in (the run's, or a regrade's suite), named in
/// messages by its label ([`image_label`]); empty for a workload that
/// declares none.
pub(crate) fn measure_in_image_of(loaded: &LoadedWorkload, placement: &RunPlacement, probe: Probe) -> Result<BTreeMap<String, String>> {
    if loaded.manifest.workload.runtimes.is_empty() {
        return Ok(BTreeMap::new());
    }
    measure_image(loaded, &run_image(loaded.manifest.workload.image.as_deref(), placement)?, probe)
}

/// How a message names a Docker run's image: the workload's pinned image,
/// else darkmux's runtime image.
pub(crate) fn image_label(loaded: &LoadedWorkload) -> &str {
    loaded.manifest.workload.image.as_deref().unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS)
}

/// (#3832) The exact version of `name` in `image` (`label` is how a message
/// names it), when `declared` names it; else why not.
pub(crate) fn measure_one(name: &str, declared: &str, image: &str, label: &str, probe: Probe) -> std::result::Result<String, String> {
    let runtime = declared::runtime_named(name).ok_or_else(|| format!("darkmux does not supply runtime `{name}`"))?;
    let (display, command) = (runtime.display, runtime.version_command);
    let printed = probe(image, command)
        .map_err(|why| format!("darkmux could not read the {display} version in image `{label}` (`{command}`: {})", cut(&why)))?;
    let exact = declared::version_printed(runtime, &printed).ok_or_else(|| {
        format!("image `{label}` printed no {display} version darkmux reads for `{command}` ({})", cut(&printed))
    })?;
    if !declared::names_version(declared, &exact) {
        return Err(format!(
            "it declares {display} {declared}, but image `{label}` has {display} {exact} (`{command}`). Pin an image \
             with {display} {declared}, or declare the version the image has"
        ));
    }
    Ok(exact)
}

/// Text from an image, trimmed and cut to a line a message can carry.
fn cut(text: &str) -> String {
    let t = text.trim();
    match t.char_indices().nth(200) {
        Some((at, _)) => format!("{}\u{2026}", &t[..at]),
        None => t.to_string(),
    }
}

/// (#3832) What `command` prints in `image`: one contained run of it (no
/// network, an empty tree, bounded), through the sandbox seam like every
/// command darkmux runs in a container.
pub(crate) fn in_image(image: &str, command: &str) -> std::result::Result<String, String> {
    use darkmux_crew::contained_command::{self, Placement};
    let scratch = probe_scratch(&std::env::temp_dir())?;
    let tree = scratch.join("tree");
    let run = contained_command::Run {
        command,
        tree: &tree,
        workdir: "",
        mounts: &[],
        user: None,
        name_prefix: "darkmux-probe",
        env: &[],
        runtimes: &managed_toolchain::NONE_DECLARED,
    };
    let placement = Placement::Container(image.to_string(), darkmux_sandbox::BackendKind::Docker);
    let ran = contained_command::run(&placement, &run, std::time::Duration::from_secs(PROBE_SECONDS));
    let _ = std::fs::remove_dir_all(&scratch);
    probe_outcome(ran)
}

/// A fresh scratch dir for one probe under `base`, holding the empty `tree`
/// its command runs in; else why it could not be made.
fn probe_scratch(base: &std::path::Path) -> std::result::Result<std::path::PathBuf, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let scratch = base.join(format!("darkmux-probe-{}-{n}", std::process::id()));
    let tree = scratch.join("tree");
    std::fs::create_dir_all(&tree).map_err(|e| format!("creating {}: {e}", tree.display()))?;
    Ok(scratch)
}

/// What one probe's contained run read: its stdout when it succeeded, else
/// why not.
fn probe_outcome(
    ran: std::result::Result<darkmux_crew::bounded_command::Bounded, darkmux_crew::contained_command::NotRun>,
) -> std::result::Result<String, String> {
    use darkmux_crew::bounded_command::Bounded;
    match ran.map_err(|e| e.to_string())? {
        Bounded::Finished { success: true, stdout, .. } => Ok(String::from_utf8_lossy(&stdout).into_owned()),
        Bounded::Finished { code, stderr, .. } => Err(format!(
            "exit {}: {}",
            code.map_or("by a signal".to_string(), |c| c.to_string()),
            String::from_utf8_lossy(&stderr).trim()
        )),
        Bounded::TimedOut { seconds } => Err(format!("it did not finish in {seconds}s")),
        Bounded::Interrupted => Err("interrupted".to_string()),
        Bounded::SpawnFailed(why) => Err(why.to_string()),
    }
}

/// How long one probe may take (a cold image start included).
const PROBE_SECONDS: u64 = 120;

/// Install each declared build where `placement` gets darkmux's runtimes.
fn install_here(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<()> {
    let workload = &loaded.manifest.workload;
    if !supplied_here(placement) {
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

/// (#3832) What the manifest records as `isolation.image_runtimes`: what
/// the preflight measured in the image, where the run's work ran in Docker
/// (`docker`); empty otherwise.
pub(crate) fn measured(loaded: &LoadedWorkload, docker: bool) -> BTreeMap<String, String> {
    if !docker {
        return BTreeMap::new();
    }
    loaded.image_runtimes.clone()
}

#[cfg(test)]
#[path = "runtimes_tests.rs"]
mod tests;
