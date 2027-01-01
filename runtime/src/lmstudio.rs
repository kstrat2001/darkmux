
use anyhow::{anyhow, Context, Result};
use darkmux_trajectory::{url_authority::redact_urls_in, AuthKey, UsageCounts};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::time::Duration;

pub const DEFAULT_BASE_URL: &str = "http://host.docker.internal:1234/v1";

/// An idle bound (the silence between two reads), never an overall one: #2836.
pub const REQUEST_READ_TIMEOUT_SECS: u64 = 900;

pub const CONNECT_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "MessageWire")]
pub struct Message {
    pub role: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    /// Thinking-mode models put their output, JSON-mode replies included, here (#376);
    /// also read from mlx_lm.server's `reasoning`: #3295.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
}

/// Why `reasoning` folds into `reasoning_content`: #3295.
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
    /// Must be the last message: the backend continues a trailing assistant turn: #1221.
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,

    #[serde(rename = "type")]
    pub kind: String, // always "function" today

    pub function: FunctionCall,

    /// Vendor overflow that must round-trip verbatim (Google's thought_signature): #1214.
    // (#3112) Sorted as read: the standalone build's key order in every copy.
    #[serde(default, deserialize_with = "crate::key_order::sorted_option", skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,

    pub arguments: String,
}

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

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,

    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDef>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<String>,

    pub temperature: f32,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,

    /// Why JSON mode for the compactor: #372.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_format: Option<serde_json::Value>,
}

/// A `model` that is not a string reads as `None`, never failing the reply: #2902.
fn lenient_model_id<'de, D>(d: D) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = <serde_json::Value as Deserialize>::deserialize(d)?;
    Ok(v.as_str().map(str::to_string))
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatResponse {
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub id: String,
    /// Never filled in from the request: #2902.
    #[serde(default, deserialize_with = "lenient_model_id")]
    pub model: Option<String>,
    pub choices: Vec<Choice>,
    pub usage: Option<UsageCounts>,
    /// Recorded, never acted on: #3746, #3999.
    #[serde(skip)]
    pub stream_fault: Option<darkmux_trajectory::StreamFault>,
}

impl ChatResponse {
    pub fn served_model(&self) -> Option<&str> {
        self.model.as_deref().filter(|m| !m.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Choice {
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub index: u32,
    pub message: Message,

    pub finish_reason: String,
}

/// Mirrors `darkmux_types::Dialect`, which this crate cannot depend on: #2902.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    ChatCompletions,
    ChatCompletionsMaxTokens,
    /// Translated at this client's boundary so prompt caching works: #3162.
    Messages,
}

impl Dialect {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat-completions" => Some(Dialect::ChatCompletions),
            "chat-completions-max-tokens" => Some(Dialect::ChatCompletionsMaxTokens),
            "messages" => Some(Dialect::Messages),
            _ => None,
        }
    }
}

/// No `Debug`: `auth_headers` carries a live secret: #1187.
pub struct LmStudioClient {
    base_url: String,
    agent: ureq::Agent,
    /// Why a full URL override: #1187.
    chat_url_override: Option<String>,
    /// Read once from stdin, never a file, argv or env: #1187.
    auth_headers: Vec<(String, String)>,
    /// `None` keeps the rename-iff-`chat_url_override` rule: #2902.
    dialect: Option<Dialect>,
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

    pub fn with_base_url_and_read_timeout(
        base_url: impl Into<String>,
        read_timeout: Duration,
    ) -> Self {
        // Not `.timeout()`, the overall bound that would override this one: #2836.
        // Why `.redirects(0)`: #3790.
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_read(read_timeout)
            .timeout_connect(Duration::from_secs(CONNECT_TIMEOUT_SECS));
        let agent = crate::endpoint_relays::relayed(agent).build();
        Self {
            base_url: base_url.into(),
            agent,
            chat_url_override: None,
            auth_headers: Vec::new(),
            dialect: None,
            assistant_prefill: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn get_for_test(&self, url: &str) -> String {
        self.agent.get(url).call().map_or_else(|e| e.to_string(), |r| r.status_text().to_string())
    }

    /// Also marks a remote brain, whose requests rename `max_tokens`: #1187.
    pub fn with_chat_url(mut self, url: impl Into<String>) -> Self {
        self.chat_url_override = Some(url.into());
        self
    }

    pub fn with_assistant_prefill(mut self, prefill: crate::cut_turn::AssistantPrefill) -> Self {
        self.assistant_prefill = prefill;
        self
    }

    /// Why: #3833.
    pub fn carries_cut_turn_as_note(&self) -> bool {
        self.assistant_prefill == crate::cut_turn::AssistantPrefill::Restarts && !self.speaks_messages()
    }

    /// The word a run records for it; `None` where the dialect carries a cut turn its own way.
    pub fn cut_turn_handing(&self) -> Option<&'static str> {
        (!self.speaks_messages()).then(|| if self.carries_cut_turn_as_note() { "restarts" } else { "continues" })
    }

    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = Some(dialect);
        self
    }

