//! Bodies are compared as received bytes: a dependency feature that cargo unifies into darkmux's build can
//! reorder the JSON a model is sent. Why: #3112.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{json, Value};


/// Built with its own lockfile, as the Docker image builds it; a test lane's target dir is honored.
fn standalone() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = root.join("runtime/Cargo.toml");
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let out = Command::new(cargo)
            .args(["build", "--quiet", "--locked", "--bin", "darkmux-runtime", "--message-format", "json", "--manifest-path"])
            .arg(&manifest)
            .stderr(Stdio::inherit())
            .output()
            .expect("running cargo to build the standalone runtime");
        assert!(out.status.success(), "building the standalone runtime failed: {:?}", out.status);
        // The executable cargo reports, wherever the target dir is.
        let exe = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == "darkmux-runtime")
            .filter_map(|m| m["executable"].as_str().map(PathBuf::from))
            .next_back()
            .expect("cargo named the darkmux-runtime executable");
        assert!(exe.is_file(), "{}", exe.display());
        exe
    })
}

#[derive(Clone, Copy, Debug)]
enum Program {
    Standalone,
    Darkmux,
}

// ===== DARKMUX-SPAWN-HELPERS: BEGIN (#3112) ==========================

impl Program {
    fn command(self) -> Command {
        let mut cmd = match self {
            Program::Standalone => Command::new(standalone()),
            Program::Darkmux => {
                let mut c = Command::new(darkmux_exe());
                c.arg("runtime");
                c
            }
        };
        darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
        for (k, _) in std::env::vars() {
            if k.starts_with("DARKMUX_") {
                cmd.env_remove(k);
            }
        }
        cmd
    }
}

fn darkmux_exe() -> PathBuf {
    Path::new(env!("CARGO_BIN_EXE_darkmux")).canonicalize().unwrap()
}

fn installed_darkmux() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cargo/bin/darkmux")).filter(|p| p.is_file())
}

fn darkmux_help() -> String {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(darkmux_exe());
    darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
    let out = cmd.env("HOME", home.path()).env("DARKMUX_HOME", home.path()).arg("--help").output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The retired ack-dir warning on stderr says the process is past `main`'s startup record and waiting on stdin;
/// `between` runs then. Why: #3112.
fn seatbelt_dispatch_of_a_copy(bin: &Path, home: &Path, between: impl FnOnce()) -> (Option<i32>, String) {
    std::fs::copy(darkmux_exe(), bin).unwrap();
    let mut cmd = Command::new(bin);
    darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
    let mut child = cmd
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env("DARKMUX_HOME", home.join(".darkmux"))
        .env("DARKMUX_SANDBOX", "seatbelt")
        .env(darkmux_sandbox::seatbelt::STATE_DIR_ENV, home.join("seatbelt"))
        .env("DARKMUX_ACK_DIR", "retired")
        .args(["dispatch", "no-such-role-xyz"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = BufReader::new(child.stderr.take().unwrap());
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in lines.lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let mut stderr = String::new();
    while !stderr.contains("DARKMUX_ACK_DIR") {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let line = rx.recv_timeout(left).unwrap_or_else(|_| panic!("no startup warning: {stderr}"));
        stderr.push_str(&line);
        stderr.push('\n');
    }
    between();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"do the task").unwrap();
    drop(stdin);
    let status = child.wait().unwrap();
    while let Ok(line) = rx.recv_timeout(std::time::Duration::from_secs(10)) {
        stderr.push_str(&line);
        stderr.push('\n');
    }
    (status.code(), stderr)
}

// ===== DARKMUX-SPAWN-HELPERS: END (#3112) ============================


#[derive(Debug, Clone, PartialEq)]
struct Received {
    request_line: String,
    /// In the order sent, names lowercased.
    headers: Vec<(String, String)>,
    body: String,
}

#[derive(Clone)]
struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
    /// Hold the reply this long first (a call in flight for a signal).
    delay_ms: u64,
}

fn json_reply(v: Value) -> Reply {
    Reply { status: 200, content_type: "application/json", body: v.to_string(), delay_ms: 0 }
}

struct Mock {
    port: u16,
    seen: Arc<Mutex<Vec<Received>>>,
}

impl Mock {
    /// `script(n, body)` answers the `n`th request (0-based).
    fn start(script: fn(usize, &str) -> Reply) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen: Arc<Mutex<Vec<Received>>> = Arc::default();
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut headers = Vec::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        let k = k.trim().to_ascii_lowercase();
                        if k == "content-length" {
                            len = v.trim().parse().unwrap_or(0);
                        }
                        headers.push((k, v.trim().to_string()));
                    }
                }
                let mut body = vec![0u8; len];
                if reader.read_exact(&mut body).is_err() {
                    continue;
                }
                let body = String::from_utf8_lossy(&body).into_owned();
                let n = {
                    let mut l = log.lock().unwrap();
                    l.push(Received { request_line: request_line.trim_end().to_string(), headers, body: body.clone() });
                    l.len() - 1
                };
                let reply = script(n, &body);
                std::thread::sleep(std::time::Duration::from_millis(reply.delay_ms));
                let head = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: {}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    reply.status,
                    reply.content_type,
                    reply.body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(reply.body.as_bytes());
                let _ = stream.flush();
            }
        });
        Mock { port, seen }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn requests(&self) -> Vec<Received> {
        self.seen.lock().unwrap().clone()
    }
}


fn chat(message: Value, finish: &str, prompt_tokens: u64) -> Reply {
    json_reply(json!({
        "id": "r", "object": "chat.completion", "created": 0, "model": "brain-model",
        "choices": [{ "index": 0, "message": message, "finish_reason": finish }],
        "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": 7, "total_tokens": prompt_tokens + 7 },
    }))
}

fn answer(text: &str) -> Reply {
    chat(json!({ "role": "assistant", "content": text }), "stop", 50)
}

fn calls(calls: Value) -> Reply {
    chat(json!({ "role": "assistant", "content": "working", "tool_calls": calls }), "tool_calls", 50)
}

