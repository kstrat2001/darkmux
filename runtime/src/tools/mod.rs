//! The agent's tools. Every path a tool takes goes through `workspace.rs`.
//! Why these shapes (required read offset/limit, edit's `edits[]`): #196.

pub mod memory_notice;
pub mod workspace;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::borrow::Cow;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::lmstudio::{FunctionDef, ToolDef};
use workspace::{
    read_regular, read_whole_regular, resolve_read, resolve_write, write_file_nofollow,
};

const READ_MAX_BYTES: usize = 1024 * 1024; // 1 MB

const SEARCH_FILE_MAX_BYTES: u64 = READ_MAX_BYTES as u64;

const WHOLE_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Why the rest is drained and dropped, never buffered: #3073.
const BASH_STREAM_MAX_BYTES: usize = 256 * 1024;

const BASH_DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Why one macro declares the enum, `ALL`, `name` and `from_name`: #2268.
macro_rules! tools {
    ($($variant:ident => $wire:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Copy)]
        pub enum Tool {
            $($variant),+
        }

        impl Tool {
            pub const ALL: &'static [Tool] = &[$(Tool::$variant),+];

            pub fn name(self) -> &'static str {
                match self {
                    $(Tool::$variant => $wire),+
                }
            }

            pub fn from_name(name: &str) -> Option<Self> {
                match name {
                    $($wire => Some(Tool::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

tools! {
    Echo => "echo",
    Bash => "bash",
    Read => "read",
    Write => "write",
    Edit => "edit",
    Search => "search",
    CreateFinding => "create_finding",
    CreateMod => "create_mod",
}

impl Tool {
    /// Why only the path argument is recorded: #2963.
    pub fn takes_path(self) -> bool {
        match self {
            Tool::Read | Tool::Write | Tool::Edit | Tool::Search => true,
            Tool::Echo | Tool::Bash | Tool::CreateFinding | Tool::CreateMod => false,
        }
    }

    /// Could a second run change what the first changed? A resume marks these
    /// started before dispatch so it never replays one silently: #3074.
    pub fn may_change_workspace(self) -> bool {
        match self {
            Tool::Bash | Tool::Write | Tool::Edit | Tool::CreateFinding | Tool::CreateMod => true,
            Tool::Echo | Tool::Read | Tool::Search => false,
        }
    }

    /// A repeat of these after a compaction is a re-read: #3013.
    pub fn inspects_only(self) -> bool {
        match self {
            Tool::Read | Tool::Search => true,
            Tool::Echo
            | Tool::Bash
            | Tool::Write
            | Tool::Edit
            | Tool::CreateFinding
            | Tool::CreateMod => false,
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Tool::Echo => {
                "Echoes the provided text back to the caller. Use this \
                 to verify the tool-calling round-trip works. \
                 Arguments: { text: string }."
            }
            Tool::Bash => {
                "Runs a bash command inside the dispatch workspace (cwd = \
                 /workspace). Returns the exit code, stdout, and stderr. \
                 Useful for running tests, listing files, running grep, \
                 git operations, etc. The command cannot affect anything \
                 outside the workspace (the container is the boundary). \
                 Arguments: { command: string, timeout_seconds?: integer }."
            }
            Tool::Read => {
                "Read content from a file. You MUST specify both \
                 `offset` (1-indexed line number to start at) and \
                 `limit` (max lines to read; 0 = read entire file \
                 from offset to end).\n\
                 \n\
                 Every line comes back as `N: content`, where N is that \
                 line's own line number in the file — the same numbering \
                 `search` uses. A read at offset=146 starts at `146: `. \
                 You never have to count lines: the number you need is \
                 already on the line. The `N: ` prefix is NOT part of the \
                 file: never put it in `edit`'s `old_string` or `new_string`, \
                 never put it in `write`'s `content` (the runtime refuses \
                 content that still carries it), and when you quote a line \
                 as `evidence` for `create_finding`, copy only the content \
                 AFTER the prefix, verbatim.\n\
                 \n\
                 WHEN TO USE limit > 0 (preferred):\n\
                 - After a `search` match at `path:N:content`, read \
                 around it: offset=N-10, limit=30\n\
                 - You only need a known region (imports at top, a \
                 specific function): offset=1, limit=50, etc.\n\
                 - You want to peek at a file without pulling its \
                 entire content into context\n\
                 \n\
                 WHEN TO USE limit = 0 (read entire file):\n\
                 - You genuinely need the whole file (understanding a \
                 small utility module's full structure, working with \
                 a file you know is short)\n\
                 - You've already searched and confirmed there's no \
                 smaller region that answers your question\n\
                 \n\
                 Specifying offset and limit forces you to consider \
                 what you actually need before reading. Reading whole \
                 files when you only need a slice wastes context \
                 tokens. The response indicates whether the file was \
                 fully returned or truncated at limit. Paths must \
                 resolve inside the workspace. If you have multiple \
                 reads to perform in the same turn, emit them as \
                 multiple `read` tool_calls in one assistant response.\n\
                 \n\
                 Arguments: { path: string, offset: integer (>=1), limit: integer (0 for full file, otherwise max lines) }."
            }
            Tool::Write => {
                "Writes a file inside the workspace. Path may be \
                 absolute (/workspace/...) or relative. The parent \
                 directory must already exist (use `bash` with mkdir -p \
                 if it doesn't). Paths that resolve outside the workspace \
                 are rejected. PREFER `edit` over `write` when modifying \
                 an existing file — it's targeted, cheaper, and preserves \
                 lines you didn't touch. \
                 Arguments: { path: string, content: string }."
            }
            Tool::Edit => {
                "Applies one or more targeted patches to an existing \
                 file in a single call. Each entry in `edits` replaces \
                 `old_string` with `new_string`. By default each edit's \
                 `old_string` must be unique in the file at the time it \
                 is applied — pass `replace_all: true` on an entry to \
                 replace every occurrence. The file must exist; paths \
                 must resolve inside the workspace. Edits apply in \
                 order against the current state (so later edits see \
                 the result of earlier ones in the same call). \
                 Prefer batching related changes into ONE call's \
                 `edits[]` array rather than emitting many edit calls — \
                 it is cheaper and the file is written atomically (if \
                 any edit in the batch fails, no write happens). \
                 Arguments: { path: string, edits: [{ old_string: string, new_string: string, replace_all?: bool }] }."
            }
            Tool::CreateFinding => {
                "Records ONE suspected issue you have found, then lets you keep \
                 working. Call it as soon as you find something rather than \
                 saving them up for the end — a run that is cut short keeps \
                 everything already reported. \
                 Arguments: { file: string, line: integer, pattern: string, \
                 evidence: string, why: string }. `evidence` MUST be the source \
                 line copied verbatim from the file, and `line` must be where it \
                 appears; a report whose evidence does not match that line is \
                 rejected and does not count. The return value tells you how many \
                 you have recorded and how many remain in this run's budget."
            }
            Tool::CreateMod => {
                "Records ONE change you are proposing — a MOD — then lets you \
                 keep working. A finding says WHAT was observed; a mod says HOW \
                 it could change. \
                 Arguments: { for?: [finding keys], kit: string, attach?: [paths] }. \
                 `kit` is the change itself, as instructions and/or data, in \
                 whatever form you choose: a diff, a sentence, a JSON value, a \
                 config line. It is stored exactly as you write it and is never \
                 parsed, so write it so that someone applying it later — with no \
                 access to this conversation — has everything they need. When this \
                 change addresses a finding, name its key in `for`: the `key` \
                 `create_finding` returned to you when it recorded that finding, or \
                 the key a `<finding key=\"...\">` block in your message names. Do \
                 not compose a key yourself — a key that names no recorded finding \
                 is refused, and one you invent addresses nothing. Omit `for` when \
                 this change addresses no recorded finding. `attach` copies files from the \
                 workspace into the mod, for data a kit needs but cannot inline. \
                 This tool RECORDS the change; it does not apply anything, and \
                 recording a mod is not a substitute for making an edit you were \
                 asked to make. The return value tells you how many you have \
                 recorded."
            }
            Tool::Search => {
                "FIRST CHOICE for locating text in a file or directory \
                 tree. Returns matching lines as \
                 `path:line_number:content`.\n\
                 \n\
                 DECISION RULE: if you would otherwise call `read` to \
                 scan a file for something specific (any string, name, \
                 phrase, identifier, or pattern you can name) — call \
                 `search` instead. Reading a whole file just to find \
                 one location is wasteful; search returns the location \
                 in one cheap call.\n\
                 \n\
                 USE search BEFORE read when:\n\
                 - You want to find where a name (function, variable, \
                 symbol, header, section) appears\n\
                 - You want to find a specific line to modify (an \
                 import, a config value, a setting)\n\
                 - You want to know which files in a directory mention \
                 a given string\n\
                 - The file you'd read is larger than a few hundred \
                 lines\n\
                 \n\
                 USE read INSTEAD OF search ONLY when:\n\
                 - You need the WHOLE file's content\n\
                 - You already know the file is small and have no \
                 specific target string\n\
                 \n\
                 The pattern is a LITERAL substring match (NOT a regex; \
                 special characters match literally; case-sensitive). \
                 Directory paths recurse and auto-skip dependency / \
                 build dirs (node_modules, dist, build, target, .git, \
                 etc.). Binary files are skipped silently. For \
                 multiple searches in one turn, emit multiple `search` \
                 tool_calls in one assistant response.\n\
                 \n\
                 Arguments: { pattern: string, path: string, max_results?: integer (default 50, max 500) }."
            }
        }
    }

    pub fn parameters_schema(self) -> serde_json::Value {
        match self {
            Tool::Echo => serde_json::json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "The text to echo back." }
                },
                "required": ["text"]
            }),
            Tool::Bash => serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The bash command to execute. Runs with cwd=/workspace."
                    },
                    "timeout_seconds": {
                        "type": "integer",
                        "description": "Optional timeout in seconds. Default 30, max 300.",
                        "minimum": 1,
                        "maximum": 300
                    }
                },
                "required": ["command"]
            }),
            Tool::Read => serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to read. Absolute /workspace/... or workspace-relative."
                    },
                    "offset": {
                        "type": "integer",
                        "description": "1-indexed line number to start reading at. Use 1 to start at the beginning of the file.",
                        "minimum": 1
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Maximum lines to read. Use 0 to read the entire file from offset to the end. Prefer specifying a small number (e.g. 30-100) when you only need a region — reading whole files wastes context tokens if you only need a slice. The natural source of `offset` is a `search` match's line number.",
                        "minimum": 0
                    }
                },
                "required": ["path", "offset", "limit"]
            }),
            Tool::Write => serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to write. Absolute /workspace/... or workspace-relative. Parent dir must exist."
                    },
                    "content": {
                        "type": "string",
                        "description": "The file content to write."
                    }
                },
                "required": ["path", "content"]
            }),
            Tool::CreateFinding => serde_json::json!({
                "type": "object",
                "properties": {
                    "file": {
                        "type": "string",
                        "description": "Path of the file the issue is in, relative to the workspace root."
                    },
                    "line": {
                        "type": "integer",
                        "description": "1-indexed line number where the issue appears."
                    },
                    "pattern": {
                        "type": "string",
                        "description": "The named pattern you were asked to look for, copied exactly."
                    },
                    "evidence": {
                        "type": "string",
                        "description": "The source line at `line`, copied VERBATIM. Not a paraphrase, not a summary."
                    },
                    "why": {
                        "type": "string",
                        "description": "One or two sentences: why this line matches the pattern, and what it would cost."
                    },
                    "answer": {
                        "type": "string",
                        "enum": ["yes", "no", "partly", "cannot_tell"],
                        "description": "ONLY when the pattern you were given asked you a yes/no/partly/can't-tell question (a `confirm: \"question\"` rule): your one-word answer. Omit entirely for a pattern that did not ask a question. If your answer here is \"no\" or \"cannot_tell\", do not call this tool at all for this pattern — see the pattern's own instructions."
                    }
                },
                "required": ["file", "line", "pattern", "evidence", "why"]
            }),
            Tool::CreateMod => serde_json::json!({
                "type": "object",
                "properties": {
                    "for": {
                        "type": "array",
                        "description": "Keys of the findings this change addresses. A key is the one `create_finding` returned when it recorded the finding, or the one a `<finding key=\"...\">` block in your message names — never one you compose yourself. Omit or leave empty when you do not know of a finding this addresses.",
                        "items": { "type": "string" }
                    },
                    "kit": {
                        "type": "string",
                        "description": "The change itself, as instructions and/or data — a diff, a sentence, a JSON value, a config line. Stored exactly as written and never parsed. Write it to be self-sufficient for whoever applies it later."
                    },
                    "attach": {
                        "type": "array",
                        "description": "Workspace-relative paths of files to copy into the mod, for data the kit needs but cannot inline. Each must be an existing file inside the workspace, and they may total at most 40960 bytes.",
                        "items": { "type": "string" }
                    }
                },
                "required": ["kit"]
            }),
            Tool::Search => serde_json::json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Literal substring to find. NOT a regex — special characters match literally. Case-sensitive."
                    },
                    "path": {
                        "type": "string",
                        "description": "File or directory to search inside. Absolute /workspace/... or workspace-relative. If a directory, search recurses (skipping hidden + common dependency dirs)."
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "Optional cap on matches returned. Default 50, max 500.",
                        "minimum": 1,
                        "maximum": 500
                    }
                },
                "required": ["pattern", "path"]
            }),
            Tool::Edit => serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to edit. File must exist. Absolute /workspace/... or workspace-relative."
                    },
                    "edits": {
                        "type": "array",
                        "description": "One or more targeted replacements applied in order. Each edit operates on the current state of the file (the result of any prior edits in this same call). Prefer batching related changes into a single call rather than emitting many edit calls — it is cheaper and the file is written atomically (if any edit in the batch fails, no write happens).",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": {
                                    "type": "string",
                                    "description": "Text to replace. Must appear in the file at the time this edit is applied. Required to be unique unless replace_all=true."
                                },
                                "new_string": {
                                    "type": "string",
                                    "description": "Replacement text. Must differ from old_string."
                                },
                                "replace_all": {
                                    "type": "boolean",
                                    "description": "If true, replace ALL occurrences of old_string. Default false (require unique match)."
                                }
                            },
                            "required": ["old_string", "new_string"]
                        },
                        "minItems": 1
                    }
                },
                "required": ["path", "edits"]
            }),
        }
    }

    /// The parameter `key` fills, by its own name or an alias the tool accepts, and its schema.
    pub fn parameter(self, key: &str) -> (String, serde_json::Value) {
        let name = self.field_of(key).unwrap_or(key);
        (name.to_string(), self.parameters_schema()["properties"][name].take())
    }

    fn field_of(self, key: &str) -> Option<&'static str> {
        match self {
            Tool::Echo => field_filled_by::<EchoArgs>(key),
            Tool::Bash => field_filled_by::<BashArgs>(key),
            Tool::Read => field_filled_by::<ReadArgs>(key),
            Tool::Write => field_filled_by::<WriteArgs>(key),
            Tool::Edit => field_filled_by::<EditArgs>(key),
            Tool::Search => field_filled_by::<SearchArgs>(key),
            Tool::CreateFinding => field_filled_by::<CreateFindingArgs>(key),
            Tool::CreateMod => field_filled_by::<CreateModArgs>(key),
        }
    }

    pub fn to_tool_def(self) -> ToolDef {
        ToolDef {
            kind: "function".into(),
            function: FunctionDef {
                name: self.name().into(),
                description: workspace::describing_root(self.description()),
                parameters: schema_naming_root(self.parameters_schema()),
            },
        }
    }

    pub fn execute(self, raw_args: &str) -> Result<ToolRun> {
        let root = workspace::root();
        let ws = root.as_path();
        match self {
            Tool::Echo => execute_echo(raw_args).map(ToolRun::text),
            Tool::Bash => execute_bash(raw_args, ws).map(memory_notice::added_to).map(ToolRun::text),
            Tool::Read => execute_read(raw_args, ws).map(ToolRun::text),
            Tool::Write => execute_write(raw_args, ws).map(ToolRun::text),
            Tool::Edit => execute_edit(raw_args, ws).map(ToolRun::text),
            Tool::Search => execute_search(raw_args, ws).map(ToolRun::text),
            Tool::CreateFinding => {
                execute_create_finding(raw_args, &crate::trajectory::runtime_dir(), ws)
            }
            Tool::CreateMod => {
                execute_create_mod(raw_args, &crate::trajectory::runtime_dir(), ws)
            }
        }
    }

}

fn schema_naming_root(schema: serde_json::Value) -> serde_json::Value {
    match schema {
        serde_json::Value::String(s) => serde_json::Value::String(workspace::describing_root(&s)),
        serde_json::Value::Array(items) => items.into_iter().map(schema_naming_root).collect(),
        serde_json::Value::Object(map) => map.into_iter().map(|(k, v)| (k, schema_naming_root(v))).collect(),
        other => other,
    }
}

/// Errors come back as text so the model can recover; an argument parse error
/// carries the tool's schema: #424.
pub fn dispatch(name: &str, raw_args: &str) -> ToolRun {
    match Tool::from_name(name) {
        Some(tool) => match tool.execute(raw_args) {
            Ok(run) => run,
            Err(e) => ToolRun::text(format_dispatch_error(tool, name, &e)),
        },
        None => ToolRun::text(format!(
            "tool '{name}' is not available in this runtime. \
             known tools: echo, bash, read, write, edit, search"
        )),
    }
}

/// `emitted` is the model's arguments, opaque to darkmux, set only for an
/// accepted `create_finding` or `create_mod`: #2272.
#[derive(Debug)]
pub struct ToolRun {
    pub result: String,
    pub emitted: Option<serde_json::Value>,
    pub emit_seq: Option<usize>,
}

impl ToolRun {
    pub fn text(result: String) -> Self {
        ToolRun { result, emitted: None, emit_seq: None }
    }
}

