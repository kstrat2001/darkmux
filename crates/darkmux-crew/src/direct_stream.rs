//! (#3211) A host-side dispatch's request streamed, so the fleet card reads PROMPT, GEN, then finished; the one curl
//! call is unchanged, and the SSE body is put back together as the unstreamed reply (Messages too, #316).

use darkmux_flow::payload::{DispatchHeartbeatPayload, DispatchTurnPayload, TurnUsage};
use serde_json::Value;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Shape {
    /// `choices[0].delta`, `finish_reason`, `[DONE]`.
    #[default]
    Chat,
    /// Typed events: `content_block_delta`, `message_delta`, `message_stop`.
    Messages,
}

impl Shape {
    pub(crate) fn of(dialect: darkmux_types::Dialect) -> Self {
        Shape::messages_if(dialect == darkmux_types::Dialect::Messages)
    }

    pub(crate) fn messages_if(messages: bool) -> Self {
        if messages { Shape::Messages } else { Shape::Chat }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SseProgress {
    /// A retried call's model time starts at its last attempt, never at the first (backoff excluded).
    pub started: Option<std::time::Instant>,
    /// `delta.content` only.
    pub content_chars: u64,
    /// Answer and reasoning text.
    pub generated_chars: u64,
    /// The end marker excluded.
    pub chunks: u64,
    /// A role-only chunk and a usage-only event are not counted: they are not output.
    pub output_events: u64,
    pub first_output_at: Option<std::time::Instant>,
    /// (#3210) The latest prefill progress the engine reported, when it reports any.
    pub prompt: Option<darkmux_trajectory::PromptProgressSample>,
}

/// A chat-completions stream also asks for `stream_options.include_usage`, so the reply's counts survive.
pub(crate) fn stream_body(body: &Value, shape: Shape) -> Value {
    let mut b = body.clone();
    if let Some(obj) = b.as_object_mut() {
        obj.insert("stream".into(), true.into());
        if shape == Shape::Chat {
            obj.insert("stream_options".into(), serde_json::json!({ "include_usage": true }));
        }
    }
    b
}

/// A server that sends both `reasoning_content` and `reasoning` sends one text twice: the first non-empty is read,
/// never their sum.
fn delta_text(event: &Value, shape: Shape) -> (&str, &str) {
    if shape == Shape::Messages {
        let delta = event.get("delta").filter(|_| event["type"] == "content_block_delta");
        let text = |key: &str| delta.and_then(|d| d.get(key)).and_then(Value::as_str).unwrap_or("");
        return (text("text"), text("thinking"));
    }
    let delta = event.pointer("/choices/0/delta");
    let text = |key: &str| delta.and_then(|d| d.get(key)).and_then(Value::as_str).filter(|s| !s.is_empty());
    (text("content").unwrap_or(""), text("reasoning_content").or_else(|| text("reasoning")).unwrap_or(""))
}

fn delta_chars(event: &Value, shape: Shape) -> (u64, u64) {
    let (content, reasoning) = delta_text(event, shape);
    let content = content.chars().count() as u64;
    (content, content + reasoning.chars().count() as u64)
}

/// A comment line (`:`) counts: OpenRouter sends one before its events.
fn is_sse(text: &str) -> bool {
    let first = text.lines().map(str::trim_start).find(|l| !l.is_empty()).unwrap_or("");
    ["data:", "event:", "id:", "retry:", ":"].iter().any(|p| first.starts_with(p))
}

/// A stream without either was cut off.
fn finished(text: &str, shape: Shape) -> bool {
    if shape == Shape::Messages {
        return data_lines(text).filter_map(|d| serde_json::from_str::<Value>(d).ok()).any(|e| {
            e["type"] == "message_stop" || (e["type"] == "message_delta" && e.pointer("/delta/stop_reason").is_some_and(|r| !r.is_null()))
        });
    }
    text.lines().filter_map(|l| l.strip_prefix("data:")).any(|d| d.trim() == "[DONE]")
        || data_lines(text)
            .filter_map(|d| serde_json::from_str::<Value>(d).ok())
            .any(|e| e.pointer("/choices/0/finish_reason").is_some_and(|f| !f.is_null()))
}

fn data_lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(str::trim)
        .filter(|d| !d.is_empty() && *d != "[DONE]")
}

#[derive(Debug, Default)]
pub(crate) struct SseTail {
    pending: Vec<u8>,
    shape: Shape,
    pub progress: SseProgress,
}

impl SseTail {
    pub(crate) fn new(shape: Shape) -> Self {
        SseTail { shape, ..SseTail::default() }
    }

