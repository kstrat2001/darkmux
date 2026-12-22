//! A workload's declared runtimes, settled before any model loads: supplied by darkmux on the host, measured in the
//! image under Docker. The manifest never records a declaration as a version. Why: #3831, #3832.

use crate::lab::manifest::Builds;
use crate::lab::submit::isolation::{USED_BY_MODEL, USED_BY_TESTS};
use crate::providers::coding_task::RunPlacement;
use crate::workloads::types::LoadedWorkload;
use anyhow::{bail, Result};
use darkmux_crew::managed_toolchain::{self, declared, Declarations, Supplied};
use std::collections::BTreeMap;

/// [`in_image`] in a run; a test passes its own.
pub(crate) type Probe<'a> = &'a dyn Fn(&str, &str) -> std::result::Result<String, String>;

/// [`run_image`] in a run; a test passes its own.
pub(crate) type ImageOf<'a> = &'a dyn Fn(Option<&str>, &RunPlacement) -> Result<String>;

pub(crate) fn supplied_here(placement: &RunPlacement) -> bool {
    placement.tests_on_host || placement.sandbox.as_ref().is_ok_and(|k| k.on_host())
}

/// Runs before any model loads, so a runtime that cannot be had here refuses the run early. Why: #3831.
pub(crate) fn preflight(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<BTreeMap<String, String>> {
    preflight_with(loaded, placement, &run_image, &in_image)
}

fn run_image(pinned: Option<&str>, placement: &RunPlacement) -> Result<String> {
    darkmux_crew::contained_command::lab_test_image_in(darkmux_sandbox::BackendKind::Docker, pinned, placement.read_selection())
}

/// Returns the versions measured in a Docker run's image; empty for any other sandbox. Why: #3832.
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

/// Why: #3834.
fn refuse_local_server(loaded: &LoadedWorkload, placement: &RunPlacement) -> Result<()> {
    let workload = &loaded.manifest.workload;
    let Ok(kind) = placement.sandbox else { return Ok(()) };
    match declared::local_server_problem(&workload.runtimes, kind) {
        Some(why) => bail!("workload \"{}\": {why}", workload.id),
        None => Ok(()),
    }
}

pub(crate) fn in_docker(placement: &RunPlacement) -> bool {
    placement.sandbox == Ok(darkmux_sandbox::BackendKind::Docker)
}

/// One refusal names every runtime that failed, not just the first. Why: #3832.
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

/// The image is the run's, or a regrade's suite's. Why: #3832.
pub(crate) fn measure_in_image_of(loaded: &LoadedWorkload, placement: &RunPlacement, probe: Probe) -> Result<BTreeMap<String, String>> {
    if loaded.manifest.workload.runtimes.is_empty() {
        return Ok(BTreeMap::new());
    }
    measure_image(loaded, &run_image(loaded.manifest.workload.image.as_deref(), placement)?, probe)
}

pub(crate) fn image_label(loaded: &LoadedWorkload) -> &str {
    loaded.manifest.workload.image.as_deref().unwrap_or(crate::lab::manifest::RUNTIME_IMAGE_TESTS)
}

/// `label` is how a message names `image`. Why: #3832.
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

fn cut(text: &str) -> String {
    let t = text.trim();
    match t.char_indices().nth(200) {
        Some((at, _)) => format!("{}\u{2026}", &t[..at]),
        None => t.to_string(),
    }
}

/// One contained run: no network, an empty tree, a time bound. Why: #3832.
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

fn probe_scratch(base: &std::path::Path) -> std::result::Result<std::path::PathBuf, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let scratch = base.join(format!("darkmux-probe-{}-{n}", std::process::id()));
    let tree = scratch.join("tree");
    std::fs::create_dir_all(&tree).map_err(|e| format!("creating {}: {e}", tree.display()))?;
    Ok(scratch)
}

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

/// Allows for a cold image start. Why: #3832.
const PROBE_SECONDS: u64 = 120;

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

/// Empty under Docker, where the image supplies the runtimes. Why: #3831.
pub(crate) fn supplied(declared: &Declarations, on_host: bool) -> BTreeMap<String, String> {
    if !on_host {
        return BTreeMap::new();
    }
    declared::exact_versions(
        declared,
        darkmux_platform::current().node_release_platform(),
    )
}

/// Empty unless the run's work ran in Docker. Why: #3832.
pub(crate) fn measured(loaded: &LoadedWorkload, docker: bool) -> BTreeMap<String, String> {
    if !docker {
        return BTreeMap::new();
    }
    loaded.image_runtimes.clone()
}

pub(crate) fn keep(into: &mut Builds, got: &Supplied) {
    for (name, version) in got {
        into.entry(name.clone()).or_default().insert(version.clone());
    }
}

/// `isolation.default_runtimes`: what each part got beyond what the workload declares. Why: #3861.
pub(crate) fn undeclared(declared: &Declarations, model: &Builds, tests: &Builds) -> BTreeMap<String, Builds> {
    [(USED_BY_MODEL, model), (USED_BY_TESTS, tests)]
        .into_iter()
        .map(|(part, got)| (part.to_string(), without(declared, got)))
        .filter(|(_, got)| !got.is_empty())
        .collect()
}

fn without(declared: &Declarations, got: &Builds) -> Builds {
    got.iter()
        .filter(|(name, _)| !declared.contains_key(*name))
        .map(|(name, versions)| (name.clone(), versions.clone()))
        .collect()
}

pub(crate) fn undeclared_by_model(declared: &Declarations, got: &Supplied) -> BTreeMap<String, Builds> {
    let mut model = Builds::new();
    keep(&mut model, got);
    undeclared(declared, &model, &Builds::new())
}

/// Added to what the run recorded, never over it: a suite on another build shows as two. Why: #3861.
pub(crate) fn add_builds(into: &mut BTreeMap<String, Builds>, more: BTreeMap<String, Builds>) {
    for (part, builds) in more {
        let known = into.entry(part).or_default();
        for (name, versions) in builds {
            known.entry(name).or_default().extend(versions);
        }
    }
}

#[cfg(test)]
#[path = "runtimes_tests.rs"]
mod tests;