    pub(crate) fn renames_cap(&self) -> bool {
        match self.dialect {
            Some(Dialect::ChatCompletions) => true,
            Some(Dialect::ChatCompletionsMaxTokens) | Some(Dialect::Messages) => false,
            None => self.is_remote_brain(),
        }
    }

    pub fn with_auth_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.auth_headers.push((name.into(), value.into()));
        self
    }

    fn is_remote_brain(&self) -> bool {
        self.chat_url_override.is_some()
    }

    fn effective_chat_url(&self) -> String {
        self.chat_url_override
            .clone()
            .unwrap_or_else(|| format!("{}/chat/completions", self.base_url))
    }

    /// Why `max_tokens` becomes `max_completion_tokens` for a remote brain: #1187.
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

    /// Read off a built body, so it is what the dialect really sends. Why: #3395.
    pub fn temperature_sent(&self, asked: f32) -> Option<f32> {
        let probe = ChatRequest {
            model: String::new(),
            messages: vec![Message::system(""), Message::user("")],
            tools: Vec::new(),
            tool_choice: None,
            temperature: asked,
            max_tokens: Some(1),
            response_format: None,
        };
        let body = self.request_body(&probe).ok()?;
        serde_json::from_value(body.get("temperature")?.clone()).ok()
    }

    fn speaks_messages(&self) -> bool {
        self.dialect == Some(Dialect::Messages)
    }

    fn apply_auth_headers(&self, req: ureq::Request) -> ureq::Request {
        let req = if self.speaks_messages() {
            req.set("anthropic-version", crate::messages_dialect::ANTHROPIC_VERSION)
        } else {
            req
        };
        self.auth_headers.iter().fold(req, |req, (name, value)| req.set(name, value))
    }

    fn auth_key(&self) -> AuthKey {
        AuthKey::of_headers(self.auth_headers.iter().map(|(_, value)| value.as_str())).and_url(&self.effective_chat_url())
    }

    pub fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        self.chat_within(req, None)
    }

    /// `limit` bounds the whole call; `None` leaves only the client's idle timeout: #2836.
    pub fn chat_within(&self, req: &ChatRequest, limit: Option<Duration>) -> Result<ChatResponse> {
        let url = self.effective_chat_url();
        let body = self.request_body(req)?;

        let request = self.apply_auth_headers(
            self.agent.post(&url).set("content-type", "application/json"),
        );
        let request = match limit {
            Some(limit) => request.timeout(limit),
            None => request,
        };
        // (#3112) The key order the standalone build sends, in every build.
        send_capturing_error(request.send_json(crate::key_order::sorted(body)), "chat")
            .and_then(|resp| self.read_chat(resp))
            .map_err(|e| without_key(e, &self.auth_key()))
    }

    fn read_chat(&self, resp: ureq::Response) -> Result<ChatResponse> {
        if self.speaks_messages() {
            let reply: serde_json::Value = resp.into_json().context("parsing the messages reply as JSON")?;
            return crate::messages_dialect::response(&reply);
        }
        resp.into_json::<ChatResponse>()
            .context("parsing LMStudio chat response as JSON")
    }

    /// Test-only; production streams through `chat_streaming_ticking`: #2889.
    #[cfg(test)]
    pub fn chat_streaming(
        &self,
        req: &ChatRequest,
    ) -> Result<Chunks<BufReader<Box<dyn std::io::Read + Send + Sync>>>> {
        let resp = self.send_streaming(req)?;
        Ok(self.chunk_stream(BufReader::new(resp.into_reader())).chunks())
    }

    fn send_streaming(&self, req: &ChatRequest) -> Result<ureq::Response> {
        let url = self.effective_chat_url();
        let body = if self.speaks_messages() {
            crate::messages_dialect::request_body(req, true)?
        } else {
            build_streaming_request_body(req, self.renames_cap())?
        };
        let request = self.apply_auth_headers(
            self.agent
                .post(&url)
                .set("content-type", "application/json")
                .set("accept", "text/event-stream"),
        );
        // (#3112) The key order the standalone build sends, in every build.
        send_capturing_error(request.send_json(crate::key_order::sorted(body)), "streaming")
            .map_err(|e| without_key(e, &self.auth_key()))
    }

    /// Why a second handle on the connection: #2889.
    pub fn chat_streaming_ticking(&self, req: &ChatRequest, tick: Duration) -> Result<TickingStream> {
        let resp = self.send_streaming(req)?;
        let closer = connection_handle(resp.local_addr(), resp.remote_addr());
        let inner = self.chunk_stream(BufReader::new(resp.into_reader()));
        let key = self.auth_key();
        let inner = inner.map(move |item| item.map_err(|e| without_key(e, &key)));
        Ok(TickingStream::spawn(inner, tick).with_closer(closer))
    }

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

