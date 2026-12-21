//! (#1222) Container-free single-turn chat calls, local and hosted (#1260), on `dispatch_internal`'s curl machinery.
//! Local and hosted differ only in the transport dialect; [`chat_messages`] is the one assembly (contract 6).

use crate::dispatch_internal::{remote_auth_header, remote_chat_completion};
use anyhow::Result;

/// `base_url` `None` uses `config_access::lmstudio_url()`, the precedence every other LMStudio caller uses.
pub struct SingleShotRequest<'a> {
    pub base_url: Option<&'a str>,
    /// The loaded LMStudio identifier (may be `darkmux:`-namespaced), resolved by the caller (`lms ps`).
    pub model: &'a str,
    pub system: &'a str,
    pub user: &'a str,
    pub temperature: f32,
    pub max_tokens: u32,
    pub timeout_seconds: u32,
}

/// `content` is `""` when empty or absent (some reasoning backends omit it on truncation): degeneracy is the
/// caller's call.
pub struct SingleShotReply {
    pub content: String,
    /// (#1444) `None` for a count the endpoint did not report. Whether reasoning is a subset of completion is
    /// provider-scoped: never derive one field from another.
    pub counts: darkmux_trajectory::UsageCounts,
    pub model: Option<String>,
    /// A Messages reply's `stop_reason` arrives already mapped, `max_tokens` as `length`.
    pub finish_reason: Option<String>,
}

impl SingleShotReply {
    /// (#3445) A reply cut off with some answer in it is not this.
    pub fn hit_cap_with_no_answer(&self) -> bool {
        self.finish_reason.as_deref() == Some("length") && self.content.trim().is_empty()
    }

    /// (#2902) The one writer of this call's `telemetry.tokens` payload; `role_id` decides its `purpose` (#2914).
    pub fn usage_payload(
        &self,
        call_kind: crate::usage::CallKind,
        role_id: Option<&str>,
        requested_model: &str,
        endpoint: &str,
        endpoint_id: Option<&str>,
    ) -> crate::usage::UsagePayload {
        crate::usage::usage_payload(
            &crate::usage::CallFacts {
                call_kind,
                role_id,
                requested_model,
                reported_model: self.model.as_deref(),
                endpoint,
                endpoint_id,
            },
            &self.counts,
        )
    }
}

/// (#1256) An empty (trimmed) `system` omits the system message entirely, matching the Phase A probe protocol.
pub fn local_chat_body(
    model: &str,
    system: &str,
    user: &str,
    temperature: f32,
    max_tokens: u32,
) -> serde_json::Value {
    chat_body(&ChatBody {
        dialect: darkmux_types::Dialect::ChatCompletionsMaxTokens,
        model,
        messages: chat_messages(system, user),
        max_tokens,
        temperature: Some(temperature),
        reasoning_effort: None,
    })
}

/// (#2902) The messages come from the caller; the dialect decides the rest.
pub struct ChatBody<'a> {
    pub dialect: darkmux_types::Dialect,
    pub model: &'a str,
    pub messages: serde_json::Value,
    pub max_tokens: u32,
    /// Never in `chat-completions`: hosted reasoning models reject it.
    pub temperature: Option<f32>,
    pub reasoning_effort: Option<&'a str>,
}

/// (#2902) THE host-side request-body builder, one per dialect; the runtime crate builds its own from `--dialect`.
pub fn chat_body(b: &ChatBody) -> serde_json::Value {
    use darkmux_types::Dialect;
    let mut body = serde_json::json!({ "model": b.model, "messages": b.messages });
    let obj = body.as_object_mut().expect("json! object literal");
    match b.dialect {
        Dialect::ChatCompletions => {
            obj.insert("max_completion_tokens".into(), b.max_tokens.into());
            if let Some(effort) = b.reasoning_effort {
                obj.insert("reasoning_effort".into(), effort.into());
            }
        }
        Dialect::Messages => return crate::messages_wire::body(b.model, &b.messages, b.max_tokens),
        Dialect::ChatCompletionsMaxTokens => {
            if let Some(t) = b.temperature {
                obj.insert("temperature".into(), serde_json::json!(t));
            }
            obj.insert("max_tokens".into(), b.max_tokens.into());
            obj.insert("stream".into(), false.into());
        }
    }
    body
}

/// (#1260, contract 6) The one message assembly both dialects share, so a remote seat's model sees exactly what a
/// local seat's sees.
pub(crate) fn chat_messages(system: &str, user: &str) -> serde_json::Value {
    if system.trim().is_empty() {
        serde_json::json!([{ "role": "user", "content": user }])
    } else {
        serde_json::json!([
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ])
    }
}

