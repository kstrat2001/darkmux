//! darkmux-runtime: one entry, [`main_with`], run by the `darkmux-runtime` binary and by
//! darkmux's hidden `runtime` subcommand, which behave identically: #3112.

use std::env;
use std::path::Path;
use std::process::ExitCode;

mod compaction;
mod cut_turn;
mod compaction_repeat;
mod cycle_detector;
mod detection;
mod failure_rate;
mod feedback;
mod interrupt;
mod json_repair;
mod key_order;
mod endpoint_relays;
mod lmstudio;
mod messages_dialect;
mod checkpoint;
mod loop_runner;
mod pace;
mod plain_text_tool_calls;
mod bounds;
mod budget_request;
mod reasoning_loop;
mod stream_gate;
mod tool_result_prune;
mod unproductive_compactions;
mod tools;
mod trajectory;
#[cfg(test)]
mod test_support;
#[cfg(test)]
mod usage_conformance;

use lmstudio::{LmStudioClient, Message};
use tools::Tool;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The runtime, given its arguments without the program name. Everything the process shows
/// the outside world comes from here; its callers add nothing: #3112.
pub fn main_with(args: &[String]) -> ExitCode {
    let subcommand = args.first().map(String::as_str);

    match subcommand {
        Some("--check") | Some("check") => run_check(),
        Some("--version") | Some("version") => {
            println!("darkmux-runtime {VERSION}");
            ExitCode::SUCCESS
        }
        Some("run") => run_dispatch(&args[1..]),
        Some(other) => {
            eprintln!("unknown subcommand: {other}");
            eprintln!("known: --check, --version, run");
            ExitCode::from(2)
        }
        None => {
            println!("darkmux-runtime {VERSION}");
            println!();
            println!("Usage:");
            println!("  darkmux-runtime --check");
            println!("  darkmux-runtime --version");
            println!("  darkmux-runtime run --model <id> --system <text> --prompt <text>");
            println!("    [--no-stream] [--json] [--allowed-tools csv]");
            println!("    [--compact-threshold-tokens N] [--compactor-model id]");
            println!("    [--compact-threshold-ratio 0.1-0.9] [--context-window N]");
            println!("    [--compactor-context-window N]");
            println!("    [--compactor-chat-url url] [--compactor-dialect d] [--compactor-auth-header-stdin]");
            println!("    [--compact-strategy narrative|structured-slot]");
            println!("    [--bail-after-compactions N]");
            println!();
            println!("Flags:");
            println!("  --json       Emit structured envelope on stdout (status to stderr).");
            println!("               Schema: {{ result, final_assistant, trajectory_path }}");
            ExitCode::SUCCESS
        }
    }
}

fn run_check() -> ExitCode {
    let mut all_ok = true;

    println!("darkmux-runtime {VERSION} — container environment check");
    println!();

    let root = tools::workspace::root();
    let workspace = root.as_path();
    let shown = workspace.display();
    if workspace.is_dir() {
        let writable = test_workspace_writable(workspace);
        if writable {
            println!("[ok]  {shown} exists and is writable");
        } else {
            println!("[!!]  {shown} exists but is NOT writable by this user");
            all_ok = false;
        }
    } else {
        println!("[!!]  {shown} does NOT exist (was the volume mounted?)");
        all_ok = false;
    }

    println!("[..]  effective USER env: {}", env::var("USER").unwrap_or("<unset>".into()));
    println!("[..]  PATH: {}", env::var("PATH").unwrap_or_default());

    println!();
    if all_ok {
        println!("phase 1 sanity: PASS");
        ExitCode::SUCCESS
    } else {
        println!("phase 1 sanity: one or more checks failed");
        ExitCode::from(1)
    }
}

fn test_workspace_writable(workspace: &Path) -> bool {
    let probe = workspace.join(".darkmux-runtime-write-probe");
    if std::fs::write(&probe, b"runtime write probe").is_err() {
        return false;
    }
    let _ = std::fs::remove_file(&probe);
    true
}

fn run_dispatch(args: &[String]) -> ExitCode {
    match prepare_dispatch(args) {
        Ok(dispatch) => dispatch.run(),
        Err(e) => e.exit(),
    }
}

struct Dispatch {
    args: RunArgs,
    model: String,
    initial_messages: Vec<Message>,
    resume_from: Option<checkpoint::RunCheckpoint>,
    /// Why: #2114.
    resumed_from: Option<darkmux_trajectory::ResumedFrom>,
    client: LmStudioClient,
    compactor_client: LmStudioClient,
    tools: Vec<Tool>,
}

/// The first refusal wins.
fn prepare_dispatch(argv: &[String]) -> Result<Dispatch, Refusal> {
    let mut args = parse_run_args(argv, std::env::var("DARKMUX_RESUME_CHECKPOINT").ok())?;
    let (model, prompt) = required_model_and_prompt(args.model.take(), args.prompt.take())?;
    // Contract 6: `--system` is sent byte for byte as the host hashed it; only the built-in
    // default is renamed. Why a user's message is renamed at a path boundary: #3112.
    let system_prompt = args.system.take().unwrap_or_else(|| tools::workspace::describing_root(&default_system_prompt()));
    let prompt = tools::workspace::naming_root(&prompt);

    // Why set before the loop starts: #2386.
    crate::tools::set_dispatch_context(args.execution_id.clone(), &prompt);

    let initial_messages = vec![
        Message::system(system_prompt),
        Message::user(prompt),
    ];

    // A missing or corrupt checkpoint fails loudly here, never a silent fresh start: #2114.
    let resume_from = load_resume_checkpoint(args.resume_checkpoint_path.as_deref())?;
    let resumed_from = args
        .resume_checkpoint_path
        .clone()
        .zip(resume_from.as_ref().map(|c| c.turns))
        .map(|(path, turn_index)| darkmux_trajectory::ResumedFrom {
            path,
            turn_index: u64::from(turn_index),
        });

    // The compactor never gets the brain's `--chat-url` or auth, except its own unmanaged
    // endpoint: #1187, #3207. Why auth comes over stdin, read once: #1187.
    let (client, compactor_client) = build_clients(std::mem::take(&mut args.endpoints))?;

    // Why this order, and why `Tool::Echo` is left out: #198.
    let full_catalog = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
    let tools = advertised_tools(&full_catalog, args.allowed_tools.as_deref());

    validate_resume(
        resume_from.as_ref(),
        args.resume_checkpoint_path.as_deref(),
        &tools,
        &initial_messages[0],
    )?;

    Ok(Dispatch {
        args,
        model,
        initial_messages,
        resume_from,
        resumed_from,
        client,
        compactor_client,
        tools,
    })
}

impl Dispatch {
    fn run(self) -> ExitCode {
        let Dispatch {
            args,
            model,
            initial_messages,
            resume_from,
            resumed_from,
            client,
            compactor_client,
            tools,
        } = self;
        print_dispatching_line(args.json_mode, &model);

        if let Err(e) = args.compaction.validate() {
            return e.exit();
        }

        // Why the advertised set is recorded: #2268.
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
        let request = loop_runner::request_settings(
            &client,
            args.max_tokens_per_call,
            args.reasoning_checkpoint_interval,
            args.generation_checkpoint_interval,
            args.max_stall_recoveries,
        );
        let mut traj = open_trajectory(&model, &initial_messages, &tool_names, request);

        let compaction_cfg = args.compaction.into_config();
        let response_format = response_format_for(args.response_schema.as_deref());
        args.bound_sources.stamp();
        let run_result = loop_runner::run_resumable(
            &client,
            &compactor_client,
            &model,
            initial_messages,
            &tools,
            &mut traj,
            args.streaming,
            &compaction_cfg,
            args.max_turns,
            args.max_tokens,
            args.max_tokens_per_call,
            args.reasoning_checkpoint_interval,
            args.generation_checkpoint_interval,
            args.max_stall_recoveries,
            args.feedback_templates,
            response_format,
            // Why the out-dir, not the workspace: #2114.
            &trajectory::out_base(),
            args.role_id.as_deref().unwrap_or_default(),
            resume_from,
        );

        let outcome = outcome_or_report(run_result);
        let result_str = result_str(outcome.as_ref());
        let wall_ms = close_trajectory(&mut traj, result_str, outcome.as_ref());

        match &outcome {
            Some(o) => print_success(o, args.json_mode, result_str, wall_ms, resumed_from),
            None => print_failure(args.json_mode, result_str, wall_ms, &model),
        }
        ExitCode::from(exit_status(outcome.as_ref()))
    }
}