fn call(id: &str, name: &str, args: Value) -> Value {
    json!({ "id": id, "type": "function", "function": { "name": name, "arguments": args.to_string() } })
}

fn with_extra_content(mut call: Value) -> Value {
    call["extra_content"] = json!({ "google": { "thought_signature": "SIG", "b": 1, "a": 2 }, "z": true });
    call
}

/// A malformed edit, an accepted finding and mod, an empty turn, then an answer; arguments arrive unsorted,
/// as a model writes them.
fn tool_turns(n: usize, _: &str) -> Reply {
    match n {
        0 => calls(json!([
            // A provider's opaque per-call blob, echoed back on every later
            // request and kept in the checkpoint.
            with_extra_content(call("c1", "search", json!({ "pattern": "hello", "path": "." }))),
            call("c2", "read", json!({ "limit": 5, "path": "x.txt", "offset": 1 })),
        ])),
        1 => calls(json!([
            call("c3", "edit", json!({ "path": "x.txt", "old_string": "hello", "new_string": "bye" })),
            call("c4", "write", json!({ "content": "made\n", "path": "new.txt" })),
        ])),
        2 => calls(json!([
            call("c5", "edit", json!({ "edits": [{ "new_string": "bye", "old_string": "hello" }], "path": "x.txt" })),
            call("c6", "bash", json!({ "command": "cat new.txt x.txt" })),
            call("c7", "create_finding", json!({ "why": "w", "line": 2, "file": "x.txt", "pattern": "world", "evidence": "world" })),
            call("c8", "create_mod", json!({ "kit": "replace world", "for": ["exec-1/1"] })),
        ])),
        3 => chat(json!({ "role": "assistant", "content": null, "tool_calls": [] }), "tool_calls", 50),
        _ => answer("all done"),
    }
}

fn streamed(n: usize, body: &str) -> Reply {
    as_stream(tool_turns(n, body))
}

fn as_stream(reply: Reply) -> Reply {
    let whole: Value = serde_json::from_str(&reply.body).unwrap();
    let message = &whole["choices"][0]["message"];
    let mut delta = message.clone();
    if let Some(calls) = delta.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for (i, c) in calls.iter_mut().enumerate() {
            c["index"] = json!(i);
        }
    }
    let chunk = |delta: Value, finish: Value, usage: Value| {
        format!(
            "data: {}\n\n",
            json!({ "id": "s", "object": "chat.completion.chunk", "created": 0, "model": "brain-model",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }], "usage": usage })
        )
    };
    let body = chunk(delta, Value::Null, Value::Null)
        + &chunk(json!({}), whole["choices"][0]["finish_reason"].clone(), whole["usage"].clone())
        + "data: [DONE]\n\n";
    Reply { status: 200, content_type: "text/event-stream", body, delay_ms: 0 }
}

fn messages_turns(n: usize, _: &str) -> Reply {
    let content = if n == 0 {
        json!([{ "type": "text", "text": "looking" },
               { "type": "tool_use", "id": "tu1", "name": "read", "input": { "path": "x.txt", "offset": 1, "limit": 3 } }])
    } else {
        json!([{ "type": "text", "text": "messages answer" }])
    };
    json_reply(json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "brain-model", "content": content,
        "stop_reason": if n == 0 { "tool_use" } else { "end_turn" },
        "usage": { "input_tokens": 50, "output_tokens": 3 },
    }))
}

/// `util-model` is the compactor; every other request reports a prompt over the threshold.
fn compaction_turns(_: usize, body: &str) -> Reply {
    if body.contains("\"util-model\"") {
        let summary = if body.contains("response_format") {
            json!({ "goal": "g", "decisions": [], "files": ["x.txt"], "next_step": "keep reading" }).to_string()
        } else {
            "Summary: the assistant read the file several times. Nothing was modified. Next: act on it.".to_string()
        };
        return chat(json!({ "role": "assistant", "content": summary }), "stop", 40);
    }
    chat(
        json!({ "role": "assistant", "content": null,
                "tool_calls": [call("c1", "read", json!({ "path": "x.txt", "offset": 1, "limit": 0 }))] }),
        "tool_calls",
        5000,
    )
}

/// A Messages reply with no content array: an error that prints the reply.
fn messages_broken(_: usize, _: &str) -> Reply {
    json_reply(json!({ "type": "message", "zeta": 1, "role": "assistant", "alpha": { "y": 1, "x": 2 } }))
}

fn messages_stream_error(_: usize, _: &str) -> Reply {
    let event = json!({ "type": "error", "zeta": 1, "error": { "type": "overloaded_error", "message": "busy" } });
    Reply { status: 200, content_type: "text/event-stream", body: format!("event: error\ndata: {event}\n\n"), delay_ms: 0 }
}

/// The error has no string `message`, so the whole object is printed.
fn stream_error_object(_: usize, _: &str) -> Reply {
    let event = json!({ "error": { "type": "server_error", "code": "overloaded" } });
    Reply { status: 200, content_type: "text/event-stream", body: format!("data: {event}\n\n"), delay_ms: 0 }
}

/// Slots of the wrong type, unsorted: the parse error names the first bad field it meets.
fn compaction_bad_slots(n: usize, body: &str) -> Reply {
    if body.contains("\"util-model\"") {
        let slots = json!({ "verify_criteria": 5, "objective": 7 }).to_string();
        return chat(json!({ "role": "assistant", "content": slots }), "stop", 40);
    }
    compaction_turns(n, body)
}

