//! (#1198) `scores.json`: the persisted score artifact. Capability rows attach to the artifact, fit rows to the
//! artifact plus the machine; wall-clock is derived, never stored. Why: #1197.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const SCORES_SCHEMA_VERSION: &str = "1.1.0";

/// (#2685) Which infra rule produced a row. Bump the suffix when [`is_infra_failure`]'s semantics change; an absent
/// value means provenance unknown, not a particular older rule.
pub const INFRA_CLASSIFIER: &str = "envelope-exit/1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScoreFamily {
    Capability,
    Fit,
    #[serde(other)]
    Unknown,
}

/// An infra failure is a rerun, never a zero. Why: #1113.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    CapabilityFail,
    InfraFail,
    /// An aggregate row, kept out of pass counts. Why: #1200.
    NotApplicable,
    #[serde(other)]
    Unknown,
}

/// An MLX quant and a GGUF quant of one model are different artifacts. Why: #1197.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ArtifactKey {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n_ctx: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MachineFingerprint {
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_uid: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_ram_gb: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_cores: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    /// An engine update shifts performance on the same chip. Why: #1198.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_version: Option<String>,
}

impl MachineFingerprint {
    /// A probe that fails leaves `None`, never an error: a bench must not die on fingerprinting (#1198).
    pub fn detect(machine_id: &str) -> Self {
        let hw = darkmux_hardware::detect();
        // Pinned because a run's worktree cwd may be deleted while it runs. Why: #1863.
        let mut sw_vers_cmd = std::process::Command::new("sw_vers");
        darkmux_profiles::process::pin_cwd(&mut sw_vers_cmd);
        let os_version = sw_vers_cmd
            .arg("-productVersion")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        let engine_version = darkmux_profiles::engine::local()
            .version()
            .and_then(|v| clean_engine_version(&v));
        Self::from_probes(
            machine_id,
            hw,
            darkmux_hardware::machine_uid().map(str::to_string),
            os_version,
            engine_version,
        )
    }

    /// (#3100) A count the probe could not read comes back as `0` and is recorded as absent.
    fn from_probes(
        machine_id: &str,
        hw: darkmux_hardware::HardwareSpec,
        machine_uid: Option<String>,
        os_version: Option<String>,
        engine_version: Option<String>,
    ) -> Self {
        Self {
            machine_id: machine_id.to_string(),
            machine_uid,
            platform: Some(hw.platform.label().to_string()),
            arch: Some(hw.arch),
            total_ram_gb: (hw.total_ram_gb > 0).then_some(hw.total_ram_gb),
            physical_cores: (hw.physical_cores > 0).then_some(hw.physical_cores),
            os_version,
            engine: engine_version.is_some().then(|| "lmstudio".to_string()),
            engine_version,
        }
    }
}

/// Rejects ANSI and banner-length output: the probe hit the wrong output shape. Why: #1203.
fn clean_engine_version(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    if line.contains('\u{1b}') || line.len() > 80 {
        return None;
    }
    Some(line.to_string())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct RunProvenance {
    pub run_id: String,
    /// RFC 3339.
    pub ts: String,
    pub machine: MachineFingerprint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The deployment's label and the model it says answered can differ. Why: #1191.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_model: Option<String>,
    /// The engine's loaded models before and after, so a reload mid-run is visible. Why: #1135.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_before: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_after: Option<serde_json::Value>,
    #[serde(default)]
    pub loaded_drift: bool,
}

/// One trial of one cell; aggregation is the reader's job. Why: #1197.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScoreRow {
    pub bench: String,
    /// Scores compare only within one bench version (#1197).
    pub bench_version: String,
    /// `native`, or the external harness the row was ingested from (#1197).
    pub source: String,
    pub family: ScoreFamily,
    pub axis: String,
    pub artifact: ArtifactKey,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<f64>,
    /// Zero-based; `k` is the planned trial count (#1197).
    pub trial: u32,
    pub k: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_to_solution: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds_per_token: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub detail: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infra_classifier: Option<String>,
}

/// A rewrite drops unknown nested fields; only top-level ones survive, in `extras`. Why: #3953.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoresDoc {
    pub schema_version: String,
    pub provenance: RunProvenance,
    pub rows: Vec<ScoreRow>,
    #[serde(flatten)]
    pub extras: serde_json::Map<String, serde_json::Value>,
}

impl ScoresDoc {
    pub fn new(provenance: RunProvenance, rows: Vec<ScoreRow>) -> Self {
        Self {
            schema_version: SCORES_SCHEMA_VERSION.to_string(),
            provenance,
            rows,
            extras: serde_json::Map::new(),
        }
    }
}