/// Model-facing text (contract 6): never reworded.
fn default_system_prompt() -> String {
    "You are running inside the darkmux-runtime container. \
     You have access to six tools:\n\
     \n\
     - `echo`   — echoes its `text` argument back (sanity check)\n\
     - `bash`   — runs a bash command with cwd=/workspace; returns exit + stdout + stderr\n\
     - `read`   — reads from a file inside /workspace; requires offset (1-indexed start line) and limit (max lines; 0 = read entire file from offset to end). Prefer specifying a small limit when you only need a region — pair with `search` to find the right offset. For multiple reads in one turn, emit multiple `read` tool_calls in one assistant response.\n\
     - `write`  — writes a NEW file (or fully replaces one) inside /workspace\n\
     - `edit`   — applies one or more targeted patches in a single call (edits[] array; each entry replaces old_string with new_string against the current file state); prefer this over `write` for modifications, and batch related changes into one call's edits[] array rather than emitting many edit calls\n\
     - `search` — finds a literal substring pattern in a file or directory tree, returning `path:line:content` matches. Use this to LOCATE text (function names, imports, error strings) before reading or editing — much cheaper than reading whole files when you only need to find specific identifiers\n\
     \n\
     All file paths must resolve inside /workspace. Paths that escape \
     (via .. or symlinks or absolute paths outside /workspace) are \
     rejected by the runtime. Use tools as needed; stop when the task \
     is done."
        .into()
}

/// Parsed by hand, so the runtime has no clap dependency: #3235.
#[derive(Debug, Default)]
struct RunArgs {
    model: Option<String>,
    prompt: Option<String>,
    system: Option<String>,
    // `--resume` wins over the env var: #2114.
    resume_checkpoint_path: Option<String>,
    // Stamped into each checkpoint; the host refuses a resume under another role: #3894.
    role_id: Option<String>,
    // Why: #2386.
    execution_id: Option<String>,
    // Why: #1038.
    response_schema: Option<String>,
    endpoints: EndpointArgs,
    // Why streaming is the default: #205.
    streaming: bool,
    json_mode: bool,
    // The catalog is the capability surface: a tool not in it cannot be called: #341.
    allowed_tools: Option<Vec<String>>,
    compaction: CompactionArgs,
    // Why: #457.
    max_turns: Option<u32>,
    max_tokens: Option<u32>,
    // Why: #1221.
    max_tokens_per_call: Option<u32>,
    reasoning_checkpoint_interval: Option<u32>,
    // Why: #2171.
    generation_checkpoint_interval: Option<u32>,
    // Why: #2190.
    max_stall_recoveries: Option<u32>,
    bound_sources: BoundSourceArgs,
    // Why: #457.
    feedback_templates: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct CompactionArgs {
    // Why no env-var fallback: #368. Why one of `--context-window` or a threshold is required: #482.
    compact_threshold_tokens: Option<u32>,
    compactor_model: Option<String>,
    // Why: #2808.
    compactor_context_window: Option<u32>,
    // Why: #368.
    compact_threshold_ratio: Option<f32>,
    context_window: Option<u32>,
    // Why: #372.
    compact_strategy: Option<compaction::CompactionStrategy>,
    // Why: #377.
    bail_after_compactions: Option<u32>,
    // Why: #383.
    compactor_custom_instructions: Option<String>,
}

impl CompactionArgs {
    /// Why refuse, and why before `Trajectory::open`: #482.
    fn validate(&self) -> Result<(), Refusal> {
        compaction::validate_compaction_cli_inputs(
            self.compact_threshold_tokens,
            self.compact_threshold_ratio,
            self.context_window,
        )
        .map_err(|msg| Refusal::new(format!("error: {msg}")))
    }

    /// Why no env-var fallback: #368.
    fn into_config(self) -> compaction::CompactionConfig {
        let compaction_cfg = compaction::CompactionConfig::from_overrides_with_bail_and_custom(
            self.compact_threshold_tokens,
            self.compactor_model,
            self.compact_threshold_ratio,
            compaction::CompactionWindows {
                primary: self.context_window.map(compaction::PrimaryWindow),
                compactor: self.compactor_context_window.map(compaction::CompactorWindow),
            },
            self.compact_strategy,
            self.bail_after_compactions,
            self.compactor_custom_instructions,
        );
        // Why disclose a run with no compactor: #2571.
        if let Some(msg) = compaction::compactor_disclosure_message(&compaction_cfg) {
            eprintln!("{msg}");
        }
        compaction_cfg
    }
}

#[derive(Debug, Default)]
struct BoundSourceArgs {
    // Why: #2165.
    max_tokens_per_call_source: Option<String>,
    reasoning_checkpoint_interval_source: Option<String>,
    // Why: #2171.
    generation_checkpoint_interval_source: Option<String>,
}

impl BoundSourceArgs {
    /// Stamped once, before the loop starts: #2165.
    fn stamp(&self) {
        bounds::set_bound_sources(bounds::BoundSources {
            reasoning_checkpoint_interval: bounds::BoundSource::from_cli_str(
                self.reasoning_checkpoint_interval_source.as_deref().unwrap_or(""),
            ),
            max_tokens_per_call: bounds::BoundSource::from_cli_str(
                self.max_tokens_per_call_source.as_deref().unwrap_or(""),
            ),
            // Why: #2171.
            generation_checkpoint_interval: bounds::BoundSource::from_cli_str(
                self.generation_checkpoint_interval_source.as_deref().unwrap_or(""),
            ),
        });
    }
}

#[derive(Debug, Default)]
struct EndpointArgs {
    base_url: Option<String>,
    // Why a full URL: #1187.
    chat_url: Option<String>,
    // Why: #2902.
    dialect: Option<lmstudio::Dialect>,
    // Why: #3833.
    assistant_prefill: Option<cut_turn::AssistantPrefill>,
    // Why stdin, never a file, env var or argv, and the in-memory exposure it does not close:
    // #1187, #2481.
    auth_header_stdin: bool,
    // Why: #3207.
    compactor: CompactorEndpointArgs,
}

/// A dispatch refused before it starts. The check-in interval flags exit through
/// `std::process::exit(2)`; the exit code is the same.
#[derive(Debug, PartialEq)]
struct Refusal {
    message: String,
    process_exit: bool,
}

const PROCESS_EXIT_FLAGS: [&str; 4] = [
    "--reasoning-checkpoint-interval",
    "--reasoning-checkpoint-interval-source",
    "--generation-checkpoint-interval",
    "--generation-checkpoint-interval-source",
];

impl Refusal {
    fn new(message: String) -> Self {
        Refusal { message, process_exit: false }
    }

    fn refuse(flag: &str, message: String) -> Self {
        Refusal { message, process_exit: PROCESS_EXIT_FLAGS.contains(&flag) }
    }