fn server_error(_: usize, _: &str) -> Reply {
    Reply { status: 500, content_type: "application/json", body: r#"{"error":"boom"}"#.into(), delay_ms: 0 }
}

fn hang(_: usize, _: &str) -> Reply {
    Reply { delay_ms: 30_000, ..answer("late") }
}


struct Case {
    /// The runtime's arguments; `{base}` is this run's mock base URL.
    args: Vec<String>,
    script: fn(usize, &str) -> Reply,
    stdin: Option<&'static str>,
    /// SIGTERM once the first model call is in flight.
    sigterm: bool,
}

fn case(args: &[&str], script: fn(usize, &str) -> Reply) -> Case {
    Case { args: args.iter().map(|s| s.to_string()).collect(), script, stdin: None, sigterm: false }
}

fn dispatch(extra: &[&str]) -> Vec<String> {
    let base = [
        "run", "--model", "brain-model", "--system", "You are a test. Work in /workspace.", "--prompt", "do the task",
        "--context-window", "32000", "--execution-id", "exec-1", "--base-url", "{base}",
    ];
    base.iter().chain(extra).map(|s| s.to_string()).collect()
}

#[derive(Debug, PartialEq)]
struct Observed {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    requests: Vec<Received>,
    files: Vec<(String, String)>,
}

fn run(program: Program, c: &Case) -> Observed {
    let out = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("x.txt"), "hello\nworld\n").unwrap();
    let mock = Mock::start(c.script);
    let args: Vec<String> = c.args.iter().map(|a| a.replace("{base}", &mock.base_url())).collect();
    let mut cmd = program.command();
    cmd.args(&args)
        .env("DARKMUX_RUNTIME_OUT_DIR", out.path())
        .env("DARKMUX_RUNTIME_WORKSPACE", ws.path())
        .env("DARKMUX_TURN_DELAY_MS", "0")
        .env("HOME", ws.path())
        .current_dir(ws.path())
        .stdin(if c.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawning the runtime");
    if let Some(blob) = c.stdin {
        child.stdin.take().unwrap().write_all(blob.as_bytes()).unwrap();
    }
    if c.sigterm {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while mock.requests().is_empty() {
            assert!(std::time::Instant::now() < deadline, "{program:?}: the model call never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // SAFETY: kill(2) on our own child's pid.
        assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) }, 0);
    }
    let output = child.wait_with_output().unwrap();
    let dirs = [(out.path(), "<OUT>"), (ws.path(), "<WS>")];
    let m = |s: &str| mask(s, &dirs, mock.port);
    let mut files = Vec::new();
    for (dir, tag) in dirs {
        collect_files(dir, dir, tag, &mut files);
    }
    Observed {
        code: output.status.code(),
        stdout: m(&String::from_utf8_lossy(&output.stdout)),
        stderr: m(&String::from_utf8_lossy(&output.stderr)),
        requests: mock
            .requests()
            .into_iter()
            .map(|r| Received {
                request_line: m(&r.request_line),
                headers: r.headers.iter().map(|(k, v)| (k.clone(), m(v))).collect(),
                body: m(&r.body),
            })
            .collect(),
        files: files.into_iter().map(|(p, body)| (p, m(&body))).collect(),
    }
}

fn collect_files(root: &Path, dir: &Path, tag: &str, into: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_files(root, &path, tag, into);
        } else {
            let rel = format!("{tag}/{}", path.strip_prefix(root).unwrap().display());
            into.push((rel, String::from_utf8_lossy(&std::fs::read(&path).unwrap()).into_owned()));
        }
    }
}

const CLOCK_KEYS: &[&str] = &["ts", "wall_ms", "written_at_unix_ms"];

fn mask(text: &str, dirs: &[(&Path, &str)], port: u16) -> String {
    let mut s = text.to_string();
    for (dir, tag) in dirs {
        // The canonical form first (macOS's `/var` is `/private/var`).
        if let Ok(real) = dir.canonicalize() {
            s = s.replace(&real.display().to_string(), tag);
        }
        s = s.replace(&dir.display().to_string(), tag);
    }
    s = s.replace(&format!("127.0.0.1:{port}"), "127.0.0.1:<PORT>");
    for key in CLOCK_KEYS {
        s = mask_numbers_after(&s, &format!("\"{key}\":"));
        s = mask_numbers_after(&s, &format!("\"{key}\": "));
    }
    // The human summary's wall-clock line.
    s.lines()
        .map(|l| if l.starts_with("wall:") { "wall: <MASKED>".to_string() } else { l.to_string() })
        .collect::<Vec<_>>()
        .join("\n")
}

fn mask_numbers_after(s: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find(prefix) {
        out.push_str(&rest[..at + prefix.len()]);
        rest = &rest[at + prefix.len()..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            out.push('0');
            rest = &rest[digits..];
        }
    }
    out.push_str(rest);
    out
}

fn same(what: &str, a: &str, b: &str) {
    if a == b {
        return;
    }
    let at = a.bytes().zip(b.bytes()).position(|(x, y)| x != y).unwrap_or(a.len().min(b.len()));
    let window = |s: &str| {
        let mut start = at.saturating_sub(120).min(s.len());
        while !s.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = (at + 240).min(s.len());
        while !s.is_char_boundary(end) {
            end += 1;
        }
        s[start..end].to_string()
    };
    panic!(
        "{what} differs at byte {at} (lengths {} and {}):\n  standalone: {:?}\n  darkmux:    {:?}",
        a.len(),
        b.len(),
        window(a),
        window(b)
    );
}

fn assert_parity(name: &str, c: Case) -> Observed {
    let a = run(Program::Standalone, &c);
    let b = run(Program::Darkmux, &c);
    assert_eq!(a.code, b.code, "{name}: exit code\nstandalone stderr:\n{}\ndarkmux stderr:\n{}", a.stderr, b.stderr);
    same(&format!("{name}: stdout"), &a.stdout, &b.stdout);
    same(&format!("{name}: stderr"), &a.stderr, &b.stderr);
    assert_eq!(a.requests.len(), b.requests.len(), "{name}: number of model requests");
    for (i, (x, y)) in a.requests.iter().zip(&b.requests).enumerate() {
        assert_eq!(x.request_line, y.request_line, "{name}: request {i} line");
        assert_eq!(x.headers, y.headers, "{name}: request {i} headers");
        same(&format!("{name}: request {i} body"), &x.body, &y.body);
    }
    let paths = |o: &Observed| o.files.iter().map(|(p, _)| p.clone()).collect::<Vec<_>>();
    assert_eq!(paths(&a), paths(&b), "{name}: files left behind");
    for ((path, x), (_, y)) in a.files.iter().zip(&b.files) {
        same(&format!("{name}: {path}"), x, y);
    }
    a
}