/// Temp file plus rename: never a torn write. Why: #543.
pub fn write_scores(path: &Path, doc: &ScoresDoc) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(doc).context("serializing scores.json")?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} into place", path.display()))?;
    Ok(())
}

pub fn read_scores(path: &Path) -> Result<ScoresDoc> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}



#[derive(Debug, Default, Clone)]
pub(crate) struct EnvelopeMeta {
    pub model: Option<String>,
    pub total_tokens: Option<u64>,
    /// (#1210) No envelope came back and the exit was non-zero. Not a measurement: `total_tokens` stays `None`.
    pub infra_exit: bool,
    /// The runtime's loop returned an error; read as infra even when tokens were spent. Why: #3953.
    pub runtime_error: bool,
}

/// (#2719) The one choice of envelope line: the last one starting with `{`. Known limit: a JSON line after the
/// envelope wins. Why: #2720.
pub fn envelope_candidate(stdout: &str) -> &str {
    stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .unwrap_or(stdout)
        .trim()
}

/// (#2721) For single-line dispatch stdout only: a stored, pretty-printed reply would collapse to its last `{`.
/// Why: #2737.
pub fn envelope_reply_text(stdout: &str) -> String {
    crate::providers::prompt::extract_reply_text(envelope_candidate(stdout))
}

/// (#2719) `None` unless the line parses as an object: a bare scalar is not a recovered envelope.
fn parse_envelope(stdout: &str) -> Option<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(envelope_candidate(stdout))
        .ok()
        .filter(serde_json::Value::is_object)
}

pub(crate) fn envelope_result(stdout: &str) -> Option<String> {
    parse_envelope(stdout)?.get("result")?.as_str().map(str::to_string)
}

pub(crate) fn envelope_meta(stdout: &str) -> EnvelopeMeta {
    let Some(v) = parse_envelope(stdout) else {
        return EnvelopeMeta::default();
    };
    // Read as written: a provider's total can exceed the prompt and completion split. Why: #3953.
    let m = v.get("metrics").cloned().unwrap_or(serde_json::Value::Null);
    EnvelopeMeta {
        model: m.get("model").and_then(|s| s.as_str()).map(str::to_string),
        total_tokens: m.get("total_tokens").and_then(|t| t.as_u64()),
        infra_exit: false,
        runtime_error: v.get("result").and_then(|r| r.as_str()) == Some("error"),
    }
}

/// (#1210) Infra only when no envelope was recovered and the exit was non-zero: a recovered one outranks the exit
/// code. The token count stays unknown, never zero.
pub(crate) fn envelope_meta_with_exit(stdout: &str, exit_code: i32) -> EnvelopeMeta {
    let m = envelope_meta(stdout);
    if exit_code != 0 && parse_envelope(stdout).is_none() {
        return EnvelopeMeta { model: None, total_tokens: None, infra_exit: true, runtime_error: false };
    }
    m
}

