//! The `darkmux lab fixture` verbs; each returns the text to print. Why: #491.

use crate::lab::fixture::FixtureManifest;
use crate::lab::paths::{self, ResolveScope};
use crate::lab::registry::{default_registry_path, LabRegistry};
use anyhow::{Context, Result};
use std::path::Path;

/// `if_absent` makes a repeat a success, so a script need not match error text; `force` wins when both are set (#544).
pub fn cmd_register(
    path: &Path,
    name_override: Option<String>,
    force: bool,
    if_absent: bool,
) -> Result<String> {
    // (#2613) Always the home tier: a fixture registered in one directory is visible from every other.
    let paths = paths::resolve(ResolveScope::ForceUser);
    paths::ensure(&paths)?;
    let reg_path = default_registry_path(&paths);

    // One locked transaction: concurrent registers serialize (#496), and the `if_absent` check is atomic with the
    // insert (#544).
    let outcome = LabRegistry::with_locked(&reg_path, |registry| {
        if if_absent && !force {
            // The same key `register` resolves.
            let manifest = FixtureManifest::load_from_dir(path)
                .with_context(|| format!("loading manifest from {}", path.display()))?;
            let name = name_override
                .clone()
                .unwrap_or_else(|| manifest.name.clone());
            if registry.get(&name).is_some() {
                return Ok(None);
            }
        }
        let (name, entry) = registry.register(path, name_override, force)?;
        Ok(Some((name, entry.clone())))
    })
    .with_context(|| format!("registering into {}", reg_path.display()))?;

    let Some((registered_name, entry)) = outcome else {
        return Ok("Fixture already registered — skipped (--if-absent).".to_string());
    };

    let mut msg = format!(
        "Registered fixture `{}` in registry {}\n  path:   {}\n  hash:   {}\n  hashed: {}\n  version: {}{}",
        registered_name,
        reg_path.display(),
        entry.path.display(),
        entry.content_hash,
        entry.hashed_at,
        entry.manifest_version,
        entry
            .satisfies
            .as_ref()
            .map(|s| format!("\n  satisfies: {s}"))
            .unwrap_or_default(),
    );

    // (#906) The command runs code a model wrote, so say where before a shared fixture is used.
    if let Ok(manifest) = FixtureManifest::load_from_dir(path) {
        if manifest
            .verify_command
            .as_deref()
            .map(|c| !c.trim().is_empty())
            .unwrap_or(false)
        {
            msg.push_str(&verify_command_note(
                darkmux_types::config_access::tests_on_host_with_source().0,
                darkmux_sandbox::selection().ok().map(|s| s.kind),
            ));
        }
    }

    Ok(msg)
}

/// `None` when `runtime.sandbox` is refused (#3112).
fn verify_command_note(on_host: bool, sandbox: Option<darkmux_sandbox::BackendKind>) -> String {
    if on_host {
        return "\n\n  ⚠ This fixture declares a verify_command. `runtime.tests_on_host` is on, so it runs\n    \
         on this machine with your privileges. Only register fixtures whose verify_command you trust."
            .to_string();
    }
    let place = sandbox.map_or("its sandbox".to_string(), darkmux_sandbox::placed_in);
    format!(
        "\n\n  This fixture declares a verify_command. It runs in {place}, with no network\n    \
         and only the run's tree writable (`runtime.tests_on_host` would put it on this machine)."
    )
}

/// Never touches the fixture directory (#491).
pub fn cmd_unregister(name: &str) -> Result<String> {
    // (#2613) The home tier, as in `cmd_register`.
    let paths = paths::resolve(ResolveScope::ForceUser);
    paths::ensure(&paths)?;
    let reg_path = default_registry_path(&paths);

    let removed = LabRegistry::with_locked(&reg_path, |registry| registry.unregister(name))?;

    Ok(format!(
        "Unregistered `{name}` from registry {}\n  (was → {})\n  Note: the directory itself was NOT touched.",
        reg_path.display(),
        removed.path.display()
    ))
}

pub fn cmd_list() -> Result<String> {
    cmd_list_for(darkmux_types::panel_audience::remote())
}