#[test]
fn the_subcommands_without_a_model_match() {
    for (name, args) in [
        ("version", vec!["--version"]),
        ("version word", vec!["version"]),
        ("usage", vec![]),
        ("check", vec!["--check"]),
        ("unknown", vec!["frobnicate"]),
    ] {
        let o = assert_parity(name, case(&args, answer_any));
        assert!(o.requests.is_empty(), "{name}");
    }
}

fn answer_any(_: usize, _: &str) -> Reply {
    answer("ok")
}

/// Covers both kinds of refusal: a returned error and a `process::exit`.
#[test]
fn startup_refusals_match() {
    for (name, extra) in [
        ("unknown flag", vec!["--frobnicate"]),
        ("bad number", vec!["--max-turns", "x"]),
        ("process-exit refusal", vec!["--reasoning-checkpoint-interval", "x"]),
        ("missing value", vec!["--model"]),
    ] {
        let o = assert_parity(name, case(&dispatch(&extra).iter().map(String::as_str).collect::<Vec<_>>(), answer_any));
        assert_eq!(o.code, Some(2), "{name}: {o:?}");
    }
    let mut c = case(&dispatch(&["--auth-header-stdin"]).iter().map(String::as_str).collect::<Vec<_>>(), answer_any);
    c.stdin = Some("not json");
    assert_eq!(assert_parity("bad auth blob", c).code, Some(2));
}

#[test]
fn a_tool_using_dispatch_matches_in_json_mode() {
    let tools = "search,read,edit,write,bash,create_finding,create_mod";
    let o = assert_parity(
        "tools --json",
        case(&dispatch(&["--no-stream", "--json", "--allowed-tools", tools, "--role-id", "coder"]).iter().map(String::as_str).collect::<Vec<_>>(), tool_turns),
    );
    assert_eq!(o.code, Some(0), "{o:?}");
    assert_eq!(o.requests.len(), 5, "{o:?}");
    assert!(o.requests[2].body.contains("EXPECTED argument schema"), "the refusal reached the model: {}", o.requests[2].body);
    // Control: the records that carry JSON values were written, so their bytes were compared.
    let file = |suffix: &str| o.files.iter().find(|(p, _)| p.ends_with(suffix)).map(|(_, b)| b.clone()).unwrap_or_default();
    let trajectory = file("trajectory.jsonl");
    assert!(trajectory.contains("\"emitted\":{"), "an accepted finding or mod: {trajectory}");
    assert!(trajectory.contains("\"bound\":{"), "a recovery record naming its bound: {trajectory}");
    assert!(o.files.iter().any(|(p, _)| p.contains("finding")), "a findings file: {:?}", o.files.iter().map(|f| &f.0).collect::<Vec<_>>());
    assert!(o.files.iter().any(|(p, _)| p.contains("mod")), "a mods file: {:?}", o.files.iter().map(|f| &f.0).collect::<Vec<_>>());
}

#[test]
fn a_streamed_dispatch_matches_in_human_mode() {
    let o = assert_parity(
        "streamed human",
        case(&dispatch(&["--allowed-tools", "search,read,edit,write,bash,create_finding,create_mod"]).iter().map(String::as_str).collect::<Vec<_>>(), streamed),
    );
    assert_eq!(o.code, Some(0), "{o:?}");
}

/// The schema is given unsorted on purpose.
#[test]
fn a_response_schema_dispatch_matches() {
    let schema = r#"{"type":"object","properties":{"zeta":{"type":"string"},"alpha":{"type":"integer"}},"required":["zeta","alpha"],"additionalProperties":false}"#;
    let o = assert_parity("response schema", case(&dispatch(&["--no-stream", "--json", "--response-schema", schema]).iter().map(String::as_str).collect::<Vec<_>>(), answer_any));
    assert_eq!(o.code, Some(0), "{o:?}");
}