/// Keeps the error-response body that ureq's `Display` drops: #1214. Refuses 3xx: #3790.
fn send_capturing_error(
    result: std::result::Result<ureq::Response, ureq::Error>,
    phase: &str,
) -> Result<ureq::Response> {
    match result {
        Ok(resp) if (300..400).contains(&resp.status()) => {
            let code = resp.status();
            Err(anyhow!(
                "endpoint returned HTTP {code} redirect on {phase} request; darkmux does not follow redirects; check the base URL"
            ))
        }
        Ok(resp) => Ok(resp),
        Err(ureq::Error::Status(code, resp)) => {
            let body = redact_urls_in(&resp.into_string().unwrap_or_default());
            Err(anyhow!(
                "endpoint returned HTTP {code} on {phase} request: {body}"
            ))
        }
        // ureq names the whole URL, credentials included: #3726.
        Err(ureq::Error::Transport(e)) => {
            let error = crate::endpoint_relays::why_unreachable(&e).unwrap_or_else(|| redact_urls_in(&e.to_string()));
            Err(anyhow!("{phase} request transport failure: {error}"))
        }
    }
}

/// An endpoint can echo the request it refused: #3791. The typed refusal the loop recovers from keeps its type.
fn without_key(e: anyhow::Error, key: &AuthKey) -> anyhow::Error {
    let Some(text) = key.redact(&format!("{e:#}")) else { return e };
    match e.downcast::<EndpointRefusedToolCall>() {
        Ok(refusal) => {
            let message = key.redact(&refusal.message).unwrap_or(refusal.message);
            anyhow!(EndpointRefusedToolCall { message })
        }
        Err(_) => anyhow!(text),
    }
}

/// Why `include_usage` (#360) and the remote rename (#1187).
pub(crate) fn build_streaming_request_body(req: &ChatRequest, remote: bool) -> Result<serde_json::Value> {
    let mut body = serde_json::to_value(req)?;
    let body_obj = body
        .as_object_mut()
        .ok_or_else(|| anyhow!("chat request did not serialize to a JSON object"))?;
    body_obj.insert("stream".to_string(), serde_json::Value::Bool(true));
    // Why: #360.
    body_obj.insert(
        "stream_options".to_string(),
        serde_json::json!({"include_usage": true}),
    );
    chat_completions_wire(body_obj, remote);
    Ok(body)
}

/// The one wire-shaping step for every chat-completions body; the conversation
/// the loop holds is never rewritten. Why no `tool_choice` without tools: #3829.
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

fn sends_tools(body: &serde_json::Map<String, serde_json::Value>) -> bool {
    body.get("tools").and_then(|t| t.as_array()).is_some_and(|t| !t.is_empty())
}

fn is_system_message(m: &serde_json::Value) -> bool {
    m.get("role").and_then(|r| r.as_str()) == Some("system")
}

/// Why one leading system message: #3828.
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

/// Why arguments that are not an object are normalized: #3826.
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

fn arguments_as_object(arguments: &str) -> Option<String> {
    match serde_json::from_str::<serde_json::Value>(arguments) {
        Ok(serde_json::Value::Object(_)) => None,
        _ => Some(crate::messages_dialect::tool_input(arguments).to_string()),
    }
}

/// Why a late system note goes out as a user message: #3824.
fn late_system_notes_as_user(messages: &mut [serde_json::Value]) {
    let leading = messages.iter().take_while(|m| is_system_message(m)).count();
    for m in messages.iter_mut().skip(leading).filter(|m| is_system_message(m)) {
        m["role"] = serde_json::Value::String("user".into());
    }
}

/// Why adjacent user messages go out as one: #3833.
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

/// Why no `temperature` in this dialect: #3147.
fn chat_completions_shape(body: &mut serde_json::Map<String, serde_json::Value>) {
    if let Some(mt) = body.remove("max_tokens") {
        body.insert("max_completion_tokens".to_string(), mt);
    }
    body.remove("temperature");
}


