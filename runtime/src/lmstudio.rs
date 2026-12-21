//! LMStudio chat-completions client.
//!
//! The OpenAI-compatible chat-completions endpoint LMStudio exposes is
//! what darkmux dispatches against — same shape as Anthropic / OpenAI
//! function calling, so this module also serves as the reference for
//! what the loop sees coming back.
//!
//! Phase 2 scope: just enough to send one request and parse one
//! response. No streaming, no retries, no token-budgeting yet — those
//! are Phase 6+ when measurements tell us they're needed.
//!
//! Endpoint: by default `http://host.docker.internal:1234/v1/chat/completions`
//! (which is how the container reaches the host's LMStudio on Docker
//! for Mac). Overridable via [`LmStudioClient::with_base_url`] for tests.

use anyhow::{anyhow, Context, Result};
use darkmux_trajectory::UsageCounts;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::time::Duration;

/// Default base URL the runtime container talks to. Configurable via
/// the `--base-url` CLI arg passed to `run`.
pub const DEFAULT_BASE_URL: &str = "http://host.docker.internal:1234/v1";

/// How long a chat-completion call may stay SILENT before the runtime
/// gives up on it — the gap between two reads, not the call's duration.
///
/// (#2836) This used to be `AgentBuilder::timeout`, which is ureq's
/// OVERALL request bound: its own doc says "including DNS resolution,
/// connection time, redirects, and reading the response body", and that it
/// "takes precedence over `.timeout_read()`". So 900 bounded how LONG a
/// turn could take, and a turn that was streaming healthily the whole time
/// died at 900s as `SSE read failed`.
///
/// Nothing hit it while something else kept calls short: the reasoning
/// check-in chops every call at 1,000 tokens today. That chopping is the
/// defect #2836 removes — and the lifted-checkpoint proof run contains a
/// productive 18,875-token call, roughly 940s at the ~20 tok/s measured on
/// this hardware. Fixing the check-in while leaving an overall bound here
/// would have traded one failure for another.
///
/// As an IDLE bound the same number means what the original comment
/// intended: a wedged endpoint is caught, a slow one is not punished. It
/// stays generous deliberately — prompt processing on a large context
/// delivers no bytes for minutes before the first token, and that silence
/// is legitimate. A tighter, dispatch-aware version of this bound (the
/// inactivity soft threshold, which produces an envelope instead of an
/// error) is Stage 1 of #2836.
pub const REQUEST_READ_TIMEOUT_SECS: u64 = 900;

/// Bound on establishing the TCP/TLS connection. ureq defaults this to 30s
/// and honors it independently of every other bound; set explicitly so the
/// value is readable here rather than inherited from a dependency's
/// default.
pub const CONNECT_TIMEOUT_SECS: u64 = 30;

/// One message in the conversation. Mirrors the OpenAI shape exactly so
/// LMStudio parses it without surprises.
///
/// `role` is one of `system`, `user`, `assistant`, `tool`. For tool
/// responses, set `role = "tool"` and `tool_call_id` to the id from the
/// assistant's tool_call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "MessageWire")]
pub struct Message {
    pub role: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    /// Present on `assistant` messages that called tools.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,

    /// Present on `tool` messages — references the tool_call.id this
    /// message is responding to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,

    /// Present on `tool` messages — the tool's name, mirrored for
    /// convenience. Some models care; others don't.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// (#376) Present on RESPONSE messages from thinking-mode models
    /// (qwen 3.x line, deepseek-r1, etc.) — LMStudio routes their
    /// `<think>...</think>` output to this field rather than
    /// `content`. When the model is asked for JSON-mode output via
    /// `response_format: json_schema`, thinking-mode models put the
    /// JSON HERE, leaving `content` empty.
    ///
    /// Skip-serialize so outgoing request messages never emit it
    /// (always None on the request side); deserialize-populated on
    /// the response side. Consumers (compaction.rs's call_and_parse)
    /// should fall back to this field when `content` is empty.
    ///
    /// (#3295) Deserialized as the first non-empty of `reasoning_content`
    /// and mlx_lm.server's `reasoning` (see [`MessageWire`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// (#3295) The response-side shape of a [`Message`]: the same fields plus
/// `reasoning`, the name mlx_lm.server gives an unstreamed reply's reasoning.
/// Folded into `reasoning_content` on the way in, the same first-non-empty
/// read as [`Delta::reasoning_text`], so no consumer reads two fields and a
/// server sending both never has its one text summed. Never serialized.
#[derive(Deserialize)]
struct MessageWire {
    role: String,
    content: Option<String>,
    tool_calls: Option<Vec<ToolCall>>,
    tool_call_id: Option<String>,
    name: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
}

impl From<MessageWire> for Message {
    fn from(w: MessageWire) -> Self {
        let reasoning_content = match (w.reasoning_content, w.reasoning) {
            (Some(rc), _) if !rc.is_empty() => Some(rc),
            (_, Some(r)) if !r.is_empty() => Some(r),
            (rc, _) => rc,
        };
        Self {
            role: w.role,
            content: w.content,
            tool_calls: w.tool_calls,
            tool_call_id: w.tool_call_id,
            name: w.name,
            reasoning_content,
        }
    }
}

impl Message {
    /// (#1221) An assistant turn meant to be CONTINUED, not read as complete.
    ///
    /// Distinguished from a normal assistant message only by intent, but the
    /// intent is load-bearing: the backend continues a TRAILING assistant
    /// message rather than starting a fresh turn (verified against LMStudio —
    /// `"1, 2, 3,"` came back `"4, 5, 6, 7, 8, 9, 10"`). So a prefill must be
    /// the LAST message; anything appended after it ends the turn and turns a
    /// continuation back into a restart.
    pub fn assistant_prefill(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    /// Construct an `assistant` role message. Currently only used by
    /// tests (real assistant messages come from chat-completion
    /// responses, where the role is set by the server). Kept on the
    /// public surface for symmetry with `system`/`user` and so tests
    /// can build realistic conversation shapes.
    #[cfg(test)]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }
    }

    pub fn tool_result(
        tool_call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: Some(tool_call_id.into()),
            name: Some(name.into()),
            reasoning_content: None,
        }
    }
}

/// A tool call the assistant wants the runtime to execute.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,

    #[serde(rename = "type")]
    pub kind: String, // always "function" today

    pub function: FunctionCall,

    /// Opaque vendor overflow that MUST round-trip back on the next request.
    /// Google's thinking models attach `extra_content.google.thought_signature`
    /// to each tool call and REJECT the follow-up turn (HTTP 400
    /// INVALID_ARGUMENT) if it's not echoed verbatim on the assistant message
    /// (observed live 2026-07-06, gemini-3.1-pro). Captured off the streaming
    /// delta, stored opaquely, re-serialized unchanged. `None` (LMStudio,
    /// Azure/OpenAI, any endpoint that doesn't use it) skips the field
    /// entirely, so nothing else sees it.
    // (#3112) Sorted as read: the standalone build's key order in every copy.
    #[serde(default, deserialize_with = "crate::key_order::sorted_option", skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,

    /// Arguments are JSON-encoded as a string per the OpenAI spec
    /// (not a nested object). The runtime parses this with
    /// `serde_json::from_str` before dispatching.
    pub arguments: String,
}

/// Tool definition included in the request so the model knows what's
/// available.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    #[serde(rename = "type")]
    pub kind: String, // always "function" today

    pub function: FunctionDef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value, // JSON Schema
}

/// One chat-completion request.
#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,

    /// `auto` (let the model decide), `none`, or an explicit choice.
    /// For Phase 2 we always use `auto`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,

    pub temperature: f32,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,

    /// OpenAI-compatible response-format constraint. Set to
    /// `Some(serde_json::json!({"type": "json_object"}))` for
    /// JSON-mode requests (#372 T2-B tier-2 structured-slot
    /// compactor). LMStudio + most other OpenAI-compatible servers
    /// enforce parseable JSON when this is set; reduces the
    /// "compactor returned prose-prefixed JSON" failure mode the
    /// runtime would otherwise have to handle defensively.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
}

/// (#2902 step 1b) `model` is read only as a string. Any other JSON value (an
/// object, a number) reads as `None` rather than failing the whole reply's
/// parse, as it did not before the field was read.
fn lenient_model_id<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = <serde_json::Value as Deserialize>::deserialize(d)?;
    Ok(v.as_str().map(str::to_string))
}

/// One chat-completion response.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatResponse {
    /// OpenAI-shape correlation id for the response. Parsed by serde
    /// for wire-shape parity; not read by the loop today (kept for
    /// future cross-tier diagnostics).
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub id: String,
    /// (#2902 step 1b) The model the server says produced this reply
    /// (OpenAI-compatible `model`). `None` when the server did not send one;
    /// never filled in from the request. Read through [`Self::served_model`].
    #[serde(default, deserialize_with = "lenient_model_id")]
    pub model: Option<String>,
    pub choices: Vec<Choice>,
    pub usage: Option<UsageCounts>,
}

impl ChatResponse {
    /// (#2902 step 1b) The served model, when the server named one. An
    /// empty string is not a model id and reads as `None`.
    pub fn served_model(&self) -> Option<&str> {
        self.model.as_deref().filter(|m| !m.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
    /// Multi-choice (`n > 1`) is permitted by the OpenAI spec but
    /// darkmux always requests `n = 1`; the field is parsed for
    /// wire-shape parity in case that ever changes.
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub index: u32,
    pub message: Message,

    /// `stop`, `tool_calls`, `length`, or backend-specific.
    pub finish_reason: String,
}

/// (#2902) The request shape an endpoint accepts, handed in by the host as
/// `--dialect` when the endpoint declares one that differs from the kind's
/// default. Mirrors `darkmux_types::Dialect` (this crate cannot depend on
/// darkmux-types; the spellings are the contract): here it decides only the
/// completion-cap field name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// `max_completion_tokens`.
    ChatCompletions,
    /// `max_tokens`.
    ChatCompletionsMaxTokens,
    /// (#3162) Anthropic's native Messages API, translated at this client's
    /// boundary (`crate::messages_dialect`) so prompt caching works.
    Messages,
}

impl Dialect {
    /// The host's spelling (`Dialect::as_str` in darkmux-types).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat-completions" => Some(Dialect::ChatCompletions),
            "chat-completions-max-tokens" => Some(Dialect::ChatCompletionsMaxTokens),
            "messages" => Some(Dialect::Messages),
            _ => None,
        }
    }
}

/// Blocking HTTP client for LMStudio's chat-completions endpoint.
///
/// Deliberately does NOT derive `Debug` — `auth_header` carries a live
/// secret when the "brain" is a remote endpoint (#1187), and a stray
/// `{:?}` on this struct must never be able to leak it.
pub struct LmStudioClient {
    base_url: String,
    agent: ureq::Agent,
    /// (#1187) Full chat-completions URL override, used when the brain is a
    /// remote OpenAI-compatible endpoint that needs a query string (Azure's
    /// `?api-version=`) that `base_url` + the unconditional `/chat/completions`
    /// suffix below can't express. When set, `chat`/`chat_streaming` POST to
    /// this URL verbatim; `base_url` is otherwise unused.
    chat_url_override: Option<String>,
    /// (#1187) An extra header attached to every request — `(name, value)`,
    /// e.g. `("api-key", "<secret>")` or `("Authorization", "Bearer <secret>")`.
    /// Populated only for a remote-brain dispatch, read once from stdin at
    /// startup (never a file or argv/env) — see `runtime/src/main.rs`'s
    /// `--auth-header-stdin`.
    auth_header: Option<(String, String)>,
    /// (#2902) The endpoint's declared dialect; `None` keeps the pre-#2902
    /// rule (rename the cap field iff `chat_url_override` is set).
    dialect: Option<Dialect>,
    /// (#3833) What the endpoint does with a trailing assistant message
    /// (`--assistant-prefill`): continue it (the default) or restart.
    assistant_prefill: crate::cut_turn::AssistantPrefill,
}

impl LmStudioClient {
    pub fn new() -> Self {
        Self::with_base_url(DEFAULT_BASE_URL)
    }

    pub fn with_base_url(base_url: impl Into<String>) -> Self {
        Self::with_base_url_and_read_timeout(
            base_url,
            Duration::from_secs(REQUEST_READ_TIMEOUT_SECS),
        )
    }

    /// Same client, with the transport bound supplied rather than taken from
    /// the constant — so a test can express the bound in milliseconds
    /// instead of waiting out the production value. Production goes through
    /// [`Self::with_base_url`]; both build the agent here, so a test
    /// exercises the real builder and not a parallel one.
    pub fn with_base_url_and_read_timeout(
        base_url: impl Into<String>,
        read_timeout: Duration,
    ) -> Self {
        // NOT `.timeout()` — that is the overall request bound and it
        // overrides this one. See `REQUEST_READ_TIMEOUT_SECS`.
        let agent = ureq::AgentBuilder::new()
            .timeout_read(read_timeout)
            .timeout_connect(Duration::from_secs(CONNECT_TIMEOUT_SECS))
            .build();
        Self {
            base_url: base_url.into(),
            agent,
            chat_url_override: None,
            auth_header: None,
            dialect: None,
            assistant_prefill: Default::default(),
        }
    }

    /// (#1187) Override the chat-completions URL entirely — the client POSTs
    /// here verbatim instead of `{base_url}/chat/completions`. Setting this
    /// is also what marks the client as talking to a remote brain, which
    /// gates the `max_tokens` → `max_completion_tokens` rename in
    /// [`Self::request_body`] (Azure's newer reasoning-family models reject
    /// `max_tokens` outright).
    pub fn with_chat_url(mut self, url: impl Into<String>) -> Self {
        self.chat_url_override = Some(url.into());
        self
    }

    /// (#3833) Declare what the endpoint does with a trailing assistant
    /// message (see [`crate::cut_turn`]).
    pub fn with_assistant_prefill(mut self, prefill: crate::cut_turn::AssistantPrefill) -> Self {
        self.assistant_prefill = prefill;
        self
    }

    /// (#3833) Whether a cut-off turn goes in a request as a note rather
    /// than as the assistant message it is in the conversation: the endpoint
    /// restarts a trailing assistant message, and the dialect is not
    /// `messages`, which carries a cut-off turn forward itself.
    pub fn carries_cut_turn_as_note(&self) -> bool {
        self.assistant_prefill == crate::cut_turn::AssistantPrefill::Restarts && !self.speaks_messages()
    }

