//! (#3833) How a cut-off turn reaches an endpoint that does not continue a
//! trailing assistant message.
//!
//! The loop hands a turn cut off at the output limit back as an assistant
//! message (`Message::assistant_prefill`), and LM Studio continues it
//! mid-sentence. A server that applies the chat template as written (Genie,
//! `mlx_lm.server`, vLLM without `continue_final_message`) renders that
//! message as a closed turn and opens a fresh one, so the model starts the
//! turn over. The endpoint declares which it does (`assistant_prefill` in
//! `profiles.json`, passed as `--assistant-prefill`). Where it restarts, the
//! request carries the live prefill as a `[darkmux-runtime]` note with the
//! same text instead ([`note`], placed by `TurnAccum::as_sent`), so no
//! request carries it as an assistant message, and the reply, which opens a
//! new turn, is stitched onto the banked turn ([`split_leading_think`],
//! [`trim_overlap`]). Only the request changes: the conversation the loop
//! holds keeps the prefill, as the `messages` dialect's
//! [`crate::messages_dialect::CONTINUE_CUT_TURN`] does.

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
    /// It closes that message and opens a new turn: the prefill goes in the
    /// request as a note.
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

/// The sentence every cut-off-turn note opens with, here and in the
/// `messages` dialect's `CONTINUE_CUT_TURN` (contract 6: one copy).
macro_rules! cut_off {
    () => {
        "[darkmux-runtime] Your previous turn was cut off at the output limit."
    };
}
pub(crate) use cut_off;

/// The instruction for a turn still being written, shared the same way.
macro_rules! continue_exactly {
    () => {
        "Continue it exactly where it stopped, without repeating anything already written."
    };
}
pub(crate) use continue_exactly;

/// The note's text ahead of the cut-off turn's own.
pub const CUT_TURN_NOTE_OPEN: &str = concat!(
    cut_off!(),
    " This is what it had written:\n\n<previous_turn>\n"
);

/// The note's text after the cut-off turn's own, for a turn still being
/// written.
pub const CUT_TURN_NOTE_CONTINUE: &str = concat!("\n</previous_turn>\n\n", continue_exactly!());

/// The note's text after the cut-off turn's own, for a turn whose reasoning
/// is closed (the model closed it, or darkmux did on a degeneracy verdict or
/// the continuation limit): the prefill in that case ends the think block, so
/// the model answers from it, and this says the same in words.
pub const CUT_TURN_NOTE_CONCLUDE: &str = "\n</previous_turn>\n\nYour reasoning is complete. Do not reason further: \
write your final answer now, continuing it where it stopped if it had begun, without repeating anything already \
written.";

/// The note that carries `written`, the cut-off turn's text, forward.
/// `concluded`: the turn's reasoning is closed.
pub fn note(written: &str, concluded: bool) -> String {
    let close = if concluded {
        CUT_TURN_NOTE_CONCLUDE
    } else {
        CUT_TURN_NOTE_CONTINUE
    };
    format!("{CUT_TURN_NOTE_OPEN}{written}{close}")
}

/// A reply that opens a new turn may open a new think block, which the
/// banked turn already has. Split a LEADING block off as `(reasoning, rest)`:
/// a closed block is its inner text and what follows it, an unclosed one is
/// all reasoning. A reply that does not lead with an opener is all `rest`.
pub fn split_leading_think(content: &str) -> (&str, &str) {
    let open = crate::budget_request::THINK_OPEN.trim();
    let close = crate::budget_request::THINK_CLOSE.trim();
    let Some(after) = content.trim_start().strip_prefix(open) else {
        return ("", content);
    };
    let after = after.strip_prefix('\n').unwrap_or(after);
    match after.find(close) {
        Some(at) => {
            let inner = &after[..at];
            (
                inner.strip_suffix('\n').unwrap_or(inner),
                after[at + close.len()..].trim_start(),
            )
        }
        None => (after, ""),
    }
}

/// The shortest overlap [`trim_overlap`] removes. A model starting a new turn
/// "where it stopped" often repeats the clause it was cut in. A genuine
/// continuation can begin with the same short words its text ended on ("the
/// ", "and the "), but sixteen characters, three or four words, recurring at
/// that exact seam by chance is rare enough that trimming them costs less
/// than a repeated clause in the deliverable.
pub const MIN_OVERLAP_CHARS: usize = 16;

/// The fewest distinct alphabetic words an overlap must hold to be trimmed.
/// A repeat worth removing is a repeated clause, and a clause has words: a
/// seam inside a run of digits, punctuation, separators or indentation
/// (`[0, 0, 0, …`, `|------`) is content that legitimately continues, and
/// trimming it deleted that content. One or two words recur at a genuine
/// seam ("the the", "of the"); three different ones are the smallest count
/// that names a specific clause, alongside [`MIN_OVERLAP_CHARS`].
pub const MIN_OVERLAP_WORDS: usize = 3;

/// How far back into the banked text an overlap is looked for (bytes). A
/// restart that re-quotes more than this keeps the repeat; the bound keeps
/// the search linear in the reply's length.
pub const OVERLAP_WINDOW_BYTES: usize = 8192;