/// A dispatch that died is a rerun, never a score (#1210). Only the zero-token arm asks whether the output was
/// usable: without an envelope, any verdict was scraped from a dead run's stdout. Why: #2711.
pub(crate) fn is_infra_failure(produced_no_usable_output: bool, m: Option<&EnvelopeMeta>) -> bool {
    let Some(m) = m else { return false };
    // Not gated, by design. Why: #2711.
    if m.infra_exit {
        return true;
    }
    produced_no_usable_output && (matches!(m.total_tokens, Some(0)) || m.runtime_error)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[serial_test::serial]
    fn detect_records_the_local_engines_version() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("lms");
        std::fs::write(&bin, "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\necho 'CLI commit: abc1234'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prev = std::env::var_os("DARKMUX_LMS_BIN");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        let fp = MachineFingerprint::detect("m");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
        assert_eq!(fp.engine_version.as_deref(), Some("CLI commit: abc1234"));
        assert_eq!(fp.engine.as_deref(), Some("lmstudio"));
    }

    #[test]
    fn clean_engine_version_accepts_a_plain_line_and_rejects_banners() {
        // The real `lms --version` shape.
        assert_eq!(
            clean_engine_version("CLI commit: efce996\n"),
            Some("CLI commit: efce996".to_string())
        );
        assert_eq!(
            clean_engine_version("\n  1.2.3  \n"),
            Some("1.2.3".to_string())
        );
        // The `lms version` banner the first live run stored. Why: #1203.
        assert_eq!(
            clean_engine_version("\u{1b}[38;5;166m   __   __  ___\u{1b}[0m\nlms is LM Studio's CLI"),
            None
        );
        assert_eq!(clean_engine_version(&"x".repeat(120)), None);
        assert_eq!(clean_engine_version("   \n\n"), None);
    }

    fn sample_row() -> ScoreRow {
        ScoreRow {
            bench: "tool-bench".into(),
            bench_version: "1".into(),
            source: "native".into(),
            family: ScoreFamily::Capability,
            axis: "recall".into(),
            artifact: ArtifactKey {
                model: "test-model".into(),
                quant: None,
                backend: Some("lmstudio-mlx".into()),
                n_ctx: Some(32768),
            },
            outcome: Outcome::Pass,
            value: Some(0.67),
            trial: 0,
            k: 1,
            tokens_to_solution: Some(23662),
            seconds_per_token: None,
            budget_turns: None,
            budget_tokens: None,
            detail: serde_json::Value::Null,
            infra_classifier: Some(INFRA_CLASSIFIER.to_string()),
        }
    }

    #[test]
    fn roundtrip_preserves_document() {
        let doc = ScoresDoc::new(
            RunProvenance {
                run_id: "rb-123".into(),
                ts: "2026-07-05T12:00:00Z".into(),
                machine: MachineFingerprint {
                    machine_id: "laptop".into(),
                    total_ram_gb: Some(128),
                    ..Default::default()
                },
                ..Default::default()
            },
            vec![sample_row()],
        );
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scores.json");
        write_scores(&path, &doc).unwrap();
        let back = read_scores(&path).unwrap();
        assert_eq!(back.schema_version, SCORES_SCHEMA_VERSION);
        assert_eq!(back.rows.len(), 1);
        assert_eq!(back.rows[0].axis, "recall");
        assert_eq!(back.rows[0].outcome, Outcome::Pass);
        assert_eq!(back.rows[0].artifact.n_ctx, Some(32768));
        assert_eq!(back.provenance.machine.total_ram_gb, Some(128));
    }

    #[test]
    fn lenient_read_tolerates_unknown_fields() {
        let json = r#"{
            "schema_version": "1.5.0",
            "future_top_level": {"x": 1},
            "provenance": {"run_id": "r", "ts": "t", "machine": {"machine_id": "m"}},
            "rows": []
        }"#;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scores.json");
        std::fs::write(&path, json).unwrap();
        let doc = read_scores(&path).unwrap();
        assert_eq!(doc.schema_version, "1.5.0");
        assert!(doc.extras.contains_key("future_top_level"));
    }

    #[test]
    fn lenient_read_tolerates_nested_unknown_fields() {
        // Ignored, not preserved.
        let json = r#"{
            "schema_version": "1.5.0",
            "provenance": {
                "run_id": "r", "ts": "t", "future_prov_field": true,
                "machine": {"machine_id": "m", "future_hw_field": 9}
            },
            "rows": [{
                "bench": "b", "bench_version": "1", "source": "native",
                "family": "capability", "axis": "case",
                "artifact": {"model": "m", "future_key_part": "x"},
                "outcome": "pass", "trial": 0, "k": 1,
                "future_row_field": [1, 2]
            }]
        }"#;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scores.json");
        std::fs::write(&path, json).unwrap();
        let doc = read_scores(&path).unwrap();
        assert_eq!(doc.rows.len(), 1);
        assert_eq!(doc.rows[0].artifact.model, "m");
    }

    #[test]
    fn outcome_serializes_snake_case() {
        // The encoding is a wire contract.
        assert_eq!(
            serde_json::to_string(&Outcome::InfraFail).unwrap(),
            "\"infra_fail\""
        );
        assert_eq!(
            serde_json::to_string(&ScoreFamily::Capability).unwrap(),
            "\"capability\""
        );
    }

    #[test]
    fn atomic_write_replaces_not_appends() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scores.json");
        let doc1 = ScoresDoc::new(RunProvenance::default(), vec![sample_row()]);
        write_scores(&path, &doc1).unwrap();
        let mut doc2 = doc1.clone();
        doc2.rows.clear();
        write_scores(&path, &doc2).unwrap();
        let back = read_scores(&path).unwrap();
        assert!(back.rows.is_empty(), "second write replaces the first");
        assert!(!path.with_extension("json.tmp").exists(), "no temp litter");
    }



    #[test]
    fn envelope_meta_extracts_model_and_tokens() {
        let stdout = "pulling image...\n{\"result\":\"stop\",\"metrics\":{\"model\":\"m-x\",\"prompt_tokens\":100,\"completion_tokens\":25,\"total_tokens\":125}}";
        let m = envelope_meta(stdout);
        assert_eq!(m.model.as_deref(), Some("m-x"));
        assert_eq!(m.total_tokens, Some(125));
        // Why: #3953.
        let above = envelope_meta(r#"{"result":"stop","metrics":{"prompt_tokens":9970,"completion_tokens":128,"total_tokens":11598}}"#);
        assert_eq!(above.total_tokens, Some(11598));
        let g = envelope_meta("not json at all");
        assert!(g.model.is_none() && g.total_tokens.is_none());
    }

    /// The noise is JSON-shaped, so the first and last `{` lines differ. Why: #2719.
    #[test]
    fn envelope_meta_reads_past_json_shaped_noise_ahead_of_the_envelope() {
        let stdout = "{\"status\":\"Downloading\",\"id\":\"sha256:abc\"}\n\
                      {\"status\":\"Extracting\",\"id\":\"sha256:abc\"}\n\
                      {\"result\":\"stop\",\"final_assistant\":\"ANSWER: DMX-K7RW2MPQ\",\
                        \"metrics\":{\"model\":\"m-x\",\"prompt_tokens\":8,\"completion_tokens\":2,\"total_tokens\":10}}";
        let m = envelope_meta(stdout);
        assert_eq!(m.model.as_deref(), Some("m-x"), "a JSON progress line ahead of the envelope is not the envelope");
        assert_eq!(m.total_tokens, Some(10));
    }

    /// Why: #2719.
    #[test]
    fn parse_envelope_rejects_bare_scalars_and_arrays_but_keeps_an_empty_object() {
        for bare in ["null", "true", "123", "\"a string\"", "[1,2,3]", "[]"] {
            let m = envelope_meta_with_exit(bare, 137);
            assert!(
                m.infra_exit,
                "{bare} is not an envelope — a dead container must not be charged to the model"
            );
            assert_eq!(m.total_tokens, None, "{bare}: promotion never fabricates a token count");
        }
        // The runtime's serialization-failure fallback.
        let empty = envelope_meta_with_exit("{}", 137);
        assert!(!empty.infra_exit, "an empty OBJECT is a recovered envelope, not a dead dispatch");
        assert_eq!(empty.total_tokens, None);
    }

    /// Why: #1210.
    #[test]
    fn envelope_meta_with_exit_promotes_no_envelope_plus_nonzero_exit_to_infra_flag_not_zero_tokens() {
        // The runtime never got far enough to print.
        let m = envelope_meta_with_exit("", 1);
        assert_eq!(m.model, None);
        assert_eq!(m.total_tokens, None, "no measurement was taken — never a fabricated zero");
        assert!(m.infra_exit, "non-zero exit + no envelope sets the classification flag");

        let m = envelope_meta_with_exit("panicked at src/main.rs:42", 137);
        assert_eq!(m.total_tokens, None);
        assert!(m.infra_exit);
    }

    /// Why: #2711.
    #[test]
    fn envelope_meta_with_exit_never_promotes_a_parseable_envelope_that_carries_no_metrics() {
        let stdout = r#"{"result":"stop","final_assistant":"ANSWER: DMX-QBW4MP5J"}"#;
        let m = envelope_meta_with_exit(stdout, 137);
        assert_eq!(m.model, None, "no metrics object, so no model");
        assert_eq!(m.total_tokens, None, "no metrics object, so no token count");
        assert!(
            !m.infra_exit,
            "the envelope PARSED — a well-formed field carried the verdict, so this is not a dead dispatch"
        );
        assert!(!is_infra_failure(true, Some(&m)), "unknown tokens is not positive infra evidence");
        assert!(!is_infra_failure(false, Some(&m)));
    }

    /// Why: #1210.
    #[test]
    fn envelope_meta_with_exit_keeps_real_tokens_when_model_is_missing() {
        let stdout = r#"{"result":"stop","metrics":{"prompt_tokens":30000,"completion_tokens":11200,"total_tokens":41200}}"#;
        let m = envelope_meta_with_exit(stdout, 137);
        assert_eq!(m.model, None, "no model field in this envelope — a real, if incomplete, dialect");
        assert_eq!(m.total_tokens, Some(41200), "real token count must survive a non-zero exit");
        assert!(!m.infra_exit, "positive token evidence means this was never promoted");
    }

    /// Why: #1210.
    #[test]
    fn envelope_meta_with_exit_keeps_recovered_model_when_tokens_are_missing() {
        let stdout = r#"{"result":"stop","metrics":{"model":"m-x"}}"#;
        let m = envelope_meta_with_exit(stdout, 137);
        assert_eq!(m.model.as_deref(), Some("m-x"), "recovered model must survive a non-zero exit");
        assert_eq!(m.total_tokens, None, "no token fields in this envelope — genuinely unknown");
        assert!(!m.infra_exit, "positive model evidence means this was never promoted");
    }

    /// Why: #1210.
    #[test]
    fn envelope_meta_with_exit_never_overrides_a_recovered_envelope() {
        let stdout = "{\"result\":\"stop\",\"metrics\":{\"model\":\"m-x\",\"prompt_tokens\":180,\"completion_tokens\":20,\"total_tokens\":200}}";
        let ok = envelope_meta_with_exit(stdout, 0);
        assert_eq!(ok.total_tokens, Some(200));
        let weird = envelope_meta_with_exit(stdout, 1);
        assert_eq!(weird.total_tokens, Some(200), "a recovered envelope is never overridden by exit status");
    }

    /// Unexplained, so it stays on the capability side. Why: #1210.
    #[test]
    fn envelope_meta_with_exit_leaves_clean_exit_no_envelope_ambiguous() {
        let m = envelope_meta_with_exit("", 0);
        assert_eq!(m.model, None);
        assert_eq!(m.total_tokens, None, "clean exit + no envelope stays the pre-existing unknown case");
        assert!(!m.infra_exit, "a CLEAN exit must never set the classification flag");
    }

    /// Why: #2711.
    #[test]
    fn is_infra_failure_requires_degenerate_and_positive_zero_token_evidence() {
        let degen = true;
        let ran_fine = false;
        let zero = EnvelopeMeta { model: None, total_tokens: Some(0), infra_exit: false, runtime_error: false };
        let served = EnvelopeMeta { model: None, total_tokens: Some(250), infra_exit: false, runtime_error: false };
        let unknown = EnvelopeMeta::default(); // total_tokens: None, infra_exit: false
        let exit_promoted = EnvelopeMeta { model: None, total_tokens: None, infra_exit: true, runtime_error: false };

        assert!(is_infra_failure(degen, Some(&zero)), "degenerate + zero tokens = infra");
        assert!(!is_infra_failure(degen, Some(&served)), "model ran = capability degenerate");
        assert!(!is_infra_failure(degen, Some(&unknown)), "None tokens is NOT infra evidence");
        assert!(!is_infra_failure(degen, None), "missing meta row is NOT infra evidence");
        assert!(!is_infra_failure(ran_fine, Some(&zero)), "non-degenerate never reclassifies");
        assert!(is_infra_failure(degen, Some(&exit_promoted)), "infra_exit flag alone = infra");
        // Not gated: the verdict came from an unparseable stdout. Why: #2711.
        assert!(
            is_infra_failure(ran_fine, Some(&exit_promoted)),
            "a dead container stays infra even when the caller scraped a verdict out of its wreckage"
        );
    }


    #[test]
    fn fingerprint_detect_is_best_effort_never_panics() {
        let fp = MachineFingerprint::detect("test-machine");
        assert_eq!(fp.machine_id, "test-machine");
        // The shell-out fields may be `None`.
        assert!(fp.total_ram_gb.is_some());
    }

    fn hardware(total_ram_gb: u32, physical_cores: u32) -> darkmux_hardware::HardwareSpec {
        darkmux_hardware::HardwareSpec {
            platform: darkmux_hardware::Platform::AppleSilicon,
            arch: "arm64".to_string(),
            total_ram_gb,
            physical_cores,
            performance_cores: None,
            efficiency_cores: None,
            has_unified_memory: true,
        }
    }

    /// Why: #3100.
    #[test]
    fn a_failed_hardware_count_is_absent_not_zero() {
        let failed = MachineFingerprint::from_probes("m", hardware(0, 0), None, None, None);
        assert_eq!(failed.total_ram_gb, None);
        assert_eq!(failed.physical_cores, None);

        let smallest = MachineFingerprint::from_probes("m", hardware(1, 1), None, None, None);
        assert_eq!(smallest.total_ram_gb, Some(1));
        assert_eq!(smallest.physical_cores, Some(1));

        let real = MachineFingerprint::from_probes("m", hardware(128, 18), None, None, None);
        assert_eq!(real.total_ram_gb, Some(128));
        assert_eq!(real.physical_cores, Some(18));
    }

    /// Why: #3035.
    #[test]
    fn an_enum_value_from_a_newer_darkmux_reads_as_unknown() {
        fn read<T: serde::de::DeserializeOwned>() -> T {
            serde_json::from_str("\"from_the_future\"").unwrap()
        }
        assert_eq!(read::<Outcome>(), Outcome::Unknown);
        assert_eq!(read::<ScoreFamily>(), ScoreFamily::Unknown);
    }
}