#[derive(Debug, Clone, Deserialize)]
pub struct ChatChunk {
    pub id: String,
    /// The accumulator keeps the first non-empty one: #2902.
    #[serde(default, deserialize_with = "lenient_model_id")]
    pub model: Option<String>,
    pub choices: Vec<ChoiceDelta>,
    #[serde(default)]
    pub usage: Option<UsageCounts>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChoiceDelta {
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    pub index: u32,
    #[serde(default)]
    pub delta: Delta,
    #[serde(default)]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Delta {
    // kept: serde-read for wire-shape parity, no caller reads it
    #[allow(dead_code)]
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub tool_calls: Option<Vec<ToolCallDelta>>,
    #[serde(default)]
    pub reasoning_content: Option<String>,
    /// mlx_lm.server's name for `reasoning_content`; read through
    /// [`Delta::reasoning_text`]: #3210.
    #[serde(default)]
    pub reasoning: Option<String>,
}

impl Delta {
    /// The first non-empty of the two, never summed: #3210.
    pub fn reasoning_text(&self) -> Option<&str> {
        fn text(f: &Option<String>) -> Option<&str> {
            f.as_deref().filter(|s| !s.is_empty())
        }
        text(&self.reasoning_content).or_else(|| text(&self.reasoning))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ToolCallDelta {
    /// Optional: Google's OpenAI-compatible layer omits it: #1212.
    #[serde(default)]
    pub index: Option<u32>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub function: Option<FunctionCallDelta>,
    /// Copied to the slot so it round-trips: #1214.
    // (#3112) Sorted as read, like `ToolCall::extra_content`.
    #[serde(default, deserialize_with = "crate::key_order::sorted_option")]
    pub extra_content: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FunctionCallDelta {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub arguments: Option<String>,
}

pub struct ChunkAccumulator {
    id: String,
    content: String,
    tool_call_slots: Vec<ToolCall>,
    finish_reason: Option<String>,
    usage: Option<UsageCounts>,
    reasoning_content: String,
    partial_count: u32,
    model: Option<String>,
    end_marked: bool,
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
            end_marked: false,
        }
    }

    pub fn mark_end(&mut self) {
        self.end_marked = true;
    }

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
                    // By index, else by id (#1212), else to the last open slot.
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
                    // Set once; a later `None` never clobbers it: #1214.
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

    /// The content streamed so far, for a call that ends without a response: #3839.
    pub fn content(&self) -> &str {
        &self.content
    }

    pub fn content_bytes(&self) -> usize {
        self.content.len()
    }

    /// Why separate from `content_bytes`: #2877.
    pub fn reasoning_bytes(&self) -> usize {
        self.reasoning_content.len()
    }

    /// Why tool-call bytes count: #2877.
    pub fn tool_call_bytes(&self) -> usize {
        self.tool_call_slots
            .iter()
            .map(|t| t.function.name.len() + t.function.arguments.len())
            .sum()
    }

    /// What the heartbeat's `generated_chars` carries: #2877.
    pub fn generated_bytes(&self) -> usize {
        self.content_bytes() + self.reasoning_bytes() + self.tool_call_bytes()
    }

    pub fn partial_count(&self) -> u32 {
        self.partial_count
    }

    pub fn has_tool_calls(&self) -> bool {
        !self.tool_call_slots.is_empty()
    }

    /// The call the model is writing now; `None` once its arguments are whole JSON: #2889.
    pub fn writing_tool_name(&self) -> Option<&str> {
        let slot = self.tool_call_slots.iter().rev().find(|s| !s.function.name.is_empty())?;
        let args = slot.function.arguments.trim();
        if serde_json::from_str::<serde::de::IgnoredAny>(args).is_ok() {
            return None;
        }
        Some(slot.function.name.as_str())
    }

    /// A never-set `finish_reason` reads as "stop": #905.
    pub fn into_response(self) -> ChatResponse {
        let ended = self.finish_reason.is_some() || self.end_marked;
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
            stream_fault: (!ended).then_some(darkmux_trajectory::StreamFault::ClosedEarly),
        }
    }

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

/// Why a cap on one SSE line: #231.
pub const MAX_SSE_LINE_BYTES: usize = 1 << 20;

/// Bytes, decoded by the caller once per line, so a split codepoint survives: #329.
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

/// The stream went quiet past the read timeout; a typed marker, never a string
/// match: #2836.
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

/// A chunk, or the engine's prefill progress: #3210.
#[derive(Debug)]
pub enum StreamItem {
    Chunk(ChatChunk),
    PromptProgress(darkmux_trajectory::PromptProgressSample),
    /// The server's own end mark (`[DONE]`, `message_stop`): #3999.
    Done,
}

pub struct ChunkStream<R: BufRead> {
    reader: R,
    done: bool,
    /// Set for the Messages dialect: #3162.
    messages: Option<crate::messages_dialect::StreamTranslator>,
}

impl<R: BufRead> ChunkStream<R> {
    pub fn new(reader: R) -> Self {
        Self { reader, done: false, messages: None }
    }

    pub fn translating_messages(mut self) -> Self {
        self.messages = Some(Default::default());
        self
    }

    #[cfg(test)]
    pub fn chunks(self) -> Chunks<R> {
        Chunks(self)
    }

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

/// Why an error payload reads like its Messages twin: #3299.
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

/// The endpoint refused the model's tool call; a typed marker so the loop ends the
/// turn, not the dispatch: #3839.
#[derive(Debug)]
pub struct EndpointRefusedToolCall {
    pub message: String,
}

impl std::fmt::Display for EndpointRefusedToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "endpoint sent an error event mid-stream: {}", self.message)
    }
}

impl std::error::Error for EndpointRefusedToolCall {}

const MALFORMED_CALL_LEAD: &str = "The model produced a malformed tool call: ";
const UNOFFERED_CALL_LEAD: &str = "The model called '";
const UNOFFERED_CALL_TAIL: &str = "' which is not among the offered tools";

/// Matched narrowly on the server's two templates: #3839.
pub(crate) fn names_a_refused_tool_call(message: &str) -> bool {
    if let Some(detail) = message.strip_prefix(MALFORMED_CALL_LEAD) {
        return !detail.trim().is_empty();
    }
    unoffered_tool_name(message).is_some()
}