#[test]
fn a_messages_dialect_dispatch_matches() {
    let mut c = case(
        &dispatch(&["--no-stream", "--json", "--chat-url", "{base}/messages", "--dialect", "messages", "--auth-header-stdin"])
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        messages_turns,
    );
    c.stdin = Some(r#"{"header":"x-api-key","value":"k"}"#);
    let o = assert_parity("messages dialect", c);
    assert_eq!(o.code, Some(0), "{o:?}");

    let args = dispatch(&["--no-stream", "--json", "--chat-url", "{base}/messages", "--dialect", "messages"]);
    let o = assert_parity("messages reply without content", case(&args.iter().map(String::as_str).collect::<Vec<_>>(), messages_broken));
    assert_eq!(o.code, Some(1), "{o:?}");
    assert!(o.stderr.contains("messages reply has no content array"), "{}", o.stderr);

    let args = dispatch(&["--json", "--chat-url", "{base}/messages", "--dialect", "messages"]);
    let o = assert_parity("messages stream error", case(&args.iter().map(String::as_str).collect::<Vec<_>>(), messages_stream_error));
    assert_eq!(o.code, Some(1), "{o:?}");
    assert!(o.stderr.contains("error event mid-stream"), "{}", o.stderr);
}

#[test]
fn compaction_matches_under_both_strategies() {
    for strategy in ["narrative", "structured-slot"] {
        let extra = [
            "--no-stream", "--json", "--compactor-model", "util-model", "--compact-threshold-tokens", "1000",
            "--max-turns", "4", "--compact-strategy", strategy, "--compactor-custom-instructions", "keep file names",
        ];
        let args: Vec<String> = dispatch(&extra).into_iter().filter(|a| a != "--context-window" && a != "32000").collect();
        let o = assert_parity(strategy, case(&args.iter().map(String::as_str).collect::<Vec<_>>(), compaction_turns));
        assert!(o.requests.iter().any(|r| r.body.contains("\"util-model\"")), "{strategy}: the compactor ran: {o:?}");
    }
}

#[test]
fn a_streamed_error_object_matches() {
    let o = assert_parity("stream error object", case(&dispatch(&["--json"]).iter().map(String::as_str).collect::<Vec<_>>(), stream_error_object));
    assert_eq!(o.code, Some(1), "{o:?}");
    assert!(o.stderr.contains("error event mid-stream"), "{}", o.stderr);
}

#[test]
fn a_compaction_parse_failure_matches() {
    let extra = [
        "--no-stream", "--json", "--compactor-model", "util-model", "--compact-threshold-tokens", "1000",
        "--max-turns", "4", "--compact-strategy", "structured-slot",
    ];
    let args: Vec<String> = dispatch(&extra).into_iter().filter(|a| a != "--context-window" && a != "32000").collect();
    let o = assert_parity("compaction parse failure", case(&args.iter().map(String::as_str).collect::<Vec<_>>(), compaction_bad_slots));
    let said = format!("{}{}", o.stderr, o.files.iter().map(|f| f.1.as_str()).collect::<String>());
    assert!(said.contains("parsing compactor JSON failed"), "the parse failed and was reported: {said}");
}

#[test]
fn a_loop_error_matches() {
    for mode in [vec!["--no-stream", "--json"], vec!["--no-stream"]] {
        let o = assert_parity("loop error", case(&dispatch(&mode).iter().map(String::as_str).collect::<Vec<_>>(), server_error));
        assert_eq!(o.code, Some(1), "{o:?}");
    }
}

#[test]
fn a_sigterm_mid_call_matches() {
    let mut c = case(&dispatch(&["--no-stream", "--json"]).iter().map(String::as_str).collect::<Vec<_>>(), hang);
    c.sigterm = true;
    let o = assert_parity("sigterm", c);
    assert_eq!(o.code, Some(143), "{o:?}");
    let trajectory = &o.files.iter().find(|(p, _)| p.ends_with("trajectory.jsonl")).expect("a trajectory").1;
    assert!(trajectory.trim_end().lines().next_back().unwrap().contains("\"interrupted\""), "{trajectory}");
}


/// The executable sits under the user's home, so only the profile's rule for its entrypoint lets it run.
/// Why: #3112.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn the_runtime_subcommand_runs_inside_a_seatbelt_sandbox() {
    use darkmux_sandbox::{Access, Limits, Mount, Network, SandboxBackend, SandboxPolicy, SeatbeltBackend};
    assert!(SeatbeltBackend::available(), "no /usr/bin/sandbox-exec on this host");
    let state = tempfile::tempdir().unwrap();
    // SAFETY: set before any thread of this test reads it; nextest runs each
    // test in its own process.
    std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path());
    let backend = SeatbeltBackend;

    // The one host service this dispatch is given. Why: #3640.
    let mock = Mock::start(tool_turns);
    let run_in_sandbox = |entrypoint: &Path, command: Vec<String>, mounts: Vec<Mount>, env: Vec<(String, String)>| {
        let policy = SandboxPolicy {
            name: format!("darkmux-runtime-parity-{}-{}", std::process::id(), command.len()),
            image: "unused".to_string(),
            network: Network::Default,
            limits: Limits::default(),
            labels: Vec::new(),
            mounts,
            ports: Vec::new(),
            stdin: false,
            host_services: vec![mock.port],
            refused_ports: Vec::new(),
            host_alias: None,
            user: None,
            env,
            workdir: None,
            entrypoint: Some(entrypoint.display().to_string()),
            command,
            local_server: false,
        };
        let (mut cmd, _handle) = backend.run(&policy);
        cmd.stdin(Stdio::null()).output().expect("running the sandbox")
    };

    // The workspace sits under this build's target folder, itself under the home, as a real checkout would.
    // Why: #3654.
    let exe = darkmux_exe();
    let ws = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("x.txt"), "hello\nworld\n").unwrap();
    let mounts = vec![
        Mount { host: ws.path().to_path_buf(), at: "/workspace".to_string(), access: Access::ReadWrite },
        Mount { host: out.path().to_path_buf(), at: "/darkmux-out".to_string(), access: Access::ReadWrite },
    ];
    let env = vec![
        ("DARKMUX_RUNTIME_WORKSPACE".to_string(), backend.place(&mounts[0])),
        ("DARKMUX_RUNTIME_OUT_DIR".to_string(), backend.place(&mounts[1])),
        ("DARKMUX_TURN_DELAY_MS".to_string(), "0".to_string()),
    ];
    let mut command = vec!["runtime".to_string()];
    command.extend(
        dispatch(&["--no-stream", "--json", "--allowed-tools", "search,read,edit,write,bash,create_finding,create_mod"])
            .into_iter()
            .map(|a| a.replace("{base}", &mock.base_url())),
    );
    let output = run_in_sandbox(&exe, command, mounts, env);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stdout:\n{stdout}\nstderr:\n{stderr}");
    let envelope: Value = serde_json::from_str(stdout.trim()).expect("the --json envelope");
    assert_eq!(envelope["result"], "stop", "{envelope}");
    assert_eq!(envelope["final_assistant"], "all done", "{envelope}");
    assert_eq!(mock.requests().len(), 5, "every model call left the sandbox");
    // `--system` is sent as passed inside the sandbox too (contract 6).
    let first: Value = serde_json::from_str(&mock.requests()[0].body).unwrap();
    assert_eq!(first["messages"][0]["content"], "You are a test. Work in /workspace.", "the system prompt as hashed");
    // Why: #3654.
    let real = ws.path().canonicalize().unwrap().display().to_string();
    let home = std::env::var("HOME").unwrap_or_default();
    for (i, r) in mock.requests().iter().enumerate() {
        for private in [real.as_str(), &ws.path().display().to_string(), home.as_str()].into_iter().filter(|p| p.len() > 1) {
            assert!(!r.body.contains(private), "request {i} names {private:?}: {}", r.body);
        }
    }
    assert_eq!(std::fs::read_to_string(ws.path().join("x.txt")).unwrap(), "bye\nworld\n", "the edit landed");
    assert_eq!(std::fs::read_to_string(ws.path().join("new.txt")).unwrap(), "made\n", "the write landed");
    let trajectory = std::fs::read_to_string(out.path().join(".darkmux-runtime/trajectory.jsonl")).unwrap();
    assert!(trajectory.trim_end().lines().next_back().unwrap().contains("\"dispatch.complete\""), "{trajectory}");

    let mut entrypoints: Vec<PathBuf> = Vec::new();
    entrypoints.extend(installed_darkmux());
    let cellar_program = ["fd", "gh", "git", "rg", "jq"].iter().find_map(|name| {
        let versions = std::fs::read_dir(Path::new("/opt/homebrew/Cellar").join(name)).ok()?;
        versions.filter_map(Result::ok).map(|v| v.path().join("bin").join(name)).find(|p| p.is_file())
    });
    entrypoints.extend(cellar_program);
    assert!(!entrypoints.is_empty(), "no installed program to run from ~/.cargo/bin or the Homebrew Cellar");
    for program in entrypoints {
        let output = run_in_sandbox(&program, vec!["--version".to_string()], Vec::new(), Vec::new());
        assert_eq!(
            output.status.code(),
            Some(0),
            "{} under Seatbelt: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}


/// A `path` is resolved to the directory it names: the two manifests sit at different depths.
fn build_tables(manifest: &Path) -> Vec<(String, Vec<(String, String)>)> {
    let text = std::fs::read_to_string(manifest).unwrap();
    let dir = manifest.parent().unwrap();
    let wanted = |h: &str| h == "[dependencies]" || h == "[features]" || (h.starts_with("[target.") && h.ends_with(".dependencies]"));
    let mut tables: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut current: Option<usize> = None;
    for line in text.lines().map(|l| l.split('#').next().unwrap().trim()) {
        if line.starts_with('[') {
            current = wanted(line).then(|| {
                tables.push((line.to_string(), Vec::new()));
                tables.len() - 1
            });
            continue;
        }
        let (Some(at), Some((name, value))) = (current, line.split_once('=')) else { continue };
        let mut value = value.trim().to_string();
        if let Some(i) = value.find("path = \"") {
            let rest = &value[i + 8..];
            let rel = &rest[..rest.find('"').unwrap()];
            let real = dir.join(rel).canonicalize().unwrap().display().to_string();
            value = value.replace(rel, &real);
        }
        tables[at].1.push((name.trim().to_string(), value));
    }
    for (_, entries) in &mut tables {
        entries.sort();
    }
    tables.sort();
    tables
}

/// Why: #3112.
#[test]
fn the_linked_runtime_declares_the_standalone_runtimes_dependencies() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let standalone = build_tables(&root.join("runtime/Cargo.toml"));
    let linked = build_tables(&root.join("crates/darkmux-runtime-linked/Cargo.toml"));
    let deps = standalone.iter().find(|(h, _)| h == "[dependencies]").expect("the reader found the table");
    assert!(deps.1.iter().any(|(n, _)| n == "ureq"), "{standalone:?}");
    assert_eq!(linked, standalone);
}

fn resolved_closure(manifest: &Path, package: &str) -> std::collections::BTreeSet<String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["tree", "--locked", "-e", "normal,build", "--target", "all", "--prefix", "none", "-f", "{p}", "-p", package, "--manifest-path"])
        .arg(manifest)
        .output()
        .unwrap();
    assert!(out.status.success(), "cargo tree {}: {}", manifest.display(), String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.split(" (").next().unwrap().trim().to_string())
        .filter(|p| !p.is_empty() && !p.starts_with(&format!("{package} v")))
        .collect()
}

