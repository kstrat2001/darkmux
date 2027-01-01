use crate::gestalt_host::lms_host::{run_bounded, StdoutMode, DEFAULT_LIST_BOUND};
use crate::gestalt_host::resolved_load_deadline;
use anyhow::{Result, bail};
use darkmux_gestalt::Deadline;
use crate::engine::{ModelMeta, ModelProvenance};
use darkmux_types::LoadedModel;
use std::process::Command;

// Every `lms` call here goes through the bounded `run_bounded`: lists at `DEFAULT_LIST_BOUND`,
// loads and unloads at `resolved_load_deadline()`. Why: #1595, #1276.

// Shared with the gestalt host adapter: #1274.
pub(crate) fn lms_bin() -> String {
    // Why: #661.
    darkmux_types::config_access::lms_bin()
}

/// "Nothing is loaded" (`Ok(vec![])`) and "could not tell" (`Err`) are distinct, and why it is
/// fixed here, narrowly: #2774. Which text shapes are definite: [`interpret_text_ps`].
pub fn list_loaded() -> Result<Vec<LoadedModel>> {
    let mut cmd = Command::new(lms_bin());
    cmd.args(["ps", "--json"]);
    let out = run_bounded(cmd, "ps", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture)
        .map_err(|e| anyhow::anyhow!("running `lms ps --json`: {e}"))?;
    if out.status.success() {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&out.stdout) {
            if let Some(arr) = parsed.as_array() {
                return Ok(arr.iter().map(model_from_json).collect());
            }
        }
    }
    // Bounded like the primary: a wedged `lms` hangs the fallback as readily.
    let mut cmd = Command::new(lms_bin());
    cmd.args(["ps"]);
    let text_out = run_bounded(cmd, "ps", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture)
        .map_err(|e| anyhow::anyhow!("running `lms ps`: {e}"))?;
    if !text_out.status.success() {
        // Composed here: `exit_detail` leaves a dangling colon on empty stderr: #2774.
        let how = match text_out.status.code() {
            Some(code) => format!("exited with status {code}"),
            None => "was killed by a signal".to_string(),
        };
        let stderr = text_out.stderr.trim();
        let detail = if stderr.is_empty() {
            String::new()
        } else {
            format!(" ({stderr})")
        };
        bail!(
            "`lms ps --json` did not return a JSON array and `lms ps` {how}{detail} — cannot \
             tell whether any models are loaded, which is NOT the same as none being loaded. \
             Check that `{}` is a working LMStudio CLI and that LMStudio is running.",
            lms_bin(),
        );
    }
    interpret_text_ps(&text_out.stdout).ok_or_else(|| {
        anyhow::anyhow!(
            "`lms ps --json` did not return a JSON array and the output of `lms ps` was not \
             recognizable as a model listing — cannot tell whether any models are loaded, which \
             is NOT the same as none being loaded. First line was: {:?}. Check that `{}` is a \
             working LMStudio CLI.",
            text_out.stdout.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim(),
            lms_bin(),
        )
    })
}

/// `None` when the output is not a definite answer; which shapes are a definite empty: #2774.
fn interpret_text_ps(stdout: &str) -> Option<Vec<LoadedModel>> {
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    let header_at = lines.iter().position(|l| is_ps_header(l));
    let body: &[&str] = match header_at {
        Some(idx) => &lines[idx + 1..],
        None => &lines[..],
    };
    let non_empty: Vec<&str> = body.iter().copied().filter(|l| !l.is_empty()).collect();
    if non_empty.is_empty() {
        return if header_at.is_some() || stdout.trim().is_empty() {
            Some(Vec::new())
        } else {
            None
        };
    }
    if non_empty.iter().all(|l| l.to_ascii_lowercase().contains("no models")) {
        return Some(Vec::new());
    }

    let mut rows = Vec::new();
    for line in non_empty {
        let cols: Vec<&str> = line
            .split("  ")
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .collect();
        if cols.len() < 5 {
            return None;
        }
        let context = cols[4].parse::<u64>().unwrap_or(0);
        rows.push(LoadedModel {
            identifier: cols[0].to_string(),
            model: if cols.len() > 1 { cols[1].to_string() } else { cols[0].to_string() },
            status: cols.get(2).copied().unwrap_or("").to_string(),
            size: cols.get(3).copied().unwrap_or("").to_string(),
            context,
            queued: None,
        });
    }
    Some(rows)
}

fn model_from_json(v: &serde_json::Value) -> LoadedModel {
    let identifier = v
        .get("identifier")
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let model = v
        .get("modelKey")
        .or_else(|| v.get("model"))
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let status = v
        .get("status")
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    // `sizeBytes` formatted as decimal GB, LM Studio's text convention, so every parser sees one shape.
    let size = v
        .get("size")
        .and_then(|x| x.as_str())
        .map(str::to_string)
        .or_else(|| {
            v.get("sizeBytes")
                .and_then(|x| x.as_u64())
                .map(|b| format!("{:.2} GB", b as f64 / 1_000_000_000.0))
        })
        .unwrap_or_default();
    let context = v
        .get("contextLength")
        .or_else(|| v.get("context"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    // Absent stays `None`: an older `lms` without a queue has not reported zero: #2917.
    let queued = v.get("queued").and_then(|x| x.as_u64());
    LoadedModel {
        identifier,
        model,
        status,
        size,
        context,
        queued,
    }
}

/// Why case-insensitive and word-matched (a lowercase header read as a phantom resident): #2774.
fn is_ps_header(trimmed: &str) -> bool {
    trimmed
        .split_whitespace()
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case("IDENTIFIER"))
}

/// A failed listing is an error, not an empty catalog: #3143.
pub fn list_available() -> Result<Vec<ModelMeta>> {
    Ok(ls_json()?.iter().filter_map(meta_from_json).collect())
}

fn ls_json() -> Result<Vec<serde_json::Value>> {
    let mut cmd = Command::new(lms_bin());
    cmd.args(["ls", "--json"]);
    let out = run_bounded(cmd, "ls", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture)
        .map_err(|e| anyhow::anyhow!("running `lms ls --json`: {e}"))?;
    // Why: #3143.
    if !out.status.success() {
        let how = match out.status.code() {
            Some(code) => format!("exited with status {code}"),
            None => "was killed by a signal".to_string(),
        };
        let stderr = out.stderr.trim();
        let detail = if stderr.is_empty() { String::new() } else { format!(" ({stderr})") };
        bail!("`lms ls --json` {how}{detail}");
    }
    serde_json::from_str::<serde_json::Value>(&out.stdout)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .ok_or_else(|| anyhow::anyhow!("`lms ls --json` printed something that is not a JSON list"))
}

/// Where a model's weights are and what runs it, for `darkmux lab submit`: #3401.
pub fn provenance(model_key: &str) -> Result<Option<ModelProvenance>> {
    let rows = ls_json()?;
    // Why: #3401.
    let variants = variants_if_needed(&rows, model_key, variants_json);
    let models_root = dirs::home_dir().map(|h| h.join(".lmstudio").join("models"));
    let runtimes = {
        let mut cmd = Command::new(lms_bin());
        cmd.args(["runtime", "ls"]);
        run_bounded(cmd, "runtime ls", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture)
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
            .unwrap_or_default()
    };
    let backends = dirs::home_dir().map(|h| h.join(".lmstudio").join("extensions").join("backends"));
    Ok(provenance_from(&rows, &variants, model_key, models_root.as_deref(), &runtimes, backends.as_deref()))
}

pub(crate) fn provenance_from(
    rows: &[serde_json::Value],
    variants: &[serde_json::Value],
    model_key: &str,
    models_root: Option<&std::path::Path>,
    runtimes: &str,
    backends_dir: Option<&std::path::Path>,
) -> Option<ModelProvenance> {
    let (listed, variant) = describing_rows(rows, variants, model_key)?;
    let row = variant.unwrap_or(listed);
    let format = row.get("format").and_then(|v| v.as_str()).unwrap_or_default();
    let backend = if format.to_ascii_lowercase().contains("safetensors") || format.to_ascii_lowercase().contains("mlx") {
        Some("MLX")
    } else if format.to_ascii_lowercase().contains("gguf") {
        Some("llama.cpp")
    } else {
        None
    };
    let quant = match row.get("quantization") {
        Some(serde_json::Value::String(q)) if !q.is_empty() => Some(q.clone()),
        Some(q @ serde_json::Value::Object(_)) => q
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| q.get("bits").and_then(|b| b.as_u64()).map(|b| format!("{b}bit"))),
        _ => None,
    };
    let weights_path = variant
        .and_then(variant_folder)
        .or_else(|| listed.get("path").and_then(|v| v.as_str()))
        .filter(|p| under_models_root(p))
        .zip(models_root)
        .map(|(p, root)| root.join(p));
    let runtime = backend.and_then(|b| selected_runtime(runtimes, b));
    let runtime_installed_at_ms = runtime.as_deref().zip(backends_dir).and_then(|(r, dir)| runtime_installed_at(r, dir));
    Some(ModelProvenance {
        backend: backend.map(str::to_string),
        quant,
        weights_path,
        runtime,
        runtime_installed_at_ms,
    })
}