pub(crate) fn unoffered_tool_name(message: &str) -> Option<&str> {
    let rest = message.strip_prefix(UNOFFERED_CALL_LEAD)?;
    let (name, _) = rest.split_once(UNOFFERED_CALL_TAIL)?;
    (!name.is_empty() && !name.contains('\'')).then_some(name)
}

#[cfg(test)]
pub struct Chunks<R: BufRead>(ChunkStream<R>);

#[cfg(test)]
impl<R: BufRead> Iterator for Chunks<R> {
    type Item = Result<ChatChunk>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            return match self.0.next()? {
                Ok(StreamItem::Chunk(c)) => Some(Ok(c)),
                Ok(StreamItem::PromptProgress(_) | StreamItem::Done) => continue,
                Err(e) => Some(Err(e)),
            };
        }
    }
}

/// An idle socket is a typed marker, not a broken transport: #2836.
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
        // Decoded once per whole line: #329.
        let mut line_bytes: Vec<u8> = Vec::new();
        loop {
            line_bytes.clear();
            match read_line_capped(&mut self.reader, &mut line_bytes, MAX_SSE_LINE_BYTES) {
                Ok(0) => {
                    self.done = true;
                    return None;
                }
                Ok(_) => {
                    let line = String::from_utf8_lossy(&line_bytes);
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    // Why: #3210.
                    if let Some(p) = darkmux_trajectory::PromptProgressSample::of_sse_line(trimmed) {
                        return Some(Ok(StreamItem::PromptProgress(p)));
                    }
                    if trimmed.is_empty() || trimmed.starts_with(':') {
                        continue; // event separator or comment / keepalive
                    }
                    if let Some(data) = trimmed.strip_prefix("data: ") {
                        if data == "[DONE]" {
                            self.done = true;
                            return Some(Ok(StreamItem::Done));
                        }
                        let data = data.to_string();
                        if let Some(item) = self.payload(&data) {
                            return Some(item.map(StreamItem::Chunk));
                        }
                        if self.done {
                            return Some(Ok(StreamItem::Done));
                        }
                    }
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(read_failure(e)));
                }
            }
        }
    }
}

pub enum StreamEvent {
    Chunk(ChatChunk),
    PromptProgress(darkmux_trajectory::PromptProgressSample),
    Idle,
    Done,
}

/// Why a reader thread with an idle tick, and a socket shutdown on drop: #2889.
/// Why not a short read timeout with retries: #3894.
pub struct TickingStream {
    rx: std::sync::mpsc::Receiver<Result<StreamItem>>,
    tick: Duration,
    done: bool,
    reader: Option<std::thread::JoinHandle<()>>,
    closer: Option<std::net::TcpStream>,
    /// Read to its end and maybe pooled, so the drop leaves it be: #2889.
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

    pub fn with_closer(mut self, closer: Option<std::net::TcpStream>) -> Self {
        self.closer = closer;
        self
    }
}

impl Drop for TickingStream {
    fn drop(&mut self) {
        if let Some(sock) = self.closer.take().filter(|_| !self.clean_end) {
            // Shutdown acts on the socket, so it also wakes the reader's blocked read: #2889.
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
        // Never join: without a closer the reader may block for the whole read timeout.
    }
}

/// Why found by walking this process's descriptors: #2889.
#[cfg(unix)]
fn connection_handle(local: std::net::SocketAddr, remote: std::net::SocketAddr) -> Option<std::net::TcpStream> {
    use std::os::fd::{FromRawFd, RawFd};
    let dir = std::fs::read_dir("/dev/fd").or_else(|_| std::fs::read_dir("/proc/self/fd")).ok()?;
    for entry in dir.flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse::<RawFd>().ok()) else {
            continue;
        };
        // SAFETY: the descriptor is only queried (getsockname/getpeername fail harmlessly
        // on a non-socket), and `ManuallyDrop` never closes it through this handle.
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
            Ok(Ok(StreamItem::Done)) => Some(Ok(StreamEvent::Done)),
            Ok(Err(e)) => Some(Err(e)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Some(Ok(StreamEvent::Idle)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.done = true;
                // A panicked reader is a failed stream, not a complete one: #2889.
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
pub(crate) mod tests {
    use super::*;


    /// Why: #1444.
    /// The dispatch.error record quotes this text. Why: #3726.
    #[test]
    fn a_transport_error_names_the_address_and_none_of_the_urls_credentials() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let local = LmStudioClient::with_base_url(format!("http://kain:s3cret@127.0.0.1:{port}/v1"));
        let hosted = LmStudioClient::with_base_url("http://unused/v1")
            .with_chat_url(format!("http://127.0.0.1:{port}/v1/chat/completions?access_token=s3cret"));
        for client in [local, hosted] {
            let req = one_line_req();
            let errors = [client.chat(&req).unwrap_err(), client.chat_streaming(&req).err().unwrap()];
            for err in errors.map(|e| format!("{e:#}")) {
                assert!(err.contains("request transport failure") && err.contains(&format!("127.0.0.1:{port}")), "{err}");
                assert!(!err.contains("s3cret"), "{err}");
            }
        }
    }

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


    /// Why: #360.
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
        assert_eq!(obj.get("model").and_then(|v| v.as_str()), Some("test-model"));
        assert!(obj.get("messages").and_then(|v| v.as_array()).is_some());
    }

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

    fn roles_and_texts(body: &serde_json::Value) -> Vec<(String, Option<String>)> {
        body["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .map(|m| (m["role"].as_str().unwrap_or_default().to_string(), m["content"].as_str().map(str::to_string)))
            .collect()
    }

    fn every_chat_completions_body(req: &ChatRequest) -> Vec<(&'static str, serde_json::Value)> {
        let remote = LmStudioClient::with_base_url("http://h:1234/v1").with_dialect(Dialect::ChatCompletions);
        vec![
            ("streaming", build_streaming_request_body(req, false).expect("streaming body")),
            ("remote streaming", build_streaming_request_body(req, true).expect("remote streaming body")),
            ("chat", LmStudioClient::with_base_url("http://h:1234/v1").request_body(req).expect("body")),
            ("remote chat", remote.request_body(req).expect("remote body")),
        ]
    }

    /// Why: #3824, #3828.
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
        assert_eq!(req.messages[5].role, "system");
        assert_eq!((req.messages[0].role.as_str(), req.messages[1].role.as_str()), ("system", "system"));
    }

    /// Why: #3833.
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
        assert_eq!(client(Restarts, Some(Dialect::Messages)).cut_turn_handing(), None);
    }