/// Keeps the prefix the failure-rate detector matches (#419); only a parse
/// error appends the schema: #424.
fn format_dispatch_error(tool: Tool, name: &str, e: &anyhow::Error) -> String {
    let err_str = format!("{e:#}");
    let arg_parse_marker = format!("parsing {name} arguments");
    if err_str.contains(&arg_parse_marker) {
        // (#3112) Model-facing text: the key order the standalone build shows.
        let schema = crate::key_order::sorted(schema_naming_root(tool.parameters_schema()));
        let schema_text = serde_json::to_string_pretty(&schema)
            .unwrap_or_else(|_| schema.to_string());
        format!(
            "tool '{name}' returned error: {err_str}\n\n\
             EXPECTED argument schema for '{name}':\n{schema_text}\n\n\
             Correct the argument shape and try again."
        )
    } else {
        format!("tool '{name}' returned error: {err_str}")
    }
}


#[derive(Debug, Deserialize)]
struct EchoArgs {
    text: String,
}

fn execute_echo(raw_args: &str) -> Result<String> {
    let args: EchoArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing echo arguments: {raw_args}"))?;
    Ok(args.text)
}


#[derive(Debug, Deserialize)]
struct BashArgs {
    command: String,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

fn execute_bash(raw_args: &str, workspace_root: &Path) -> Result<String> {
    let args: BashArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing bash arguments: {raw_args}"))?;

    let timeout_secs = args
        .timeout_seconds
        .unwrap_or(BASH_DEFAULT_TIMEOUT_SECS)
        .min(300);

    // Why coreutils `timeout` where present and plain bash where not: #3894.
    let shell = shell_for_commands();
    // Why captured once: #905.
    let used_timeout = has_timeout_command();
    let mut cmd = if used_timeout {
        let mut c = Command::new("timeout");
        c.arg(format!("{timeout_secs}")).arg(shell).arg("-c").arg(&args.command);
        c
    } else {
        let mut c = Command::new(shell);
        c.arg("-c").arg(&args.command);
        c
    };
    cmd.current_dir(workspace_root);

    // Why a process-group bound beyond `timeout`: #2215.
    let bounded = run_bash_bounded(
        cmd,
        Duration::from_secs(timeout_secs.saturating_add(BASH_GROUP_KILL_SLACK_SECS)),
    )
    .with_context(|| format!("spawning {shell} for: {}", args.command))?;

    let stdout = capped_text(&bounded.stdout, "stdout");
    let stderr = capped_text(&bounded.stderr, "stderr");
    let signal = bounded.signal.filter(|_| !bounded.forced_timeout);
    let exit_code = bounded.exit_code.or(signal.map(|s| 128 + s)).unwrap_or(-1);
    let killed_by = signal.map(|s| format!(" (killed by {})", signal_name(s))).unwrap_or_default();

    // A timeout and a killed leftover mean opposite things to the model: #2215.
    let limit = Duration::from_secs(timeout_secs);
    let wrapper_fired = used_timeout && is_timeout_exit(exit_code, bounded.elapsed, limit);
    let timed_out_marker = if wrapper_fired || bounded.forced_timeout {
        format!(" (TIMED OUT after {timeout_secs}s)")
    } else if bounded.killed_leftovers {
        " (this command finished, but a process it left running kept its output stream open \
         and was killed. To leave a process running past the command, redirect its output: \
         `mycmd >/dev/null 2>&1 &`)"
            .to_string()
    } else {
        String::new()
    };

    Ok(format!(
        "exit: {exit_code}{killed_by}{timed_out_marker}\n\
         --- stdout ---\n{stdout}\n\
         --- stderr ---\n{stderr}"
    ))
}

#[cfg(unix)]
fn death_signal(status: std::process::ExitStatus) -> Option<i32> {
    std::os::unix::process::ExitStatusExt::signal(&status)
}

#[cfg(not(unix))]
fn death_signal(_status: std::process::ExitStatus) -> Option<i32> {
    None
}

/// A signal's number can differ between systems, so the ones a crash or a kill uses are named.
fn signal_name(signal: i32) -> String {
    #[cfg(unix)]
    const NAMED: &[(i32, &str)] = &[
        (libc::SIGHUP, "SIGHUP"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGQUIT, "SIGQUIT"),
        (libc::SIGILL, "SIGILL"),
        (libc::SIGTRAP, "SIGTRAP"),
        (libc::SIGABRT, "SIGABRT"),
        (libc::SIGBUS, "SIGBUS"),
        (libc::SIGFPE, "SIGFPE"),
        (libc::SIGKILL, "SIGKILL"),
        (libc::SIGSEGV, "SIGSEGV"),
        (libc::SIGPIPE, "SIGPIPE"),
        (libc::SIGALRM, "SIGALRM"),
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGXCPU, "SIGXCPU"),
        (libc::SIGXFSZ, "SIGXFSZ"),
    ];
    #[cfg(not(unix))]
    const NAMED: &[(i32, &str)] = &[];
    let named = NAMED.iter().find(|(number, _)| *number == signal);
    named.map_or_else(|| format!("signal {signal}"), |(_, name)| name.to_string())
}

/// A command can exit 124 on its own, so the code counts only once the limit is up. Why: #3783.
fn is_timeout_exit(exit_code: i32, elapsed: Duration, limit: Duration) -> bool {
    exit_code == 124 && elapsed >= limit
}

/// Why slack past the tool's own timeout: #2215.
const BASH_GROUP_KILL_SLACK_SECS: u64 = 3;

/// Why a grace before the group kill: #2215.
const GRANDCHILD_DRAIN_GRACE: Duration = Duration::from_secs(2);

const BASH_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Default)]
struct CappedStream {
    kept: Vec<u8>,
    total: usize,
}

impl CappedStream {
    fn push(&mut self, chunk: &[u8]) {
        let room = BASH_STREAM_MAX_BYTES.saturating_sub(self.kept.len());
        self.kept.extend_from_slice(&chunk[..chunk.len().min(room)]);
        self.total += chunk.len();
    }
}

fn capped_text(stream: &CappedStream, name: &str) -> String {
    let text = String::from_utf8_lossy(&stream.kept);
    match stream.total - stream.kept.len() {
        0 => text.into_owned(),
        dropped => format!("{text}\n[output truncated: {dropped} more bytes of {name} not shown]"),
    }
}

struct BoundedBash {
    exit_code: Option<i32>,
    /// The signal that ended it, when no exit code did: #3784.
    signal: Option<i32>,
    /// From before the spawn to the exit, so never shorter than `timeout`'s own clock: #3783.
    elapsed: Duration,
    stdout: CappedStream,
    stderr: CappedStream,
    /// This runner's own deadline killed the group: the command was still running: #2215.
    forced_timeout: bool,
    /// The command exited in time but something it left held the pipe: #2215.
    killed_leftovers: bool,
}

/// Duplicates darkmux-crew's `bounded_command`, which this crate cannot depend on: #2215.
enum BashDrainSource {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

/// Why a deadline and a process-group kill, with the two outcomes kept apart: #2215.
fn run_bash_bounded(mut cmd: Command, deadline: Duration) -> Result<BoundedBash> {
    use std::io::Read;

    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // Why its own group: #2215.
        cmd.process_group(0);
    }

    let started = Instant::now();
    let mut child = cmd.spawn()?;
    let pid = child.id();

    let out_buf = std::sync::Arc::new(std::sync::Mutex::new(CappedStream::default()));
    let err_buf = std::sync::Arc::new(std::sync::Mutex::new(CappedStream::default()));
    let (eof_tx, eof_rx) = std::sync::mpsc::channel::<()>();
    for (pipe, buf) in [
        (child.stdout.take().map(BashDrainSource::Out), out_buf.clone()),
        (child.stderr.take().map(BashDrainSource::Err), err_buf.clone()),
    ] {
        let tx = eof_tx.clone();
        std::thread::spawn(move || {
            if let Some(src) = pipe {
                let mut reader: Box<dyn Read + Send> = match src {
                    BashDrainSource::Out(p) => Box::new(p),
                    BashDrainSource::Err(p) => Box::new(p),
                };
                let mut chunk = [0u8; 8192];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut b) = buf.lock() {
                        b.push(&chunk[..n]);
                    }
                }
            }
            let _ = tx.send(());
        });
    }
    drop(eof_tx);

    let mut exit_status = None;
    let mut forced_timeout = false;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            exit_status = Some(status);
            break;
        }
        if started.elapsed() >= deadline {
            forced_timeout = true;
            break;
        }
        std::thread::sleep(BASH_POLL_INTERVAL);
    }
    let elapsed = started.elapsed();

    if forced_timeout {
        // Why kill before the drain grace: #2215.
        kill_bash_group(pid, true);
        reap_bounded(&mut child, &mut exit_status);
    }

    let mut eofs_seen = 0u8;
    let grace_deadline = Instant::now() + GRANDCHILD_DRAIN_GRACE;
    while eofs_seen < 2 {
        let remaining = grace_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match eof_rx.recv_timeout(remaining) {
            Ok(()) => eofs_seen += 1,
            Err(_) => break,
        }
    }

    // Why the group, not the pid: #2215.
    let killed_leftovers = eofs_seen < 2 && !forced_timeout;
    if eofs_seen < 2 {
        // Only the group once the pid is reaped, since a reaped pid can be recycled: #3894.
        kill_bash_group(pid, false);
        // Why bounded: #2215.
        let final_deadline = Instant::now() + Duration::from_secs(1);
        while eofs_seen < 2 {
            let remaining = final_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match eof_rx.recv_timeout(remaining) {
                Ok(()) => eofs_seen += 1,
                Err(_) => break,
            }
        }
    }

    let take = |buf: &std::sync::Mutex<CappedStream>| buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default();
    let stdout = take(&out_buf);
    let stderr = take(&err_buf);
    Ok(BoundedBash {
        exit_code: exit_status.and_then(|s| s.code()),
        signal: exit_status.and_then(death_signal),
        elapsed,
        stdout,
        stderr,
        forced_timeout,
        killed_leftovers,
    })
}

/// Why bounded, not `child.wait()`: #2215.
fn reap_bounded(child: &mut std::process::Child, exit_status: &mut Option<std::process::ExitStatus>) {
    let reap_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < reap_deadline {
        if let Ok(Some(status)) = child.try_wait() {
            *exit_status = Some(status);
            return;
        }
        std::thread::sleep(BASH_POLL_INTERVAL);
    }
}