/// A version drift reaches code no fixture covers, such as the CA roots `webpki-roots` trusts. Why: #3112.
#[test]
fn both_lockfiles_resolve_the_runtimes_dependencies_to_the_same_versions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let standalone = resolved_closure(&root.join("runtime/Cargo.toml"), "darkmux-runtime");
    let linked = resolved_closure(&root.join("Cargo.toml"), "darkmux-runtime-linked");
    assert!(standalone.iter().any(|p| p.starts_with("webpki-roots v")), "the graph was read: {standalone:?}");
    let only = |a: &std::collections::BTreeSet<String>, b: &std::collections::BTreeSet<String>| a.difference(b).cloned().collect::<Vec<_>>();
    assert_eq!(
        (only(&standalone, &linked), only(&linked, &standalone)),
        (Vec::new(), Vec::new()),
        "(standalone only, darkmux only): align them with `cargo update -p <name> --precise <version>` in one lockfile"
    );
}

/// Why: #3112.
#[test]
fn a_seatbelt_dispatch_refuses_once_the_running_binary_is_replaced() {
    // Without sandbox-exec the dispatch is refused before the startup record is consulted.
    if !darkmux_sandbox::SeatbeltBackend::available() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("bin")).unwrap();
    let bin = tmp.path().join("bin/darkmux");
    let replace = || {
        let staged = tmp.path().join("bin/.darkmux.new");
        std::fs::copy(&bin, &staged).unwrap();
        std::fs::OpenOptions::new().append(true).open(&staged).unwrap().write_all(b"\n# another build\n").unwrap();
        std::fs::rename(&staged, &bin).unwrap();
    };

    let (code, stderr) = seatbelt_dispatch_of_a_copy(&bin, tmp.path(), replace);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("darkmux was replaced since this process started"), "{stderr}");
    assert!(stderr.contains("Restart this darkmux process"), "{stderr}");

    // A fresh path: macOS kills a process started from a signed file that was rewritten in place. Why: #3953.
    std::fs::create_dir(tmp.path().join("unchanged")).unwrap();
    let (code, stderr) = seatbelt_dispatch_of_a_copy(&tmp.path().join("unchanged/darkmux"), tmp.path(), || {});
    assert!(!stderr.contains("was replaced"), "an unchanged binary is not refused: {stderr}");
    assert!(stderr.contains("no-such-role-xyz"), "it got as far as the role: {code:?} {stderr}");
}