    /// (#2902) Declare the endpoint's dialect (see [`Dialect`]).
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = Some(dialect);
        self
    }

    /// Whether requests carry `max_completion_tokens` instead of
    /// `max_tokens`: the declared dialect when there is one, else whether
    /// this is a `--chat-url` brain (#1187).
    pub(crate) fn renames_cap(&self) -> bool {
        match self.dialect {
            Some(Dialect::ChatCompletions) => true,
            Some(Dialect::ChatCompletionsMaxTokens) | Some(Dialect::Messages) => false,
            None => self.is_remote_brain(),
        }
    }

    /// (#1187) Attach an auth header to every request this client makes.
    pub fn with_auth_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.auth_header = Some((name.into(), value.into()));
        self
    }

    /// True when this client is configured for a remote (non-LMStudio) brain
    /// — i.e. a `--chat-url` override was set. Drives the `max_tokens` field
    /// rename in [`Self::request_body`].
    fn is_remote_brain(&self) -> bool {
        self.chat_url_override.is_some()
    }

    fn effective_chat_url(&self) -> String {
        self.chat_url_override
            .clone()
            .unwrap_or_else(|| format!("{}/chat/completions", self.base_url))
    }

    /// Build the wire JSON body for `req`, renaming `max_tokens` to
    /// `max_completion_tokens` when talking to a remote brain (#1187) —
    /// verified empirically against Azure OpenAI's gpt-5.1 deployment,
    /// which rejects `max_tokens` for reasoning-family models. LMStudio and
    /// most other OpenAI-compatible servers only ever see the unrenamed
    /// `max_tokens` field, since this only fires when `chat_url_override`
    /// is set.
    fn request_body(&self, req: &ChatRequest) -> Result<serde_json::Value> {
        if self.speaks_messages() {
            return crate::messages_dialect::request_body(req, false);
        }
        let mut body = serde_json::to_value(req)?;
        if let Some(obj) = body.as_object_mut() {
            chat_completions_wire(obj, self.renames_cap());
        }
        Ok(body)
    }

    /// (#3162) True when this client speaks the Messages dialect.
    fn speaks_messages(&self) -> bool {
        self.dialect == Some(Dialect::Messages)
    }

    /// The auth header, plus the API version header the Messages dialect
    /// requires on every request.
    fn apply_auth_header(&self, req: ureq::Request) -> ureq::Request {
        let req = if self.speaks_messages() {
            req.set("anthropic-version", crate::messages_dialect::ANTHROPIC_VERSION)
        } else {
            req
        };
        match &self.auth_header {
            Some((name, value)) => req.set(name, value),
            None => req,
        }
    }

    /// POST a chat-completion and parse the response. Returns an error
    /// if the HTTP call fails, the response isn't JSON, or the JSON
    /// doesn't fit the expected shape.
    pub fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = self.effective_chat_url();
        let body = self.request_body(req)?;

        let request = self.apply_auth_header(
            self.agent.post(&url).set("content-type", "application/json"),
        );
        // (#3112) The key order the standalone build sends, in every build.
        let resp = send_capturing_error(request.send_json(crate::key_order::sorted(body)), "chat")?;

        if self.speaks_messages() {
            let reply: serde_json::Value = resp.into_json().context("parsing the messages reply as JSON")?;
            return crate::messages_dialect::response(&reply);
        }
        resp.into_json::<ChatResponse>()
            .context("parsing LMStudio chat response as JSON")
    }

    /// Streaming variant of `chat`. Returns an iterator over SSE chunks;
    /// the caller drives accumulation via `ChunkAccumulator` and gets a
    /// final `ChatResponse` via `into_response()`. The wire request is
    /// the same shape as `chat`, with `stream: true` injected
    /// unconditionally. (#205)
    ///
    /// Test-only since #2889's review: production streams through
    /// [`Self::chat_streaming_ticking`], whose drop closes the connection.
    #[cfg(test)]
    pub fn chat_streaming(
        &self,
        req: &ChatRequest,
    ) -> Result<Chunks<BufReader<Box<dyn std::io::Read + Send + Sync>>>> {
        let resp = self.send_streaming(req)?;
        Ok(self.chunk_stream(BufReader::new(resp.into_reader())).chunks())
    }

    /// The one streaming POST both entry points share.
    fn send_streaming(&self, req: &ChatRequest) -> Result<ureq::Response> {
        let url = self.effective_chat_url();
        let body = if self.speaks_messages() {
            crate::messages_dialect::request_body(req, true)?
        } else {
            build_streaming_request_body(req, self.renames_cap())?
        };
        let request = self.apply_auth_header(
            self.agent
                .post(&url)
                .set("content-type", "application/json")
                .set("accept", "text/event-stream"),
        );
        // (#3112) The key order the standalone build sends, in every build.
        send_capturing_error(request.send_json(crate::key_order::sorted(body)), "streaming")
    }

    /// (#2889) The streaming call behind a [`TickingStream`], holding a
    /// second handle on the connection so that dropping the stream closes
    /// it at once (see [`TickingStream`]'s doc for why the reader thread
    /// cannot do that itself).
    pub fn chat_streaming_ticking(&self, req: &ChatRequest, tick: Duration) -> Result<TickingStream> {
        let resp = self.send_streaming(req)?;
        let closer = connection_handle(resp.local_addr(), resp.remote_addr());
        let inner = self.chunk_stream(BufReader::new(resp.into_reader()));
        Ok(TickingStream::spawn(inner, tick).with_closer(closer))
    }

    /// The chunk stream over a reply body, translating Messages events
    /// when this client speaks that dialect.
    fn chunk_stream<R: BufRead>(&self, reader: R) -> ChunkStream<R> {
        let stream = ChunkStream::new(reader);
        if self.speaks_messages() {
            stream.translating_messages()
        } else {
            stream
        }
    }
}

impl Default for LmStudioClient {
    fn default() -> Self {
        Self::new()
    }
}

/// Turn a `ureq::send_json` result into `Result<Response>` that PRESERVES the
/// error-response body. ureq errors on any non-2xx by default, and its
/// `Error::Status(code, resp)` carries the body — but the `Display` shows only
/// `"<url>: status code <n>"`, so a `.map_err(|e| ...{e})` swallows exactly the
/// JSON detail an endpoint puts in a 400/422 (which field it rejected). Google's
/// OpenAI-compat layer is verbose there; capturing it turned an opaque
/// "status code 400" into an actionable message (2026-07-06). `phase` labels
/// which call failed (chat vs streaming).
fn send_capturing_error(
    result: std::result::Result<ureq::Response, ureq::Error>,
    phase: &str,
) -> Result<ureq::Response> {
    match result {
        Ok(resp) => Ok(resp),
        Err(ureq::Error::Status(code, resp)) => {
            let body = resp.into_string().unwrap_or_default();
            Err(anyhow!(
                "endpoint returned HTTP {code} on {phase} request: {body}"
            ))
        }
        Err(e) => Err(anyhow!("{phase} request transport failure: {e}")),
    }
}

/// Build the SSE-streaming request body — start from the typed `ChatRequest`
/// shape, inject `stream: true`, and inject `stream_options.include_usage:
/// true` so LMStudio (and any OpenAI-compatible server) emits per-dispatch
/// `usage` in the final SSE chunk (#360). Extracted to a free function so
/// the body-building rule is unit-testable without an HTTP round-trip.
///
/// `remote` (#1187): when true (the client is talking to a remote brain, not
/// local LMStudio), renames `max_tokens` to `max_completion_tokens` —
/// mirrors [`LmStudioClient::request_body`]'s non-streaming rename, needed
/// because Azure OpenAI's reasoning-family models (e.g. gpt-5.1) reject
/// `max_tokens` outright. LMStudio and other OpenAI-compatible servers never
/// see this rename, since it only fires when `remote` is true.
pub(crate) fn build_streaming_request_body(req: &ChatRequest, remote: bool) -> Result<serde_json::Value> {
    let mut body = serde_json::to_value(req)?;
    let body_obj = body
        .as_object_mut()
        .ok_or_else(|| anyhow!("chat request did not serialize to a JSON object"))?;
    body_obj.insert("stream".to_string(), serde_json::Value::Bool(true));
    // (#360) OpenAI-compatible servers only emit `usage` on the final SSE
    // chunk when `stream_options.include_usage` is true. Without this,
    // LMStudio omits the usage field entirely — every `model.completed`
    // event ends up with `usage: null` and the runtime's per-turn /
    // dispatch-total token accumulators stay at 0, breaking compaction-
    // trigger telemetry + threshold analysis. Empirically surfaced via
    // Phase B dogfood (medium-coding × D, 2026-05-25).
    body_obj.insert(
        "stream_options".to_string(),
        serde_json::json!({"include_usage": true}),
    );
    chat_completions_wire(body_obj, remote);
    Ok(body)
}

/// The one wire-shaping step every chat-completions body goes through, the
/// streaming one and the other alike. It changes only what goes on the wire;
/// the conversation the loop holds is not rewritten. The model-facing text of
/// every message is kept (contract 6), with the two exceptions the `messages`
/// dialect documents too: the leading system texts are joined into one
/// message, and a malformed tool call's arguments are wrapped.
///
/// - The leading run of system messages is one system message
///   ([`one_leading_system_message`]).
/// - A later system message is a user message ([`late_system_notes_as_user`]).
/// - Adjacent user messages are one ([`adjacent_user_messages_as_one`]).
/// - Tool-call arguments are a JSON object ([`tool_call_arguments_as_objects`]).
/// - `tool_choice` is not sent without tools (#3829): vLLM and OpenAI are
///   documented to refuse it (not probed here; LM Studio tolerates it), and a
///   zero-tool dispatch (an empty `--allowed-tools`) is reachable.
/// - `remote` applies the `chat-completions` dialect's shape
///   ([`chat_completions_shape`]).
fn chat_completions_wire(body: &mut serde_json::Map<String, serde_json::Value>, remote: bool) {
    if let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) {
        one_leading_system_message(messages);
        late_system_notes_as_user(messages);
        adjacent_user_messages_as_one(messages);
        tool_call_arguments_as_objects(messages);
    }
    if !sends_tools(body) {
        body.remove("tool_choice");
    }
    if remote {
        chat_completions_shape(body);
    }
}

/// True when the body carries at least one tool definition.
fn sends_tools(body: &serde_json::Map<String, serde_json::Value>) -> bool {
    body.get("tools").and_then(|t| t.as_array()).is_some_and(|t| !t.is_empty())
}

fn is_system_message(m: &serde_json::Value) -> bool {
    m.get("role").and_then(|r| r.as_str()) == Some("system")
}

/// (#3828) The leading run of system messages goes out as ONE system message,
/// its texts joined by a blank line as the `messages` dialect joins them into
/// its top-level `system` (`messages_dialect::conversation`). Qwen3.5-family
/// templates (Qwen3.6, Qwen3.8) raise on a system message at any index but 0,
/// a second leading one included. A single leading message is left as it is.
fn one_leading_system_message(messages: &mut Vec<serde_json::Value>) {
    let leading = messages.iter().take_while(|m| is_system_message(m)).count();
    if leading < 2 {
        return;
    }
    let joined = messages[..leading]
        .iter()
        .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
        .collect::<Vec<_>>()
        .join("\n\n");
    messages[0]["content"] = serde_json::Value::String(joined);
    messages.drain(1..leading);
}

/// (#3826) A tool call whose `arguments` is not a JSON object goes out as the
/// `messages` dialect's `tool_input` makes it: empty is `{}`, anything else
/// that is not an object is `{"arguments": <the text>}`, still a JSON-encoded
/// string as the OpenAI shape has it. Servers that parse `arguments` before
/// applying the chat template refuse the whole request otherwise (Qwen3.8's
/// template raises "Can only get item pairs from a mapping", Qwen4's
/// "Unexpected argument types. Expected dict"; LM Studio answered HTTP 500 on
/// `arguments: ""`, #1959). The loop has already answered such a call with an
/// error result. An object is sent byte for byte.
fn tool_call_arguments_as_objects(messages: &mut [serde_json::Value]) {
    let calls = messages
        .iter_mut()
        .filter_map(|m| m.get_mut("tool_calls").and_then(|c| c.as_array_mut()))
        .flatten();
    for arguments in calls.filter_map(|c| c.pointer_mut("/function/arguments")) {
        if let Some(object) = arguments.as_str().and_then(arguments_as_object) {
            *arguments = serde_json::Value::String(object);
        }
    }
}

/// The object text for `arguments` that are not a JSON object; `None` when
/// they already are one.
fn arguments_as_object(arguments: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(_)) => None,
        _ => Some(crate::messages_dialect::tool_input(arguments).to_string()),
    }
}

/// A `system` message after the conversation began (the runtime's
/// `[darkmux-runtime]` notes: feedback, stall nudges) goes on the wire as a
/// `user` message with the same text, in place. Qwen3.5-family chat templates
/// (Qwen3.6, Qwen3.8) raise "System message must be at the beginning", so a
/// server that applies the template as written refuses the whole request
/// (Genie 0.4.0, 2026-12-20). The leading system message stays `system`, and
/// the conversation the loop holds keeps the note as a system message; only
/// the wire changes, as the `messages` dialect already does
/// (`messages_dialect::conversation`).
fn late_system_notes_as_user(messages: &mut [serde_json::Value]) {
    let leading = messages.iter().take_while(|m| is_system_message(m)).count();
    for m in messages.iter_mut().skip(leading).filter(|m| is_system_message(m)) {
        m["role"] = serde_json::Value::String("user".into());
    }
}

/// (#3833) A run of adjacent `user` messages goes on the wire as ONE, their
/// texts joined by a blank line, as the leading system messages are
/// ([`one_leading_system_message`]). Strict-alternation chat templates
/// (Gemma, older Mistral and Llama 2) raise on two user messages in a row,
/// and a runtime note (a `user` message on the wire since #3824) lands right
/// after the task or another note. Only messages whose content is text are
/// merged; the conversation the loop holds is not rewritten.
fn adjacent_user_messages_as_one(messages: &mut Vec<serde_json::Value>) {
    let mut i = 1;
    while i < messages.len() {
        let text_user = |m: &serde_json::Value| m.get("role").and_then(|r| r.as_str()) == Some("user") && m["content"].is_string();
        if text_user(&messages[i - 1]) && text_user(&messages[i]) {
            let next = messages.remove(i);
            let joined = format!("{}\n\n{}", messages[i - 1]["content"].as_str().unwrap_or_default(), next["content"].as_str().unwrap_or_default());
            messages[i - 1]["content"] = serde_json::Value::String(joined);
        } else {
            i += 1;
        }
    }
}

/// The `chat-completions` dialect's request shape (`Dialect::ChatCompletions`):
/// `max_completion_tokens` instead of `max_tokens`, and no `temperature`.
/// Hosted reasoning models refuse a sampling value (Claude 5.x answers 400
/// "`temperature` is deprecated for this model"), so this dialect leaves the
/// provider's default in place; the managed LM Studio dialect keeps both.
fn chat_completions_shape(body: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(mt) = body.remove("max_tokens") {
        body.insert("max_completion_tokens".to_string(), mt);
    }
    body.remove("temperature");
}

// ─── Streaming chat-completions (#205) ──────────────────────────────
//
// SSE delta types + accumulator. Mirrors the OpenAI streaming
// chat-completions wire shape that LMStudio also speaks. The
// non-streaming `chat()` path above is unchanged; streaming is opt-in
// via `chat_streaming()`, and the caller drives accumulation into a
// final `ChatResponse` that the rest of the loop treats identically.

/// One chunk in a streamed chat-completion response. SSE framing is
/// `data: <json>\n\n`; this is the parsed `<json>` payload.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatChunk {
    pub id: String,
    /// (#2902 step 1b) OpenAI-compatible servers name the serving model on
    /// every chunk; the accumulator keeps the first non-empty one.
    #[serde(default, deserialize_with = "lenient_model_id")]
    pub model: Option<String>,
    pub choices: Vec<ChoiceDelta>,
    /// Some servers (LMStudio included, when `stream_options.include_usage`
    /// is on) emit `usage` on the final chunk. Optional everywhere.
    #[serde(default)]
    pub usage: Option<UsageCounts>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChoiceDelta {
    /// Same multi-choice provision as `Choice.index` above — parsed
    /// for wire-shape parity; the accumulator always treats every
    /// `ChoiceDelta` as if it belongs to choice 0.
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub index: u32,
    #[serde(default)]
    pub delta: Delta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

/// The incremental content delivered in a single chunk's `delta`. All
/// fields are optional — different chunks carry different pieces.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Delta {
    /// Set on the FIRST chunk only (typically `"assistant"`). Parsed
    /// for wire-shape parity; the accumulator hardcodes the role on
    /// `into_response()`.
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    #[serde(default)]
    pub role: Option<String>,
    /// Incremental response text — append to the accumulator's buffer.
    #[serde(default)]
    pub content: Option<String>,
    /// Incremental tool-call fragments. Each entry carries `index` to
    /// route into the right accumulator slot; fragments for the same
    /// index arrive across multiple chunks.
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    /// Some thinking-mode models (Qwen 3 line, DeepSeek) deliver
    /// reasoning content in a separate `reasoning_content` field rather
    /// than inline `<think>` tags. Accumulator captures it; downstream
    /// can emit a `model.reasoning` trajectory event from it.
    #[serde(default)]
    pub reasoning_content: Option<String>,
    /// (#3210 review) The same reasoning text under the name `mlx_lm.server`
    /// (and some other OpenAI-compatible servers) streams it: `reasoning`.
    /// Read through [`Delta::reasoning_text`], never directly.
    #[serde(default)]
    pub reasoning: Option<String>,
}

