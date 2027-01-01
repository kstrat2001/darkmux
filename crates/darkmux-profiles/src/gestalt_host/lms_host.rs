//! [`LmsHost`]: the [`ModelHost`] port over the `lms` CLI (#1274), every call bounded (#1276),
//! raw `sizeBytes` (#1243) and typed errors.

use crate::lms::lms_bin;
use crate::process::pin_cwd;
use darkmux_gestalt::{CatalogFact, Deadline, HostError, LoadReport, ModelHost, ResidentFact};
use darkmux_gestalt::OwnedTarget;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Short enough for a 200 ms test deadline, free at the 600 s default.
const POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Why the read-only list calls get an adapter-level bound: #1276.
pub const DEFAULT_LIST_BOUND: Duration = Duration::from_secs(30);

/// [`LmsHost::with_bin`] pins a path (the deadline tests' stub) without touching process env: #661.
#[derive(Debug, Clone)]
pub struct LmsHost {
    bin: String,
    list_bound: Duration,
    /// Kept so pricing a load after listing the catalog runs `lms ls` once: #3508.
    last_ls: Option<Vec<serde_json::Value>>,
}

impl Default for LmsHost {
    fn default() -> Self {
        Self::new()
    }
}

impl LmsHost {
    pub fn new() -> Self {
        Self { bin: lms_bin(), list_bound: DEFAULT_LIST_BOUND, last_ls: None }
    }

    pub fn with_bin(bin: impl Into<String>) -> Self {
        Self { bin: bin.into(), list_bound: DEFAULT_LIST_BOUND, last_ls: None }
    }

    pub fn with_list_bound(mut self, bound: Duration) -> Self {
        self.list_bound = bound;
        self
    }

    /// The port's list call (adapter bound) and the post-load re-list (what is left of the load's): #1276.
    fn ps_bounded(&self, deadline: Deadline) -> Result<Vec<ResidentFact>, HostError> {
        let rows = self.run_json_list(&["ps", "--json"], "ps", deadline)?;
        Ok(rows.iter().map(resident_fact_from_json).collect())
    }

    fn run_json_list(
        &self,
        args: &[&str],
        phase: &'static str,
        deadline: Deadline,
    ) -> Result<Vec<serde_json::Value>, HostError> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        let run = run_bounded(cmd, phase, deadline, StdoutMode::Capture)?;
        if !run.status.success() {
            return Err(HostError::CommandFailed {
                detail: format!("`lms {phase} --json` {}", run.exit_detail()),
            });
        }
        let parsed: serde_json::Value = serde_json::from_str(&run.stdout).map_err(|e| {
            HostError::CommandFailed {
                detail: format!("`lms {phase} --json` output is not JSON: {e}"),
            }
        })?;
        match parsed {
            serde_json::Value::Array(rows) => Ok(rows),
            _ => Err(HostError::CommandFailed {
                detail: format!("`lms {phase} --json` output is not a JSON array"),
            }),
        }
    }
}

impl ModelHost for LmsHost {
    /// Host order is decision-bearing (first-match residency, the eviction walk): never sorted.
    /// Bounded at the adapter while the port takes no `Deadline`: #1276.
    fn list_resident(&mut self) -> Result<Vec<ResidentFact>, HostError> {
        self.ps_bounded(Deadline(self.list_bound))
    }

    /// Errors here; the leniency (catalog unavailable, fast-fail skipped) is the caller's: #1276.
    fn list_catalog(&mut self) -> Result<Vec<CatalogFact>, HostError> {
        let rows = self.run_json_list(&["ls", "--json"], "ls", Deadline(self.list_bound))?;
        let catalog = catalog_facts(&rows, &[]);
        self.last_ls = Some(rows);
        Ok(catalog)
    }

    /// Why: #3729.
    fn catalog_for(&mut self, model_keys: &[&str]) -> Result<Vec<CatalogFact>, HostError> {
        let catalog = self.list_catalog()?;
        let rows = self.last_ls.as_deref().unwrap_or_default();
        if !model_keys.iter().any(|key| crate::lms::names_an_unselected_variant(rows, key)) {
            return Ok(catalog);
        }
        let variants = self.run_json_list(&["ls", "--variants", "--json"], "ls --variants", Deadline(self.list_bound)).unwrap_or_default();
        Ok(catalog_facts(rows, &variants))
    }

    /// Why: #3508.
    fn on_this_machine(&self) -> bool {
        true
    }

    fn arch_facts(&mut self, model_keys: &[&str]) -> darkmux_gestalt::ModelArch {
        let rows = match self.last_ls.take() {
            Some(rows) => rows,
            None => self.run_json_list(&["ls", "--json"], "ls", Deadline(self.list_bound)).unwrap_or_default(),
        };
        let facts = crate::model_ledger::arch_facts_for(&rows, model_keys);
        self.last_ls = Some(rows);
        facts
    }

    /// `None` when the listing states no positive maximum: an unknown limit never refuses a load (#1135).
    fn context_limit(&mut self, model_key: &str) -> Option<u64> {
        let rows = match self.last_ls.take() {
            Some(rows) => rows,
            None => self.run_json_list(&["ls", "--json"], "ls", Deadline(self.list_bound)).ok()?,
        };
        let limit = stated_context_limit(&rows, model_key);
        self.last_ls = Some(rows);
        limit
    }