    fn exit(self) -> ExitCode {
        eprintln!("{}", self.message);
        if self.process_exit {
            std::process::exit(2);
        }
        ExitCode::from(2)
    }
}

fn required<'a>(flag: &str, value: Option<&'a String>) -> Result<&'a String, Refusal> {
    value.ok_or_else(|| Refusal::refuse(flag, format!("{flag} requires a value")))
}

type TextSlot = fn(&mut RunArgs) -> &mut Option<String>;
type CountSlot = fn(&mut RunArgs) -> &mut Option<u32>;

/// A later repeat wins.
const TEXT_FLAGS: [(&str, TextSlot); 14] = [
    ("--model", |a| &mut a.model),
    ("--prompt", |a| &mut a.prompt),
    ("--system", |a| &mut a.system),
    ("--response-schema", |a| &mut a.response_schema),
    ("--base-url", |a| &mut a.endpoints.base_url),
    ("--chat-url", |a| &mut a.endpoints.chat_url),
    ("--resume", |a| &mut a.resume_checkpoint_path),
    ("--role-id", |a| &mut a.role_id),
    ("--execution-id", |a| &mut a.execution_id),
    ("--compactor-model", |a| &mut a.compaction.compactor_model),
    ("--compactor-custom-instructions", |a| &mut a.compaction.compactor_custom_instructions),
    ("--max-tokens-per-call-source", |a| &mut a.bound_sources.max_tokens_per_call_source),
    ("--reasoning-checkpoint-interval-source", |a| &mut a.bound_sources.reasoning_checkpoint_interval_source),
    ("--generation-checkpoint-interval-source", |a| &mut a.bound_sources.generation_checkpoint_interval_source),
];

const COUNT_FLAGS: [(&str, CountSlot, u32, &str); 10] = [
    ("--compact-threshold-tokens", |a| &mut a.compaction.compact_threshold_tokens, 0, "a positive integer"),
    ("--compactor-context-window", |a| &mut a.compaction.compactor_context_window, 0, "a positive integer"),
    ("--context-window", |a| &mut a.compaction.context_window, 0, "a positive integer"),
    ("--bail-after-compactions", |a| &mut a.compaction.bail_after_compactions, 0, "a positive integer"),
    ("--max-turns", |a| &mut a.max_turns, 0, "a positive integer"),
    ("--reasoning-checkpoint-interval", |a| &mut a.reasoning_checkpoint_interval, 1, "a positive integer"),
    ("--generation-checkpoint-interval", |a| &mut a.generation_checkpoint_interval, 1, "a positive integer"),
    ("--max-stall-recoveries", |a| &mut a.max_stall_recoveries, 0, "a non-negative integer"),
    ("--max-tokens-per-call", |a| &mut a.max_tokens_per_call, 0, "a positive integer"),
    ("--max-tokens", |a| &mut a.max_tokens, 0, "a positive integer"),
];

/// Refuses the first bad flag; [`RunArgs::take_model_and_prompt`] checks presence.
fn parse_run_args(args: &[String], resume_env: Option<String>) -> Result<RunArgs, Refusal> {
    let mut parsed =
        RunArgs { resume_checkpoint_path: resume_env, streaming: true, ..RunArgs::default() };
    let mut i = 0;
    while i < args.len() {
        i += parsed.apply(&args[i], args.get(i + 1))?;
    }
    Ok(parsed)
}

impl RunArgs {
    /// Returns how many arguments the flag consumed.
    fn apply(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        if let Some((_, slot)) = TEXT_FLAGS.iter().find(|(f, _)| *f == flag) {
            *slot(self) = Some(required(flag, value)?.clone());
            return Ok(2);
        }
        if let Some((_, slot, min, noun)) = COUNT_FLAGS.iter().find(|(f, ..)| *f == flag) {
            *slot(self) = Some(parse_count(flag, required(flag, value)?, *min, noun)?);
            return Ok(2);
        }
        self.apply_switch(flag).map_or_else(|| self.apply_special(flag, value), Ok)
    }

    fn apply_switch(&mut self, flag: &str) -> Option<usize> {
        match flag {
            "--auth-header-stdin" => self.endpoints.auth_header_stdin = true,
            "--no-stream" => self.streaming = false,
            "--json" => self.json_mode = true,
            _ => return None,
        }
        Some(1)
    }

    fn apply_special(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        match flag {
            "--prompt-file" => self.apply_prompt_file(flag, value),
            "--dialect" => self.apply_dialect(flag, value),
            "--assistant-prefill" => self.apply_assistant_prefill(flag, value),
            "--allowed-tools" => self.apply_allowed_tools(flag, value),
            "--compact-threshold-ratio" => self.apply_ratio(flag, value),
            "--compact-strategy" => self.apply_compact_strategy(flag, value),
            "--feedback-templates-json" => self.apply_feedback_templates(flag, value),
            other => self.apply_compactor_endpoint(other, value),
        }
    }

    // Why: #3207.
    fn apply_compactor_endpoint(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        match self.endpoints.compactor.parse(flag, value) {
            Ok(Some(consumed)) => Ok(consumed),
            Ok(None) => Err(Refusal::refuse(flag, format!("unknown flag: {flag}"))),
            Err(e) => Err(Refusal::refuse(flag, e)),
        }
    }

    fn apply_dialect(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        let v = required(flag, value)?;
        let dialect = lmstudio::Dialect::parse(v).ok_or_else(|| {
            Refusal::refuse(
                flag,
                format!("--dialect must be `chat-completions`, `chat-completions-max-tokens` or `messages` (got {v:?})"),
            )
        })?;
        self.endpoints.dialect = Some(dialect);
        Ok(2)
    }

    fn apply_assistant_prefill(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        let v = required(flag, value)?;
        let prefill = cut_turn::AssistantPrefill::parse(v).ok_or_else(|| {
            Refusal::refuse(flag, format!("--assistant-prefill must be `continues` or `restarts` (got {v:?})"))
        })?;
        self.endpoints.assistant_prefill = Some(prefill);
        Ok(2)
    }

    fn apply_ratio(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        self.compaction.compact_threshold_ratio = Some(parse_ratio(flag, required(flag, value)?)?);
        Ok(2)
    }

    fn apply_allowed_tools(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        let v = value.ok_or_else(|| {
            Refusal::refuse(flag, "--allowed-tools requires a comma-separated list".into())
        })?;
        self.allowed_tools = Some(parse_tool_list(v));
        Ok(2)
    }

    // Why a file, not argv: #386.
    fn apply_prompt_file(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        if self.prompt.is_some() {
            return Err(Refusal::refuse(
                flag,
                "--prompt and --prompt-file are mutually exclusive".into(),
            ));
        }
        let v = required(flag, value)?;
        let contents = std::fs::read_to_string(v)
            .map_err(|e| Refusal::refuse(flag, format!("--prompt-file {v}: {e}")))?;
        self.prompt = Some(contents);
        Ok(2)
    }

    fn apply_compact_strategy(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        let v = value.ok_or_else(|| {
            Refusal::refuse(
                flag,
                "--compact-strategy requires a value (`narrative` or `structured-slot`)".into(),
            )
        })?;
        let s = compaction::CompactionStrategy::from_cli_str(v)
            .map_err(|msg| Refusal::refuse(flag, format!("--compact-strategy: {msg}")))?;
        self.compaction.compact_strategy = Some(s);
        Ok(2)
    }

    /// Bad JSON warns and keeps whatever was set before.
    fn apply_feedback_templates(&mut self, flag: &str, value: Option<&String>) -> Result<usize, Refusal> {
        let v = value.ok_or_else(|| {
            Refusal::refuse(flag, "--feedback-templates-json requires a JSON-string value".into())
        })?;
        match serde_json::from_str::<std::collections::BTreeMap<String, String>>(v) {
            Ok(map) => self.feedback_templates = map,
            Err(e) => eprintln!(
                "--feedback-templates-json failed to parse: {e}. \
                 Expected JSON object of {{signal_kind: template_string}}. \
                 Ignoring; runtime will use defaults. (#457 Step 2)"
            ),
        }
        Ok(2)
    }
}