/// (#1260) No `temperature`: hosted reasoning models reject a non-default one. No `stream`.
pub fn hosted_chat_body(
    model: &str,
    system: &str,
    user: &str,
    max_tokens: u32,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    hosted_chat_body_in(darkmux_types::Dialect::ChatCompletions, model, system, user, max_tokens, None, reasoning_effort)
}

/// (#2902) An unmanaged server that takes `max_tokens` declares `"dialect": "chat-completions-max-tokens"`.
fn hosted_chat_body_in(
    dialect: darkmux_types::Dialect,
    model: &str,
    system: &str,
    user: &str,
    max_tokens: u32,
    temperature: Option<f32>,
    reasoning_effort: Option<&str>,
) -> serde_json::Value {
    chat_body(&ChatBody {
        dialect,
        model,
        messages: chat_messages(system, user),
        max_tokens,
        temperature,
        reasoning_effort,
    })
}

/// An explicit `base_url` override (the mock-model harness) goes through the same `lmstudio_chat_url` rule (#2902).
pub(crate) fn local_chat_url(base_url: Option<&str>) -> String {
    match base_url {
        Some(base) => darkmux_types::endpoint::lmstudio_chat_url(base),
        None => darkmux_types::ModelEndpoint::managed_lmstudio()
            .chat_url()
            .expect("the default endpoint is managed and always has a chat URL"),
    }
}

/// Inherits the shared 429 backoff ladder (30s, 60s, 120s): one call can block for minutes in the worst case.
pub fn single_shot_chat(req: &SingleShotRequest) -> Result<SingleShotReply> {
    let url = local_chat_url(req.base_url);
    let body = local_chat_body(
        req.model,
        req.system,
        req.user,
        req.temperature,
        req.max_tokens,
    );
    let resp = remote_chat_completion(&url, None, &body, req.timeout_seconds, None)?;
    Ok(extract_reply(&resp))
}

/// (#1260) `model` is the profile's model id (Azure's deployment name); nothing is loaded in LMStudio.
pub struct HostedSingleShotRequest<'a> {
    pub endpoint: &'a darkmux_types::ModelEndpoint,
    pub model: &'a str,
    pub system: &'a str,
    pub user: &'a str,
    pub max_tokens: u32,
    pub timeout_seconds: u32,
    /// (#3207) `None` for every work seat; the utility job passes its managed arm's 0.2.
    pub temperature: Option<f32>,
}

impl HostedSingleShotRequest<'_> {
    /// Also what a budget settle estimates an unreported prompt from.
    pub fn body(&self) -> Result<serde_json::Value> {
        Ok(hosted_chat_body_in(
            self.endpoint.resolved_dialect()?,
            self.model,
            self.system,
            self.user,
            self.max_tokens,
            self.temperature,
            self.endpoint.reasoning_effort.as_deref(),
        ))
    }
}

/// (#1260) Through the exact URL, auth and POST chain `dispatch_unmanaged` uses; the shared 429/503 backoff ladder
/// can block one call for minutes.
pub fn single_shot_chat_hosted(req: &HostedSingleShotRequest) -> Result<SingleShotReply> {
    let url = req.endpoint.chat_url()?;
    let auth = remote_auth_header(req.endpoint)?;
    let body = req.body()?;
    let resp = remote_chat_completion(&url, auth.as_ref(), &body, req.timeout_seconds, None)?;
    let reply = extract_reply(&resp);
    Ok(reply)
}