    /// `-y` so a dispatch never waits on a prompt; stdout nulled (#1135); stderr feeds the error class.
    /// A killed client may leave a `darkmux:*` resident, reconciled at the next plan: #1276, #1274.
    fn load(
        &mut self,
        model_key: &str,
        identifier: &str,
        min_ctx: u32,
        deadline: Deadline,
    ) -> Result<LoadReport, HostError> {
        let mut cmd = Command::new(&self.bin);
        cmd.args([
            "load",
            model_key,
            "--context-length",
            &min_ctx.to_string(),
            "--identifier",
            identifier,
            "-y",
        ]);
        let started = Instant::now();
        let run = run_bounded(cmd, "load", deadline, StdoutMode::Null)?;
        if !run.status.success() {
            return Err(classify_load_failure(&run.stderr, model_key, run.exit_detail()));
        }
        // Runs under what is left of the load deadline; a failure is `resolved_ctx: None`: #1276, #1257.
        let resolved_ctx = self
            .ps_bounded(relist_bound(deadline, started.elapsed(), self.list_bound))
            .ok()
            .and_then(|residents| {
                residents.iter().find(|r| r.identifier == identifier).map(|r| r.ctx)
            })
            .filter(|ctx| *ctx > 0);
        Ok(LoadReport { resolved_ctx, ..Default::default() })
    }

    /// Only a claim-checked [`OwnedTarget`] reaches here. Why the outcome is exit-code-blind: #1279.
    fn unload(&mut self, target: &OwnedTarget, deadline: Deadline) -> Result<(), HostError> {
        let mut cmd = Command::new(&self.bin);
        cmd.args(["unload", target.identifier()]);
        let run = run_bounded(cmd, "unload", deadline, StdoutMode::Null)?;
        match classify_unload_outcome(
            run.status.success(),
            &run.stderr,
            target.identifier(),
            &run.exit_detail(),
        ) {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}


fn stated_context_limit(rows: &[serde_json::Value], model_key: &str) -> Option<u64> {
    rows.iter()
        .filter_map(crate::lms::meta_from_json)
        .find(|m| m.answers_to(model_key))
        .and_then(|m| m.max_context_length)
        .filter(|limit| *limit > 0)
        .map(u64::from)
}

/// `est_bytes` reads the raw `sizeBytes`, never the display string; `parallel` has no fallback key: #2772.
fn resident_fact_from_json(v: &serde_json::Value) -> ResidentFact {
    let identifier = v
        .get("identifier")
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let model_key = v
        .get("modelKey")
        .or_else(|| v.get("model"))
        .or_else(|| v.get("id"))
        .and_then(|x| x.as_str())
        .unwrap_or_default()
        .to_string();
    let ctx = v
        .get("contextLength")
        .or_else(|| v.get("context"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let est_bytes = v.get("sizeBytes").and_then(|x| x.as_u64());
    let parallel = v.get("parallel").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
    ResidentFact { identifier, model_key, ctx, est_bytes, parallel }
}

/// One per name a load may use: #3729. A row without `modelKey` is skipped; a size-less one keeps `None`, never a
/// fake 0 bytes.
pub(crate) fn catalog_facts(rows: &[serde_json::Value], variants: &[serde_json::Value]) -> Vec<CatalogFact> {
    rows.iter()
        .filter_map(|row| Some((row, row.get("modelKey")?.as_str()?.to_string())))
        .flat_map(|(row, key)| {
            let others = crate::lms::load_names_of(row).into_iter().filter(|name| *name != key).collect::<Vec<_>>();
            std::iter::once(key).chain(others).map(|name| CatalogFact { size_bytes: crate::lms::size_as(row, variants, &name), model_key: name })
        })
        .collect()
}

/// What is left of the load deadline, capped at the list bound; never unbounded: #1276.
fn relist_bound(deadline: Deadline, load_elapsed: Duration, list_bound: Duration) -> Deadline {
    Deadline(deadline.0.saturating_sub(load_elapsed).min(list_bound))
}


/// Mutating calls null stdout (#1135); the list calls and the ledger's probes (#1286) capture it.
pub(crate) enum StdoutMode {
    Null,
    Capture,
}

pub(crate) struct BoundedRun {
    pub(crate) status: std::process::ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

impl BoundedRun {
    pub(crate) fn exit_detail(&self) -> String {
        format!("exited with {}: {}", self.status, self.stderr.trim())
    }
}

/// Why a total bound, not a quiet interval (a chatty grandchild held the old one open): #1276.
const PIPE_GRACE: Duration = Duration::from_millis(200);

/// Never joined: a grandchild holding the pipe would block the join, the #1276 hang again.
fn spawn_drain<R>(pipe: Option<R>) -> std::sync::mpsc::Receiver<String>
where
    R: std::io::Read + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let Some(mut pipe) = pipe else { return rx }; // tx drops → disconnected
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(String::from_utf8_lossy(&buf[..n]).into_owned()).is_err() {
                        break; // receiver gone (timeout path) — stop reading
                    }
                }
            }
        }
    });
    rx
}

fn collect_within(rx: &std::sync::mpsc::Receiver<String>, cap: Duration) -> String {
    let mut out = String::new();
    let hard_stop = Instant::now() + cap;
    loop {
        let now = Instant::now();
        if now >= hard_stop {
            break;
        }
        match rx.recv_timeout(hard_stop - now) {
            Ok(chunk) => out.push_str(&chunk),
            Err(_) => break,
        }
    }
    while let Ok(chunk) = rx.try_recv() {
        out.push_str(&chunk);
    }
    out
}