fn parse_count(flag: &str, v: &str, min: u32, noun: &str) -> Result<u32, Refusal> {
    v.parse::<u32>()
        .ok()
        .filter(|n| *n >= min)
        .ok_or_else(|| Refusal::refuse(flag, format!("{flag} requires {noun} (got: {v})")))
}

/// `--model` is checked first.
fn required_model_and_prompt(
    model: Option<String>,
    prompt: Option<String>,
) -> Result<(String, String), Refusal> {
    let model = model
        .ok_or_else(|| Refusal::new("--model is required (e.g. darkmux:qwen3.6-35b-a3b-turboquant-mlx)".into()))?;
    let prompt = prompt.ok_or_else(|| Refusal::new("--prompt is required".into()))?;
    Ok((model, prompt))
}

/// Refuses a cross-role or cross-prompt resume; not a same-role forgery: #2114. The full
/// accounting is on `checkpoint::validate_for_resume`.
fn validate_resume(
    resume_from: Option<&checkpoint::RunCheckpoint>,
    resume_checkpoint_path: Option<&str>,
    tools: &[Tool],
    fresh_system: &Message,
) -> Result<(), Refusal> {
    let Some(checkpoint) = resume_from else { return Ok(()) };
    let allowed_tool_names: Vec<&str> = tools.iter().map(|t| t.name()).collect();
    let fresh_system_message = fresh_system.content.as_deref().unwrap_or("");
    checkpoint::validate_for_resume(checkpoint, &allowed_tool_names, fresh_system_message)
        .map_err(|e| Refusal::new(format!("--resume {}: {e:#}", resume_checkpoint_path.unwrap_or(""))))
}

fn print_dispatching_line(json_mode: bool, model: &str) {
    if json_mode {
        eprintln!("dispatching to model: {model}");
    } else {
        println!("dispatching to model: {model}");
        println!();
    }
}

/// A missing or corrupt checkpoint is refused, never a silent fresh start: #2114.
fn load_resume_checkpoint(path: Option<&str>) -> Result<Option<checkpoint::RunCheckpoint>, Refusal> {
    path.map(|path| {
        checkpoint::read_checkpoint(Path::new(path))
            .map_err(|e| Refusal::new(format!("--resume {path}: {e:#}")))
    })
    .transpose()
}

fn parse_ratio(flag: &str, v: &str) -> Result<f32, Refusal> {
    let f = v.parse::<f32>().map_err(|_| {
        Refusal::refuse(flag, format!("--compact-threshold-ratio requires a fraction in 0.1-0.9 (got: {v})"))
    })?;
    if !(0.1..=0.9).contains(&f) {
        return Err(Refusal::refuse(
            flag,
            format!("--compact-threshold-ratio must be in range 0.1-0.9 (got: {f})"),
        ));
    }
    Ok(f)
}

fn parse_tool_list(v: &str) -> Vec<String> {
    v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Why the out-dir, separate from /workspace: #611.
fn open_trajectory(
    model: &str,
    initial_messages: &[Message],
    tool_names: &[&str],
    request: darkmux_trajectory::RequestSettings,
) -> trajectory::Trajectory {
    let mut traj = trajectory::Trajectory::open(&trajectory::out_base());
    // Why: #3014.
    interrupt::install_for(&traj);
    let system_chars = initial_messages[0].content.as_deref().map(str::len).unwrap_or(0);
    let prompt_chars = initial_messages[1].content.as_deref().map(str::len).unwrap_or(0);
    traj.append_dispatch_start(model, system_chars, prompt_chars, tool_names, Some(request));
    traj
}

/// Why `strict: true`, unlike the compactor's schema; do not unify the two: #1038, #1040.
fn response_format_for(response_schema: Option<&str>) -> Option<serde_json::Value> {
    response_schema.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).map(|schema| {
        serde_json::json!({
            "type": "json_schema",
            "json_schema": { "name": "role_output", "strict": true, "schema": schema }
        })
    })
}

fn outcome_or_report(
    run_result: anyhow::Result<loop_runner::LoopOutcome>,
) -> Option<loop_runner::LoopOutcome> {
    match run_result {
        Ok(o) => Some(o),
        Err(e) => {
            eprintln!("dispatch failed: {e:#}");
            None
        }
    }
}

/// Why a typed result, not an `Err`: #325.
fn result_str(outcome: Option<&loop_runner::LoopOutcome>) -> &'static str {
    match outcome {
        Some(o) => match o.terminal_reason {
            loop_runner::TerminalReason::Stop => "stop",
            loop_runner::TerminalReason::MaxTurns => "max_turns",
            // One mapping for the envelope and the trajectory event: #2190.
            loop_runner::TerminalReason::EscalationTriggered(reason) => {
                loop_runner::escalation_reason_str(reason)
            }
        },
        None => "error",
    }
}

/// Every count is already in the trajectory; nothing here restates a total.
fn close_trajectory(
    traj: &mut trajectory::Trajectory,
    result_str: &str,
    outcome: Option<&loop_runner::LoopOutcome>,
) -> u128 {
    let wall_ms = traj.elapsed_ms();
    traj.append_dispatch_complete(result_str, wall_ms, outcome.map(|o| o.turn_delay_effective_ms));
    wall_ms
}

/// Why the loop's answer, not the last assistant message: #1221.
fn final_assistant(o: &loop_runner::LoopOutcome) -> String {
    o.final_answer
        .clone()
        .filter(|a| !a.trim().is_empty())
        .or_else(|| {
            o.messages
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .and_then(|m| m.content.clone())
        })
        .unwrap_or_else(|| "<empty>".into())
}