    pub(crate) fn sent_at(started: std::time::Instant, shape: Shape) -> Self {
        SseTail { progress: SseProgress { started: Some(started), ..SseProgress::default() }, ..SseTail::new(shape) }
    }

    /// `true` when it completed at least one event or (#3210) a new prefill progress report.
    pub(crate) fn feed(&mut self, bytes: &[u8]) -> bool {
        self.pending.extend_from_slice(bytes);
        let Some(end) = self.pending.iter().rposition(|b| *b == b'\n') else {
            return false;
        };
        let complete: Vec<u8> = self.pending.drain(..=end).collect();
        let before = (self.progress.chunks, self.progress.prompt);
        let text = String::from_utf8_lossy(&complete);
        // (#3210) The latest report wins.
        if let Some(p) = text.lines().rev().find_map(darkmux_trajectory::PromptProgressSample::of_sse_line) {
            self.progress.prompt = Some(p);
        }
        for data in data_lines(&text) {
            let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
            let (content, generated) = delta_chars(&event, self.shape);
            if generated > 0 {
                if self.progress.first_output_at.is_none() {
                    self.progress.first_output_at = Some(std::time::Instant::now());
                }
                self.progress.output_events += 1;
            }
            self.progress.content_chars += content;
            self.progress.generated_chars += generated;
            self.progress.chunks += 1;
        }
        (self.progress.chunks, self.progress.prompt) != before
    }
}

/// `None` when `body` is not SSE (the caller reads it as it is); `Some(Err)` when the stream was cut off, so a partial
/// reply is never read as a whole one.
pub(crate) fn assemble(body: &[u8], shape: Shape) -> Option<Result<Vec<u8>, String>> {
    let text = String::from_utf8_lossy(body);
    if !is_sse(&text) {
        return None;
    }
    if let Some(err) = data_lines(&text).filter_map(|d| serde_json::from_str::<Value>(d).ok()).find(|e| e.get("error").is_some()) {
        return Some(Ok(err.to_string().into_bytes()));
    }
    if !finished(&text, shape) {
        return Some(Err(match shape {
            Shape::Chat => "the streamed reply ended with no [DONE] and no finish_reason",
            Shape::Messages => "the streamed reply ended with no message_stop and no stop_reason",
        }
        .to_string()));
    }
    Some(Ok(match shape {
        Shape::Chat => reassemble(&text),
        Shape::Messages => reassemble_messages(&text),
    }))
}

fn reassemble_messages(text: &str) -> Vec<u8> {
    let mut text_out = String::new();
    let mut reply = serde_json::json!({ "type": "message", "role": "assistant" });
    let mut usage = serde_json::Map::new();
    for data in data_lines(text) {
        let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
        text_out.push_str(delta_text(&event, Shape::Messages).0);
        let counts = merge_message_event(&event, &mut reply);
        // A later count replaces an earlier one: `message_delta`'s output tokens are the final total.
        for (k, v) in counts.and_then(Value::as_object).into_iter().flatten().filter(|(_, v)| !v.is_null()) {
            usage.insert(k.clone(), v.clone());
        }
    }
    reply["content"] = serde_json::json!([{ "type": "text", "text": text_out }]);
    if !usage.is_empty() {
        reply["usage"] = Value::Object(usage);
    }
    reply.to_string().into_bytes()
}

/// A null stop reason is no value.
fn merge_message_event<'e>(event: &'e Value, reply: &mut Value) -> Option<&'e Value> {
    match event["type"].as_str() {
        Some("message_start") => {
            for key in ["id", "model"] {
                if let Some(v) = event.pointer(&format!("/message/{key}")).filter(|v| !v.is_null()) {
                    reply[key] = v.clone();
                }
            }
            event.pointer("/message/usage")
        }
        Some("message_delta") => {
            if let Some(r) = event.pointer("/delta/stop_reason").filter(|r| !r.is_null()) {
                reply["stop_reason"] = r.clone();
            }
            event.get("usage")
        }
        _ => None,
    }
}