/// The first command holds more than the sandbox may, the second runs after it.
fn hog_then_answer(n: usize, _: &str) -> Reply {
    as_stream(match n {
        0 => calls(json!([call("c1", "bash", json!({ "command": "/usr/bin/perl -e 'my $x = q(a) x (200 * 1024 * 1024); sleep 20; print 1' | tail -1" }))])),
        1 => calls(json!([call("c2", "bash", json!({ "command": "echo still here" }))])),
        _ => answer("recovered"),
    })
}

/// A whole `darkmux dispatch` under Seatbelt, against a mock model: its `dispatch.*` terminal record, the exit code
/// and stderr, and what the model was sent.
fn seatbelt_dispatch(memory: &str, script: fn(usize, &str) -> Reply) -> (Value, Option<i32>, String, Vec<Received>) {
    let tmp = tempfile::tempdir().unwrap();
    let (home, ws) = (tmp.path().join("home"), tmp.path().join("ws"));
    for dir in [&home, &ws] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let mock = Mock::start(script);
    let registry = home.join("profiles.json");
    let profiles = json!({ "profiles": { "p": { "models": [{ "id": "brain-model", "endpoint": "mock", "n_ctx": 32000 }] } },
        "endpoints": { "mock": { "url": mock.base_url() } }, "default_profile": "p" });
    std::fs::write(&registry, profiles.to_string()).unwrap();
    let mut cmd = Command::new(darkmux_exe());
    darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
    let out = cmd
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/usr/bin:/bin")
        .env("DARKMUX_HOME", &home)
        .env("DARKMUX_FLOWS_DIR", home.join("flows"))
        .env("DARKMUX_SANDBOX", "seatbelt")
        .env("DARKMUX_SANDBOX_MEMORY", memory)
        .env("DARKMUX_TURN_DELAY_MS", "0")
        // No pinned Node download: this dispatch needs none.
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env(darkmux_sandbox::seatbelt::STATE_DIR_ENV, home.join("seatbelt"))
        .args(["dispatch", "coder", "do it", "--profile", "p", "--json", "--workdir"])
        .arg(&ws)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let flows: String = std::fs::read_dir(home.join("flows"))
        .unwrap_or_else(|e| panic!("no flow records ({e}): {stderr}"))
        .flatten()
        .filter_map(|f| std::fs::read_to_string(f.path()).ok())
        .collect();
    let mut records = flows.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let ended = records.rfind(|r| matches!(r["action"].as_str(), Some("dispatch.complete" | "dispatch.error")));
    (ended.unwrap_or_else(|| panic!("no terminal record: {stderr}")), out.status.code(), stderr, mock.requests())
}

/// Why: #3999. The model reads why its command ended, and goes on.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn a_command_over_the_memory_limit_fails_alone_in_a_seatbelt_dispatch() {
    let (ended, code, stderr, requests) = seatbelt_dispatch("180m", hog_then_answer);
    assert_eq!((code, ended["action"].as_str()), (Some(0), Some("dispatch.complete")), "{ended}\n{stderr}");
    assert_eq!(requests.len(), 3, "the model was asked again after its command was stopped: {stderr}");
    let sent = &requests[1].body;
    assert!(sent.contains("--- memory limit ---") && sent.contains("perl was stopped while it held "), "{sent}");
    let last: Value = serde_json::from_str(&requests[2].body).unwrap();
    let results: Vec<String> = last["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").map(|m| m["content"].to_string()).collect();
    assert!(results.len() == 2 && results[1].contains("still here") && !results[1].contains("memory limit"), "said once: {results:?}");
}

/// Reads what it is shown, then tries the endpoint by its own name, another machine, a name, and a server of its own.
fn look_around(n: usize, _: &str) -> Reply {
    let probe = "cat .fixture.json; \
        /usr/bin/perl -MSocket -e 'socket(S, PF_INET, SOCK_STREAM, 0); print connect(S, sockaddr_in(443, inet_aton(\"192.0.2.1\"))) ? \"away ok\" : \"away: $!\", \"\\n\"'; \
        /usr/bin/curl -sS -m 5 https://example.invalid/ 2>&1; \
        (echo mine | /usr/bin/nc -l 127.0.0.1 39187 &) ; sleep 1; /usr/bin/nc -w 2 127.0.0.1 39187 </dev/null; \
        relay=${DARKMUX_RUNTIME_ENDPOINT_RELAYS##*=}; /usr/bin/curl -sS -m 5 -H 'Host: other.example' \"http://127.0.0.1:${relay:-none}/\" 2>&1; echo \"relay $((relay > 0)): $?\"";
    as_stream(if n == 0 { calls(json!([call("c1", "bash", json!({ "command": probe }))])) } else { answer("looked") })
}

/// An eval of its own in `at`, whose folder holds its workload and its role.
fn write_an_eval(at: &Path) {
    let builtin = Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/builtin/roles");
    for dir in ["eval/workloads", "eval/roles", "src"] {
        std::fs::create_dir_all(at.join(dir)).unwrap();
    }
    for file in ["coder.json", "coder.md"] {
        std::fs::copy(builtin.join(file), at.join("eval/roles").join(file)).unwrap();
    }
    std::fs::write(at.join("src/a.txt"), "a\n").unwrap();
    let manifest = json!({ "name": "net-eval", "satisfies": "net-eval@1.0", "schema_version": "1.2", "eval_dir": "eval",
        "required_files": ["src/a.txt", "eval/workloads/net-eval.json"] });
    std::fs::write(at.join(".fixture.json"), manifest.to_string()).unwrap();
    let workload = json!({ "workload": { "id": "net-eval", "provider": "coding-task", "role": "coder", "prompt": "Look around.",
        "requires_fixture": "net-eval@1.0" } });
    std::fs::write(at.join("eval/workloads/net-eval.json"), workload.to_string()).unwrap();
}

/// This machine by a name darkmux takes for another's: its own, or where that does not resolve, its loopback as IPv6
/// writes it. Why: #3312.
fn this_machine_as_another(port: u16) -> String {
    let out = std::process::Command::new("/bin/hostname").output().unwrap();
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if std::net::TcpStream::connect((name.as_str(), port)).is_ok() { name } else { "[::ffff:127.0.0.1]".to_string() }
}

