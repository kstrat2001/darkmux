//! Tensorfold, the first engine darkmux starts servers for: one model per server process: #3448.
//! Only verified releases, every read-only call bounded; arity comes from `serve --help`.

use crate::gestalt_host::lms_host::{run_bounded, StdoutMode};
use anyhow::{bail, Context, Result};
use darkmux_gestalt::Deadline;
use std::collections::BTreeMap;
use std::process::Command;
use std::time::Duration;

/// The bound the ledger gives each `lms` metadata call.
pub const PROBE_BOUND: Duration = Duration::from_secs(5);

pub const VERIFIED_RELEASES: &str = "1.2.x";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Version {
    pub fn is_verified(self) -> bool {
        self.major == 1 && self.minor == 2
    }
}

pub fn parse_version(text: &str) -> Result<Version> {
    let line = text.lines().next().unwrap_or_default().trim();
    let raw = line.rsplit(' ').next().unwrap_or_default();
    let mut parts = raw.split('.').map(str::parse::<u32>);
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(Ok(major)), Some(Ok(minor)), Some(Ok(patch)), None) => Ok(Version { major, minor, patch }),
        _ => bail!("`--version` printed {line:?}, not `tensorfold-native <major>.<minor>.<patch>`"),
    }
}

/// `None` arity: the usage does not say, so a following token may or may not be its value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeFlag {
    pub values: Option<Vec<String>>,
    pub takes_value: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServeFlags(BTreeMap<String, ServeFlag>);

enum Pending<'a> {
    Required(&'a str, &'a ServeFlag),
    Optional,
    /// A token after a switch would be a positional.
    Switch(&'a str),
}

impl ServeFlags {
    pub fn knows(&self, flag: &str) -> bool {
        self.0.contains_key(flag)
    }

    /// A flag the usage leaves out keeps what `capabilities --json` said.
    pub fn with_usage(mut self, usage: &str) -> Self {
        for (flag, takes_value) in usage_arity(usage) {
            if let Some(spec) = self.0.get_mut(&flag) {
                spec.takes_value = Some(takes_value || spec.values.is_some());
            }
        }
        self
    }

    /// A token with no flag before it would be read as the model. Never echoes a value (it may be a secret).
    pub fn check(&self, args: &[String]) -> std::result::Result<(), String> {
        let mut pending: Option<Pending<'_>> = None;
        for arg in args {
            pending = match arg.strip_prefix("--") {
                None => {
                    value_after(pending.take(), arg)?;
                    None
                }
                Some(stripped) => {
                    if let Some(Pending::Required(flag, _)) = pending {
                        return Err(missing_value(flag));
                    }
                    self.flag(stripped)?
                }
            };
        }
        match pending {
            Some(Pending::Required(flag, _)) => Err(missing_value(flag)),
            _ => Ok(()),
        }
    }

    fn flag(&self, stripped: &str) -> std::result::Result<Option<Pending<'_>>, String> {
        let (flag, inline) = match stripped.split_once('=') {
            Some((f, v)) => (format!("--{f}"), Some(v)),
            None => (format!("--{stripped}"), None),
        };
        let Some((name, spec)) = self.0.get_key_value(&flag) else {
            return Err(format!("`{flag}` is not a flag `tensorfold-native serve` accepts"));
        };
        Ok(match (spec.takes_value.or(spec.values.as_ref().map(|_| true)), inline) {
            (Some(false), Some(_)) => return Err(format!("`{name}` takes no value")),
            (Some(false), None) => Some(Pending::Switch(name)),
            (_, Some(v)) => {
                spec.values.as_deref().map_or(Ok(()), |allowed| one_of(name, allowed, v))?;
                None
            }
            (Some(true), None) => Some(Pending::Required(name, spec)),
            (None, None) => Some(Pending::Optional),
        })
    }
}

fn value_after(pending: Option<Pending<'_>>, arg: &str) -> std::result::Result<(), String> {
    match pending {
        Some(Pending::Required(flag, spec)) => spec.values.as_deref().map_or(Ok(()), |v| one_of(flag, v, arg)),
        Some(Pending::Optional) => Ok(()),
        Some(Pending::Switch(flag)) => Err(format!("`{flag}` takes no value, and a token follows it")),
        None => Err("a value with no flag before it; remove it".to_string()),
    }
}