/// Runs only on a body `parse_hosted_response` already classified Ok.
pub(crate) fn extract_reply(resp: &serde_json::Value) -> SingleShotReply {
    let content = resp
        .pointer("/choices/0/message/content")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let counts = darkmux_trajectory::UsageCounts::of_reply(resp);
    let model = resp
        .get("model")
        .and_then(|m| m.as_str())
        .map(str::to_string);
    let finish_reason = resp
        .pointer("/choices/0/finish_reason")
        .and_then(|f| f.as_str())
        .map(str::to_string);
    SingleShotReply { content, counts, model, finish_reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch_internal::{parse_hosted_response, HostedCallError};
    use serial_test::serial;


    #[test]
    fn local_chat_body_has_local_dialect_keys() {
        let body = local_chat_body("darkmux:qwen3.6-35b-a3b", "sys", "user msg", 0.2, 512);
        assert_eq!(body["model"], "darkmux:qwen3.6-35b-a3b");
        // f32 -> f64 widening loses exactness: compare within tolerance.
        assert!((body["temperature"].as_f64().unwrap() - 0.2).abs() < 1e-6);
        assert_eq!(body["max_tokens"], 512);
        assert_eq!(body["stream"], false);
        assert!(
            body.get("max_completion_tokens").is_none(),
            "local dialect must use \"max_tokens\", never the hosted \"max_completion_tokens\" form"
        );
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "sys");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "user msg");
    }

    #[test]
    fn local_chat_body_omits_system_message_when_system_is_empty() {
        let body = local_chat_body("m", "", "user msg", 0.2, 512);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 1, "empty system -> exactly one message, the user turn");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "user msg");

        let whitespace_only = local_chat_body("m", "   \n", "user msg", 0.2, 512);
        assert_eq!(whitespace_only["messages"].as_array().unwrap().len(), 1);
    }

    // (#1256) Golden field sets transcribed from `probe-runner.py`'s `call_model` and `judge-runner.py`'s `call_judge`.

    fn assert_body_matches_golden_shape(body: &serde_json::Value, expected_temperature: f64, mut expected: serde_json::Value) {
        expected.as_object_mut().expect("golden fixture is an object").remove("temperature");
        let mut body_sans_temp = body.clone();
        body_sans_temp.as_object_mut().unwrap().remove("temperature");
        assert_eq!(
            body_sans_temp, expected,
            "every field but temperature must match Phase A's shape exactly"
        );
        assert!(
            (body["temperature"].as_f64().unwrap() - expected_temperature).abs() < 1e-6,
            "temperature: got {:?}, want ~{expected_temperature}",
            body["temperature"]
        );
        assert_eq!(
            body.as_object().unwrap().len(),
            5,
            "exactly 5 top-level fields (model, messages, temperature, max_tokens, stream) — \
             no extra field (tools, top_p, ...) beyond Phase A's shape"
        );
    }

    #[test]
    fn local_chat_body_matches_phase_a_probe_golden_request_body() {
        let body = local_chat_body("mistralai/devstral-small-2-2512", "", "PROMPT_PLACEHOLDER", 0.2, 3000);
        let expected = serde_json::json!({
            "model": "mistralai/devstral-small-2-2512",
            "messages": [
                { "role": "user", "content": "PROMPT_PLACEHOLDER" },
            ],
            "temperature": 0.2,
            "max_tokens": 3000,
            "stream": false,
        });
        assert_body_matches_golden_shape(&body, 0.2, expected);
    }

    #[test]
    fn local_chat_body_matches_phase_a_judge_golden_request_body() {
        let body = local_chat_body(
            "qwen3.6-35b-a3b-turboquant-mlx",
            "PERSONA_PLACEHOLDER",
            "USER_PLACEHOLDER",
            0.2,
            20_000,
        );
        let expected = serde_json::json!({
            "model": "qwen3.6-35b-a3b-turboquant-mlx",
            "messages": [
                { "role": "system", "content": "PERSONA_PLACEHOLDER" },
                { "role": "user", "content": "USER_PLACEHOLDER" },
            ],
            "temperature": 0.2,
            "max_tokens": 20000,
            "stream": false,
        });
        assert_body_matches_golden_shape(&body, 0.2, expected);
    }

    #[test]
    fn local_chat_body_round_trips_extreme_values() {
        let zero = local_chat_body("m", "sys", "user", 0.0, 0);
        assert_eq!(zero["temperature"].as_f64().unwrap(), 0.0);
        assert_eq!(zero["max_tokens"], 0);

        let negative_temp = local_chat_body("m", "sys", "user", -1.0, 1);
        assert_eq!(negative_temp["temperature"].as_f64().unwrap(), -1.0);

        let large_temp = local_chat_body("m", "sys", "user", 100.0, 1);
        assert_eq!(large_temp["temperature"].as_f64().unwrap(), 100.0);

        let max_tokens = local_chat_body("m", "sys", "user", 1.0, u32::MAX);
        assert_eq!(max_tokens["max_tokens"], u32::MAX);

        let nan_temp = local_chat_body("m", "sys", "user", f32::NAN, 1);
        assert!(
            nan_temp["temperature"].is_null(),
            "NaN temperature serializes to JSON null (serde_json has no NaN literal), got: {:?}",
            nan_temp["temperature"]
        );
    }

    #[test]
    fn local_chat_body_round_trips_json_breaking_content() {
        let system = "sys with \"quotes\", a \\backslash\\, and\nnewlines";
        let user = "user says 你好 🎉 and \"nested 'quotes'\"";
        let body = local_chat_body("m", system, user, 0.5, 10);

        let wire = serde_json::to_string(&body).expect("body must serialize");
        let parsed: serde_json::Value =
            serde_json::from_str(&wire).expect("serialized body must re-parse");
        assert_eq!(parsed["messages"][0]["content"], system);
        assert_eq!(parsed["messages"][1]["content"], user);
        assert!(wire.contains("\\\""), "embedded quote must be escaped on the wire");
        assert!(wire.contains("\\n"), "embedded newline must be escaped on the wire");
    }


    #[test]
    fn hosted_chat_body_matches_hosted_dialect_golden_shape() {
        let body = hosted_chat_body("gpt-5.1", "PERSONA_PLACEHOLDER", "USER_PLACEHOLDER", 20_000, None);
        let expected = serde_json::json!({
            "model": "gpt-5.1",
            "messages": [
                { "role": "system", "content": "PERSONA_PLACEHOLDER" },
                { "role": "user", "content": "USER_PLACEHOLDER" },
            ],
            "max_completion_tokens": 20000,
        });
        assert_eq!(body, expected, "hosted body must match the proven dispatch_unmanaged dialect exactly");
        assert_eq!(
            body.as_object().unwrap().len(),
            3,
            "exactly 3 top-level fields (model, messages, max_completion_tokens) — \
             no temperature (hosted reasoning models reject it), no stream, no local max_tokens"
        );
    }

    #[test]
    fn hosted_chat_body_reasoning_effort_is_the_only_optional_field() {
        let body = hosted_chat_body("gpt-5.1", "sys", "user", 16_384, Some("high"));
        assert_eq!(body["reasoning_effort"], "high");
        assert_eq!(
            body.as_object().unwrap().len(),
            4,
            "with an endpoint-declared reasoning_effort: exactly 4 top-level fields"
        );
        assert!(body.get("max_tokens").is_none(), "hosted dialect never carries the local cap form");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn hosted_and_local_bodies_share_identical_message_assembly() {
        for (system, user) in [
            ("", "probe user message"),
            ("   \n", "probe user message"),
            ("PERSONA", "judge user message"),
        ] {
            let local = local_chat_body("m", system, user, 0.2, 3000);
            let hosted = hosted_chat_body("m", system, user, 3000, Some("high"));
            assert_eq!(
                local["messages"], hosted["messages"],
                "message assembly must be byte-identical across dialects (system={system:?})"
            );
        }
        let hosted = hosted_chat_body("m", "", "u", 100, None);
        assert_eq!(hosted["messages"].as_array().unwrap().len(), 1);
        assert_eq!(hosted["messages"][0]["role"], "user");
    }

    #[test]
    fn local_chat_url_joins_base_and_v1_without_doubling() {
        assert_eq!(
            local_chat_url(Some("http://localhost:1234")),
            "http://localhost:1234/v1/chat/completions"
        );
        assert_eq!(
            local_chat_url(Some("http://localhost:1234/")),
            "http://localhost:1234/v1/chat/completions"
        );
        assert_eq!(
            local_chat_url(Some("http://localhost:1234/v1")),
            "http://localhost:1234/v1/chat/completions"
        );
        assert_eq!(
            local_chat_url(Some("http://localhost:1234/v1/")),
            "http://localhost:1234/v1/chat/completions"
        );
    }

    #[test]
    #[serial]
    fn local_chat_url_defaults_to_config_access_lmstudio_url() {
        // SAFETY: serialized via `#[serial]`; restored below.
        let prev = std::env::var("DARKMUX_LMSTUDIO_URL").ok();
        unsafe {
            std::env::set_var("DARKMUX_LMSTUDIO_URL", "http://192.168.1.5:1234");
        }
        assert_eq!(
            local_chat_url(None),
            "http://192.168.1.5:1234/v1/chat/completions"
        );
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_LMSTUDIO_URL", v),
                None => std::env::remove_var("DARKMUX_LMSTUDIO_URL"),
            }
        }
    }

    #[test]
    fn local_chat_url_full_chat_completions_base_is_a_documented_operator_error() {
        // A full `/v1/chat/completions` base is not trimmed: this pins the doubled path, it does not endorse it.
        assert_eq!(
            local_chat_url(Some("http://localhost:1234/v1/chat/completions")),
            "http://localhost:1234/v1/chat/completions/v1/chat/completions"
        );
    }

    #[test]
    fn local_chat_url_preserves_https_scheme() {
        assert_eq!(
            local_chat_url(Some("https://models.example.com:8443")),
            "https://models.example.com:8443/v1/chat/completions"
        );
    }

    #[test]
    fn local_chat_url_handles_portless_base() {
        assert_eq!(
            local_chat_url(Some("https://models.example.com")),
            "https://models.example.com/v1/chat/completions"
        );
    }


    #[test]
    fn extract_reply_pulls_content_tokens_and_model() {
        let resp = parse_hosted_response(
            br#"{"model":"darkmux:qwen3.6-35b-a3b","choices":[{"message":{"content":"ok"}}],"usage":{"total_tokens":42,"prompt_tokens":30,"completion_tokens":12}}"#,
        )
        .expect("well-formed success body classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.content, "ok");
        assert_eq!(reply.counts.total, Some(42));
        assert_eq!(reply.counts.prompt, Some(30));
        assert_eq!(reply.counts.completion, Some(12));
        assert_eq!(reply.model.as_deref(), Some("darkmux:qwen3.6-35b-a3b"));
    }

    #[test]
    fn hit_cap_with_no_answer_is_length_with_no_content() {
        let reply = |body: &str| extract_reply(&serde_json::from_str(body).unwrap());
        for body in [
            r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"message":{"content":" \n "},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"message":{"reasoning":"..."},"finish_reason":"length"}]}"#,
        ] {
            let r = reply(body);
            assert_eq!(r.finish_reason.as_deref(), Some("length"), "{body}");
            assert!(r.hit_cap_with_no_answer(), "{body}");
        }
        for body in [
            r#"{"choices":[{"message":{"content":"partial"},"finish_reason":"length"}]}"#,
            r#"{"choices":[{"message":{"content":""},"finish_reason":"stop"}]}"#,
            r#"{"choices":[{"message":{"content":""}}]}"#,
        ] {
            assert!(!reply(body).hit_cap_with_no_answer(), "{body}");
        }
    }

    #[test]
    fn extract_reply_empty_content_is_ok_empty_string() {
        let resp = parse_hosted_response(br#"{"choices":[{"message":{"content":""}}]}"#)
            .expect("empty-but-present content still classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.content, "");
        assert_eq!(reply.counts.total, None);
        assert_eq!(reply.model, None);
    }

    #[test]
    fn extract_reply_absent_content_is_ok_empty_string() {
        let resp = parse_hosted_response(
            br#"{"model":"m","choices":[{"message":{"role":"assistant"},"finish_reason":"length"}],"usage":{"total_tokens":128}}"#,
        )
        .expect("message object without a content field classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.content, "");
        assert_eq!(reply.counts.total, Some(128));
        assert_eq!(reply.model.as_deref(), Some("m"));
    }

    #[test]
    fn extract_reply_missing_usage_and_model_are_none() {
        let resp = parse_hosted_response(br#"{"choices":[{"message":{"content":"hi"}}]}"#)
            .expect("content-only body classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.content, "hi");
        assert_eq!(reply.counts.total, None);
        assert_eq!(reply.counts.prompt, None);
        assert_eq!(reply.counts.completion, None);
        assert_eq!(reply.counts.reasoning, None);
        assert_eq!(reply.counts.cached, None);
        assert_eq!(reply.model, None);
    }


    #[test]
    fn extract_reply_reasoning_and_cached_tokens_absent_when_usage_present_but_details_missing() {
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"ok"}}],"usage":{"prompt_tokens":30,"completion_tokens":12,"total_tokens":42}}"#,
        )
        .expect("well-formed body without details objects classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.counts.reasoning, None);
        assert_eq!(reply.counts.cached, None);
    }

    #[test]
    fn extract_reply_reasoning_and_cached_tokens_present() {
        // On this provider family reasoning is a subset of completion; a property of the fixture, not an invariant.
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"ok"}}],
                "usage":{"prompt_tokens":75,"completion_tokens":1186,"total_tokens":1261,
                "completion_tokens_details":{"reasoning_tokens":1024},
                "prompt_tokens_details":{"cached_tokens":64}}}"#,
        )
        .expect("well-formed hosted-reasoning body classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.counts.reasoning, Some(1024));
        assert_eq!(reply.counts.cached, Some(64));
        assert!(reply.counts.reasoning.unwrap() <= reply.counts.completion.unwrap());
    }

    /// (#1444) Numbers lifted from a recorded `gemini-2.5-flash` call.
    #[test]
    fn extract_reply_total_tokens_may_exceed_prompt_plus_completion() {
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"ok"}}],
                "usage":{"prompt_tokens":9970,"completion_tokens":128,"total_tokens":11598}}"#,
        )
        .expect("a provider total exceeding prompt+completion classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(
            reply.counts.total,
            Some(11598),
            "the endpoint's own total must survive verbatim, never be recomputed"
        );
        assert!(
            reply.counts.total.unwrap()
                > reply.counts.prompt.unwrap() + reply.counts.completion.unwrap()
        );
        assert_eq!(reply.counts.reasoning, None);
        assert_eq!(reply.counts.cached, None);
    }

    #[test]
    fn extract_reply_reasoning_tokens_true_zero_is_some_zero_not_none() {
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"ok"}}],
                "usage":{"prompt_tokens":30,"completion_tokens":12,"total_tokens":42,
                "completion_tokens_details":{"reasoning_tokens":0}}}"#,
        )
        .expect("well-formed body with explicit zero reasoning_tokens classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(
            reply.counts.reasoning,
            Some(0),
            "a reported zero must stay Some(0), distinguishable from a never-reported None"
        );
    }

    #[test]
    fn extract_reply_empty_choices_array_does_not_panic() {
        // Called directly, bypassing the classifier, to pin its own defensiveness.
        let resp = serde_json::json!({ "choices": [] });
        let reply = extract_reply(&resp);
        assert_eq!(reply.content, "");
        assert_eq!(reply.counts.total, None);
        assert_eq!(reply.model, None);
    }

    #[test]
    fn extract_reply_total_tokens_float_shape_is_none() {
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"hi"}}],"usage":{"total_tokens":42.0}}"#,
        )
        .expect("well-formed body with a float usage count still classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(
            reply.counts.total, None,
            "a float-shaped total_tokens does not extract as a u64"
        );
    }

    #[test]
    fn extract_reply_total_tokens_string_shape_is_none() {
        let resp = parse_hosted_response(
            br#"{"choices":[{"message":{"content":"hi"}}],"usage":{"total_tokens":"42"}}"#,
        )
        .expect("well-formed body with a string usage count still classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(
            reply.counts.total, None,
            "a string-shaped total_tokens does not extract as a u64"
        );
    }

    #[test]
    fn extract_reply_model_reflects_the_response_not_the_request() {
        let requested_model = "darkmux:qwen3.6-35b-a3b";
        let resp = parse_hosted_response(
            br#"{"model":"actual-served-model-v2","choices":[{"message":{"content":"hi"}}]}"#,
        )
        .expect("well-formed body classifies as Ok");
        let reply = extract_reply(&resp);
        assert_eq!(reply.model.as_deref(), Some("actual-served-model-v2"));
        assert_ne!(
            reply.model.as_deref(),
            Some(requested_model),
            "reply.model reports the server's actual value, not an echo of the request"
        );
    }


    #[test]
    fn shared_error_classification_still_applies_to_local_calls() {
        match parse_hosted_response(br#"{"error":{"code":401,"message":"bad key"}}"#) {
            Err(HostedCallError::Other(e)) => {
                assert!(e.to_string().contains("bad key"));
            }
            _ => panic!("expected a terminal Other error"),
        }
        match parse_hosted_response(br#"{"error":{"code":429,"message":"quota"}}"#) {
            Err(HostedCallError::RateLimited(msg)) => assert_eq!(msg, "quota"),
            _ => panic!("expected a retryable RateLimited error"),
        }
        match parse_hosted_response(br#"{"error":{"code":503,"message":"overloaded"}}"#) {
            Err(HostedCallError::ServerShed(msg)) => assert_eq!(msg, "overloaded"),
            _ => panic!("expected a retryable ServerShed error for 503"),
        }
        match parse_hosted_response(
            br#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"quota exceeded"}}]"#,
        ) {
            Err(HostedCallError::RateLimited(msg)) => assert!(msg.contains("quota exceeded")),
            _ => panic!("expected a retryable RateLimited error for an array-shaped 429"),
        }
        match parse_hosted_response(br#"[{"error":{"code":400,"message":"bad request"}}]"#) {
            Err(HostedCallError::Other(e)) => assert!(e.to_string().contains("bad request")),
            _ => panic!("expected a terminal Other error for an array-shaped non-429"),
        }
    }
}
