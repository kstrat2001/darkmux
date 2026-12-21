//! jq hook transforms: a pure record -> body function, given no authority; why jq, in-process: #2183.
//! Why a name deny-list, compile-only load and a per-rule orphan cap: #2187; the funs follow-up: #3895.

use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Why by name, not a smaller funs set (`halt` survives `base_funs()` alone): #2187.
const DENIED_FUN_NAMES: &[&str] = &[
    "env", "now", "halt", "halt_error",
    // A def and its native are both denied, or the native stays callable by its own name.
    "debug", "debug_empty", "stderr", "stderr_empty",
    "input_line_number", "input", "inputs", "$ENV",
];

/// Why denied defs are dropped too: jaq resolves every def eagerly (#2187).
fn registered_defs() -> impl Iterator<Item = jaq_core::load::parse::Def<&'static str>> {
    jaq_core::defs()
        .chain(jaq_std::defs())
        .chain(jaq_json::defs())
        .filter(|d| !DENIED_FUN_NAMES.contains(&d.name))
}

/// The one place natives are assembled, so no call site can bypass the deny-list (#2187).
fn registered_funs<D>() -> impl Iterator<Item = jaq_core::native::Fun<D>>
where
    D: for<'a> jaq_core::DataT<V<'a> = jaq_json::Val>,
{
    jaq_core::funs::<D>()
        .chain(jaq_std::funs::<D>())
        .chain(jaq_json::funs::<D>())
        .filter(|f| !DENIED_FUN_NAMES.contains(&f.0))
}

/// A NAME resolved inside the darkmux-owned adapters dir, never a path: #2183.
pub fn validate_adapter_name(name: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("hook adapter name is empty");
    }
    if name.contains('/') || name.contains('\\') {
        bail!(
            "hook adapter name `{name}` may not contain a path separator — it is a NAME \
             resolved inside the adapters dir, never a path"
        );
    }
    if name.split(['/', '\\']).any(|seg| seg == "..") {
        bail!("hook adapter name `{name}` may not contain `..`");
    }
    if Path::new(name).is_absolute() {
        bail!("hook adapter name `{name}` may not be an absolute path");
    }
    Ok(())
}

pub fn resolve_adapter_path(adapters_dir: &Path, name: &str) -> Result<PathBuf> {
    validate_adapter_name(name)?;
    Ok(adapters_dir.join(name))
}

/// Compiled at load, never run: #2187.
#[derive(Debug)]
pub struct LoadedAdapter {
    pub path: PathBuf,
    pub source: String,
    /// Printed by `darkmux doctor`, so a silently changed adapter is visible.
    pub short_hash: String,
}

/// A failure refuses only the rule naming this adapter. Never runs it: #2187.
pub fn load_adapter(adapters_dir: &Path, name: &str) -> Result<LoadedAdapter> {
    let path = resolve_adapter_path(adapters_dir, name)?;
    let source = std::fs::read_to_string(&path)
        .with_context(|| format!("reading hook adapter `{name}` at {}", path.display()))?;
    // Why bounded before it enters the error chain: #2187 (review round 2, CONSIDER 3).
    compile_filter(&source)
        .map_err(|e| anyhow!("{}", bounded_excerpt(&e)))
        .with_context(|| format!("hook adapter `{name}` failed to parse as a jq filter"))?;
    let short_hash = blake3::hash(source.as_bytes()).to_hex()[..16].to_string();
    Ok(LoadedAdapter { path, source, short_hash })
}

#[derive(Debug)]
pub enum TransformOutcome {
    Body(String),
    /// Terminal; bounded to a few hundred characters, so it is safe in `hook.failed`.
    Error(String),
    /// Why a retryable backoff, never a quarantine: #2187.
    Busy,
}

const MAX_ERROR_EXCERPT: usize = 500;

/// Why: #2187 (review, CONSIDER 6): a compile error's debug form carries the adapter source.
fn bounded_excerpt(s: &str) -> String {
    if s.chars().count() <= MAX_ERROR_EXCERPT {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(MAX_ERROR_EXCERPT).collect();
        format!("{truncated}... (truncated)")
    }
}

/// Parse and typecheck only; why never run here: #2187.
fn compile_filter(source: &str) -> std::result::Result<(), String> {
    use jaq_core::load::{Arena, File, Loader};
    use jaq_core::Compiler;

    let program = File { code: source, path: () };
    let defs = registered_defs();
    let funs = registered_funs::<jaq_core::data::JustLut<jaq_json::Val>>();
    let loader = Loader::new(defs);
    let arena = Arena::default();
    let modules = loader.load(&arena, program).map_err(|e| format!("{e:?}"))?;
    Compiler::default().with_funs(funs).compile(modules).map_err(|e| format!("{e:?}"))?;
    Ok(())
}