/// `None` when the key names a variant the listing does not show: the hub row's quant is not its own: #3401.
fn describing_rows<'a>(
    rows: &'a [serde_json::Value],
    variants: &'a [serde_json::Value],
    model_key: &str,
) -> Option<(&'a serde_json::Value, Option<&'a serde_json::Value>)> {
    let listed = find_row(rows, model_key)?;
    let variant = variant_row(variants, chosen_variant(listed, model_key));
    if variant.is_none() && variant_keys(listed).any(|v| v == model_key) {
        return None;
    }
    Some((listed, variant))
}

/// Plain names, at least publisher/name deep, so nothing hashes outside the model's folder: #3401.
fn under_models_root(path: &str) -> bool {
    let plain = |seg: &str| matches!(std::path::Path::new(seg).components().collect::<Vec<_>>()[..], [std::path::Component::Normal(_)]);
    path.split('/').count() >= 2 && path.split('/').all(plain)
}

fn find_row<'a>(rows: &'a [serde_json::Value], model_key: &str) -> Option<&'a serde_json::Value> {
    rows.iter().find(|r| {
        r.get("modelKey").and_then(|v| v.as_str()) == Some(model_key)
            || r.get("path").and_then(|v| v.as_str()) == Some(model_key)
            || variant_keys(r).any(|v| v == model_key)
    })
}

fn variant_keys(row: &serde_json::Value) -> impl Iterator<Item = &str> {
    row.get("variants").and_then(|a| a.as_array()).into_iter().flatten().filter_map(|v| v.as_str())
}

/// Why: #3401.
pub(crate) fn lists_variants(rows: &[serde_json::Value], model_key: &str) -> bool {
    find_row(rows, model_key).is_some_and(|r| variant_keys(r).next().is_some())
}

fn chosen_variant<'a>(row: &'a serde_json::Value, model_key: &'a str) -> Option<&'a str> {
    if variant_keys(row).any(|v| v == model_key) {
        return Some(model_key);
    }
    row.get("selectedVariant").and_then(|v| v.as_str())
}

fn variant_row<'a>(listing: &'a [serde_json::Value], key: Option<&str>) -> Option<&'a serde_json::Value> {
    let key = key?;
    listing
        .iter()
        .filter_map(|e| e.get("variants").and_then(|a| a.as_array()))
        .flatten()
        .find(|v| v.get("modelKey").and_then(|k| k.as_str()) == Some(key))
}

fn variant_folder(variant: &serde_json::Value) -> Option<&str> {
    let (_, folder) = variant.get("indexedModelIdentifier")?.as_str()?.split_once('@')?;
    (!folder.is_empty()).then_some(folder)
}

pub(crate) fn variants_if_needed(rows: &[serde_json::Value], model_key: &str, list: impl FnOnce() -> Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    if lists_variants(rows, model_key) {
        list()
    } else {
        Vec::new()
    }
}

pub(crate) fn parse_variants(stdout: &str) -> Vec<serde_json::Value> {
    serde_json::from_str::<serde_json::Value>(stdout).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default()
}

/// Empty on failure: `lab submit` then finds nothing at the row's path and names `--weights-dir`.
fn variants_json() -> Vec<serde_json::Value> {
    let mut cmd = Command::new(lms_bin());
    cmd.args(["ls", "--variants", "--json"]);
    run_bounded(cmd, "ls --variants", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture)
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_variants(&o.stdout))
        .unwrap_or_default()
}

/// Read leniently: a check mark or "selected".
pub(crate) fn selected_runtime(text: &str, backend: &str) -> Option<String> {
    let family = if backend == "MLX" { "mlx-llm" } else { "llama.cpp" };
    let selected = regex_lite_word(text);
    text.lines().zip(selected).filter(|(l, sel)| l.contains('\u{2713}') || *sel).find_map(|(line, _)| {
        let at = line.find(family)?;
        let word = line[at..].split_whitespace().next()?;
        let after = word.rsplit_once('@')?.1;
        let end = after.find(|c: char| !(c.is_ascii_digit() || c == '.')).unwrap_or(after.len());
        let version = after[..end].trim_end_matches('.');
        (version.contains('.') && version.split('.').all(|p| !p.is_empty())).then(|| format!("{family} {version}"))
    })
}

fn regex_lite_word(text: &str) -> Vec<bool> {
    text.lines()
        .map(|l| {
            let l = l.to_ascii_lowercase();
            l.match_indices("selected").any(|(i, _)| {
                let before = l[..i].chars().next_back().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
                let after = l[i + 8..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_');
                before && after
            })
        })
        .collect()
}

fn runtime_installed_at(runtime: &str, backends_dir: &std::path::Path) -> Option<u64> {
    let (family, version) = runtime.split_once(' ')?;
    std::fs::read_dir(backends_dir).ok()?.flatten().find_map(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        (name.starts_with(&format!("{family}-")) && name.ends_with(&format!("-{version}")))
            .then(|| e.metadata().ok()?.modified().ok())
            .flatten()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    })
}