// Why an outer bound per thread: #3466.
thread_local! {
    static DEADLINE_CAP: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// A thread `f` spawns does not inherit it: read [`deadline_cap`] and set it there too.
pub(crate) fn with_deadline_cap<T>(until: Option<Instant>, f: impl FnOnce() -> T) -> T {
    let before = DEADLINE_CAP.with(|c| c.replace(until));
    let out = f();
    DEADLINE_CAP.with(|c| c.set(before));
    out
}

pub(crate) fn deadline_cap() -> Option<Instant> {
    DEADLINE_CAP.with(|c| c.get())
}

fn capped(deadline: Duration, start: Instant) -> Duration {
    deadline_cap().map_or(deadline, |cap| deadline.min(cap.saturating_duration_since(start)))
}

/// Under a cap the child leads its own group, so the cap's kill reaches what it forked: #3466.
fn spawn_capped(mut cmd: Command, phase: &'static str) -> Result<std::process::Child, HostError> {
    if deadline_cap().is_some() {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    // The ledger's non-`lms` probes reuse this runner, so the error names the program: #1286.
    let program = cmd.get_program().to_string_lossy().into_owned();
    cmd.spawn().map_err(|e| HostError::CommandFailed {
        detail: if e.kind() == std::io::ErrorKind::NotFound && is_lms_program(&program) {
            // Only for `lms`: a missing telemetry probe is not an LM Studio problem.
            format!(
                "`{program}` was not found ({phase}). Install LM Studio and enable its \
                 command-line tool (`~/.lmstudio/bin/lms bootstrap`), or point darkmux at it: \
                 `darkmux config set lms_bin <path>`."
            )
        } else if e.kind() == std::io::ErrorKind::NotFound {
            format!("`{program}` was not found ({phase})")
        } else {
            format!("spawning `{program}` ({phase}): {e}")
        },
    })
}

fn kill_child(child: &mut std::process::Child) {
    if deadline_cap().is_some() {
        let _ = darkmux_types::child_registry::kill_group(child.id(), darkmux_types::child_registry::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait(); // reap — the kill must not leave a zombie
}

/// A program is LM Studio's CLI when it is `lms` or a path ending in it (an `lms_bin` override).
fn is_lms_program(program: &str) -> bool {
    std::path::Path::new(program).file_name().and_then(|f| f.to_str()) == Some("lms")
}

/// Spawn, poll and kill at the deadline, pipes drained concurrently: #1276.
/// Why `Instant`, not the wall clock (a sleeping host suspends the child too): #2479.
pub(crate) fn run_bounded(
    mut cmd: Command,
    phase: &'static str,
    deadline: Deadline,
    stdout_mode: StdoutMode,
) -> Result<BoundedRun, HostError> {
    // Every spawn pins its cwd: `lms` (Node) crashes when its inherited cwd was deleted: #1863, #2534.
    pin_cwd(&mut cmd);
    cmd.stdin(Stdio::null());
    cmd.stdout(match stdout_mode {
        StdoutMode::Null => Stdio::null(),
        StdoutMode::Capture => Stdio::piped(),
    });
    cmd.stderr(Stdio::piped());
    let mut child = spawn_capped(cmd, phase)?;
    let stdout_rx = spawn_drain(child.stdout.take());
    let stderr_rx = spawn_drain(child.stderr.take());
    let start = Instant::now();
    let bound = capped(deadline.0, start);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = collect_within(&stdout_rx, PIPE_GRACE);
                let stderr = collect_within(&stderr_rx, PIPE_GRACE);
                return Ok(BoundedRun { status, stdout, stderr });
            }
            Ok(None) => {
                let waited = start.elapsed();
                if waited >= bound {
                    kill_child(&mut child);
                    return Err(HostError::Timeout { phase, waited });
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(HostError::CommandFailed {
                    detail: format!("waiting on `lms {phase}`: {e}"),
                });
            }
        }
    }
}


/// An unmatched stderr is `CommandFailed` with the full detail, never a silent misclass.
fn classify_load_failure(stderr: &str, model_key: &str, detail: String) -> HostError {
    let lower = stderr.to_ascii_lowercase();
    const UNKNOWN_MODEL: &[&str] =
        &["cannot find a model", "no model found", "model not found", "no models found"];
    // Memory wordings only; a bare "insufficient" swept in permission and disk failures: #1139.
    const INSUFFICIENT_MEMORY: &[&str] =
        &["insufficient memory", "not enough memory", "out of memory", "requires more memory"];
    if UNKNOWN_MODEL.iter().any(|p| lower.contains(p)) {
        return HostError::UnknownModel { model_key: model_key.to_string() };
    }
    if INSUFFICIENT_MEMORY.iter().any(|p| lower.contains(p)) {
        return HostError::InsufficientResources { detail: stderr.trim().to_string() };
    }
    HostError::CommandFailed { detail: format!("`lms load` {detail}") }
}

/// "Not found" stderr is `NotResident` whatever the exit code (the CLI exits 0): #1279.
pub(crate) fn classify_unload_outcome(
    success: bool,
    stderr: &str,
    identifier: &str,
    exit_detail: &str,
) -> Option<HostError> {
    let lower = stderr.to_ascii_lowercase();
    const NOT_RESIDENT: &[&str] =
        &["no model", "not loaded", "not found", "no such model", "cannot find a model"];
    if NOT_RESIDENT.iter().any(|p| lower.contains(p)) {
        return Some(HostError::NotResident { identifier: identifier.to_string() });
    }
    if !success {
        return Some(HostError::CommandFailed { detail: format!("`lms unload` {exit_detail}") });
    }
    if lower.contains("error") {
        return Some(HostError::CommandFailed {
            detail: format!("`lms unload` exited 0 with error output: {}", stderr.trim()),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;


    #[test]
    fn resident_fact_reads_raw_size_bytes_not_display_string() {
        // `est_bytes` from the raw integer, never the display string.
        let v = json!({
            "identifier": "darkmux:gpt-oss-20b",
            "modelKey": "openai/gpt-oss-20b",
            "status": "idle",
            "size": "12.10 GB",
            "sizeBytes": 12_104_297_682u64,
            "contextLength": 32768
        });
        let f = resident_fact_from_json(&v);
        assert_eq!(f.identifier, "darkmux:gpt-oss-20b");
        assert_eq!(f.model_key, "openai/gpt-oss-20b");
        assert_eq!(f.ctx, 32768);
        assert_eq!(f.est_bytes, Some(12_104_297_682));
    }

    #[test]
    fn resident_fact_missing_size_bytes_is_none_not_zero() {
        // No raw bytes: the documented unknown, never a parsed-back number.
        let v = json!({
            "identifier": "x",
            "modelKey": "x",
            "size": "5.00 GB",
            "contextLength": 1000
        });
        assert_eq!(resident_fact_from_json(&v).est_bytes, None);
    }

    #[test]
    fn resident_fact_context_fallback_chain() {
        let primary = json!({"identifier": "a", "modelKey": "a", "contextLength": 68000});
        assert_eq!(resident_fact_from_json(&primary).ctx, 68000);
        let fallback = json!({"identifier": "a", "modelKey": "a", "context": 4096});
        assert_eq!(resident_fact_from_json(&fallback).ctx, 4096);
        let absent = json!({"identifier": "a", "modelKey": "a"});
        assert_eq!(resident_fact_from_json(&absent).ctx, 0, "unknown ctx compares as tiny (#1135 caution)");
    }

    #[test]
    fn resident_fact_parallel_reads_live_field_shape() {
        // Live-verified `"parallel":1`; a row missing it parses to 0 (unknown): #2772.
        let v = json!({
            "identifier": "darkmux:qwen3.6-35b-a3b-turboquant-mlx",
            "modelKey": "qwen3.6-35b-a3b-turboquant-mlx",
            "contextLength": 262144,
            "parallel": 1
        });
        assert_eq!(resident_fact_from_json(&v).parallel, 1);
        let absent = json!({"identifier": "a", "modelKey": "a"});
        assert_eq!(
            resident_fact_from_json(&absent).parallel,
            0,
            "missing parallel is unknown (0), not fabricated"
        );
    }

    #[test]
    fn resident_fact_model_key_fallback_chain() {
        let with_key = json!({"identifier": "i", "modelKey": "mk", "model": "m", "id": "d"});
        assert_eq!(resident_fact_from_json(&with_key).model_key, "mk");
        let with_model = json!({"identifier": "i", "model": "m", "id": "d"});
        assert_eq!(resident_fact_from_json(&with_model).model_key, "m");
        let id_only = json!({"id": "d"});
        let f = resident_fact_from_json(&id_only);
        assert_eq!(f.model_key, "d");
        assert_eq!(f.identifier, "d");
    }

    #[test]
    fn catalog_fact_requires_model_key_and_keeps_size_optional() {
        let catalog_fact = |row: serde_json::Value| catalog_facts(&[row], &[]).into_iter().next();
        assert_eq!(
            catalog_fact(json!({"modelKey": "qwen/qwen3-4b-2507", "sizeBytes": 2_500_000_000u64})),
            Some(CatalogFact {
                model_key: "qwen/qwen3-4b-2507".into(),
                size_bytes: Some(2_500_000_000)
            })
        );
        assert_eq!(
            catalog_fact(json!({"modelKey": "k"})),
            Some(CatalogFact { model_key: "k".into(), size_bytes: None })
        );
        assert_eq!(catalog_fact(json!({"sizeBytes": 5})), None);
    }


    #[test]
    fn load_stderr_unknown_model_shapes() {
        for stderr in [
            "Error: Cannot find a model matching the provided path (qwen3-4b-instruct-2507)",
            "No model found matching \"qwen3-4b-instruct-2507\"",
            "error: model not found",
        ] {
            assert_eq!(
                classify_load_failure(stderr, "qwen3-4b-instruct-2507", "exited with 1".into()),
                HostError::UnknownModel { model_key: "qwen3-4b-instruct-2507".into() },
                "stderr: {stderr}"
            );
        }
    }

    #[test]
    fn load_stderr_insufficient_memory_shapes() {
        for stderr in [
            "Error: insufficient memory to load this model",
            "error: not enough memory to load model at this context length",
            "Error: out of memory while allocating KV cache",
            "Error: this model requires more memory than is available",
        ] {
            let err = classify_load_failure(stderr, "m", "exited with 1".into());
            assert!(
                matches!(err, HostError::InsufficientResources { ref detail } if detail.contains(stderr.trim())),
                "stderr: {stderr} → {err:?}"
            );
        }
    }

    #[test]
    fn load_stderr_insufficient_without_memory_context_is_command_failed() {
        // Why: #1139.
        for stderr in [
            "Error: insufficient permissions to access the model directory",
            "Error: insufficient disk space to download this model",
            "Error: Insufficient system resources to load this model",
        ] {
            let err = classify_load_failure(
                stderr,
                "m",
                format!("exited with exit status: 1: {stderr}"),
            );
            assert!(
                matches!(err, HostError::CommandFailed { ref detail } if detail.contains(stderr)),
                "stderr: {stderr} → {err:?}"
            );
        }
    }

    #[test]
    fn load_stderr_unmatched_falls_through_to_command_failed_with_detail() {
        let err = classify_load_failure(
            "some novel failure wording",
            "m",
            "exited with exit status: 1: some novel failure wording".into(),
        );
        match err {
            HostError::CommandFailed { detail } => {
                assert!(detail.contains("novel failure wording"), "{detail}");
                assert!(detail.contains("`lms load`"), "{detail}");
            }
            other => panic!("expected CommandFailed, got {other:?}"),
        }
    }

    /// What the live `lms unload` emits for a non-resident identifier, with exit 0: #1279.
    const LIVE_NOT_FOUND_STDERR: &str = "Model Not Found\n\nCannot find a model with the identifier \"darkmux:m\".\n\nTo see a list of loaded models, run:\n\n    lms ps\n";

    #[test]
    fn unload_exit_zero_with_live_not_found_stderr_is_not_resident() {
        // Why: #1279.
        assert_eq!(
            classify_unload_outcome(true, LIVE_NOT_FOUND_STDERR, "darkmux:m", "exited with exit status: 0"),
            Some(HostError::NotResident { identifier: "darkmux:m".into() })
        );
    }

    #[test]
    fn unload_stderr_not_resident_shapes_regardless_of_exit_code() {
        for stderr in [
            "Error: No model found with identifier \"darkmux:m\"",
            "error: darkmux:m is not loaded",
            "Model \"darkmux:m\" not found",
            "Cannot find a model with the identifier \"darkmux:m\".",
        ] {
            for success in [true, false] {
                assert_eq!(
                    classify_unload_outcome(success, stderr, "darkmux:m", "exited"),
                    Some(HostError::NotResident { identifier: "darkmux:m".into() }),
                    "stderr: {stderr}, success: {success}"
                );
            }
        }
    }

    #[test]
    fn unload_exit_zero_clean_or_noise_stderr_is_success() {
        assert_eq!(classify_unload_outcome(true, "", "darkmux:m", "exited with exit status: 0"), None);
        assert_eq!(
            classify_unload_outcome(true, "Unloading darkmux:m...", "darkmux:m", "exited with exit status: 0"),
            None
        );
    }

    #[test]
    fn unload_exit_zero_with_error_shaped_stderr_is_command_failed() {
        let err = classify_unload_outcome(
            true,
            "Error: something novel exploded",
            "darkmux:m",
            "exited with exit status: 0",
        );
        assert!(
            matches!(err, Some(HostError::CommandFailed { ref detail }) if detail.contains("something novel exploded")),
            "{err:?}"
        );
    }

    #[test]
    fn unload_stderr_unmatched_nonzero_exit_falls_through_to_command_failed() {
        let err = classify_unload_outcome(
            false,
            "kaboom",
            "darkmux:m",
            "exited with exit status: 1: kaboom",
        );
        assert!(matches!(err, Some(HostError::CommandFailed { .. })), "{err:?}");
    }

    // Deadline tests against a stub `lms` via `LmsHost::with_bin`, so no env mutation (#1276).

    /// Exec'd once before its body is written: a fresh executable's first exec can take 30 s: #2976.
    #[cfg(unix)]
    fn write_stub(dir: &std::path::Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("lms-stub.sh");
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let warm = Command::new(&path).status().expect("warming the stub");
        assert!(warm.success(), "the no-op warm-up stub must exit 0");
        // `fs::write` truncates in place, keeping the warmed inode.
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        path
    }

    #[cfg(unix)]
    fn owned(identifier: &str) -> OwnedTarget {
        OwnedTarget::claim(identifier, None).expect("darkmux-namespaced")
    }

    /// The adapter returning before this path exists proves it did not wait the process out: #2976.
    #[cfg(unix)]
    fn outlives_marker(dir: &std::path::Path) -> std::path::PathBuf {
        dir.join("long-lived-process-finished")
    }

    #[cfg(unix)]
    #[test]
    fn load_deadline_kills_hung_child_and_returns_typed_timeout() {
        // Why: #1276. `( ... ) & wait` leaves a grandchild holding the stderr pipe, the worst shape.
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(dir.path(), &format!("(sleep 60; touch '{}') &\nwait", marker.display()));
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host
            .load("qwen/qwen3-4b-2507", "darkmux:qwen3-4b", 32768, Deadline(Duration::from_millis(200)))
            .unwrap_err();
        match err {
            HostError::Timeout { phase, waited } => {
                assert_eq!(phase, "load");
                assert!(waited >= Duration::from_millis(200), "waited {waited:?}");
            }
            other => panic!("expected Timeout, got {other:?}"),
        }
        assert!(!marker.exists(), "the child was killed at the deadline, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn unload_deadline_kills_hung_child_and_returns_typed_timeout() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(dir.path(), "sleep 30");
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host
            .unload(&owned("darkmux:m"), Deadline(Duration::from_millis(200)))
            .unwrap_err();
        assert!(
            matches!(err, HostError::Timeout { phase: "unload", .. }),
            "expected unload-phase Timeout, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_unknown_model_stderr_maps_through_real_spawn_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            "echo 'Error: Cannot find a model matching the provided path (bogus)' >&2\nexit 1",
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host
            .load("bogus", "darkmux:bogus", 4096, Deadline(Duration::from_secs(10)))
            .unwrap_err();
        assert_eq!(err, HostError::UnknownModel { model_key: "bogus".into() });
    }

    #[cfg(unix)]
    #[test]
    fn unload_not_resident_exit_zero_stderr_maps_through_real_spawn_path() {
        // Why: #1279.
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            "echo 'Model Not Found' >&2\necho >&2\necho 'Cannot find a model with the identifier \"darkmux:m\".' >&2\nexit 0",
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host.unload(&owned("darkmux:m"), Deadline(Duration::from_secs(10))).unwrap_err();
        assert_eq!(err, HostError::NotResident { identifier: "darkmux:m".into() });
    }

    #[cfg(unix)]
    #[test]
    fn unload_not_resident_nonzero_exit_still_classified() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            "echo 'Error: No model found with identifier \"darkmux:m\"' >&2\nexit 1",
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host.unload(&owned("darkmux:m"), Deadline(Duration::from_secs(10))).unwrap_err();
        assert_eq!(err, HostError::NotResident { identifier: "darkmux:m".into() });
    }

    #[cfg(unix)]
    #[test]
    fn exit_returns_promptly_even_when_grandchild_holds_stderr_open() {
        // A grandchild holds stderr open for 60 s; the call still returns within `PIPE_GRACE`: #1276.
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(
            dir.path(),
            &format!(
                "(sleep 60; touch '{}') &\necho 'Cannot find a model with the identifier \"darkmux:m\".' >&2\nexit 0",
                marker.display()
            ),
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host.unload(&owned("darkmux:m"), Deadline(Duration::from_secs(10))).unwrap_err();
        assert_eq!(err, HostError::NotResident { identifier: "darkmux:m".into() });
        assert!(!marker.exists(), "returned within the pipe grace, not on grandchild exit");
    }

    #[cfg(unix)]
    #[test]
    fn stderr_grace_is_total_bounded_under_chatty_grandchild() {
        // Why: #1276.
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(
            dir.path(),
            &format!(
                "( i=0; while [ $i -lt 600 ]; do echo tick >&2; sleep 0.1; i=$((i+1)); done; touch '{}' ) &\necho 'Cannot find a model with the identifier \"darkmux:m\".' >&2\nexit 0",
                marker.display()
            ),
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host.unload(&owned("darkmux:m"), Deadline(Duration::from_secs(10))).unwrap_err();
        assert_eq!(err, HostError::NotResident { identifier: "darkmux:m".into() });
        assert!(!marker.exists(), "total-bounded grace, not per-chunk quiet interval");
    }

    #[cfg(unix)]
    #[test]
    fn successful_load_reports_resolved_ctx_from_relist() {
        // Why: #1257.
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            r#"case "$1" in
  ps) echo '[{"identifier":"darkmux:qwen3-4b","modelKey":"qwen/qwen3-4b-2507","sizeBytes":2500000000,"contextLength":32768}]' ;;
  load) exit 0 ;;
esac"#,
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let report = host
            .load("qwen/qwen3-4b-2507", "darkmux:qwen3-4b", 32768, Deadline(Duration::from_secs(10)))
            .expect("stub load succeeds");
        assert_eq!(report.resolved_ctx, Some(32768));
    }

    /// Why: #1135.
    #[cfg(unix)]
    #[test]
    fn context_limit_reads_the_catalogs_max_context_for_the_name_lms_loads() {
        let dir = tempfile::TempDir::new().unwrap();
        let count = dir.path().join("ls-calls");
        let stub = write_stub(
            dir.path(),
            &format!(
                r#"case "$1" in
  ls) echo x >> '{}'; echo '[{{"modelKey":"m","path":"pub/m-GGUF","variants":["m@q4"],"maxContextLength":4096}},{{"modelKey":"n","maxContextLength":0}},{{"modelKey":"o"}}]' ;;
esac"#,
                count.display()
            ),
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        for name in ["m", "pub/m-GGUF", "m@q4"] {
            assert_eq!(host.context_limit(name), Some(4096), "{name}");
        }
        for name in ["n", "o", "absent"] {
            assert_eq!(host.context_limit(name), None, "{name}");
        }
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1, "one `lms ls`, its rows kept");

        let failing = write_stub(dir.path(), "exit 1");
        assert_eq!(LmsHost::with_bin(failing.to_string_lossy()).context_limit("m"), None, "a failed listing states none");
    }

    #[test]
    fn relist_bound_takes_remaining_budget_capped_at_list_bound() {
        // Why: #1276.
        let deadline = Deadline(Duration::from_secs(600));
        let list_bound = Duration::from_secs(30);
        assert_eq!(
            relist_bound(deadline, Duration::from_secs(10), list_bound),
            Deadline(Duration::from_secs(30)),
            "early in the window the adapter list bound binds"
        );
        assert_eq!(
            relist_bound(deadline, Duration::from_secs(590), list_bound),
            Deadline(Duration::from_secs(10)),
            "late in the window the remaining deadline budget binds"
        );
        assert_eq!(
            relist_bound(deadline, Duration::from_secs(700), list_bound),
            Deadline(Duration::ZERO),
            "a spent deadline expires the re-list immediately, never unbounded"
        );
    }

    #[cfg(unix)]
    #[test]
    fn load_succeeds_with_unknown_ctx_when_relist_wedges() {
        // Why: #1276. Slack timing: a tight load deadline flaked under parallel-suite load.
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(
            dir.path(),
            &format!(
                "case \"$1\" in\n  ps) (sleep 60; touch '{}') & wait ;;\n  load) exit 0 ;;\nesac",
                marker.display()
            ),
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy())
            .with_list_bound(Duration::from_millis(300));
        let report = host
            .load("qwen/qwen3-4b-2507", "darkmux:qwen3-4b", 32768, Deadline(Duration::from_secs(30)))
            .expect("the load succeeded; only provenance degraded");
        assert_eq!(report.resolved_ctx, None, "re-list timeout → unknown ctx, not a failure");
        assert!(!marker.exists(), "the re-list was killed at its bound, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn list_resident_wedged_ps_returns_typed_timeout_at_adapter_bound() {
        // Why: #1276.
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(dir.path(), &format!("(sleep 60; touch '{}') &\nwait", marker.display()));
        let mut host =
            LmsHost::with_bin(stub.to_string_lossy()).with_list_bound(Duration::from_millis(200));
        let err = host.list_resident().unwrap_err();
        assert!(matches!(err, HostError::Timeout { phase: "ps", .. }), "{err:?}");
        assert!(!marker.exists(), "the wedged `ps` was killed at the list bound, not waited out");
    }

    /// Why: #3508.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn arch_facts_reads_the_rows_the_catalog_just_listed() {
        let dir = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os("HOME");
        // SAFETY: #[serial]; restored below.
        unsafe { std::env::set_var("HOME", dir.path()) };
        let count = dir.path().join("ls-calls");
        let stub = write_stub(
            dir.path(),
            &format!("echo x >> '{}'\necho '[{{\"modelKey\":\"m\",\"path\":\"nowhere/m\",\"sizeBytes\":5}}]'", count.display()),
        );
        let calls = || std::fs::read_to_string(&count).map(|s| s.lines().count()).unwrap_or(0);
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        assert_eq!(host.list_catalog().unwrap().len(), 2, "its key and its path");
        let _ = host.arch_facts(&["m"]);
        assert_eq!(calls(), 1, "the catalog's rows are reused");
        let mut fresh = LmsHost::with_bin(stub.to_string_lossy());
        let _ = fresh.arch_facts(&["m"]);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("HOME", v),
                None => std::env::remove_var("HOME"),
            }
        }
        assert_eq!(calls(), 2, "with none listed, it lists");
    }

    #[cfg(unix)]
    #[test]
    fn list_catalog_wedged_ls_returns_typed_timeout_at_adapter_bound() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(dir.path(), "sleep 30");
        let mut host =
            LmsHost::with_bin(stub.to_string_lossy()).with_list_bound(Duration::from_millis(200));
        let err = host.list_catalog().unwrap_err();
        assert!(matches!(err, HostError::Timeout { phase: "ls", .. }), "{err:?}");
    }

    /// Why: #1135.
    #[cfg(unix)]
    #[test]
    fn context_limit_with_a_wedged_ls_states_none_at_the_adapter_bound() {
        let dir = tempfile::TempDir::new().unwrap();
        let marker = outlives_marker(dir.path());
        let stub = write_stub(dir.path(), &format!("(sleep 30; touch '{}') & wait", marker.display()));
        let mut host = LmsHost::with_bin(stub.to_string_lossy()).with_list_bound(Duration::from_millis(200));
        let started = Instant::now();
        assert_eq!(host.context_limit("m"), None, "a wedged listing states no limit");
        assert!(started.elapsed() < Duration::from_secs(10), "returned at the bound: {:?}", started.elapsed());
        assert!(!marker.exists(), "the listing was killed at its bound, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn list_resident_preserves_host_order_and_raw_bytes() {
        // Host order is decision-bearing: the adapter must not sort.
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            r#"case "$1" in
  ps) echo '[
    {"identifier":"zeta","modelKey":"zeta-model","sizeBytes":300,"contextLength":3000},
    {"identifier":"darkmux:alpha","modelKey":"alpha-model","sizeBytes":100,"contextLength":1000},
    {"identifier":"mid","modelKey":"mid-model","contextLength":2000}
  ]' ;;
esac"#,
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let residents = host.list_resident().expect("stub ps succeeds");
        assert_eq!(
            residents,
            vec![
                ResidentFact {
                    identifier: "zeta".into(),
                    model_key: "zeta-model".into(),
                    ctx: 3000,
                    est_bytes: Some(300),
                    parallel: 0,
                },
                ResidentFact {
                    identifier: "darkmux:alpha".into(),
                    model_key: "alpha-model".into(),
                    ctx: 1000,
                    est_bytes: Some(100),
                    parallel: 0,
                },
                ResidentFact {
                    identifier: "mid".into(),
                    model_key: "mid-model".into(),
                    ctx: 2000,
                    est_bytes: None,
                    parallel: 0,
                },
            ],
            "host-reported order preserved; raw sizeBytes carried; missing bytes = None"
        );
    }

    #[cfg(unix)]
    #[test]
    fn list_catalog_parses_ls_json() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(
            dir.path(),
            r#"case "$1" in
  ls) echo '[
    {"modelKey":"qwen/qwen3-4b-2507","sizeBytes":2500000000,"type":"llm"},
    {"modelKey":"mlx-community/qwen3.6-35b","type":"llm"},
    {"displayName":"keyless row is skipped"}
  ]' ;;
esac"#,
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let catalog = host.list_catalog().expect("stub ls succeeds");
        assert_eq!(
            catalog,
            vec![
                CatalogFact { model_key: "qwen/qwen3-4b-2507".into(), size_bytes: Some(2_500_000_000) },
                CatalogFact { model_key: "mlx-community/qwen3.6-35b".into(), size_bytes: None },
            ]
        );
    }

    /// Why: #3729. Every name `lms load` takes is priced, a variant by its own weights; the second listing is read only
    /// for a variant the row's size is not about.
    #[cfg(unix)]
    #[test]
    fn a_model_named_by_its_path_or_a_variant_is_priced_as_its_own_weights() {
        let dir = tempfile::TempDir::new().unwrap();
        let count = dir.path().join("variants-calls");
        let stub = write_stub(
            dir.path(),
            &format!(
                r#"case "$*" in
  "ls --json") echo '[
    {{"modelKey":"q/m","path":"q/M-4bit","sizeBytes":16,"variants":["q/m@4bit","q/m@8bit","q/m@6bit"],"selectedVariant":"q/m@4bit"}},
    {{"modelKey":"plain","path":"c/Plain","sizeBytes":5}}
  ]' ;;
  "ls --variants --json") echo x >> '{}'; echo '[{{"model":{{}},"variants":[{{"modelKey":"q/m@4bit","sizeBytes":16}},{{"modelKey":"q/m@8bit","sizeBytes":32}},{{"modelKey":"q/m@6bit"}}]}}]' ;;