fn print_success(
    o: &loop_runner::LoopOutcome,
    json_mode: bool,
    result_str: &str,
    wall_ms: u128,
    resumed_from: Option<darkmux_trajectory::ResumedFrom>,
) {
    let final_assistant = final_assistant(o);
    if json_mode {
        let mut envelope = build_json_envelope(result_str, Some(&final_assistant));
        // Why: #799.
        envelope.failed_tool_invocations = Some(o.failed_to_run.clone());
        // Why: #2114.
        envelope.resumed_from = resumed_from;
        println!("{}", serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".into()));
    } else {
        println!("--- final assistant message ---");
        println!("{final_assistant}");
        println!();
        print_run_summary(result_str, wall_ms);
    }
}

fn print_failure(json_mode: bool, result_str: &str, wall_ms: u128, model: &str) {
    if json_mode {
        let envelope = build_json_envelope("error", None);
        println!("{}", serde_json::to_string(&envelope).unwrap_or_else(|_| "{}".into()));
    } else {
        // Why: #905.
        println!("--- dispatch failed ---");
        println!("model:  {model}");
        print_run_summary(result_str, wall_ms);
    }
}

/// A `max_turns` exit is 0.
fn exit_status(outcome: Option<&loop_runner::LoopOutcome>) -> u8 {
    match outcome {
        None => 1,
        Some(o) if matches!(o.terminal_reason, loop_runner::TerminalReason::EscalationTriggered(_)) => 1,
        Some(_) => 0,
    }
}

/// Carries no counts: the host folds the trajectory, so no second tally can disagree: #3894.
fn build_json_envelope(result: &str, final_assistant: Option<&str>) -> darkmux_trajectory::RuntimeEnvelope {
    darkmux_trajectory::RuntimeEnvelope {
        result: Some(result.to_string()),
        final_assistant: final_assistant.map(str::to_string),
        trajectory_path: Some(
            darkmux_trajectory::trajectory_path(&trajectory::out_base()).display().to_string(),
        ),
        failed_tool_invocations: None,
        resumed_from: None,
    }
}

fn print_run_summary(result: &str, wall_ms: u128) {
    let fold = darkmux_trajectory::TrajectoryFold::from_path(&darkmux_trajectory::trajectory_path(
        &trajectory::out_base(),
    ));
    println!("--- run ---");
    println!("result:            {result}");
    println!("turns:             {}", fold.turns());
    println!("compactions:       {}", fold.compactions());
    println!("prompt tokens:     {}", fold.tokens.prompt);
    println!("completion tokens: {}", fold.tokens.completion);
    // Why only when reported, and no gloss: #1444.
    if let Some(rt) = fold.tokens.reasoning {
        println!("reasoning tokens:  {rt}");
    }
    if let Some(ct) = fold.tokens.cached {
        println!("cached tokens:     {ct}");
    }
    println!("rest:              {}ms over {} rest(s)", fold.rest_ms(), fold.rest_count());
    println!("wall:              {wall_ms}ms");
}

/// The compactor never gets the brain's `--chat-url` or auth: #1187, #3207.
fn build_client(
    base_url: Option<&str>,
    chat_url: Option<String>,
    dialect: Option<lmstudio::Dialect>,
    auth: AuthHeaders,
) -> LmStudioClient {
    let mut client = match base_url {
        Some(url) => LmStudioClient::with_base_url(url),
        None => LmStudioClient::new(),
    };
    if let Some(url) = chat_url {
        client = client.with_chat_url(url);
    }
    if let Some(d) = dialect {
        client = client.with_dialect(d);
    }
    for (h, v) in auth {
        client = client.with_auth_header(h, v);
    }
    client
}

fn build_clients(endpoints: EndpointArgs) -> Result<(LmStudioClient, LmStudioClient), Refusal> {
    let EndpointArgs { base_url, chat_url, dialect, assistant_prefill, auth_header_stdin, compactor } = endpoints;
    let stdin_auth =
        read_stdin_auth(auth_header_stdin, compactor.auth_stdin).map_err(Refusal::new)?;
    let compactor_client = build_client(
        base_url.as_deref(),
        compactor.chat_url,
        compactor.dialect,
        stdin_auth.compactor,
    );
    // Why the brain's only: #3833.
    let client = build_client(base_url.as_deref(), chat_url, dialect, stdin_auth.brain)
        .with_assistant_prefill(assistant_prefill.unwrap_or_default());
    Ok((client, compactor_client))
}

/// Why: #3207.
#[derive(Debug, Default, PartialEq)]
struct CompactorEndpointArgs {
    chat_url: Option<String>,
    dialect: Option<lmstudio::Dialect>,
    auth_stdin: bool,
}

impl CompactorEndpointArgs {
    /// `Ok(None)`: not one of these flags.
    fn parse(&mut self, flag: &str, value: Option<&String>) -> Result<Option<usize>, String> {
        let needs_value = || value.cloned().ok_or_else(|| format!("{flag} requires a value"));
        match flag {
            "--compactor-chat-url" => self.chat_url = Some(needs_value()?),
            "--compactor-dialect" => {
                let v = needs_value()?;
                self.dialect = Some(lmstudio::Dialect::parse(&v).ok_or_else(|| {
                    format!("{flag} must be `chat-completions`, `chat-completions-max-tokens` or `messages` (got {v:?})")
                })?);
            }
            "--compactor-auth-header-stdin" => {
                self.auth_stdin = true;
                return Ok(Some(1));
            }
            _ => return Ok(None),
        }
        Ok(Some(2))
    }
}

/// Why: #1187, #3207.
#[derive(Debug, Default, PartialEq)]
struct StdinAuth {
    brain: AuthHeaders,
    compactor: AuthHeaders,
}

/// Each header's name and secret value.
type AuthHeaders = Vec<(String, String)>;

/// Reads stdin once, and only when a flag asks for a header on it: #1187.
fn read_stdin_auth(brain: bool, compactor: bool) -> Result<StdinAuth, String> {
    if !(brain || compactor) {
        return Ok(StdinAuth::default());
    }
    let mut contents = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut contents)
        .map_err(|e| format!("--auth-header-stdin: {e}"))?;
    stdin_auth_from(&contents, brain, compactor)
}

fn stdin_auth_from(contents: &str, brain: bool, compactor: bool) -> Result<StdinAuth, String> {
    Ok(StdinAuth {
        brain: brain
            .then(|| parse_auth_header_json(contents).map_err(|e| format!("--auth-header-stdin: {e}")))
            .transpose()?
            .unwrap_or_default(),
        compactor: compactor
            .then(|| parse_compactor_auth_header_json(contents).map_err(|e| format!("--compactor-auth-header-stdin: {e}")))
            .transpose()?
            .unwrap_or_default(),
    })
}

/// Why: #3207.
fn parse_compactor_auth_header_json(contents: &str) -> Result<AuthHeaders, String> {
    let v: serde_json::Value =
        serde_json::from_str(contents).map_err(|e| format!("invalid JSON: {e}"))?;
    auth_headers_of(v.get("compactor"))
        .ok_or_else(|| "expected {\"compactor\": {\"header\": \"...\", \"value\": \"...\"}}".to_string())
}

fn parse_auth_header_json(contents: &str) -> Result<AuthHeaders, String> {
    let v: serde_json::Value =
        serde_json::from_str(contents).map_err(|e| format!("invalid JSON: {e}"))?;
    auth_headers_of(Some(&v)).ok_or_else(|| "expected {\"header\": \"...\", \"value\": \"...\"}".to_string())
}

/// A header, and the one under `also` when a second is sent beside it. Why: #3793.
fn auth_headers_of(v: Option<&serde_json::Value>) -> Option<AuthHeaders> {
    let text = |key: &str| v?.get(key)?.as_str().map(str::to_string);
    let mut headers = vec![(text("header")?, text("value")?)];
    if let Some(also) = v?.get("also") {
        headers.extend(auth_headers_of(Some(also))?);
    }
    Some(headers)
}

/// Why an allow-list is enforced here: #341. Why an allowed name outside the catalog is
/// still advertised: #2268.
fn advertised_tools(full_catalog: &[Tool], allowed: Option<&[String]>) -> Vec<Tool> {
    let mut tools = filter_tools_by_allowed(full_catalog, allowed);
    if let Some(names) = allowed {
        for name in names {
            if tools.iter().any(|t| t.name() == name) {
                continue;
            }
            match Tool::from_name(name) {
                Some(t) => tools.push(t),
                None => eprintln!(
                    "darkmux-runtime: --allowed-tools names `{name}`, which is not a tool this \
                     runtime knows; ignoring it (known: {})",
                    Tool::ALL.iter().map(|t| t.name()).collect::<Vec<_>>().join(", ")
                ),
            }
        }
    }
    tools
}

