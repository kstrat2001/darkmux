//! The LM Studio backend of the [`Engine`] facade: each method one call to `crate::lms` or [`LmsHost`]: #316.

use super::{Capabilities, CatalogFacts, Engine, Loading, ModelMeta, Residency};
use crate::model_ledger::ModelLedger;
use crate::gestalt_host::LmsHost;
use crate::lms;
use anyhow::{bail, Context, Result};
use darkmux_gestalt::ModelHost;
use darkmux_types::LoadedModel;
use std::process::Command;

#[derive(Debug, Clone, Copy, Default)]
pub struct LmStudio;

impl Engine for LmStudio {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            residency: Residency::Reported,
            loading: Loading::Explicit,
            unload: true,
            ownership_mark: true,
            catalog: CatalogFacts { size: true, context_limit: true, tool_training: true },
        }
    }

    fn name(&self) -> String {
        darkmux_types::default_engine::LMSTUDIO.to_string()
    }

    fn loaded(&self) -> Result<Vec<LoadedModel>> {
        lms::list_loaded()
    }

    fn catalog(&self) -> Result<Vec<ModelMeta>> {
        lms::list_available()
    }

    fn unload(&self, identifier: &str) -> Result<()> {
        lms::unload(identifier)
    }

    fn host(&self) -> Option<Box<dyn ModelHost>> {
        Some(Box::new(LmsHost::new()))
    }

    fn resident_ids(&self) -> Result<Vec<String>> {
        use crate::gestalt_host::lms_host::{run_bounded, StdoutMode};
        use darkmux_gestalt::Deadline;
        // Bounded via `run_bounded` (pins cwd and honors caller deadline cap): #1863, #1939, #3730.
        let mut cmd = Command::new(darkmux_types::config_access::lms_bin());
        cmd.args(["ps", "--json"]);
        let ran = run_bounded(
            cmd,
            "ps",
            Deadline::from_secs(10),
            StdoutMode::Capture,
        )
        .context("running `lms ps --json` to enumerate loaded models")?;
        if !ran.status.success() {
            bail!(
                "`lms ps --json` failed (exit {})",
                ran.status.code().unwrap_or(-1)
            );
        }
        let body: serde_json::Value = serde_json::from_str(&ran.stdout)
            .context("parsing `lms ps --json` output")?;
        let mut ids = Vec::new();
        if let Some(arr) = body.as_array() {
            for entry in arr {
                // Both forms a profile id could match against.
                if let Some(key) = entry["modelKey"].as_str() {
                    ids.push(key.to_string());
                }
                if let Some(ident) = entry["identifier"].as_str() {
                    ids.push(ident.to_string());
                }
            }
        }
        Ok(ids)
    }

    fn provenance(&self, model_key: &str) -> Result<Option<super::ModelProvenance>> {
        lms::provenance(model_key)
    }

    fn version(&self) -> Option<String> {
        use crate::gestalt_host::lms_host::{run_bounded, StdoutMode};
        use darkmux_gestalt::Deadline;
        // Bounded via `run_bounded` so a wedged `lms --version` never leaks a child or hangs detection: #1939, #3730.
        let mut cmd = Command::new(darkmux_types::config_access::lms_bin());
        cmd.arg("--version");
        run_bounded(
            cmd,
            "--version",
            Deadline::from_secs(5),
            StdoutMode::Capture,
        )
        .ok()
        .filter(|r| r.status.success())
        .map(|r| r.stdout)
    }

    fn ledger(&self) -> ModelLedger {
        crate::model_ledger::gather_with_bin(&lms::lms_bin())
    }

    fn binary(&self) -> Option<(String, darkmux_types::config_access::Source)> {
        Some(darkmux_types::config_access::lms_bin_with_source())
    }
}