/// Exactly one output: a transform is a function, not a generator.
fn run_jq(source: &str, input_json: &str) -> std::result::Result<jaq_json::Val, String> {
    use jaq_core::{data, unwrap_valr, Compiler, Ctx, Vars};
    use jaq_core::load::{Arena, File, Loader};
    use jaq_json::{read, Val};

    let input =
        read::parse_single(input_json.as_bytes()).map_err(|e| format!("parsing record as JSON: {e:?}"))?;
    let program = File { code: source, path: () };
    let defs = registered_defs();
    let funs = registered_funs::<data::JustLut<Val>>();
    let loader = Loader::new(defs);
    let arena = Arena::default();
    let modules = loader.load(&arena, program).map_err(|e| format!("{e:?}"))?;
    let filter = Compiler::default()
        .with_funs(funs)
        .compile(modules)
        .map_err(|e| format!("{e:?}"))?;
    let ctx = Ctx::<data::JustLut<Val>>::new(&filter.lut, Vars::new([]));
    let mut out = filter.id.run((ctx, input)).map(unwrap_valr);
    let first = out.next();
    if out.next().is_some() {
        return Err("adapter produced more than one output value — a transform must yield exactly one".to_string());
    }
    match first {
        Some(Ok(v)) => Ok(v),
        Some(Err(e)) => Err(format!("{e}")),
        None => Err("adapter produced no output".to_string()),
    }
}

/// An object or a string becomes the body; any other shape is a terminal error.
fn val_to_body(v: &jaq_json::Val) -> std::result::Result<String, String> {
    if matches!(v, jaq_json::Val::Obj(_)) {
        return Ok(v.to_string());
    }
    if let Ok(bytes) = v.try_as_utf8_bytes_owned() {
        return String::from_utf8(bytes.as_ref().to_vec())
            .map_err(|e| format!("adapter produced a non-UTF-8 string result: {e}"));
    }
    Err(format!("adapter must produce a JSON object or a string — got {}", bounded_excerpt(&v.to_string())))
}

/// Why a cap on orphaned threads, and why small: #2187.
pub const MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE: u32 = 2;

/// Why a background thread and a shared per-rule orphan counter: #2187.
pub fn apply_transform(
    source: &str,
    record_line: &str,
    timeout: Duration,
    max_output_bytes: usize,
    orphan_count: &Arc<AtomicU32>,
) -> TransformOutcome {
    let source = source.to_string();
    let record_line = record_line.to_string();
    apply_with(
        move || run_jq(&source, &record_line).and_then(|v| val_to_body(&v)),
        timeout,
        max_output_bytes,
        orphan_count,
        &|_| {},
    )
}

/// The evaluation thread's lifecycle, shared with the caller.
const WORKER_RUNNING: u8 = 0;
/// The worker finished while the caller was still waiting.
const WORKER_DONE: u8 = 1;
/// The caller timed out first and counted the worker as orphaned.
const WORKER_ORPHANED: u8 = 2;

/// Why one compare-exchange decides who owns the orphan counter: #3895.
struct WorkerEnd {
    state: Arc<AtomicU8>,
    orphans: Arc<AtomicU32>,
}