impl Delta {
    /// This delta's reasoning text: `reasoning_content`, else `reasoning`,
    /// the first non-empty one. A server that sends both sends one text
    /// twice, so they are never summed (the host's direct path reads them
    /// the same way, `direct_stream.rs` `delta_text`).
    pub fn reasoning_text(&self) -> Option<&str> {
        fn text(f: &Option<String>) -> Option<&str> {
            f.as_deref().filter(|s| !s.is_empty())
        }
        text(&self.reasoning_content).or_else(|| text(&self.reasoning))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallDelta {
    /// Stable across all fragments of the same tool call. Use this to
    /// route fragments into the right accumulator slot. OPTIONAL:
    /// OpenAI-spec streams carry it, but Google's OpenAI-compat layer
    /// omits it entirely (each chunk delivers a complete tool call with
    /// an `id` — observed live 2026-07-06 on gemini-3.1-pro; the
    /// required field made every tool-calling turn from a Gemini
    /// endpoint fail at parse, killing agentic dispatches at turn 0).
    /// When absent, the accumulator routes by `id`, appending a new
    /// slot for an unseen id.
    #[serde(default)]
    pub index: Option<u32>,
    /// Set on the first fragment for this index; absent on continuation.
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub function: Option<FunctionCallDelta>,
    /// Vendor overflow (Google's `extra_content.google.thought_signature`).
    /// Carried on the first fragment of a call; the accumulator copies it to
    /// the slot so it round-trips. See [`ToolCall::extra_content`].
    // (#3112) Sorted as read, like `ToolCall::extra_content`.
    #[serde(default, deserialize_with = "crate::key_order::sorted_option")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FunctionCallDelta {
    #[serde(default)]
    pub name: Option<String>,
    /// Arguments arrive in fragments — append to the slot's buffer.
    #[serde(default)]
    pub arguments: Option<String>,
}

/// Reconstructs a single `ChatResponse` from a sequence of `ChatChunk`s.
/// Handles delta text accumulation, tool-call fragment assembly
/// (indexed), and optional usage on the final chunk.
pub struct ChunkAccumulator {
    id: String,
    content: String,
    /// One slot per tool_call index seen. Built incrementally as
    /// fragments arrive. Converted to `ToolCall` on `into_response()`.
    tool_call_slots: Vec<ToolCall>,
    finish_reason: Option<String>,
    usage: Option<UsageCounts>,
    /// Reasoning content arrived via the separate-field stream. Empty
    /// when the model uses inline `<think>` tags (those land in the
    /// regular `content` stream and get extracted post-turn in
    /// loop_runner::extract_think_blocks).
    reasoning_content: String,
    /// Number of chunks ingested. Drives `model.partial.partial_index`
    /// (1-based) in the trajectory.
    partial_count: u32,
    /// (#2902 step 1b) The first non-empty `model` any chunk carried.
    model: Option<String>,
}

impl ChunkAccumulator {
    pub fn new() -> Self {
        Self {
            id: String::new(),
            content: String::new(),
            tool_call_slots: Vec::new(),
            finish_reason: None,
            usage: None,
            reasoning_content: String::new(),
            partial_count: 0,
            model: None,
        }
    }

    /// Ingest one chunk. Returns the 1-based partial index assigned to
    /// this chunk (suitable for trajectory `model.partial` events).
    pub fn ingest(&mut self, chunk: &ChatChunk) -> u32 {
        if self.id.is_empty() && !chunk.id.is_empty() {
            self.id = chunk.id.clone();
        }
        if self.model.is_none() {
            if let Some(m) = chunk.model.as_deref().filter(|m| !m.is_empty()) {
                self.model = Some(m.to_string());
            }
        }
        for choice in &chunk.choices {
            if let Some(content) = &choice.delta.content {
                self.content.push_str(content);
            }
            if let Some(reasoning) = choice.delta.reasoning_text() {
                self.reasoning_content.push_str(reasoning);
            }
            if let Some(tcs) = &choice.delta.tool_calls {
                for td in tcs {
                    // Slot routing: explicit `index` when the stream carries
                    // it (OpenAI spec); else by `id` (Google's compat layer
                    // omits index — an unseen id appends a new slot); else a
                    // bare continuation fragment goes to the last open slot.
                    let slot_idx = match td.index {
                        Some(i) => i as usize,
                        None => match &td.id {
                            Some(id) => self
                                .tool_call_slots
                                .iter()
                                .position(|s| &s.id == id)
                                .unwrap_or(self.tool_call_slots.len()),
                            None => self.tool_call_slots.len().saturating_sub(1),
                        },
                    };
                    while self.tool_call_slots.len() <= slot_idx {
                        self.tool_call_slots.push(ToolCall {
                            id: String::new(),
                            kind: "function".to_string(),
                            function: FunctionCall {
                                name: String::new(),
                                arguments: String::new(),
                            },
                            extra_content: None,
                        });
                    }
                    let slot = &mut self.tool_call_slots[slot_idx];
                    if let Some(id) = &td.id {
                        slot.id = id.clone();
                    }
                    if let Some(k) = &td.kind {
                        slot.kind = k.clone();
                    }
                    // Opaque vendor signature (Google thought_signature) — set
                    // once, from whichever fragment carries it; never clobber a
                    // captured value with a later `None`.
                    if td.extra_content.is_some() {
                        slot.extra_content = td.extra_content.clone();
                    }
                    if let Some(f) = &td.function {
                        if let Some(n) = &f.name {
                            slot.function.name.push_str(n);
                        }
                        if let Some(a) = &f.arguments {
                            slot.function.arguments.push_str(a);
                        }
                    }
                }
            }
            if let Some(fr) = &choice.finish_reason {
                self.finish_reason = Some(fr.clone());
            }
        }
        if let Some(u) = &chunk.usage {
            self.usage = Some(u.clone());
        }
        self.partial_count = self.partial_count.saturating_add(1);
        self.partial_count
    }

    /// Cumulative chars in the accumulated content buffer. Cheap byte
    /// length, NOT a char-iter count — partial events fire often and
    /// we'd rather not pay UTF-8 iteration cost per chunk for a stat.
    /// (#3839) The content streamed so far, for a call that ends without a
    /// response (`into_response` is never reached).
    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn content_bytes(&self) -> usize {
        self.content.len()
    }

    /// (#2877) Cumulative bytes in the accumulated separate-field
    /// `reasoning_content` buffer — the counterpart to [`Self::content_bytes`]
    /// that `content_bytes` deliberately excludes. Some models stream a
    /// separate `reasoning_content` field while "thinking"; `content` stays
    /// empty until they start the answer, so a generation-rate stat derived
    /// from `content_bytes` alone reads as 0 for the whole reasoning phase.
    /// Same cheap byte-length rationale as `content_bytes`: called once per
    /// SSE chunk, so no UTF-8 char-iteration cost per partial.
    pub fn reasoning_bytes(&self) -> usize {
        self.reasoning_content.len()
    }

    /// (#2877) Cumulative bytes of streamed tool-call names and arguments.
    /// A coder's generation is mostly tool-call arguments (a file's
    /// contents), which neither `content_bytes` nor `reasoning_bytes` sees;
    /// without this the rate scope reads ~0 while the model writes code.
    pub fn tool_call_bytes(&self) -> usize {
        self.tool_call_slots
            .iter()
            .map(|t| t.function.name.len() + t.function.arguments.len())
            .sum()
    }

    /// (#2877) Everything the model has emitted this turn: answer content,
    /// separate-field reasoning, and tool-call names and arguments. What the
    /// heartbeat's `generated_chars` carries and the rate scope divides.
    pub fn generated_bytes(&self) -> usize {
        self.content_bytes() + self.reasoning_bytes() + self.tool_call_bytes()
    }

    /// Number of chunks ingested so far.
    pub fn partial_count(&self) -> u32 {
        self.partial_count
    }

    /// True when any tool_call fragments have been accumulated.
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_call_slots.is_empty()
    }

    /// (#2889) The name of the tool call the model is writing right now: the
    /// latest slot whose name has arrived. LM Studio sends the name at once
    /// and the arguments only when they are complete, so a named slot is the
    /// only evidence the model has moved from thinking to writing a call.
    /// `None` until a name arrives.
    ///
    /// (#2889 review) And `None` again once that call's arguments are
    /// complete — a whole JSON value. A silence after that (a late finish
    /// chunk, or a pause before a second call is named) is not the model
    /// writing this call. Arguments that stream in pieces do not parse until
    /// the last piece lands, so a pause mid-arguments still reads as writing.
    pub fn writing_tool_name(&self) -> Option<&str> {
        let slot = self.tool_call_slots.iter().rev().find(|s| !s.function.name.is_empty())?;
        let args = slot.function.arguments.trim();
        if serde_json::from_str::<serde::de::IgnoredAny>(args).is_ok() {
            return None;
        }
        Some(slot.function.name.as_str())
    }

    /// Convert into the equivalent non-streaming `ChatResponse` so the
    /// rest of the agent loop treats the result identically. Synthesizes
    /// one `Choice` with index 0 (the only one we ever generate via
    /// non-streaming today). If `finish_reason` was never set, defaults
    /// to "stop" — this happens with malformed streams; the caller's
    /// terminal-state handling will treat it as a normal completion.
    /// (#905) This is a deliberate choice over flagging an abnormal
    /// termination: LMStudio reliably emits `finish_reason` on the final
    /// SSE chunk, so a never-set value means a dead/truncated connection
    /// where the partial `content` accumulated so far is the best result
    /// available — surfacing it as a clean stop beats a synthetic error
    /// arm that the loop has no extra recovery for.
    pub fn into_response(self) -> ChatResponse {
        let assistant_message = Message {
            role: "assistant".to_string(),
            content: if self.content.is_empty() {
                None
            } else {
                Some(self.content)
            },
            tool_calls: if self.tool_call_slots.is_empty() {
                None
            } else {
                Some(self.tool_call_slots)
            },
            tool_call_id: None,
            name: None,
            reasoning_content: if self.reasoning_content.is_empty() {
                None
            } else {
                Some(self.reasoning_content)
            },
        };
        ChatResponse {
            id: self.id,
            model: self.model,
            choices: vec![Choice {
                index: 0,
                message: assistant_message,
                finish_reason: self.finish_reason.unwrap_or_else(|| "stop".to_string()),
            }],
            usage: self.usage,
        }
    }

    /// Drain any reasoning content accumulated via the `reasoning_content`
    /// separate-field stream (NOT inline `<think>` tags — those land in
    /// `content` and are extracted post-turn). Caller emits a
    /// `model.reasoning` trajectory event from this. Returns `None` when
    /// the model didn't use the separate-field pattern.
    pub fn take_reasoning_content(&mut self) -> Option<String> {
        if self.reasoning_content.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.reasoning_content))
        }
    }
}

impl Default for ChunkAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

/// Maximum bytes `ChunkStream` will accumulate in a single SSE line.
/// A compromised LMStudio or MITM could send a `data: ` line with no
/// terminating newline; without a cap, `read_line` would grow RAM until
/// the runtime container is OOM-killed. Realistic chunks are a few KB;
/// 1 MiB is several orders above realistic and bounds the memory ceiling.
/// Hit on a real stream → the iterator emits one `Err` and terminates.
/// (#231 / S4)
pub const MAX_SSE_LINE_BYTES: usize = 1 << 20;

/// Read one `\n`-terminated line via `BufRead` with a hard byte cap.
/// Returns the number of bytes consumed (including the newline if found,
/// or the remaining bytes at EOF). Returns `Err(InvalidData)` if the cap
/// is exceeded before a newline or EOF is reached. Memory growth is
/// bounded by `max_bytes + BufReader::DEFAULT_BUF_SIZE` since each
/// `fill_buf()` round is checked before its bytes are appended to `out`.
///
/// Tested separately so the cap semantics are auditable independent of
/// the `ChunkStream` iterator that uses it.
/// `out` is now `&mut Vec<u8>` (was `&mut String`): partial reads
/// of multi-byte UTF-8 sequences cannot be decoded losslessly, so
/// the caller must decode the full line buffer once after this
/// function returns. Pre-fix, the per-fill_buf `from_utf8_lossy` on
/// partial bytes silently replaced split codepoints with U+FFFD,
/// corrupting any SSE chunk that crossed an 8 KiB BufReader
/// boundary mid-emoji or mid-CJK char (#329).
fn read_line_capped<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total: usize = 0;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total); // EOF
        }
        match buf.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                let take = pos + 1;
                if total + take > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("SSE line exceeded {max_bytes}-byte cap"),
                    ));
                }
                out.extend_from_slice(&buf[..take]);
                let n = take;
                reader.consume(n);
                total += n;
                return Ok(total);
            }
            None => {
                if total + buf.len() > max_bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("SSE line exceeded {max_bytes}-byte cap (no terminator)"),
                    ));
                }
                let n = buf.len();
                out.extend_from_slice(buf);
                reader.consume(n);
                total += n;
            }
        }
    }
}

/// Iterator over SSE-encoded `ChatChunk`s from a streamed
/// chat-completions response, as [`StreamItem`]s ([`ChunkStream::chunks`]
/// for the chunks alone).
///
/// Parses the `data: <json>\n\n` framing line by line. Empty lines (SSE
/// event separators) and comment lines (starting with `:`) are skipped,
/// except (#3210) a comment that reports prefill progress, which is an item.
/// Other SSE fields (`event:`, `id:`, `retry:`) are also skipped — the
/// chat-completions stream only uses `data:`. Terminates on `data: [DONE]`
/// or EOF.
///
/// Returns `Some(Err(...))` at most once for a parse error or read error,
/// then `None` — the caller can't usefully retry mid-stream.
///
/// Generic over `R: BufRead` so tests can construct from a `&[u8]`;
/// production wraps the `ureq` response body in `BufReader`. Per-line
/// byte cap (`MAX_SSE_LINE_BYTES`) bounds OOM from a pathological no-
/// newline stream. (#231 / S4)
/// (#2836 stage 2) The stream went quiet for longer than the read timeout.
///
/// A TYPED marker, downcast at the call site, rather than a string match on
/// the message. Discriminating a failure mode by `contains("timed out")`
/// is the silent-wrong-key shape: it compiles, it passes, and it stops
/// working the day a dependency rewords an error — with no warning, because
/// a failed match reads exactly like "not a timeout".
#[derive(Debug)]
pub struct StreamWentSilent;

impl std::fmt::Display for StreamWentSilent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the endpoint stopped sending for longer than the read timeout \
             ({REQUEST_READ_TIMEOUT_SECS}s)"
        )
    }
}

impl std::error::Error for StreamWentSilent {}

/// (#3210) One item of a reply stream: a chunk, or the engine's report of
/// how much of this request's uncached prompt it has processed (recognized by its shape,
/// [`darkmux_trajectory::PromptProgressSample`]).
#[derive(Debug)]
pub enum StreamItem {
    Chunk(ChatChunk),
    PromptProgress(darkmux_trajectory::PromptProgressSample),
}

pub struct ChunkStream<R: BufRead> {
    reader: R,
    done: bool,
    /// (#3162) Set for the Messages dialect: each `data:` payload is a
    /// Messages event, translated into a chunk (or skipped, or the end).
    messages: Option<crate::messages_dialect::StreamTranslator>,
}

impl<R: BufRead> ChunkStream<R> {
    pub fn new(reader: R) -> Self {
        Self { reader, done: false, messages: None }
    }

    /// (#3162) Read the stream as Messages events.
    pub fn translating_messages(mut self) -> Self {
        self.messages = Some(Default::default());
        self
    }

    /// (#3210) The chunks alone, for a reader that has no use for the
    /// prefill progress the engine reports between them. Test-only, like
    /// `chat_streaming`: production reads every item.
    #[cfg(test)]
    pub fn chunks(self) -> Chunks<R> {
        Chunks(self)
    }