#[cfg(test)]
mod tests {
    const FAKE_LMS: &str = r#"#!/bin/sh
case "$1" in
  ps) echo '[{"identifier":"darkmux:m","modelKey":"m","status":"idle","sizeBytes":1000000000,"contextLength":4096}]' ;;
  ls) echo '[{"modelKey":"m","displayName":"M","publisher":"p","sizeBytes":1000000000,"maxContextLength":32768,"trainedForToolUse":true,"type":"llm"}]' ;;
  unload) [ "$2" = "x" ] && exit 0; echo "Model Not Found: $2" >&2; exit 1 ;;
  --version) echo 'CLI commit: abc1234' ;;
  *) exit 1 ;;
esac
"#;

    #[test]
    #[serial_test::serial]
    fn each_method_delegates_to_its_lms_verb() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(&bin, FAKE_LMS).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };

        let engine = crate::engine::lmstudio();
        let loaded = engine
            .loaded()
            .map(|l| l.into_iter().map(|m| m.identifier).collect::<Vec<_>>());
        let catalog = engine
            .catalog()
            .map(|c| c.into_iter().map(|m| m.model_key).collect::<Vec<_>>());
        let unloaded = engine.unload("x");
        let gone = engine.unload("y");
        let ids = engine.resident_ids();
        let version = engine.version();
        let ledger: Vec<String> = engine.ledger().models.into_iter().map(|m| m.identifier).collect();
        let binary = engine.binary();
        crate::engine::assert_declaration_holds(engine.as_ref(), "x");

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert_eq!(loaded.unwrap(), vec!["darkmux:m".to_string()]);
        assert_eq!(catalog.unwrap(), vec!["m".to_string()]);
        assert!(unloaded.is_ok(), "{unloaded:?}");
        assert!(
            crate::engine::is_not_resident(&gone.unwrap_err()),
            "an absent instance is the typed not-resident error"
        );
        assert!(engine.host().is_some(), "LM Studio has a load lifecycle");
        assert_eq!(ids.unwrap(), vec!["m".to_string(), "darkmux:m".to_string()], "model key, then identifier");
        assert_eq!(version.as_deref(), Some("CLI commit: abc1234\n"), "the version line, unparsed");
        assert_eq!(ledger, vec!["darkmux:m".to_string()], "the ledger reads the same `lms ps`");
        assert_eq!(
            binary,
            Some((bin.to_string_lossy().into_owned(), darkmux_types::config_access::Source::Env)),
            "the binary the engine is reached through, and that the env named it"
        );
    }

    /// Why: #3250 (doctor must not blame an env var or config key nobody set).
    #[test]
    #[serial_test::serial]
    fn binary_reports_the_built_in_lms_when_nothing_names_one() {
        let home = tempfile::tempdir().unwrap();
        let prev_bin = std::env::var_os("DARKMUX_LMS_BIN");
        let prev_home = std::env::var_os("DARKMUX_HOME");
        // SAFETY: #[serial]; restored below.
        unsafe {
            std::env::remove_var("DARKMUX_LMS_BIN");
            std::env::set_var("DARKMUX_HOME", home.path());
        }
        let binary = crate::engine::lmstudio().binary();
        unsafe {
            for (k, v) in [("DARKMUX_LMS_BIN", prev_bin), ("DARKMUX_HOME", prev_home)] {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
        assert_eq!(binary, Some(("lms".to_string(), darkmux_types::config_access::Source::BuiltIn)));
    }

    /// Why: #3730.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn resident_ids_and_version_respect_caller_deadline_cap() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(&bin, "#!/bin/sh\nsleep 6\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        let start = std::time::Instant::now();
        let (res_ps, res_ver) = crate::gestalt_host::lms_host::with_deadline_cap(
            Some(std::time::Instant::now() + std::time::Duration::from_millis(200)),
            || {
                let engine = crate::engine::lmstudio();
                (engine.resident_ids(), engine.version())
            },
        );
        let elapsed = start.elapsed();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert!(res_ps.is_err(), "wedged lms ps must time out");
        assert!(res_ver.is_none(), "wedged lms --version must time out");
        assert!(elapsed < std::time::Duration::from_secs(2), "must honor 200ms deadline cap, took {elapsed:?}");
    }
}
