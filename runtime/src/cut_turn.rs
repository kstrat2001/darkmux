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
    let Some(at) = closing_mark(after) else {
        return Some(LeadingThink { reasoning: after, closed: false, rest: "" });
    };
    let inner = &after[..at];
    Some(LeadingThink {
        reasoning: inner.strip_suffix('\n').unwrap_or(inner),
        closed: true,
        rest: after[at + close.len()..].trim_start_matches(['\n', '\r']),
    })
}

/// How an endpoint marks reasoning: #3965.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkMarks {
    Field,
    Inline,
    /// The chat template wrote the opener, so a thought ends at a bare close.
    Template,
}

/// Where the first close that is not a quotation starts: #3965.
pub fn closing_mark(text: &str) -> Option<usize> {
    closing_marks(text).next()
}

/// `closing_mark` for a reply that goes on from `written`, passing over a code block's: #3965.
pub fn closing_mark_outside_code(written: &str, text: &str) -> Option<usize> {
    closing_marks(text).find(|&at| {
        // Why the block must also end after it: a thought can leave one open, #3965.
        !(in_code_block(&format!("{written}{}", &text[..at])) && in_code_block(&text[at..]))
    })
}

fn closing_marks(text: &str) -> impl Iterator<Item = usize> + '_ {
    let close = crate::budget_request::THINK_CLOSE.trim();
    text.match_indices(close).map(|(at, _)| at).filter(move |&at| !is_quoted(&text[..at], &text[at + close.len()..]))
}

fn is_quoted(before: &str, after: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or_default();
    let in_code = line.matches('`').count() % 2 == 1;
    let rest_of_line = after.split('\n').next().unwrap_or_default();
    let in_span = in_code && rest_of_line.matches('`').count() % 2 == 1;
    match after.chars().next() {
        Some('`') => in_code,
        Some(quote @ ('"' | '\'')) => opens_a_quotation(line, quote) || in_span,
        None => in_code && line.ends_with('`'),
        Some(_) => in_span,
    }
}

/// Whether `line` ends with an opening quote, which the `"` in `Say "hi"` is not: #3974.
fn opens_a_quotation(line: &str, quote: char) -> bool {
    line.ends_with(quote) && !ends_a_quotation(line)
}

fn ends_a_quotation(line: &str) -> bool {
    let quoted = line.trim_end_matches('"');
    let after_text = quoted.ends_with(|c: char| c.is_alphanumeric() || matches!(c, '.' | '!' | '?'));
    let open = line.matches('"').count() % 2 == 1;
    after_text && !open
}

/// Whether `content` ends a thought whose opener never reached us: #3965.
pub fn closes_unopened_thought(answer: &str, content: &str) -> bool {
    let Some(at) = closing_mark(content) else { return false };
    let written = format!("{answer}{}", &content[..at]);
    let after = &content[at + crate::budget_request::THINK_CLOSE.trim().len()..];
    let on_a_line_edge = written.ends_with('\n') || after.starts_with(['\n', '\r']);
    on_a_line_edge && !in_code_block(&written) && !written.contains(crate::budget_request::THINK_OPEN.trim())
}

/// The thought a template opened ahead of a reply: #3974.
pub fn leading_unopened_thought(content: &str) -> Option<LeadingThink<'_>> {
    let close = crate::budget_request::THINK_CLOSE.trim();
    let at = closing_mark(content).filter(|_| closes_unopened_thought("", content))?;
    Some(LeadingThink {
        reasoning: &content[..at],
        closed: true,
        rest: content[at + close.len()..].trim_start_matches(['\n', '\r']),
    })
}

pub fn in_code_block(text: &str) -> bool {
    // Why not a longer run of tildes: it underlines a heading, #3974.
    let tilde_fences = text.lines().filter(|line| line.starts_with("~~~") && !line.starts_with("~~~~"));
    text.matches("```").count() % 2 == 1 || tilde_fences.count() % 2 == 1
}

/// A think block opened after the thought closed, unless `answer` leads up to a literal one: #3965.
pub fn reopened_think<'a>(answer: &str, content: &'a str) -> Option<LeadingThink<'a>> {
    let starts_a_block = content.trim_start().starts_with(crate::budget_request::THINK_OPEN);
    if !starts_a_block || shows_a_literal_block(answer) {
        return None;
    }
    let before = &content[..closing_mark(content)?];
    leading_think(content).filter(|t| t.closed && before.ends_with('\n'))
}

/// `reopened_think` for a block that has not closed yet: #3974.
pub fn reopens_think(answer: &str, content: &str) -> bool {
    let starts_a_block = content.trim_start().starts_with(crate::budget_request::THINK_OPEN);
    starts_a_block && !shows_a_literal_block(answer) && closing_mark(content).is_none()
}