fn filter_tools_by_allowed(tools: &[Tool], allowed: Option<&[String]>) -> Vec<Tool> {
    match allowed {
        None => tools.to_vec(),
        Some(names) => tools
            .iter()
            .filter(|t| names.iter().any(|n| n == t.name()))
            .copied()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn filter_tools_allowed_none_returns_full_catalog() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let result = filter_tools_by_allowed(&full, None);
        assert_eq!(result.len(), 5);
    }

    #[test]
    fn filter_tools_allowed_subset_returns_only_those_tools() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let allow: Vec<String> = vec!["read".into(), "search".into(), "bash".into()];
        let result = filter_tools_by_allowed(&full, Some(&allow));
        assert_eq!(result.len(), 3, "expected 3 tools after filter, got {result:?}");
        assert!(
            !result.iter().any(|t| matches!(t, Tool::Edit | Tool::Write)),
            "filtered catalog must NOT include Edit or Write; got {result:?}"
        );
    }

    // Why: #2268.
    #[test]
    fn every_named_tool_is_advertised_when_the_allow_list_names_it() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        for t in Tool::ALL {
            let allow = vec![t.name().to_string()];
            let out = advertised_tools(&full, Some(&allow));
            assert!(
                out.iter().any(|x| x.name() == t.name()),
                "`{}` is named by --allowed-tools but was not advertised: {:?}",
                t.name(),
                out.iter().map(|x| x.name()).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn advertised_tools_keeps_catalog_order_then_appends_extras_in_allow_order() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        // Catalog members in catalog order, then the extra: #2268.
        let allow: Vec<String> = ["read", "search", "bash", "create_finding"].iter().map(|s| s.to_string()).collect();
        let names: Vec<&str> = advertised_tools(&full, Some(&allow)).iter().map(|t| t.name()).collect();
        assert_eq!(names, vec!["search", "read", "bash", "create_finding"]);
        let allow2: Vec<String> = ["create_finding", "bash", "read", "search"].iter().map(|s| s.to_string()).collect();
        let names2: Vec<&str> = advertised_tools(&full, Some(&allow2)).iter().map(|t| t.name()).collect();
        assert_eq!(names2, names);
    }

    #[test]
    fn advertised_tools_none_is_the_full_catalog_and_never_adds_create_finding() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let out = advertised_tools(&full, None);
        assert_eq!(out.len(), 5);
        assert!(!out.iter().any(|t| matches!(t, Tool::CreateFinding)), "an empty palette must not expose create_finding");
    }

    #[test]
    fn advertised_tools_ignores_an_unknown_name_and_dedupes() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let allow: Vec<String> = ["read", "not_a_tool", "read", "create_finding", "create_finding"].iter().map(|s| s.to_string()).collect();
        let names: Vec<&str> = advertised_tools(&full, Some(&allow)).iter().map(|t| t.name()).collect();
        assert_eq!(names, vec!["read", "create_finding"]);
    }

    #[test]
    fn filter_tools_allowed_empty_list_returns_nothing() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let allow: Vec<String> = vec![];
        let result = filter_tools_by_allowed(&full, Some(&allow));
        assert_eq!(
            result.len(),
            0,
            "empty allowed-list → empty filtered catalog; got {result:?}"
        );
    }

    #[test]
    fn filter_tools_allowed_unknown_names_silently_dropped() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let allow: Vec<String> = vec!["nonexistent".into(), "made-up-tool".into()];
        let result = filter_tools_by_allowed(&full, Some(&allow));
        assert_eq!(
            result.len(),
            0,
            "unknown tool names must not match anything; got {result:?}"
        );
    }

    #[test]
    fn filter_tools_allowed_preserves_input_order() {
        let full = [Tool::Search, Tool::Read, Tool::Edit, Tool::Write, Tool::Bash];
        let allow: Vec<String> = vec!["bash".into(), "read".into()];
        let result = filter_tools_by_allowed(&full, Some(&allow));
        // The catalog order is the contract: #198.
        assert_eq!(result.len(), 2);
        assert!(matches!(result[0], Tool::Read));
        assert!(matches!(result[1], Tool::Bash));
    }


    /// Why: #3207.
    #[test]
    fn the_compactor_header_is_read_from_its_own_key_in_the_stdin_blob() {
        let both = r#"{"header":"api-key","value":"brain","compactor":{"header":"Authorization","value":"Bearer util"}}"#;
        assert_eq!(parse_auth_header_json(both).unwrap(), [("api-key".to_string(), "brain".to_string())]);
        assert_eq!(
            parse_compactor_auth_header_json(both).unwrap(),
            [("Authorization".to_string(), "Bearer util".to_string())]
        );
        let only = r#"{"compactor":{"header":"api-key","value":"util"}}"#;
        assert_eq!(parse_compactor_auth_header_json(only).unwrap(), [("api-key".to_string(), "util".to_string())]);
        assert!(parse_auth_header_json(only).is_err(), "no brain header in a compactor-only blob");
        assert!(parse_compactor_auth_header_json(r#"{"header":"h","value":"v"}"#).is_err());
    }

    #[test]
    fn the_compactor_endpoint_flags_parse_on_their_own() {
        let mut c = CompactorEndpointArgs::default();
        let url = "http://host.docker.internal:8080/v1/chat/completions".to_string();
        assert_eq!(c.parse("--compactor-chat-url", Some(&url)), Ok(Some(2)));
        assert_eq!(c.parse("--compactor-dialect", Some(&"chat-completions-max-tokens".to_string())), Ok(Some(2)));
        assert_eq!(c.parse("--compactor-auth-header-stdin", None), Ok(Some(1)));
        assert_eq!(
            c,
            CompactorEndpointArgs {
                chat_url: Some(url),
                dialect: Some(lmstudio::Dialect::ChatCompletionsMaxTokens),
                auth_stdin: true
            }
        );
        assert_eq!(c.parse("--chat-url", Some(&"x".to_string())), Ok(None), "the brain's flag is not the compactor's");
        assert!(c.parse("--compactor-dialect", Some(&"nope".to_string())).unwrap_err().contains("must be"));
        assert!(c.parse("--compactor-chat-url", None).unwrap_err().contains("requires a value"));
        assert_eq!(stdin_auth_from("", false, false), Ok(StdinAuth::default()));
        let both = r#"{"header":"api-key","value":"b","compactor":{"header":"api-key","value":"c"}}"#;
        let auth = stdin_auth_from(both, true, true).unwrap();
        assert_eq!((auth.brain[0].1.as_str(), auth.compactor[0].1.as_str()), ("b", "c"));
        assert!(stdin_auth_from(r#"{"header":"h","value":"v"}"#, true, true).unwrap_err().starts_with("--compactor-auth-header-stdin"));
    }

    /// Why: #3207.
    #[test]
    #[serial_test::serial]
    fn a_compactor_on_an_unmanaged_endpoint_is_sent_there_with_its_dialect_and_auth() {
        use httpmock::prelude::*;
        let lm_studio = crate::test_support::GuardedMockServer::start();
        let never = lm_studio.mock_expect_zero("the compactor must not call LM Studio when it has its own endpoint", |when, then| {
            when.method(POST);
            then.status(500);
        });
        let endpoint = crate::test_support::GuardedMockServer::start();
        let summary = "Summary: the assistant read the workspace file several times and inspected \
                       what it returned. Nothing was decided and nothing was modified yet. The next \
                       step is to keep reading the file and then act on what it contains.";
        let hit = endpoint.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .header("authorization", "Bearer util-secret")
                .json_body_partial(r#"{"model":"mlx-util"}"#)
                .body_contains("\"max_tokens\"");
            then.status(200).json_body(serde_json::json!({
                "id": "c", "object": "chat.completion", "created": 0, "model": "mlx-util",
                "choices": [{ "index": 0, "message": { "role": "assistant", "content": summary }, "finish_reason": "stop" }],
                "usage": { "prompt_tokens": 900, "completion_tokens": 40, "total_tokens": 940 },
            }));
        });
        let client = build_client(
            Some(&format!("{}/v1", lm_studio.base_url())),
            Some(format!("{}/v1/chat/completions", endpoint.base_url())),
            Some(lmstudio::Dialect::ChatCompletionsMaxTokens),
            vec![("Authorization".to_string(), "Bearer util-secret".to_string())],
        );
        let pad = "context detail that occupies transcript space ".repeat(12);
        let mut messages = vec![Message::system("you are an agent"), Message::user("do the thing")];
        for i in 0..4 {
            messages.push(Message::user(format!("user {i}: {pad}")));
            messages.push(Message::assistant(format!("assistant {i}: {pad}")));
        }
        let cfg = compaction::CompactionConfig {
            compactor_model: Some("mlx-util".to_string()),
            ..compaction::CompactionConfig::never_compact()
        };
        compaction::compact(&client, &mut messages, 1, &cfg, &mut Vec::new())
            .expect("the compaction call reaches the unmanaged endpoint");
        hit.assert();
        never.assert_hits(0);
    }

    #[test]
    fn auth_header_json_happy_path_returns_header_and_value() {
        let one = parse_auth_header_json(r#"{"header": "api-key", "value": "super-secret"}"#).unwrap();
        assert_eq!(one, [("api-key".to_string(), "super-secret".to_string())]);
    }

    /// Why: #3793.
    #[test]
    fn a_second_auth_header_is_read_from_also_for_the_brain_and_the_compactor() {
        let two = r#"{"header":"api-key","value":"k","also":{"header":"Authorization","value":"Basic b"}}"#;
        let want = [("api-key".to_string(), "k".to_string()), ("Authorization".to_string(), "Basic b".to_string())];
        assert_eq!(parse_auth_header_json(two).unwrap(), want);
        assert_eq!(parse_compactor_auth_header_json(&format!(r#"{{"compactor":{two}}}"#)).unwrap(), want);
        assert!(parse_auth_header_json(r#"{"header":"h","value":"v","also":{"header":"h"}}"#).is_err(), "half a header is refused");
    }

    #[test]
    fn auth_header_json_rejects_malformed_json() {
        let err = parse_auth_header_json("not json at all").unwrap_err();
        assert!(err.contains("invalid JSON"), "got: {err}");
    }

    #[test]
    fn auth_header_json_rejects_missing_keys() {
        let err = parse_auth_header_json(r#"{"wrong_key": "value"}"#).unwrap_err();
        assert!(err.contains("header") && err.contains("value"), "got: {err}");
    }

    #[test]
    fn json_envelope_success_carries_final_assistant_and_no_counts() {
        let env = serde_json::to_value(build_json_envelope("stop", Some("hello world"))).unwrap();
        assert_eq!(env["result"], "stop");
        assert_eq!(env["final_assistant"], "hello world");
        assert_eq!(env["trajectory_path"], "/darkmux-out/.darkmux-runtime/trajectory.jsonl");
        // No second tally: #3894.
        assert!(env.get("metrics").is_none(), "{env}");
    }

    #[test]
    fn json_envelope_error_carries_null_final_assistant() {
        let env = serde_json::to_value(build_json_envelope("error", None)).unwrap();
        assert_eq!(env["result"], "error");
        assert!(env["final_assistant"].is_null(), "error envelope must have null final_assistant");
        assert!(env.get("metrics").is_none(), "{env}");
    }

    #[test]
    fn json_envelope_serializes_as_single_line() {
        let env = serde_json::to_value(build_json_envelope("stop", Some("x"))).unwrap();
        let s = serde_json::to_string(&env).unwrap();
        assert!(!s.contains('\n'), "envelope must serialize on one line; got: {s}");
        let back: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back, env);
    }

    #[test]
    fn json_envelope_handles_final_assistant_with_special_chars() {
        let tricky = "line1\nline2\twith \"quotes\" and \\backslash";
        let env = serde_json::to_value(build_json_envelope("stop", Some(tricky))).unwrap();
        let s = serde_json::to_string(&env).unwrap();
        let back: serde_json::Value = serde_json::from_str(&s).unwrap();
        assert_eq!(back["final_assistant"], tricky);
    }


    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    fn parse(words: &[&str]) -> Result<RunArgs, Refusal> {
        parse_run_args(&argv(words), None)
    }

    fn refusal(words: &[&str]) -> Refusal {
        parse(words).expect_err("expected a refusal")
    }

    #[test]
    fn every_text_and_count_flag_lands_in_its_own_field() {
        let a = parse(&[
            "--model", "m", "--prompt", "p", "--system", "s", "--response-schema", "rs",
            "--base-url", "bu", "--chat-url", "cu", "--resume", "r", "--role-id", "ri",
            "--execution-id", "ei", "--compactor-model", "cm",
            "--compactor-custom-instructions", "cci", "--max-tokens-per-call-source", "s1",
            "--reasoning-checkpoint-interval-source", "s2",
            "--generation-checkpoint-interval-source", "s3",
            "--compact-threshold-tokens", "1", "--compactor-context-window", "2",
            "--context-window", "3", "--bail-after-compactions", "4", "--max-turns", "5",
            "--reasoning-checkpoint-interval", "6", "--generation-checkpoint-interval", "7",
            "--max-stall-recoveries", "8", "--max-tokens-per-call", "9", "--max-tokens", "10",
        ])
        .unwrap();
        let text = [
            &a.model, &a.prompt, &a.system, &a.response_schema, &a.endpoints.base_url,
            &a.endpoints.chat_url, &a.resume_checkpoint_path, &a.role_id, &a.execution_id,
            &a.compaction.compactor_model, &a.compaction.compactor_custom_instructions,
            &a.bound_sources.max_tokens_per_call_source,
            &a.bound_sources.reasoning_checkpoint_interval_source,
            &a.bound_sources.generation_checkpoint_interval_source,
        ];
        let text: Vec<Option<&str>> = text.iter().map(|v| v.as_deref()).collect();
        assert_eq!(
            text,
            ["m", "p", "s", "rs", "bu", "cu", "r", "ri", "ei", "cm", "cci", "s1", "s2", "s3"]
                .map(Some)
        );
        let counts = [
            a.compaction.compact_threshold_tokens, a.compaction.compactor_context_window,
            a.compaction.context_window, a.compaction.bail_after_compactions, a.max_turns,
            a.reasoning_checkpoint_interval, a.generation_checkpoint_interval,
            a.max_stall_recoveries, a.max_tokens_per_call, a.max_tokens,
        ];
        assert_eq!(counts, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map(Some));
    }

    #[test]
    fn switches_flip_their_defaults_and_streaming_starts_on() {
        let a = parse(&[]).unwrap();
        assert!(a.streaming && !a.json_mode && !a.endpoints.auth_header_stdin);
        let a = parse(&["--no-stream", "--json", "--auth-header-stdin"]).unwrap();
        assert!(!a.streaming && a.json_mode && a.endpoints.auth_header_stdin);
    }

    #[test]
    fn only_the_check_in_flags_refuse_through_process_exit() {
        for flag in PROCESS_EXIT_FLAGS {
            let r = refusal(&[flag]);
            assert_eq!(r, Refusal { message: format!("{flag} requires a value"), process_exit: true });
        }
        for flag in ["--model", "--max-tokens-per-call-source", "--max-tokens-per-call"] {
            let r = refusal(&[flag]);
            assert_eq!(r, Refusal { message: format!("{flag} requires a value"), process_exit: false });
        }
    }

    #[test]
    fn only_the_check_in_intervals_refuse_zero() {
        assert_eq!(
            refusal(&["--reasoning-checkpoint-interval", "0"]).message,
            "--reasoning-checkpoint-interval requires a positive integer (got: 0)"
        );
        assert_eq!(
            refusal(&["--generation-checkpoint-interval", "0"]).message,
            "--generation-checkpoint-interval requires a positive integer (got: 0)"
        );
        // ODDITY (pinned, not endorsed): every other count accepts 0 although
        // its refusal says "positive".
        assert_eq!(parse(&["--max-turns", "0"]).unwrap().max_turns, Some(0));
        assert_eq!(
            refusal(&["--max-turns", "x"]).message,
            "--max-turns requires a positive integer (got: x)"
        );
        assert_eq!(
            refusal(&["--max-stall-recoveries", "-1"]).message,
            "--max-stall-recoveries requires a non-negative integer (got: -1)"
        );
    }

    #[test]
    fn a_later_prompt_overrides_a_prompt_file_but_not_the_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("brief.txt");
        std::fs::write(&file, "from the file").unwrap();
        let file = file.to_str().unwrap();
        let a = parse(&["--prompt-file", file, "--prompt", "from argv"]).unwrap();
        assert_eq!(a.prompt.as_deref(), Some("from argv"));
        assert_eq!(
            refusal(&["--prompt", "from argv", "--prompt-file", file]).message,
            "--prompt and --prompt-file are mutually exclusive"
        );
        assert_eq!(parse(&["--prompt-file", file]).unwrap().prompt.as_deref(), Some("from the file"));
    }

    #[test]
    fn the_ratio_range_refusal_prints_the_parsed_value() {
        assert_eq!(
            refusal(&["--compact-threshold-ratio", "1.0"]).message,
            "--compact-threshold-ratio must be in range 0.1-0.9 (got: 1)"
        );
        assert_eq!(
            refusal(&["--compact-threshold-ratio", "half"]).message,
            "--compact-threshold-ratio requires a fraction in 0.1-0.9 (got: half)"
        );
        let a = parse(&["--compact-threshold-ratio", "0.5"]).unwrap();
        assert_eq!(a.compaction.compact_threshold_ratio, Some(0.5));
    }

    #[test]
    fn bad_feedback_templates_keep_the_earlier_map() {
        let a = parse(&[
            "--feedback-templates-json", r#"{"k":"v"}"#, "--feedback-templates-json", "{not json",
        ])
        .unwrap();
        assert_eq!(a.feedback_templates.get("k").map(String::as_str), Some("v"));
        assert_eq!(
            refusal(&["--feedback-templates-json"]).message,
            "--feedback-templates-json requires a JSON-string value"
        );
    }

    #[test]
    fn the_flags_with_their_own_missing_value_wording() {
        assert_eq!(
            refusal(&["--allowed-tools"]).message,
            "--allowed-tools requires a comma-separated list"
        );
        assert_eq!(
            refusal(&["--compact-strategy"]).message,
            "--compact-strategy requires a value (`narrative` or `structured-slot`)"
        );
        assert_eq!(refusal(&["--dialect"]).message, "--dialect requires a value");
        assert_eq!(
            refusal(&["--dialect", "soap"]).message,
            "--dialect must be `chat-completions`, `chat-completions-max-tokens` or `messages` (got \"soap\")"
        );
        let a = parse(&["--allowed-tools", " read, ,bash ,"]).unwrap();
        assert_eq!(a.allowed_tools, Some(vec!["read".to_string(), "bash".to_string()]));
    }

    /// Why: #3833.
    #[test]
    fn the_assistant_prefill_flag_takes_the_hosts_spellings() {
        assert_eq!(parse(&[]).unwrap().endpoints.assistant_prefill, None);
        assert_eq!(
            parse(&["--assistant-prefill", "restarts"]).unwrap().endpoints.assistant_prefill,
            Some(cut_turn::AssistantPrefill::Restarts)
        );
        assert_eq!(
            parse(&["--assistant-prefill", "continues"]).unwrap().endpoints.assistant_prefill,
            Some(cut_turn::AssistantPrefill::Continues)
        );
        assert_eq!(refusal(&["--assistant-prefill"]).message, "--assistant-prefill requires a value");
        assert_eq!(
            refusal(&["--assistant-prefill", "maybe"]).message,
            "--assistant-prefill must be `continues` or `restarts` (got \"maybe\")"
        );
    }

    #[test]
    fn strays_are_unknown_flags_and_the_compactor_endpoint_still_parses() {
        assert_eq!(refusal(&["stray"]).message, "unknown flag: stray");
        assert_eq!(refusal(&["--compactor-dialect"]).message, "--compactor-dialect requires a value");
        let a = parse(&["--compactor-chat-url", "http://c", "--compactor-auth-header-stdin"]).unwrap();
        assert_eq!(a.endpoints.compactor.chat_url.as_deref(), Some("http://c"));
        assert!(a.endpoints.compactor.auth_stdin);
    }

    #[test]
    fn resume_flag_overrides_the_env_value() {
        let env = Some("/env/checkpoint.json".to_string());
        let a = parse_run_args(&[], env.clone()).unwrap();
        assert_eq!(a.resume_checkpoint_path.as_deref(), Some("/env/checkpoint.json"));
        let a = parse_run_args(&argv(&["--resume", "/flag.json"]), env).unwrap();
        assert_eq!(a.resume_checkpoint_path.as_deref(), Some("/flag.json"));
    }

    #[test]
    fn model_is_required_before_prompt() {
        let e = required_model_and_prompt(None, None).unwrap_err();
        assert!(e.message.starts_with("--model is required"), "{}", e.message);
        let e = required_model_and_prompt(Some("m".into()), None).unwrap_err();
        assert_eq!(e.message, "--prompt is required");
    }

    #[test]
    fn a_bad_response_schema_is_dropped_silently() {
        assert_eq!(response_format_for(Some("{not json")), None);
        assert_eq!(response_format_for(None), None);
        let rf = response_format_for(Some(r#"{"type":"object"}"#)).unwrap();
        assert_eq!(
            rf,
            serde_json::json!({
                "type": "json_schema",
                "json_schema": { "name": "role_output", "strict": true, "schema": {"type": "object"} }
            })
        );
    }

    fn outcome(reason: loop_runner::TerminalReason, messages: Vec<Message>, final_answer: Option<&str>) -> loop_runner::LoopOutcome {
        loop_runner::LoopOutcome {
            terminal_reason: reason,
            messages,
            final_answer: final_answer.map(str::to_string),
            turn_delay_effective_ms: 0,
            failed_to_run: Vec::new(),
        }
    }

    #[test]
    fn exit_status_is_one_for_errors_and_escalations_only() {
        use loop_runner::{EscalationReason, TerminalReason};
        assert_eq!(exit_status(None), 1);
        let stop = outcome(TerminalReason::Stop, vec![], None);
        let max = outcome(TerminalReason::MaxTurns, vec![], None);
        let esc = outcome(TerminalReason::EscalationTriggered(EscalationReason::CompactionLimitReached), vec![], None);
        assert_eq!(exit_status(Some(&stop)), 0);
        assert_eq!(exit_status(Some(&max)), 0);
        assert_eq!(exit_status(Some(&esc)), 1);
        assert_eq!(result_str(Some(&stop)), "stop");
        assert_eq!(result_str(Some(&max)), "max_turns");
        assert_eq!(result_str(None), "error");
        assert_eq!(
            result_str(Some(&esc)),
            loop_runner::escalation_reason_str(EscalationReason::CompactionLimitReached)
        );
    }

    #[test]
    fn final_assistant_prefers_the_loop_answer_then_the_last_assistant_message() {
        use loop_runner::TerminalReason::Stop;
        let msgs = vec![Message::assistant("first"), Message::user("u"), Message::assistant("last")];
        assert_eq!(final_assistant(&outcome(Stop, msgs.clone(), Some("answer"))), "answer");
        assert_eq!(final_assistant(&outcome(Stop, msgs.clone(), Some("  "))), "last");
        assert_eq!(final_assistant(&outcome(Stop, msgs, None)), "last");
        // ODDITY (pinned): a contentless LAST assistant message gives
        // `<empty>` even when an earlier one had content.
        let mut contentless = Message::assistant("");
        contentless.content = None;
        let msgs = vec![Message::assistant("earlier"), contentless];
        assert_eq!(final_assistant(&outcome(Stop, msgs, None)), "<empty>");
    }
}