fn reassemble(text: &str) -> Vec<u8> {
    let mut content = String::new();
    let mut reasoning = String::new();
    let (mut finish, mut usage, mut model) = (Value::Null, Value::Null, Value::Null);
    for data in data_lines(text) {
        let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
        let (c, r) = delta_text(&event, Shape::Chat);
        content.push_str(c);
        reasoning.push_str(r);
        if let Some(f) = event.pointer("/choices/0/finish_reason").filter(|f| !f.is_null()) {
            finish = f.clone();
        }
        if let Some(u) = event.get("usage").filter(|u| !u.is_null()) {
            usage = u.clone();
        }
        if let Some(m) = event.get("model").filter(|m| !m.is_null()) {
            model = m.clone();
        }
    }
    let mut message = serde_json::json!({ "role": "assistant", "content": content });
    if !reasoning.is_empty() {
        message["reasoning_content"] = reasoning.into();
    }
    let mut reply = serde_json::json!({ "choices": [{ "message": message, "finish_reason": finish }] });
    if !usage.is_null() {
        reply["usage"] = usage;
    }
    if !model.is_null() {
        reply["model"] = model;
    }
    reply.to_string().into_bytes()
}

/// The first event at once (the first proof the model is writing), then one per `interval`.
#[derive(Debug)]
pub(crate) struct HeartbeatGate {
    interval: std::time::Duration,
    last: Option<std::time::Instant>,
}

impl HeartbeatGate {
    pub(crate) fn new(interval: std::time::Duration) -> Self {
        HeartbeatGate { interval, last: None }
    }

