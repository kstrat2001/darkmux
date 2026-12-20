//! (#3833) How a cut-off turn reaches an endpoint that does not continue a
//! trailing assistant message.
//!
//! The loop hands a turn cut off at the output limit back as a trailing
//! assistant message (`Message::assistant_prefill`), and LM Studio continues
//! it mid-sentence. A server that applies the chat template as written
//! (Genie, `mlx_lm.server`, vLLM without `continue_final_message`) renders
//! that message as a closed turn and opens a fresh one, so the model starts
//! the turn over. The endpoint declares which it does (`assistant_prefill`
//! in `profiles.json`, passed as `--assistant-prefill`); where it restarts,
//! the trailing assistant message goes on the wire as a `[darkmux-runtime]`
//! note carrying the same text, so no request ends on an assistant message
//! and the model still receives what it had written. Only the wire changes:
//! the conversation the loop holds keeps the prefill, as the `messages`
//! dialect's [`crate::messages_dialect::CONTINUE_CUT_TURN`] does.

/// What the endpoint does with a conversation that ends on an assistant
/// message. Mirrors `darkmux_types::endpoint::AssistantPrefill` (this crate
/// cannot depend on darkmux-types; the spellings are the contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AssistantPrefill {
    /// It continues that message (LM Studio): the prefill is sent as it is.
    /// The runtime's default, so a dispatch with no `--assistant-prefill`
    /// sends what it always sent.
    #[default]
    Continues,
    /// It closes that message and opens a new turn: the prefill goes on the
    /// wire as a note.
    Restarts,
}

impl AssistantPrefill {
    /// The host's spelling (`AssistantPrefill::as_str` in darkmux-types).
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "continues" => Some(AssistantPrefill::Continues),
            "restarts" => Some(AssistantPrefill::Restarts),
            _ => None,
        }
    }
}

/// The note's text ahead of the cut-off turn's own.
pub const CUT_TURN_NOTE_OPEN: &str =
    "[darkmux-runtime] Your previous turn was cut off at the output limit. \
This is what it had written:\n\n<previous_turn>\n";

/// The note's text after the cut-off turn's own.
pub const CUT_TURN_NOTE_CLOSE: &str =
    "\n</previous_turn>\n\nContinue that turn exactly where it stopped, \
without repeating anything already written.";

/// The note that carries `written`, the cut-off turn's text, forward.
pub fn note(written: &str) -> String {
    format!("{CUT_TURN_NOTE_OPEN}{written}{CUT_TURN_NOTE_CLOSE}")
}

/// A trailing assistant message in a chat-completions body becomes a `user`
/// note carrying its text (the role every later runtime note goes out in,
/// `lmstudio::late_system_notes_as_user`). One with no text carries nothing
/// forward and is dropped. Any other body is left as it is.
pub fn carry_forward(body: &mut serde_json::Value) {
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return;
    };
    let Some(last) = messages.last() else { return };
    if last.get("role").and_then(|r| r.as_str()) != Some("assistant") {
        return;
    }
    let written = last
        .get("content")
        .and_then(|c| c.as_str())
        .unwrap_or_default()
        .to_string();
    messages.pop();
    if !written.trim().is_empty() {
        messages.push(serde_json::json!({ "role": "user", "content": note(&written) }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_hosts_spellings_parse_and_nothing_else_does() {
        assert_eq!(
            AssistantPrefill::parse("continues"),
            Some(AssistantPrefill::Continues)
        );
        assert_eq!(
            AssistantPrefill::parse("restarts"),
            Some(AssistantPrefill::Restarts)
        );
        assert_eq!(AssistantPrefill::parse("Restarts"), None);
        assert_eq!(AssistantPrefill::parse(""), None);
        assert_eq!(AssistantPrefill::default(), AssistantPrefill::Continues);
    }

    /// (contract 6) The note's exact text.
    #[test]
    fn the_note_is_frozen_text() {
        assert_eq!(
            note("<think>\nso I"),
            "[darkmux-runtime] Your previous turn was cut off at the output limit. This is what it had \
             written:\n\n<previous_turn>\n<think>\nso I\n</previous_turn>\n\nContinue that turn exactly where \
             it stopped, without repeating anything already written."
        );
    }

    #[test]
    fn a_trailing_assistant_message_becomes_a_note_with_its_text() {
        let mut body = json!({ "model": "m", "messages": [
            { "role": "system", "content": "s" },
            { "role": "user", "content": "u" },
            { "role": "assistant", "content": "<think>\nso I" },
        ]});
        carry_forward(&mut body);
        assert_eq!(
            body,
            json!({ "model": "m", "messages": [
                { "role": "system", "content": "s" },
                { "role": "user", "content": "u" },
                { "role": "user", "content": note("<think>\nso I") },
            ]})
        );
    }

    #[test]
    fn a_trailing_assistant_message_with_no_text_is_dropped() {
        for content in [json!(""), json!("  \n"), serde_json::Value::Null] {
            let mut body = json!({ "messages": [{ "role": "user", "content": "u" }, { "role": "assistant", "content": content }] });
            carry_forward(&mut body);
            assert_eq!(
                body,
                json!({ "messages": [{ "role": "user", "content": "u" }] })
            );
        }
    }

    #[test]
    fn a_body_that_does_not_end_on_an_assistant_message_is_untouched() {
        let bodies = [
            json!({ "messages": [{ "role": "user", "content": "u" }] }),
            json!({ "messages": [{ "role": "assistant", "content": "a" }, { "role": "tool", "content": "t" }] }),
            json!({ "messages": [] }),
            json!({ "model": "m" }),
        ];
        for b in bodies {
            let mut sent = b.clone();
            carry_forward(&mut sent);
            assert_eq!(sent, b);
        }
    }
}