fn missing_value(flag: &str) -> String {
    format!("`{flag}` takes a value, and none follows it")
}

/// A bracket or `|` ends a group: `[--port PORT]` takes a value, `[--a | --b]` does not.
fn usage_arity(usage: &str) -> Vec<(String, bool)> {
    let spaced = usage.replace('[', " [ ").replace(']', " ] ").replace('|', " | ");
    let tokens: Vec<&str> = spaced.split_whitespace().collect();
    tokens
        .iter()
        .enumerate()
        .filter(|(_, t)| t.starts_with("--"))
        .map(|(i, t)| {
            let next = tokens.get(i + 1);
            (t.to_string(), next.is_some_and(|n| !n.starts_with('-') && !["[", "]", "|"].contains(n)))
        })
        .collect()
}

/// Never names the value, which may be a secret.
fn one_of(flag: &str, allowed: &[String], value: &str) -> std::result::Result<(), String> {
    if allowed.iter().any(|a| a == value) {
        Ok(())
    } else {
        Err(format!("`{flag}` takes one of {}", allowed.join(", ")))
    }
}

/// Refuses a `schema` other than 1 rather than misread it.
pub fn parse_capabilities(json: &str) -> Result<ServeFlags> {
    let doc: serde_json::Value = serde_json::from_str(json).context("`capabilities --json` is not JSON")?;
    expect_schema(&doc, "capabilities --json")?;
    let flags = doc
        .pointer("/serve/flags")
        .and_then(|f| f.as_object())
        .context("`capabilities --json` has no `serve.flags` object")?;
    let parsed = flags
        .iter()
        .map(|(flag, spec)| {
            let values = spec.get("values").and_then(|v| v.as_array()).map(|vs| {
                vs.iter().filter_map(|v| v.as_str().map(str::to_string)).collect::<Vec<_>>()
            });
            (flag.clone(), ServeFlag { values, takes_value: None })
        })
        .collect();
    Ok(ServeFlags(parsed))
}

/// A Hugging Face repo id, what a profile model's `id` names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineModel {
    pub repo: String,
    pub family: Option<String>,
}