/// (#3157) `remote`: a viewer on another machine sees no local path.
fn cmd_list_for(remote: bool) -> Result<String> {
    use darkmux_types::panel_audience::WITHHELD;
    let shown = |p: &Path| if remote { WITHHELD.to_string() } else { p.display().to_string() };
    // (#2613) The home tier, as in `cmd_register`.
    let paths = paths::resolve(ResolveScope::ForceUser);
    let reg_path = default_registry_path(&paths);
    let orphan_note = |msg: &mut String| {
        if let Some(orphan) = crate::lab::registry::orphaned_project_local_registry(&reg_path) {
            msg.push_str("\n\n  ");
            msg.push_str(&crate::lab::registry::orphan_signpost_line(Path::new(&shown(&orphan))));
        }
    };

    if !reg_path.exists() {
        let mut msg = format!(
            "No registry at {}.\n  To get started:\n    `darkmux lab fixture register <path-to-fixture>`",
            reg_path.display()
        );
        orphan_note(&mut msg);
        return Ok(msg);
    }

    let registry = LabRegistry::load(&reg_path)?;
    if registry.fixtures.is_empty() {
        let mut msg = format!(
            "Registry at {} has no fixtures registered.\n  Add one: `darkmux lab fixture register <path-to-fixture>`",
            reg_path.display()
        );
        orphan_note(&mut msg);
        return Ok(msg);
    }

    let mut out = format!(
        "Lab registry: {} ({} fixture{})\n",
        reg_path.display(),
        registry.fixtures.len(),
        if registry.fixtures.len() == 1 { "" } else { "s" }
    );
    for (name, entry) in &registry.fixtures {
        out.push_str(&format!(
            "\n  {name}\n    path:       {}\n    version:    {}\n    satisfies:  {}\n    hash:       {}\n    hashed_at:  {}\n",
            shown(&entry.path),
            entry.manifest_version,
            entry.satisfies.as_deref().unwrap_or("(none)"),
            entry.content_hash,
            entry.hashed_at,
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {

    /// Why: #906.
    #[test]
    fn the_verify_command_note_names_where_it_runs() {
        use darkmux_sandbox::BackendKind;
        assert!(super::verify_command_note(true, Some(BackendKind::Docker)).contains("with your privileges"));
        let contained = super::verify_command_note(false, Some(BackendKind::Docker));
        assert!(contained.contains("a Docker container") && !contained.contains("your privileges"), "{contained}");
        // Why: #3112.
        let seatbelt = super::verify_command_note(false, Some(BackendKind::Seatbelt));
        assert!(seatbelt.contains("the `seatbelt` sandbox") && !seatbelt.contains("container"), "{seatbelt}");
    }

    /// Why: #3157.
    #[test]
    #[serial_test::serial]
    fn the_remote_list_withholds_each_fixture_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("lab-registry.json"),
            r#"{"fixtures":{"alpha":{"path":"/opt/fake-fixtures/alpha","content_hash":"h1","hashed_at":"t","manifest_version":"1"},"beta":{"path":"/Volumes/FakeWork/beta","content_hash":"h2","hashed_at":"t","manifest_version":"2"}}}"#,
        )
        .unwrap();
        let saved = std::env::var_os("DARKMUX_HOME");
        std::env::set_var("DARKMUX_HOME", dir.path());
        let (remote, local) = (super::cmd_list_for(true).unwrap(), super::cmd_list_for(false).unwrap());
        match saved {
            Some(v) => std::env::set_var("DARKMUX_HOME", v),
            None => std::env::remove_var("DARKMUX_HOME"),
        }
        assert!(!remote.contains("/opt/fake") && !remote.contains("/Volumes/"), "{remote}");
        assert!(remote.contains("alpha") && remote.contains("beta") && remote.contains("version:    2"), "{remote}");
        assert_eq!(remote.matches("path:       (shown on this machine only)").count(), 2, "{remote}");
        assert!(local.contains("/opt/fake-fixtures/alpha") && local.contains("/Volumes/FakeWork/beta"), "{local}");
    }
}