impl Drop for WorkerEnd {
    fn drop(&mut self) {
        let finished_first = self
            .state
            .compare_exchange(WORKER_RUNNING, WORKER_DONE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if !finished_first {
            self.orphans.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// The counter is raised before the state flips, so the worker always finds the increment it undoes.
fn claim_orphan(state: &AtomicU8, orphans: &AtomicU32) -> bool {
    orphans.fetch_add(1, Ordering::AcqRel);
    let claimed = state
        .compare_exchange(WORKER_RUNNING, WORKER_ORPHANED, Ordering::AcqRel, Ordering::Acquire)
        .is_ok();
    if !claimed {
        orphans.fetch_sub(1, Ordering::AcqRel);
    }
    claimed
}

fn settle_body(result: Result<String, String>, max_output_bytes: usize) -> TransformOutcome {
    match result {
        Ok(body) if body.len() > max_output_bytes => TransformOutcome::Error(format!(
            "adapter output is {} bytes, over the {max_output_bytes}-byte cap",
            body.len()
        )),
        Ok(body) => TransformOutcome::Body(body),
        Err(e) => TransformOutcome::Error(bounded_excerpt(&e)),
    }
}

/// `on_timeout` exists so a test can finish the worker inside the timeout window.
fn apply_with<F>(
    compute: F,
    timeout: Duration,
    max_output_bytes: usize,
    orphan_count: &Arc<AtomicU32>,
    on_timeout: &dyn Fn(&AtomicU8),
) -> TransformOutcome
where
    F: FnOnce() -> Result<String, String> + Send + 'static,
{
    if orphan_count.load(Ordering::Acquire) >= MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE {
        return TransformOutcome::Busy;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let state = Arc::new(AtomicU8::new(WORKER_RUNNING));
    let end = WorkerEnd { state: state.clone(), orphans: orphan_count.clone() };
    let spawned = std::thread::Builder::new().name("hook-jq-transform".to_string()).spawn(move || {
        let _end = end;
        // The receiver outlives a finished-first worker, so this send only
        // fails after the caller has returned; the result is unwanted then.
        let _ = tx.send(compute());
    });
    if spawned.is_err() {
        return TransformOutcome::Error("failed to spawn jq evaluation thread".to_string());
    }
    let panicked = || TransformOutcome::Error("jq evaluation thread panicked".to_string());
    match rx.recv_timeout(timeout) {
        Ok(result) => settle_body(result, max_output_bytes),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panicked(),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            on_timeout(&state);
            // Orphaned, unless it finished in the window above.
            if claim_orphan(&state, orphan_count) {
                TransformOutcome::Error(format!("jq evaluation exceeded the {}ms wall-clock cap", timeout.as_millis()))
            } else {
                rx.try_recv().map_or_else(|_| panicked(), |result| settle_body(result, max_output_bytes))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_orphans() -> Arc<AtomicU32> {
        Arc::new(AtomicU32::new(0))
    }

    #[test]
    fn validate_adapter_name_refuses_traversal_and_absolute() {
        assert!(validate_adapter_name("jira-issue.jq").is_ok());
        assert!(validate_adapter_name("../secrets.jq").is_err());
        assert!(validate_adapter_name("a/../b.jq").is_err());
        assert!(validate_adapter_name("sub/dir.jq").is_err());
        assert!(validate_adapter_name("sub\\dir.jq").is_err());
        assert!(validate_adapter_name("/etc/passwd").is_err());
        assert!(validate_adapter_name("").is_err());
        assert!(validate_adapter_name("   ").is_err());
    }

    #[test]
    fn resolve_adapter_path_joins_inside_dir() {
        let dir = Path::new("/home/op/.darkmux/hooks/adapters");
        let p = resolve_adapter_path(dir, "jira-issue.jq").unwrap();
        assert_eq!(p, dir.join("jira-issue.jq"));
        assert!(resolve_adapter_path(dir, "../evil.jq").is_err());
    }

    #[test]
    fn apply_transform_object_becomes_body() {
        let record = r#"{"action":"dispatch.tool","payload":{"tool_name":"create_finding"}}"#;
        let out = apply_transform(
            r#"{summary: .payload.tool_name}"#,
            record,
            Duration::from_secs(5),
            1_048_576,
            &no_orphans(),
        );
        match out {
            TransformOutcome::Body(b) => {
                let v: serde_json::Value = serde_json::from_str(&b).unwrap();
                assert_eq!(v["summary"], "create_finding");
            }
            TransformOutcome::Error(e) => panic!("expected a body, got error: {e}"),
            TransformOutcome::Busy => panic!("expected a body, got Busy"),
        }
    }

    #[test]
    fn apply_transform_string_output_is_raw_body() {
        let out = apply_transform(r#""plain text body""#, "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        match out {
            TransformOutcome::Body(b) => assert_eq!(b, "plain text body"),
            TransformOutcome::Error(e) => panic!("expected a body, got error: {e}"),
            TransformOutcome::Busy => panic!("expected a body, got Busy"),
        }
    }

    #[test]
    fn apply_transform_non_object_non_string_is_terminal_error() {
        let out = apply_transform("42", "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        assert!(matches!(out, TransformOutcome::Error(_)));
        let out = apply_transform("null", "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        assert!(matches!(out, TransformOutcome::Error(_)));
        let out = apply_transform("[1,2,3]", "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        assert!(matches!(out, TransformOutcome::Error(_)));
    }

    #[test]
    fn apply_transform_jq_syntax_error_is_terminal() {
        let out = apply_transform("{{{{not valid jq", "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        assert!(matches!(out, TransformOutcome::Error(_)));
    }

    #[test]
    fn apply_transform_jq_runtime_error_is_terminal() {
        // `error` is jq's own explicit-failure builtin.
        let out = apply_transform(r#"error("boom")"#, "{}", Duration::from_secs(5), 1_048_576, &no_orphans());
        match out {
            TransformOutcome::Error(e) => assert!(e.contains("boom"), "expected the jq error text, got: {e}"),
            TransformOutcome::Body(b) => panic!("expected an error, got body: {b}"),
            TransformOutcome::Busy => panic!("expected an error, got Busy"),
        }
    }

    #[test]
    fn apply_transform_output_cap_fires() {
        let out = apply_transform(r#"{s: "x" * 100}"#, "{}", Duration::from_secs(5), 10, &no_orphans());
        match out {
            TransformOutcome::Error(e) => assert!(e.contains("cap"), "expected a cap-exceeded error, got: {e}"),
            TransformOutcome::Body(b) => panic!("expected the output cap to fire, got body of {} bytes", b.len()),
            TransformOutcome::Busy => panic!("expected an error, got Busy"),
        }
    }

    #[test]
    fn apply_transform_wall_clock_cap_fires() {
        // An unbounded jq recursion — the wall-clock cap must fire rather
        // than hang the test (or the drainer, in production).
        let out = apply_transform("def rec: rec; rec", "{}", Duration::from_millis(200), 1_048_576, &no_orphans());
        match out {
            TransformOutcome::Error(e) => assert!(e.contains("wall-clock"), "expected a wall-clock-cap error, got: {e}"),
            TransformOutcome::Body(b) => panic!("expected the wall-clock cap to fire, got body: {b}"),
            TransformOutcome::Busy => panic!("expected an error, got Busy"),
        }
    }

    fn wait_until(what: &str, cond: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::yield_now();
        }
    }

    /// Why: #3895.
    #[test]
    fn a_worker_finishing_in_the_timeout_window_leaves_no_orphan() {
        let orphans = no_orphans();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let out = apply_with(
            move || {
                go_rx.recv().unwrap();
                Ok("late body".to_string())
            },
            Duration::from_millis(30),
            1_048_576,
            &orphans,
            &|state| {
                go_tx.send(()).unwrap();
                wait_until("the worker to finish", || state.load(Ordering::Acquire) != WORKER_RUNNING);
            },
        );
        assert!(
            matches!(&out, TransformOutcome::Body(b) if b == "late body"),
            "a worker that won the race delivers its result: {out:?}"
        );
        assert_eq!(orphans.load(Ordering::Acquire), 0, "no orphan was left counted");
    }

    #[test]
    fn an_orphaned_worker_decrements_for_itself_on_return_and_on_panic() {
        for panics in [false, true] {
            let orphans = no_orphans();
            let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
            let out = apply_with(
                move || {
                    go_rx.recv().unwrap();
                    if panics {
                        panic!("injected worker panic");
                    }
                    Ok("unwanted".to_string())
                },
                Duration::from_millis(30),
                1_048_576,
                &orphans,
                &|_| {},
            );
            assert!(matches!(out, TransformOutcome::Error(ref m) if m.contains("wall-clock cap")), "{out:?}");
            assert_eq!(orphans.load(Ordering::Acquire), 1, "the orphan is counted while it runs");
            go_tx.send(()).unwrap();
            wait_until("the orphan to decrement itself", || orphans.load(Ordering::Acquire) == 0);
        }
    }

    #[test]
    fn orphan_cap_returns_busy_without_spawning_more_threads() {
        let orphans = no_orphans();
        // Two timeouts to fill the cap (MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE == 2).
        for _ in 0..MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE {
            let out = apply_transform("def rec: rec; rec", "{}", Duration::from_millis(100), 1_048_576, &orphans);
            assert!(matches!(out, TransformOutcome::Error(_)), "expected a timeout error to fill the cap");
        }
        assert_eq!(orphans.load(Ordering::Acquire), MAX_ORPHANED_TRANSFORM_THREADS_PER_RULE);
        // Busy, not another timeout error: the cap check's load-bearing assertion.
        let out = apply_transform("1", "{}", Duration::from_secs(5), 1_048_576, &orphans);
        assert!(matches!(out, TransformOutcome::Busy), "expected Busy once the per-rule orphan cap is full");
    }

    #[test]
    fn env_now_and_halt_are_denied_not_runnable() {
        // Every denied name, `$ENV`, and `try ... catch` over `env`: the tripwire if name resolution leaves compile time (#2187).
        for filter in [
            "{x: env}",
            "env.DARKMUX_SERVE_TOKEN",
            "{x: now}",
            "1, halt",
            "halt(0)",
            "halt_error",
            "halt_error(\"x\")",
            "debug",
            "debug(\"x\")",
            "stderr",
            "debug_empty",
            "stderr_empty",
            "input",
            "inputs",
            "input_line_number",
            "$ENV",
            "def myenv: env; myenv",
            "try env catch \"caught\"",
            "env?",
            "..|env?",
        ] {
            let out = apply_transform(filter, "{}", Duration::from_secs(2), 1_048_576, &no_orphans());
            match out {
                TransformOutcome::Error(_) => {}
                TransformOutcome::Body(b) => panic!("`{filter}` must be denied, got a BODY: {b}"),
                TransformOutcome::Busy => panic!("`{filter}` must be denied, got Busy"),
            }
        }
    }

    /// Why a snapshot of the registered names, updated only after a deny-list check: #2187 (CONSIDER 1).
    #[test]
    fn registered_native_name_set_matches_the_reviewed_snapshot() {
        let mut names: Vec<&'static str> =
            registered_funs::<jaq_core::data::JustLut<jaq_json::Val>>().map(|f| f.0).collect();
        names.sort_unstable();
        names.dedup();
        for denied in DENIED_FUN_NAMES {
            assert!(
                !names.contains(denied),
                "`{denied}` is on DENIED_FUN_NAMES but still present in the registered set — the filter regressed"
            );
        }
        // Loose on purpose: non-trivial, and holding a sample of the safe filters adapters need.
        assert!(names.len() > 50, "registered native set looks too small ({}) — check the funs chain", names.len());
        for expected in ["has", "todateiso8601", "matches", "ltrimstr", "trim", "escape_sh"] {
            assert!(names.contains(&expected), "expected ordinary filter `{expected}` to remain registered");
        }
    }

    #[test]
    fn compile_filter_never_executes_an_adapter_containing_halt() {
        // Why: #2187. Re-runs this test binary as a child that loads a `halt(7)` adapter and must survive.
        if let Ok(dir) = std::env::var("DARKMUX_HALT_PROBE_ADAPTER_DIR") {
            let _ = load_adapter(std::path::Path::new(&dir), "halts.jq");
            println!("SURVIVED");
            std::process::exit(0);
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("halts.jq"), "halt(7)").unwrap();
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(&exe)
            .arg("--exact")
            .arg("hook_transform::tests::compile_filter_never_executes_an_adapter_containing_halt")
            .arg("--nocapture")
            .env("DARKMUX_HALT_PROBE_ADAPTER_DIR", dir.path())
            .output()
            .expect("failed to re-exec test binary as the halt probe child");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "probe process did not survive load_adapter (a regression let `halt` execute): status={:?} stdout={stdout}",
            out.status
        );
        assert!(stdout.contains("SURVIVED"), "probe did not print the survival marker: {stdout}");
    }

    #[test]
    fn load_adapter_rejects_unparseable_filter() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.jq"), "{{{{not valid jq").unwrap();
        let err = load_adapter(dir.path(), "broken.jq").unwrap_err();
        assert!(format!("{err:#}").contains("failed to parse"), "got: {err:#}");
    }

    #[test]
    fn load_adapter_accepts_valid_filter_and_hashes_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.jq"), "{summary: .payload.tool_name}").unwrap();
        let loaded = load_adapter(dir.path(), "ok.jq").unwrap();
        assert_eq!(loaded.short_hash.len(), 16);
        assert!(loaded.short_hash.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn load_adapter_refuses_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_adapter(dir.path(), "nope.jq").is_err());
    }
}

#[cfg(test)]
mod mutation_probe {
    use super::*;

    /// Why: #2187 (MUST FIX 1).
    #[test]
    fn probe_env_leak_reviewer_repro() {
        std::env::set_var("DARKMUX_MUTATION_PROBE_SECRET", "SHOULD-NOT-LEAK");
        let out = apply_transform("{leak: env}", "{}", Duration::from_secs(2), 1_048_576, &Arc::new(AtomicU32::new(0)));
        if let TransformOutcome::Body(b) = out {
            panic!("LEAK CONFIRMED: {} bytes, contains secret: {}", b.len(), b.contains("SHOULD-NOT-LEAK"));
        }
        std::env::remove_var("DARKMUX_MUTATION_PROBE_SECRET");
    }

    /// Why: #2187 (MUST FIX 2).
    #[test]
    fn probe_load_adapter_never_executes_an_infinite_loop() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("loops.jq"), "def rec: rec; rec").unwrap();
        let dir_path = dir.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(load_adapter(&dir_path, "loops.jq"));
        });
        let result = rx.recv_timeout(Duration::from_secs(2)).expect("load_adapter must return promptly (compile-only)");
        assert!(result.is_ok(), "a recursive-but-well-formed filter must load fine (it just never terminates if RUN)");
    }
}