    /// One `data:` payload as the next item, or `None` to keep reading.
    fn payload(&mut self, data: &str) -> Option<Result<ChatChunk>> {
        use crate::messages_dialect::Translated;
        let Some(t) = self.messages.as_mut() else {
            return Some(serde_json::from_str::<ChatChunk>(data).map_err(|e| {
                self.done = true;
                error_event(data)
                    .unwrap_or_else(|| anyhow!("SSE chunk parse failed: {e} — payload: {data}"))
            }));
        };
        let translated = serde_json::from_str::<serde_json::Value>(data)
            .map_err(|e| anyhow!("SSE event parse failed: {e} — payload: {data}"))
            .and_then(|event| t.translate(&event));
        match translated {
            Ok(Translated::Chunk(c)) => Some(Ok(c)),
            Ok(Translated::Skip) => None,
            Ok(Translated::Done) => {
                self.done = true;
                None
            }
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

/// (#3299) A `data:` payload that is the engine's error rather than a chunk
/// (`{"error":{"message":...}}`, LM Studio's refusal of a prompt over the
/// context window), as the error it reports: worded like its Messages twin,
/// an `error` event (`messages_dialect.rs`), and leading with the engine's own
/// message. `None` when the payload carries no `error`. Read only after a
/// payload failed to parse as a chunk, so no chunk pays for it.
fn error_event(data: &str) -> Option<anyhow::Error> {
    let event = serde_json::from_str::<serde_json::Value>(data).ok()?;
    let err = event.get("error")?;
    let message = err.get("message").unwrap_or(err);
    let Some(text) = message.as_str() else {
        // (#3112) A parsed object in the message: the standalone build's key order.
        let message = crate::key_order::sorted(message.clone());
        return Some(anyhow!("endpoint sent an error event mid-stream: {message}"));
    };
    let refusal = EndpointRefusedToolCall { message: text.to_string() };
    if names_a_refused_tool_call(text) {
        return Some(anyhow!(refusal));
    }
    Some(anyhow!("{refusal}"))
}

/// (#3839) The endpoint ended the stream because the MODEL's tool call was
/// malformed or named a tool the request did not offer, rather than returning
/// the call. Genie 0.4.0 parses tool calls server-side and does this; LM
/// Studio returns the same output as a tool call, which the loop answers with
/// an error result. A typed marker, downcast by the turn loop (as
/// [`StreamWentSilent`] is), so the loop can end the turn instead of the
/// dispatch. Reads exactly as any other error event does.
#[derive(Debug)]
pub struct EndpointRefusedToolCall {
    /// The server's own message, verbatim.
    pub message: String,
}

impl std::fmt::Display for EndpointRefusedToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "endpoint sent an error event mid-stream: {}", self.message)
    }
}

impl std::error::Error for EndpointRefusedToolCall {}

/// Genie's lead for a call it could not parse ("...: parameter 'offset'
/// appears more than once"). The detail after the colon varies by defect.
const MALFORMED_CALL_LEAD: &str = "The model produced a malformed tool call: ";
/// Genie's lead and tail for a call naming a tool the request did not offer
/// ("The model called 'read_file' which is not among the offered tools").
const UNOFFERED_CALL_LEAD: &str = "The model called '";
const UNOFFERED_CALL_TAIL: &str = "' which is not among the offered tools";

/// (#3839) Whether an error event's message says the model's tool call was
/// refused. Deliberately narrow, matched on the server's two templates and
/// nothing looser: both open "The model ", but so could a message about the
/// model itself ("The model is not loaded"), which must stay fatal. A
/// malformed call needs a non-empty detail after the colon; an unoffered call
/// needs a non-empty quoted name with no quote inside it. Case-sensitive and
/// anchored at the start, so a message that only quotes one of these is not
/// one.
pub(crate) fn names_a_refused_tool_call(message: &str) -> bool {
    if let Some(detail) = message.strip_prefix(MALFORMED_CALL_LEAD) {
        return !detail.trim().is_empty();
    }
    unoffered_tool_name(message).is_some()
}

/// (#3839) The tool name a refusal of an unoffered call quotes, by the
/// template [`names_a_refused_tool_call`] matches: non-empty, no quote inside.
/// `None` for any other message, a malformed-call refusal included.
pub(crate) fn unoffered_tool_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix(UNOFFERED_CALL_LEAD)?;
    let (name, _) = rest.split_once(UNOFFERED_CALL_TAIL)?;
    (!name.is_empty() && !name.contains('\'')).then_some(name)
}

/// (#3210) A [`ChunkStream`]'s chunks alone ([`ChunkStream::chunks`]).
#[cfg(test)]
pub struct Chunks<R: BufRead>(ChunkStream<R>);

#[cfg(test)]
impl<R: BufRead> Iterator for Chunks<R> {
    type Item = Result<ChatChunk>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            return match self.0.next()? {
                Ok(StreamItem::Chunk(c)) => Some(Ok(c)),
                Ok(StreamItem::PromptProgress(_)) => continue,
                Err(e) => Some(Err(e)),
            };
        }
    }
}

/// A failed read, as the reader's caller sees it.
///
/// An idle socket is a DIFFERENT condition from a broken one: the endpoint is
/// still there and simply is not producing. The caller can end the turn
/// cleanly and keep everything banked, where a transport failure cannot be
/// recovered from. Surfaced as a typed marker so the caller asks
/// `downcast_ref` instead of matching on prose.
fn read_failure(e: std::io::Error) -> anyhow::Error {
    if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) {
        return anyhow!(StreamWentSilent);
    }
    anyhow!("SSE read failed: {e}")
}

impl<R: BufRead> Iterator for ChunkStream<R> {
    type Item = Result<StreamItem>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        // Bytes buffer per #329: decode-per-line, not per-fill_buf.
        let mut line_bytes: Vec<u8> = Vec::new();
        loop {
            line_bytes.clear();
            match read_line_capped(&mut self.reader, &mut line_bytes, MAX_SSE_LINE_BYTES) {
                Ok(0) => {
                    self.done = true;
                    return None;
                }
                Ok(_) => {
                    // Decode the COMPLETE line once. from_utf8_lossy is
                    // still defense-in-depth for genuinely malformed
                    // payloads, but it's never run on a partial read.
                    let line = String::from_utf8_lossy(&line_bytes);
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    // (#3210) A comment line may be the engine's prefill
                    // progress (`mlx_lm.server`'s `: keepalive 512/2516`);
                    // any other comment, like an event separator, is skipped.
                    if let Some(p) = darkmux_trajectory::PromptProgressSample::of_sse_line(trimmed) {
                        return Some(Ok(StreamItem::PromptProgress(p)));
                    }
                    if trimmed.is_empty() || trimmed.starts_with(':') {
                        continue; // event separator or comment / keepalive
                    }
                    if let Some(data) = trimmed.strip_prefix("data: ") {
                        if data == "[DONE]" {
                            self.done = true;
                            return None;
                        }
                        let data = data.to_string();
                        if let Some(item) = self.payload(&data) {
                            return Some(item.map(StreamItem::Chunk));
                        }
                        if self.done {
                            return None;
                        }
                    }
                    // Other SSE fields (event:, id:, retry:) are ignored.
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(read_failure(e)));
                }
            }
        }
    }
}

/// (#2889) One item from a [`TickingStream`]: a chunk, or the news that
/// none arrived within one tick.
pub enum StreamEvent {
    Chunk(ChatChunk),
    /// (#3210) The engine reported how much of this request's uncached
    /// prompt it has processed.
    PromptProgress(darkmux_trajectory::PromptProgressSample),
    Idle,
}

/// (#2889) Wraps a chunk iterator so the caller wakes on a cadence even
/// while the endpoint sends nothing.
///
/// LM Studio names a tool call immediately and then generates its arguments
/// without sending a byte (measured: 7s of silence before 3,455 argument
/// chars arrived in one chunk). A caller blocked on the next chunk cannot
/// write anything during that silence, so the operator sees a stall where
/// the model is working. The read happens on its own thread and hands chunks
/// over a channel; the caller waits at most one `tick` for each and gets
/// [`StreamEvent::Idle`] when none came.
///
/// Every transport bound is unchanged: the socket's read timeout still fires
/// on the reader thread and arrives here as the same `StreamWentSilent`
/// error, so an idle tick never extends how long a wedged endpoint is
/// waited on.
///
/// Dropping this early (the gate cutting a stream) must close the
/// connection at once, so the endpoint stops generating for nobody. The
/// reader thread owns the response body and is usually blocked in a read,
/// which only returns when bytes arrive or the socket's read timeout
/// (`REQUEST_READ_TIMEOUT_SECS`, minutes) fires; dropping the receiver alone
/// left the socket open that long (#2889 review). So the stream also holds
/// a duplicate handle on the same socket ([`connection_handle`]) and shuts
/// it down on drop: the blocked read returns at once, the thread's next
/// send fails, and it exits, closing its end.
///
/// A short read timeout plus a retry loop on the reader thread was weighed
/// and rejected: ureq 2's chunked decoder does not survive a timeout inside
/// a chunk's framing (a partly read size line, or the CRLF after the data,
/// is lost and the next read fails as a decode error), so a healthy stream
/// could be broken by the very mechanism meant to end a dead one.
pub struct TickingStream {
    rx: std::sync::mpsc::Receiver<Result<StreamItem>>,
    tick: Duration,
    done: bool,
    reader: Option<std::thread::JoinHandle<()>>,
    closer: Option<std::net::TcpStream>,
    /// The reader finished its iterator: the body was read to its end and
    /// ureq may have pooled the connection, so the drop must leave it be.
    clean_end: bool,
}

impl TickingStream {
    pub fn spawn<I>(inner: I, tick: Duration) -> Self
    where
        I: Iterator<Item = Result<StreamItem>> + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for item in inner {
                if tx.send(item).is_err() {
                    break;
                }
            }
        });
        Self { rx, tick, done: false, reader: Some(reader), closer: None, clean_end: false }
    }

    /// Hold `closer`, a second handle on the stream's socket, and shut the
    /// socket down when this stream is dropped. `None` (the socket could not
    /// be found) keeps the old behavior: the connection closes when the
    /// reader thread's blocked read next returns.
    pub fn with_closer(mut self, closer: Option<std::net::TcpStream>) -> Self {
        self.closer = closer;
        self
    }
}

impl Drop for TickingStream {
    fn drop(&mut self) {
        if let Some(sock) = self.closer.take().filter(|_| !self.clean_end) {
            // Shutdown acts on the socket, not this descriptor, so it also
            // wakes the reader thread's blocked read on its own descriptor.
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
        // Never join here: without a closer the reader may still be blocked
        // for the whole read timeout.
    }
}

/// (#2889 review) A second, owned handle on the connection whose ends are
/// `local` and `remote` — ureq exposes both addresses on the response but
/// not the socket itself. The pair is the TCP connection's identity, so a
/// descriptor matching both is this connection and nothing else (a pooled
/// idle connection to the same endpoint has a different local port).
///
/// Found by walking this process's open descriptors: each one is queried
/// for its addresses WITHOUT being taken over (`ManuallyDrop`, never
/// closed), and only the match is duplicated. Returns `None` off Unix or
/// when no descriptor matches.
#[cfg(unix)]
fn connection_handle(local: std::net::SocketAddr, remote: std::net::SocketAddr) -> Option<std::net::TcpStream> {
    use std::os::fd::{FromRawFd, RawFd};
    let dir = std::fs::read_dir("/dev/fd").or_else(|_| std::fs::read_dir("/proc/self/fd")).ok()?;
    for entry in dir.flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<RawFd>().ok()) else {
            continue;
        };
        // SAFETY: the descriptor is only queried (getsockname/getpeername,
        // which fail harmlessly on a non-socket or an already-closed fd) and
        // `ManuallyDrop` guarantees it is never closed through this handle.
        let probe = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_fd(fd) });
        if probe.local_addr().ok() == Some(local) && probe.peer_addr().ok() == Some(remote) {
            return probe.try_clone().ok();
        }
    }
    None
}

#[cfg(not(unix))]
fn connection_handle(_local: std::net::SocketAddr, _remote: std::net::SocketAddr) -> Option<std::net::TcpStream> {
    None
}