/// `reply` without the longest prefix that is also a suffix of `banked`, of
/// at least [`MIN_OVERLAP_CHARS`] and [`MIN_OVERLAP_WORDS`] distinct words,
/// starting and ending at word boundaries; `reply` itself when there is
/// none.
pub fn trim_overlap<'a>(banked: &str, reply: &'a str) -> &'a str {
    let mut from = banked.len().saturating_sub(OVERLAP_WINDOW_BYTES);
    while !banked.is_char_boundary(from) {
        from += 1;
    }
    // Characters from each candidate start to the end, counted down as the
    // start advances, so the scan stays linear.
    let mut remaining = banked[from..].chars().count();
    for (i, c) in banked[from..].char_indices().map(|(i, c)| (i + from, c)) {
        if remaining < MIN_OVERLAP_CHARS {
            break;
        }
        remaining -= 1;
        let overlap = &banked[i..];
        if starts_a_word(banked[..i].chars().next_back(), c)
            && reply.starts_with(overlap)
            && ends_a_word(reply, overlap)
            && holds_a_clause(overlap)
        {
            return &reply[overlap.len()..];
        }
    }
    reply
}

/// `text` holds at least [`MIN_OVERLAP_WORDS`] distinct alphabetic words
/// (runs of letters, compared without case).
fn holds_a_clause(text: &str) -> bool {
    let words: std::collections::HashSet<String> = text
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.len() >= MIN_OVERLAP_WORDS
}

/// A word starts at `c` when the character before it is not part of the same
/// word.
fn starts_a_word(before: Option<char>, c: char) -> bool {
    before.is_none_or(|b| !b.is_alphanumeric()) || !c.is_alphanumeric()
}

/// `overlap`, a prefix of `reply`, ends a word there.
fn ends_a_word(reply: &str, overlap: &str) -> bool {
    let last = overlap.chars().next_back();
    let next = reply[overlap.len()..].chars().next();
    next.is_none_or(|n| !n.is_alphanumeric()) || last.is_some_and(|l| !l.is_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// (contract 6) Both notes' exact text.
    #[test]
    fn the_notes_are_frozen_text() {
        assert_eq!(
            note("<think>\nso I", false),
            "[darkmux-runtime] Your previous turn was cut off at the output limit. This is what it had \
             written:\n\n<previous_turn>\n<think>\nso I\n</previous_turn>\n\nContinue it exactly where it \
             stopped, without repeating anything already written."
        );
        assert_eq!(
            note("<think>\nso I\n</think>\nThe", true),
            "[darkmux-runtime] Your previous turn was cut off at the output limit. This is what it had \
             written:\n\n<previous_turn>\n<think>\nso I\n</think>\nThe\n</previous_turn>\n\nYour reasoning is \
             complete. Do not reason further: write your final answer now, continuing it where it stopped if it \
             had begun, without repeating anything already written."
        );
    }

    #[test]
    fn a_leading_think_block_splits_off_as_reasoning() {
        assert_eq!(
            split_leading_think("<think>\nmore\n</think>\n\nends here."),
            ("more", "ends here.")
        );
        assert_eq!(
            split_leading_think("  <think>still going"),
            ("still going", "")
        );
        assert_eq!(split_leading_think("ends here."), ("", "ends here."));
        assert_eq!(
            split_leading_think("quote <think> later"),
            ("", "quote <think> later")
        );
        assert_eq!(split_leading_think(""), ("", ""));
    }

    #[test]
    fn a_repeated_tail_is_trimmed_at_word_boundaries() {
        let banked = "the first part of a long answer that ";
        assert_eq!(
            trim_overlap(banked, "a long answer that ends here."),
            "ends here."
        );
        assert_eq!(
            trim_overlap(banked, "first part of a long answer that ends here."),
            "ends here."
        );
        // Shorter than the minimum: kept.
        assert_eq!(trim_overlap(banked, "answer that ends"), "answer that ends");
        // No overlap.
        assert_eq!(trim_overlap(banked, "ends here."), "ends here.");
        // Starts mid-word in the banked text: not an overlap.
        assert_eq!(
            trim_overlap("xa long answer that is", "a long answer that is it"),
            "a long answer that is it"
        );
        // Ends mid-word in the reply: not an overlap.
        assert_eq!(
            trim_overlap("so a long answer that is", "a long answer that island"),
            "a long answer that island"
        );
        // The whole reply repeats.
        assert_eq!(trim_overlap(banked, "a long answer that "), "");
        assert_eq!(
            trim_overlap("", "anything at all here today"),
            "anything at all here today"
        );
    }

    /// (#3833 re-review) A repeat is a repeat of words: a seam inside runs
    /// of digits, punctuation, separators or indentation is a legitimate
    /// continuation, and trimming it deleted content.
    #[test]
    fn a_seam_with_fewer_than_three_distinct_words_is_never_trimmed() {
        let zeros = " 0, 0, 0, 0, 0, 0, 0, 0] which has sixteen zeros.";
        assert_eq!(
            trim_overlap("Use this array: [0, 0, 0, 0, 0, 0, 0, 0,", zeros),
            zeros
        );
        let rule = "----------------|---|";
        assert_eq!(trim_overlap("| a | b |\n|----------------", rule), rule);
        let indent = "                if done { return; }";
        assert_eq!(trim_overlap("fn f() {\n                ", indent), indent);
        // Two distinct words, repeated: kept.
        assert_eq!(
            trim_overlap(
                "it was the the the the the end end end ",
                "the the the end end end then"
            ),
            "the the the end end end then"
        );
        // Three distinct words: trimmed.
        assert_eq!(
            trim_overlap("we read the config file ", "read the config file and"),
            "and"
        );
    }

    #[test]
    fn the_search_stays_inside_the_window_and_on_char_boundaries() {
        let banked = format!(
            "{}é tail words that repeat here",
            "x".repeat(OVERLAP_WINDOW_BYTES)
        );
        assert_eq!(
            trim_overlap(&banked, " tail words that repeat here, then more"),
            ", then more"
        );
        let far = format!(
            "words that repeat far back {}",
            "y ".repeat(OVERLAP_WINDOW_BYTES)
        );
        assert!(trim_overlap(&far, "words that repeat far back z").starts_with("words"));
    }
}