esac"#,
                count.display()
            ),
        );
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let mut size = |name: &str| host.catalog_for(&[name]).unwrap().into_iter().find(|c| c.model_key == name).and_then(|c| c.size_bytes);
        assert_eq!(["q/m", "q/M-4bit", "q/m@4bit", "plain", "c/Plain"].map(&mut size), [Some(16), Some(16), Some(16), Some(5), Some(5)]);
        assert!(!count.exists(), "no second listing for a size the row states");
        assert_eq!(size("q/m@8bit"), Some(32), "never the selected variant's 16");
        assert_eq!(size("q/m@6bit"), None, "a variant with no stated size has none");
        assert_eq!(size("absent"), None);
        let catalog = host.catalog_for(&["q/m@8bit"]).unwrap();
        let figures = crate::model_ledger::LoadPricer::new(Default::default()).figures("q/m@8bit", 1000, Some(&catalog));
        assert!(figures.is_some(), "a load by variant gets a memory figure");
    }

    #[cfg(unix)]
    #[test]
    fn list_resident_command_failure_is_typed() {
        let dir = tempfile::TempDir::new().unwrap();
        let stub = write_stub(dir.path(), "echo 'lms exploded' >&2\nexit 1");
        let mut host = LmsHost::with_bin(stub.to_string_lossy());
        let err = host.list_resident().unwrap_err();
        match err {
            HostError::CommandFailed { detail } => assert!(detail.contains("lms exploded"), "{detail}"),
            other => panic!("expected CommandFailed, got {other:?}"),
        }
    }

    #[serial_test::serial]
    #[test]
    fn new_honors_env_bin() {
        // Env mutation, so serial: #661.
        let prev = std::env::var("DARKMUX_LMS_BIN").ok();
        unsafe { std::env::set_var("DARKMUX_LMS_BIN", "/custom/lms") };
        assert_eq!(LmsHost::new().bin, "/custom/lms");
        unsafe { std::env::remove_var("DARKMUX_LMS_BIN") };
        assert_eq!(LmsHost::new().bin, "lms");
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMS_BIN", v),
                None => std::env::remove_var("DARKMUX_LMS_BIN"),
            }
        }
    }

    #[test]
    fn a_missing_program_names_the_fix_not_the_errno() {
        let cmd = Command::new("/nonexistent/darkmux-test/lms");
        let Err(err) = run_bounded(cmd, "load", Deadline(Duration::from_secs(5)), StdoutMode::Null) else {
            panic!("a nonexistent program must not spawn")
        };
        let HostError::CommandFailed { detail } = err else { panic!("expected CommandFailed, got {err:?}") };
        assert!(detail.contains("was not found"), "{detail}");
        assert!(detail.contains("lms bootstrap"), "{detail}");
        assert!(detail.contains("`darkmux config set lms_bin <path>`"), "names the command: {detail}");
        assert!(!detail.contains("config.json"), "never a hand edit: {detail}");

        let cmd = Command::new("/nonexistent/darkmux-test/vm_stat");
        let Err(err) = run_bounded(cmd, "probe", Deadline(Duration::from_secs(5)), StdoutMode::Null) else {
            panic!("a nonexistent program must not spawn")
        };
        let HostError::CommandFailed { detail } = err else { panic!("expected CommandFailed, got {err:?}") };
        assert!(detail.contains("was not found"), "{detail}");
        assert!(!detail.contains("LM Studio"), "{detail}");
    }

    /// Why: #1863. Mutates the process cwd, so serial on the default key, shared with
    /// `profiles::darkmux_config_empty_falls_through`.
    #[cfg(unix)]
    #[serial_test::serial]
    #[test]
    fn run_bounded_survives_a_deleted_cwd() {
        let scratch = tempfile::TempDir::new().unwrap();
        let stub = write_stub(scratch.path(), "set -e\npwd >/dev/null\necho ok");

        let victim = tempfile::TempDir::new().unwrap();
        let victim_path = victim.path().to_path_buf();
        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&victim_path).unwrap();
        std::fs::remove_dir(&victim_path).unwrap();

        let cmd = Command::new(&stub);
        // Why: #2976. A hang guard, not the claim.
        let result = run_bounded(cmd, "test-cwd", Deadline(Duration::from_secs(60)), StdoutMode::Capture);

        // Restore first, so a failed assertion does not leave the binary in a deleted cwd.
        std::env::set_current_dir(&prev_cwd).unwrap();

        let run = result.expect("run_bounded must pin a cwd that survives the caller's deleted one");
        assert!(run.status.success(), "stub failed: {}", run.stderr);
        assert!(run.stdout.contains("ok"), "stdout={:?} stderr={:?}", run.stdout, run.stderr);
    }
}