impl Iterator for TickingStream {
    type Item = Result<StreamEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        match self.rx.recv_timeout(self.tick) {
            Ok(Ok(StreamItem::Chunk(chunk))) => Some(Ok(StreamEvent::Chunk(chunk))),
            Ok(Ok(StreamItem::PromptProgress(p))) => Some(Ok(StreamEvent::PromptProgress(p))),
            Ok(Err(e)) => Some(Err(e)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(Ok(StreamEvent::Idle)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.done = true;
                // (#2889 review) The sender is gone. A reader that finished
                // its iterator ended the stream cleanly; one that panicked
                // did not, and must not read as a complete response.
                match self.reader.take().map(|h| h.join()) {
                    Some(Err(_)) => Some(Err(anyhow!("SSE reader thread panicked mid-stream"))),
                    _ => {
                        self.clean_end = true;
                        None
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── usage: the shared provider parse (#1444) ──────

    /// The reply's `usage` goes through `darkmux_trajectory::UsageCounts`'
    /// one parse, so a block the provider sent short (no `total_tokens`)
    /// still reads, and never sinks the reply it arrived in.
    #[test]
    fn a_reply_whose_usage_omits_a_count_still_parses() {
        let resp: ChatResponse = serde_json::from_str(
            r#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":9,"completion_tokens":2}}"#,
        )
        .expect("a short usage block does not fail the reply");
        let usage = resp.usage.expect("the block is kept");
        assert_eq!((usage.prompt, usage.completion, usage.total), (Some(9), Some(2), None));
    }

    // ─── build_streaming_request_body (#360) ──────────────────

    /// (#360) The streaming request body MUST include
    /// `stream_options.include_usage: true` — without it, LMStudio
    /// (and any OpenAI-compatible server) omits `usage` from the
    /// final SSE chunk, leaving the runtime with zero token counts.
    #[test]
    fn streaming_request_body_includes_include_usage_flag() {
        let req = ChatRequest {
            model: "test-model".to_string(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            tool_choice: None,
            temperature: 0.2,
            max_tokens: None,
            response_format: None,
        };
        let body = build_streaming_request_body(&req, false).expect("body builds");
        let obj = body.as_object().expect("object shape");
        assert_eq!(
            obj.get("stream"),
            Some(&serde_json::Value::Bool(true)),
            "stream flag must be true for SSE endpoint"
        );
        let opts = obj.get("stream_options").expect("stream_options present");
        assert_eq!(
            opts.get("include_usage"),
            Some(&serde_json::Value::Bool(true)),
            "include_usage must be true to receive per-dispatch usage on the final chunk"
        );
        // Sanity: typed fields from the original ChatRequest survived
        // the body massaging — body construction doesn't drop messages
        // or model.
        assert_eq!(obj.get("model").and_then(|v| v.as_str()), Some("test-model"));
        assert!(obj.get("messages").and_then(|v| v.as_array()).is_some());
    }

    /// A conversation with the runtime's `[darkmux-runtime]` note after it
    /// began: system prompt, task, a tool call and its result, then the note.
    fn conversation_with_a_late_system_note() -> ChatRequest {
        let mut call = Message::assistant_prefill("");
        call.content = None;
        call.tool_calls = Some(vec![ToolCall {
            id: "call_1".into(),
            kind: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: "{\"command\":\"ls\"}".into() },
            extra_content: None,
        }]);
        ChatRequest {
            model: "mlx-community/Qwen3.8-27B-4bit".to_string(),
            messages: vec![
                Message::system("You are a coding agent."),
                Message::system("Project notes."),
                Message::user("Fix the bug."),
                call,
                Message::tool_result("call_1", "bash", "src\ntest"),
                Message::system("[darkmux-runtime] You called `edit` with the same arguments 3 times."),
            ],
            tools: vec![],
            tool_choice: None,
            temperature: 0.2,
            max_tokens: None,
            response_format: None,
        }
    }

    /// Roles and texts of a built body's `messages`.
    fn roles_and_texts(body: &serde_json::Value) -> Vec<(String, Option<String>)> {
        body["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .map(|m| (m["role"].as_str().unwrap_or_default().to_string(), m["content"].as_str().map(str::to_string)))
            .collect()
    }

    /// Every chat-completions body `req` can go out as: streaming and not,
    /// local and remote.
    fn every_chat_completions_body(req: &ChatRequest) -> Vec<(&'static str, serde_json::Value)> {
        let remote = LmStudioClient::with_base_url("http://h:1234/v1").with_dialect(Dialect::ChatCompletions);
        vec![
            ("streaming", build_streaming_request_body(req, false).expect("streaming body")),
            ("remote streaming", build_streaming_request_body(req, true).expect("remote streaming body")),
            ("chat", LmStudioClient::with_base_url("http://h:1234/v1").request_body(req).expect("body")),
            ("remote chat", remote.request_body(req).expect("remote body")),
        ]
    }

    /// A `system` message after the conversation began goes on the wire as a
    /// `user` message with the same text, on every chat-completions body.
    /// Qwen3.5-family chat templates (Qwen3.6, Qwen3.8) raise "System message
    /// must be at the beginning", and a server that applies the template as
    /// written (Genie 0.4.0) refuses the request: on 2026-12-20 a
    /// pepper-grinder run on Qwen3.8-27B ended in a 400 after 40 minutes, the
    /// turn after a cycle note. The `messages` dialect already sends a late
    /// note as user text.
    ///
    /// (#3828) The leading run of system messages goes out as ONE system
    /// message, its texts joined by a blank line as the `messages` dialect
    /// joins them into its top-level `system`: those templates raise on a
    /// system message at any index but 0, a second leading one included.
    #[test]
    fn a_late_system_note_goes_out_as_a_user_message_on_chat_completions() {
        let req = conversation_with_a_late_system_note();
        let note = "[darkmux-runtime] You called `edit` with the same arguments 3 times.";
        let expected_roles = ["system", "user", "assistant", "tool", "user"];
        for (name, body) in every_chat_completions_body(&req) {
            let got = roles_and_texts(&body);
            let roles: Vec<&str> = got.iter().map(|(r, _)| r.as_str()).collect();
            assert_eq!(roles, expected_roles, "{name}: roles on the wire");
            assert_eq!(got[4].1.as_deref(), Some(note), "{name}: the note's text is unchanged");
            assert_eq!(
                got[0].1.as_deref(),
                Some("You are a coding agent.\n\nProject notes."),
                "{name}: the leading system texts, joined as the messages dialect joins them"
            );
        }
        // The request the loop holds is not rewritten: the note is still a
        // system message in the conversation (the trajectory, checkpoints and
        // compaction read it as one), and both leading messages are kept.
        assert_eq!(req.messages[5].role, "system");
        assert_eq!((req.messages[0].role.as_str(), req.messages[1].role.as_str()), ("system", "system"));
    }

    /// (#3833) A cut-off turn goes in a request as a note only where the
    /// endpoint restarts a trailing assistant message, and never in the
    /// `messages` dialect, which carries one forward itself.
    #[test]
    fn a_cut_off_turn_is_a_note_only_on_a_restarting_chat_completions_endpoint() {
        use crate::cut_turn::AssistantPrefill::{Continues, Restarts};
        let client = |prefill, dialect: Option<Dialect>| {
            let c = LmStudioClient::with_base_url("http://h:1234/v1").with_assistant_prefill(prefill);
            match dialect {
                Some(d) => c.with_dialect(d),
                None => c,
            }
        };
        assert!(!LmStudioClient::with_base_url("http://h:1234/v1").carries_cut_turn_as_note());
        assert!(!client(Continues, None).carries_cut_turn_as_note());
        assert!(client(Restarts, None).carries_cut_turn_as_note());
        assert!(client(Restarts, Some(Dialect::ChatCompletions)).carries_cut_turn_as_note());
        assert!(!client(Restarts, Some(Dialect::Messages)).carries_cut_turn_as_note());
    }

    /// (#3833) Adjacent `user` messages go out as ONE, their texts joined by
    /// a blank line, on every chat-completions body: strict-alternation chat
    /// templates (Gemma, older Mistral and Llama 2) raise on two in a row,
    /// and a late runtime note goes out as a user message right after the
    /// task or another note. Runs after the late notes become user messages,
    /// so a note after the task merges into it; a user message after a tool
    /// result, or alone, is untouched.
    #[test]
    fn adjacent_user_messages_go_out_as_one() {
        let mut req = conversation_with_a_late_system_note();
        req.messages.truncate(3);
        req.messages.push(Message::system("[darkmux-runtime] note one"));
        req.messages.push(Message::system("[darkmux-runtime] note two"));
        for (name, body) in every_chat_completions_body(&req) {
            assert_eq!(
                roles_and_texts(&body),
                [
                    ("system".to_string(), Some("You are a coding agent.\n\nProject notes.".to_string())),
                    (
                        "user".to_string(),
                        Some("Fix the bug.\n\n[darkmux-runtime] note one\n\n[darkmux-runtime] note two".to_string())
                    ),
                ],
                "{name}"
            );
        }
        // A note after a tool result follows the tool message: nothing to merge.
        let after_tool = conversation_with_a_late_system_note();
        for (name, body) in every_chat_completions_body(&after_tool) {
            let roles: Vec<String> = roles_and_texts(&body).into_iter().map(|(r, _)| r).collect();
            assert_eq!(roles, ["system", "user", "assistant", "tool", "user"], "{name}");
        }
    }

    /// (#3828) A conversation of system messages only goes out as one system
    /// message carrying every text.
    #[test]
    fn a_conversation_of_only_system_messages_goes_out_as_one_system_message() {
        let mut req = conversation_with_a_late_system_note();
        req.messages.truncate(2);
        let body = build_streaming_request_body(&req, false).expect("body");
        assert_eq!(
            roles_and_texts(&body),
            [("system".to_string(), Some("You are a coding agent.\n\nProject notes.".to_string()))]
        );
    }

    /// (#3828) A conversation with one leading system message, or none, is
    /// sent exactly as it was.
    #[test]
    fn fewer_than_two_leading_system_messages_are_sent_unchanged() {
        let mut one = conversation_with_a_late_system_note();
        one.messages.remove(1);
        one.messages.truncate(4);
        let mut none = one.clone();
        none.messages.remove(0);
        for req in [one, none] {
            for (name, body) in every_chat_completions_body(&req) {
                assert_eq!(body["messages"], serde_json::to_value(&req.messages).unwrap(), "{name}");
            }
        }
    }

    /// (#3826) A tool call whose `arguments` is not a JSON object goes out
    /// normalized as the `messages` dialect's `tool_input` normalizes it:
    /// empty is `{}`, anything else that is not an object is
    /// `{"arguments": <the text>}`, still a JSON-encoded string per the
    /// OpenAI shape. Servers that parse `arguments` before applying the chat
    /// template refuse the whole request otherwise (Qwen3.8's template:
    /// "Can only get item pairs from a mapping"; LM Studio: HTTP 500 on
    /// `arguments: ""`, #1959). An object is sent byte for byte, and the
    /// conversation the loop holds keeps every original text.
    #[test]
    fn a_tool_call_whose_arguments_are_not_an_object_goes_out_as_an_object() {
        let call = |id: &str, arguments: &str| ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: FunctionCall { name: "bash".into(), arguments: arguments.into() },
            extra_content: None,
        };
        let mut turn = Message::assistant_prefill("");
        turn.content = None;
        turn.tool_calls = Some(vec![
            call("c_empty", ""),
            call("c_blank", "  "),
            call("c_invalid", "{\"command\": \"ls\""),
            call("c_string", "\"ls\""),
            call("c_array", "[1]"),
            call("c_object", "{\"command\":  \"ls\"}"),
        ]);
        let mut req = conversation_with_a_late_system_note();
        req.messages.insert(3, turn);
        let expected = [
            "{}",
            "{}",
            "{\"arguments\":\"{\\\"command\\\": \\\"ls\\\"\"}",
            "{\"arguments\":\"\\\"ls\\\"\"}",
            "{\"arguments\":\"[1]\"}",
            "{\"command\":  \"ls\"}",
        ];
        for (name, body) in every_chat_completions_body(&req) {
            let turns: Vec<&serde_json::Value> =
                body["messages"].as_array().expect("messages").iter().filter(|m| m["tool_calls"].is_array()).collect();
            let arguments = |turn: &serde_json::Value| -> Vec<String> {
                turn["tool_calls"].as_array().into_iter().flatten().map(|c| c["function"]["arguments"].as_str().expect("a JSON string").to_string()).collect()
            };
            assert_eq!(arguments(turns[0]), expected, "{name}");
            // The later, well-formed call is sent as written.
            assert_eq!(arguments(turns[1]), ["{\"command\":\"ls\"}"], "{name}");
        }
        let held: Vec<&str> =
            req.messages[3].tool_calls.iter().flatten().map(|c| c.function.arguments.as_str()).collect();
        assert_eq!(held, ["", "  ", "{\"command\": \"ls\"", "\"ls\"", "[1]", "{\"command\":  \"ls\"}"]);
    }

    /// (#3829) `tool_choice` is not sent when no tools are: vLLM and OpenAI
    /// are documented to refuse a `tool_choice` without `tools` (not probed
    /// here), and a zero-tool dispatch (an empty `--allowed-tools`) is
    /// reachable. With tools, it is sent.
    #[test]
    fn tool_choice_is_sent_only_with_tools() {
        let mut req = sample_request();
        req.tool_choice = Some("auto".into());
        for (name, body) in every_chat_completions_body(&req) {
            assert!(body.get("tools").is_none(), "{name}: {body}");
            assert!(body.get("tool_choice").is_none(), "{name}: {body}");
        }
        req.tools = vec![ToolDef {
            kind: "function".into(),
            function: FunctionDef { name: "bash".into(), description: "Run a command.".into(), parameters: serde_json::json!({"type": "object"}) },
        }];
        for (name, body) in every_chat_completions_body(&req) {
            assert_eq!(body["tool_choice"], "auto", "{name}: {body}");
            assert_eq!(body["tools"].as_array().map(Vec::len), Some(1), "{name}");
        }
    }

    /// (#1187) `remote = true` renames `max_tokens` to `max_completion_tokens`
    /// — Azure OpenAI's reasoning-family models (gpt-5.1) reject the
    /// unrenamed field outright. `remote = false` (LMStudio/local, the test
    /// above) must NOT see this rename.
    #[test]
    fn streaming_request_body_renames_max_tokens_for_remote_brain() {
        let req = ChatRequest {
            model: "gpt-5.1".to_string(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            tool_choice: None,
            temperature: 0.2,
            max_tokens: Some(10_000),
            response_format: None,
        };
        let body = build_streaming_request_body(&req, true).expect("body builds");
        let obj = body.as_object().expect("object shape");
        assert_eq!(
            obj.get("max_completion_tokens"),
            Some(&serde_json::json!(10_000)),
            "remote brain must see max_completion_tokens, not max_tokens"
        );
        assert!(
            obj.get("max_tokens").is_none(),
            "the original max_tokens key must be removed, not duplicated"
        );
    }

    // ─── LmStudioClient (#1187 remote-brain builder methods) ─────

    fn sample_request() -> ChatRequest {
        ChatRequest {
            model: "gpt-5.1".to_string(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            tool_choice: None,
            temperature: 0.2,
            max_tokens: Some(10_000),
            response_format: None,
        }
    }

    #[test]
    fn client_without_chat_url_is_not_remote_brain() {
        let client = LmStudioClient::with_base_url("http://host.docker.internal:1234/v1");
        assert!(!client.is_remote_brain());
        assert_eq!(
            client.effective_chat_url(),
            "http://host.docker.internal:1234/v1/chat/completions"
        );
        let body = client.request_body(&sample_request()).expect("body builds");
        assert_eq!(
            body.get("max_tokens"),
            Some(&serde_json::json!(10_000)),
            "local (non-remote) client must NOT rename max_tokens"
        );
    }

    #[test]
    fn client_with_chat_url_is_remote_brain_and_renames_max_tokens() {
        let full_url = "https://x.cognitiveservices.azure.com/openai/deployments/gpt-4o/chat/completions?api-version=2025-01-01-preview";
        let client = LmStudioClient::with_base_url("http://unused:1234/v1").with_chat_url(full_url);
        assert!(client.is_remote_brain());
        assert_eq!(
            client.effective_chat_url(),
            full_url,
            "chat_url_override must be used verbatim, not suffixed with /chat/completions"
        );
        let body = client.request_body(&sample_request()).expect("body builds");
        assert_eq!(body.get("max_completion_tokens"), Some(&serde_json::json!(10_000)));
        assert!(body.get("max_tokens").is_none());
    }

    /// (#2902) A declared dialect decides the cap field, not the presence of
    /// `--chat-url`: an unmanaged server that takes `max_tokens` keeps it,
    /// and the absent flag keeps the pre-#2902 rule (rename iff chat-url).
    #[test]
    fn a_declared_dialect_decides_the_cap_field_over_the_chat_url_rule() {
        let keeps = LmStudioClient::with_base_url("http://unused:1234/v1")
            .with_chat_url("https://vllm.example/v1/chat/completions")
            .with_dialect(Dialect::ChatCompletionsMaxTokens);
        let body = keeps.request_body(&sample_request()).expect("body builds");
        assert_eq!(body.get("max_tokens"), Some(&serde_json::json!(10_000)));
        assert!(body.get("max_completion_tokens").is_none());
        let streamed = build_streaming_request_body(&sample_request(), keeps.renames_cap()).expect("body builds");
        assert!(streamed.get("max_completion_tokens").is_none());

        let renames = LmStudioClient::with_base_url("http://h:1234/v1").with_dialect(Dialect::ChatCompletions);
        let body = renames.request_body(&sample_request()).expect("body builds");
        assert_eq!(body.get("max_completion_tokens"), Some(&serde_json::json!(10_000)));
        assert!(body.get("max_tokens").is_none());
        // `chat-completions` sends no `temperature` (the dialect's documented
        // shape): hosted reasoning models refuse it, and Claude 5.x answers
        // 400 "`temperature` is deprecated for this model". The managed
        // dialect keeps it, for LM Studio.
        assert!(body.get("temperature").is_none(), "{body}");
        let streamed = build_streaming_request_body(&sample_request(), renames.renames_cap()).expect("body builds");
        assert!(streamed.get("temperature").is_none(), "{streamed}");
        assert!(keeps.request_body(&sample_request()).expect("body builds").get("temperature").is_some());
        let kept = build_streaming_request_body(&sample_request(), keeps.renames_cap()).expect("body builds");
        assert!(kept.get("temperature").is_some(), "{kept}");

        assert_eq!(Dialect::parse("chat-completions"), Some(Dialect::ChatCompletions));
        assert_eq!(Dialect::parse("chat-completions-max-tokens"), Some(Dialect::ChatCompletionsMaxTokens));
        assert_eq!(Dialect::parse("openai"), None);
    }

    #[test]
    fn client_with_auth_header_applies_it_to_a_request() {
        // Can't assert on a live HTTP send without a server; assert on the
        // builder's effect via a fresh request builder instead — confirms
        // apply_auth_header doesn't panic and actually sets the header name
        // given (ureq::Request doesn't expose a getter, so this is a smoke
        // check that the call chain type-checks and runs without error).
        let client = LmStudioClient::with_base_url("http://unused:1234/v1")
            .with_auth_header("api-key", "secret-value-not-logged");
        let req = client.apply_auth_header(client.agent.post("http://unused:1234/v1/chat/completions"));
        // ureq::Request has no public header-inspection API; the meaningful
        // assertion is that construction succeeds and auth_header is Some —
        // exercised indirectly since the field is private to this module.
        drop(req);
        assert!(client.auth_header.is_some());
    }

    // ─── read_line_capped (S4 byte cap) ────────────────────────

    #[test]
    fn read_line_capped_reads_terminated_line() {
        let input = b"hello\nworld\n";
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let n = read_line_capped(&mut r, &mut out, 1024).unwrap();
        assert_eq!(n, 6);
        assert_eq!(out, b"hello\n");
    }

    #[test]
    fn read_line_capped_returns_zero_at_eof() {
        let input: &[u8] = b"";
        let mut r = std::io::BufReader::new(input);
        let mut out: Vec<u8> = Vec::new();
        let n = read_line_capped(&mut r, &mut out, 1024).unwrap();
        assert_eq!(n, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn read_line_capped_returns_bytes_when_eof_without_newline() {
        let input = b"no-terminator-line";
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let n = read_line_capped(&mut r, &mut out, 1024).unwrap();
        assert_eq!(n, input.len());
        assert_eq!(out, b"no-terminator-line");
    }

    #[test]
    fn read_line_capped_rejects_over_limit_without_terminator() {
        // No newline, length exceeds cap → InvalidData error.
        let input = vec![b'x'; 2048];
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let err = read_line_capped(&mut r, &mut out, 512).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("512"));
    }

    #[test]
    fn read_line_capped_rejects_over_limit_even_with_terminator() {
        // Line is bigger than cap, terminator exists at the end.
        let mut input = vec![b'x'; 2048];
        input.push(b'\n');
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let err = read_line_capped(&mut r, &mut out, 512).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    /// Regression guard for #329 — a 4-byte emoji that spans a
    /// `fill_buf` boundary must round-trip intact. Pre-fix,
    /// `read_line_capped` called `from_utf8_lossy` on each partial
    /// buf, corrupting the split bytes to U+FFFD. Post-fix, the
    /// function accumulates bytes; caller decodes the complete line
    /// once after read returns.
    ///
    /// Forces the split by wrapping the input in a `BufReader` with
    /// capacity 2 — each `fill_buf` returns at most 2 bytes, so the
    /// 4-byte 🦀 must straddle at least one boundary.
    #[test]
    fn read_line_capped_preserves_multibyte_across_fill_buf_boundary() {
        // 🦀 (F0 9F A6 80) + " reactor\n"
        let payload: Vec<u8> = {
            let mut v = Vec::new();
            v.extend_from_slice(b"\xF0\x9F\xA6\x80");
            v.extend_from_slice(b" reactor\n");
            v
        };
        let mut reader = std::io::BufReader::with_capacity(2, &payload[..]);
        let mut out: Vec<u8> = Vec::new();
        let n = read_line_capped(&mut reader, &mut out, 1024).unwrap();
        assert_eq!(n, payload.len(), "all bytes consumed");
        // Decode and verify the emoji is intact.
        let decoded = String::from_utf8_lossy(&out);
        assert!(
            decoded.contains("🦀 reactor"),
            "multi-byte char must round-trip; got: {decoded:?}"
        );
        assert!(
            !decoded.contains('\u{FFFD}'),
            "no replacement chars should appear; got: {decoded:?}"
        );
    }

    #[test]
    fn chunk_stream_terminates_on_oversize_sse_line() {
        // Construct a `data: ` line that exceeds MAX_SSE_LINE_BYTES; the
        // iterator must emit one Err and stop rather than allocate
        // arbitrary RAM. Use a small custom MAX is not possible
        // (compile-time const) so this directly exercises the wired-up
        // production cap by sending an oversize buffer.
        // The cap is 1 MiB; 1.5 MiB of `x` will trip it.
        let mut sse = b"data: ".to_vec();
        sse.extend(std::iter::repeat_n(b'x', 1_500_000));
        // No newline — the iterator's read must error out.
        let mut iter = ChunkStream::new(&sse[..]).chunks();
        let first = iter.next();
        assert!(first.is_some(), "iterator must emit at least one Result");
        let err = first.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("SSE read failed")
                || err.to_string().contains("cap"),
            "expected cap-violation error; got: {err}"
        );
        // After the error, iterator is exhausted.
        assert!(iter.next().is_none(), "iterator must terminate after cap error");
    }

    /// (#3299) An engine that refuses a streamed request after the 200 sends
    /// its error as a `data:` payload. LM Studio does this for a prompt over
    /// the context window; the runtime read it as a chunk and failed with
    /// "SSE chunk parse failed: missing field `id`", the real cause buried in
    /// the echoed payload. The error reads like its Messages twin (an `error`
    /// event, `messages_dialect.rs`) and leads with the engine's own message.
    #[test]
    fn an_error_event_in_a_chat_stream_fails_with_the_engines_message() {
        use crate::test_support::sse_server_scripted;
        let refusal = "The number of tokens to keep from the initial prompt is greater than the context length";
        let script = vec![(
            Duration::ZERO,
            serde_json::json!({ "error": { "message": refusal } }).to_string(),
        )];
        let client = LmStudioClient::with_base_url_and_read_timeout(
            sse_server_scripted(script),
            Duration::from_secs(10),
        );
        let request = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            tool_choice: None,
            temperature: 0.0,
            max_tokens: None,
            response_format: None,
        };
        let mut stream = client.chat_streaming(&request).expect("the 200 arrives");
        let err = stream
            .next()
            .expect("one item")
            .expect_err("an error event is an error");
        assert_eq!(
            err.to_string(),
            format!("endpoint sent an error event mid-stream: {refusal}")
        );
        assert!(stream.next().is_none(), "the stream ends at the error");
    }

    /// (#3299) An `error` that is a bare string, or an object with no
    /// `message`, still fails as an error event, carrying what was sent.
    #[test]
    fn an_error_event_without_a_message_carries_the_error_as_sent() {
        let first_err = |payload: &str| {
            let sse = format!("data: {payload}\n\n");
            let mut stream = ChunkStream::new(sse.as_bytes()).chunks();
            stream
                .next()
                .expect("one item")
                .expect_err("an error")
                .to_string()
        };
        assert_eq!(
            first_err(r#"{"error":"model not loaded"}"#),
            "endpoint sent an error event mid-stream: model not loaded"
        );
        assert_eq!(
            first_err(r#"{"error":{"code":503}}"#),
            r#"endpoint sent an error event mid-stream: {"code":503}"#
        );
        // A payload that is neither a chunk nor an error is still a parse failure.
        assert!(first_err(r#"{"nope":1}"#).starts_with("SSE chunk parse failed"));
    }

    /// (#3839) Genie 0.4.0 parses the model's tool calls itself and, on a
    /// malformed one, ends the stream with an error event. Those two shapes
    /// (the messages it actually sent) fail as a typed refusal the turn loop
    /// can recover from, carrying the server's own message; the error text is
    /// the one every other error event reads as.
    #[test]
    fn an_error_event_over_a_malformed_tool_call_is_a_typed_refusal() {
        for message in [
            "The model called 'read_file' which is not among the offered tools",
            "The model produced a malformed tool call: parameter 'offset' appears more than once",
            "The model produced a malformed tool call: parameter 'limit' appears more than once",
        ] {
            let sse = format!("data: {}\n\n", serde_json::json!({ "error": { "message": message } }));
            let err = ChunkStream::new(sse.as_bytes()).chunks().next().expect("one item").expect_err("an error");
            let refusal = err
                .downcast_ref::<EndpointRefusedToolCall>()
                .unwrap_or_else(|| panic!("not a refusal: {err}"));
            assert_eq!(refusal.message, message);
            assert_eq!(err.to_string(), format!("endpoint sent an error event mid-stream: {message}"));
        }
    }

    /// (#3839) Only those two shapes. Any other error event, including ones
    /// that open the same way or mention a tool, stays the plain error it
    /// always was, and so stays fatal.
    #[test]
    fn an_error_event_not_about_a_tool_call_is_no_refusal() {
        for message in [
            "The number of tokens to keep from the initial prompt is greater than the context length",
            "model not loaded",
            "The model is not loaded",
            "The model called '' which is not among the offered tools",
            "model called 'read_file' which is not among the offered tools",
            "The model called 'read_file'",
            "The model called 'a' b' which is not among the offered tools",
            "The model produced a malformed tool call",
            "The model produced a malformed tool call: ",
            "the model produced a malformed tool call: parameter 'offset' appears more than once",
            "Upstream said: The model produced a malformed tool call: x",
        ] {
            assert!(!names_a_refused_tool_call(message), "{message:?} must not match");
            let sse = format!("data: {}\n\n", serde_json::json!({ "error": { "message": message } }));
            let err = ChunkStream::new(sse.as_bytes()).chunks().next().expect("one item").expect_err("an error");
            assert!(err.downcast_ref::<EndpointRefusedToolCall>().is_none(), "{message:?} became a refusal");
            assert_eq!(err.to_string(), format!("endpoint sent an error event mid-stream: {message}"));
        }
        // A message that is not a string is never a refusal either.
        let sse = "data: {\"error\":{\"message\":{\"text\":\"The model produced a malformed tool call: x\"}}}\n\n";
        let err = ChunkStream::new(sse.as_bytes()).chunks().next().expect("one item").expect_err("an error");
        assert!(err.downcast_ref::<EndpointRefusedToolCall>().is_none(), "{err}");
    }

    // ─── ChunkStream (SSE framing) ─────────────────────────────

    #[test]
    fn chunk_stream_parses_data_lines() {
        let sse = b"data: {\"id\":\"a\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n\
                    data: {\"id\":\"a\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" there\"}}]}\n\n\
                    data: [DONE]\n\n";
        let chunks: Vec<_> = ChunkStream::new(&sse[..]).chunks().collect();
        assert_eq!(chunks.len(), 2);
        let c0 = chunks[0].as_ref().expect("first chunk parses");
        let c1 = chunks[1].as_ref().expect("second chunk parses");
        assert_eq!(c0.id, "a");
        assert_eq!(c0.choices[0].delta.content.as_deref(), Some("hi"));
        assert_eq!(c1.choices[0].delta.content.as_deref(), Some(" there"));
    }

    #[test]
    fn chunk_stream_done_sentinel_terminates() {
        let sse = b"data: [DONE]\n\ndata: {\"id\":\"after\",\"choices\":[]}\n\n";
        let chunks: Vec<_> = ChunkStream::new(&sse[..]).chunks().collect();
        // [DONE] terminates the iterator — subsequent chunks aren't read.
        assert!(chunks.is_empty(), "[DONE] must end iteration before later data");
    }

    #[test]
    fn chunk_stream_skips_comments_and_empty_lines() {
        let sse = b": keepalive comment\n\
                    \n\
                    event: chunk\n\
                    data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n\
                    data: [DONE]\n\n";
        let chunks: Vec<_> = ChunkStream::new(&sse[..]).chunks().collect();
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].as_ref().unwrap().choices[0].delta.content.as_deref(),
            Some("ok")
        );
    }

    /// (#3210) The stream carries the engine's prefill progress (the issue's
    /// `mlx_lm.server` capture) in order, before the first chunk; the
    /// chunk-only reader yields chunks alone.
    #[test]
    fn chunk_stream_items_carry_mlx_prefill_progress_before_the_first_chunk() {
        let sse = b": keepalive 512/2516\n\n\
                    : keepalive 2516/2516\n\n\
                    : OPENROUTER PROCESSING\n\n\
                    data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"}}]}\n\n\
                    data: [DONE]\n\n";
        let items: Vec<String> = ChunkStream::new(&sse[..])
            .map(|i| match i.unwrap() {
                StreamItem::Chunk(c) => format!("chunk {}", c.choices[0].delta.content.as_deref().unwrap_or("")),
                StreamItem::PromptProgress(p) => format!("progress {}/{}", p.processed, p.total),
            })
            .collect();
        assert_eq!(items, vec!["progress 512/2516", "progress 2516/2516", "chunk ok"]);
        assert_eq!(ChunkStream::new(&sse[..]).chunks().count(), 1, "the chunk reader yields chunks only");
    }

    #[test]
    fn chunk_stream_malformed_json_returns_error_once_then_none() {
        let sse = b"data: not-json-at-all\n\ndata: [DONE]\n\n";
        let mut stream = ChunkStream::new(&sse[..]).chunks();
        let first = stream.next();
        let second = stream.next();
        assert!(
            matches!(first, Some(Err(_))),
            "first call returns Err on bad JSON"
        );
        assert!(
            second.is_none(),
            "stream terminates after the error rather than spinning",
        );
    }

    #[test]
    fn chunk_stream_eof_without_done_terminates() {
        let sse = b"data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let chunks: Vec<_> = ChunkStream::new(&sse[..]).chunks().collect();
        assert_eq!(chunks.len(), 1);
    }

    // ─── ChunkAccumulator ──────────────────────────────────────

    fn content_chunk(content: &str) -> ChatChunk {
        ChatChunk {
            model: None,
            id: "t".to_string(),
            choices: vec![ChoiceDelta {
                index: 0,
                delta: Delta {
                    role: None,
                    content: Some(content.to_string()),
                    tool_calls: None,
                    reasoning_content: None,
                    reasoning: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    /// (#2877) The separate-field-reasoning counterpart to `content_chunk`.
    fn reasoning_chunk(reasoning: &str) -> ChatChunk {
        ChatChunk {
            model: None,
            id: "t".to_string(),
            choices: vec![ChoiceDelta {
                index: 0,
                delta: Delta {
                    role: None,
                    content: None,
                    tool_calls: None,
                    reasoning_content: Some(reasoning.to_string()),
                    reasoning: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    fn tool_call_fragment(
        index: u32,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> ChatChunk {
        tool_call_fragment_idx(Some(index), id, name, args)
    }

    /// Like `tool_call_fragment` but with an OPTIONAL index — Google's
    /// OpenAI-compat layer omits the field entirely.
    fn tool_call_fragment_idx(
        index: Option<u32>,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> ChatChunk {
        ChatChunk {
            model: None,
            id: "t".to_string(),
            choices: vec![ChoiceDelta {
                index: 0,
                delta: Delta {
                    role: None,
                    content: None,
                    tool_calls: Some(vec![ToolCallDelta {
                        index,
                        id: id.map(String::from),
                        kind: id.map(|_| "function".to_string()),
                        function: Some(FunctionCallDelta {
                            name: name.map(String::from),
                            arguments: args.map(String::from),
                        }),
                        extra_content: None,
                    }]),
                    reasoning_content: None,
                    reasoning: None,
                },
                finish_reason: None,
            }],
            usage: None,
        }
    }

    /// Google thinking-model round-trip (#1197): a streamed tool call carries
    /// `extra_content.google.thought_signature`; the accumulator must capture
    /// it and `into_response()` must preserve it, so re-serializing the
    /// assistant message echoes the signature back — Google 400s the next turn
    /// without it (observed live 2026-07-06). Endpoints that don't use it emit
    /// no `extra_content` key at all.
    #[test]
    fn accumulator_preserves_and_reserializes_thought_signature() {
        let raw = r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"extra_content":{"google":{"thought_signature":"SIG_ABC"}},"function":{"arguments":"{\"path\":\"x.ts\"}","name":"read"},"id":"g1","type":"function"}]},"index":0}],"id":"W","object":"chat.completion.chunk"}"#;
        let chunk: ChatChunk = serde_json::from_str(raw).unwrap();
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&chunk);
        let resp = acc.into_response();
        let tc = &resp.choices[0].message.tool_calls.as_ref().unwrap()[0];
        assert_eq!(
            tc.extra_content
                .as_ref()
                .and_then(|v| v.pointer("/google/thought_signature"))
                .and_then(|v| v.as_str()),
            Some("SIG_ABC"),
            "thought_signature captured onto the assembled ToolCall"
        );
        // Re-serializing the assistant message must echo it back.
        let msg = &resp.choices[0].message;
        let json = serde_json::to_value(msg).unwrap();
        assert_eq!(
            json.pointer("/tool_calls/0/extra_content/google/thought_signature")
                .and_then(|v| v.as_str()),
            Some("SIG_ABC"),
            "signature round-trips into the outgoing request shape"
        );

        // An ordinary (LMStudio/Azure) tool call has no extra_content — the
        // field must be ABSENT from the serialized form, not null.
        let plain: ToolCall = serde_json::from_str(
            r#"{"id":"c","type":"function","function":{"name":"read","arguments":"{}"}}"#,
        )
        .unwrap();
        let pj = serde_json::to_value(&plain).unwrap();
        assert!(
            pj.get("extra_content").is_none(),
            "no extra_content key when the endpoint doesn't use one"
        );
    }

    /// (#3210 review) `mlx_lm.server` streams reasoning in `delta.reasoning`
    /// (0.32.1, server.py), not `reasoning_content`: read either, so a
    /// reasoning phase counts as generated (the GEN/think rate, and the
    /// heartbeats that say nothing was generated yet). A server sending both
    /// sends one text twice; the first non-empty one is read, never the sum
    /// (the host's direct path reads them the same way, `direct_stream.rs`
    /// `delta_text`).
    /// (#3295) The unstreamed twin of `accumulator_counts_mlx_reasoning_field`:
    /// mlx_lm.server puts an unstreamed reply's reasoning in
    /// `message.reasoning`. A `Message` reads it the way a `Delta` does, the
    /// first non-empty of `reasoning_content` and `reasoning`, never the sum,
    /// so every consumer of `reasoning_content` (compaction's fallback, the
    /// plain-text tool-call promotion, the reasoning trace) sees it.
    #[test]
    fn message_reads_mlx_reasoning_field() {
        let msg = |fields: &str| -> Message {
            serde_json::from_str(&format!(r#"{{"role":"assistant",{fields}}}"#)).unwrap()
        };
        let m = msg(r#""content":"","reasoning":"abc""#);
        assert_eq!(
            m.reasoning_content.as_deref(),
            Some("abc"),
            "mlx's `reasoning` is read"
        );
        let m = msg(r#""reasoning_content":"de","reasoning":"de""#);
        assert_eq!(
            m.reasoning_content.as_deref(),
            Some("de"),
            "both fields: one text, never summed"
        );
        let m = msg(r#""reasoning_content":"","reasoning":"f""#);
        assert_eq!(
            m.reasoning_content.as_deref(),
            Some("f"),
            "an empty placeholder never hides the other field"
        );
        let m = msg(r#""reasoning_content":"g""#);
        assert_eq!(m.reasoning_content.as_deref(), Some("g"));
        let m = msg(r#""content":"x""#);
        assert_eq!(m.reasoning_content, None);
        // The request side is unchanged: `reasoning` is read, never written.
        let wire = serde_json::to_string(&msg(r#""content":"x","reasoning":"r""#)).unwrap();
        assert!(!wire.contains(r#""reasoning":"#), "{wire}");
    }

    #[test]
    fn accumulator_counts_mlx_reasoning_field() {
        let chunk = |delta: &str| -> ChatChunk {
            serde_json::from_str(&format!(r#"{{"id":"x","choices":[{{"index":0,"delta":{delta},"finish_reason":null}}]}}"#)).unwrap()
        };
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&chunk(r#"{"role":"assistant","reasoning":"abc"}"#));
        assert_eq!(acc.reasoning_bytes(), 3, "mlx's `reasoning` counts");
        acc.ingest(&chunk(r#"{"reasoning_content":"de","reasoning":"de"}"#));
        assert_eq!(acc.reasoning_bytes(), 5, "both fields: one text, counted once");
        acc.ingest(&chunk(r#"{"reasoning_content":"","reasoning":"f"}"#));
        assert_eq!(acc.reasoning_bytes(), 6, "an empty placeholder never hides the other field");
        assert_eq!(acc.take_reasoning_content().as_deref(), Some("abcdef"));
    }

    #[test]
    fn accumulator_concatenates_content_across_chunks() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("hello "));
        acc.ingest(&content_chunk("world"));
        let resp = acc.into_response();
        assert_eq!(
            resp.choices[0].message.content.as_deref(),
            Some("hello world"),
        );
    }

    #[test]
    fn accumulator_assembles_tool_call_fragments_by_index() {
        // First fragment: carries id + name + partial args.
        // Second fragment: continues args only.
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&tool_call_fragment(0, Some("call_1"), Some("read"), Some("{\"pat")));
        acc.ingest(&tool_call_fragment(0, None, None, Some("h\":\"foo\"}")));
        let resp = acc.into_response();
        let tcs = resp.choices[0]
            .message
            .tool_calls
            .as_ref()
            .expect("tool_calls accumulated");
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0].id, "call_1");
        assert_eq!(tcs[0].function.name, "read");
        assert_eq!(tcs[0].function.arguments, r#"{"path":"foo"}"#);
    }

    /// Google's OpenAI-compat stream shape (observed live 2026-07-06 on
    /// gemini-3.1-pro): tool_call deltas carry NO `index` — each chunk is a
    /// complete call with an `id`. Route by id: unseen id → new slot; a
    /// repeated id (defensive) → the same slot; an index-less, id-less
    /// continuation → the last open slot. Pre-fix, the required `index`
    /// made every Gemini tool-calling turn fail at SSE parse (dispatch
    /// dead at turn 0).
    #[test]
    fn accumulator_routes_indexless_google_style_deltas_by_id() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&tool_call_fragment_idx(
            None,
            Some("g1"),
            Some("read"),
            Some(r#"{"path":"a.ts"}"#),
        ));
        acc.ingest(&tool_call_fragment_idx(
            None,
            Some("g2"),
            Some("search"),
            Some(r#"{"pattern":"x"}"#),
        ));
        // id-less continuation appends to the LAST slot.
        acc.ingest(&tool_call_fragment_idx(None, None, None, Some(" ")));
        let resp = acc.into_response();
        let tcs = resp.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0].id, "g1");
        assert_eq!(tcs[0].function.name, "read");
        assert_eq!(tcs[1].id, "g2");
        assert_eq!(tcs[1].function.arguments, r#"{"pattern":"x"} "#);
    }

    /// The raw Google chunk JSON (with its `extra_content` overflow and no
    /// `index`) deserializes — the exact wire shape that failed pre-fix.
    #[test]
    fn google_style_chunk_json_parses_without_index() {
        let raw = r#"{"choices":[{"delta":{"role":"assistant","tool_calls":[{"extra_content":{"google":{"thought_signature":"abc"}},"function":{"arguments":"{\"path\":\"x.ts\"}","name":"read"},"id":"e5az","type":"function"}]},"index":0}],"created":1,"id":"W","model":"gemini-3.1-pro-preview","object":"chat.completion.chunk"}"#;
        let chunk: ChatChunk = serde_json::from_str(raw).expect("Google-shaped chunk parses");
        let tds = chunk.choices[0].delta.tool_calls.as_ref().unwrap();
        assert_eq!(tds[0].index, None);
        assert_eq!(tds[0].id.as_deref(), Some("e5az"));
        assert_eq!(
            tds[0].function.as_ref().unwrap().name.as_deref(),
            Some("read")
        );
    }

    #[test]
    fn accumulator_handles_multiple_tool_call_indices() {
        // Two distinct tool calls (index 0 and index 1) interleave
        // their fragments. Accumulator must keep them separate.
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&tool_call_fragment(0, Some("call_a"), Some("read"), Some("{\"a\":1}")));
        acc.ingest(&tool_call_fragment(1, Some("call_b"), Some("write"), Some("{")));
        acc.ingest(&tool_call_fragment(1, None, None, Some("\"b\":2}")));
        let resp = acc.into_response();
        let tcs = resp.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0].function.name, "read");
        assert_eq!(tcs[0].function.arguments, r#"{"a":1}"#);
        assert_eq!(tcs[1].function.name, "write");
        assert_eq!(tcs[1].function.arguments, r#"{"b":2}"#);
    }

    #[test]
    fn accumulator_captures_usage_on_final_chunk() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("hi"));
        // Final chunk carries usage.
        let final_chunk = ChatChunk {
            model: None,
            id: "t".to_string(),
            choices: vec![ChoiceDelta {
                index: 0,
                delta: Delta::default(),
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(UsageCounts {
                prompt: Some(42),
                completion: Some(7),
                total: Some(49),
                // (#1444 review) NOT `..Default::default()`. The streaming
                // path is the ONLY route a hosted reasoning-family model's
                // details reach the trajectory; populating them here makes a
                // refactor that drops them in `into_response` fail.
                reasoning: Some(5),
                cached: Some(16),
                cache_write: Some(3),
            }),
        };
        acc.ingest(&final_chunk);
        let resp = acc.into_response();
        assert_eq!(resp.choices[0].finish_reason, "stop");
        let usage = resp.usage.expect("usage captured from final chunk");
        assert_eq!((usage.prompt, usage.completion, usage.total), (Some(42), Some(7), Some(49)));
        assert_eq!(
            (usage.reasoning, usage.cached, usage.cache_write),
            (Some(5), Some(16), Some(3)),
            "the details must survive the chunk stream, not just prompt/completion/total"
        );
    }

    #[test]
    fn accumulator_into_response_defaults_finish_reason_when_missing() {
        // Malformed/incomplete stream: no finish_reason ever set.
        // into_response() defaults to "stop" so downstream loop can
        // treat it as a normal completion. (Caller has already
        // observed the stream end, so this is "ended without a clean
        // terminal" — best to default to non-fatal.)
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("partial"));
        let resp = acc.into_response();
        assert_eq!(resp.choices[0].finish_reason, "stop");
    }

    #[test]
    fn accumulator_take_reasoning_content_separate_field() {
        // Some models (Qwen 3 / DeepSeek) deliver reasoning via the
        // `reasoning_content` delta channel rather than inline
        // `<think>` tags.
        let mut acc = ChunkAccumulator::new();
        let chunk = ChatChunk {
            model: None,
            id: "t".to_string(),
            choices: vec![ChoiceDelta {
                index: 0,
                delta: Delta {
                    role: None,
                    content: Some("response".to_string()),
                    tool_calls: None,
                    reasoning_content: Some("thinking step".to_string()),
                    reasoning: None,
                },
                finish_reason: None,
            }],
            usage: None,
        };
        acc.ingest(&chunk);
        let reasoning = acc.take_reasoning_content();
        assert_eq!(reasoning.as_deref(), Some("thinking step"));
        // Second take returns None — already drained.
        assert!(acc.take_reasoning_content().is_none());
    }

    #[test]
    fn accumulator_partial_count_increments_per_ingest() {
        let mut acc = ChunkAccumulator::new();
        assert_eq!(acc.ingest(&content_chunk("a")), 1);
        assert_eq!(acc.ingest(&content_chunk("b")), 2);
        assert_eq!(acc.ingest(&content_chunk("c")), 3);
        assert_eq!(acc.partial_count(), 3);
    }

    #[test]
    fn accumulator_content_bytes_tracks_cumulative_length() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("hello"));
        assert_eq!(acc.content_bytes(), 5);
        acc.ingest(&content_chunk(" world"));
        assert_eq!(acc.content_bytes(), 11);
    }

    /// (#2877) `reasoning_bytes` tracks the separate-field reasoning
    /// buffer independently of `content_bytes` — the two counters this
    /// issue's `generated_chars` (content + reasoning) is built from.
    /// Regression target: a rate stat that reads `content_bytes` alone
    /// stays 0 for the whole reasoning phase of a separate-field model.
    #[test]
    fn accumulator_reasoning_bytes_tracks_cumulative_length_independent_of_content() {
        let mut acc = ChunkAccumulator::new();
        assert_eq!(acc.reasoning_bytes(), 0, "no reasoning ingested yet");
        acc.ingest(&reasoning_chunk("thinking"));
        assert_eq!(acc.reasoning_bytes(), 8);
        assert_eq!(acc.content_bytes(), 0, "reasoning must not leak into content_bytes");
        acc.ingest(&content_chunk("answer"));
        assert_eq!(acc.content_bytes(), 6);
        assert_eq!(acc.reasoning_bytes(), 8, "content must not leak into reasoning_bytes");
    }

    /// (#2877) A coder spends most of its generation writing tool-call
    /// arguments (a file's contents). Measured live: a turn billed 1,757
    /// completion tokens while content + reasoning grew by 117 bytes, so the
    /// rate scope read ~0 while the model wrote code.
    #[test]
    fn accumulator_tool_call_bytes_counts_streamed_arguments_across_calls() {
        let mut acc = ChunkAccumulator::new();
        assert_eq!(acc.tool_call_bytes(), 0);
        acc.ingest(&tool_call_fragment(0, Some("c1"), Some("write"), Some("{\"path\":")));
        acc.ingest(&tool_call_fragment(0, None, None, Some("\"a.js\"}")));
        acc.ingest(&tool_call_fragment(1, Some("c2"), Some("read"), Some("{}")));
        assert_eq!(acc.tool_call_bytes(), "write".len() + "{\"path\":\"a.js\"}".len() + "read".len() + 2);
        assert_eq!(acc.content_bytes(), 0, "tool-call text must not leak into content_bytes");
    }

    #[test]
    fn accumulator_generated_bytes_sums_content_reasoning_and_tool_calls() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&reasoning_chunk("thinking"));
        acc.ingest(&content_chunk("ok"));
        acc.ingest(&tool_call_fragment(0, Some("c1"), Some("write"), Some("{}")));
        assert_eq!(acc.generated_bytes(), 8 + 2 + "write".len() + 2);
    }

    #[test]
    fn accumulator_has_tool_calls_false_when_only_content() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("just text"));
        assert!(!acc.has_tool_calls());
    }

    #[test]
    fn accumulator_has_tool_calls_true_after_any_fragment() {
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&tool_call_fragment(0, Some("call"), Some("read"), Some("{}")));
        assert!(acc.has_tool_calls());
    }
    // ─── (#2836) The transport bound is an IDLE gap, not a deadline ───

    /// Serve one SSE response on a loopback socket, writing `chunks` with
    /// `gap` between them. Returns the bound address; the thread exits after
    /// one connection.
    ///
    /// Deliberately hand-rolled rather than httpmock: httpmock 0.7 builds
    /// its response body in full before sending, so it cannot express the
    /// one property under test — WHEN bytes arrive, not what they are.
    fn sse_server_with_gaps(chunks: usize, gap: std::time::Duration) -> String {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Drain the request head AND BODY so the client's write
            // completes and nothing is left unread on this socket.
            //
            // Reading the body is not politeness, it is what stops the test
            // from flaking. This handler finishes by returning, which drops
            // `sock` and closes it. Closing a socket that still has unread
            // data in its RECEIVE buffer makes the kernel send RST instead
            // of FIN (BSD sockets, so macOS and Linux both), and a client
            // still reading the response then fails with ECONNRESET rather
            // than seeing a clean end of stream. ureq POSTs a JSON body, so
            // skipping it left exactly that unread remainder.
            //
            // It surfaced as `SSE read failed: Connection reset by peer
            // (os error 54)` on the release-profile gate (#2828 run,
            // 2026-09-20) while debug had been green -- the race is between
            // the client finishing its read and the RST landing, so a
            // profile change is enough to flip it. Diagnosed rather than
            // margin-bumped: the doc above prescribes `#[ignore]` for a
            // FIFTH timing flake, and this was not one. It is a fixture
            // defect with a specific mechanism, and the bound under test
            // never fired.
            let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                let _ = std::io::Read::read_exact(&mut head, &mut body);
            }
            let _ = sock.write_all(
                b"HTTP/1.1 200 OK\r\n\
                  Content-Type: text/event-stream\r\n\
                  Transfer-Encoding: chunked\r\n\r\n",
            );
            let _ = sock.flush();
            for i in 0..chunks {
                std::thread::sleep(gap);
                let payload = format!(
                    "data: {{\"id\":\"c\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"t{i}\"}}}}]}}\n\n"
                );
                // Chunked framing, so the body is a genuine stream rather
                // than a length-delimited blob the client could buffer whole.
                if sock
                    .write_all(format!("{:x}\r\n{payload}\r\n", payload.len()).as_bytes())
                    .is_err()
                {
                    return;
                }
                let _ = sock.flush();
            }
            let done = "data: [DONE]\n\n";
            let _ = sock.write_all(format!("{:x}\r\n{done}\r\n0\r\n\r\n", done.len()).as_bytes());
            let _ = sock.flush();
        });
        format!("http://{addr}/v1")
    }

    fn drain(client: &LmStudioClient) -> Result<usize> {
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            tool_choice: None,
            temperature: 0.0,
            max_tokens: Some(16),
            response_format: None,
        };
        let mut seen = 0usize;
        for chunk in client.chat_streaming(&req)? {
            chunk?;
            seen += 1;
        }
        Ok(seen)
    }

    /// A long call must not die just because it is long.
    ///
    /// `ureq::AgentBuilder::timeout` is the OVERALL request timeout — ureq's
    /// own doc: "including DNS resolution, connection time, redirects, and
    /// reading the response body", and it "takes precedence over
    /// `.timeout_read()`". So the 900s that was set here bounded total wall
    /// clock, not silence. That is survivable only while something else keeps
    /// calls short: today the reasoning check-in chops every call at 1,000
    /// tokens. #2836 removes that chopping, and the lifted-checkpoint proof
    /// run contains a productive 18,875-token call — roughly 940s at the
    /// ~20 tok/s measured on this hardware, which the overall bound would
    /// have killed mid-generation as `SSE read failed`.
    ///
    /// This fixture is that shape in miniature: 8 chunks at 500ms apart is
    /// 4s of streaming against a 3s bound. Every individual gap is inside
    /// the bound; only the TOTAL exceeds it.
    ///
    /// **Sized by the ABSOLUTE stall it has to survive, and serialized.**
    /// Four shapes flaked before this one: 250ms/500ms, 100ms/1500ms,
    /// 10ms/1000ms, 500ms/3000ms — each in the full suite, twice against a
    /// concurrent container build or lint on the same machine. Chasing the
    /// RATIO was the error: scheduling stalls under load are absolute (tens
    /// to hundreds of ms, occasionally seconds), so a 100x margin on a 10ms
    /// sleep still only survives 990ms, and shrinking the gap multiplies the
    /// number of points that can stall.
    ///
    /// This shape survives a **3.5s** stall at any of 10 points, and
    /// `#[serial_test::serial]` keeps it from competing with the rest of the
    /// suite for the scheduler in the first place — the contention is the
    /// cause, so removing the contention is the fix that margins were
    /// standing in for.
    ///
    /// A timing test that flakes under load reports a regression that is not
    /// there, which is worse than having no test. If it flakes again, the
    /// honest move is `#[ignore]` plus a documented manual run, not a fifth
    /// margin.
    #[test]
    #[serial_test::serial]
    fn a_stream_that_keeps_delivering_survives_past_the_bound() {
        let url = sse_server_with_gaps(10, std::time::Duration::from_millis(500));
        let client =
            LmStudioClient::with_base_url_and_read_timeout(url, std::time::Duration::from_millis(4000));
        let seen = drain(&client).expect(
            "an active stream must not be killed by a bound it never went idle against \
             — an Err here means the bound is still a deadline (#2836)",
        );
        assert_eq!(seen, 10, "every chunk the server sent must arrive");
    }

    /// The other half of the same claim: the bound must still FIRE. An idle
    /// bound that never trips is not a fix, it is a removal — a wedged
    /// endpoint would then hang until the host's hard kill, which produces
    /// no envelope.
    #[test]
    #[serial_test::serial]
    fn a_stream_that_goes_silent_past_the_bound_still_errors() {
        // Load only ever makes the gap LONGER, so this direction cannot
        // flake the way its sibling above did.
        let url = sse_server_with_gaps(2, std::time::Duration::from_millis(1200));
        let client =
            LmStudioClient::with_base_url_and_read_timeout(url, std::time::Duration::from_millis(300));
        let err = drain(&client).expect_err("a 1200ms gap against a 300ms bound must not succeed");
        // (#2836 stage 2) TYPED, not a string match. The caller ends the turn
        // cleanly on this and fails the dispatch on anything else, so the two
        // must be distinguishable by something a dependency cannot reword.
        assert!(
            err.downcast_ref::<StreamWentSilent>().is_some(),
            "an idle stream must surface as StreamWentSilent, not a generic \
             transport failure — the caller routes on the type. got: {err}"
        );
    }

    // ─── (#2889 review) A TickingStream's lifetime is the connection's ───

    fn one_line_req() -> ChatRequest {
        ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: Vec::new(),
            tool_choice: None,
            temperature: 0.0,
            max_tokens: Some(16),
            response_format: None,
        }
    }

    /// Serve one SSE response: the head and ONE chunk, then go silent and
    /// wait to learn when the client closes. Sends the moment the socket
    /// read end-of-stream (or errored) on `closed`, or nothing if the client
    /// held it open past `watch`.
    fn sse_server_one_chunk_then_silent(
        watch: std::time::Duration,
    ) -> (String, std::sync::mpsc::Receiver<std::time::Instant>) {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Drain the request head and body (see `sse_server_with_gaps`).
            let mut head = std::io::BufReader::new(sock.try_clone().unwrap());
            let mut content_length = 0usize;
            loop {
                let mut line = String::new();
                if head.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                let _ = head.read_exact(&mut body);
            }
            let payload = "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"t0\"}}]}\n\n";
            let _ = sock.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n",
                    payload.len()
                )
                .as_bytes(),
            );
            let _ = sock.flush();
            // The model goes silent. The client sends nothing more, so the
            // next read returns only when the client closes its end.
            sock.set_read_timeout(Some(watch)).unwrap();
            let mut buf = [0u8; 64];
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(std::time::Instant::now());
                        return;
                    }
                    Ok(_) => continue,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        return; // held open past `watch`: send nothing
                    }
                    Err(_) => {
                        let _ = tx.send(std::time::Instant::now());
                        return;
                    }
                }
            }
        });
        (format!("http://{addr}/v1"), rx)
    }

    /// (#2889 review) Dropping a TickingStream while the endpoint is silent
    /// must close the connection at once. Before this the reader thread
    /// owned the body and held the socket until its blocked read returned —
    /// up to `REQUEST_READ_TIMEOUT_SECS` — so a stream the degeneracy gate
    /// cut kept the endpoint generating for nobody.
    #[test]
    fn dropping_a_ticking_stream_closes_the_connection_promptly() {
        let (url, closed) = sse_server_one_chunk_then_silent(std::time::Duration::from_secs(6));
        let client = LmStudioClient::with_base_url(url);
        let mut stream = client
            .chat_streaming_ticking(&one_line_req(), std::time::Duration::from_millis(50))
            .unwrap();
        loop {
            match stream.next() {
                Some(Ok(StreamEvent::Chunk(_))) => break,
                Some(Ok(StreamEvent::Idle)) => continue,
                other => panic!("expected the first chunk, got {:?}", other.map(|r| r.map(|_| ()))),
            }
        }
        let dropped_at = std::time::Instant::now();
        drop(stream);
        let seen = closed
            .recv_timeout(std::time::Duration::from_secs(8))
            .expect("the server never saw the connection close: the dropped stream held it open");
        let lag = seen.saturating_duration_since(dropped_at);
        assert!(
            lag < std::time::Duration::from_millis(1500),
            "the connection closed {lag:?} after the drop; it must close promptly"
        );
    }

    /// (#2889 review) Ticking changes WHEN the caller wakes, never WHAT it
    /// reads: the same chunks arrive, in the same order, with and without it.
    #[test]
    fn ticking_yields_the_same_chunks_as_the_plain_stream() {
        let contents = |chunks: Vec<ChatChunk>| -> Vec<String> {
            chunks
                .iter()
                .flat_map(|c| c.choices.iter().filter_map(|d| d.delta.content.clone()))
                .collect()
        };
        let gap = std::time::Duration::from_millis(30);
        let plain_client = LmStudioClient::with_base_url(sse_server_with_gaps(5, gap));
        let plain: Vec<ChatChunk> =
            plain_client.chat_streaming(&one_line_req()).unwrap().map(|c| c.unwrap()).collect();
        let ticking_client = LmStudioClient::with_base_url(sse_server_with_gaps(5, gap));
        let ticked: Vec<ChatChunk> = ticking_client
            .chat_streaming_ticking(&one_line_req(), std::time::Duration::from_millis(10))
            .unwrap()
            .filter_map(|e| match e.unwrap() {
                StreamEvent::Chunk(c) => Some(c),
                StreamEvent::Idle | StreamEvent::PromptProgress(_) => None,
            })
            .collect();
        assert_eq!(contents(plain.clone()), vec!["t0", "t1", "t2", "t3", "t4"]);
        assert_eq!(contents(ticked), contents(plain));
    }

    /// (#2889 review) A body read to its end hands its connection back to
    /// ureq's keep-alive pool; the drop-time shutdown must not reach it, or
    /// the next call on this client inherits a dead socket. (A stream ended
    /// by `data: [DONE]` stops short of the body's end and is never pooled;
    /// an endpoint that just ends the body without it, as this one does, is.)
    #[test]
    fn a_cleanly_finished_ticking_stream_leaves_its_pooled_connection_alive() {
        use std::io::{BufRead, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let served = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (a, sv) = (accepts.clone(), served.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut sock) = conn else { return };
                a.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sv2 = sv.clone();
                std::thread::spawn(move || {
                    let mut rd = std::io::BufReader::new(sock.try_clone().unwrap());
                    loop {
                        let mut content_length = 0usize;
                        let mut first = true;
                        loop {
                            let mut line = String::new();
                            if rd.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if line == "\r\n" && !first {
                                break;
                            }
                            first = false;
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if rd.read_exact(&mut body).is_err() {
                            return;
                        }
                        let payload = "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"t0\"}}]}\n\n";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                             Transfer-Encoding: chunked\r\n\r\n{:x}\r\n{payload}\r\n0\r\n\r\n",
                            payload.len()
                        );
                        // (#3405) Count the request BEFORE writing its
                        // response: the client can only finish the stream
                        // after reading these bytes, so the count is already
                        // visible when the test reads it. Counting after the
                        // write raced the client's assert.
                        sv2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if sock.write_all(resp.as_bytes()).is_err() {
                            return;
                        }
                        let _ = sock.flush();
                    }
                });
            }
        });
        let client = LmStudioClient::with_base_url(format!("http://{addr}/v1"));
        for call in 0..2 {
            let events: Vec<_> = client
                .chat_streaming_ticking(&one_line_req(), std::time::Duration::from_millis(20))
                .unwrap()
                .collect();
            assert!(
                events.iter().all(|e| e.is_ok()),
                "call {call} must stream cleanly on a reused connection"
            );
            assert!(
                events.iter().any(|e| matches!(e, Ok(StreamEvent::Chunk(_)))),
                "call {call} must deliver its chunk"
            );
        }
        assert_eq!(served.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            accepts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the second call reuses the first call's pooled connection"
        );
    }

