//! A scripted chat-completions server that stands in for the model in dispatch proofs. A script is an array of
//! `{"trigger": "optional substring of the request", "response": {a non-streaming reply body}}`. Why: #1337.

use anyhow::{bail, Context, Result};
use clap::Parser;
use httpmock::standalone::start_standalone_server;
use httpmock::{Method, MockServer};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "darkmux-mock-model",
    about = "Standalone deterministic chat-completions mock server for the darkmux mock-model dispatch harness (v1)."
)]
struct Args {
    /// TCP port to listen on. The caller (a test harness, an operator) picks
    /// this explicitly — httpmock's standalone entry point doesn't report
    /// back an OS-assigned ephemeral port, so `0` is not a valid `--port`
    /// here. A harness that wants an ephemeral port binds+drops a listener
    /// itself first to find a free one, then passes it here.
    #[arg(long, default_value_t = 5000)]
    port: u16,

    /// Path to a JSON script file (see the module doc for the shape).
    /// Absent ⇒ one fixed "task complete, no tool calls" `stop` response
    /// for every request.
    #[arg(long)]
    script: Option<PathBuf>,

    /// Print each request as it comes in (path + method) — off by default
    /// to keep a scripted-multi-turn dispatch's stderr readable; turn on
    /// when debugging a script that isn't matching.
    #[arg(long, default_value_t = false)]
    verbose: bool,
}

/// A turn without `trigger` matches any request. Keep triggers distinct: do not rely on their order.
#[derive(Debug, Deserialize)]
struct ScriptedTurn {
    #[serde(default)]
    trigger: Option<String>,
    response: Value,
}

fn default_turns() -> Vec<ScriptedTurn> {
    vec![ScriptedTurn {
        trigger: None,
        response: json!({
            "id": "darkmux-mock-model-fixed",
            "object": "chat.completion",
            "created": 0,
            "model": "darkmux-mock-model",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "mock dispatch complete — no tool calls.",
                },
                "finish_reason": "stop",
            }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 },
        }),
    }]
}

fn load_turns(script: Option<&PathBuf>) -> Result<Vec<ScriptedTurn>> {
    let Some(path) = script else {
        return Ok(default_turns());
    };
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading mock-model script {}", path.display()))?;
    let turns: Vec<ScriptedTurn> = serde_json::from_str(&raw).with_context(|| {
        format!(
            "parsing {} as a JSON array of scripted turns (see darkmux-mock-model's module doc for the shape)",
            path.display()
        )
    })?;
    if turns.is_empty() {
        bail!(
            "{} parsed to an empty array — a mock server with zero scripted turns \
             answers every request with httpmock's default 404, which would make \
             every dispatch turn fail at the transport layer, not exercise \
             anything. Add at least one turn.",
            path.display()
        );
    }
    Ok(turns)
}

/// Always SSE: the runtime streams, and reads a plain JSON body as zero chunks, an empty `stop` reply.
/// Tool calls go out with no `index`: the runtime then routes them by `id` (#1197). Why: #1337.
fn to_sse_body(response: &Value) -> String {
    let message = response
        .pointer("/choices/0/message")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let finish_reason = response
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let id = response.get("id").and_then(Value::as_str).unwrap_or("darkmux-mock-model");
    let model = response
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("darkmux-mock-model");

    let mut delta = serde_json::Map::new();
    delta.insert("role".to_string(), json!("assistant"));
    if let Some(content) = message.get("content") {
        if !content.is_null() {
            delta.insert("content".to_string(), content.clone());
        }
    }
    if let Some(tool_calls) = message.get("tool_calls") {
        if !tool_calls.is_null() {
            delta.insert("tool_calls".to_string(), tool_calls.clone());
        }
    }

    let mut chunk = json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": 0,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": Value::Object(delta),
            "finish_reason": finish_reason,
        }],
    });
    if let Some(usage) = response.get("usage") {
        chunk["usage"] = usage.clone();
    }

    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

async fn register_turn(client: &MockServer, turn: &ScriptedTurn) {
    let body = to_sse_body(&turn.response);
    match &turn.trigger {
        Some(trigger) => {
            let trigger = trigger.clone();
            client
                .mock_async(move |when, then| {
                    when.method(Method::POST)
                        .path("/v1/chat/completions")
                        .body_contains(trigger);
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(body);
                })
                .await;
        }
        None => {
            client
                .mock_async(move |when, then| {
                    when.method(Method::POST).path("/v1/chat/completions");
                    then.status(200)
                        .header("content-type", "text/event-stream")
                        .body(body);
                })
                .await;
        }
    }
}

/// The server task needs a moment to bind.
async fn connect_with_retry(addr: &str) -> Result<MockServer> {
    let mut last_err: Option<String> = None;
    for _ in 0..40 {
        // `connect_async` panics on failure, so probe with a plain TCP connect first.
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            return Ok(MockServer::connect_async(addr).await);
        }
        last_err = Some(format!("no listener yet at {addr}"));
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!(
        "darkmux-mock-model: server never came up on {addr} within 2s ({})",
        last_err.unwrap_or_default()
    )
}

#[tokio::main(flavor = "multi_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let turns = load_turns(args.script.as_ref())?;
    let addr = format!("127.0.0.1:{}", args.port);

    // Bound to 127.0.0.1, LM Studio's own default, which a container's `host.docker.internal` reaches.
    let port = args.port;
    let verbose = args.verbose;
    let server_task = tokio::spawn(async move {
        start_standalone_server(
            port,
            false, // expose
            None,  // no YAML static-mock-dir — see module doc on why
            verbose,
            1000,
            std::future::pending::<()>(),
        )
        .await
    });

    let client = connect_with_retry(&addr).await?;
    for turn in &turns {
        register_turn(&client, turn).await;
    }

    // The harness waits for this exact prefix.
    println!("MOCK-MODEL-READY port={port} turns={}", turns.len());
    eprintln!(
        "darkmux-mock-model: listening on http://{addr} — chat-completions endpoint: http://{addr}/v1/chat/completions ({} scripted turn(s))",
        turns.len()
    );

    match server_task.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => bail!("darkmux-mock-model: server task failed: {e}"),
        Err(e) => bail!("darkmux-mock-model: server task panicked: {e}"),
    }
}