/// Why `kill(2)` directly, not a `kill` binary, and the pid only before it is
/// reaped: #3894.
#[cfg(unix)]
fn kill_bash_group(pid: u32, also_signal_pid: bool) {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    const SIGKILL: i32 = 9;
    let pid = pid as i32;
    // SAFETY: `kill(2)` takes two integers and touches no memory; a pid that is
    // gone returns ESRCH, so both results are ignored.
    unsafe {
        kill(-pid, SIGKILL);
        if also_signal_pid {
            kill(pid, SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_bash_group(_pid: u32, _also_signal_pid: bool) {}

fn has_timeout_command() -> bool {
    // Why cached: #905.
    static HAS_TIMEOUT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS_TIMEOUT.get_or_init(|| {
        Command::new("sh")
            .arg("-c")
            .arg("command -v timeout >/dev/null 2>&1")
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

/// Why bash with an `sh` fallback: #703.
fn shell_for_commands() -> &'static str {
    use std::sync::OnceLock;
    static SHELL: OnceLock<&'static str> = OnceLock::new();
    SHELL.get_or_init(|| {
        let has_bash = Command::new("sh")
            .arg("-c")
            .arg("command -v bash >/dev/null 2>&1")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if has_bash {
            "bash"
        } else {
            "sh"
        }
    })
}


#[derive(Debug, Deserialize)]
struct ReadArgs {
    path: String,
    /// 1-indexed line number to start reading at.
    offset: u64,
    /// `0` reads to EOF. Why offset and limit are required, and why no `regions[]`: #196.
    limit: u64,
}

fn execute_read(raw_args: &str, workspace_root: &Path) -> Result<String> {
    let args: ReadArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing read arguments: {raw_args}"))?;

    if args.offset < 1 {
        return Err(anyhow!("read: offset must be >= 1 (lines are 1-indexed)"));
    }

    let path = resolve_read(&args.path, workspace_root)?;

    let start = read_regular(&path, READ_MAX_BYTES as u64)
        .with_context(|| format!("reading file: {:?}", workspace::shown(&path)))?;

    if !start.whole {
        let truncated = String::from_utf8_lossy(&start.bytes);
        return Ok(format!(
            "{}\n\n--- [byte safety cap fired; original file size {} bytes, truncated to {READ_MAX_BYTES}; offset/limit applied to truncated content] ---",
            slice_lines(&truncated, args.offset, args.limit),
            start.size
        ));
    }

    let content = String::from_utf8_lossy(&start.bytes);
    let total_lines = content.lines().count() as u64;
    let (sliced, returned_lines, end_offset) =
        slice_lines_with_info(&content, args.offset, args.limit);

    let footer = if args.limit == 0 {
        format!(
            "\n\n--- [read entire file from offset {} ({total_lines} lines total)] ---",
            args.offset
        )
    } else if end_offset >= total_lines {
        format!(
            "\n\n--- [returned {returned_lines} lines; reached end of file ({total_lines} lines total)] ---"
        )
    } else {
        format!(
            "\n\n--- [returned {returned_lines} lines starting at offset {}; file has {total_lines} lines total; next region starts at offset {}] ---",
            args.offset,
            end_offset + 1
        )
    };

    Ok(format!("{sliced}{footer}"))
}

fn slice_lines(content: &str, offset: u64, limit: u64) -> String {
    slice_lines_with_info(content, offset, limit).0
}

/// Why every line carries its file line number: #2267.
fn slice_lines_with_info(content: &str, offset: u64, limit: u64) -> (String, u64, u64) {
    let start = offset.saturating_sub(1) as usize;
    let all_lines: Vec<&str> = content.lines().skip(start).collect();
    let take = if limit == 0 { all_lines.len() } else { limit as usize };
    let kept: Vec<&str> = all_lines.into_iter().take(take).collect();
    let returned = kept.len() as u64;
    let end_offset = offset + returned.saturating_sub(1);
    let numbered = kept
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{}: {l}", offset + i as u64))
        .collect::<Vec<_>>()
        .join("\n");
    (numbered, returned, end_offset)
}


#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

/// The shape of `read`'s output, which real text can share: #2267, #3784.
fn numbered_lines(text: &str) -> Option<Vec<(u64, &str)>> {
    let mut lines: Vec<(u64, &str)> = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (number, rest) = numbered_line(line)?;
        if lines.last().is_some_and(|(last, _)| last + 1 != number) {
            return None;
        }
        lines.push((number, rest));
    }
    (lines.len() >= 2).then_some(lines)
}

fn numbered_line(line: &str) -> Option<(u64, &str)> {
    let (number, rest) = line.split_once(':')?;
    if !number.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let rest = if rest.is_empty() { rest } else { rest.strip_prefix(' ')? };
    Some((number.parse().ok()?, rest))
}

/// Whether numbered `text` may be pasted from `read`: the file holds no numbered line of its own,
/// or has one of these lines without its number, wherever it has moved to: #3784.
fn may_be_pasted(text: &str, file: &str) -> bool {
    let Some(lines) = numbered_lines(text) else { return false };
    let held = |(_, rest): &(u64, &str)| !rest.trim().is_empty() && file.lines().any(|line| line == *rest);
    !file.lines().any(|line| numbered_line(line).is_some()) || lines.iter().any(held)
}

/// A new or empty file can hold numbered lines; one that cannot be read may not be one.
fn write_may_be_pasted(content: &str, path: &Path) -> bool {
    let in_place_of = |file: String| file.trim().is_empty() || !may_be_pasted(content, &file);
    path.exists() && !read_whole_regular(path, WHOLE_FILE_MAX_BYTES).is_ok_and(in_place_of)
}

const NUMBERED_TEXT: &str = "starts with a number and `: `. If those are `read`'s line numbers, they are now part \
    of the file: take them out of it. If they belong in the file, there is nothing to do.";

fn execute_write(raw_args: &str, workspace_root: &Path) -> Result<String> {
    execute_write_hooked(raw_args, workspace_root, &|_| {})
}

/// A test seam between the resolve and the open: #3073.
fn execute_write_hooked(
    raw_args: &str,
    workspace_root: &Path,
    after_resolve: &dyn Fn(&Path),
) -> Result<String> {
    let args: WriteArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing write arguments: {raw_args}"))?;
    let path = resolve_write(&args.path, workspace_root)?;
    let numbered = numbered_lines(&args.content).is_some();
    if numbered && write_may_be_pasted(&args.content, &path) {
        return Ok("NOT WRITTEN — `content` still carries `read`'s `N: ` line-number prefix on every line. \
                   The prefix is not part of the file; remove it from each line and call `write` again. \
                   The file was not changed. If the numbers belong in the file, call `write` with an empty \
                   `content`, then call this `write` again."
            .to_string());
    }

    after_resolve(&path);
    let wrote = write_resolved(&path, &args.content)?;
    Ok(if numbered { format!("{wrote}\nEvery line of that `content` {NUMBERED_TEXT}") } else { wrote })
}

/// The open is `O_NOFOLLOW`, so a symlink planted after the resolve is refused: #3073.
fn write_resolved(path: &Path, content_str: &str) -> Result<String> {
    let path = path.to_path_buf();
    write_file_nofollow(&path, content_str.as_bytes())
        .with_context(|| format!("writing file: {:?}", workspace::shown(&path)))?;

    Ok(format!(
        "Wrote {} bytes to {}",
        content_str.len(),
        workspace::shown(&path)
    ))
}


#[derive(Debug, Deserialize)]
struct EditOp {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug, Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<EditOp>,
}

fn execute_edit(raw_args: &str, workspace_root: &Path) -> Result<String> {
    execute_edit_hooked(raw_args, workspace_root, &|_| {})
}

fn execute_edit_hooked(
    raw_args: &str,
    workspace_root: &Path,
    after_resolve: &dyn Fn(&Path),
) -> Result<String> {
    let args: EditArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing edit arguments: {raw_args}"))?;
    if args.edits.is_empty() {
        return Err(anyhow!("edit: edits[] must contain at least one entry"));
    }

    // Why resolve, then open with `O_NOFOLLOW`: #3073.
    let path = resolve_read(&args.path, workspace_root)?;
    after_resolve(&path);
    edit_resolved(&path, &args.edits)
}

fn edit_resolved(path: &Path, edits: &[EditOp]) -> Result<String> {
    let path = path.to_path_buf();
    let original = read_whole_regular(&path, WHOLE_FILE_MAX_BYTES)
        .with_context(|| format!("reading file for edit: {:?}", workspace::shown(&path)))?;

    if let Some(refusal) = refuse_pasted(edits, &original) {
        return Ok(refusal);
    }

    let (content, total_replacements) = apply_edits(original, edits, &path)?;

    write_file_nofollow(&path, content.as_bytes())
        .with_context(|| format!("writing edited file: {:?}", workspace::shown(&path)))?;

    let edit_count = edits.len();
    let numbered = |op: &EditOp| numbered_lines(&op.new_string).is_some() && numbered_lines(&op.old_string).is_none();
    let note = if edits.iter().any(numbered) {
        format!("\nEvery line of that `new_string` {NUMBERED_TEXT}")
    } else {
        String::new()
    };
    Ok(format!(
        "Edited {} ({edit_count} edit{} applied; {total_replacements} replacement{} total){note}",
        workspace::shown(&path),
        if edit_count == 1 { "" } else { "s" },
        if total_replacements == 1 { "" } else { "s" }
    ))
}

fn apply_edits(
    initial: String,
    edits: &[EditOp],
    path: &Path,
) -> Result<(String, usize)> {
    let mut content = initial;
    let mut total_replacements: usize = 0;

    for (idx, op) in edits.iter().enumerate() {
        check_edit(op, idx)?;
        let (old, new) = in_the_files_line_endings(&content, op);
        let count = content.matches(old.as_ref()).count();
        if count == 1 && !op.replace_all && overlaps_differ(&content, &old, &new) {
            return Err(anyhow!(
                "edit: edits[{idx}].old_string appears more than once in {:?}, at overlapping places. \
                 Provide more surrounding context to make old_string unique.",
                workspace::shown(path)
            ));
        }
        check_placement(count, op.replace_all, idx, path)?;
        let replacements = if op.replace_all { count } else { 1 };
        content = content.replacen(old.as_ref(), &new, replacements);
        total_replacements += replacements;
    }
    Ok((content, total_replacements))
}

/// Why the file decides: #3784.
fn refuse_pasted(edits: &[EditOp], file: &str) -> Option<String> {
    const REFUSED: &str = "NOT EDITED — an `old_string`/`new_string` still carries `read`'s `N: ` line-number prefix on every line. \
        The prefix is not part of the file; remove it and call `edit` again. The file was not changed.";
    let old_is_pasted = |op: &EditOp| {
        numbered_lines(&op.old_string).is_some() && !file.contains(in_the_files_line_endings(file, op).0.as_ref())
    };
    if edits.iter().any(old_is_pasted) {
        return Some(REFUSED.to_string());
    }
    let new_is_pasted = |op: &EditOp| !keeps_a_numbered_line(op) && may_be_pasted(&op.new_string, file);
    edits.iter().any(new_is_pasted).then(|| {
        format!(
            "{REFUSED} If the numbers belong in the file, call `edit` with only the first numbered line as `new_string`, \
             then call `edit` again with that line as `old_string` and all the lines as `new_string`."
        )
    })
}

/// A numbered line the edit replaces is the file's own, so the ones around it are too.
fn keeps_a_numbered_line(op: &EditOp) -> bool {
    op.new_string.lines().any(|line| numbered_line(line).is_some() && op.old_string.lines().any(|old| old == line))
}

fn check_edit(op: &EditOp, idx: usize) -> Result<()> {
    if op.old_string.is_empty() {
        return Err(anyhow!("edit: edits[{idx}].old_string cannot be empty"));
    }
    if op.old_string == op.new_string {
        return Err(anyhow!(
            "edit: edits[{idx}].old_string and new_string are identical — no change to apply"
        ));
    }
    Ok(())
}

fn check_placement(count: usize, replace_all: bool, idx: usize, path: &Path) -> Result<()> {
    if count == 0 {
        return Err(anyhow!(
            "edit: edits[{idx}].old_string not found in {:?} \
             (checked against the current state after prior edits in this call). \
             Did you mean to use `write` to create a new file?",
            workspace::shown(path)
        ));
    }
    if count > 1 && !replace_all {
        return Err(anyhow!(
            "edit: edits[{idx}].old_string appears {count} times in {:?}. \
             Pass replace_all=true to replace every occurrence, or \
             provide more surrounding context to make old_string unique.",
            workspace::shown(path)
        ));
    }
    Ok(())
}

/// Whether the one place `matches` counts hides another, starting inside it, whose edit gives a
/// different file: #3784.
fn overlaps_differ(content: &str, old: &str, new: &str) -> bool {
    let Some(first) = content.find(old) else { return false };
    let edited = |at: usize| [&content[..at], new, &content[at + old.len()..]].concat();
    (first + 1..first + old.len())
        .filter(|&at| content.is_char_boundary(at) && content[at..].starts_with(old))
        .any(|at| edited(at) != edited(first))
}

/// `read` shows a CRLF file without its `\r`, so an edit that names none gets the file's: #3747.
fn in_the_files_line_endings<'a>(content: &str, op: &'a EditOp) -> (Cow<'a, str>, Cow<'a, str>) {
    let as_sent = (Cow::Borrowed(op.old_string.as_str()), Cow::Borrowed(op.new_string.as_str()));
    if op.old_string.contains('\r') || op.new_string.contains('\r') {
        return as_sent;
    }
    let (old, new) = (op.old_string.replace('\n', "\r\n"), op.new_string.replace('\n', "\r\n"));
    let only_crlf_matches = !content.contains(&op.old_string) && content.contains(&old);
    if only_crlf_matches || every_line_ends_in_crlf(content) {
        return (Cow::Owned(old), Cow::Owned(new));
    }
    as_sent
}

fn every_line_ends_in_crlf(content: &str) -> bool {
    let crlf = content.matches("\r\n").count();
    crlf > 0 && crlf == content.matches('\n').count()
}


const SEARCH_EXCLUDED_DIRS: &[&str] = &[
    "node_modules",
    "dist",
    "build",
    "target",
    "coverage",
];

const SEARCH_LINE_MAX_CHARS: usize = 200;

#[derive(Debug, Deserialize)]
struct SearchArgs {
    pattern: String,
    path: String,
    #[serde(default)]
    max_results: Option<usize>,
}

fn execute_search(raw_args: &str, workspace_root: &Path) -> Result<String> {
    let args: SearchArgs = serde_json::from_str(raw_args)
        .with_context(|| format!("parsing search arguments: {raw_args}"))?;

    if args.pattern.is_empty() {
        return Err(anyhow!("search: pattern cannot be empty"));
    }

    let max_results = args.max_results.unwrap_or(50).clamp(1, 500);

    let resolved = resolve_read(&args.path, workspace_root)?;
    let canonical_root = workspace_root
        .canonicalize()
        .with_context(|| format!("workspace root unavailable: {:?}", workspace::shown(workspace_root)))?;

    let meta = std::fs::symlink_metadata(&resolved)
        .with_context(|| format!("stat: {:?}", workspace::shown(&resolved)))?;

    let mut found = Found::default();
    if meta.is_file() {
        search_file(&resolved, &canonical_root, &args.pattern, &mut found, max_results);
    } else if meta.is_dir() {
        search_dir(&resolved, &canonical_root, &args.pattern, &mut found, max_results);
    } else {
        return Err(anyhow!(
            "search: path is neither a file nor a directory: {:?}", workspace::shown(&resolved)
        ));
    }

    let hits = &found.hits;
    let cut_note = found.cut_note();
    if hits.is_empty() {
        Ok(format!(
            "No matches for pattern {:?} in {}.{cut_note}",
            args.pattern, args.path
        ))
    } else {
        let capped_marker = if hits.len() >= max_results {
            format!("\n[capped at {max_results} matches; refine pattern or narrow path to see more]")
        } else {
            String::new()
        };
        Ok(format!("{}{}{cut_note}", hits.join("\n"), capped_marker))
    }
}

#[derive(Default)]
struct Found {
    hits: Vec<String>,
    cut: Vec<String>,
}

const SEARCH_CUT_NAMED: usize = 10;

impl Found {
    fn cut_note(&self) -> String {
        if self.cut.is_empty() {
            return String::new();
        }
        let named = self.cut.iter().take(SEARCH_CUT_NAMED).cloned().collect::<Vec<_>>().join(", ");
        let more = self.cut.len().saturating_sub(SEARCH_CUT_NAMED);
        let more = if more > 0 { format!(" and {more} more") } else { String::new() };
        format!(
            "\n[larger than {SEARCH_FILE_MAX_BYTES} bytes, so only their first {SEARCH_FILE_MAX_BYTES} bytes were searched: {named}{more}]"
        )
    }
}

/// `None` for a binary file. Text in another encoding is decoded as `read` decodes it: #3784.
fn searchable_text(start: &workspace::FileStart) -> Option<Cow<'_, str>> {
    match std::str::from_utf8(&start.bytes) {
        Ok(text) => Some(Cow::Borrowed(text)),
        Err(_) if start.bytes.contains(&0) => None,
        Err(_) => Some(String::from_utf8_lossy(&start.bytes)),
    }
}

fn search_file(
    path: &Path,
    ws_root: &Path,
    pattern: &str,
    found: &mut Found,
    max: usize,
) {
    if found.hits.len() >= max {
        return;
    }

    let Ok(start) = read_regular(path, SEARCH_FILE_MAX_BYTES) else { return };
    let Some(content) = searchable_text(&start) else { return };

    let rel = path.strip_prefix(ws_root).unwrap_or(path);
    let rel_display = rel.display();
    if !start.whole {
        found.cut.push(rel_display.to_string());
    }

    for (idx, line) in content.lines().enumerate() {
        if found.hits.len() >= max {
            break;
        }
        if line.contains(pattern) {
            let line_str = if line.chars().count() > SEARCH_LINE_MAX_CHARS {
                let prefix: String =
                    line.chars().take(SEARCH_LINE_MAX_CHARS - 3).collect();
                format!("{prefix}...")
            } else {
                line.to_string()
            };
            found.hits.push(format!("{rel_display}:{}:{line_str}", idx + 1));
        }
    }
}

fn search_dir(dir: &Path, ws_root: &Path, pattern: &str, found: &mut Found, max: usize) {
    if found.hits.len() >= max {
        return;
    }

    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    let mut sorted: Vec<_> = entries.filter_map(|e| e.ok()).collect();
    sorted.sort_by_key(|e| e.file_name());

    for entry in sorted {
        if found.hits.len() >= max {
            break;
        }

        let name = entry.file_name();
        let name_str = name.to_string_lossy();

        if name_str.starts_with('.') {
            continue;
        }
        if SEARCH_EXCLUDED_DIRS.contains(&name_str.as_ref()) {
            continue;
        }

        let sym_meta = match std::fs::symlink_metadata(entry.path()) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if sym_meta.file_type().is_symlink() {
            continue;
        }

        let path = entry.path();
        if sym_meta.is_dir() {
            search_dir(&path, ws_root, pattern, found, max);
        } else if sym_meta.is_file() {
            search_file(&path, ws_root, pattern, found, max);
        }
    }
}

#[cfg(test)]
mod bounds_tests;

#[cfg(test)]
mod tests {
    /// Exhaustive over `Tool::ALL`, so a new tool is classified here too: #3074.
    #[test]
    fn may_change_workspace_for_every_tool() {
        for tool in Tool::ALL {
            let expected = match tool {
                Tool::Bash | Tool::Write | Tool::Edit | Tool::CreateFinding | Tool::CreateMod => true,
                Tool::Echo | Tool::Read | Tool::Search => false,
            };
            assert_eq!(tool.may_change_workspace(), expected, "{}", tool.name());
        }
    }

    // The wire names are the model-facing contract, so the whole set is a golden: #2268.
    #[test]
    fn the_wire_name_set_is_exactly_this() {
        let names: Vec<&str> = super::Tool::ALL.iter().map(|t| t.name()).collect();
        assert_eq!(names, ["echo", "bash", "read", "write", "edit", "search", "create_finding", "create_mod"]);
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "duplicate wire name in {names:?}");
    }


    use super::*;
    use std::fs;

    fn fresh_workspace() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("darkmux-runtime-tools-test").tempdir().expect("create tempdir")
    }


    #[test]
    fn echo_returns_text_arg() {
        let result = dispatch("echo", r#"{"text": "hello"}"#).result;
        assert_eq!(result, "hello");
    }

    #[test]
    fn unknown_tool_returns_error_message_not_panic() {
        let result = dispatch("teleport", r#"{}"#).result;
        assert!(result.contains("not available"));
    }


    #[test]
    fn bash_returns_stdout_and_exit_code() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"command": "echo from-bash"}).to_string();
        let result = execute_bash(&raw, ws.path()).unwrap();
        assert!(result.contains("exit: 0"));
        assert!(result.contains("from-bash"));
    }

    /// Why: #3073.
    #[test]
    fn bash_caps_each_stream_and_says_how_much_was_dropped() {
        let ws = fresh_workspace();
        let total = BASH_STREAM_MAX_BYTES * 4;
        let command = format!(
            "head -c {total} /dev/zero | tr '\\0' 'o'; head -c {total} /dev/zero | tr '\\0' 'e' >&2; echo done"
        );
        let raw = serde_json::json!({"command": command}).to_string();
        let result = execute_bash(&raw, ws.path()).unwrap();
        assert!(result.starts_with("exit: 0\n"), "the command must finish: {}", &result[..80.min(result.len())]);
        assert!(result.len() < BASH_STREAM_MAX_BYTES * 3, "both streams capped, got {} bytes", result.len());
        let dropped = total + 5 - BASH_STREAM_MAX_BYTES; // stdout also carries "done\n"
        assert!(
            result.contains(&format!("[output truncated: {dropped} more bytes of stdout not shown]")),
            "stdout marker names the count"
        );
        let dropped_err = total - BASH_STREAM_MAX_BYTES;
        assert!(
            result.contains(&format!("[output truncated: {dropped_err} more bytes of stderr not shown]")),
            "stderr marker names the count"
        );
    }

    #[test]
    fn bash_output_under_the_cap_carries_no_marker() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"command": "echo small"}).to_string();
        let result = execute_bash(&raw, ws.path()).unwrap();
        assert!(!result.contains("output truncated"));
    }

    #[test]
    fn bash_captures_stderr() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"command": "echo oops >&2"}).to_string();
        let result = execute_bash(&raw, ws.path()).unwrap();
        assert!(result.contains("oops"));
    }

    #[test]
    fn bash_runs_in_workspace_cwd() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"command": "pwd"}).to_string();
        let result = execute_bash(&raw, ws.path()).unwrap();
        let expected_pwd = ws.path().canonicalize().unwrap();
        assert!(
            result.contains(&expected_pwd.to_string_lossy().to_string()),
            "expected pwd output to contain {expected_pwd:?}, got: {result}"
        );
    }

    /// Why: #2215. Runs on a thread with a bounded `recv_timeout` so the bug fails
    /// loudly instead of hanging the test binary.
    #[test]
    fn bash_does_not_hang_past_a_backgrounded_grandchild_holding_the_pipe() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({
            "command": "( sleep 5 & ) ; echo parent-done",
            "timeout_seconds": 1,
        })
        .to_string();

        let ws_path = ws.path().to_path_buf();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = execute_bash(&raw, &ws_path);
            let _ = tx.send(result);
        });

        let result = rx.recv_timeout(std::time::Duration::from_secs(3));
        assert!(
            result.is_ok(),
            "execute_bash did not return within 3s for a 1s bash timeout — it is blocked \
             reading stdout to EOF past a backgrounded grandchild's lifetime, exactly the \
             #2215 field mechanism (a `cmd &` inside the tool call outlives the killed \
             direct child and keeps the pipe open)"
        );
    }

    /// Unique per test binary, so a leftover from another run cannot satisfy `pgrep`.
    #[cfg(unix)]
    fn sleep_marker(tag: u32) -> String {
        format!("221{tag}.{}", std::process::id())
    }

    /// Retried for ~3s: the kill is synchronous, the reaping is not.
    #[cfg(unix)]
    fn sleep_survivors(m: &str) -> String {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            let found = Command::new("pgrep")
                .args(["-f", &format!("sleep {m}")])
                .output()
                .expect("pgrep must be available");
            let out = String::from_utf8_lossy(&found.stdout).trim().to_string();
            if out.is_empty() || std::time::Instant::now() >= deadline {
                return out;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Why: #3783.
    #[test]
    fn a_124_is_darkmuxs_timeout_only_once_the_limit_is_up() {
        let limit = Duration::from_secs(60);
        assert!(!is_timeout_exit(124, Duration::from_secs(1), limit), "the command's own 124");
        assert!(!is_timeout_exit(124, limit - Duration::from_millis(1), limit));
        assert!(is_timeout_exit(124, limit, limit), "`timeout` fired");
        assert!(!is_timeout_exit(1, limit, limit), "another code at the limit is the command's own");
    }

    /// A lone command replaces the shell, so its signal is the shell's own: #3784.
    #[test]
    #[cfg(unix)]
    fn a_command_killed_by_a_signal_names_the_signal() {
        use crate::failure_rate::{classify_outcome, ToolOutcome};
        let ws = fresh_workspace();
        let run = |command: &str| execute_bash(&serde_json::json!({"command": command}).to_string(), ws.path()).unwrap();
        let rows = [
            ("kill -SEGV $$", 139, "exit: 139 (killed by SIGSEGV)\n"),
            ("kill -KILL $$", 137, "exit: 137 (killed by SIGKILL)\n"),
            ("kill -USR1 $$", 128 + libc::SIGUSR1, &format!("exit: {} (killed by signal {})\n", 128 + libc::SIGUSR1, libc::SIGUSR1)),
            ("exit 139", 139, "exit: 139\n"),
        ];
        for (command, exit_code, first_line) in rows {
            let out = run(command);
            assert!(out.starts_with(first_line), "{command}: {out}");
            assert_eq!(classify_outcome("bash", &out), ToolOutcome::Reported { exit_code }, "{command}");
        }
    }

    /// Bites where a `timeout` is on PATH, as in the runtime image. Why: #3783.
    #[test]
    fn a_nested_timeout_is_the_commands_result_and_ours_is_a_failure() {
        use crate::failure_rate::{classify_outcome, ToolOutcome};
        let ws = fresh_workspace();
        let run = |command: &str, secs: u64| {
            let raw = serde_json::json!({"command": command, "timeout_seconds": secs}).to_string();
            execute_bash(&raw, ws.path()).unwrap()
        };
        let own = run("exit 124", 60);
        assert!(own.starts_with("exit: 124\n"), "{own}");
        assert_eq!(classify_outcome("bash", &own), ToolOutcome::Reported { exit_code: 124 });

        let ours = run("sleep 30", 1);
        assert!(ours.contains("(TIMED OUT after 1s)"), "{ours}");
        assert!(matches!(classify_outcome("bash", &ours), ToolOutcome::Failed { .. }), "{ours}");
    }

    /// busybox's `timeout` never exits 124, so the image needs GNU's. Why: #3783.
    #[test]
    fn the_runtime_image_installs_coreutils() {
        let dockerfile = include_str!("../../Dockerfile");
        let installed = dockerfile.rsplit("RUN apk add").next().unwrap().split("\n\n").next().unwrap();
        assert!(installed.split_whitespace().any(|w| w == "coreutils"), "{installed}");
    }

    /// Why: #2215.
    #[test]
    #[cfg(unix)]
    fn the_group_kill_reaches_the_grandchild_that_held_the_pipe() {
        let ws = fresh_workspace();
        let m = sleep_marker(1);
        let raw = serde_json::json!({
            "command": format!("sleep {m} & echo parent-done"),
            "timeout_seconds": 1,
        })
        .to_string();

        let started = std::time::Instant::now();
        let out = execute_bash(&raw, ws.path()).expect("execute_bash must return");
        let elapsed = started.elapsed();
        eprintln!("--- returned in {elapsed:?} ---\n{out}\n---");

        let left = sleep_survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();

        assert!(elapsed < Duration::from_secs(8), "took {elapsed:?}");
        assert!(out.contains("parent-done"), "the command's own output is still captured: {out}");
        assert!(left.is_empty(), "the pipe-holding grandchild survived the group kill: {left}");
        assert!(out.starts_with("exit: 0"), "the command's own exit is reported: {out}");
        assert!(
            !out.contains("TIMED OUT"),
            "a command that finished inside its bound must not be labelled a timeout: {out}"
        );
        assert!(
            out.contains("left running kept its output stream open"),
            "and the model is told what actually happened, and how to avoid it: {out}"
        );
    }

    /// Without this, a runner that always kills would leave the test above green.
    #[test]
    #[cfg(unix)]
    fn a_productive_command_inside_its_own_timeout_is_neither_killed_nor_marked() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({
            "command": "for i in 1 2 3 4 5 6; do echo tick-$i; sleep 0.3; done",
            "timeout_seconds": 20,
        })
        .to_string();
        let started = std::time::Instant::now();
        let out = execute_bash(&raw, ws.path()).expect("execute_bash must return");
        let elapsed = started.elapsed();
        assert!(out.starts_with("exit: 0"), "a productive command exits cleanly: {out}");
        assert!(!out.contains("TIMED OUT"), "and is never marked timed out: {out}");
        assert!(out.contains("tick-6"), "with its full output captured: {out}");
        assert!(elapsed >= Duration::from_millis(1500), "it really did run for a while: {elapsed:?}");
    }

    /// Why: #2215.
    #[test]
    #[cfg(unix)]
    fn with_no_timeout_binary_the_runners_own_deadline_still_kills_the_command() {
        if has_timeout_command() {
            // Where `timeout` exists it fires first, and this would measure that instead.
            return;
        }
        let ws = fresh_workspace();
        let m = sleep_marker(2);
        let raw = serde_json::json!({
            "command": format!("sleep {m}"),
            "timeout_seconds": 1,
        })
        .to_string();
        let started = std::time::Instant::now();
        let out = execute_bash(&raw, ws.path()).expect("execute_bash must return");
        let elapsed = started.elapsed();
        let left = sleep_survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        eprintln!("--- returned in {elapsed:?} ---\n{out}\n---");
        assert!(elapsed < Duration::from_secs(10), "the deadline must bound it, took {elapsed:?}");
        assert!(out.starts_with("exit: -1 (TIMED OUT after 1s)\n"), "and say so, not name darkmux's own kill: {out}");
        assert!(left.is_empty(), "the command survived its own deadline: {left}");
    }


    // Why the runtime reads the source itself: #3894.
    fn finding_workspace(body: &str) -> tempfile::TempDir {
        let ws = fresh_workspace();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/a.rs"), body).unwrap();
        ws
    }

    fn numbered_src(n: usize, hit_line: usize, hit: &str) -> String {
        (1..=n)
            .map(|i| if i == hit_line { hit.to_string() } else { format!("// filler {i}") })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn last_finding(out: &Path) -> serde_json::Value {
        let body = std::fs::read_to_string(out.join(FINDINGS_FILE)).expect("findings file");
        let line = body.lines().rfind(|l| !l.trim().is_empty()).expect("a record");
        serde_json::from_str(line).expect("valid json")
    }

    fn report(ws: &Path, out: &Path, line: u32, evidence: &str) -> String {
        let raw = serde_json::json!({
            "file": "src/a.rs", "line": line, "pattern": "p",
            "evidence": evidence, "why": "w",
        })
        .to_string();
        execute_create_finding(&raw, out, ws).unwrap().result
    }

    /// Why: #2431.
    #[test]
    fn the_on_disk_record_carries_the_models_structured_answer() {
        let ws = finding_workspace(&numbered_src(5, 2, "  if (a && b) {"));
        let out = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({
            "file": "src/a.rs", "line": 2, "pattern": "p",
            "evidence": "  if (a && b) {", "why": "w", "answer": "cannot_tell",
        })
        .to_string();
        execute_create_finding(&raw, out.path(), ws.path()).unwrap();
        let record = last_finding(out.path());
        assert_eq!(record["answer"], serde_json::json!("cannot_tell"), "{record}");
    }

    #[test]
    fn the_on_disk_record_carries_a_null_answer_when_the_model_omitted_it() {
        let ws = finding_workspace(&numbered_src(5, 2, "  if (a && b) {"));
        let out = tempfile::tempdir().unwrap();
        report(ws.path(), out.path(), 2, "  if (a && b) {");
        let record = last_finding(out.path());
        assert_eq!(record["answer"], serde_json::Value::Null, "{record}");
    }

    #[test]
    fn an_accepted_report_returns_the_emission_verbatim_with_its_ordinal_and_a_rejected_one_returns_none() {
        // Why: #2272.
        let ws = finding_workspace(&numbered_src(20, 7, "  if (a && b && c) {"));
        let out = tempfile::tempdir().unwrap();
        let why = "y".repeat(2_000);
        let raw = serde_json::json!({
            "path": "src/a.rs", "line": 7, "pattern": "p",
            "evidence": "  if (a && b && c) {", "why": why,
            "extra_the_model_chose_to_add": {"rect": [1, 2, 3, 4]},
        })
        .to_string();
        let run = execute_create_finding(&raw, out.path(), ws.path()).unwrap();
        assert!(run.result.starts_with("Recorded."), "{}", run.result);
        let emitted = run.emitted.expect("an accepted report returns its emission");
        let verbatim: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(emitted, verbatim, "the emission is the model's arguments, untouched: no alias normalization, no dropped keys");
        assert_eq!(emitted["why"].as_str().unwrap().len(), 2_000);
        assert_eq!(run.emit_seq, Some(1), "first accepted report in this dispatch");

        let second = execute_create_finding(&raw, out.path(), ws.path()).unwrap();
        assert_eq!(second.emit_seq, Some(2), "the ordinal is the findings-file count, so it survives a resume");

        let rejected = execute_create_finding(
            &serde_json::json!({"file": "src/a.rs", "line": 3, "pattern": "p",
                "evidence": "not what line 3 says", "why": "w"}).to_string(),
            out.path(), ws.path(),
        )
        .unwrap();
        assert!(rejected.result.starts_with("REJECTED"), "{}", rejected.result);
        assert!(rejected.emitted.is_none() && rejected.emit_seq.is_none(), "a rejected report emits nothing");
    }

    /// Why: #2386.
    #[test]
    fn execute_create_finding_with_hands_the_backticked_key_back_in_the_result() {
        let ws = finding_workspace(&numbered_src(5, 2, "  if (a && b) {"));
        let out = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({
            "file": "src/a.rs", "line": 2, "pattern": "p",
            "evidence": "  if (a && b) {", "why": "w",
        })
        .to_string();
        let run = execute_create_finding_with(&raw, out.path(), ws.path(), Some("me")).unwrap();
        assert!(run.result.contains("`me/1`"), "the key the host will file this under: {}", run.result);
        assert_eq!(run.emit_seq, Some(1));
    }

    // Why both forms: #2267.
    #[test]
    fn a_line_that_literally_starts_with_its_own_number_is_accepted_in_both_quote_forms() {
        let ws = finding_workspace(&numbered_src(90, 82, "82: foo"));
        let out = tempfile::tempdir().unwrap();
        let compliant = report(ws.path(), out.path(), 82, "82: foo");
        assert!(compliant.starts_with("Recorded."), "compliant (stripped) quote must be accepted: {compliant}");
        let verbatim = report(ws.path(), out.path(), 82, "82: 82: foo");
        assert!(verbatim.starts_with("Recorded."), "verbatim read quote must be accepted: {verbatim}");
        let wrong = report(ws.path(), out.path(), 82, "83: 82: foo");
        assert!(wrong.starts_with("REJECTED"), "a prefix naming another line is still a mismatch: {wrong}");
    }

    #[test]
    fn a_leading_space_before_the_prefix_does_not_reject_the_quote() {
        let ws = finding_workspace(&numbered_src(90, 7, "  if (a && b && c) {"));
        let out = tempfile::tempdir().unwrap();
        let r = report(ws.path(), out.path(), 7, " 7:   if (a && b && c) {");
        assert!(r.starts_with("Recorded."), "{r}");
    }

    // Why: #2267.
    #[test]
    fn write_refuses_content_that_still_carries_reads_line_prefixes() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.py"), "x = 1
y = 2
").unwrap();
        let raw = serde_json::json!({"path": "a.py", "content": "1: x = 1\n2: y = 3\n"}).to_string();
        let r = execute_write(&raw, ws.path()).unwrap();
        assert!(r.starts_with("NOT WRITTEN"), "{r}");
        assert!(r.contains("line-number prefix"), "{r}");
        assert_eq!(fs::read_to_string(ws.path().join("a.py")).unwrap(), "x = 1\ny = 2\n", "the file must be untouched");
    }

    /// Why: #406.
    #[test]
    fn a_call_recovered_from_xml_writes_and_searches_the_text_the_model_wrote() {
        let recovered = |xml: &str, tool: &str| {
            let mut m = crate::lmstudio::Message::assistant(xml);
            crate::plain_text_tool_calls::promote_plain_text_tool_calls(&mut m, &[tool.to_string()].into());
            m.tool_calls.expect("recovered")[0].function.arguments.clone()
        };
        let ws = fresh_workspace();
        fs::write(ws.path().join("other.txt"), "the name without quotes").unwrap();
        let raw = recovered(
            "<tool_call><function=write><parameter=path>package.json</parameter>\
             <parameter=content>\n{\n  \"name\": \"demo\"\n}\n</parameter></function></tool_call>",
            "write",
        );
        execute_write(&raw, ws.path()).expect("the write is accepted");
        assert_eq!(fs::read_to_string(ws.path().join("package.json")).unwrap(), "{\n  \"name\": \"demo\"\n}");
        let raw = recovered(
            "<tool_call><function=search><parameter=pattern>\"name\"</parameter>\
             <parameter=path>.</parameter><parameter=max_results>5</parameter></function></tool_call>",
            "search",
        );
        let found = execute_search(&raw, ws.path()).unwrap();
        assert!(found.contains("package.json") && !found.contains("other.txt"), "{found}");
    }

    #[test]
    fn write_accepts_content_whose_lines_merely_start_with_a_number() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"path": "list.md", "content": "1: apples\n1: pears\n7: plums\n"}).to_string();
        let r = execute_write(&raw, ws.path()).unwrap();
        assert!(!r.starts_with("NOT WRITTEN"), "{r}");
    }

    const MAYBE_PASTED: &str = "starts with a number and `: `";

    /// Only the file itself can tell `read`'s prefix from text that looks like it: #3784.
    #[test]
    fn write_refuses_numbered_lines_that_may_be_pasted_from_read() {
        // (case, the file before, the content sent, written, and written with a note)
        let rows = [
            ("a new file", None, "200: OK\n201: Created\n", true, true),
            ("an empty file", Some("\n"), "1: one\n2: two\n", true, true),
            ("over a file with no numbered line", Some("x = 1\ny = 2\n"), "1: x = 10\n2: y = 20\n", false, false),
            ("a line added on top, renumbered", Some("def a():\n    return 1\n"), "1: import os\n2: def a():\n3:     return 1\n", false, false),
            ("the file grew since it was read", Some("import os\ndef a():\n    return 1\n"), "1: def a():\n2:     return 3\n", false, false),
            ("a numbered file as read shows it", Some("7: one\n8: two\n"), "2: 7: one\n3: 8: zwei\n", false, false),
            ("over a file with one numbered line", Some("ok\n200: OK\n"), "200: OK\n201: Created\n", true, true),
            ("over a file that is numbered itself", Some("1: one\n2: two\n"), "1: one\n2: zwei\n", true, true),
            ("one line kept from the file", Some("x = 1\ny = 2\n"), "1: x = 1\n2: y = 3\n", false, false),
            ("read from the middle of the file", Some("a\nb\nc\n"), "2: b\n3: z\n", false, false),
            ("a CRLF file", Some("a\r\nb\r\n"), "1: a\n2: z\n", false, false),
            ("only a blank line in common", Some("9: a\n\n"), "1: x\n2: \n3: y\n", true, true),
            ("a numbered Latin-1 file, which cannot be read", Some("caf\u{e9}\n200: OK\n"), "200: OK\n201: Created\n", false, false),
            ("a single numbered line", Some("x = 1\n"), "1: y = 1\n", true, false),
            ("not numbered", Some("a\n"), "a\nb\n", true, false),
        ];
        for (name, before, content, written, noted) in rows {
            let ws = fresh_workspace();
            let file = ws.path().join("f.txt");
            // One byte for each character, so a row can hold a Latin-1 file.
            let latin1 = |text: &str| text.chars().map(|c| u8::try_from(c).unwrap()).collect::<Vec<u8>>();
            if let Some(before) = before {
                fs::write(&file, latin1(before)).unwrap();
            }
            let raw = serde_json::json!({"path": "f.txt", "content": content}).to_string();
            let said = execute_write(&raw, ws.path()).unwrap();
            assert_eq!(said.starts_with("Wrote"), written, "{name}: {said}");
            assert_eq!(said.contains(MAYBE_PASTED), noted, "{name}: {said}");
            let expected = if written { content } else { before.unwrap() };
            assert_eq!(fs::read(&file).unwrap(), latin1(expected), "{name}");
        }
    }

    /// The way out each refusal names, done to the letter: #3784.
    #[test]
    fn numbered_lines_that_belong_in_the_file_can_be_written_as_the_refusal_says() {
        let numbered = "200: OK\n201: Created";
        for before in ["# statuses go here\n", "OK\nCreated\n", "caf\u{e9} OK\nOK\n"] {
            let ws = fresh_workspace();
            let file = ws.path().join("f.txt");
            fs::write(&file, before).unwrap();
            let write = |content: &str| execute_write(&serde_json::json!({"path": "f.txt", "content": content}).to_string(), ws.path()).unwrap();
            let refused = write(numbered);
            assert!(refused.ends_with("If the numbers belong in the file, call `write` with an empty `content`, then call this `write` again."), "{refused}");
            write("");
            assert!(write(numbered).starts_with("Wrote"), "{before:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), numbered);
        }
        for (before, old) in [("# statuses go here\n", "# statuses go here"), ("OK\nCreated\nOK\n", "OK\nCreated")] {
            let ws = fresh_workspace();
            let file = ws.path().join("f.txt");
            fs::write(&file, before).unwrap();
            let edit = |old: &str, new: &str| {
                let edits = serde_json::json!([{"old_string": old, "new_string": new}]);
                execute_edit(&serde_json::json!({"path": "f.txt", "edits": edits}).to_string(), ws.path()).unwrap()
            };
            let refused = edit(old, numbered);
            assert!(refused.ends_with(
                "If the numbers belong in the file, call `edit` with only the first numbered line as `new_string`, \
                 then call `edit` again with that line as `old_string` and all the lines as `new_string`."
            ), "{refused}");
            edit(old, "200: OK");
            assert!(edit("200: OK", numbered).starts_with("Edited"), "{before:?}");
            assert_eq!(fs::read_to_string(&file).unwrap(), before.replacen(old, numbered, 1));
        }
    }

    /// Why: #3784.
    #[test]
    fn edit_refuses_numbered_lines_only_where_they_are_not_the_files_own() {
        let statuses = "ok:\n200: OK\n201: Created\n";
        // (case, the file, old_string, new_string, edited, and edited with a note)
        let rows = [
            ("the file's own numbered lines", statuses, "200: OK\n201: Created", "200: OK\n201: Made", true, false),
            ("its own lines, numbered like the file", "1: a\n2: b\n", "1: a\n2: b", "1: A\n2: B", true, false),
            ("numbered lines are new to the file", "map:\nTODO\n", "TODO", "200: OK\n201: Created", false, false),
            ("more lines for a numbered file", "1: a\nTODO\n", "TODO", "2: b\n3: c", true, true),
            ("numbered from another line, one changed", "import os\nx = 1\ny = 2\n", "x = 1\ny = 2", "7: x = 10\n8: y = 2", false, false),
            ("pasted around a blank line", "x = 1\n\ny = 2\n", "x = 1\n\ny = 2", "7: x = 10\n\n8: y = 20", false, false),
            ("numbered from another line, all changed", "import os\nx = 1\ny = 2\n", "x = 1\ny = 2", "7: x = 10\n8: y = 20", false, false),
            ("old_string pasted from read", "a\nb\n", "1: a\n2: b", "c\nd", false, false),
            ("a numbered file as read shows it", "7: one\n8: two\n", "7: one\n8: two", "1: 7: one\n2: 8: zwei", false, false),
            ("new_string numbered from where old_string starts", "x\ny = 2\nz = 3\n", "y = 2\nz = 3", "2: y = 20\n3: z = 30", false, false),
            ("new_string repeats a line of the file", "x\n5: y\nz\n", "z", "2: x\n3: w", false, false),
        ];
        for (name, before, old, new, edited, noted) in rows {
            let ws = fresh_workspace();
            let file = ws.path().join("f.txt");
            fs::write(&file, before).unwrap();
            let raw = serde_json::json!({"path": "f.txt", "edits": [{"old_string": old, "new_string": new}]}).to_string();
            let said = execute_edit(&raw, ws.path()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(said.starts_with("Edited"), edited, "{name}: {said}");
            assert_eq!(said.contains(MAYBE_PASTED), noted, "{name}: {said}");
            let expected = if edited { before.replace(old, new) } else { before.to_string() };
            assert_eq!(fs::read_to_string(&file).unwrap(), expected, "{name}");
        }
    }

    #[test]
    fn edit_refuses_a_new_string_that_still_carries_reads_line_prefixes() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.py"), "x = 1\ny = 2\nz = 3\n").unwrap();
        let raw = serde_json::json!({
            "path": "a.py",
            "edits": [{"old_string": "y = 2\nz = 3", "new_string": "2: y = 20\n3: z = 30"}]
        })
        .to_string();
        let r = execute_edit(&raw, ws.path()).unwrap();
        assert!(r.starts_with("NOT EDITED"), "{r}");
        assert_eq!(fs::read_to_string(ws.path().join("a.py")).unwrap(), "x = 1\ny = 2\nz = 3\n");
    }


    fn mod_workspace() -> tempfile::TempDir {
        let ws = fresh_workspace();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::write(ws.path().join("src/patch.diff"), b"--- a\n+++ b\n").unwrap();
        ws
    }

    fn last_mod(out: &Path) -> serde_json::Value {
        let body = std::fs::read_to_string(out.join(MODS_FILE)).expect("mods file");
        let line = body.lines().rfind(|l| !l.trim().is_empty()).expect("a record");
        serde_json::from_str(line).expect("valid json")
    }

    #[test]
    fn an_accepted_mod_records_a_line_and_returns_its_emission_verbatim() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let raw = serde_json::json!({
            "for": ["sess-a/01", "sess-a/2"],
            "kit": "replace the `!= null` with `is_some()` on line 82",
            "attach": ["src/patch.diff"],
            "extra_the_model_chose_to_add": {"confidence": 0.4},
        })
        .to_string();
        let run = execute_create_mod(&raw, out.path(), ws.path()).unwrap();
        assert!(run.result.starts_with("Recorded mod 1"), "{}", run.result);
        let emitted = run.emitted.expect("an accepted mod returns its emission");
        let mut expected: serde_json::Value = serde_json::from_str(&raw).unwrap();
        expected["attach"] = serde_json::json!([
            {"path": "src/patch.diff", "bytes": "LS0tIGEKKysrIGIK"}
        ]);
        assert_eq!(
            emitted, expected,
            "every key but `attach` is the model's own arguments, untouched"
        );
        assert_eq!(run.emit_seq, Some(1), "first accepted mod in this dispatch");

        let rec = last_mod(out.path());
        assert_eq!(rec["seq"], 1);
        assert_eq!(rec["kit"], "replace the `!= null` with `is_some()` on line 82");
        assert_eq!(rec["for"], serde_json::json!(["sess-a/01", "sess-a/2"]));
        assert_eq!(rec["attach"][0]["path"], "src/patch.diff");
        assert_eq!(
            rec["attach"][0]["bytes"].as_str().unwrap(),
            "LS0tIGEKKysrIGIK",
            "the attachment's bytes are base64 of the file's content"
        );
        assert!(rec["ts"].as_i64().is_some(), "the record carries its own ts: {rec}");

        let second = execute_create_mod(&raw, out.path(), ws.path()).unwrap();
        assert_eq!(second.emit_seq, Some(2), "the ordinal is the mods-file count");
    }

    #[test]
    fn a_kit_alone_is_a_complete_mod() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let run = execute_create_mod(
            &serde_json::json!({"kit": "bump the timeout to 30s"}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        assert!(run.result.starts_with("Recorded mod 1"), "{}", run.result);
        let rec = last_mod(out.path());
        assert_eq!(rec["for"], serde_json::json!([]));
        assert_eq!(rec["attach"], serde_json::json!([]));
    }

    #[test]
    fn a_mod_is_refused_for_an_empty_kit_an_unaddressable_for_key_or_a_bad_attachment() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let cases = [
            (serde_json::json!({"kit": "   "}), "kit"),
            (serde_json::json!({"for": ["not-a-key"], "kit": "k"}), "for"),
            (serde_json::json!({"for": ["sess-a/x"], "kit": "k"}), "for"),
            (serde_json::json!({"kit": "k", "attach": ["src/nope.diff"]}), "attach"),
            (serde_json::json!({"kit": "k", "attach": ["../outside"]}), "attach"),
            (serde_json::json!({"kit": "k", "attach": ["src"]}), "attach"),
        ];
        for (args, names) in cases {
            let run = execute_create_mod(&args.to_string(), out.path(), ws.path()).unwrap();
            assert!(
                run.result.starts_with("NOT RECORDED"),
                "{args} should be refused, got: {}",
                run.result
            );
            assert!(
                run.result.contains(names),
                "the refusal must name what to fix ({names}): {}",
                run.result
            );
            assert!(
                run.emitted.is_none() && run.emit_seq.is_none(),
                "a refused mod emits nothing"
            );
        }
        assert!(
            !out.path().join(MODS_FILE).exists(),
            "a refused mod writes no line at all"
        );

        let run = execute_create_mod("{not json", out.path(), ws.path()).unwrap();
        assert!(run.result.starts_with("NOT RECORDED"), "{}", run.result);
        assert!(run.result.contains("kit"), "the teaching response shows the shape: {}", run.result);
    }

    #[test]
    fn an_attachment_over_the_cap_is_refused_with_its_size() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("big.bin"),
            vec![7u8; (MAX_ATTACHMENT_TOTAL_BYTES + 1) as usize],
        )
        .unwrap();
        let run = execute_create_mod(
            &serde_json::json!({"kit": "k", "attach": ["big.bin"]}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        assert!(run.result.starts_with("NOT RECORDED"), "{}", run.result);
        assert!(run.result.contains("big.bin"), "names the file that crossed it: {}", run.result);
        assert!(
            run.result.contains(&(MAX_ATTACHMENT_TOTAL_BYTES + 1).to_string())
                && run.result.contains(&MAX_ATTACHMENT_TOTAL_BYTES.to_string()),
            "names the size AND the budget: {}",
            run.result
        );
        assert!(!out.path().join(MODS_FILE).exists(), "nothing recorded");
    }

    #[test]
    fn an_attachment_is_encoded_as_bytes_not_text() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let bytes: Vec<u8> = (0u8..=255).collect();
        std::fs::write(ws.path().join("blob.bin"), &bytes).unwrap();
        execute_create_mod(
            &serde_json::json!({"kit": "k", "attach": ["blob.bin"]}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        let rec = last_mod(out.path());
        let encoded = rec["attach"][0]["bytes"].as_str().unwrap();
        assert_eq!(b64_decode_for_test(encoded), bytes, "byte-identical after the round trip");
    }

    fn b64_decode_for_test(s: &str) -> Vec<u8> {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut acc: u32 = 0;
        let mut bits = 0;
        let mut out = Vec::new();
        for c in s.bytes().filter(|c| *c != b'=') {
            let v = A.iter().position(|a| *a == c).expect("base64 alphabet") as u32;
            acc = (acc << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((acc >> bits) as u8);
            }
        }
        out
    }

    /// A vendored copy of repo-root `tests/fixtures/create_mod_wire.json`, kept in sync
    /// by `tests/runtime_fixtures_in_sync.rs`: #2544.
    fn wire_fixture() -> serde_json::Value {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/create_mod_wire.json");
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the wire fixture")).unwrap()
    }

    /// Why: #2265.
    #[test]
    fn the_emission_carries_resolved_attachments_in_the_shape_the_host_reads() {
        let fx = wire_fixture();
        let ws = fresh_workspace();
        let rel = fx["attachment"]["path"].as_str().unwrap();
        let path = ws.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, fx["attachment"]["content"].as_str().unwrap()).unwrap();
        let out = tempfile::tempdir().unwrap();

        let run = execute_create_mod(&fx["args"].to_string(), out.path(), ws.path()).unwrap();
        assert!(run.result.starts_with("Recorded mod 1"), "{}", run.result);
        assert_eq!(
            run.emitted.expect("an accepted mod emits"),
            fx["emitted"],
            "the emission must match the wire fixture the host's own test reads"
        );
    }

    /// Why a shared table, and why vendored: #2544.
    #[test]
    fn the_for_key_predicate_agrees_with_the_hosts_on_the_shared_table() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/finding_key_cases.json");
        let fx: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("the key fixture")).unwrap();
        for case in fx["cases"].as_array().unwrap() {
            let key = case["key"].as_str().unwrap();
            let valid = case["valid"].as_bool().unwrap();
            assert_eq!(
                finding_key_shape_ok(key),
                valid,
                "the runtime and the host must agree about {key:?}"
            );
        }
    }

    #[test]
    fn attachments_are_bounded_in_total_so_the_emission_never_truncates() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let half = (MAX_ATTACHMENT_TOTAL_BYTES / 2) + 1024;
        std::fs::write(ws.path().join("a.bin"), vec![1u8; half as usize]).unwrap();
        std::fs::write(ws.path().join("b.bin"), vec![2u8; half as usize]).unwrap();
        let run = execute_create_mod(
            &serde_json::json!({"kit": "k", "attach": ["a.bin", "b.bin"]}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        assert!(run.result.starts_with("NOT RECORDED"), "{}", run.result);
        assert!(
            run.result.contains(&MAX_ATTACHMENT_TOTAL_BYTES.to_string()),
            "the refusal names the budget: {}",
            run.result
        );
        assert!(!out.path().join(MODS_FILE).exists(), "nothing recorded");

        let big_kit = "x".repeat(MAX_EMISSION_BYTES + 10);
        let run = execute_create_mod(
            &serde_json::json!({"kit": big_kit}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        assert!(run.result.starts_with("NOT RECORDED"), "{}", run.result);
        assert!(run.result.contains("65536"), "names the bound: {}", run.result);
    }

    /// Why: #2265.
    #[test]
    fn a_single_for_key_may_be_a_bare_string() {
        let ws = mod_workspace();
        let out = tempfile::tempdir().unwrap();
        let run = execute_create_mod(
            &serde_json::json!({"for": "sess-a/1", "kit": "k"}).to_string(),
            out.path(),
            ws.path(),
        )
        .unwrap();
        assert!(run.result.starts_with("Recorded mod 1"), "{}", run.result);
        assert_eq!(last_mod(out.path())["for"], serde_json::json!(["sess-a/1"]));
    }

    #[test]
    fn create_mod_is_in_the_tool_list_and_is_not_a_general_catalog_tool() {
        assert!(matches!(Tool::from_name("create_mod"), Some(Tool::CreateMod)));
        let d = Tool::CreateMod.description();
        assert!(d.contains("kit"), "the description names the kit: {d}");
        let schema = Tool::CreateMod.parameters_schema();
        assert_eq!(schema["required"], serde_json::json!(["kit"]));
        assert!(schema["properties"]["for"].is_object());
        assert!(schema["properties"]["attach"].is_object());
    }


    /// Why: #2386.
    #[test]
    fn no_model_facing_create_mod_text_contains_an_example_finding_key() {
        let schema = Tool::CreateMod.parameters_schema().to_string();
        let shape_refusal = execute_create_mod(
            &serde_json::json!({"for": ["not-a-key"], "kit": "k"}).to_string(),
            fresh_workspace().path(),
            fresh_workspace().path(),
        )
        .unwrap()
        .result;
        for (what, text) in [
            ("description", Tool::CreateMod.description().to_string()),
            ("schema", schema),
            ("CREATE_MOD_SHAPE", CREATE_MOD_SHAPE.to_string()),
            ("the shape refusal", shape_refusal),
        ] {
            assert!(
                !text.contains("sess-abc") && !text.contains("sess-1"),
                "{what} still shows an example finding key a model can copy: {text}"
            );
        }
    }

    #[test]
    fn create_mod_text_points_the_model_at_the_key_create_finding_returned() {
        for (what, text) in [
            ("description", Tool::CreateMod.description().to_string()),
            ("schema", Tool::CreateMod.parameters_schema().to_string()),
            ("CREATE_MOD_SHAPE", CREATE_MOD_SHAPE.to_string()),
        ] {
            assert!(text.contains("create_finding"), "{what} must name the source of a key: {text}");
        }
    }

    #[test]
    fn create_finding_hands_back_the_key_the_store_will_use() {
        let m = recorded_finding_message(Some(&finding_key_for("sess-x", 3)), 3, 17);
        assert!(m.contains("`sess-x/3`"), "the key the host will file this under: {m}");
        assert!(m.contains("create_mod"), "and what it is FOR: {m}");
        assert!(m.contains("3 finding(s) so far, 17 remaining"), "budget back-pressure kept: {m}");
        let none = recorded_finding_message(None, 1, 19);
        assert!(none.starts_with("Recorded. "), "{none}");
        assert!(!none.contains('/'), "no key is better than a guessed one: {none}");
    }

    /// Must equal the host's `findings::build_record` key: #2386.
    #[test]
    fn the_key_form_is_session_slash_seq() {
        assert_eq!(finding_key_for("step-abc", 1), "step-abc/1");
        assert!(finding_key_shape_ok(&finding_key_for("step-abc", 12)));
    }

    #[test]
    fn a_for_key_this_run_recorded_is_accepted() {
        assert_eq!(refuse_for_key("me/1", Some("me"), 1, ""), None);
        assert_eq!(refuse_for_key("me/2", Some("me"), 3, ""), None);
    }

    #[test]
    fn a_for_key_ahead_of_what_this_run_recorded_is_rejected() {
        let r = refuse_for_key("me/4", Some("me"), 3, "").expect("refused");
        assert!(r.starts_with("REJECTED:"), "failure_rate.rs keys on this prefix: {r}");
        assert!(r.contains("`me/4`") && r.contains("recorded 3"), "{r}");
        let none_yet = refuse_for_key("me/1", Some("me"), 0, "").expect("refused");
        assert!(none_yet.contains("recorded none"), "{none_yet}");
    }

    #[test]
    fn an_invented_key_from_another_dispatch_is_rejected() {
        let r = refuse_for_key("sess-abc/1", Some("crawl-unit-0001"), 2, "your brief text")
            .expect("refused");
        assert!(r.starts_with("REJECTED:"), "{r}");
        assert!(r.contains("sess-abc/1") && r.contains("does not name it"), "{r}");
    }

    #[test]
    fn a_foreign_key_this_dispatch_was_briefed_with_is_accepted() {
        let brief = "<finding key=\"crawl-x-0001/2\">\n context: ...\n</finding>";
        assert_eq!(refuse_for_key("crawl-x-0001/2", Some("me"), 0, brief), None);
    }

    /// Why: #2386.
    #[test]
    fn a_key_that_is_only_a_prefix_of_a_briefed_key_is_rejected() {
        let brief = "<finding key=\"crawl-x/11\">\n context: ...\n</finding>";
        assert_eq!(refuse_for_key("crawl-x/11", Some("me"), 0, brief), None, "the real one passes");
        let r = refuse_for_key("crawl-x/1", Some("me"), 0, brief).expect("the prefix is refused");
        assert!(r.starts_with("REJECTED:"), "{r}");
    }

    #[test]
    fn a_key_merely_mentioned_in_prose_is_not_a_handover() {
        let brief = "Earlier someone proposed a change for sess-old/4; do not repeat it.";
        let r = refuse_for_key("sess-old/4", Some("me"), 0, brief).expect("refused");
        assert!(r.contains("does not name it"), "{r}");
        let sneaky = "<mod key=\"mod-1-aaa\">kit mentions key=\"sess-old/4\"</mod>";
        assert!(refuse_for_key("sess-old/4", Some("me"), 0, sneaky).is_some());
    }

    #[test]
    fn a_briefed_key_matches_across_seq_zero_padding() {
        let brief = "<finding key=\"sess-a/02\">x</finding>";
        assert_eq!(refuse_for_key("sess-a/2", Some("me"), 0, brief), None, "padded brief, bare for");
        let brief2 = "<finding key=\"sess-a/2\">x</finding>";
        assert_eq!(refuse_for_key("sess-a/02", Some("me"), 0, brief2), None, "bare brief, padded for");
        assert_eq!(refuse_for_key("me/02", Some("me"), 2, ""), None);
        assert!(refuse_for_key("me/03", Some("me"), 2, "").is_some());
    }

    #[test]
    fn brief_finding_keys_reads_only_the_finding_tags_own_attribute() {
        let brief = "<finding key=\"a/1\">body</finding>\n<finding key=\"b/02\">body</finding>";
        let keys = brief_finding_keys(brief);
        assert!(keys.contains("a/1") && keys.contains("b/2"), "{keys:?}");
        assert_eq!(keys.len(), 2, "{keys:?}");
        assert!(brief_finding_keys("no tags here key=\"c/1\"").is_empty());
    }

    /// Why: #2386.
    #[test]
    fn brief_finding_keys_never_matches_a_finding_prefixed_tag_name() {
        assert!(
            brief_finding_keys("<findings key=\"a/1\">body</findings>").is_empty(),
            "a plural wrapper tag is not a finding tag"
        );
        assert!(
            brief_finding_keys("<finding-x key=\"a/1\">body</finding-x>").is_empty(),
            "a hyphen-suffixed tag name is not a finding tag"
        );
        let keys = brief_finding_keys("<finding key=\"a/1\">body</finding>");
        assert!(keys.contains("a/1"), "{keys:?}");
    }

    /// Why: #2386.
    #[test]
    fn a_dispatch_with_no_execution_id_says_so_and_one_with_an_id_stays_quiet() {
        let notice = leniency_notice(None).expect("the degraded mode announces itself");
        assert!(notice.starts_with("[darkmux-runtime]"), "{notice}");
        assert!(notice.contains("--execution-id") && notice.contains("Upgrade"), "{notice}");
        assert_eq!(leniency_notice(Some("step-x")), None, "a grounded dispatch says nothing");
    }

    #[test]
    fn without_a_dispatch_identity_the_check_is_lenient() {
        assert_eq!(refuse_for_key("sess-abc/1", None, 0, ""), None);
    }

    #[test]
    fn create_mod_refuses_an_unrecorded_for_key_and_writes_nothing() {
        let ws = fresh_workspace();
        let out = fresh_workspace();
        let resp = execute_create_mod_with(
            &serde_json::json!({"for": ["sess-abc/1"], "kit": "a real kit"}).to_string(),
            out.path(),
            ws.path(),
            Some("crawl-unit-0001"),
            "no finding block here",
        )
        .unwrap()
        .result;
        assert!(resp.starts_with("REJECTED:"), "{resp}");
        assert!(
            !out.path().join(MODS_FILE).exists(),
            "a refused mod records nothing — the host must never see the dangling link"
        );
    }

    #[test]
    fn create_mod_still_records_when_the_for_key_is_this_runs_own() {
        let ws = finding_workspace(&numbered_src(40, 10, "    let _ = risky();"));
        let out = fresh_workspace();
        report(ws.path(), out.path(), 10, "    let _ = risky();");
        let resp = execute_create_mod_with(
            &serde_json::json!({"for": ["me/1"], "kit": "a real kit"}).to_string(),
            out.path(),
            ws.path(),
            Some("me"),
            "",
        )
        .unwrap()
        .result;
        assert!(!resp.starts_with("REJECTED:"), "{resp}");
        assert_eq!(last_mod(out.path())["for"], serde_json::json!(["me/1"]));
    }

    #[test]
    fn read_tool_description_covers_edit_and_write_not_just_create_finding() {
        let d = Tool::Read.description();
        assert!(d.contains("old_string") && d.contains("write"), "the prefix rule must name edit/write: {d}");
    }

    #[test]
    fn the_runtime_reads_the_context_off_disk_not_from_the_model() {
        let ws = finding_workspace(&numbered_src(100, 50, "    let _ = risky();"));
        let out = fresh_workspace();
        report(ws.path(), out.path(), 50, "    let _ = risky();");

        let rec = last_finding(out.path());
        let ctx = rec["context"].as_str().expect("context recorded");
        assert!(ctx.contains("let _ = risky();"), "the cited line must be in the window: {ctx}");
        assert!(ctx.contains("filler 20"), "window must reach 30 lines BEFORE: {ctx}");
        assert!(ctx.contains("filler 80"), "window must reach 30 lines AFTER: {ctx}");
        assert!(!ctx.contains("filler 19"), "window must not exceed 30 before");
        assert!(!ctx.contains("filler 81"), "window must not exceed 30 after");
        assert_eq!(rec["context_start"], 20);
        assert_eq!(rec["context_end"], 80);
    }

    #[test]
    fn a_quote_that_disagrees_with_the_cited_line_is_rejected_not_silently_corrected() {
        let ws = finding_workspace(&numbered_src(60, 30, "    let _ = actual();"));
        let out = fresh_workspace();
        let resp = report(ws.path(), out.path(), 30, "    let _ = what_the_model_claimed();");

        assert!(resp.starts_with("REJECTED:"), "a mismatched quote must not be recorded: {resp}");
        assert!(
            resp.contains("let _ = actual();"),
            "the response must show what IS there, so the model can fix its line number: {resp}"
        );
        assert!(resp.contains("did not count against your budget"), "{resp}");
        assert!(
            !out.path().join(FINDINGS_FILE).exists(),
            "nothing may be recorded for a rejected citation"
        );
    }

    #[test]
    fn whitespace_alone_does_not_count_as_a_mismatch() {
        let ws = finding_workspace(&numbered_src(60, 30, "    let _ = actual();"));
        let out = fresh_workspace();
        let resp = report(ws.path(), out.path(), 30, "let _ = actual();");
        assert!(!resp.starts_with("REJECTED:"), "trimmed-equal quotes must pass: {resp}");
        assert_eq!(last_finding(out.path())["evidence"], "    let _ = actual();");
    }

    #[test]
    fn an_honest_quote_is_recorded_with_the_file_s_own_line() {
        let ws = finding_workspace(&numbered_src(60, 30, "    let _ = actual();"));
        let out = fresh_workspace();
        report(ws.path(), out.path(), 30, "    let _ = actual();");
        let rec = last_finding(out.path());
        assert_eq!(
            rec["evidence"], "    let _ = actual();",
            "evidence must come from disk, or 'cite the line' is a check rather than a guarantee"
        );
    }

    #[test]
    fn a_line_past_the_end_of_the_file_is_rejected_and_records_nothing() {
        let ws = finding_workspace(&numbered_src(40, 10, "    let _ = risky();"));
        let out = fresh_workspace();
        let resp = report(ws.path(), out.path(), 9999, "    let _ = risky();");

        assert!(resp.starts_with("REJECTED:"), "an unresolvable citation must not be recorded: {resp}");
        assert!(resp.contains("40 lines"), "the reason must name what the file actually has: {resp}");
        assert!(
            resp.contains("did not count against your budget"),
            "a rejected citation must not consume budget: {resp}"
        );
        assert!(
            !out.path().join(FINDINGS_FILE).exists(),
            "the findings file must not even be created by a rejected call"
        );
    }

    #[test]
    fn a_file_outside_the_workspace_is_rejected() {
        let ws = finding_workspace(&numbered_src(40, 10, "    let _ = risky();"));
        let out = fresh_workspace();
        let raw = serde_json::json!({
            "file": "../../../etc/passwd", "line": 1, "pattern": "p",
            "evidence": "root", "why": "w",
        })
        .to_string();
        let resp = execute_create_finding(&raw, out.path(), ws.path()).unwrap().result;
        assert!(resp.starts_with("REJECTED:"), "context capture must not escape the workspace: {resp}");
    }

    #[test]
    fn a_window_at_the_start_of_a_file_clamps_instead_of_underflowing() {
        let ws = finding_workspace(&numbered_src(80, 2, "    let _ = risky();"));
        let out = fresh_workspace();
        report(ws.path(), out.path(), 2, "    let _ = risky();");
        let rec = last_finding(out.path());
        assert_eq!(rec["context_start"], 1, "must clamp to the first line, not wrap or panic");
        assert_eq!(rec["context_end"], 32);
    }


    // Why: #2267.

    #[test]
    fn read_numbers_each_line_with_its_own_file_line_number() {
        let ws = fresh_workspace();
        let content: String = (1..=200).map(|i| format!("line {i}\n")).collect();
        fs::write(ws.path().join("a.txt"), content).unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 146, "limit": 3}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(
            result.starts_with("146: line 146\n147: line 147\n148: line 148"),
            "a read at offset 146 must start numbering at 146, got: {result}"
        );
        assert!(result.contains("returned 3 lines starting at offset 146"), "{result}");
    }

    #[test]
    fn read_numbers_an_empty_line_as_number_colon_space() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"\nsecond\n").unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 1, "limit": 2}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(
            result.starts_with("1: \n2: second"),
            "an empty line renders as number, colon, space and nothing else, got: {result:?}"
        );
    }

    #[test]
    fn read_byte_cap_branch_numbers_from_the_offset() {
        let ws = fresh_workspace();
        // 16-byte lines, so this exceeds READ_MAX_BYTES.
        let content: String = (1..=200_000).map(|i| format!("{i:0>14}\n")).collect();
        assert!(content.len() > READ_MAX_BYTES);
        fs::write(ws.path().join("big.txt"), content).unwrap();
        let raw =
            serde_json::json!({"path": "big.txt", "offset": 10, "limit": 2}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(
            result.starts_with("10: 00000000000010\n11: 00000000000011"),
            "the byte-cap branch numbers from the offset too, got: {result}"
        );
        assert!(result.contains("byte safety cap fired"), "{result}");
    }

    #[test]
    fn create_finding_accepts_evidence_that_kept_its_own_line_prefix() {
        let ws = finding_workspace(&numbered_src(100, 82, "    let _ = risky();"));
        let out = fresh_workspace();
        let msg = report(ws.path(), out.path(), 82, "82:     let _ = risky();");
        assert!(msg.starts_with("Recorded."), "expected acceptance, got: {msg}");
        let rec = last_finding(out.path());
        assert_eq!(rec["evidence"], "    let _ = risky();");
    }

    #[test]
    fn create_finding_rejects_a_prefix_naming_a_different_line() {
        let ws = finding_workspace(&numbered_src(100, 82, "    let _ = risky();"));
        let out = fresh_workspace();
        let msg = report(ws.path(), out.path(), 82, "83:     let _ = risky();");
        assert!(
            msg.starts_with("REJECTED: line 82"),
            "a prefix naming another line must not be stripped, got: {msg}"
        );
    }

    #[test]
    fn create_finding_still_rejects_a_plain_mismatch() {
        let ws = finding_workspace(&numbered_src(100, 82, "    let _ = risky();"));
        let out = fresh_workspace();
        let msg = report(ws.path(), out.path(), 82, "    let _ = safe();");
        assert!(msg.starts_with("REJECTED: line 82"), "{msg}");
    }

    #[test]
    fn read_tool_description_states_the_numbered_form() {
        let d = Tool::Read.description();
        assert!(d.contains("N: content"), "description must name the numbered form: {d}");
        assert!(
            d.contains("create_finding"),
            "description must say what to copy when quoting evidence: {d}"
        );
    }

    #[test]
    fn read_returns_full_file_when_limit_zero() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"line one\nline two\nline three").unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 1, "limit": 0}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(result.starts_with("1: line one\n2: line two\n3: line three"), "{result}");
        assert!(result.contains("read entire file"));
        assert!(result.contains("3 lines total"));
    }

    #[test]
    fn read_with_limit_returns_partial_slice() {
        let ws = fresh_workspace();
        let content: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        fs::write(ws.path().join("a.txt"), content).unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 1, "limit": 5}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(result.contains("line 1"));
        assert!(result.contains("line 5"));
        assert!(!result.contains("line 6"));
        assert!(result.contains("next region starts at offset 6"));
        assert!(result.contains("20 lines total"));
    }

    #[test]
    fn read_with_offset_skips_leading_lines() {
        let ws = fresh_workspace();
        let content: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        fs::write(ws.path().join("a.txt"), content).unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 10, "limit": 5}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(!result.contains("line 1\n"));
        assert!(!result.contains("line 9\n"));
        assert!(result.contains("line 10"));
        assert!(result.contains("line 14"));
        assert!(!result.contains("line 15\n"));
        assert!(result.contains("next region starts at offset 15"));
    }

    #[test]
    fn read_with_limit_beyond_eof_reports_end_reached() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"only-line\n").unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 1, "limit": 100}).to_string();
        let result = execute_read(&raw, ws.path()).unwrap();
        assert!(result.contains("only-line"));
        assert!(result.contains("reached end of file"));
    }

    #[test]
    fn read_rejects_missing_offset_or_limit() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw = serde_json::json!({"path": "a.txt"}).to_string();
        let err = execute_read(&raw, ws.path()).unwrap_err();
        let chained = format!("{err:#}");
        assert!(
            chained.contains("offset") || chained.contains("missing"),
            "expected required-field error, got chained: {chained}"
        );
    }

    #[test]
    fn read_rejects_offset_zero() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw =
            serde_json::json!({"path": "a.txt", "offset": 0, "limit": 0}).to_string();
        let err = execute_read(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("offset must be >= 1"));
    }

    #[test]
    fn read_rejects_escape() {
        let ws = fresh_workspace();
        let raw =
            serde_json::json!({"path": "../oops.txt", "offset": 1, "limit": 0}).to_string();
        let err = execute_read(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("escapes workspace") || err.to_string().contains("resolving"));
    }

    #[test]
    fn read_rejects_absolute_outside() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"path": "/etc/hostname", "offset": 1, "limit": 0}).to_string();
        let result = dispatch_inside_workspace("read", &raw, ws.path());
        assert!(
            result.contains("escapes workspace") || result.contains("error"),
            "expected error, got: {result}"
        );
    }


    #[test]
    fn write_creates_file_in_workspace() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"path": "out.txt", "content": "hello"}).to_string();
        let result = execute_write(&raw, ws.path()).unwrap();
        assert!(result.contains("Wrote 5 bytes"));
        let written = fs::read_to_string(ws.path().join("out.txt")).unwrap();
        assert_eq!(written, "hello");
    }

    #[test]
    fn write_rejects_escape() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"path": "../escape.txt", "content": "x"}).to_string();
        let err = execute_write(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("escapes workspace"));
    }

    #[test]
    fn write_overwrites_existing_file() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"original").unwrap();
        let raw = serde_json::json!({"path": "a.txt", "content": "replaced"}).to_string();
        execute_write(&raw, ws.path()).unwrap();
        let written = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(written, "replaced");
    }

    #[test]
    fn write_rejects_symlink_at_final_component() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("escaped-target.txt");
        fs::write(&outside, b"secret").unwrap();
        let link = ws.path().join("link.txt");
        symlink(&outside, &link).unwrap();

        let raw = serde_json::json!({"path": "link.txt", "content": "clobber"}).to_string();
        let err = execute_write(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("symlink"));
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        let _ = fs::remove_file(&outside);
    }


    #[test]
    fn edit_single_replaces_unique_occurrence() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello world").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "world", "new_string": "spike"}]
        })
        .to_string();
        let result = execute_edit(&raw, ws.path()).unwrap();
        assert!(result.contains("1 edit applied"));
        assert!(result.contains("1 replacement total"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "hello spike");
    }

    #[test]
    fn edit_rejects_non_unique_without_replace_all() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"foo foo foo").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "foo", "new_string": "bar"}]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("appears 3 times"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "foo foo foo");
    }

    /// Why: #3784.
    #[test]
    fn edit_rejects_an_old_string_that_overlaps_itself() {
        for (body, old) in [("---\n---\n---\n", "---\n---"), ("a\n\n\nb", "\n\n"), ("ééé", "éé")] {
            let ws = fresh_workspace();
            fs::write(ws.path().join("a.txt"), body).unwrap();
            let edit = |replace_all: bool| {
                let edits = serde_json::json!([{"old_string": old, "new_string": "x", "replace_all": replace_all}]);
                execute_edit(&serde_json::json!({"path": "a.txt", "edits": edits}).to_string(), ws.path())
            };
            let err = edit(false).unwrap_err().to_string();
            assert!(err.contains("at overlapping places") && err.contains("Provide more surrounding context"), "{err}");
            assert_eq!(fs::read_to_string(ws.path().join("a.txt")).unwrap(), body);
            assert!(edit(true).unwrap().contains("1 replacement total"), "{body:?}");
        }
    }

    /// Why: #3784.
    #[test]
    fn edit_applies_an_overlapping_old_string_when_every_place_gives_the_same_file() {
        let rows = [("a\n\n\nb", "\n\n", "\n", Some("a\n\nb")), ("ééé", "éé", "", Some("é")), ("a\n\n\nb", "\n\n", "\n#", None)];
        for (body, old, new, after) in rows {
            let ws = fresh_workspace();
            fs::write(ws.path().join("a.txt"), body).unwrap();
            let raw = serde_json::json!({"path": "a.txt", "edits": [{"old_string": old, "new_string": new}]}).to_string();
            assert_eq!(execute_edit(&raw, ws.path()).is_ok(), after.is_some(), "{body:?} -> {new:?}");
            assert_eq!(fs::read_to_string(ws.path().join("a.txt")).unwrap(), after.unwrap_or(body));
        }
    }

    #[test]
    fn edit_replace_all_replaces_every_occurrence() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"foo foo foo").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "foo", "new_string": "bar", "replace_all": true}]
        })
        .to_string();
        let result = execute_edit(&raw, ws.path()).unwrap();
        assert!(result.contains("3 replacements"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "bar bar bar");
    }

    #[test]
    fn edit_rejects_old_string_not_found() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello world").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "missing", "new_string": "x"}]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    /// `read` shows no `\r`, so the model cannot send one: #3747.
    #[test]
    fn edit_matches_and_keeps_the_files_line_endings() {
        let rows = [
            ("several lines", "a\r\nb\r\nc\r\n", "a\nb", "A\nB", "A\r\nB\r\nc\r\n"),
            ("one line becomes two", "a\r\nb\r\n", "b", "b\nb2", "a\r\nb\r\nb2\r\n"),
            ("the model sends the \\r itself", "a\r\nb\r\n", "a\r\nb", "a\nb", "a\nb\r\n"),
            ("a file with \\n endings", "a\nb\nc\n", "a\nb", "A\nB", "A\nB\nc\n"),
            ("the CRLF part of a mixed file", "a\nb\r\nc\r\nd\n", "b\nc", "B\nC", "a\nB\r\nC\r\nd\n"),
            ("one line of a mixed file", "a\nb\r\n", "a", "a\nx", "a\nx\nb\r\n"),
            ("a file with no line ending", "a", "a", "a\nb", "a\nb"),
            ("the LF part of a mixed file", "a\nb\r\nc\r\na\nd\n", "a\nd", "A\nD", "a\nb\r\nc\r\nA\nD\n"),
        ];
        for (name, before, old, new, after) in rows {
            let ws = fresh_workspace();
            fs::write(ws.path().join("a.txt"), before).unwrap();
            let raw = serde_json::json!({"path": "a.txt", "edits": [{"old_string": old, "new_string": new}]}).to_string();
            execute_edit(&raw, ws.path()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(fs::read_to_string(ws.path().join("a.txt")).unwrap(), after, "{name}");
        }
    }

    #[test]
    fn a_batch_edits_a_crlf_file_step_by_step() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), "a\r\nb\r\nc\r\n").unwrap();
        let edits = serde_json::json!([
            {"old_string": "a\nb", "new_string": "x\ny"},
            {"old_string": "y\nc", "new_string": "y\nz\nz"},
            {"old_string": "z", "new_string": "w\n", "replace_all": true},
        ]);
        execute_edit(&serde_json::json!({"path": "a.txt", "edits": edits}).to_string(), ws.path()).unwrap();
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "x\r\ny\r\nw\r\n\r\nw\r\n\r\n");
    }

    #[test]
    fn edit_rejects_identical_old_and_new() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "hello", "new_string": "hello"}]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("identical"));
    }

    #[test]
    fn edit_rejects_empty_old_string() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [{"old_string": "", "new_string": "x"}]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn edit_rejects_missing_file() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({
            "path": "nonexistent.txt",
            "edits": [{"old_string": "x", "new_string": "y"}]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("resolving"));
    }

    #[test]
    fn edit_rejects_empty_edits_array() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw = serde_json::json!({"path": "a.txt", "edits": []}).to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("at least one"));
    }

    #[test]
    fn edit_rejects_symlink_at_final_component() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("escaped-edit-target.txt");
        fs::write(&outside, b"secret original").unwrap();
        let link = ws.path().join("link.txt");
        symlink(&outside, &link).unwrap();

        let raw = serde_json::json!({
            "path": "link.txt",
            "edits": [{"old_string": "original", "new_string": "clobbered"}]
        })
        .to_string();
        let _ = execute_edit(&raw, ws.path());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret original");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn edit_follows_in_workspace_symlink_to_its_target() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        fs::write(ws.path().join("AGENTS.md"), b"rules v1").unwrap();
        symlink(ws.path().join("AGENTS.md"), ws.path().join("CLAUDE.md")).unwrap();
        let raw = serde_json::json!({
            "path": "CLAUDE.md",
            "edits": [{"old_string": "v1", "new_string": "v2"}]
        })
        .to_string();
        execute_edit(&raw, ws.path()).unwrap();
        assert_eq!(fs::read_to_string(ws.path().join("AGENTS.md")).unwrap(), "rules v2");
        assert!(fs::symlink_metadata(ws.path().join("CLAUDE.md")).unwrap().file_type().is_symlink());
    }

    #[test]
    fn write_resolved_refuses_symlink_planted_after_resolve_3073() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("race-write-target.txt");
        fs::write(&outside, b"secret").unwrap();
        let path = resolve_write("race.txt", ws.path()).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(write_resolved(&path, "clobber").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn edit_resolved_refuses_symlink_planted_after_resolve_3073() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("race-edit-target.txt");
        fs::write(&outside, b"secret original").unwrap();
        fs::write(ws.path().join("race.txt"), b"secret original").unwrap();
        let path = resolve_read("race.txt", ws.path()).unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        let edits = [EditOp {
            old_string: "original".into(),
            new_string: "clobbered".into(),
            replace_all: false,
        }];
        assert!(edit_resolved(&path, &edits).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret original");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn execute_write_tool_path_refuses_symlink_planted_after_resolve_3073() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("race-tool-write-target.txt");
        fs::write(&outside, b"secret").unwrap();
        let raw = serde_json::json!({"path": "race.txt", "content": "clobber"}).to_string();
        let plant = |p: &Path| symlink(&outside, p).unwrap();
        assert!(execute_write_hooked(&raw, ws.path(), &plant).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn execute_edit_tool_path_refuses_symlink_planted_after_resolve_3073() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("race-tool-edit-target.txt");
        fs::write(&outside, b"secret original").unwrap();
        fs::write(ws.path().join("race.txt"), b"secret original").unwrap();
        let raw = serde_json::json!({
            "path": "race.txt",
            "edits": [{"old_string": "original", "new_string": "clobbered"}]
        })
        .to_string();
        let swap = |p: &Path| {
            fs::remove_file(p).unwrap();
            symlink(&outside, p).unwrap();
        };
        assert!(execute_edit_hooked(&raw, ws.path(), &swap).is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret original");
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn edit_batch_applies_multiple_independent_edits() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"alpha beta gamma delta").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [
                {"old_string": "alpha", "new_string": "ALPHA"},
                {"old_string": "gamma", "new_string": "GAMMA"},
                {"old_string": "delta", "new_string": "DELTA"}
            ]
        })
        .to_string();
        let result = execute_edit(&raw, ws.path()).unwrap();
        assert!(result.contains("3 edits applied"));
        assert!(result.contains("3 replacements total"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "ALPHA beta GAMMA DELTA");
    }

    #[test]
    fn edit_batch_later_edit_sees_earlier_edit_result() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello world").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [
                {"old_string": "world", "new_string": "spike"},
                {"old_string": "spike", "new_string": "rocket"}
            ]
        })
        .to_string();
        let result = execute_edit(&raw, ws.path()).unwrap();
        assert!(result.contains("2 edits applied"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "hello rocket");
    }

    #[test]
    fn edit_batch_is_atomic_on_failure() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello world").unwrap();
        let raw = serde_json::json!({
            "path": "a.txt",
            "edits": [
                {"old_string": "hello", "new_string": "GOODBYE"},
                {"old_string": "missing-text", "new_string": "x"}
            ]
        })
        .to_string();
        let err = execute_edit(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("edits[1]"));
        assert!(err.to_string().contains("not found"));
        let after = fs::read_to_string(ws.path().join("a.txt")).unwrap();
        assert_eq!(after, "hello world");
    }


    #[test]
    fn search_finds_pattern_in_single_file() {
        let ws = fresh_workspace();
        fs::write(
            ws.path().join("a.txt"),
            b"alpha\nbeta\ngamma\nalpha again\n",
        )
        .unwrap();
        let raw = serde_json::json!({"pattern": "alpha", "path": "a.txt"}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("a.txt:1:alpha"));
        assert!(result.contains("a.txt:4:alpha again"));
        assert!(!result.contains("beta"));
        assert!(!result.contains("gamma"));
    }

    #[test]
    fn search_finds_pattern_in_directory_tree() {
        let ws = fresh_workspace();
        fs::create_dir(ws.path().join("sub")).unwrap();
        fs::write(ws.path().join("sub/a.ts"), b"foo\nbar\n").unwrap();
        fs::write(ws.path().join("sub/b.ts"), b"foo\nbaz\n").unwrap();
        let raw = serde_json::json!({"pattern": "foo", "path": "sub"}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("a.ts:1:foo"));
        assert!(result.contains("b.ts:1:foo"));
    }

    #[test]
    fn search_skips_excluded_dirs() {
        let ws = fresh_workspace();
        fs::create_dir(ws.path().join("node_modules")).unwrap();
        fs::write(ws.path().join("node_modules/dep.js"), b"needle").unwrap();
        fs::write(ws.path().join("real.js"), b"needle").unwrap();
        let raw = serde_json::json!({"pattern": "needle", "path": "."}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("real.js"));
        assert!(
            !result.contains("node_modules"),
            "node_modules content leaked: {result}"
        );
    }

    #[test]
    fn search_skips_hidden_dirs() {
        let ws = fresh_workspace();
        fs::create_dir(ws.path().join(".secret")).unwrap();
        fs::write(ws.path().join(".secret/a.txt"), b"needle").unwrap();
        fs::write(ws.path().join("visible.txt"), b"needle").unwrap();
        let raw = serde_json::json!({"pattern": "needle", "path": "."}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("visible.txt"));
        assert!(!result.contains(".secret"));
    }

    #[test]
    fn search_skips_symlinks_during_recursion() {
        use std::os::unix::fs::symlink;
        let ws = fresh_workspace();
        let outside = ws.path().parent().unwrap().join("search-symlink-target");
        let _ = fs::create_dir_all(&outside);
        fs::write(outside.join("secret.txt"), b"needle in outside dir").unwrap();
        symlink(&outside, ws.path().join("leak")).unwrap();

        let raw = serde_json::json!({"pattern": "needle", "path": "."}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(
            result.contains("No matches"),
            "symlink was followed (security regression): {result}"
        );

        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn search_caps_at_max_results() {
        let ws = fresh_workspace();
        let content: String = (0..100).map(|i| format!("match line {i}\n")).collect();
        fs::write(ws.path().join("a.txt"), content).unwrap();
        let raw = serde_json::json!({
            "pattern": "match", "path": "a.txt", "max_results": 5
        })
        .to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        let hit_count = result.matches("a.txt:").count();
        assert_eq!(hit_count, 5, "expected 5 matches, got: {result}");
        assert!(result.contains("capped at 5"));
    }

    #[test]
    fn search_rejects_empty_pattern() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello").unwrap();
        let raw = serde_json::json!({"pattern": "", "path": "a.txt"}).to_string();
        let err = execute_search(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("empty"));
    }

    #[test]
    fn search_rejects_path_outside_workspace() {
        let ws = fresh_workspace();
        let raw = serde_json::json!({"pattern": "x", "path": "/etc/hosts"}).to_string();
        let err = execute_search(&raw, ws.path()).unwrap_err();
        assert!(err.to_string().contains("escapes workspace"));
    }

    #[test]
    fn search_returns_no_match_message() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("a.txt"), b"hello world").unwrap();
        let raw = serde_json::json!({"pattern": "absent", "path": "a.txt"}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("No matches"));
    }

    #[test]
    fn search_truncates_overlong_lines() {
        let ws = fresh_workspace();
        let long_line = format!("{}needle\n", "x".repeat(300));
        fs::write(ws.path().join("a.txt"), long_line).unwrap();
        let raw = serde_json::json!({"pattern": "needle", "path": "a.txt"}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(
            result.contains("..."),
            "expected truncation marker, got: {result}"
        );
    }

    /// Why: #3784.
    #[test]
    fn search_reads_a_text_file_that_is_not_utf8_as_read_does() {
        let ws = fresh_workspace();
        fs::write(ws.path().join("old.c"), b"/* by Andr\xE9 */\nint needle;\n").unwrap();
        for path in [".", "old.c"] {
            for (pattern, found) in [("needle", "old.c:2:int needle;"), ("Andr", "old.c:1:/* by Andr\u{FFFD} */")] {
                let raw = serde_json::json!({"pattern": pattern, "path": path}).to_string();
                assert_eq!(execute_search(&raw, ws.path()).unwrap(), found);
            }
        }
    }

    #[test]
    fn search_skips_binary_files() {
        let ws = fresh_workspace();
        let mut bytes = vec![0xFF, 0xFE, 0x00, 0x01];
        bytes.extend_from_slice(b"needle in binary");
        fs::write(ws.path().join("binary.bin"), bytes).unwrap();
        fs::write(ws.path().join("text.txt"), b"needle in text\n").unwrap();
        let raw = serde_json::json!({"pattern": "needle", "path": "."}).to_string();
        let result = execute_search(&raw, ws.path()).unwrap();
        assert!(result.contains("text.txt"));
        assert!(!result.contains("binary.bin"));
    }


    fn dispatch_inside_workspace(name: &str, raw_args: &str, ws: &Path) -> String {
        match Tool::from_name(name) {
            Some(Tool::Read) => match execute_read(raw_args, ws) {
                Ok(s) => s,
                Err(e) => format!("tool '{name}' returned error: {e:#}"),
            },
            Some(Tool::Write) => match execute_write(raw_args, ws) {
                Ok(s) => s,
                Err(e) => format!("tool '{name}' returned error: {e:#}"),
            },
            Some(Tool::Bash) => match execute_bash(raw_args, ws) {
                Ok(s) => s,
                Err(e) => format!("tool '{name}' returned error: {e:#}"),
            },
            _ => dispatch(name, raw_args).result,
        }
    }


    #[test]
    fn dispatch_arg_parse_error_message_includes_schema_for_bash() {
        let result = dispatch("bash", r#"{"not_command": "ls"}"#).result;
        assert!(
            result.contains("EXPECTED argument schema for 'bash'"),
            "arg-parse error must include schema-augmentation header. Got: {result}"
        );
        assert!(
            result.contains("\"command\""),
            "schema must mention the expected `command` field. Got: {result}"
        );
        assert!(
            result.starts_with("tool 'bash' returned error:"),
            "must preserve the failure-marker prefix #419 depends on. Got: {result}"
        );
    }

    #[test]
    fn dispatch_arg_parse_error_message_includes_schema_for_read() {
        let result = dispatch("read", r#"{}"#).result;
        assert!(result.contains("EXPECTED argument schema for 'read'"));
        assert!(result.contains("\"path\""));
        assert!(result.contains("\"offset\""));
        assert!(result.contains("\"limit\""));
        assert!(result.starts_with("tool 'read' returned error:"));
    }

    #[test]
    fn dispatch_arg_parse_error_message_includes_schema_for_edit() {
        let result = dispatch("edit", r#"{"path": "/x"}"#).result; // missing edits[]
        assert!(result.contains("EXPECTED argument schema for 'edit'"));
        assert!(result.contains("\"edits\""));
    }

    #[test]
    fn dispatch_non_arg_parse_error_does_not_add_schema() {
        // A missing file, not a missing cwd: a bash failure here would depend on the host.
        let result = dispatch(
            "read",
            r#"{"path": "/definitely/not/a/real/path", "offset": 1, "limit": 0}"#,
        ).result;
        assert!(
            result.starts_with("tool 'read' returned error:"),
            "non-arg-parse error must keep the wrapper prefix. Got: {result}"
        );
        assert!(
            !result.contains("EXPECTED argument schema"),
            "schema augmentation must only fire on arg-parse errors. Got: {result}"
        );
    }

    #[test]
    fn dispatch_successful_call_returns_unaugmented_result() {
        let result = dispatch("echo", r#"{"text": "hi"}"#).result;
        assert_eq!(result, "hi");
        assert!(!result.contains("EXPECTED argument schema"));
    }

    #[test]
    fn dispatch_unknown_tool_does_not_add_schema() {
        let result = dispatch("nonexistent_tool", r#"{}"#).result;
        assert!(result.contains("not available"));
        assert!(!result.contains("EXPECTED argument schema"));
    }

    #[test]
    fn dispatch_arg_parse_error_includes_underlying_serde_error() {
        let result = dispatch("echo", r#"{"wrong_field": "hi"}"#).result;
        assert!(result.contains("text"), "must mention the expected field name. Got: {result}");
        assert!(result.contains("EXPECTED argument schema for 'echo'"));
    }
}

// This dispatch's finding-key identity: #2386.
static EXECUTION_ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
static DISPATCH_BRIEF: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Why a dispatch with no `--execution-id` says so on stderr: #2386.
fn leniency_notice(execution_id: Option<&str>) -> Option<&'static str> {
    execution_id.is_none().then_some(
        "[darkmux-runtime] no --execution-id was passed: finding keys cannot be grounded on this \
         dispatch, so create_finding cannot return one and create_mod cannot refuse an invented \
         `for` key. Upgrade the darkmux binary driving this container.",
    )
}

pub fn set_dispatch_context(execution_id: Option<String>, brief: &str) {
    if let Some(notice) = leniency_notice(execution_id.as_deref()) {
        eprintln!("{notice}");
    }
    if let Some(id) = execution_id {
        let _ = EXECUTION_ID.set(id);
    }
    let _ = DISPATCH_BRIEF.set(brief.to_string());
}

fn execution_id() -> Option<&'static str> {
    EXECUTION_ID.get().map(String::as_str)
}

fn dispatch_brief() -> &'static str {
    DISPATCH_BRIEF.get().map(String::as_str).unwrap_or("")
}

/// Must agree with the host's `findings::build_record` key: #2386.
fn finding_key_with(my_dispatch: Option<&str>, seq: usize) -> Option<String> {
    my_dispatch.map(|d| finding_key_for(d, seq))
}

fn finding_key_for(dispatch: &str, seq: usize) -> String {
    format!("{dispatch}/{seq}")
}

fn recorded_finding_message(key: Option<&str>, recorded: usize, remaining: usize) -> String {
    let tail = format!(
        "{recorded} finding(s) so far, {remaining} remaining in this run's budget. \
         Continue examining the scope; report the next one when you find it."
    );
    match key {
        Some(k) => format!("Recorded finding `{k}`. Name `{k}` in `for` if you propose a change for it with `create_mod`. {tail}"),
        None => format!("Recorded. {tail}"),
    }
}

/// Must agree with the host's `mods::canonical_finding_key`: #2386.
fn canonical_parts(key: &str) -> Option<(&str, u64)> {
    let (dispatch, seq) = key.rsplit_once('/')?;
    Some((dispatch, seq.parse().ok()?))
}

fn canonical_key(key: &str) -> Option<String> {
    let (dispatch, seq) = canonical_parts(key)?;
    Some(format!("{dispatch}/{seq}"))
}

/// Read only from the `key=` of a `<finding ...>` opening tag, never a substring
/// search: #2386.
fn brief_finding_keys(brief: &str) -> std::collections::BTreeSet<String> {
    let mut keys = std::collections::BTreeSet::new();
    let mut rest = brief;
    // Why the trailing space: #2386.
    while let Some(at) = rest.find("<finding ") {
        let after = &rest[at + "<finding ".len()..];
        let tag = match after.find('>') {
            Some(end) => &after[..end],
            None => after,
        };
        if let Some(k) = tag.find("key=\"") {
            let v = &tag[k + 5..];
            if let Some(end) = v.find('"') {
                if let Some(canonical) = canonical_key(&v[..end]) {
                    keys.insert(canonical);
                }
            }
        }
        rest = after;
    }
    keys
}

/// `None` accepts. Why only this run's findings and the brief's, why at the tool
/// boundary, and why lenient with no identity: #2386.
fn refuse_for_key(key: &str, my_dispatch: Option<&str>, recorded: usize, brief: &str) -> Option<String> {
    let me = my_dispatch?;
    let (dispatch, n) = canonical_parts(key)?;
    if dispatch == me {
        let n = n as usize;
        if n >= 1 && n <= recorded {
            return None;
        }
        return Some(format!(
            "REJECTED: `{key}` is not a finding this run recorded — {}. Use the key \
             `create_finding` returned to you, or drop `for` entirely if this change \
             addresses no recorded finding.",
            match recorded {
                0 => "this run has recorded none".to_string(),
                1 => format!("this run has recorded 1, `{me}/1`"),
                n => format!("this run has recorded {n}, `{me}/1` through `{me}/{n}`"),
            }
        ));
    }
    if brief_finding_keys(brief).contains(&canonical_key(key)?) {
        return None;
    }
    Some(format!(
        "REJECTED: `{key}` is not a finding this run recorded, and your message does not \
         name it either. A key comes from the `create_finding` call that recorded the \
         finding, or from a `<finding key=\"...\">` block in your message — never from an \
         example. Drop `for` entirely if this change addresses no recorded finding."
    ))
}

// The crawler's output channel: #1959.

/// Why a cap: #1956.
const MAX_FINDINGS_PER_DISPATCH: usize = 40;

/// Why 30: #3894.
const FINDING_CONTEXT_LINES: usize = 30;

/// Read from disk by the runtime, never supplied by the model: #3894.
struct FindingContext {
    evidence: String,
    context: String,
    start: usize,
    end: usize,
    mismatch: bool,
    /// Why: #2267.
    evidence_had_line_prefix: bool,
}

fn capture_finding_context(
    file: &str,
    line: u32,
    claimed: &str,
    workspace_root: &Path,
) -> std::result::Result<FindingContext, String> {
    let path = resolve_read(file, workspace_root)
        .map_err(|e| format!("`file` did not resolve to a readable path in the workspace ({e})"))?;
    let body = read_whole_regular(&path, WHOLE_FILE_MAX_BYTES)
        .map_err(|e| format!("`file` could not be read ({e:#})"))?;
    let lines: Vec<&str> = body.lines().collect();
    let n = line as usize;
    if n > lines.len() {
        return Err(format!(
            "`line` {n} is past the end of that file, which has {} lines",
            lines.len()
        ));
    }
    let start = n.saturating_sub(FINDING_CONTEXT_LINES).max(1);
    let end = (n + FINDING_CONTEXT_LINES).min(lines.len());
    let context = lines[start - 1..end]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{:>6}  {}", start + i, l))
        .collect::<Vec<_>>()
        .join("\n");
    let evidence = lines[n - 1].to_string();
    // Strip only this line's own prefix, and accept both forms: #2267.
    let own_prefix = format!("{n}: ");
    let claimed_ns = claimed.trim_start();
    let stripped = claimed_ns.strip_prefix(own_prefix.as_str()).unwrap_or(claimed_ns);
    let mismatch = !claimed.trim().is_empty()
        && stripped.trim() != evidence.trim()
        && claimed_ns.trim() != evidence.trim();
    let evidence_had_line_prefix = stripped.len() != claimed_ns.len() && stripped.trim() == evidence.trim();
    Ok(FindingContext {
        evidence,
        context,
        start,
        end,
        mismatch,
        evidence_had_line_prefix,
    })
}

pub const FINDINGS_FILE: &str = "findings.jsonl";

/// Why the argument names are aliased: #3894.
#[derive(Debug, Deserialize)]
struct CreateFindingArgs {
    #[serde(alias = "path", alias = "file_path", alias = "filename")]
    file: String,
    #[serde(alias = "offset", alias = "line_number", alias = "lineno")]
    line: u32,
    #[serde(default)]
    pattern: String,
    #[serde(default, alias = "snippet", alias = "code", alias = "source")]
    evidence: String,
    #[serde(default, alias = "reason", alias = "detail", alias = "explanation")]
    why: String,
}

fn execute_create_finding(
    raw_args: &str,
    out_dir: &Path,
    workspace_root: &Path,
) -> Result<ToolRun> {
    execute_create_finding_with(raw_args, out_dir, workspace_root, execution_id())
}

/// The dispatch identity passed in, as a test seam: #2386.
fn execute_create_finding_with(
    raw_args: &str,
    out_dir: &Path,
    workspace_root: &Path,
    my_dispatch: Option<&str>,
) -> Result<ToolRun> {
    // Never `Err` from a model-facing tool (#3894); the emission is kept verbatim: #2272.
    let verbatim: Option<serde_json::Value> = serde_json::from_str(raw_args).ok();
    let args: CreateFindingArgs = match serde_json::from_str(raw_args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::text(format!(
                "NOT RECORDED — I could not read those arguments ({e}). \
                 This tool takes exactly these five keys:\n\
                 \n  {{\"file\": \"crates/foo/src/bar.rs\", \"line\": 147, \
                 \"pattern\": \"<the pattern you were given>\", \
                 \"evidence\": \"<the source line, copied verbatim>\", \
                 \"why\": \"<one or two sentences>\"}}\n\
                 \nThe tool IS available — call it again with those keys. \
                 Nothing was counted against your budget."
            )));
        }
    };
    if args.evidence.trim().is_empty() && args.why.trim().is_empty() {
        return Ok(ToolRun::text("NOT RECORDED — `evidence` (the source line, copied verbatim) \
                   and `why` are both required. The tool IS available; call it again \
                   with those fields filled in. Nothing counted against your budget."
            .to_string()));
    }

    if args.evidence.trim().is_empty() {
        return Ok(ToolRun::text("REJECTED: `evidence` was empty. Copy the source line verbatim \
                   from the file and call again. This did not count against your budget."
            .to_string()));
    }
    if args.line == 0 {
        return Ok(ToolRun::text("REJECTED: `line` must be the 1-indexed line where the evidence \
                   appears. This did not count against your budget."
            .to_string()));
    }

    let captured = match capture_finding_context(
        &args.file,
        args.line,
        &args.evidence,
        workspace_root,
    ) {
        Ok(c) => c,
        Err(reason) => {
            return Ok(ToolRun::text(format!(
                "REJECTED: {reason}. Re-check the path and the 1-indexed line, \
                 then call again. This did not count against your budget."
            )));
        }
    };
    // Why a mismatched quote is refused, not repaired: #3894.
    if captured.mismatch {
        let actual = captured.evidence.trim();
        return Ok(ToolRun::text(format!(
            "REJECTED: line {} of that file is:\n\n    {actual}\n\n\
             which is not what you quoted. You have most likely cited the wrong \
             line number. Find the line your evidence actually came from and call \
             again with it. This did not count against your budget.",
            args.line
        )));
    }

    let path = out_dir.join(FINDINGS_FILE);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let count = existing.lines().filter(|l| !l.trim().is_empty()).count();
    if count >= MAX_FINDINGS_PER_DISPATCH {
        return Ok(ToolRun::text(format!(
            "REJECTED: this run's finding budget ({MAX_FINDINGS_PER_DISPATCH}) is spent. \
             Stop reporting and summarize what you covered and what you did not."
        )));
    }

    let record = serde_json::json!({
        "file": args.file,
        "line": args.line,
        "pattern": args.pattern,
        "evidence": captured.evidence,
        "context": captured.context,
        "context_start": captured.start,
        "context_end": captured.end,
        "evidence_had_line_prefix": captured.evidence_had_line_prefix,
        "why": args.why,
        // Why: #2431.
        "answer": verbatim.as_ref().and_then(|v| v.get("answer")),
        "ts": crate::trajectory::unix_ms(),
    });


    // (#3112) The standalone build's key order, in every build.
    let mut line = serde_json::to_string(&crate::key_order::sorted(record)).context("serializing finding")?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", workspace::shown(&path)))?;
    use std::io::Write as _;
    f.write_all(line.as_bytes())
        .with_context(|| format!("appending to {}", workspace::shown(&path)))?;

    let recorded = count + 1;
    let remaining = MAX_FINDINGS_PER_DISPATCH.saturating_sub(recorded);
    // `recorded` is the `emit_seq` the host keys the record by: #2386.
    Ok(ToolRun {
        result: recorded_finding_message(finding_key_with(my_dispatch, recorded).as_deref(), recorded, remaining),
        emitted: verbatim,
        emit_seq: Some(recorded),
    })
}

// The mod channel: #2265.

pub const MODS_FILE: &str = "mods.jsonl";

/// Why 40 KiB, sized against the host's emission bound: #2265.
const MAX_ATTACHMENT_TOTAL_BYTES: u64 = 40 * 1024;

/// Mirrors the host's `MAX_EMITTED_BYTES`, so over it the call is refused, never cut: #2265.
pub const MAX_EMISSION_BYTES: usize = 64 * 1024;

/// Why a placeholder, never a literal key: #2386.
const CREATE_MOD_SHAPE: &str = "\n\n  {\"for\": [\"<the key create_finding returned>\"], \
     \"kit\": \"<the change, as instructions and/or data>\", \
     \"attach\": [\"path/inside/the/workspace\"]}\n\n\
     Only `kit` is required. Nothing was recorded.";

/// The field of `T` that `key` fills with text: given twice, serde names the field it repeats.
fn field_filled_by<T: serde::de::DeserializeOwned>(key: &str) -> Option<&'static str> {
    #[derive(Debug)]
    struct Repeated(Option<&'static str>);

    impl std::fmt::Display for Repeated {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "{:?}", self.0)
        }
    }

    impl std::error::Error for Repeated {}

    impl serde::de::Error for Repeated {
        fn custom<M: std::fmt::Display>(_: M) -> Self {
            Self(None)
        }

        fn duplicate_field(field: &'static str) -> Self {
            Self(Some(field))
        }
    }

    let twice = [(key, ""), (key, "")].into_iter();
    T::deserialize(serde::de::value::MapDeserializer::<_, Repeated>::new(twice)).err()?.0
}

