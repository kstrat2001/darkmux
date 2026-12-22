pub mod coding_task;
pub(crate) mod expect;
pub mod prompt;
pub mod tool_bench;
// The measure every container dispatch takes, under its lab name. Why: #3236.
pub use darkmux_crew::workspace_changes::snapshot as workspace_delta;

use crate::workloads::registry;
use crate::workloads::types::LoadedWorkload;
use darkmux_crew::dispatch::LabInputs;
use anyhow::Result;

/// The pinned image only under Docker: a host sandbox runs this machine's own programs and refuses one.
/// With no usable `sandbox` read the image goes on, and the dispatch answers for it. Why: #3825.
pub(crate) fn dispatch_image(
    declared: Option<&str>,
    sandbox: Option<&std::result::Result<darkmux_sandbox::Selection, String>>,
) -> Option<String> {
    let on_host = matches!(sandbox, Some(Ok(sel)) if sel.kind != darkmux_sandbox::BackendKind::Docker);
    declared.filter(|_| !on_host).map(str::to_string)
}

/// A fixture-bound workload with no role read is refused: its role is the eval's as read before the run,
/// never one from the sandbox the run writes to. Why: #3363.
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

/// `None` when no preflight read `runtime.sandbox`. Why: #3832.
pub(crate) fn preflight_selection(
    loaded: &crate::workloads::types::LoadedWorkload,
) -> Option<std::result::Result<darkmux_sandbox::Selection, String>> {
    loaded.placement.as_ref()?.read.clone()
}