fn shows_a_literal_block(answer: &str) -> bool {
    in_code_block(answer) || answer.contains("think>") || answer.trim_end().ends_with([':', '`', '"'])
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

/// Whether `reply` is `thought` over again, whole at least once and the last one cut anywhere: #3960.
pub fn repeats_whole(thought: &str, reply: &str) -> bool {
    let thought = thought.trim();
    let (mut left, mut whole) = (reply.trim(), 0);
    while let Some(rest) = left.strip_prefix(thought).filter(|_| !thought.is_empty()) {
        left = rest.trim_start();
        whole += 1;
    }
    whole > 0 && thought.starts_with(left)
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

/// A re-quote of more than this keeps the repeat, unless it is of the whole banked text: #3857.
pub const OVERLAP_WINDOW_BYTES: usize = 8192;

/// Fewer distinct lines of code than this can be a real repeat: #3859.
const MIN_REQUOTED_CODE_LINES: usize = 3;

/// `reply` without the longest prefix that is also a suffix of `banked`; `reply`
/// itself when there is none, or when it is a line of code written twice: #3859.
pub fn trim_overlap<'a>(banked: &str, reply: &'a str) -> &'a str {
    match seam_overlap(banked, reply) {
        Some(at) if !repeats_code_lines(&banked[..at], &banked[at..]) => &reply[banked.len() - at..],
        _ => reply,
    }
}

pub fn requotes_tail(banked: &str, reply: &str) -> bool {
    seam_overlap(banked, reply).is_some()
}

/// Whether all of a cut `reply` is text `banked` already holds: #3857.
pub fn requotes_earlier(banked: &str, reply: &str) -> bool {
    let enough = reply.chars().count() >= MIN_OVERLAP_CHARS && holds_a_clause(reply);
    enough && banked.match_indices(reply).any(|(at, _)| restates_from(banked, at, reply))
}

/// Why a phrase from mid-text must run past a sentence: #3857.
fn restates_from(banked: &str, at: usize, reply: &str) -> bool {
    let before = &banked[..at];
    let starts = starts_a_word(before.chars().next_back(), reply.chars().next().unwrap_or(' '));
    let from_the_top = at == 0;
    starts && (from_the_top || runs_past_a_sentence(reply)) && !repeats_code_lines(before, reply)
}

fn runs_past_a_sentence(text: &str) -> bool {
    [". ", "! ", "? ", "\n"].iter().any(|&end| {
        text.trim_end().rsplit_once(end).is_some_and(|(one, next)| has_letters(one) && has_letters(next))
    })
}

fn has_letters(text: &str) -> bool {
    text.contains(char::is_alphabetic)
}

/// Whether `repeat`, found after `before`, is a few whole lines of code: #3859.
fn repeats_code_lines(before: &str, repeat: &str) -> bool {
    let Some(lines) = whole_lines(before, repeat) else { return false };
    let distinct: std::collections::HashSet<&str> = lines.iter().map(|l| l.trim()).filter(|l| has_letters(l)).collect();
    let is_code = in_code_block(before) || lines.iter().any(|l| looks_like_code(l));
    is_code && distinct.len() < MIN_REQUOTED_CODE_LINES
}

/// The lines `repeat` writes again, wherever in a line the cut fell; `None` when
/// it stops in a line other than the one it starts in: #3859.
fn whole_lines(before: &str, repeat: &str) -> Option<Vec<String>> {
    let (head, rest) = repeat.split_once('\n')?;
    let (middle, last) = rest.rsplit_once('\n').unwrap_or(("", rest));
    let line_so_far = before.rsplit('\n').next().unwrap_or_default();
    let is_whole = head.is_empty() || line_so_far == last;
    is_whole.then(|| middle.lines().map(str::to_string).chain([format!("{last}{head}")]).collect())
}

/// Leans toward code, since keeping a repeat costs less than losing a line: #3859.
fn looks_like_code(line: &str) -> bool {
    const INDENTS: [&str; 2] = ["    ", "\t"];
    const MARKS: [&str; 8] = ["{", "}", "::", "->", "=>", "==", "+=", " = "];
    let text = line.trim();
    INDENTS.iter().any(|&i| line.starts_with(i))
        || MARKS.iter().any(|&m| text.contains(m))
        || text.ends_with(';')
        || text.starts_with("//")
        || calls_something(text)
}

fn calls_something(text: &str) -> bool {
    text.match_indices('(')
        .any(|(at, _)| text[..at].ends_with(|c: char| c.is_alphanumeric() || matches!(c, '_' | '!')))
}