/// Its home, and what it printed.
fn lab_run_of_an_eval(tmp: &Path, port: u16) -> (PathBuf, String) {
    let (home, eval) = (tmp.join("home"), tmp.join("eval"));
    std::fs::create_dir_all(&home).unwrap();
    write_an_eval(&eval);
    let registry = home.join("profiles.json");
    let profiles = json!({ "profiles": { "p": { "models": [{ "id": "brain-model", "endpoint": "mock", "n_ctx": 32000 }] } },
        "endpoints": { "mock": { "url": format!("http://{}:{port}/v1", this_machine_as_another(port)) } }, "default_profile": "p" });
    std::fs::write(&registry, profiles.to_string()).unwrap();
    let darkmux = |args: &[&str]| {
        let mut cmd = Command::new(darkmux_exe());
        darkmux_types::test_isolation::neutralize_state_vars(&mut cmd);
        cmd.env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("DARKMUX_HOME", &home)
            .env("DARKMUX_FLOWS_DIR", home.join("flows"))
            .env("DARKMUX_SANDBOX", "seatbelt")
            .env("DARKMUX_TURN_DELAY_MS", "0")
            .env("HTTPS_PROXY", "http://127.0.0.1:9")
            .env(darkmux_sandbox::seatbelt::STATE_DIR_ENV, home.join("seatbelt"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let registered = darkmux(&["lab", "fixture", "register", eval.to_str().unwrap()]);
    assert!(registered.status.success(), "{}", String::from_utf8_lossy(&registered.stderr));
    let ran = darkmux(&["lab", "run", "net-eval", "--profile", "p", "--profiles-file", registry.to_str().unwrap()]);
    let said = format!("{}\n{}", String::from_utf8_lossy(&ran.stdout), String::from_utf8_lossy(&ran.stderr));
    (home, said)
}

/// Why: #3312. The whole run goes through the relay a hosted endpoint uses, which no command of the model's may.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn an_evals_run_reaches_its_model_endpoint_and_nothing_else_off_this_machine() {
    let tmp = tempfile::tempdir().unwrap();
    let mock = Mock::start(look_around);
    let (home, said) = lab_run_of_an_eval(tmp.path(), mock.port);
    let requests = mock.requests();
    assert_eq!(requests.len(), 2, "the model was reached by its name through the relay: {said}");
    let last: Value = serde_json::from_str(&requests[1].body).unwrap();
    let saw = last["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").unwrap()["content"].to_string();
    assert!(saw.contains("net-eval@1.0") && !saw.contains("eval_dir") && !saw.contains("workloads"), "{saw}");
    assert!(saw.contains("away: Operation not permitted"), "{saw}");
    assert!(saw.contains("Could not resolve host: example.invalid"), "{saw}");
    assert!(saw.contains("mine"), "a server of the model's own still answers it: {saw}");
    assert!(saw.contains("relay 1: 56") || saw.contains("relay 1: 52"), "the model's bash used the runtime's way out: {saw}");

    let run = std::fs::read_dir(home.join("lab")).unwrap().flatten().map(|e| e.path()).find(|p| p.join("manifest.json").is_file()).unwrap();
    let manifest: Value = serde_json::from_str(&std::fs::read_to_string(run.join("manifest.json")).unwrap()).unwrap();
    assert_eq!((&manifest["isolation"]["network"], &manifest["isolation"]["sandbox"]), (&json!("model-endpoint"), &json!("seatbelt")), "{said}");
}

/// Why: #3312. The sandboxed runtime reads darkmux's reason, where it sees only a closed connection itself.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn an_evals_run_says_its_model_endpoint_is_down() {
    let tmp = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let (_, said) = lab_run_of_an_eval(tmp.path(), port);
    assert!(said.contains(&format!(":{port} cannot be reached: Connection refused")), "{said}");
}

/// Why: #3999, #3772. The runtime itself is over the limit, so nothing else can be stopped.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn a_dispatch_ended_by_its_memory_limit_is_recorded_as_that() {
    let (ended, code, stderr, _) = seatbelt_dispatch("6m", |_, _| Reply { delay_ms: 20_000, ..answer("late") });
    assert_eq!(ended["action"], "dispatch.error", "{ended}\n{stderr}");
    assert_ne!(code, Some(0));
    assert_eq!((ended["payload"]["killed_by"].as_str(), ended["payload"]["exit_code"].as_i64()), (Some("runtime_memory_limit"), Some(137)), "{ended}");
}

/// Why: #3999. A command ran and ended before the reply that the runtime could not hold.
#[test]
#[ignore = "needs macOS sandbox-exec: cargo nextest run -p darkmux --test runtime_parity --run-ignored only"]
fn a_reply_too_large_for_the_runtime_is_not_the_commands_fault() {
    let (ended, _, stderr, requests) = seatbelt_dispatch("90m", |n, _| {
        if n == 0 {
            return as_stream(calls(json!([call("c1", "bash", json!({ "command": "ls" }))])));
        }
        let part = json!({ "index": 0, "id": "c2", "type": "function", "function": { "name": "write", "arguments": "a".repeat(900 * 1024) } });
        let line = json!({ "id": "r", "choices": [{ "index": 0, "delta": { "tool_calls": [part] }, "finish_reason": null }] });
        Reply { content_type: "text/event-stream", body: format!("data: {line}\n\n").repeat(200), ..answer("") }
    });
    assert_eq!(requests.len(), 2, "the command ran: {ended}\n{stderr}");
    assert_eq!((ended["payload"]["killed_by"].as_str(), ended["payload"]["exit_code"].as_i64()), (Some("runtime_memory_limit"), Some(137)), "{ended}\n{stderr}");
}

#[test]
fn the_runtime_subcommand_is_hidden_from_help() {
    let help = darkmux_help();
    assert!(help.contains("dispatch"), "the command list was read: {help}");
    assert!(!help.lines().any(|l| l.trim_start().starts_with("runtime ")), "{help}");
}