/// Accepts a bare string as a one-element list: #2265.
fn string_or_list<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

#[derive(Debug, Deserialize)]
struct CreateModArgs {
    #[serde(
        default,
        rename = "for",
        alias = "findings",
        alias = "for_findings",
        deserialize_with = "string_or_list"
    )]
    r#for: Vec<String>,
    #[serde(default, alias = "change", alias = "instructions")]
    kit: String,
    #[serde(default, alias = "attachments", alias = "files")]
    attach: Vec<String>,
}

/// Why validated here, not on the host: #2265.
fn finding_key_shape_ok(key: &str) -> bool {
    let Some((dispatch, seq)) = key.rsplit_once('/') else {
        return false;
    };
    // Exactly darkmux-crew's `findings::is_safe_dispatch_segment`, pinned by a shared
    // table test: #2544.
    !dispatch.is_empty()
        && !dispatch.starts_with('.')
        && !dispatch.contains('/')
        && !dispatch.contains('\\')
        && !dispatch.contains('\0')
        && seq.parse::<u64>().is_ok()
}

fn b64_encode(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { A[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { A[n as usize & 63] as char } else { '=' });
    }
    out
}

fn execute_create_mod(raw_args: &str, out_dir: &Path, workspace_root: &Path) -> Result<ToolRun> {
    execute_create_mod_with(raw_args, out_dir, workspace_root, execution_id(), dispatch_brief())
}

