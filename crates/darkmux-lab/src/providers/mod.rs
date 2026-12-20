pub mod coding_task;
pub(crate) mod expect;
pub mod prompt;
pub mod tool_bench;
// (#3236) Moved to `darkmux-crew` as `workspace_changes::snapshot`, the snapshot path of
// the measure every container dispatch takes; re-exported under its lab name.
pub use darkmux_crew::workspace_changes::snapshot as workspace_delta;

use crate::workloads::registry;
use crate::workloads::types::LoadedWorkload;
use darkmux_crew::dispatch::LabInputs;
use anyhow::Result;

/// The image a lab dispatch is handed: the workload's pinned image under
/// Docker, none under a host sandbox (Seatbelt, Landlock), which runs this
/// machine's own programs and where the dispatch refuses an image; the run's
/// manifest names the pinned image as not used instead (`run_isolation`).
/// Without the run's own read of `runtime.sandbox`, or with a refused one, the
/// dispatch reads the setting and answers for it, so the image goes on.
pub(crate) fn dispatch_image(
    declared: Option<&str>,
    sandbox: Option<&std::result::Result<darkmux_sandbox::Selection, String>>,
) -> Option<String> {
    let on_host = matches!(sandbox, Some(Ok(sel)) if sel.kind != darkmux_sandbox::BackendKind::Docker);
    declared.filter(|_| !on_host).map(str::to_string)
}

/// (#3363) A lab dispatch's pinned inputs, which every provider's
/// `DispatchOpts` sets: the role `lab run` read once before the run started
/// (`LoadedWorkload::lab_inputs`). A workload bound to no fixture that was
/// not given one runs on darkmux's compiled-in role; one bound to a fixture
/// is refused, because its role must come from the eval as read before the
/// run, never from the sandbox the run writes to.
pub(crate) fn lab_inputs(loaded: &LoadedWorkload) -> Result<LabInputs> {
    match (&loaded.lab_inputs, &loaded.manifest.workload.requires_fixture) {
        (Some(inputs), _) => Ok(inputs.clone()),
        (None, None) => Ok(LabInputs::Builtin),
        (None, Some(_)) => anyhow::bail!(
            "workload \"{}\" binds a fixture, but its eval's role was not read: `lab run` reads it once from the eval before the run starts",
            loaded.manifest.workload.id
        ),
    }
}

pub fn register_builtins() -> Result<()> {
    registry::register(Box::new(prompt::PromptProvider))?;
    registry::register(Box::new(coding_task::CodingTaskProvider))?;
    registry::register(Box::new(tool_bench::ToolBenchProvider::production()))?;
    Ok(())
}

/// (#3832 re-review F3) The run's `runtime.sandbox` as the preflight read it
/// (`LoadedWorkload::placement`), or `None` when no preflight did.
pub(crate) fn preflight_selection(
    loaded: &crate::workloads::types::LoadedWorkload,
) -> Option<std::result::Result<darkmux_sandbox::Selection, String>> {
    loaded.placement.as_ref()?.read.clone()
}