    pub(crate) fn due(&mut self, now: std::time::Instant) -> bool {
        let due = self.last.is_none_or(|prev| now.duration_since(prev) >= self.interval);
        if due {
            self.last = Some(now);
        }
        due
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

const TURN: u64 = 1;

/// Sized as the container path counts it; the scope reads PROMPT from it.
pub(crate) fn opener(prompt_chars: u64) -> DispatchHeartbeatPayload {
    DispatchHeartbeatPayload {
        turn_seq: TURN,
        partial_index: None,
        cumulative_chars: 0,
        sampled_at_ms: Some(now_ms()),
        generated_chars: Some(0),
        prompt_chars: Some(prompt_chars),
        phase: None,
        tool_name: None,
        prompt_processed: None,
        prompt_total: None,
        hub_relay: None,
        step_id: None,
        context: None,
    }
}

/// (#3210) GEN, or PROMPT's progress while only prefill reports have arrived (no chunk index).
pub(crate) fn chunk_beat(p: &SseProgress) -> DispatchHeartbeatPayload {
    DispatchHeartbeatPayload {
        partial_index: (p.chunks > 0).then_some(p.chunks),
        cumulative_chars: p.content_chars,
        generated_chars: Some(p.generated_chars),
        prompt_chars: None,
        prompt_processed: p.prompt.map(|s| s.processed),
        prompt_total: p.prompt.map(|s| s.total),
        ..opener(0)
    }
}

/// Usage is `null` when the reply reported none; model time only when the reply streamed.
pub(crate) fn turn(reply: &Value, counts: &darkmux_trajectory::UsageCounts, generation_ms: Option<u64>) -> DispatchTurnPayload {
    let finish = reply.pointer("/choices/0/finish_reason").and_then(Value::as_str).unwrap_or("unknown");
    let reported = [counts.prompt, counts.completion, counts.total, counts.reasoning, counts.cached];
    DispatchTurnPayload {
        turn_seq: TURN,
        finish_reason: finish.chars().take(64).collect(),
        tool_calls_count: 0,
        usage: reported.iter().any(Option::is_some).then_some(TurnUsage {
            prompt_tokens: counts.prompt,
            completion_tokens: counts.completion,
            total_tokens: counts.total,
            reasoning_tokens: counts.reasoning,
            cached_tokens: counts.cached,
        }),
        turns_so_far: Some(TURN),
        generation_ms,
        tool_paths: None,
        tool_names: None,
        step_id: None,
        context: None,
    }
}

/// `streams`: every dialect does, until an endpoint refuses the streamed request.
pub(crate) struct TurnEvidence<F: Fn(darkmux_flow::Payload)> {
    emit: F,
    gate: HeartbeatGate,
    /// (#3210) Which generation beats also ride the fleet hub.
    relay: darkmux_flow::HubRelayGate,
    shape: Shape,
    pub streams: bool,
    started: Option<std::time::Instant>,
    first_token_ms: Option<u64>,
    output_events: u64,
}

impl<F: Fn(darkmux_flow::Payload)> TurnEvidence<F> {
    pub(crate) fn open(dialect: darkmux_types::Dialect, prompt_chars: u64, interval: std::time::Duration, emit: F) -> Self {
        emit(darkmux_flow::Payload::DispatchTurnHeartbeat(opener(prompt_chars)));
        TurnEvidence {
            emit,
            gate: HeartbeatGate::new(interval),
            relay: darkmux_flow::HubRelayGate::default(),
            shape: Shape::of(dialect),
            streams: true,
            started: None,
            first_token_ms: None,
            output_events: 0,
        }
    }

    /// An endpoint that refuses the streamed request (an older API rejecting `stream_options`) is asked once more
    /// unstreamed. Returns the reply and the body sent.
    pub(crate) fn send(
        &mut self,
        plain: Value,
        mut send: impl FnMut(&Value, Option<&mut dyn FnMut(&SseProgress)>) -> anyhow::Result<Value>,
        refused_streaming: impl Fn(&anyhow::Error) -> bool,
    ) -> (anyhow::Result<Value>, Value) {
        if !self.streams {
            return (send(&plain, None), plain);
        }
        let streamed = stream_body(&plain, self.shape);
        let reply = self.with_progress(|on| send(&streamed, Some(on)));
        match reply {
            Err(e) if refused_streaming(&e) => {
                self.streams = false;
                (send(&plain, None), plain)
            }
            reply => (reply, streamed),
        }
    }

    fn with_progress<R>(&mut self, call: impl FnOnce(&mut dyn FnMut(&SseProgress)) -> R) -> R {
        let (gate, relay, emit, started, first_token, output_events) =
            (&mut self.gate, &mut self.relay, &self.emit, &mut self.started, &mut self.first_token_ms, &mut self.output_events);
        let mut on = |p: &SseProgress| {
            *started = p.started.or(*started);
            // The heartbeat gate coalesces; the first-text instant must not.
            if first_token.is_none() {
                if let (Some(t0), Some(at)) = (*started, p.first_output_at) {
                    *first_token = Some(at.saturating_duration_since(t0).as_millis() as u64);
                }
            }
            *output_events = (*output_events).max(p.output_events);
            if gate.due(std::time::Instant::now()) {
                // (#3210) One generation beat per 20 s also rides the hub.
                let mut beat = chunk_beat(p);
                relay.mark(&mut beat);
                emit(darkmux_flow::Payload::DispatchTurnHeartbeat(beat));
            }
        };
        call(&mut on)
    }

    /// Absent when the call did not stream, or no text arrived.
    pub(crate) fn first_token_ms(&self) -> Option<u64> {
        self.streams.then_some(self.first_token_ms).flatten()
    }

    pub(crate) fn output_events(&self) -> Option<u64> {
        self.streams.then_some(self.output_events).filter(|n| *n > 0)
    }

    /// Absent when nothing streamed.
    pub(crate) fn ended(&self, reply: &Value, counts: &darkmux_trajectory::UsageCounts) {
        let generation_ms = self.started.filter(|_| self.streams).map(|t| t.elapsed().as_millis() as u64);
        (self.emit)(darkmux_flow::Payload::DispatchTurn(turn(reply, counts, generation_ms)));
    }
}

#[cfg(test)]
#[path = "direct_stream_tests.rs"]
mod tests;