fn attachment_unreadable(rel: &str, e: &anyhow::Error) -> String {
    if e.downcast_ref::<workspace::NotRegular>().is_some() {
        format!(
            "NOT RECORDED — `attach` names {rel:?}, which is not a file. \
             Attach individual files, not directories."
        )
    } else {
        format!("NOT RECORDED — `attach` names {rel:?}, which could not be read ({e:#}).")
    }
}

/// The dispatch context passed in, as a test seam: #2386.
fn execute_create_mod_with(
    raw_args: &str,
    out_dir: &Path,
    workspace_root: &Path,
    my_dispatch: Option<&str>,
    brief: &str,
) -> Result<ToolRun> {
    // Never `Err` from a model-facing tool (#3894); the emission is kept verbatim: #2265.
    let verbatim: Option<serde_json::Value> = serde_json::from_str(raw_args).ok();
    let args: CreateModArgs = match serde_json::from_str(raw_args) {
        Ok(a) => a,
        Err(e) => {
            return Ok(ToolRun::text(format!(
                "NOT RECORDED — I could not read those arguments ({e}). \
                 This tool takes:{CREATE_MOD_SHAPE} \
                 The tool IS available — call it again with that shape."
            )));
        }
    };
    if args.kit.trim().is_empty() {
        return Ok(ToolRun::text(format!(
            "NOT RECORDED — `kit` is required and must not be empty: it IS the \
             change, as instructions and/or data, and it is stored exactly as \
             you write it.{CREATE_MOD_SHAPE}"
        )));
    }
    if let Some(bad) = args.r#for.iter().find(|k| !finding_key_shape_ok(k)) {
        return Ok(ToolRun::text(format!(
            "NOT RECORDED — {bad:?} in `for` is not a finding key. A key is the \
             `<dispatch>/<seq>` address `create_finding` returned when it recorded \
             the finding, or the one a `<finding key=\"...\">` block in your message \
             names. Drop `for` entirely if you do not know which finding this \
             addresses.{CREATE_MOD_SHAPE}"
        )));
    }
    // Why: #2386.
    {
        let recorded = std::fs::read_to_string(out_dir.join(FINDINGS_FILE))
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .count();
        for key in &args.r#for {
            if let Some(refusal) = refuse_for_key(key, my_dispatch, recorded, brief) {
                return Ok(ToolRun::text(format!("{refusal}{CREATE_MOD_SHAPE}")));
            }
        }
    }

    let mut attached: Vec<serde_json::Value> = Vec::new();
    let mut total_bytes: u64 = 0;
    for rel in &args.attach {
        let path = match resolve_read(rel, workspace_root) {
            Ok(p) => p,
            Err(e) => {
                return Ok(ToolRun::text(format!(
                    "NOT RECORDED — `attach` names {rel:?}, which did not resolve to a \
                     readable path inside the workspace ({e}). Attach only files that \
                     exist in the workspace, by their workspace-relative path."
                )));
            }
        };
        let start = match read_regular(&path, MAX_ATTACHMENT_TOTAL_BYTES) {
            Ok(start) => start,
            Err(e) => return Ok(ToolRun::text(attachment_unreadable(rel, &e))),
        };
        // A refusal, not a truncation: #2265.
        total_bytes += start.size;
        if total_bytes > MAX_ATTACHMENT_TOTAL_BYTES || !start.whole {
            return Ok(ToolRun::text(format!(
                "NOT RECORDED — the attachments total {total_bytes} bytes, over this \
                 tool's budget of {MAX_ATTACHMENT_TOTAL_BYTES} bytes across ALL \
                 attachments on one mod ({rel:?} is the one that crossed it). Attach \
                 less, or name in the `kit` where the data lives instead — the record \
                 travels on a size-bounded channel, and a mod cut in half would lose \
                 its kit."
            )));
        }
        let bytes = start.bytes;
        attached.push(serde_json::json!({ "path": rel, "bytes": b64_encode(&bytes) }));
    }

    let path = out_dir.join(MODS_FILE);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    let count = existing.lines().filter(|l| !l.trim().is_empty()).count();

    // Why `attach` becomes the resolved list: #2265.
    let emitted = verbatim.map(|mut v| {
        if !attached.is_empty() {
            if let Some(obj) = v.as_object_mut() {
                obj.insert("attach".to_string(), serde_json::Value::Array(attached.clone()));
            }
        }
        v
    });
    // Why bounded here: #2265.
    if let Some(e) = &emitted {
        let size = e.to_string().len();
        if size > MAX_EMISSION_BYTES {
            return Ok(ToolRun::text(format!(
                "NOT RECORDED — these arguments serialize to {size} bytes, over the \
                 {MAX_EMISSION_BYTES}-byte limit for one mod. Shorten the `kit`, or \
                 drop an attachment and say in the `kit` where the data lives. \
                 Recording it as-is would cut the record and lose the kit."
            )));
        }
    }

    let record = serde_json::json!({
        "seq": count + 1,
        "for": args.r#for,
        "kit": args.kit,
        "attach": attached,
        "ts": crate::trajectory::unix_ms(),
    });
    // (#3112) The standalone build's key order, in every build.
    let mut line = serde_json::to_string(&crate::key_order::sorted(record)).context("serializing mod")?;
    line.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", workspace::shown(&path)))?;
    use std::io::Write as _;
    f.write_all(line.as_bytes())
        .with_context(|| format!("appending to {}", workspace::shown(&path)))?;

    let recorded = count + 1;
    Ok(ToolRun {
        result: format!(
            "Recorded mod {recorded}. It is a record of the change, not the change \
             itself — carry on with the work you were asked to do."
        ),
        emitted,
        emit_seq: Some(recorded),
    })
}