    /// (#2889 review, C3) A call is "being written" from its name until its
    /// arguments form a whole JSON value — including a pause between pieces
    /// of arguments that stream in parts.
    #[test]
    fn writing_tool_name_holds_until_the_arguments_are_whole() {
        let tc = |name: Option<&str>, args: &str| -> ChatChunk {
            let mut f = serde_json::json!({"arguments": args});
            if let Some(n) = name {
                f["name"] = serde_json::json!(n);
            }
            serde_json::from_value(serde_json::json!({
                "id": "c",
                "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": f}]}}]
            }))
            .unwrap()
        };
        let mut acc = ChunkAccumulator::new();
        assert_eq!(acc.writing_tool_name(), None, "nothing named yet");
        acc.ingest(&tc(Some("write"), ""));
        assert_eq!(acc.writing_tool_name(), Some("write"), "named, no arguments yet");
        acc.ingest(&tc(None, r#"{"path":"a.txt","#));
        assert_eq!(acc.writing_tool_name(), Some("write"), "arguments still arriving");
        acc.ingest(&tc(None, r#""content":"hi"}"#));
        assert_eq!(acc.writing_tool_name(), None, "arguments complete: the call is written");
    }

    /// (#2889 review) A reader thread that panics is a failed stream, not a
    /// finished one: the caller must see an error, never a clean end that
    /// banks a truncated turn as complete.
    #[test]
    fn a_panicking_reader_thread_surfaces_as_an_error_not_a_clean_end() {
        let chunk: ChatChunk =
            serde_json::from_str(r#"{"id":"c","choices":[{"index":0,"delta":{"content":"t0"}}]}"#).unwrap();
        let mut yielded = false;
        let inner = std::iter::from_fn(move || {
            if yielded {
                panic!("reader blew up mid-stream");
            }
            yielded = true;
            Some(Ok(StreamItem::Chunk(chunk.clone())))
        });
        let mut stream = TickingStream::spawn(inner, std::time::Duration::from_millis(20));
        let mut saw_chunk = false;
        let mut saw_err = false;
        for ev in stream.by_ref() {
            match ev {
                Ok(StreamEvent::Chunk(_)) => saw_chunk = true,
                Ok(StreamEvent::Idle | StreamEvent::PromptProgress(_)) => {}
                Err(_) => saw_err = true,
            }
        }
        assert!(saw_chunk, "the chunk before the panic still arrives");
        assert!(saw_err, "a panicked reader must end the stream with an error");
    }

    // ─── (#2902 step 1b) the served model ────────────────────────────

    /// A non-streaming reply's own `model` field is parsed, so a turn's
    /// usage record can say which model actually answered; a reply without
    /// one parses as `None`, never a fabricated id.
    #[test]
    fn chat_response_parses_the_served_model_when_the_server_sends_one() {
        let with: ChatResponse = serde_json::from_str(
            r#"{"id":"x","model":"served-a","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
        assert_eq!(with.model.as_deref(), Some("served-a"));
        let without: ChatResponse = serde_json::from_str(
            r#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
        assert_eq!(without.model, None);
    }

    /// A streamed reply carries `model` on its chunks (OpenAI-compatible
    /// servers repeat it on every chunk); the accumulated response keeps it.
    /// An empty string is not a model id and must not overwrite a real one.
    #[test]
    fn accumulated_stream_carries_the_served_model_from_its_chunks() {
        let mut acc = ChunkAccumulator::new();
        for raw in [
            r#"{"id":"c","model":"served-b","choices":[{"index":0,"delta":{"role":"assistant","content":"a"}}]}"#,
            r#"{"id":"c","model":"","choices":[{"index":0,"delta":{"content":"b"},"finish_reason":"stop"}]}"#,
            r#"{"id":"c","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
        ] {
            let chunk: ChatChunk = serde_json::from_str(raw).unwrap();
            acc.ingest(&chunk);
        }
        assert_eq!(acc.into_response().model.as_deref(), Some("served-b"));

        let mut bare = ChunkAccumulator::new();
        let chunk: ChatChunk = serde_json::from_str(
            r#"{"id":"c","choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"}]}"#,
        )
        .unwrap();
        bare.ingest(&chunk);
        assert_eq!(bare.into_response().model, None, "absent on the wire, absent here");
    }

    /// (#2902 step 1b review) A `model` that is not a string (an object, a
    /// number) must not fail the whole reply's parse, as it did not before
    /// the field was read: it reads as `None`.
    #[test]
    fn a_non_string_model_is_ignored_not_fatal() {
        for model in [r#"{"name":"x"}"#, "7", "null", "[1]"] {
            let resp = format!(
                r#"{{"id":"x","model":{model},"choices":[{{"index":0,"message":{{"role":"assistant","content":"hi"}},"finish_reason":"stop"}}]}}"#
            );
            let r: ChatResponse = serde_json::from_str(&resp)
                .unwrap_or_else(|e| panic!("model={model}: reply must still parse: {e}"));
            assert_eq!(r.model, None, "model={model}");
            let chunk = format!(
                r#"{{"id":"c","model":{model},"choices":[{{"index":0,"delta":{{"content":"a"}}}}]}}"#
            );
            let c: ChatChunk = serde_json::from_str(&chunk)
                .unwrap_or_else(|e| panic!("model={model}: chunk must still parse: {e}"));
            assert_eq!(c.model, None, "model={model}");
        }
    }
}