/// Whether `name` is a variant whose size `ls --json`'s row does not state: the row's is the selected one's: #3729.
fn is_unselected_variant(row: &serde_json::Value, name: &str) -> bool {
    variant_keys(row).any(|v| v == name) && row.get("selectedVariant").and_then(|v| v.as_str()) != Some(name)
}

pub(crate) fn names_an_unselected_variant(rows: &[serde_json::Value], name: &str) -> bool {
    find_row(rows, name).is_some_and(|row| is_unselected_variant(row, name))
}

/// The weights `lms load <name>` reads, for a `name` of `row`'s: #3729.
pub(crate) fn size_as(row: &serde_json::Value, variants: &[serde_json::Value], name: &str) -> Option<u64> {
    let stating = if is_unselected_variant(row, name) { variant_row(variants, Some(name))? } else { row };
    stating.get("sizeBytes")?.as_u64()
}

/// Why: #3466.
pub(crate) fn load_names_of(v: &serde_json::Value) -> Vec<String> {
    let path = v.get("path").and_then(|s| s.as_str()).map(str::to_string);
    let variants = v.get("variants").and_then(|a| a.as_array()).into_iter().flatten().filter_map(|s| s.as_str().map(str::to_string));
    path.into_iter().chain(variants).collect()
}

pub(crate) fn meta_from_json(v: &serde_json::Value) -> Option<ModelMeta> {
    let model_key = v.get("modelKey").and_then(|s| s.as_str())?.to_string();
    Some(ModelMeta {
        model_key,
        display_name: v
            .get("displayName")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        publisher: v
            .get("publisher")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        size_bytes: v.get("sizeBytes").and_then(|n| n.as_u64()).unwrap_or(0),
        params_string: v
            .get("paramsString")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        architecture: v
            .get("architecture")
            .and_then(|s| s.as_str())
            .map(|s| s.to_string()),
        max_context_length: v
            .get("maxContextLength")
            .and_then(|n| n.as_u64())
            .map(|n| n as u32),
        trained_for_tool_use: v
            .get("trainedForToolUse")
            .and_then(|b| b.as_bool())
            .unwrap_or(false),
        model_type: v
            .get("type")
            .and_then(|s| s.as_str())
            .unwrap_or("llm")
            .to_string(),
        load_names: load_names_of(v),
    })
}

/// `lms` loads models through the app whether or not this server runs: #3578.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LmStudioServer {
    Running,
    Off,
    /// It runs on this port, and nothing listens on `lmstudio_url`'s: #3731.
    OnPort(u16),
    /// No report: `lmstudio_url` is not this machine's, or `lms` gave no readable answer.
    Unknown,
}

/// `unheard` says whether nothing listens on a port: something may forward `lmstudio_url`'s to LM Studio: #3731.
pub(crate) fn parse_server_status(stdout: &str, url: &str, unheard: &dyn Fn(u16) -> bool) -> LmStudioServer {
    let report = serde_json::from_str::<serde_json::Value>(stdout.trim()).unwrap_or_default();
    let port = report.get("port").and_then(serde_json::Value::as_u64).and_then(|p| u16::try_from(p).ok());
    let wanted = darkmux_types::endpoint::url_port(url);
    match (report.get("running").and_then(serde_json::Value::as_bool), port) {
        (Some(true), Some(on)) if wanted.is_some_and(|w| w != on && unheard(w)) => LmStudioServer::OnPort(on),
        (Some(true), _) => LmStudioServer::Running,
        (Some(false), _) => LmStudioServer::Off,
        (None, _) => LmStudioServer::Unknown,
    }
}

/// Read from the machine's socket table, not by connecting; `false` when it cannot be read.
fn nothing_listens_on(port: u16) -> bool {
    darkmux_platform::current().tcp_port_listeners(port).is_some_and(|on| on.is_empty())
}

/// Never a connection to the server itself: a test's stand-in counts every connection.
fn server_status(url: &str) -> LmStudioServer {
    let mut cmd = Command::new(lms_bin());
    cmd.args(["server", "status", "--json"]);
    match run_bounded(cmd, "server status", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Capture) {
        Ok(out) if out.status.success() => parse_server_status(&out.stdout, url, &nothing_listens_on),
        _ => LmStudioServer::Unknown,
    }
}

/// Only for a `url` on this machine: its `lms` knows nothing of a server elsewhere.
pub(crate) fn server_state_at(url: &str, status: &dyn Fn() -> LmStudioServer) -> LmStudioServer {
    if darkmux_types::endpoint::url_names_this_machine(url) {
        status()
    } else {
        LmStudioServer::Unknown
    }
}

pub fn server_state() -> LmStudioServer {
    let url = darkmux_types::config_access::lmstudio_url();
    server_state_at(&url, &|| server_status(&url))
}

pub(crate) fn server_start_args(url: &str) -> Vec<String> {
    let mut args = vec!["server".to_string(), "start".to_string()];
    if let Some(port) = darkmux_types::endpoint::url_port(url) {
        args.extend(["--port".to_string(), port.to_string()]);
    }
    args
}

/// Why: #3578.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerStart {
    NotNeeded,
    Started { command: String, elapsed_ms: u64 },
}

/// The command run (the operator's fix) and why it did not work: #3578.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerStartFailed {
    pub command: String,
    pub detail: String,
}

impl std::fmt::Display for ServerStartFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "LM Studio reports its local server off, and `{}` did not start it: {}. Run `{}` \
             (or start the server in LM Studio's Developer tab), then retry.",
            self.command, self.detail, self.command
        )
    }
}

impl std::error::Error for ServerStartFailed {}

/// Why a dispatch cannot reach LM Studio's server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerNotReady {
    StartFailed(ServerStartFailed),
    /// Never restarted on another port, which would cut off whoever uses it there: #3731.
    OnPort(u16),
}

impl std::fmt::Display for ServerNotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ServerNotReady::StartFailed(failed) => failed.fmt(f),
            ServerNotReady::OnPort(port) => f.write_str(&on_port_reason(*port)),
        }
    }
}

/// Why: #3731.
pub(crate) fn on_port_reason(port: u16) -> String {
    let (url, source) = darkmux_types::config_access::lmstudio_url_with_source();
    on_port_text(&url, source, port)
}

fn on_port_text(url: &str, source: darkmux_types::config_access::Source, port: u16) -> String {
    let set = if source == darkmux_types::config_access::Source::Env {
        format!("Set {}=http://localhost:{port}", darkmux_types::config_access::LMSTUDIO_URL_ENV)
    } else {
        format!("Run `darkmux config set lmstudio_url http://localhost:{port}`")
    };
    format!(
        "LM Studio's server runs on port {port}, and nothing listens at `lmstudio_url`, {url}. {set} \
         (or change the server's port in LM Studio's Developer tab), then retry."
    )
}

