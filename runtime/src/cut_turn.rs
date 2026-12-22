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

/// Opens a note whose reasoning is longer than one call can write: #3866.
pub const CUT_TURN_NOTE_OPEN_TAIL: &str = concat!(
    cut_off!(),
    " This is the last part of what it had written; the beginning of its reasoning was left out:\n\n<previous_turn>\n"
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
    wrap(CUT_TURN_NOTE_OPEN, written, concluded)
}

/// `note` for a turn whose reasoning lost its beginning: #3866.
pub fn tail_note(written: &str, concluded: bool) -> String {
    wrap(CUT_TURN_NOTE_OPEN_TAIL, written, concluded)
}

fn wrap(open: &str, written: &str, concluded: bool) -> String {
    let close = if concluded { CUT_TURN_NOTE_CONCLUDE } else { CUT_TURN_NOTE_CONTINUE };
    format!("{open}{written}{close}")
}

/// The think block a reply opens with: #3833.
#[derive(Debug, PartialEq, Eq)]
pub struct LeadingThink<'a> {
    pub reasoning: &'a str,
    pub closed: bool,
    pub rest: &'a str,
}

pub fn leading_think(content: &str) -> Option<LeadingThink<'_>> {
    let close = crate::budget_request::THINK_CLOSE.trim();
    let after = without_opener(content)?;
    let Some(at) = after.find(close) else {
        return Some(LeadingThink { reasoning: after, closed: false, rest: "" });
    };
    let inner = &after[..at];
    Some(LeadingThink {
        reasoning: inner.strip_suffix('\n').unwrap_or(inner),
        closed: true,
        rest: after[at + close.len()..].trim_start_matches(['\n', '\r']),
    })
}

pub fn without_opener(text: &str) -> Option<&str> {
    let after = text.trim_start().strip_prefix(crate::budget_request::THINK_OPEN.trim())?;
    Some(after.strip_prefix('\n').unwrap_or(after))
}

/// One reply's reasoning, once when both channels carry the same text: #3856.
pub fn join_reasoning(separate: &str, inline: &str) -> String {
    if separate.trim() == inline.trim() {
        inline.to_string()
    } else {
        format!("{separate}{inline}")
    }
}

pub fn tail(text: &str, max_bytes: usize) -> &str {
    let mut from = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// Why most of the three-word runs, and how that was measured: #3866.
pub fn mostly_repeats(handed: &str, reply: &str) -> bool {
    let handed = words(handed);
    let known: std::collections::HashSet<&[String]> = handed.windows(MIN_OVERLAP_WORDS).collect();
    let reply = words(reply);
    let runs = reply.windows(MIN_OVERLAP_WORDS);
    let total = runs.len();
    2 * runs.filter(|run| known.contains(run)).count() > total && !mostly_new_words(&handed, &reply)
}

/// Why a patterned line about a new item is not a repeat: #3866.
fn mostly_new_words(handed: &[String], reply: &[String]) -> bool {
    let held: std::collections::HashSet<&String> = handed.iter().collect();
    let distinct: std::collections::HashSet<&String> = reply.iter().collect();
    2 * distinct.difference(&held).count() >= distinct.len()
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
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
    let from = banked.len() - tail(banked, OVERLAP_WINDOW_BYTES).len();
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
        for concluded in [false, true] {
            let whole = note("<think>\nso I", concluded);
            assert_eq!(
                tail_note("<think>\nso I", concluded),
                whole.replace(
                    " This is what it had written:",
                    " This is the last part of what it had written; the beginning of its reasoning was left out:"
                )
            );
            assert_ne!(tail_note("<think>\nso I", concluded), whole);
        }
    }

    #[test]
    fn a_leading_think_block_splits_off_as_reasoning() {
        let block = |reasoning, closed, rest| Some(LeadingThink { reasoning, closed, rest });
        assert_eq!(leading_think("<think>\nmore\n</think>\n\nends here."), block("more", true, "ends here."));
        assert_eq!(leading_think("<think>a</think>\r\n    x"), block("a", true, "    x"));
        assert_eq!(leading_think("  <think>still going"), block("still going", false, ""));
        for plain in ["ends here.", "quote <think> later", ""] {
            assert_eq!(leading_think(plain), None, "{plain}");
        }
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

    #[test]
    fn a_tail_never_splits_a_character() {
        assert_eq!(tail("ab日本", 6), "日本");
        assert_eq!(tail("ab日本", 5), "本");
        assert_eq!(tail("ab", 2), "ab");
        assert_eq!(tail("ab", usize::MAX), "ab");
        assert_eq!(tail("ab", 0), "");
    }

    #[test]
    fn a_reply_mostly_repeats_when_over_half_its_three_word_runs_are_known() {
        let handed = "one two three four five six";
        assert!(mostly_repeats(handed, "One, two: three FOUR five"));
        assert!(mostly_repeats(handed, "one two three four new"));
        assert!(!mostly_repeats(handed, "one two three new"), "exactly half is not most");
        assert!(!mostly_repeats(handed, "six five four three two one"), "the same words in a new order are new");
        assert!(!mostly_repeats(handed, "one two"), "too short to hold a run");
        assert!(!mostly_repeats("", "one two three"));
    }

    #[test]
    fn a_reply_with_half_its_distinct_words_new_does_not_mostly_repeat() {
        let handed = "one two three four one two three four";
        assert!(mostly_repeats(handed, "one two three four one two three four x y z"));
        assert!(!mostly_repeats(handed, "one two three four one two three four w x y z"));
    }

    #[test]
    fn a_reply_that_reasons_in_both_channels_counts_the_same_text_once() {
        assert_eq!(join_reasoning("same \n", "same"), "same");
        assert_eq!(join_reasoning("one ", "two"), "one two");
        assert_eq!(join_reasoning("one", ""), "one");
    }
}