/// Where the longest suffix of `banked` that opens `reply` starts, at word
/// boundaries and meeting both minimums; only the whole of it may end inside a word: #3857.
fn seam_overlap(banked: &str, reply: &str) -> Option<usize> {
    if opens_with(reply, banked, 0) && banked.chars().count() >= MIN_OVERLAP_CHARS {
        return Some(0);
    }
    let from = banked.len() - tail(banked, OVERLAP_WINDOW_BYTES).len();
    // Counted down as the start advances, so the scan stays linear.
    let mut remaining = banked[from..].chars().count();
    for i in banked[from..].char_indices().map(|(i, _)| i + from) {
        if remaining < MIN_OVERLAP_CHARS {
            break;
        }
        remaining -= 1;
        if opens_with(reply, banked, i) {
            return Some(i);
        }
    }
    None
}

fn opens_with(reply: &str, banked: &str, at: usize) -> bool {
    let overlap = &banked[at..];
    reply.starts_with(overlap)
        && overlap.chars().next().is_some_and(|c| starts_a_word(banked[..at].chars().next_back(), c))
        && (at == 0 || ends_a_word(reply, overlap))
        && holds_a_clause(overlap)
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

    /// Why: #3965.
    #[test]
    fn a_quoted_close_is_not_a_mark() {
        for quoted in ["the `</think>` tag", "say \"</think>\" here", "a '</think>' b", "`<think>x</think>` pair", "cut at `</think>", "`the </think> tag` ends", "`a </think>\" b`", "a \"b\", \"</think>\" c", "a \"b\" + f\"</think>\" c", "f\"</think>\"", "a 5\" \"</think>\" c", "don't split(f'</think>')"] {
            assert_eq!(closing_mark(quoted), None, "{quoted}");
        }
        for (text, at) in [("done</think>The `x`", 4), ("`x`</think>`y`", 3), ("a `b` c\n</think>\n", 8), ("`</think>` ends\n</think>\n", 16), ("a `b </think>Use `x` now", 5), ("a `b </think> c\nthen `d", 5), ("b </think>Use `x now", 2), ("Say \"hi\"</think>\"Hello\"", 8), ("\"Hi.\"</think>\"Hello\"", 5)] {
            assert_eq!(closing_mark(text), Some(at), "{text}");
        }
    }

    /// Why: #3965.
    #[test]
    fn a_close_in_a_code_block_is_passed_over_for_the_first_one_outside() {
        let fenced = "```\n</think>\n```\n";
        assert_eq!(closing_mark_outside_code("", fenced), None);
        assert_eq!(closing_mark_outside_code("", &format!("{fenced}</think>")), Some(fenced.len()));
        assert_eq!(closing_mark_outside_code("```\nx", "\n```\n</think>"), Some(5));
        assert_eq!(closing_mark_outside_code("```\nx", "\n</think>\n```\n"), None);
        assert_eq!(closing_mark_outside_code("```\nx", "\n</think>"), Some(1), "a block the thought left open");
        assert_eq!(closing_mark_outside_code("```\nx", "\n</think>\n```\ny\n```\n"), Some(1), "then an answer with its own");
        assert_eq!(closing_mark_outside_code("", "x\n</think>"), Some(2));
    }

    /// Why: #3965.
    #[test]
    fn an_unopened_thought_closes_on_a_line_edge_outside_code() {
        for (answer, content) in [("", "R\n</think>\n\nAns"), ("", "R</think>\nAns"), ("R one ", "R two\n</think>\nAns")] {
            assert!(closes_unopened_thought(answer, content), "{answer:?} {content:?}");
        }
        for (answer, content) in [
            ("", "The tag `</think>` closes"),
            ("", "The tag </think> closes"),
            ("```\n", "x\n</think>\n"),
            ("write <think>\n", "x\n</think>\n"),
            ("", "no close"),
        ] {
            assert!(!closes_unopened_thought(answer, content), "{answer:?} {content:?}");
        }
    }

    /// Why: #3965.
    #[test]
    fn a_reopened_block_is_reasoning_unless_the_answer_leads_up_to_it() {
        let block = "<think>\nR2\n</think>\n\nand two ";
        let expected = Some(LeadingThink { reasoning: "R2", closed: true, rest: "and two " });
        assert_eq!(reopened_think("Ans one ", block), expected);
        for answer in ["```\n", "The <think> tag ", "An example:\n", "use `", "say \""] {
            assert_eq!(reopened_think(answer, block), None, "{answer:?}");
        }
        for content in ["<think>x</think> goes here", "<think>\nstill open", "<think>\nx</think> y", "plain"] {
            assert_eq!(reopened_think("Ans one ", content), None, "{content:?}");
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

    /// Why: #3857.
    #[test]
    fn only_a_restatement_of_the_whole_banked_text_may_be_cut_inside_a_word() {
        let banked = "Alpha beta gamma delta. Epsilon ze";
        assert_eq!(trim_overlap(banked, "Alpha beta gamma delta. Epsilon zeta eta."), "ta eta.");
        let partial = "beta gamma delta. Epsilon zeta eta.";
        assert_eq!(trim_overlap(banked, partial), partial);
        assert_eq!(trim_overlap("Alpha beta ze", "Alpha beta zeta"), "Alpha beta zeta", "under the minimum");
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

    /// Why: #3859.
    #[test]
    fn a_whole_line_of_code_repeated_at_the_seam_is_kept() {
        for (banked, reply) in [
            ("    let b = 1;\n    assert_eq!(a, b);\n", "    assert_eq!(a, b);\n}"),
            ("    assert_eq!(a, b);\n", "    assert_eq!(a, b);\n"),
            ("    let b = 1;\n    assert_eq!(a, b);", "\n    assert_eq!(a, b);\n}"),
            ("x\n    assert_eq!(a, b);\n    ", "assert_eq!(a, b);\n    done();"),
            ("x\n    assert_eq!(a, b);\n    assert_eq", "!(a, b);\n    assert_eq!(c, d);"),
            ("x\nself.check(first, second)\n", "self.check(first, second)\ny"),
            ("```sh\nnpm run build all\n", "npm run build all\n```"),
            ("let r = step(one);\nassert!(r.ok);\n", "let r = step(one);\nassert!(r.ok);\nend"),
        ] {
            assert_eq!(trim_overlap(banked, reply), reply, "{banked:?}");
        }
    }

    /// Why: #3859.
    #[test]
    fn a_requote_that_is_no_repeated_code_line_is_still_trimmed() {
        for (banked, reply, new) in [
            ("One.\nWe read the config file.\n", "We read the config file.\nThen stop.", "Then stop."),
            ("```\nx y\n```\nWe read the config file.\n", "We read the config file.\nThen stop.", "Then stop."),
            ("f();\n    assert_eq!(a", "    assert_eq!(a, b);\n", ", b);\n"),
            ("f();\n    let a = foo(x);\n    let b = ba", "    let a = foo(x);\n    let b = ba(y);", "(y);"),
            ("f();\nlet a = 1;\nlet b = 2;\nlet c = 3;\n", "let a = 1;\nlet b = 2;\nlet c = 3;\nend", "end"),
        ] {
            assert_eq!(trim_overlap(banked, reply), new, "{banked:?}");
        }
    }

    /// Why: #3857.
    #[test]
    fn a_reply_that_restates_the_whole_banked_text_is_trimmed_at_any_length() {
        let banked = (0..2_000).map(|n| format!("Item {n} is done. ")).collect::<String>();
        assert!(banked.len() > 2 * OVERLAP_WINDOW_BYTES);
        assert_eq!(trim_overlap(&banked, &format!("{banked}The end.")), "The end.");
    }

    /// Why: #3857.
    #[test]
    fn a_requote_from_before_the_seam_is_told_from_a_phrase_used_twice() {
        let banked = "Alpha beta gamma delta. Epsilon zeta eta theta. Iota kappa lambda. ";
        for requote in [
            "Alpha beta gamma delta. Epsilon zeta",
            "Alpha beta gamma del",
            "Epsilon zeta eta theta. Iota kap",
        ] {
            assert!(requotes_earlier(banked, requote), "{requote}");
        }
        for kept in [
            "Alpha beta gam",
            "Alpha beta gamma delta. Epsilon new",
            "Epsilon zeta eta theta. ",
            "psilon zeta eta theta. Iota kap",
            "",
        ] {
            assert!(!requotes_earlier(banked, kept), "{kept}");
        }
        assert!(!requotes_earlier("1, 2, 3, 4, 5, 6, 7, 8, 9", "1, 2, 3, 4, 5, 6, 7, 8"));
        assert!(!requotes_earlier("    assert_eq!(a, b);\nf();\n", "    assert_eq!(a, b);\n"));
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
    fn a_reply_repeats_a_thought_whole_only_when_it_adds_nothing() {
        for reply in ["a b.", "a b. a b.\na b.", "a b.a b.", "a b. a", "a b. a b. a b"] {
            assert!(repeats_whole("a b. ", reply), "{reply:?}");
        }
        for reply in ["a b. a b. c", "a b. b.", "a", "a\nb.", "c a b.", ""] {
            assert!(!repeats_whole("a b. ", reply), "{reply:?}");
        }
        assert!(!repeats_whole(" ", "a b."));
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