fn start_command(args: &[String]) -> String {
    format!("lms {}", args.join(" "))
}

/// A failed start is remembered by `lmstudio_url` while LM Studio reports it off; a running one clears it.
static FAILED_START: std::sync::Mutex<Option<(String, ServerStartFailed)>> = std::sync::Mutex::new(None);

/// Asked once more after `lms server start` returns; nothing is polled: #3578.
pub(crate) fn ensure_server_running_with(
    url: &str,
    status: &dyn Fn() -> LmStudioServer,
    start: &dyn Fn(&[String]) -> Result<()>,
    failed: &std::sync::Mutex<Option<(String, ServerStartFailed)>>,
) -> std::result::Result<ServerStart, ServerNotReady> {
    let mut failed = failed.lock().unwrap_or_else(|e| e.into_inner());
    let state = server_state_at(url, status);
    if state != LmStudioServer::Off {
        *failed = None;
        return if let LmStudioServer::OnPort(port) = state { Err(ServerNotReady::OnPort(port)) } else { Ok(ServerStart::NotNeeded) };
    }
    if let Some((_, earlier)) = failed.as_ref().filter(|(at, _)| at == url) {
        return Err(ServerNotReady::StartFailed(earlier.clone()));
    }
    let args = server_start_args(url);
    let command = start_command(&args);
    let began = std::time::Instant::now();
    let outcome = match start(&args) {
        Err(e) => Err(format!("{e:#}")),
        Ok(()) if status() == LmStudioServer::Running => Ok(()),
        Ok(()) => Err("LM Studio still reports it off after the command returned".to_string()),
    };
    match outcome {
        Ok(()) => Ok(ServerStart::Started { command, elapsed_ms: began.elapsed().as_millis() as u64 }),
        Err(detail) => {
            let why = ServerStartFailed { command, detail };
            *failed = Some((url.to_string(), why.clone()));
            Err(ServerNotReady::StartFailed(why))
        }
    }
}

fn start_server(args: &[String]) -> Result<()> {
    let mut cmd = Command::new(lms_bin());
    cmd.args(args);
    let out = run_bounded(cmd, "server start", Deadline(DEFAULT_LIST_BOUND), StdoutMode::Null)
        .map_err(|e| anyhow::anyhow!("running `lms server start`: {e}"))?;
    if !out.status.success() {
        bail!("`lms server start` failed: {}", out.stderr.trim());
    }
    Ok(())
}

/// Why: #3578. Callers in one process are serialized.
pub fn ensure_server_running() -> std::result::Result<ServerStart, ServerNotReady> {
    let url = darkmux_types::config_access::lmstudio_url();
    ensure_server_running_with(&url, &|| server_status(&url), &start_server, &FAILED_START)
}

pub fn unload(identifier: &str) -> Result<()> {
    let mut cmd = Command::new(lms_bin());
    cmd.args(["unload", identifier]);
    let out = run_bounded(cmd, "unload", resolved_load_deadline(), StdoutMode::Null)
        .map_err(|e| anyhow::anyhow!("running `lms unload {identifier}`: {e}"))?;
    verify_unload_outcome(out.status.success(), &out.stderr, identifier)
}