pub fn parse_models(json: &str) -> Result<Vec<EngineModel>> {
    let doc: serde_json::Value = serde_json::from_str(json).context("`models --json` is not JSON")?;
    expect_schema(&doc, "models --json")?;
    let rows = doc.get("models").and_then(|m| m.as_array()).context("`models --json` has no `models` list")?;
    rows.iter()
        .map(|row| {
            let repo = row.get("repo").and_then(|r| r.as_str()).context("a `models --json` row has no `repo`")?;
            let family = row.get("family").and_then(|f| f.as_str()).map(str::to_string);
            Ok(EngineModel { repo: repo.to_string(), family })
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelInfo {
    pub weights_bytes: u64,
    /// Weights plus the runtime margin, before any KV cache; not what a start commits.
    pub memory_floor_bytes: u64,
}

/// The two forms 1.2.4 prints.
pub fn parse_info(text: &str) -> Result<ModelInfo> {
    let line = |key: &str| text.lines().map(str::trim).find_map(|l| l.strip_prefix(key)).map(str::trim);
    let weights = line("weights:").context("`info` printed no `weights:` line")?;
    let weights_bytes = weights
        .split_once('(')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|n| n.parse::<u64>().ok())
        .with_context(|| format!("`info`'s weights line {weights:?} names no byte count"))?;
    let floor = line("memory floor:").context("`info` printed no `memory floor:` line")?;
    let gib = floor
        .split_whitespace()
        .next()
        .and_then(|n| n.parse::<f64>().ok())
        .filter(|g| g.is_finite() && *g >= 0.0)
        .with_context(|| format!("`info`'s memory floor line {floor:?} names no GiB figure"))?;
    let memory_floor_bytes = (gib * 1024.0 * 1024.0 * 1024.0).round() as u64;
    Ok(ModelInfo { weights_bytes, memory_floor_bytes })
}

/// The one model a start was measured on; every figure below scales from it, measured at ready
/// (darkmux #3538) and standing in for an estimate Metal lacks (ashhart/TensorFold#2761).
pub const MEASURED_WEIGHTS_BYTES: u64 = 16_081_519_429;

/// 25.8 GB (8k, no drafter) rounded up: #3538.
pub const MEASURED_BASE_BYTES: u64 = 26_000_000_000;

/// The steepest measured slope, 64k to 262k with a drafter: #3538.
pub const KV_BYTES_PER_CONTEXT_TOKEN: u64 = 166_000;

/// With and without a drafter at 8k and 64k: #3538.
pub const DRAFTER_BYTES: u64 = 1_800_000_000;

/// Never less than a start commits: each figure at its largest, a smaller model's overhead kept whole,
/// and never under the engine's floor: #3538, #3541.
pub fn conservative_commitment(info: ModelInfo, n_ctx: u32, drafter: bool) -> u64 {
    let overhead = (MEASURED_BASE_BYTES - MEASURED_WEIGHTS_BYTES)
        .saturating_add(KV_BYTES_PER_CONTEXT_TOKEN.saturating_mul(u64::from(n_ctx)))
        .saturating_add(if drafter { DRAFTER_BYTES } else { 0 });
    let scaled = if info.weights_bytes > MEASURED_WEIGHTS_BYTES {
        (u128::from(overhead) * u128::from(info.weights_bytes) / u128::from(MEASURED_WEIGHTS_BYTES)).min(u128::from(u64::MAX)) as u64
    } else {
        overhead
    };
    info.weights_bytes.saturating_add(scaled).max(info.memory_floor_bytes)
}

/// `--drafter VALUE` or `--drafter=VALUE`.
pub fn has_drafter(engine_args: &[String]) -> bool {
    engine_args.iter().enumerate().any(|(i, arg)| {
        arg.starts_with("--drafter=") || (arg == "--drafter" && engine_args.get(i + 1).is_some_and(|v| !v.starts_with("--")))
    })
}

/// As `serve` resolves it in this process's environment; `None` when that is not plain.
pub fn model_folder(id: &str) -> Option<std::path::PathBuf> {
    use super::model_folder::{huggingface_folder, huggingface_hub};
    huggingface_folder(id, huggingface_hub(|k| std::env::var_os(k), dirs::home_dir()).as_deref())
}

fn expect_schema(doc: &serde_json::Value, what: &str) -> Result<()> {
    match doc.get("schema").and_then(|s| s.as_u64()) {
        Some(1) => Ok(()),
        other => bail!("`{what}` reports schema {other:?}; this darkmux reads schema 1"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tensorfold {
    bin: String,
}

impl Tensorfold {
    pub fn installed() -> Self {
        Self::at(darkmux_types::config_access::tensorfold_bin())
    }

    pub fn at(bin: impl Into<String>) -> Self {
        Self { bin: bin.into() }
    }

    pub fn bin(&self) -> &str {
        &self.bin
    }

    /// A configured path under a home directory must not leave the machine.
    pub fn label(&self) -> &str {
        self.bin.rsplit('/').next().unwrap_or(&self.bin)
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        let shown = format!("`{} {}`", self.label(), args.join(" "));
        let run = run_bounded(cmd, "tensorfold probe", Deadline(PROBE_BOUND), StdoutMode::Capture)
            .map_err(|e| anyhow::anyhow!("{shown} failed: {}", e.to_string().replace(&self.bin, self.label())))?;
        if !run.status.success() {
            // First stderr line only: doctor's row reaches a remote viewer, and redaction does not know this path.
            let first = run.stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or_default();
            let first: String = first.replace(&self.bin, self.label()).chars().take(160).collect();
            bail!("{shown} exited with {}: {first}", run.status);
        }
        Ok(run.stdout)
    }

    pub fn version(&self) -> Result<Version> {
        parse_version(&self.run(&["--version"])?)
    }

    pub fn verified_version(&self) -> Result<Version> {
        let v = self.version()?;
        if !v.is_verified() {
            bail!(
                "Tensorfold {v} is installed; this darkmux supports Tensorfold {VERIFIED_RELEASES}, the releases it was \
                 verified against. Install a {VERIFIED_RELEASES} release, or a darkmux that supports {v}"
            );
        }
        Ok(v)
    }

    /// Unreadable usage leaves arity unknown; the server refuses a missing value itself.
    pub fn serve_flags(&self) -> Result<ServeFlags> {
        let flags = parse_capabilities(&self.run(&["capabilities", "--json"])?)?;
        Ok(match self.run(&["serve", "--help"]) {
            Ok(usage) => flags.with_usage(&usage),
            Err(_) => flags,
        })
    }

    pub fn models(&self) -> Result<Vec<EngineModel>> {
        parse_models(&self.run(&["models", "--json"])?)
    }

    pub fn info(&self, model: &str) -> Result<ModelInfo> {
        parse_info(&self.run(&["info", model])?)
    }
}

/// Each answer apart, so one failed probe hides no other; doctor and a listing read the same facts.
#[derive(Debug, Clone)]
pub struct TensorfoldProbe {
    pub version: Result<Version, String>,
    pub flags: Result<ServeFlags, String>,
    pub models: Result<Vec<String>, String>,
}

impl TensorfoldProbe {
    pub fn probe(tf: &Tensorfold) -> Self {
        let msg = |e: anyhow::Error| format!("{e:#}");
        // A caller's cap (a listing's bound) holds on each probe's thread too: #3466.
        let cap = crate::gestalt_host::lms_host::deadline_cap();
        std::thread::scope(|s| {
            let version = s.spawn(|| crate::gestalt_host::lms_host::with_deadline_cap(cap, || tf.version().map_err(msg)));
            let flags = s.spawn(|| crate::gestalt_host::lms_host::with_deadline_cap(cap, || tf.serve_flags().map_err(msg)));
            let models = s.spawn(|| {
                crate::gestalt_host::lms_host::with_deadline_cap(cap, || {
                    tf.models().map(|ms| ms.into_iter().map(|m| m.repo).collect()).map_err(msg)
                })
            });
            let gone = |what: &str| format!("the `{what}` probe panicked");
            TensorfoldProbe {
                version: version.join().unwrap_or_else(|_| Err(gone("--version"))),
                flags: flags.join().unwrap_or_else(|_| Err(gone("capabilities --json"))),
                models: models.join().unwrap_or_else(|_| Err(gone("models --json"))),
            }
        })
    }

    pub fn has_model(&self, model: &darkmux_types::ProfileModel) -> std::result::Result<bool, String> {
        match &self.models {
            Ok(have) => Ok(have.iter().any(|r| r == &model.id)),
            Err(e) => Err(format!("could not list its models: {e}")),
        }
    }

    pub fn args_problem(&self, model: &darkmux_types::ProfileModel) -> std::result::Result<Option<String>, String> {
        if model.engine_args.is_empty() {
            return Ok(None);
        }
        match &self.flags {
            Ok(flags) => Ok(flags.check(&model.engine_args).err()),
            Err(e) => Err(format!("could not read its serve flags: {e}")),
        }
    }
}

impl Tensorfold {
    /// `engine_args` first and darkmux's flags after, so darkmux's win where the engine takes the last
    /// of a repeated flag. Only `ProfileModel::engine_args_problem`'s entries are refused before this.
    pub fn serve_argv(&self, port: u16, model: &darkmux_types::ProfileModel) -> Result<(Vec<String>, String)> {
        let n_ctx = model.require_n_ctx()?;
        let served_name = crate::ownership::namespaced_identifier(model);
        let mut argv = vec![self.bin.clone(), "serve".to_string(), model.id.clone()];
        argv.extend(model.engine_args.iter().cloned());
        for (flag, value) in [
            ("--host", "127.0.0.1".to_string()),
            ("--port", port.to_string()),
            ("--context", n_ctx.to_string()),
            ("--name", served_name.clone()),
            // A dispatch container dials `host.docker.internal`, and Tensorfold answers 403 to a Host it does not allow.
            ("--allowed-host", "host.docker.internal".to_string()),
        ] {
            argv.push(flag.to_string());
            argv.push(value);
        }
        argv.push("--no-update-check".to_string());
        Ok((argv, served_name))
    }

    pub fn serve_spec(
        &self,
        endpoint: &str,
        port: u16,
        model: &darkmux_types::ProfileModel,
        version: Version,
    ) -> Result<super::server::ServerSpec> {
        let n_ctx = model.require_n_ctx()?;
        let (argv, served_name) = self.serve_argv(port, model)?;
        Ok(super::server::ServerSpec {
            endpoint: endpoint.to_string(),
            engine: "tensorfold".to_string(),
            model: model.id.clone(),
            n_ctx,
            port,
            served_name,
            argv,
            engine_version: format!("tensorfold-native {version}"),
            model_dir: model_folder(&model.id),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From 1.2.4 on this machine, cut to a few flags.
    const CAPABILITIES: &str = r#"{"schema":1,"engine":"zig","version":"1.2.4","families":{"qwen3_5":["mlx-q4g64"]},
        "serve":{"flags":{"--host":{},"--port":{},"--name":{},"--context":{},"--drafter":{},"--keep-warm":{},
        "--idle-unload":{},"--kv-cache":{"values":["bf16","fp8"]},"--drafter-bits":{"values":["0","4"]}}}}"#;

    /// From 1.2.4 on this machine.
    const MODELS: &str = r#"{"schema":1,"models":[
        {"repo":"TensorFold/Qwen3.8-27B-MLX-4bit","family":"Qwen3.5-2B or Qwen3.8-27B","model_type":"qwen3_5"},
        {"repo":"mlx-community/Qwen3.6-35B-A3B-4bit","family":"Qwen3.5-MoE (Ornith-1.5-122B)","model_type":"qwen3_5_moe"}]}"#;

    /// From 1.2.4 on this machine.
    const INFO: &str = "family: Qwen3.5-2B or Qwen3.8-27B (qwen3_5)\nformat: 4-bit, group 64\n\
        weights: 14.98 GiB (16081519429 bytes)\nmemory floor: 16.98 GiB (weights plus a 2.00 GiB runtime margin)\n";

    /// Why: #3541. The 262k start once priced at its 18.2 GB floor committed 67.3 GB.
    #[test]
    fn a_start_is_priced_at_or_above_every_measured_footprint() {
        let info = parse_info(INFO).unwrap();
        let gb = |b: u64| b as f64 / 1e9;
        for (n_ctx, drafter, measured_gb) in
            [(8_192, true, 27.6), (8_192, false, 25.8), (65_536, true, 34.6), (65_536, false, 32.9), (262_144, true, 67.3)]
        {
            let priced = gb(conservative_commitment(info, n_ctx, drafter));
            assert!(priced >= measured_gb, "context {n_ctx}, drafter {drafter}: priced {priced:.1} GB under the measured {measured_gb} GB");
            assert!(priced <= measured_gb + 6.0, "context {n_ctx}, drafter {drafter}: priced {priced:.1} GB, far over the measured {measured_gb} GB");
        }
        let long = gb(conservative_commitment(info, 262_144, true));
        assert!((67.3..72.0).contains(&long), "a 262k start with a drafter is priced around 67 GB, not its 18.2 GB floor: {long:.1}");
    }

    /// Why: #3541.
    #[test]
    fn an_unmeasured_model_is_priced_no_lower_than_the_measured_overhead() {
        let measured = parse_info(INFO).unwrap();
        let overhead = |info: ModelInfo, n_ctx| conservative_commitment(info, n_ctx, false) - info.weights_bytes;
        let small = ModelInfo { weights_bytes: 2_000_000_000, memory_floor_bytes: 4_147_483_648 };
        assert_eq!(overhead(small, 65_536), overhead(measured, 65_536), "a smaller model keeps the whole overhead");
        let double = ModelInfo { weights_bytes: measured.weights_bytes * 2, memory_floor_bytes: measured.memory_floor_bytes * 2 };
        assert_eq!(overhead(double, 65_536), overhead(measured, 65_536) * 2, "a model twice the size, twice the overhead");
        let floor_above = ModelInfo { weights_bytes: 1_000_000_000, memory_floor_bytes: 500_000_000_000 };
        assert_eq!(conservative_commitment(floor_above, 8_192, false), 500_000_000_000, "the engine's floor is never undercut");
        assert!(conservative_commitment(measured, 8_192, true) > conservative_commitment(measured, 8_192, false), "a drafter adds");
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(has_drafter(&args(&["--slide", "--drafter", "z-lab/d"])) && has_drafter(&args(&["--drafter=z-lab/d"])));
        assert!(!has_drafter(&args(&["--drafter-bits", "4"])) && !has_drafter(&args(&["--drafter", "--slide"])) && !has_drafter(&[]));
    }

    #[test]
    fn the_version_line_parses_and_only_1_2_is_verified() {
        let v = parse_version("tensorfold-native 1.2.4\n").unwrap();
        assert_eq!(v, Version { major: 1, minor: 2, patch: 4 });
        assert!(v.is_verified());
        for other in ["tensorfold-native 1.3.0", "tensorfold-native 1.1.9", "tensorfold-native 2.2.0"] {
            assert!(!parse_version(other).unwrap().is_verified(), "{other}");
        }
        for bad in ["", "tensorfold-native", "tensorfold-native 1.2", "tensorfold-native 1.2.x", "tensorfold-native 1.2.4.1"] {
            let err = parse_version(bad).unwrap_err().to_string();
            assert!(err.contains("--version"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn serve_flags_are_read_with_their_value_lists() {
        let flags = parse_capabilities(CAPABILITIES).unwrap();
        assert!(flags.knows("--drafter") && flags.knows("--kv-cache") && !flags.knows("--nope"));
        let other_schema = CAPABILITIES.replacen(r#""schema":1"#, r#""schema":2"#, 1);
        assert!(parse_capabilities(&other_schema).unwrap_err().to_string().contains("schema"));
        assert!(parse_capabilities(r#"{"schema":1}"#).unwrap_err().to_string().contains("serve.flags"));
    }

    #[test]
    fn engine_args_are_checked_against_the_engines_own_flags() {
        let flags = parse_capabilities(CAPABILITIES).unwrap();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(flags.check(&args(&["--drafter", "z/d", "--keep-warm", "30", "--kv-cache", "fp8"])), Ok(()));
        assert_eq!(flags.check(&args(&["--kv-cache=bf16", "--drafter-bits", "4"])), Ok(()));
        let unknown = flags.check(&args(&["--drafter", "z/d", "--turbo"])).unwrap_err();
        assert!(unknown.contains("--turbo"), "{unknown}");
        let bad_value = flags.check(&args(&["--kv-cache", "s3cret"])).unwrap_err();
        assert!(bad_value.contains("--kv-cache") && bad_value.contains("bf16, fp8") && !bad_value.contains("s3cret"), "{bad_value}");
        let bad_inline = flags.check(&args(&["--drafter-bits=8"])).unwrap_err();
        assert!(bad_inline.contains("--drafter-bits") && bad_inline.contains("0, 4"), "{bad_inline}");
        assert_eq!(flags.check(&args(&["--drafter", "fp8"])), Ok(()), "a free-form flag takes any value");
    }

    #[test]
    fn models_are_the_repos_the_engine_lists() {
        let models = parse_models(MODELS).unwrap();
        let repos: Vec<&str> = models.iter().map(|m| m.repo.as_str()).collect();
        assert_eq!(repos, ["TensorFold/Qwen3.8-27B-MLX-4bit", "mlx-community/Qwen3.6-35B-A3B-4bit"]);
        assert!(parse_models(r#"{"schema":1,"models":[{"family":"x"}]}"#).unwrap_err().to_string().contains("repo"));
        assert!(parse_models(r#"{"models":[]}"#).unwrap_err().to_string().contains("schema"));
    }

    #[test]
    fn info_reads_the_weights_and_the_memory_floor() {
        let info = parse_info(INFO).unwrap();
        assert_eq!(info.weights_bytes, 16_081_519_429);
        assert_eq!(info.memory_floor_bytes, (16.98_f64 * 1024.0 * 1024.0 * 1024.0).round() as u64);
        assert!(parse_info("weights: 14.98 GiB\nmemory floor: 16.98 GiB\n").unwrap_err().to_string().contains("byte count"));
        assert!(parse_info("weights: 1 GiB (5 bytes)\n").unwrap_err().to_string().contains("memory floor"));
    }

    /// Tensorfold answers 403 to a Host it does not allow (measured on 1.2.4).
    #[test]
    fn the_serve_command_puts_darkmuxs_flags_after_the_models_engine_args() {
        let model: darkmux_types::ProfileModel = serde_json::from_value(serde_json::json!({
            "id": "TensorFold/Qwen3.8-27B-MLX-4bit", "n_ctx": 262144, "engine_args": ["--drafter", "z/d"]
        }))
        .unwrap();
        let v = Version { major: 1, minor: 2, patch: 4 };
        let spec = Tensorfold::at("/opt/tf/tensorfold-native").serve_spec("tf", 8091, &model, v).unwrap();
        assert_eq!(
            spec.argv,
            [
                "/opt/tf/tensorfold-native", "serve", "TensorFold/Qwen3.8-27B-MLX-4bit", "--drafter", "z/d", "--host",
                "127.0.0.1", "--port", "8091", "--context", "262144", "--name", "darkmux:TensorFold/Qwen3.8-27B-MLX-4bit",
                "--allowed-host", "host.docker.internal", "--no-update-check",
            ]
        );
        assert_eq!(spec.served_name, "darkmux:TensorFold/Qwen3.8-27B-MLX-4bit");
        assert_eq!((spec.port, spec.n_ctx, spec.engine_version.as_str()), (8091, 262_144, "tensorfold-native 1.2.4"));
        let no_ctx: darkmux_types::ProfileModel = serde_json::from_value(serde_json::json!({"id": "m"})).unwrap();
        assert!(Tensorfold::at("t").serve_spec("tf", 8091, &no_ctx, v).is_err(), "n_ctx is the server's --context");
    }

    #[test]
    fn a_missing_binary_is_an_error_naming_only_its_file_name() {
        let tf = Tensorfold::at("/nonexistent/home/someone/tensorfold-native");
        let err = format!("{:#}", tf.version().unwrap_err());
        assert!(err.contains("tensorfold-native --version") && !err.contains("/home/someone"), "{err}");
        assert_eq!(tf.label(), "tensorfold-native");
    }

    #[test]
    fn an_unverified_release_is_refused_naming_both_versions() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tensorfold-native");
        std::fs::write(&fake, "#!/bin/sh\necho 'tensorfold-native 1.3.0'\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let tf = Tensorfold::at(fake.to_string_lossy().into_owned());
        assert_eq!(tf.version().unwrap(), Version { major: 1, minor: 3, patch: 0 });
        let err = tf.verified_version().unwrap_err().to_string();
        assert!(err.contains("1.3.0") && err.contains(VERIFIED_RELEASES), "{err}");
    }

    /// From 1.2.5 on this machine, cut to the flags of [`CAPABILITIES`].
    const USAGE: &str = "usage: tensorfold serve [-h] [--host HOST] [--port PORT] [--name NAME] [--context CONTEXT] \
        [--drafter DRAFTER] [--drafter-bits {0,4}] [--keep-warm SECONDS] [--idle-unload SECONDS] [--slide] model";

    fn flags_of_fake(dir: &std::path::Path) -> ServeFlags {
        let fake = dir.join("tensorfold-native");
        std::fs::write(
            &fake,
            format!(
                "#!/bin/sh\ncase \"$1 $2\" in\n  'capabilities --json') echo '{}' ;;\n  'serve --help') echo '{USAGE}' ;;\n  *) exit 9 ;;\nesac\n",
                CAPABILITIES.replace('\n', " ").replace(r#""--keep-warm":{},"#, r#""--keep-warm":{},"--slide":{},"#)
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        // A fresh script's first exec can take seconds on a loaded Mac; run it once first: #2976.
        let _ = std::process::Command::new(&fake).arg("x").output();
        Tensorfold::at(fake.to_string_lossy().into_owned()).serve_flags().unwrap()
    }

    #[test]
    fn engine_args_are_checked_for_arity_from_the_engines_own_usage() {
        let dir = tempfile::tempdir().unwrap();
        let flags = flags_of_fake(dir.path());
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(flags.check(&args(&["--keep-warm", "30", "--slide", "--drafter=z/d"])), Ok(()));
        for (bad, says) in [
            (&["--keep-warm"][..], "takes a value"),
            (&["--keep-warm", "--slide"][..], "takes a value"),
            (&["--slide", "other/model"][..], "takes no value"),
            (&["--slide=1"][..], "takes no value"),
            (&["other/model"][..], "no flag before it"),
        ] {
            let why = flags.check(&args(bad)).expect_err(&format!("{bad:?} refused"));
            assert!(why.contains(says), "{bad:?}: {why}");
            assert!(!why.contains("other/model"), "a refusal never repeats a value: {why}");
        }
    }
}