    /// Why: #3833.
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
        let after_tool = conversation_with_a_late_system_note();
        for (name, body) in every_chat_completions_body(&after_tool) {
            let roles: Vec<String> = roles_and_texts(&body).into_iter().map(|(r, _)| r).collect();
            assert_eq!(roles, ["system", "user", "assistant", "tool", "user"], "{name}");
        }
    }

    /// Why: #3828.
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

    /// Why: #3828.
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

    /// Why: #3826.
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
            assert_eq!(arguments(turns[1]), ["{\"command\":\"ls\"}"], "{name}");
        }
        let held: Vec<&str> =
            req.messages[3].tool_calls.iter().flatten().map(|c| c.function.arguments.as_str()).collect();
        assert_eq!(held, ["", "  ", "{\"command\": \"ls\"", "\"ls\"", "[1]", "{\"command\":  \"ls\"}"]);
    }

    /// Why: #3829.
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

    /// Why: #1187.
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

    /// Why: #2902.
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
        // Why: #3147.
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
        // ureq::Request has no header getter, so this only proves the chain runs.
        let client = LmStudioClient::with_base_url("http://unused:1234/v1")
            .with_auth_header("api-key", "secret-value-not-logged");
        let req = client.apply_auth_headers(client.agent.post("http://unused:1234/v1/chat/completions"));
        drop(req);
        assert_eq!(client.auth_headers.len(), 1);
    }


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
        let input = vec![b'x'; 2048];
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let err = read_line_capped(&mut r, &mut out, 512).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("512"));
    }

    #[test]
    fn read_line_capped_rejects_over_limit_even_with_terminator() {
        let mut input = vec![b'x'; 2048];
        input.push(b'\n');
        let mut r = std::io::BufReader::new(&input[..]);
        let mut out: Vec<u8> = Vec::new();
        let err = read_line_capped(&mut r, &mut out, 512).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    /// Why: #329. A capacity-2 BufReader forces the emoji across a `fill_buf` boundary.
    #[test]
    fn read_line_capped_preserves_multibyte_across_fill_buf_boundary() {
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
        // The cap is a const, so this sends 1.5 MiB against the real 1 MiB cap.
        let mut sse = b"data: ".to_vec();
        sse.extend(std::iter::repeat_n(b'x', 1_500_000));
        let mut iter = ChunkStream::new(&sse[..]).chunks();
        let first = iter.next();
        assert!(first.is_some(), "iterator must emit at least one Result");
        let err = first.unwrap().unwrap_err();
        assert!(
            err.to_string().contains("SSE read failed")
                || err.to_string().contains("cap"),
            "expected cap-violation error; got: {err}"
        );
        assert!(iter.next().is_none(), "iterator must terminate after cap error");
    }

    /// Why: #3299.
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

    /// Why: #3299.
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
        assert!(first_err(r#"{"nope":1}"#).starts_with("SSE chunk parse failed"));
    }

    /// Why: #3839.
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

    /// Why: #3839.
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
        let sse = "data: {\"error\":{\"message\":{\"text\":\"The model produced a malformed tool call: x\"}}}\n\n";
        let err = ChunkStream::new(sse.as_bytes()).chunks().next().expect("one item").expect_err("an error");
        assert!(err.downcast_ref::<EndpointRefusedToolCall>().is_none(), "{err}");
    }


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

    /// Why: #3210.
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
                StreamItem::Done => "done".to_string(),
            })
            .collect();
        assert_eq!(items, vec!["progress 512/2516", "progress 2516/2516", "chunk ok", "done"]);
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

    /// Google's OpenAI-compatible layer omits the index: #1212.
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

    /// Why: #1214.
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
        let msg = &resp.choices[0].message;
        let json = serde_json::to_value(msg).unwrap();
        assert_eq!(
            json.pointer("/tool_calls/0/extra_content/google/thought_signature")
                .and_then(|v| v.as_str()),
            Some("SIG_ABC"),
            "signature round-trips into the outgoing request shape"
        );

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

    /// Why: #3295.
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

    /// Why: #1212.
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
        acc.ingest(&tool_call_fragment_idx(None, None, None, Some(" ")));
        let resp = acc.into_response();
        let tcs = resp.choices[0].message.tool_calls.as_ref().unwrap();
        assert_eq!(tcs.len(), 2);
        assert_eq!(tcs[0].id, "g1");
        assert_eq!(tcs[0].function.name, "read");
        assert_eq!(tcs[1].id, "g2");
        assert_eq!(tcs[1].function.arguments, r#"{"pattern":"x"} "#);
    }

    /// Why: #1212.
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
                // Not `..Default::default()`: the streaming path is the only route these details
                // reach the trajectory: #1444.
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
        // Why "stop": #905.
        let mut acc = ChunkAccumulator::new();
        acc.ingest(&content_chunk("partial"));
        let resp = acc.into_response();
        assert_eq!(resp.choices[0].finish_reason, "stop");
    }

    #[test]
    fn accumulator_take_reasoning_content_separate_field() {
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

    /// Why: #2877.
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

    /// Why: #2877.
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

    /// Hand-rolled: httpmock 0.7 builds the whole body before sending, so it cannot
    /// control when bytes arrive.
    fn sse_server_with_gaps(chunks: usize, gap: std::time::Duration) -> String {
        use std::io::{BufRead, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            // Drain the body too: closing a socket with unread data sends RST, and the client
            // then fails with ECONNRESET instead of a clean end.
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
                // Chunked framing, so the body is a genuine stream.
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

    /// Why: #2836. Why serialized and sized by an absolute stall, and why a further
    /// flake means `#[ignore]`, not a wider margin: #3894.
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

    /// The bound must still fire: #2836.
    #[test]
    #[serial_test::serial]
    fn a_stream_that_goes_silent_past_the_bound_still_errors() {
        // Load only makes the gap longer, so this direction cannot flake.
        let url = sse_server_with_gaps(2, std::time::Duration::from_millis(1200));
        let client =
            LmStudioClient::with_base_url_and_read_timeout(url, std::time::Duration::from_millis(300));
        let err = drain(&client).expect_err("a 1200ms gap against a 300ms bound must not succeed");
        // Typed, not a string match: #2836.
        assert!(
            err.downcast_ref::<StreamWentSilent>().is_some(),
            "an idle stream must surface as StreamWentSilent, not a generic \
             transport failure — the caller routes on the type. got: {err}"
        );
    }


    pub(crate) fn one_line_req() -> ChatRequest {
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

    /// Why: #2889.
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

    /// Why: #2889.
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
                StreamEvent::Idle | StreamEvent::PromptProgress(_) | StreamEvent::Done => None,
            })
            .collect();
        assert_eq!(contents(plain.clone()), vec!["t0", "t1", "t2", "t3", "t4"]);
        assert_eq!(contents(ticked), contents(plain));
    }

    /// Why: #2889.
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
                        // Counted before the response is written, or the count races the client's assert: #3405.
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

    /// Why: #2889.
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

    /// Why: #2889.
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
                Ok(StreamEvent::Idle | StreamEvent::PromptProgress(_) | StreamEvent::Done) => {}
                Err(_) => saw_err = true,
            }
        }
        assert!(saw_chunk, "the chunk before the panic still arrives");
        assert!(saw_err, "a panicked reader must end the stream with an error");
    }


    /// Why: #2902.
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

    /// Why: #2902.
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

    /// Why: #2902.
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

    /// Why: #3790.
    #[test]
    fn runtime_client_refuses_redirects_and_never_forwards_api_key() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

        let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        target_listener.set_nonblocking(true).unwrap();
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_bg = Arc::clone(&target_hit);
        let target_stop = Arc::new(AtomicBool::new(false));
        let target_stop_bg = Arc::clone(&target_stop);
        let target_thread = std::thread::spawn(move || {
            while !target_stop_bg.load(Ordering::Relaxed) {
                if let Ok((mut s, _)) = target_listener.accept() {
                    target_hit_bg.store(true, Ordering::SeqCst);
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                } else {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        });

        let redir_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let redir_addr = redir_listener.local_addr().unwrap();
        let redir_thread = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = redir_listener.accept().unwrap();
                read_request(&mut s);
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });

        let client = LmStudioClient::with_base_url(format!("http://{redir_addr}/v1"))
            .with_auth_header("api-key", "secret-azure-key");
        let req = ChatRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![],
            tool_choice: None,
            temperature: 0.0,
            max_tokens: None,
            response_format: None,
        };

        let err_chat = client.chat(&req).unwrap_err().to_string();
        assert!(err_chat.contains("302") && err_chat.to_lowercase().contains("redirect"), "{err_chat}");

        let err_stream = client.chat_streaming(&req).err().expect("streaming must fail on 302").to_string();
        assert!(err_stream.contains("302") && err_stream.to_lowercase().contains("redirect"), "{err_stream}");

        let _ = redir_thread.join();
        target_stop.store(true, Ordering::Relaxed);
        let _ = target_thread.join();
        assert!(
            !target_hit.load(Ordering::SeqCst),
            "redirect target must never be contacted or receive api-key"
        );
    }

    const ECHOED_KEY: &str = "made-up-key-1234567890";

    /// The whole request: closing on unread bytes would reset the connection under the reply.
    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut got = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = std::io::Read::read(stream, &mut buf) {
            got.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&got).into_owned();
            let Some((head, body)) = text.split_once("\r\n\r\n") else { continue };
            let length = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok());
            if body.len() >= length.unwrap_or(0usize) {
                break;
            }
        }
        String::from_utf8_lossy(&got).into_owned()
    }

    /// Answers one request with `reply` made from the request it read.
    fn echo_server(reply: impl Fn(&str) -> String + Send + 'static) -> String {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let request = read_request(&mut s);
            assert!(request.contains(ECHOED_KEY), "the request carries the key");
            let _ = s.write_all(reply(&request).as_bytes());
        });
        format!("http://{addr}/v1")
    }

    fn keyed_client(base: String) -> LmStudioClient {
        LmStudioClient::with_base_url(base).with_auth_header("Authorization", format!("Bearer {ECHOED_KEY}"))
    }

    /// Why: #3791.
    #[test]
    fn an_endpoint_that_echoes_the_key_never_puts_it_in_an_error() {
        let refuse = |r: &str| format!("HTTP/1.1 401 No\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{r}", r.len());
        let chat = keyed_client(echo_server(refuse)).chat(&one_line_req()).unwrap_err();
        let stream = keyed_client(echo_server(refuse)).chat_streaming(&one_line_req()).err().expect("a 401 fails");
        for err in [chat, stream] {
            let text = format!("{err:#}");
            assert!(!text.contains(ECHOED_KEY), "{text}");
            assert!(text.contains("HTTP 401") && text.contains("[redacted key]"), "{text}");
        }
    }

    /// Why: #3726.
    #[test]
    fn an_endpoint_that_echoes_the_request_never_puts_the_urls_credentials_in_an_error() {
        let refuse = |r: &str| {
            let r = format!("{r}\nsee http://kain:other@docs/x?room=5");
            format!("HTTP/1.1 404 No\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{r}", r.len())
        };
        for password in ["s3cret-123", "s3cret-1234", "s3cret-12345"] {
            let at = echo_server(refuse).replace("http://", &format!("http://kain:{password}@"));
            let client = LmStudioClient::with_base_url(&at)
                .with_chat_url(format!("{at}/chat?room=5&access_token={ECHOED_KEY}"));
            let text = format!("{:#}", client.chat(&one_line_req()).unwrap_err());
            assert!(text.contains("HTTP 404") && text.contains("/v1/chat?room=5&") && text.contains("docs/x?room=5"), "{text}");
            assert!(text.to_lowercase().contains("authorization: basic [redacted key]"), "{text}");
            for secret in [ECHOED_KEY, password, "other"] {
                assert!(!text.contains(secret), "{secret}: {text}");
            }
        }
    }

    /// The URL's own user name and password arrive as a second header. Why: #3793.
    #[test]
    fn a_second_auth_header_is_sent_beside_the_first_and_neither_is_in_an_error() {
        let refuse = |r: &str| format!("HTTP/1.1 401 No\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{r}", r.len());
        let client = LmStudioClient::with_base_url(echo_server(refuse))
            .with_auth_header("api-key", ECHOED_KEY)
            .with_auth_header("Authorization", "Basic a2FpbjpzM2NyZXQhcGFzcw==");
        let text = format!("{:#}", client.chat(&one_line_req()).unwrap_err()).to_lowercase();
        assert!(text.contains("api-key: [redacted key]") && text.contains("authorization: basic [redacted key]"), "{text}");
    }

    /// Why: #3791.
    #[test]
    fn a_stream_that_errors_with_the_key_in_it_is_redacted_and_keeps_its_type() {
        let event = |message: String| {
            move |_: &str| {
                let data = serde_json::json!({"error": {"message": message}});
                format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\n")
            }
        };
        let first_error = |message: String| {
            keyed_client(echo_server(event(message)))
                .chat_streaming_ticking(&one_line_req(), Duration::from_secs(5))
                .unwrap()
                .find_map(|item| item.err())
                .expect("the stream fails")
        };
        let plain = first_error(format!("bad key {ECHOED_KEY}"));
        assert_eq!(plain.to_string(), "endpoint sent an error event mid-stream: bad key [redacted key]");
        let refused = first_error(format!("The model produced a malformed tool call: {ECHOED_KEY}"));
        let refused = refused.downcast::<EndpointRefusedToolCall>().expect("still the typed refusal");
        assert_eq!(refused.message, "The model produced a malformed tool call: [redacted key]");
    }
}
