//! How a cut-off turn reaches an endpoint that restarts a trailing assistant
//! message instead of continuing it: #3833.

/// Mirrors `darkmux_types::endpoint::AssistantPrefill`; the spellings are the contract: #3833.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AssistantPrefill {
    /// Continues the message (LM Studio); the default, so no flag sends what it always did.
    #[default]
    Continues,
    /// Closes the message and opens a new turn: the prefill goes in the request as a note.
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

pub const CUT_TURN_NOTE_OPEN: &str = concat!(
    cut_off!(),
    " This is what it had written:\n\n<previous_turn>\n"
);

/// For a turn still being written.
pub const CUT_TURN_NOTE_CONTINUE: &str = concat!("\n</previous_turn>\n\n", continue_exactly!());

/// For a turn whose reasoning is closed (by the model, a degeneracy verdict or the
/// continuation limit): #3833.
pub const CUT_TURN_NOTE_CONCLUDE: &str = "\n</previous_turn>\n\nYour reasoning is complete. Do not reason further: \
write your final answer now, continuing it where it stopped if it had begun, without repeating anything already \
written.";

/// `concluded`: the turn's reasoning is closed.
pub fn note(written: &str, concluded: bool) -> String {
    let close = if concluded {
        CUT_TURN_NOTE_CONCLUDE
    } else {
        CUT_TURN_NOTE_CONTINUE
    };
    format!("{CUT_TURN_NOTE_OPEN}{written}{close}")
}

/// Parts of a leading `<think>` block, keeping whether it closed: #3833, #3856, #3866.
#[derive(Debug, PartialEq, Eq)]
pub struct LeadingThink<'a> {
    pub reasoning: &'a str,
    pub closed: bool,
    pub rest: &'a str,
}

pub fn split_leading_think_parts(content: &str) -> LeadingThink<'_> {
    let open = crate::budget_request::THINK_OPEN.trim();
    let close = crate::budget_request::THINK_CLOSE.trim();
    let Some(after) = content.trim_start().strip_prefix(open) else {
        return LeadingThink { reasoning: "", closed: false, rest: content };
    };
    let after = after.strip_prefix('\n').unwrap_or(after);
    match after.find(close) {
        Some(at) => {
            let inner = &after[..at];
            LeadingThink {
                reasoning: inner.strip_suffix('\n').unwrap_or(inner),
                closed: true,
                rest: after[at + close.len()..].trim_start(),
            }
        }
        None => LeadingThink { reasoning: after, closed: false, rest: "" },
    }
}

/// Keeps the thought carried in a restart note constant-size: #3866.
pub const RESTART_THOUGHT_TAIL_BYTES: usize = 2048;

/// Reasoning-only restart continuations allowed before closing the thought and
/// spending the stall budget: #3866.
pub const RESTART_REASONING_GRACE_CALLS: u32 = 2;

/// UTF-8-safe tail of `text` of at most `max_bytes`, snapped after leading
/// whitespace within 64 bytes so a word is not split in half: #3866.
pub fn bound_tail(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut from = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let tail = &text[from..];
    tail.find(char::is_whitespace)
        .filter(|&ws| ws <= 64)
        .map(|ws| tail[ws..].trim_start())
        .filter(|t| !t.is_empty())
        .unwrap_or(tail)
}

/// Bounds the leading thought region of `written` to a UTF-8-safe tail of at most
/// `max_thought_bytes`, preserving short thoughts and any answer verbatim: #3866.
pub fn bound_thought_in_note(written: &str, max_thought_bytes: usize) -> String {
    if !written.trim_start().starts_with(crate::budget_request::THINK_OPEN.trim()) {
        return written.to_string();
    }
    let parts = split_leading_think_parts(written);
    if parts.reasoning.len() <= max_thought_bytes {
        return written.to_string();
    }
    let tail = bound_tail(parts.reasoning, max_thought_bytes);
    if parts.closed {
        format!(
            "{}{tail}{}{}",
            crate::budget_request::THINK_OPEN,
            crate::budget_request::THINK_CLOSE,
            parts.rest
        )
    } else {
        format!("{}{tail}", crate::budget_request::THINK_OPEN)
    }
}

/// Why sixteen characters: #3894.
pub const MIN_OVERLAP_CHARS: usize = 16;

/// Why three distinct alphabetic words: #3894.
pub const MIN_OVERLAP_WORDS: usize = 3;

/// A restart that re-quotes more than this keeps the repeat; the bound keeps the search linear.
pub const OVERLAP_WINDOW_BYTES: usize = 8192;

/// `reply` without the longest prefix that is also a suffix of `banked`, at word
/// boundaries and meeting both minimums; `reply` itself when there is none.
pub fn trim_overlap<'a>(banked: &str, reply: &'a str) -> &'a str {
    let mut from = banked.len().saturating_sub(OVERLAP_WINDOW_BYTES);
    while !banked.is_char_boundary(from) {
        from += 1;
    }
    // Counted down as the start advances, so the scan stays linear.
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

/// Words are runs of letters, compared without case.
fn holds_a_clause(text: &str) -> bool {
    let words: std::collections::HashSet<String> = text
        .split(|c: char| !c.is_alphabetic())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.len() >= MIN_OVERLAP_WORDS
}

fn starts_a_word(before: Option<char>, c: char) -> bool {
    before.is_none_or(|b| !b.is_alphanumeric()) || !c.is_alphanumeric()
}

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
            split_leading_think_parts("<think>\nmore\n</think>\n\nends here."),
            LeadingThink { reasoning: "more", closed: true, rest: "ends here." }
        );
        assert_eq!(
            split_leading_think_parts("  <think>still going"),
            LeadingThink { reasoning: "still going", closed: false, rest: "" }
        );
        assert_eq!(
            split_leading_think_parts("ends here."),
            LeadingThink { reasoning: "", closed: false, rest: "ends here." }
        );
        assert_eq!(
            split_leading_think_parts("quote <think> later"),
            LeadingThink { reasoning: "", closed: false, rest: "quote <think> later" }
        );
        assert_eq!(
            split_leading_think_parts(""),
            LeadingThink { reasoning: "", closed: false, rest: "" }
        );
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

    /// Why a repeat must be of words: #3894.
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

    /// Why: #3866.
    #[test]
    fn bound_thought_in_note_caps_long_thoughts_and_keeps_short_and_answer_verbatim() {
        let short = "<think>\nThe file holds a greeting, so I";
        assert_eq!(bound_thought_in_note(short, RESTART_THOUGHT_TAIL_BYTES), short);
        let plain = "plain answer text ".repeat(300);
        assert_eq!(bound_thought_in_note(&plain, RESTART_THOUGHT_TAIL_BYTES), plain);

        let long_body = format!("{}é final words", "alpha beta ".repeat(400));
        let open = format!("<think>\n{long_body}");
        let bounded_open = bound_thought_in_note(&open, 256);
        assert!(bounded_open.starts_with("<think>\n"), "{bounded_open}");
        assert!(bounded_open.ends_with("final words"), "{bounded_open}");
        assert!(bounded_open.len() <= 256 + crate::budget_request::THINK_OPEN.len());

        let closed = format!("<think>\n{long_body}\n</think>\nThe real answer so far.");
        let bounded_closed = bound_thought_in_note(&closed, 256);
        assert!(bounded_closed.starts_with("<think>\n"), "{bounded_closed}");
        assert!(
            bounded_closed.ends_with("\n</think>\nThe real answer so far."),
            "{bounded_closed}"
        );
        assert!(bounded_closed.len() < 350);
    }
}