/// One classifier with the gestalt host: #3083.
pub(crate) fn verify_unload_outcome(success: bool, stderr: &str, identifier: &str) -> Result<()> {
    let exit_detail = format!("of {identifier} failed: {}", stderr.trim());
    match crate::gestalt_host::lms_host::classify_unload_outcome(success, stderr, identifier, &exit_detail) {
        Some(err) => Err(anyhow::Error::new(err)),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn provenance_reads_the_row_the_runtime_and_its_install_time() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(tmp.path().join("mlx-llm-mac-arm64-apple-metal-advsimd-1.13.1")).unwrap();
        let rows = vec![serde_json::json!({
            "modelKey": "qwen3-coder-30b", "path": "lmstudio-community/Qwen3-Coder-30B-MLX-4bit",
            "format": "safetensors", "quantization": {"name": "4bit", "bits": 4}
        })];
        let runtimes = "LLM ENGINE                SELECTED\nmlx-llm-mac-arm64-apple-metal-advsimd@1.12.0\nmlx-llm-mac-arm64-apple-metal-advsimd@1.13.1   \u{2713}\nllama.cpp-mac-arm64-apple-metal-advsimd@1.50.0  \u{2713}\n";
        let p = provenance_from(&rows, &[], "qwen3-coder-30b", Some(std::path::Path::new("/m")), runtimes, Some(tmp.path())).unwrap();
        assert_eq!(p.backend.as_deref(), Some("MLX"));
        assert_eq!(p.quant.as_deref(), Some("4bit"));
        assert_eq!(p.weights_path.unwrap(), std::path::Path::new("/m/lmstudio-community/Qwen3-Coder-30B-MLX-4bit"));
        assert_eq!(p.runtime.as_deref(), Some("mlx-llm 1.13.1"));
        assert!(p.runtime_installed_at_ms.is_some());
        assert!(provenance_from(&rows, &[], "other", None, "", None).is_none());
        assert_eq!(selected_runtime(runtimes, "llama.cpp").as_deref(), Some("llama.cpp 1.50.0"));
        assert_eq!(selected_runtime("mlx-llm-x@1.2.0\n", "MLX"), None, "nothing selected");
        assert_eq!(selected_runtime("mlx-llm-x@1.2.0 unselected\n", "MLX"), None);
        assert_eq!(selected_runtime("mlx-llm-x@1.13.1-beta (selected)\n", "MLX").as_deref(), Some("mlx-llm 1.13.1"));
    }

    /// Shaped as a live `lms` printed them: #3401.
    fn hub_listing() -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let hub = serde_json::json!({
            "modelKey": "qwen/qwen3.8-27b", "path": "qwen/qwen3.8-27b", "indexedModelIdentifier": "qwen/qwen3.8-27b",
            "format": "safetensors", "quantization": {"name": "4bit", "bits": 4},
            "variants": ["qwen/qwen3.8-27b@4bit", "qwen/qwen3.8-27b@8bit"], "selectedVariant": "qwen/qwen3.8-27b@4bit"
        });
        let phi = serde_json::json!({
            "modelKey": "microsoft/phi-4", "path": "microsoft/phi-4", "indexedModelIdentifier": "microsoft/phi-4",
            "format": "gguf", "quantization": {"name": "Q4_K_M", "bits": 4},
            "variants": ["microsoft/phi-4@q4_k_m"], "selectedVariant": "microsoft/phi-4@q4_k_m"
        });
        let plain = serde_json::json!({
            "modelKey": "qwen3-0.6b", "path": "mlx-community/Qwen3-0.6B-4bit", "indexedModelIdentifier": "mlx-community/Qwen3-0.6B-4bit",
            "format": "safetensors", "quantization": {"name": "4bit", "bits": 4}
        });
        let variants = vec![
            serde_json::json!({"model": hub, "variants": [
                {"modelKey": "qwen/qwen3.8-27b@4bit", "path": "qwen/qwen3.8-27b", "format": "safetensors",
                 "indexedModelIdentifier": "qwen/qwen3.8-27b@lmstudio-community/Qwen3.8-27B-MLX-4bit", "quantization": {"name": "4bit", "bits": 4}},
                {"modelKey": "qwen/qwen3.8-27b@8bit", "path": "qwen/qwen3.8-27b", "format": "safetensors",
                 "indexedModelIdentifier": "qwen/qwen3.8-27b@lmstudio-community/Qwen3.8-27B-MLX-8bit", "quantization": {"name": "8bit", "bits": 8}}
            ]}),
            serde_json::json!({"model": phi, "variants": [
                {"modelKey": "microsoft/phi-4@q4_k_m", "path": "microsoft/phi-4", "format": "gguf",
                 "indexedModelIdentifier": "microsoft/phi-4@lmstudio-community/phi-4-GGUF/phi-4-Q4_K_M.gguf", "quantization": {"name": "Q4_K_M", "bits": 4}}
            ]}),
        ];
        (vec![plain, hub, phi], variants)
    }

    /// Why: #3401.
    #[test]
    fn provenance_finds_the_weights_for_every_key_shape() {
        let (rows, variants) = hub_listing();
        let root = std::path::Path::new("/m");
        let at = |key: &str| provenance_from(&rows, &variants, key, Some(root), "", None).unwrap();
        let plain = at("qwen3-0.6b");
        assert_eq!(plain.weights_path.unwrap(), root.join("mlx-community/Qwen3-0.6B-4bit"));
        let hub = at("qwen/qwen3.8-27b");
        assert_eq!(hub.weights_path.unwrap(), root.join("lmstudio-community/Qwen3.8-27B-MLX-4bit"), "the selected variant's folder");
        assert_eq!(hub.quant.as_deref(), Some("4bit"));
        let eight = at("qwen/qwen3.8-27b@8bit");
        assert_eq!(eight.weights_path.unwrap(), root.join("lmstudio-community/Qwen3.8-27B-MLX-8bit"), "the named variant's folder");
        assert_eq!((eight.backend.as_deref(), eight.quant.as_deref()), (Some("MLX"), Some("8bit")), "the named variant's quant");
        let phi = at("microsoft/phi-4");
        assert_eq!(phi.weights_path.unwrap(), root.join("lmstudio-community/phi-4-GGUF/phi-4-Q4_K_M.gguf"));
        assert_eq!(phi.backend.as_deref(), Some("llama.cpp"));
    }

    /// Why: #3401.
    #[test]
    fn a_hub_key_without_a_variants_listing_keeps_the_rows_path() {
        let (rows, _) = hub_listing();
        let p = provenance_from(&rows, &[], "qwen/qwen3.8-27b", Some(std::path::Path::new("/m")), "", None).unwrap();
        assert_eq!(p.weights_path.unwrap(), std::path::Path::new("/m/qwen/qwen3.8-27b"));
        assert!(lists_variants(&rows, "qwen/qwen3.8-27b"));
        assert!(lists_variants(&rows, "qwen/qwen3.8-27b@8bit"));
        assert!(!lists_variants(&rows, "qwen3-0.6b"), "a plain model needs no second listing");
        assert!(!lists_variants(&rows, "absent"));
        let empty = vec![serde_json::json!({"variants": [{"modelKey": "qwen/qwen3.8-27b@4bit", "indexedModelIdentifier": "qwen/qwen3.8-27b@"}]})];
        let p = provenance_from(&rows, &empty, "qwen/qwen3.8-27b", Some(std::path::Path::new("/m")), "", None).unwrap();
        assert_eq!(p.weights_path.unwrap(), std::path::Path::new("/m/qwen/qwen3.8-27b"));
    }

    /// Why: #3401.
    #[test]
    fn a_variant_key_with_no_variant_row_is_not_described_from_the_hub_row() {
        let (rows, variants) = hub_listing();
        let root = Some(std::path::Path::new("/m"));
        assert!(provenance_from(&rows, &[], "qwen/qwen3.8-27b@8bit", root, "", None).is_none(), "no listing");
        let only_4bit: Vec<serde_json::Value> = variants
            .iter()
            .map(|e| {
                let mut e = e.clone();
                e["variants"].as_array_mut().unwrap().retain(|v| v["modelKey"] != "qwen/qwen3.8-27b@8bit");
                e
            })
            .collect();
        assert!(provenance_from(&rows, &only_4bit, "qwen/qwen3.8-27b@8bit", root, "", None).is_none(), "8bit not listed");
        assert!(provenance_from(&rows, &only_4bit, "qwen/qwen3.8-27b", root, "", None).is_some(), "the selected one still is");
    }

    /// Why: #3401.
    #[test]
    fn a_weights_folder_that_leaves_or_widens_the_models_root_is_not_used() {
        let root = std::path::Path::new("/m");
        let hub = |folder: &str| {
            let rows = vec![serde_json::json!({"modelKey": "h/m", "path": "h/m", "variants": ["h/m@4bit"], "selectedVariant": "h/m@4bit"})];
            let listing = vec![serde_json::json!({"variants": [{"modelKey": "h/m@4bit", "indexedModelIdentifier": format!("h/m@{folder}")}]})];
            provenance_from(&rows, &listing, "h/m", Some(root), "", None).unwrap().weights_path
        };
        let plain = |path: &str| {
            let rows = vec![serde_json::json!({"modelKey": "k", "path": path})];
            provenance_from(&rows, &[], "k", Some(root), "", None).unwrap().weights_path
        };
        for bad in ["../../etc", "/etc", ".", "lmstudio-community", "a/../b", "a/./b", "a//"] {
            assert_eq!(hub(bad), None, "variant folder {bad:?}");
            assert_eq!(plain(bad), None, "row path {bad:?}");
        }
        assert_eq!(hub("pub/name"), Some(root.join("pub/name")));
        assert_eq!(hub("pub/repo/file.gguf"), Some(root.join("pub/repo/file.gguf")));
        assert_eq!(plain("mlx-community/Qwen3-0.6B-4bit"), Some(root.join("mlx-community/Qwen3-0.6B-4bit")));
    }

    /// Why: #3401.
    #[test]
    fn the_variants_listing_is_read_only_for_a_row_with_variants() {
        let (rows, variants) = hub_listing();
        let mut asked = 0;
        let got = variants_if_needed(&rows, "qwen3-0.6b", || {
            asked += 1;
            variants.clone()
        });
        assert_eq!((asked, got.len()), (0, 0), "a plain model");
        let got = variants_if_needed(&rows, "qwen/qwen3.8-27b", || {
            asked += 1;
            variants.clone()
        });
        assert_eq!(asked, 1, "a hub model");
        let p = provenance_from(&rows, &got, "qwen/qwen3.8-27b", Some(std::path::Path::new("/m")), "", None).unwrap();
        assert_eq!(p.weights_path.unwrap(), std::path::Path::new("/m/lmstudio-community/Qwen3.8-27B-MLX-4bit"));
    }

    /// Why: #3401 (recorded 2026-11-16).
    #[test]
    fn a_recorded_variants_listing_parses_and_finds_each_models_files() {
        let listing = parse_variants(include_str!("../tests/fixtures/lms-ls-variants.json"));
        assert_eq!(listing.len(), 4, "{listing:?}");
        let rows: Vec<serde_json::Value> = listing.iter().map(|e| e["model"].clone()).collect();
        let root = std::path::Path::new("/m");
        let at = |key: &str| provenance_from(&rows, &listing, key, Some(root), "", None).unwrap();
        assert_eq!(at("qwen/qwen3.8-27b").weights_path.unwrap(), root.join("lmstudio-community/Qwen3.8-27B-MLX-4bit"));
        assert_eq!(at("qwen/qwen3.8-27b@8bit").quant.as_deref(), Some("8bit"));
        assert_eq!(at("microsoft/phi-4").weights_path.unwrap(), root.join("lmstudio-community/phi-4-GGUF/phi-4-Q4_K_M.gguf"));
        assert!(parse_variants("not json").is_empty() && parse_variants("{}").is_empty(), "not a list: empty");
    }

    #[test]
    fn provenance_names_each_format_and_quantization_shape() {
        let rows = vec![
            serde_json::json!({"modelKey": "a", "path": "x/a.gguf", "format": "GGUF", "quantization": "Q4_K_M"}),
            serde_json::json!({"modelKey": "b", "format": "MLX", "quantization": {"bits": 8}}),
            serde_json::json!({"modelKey": "c", "format": "onnx", "quantization": ""}),
        ];
        let a = provenance_from(&rows, &[], "x/a.gguf", None, "", None).unwrap();
        assert_eq!((a.backend.as_deref(), a.quant.as_deref()), (Some("llama.cpp"), Some("Q4_K_M")), "a row is found by its path too");
        assert_eq!(a.weights_path, None, "no models root, no weights path");
        let b = provenance_from(&rows, &[], "b", Some(std::path::Path::new("/m")), "", None).unwrap();
        assert_eq!((b.backend.as_deref(), b.quant.as_deref(), b.weights_path), (Some("MLX"), Some("8bit"), None));
        let c = provenance_from(&rows, &[], "c", None, "", None).unwrap();
        assert_eq!((c.backend, c.quant, c.runtime), (None, None, None));
    }

    use super::*;
    use crate::engine::is_not_resident;
    use serde_json::json;

    #[test]
    #[serial_test::serial]
    fn lms_bin_default_and_overridable() {
        // Combined to avoid an env-var race between parallel tests.
        unsafe { std::env::remove_var("DARKMUX_LMS_BIN") };
        assert_eq!(lms_bin(), "lms");
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/usr/local/bin/lms-custom") };
        assert_eq!(lms_bin(), "/usr/local/bin/lms-custom");
        unsafe { std::env::remove_var("DARKMUX_LMS_BIN") };
        assert_eq!(lms_bin(), "lms");
    }

    #[test]
    fn parses_json_response() {
        let v = json!({
            "identifier": "qwen3-test",
            "modelKey": "qwen3-test",
            "status": "idle",
            "size": "2.15 GB",
            "contextLength": 68000
        });
        let m = model_from_json(&v);
        assert_eq!(m.identifier, "qwen3-test");
        assert_eq!(m.model, "qwen3-test");
        assert_eq!(m.status, "idle");
        assert_eq!(m.context, 68000);
    }

    #[test]
    fn parses_json_with_id_fallback() {
        let v = json!({"id": "fallback-id", "contextLength": 1000});
        let m = model_from_json(&v);
        assert_eq!(m.identifier, "fallback-id");
        assert_eq!(m.model, "fallback-id");
        assert_eq!(m.context, 1000);
    }

    #[test]
    fn parses_json_size_bytes_to_decimal_gb() {
        // gpt-oss-20b's `sizeBytes`, observed live on 2026-05-13.
        let v = json!({
            "identifier": "openai/gpt-oss-20b",
            "modelKey": "openai/gpt-oss-20b",
            "status": "idle",
            "sizeBytes": 12_104_297_682u64,
            "contextLength": 32768
        });
        let m = model_from_json(&v);
        assert_eq!(m.size, "12.10 GB");
        assert_eq!(m.context, 32768);
    }

    #[test]
    fn parses_json_prefers_size_string_when_both_present() {
        // Both present: the explicit string wins, so older shims keep their display.
        let v = json!({
            "identifier": "x",
            "modelKey": "x",
            "status": "idle",
            "size": "5.00 GB",
            "sizeBytes": 9_999_999_999u64,
            "contextLength": 1
        });
        let m = model_from_json(&v);
        assert_eq!(m.size, "5.00 GB");
    }

    /// Why: #2917.
    #[test]
    fn parses_json_queued_and_keeps_absent_as_not_reported() {
        let v = json!({"identifier": "darkmux:x", "modelKey": "x", "status": "generating", "queued": 2});
        assert_eq!(model_from_json(&v).queued, Some(2));
        let v = json!({"identifier": "darkmux:x", "modelKey": "x", "status": "idle", "queued": 0});
        assert_eq!(model_from_json(&v).queued, Some(0));
        let v = json!({"identifier": "darkmux:x", "modelKey": "x", "status": "idle"});
        assert_eq!(model_from_json(&v).queued, None, "absent is not zero");
    }

    #[test]
    fn parses_json_with_missing_fields() {
        let v = json!({});
        let m = model_from_json(&v);
        assert_eq!(m.identifier, "");
        assert_eq!(m.context, 0);
    }

    #[test]
    fn parses_text_ps_output() {
        let text = "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\nqwen3-4b  qwen3-4b  idle  2.15 GB  68000\nqwen35-mlx  qwen35-mlx  idle  18.45 GB  101000\n";
        let parsed = interpret_text_ps(text).expect("a readable listing");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].identifier, "qwen3-4b");
        assert_eq!(parsed[0].context, 68000);
        assert_eq!(parsed[1].identifier, "qwen35-mlx");
        assert_eq!(parsed[1].context, 101000);
    }

    #[test]
    fn text_ps_skips_header_and_blank() {
        let text = "\nIDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\n\n";
        assert_eq!(interpret_text_ps(text), Some(Vec::new()));
    }

    #[test]
    fn text_ps_short_columns_are_could_not_tell() {
        let text = "IDENTIFIER  MODEL\nbroken  row\n";
        assert_eq!(interpret_text_ps(text), None);
    }

    /// Why: #3083.
    #[test]
    fn a_good_row_beside_a_short_row_is_could_not_tell() {
        let text = "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\n\
                    darkmux:qwen3-4b  qwen3-4b  idle  2.15 GB  68000\n\
                    qwen3-4b  qwen\n";
        assert_eq!(interpret_text_ps(text), None);
    }

    // Why: #2774. Both halves are pinned: a guard that always says "could not tell" breaks empty hosts.

    #[test]
    fn a_definite_empty_listing_is_still_a_success() {
        for (label, text) in [
            ("no output at all", ""),
            ("whitespace only", "\n  \n"),
            ("the header with no rows", "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\n"),
            ("an explicit no-models line", "No models are currently loaded.\n"),
        ] {
            assert_eq!(
                interpret_text_ps(text),
                Some(Vec::new()),
                "{label} is a POSITIVE statement that nothing is resident — an older `lms` with \
                 no --json support produces exactly this"
            );
        }
    }

    #[test]
    fn a_real_listing_is_still_parsed() {
        let text = "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\ndarkmux:qwen3-4b  qwen3-4b  idle  2.15 GB  68000\n";
        let rows = interpret_text_ps(text).expect("a recognizable listing is a definite answer");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].identifier, "darkmux:qwen3-4b");
    }

    /// A darkmux load names its instance `darkmux:<key>`, apart from the model key.
    #[test]
    fn the_model_column_is_read_apart_from_the_identifier() {
        let text = "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\ndarkmux:qwen3-4b  qwen3-4b  idle  2.15 GB  68000\n";
        let rows = interpret_text_ps(text).expect("a readable listing");
        assert_eq!(
            (rows[0].identifier.as_str(), rows[0].model.as_str(), rows[0].status.as_str(), rows[0].size.as_str()),
            ("darkmux:qwen3-4b", "qwen3-4b", "idle", "2.15 GB")
        );
    }

    /// Why: #2774.
    #[test]
    fn a_preamble_above_the_header_does_not_make_an_empty_listing_unreadable() {
        for (label, text) in [
            (
                "a version banner",
                "LM Studio CLI v0.3.9\nIDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\n",
            ),
            (
                "a banner and a blank line",
                "LM Studio CLI v0.3.9\n\nIDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\n\n",
            ),
        ] {
            assert_eq!(
                interpret_text_ps(text),
                Some(Vec::new()),
                "{label}: what sits ABOVE the header is not evidence about what is resident"
            );
        }

        assert_eq!(
            interpret_text_ps(
                "LM Studio CLI v0.3.9\nIDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\nqwen3-4b  qwen\n"
            ),
            None,
            "a preamble must not turn an unreadable row into an empty listing"
        );
    }

    /// Why: #2774.
    #[test]
    fn a_lowercase_header_is_a_header_not_a_phantom_resident() {
        let lower = "identifier  model  status  size  context\n";
        assert_eq!(interpret_text_ps(lower), Some(Vec::new()));

        let with_row = "identifier  model  status  size  context\ndarkmux:qwen3-4b  qwen3-4b  idle  2.15 GB  68000\n";
        let rows = interpret_text_ps(with_row).expect("a readable listing");
        assert_eq!(rows.len(), 1, "got {rows:?}");
        assert_eq!(rows[0].identifier, "darkmux:qwen3-4b");
    }

    #[test]
    fn output_this_parser_cannot_read_is_not_an_empty_listing() {
        for (label, text) in [
            ("a stack trace", "Error: connect ECONNREFUSED 127.0.0.1:1234\n    at TCPConnectWrap\n"),
            ("an auth prompt", "Please run `lms login` first.\n"),
            ("a redesigned table", "IDENTIFIER  MODEL\nqwen3-4b  qwen3-4b\n"),
            ("one truncated row", "IDENTIFIER  MODEL  STATUS  SIZE  CONTEXT\nqwen3-4b  qwen\n"),
        ] {
            assert_eq!(
                interpret_text_ps(text),
                None,
                "{label} must read as \"could not tell\", never as \"nothing is loaded\""
            );
        }
    }

    /// Reached through `DARKMUX_LMS_BIN`, never the operator's LM Studio.
    fn fake_lms(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("fake-lms");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        path
    }

    /// Why: #2774. A cold first run can take ~12 s (macOS rescans new executables), and nextest may mark
    /// it `leaky` (`run_bounded` abandons its pipe-drain threads after `PIPE_GRACE`).
    #[test]
    #[serial_test::serial]
    fn an_lms_that_cannot_be_understood_is_an_error_not_an_empty_listing() {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();

        for (label, body) in [
            ("garbage on stdout at exit 0", "echo 'not a listing'; exit 0"),
            ("a hard failure with no stdout", "exit 1"),
        ] {
            let bin = fake_lms(tmp.path(), body);
            unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
            let result = list_loaded();
            assert!(
                result.is_err(),
                "{label}: must not report an empty listing as a successful answer, got {:?}",
                result.map(|r| r.len())
            );
            let msg = format!("{:#}", result.unwrap_err());
            assert!(
                msg.contains("cannot tell whether any models are loaded"),
                "{label}: the error must say WHICH of the two it is: {msg}"
            );
            // Why: #2774.
            assert!(
                !msg.contains(": 1:") && !msg.contains("exit status:"),
                "{label}: no dangling colon and no doubled \"exit status\": {msg}"
            );
            assert!(
                !msg.contains("  "),
                "{label}: no run of consecutive spaces in an operator-facing sentence: {msg:?}"
            );
        }

        // The inverse: without it the guard above could pass by always erroring.
        let bin = fake_lms(tmp.path(), "echo '[]'; exit 0");
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", &bin) };
        assert_eq!(
            list_loaded().expect("an empty JSON array is a definite answer").len(),
            0
        );

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
    }

    #[test]
    fn verify_unload_outcome_accepts_clean_or_noise_stderr() {
        assert!(verify_unload_outcome(true, "", "darkmux:m").is_ok());
        assert!(verify_unload_outcome(true, "Unloading darkmux:m...", "darkmux:m").is_ok());
    }

    #[test]
    fn verify_unload_outcome_rejects_failure_stderr_or_nonzero_exit() {
        assert!(verify_unload_outcome(false, "", "darkmux:m").is_err());
        assert!(verify_unload_outcome(true, "Error: server disconnected", "darkmux:m").is_err());
    }

    /// Why: #3083.
    #[test]
    fn verify_unload_outcome_types_not_found_as_not_resident() {
        for stderr in ["Model Not Found", "Cannot find a model with the identifier darkmux:m"] {
            let err = verify_unload_outcome(true, stderr, "darkmux:m").unwrap_err();
            assert!(is_not_resident(&err), "{stderr:?} must read as NotResident, got {err:#}");
        }
        let stuck = verify_unload_outcome(false, "device busy", "darkmux:m").unwrap_err();
        assert!(!is_not_resident(&stuck));
        assert!(format!("{stuck:#}").contains("device busy"), "the cause must survive: {stuck:#}");
    }

    /// Why: #3578.
    #[test]
    fn server_status_reads_lms_json_and_nothing_else() {
        use super::LmStudioServer::*;
        let at = |url: &str, heard: bool| super::parse_server_status("{\"running\":true,\"port\":1234}\n", url, &|_| !heard);
        let parse_server_status = |out: &str| super::parse_server_status(out, "http://localhost:5678", &|_| true);
        for url in ["http://localhost:1234", "http://localhost"] {
            assert_eq!(at(url, url.ends_with("host")), Running, "{url}");
        }
        assert_eq!(at("http://localhost:5678", false), OnPort(1234), "#3731: nothing answers where a request goes");
        assert_eq!(at("http://localhost:5678", true), Running, "something there may forward to LM Studio");
        assert_eq!(parse_server_status("{\"running\":true}"), Running, "no port stated");
        assert_eq!(parse_server_status("{\"running\":false}"), Off);
        for other in ["", "The server is not running.", "{\"port\":1234}", "{\"running\":\"no\"}", "[]"] {
            assert_eq!(parse_server_status(other), Unknown, "{other:?}");
        }
    }

    struct Starts {
        reports: std::cell::RefCell<Vec<super::LmStudioServer>>,
        asked: std::cell::Cell<usize>,
        started: std::cell::RefCell<Vec<Vec<String>>>,
        failed: std::sync::Mutex<Option<(String, super::ServerStartFailed)>>,
    }

    impl Starts {
        fn new(reports: &[super::LmStudioServer]) -> Self {
            Starts {
                reports: std::cell::RefCell::new(reports.iter().rev().copied().collect()),
                asked: Default::default(),
                started: Default::default(),
                failed: Default::default(),
            }
        }

        fn run(&self, url: &str, start: anyhow::Result<()>) -> Result<super::ServerStart, super::ServerNotReady> {
            let start = std::cell::RefCell::new(Some(start));
            super::ensure_server_running_with(
                url,
                &|| {
                    self.asked.set(self.asked.get() + 1);
                    let mut r = self.reports.borrow_mut();
                    if r.len() > 1 { r.pop().unwrap() } else { r[0] }
                },
                &|args| {
                    self.started.borrow_mut().push(args.to_vec());
                    start.borrow_mut().take().unwrap_or(Ok(()))
                },
                &self.failed,
            )
        }
    }

    /// Why: #3578.
    #[test]
    fn a_server_is_started_only_when_lm_studio_reports_it_off_here() {
        use super::{LmStudioServer::*, ServerStart};
        let elsewhere = Starts::new(&[Off]);
        assert_eq!(elsewhere.run("http://192.0.2.10:1234", Ok(())), Ok(ServerStart::NotNeeded));
        assert_eq!((elsewhere.asked.get(), elsewhere.started.borrow().len()), (0, 0), "another machine's server");
        for report in [Unknown, Running] {
            let here = Starts::new(&[report]);
            assert_eq!(here.run("http://localhost:1234", Ok(())), Ok(ServerStart::NotNeeded));
            assert!(here.started.borrow().is_empty(), "{report:?} starts nothing");
        }
        let text = super::on_port_text("http://localhost:5678", darkmux_types::config_access::Source::Config, 1234);
        assert!(text.contains("Run `darkmux config set lmstudio_url http://localhost:1234`"), "{text}");
        let moved = Starts::new(&[OnPort(1234)]);
        assert_eq!(moved.run("http://localhost:5678", Ok(())), Err(super::ServerNotReady::OnPort(1234)), "#3731");
        assert!(moved.started.borrow().is_empty(), "the user's server is left where it is");
        let off = Starts::new(&[Off, Running]);
        let started = off.run("http://127.0.0.1:1234", Ok(())).unwrap();
        assert!(matches!(&started, ServerStart::Started { command, .. } if command == "lms server start --port 1234"), "{started:?}");
        assert_eq!(*off.started.borrow(), vec![vec!["server", "start", "--port", "1234"]]);
        assert_eq!(off.asked.get(), 2, "asked before the start and once after it returned");
    }

    /// Why: #3578.
    #[test]
    fn a_start_that_fails_names_the_command_and_is_not_repeated() {
        use super::{LmStudioServer::*, ServerNotReady, ServerStart};
        let refused = Starts::new(&[Off]);
        let e = refused.run("http://localhost:1234", Err(anyhow::anyhow!("`lms server start` failed: no"))).unwrap_err();
        assert!(matches!(&e, ServerNotReady::StartFailed(f) if (f.command.as_str(), f.detail.as_str())
            == ("lms server start --port 1234", "`lms server start` failed: no")), "{e:?}");
        assert!(e.to_string().contains("Run `lms server start --port 1234`"), "{e}");
        assert_eq!(refused.run("http://localhost:1234", Ok(())), Err(e.clone()), "the same failure, at once");
        assert_eq!(refused.started.borrow().len(), 1, "not started again");
        let never = Starts::new(&[Off]);
        let e = never.run("http://localhost:1234", Ok(())).unwrap_err();
        assert!(e.to_string().contains("still reports it off"), "{e}");
        assert_eq!(never.asked.get(), 2, "one check after the command returned, no polling");
        *never.reports.borrow_mut() = vec![Running];
        assert_eq!(never.run("http://localhost:1234", Ok(())), Ok(ServerStart::NotNeeded));
        *never.reports.borrow_mut() = vec![Running, Off]; // a stack: Off, then Running
        assert!(matches!(never.run("http://localhost:1234", Ok(())), Ok(ServerStart::Started { .. })), "forgotten once it ran");
    }

    /// Why: #3578.
    #[test]
    fn concurrent_checks_start_the_server_once() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let up = AtomicBool::new(false);
        let starts = AtomicUsize::new(0);
        let failed = std::sync::Mutex::new(None);
        let check = || {
            super::ensure_server_running_with(
                "http://localhost:1234",
                &|| if up.load(Ordering::SeqCst) { super::LmStudioServer::Running } else { super::LmStudioServer::Off },
                &|_| {
                    starts.fetch_add(1, Ordering::SeqCst);
                    // Long enough that an unserialized second check reads the server off.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    up.store(true, Ordering::SeqCst);
                    Ok(())
                },
                &failed,
            )
        };
        std::thread::scope(|s| {
            let a = s.spawn(check);
            let b = s.spawn(check);
            assert!(a.join().unwrap().is_ok() && b.join().unwrap().is_ok());
        });
        assert_eq!(starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_server_starts_on_the_port_the_url_is_dialed_on() {
        assert_eq!(super::server_start_args("http://localhost:4321/v1"), ["server", "start", "--port", "4321"]);
        assert_eq!(super::server_start_args("http://localhost"), ["server", "start", "--port", "80"]);
        assert_eq!(super::server_start_args("localhost:1234"), ["server", "start"]);
    }
}
