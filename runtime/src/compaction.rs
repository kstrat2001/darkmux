//! Middle-replace compaction: a small companion model summarizes the middle of the thread.
//! Why middle-replace, not a sliding window: #3894. Why CLI args, not env vars: #368.

use std::ops::Range;
use std::time::Duration;

use anyhow::{anyhow, Result};

use crate::lmstudio::{ChatRequest, ChatResponse, LmStudioClient, Message};

/// Why 50% of the window: #482.
pub const DEFAULT_THRESHOLD_RATIO: f32 = 0.5;

/// Why test-only, with no runtime fallback: #2571.
#[cfg(test)]
pub const DEFAULT_COMPACTOR_MODEL: &str = "darkmux:qwen3-4b-instruct-2507";

/// The fewest messages kept at the end; the turn the model has not answered is kept
/// whole, however long: #3894, #3013.
const PRESERVE_TAIL: usize = 4;

/// Keeps the system prompt and the task framing: #3894.
const PRESERVE_HEAD: usize = 2;

// Output-side hardening of the returned summary: #1389.

/// Why a zero-width space: #1389.
const NEUTRALIZE_ZWSP: char = '\u{200B}';

/// Keep in sync with `plain_text_tool_calls.rs`'s open markers; guarded by
/// `sanitize_neutralizes_every_promoter_open_marker`: #1389.
const SUMMARY_STRUCTURAL_DELIMITERS: &[&str] = &[
    "```",                // markdown code fence
    "[compacted:",        // narrative compaction marker prefix
    "<tool_call>",        // Qwen 3.x XML tool-call open (plain_text_tool_calls.rs)
    "<function=",         // XML function open
    "<|channel|>",        // Harmony channel marker
    "<|message|>",        // Harmony message marker
    "<|call|>",           // Harmony call marker
    "[END_TOOL_REQUEST]", // bracket-format terminator
];

/// Why 200, below the prior art's 500: #1389.
pub const MIN_SUMMARY_CHARS: usize = 200;

/// Why 20%: #1389.
pub const MIN_REDUCTION_RATIO: f32 = 0.20;

/// Captured before any parsing that can fail, so a refused compaction still
/// accounts for every call: #2902.
#[derive(Debug, Clone)]
pub struct CompactorCall {
    pub generation: u32,
    pub requested_model: String,
    pub reported_model: Option<String>,
    pub usage: Option<darkmux_trajectory::UsageCounts>,
}

impl CompactorCall {
    pub fn from_response(generation: u32, request: &ChatRequest, response: &ChatResponse) -> Self {
        Self {
            generation,
            requested_model: request.model.clone(),
            reported_model: response.served_model().map(str::to_string),
            usage: response.usage.clone(),
        }
    }
}

/// Told of each compactor call as it happens: the host watches for the record: #2902, #363.
pub trait CompactorCalls {
    fn replied(&mut self, call: CompactorCall);
    /// The first call is announced before the compaction starts: #2915.
    fn retrying(&mut self, generation: u32, model: &str);
    /// How long a retry may take before what is already in hand is used.
    fn retry_limit(&self) -> Option<Duration>;
}

#[cfg(test)]
impl CompactorCalls for Vec<CompactorCall> {
    fn replied(&mut self, call: CompactorCall) {
        self.push(call);
    }

    fn retrying(&mut self, _generation: u32, _model: &str) {}

    fn retry_limit(&self) -> Option<Duration> {
        None
    }
}

/// Why a zero-width space, and why replace in a loop: #1389.
pub fn sanitize_compactor_summary(summary: &str) -> String {
    let mut out = summary.to_string();
    for delim in SUMMARY_STRUCTURAL_DELIMITERS {
        if !out.contains(delim) {
            continue;
        }
        let mut neutralized =
            String::with_capacity(delim.len() + NEUTRALIZE_ZWSP.len_utf8());
        neutralized.push_str(&delim[..1]);
        neutralized.push(NEUTRALIZE_ZWSP);
        neutralized.push_str(&delim[1..]);
        while out.contains(delim) {
            out = out.replace(delim, &neutralized);
        }
    }
    out
}

/// Measured in chars, not bytes: #1389.
pub fn is_degenerate_summary(summary: &str) -> bool {
    summary.trim().chars().count() < MIN_SUMMARY_CHARS
}

/// Lengths are bytes; growth and an empty original are insufficient: #1389.
pub fn insufficient_reduction(original_len: usize, replacement_len: usize) -> bool {
    if original_len == 0 {
        return true;
    }
    let ratio = 1.0 - (replacement_len as f32 / original_len as f32);
    ratio < MIN_REDUCTION_RATIO
}

/// Why a runtime-local copy of the host's enum: #372.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionStrategy {
    #[default]
    Narrative,
    /// Why: #352.
    StructuredSlot,
}

impl CompactionStrategy {
    pub fn from_cli_str(s: &str) -> std::result::Result<Self, String> {
        match s {
            "narrative" => Ok(Self::Narrative),
            "structured-slot" => Ok(Self::StructuredSlot),
            other => Err(format!(
                "unknown compaction strategy `{other}` (expected `narrative` or `structured-slot`)"
            )),
        }
    }
}

/// Why two distinct window types: #2808.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryWindow(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactorWindow(pub u32);

#[derive(Debug, Clone, Copy, Default)]
pub struct CompactionWindows {
    /// Consulted for the trigger only: #2808.
    pub primary: Option<PrimaryWindow>,
    /// Bounds what compaction may send: #2808.
    pub compactor: Option<CompactorWindow>,
}

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    pub threshold_tokens: u32,
    /// `None` means the host loaded no compactor, so compaction is off: #2571.
    pub compactor_model: Option<String>,
    pub strategy: CompactionStrategy,
    /// Either trigger firing first wins: #368.
    pub threshold_ratio: Option<f32>,
    /// The primary's window; `None` disables the ratio trigger: #482.
    pub context_window: Option<u32>,
    /// Bounds what compaction may send; `None` leaves the excerpt unbounded: #2808.
    pub compactor_context_window: Option<u32>,
    /// Why: #377.
    pub bail_after_compactions: Option<u32>,
    /// Why: #383.
    pub custom_instructions: Option<String>,
}

impl CompactionConfig {
    #[cfg(test)]
    pub fn from_overrides(
        threshold_tokens: Option<u32>,
        compactor_model: Option<String>,
        threshold_ratio: Option<f32>,
        context_window: Option<u32>,
        strategy: Option<CompactionStrategy>,
    ) -> Self {
        Self::from_overrides_with_bail_and_custom(
            threshold_tokens,
            compactor_model,
            threshold_ratio,
            // Resolved by the host at dispatch time: #2808.
            CompactionWindows { primary: context_window.map(PrimaryWindow), compactor: None },
            strategy,
            None,
            None,
        )
    }

    /// Why every disabling mechanism at once: #2571.
    #[cfg(test)]
    pub fn never_compact() -> Self {
        Self {
            threshold_tokens: u32::MAX,
            compactor_model: None,
            compactor_context_window: None,
            threshold_ratio: None,
            context_window: None,
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        }
    }

    /// For tests that call `compact`/`structured_compact` directly: #2571.
    #[cfg(test)]
    pub fn never_compact_with_model() -> Self {
        Self { compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()), ..Self::never_compact() }
    }

    /// `compactor_model: None` is the host's report that it loaded nothing, not a
    /// default to fill in: #2571.
    pub fn from_overrides_with_bail_and_custom(
        threshold_tokens: Option<u32>,
        compactor_model: Option<String>,
        threshold_ratio: Option<f32>,
        windows: CompactionWindows,
        strategy: Option<CompactionStrategy>,
        bail_after_compactions: Option<u32>,
        custom_instructions: Option<String>,
    ) -> Self {
        // Threshold precedence: #482.
        let context_window = windows.primary.map(|w| w.0);
        let compactor_context_window = windows.compactor.map(|w| w.0);
        let resolved_threshold_tokens = match (threshold_tokens, threshold_ratio, context_window) {
            (Some(t), _, _) => t,
            (None, Some(r), Some(w)) => ((w as f32) * r).floor() as u32,
            (None, None, Some(w)) => ((w as f32) * DEFAULT_THRESHOLD_RATIO).floor() as u32,
            (None, _, None) => panic!(
                "CompactionConfig::from_overrides_with_bail_and_custom: no principled default \
                 — context_window is None AND no explicit threshold_tokens was supplied. \
                 Call `validate_compaction_cli_inputs` first, or supply an explicit threshold \
                 or context_window (#482)."
            ),
        };
        Self {
            threshold_tokens: resolved_threshold_tokens,
            // No fallback model id: #2571.
            compactor_model,
            compactor_context_window,
            threshold_ratio,
            context_window,
            strategy: strategy.unwrap_or_default(),
            bail_after_compactions,
            custom_instructions,
        }
    }

    /// Why the loop needs the lower of the two triggers: #2793.
    pub fn effective_trigger_tokens(&self) -> u32 {
        match self.formula_trigger_tokens() {
            Some(formula) => formula.min(self.threshold_tokens),
            None => self.threshold_tokens,
        }
    }

    pub fn formula_trigger_tokens(&self) -> Option<u32> {
        match (self.threshold_ratio, self.context_window) {
            (Some(share), Some(window)) => {
                let trigger = (window as f32) * share;
                Some(trigger.floor() as u32)
            }
            _ => None,
        }
    }
}

/// Why threshold-only mode discloses too: #2571.
pub fn compactor_disclosure_message(cfg: &CompactionConfig) -> Option<String> {
    if cfg.compactor_model.is_some() {
        return None;
    }
    let trigger_desc = match cfg.context_window {
        Some(window) => format!(
            "The primary model's context window is {window} tokens; this dispatch will grow \
             its transcript against that window"
        ),
        None => format!(
            "This dispatch has an absolute compaction threshold of {} tokens configured (no \
             context window is known); it will grow its transcript toward that count",
            cfg.threshold_tokens
        ),
    };
    Some(format!(
        "darkmux-runtime: no compactor is configured for this dispatch (#2571) — \
         compaction is OFF. {trigger_desc} with only the built-in trim between it and \
         overflow, and nothing will summarize the middle. This means the \
         host's `internal.utility` binding is unset (or an old registry never set it) — bind \
         it, or set an explicit `profile.runtime.compaction` compactor, before a long-running \
         dispatch, or expect it to truncate or fail on overflow instead of compacting."
    ))
}

/// Why a missing window and threshold is refused: #482.
pub fn validate_compaction_cli_inputs(
    threshold_tokens: Option<u32>,
    threshold_ratio: Option<f32>,
    context_window: Option<u32>,
) -> std::result::Result<(), String> {
    // Checked first for a targeted message: #482.
    if threshold_tokens.is_none() && threshold_ratio.is_some() && context_window.is_none() {
        return Err(
            "--compact-threshold-ratio was supplied without --context-window. The \
             formula trigger needs both (ratio * window = the prompt-token level \
             at which compaction fires). Either:\n  \
             - add --context-window N (loaded model's n_ctx), or\n  \
             - drop the ratio and use --compact-threshold-tokens N for an \
             absolute trigger.\n\n\
             If you reached this via `darkmux dispatch` or `darkmux lab \
             run`, the host should be supplying --context-window — check that \
             the active profile has a Primary model with `n_ctx` set. See #482."
                .to_string(),
        );
    }
    if threshold_tokens.is_none() && context_window.is_none() {
        return Err(
            "cannot determine compaction threshold — neither --context-window \
             nor --compact-threshold-tokens was supplied. The runtime requires \
             one of:\n  \
             - --context-window N (loaded model's n_ctx; the standard host \
             path derives this from the active profile's primary model)\n  \
             - --compact-threshold-tokens N (operator's explicit absolute \
             trigger)\n\n\
             If you reached this via `darkmux dispatch` or `darkmux lab \
             run`, the host should be supplying --context-window — check that \
             the active profile has a Primary model with `n_ctx` set. See \
             #482."
                .to_string(),
        );
    }
    Ok(())
}

/// Why the compactor gate is unconditional: #2571.
pub fn needs_compaction(
    latest_prompt_tokens: u32,
    message_count: usize,
    cfg: &CompactionConfig,
) -> bool {
    if cfg.compactor_model.is_none() {
        return false;
    }
    if !conversation_long_enough_to_compact(message_count) {
        return false;
    }
    let absolute_tripped = latest_prompt_tokens >= cfg.threshold_tokens;
    let formula_tripped = cfg
        .formula_trigger_tokens()
        .is_some_and(|t| latest_prompt_tokens >= t);
    absolute_tripped || formula_tripped
}

pub fn compaction_is_due(latest_prompt_tokens: u32, messages: &[Message], cfg: &CompactionConfig) -> bool {
    needs_compaction(latest_prompt_tokens, messages.len(), cfg) && compactable_middle(messages).is_some()
}

fn conversation_long_enough_to_compact(message_count: usize) -> bool {
    message_count >= MIN_MESSAGES_TO_COMPACT
}

/// Why: #2792.
const MIN_MESSAGES_TO_COMPACT: usize = PRESERVE_HEAD + 1 + PRESERVE_TAIL;

/// Why snap the boundaries off tool groups: #1158.
fn snap_boundaries_off_tool_groups(
    messages: &[Message],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    let n = messages.len();
    while end < n && messages[end].role == "tool" {
        end += 1;
    }
    while start > 0
        && messages[start - 1]
            .tool_calls
            .as_ref()
            .is_some_and(|calls| !calls.is_empty())
    {
        start -= 1;
    }
    (start, end)
}

/// The model's last message; every result after it has not been sent yet: #3013.
pub fn unanswered_turn_start(messages: &[Message]) -> usize {
    messages.iter().rposition(|m| m.role == "assistant").unwrap_or(messages.len())
}

/// `None` when the middle is empty, or too small for the shortest accepted summary to
/// shrink: #1389.
fn compactable_middle(messages: &[Message]) -> Option<Range<usize>> {
    if !conversation_long_enough_to_compact(messages.len()) {
        return None;
    }
    let (start, end) =
        snap_boundaries_off_tool_groups(messages, PRESERVE_HEAD, messages.len() - PRESERVE_TAIL);
    let middle = start..end.min(unanswered_turn_start(messages));
    let cost = occupancy_cost_of(messages.get(middle.clone())?);
    (!insufficient_reduction(cost, MIN_SUMMARY_CHARS)).then_some(middle)
}

fn require_compactable_middle(messages: &[Message]) -> Result<Range<usize>> {
    compactable_middle(messages).ok_or_else(|| {
        anyhow!(
            "nothing to compact in {} messages: what lies between the first {PRESERVE_HEAD} \
             and the turn the model has not answered is empty or too small to shrink",
            messages.len()
        )
    })
}

enum NarrativeReply {
    Whole(String),
    /// Ended by a token limit, not by the compactor.
    Cut(String),
    Degenerate { chars: usize },
}

impl NarrativeReply {
    fn read(finish_reason: &str, raw: &str) -> Self {
        // Why sanitize before the floor check: #1389.
        let cleaned = sanitize_compactor_summary(raw);
        if is_degenerate_summary(&cleaned) {
            Self::Degenerate { chars: cleaned.trim().chars().count() }
        } else if finish_reason == "length" {
            Self::Cut(cleaned)
        } else {
            Self::Whole(cleaned)
        }
    }
}

fn request_narrative_reply(
    client: &LmStudioClient,
    request: &ChatRequest,
    limit: Option<Duration>,
    generation: u32,
    calls: &mut impl CompactorCalls,
) -> Result<NarrativeReply> {
    let response = client.chat_within(request, limit)?;
    calls.replied(CompactorCall::from_response(generation, request, &response));
    let choice = response.choices.into_iter().next();
    let (raw, finish_reason) = choice
        .and_then(|c| Some((c.message.content?, c.finish_reason)))
        .ok_or_else(|| anyhow!("compactor model returned no content"))?;
    Ok(NarrativeReply::read(&finish_reason, &raw))
}

/// Why one retry, then an error; a cut summary is kept over none, and says so: #1389, #2800.
fn request_narrative_summary(
    client: &LmStudioClient,
    mut request: ChatRequest,
    excerpt: &str,
    generation: u32,
    calls: &mut impl CompactorCalls,
) -> Result<String> {
    let cut_first = match request_narrative_reply(client, &request, None, generation, calls)? {
        NarrativeReply::Whole(summary) => return Ok(summary),
        NarrativeReply::Cut(summary) => {
            eprintln!(
                "darkmux-runtime: compaction #{generation} attempt 1 was cut off at its token \
                 limit after {} chars — retrying once for a shorter summary (#1389)",
                summary.len()
            );
            request.messages[1] = Message::user(narrative_retry_message(excerpt));
            Some(summary)
        }
        NarrativeReply::Degenerate { chars } => {
            eprintln!(
                "darkmux-runtime: compaction #{generation} attempt 1 produced a \
                 degenerate summary ({chars} chars < {MIN_SUMMARY_CHARS}-char floor) — retrying once (#1389)"
            );
            None
        }
    };
    calls.retrying(generation, &request.model);
    let limit = calls.retry_limit();
    let retry = request_narrative_reply(client, &request, limit, generation, calls);
    if let Err(e) = &retry {
        eprintln!("darkmux-runtime: compaction #{generation} attempt 2 failed: {e}");
    }
    settle_narrative_retry(retry, cut_first, generation)
}

fn settle_narrative_retry(retry: Result<NarrativeReply>, cut_first: Option<String>, generation: u32) -> Result<String> {
    let cut = match (retry, cut_first) {
        (Ok(NarrativeReply::Whole(summary)), _) => return Ok(summary),
        (Ok(NarrativeReply::Cut(second)), Some(first)) if first.len() > second.len() => first,
        (Ok(NarrativeReply::Cut(summary)), _) | (_, Some(summary)) => summary,
        (Err(e), None) => return Err(e),
        (Ok(NarrativeReply::Degenerate { .. }), None) => {
            return Err(anyhow!(
                "compaction #{generation} produced a degenerate summary below the \
                 {MIN_SUMMARY_CHARS}-char floor after 2 attempt(s); not installing it \
                 as rebuilt context — escalating instead (#1389)"
            ))
        }
    };
    eprintln!(
        "darkmux-runtime: compaction #{generation} — no whole summary after 2 attempts; using one \
         that was cut off at its token limit, marked as cut off (#1389)"
    );
    Ok(format!("{cut}\n\n{CUT_SUMMARY_NOTE}"))
}

/// Returns the inserted summary's char count: #885.
pub fn compact(
    client: &LmStudioClient,
    messages: &mut Vec<Message>,
    generation: u32,
    cfg: &CompactionConfig,
    calls: &mut impl CompactorCalls,
) -> Result<usize> {
    // Defense in depth behind `needs_compaction`: #2571.
    let compactor_model = cfg.compactor_model.clone().ok_or_else(|| {
        anyhow!(
            "compact() called with no compactor configured (CompactionConfig.compactor_model \
             is None) — the caller must check needs_compaction() first, which now returns \
             false in this case rather than letting compact() invent a model to address (#2571)"
        )
    })?;
    let middle = require_compactable_middle(messages)?;
    let middle_count = middle.len();
    let kept_tail = messages.len() - middle.end;

    let mut middle_messages: Vec<Message> = messages[middle.clone()].to_vec();

    let compactor_system = Message::system(NARRATIVE_COMPACTOR_SYSTEM_PROMPT);
    // Why measure the framing: #2808.
    let framing_chars = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_retry_message("").len();

    // Sized to the compactor's window: #2808.
    let fit = fit_excerpt_to_compactor(&mut middle_messages, cfg, framing_chars);
    if let Some(fit) = &fit {
        if fit.results_trimmed > 0 || fit.arguments_trimmed > 0 {
            eprintln!(
                "darkmux-runtime: compaction #{generation} — the excerpt was {} characters \
                 against the ~{} the compactor's {}-token window leaves for it; elided {} \
                 tool result(s) and {} tool-call argument(s) down to {}. (#2808)",
                fit.before_chars,
                fit.budget_chars,
                fit.window,
                fit.results_trimmed,
                fit.arguments_trimmed,
                fit.after_chars
            );
        }
        if !fit.fits() {
            return Err(excerpt_too_large_error(fit, &compactor_model));
        }
    }
    let middle_rendered = render_messages_as_excerpt(&middle_messages);
    // Why measured against the replaced span: #2808.
    let middle_span_chars = fit.as_ref().map_or(middle_rendered.len(), |f| f.before_chars);

    let compactor_user = Message::user(narrative_user_message(&middle_rendered));

    let request = ChatRequest {
        model: compactor_model,
        messages: vec![compactor_system, compactor_user],
        tools: Vec::new(),
        tool_choice: None,
        temperature: 0.1,
        max_tokens: Some(COMPACTOR_OUTPUT_RESERVE_TOKENS),
        response_format: None,
    };

    eprintln!(
        "darkmux-runtime: compaction #{generation} — summarizing {middle_count} middle messages \
         (preserving {} head + {kept_tail} tail)",
        middle.start
    );

    let summary = request_narrative_summary(client, request, &middle_rendered, generation, calls)?;

    eprintln!(
        "darkmux-runtime: compaction #{generation} — summary {} chars",
        summary.len()
    );

    let replacement_content = format!("[compacted:{generation}] {summary}");

    // Why: #1389.
    if insufficient_reduction(middle_span_chars, replacement_content.len()) {
        return Err(anyhow!(
            "compaction #{generation} shrank the middle by less than {}% \
             ({} -> {} chars) — discarding and escalating rather than looping another \
             pass on the same input (#1389)",
            (MIN_REDUCTION_RATIO * 100.0) as u32,
            middle_span_chars,
            replacement_content.len()
        ));
    }

    let summary_chars = replacement_content.len();
    let replacement = Message::user(replacement_content);
    messages.splice(middle, std::iter::once(replacement));

    Ok(summary_chars)
}

/// Structured-slot fact extraction; `messages` is not mutated on error: #372.
pub fn structured_compact(
    client: &LmStudioClient,
    messages: &mut Vec<Message>,
    generation: u32,
    cfg: &CompactionConfig,
    budget: Option<BudgetSnapshot>,
    calls: &mut impl CompactorCalls,
) -> Result<(StructuredCompactionOutput, usize)> {
    // Defense in depth behind `needs_compaction`: #2571.
    let compactor_model = cfg.compactor_model.clone().ok_or_else(|| {
        anyhow!(
            "structured_compact() called with no compactor configured \
             (CompactionConfig.compactor_model is None) — the caller must check \
             needs_compaction() first, which now returns false in this case rather than \
             letting structured_compact() invent a model to address (#2571)"
        )
    })?;
    let middle = require_compactable_middle(messages)?;
    let middle_count = middle.len();
    let kept_tail = messages.len() - middle.end;

    let mut middle_messages: Vec<Message> = messages[middle.clone()].to_vec();
    // Measured before any elision: #2808.
    let middle_span_cost = occupancy_cost_of(&middle_messages);
    // Why measure the framing with the real request builder: #2808.
    let framing_chars = {
        let probe =
            build_structured_compaction_request(cfg, &compactor_model, generation, middle_count, "");
        probe
            .messages
            .iter()
            .map(|m| m.content.as_deref().map(str::len).unwrap_or(0))
            .sum::<usize>()
    };
    // Sized to the compactor's window: #2808.
    if let Some(fit) = fit_excerpt_to_compactor(&mut middle_messages, cfg, framing_chars) {
        if fit.results_trimmed > 0 || fit.arguments_trimmed > 0 {
            eprintln!(
                "darkmux-runtime: compaction #{generation} — the excerpt was {} characters \
                 against the ~{} the compactor's {}-token window leaves for it; elided {} \
                 tool result(s) and {} tool-call argument(s) down to {}. (#2808)",
                fit.before_chars,
                fit.budget_chars,
                fit.window,
                fit.results_trimmed,
                fit.arguments_trimmed,
                fit.after_chars
            );
        }
        if !fit.fits() {
            return Err(excerpt_too_large_error(&fit, &compactor_model));
        }
    }
    let middle_rendered = render_messages_as_excerpt(&middle_messages);

    let request = build_structured_compaction_request(
        cfg,
        &compactor_model,
        generation,
        middle_count,
        &middle_rendered,
    );

    eprintln!(
        "darkmux-runtime: tier-2 compaction #{generation} — \
         summarizing {middle_count} middle messages (preserving {} head + {kept_tail} tail)",
        middle.start
    );

    // Why keep a retry the repair layers mostly make redundant: #401, #354.
    let parse_result_1 = call_and_parse(client, &request, None, generation, calls);
    let parsed = match parse_result_1 {
        Ok(out) => out,
        Err(e1) => {
            eprintln!(
                "darkmux-runtime: tier-2 compaction #{generation} attempt 1 failed: {e1} — retrying once"
            );
            // Retries on any failure, including a deterministic truncation: #905.
            calls.retrying(generation, &request.model);
            let limit = calls.retry_limit();
            call_and_parse(client, &request, limit, generation, calls).map_err(|e2| {
                anyhow!("tier-2 compaction failed twice (attempt 1: {e1}; attempt 2: {e2})")
            })?
        }
    };

    eprintln!(
        "darkmux-runtime: tier-2 compaction #{generation} — parsed structured output \
         (schema={} gen={})",
        parsed.compaction_metadata.schema_version, parsed.compaction_metadata.generation
    );

    // Caps are already applied by `call_and_parse`: #3745.
    let mut capped = parsed;

    // Why: #439.
    if let Some(b) = budget {
        capped.compaction_metadata.turns_used = Some(b.turns_used);
        capped.compaction_metadata.max_turns = b.max_turns;
        capped.compaction_metadata.cumulative_completion_tokens_used =
            Some(b.cumulative_completion_tokens_used);
        capped.compaction_metadata.max_cumulative_completion_tokens =
            b.max_cumulative_completion_tokens;
        capped.compaction_metadata.max_tokens_per_call = Some(b.max_tokens_per_call);
    }

    // Why sanitize the rendered markdown, apply no floor, and check reduction: #1389, #2793.
    let markdown = sanitize_compactor_summary(&render_structured_output_as_markdown(
        &capped,
        middle_count,
    ));
    // Why a SYSTEM-role message: #354. Why compare occupancy costs, not
    // `insufficient_reduction`, and what that still does not guard: #2793.
    let middle_cost = middle_span_cost;
    if markdown.len() >= middle_cost {
        return Err(anyhow!(
            "structured compaction #{generation} would not shrink the thread \
             ({middle_cost} chars of middle -> a {} char replacement) — skipping it \
             rather than installing a replacement at least as large as what it \
             replaces (#2793)",
            markdown.len()
        ));
    }

    let summary_chars = markdown.len();
    let replacement = Message {
        role: "system".to_string(),
        content: Some(markdown),
        tool_calls: None,
        tool_call_id: None,
        name: None,
        reasoning_content: None,
    };
    messages.splice(middle, std::iter::once(replacement));

    Ok((capped, summary_chars))
}

fn build_compactor_user_message(
    generation: u32,
    middle_count: usize,
    middle_rendered: &str,
) -> String {
    format!(
        "Summarize the following conversation excerpt into the structured-slot \
         schema. Output JSON ONLY — no prose prefix, no markdown fences. \
         schema_version=\"0.1\", generation={generation}, \
         source_message_count={middle_count}.\n\n\
         ---\n{middle_rendered}\n---"
    )
}

/// Why the model id is a separate, already-unwrapped parameter: #2571.
fn build_structured_compaction_request(
    cfg: &CompactionConfig,
    compactor_model: &str,
    generation: u32,
    middle_count: usize,
    middle_rendered: &str,
) -> ChatRequest {
    let compactor_system = Message::system(structured_compactor_system_prompt_with_custom(
        cfg.custom_instructions.as_deref(),
    ));
    let compactor_user = Message::user(build_compactor_user_message(
        generation,
        middle_count,
        middle_rendered,
    ));

    ChatRequest {
        model: compactor_model.to_string(),
        messages: vec![compactor_system, compactor_user],
        tools: Vec::new(),
        tool_choice: None,
        temperature: 0.1,
        max_tokens: Some(COMPACTOR_OUTPUT_RESERVE_TOKENS),
        // Why `json_schema`, not `json_object`: #375.
        response_format: Some(structured_output_response_format_schema()),
    }
}

/// Why `additionalProperties: true`: #354.
fn structured_output_response_format_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "json_schema",
        "json_schema": {
            "name": "StructuredCompactionOutput",
            "strict": false,
            "schema": {
                "type": "object",
                "properties": {
                    "objective": {"type": "string"},
                    "current_truth": {
                        "type": "object",
                        "properties": {
                            "active_files": {"type": "string"},
                            "test_outcomes": {"type": "string"},
                            "external_state": {"type": "string"}
                        },
                        "additionalProperties": false
                    },
                    "compaction_metadata": {
                        "type": "object",
                        "properties": {
                            "schema_version": {"type": "string"},
                            "generation": {"type": "integer"},
                            "source_message_count": {"type": "integer"}
                        },
                        "required": ["schema_version", "generation", "source_message_count"],
                        "additionalProperties": false
                    },
                    "completed_decisions": {"type": "string"},
                    "errors_to_preserve": {"type": "string"},
                    "next_concrete_actions": {"type": "string"},
                    "verify_criteria": {"type": "string"},
                    "phase_id": {"type": "string"}
                },
                "required": ["objective", "current_truth", "compaction_metadata"],
                "additionalProperties": true
            }
        }
    })
}

fn structured_compactor_system_prompt() -> &'static str {
    "You are a conversation compactor. You will be given a conversation excerpt \
     and you MUST return JSON conforming to this schema:\n\
     \n\
     {\n  \
       \"objective\": <string, REQUIRED>,\n  \
       \"current_truth\": {\n    \
         \"active_files\": <string, optional>,\n    \
         \"test_outcomes\": <string, optional>,\n    \
         \"external_state\": <string, optional>\n  \
       },\n  \
       \"compaction_metadata\": {\n    \
         \"schema_version\": <string, REQUIRED>,\n    \
         \"generation\": <integer, REQUIRED>,\n    \
         \"source_message_count\": <integer, REQUIRED>\n  \
       },\n  \
       \"completed_decisions\": <string, optional>,\n  \
       \"errors_to_preserve\": <string, optional>,\n  \
       \"next_concrete_actions\": <string, optional>,\n  \
       \"verify_criteria\": <string, optional>,\n  \
       \"phase_id\": <string, optional>\n  \
     }\n\
     \n\
     Output JSON ONLY. No prose. No markdown fences. The metadata fields \
     (schema_version, generation, source_message_count) are provided in the \
     user message — copy them into your output exactly.\n\
     \n\
     Per-slot guidance: be specific and dense. Each slot string REPLACES the \
     corresponding portion of the agent's working memory for subsequent turns. \
     Omit optional slots that have no meaningful content (don't pad with \
     \"(none)\" or \"N/A\")."
}

pub fn structured_compactor_system_prompt_with_custom(custom_instructions: Option<&str>) -> String {
    let mut prompt = structured_compactor_system_prompt().to_string();
    if let Some(custom) = custom_instructions {
        prompt.push_str("\n\nOperator guidance for slot population:\n");
        prompt.push_str(custom);
    }
    prompt
}

/// Two recovery layers, lexical then schema, that keep the slot shape: #401.
/// A reply with no summary content is refused: #3745.
fn call_and_parse(
    client: &LmStudioClient,
    request: &ChatRequest,
    limit: Option<Duration>,
    generation: u32,
    calls: &mut impl CompactorCalls,
) -> Result<StructuredCompactionOutput> {
    let response = client.chat_within(request, limit)?;
    calls.replied(CompactorCall::from_response(generation, request, &response));
    let message = response
        .choices
        .into_iter()
        .next()
        .map(|c| c.message)
        .ok_or_else(|| anyhow!("compactor returned no choice"))?;
    let content = extract_compactor_content(message)?;
    let mut parsed = parse_compactor_response_content(&content)?;
    // Capped before the content check: #3745.
    apply_slot_caps(&mut parsed, &default_slot_caps_v0_1());
    if !carries_summary_content(&parsed) {
        return Err(anyhow!(
            "the compactor reply parsed but carried no summary content: every content \
             slot was missing or blank, so installing it would erase the middle of the \
             thread (#3745)"
        ));
    }
    Ok(parsed)
}

/// What counts as model-written working memory: #3745.
fn carries_summary_content(out: &StructuredCompactionOutput) -> bool {
    rendered_slots(out)
        .into_iter()
        .filter(|slot| slot.working_memory)
        .filter_map(|slot| slot.text)
        .any(|text| text != PATCHED_OBJECTIVE_SENTINEL && !text.trim().is_empty())
}

pub(crate) fn parse_compactor_response_content(content: &str) -> Result<StructuredCompactionOutput> {
    let (value, repaired) = crate::json_repair::parse_with_repair::<serde_json::Value>(content)
        .map_err(|e| {
            anyhow!("parsing compactor JSON failed (even after repair): {e} — content: {content}")
        })?;
    if repaired {
        eprintln!(
            "darkmux-runtime: ⚒ compactor JSON repaired — original output was truncated, \
             state machine balanced open string + containers to land a partial parse. \
             Repair is lossy (model's intended content past truncation is gone). (#401 layer 1)"
        );
    }

    let (patched_value, was_patched) = patch_missing_required_fields(value);
    if was_patched {
        eprintln!(
            "darkmux-runtime: ⚙ compactor output patched — required schema fields were missing \
             after lexical repair (model truncated before emitting them); inserted defaults so \
             the partial compaction still lands. truncation_patched=true on metadata. (#401 layer 2)"
        );
    }

    // Why sorted first: #3112.
    let patched_value = crate::key_order::sorted(patched_value);
    let mut out = serde_json::from_value::<StructuredCompactionOutput>(patched_value).map_err(|e| {
        anyhow!(
            "parsing compactor JSON failed (even after repair + schema patch): {e} \
             — content: {content}"
        )
    })?;
    // Why one flag per repair layer: #3074.
    if repaired {
        out.compaction_metadata.lexically_repaired = Some(true);
    }
    if was_patched {
        out.compaction_metadata.truncation_patched = Some(true);
    }
    Ok(out)
}

/// Model-facing; its bytes are frozen: #401.
const PATCHED_OBJECTIVE_SENTINEL: &str =
    "(compaction output truncated; objective slot not emitted by model)";

/// Why only required fields are patched, and why generation 0: #401.
fn patch_missing_required_fields(mut value: serde_json::Value) -> (serde_json::Value, bool) {
    let mut was_patched = false;

    let Some(obj) = value.as_object_mut() else {
        return (value, false);
    };

    if !obj.contains_key("objective") {
        obj.insert(
            "objective".to_string(),
            serde_json::Value::String(PATCHED_OBJECTIVE_SENTINEL.to_string()),
        );
        was_patched = true;
    }

    if !obj.contains_key("current_truth") {
        obj.insert("current_truth".to_string(), serde_json::json!({}));
        was_patched = true;
    }

    if !obj.contains_key("compaction_metadata") {
        obj.insert(
            "compaction_metadata".to_string(),
            serde_json::json!({
                "schema_version": "0.1",
                "generation": 0,
                "source_message_count": 0,
            }),
        );
        was_patched = true;
    }

    if was_patched {
        if let Some(meta) = obj
            .get_mut("compaction_metadata")
            .and_then(|v| v.as_object_mut())
        {
            meta.insert(
                "truncation_patched".to_string(),
                serde_json::Value::Bool(true),
            );
        }
    }

    (value, was_patched)
}

/// Why fall back to `reasoning_content`: #376.
fn extract_compactor_content(message: Message) -> Result<String> {
    let content = message.content.filter(|s| !s.is_empty());
    let reasoning = message.reasoning_content.filter(|s| !s.is_empty());
    content
        .or(reasoning)
        .ok_or_else(|| anyhow!("compactor returned no content or reasoning_content"))
}

/// The v0.1 caps: #354.
pub fn default_slot_caps_v0_1() -> std::collections::BTreeMap<String, u32> {
    let entries: &[(&str, u32)] = &[
        ("objective", 1024),
        ("current_truth.active_files", 4096),
        ("current_truth.test_outcomes", 2048),
        ("current_truth.external_state", 2048),
        ("completed_decisions", 4096),
        ("errors_to_preserve", 2048),
        ("next_concrete_actions", 1024),
        ("verify_criteria", 1024),
        ("phase_id", 256),
    ];
    entries.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

/// A byte cap clamped down to a char boundary: #354, #873.
pub fn apply_slot_caps(
    out: &mut StructuredCompactionOutput,
    caps: &std::collections::BTreeMap<String, u32>,
) {
    fn cap(value: &mut String, max: usize) {
        if value.len() > max {
            let mut b = max;
            while b > 0 && !value.is_char_boundary(b) {
                b -= 1;
            }
            value.truncate(b);
        }
    }
    fn cap_opt(value: &mut Option<String>, max: usize) {
        if let Some(s) = value.as_mut() {
            cap(s, max);
        }
    }
    if let Some(&n) = caps.get("objective") {
        cap(&mut out.objective, n as usize);
    }
    if let Some(&n) = caps.get("current_truth.active_files") {
        cap_opt(&mut out.current_truth.active_files, n as usize);
    }
    if let Some(&n) = caps.get("current_truth.test_outcomes") {
        cap_opt(&mut out.current_truth.test_outcomes, n as usize);
    }
    if let Some(&n) = caps.get("current_truth.external_state") {
        cap_opt(&mut out.current_truth.external_state, n as usize);
    }
    if let Some(&n) = caps.get("completed_decisions") {
        cap_opt(&mut out.completed_decisions, n as usize);
    }
    if let Some(&n) = caps.get("errors_to_preserve") {
        cap_opt(&mut out.errors_to_preserve, n as usize);
    }
    if let Some(&n) = caps.get("next_concrete_actions") {
        cap_opt(&mut out.next_concrete_actions, n as usize);
    }
    if let Some(&n) = caps.get("verify_criteria") {
        cap_opt(&mut out.verify_criteria, n as usize);
    }
    if let Some(&n) = caps.get("phase_id") {
        cap_opt(&mut out.phase_id, n as usize);
    }
}

/// Why a SYSTEM-role render: #354. Empty optional slots are skipped.
pub fn render_structured_output_as_markdown(
    out: &StructuredCompactionOutput,
    compacted_message_count: usize,
) -> String {
    let mut md = String::new();
    md.push_str(&format!(
        "### Working memory state (compacted from {compacted_message_count} earlier turns)\n\n"
    ));

    // Why neutral budget wording, and the reminder's source: #439, #442.
    let m = &out.compaction_metadata;
    if let (Some(used), Some(max)) = (m.turns_used, m.max_turns) {
        let remaining = max.saturating_sub(used);
        md.push_str("**Dispatch budget**:\n");
        md.push_str(&format!(
            "- Turns: {used} of {max} used ({remaining} remaining)\n"
        ));
        if let (Some(tu), Some(tmax)) = (
            m.cumulative_completion_tokens_used,
            m.max_cumulative_completion_tokens,
        ) {
            let trem = tmax.saturating_sub(tu);
            md.push_str(&format!(
                "- Cumulative completion tokens: {tu} of {tmax} used ({trem} remaining)\n"
            ));
        }
        if let Some(per_call) = m.max_tokens_per_call {
            md.push_str(&format!(
                "- Per-call token cap: {per_call} (per-turn emission ceiling)\n"
            ));
        }
        md.push_str(
            "\nTreat these as a *floor*, not a *ceiling* — finishing in fewer turns is better \
             than filling them. Reasoning tokens count toward both per-turn and cumulative caps. \
             Group reads/searches; don't re-verify confirmed facts. When you have enough to \
             answer, emit your final answer and stop. If the budget won't fit the remaining \
             work, escalate via `BLOCKED: <one-line>. Need decision on: <specifics>.`\n\n",
        );
    }

    for slot in rendered_slots(out) {
        let Some(text) = slot.text else { continue };
        let separator = if slot.inline { " " } else { "\n" };
        md.push_str(&format!("**{}:**{separator}{text}\n\n", slot.heading));
    }
    md
}

struct RenderedSlot<'a> {
    heading: &'static str,
    inline: bool,
    /// Only these count toward [`carries_summary_content`]: #3745.
    working_memory: bool,
    text: Option<&'a str>,
}

/// The one slot list the renderer and the content check share: #3745.
fn rendered_slots(out: &StructuredCompactionOutput) -> [RenderedSlot<'_>; 9] {
    let truth = &out.current_truth;
    let slot = |heading, inline, working_memory, text| RenderedSlot { heading, inline, working_memory, text };
    [
        slot("Objective", true, true, Some(out.objective.as_str())),
        slot("Current truth — active files", false, true, truth.active_files.as_deref()),
        slot("Current truth — test outcomes", false, true, truth.test_outcomes.as_deref()),
        slot("Current truth — external state", false, true, truth.external_state.as_deref()),
        slot("Completed decisions", false, true, out.completed_decisions.as_deref()),
        slot("Errors to preserve", false, true, out.errors_to_preserve.as_deref()),
        slot("Next concrete actions", false, true, out.next_concrete_actions.as_deref()),
        slot("Verify criteria", true, true, out.verify_criteria.as_deref()),
        slot("Phase", true, false, out.phase_id.as_deref()),
    ]
}

/// Must stay identical to `loop_runner::measure_request_context`'s accounting,
/// not the excerpt render: #2793.
fn occupancy_cost_of(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|m| {
            m.content.as_ref().map(|s| s.len()).unwrap_or(0)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| {
                        tcs.iter()
                            .map(|tc| tc.function.name.len() + tc.function.arguments.len())
                            .sum::<usize>()
                    })
                    .unwrap_or(0)
        })
        .sum()
}

// Bounding the excerpt by the compactor's own window: #2808.

/// Both compactor requests take their `max_tokens` from this: #2808.
const COMPACTOR_OUTPUT_RESERVE_TOKENS: u32 = 4096;


/// Why below chars/4: #2808.
const EXCERPT_CHARS_PER_TOKEN: f64 = 2.75;

const EXCERPT_MIN_BODY_BYTES: usize = 512;

fn excerpt_budget_chars(compactor_window: u32, framing_chars: usize) -> usize {
    let usable_tokens = compactor_window.saturating_sub(COMPACTOR_OUTPUT_RESERVE_TOKENS);
    let usable_chars = (usable_tokens as f64 * EXCERPT_CHARS_PER_TOKEN) as usize;
    usable_chars.saturating_sub(framing_chars)
}

fn raw_message_bytes(messages: &[Message]) -> usize {
    messages
        .iter()
        .map(|m| {
            m.content.as_ref().map(|s| s.len()).unwrap_or(0)
                + m.tool_calls
                    .as_ref()
                    .map(|tcs| {
                        tcs.iter()
                            .map(|tc| tc.function.name.len() + tc.function.arguments.len())
                            .sum::<usize>()
                    })
                    .unwrap_or(0)
        })
        .sum()
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ExcerptFit {
    pub(crate) window: u32,
    pub(crate) budget_chars: usize,
    /// The span the summary replaces, so the min-reduction denominator: #2808.
    pub(crate) before_chars: usize,
    pub(crate) after_chars: usize,
    pub(crate) results_trimmed: usize,
    pub(crate) arguments_trimmed: usize,
    pub(crate) bodies_still_large: usize,
    pub(crate) framing_chars: usize,
}

impl ExcerptFit {
    fn fits(&self) -> bool {
        self.after_chars <= self.budget_chars
    }
}

/// Only tool-result bodies are elided, so every message is still summarized;
/// `None` leaves the excerpt unbounded: #2808.
pub(crate) fn fit_excerpt_to_compactor(
    middle: &mut [Message],
    cfg: &CompactionConfig,
    framing_chars: usize,
) -> Option<ExcerptFit> {
    let window = cfg.compactor_context_window?;
    let budget_chars = excerpt_budget_chars(window, framing_chars);
    let before_chars = render_messages_as_excerpt(middle).len();
    if before_chars <= budget_chars {
        return Some(ExcerptFit {
            window,
            budget_chars,
            before_chars,
            after_chars: before_chars,
            results_trimmed: 0,
            arguments_trimmed: 0,
            bodies_still_large: 0,
            framing_chars,
        });
    }
    let framing = before_chars.saturating_sub(raw_message_bytes(middle));
    let raw_target = budget_chars.saturating_sub(framing);
    let stats = crate::tool_result_prune::hard_trim_to_fit(
        middle,
        raw_target,
        EXCERPT_MIN_BODY_BYTES,
        crate::tool_result_prune::TrimOrder::LargestFirst,
    );

    // Why tool-call arguments are elided here and nowhere else: #2808.
    let results_trimmed = stats.results_trimmed;
    let mut arguments_trimmed = 0usize;
    let mut after_chars = render_messages_as_excerpt(middle).len();
    while after_chars > budget_chars {
        let overshoot = after_chars - budget_chars;
        let Some((mi, ci, len)) = largest_tool_call_argument(middle) else {
            break;
        };
        if len <= EXCERPT_MIN_BODY_BYTES {
            break;
        }
        let allowed = len.saturating_sub(overshoot).max(EXCERPT_MIN_BODY_BYTES);
        let Some(calls) = middle[mi].tool_calls.as_mut() else {
            break;
        };
        let Some(trimmed) =
            crate::tool_result_prune::trim_body_to(&calls[ci].function.arguments, allowed)
        else {
            break;
        };
        calls[ci].function.arguments = trimmed;
        arguments_trimmed += 1;
        after_chars = render_messages_as_excerpt(middle).len();
    }

    Some(ExcerptFit {
        window,
        budget_chars,
        before_chars,
        after_chars,
        results_trimmed,
        arguments_trimmed,
        bodies_still_large: middle
            .iter()
            .filter(|m| m.role == "tool")
            .filter_map(|m| m.content.as_deref())
            .filter(|b| b.len() > EXCERPT_MIN_BODY_BYTES)
            .count(),
        framing_chars,
    })
}

/// Names the compactor and its window: #44, #2808.
fn excerpt_too_large_error(fit: &ExcerptFit, compactor_model: &str) -> anyhow::Error {
    if fit.budget_chars == 0 {
        return anyhow!(
            "the compactor `{compactor_model}` loads at {} tokens, which its own {}-token \
             summary and {} characters of instruction framing consume entirely — there is no \
             room left for ANY excerpt, whatever the thread looks like. Raise the compactor's \
             `n_ctx` in the active profile. (#2808)",
            fit.window,
            COMPACTOR_OUTPUT_RESERVE_TOKENS,
            fit.framing_chars,
        );
    }
    // Why say which fact is true: #2808.
    let why = if fit.bodies_still_large > 0 {
        "some tool-result bodies could not be reduced any further"
    } else {
        "the remaining weight is message content, not tool results or tool-call arguments"
    };
    anyhow!(
        "compaction excerpt is {} characters after eliding {} tool result(s) and {} \
         tool-call argument(s), and the compactor `{compactor_model}` loads at {} tokens — \
         about {} characters of excerpt once its own {}-token summary and {} characters of \
         instruction framing are reserved. {why}. Raise the compactor's `n_ctx` in the \
         active profile, or lower the compaction threshold so the middle is smaller when it \
         fires. (#2808)",
        fit.after_chars,
        fit.results_trimmed,
        fit.arguments_trimmed,
        fit.window,
        fit.budget_chars,
        COMPACTOR_OUTPUT_RESERVE_TOKENS,
        fit.framing_chars,
    )
}

const NARRATIVE_COMPACTOR_SYSTEM_PROMPT: &str =
    "You are a conversation compactor. Read the conversation excerpt below \
     and produce a concise summary that preserves: (1) what's been decided, \
     (2) what tools have been called and what they returned, (3) what state \
     changes have been made (files written, commands run, edits applied), \
     (4) what's currently in progress. Be specific and dense — this summary \
     REPLACES the excerpt in the agent's working memory. Do not editorialize. \
     Do not add framing language. Just the summary.";

fn narrative_user_message(excerpt: &str) -> String {
    format!("Summarize the following conversation excerpt:\n\n---\n{excerpt}\n---\n\nSummary:")
}

/// Differs only after the excerpt, so the engine's prompt cache still covers it: #1389.
fn narrative_retry_message(excerpt: &str) -> String {
    let first = narrative_user_message(excerpt);
    let asked = first.strip_suffix("Summary:").unwrap_or(&first);
    format!("{asked}Keep the summary under 1500 words: a longer one is cut off.\n\nSummary:")
}

/// Model-facing, after a summary the compactor never finished: #1389.
const CUT_SUMMARY_NOTE: &str = "[This summary was cut off at the length limit: its end is missing.]";

fn largest_tool_call_argument(messages: &[Message]) -> Option<(usize, usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (mi, m) in messages.iter().enumerate() {
        let Some(calls) = m.tool_calls.as_ref() else {
            continue;
        };
        for (ci, c) in calls.iter().enumerate() {
            let len = c.function.arguments.len();
            // Why no sentinel skip, and why the loop still terminates: #2808.
            if best.is_none() || best.is_some_and(|(_, _, b)| len > b) {
                best = Some((mi, ci, len));
            }
        }
    }
    best
}

fn render_messages_as_excerpt(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        out.push_str(&format!("[{}]: ", m.role));
        if let Some(content) = &m.content {
            out.push_str(content);
        }
        if let Some(calls) = &m.tool_calls {
            for c in calls {
                out.push_str(&format!(
                    "\n  tool_call: {}({})",
                    c.function.name, c.function.arguments
                ));
            }
        }
        if let Some(name) = &m.name {
            out.push_str(&format!("\n  (tool result for: {name})"));
        }
        out.push_str("\n\n");
    }
    out
}


/// Required slots and tolerated unknown fields: #354.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct StructuredCompactionOutput {
    pub objective: String,
    pub current_truth: CurrentTruth,
    pub compaction_metadata: CompactionMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_decisions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors_to_preserve: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_concrete_actions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_criteria: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_id: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct CurrentTruth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_files: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_outcomes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_state: Option<String>,
}

#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CompactionMetadata {
    pub schema_version: String,
    pub generation: u32,
    pub source_message_count: u32,
    /// Why: #401.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_patched: Option<bool>,
    /// Why distinct from `truncation_patched`: #3074.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexically_repaired: Option<bool>,
    /// Why: #439.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turns_used: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cumulative_completion_tokens_used: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cumulative_completion_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens_per_call: Option<u32>,
}

/// Why no wall-clock budget: #439.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetSnapshot {
    pub turns_used: u32,
    /// Why: #457.
    pub max_turns: Option<u32>,
    pub cumulative_completion_tokens_used: u32,
    /// Why: #457.
    pub max_cumulative_completion_tokens: Option<u32>,
    pub max_tokens_per_call: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::GuardedMockServer;


    use httpmock::prelude::*;

    fn chat_response_with_json_content(json_content: &str) -> serde_json::Value {
        serde_json::json!({
            "id": "chatcmpl-compaction-test",
            "object": "chat.completion",
            "created": 1700000000,
            "model": "test-compactor",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": json_content,
                },
                "finish_reason": "stop",
            }],
            "usage": {
                "prompt_tokens": 500,
                "completion_tokens": 80,
                "total_tokens": 580,
            },
        })
    }

    /// httpmock's matcher is a plain `fn` pointer and cannot close over local state.
    static EXCERPT_WIRE: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();

    fn capture_excerpt_wire(req: &httpmock::prelude::HttpMockRequest) -> bool {
        if let Some(cell) = EXCERPT_WIRE.get() {
            if let Some(b) = req.body.as_ref() {
                cell.lock().unwrap().push(String::from_utf8_lossy(b).to_string());
            }
        }
        true
    }

    /// Results paired to their calls, so the boundary snap leaves the span in place.
    fn messages_with_a_heavy_tool_middle(body_len: usize) -> Vec<Message> {
        let huge = "x".repeat(body_len);
        let mut v = vec![Message::system("you are an agent"), Message::user("do the thing")];
        for n in 0..2 {
            let id = format!("call_{n}");
            v.push(Message::assistant("calling read"));
            v.push(Message::tool_result(&id, "read", &huge));
        }
        for n in 0..4 {
            v.push(Message::user(format!("tail {n}")));
        }
        v
    }

    /// Asserted on the wire, not on a record: #2808.
    #[test]
    #[serial_test::serial]
    fn a_middle_larger_than_the_compactor_is_elided_before_it_is_sent() {
        EXCERPT_WIRE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        EXCERPT_WIRE.get().unwrap().lock().unwrap().clear();
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(capture_excerpt_wire);
            then.status(200).json_body(chat_response_with_json_content("a short summary"));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let mut messages = messages_with_a_heavy_tool_middle(20_000);
        let cfg = CompactionConfig {
            compactor_context_window: Some(8_000),
            ..CompactionConfig::never_compact_with_model()
        };
        let budget = excerpt_budget_chars(8_000, 0);

        let _ = compact(&client, &mut messages, 1, &cfg, &mut Vec::new());

        let bodies = EXCERPT_WIRE.get().unwrap().lock().unwrap().clone();
        assert!(!bodies.is_empty(), "the compactor was never called at all");
        let body = &bodies[0];
        assert!(
            body.len() < 40_000,
            "the un-elided 40,000-character middle reached the wire: {} bytes",
            body.len()
        );
        assert!(
            body.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL),
            "the posted excerpt must carry the elision marker, proving the SHRUNK \
             middle was sent rather than the original"
        );
        assert!(
            body.len() < budget + 4_000,
            "and it must land near the {budget}-character budget the compactor's \
             8,000-token window leaves: {} bytes",
            body.len()
        );
    }

    /// Why: #2808.
    #[test]
    #[serial_test::serial]
    fn an_excerpt_that_cannot_shrink_names_the_compactor_and_its_window() {
        let server = GuardedMockServer::start();
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let huge = "y".repeat(20_000);
        let mut messages = vec![Message::system("sys"), Message::user("go")];
        for _ in 0..3 {
            messages.push(Message::assistant(&huge));
        }
        for n in 0..4 {
            messages.push(Message::user(format!("tail {n}")));
        }
        let cfg = CompactionConfig {
            compactor_context_window: Some(8_000),
            ..CompactionConfig::never_compact_with_model()
        };

        let err = compact(&client, &mut messages, 1, &cfg, &mut Vec::new())
            .expect_err("an excerpt that cannot fit the compactor must not be posted");
        let msg = err.to_string();

        assert!(msg.contains("8000"), "the compactor's window must be named: {msg}");
        assert!(
            msg.contains("remaining weight is message content"),
            "and it must name the REAL reason — this middle's weight is assistant \
             content, so there is nothing in tool results left to elide: {msg}"
        );
        assert!(
            msg.contains("n_ctx"),
            "and point at the knob that fixes it: {msg}"
        );
    }

    fn one_dominant_result_thread(body_len: usize) -> (Vec<Message>, usize) {
        let huge = "x".repeat(body_len);
        let mut v = vec![Message::system("you are an agent"), Message::user("do the thing")];
        v.push(Message::assistant("calling read"));
        v.push(Message::tool_result("c1", "read", &huge));
        v.push(Message::assistant("tail 0"));
        for n in 1..4 {
            v.push(Message::user(format!("tail {n}")));
        }
        let original = render_messages_as_excerpt(&v[2..4]).len();
        (v, original)
    }

    /// Why: #2808.
    #[test]
    #[serial_test::serial]
    fn the_elision_spends_the_budget_it_was_given() {
        let (mut messages, original) = one_dominant_result_thread(45_000);
        let cfg = CompactionConfig {
            compactor_context_window: Some(16_000),
            ..CompactionConfig::never_compact_with_model()
        };
        let mut middle: Vec<Message> = messages.drain(2..4).collect();
        let framing = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_user_message("").len();

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, framing)
            .expect("a window is configured");

        assert_eq!(fit.before_chars, original, "before_chars must be the PRE-elision span");
        assert!(fit.fits(), "the elided excerpt must be inside the budget");
        let used = fit.after_chars as f64 / fit.budget_chars as f64;
        assert!(
            used > 0.5,
            "the elision must USE the budget, not collapse to the 512-byte floor: \
             {} of {} characters ({:.1}%)",
            fit.after_chars,
            fit.budget_chars,
            used * 100.0
        );
    }

    /// The summary is sized where the two denominators disagree, so reverting
    /// either fix alone reds this: #2808.
    #[test]
    #[serial_test::serial]
    fn the_reduction_guard_measures_the_span_being_replaced() {
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content(&"summary text. ".repeat(2_150)));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let (mut messages, original) = one_dominant_result_thread(45_000);
        let cfg = CompactionConfig {
            compactor_context_window: Some(16_000),
            ..CompactionConfig::never_compact_with_model()
        };

        let installed = compact(&client, &mut messages, 1, &cfg, &mut Vec::new()).unwrap_or_else(|e| {
            panic!(
                "this summary is a real reduction against the {original}-character span it \
                 replaces, and must be accepted. Measuring it against the ELIDED excerpt \
                 instead is what refused it: {e}"
            )
        });
        assert!(installed > 0, "a summary must actually be installed");
    }

    /// The payload is sized where the two denominators disagree: #2808.
    #[test]
    #[serial_test::serial]
    fn the_structured_guard_measures_the_span_being_replaced() {
        let server = GuardedMockServer::start();
        let slot = "s".repeat(16_000);
        let body = format!(
            r#"{{"objective":"{slot}","current_truth":{{"active_files":"{slot}"}},"compaction_metadata":{{"schema_version":"0.1","generation":1,"source_message_count":2}}}}"#
        );
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let (mut messages, original) = one_dominant_result_thread(60_000);
        let cfg = CompactionConfig {
            // Measured: real middle 60,012, elided excerpt ~3,900, replacement ~5,234.
            compactor_context_window: Some(6_000),
            strategy: CompactionStrategy::StructuredSlot,
            ..CompactionConfig::never_compact_with_model()
        };

        let out = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new());
        let (_, summary_chars) = out.unwrap_or_else(|e| {
            panic!(
                "this replacement is a real reduction against the {original}-character \
                 span it replaces. Measuring it against the ELIDED excerpt instead is \
                 what refuses it: {e}"
            )
        });
        assert!(summary_chars > 0, "a summary must be installed");
    }

    /// Pins both call sites' framing on the wire: #2808.
    #[test]
    #[serial_test::serial]
    fn the_narrative_call_site_budgets_for_its_own_framing() {
        NARRATIVE_WIRE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        NARRATIVE_WIRE.get().unwrap().lock().unwrap().clear();
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(capture_narrative_wire);
            then.status(200).json_body(chat_response_with_json_content("tiny summary"));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let window = 16_000u32;
        let (mut messages, _) = one_dominant_result_thread(60_000);
        let cfg = CompactionConfig {
            compactor_context_window: Some(window),
            ..CompactionConfig::never_compact_with_model()
        };

        let _ = compact(&client, &mut messages, 1, &cfg, &mut Vec::new());

        let bodies = NARRATIVE_WIRE.get().unwrap().lock().unwrap().clone();
        assert!(!bodies.is_empty(), "the compactor was never called");
        let sent: usize = serde_json::from_str::<serde_json::Value>(&bodies[0])
            .expect("the request body is JSON")["messages"]
            .as_array()
            .expect("messages array")
            .iter()
            .map(|m| m["content"].as_str().map(str::len).unwrap_or(0))
            .sum();

        let usable = ((window - COMPACTOR_OUTPUT_RESERVE_TOKENS) as f64
            * EXCERPT_CHARS_PER_TOKEN) as usize;
        assert!(
            sent <= usable,
            "the assembled request is {sent} characters against the {usable} the \
             {window}-token window leaves — the call site budgeted an excerpt without \
             reserving room for its own system prompt and wrapper"
        );
    }

    static NARRATIVE_WIRE: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();

    fn capture_narrative_wire(req: &httpmock::prelude::HttpMockRequest) -> bool {
        if let Some(cell) = NARRATIVE_WIRE.get() {
            if let Some(b) = req.body.as_ref() {
                cell.lock().unwrap().push(String::from_utf8_lossy(b).to_string());
            }
        }
        true
    }

    #[test]
    fn both_call_sites_measure_their_real_framing() {
        let narrative = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_user_message("").len();
        assert!(
            narrative > 500,
            "the narrative framing is a real system prompt, not zero: {narrative}"
        );
        assert!(
            narrative_user_message("").len() < narrative_user_message("xxxx").len(),
            "the wrapper must be measurable independently of the excerpt"
        );

        let bare = CompactionConfig {
            strategy: CompactionStrategy::StructuredSlot,
            ..CompactionConfig::never_compact_with_model()
        };
        let measure = |cfg: &CompactionConfig| {
            build_structured_compaction_request(cfg, "m", 1, 4, "")
                .messages
                .iter()
                .map(|m| m.content.as_deref().map(str::len).unwrap_or(0))
                .sum::<usize>()
        };
        let structured = measure(&bare);
        assert!(
            structured > 1_000,
            "the structured framing is a slot schema plus a prompt, not zero: {structured}"
        );

        let guided = CompactionConfig {
            custom_instructions: Some("g".repeat(3_000)),
            ..bare.clone()
        };
        assert!(
            measure(&guided) >= structured + 3_000,
            "custom_instructions must be counted; they are unbounded free text \
             and a flat reserve cannot cover them"
        );
    }

    /// Why: #2808.
    #[test]
    fn the_argument_floor_lets_several_small_arguments_share_the_overshoot() {
        let arg = |n: usize| {
            let body = "w".repeat(5_000);
            Message {
                role: "assistant".into(),
                content: Some("x".repeat(3_000)),
                tool_calls: Some(vec![crate::lmstudio::ToolCall {
                    id: format!("c{n}"),
                    kind: "function".into(),
                    function: crate::lmstudio::FunctionCall {
                        name: "write".into(),
                        arguments: format!(r#"{{"path":"f{n}","content":"{body}"}}"#),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            }
        };
        let mut middle = vec![arg(0), arg(1)];
        let cfg = CompactionConfig {
            compactor_context_window: Some(8_000),
            ..CompactionConfig::never_compact_with_model()
        };

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, 1_300).expect("window configured");

        assert!(
            fit.arguments_trimmed >= 2,
            "no single argument can absorb the overshoot, so BOTH must be \
             elided toward the floor rather than the first one underflowing \
             and breaking the loop: trimmed {}",
            fit.arguments_trimmed
        );
    }

    /// Why: #2808.
    #[test]
    fn an_argument_that_mentions_the_marker_is_still_elidable() {
        let sentinel = crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL;
        let body = format!("{}{sentinel}{}", "a".repeat(20_000), "b".repeat(20_000));
        let mut middle = vec![Message {
            role: "assistant".into(),
            content: None,
            tool_calls: Some(vec![crate::lmstudio::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::lmstudio::FunctionCall {
                    name: "write".into(),
                    arguments: body,
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        }];
        let cfg = CompactionConfig {
            compactor_context_window: Some(16_000),
            ..CompactionConfig::never_compact_with_model()
        };

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, 1_300).expect("window configured");

        assert!(
            fit.fits(),
            "an argument containing the marker in its CONTENT is not an \
             already-elided argument: {} chars against {}",
            fit.after_chars,
            fit.budget_chars
        );
    }

    /// Each result is elided once before the bound sees it: #2808.
    #[test]
    fn a_middle_already_elided_once_is_still_elided_to_fit() {
        let body = "q".repeat(6_000);
        let once = crate::tool_result_prune::trim_body_to(&body, 3_200)
            .expect("fixture guard: the first elision must mark the bodies, else this pins nothing");
        let mut messages = vec![Message::system("sys"), Message::user("go")];
        for n in 0..12 {
            messages.push(Message::assistant("calling read"));
            messages.push(Message::tool_result(format!("c{n}"), "read", &once));
        }
        for n in 0..4 {
            messages.push(Message::user(format!("tail {n}")));
        }

        let n = messages.len();
        let mut middle: Vec<Message> = messages[2..n - 4].to_vec();
        assert!(
            middle.iter().any(|m| m
                .content
                .as_deref()
                .is_some_and(|b| b.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL))),
            "fixture guard: the middle must carry sentinel-bearing bodies"
        );
        let cfg = CompactionConfig {
            compactor_context_window: Some(16_000),
            ..CompactionConfig::never_compact_with_model()
        };
        let framing = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_user_message("").len();

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, framing).expect("window configured");

        assert!(
            fit.fits(),
            "an already-elided middle must still be reducible to the \
             compactor's budget: {} chars against {}, {} elided",
            fit.after_chars,
            fit.budget_chars,
            fit.results_trimmed
        );
    }

    /// Why: #2808.
    #[test]
    #[serial_test::serial]
    fn the_structured_path_refuses_an_excerpt_it_cannot_shrink() {
        let server = GuardedMockServer::start();
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let huge = "y".repeat(20_000);
        let mut messages = vec![Message::system("sys"), Message::user("go")];
        for _ in 0..3 {
            messages.push(Message::assistant(&huge));
        }
        for n in 0..4 {
            messages.push(Message::user(format!("tail {n}")));
        }
        let cfg = CompactionConfig {
            compactor_context_window: Some(8_000),
            strategy: CompactionStrategy::StructuredSlot,
            ..CompactionConfig::never_compact_with_model()
        };

        let err = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new())
            .expect_err("an excerpt that cannot fit must not be posted");
        assert!(err.to_string().contains("8000"), "must name the window: {err}");
    }

    /// Why: #2808.
    #[test]
    fn a_middle_whose_weight_is_tool_call_arguments_is_elided_too() {
        let huge = "z".repeat(40_000);
        let args = format!(r#"{{"path":"a.rs","content":"{huge}"}}"#);
        let mut middle = vec![
            Message {
                role: "assistant".into(),
                content: None,
                tool_calls: Some(vec![crate::lmstudio::ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: crate::lmstudio::FunctionCall {
                        name: "write".into(),
                        arguments: args.clone(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
            Message::tool_result("c1", "write", "ok"),
        ];
        let before = render_messages_as_excerpt(&middle).len();
        let cfg = CompactionConfig {
            compactor_context_window: Some(16_000),
            ..CompactionConfig::never_compact_with_model()
        };

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, 1_300)
            .expect("a window is configured");

        assert_eq!(fit.before_chars, before);
        assert!(
            fit.fits(),
            "a middle carrying a 40 KB tool-call ARGUMENT must still be brought inside \
             the compactor's budget: {} chars against a {}-char budget",
            fit.after_chars,
            fit.budget_chars
        );
        assert!(
            fit.arguments_trimmed > 0,
            "and it must be reported as an ARGUMENT elision — counting it as a \
             tool result is what the operator-facing message did, and a tool-call \
             argument is not a tool result"
        );
        assert_eq!(
            fit.results_trimmed, 0,
            "this middle has no oversized tool RESULT, so that count stays zero"
        );
    }

    /// Why: #2808.
    #[test]
    fn the_excerpt_budget_shrinks_by_the_framing_it_is_actually_wrapped_in() {
        let bare = excerpt_budget_chars(16_000, 0);
        let with_prompt = excerpt_budget_chars(16_000, 1_321);
        let with_guidance = excerpt_budget_chars(16_000, 1_321 + 3_000);

        assert_eq!(
            bare - with_prompt,
            1_321,
            "the budget must fall by exactly the framing it was given"
        );
        assert_eq!(
            with_prompt - with_guidance,
            3_000,
            "including the operator's unbounded custom instructions"
        );

        assert_eq!(
            excerpt_budget_chars(4_096, 0),
            0,
            "a compactor at or below its own max_tokens has no excerpt budget"
        );
    }

    /// Why: #2808.
    #[test]
    #[serial_test::serial]
    fn the_structured_path_elides_its_excerpt_before_it_is_sent() {
        STRUCTURED_WIRE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
        STRUCTURED_WIRE.get().unwrap().lock().unwrap().clear();
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions").matches(capture_structured_wire);
            then.status(200).json_body(chat_response_with_json_content(
                r#"{"objective":"o","current_truth":{"active_files":"f"},"compaction_metadata":{"schema_version":"0.1","generation":1,"source_message_count":4}}"#,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        let mut messages = messages_with_a_heavy_tool_middle(20_000);
        let cfg = CompactionConfig {
            compactor_context_window: Some(8_000),
            strategy: CompactionStrategy::StructuredSlot,
            ..CompactionConfig::never_compact_with_model()
        };

        let _ = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new());

        let bodies = STRUCTURED_WIRE.get().unwrap().lock().unwrap().clone();
        assert!(!bodies.is_empty(), "the structured compactor was never called");
        let body = &bodies[0];
        assert!(
            body.len() < 40_000,
            "the un-elided 40,000-character middle reached the structured wire: {} bytes",
            body.len()
        );
        assert!(
            body.contains(crate::tool_result_prune::TOOL_RESULT_TRIM_MARKER_SENTINEL),
            "the structured path must post the SHRUNK middle, not the original"
        );
    }

    static STRUCTURED_WIRE: std::sync::OnceLock<std::sync::Mutex<Vec<String>>> =
        std::sync::OnceLock::new();

    fn capture_structured_wire(req: &httpmock::prelude::HttpMockRequest) -> bool {
        if let Some(cell) = STRUCTURED_WIRE.get() {
            if let Some(b) = req.body.as_ref() {
                cell.lock().unwrap().push(String::from_utf8_lossy(b).to_string());
            }
        }
        true
    }

    /// Why: #2808.
    #[test]
    fn with_no_compactor_window_the_excerpt_is_left_alone() {
        let mut middle = messages_with_a_heavy_tool_middle(20_000);
        let before = render_messages_as_excerpt(&middle).len();
        let cfg = CompactionConfig::never_compact_with_model();
        assert!(cfg.compactor_context_window.is_none(), "fixture guard");

        let fit = fit_excerpt_to_compactor(&mut middle, &cfg, 0);

        assert!(fit.is_none(), "no window resolved ⇒ no bound applied");
        assert_eq!(
            render_messages_as_excerpt(&middle).len(),
            before,
            "and nothing may be elided"
        );
    }

    fn dummy_messages_long_enough_to_compact() -> Vec<Message> {
        // Long middle content so the narrative min-reduction guard is satisfiable: #1389.
        let filler = "detailed step output ".repeat(30); // ~630 chars each
        vec![
            Message::system("you are an agent"),
            Message::user("initial task framing"),
            Message::user(format!("turn 1 stuff — {filler}")),
            Message::user(format!("turn 2 stuff — {filler}")),
            Message::user(format!("turn 3 stuff — {filler}")),
            Message::user(format!("turn 4 stuff — {filler}")),
            Message::user("turn 5 stuff"),
            Message::user("turn 6 stuff"),
            Message::user("turn 7 stuff"),
            Message::user("turn 8 stuff"),
        ]
    }

    /// Why: #2793.
    #[test]
    #[serial_test::serial]
    fn structured_compact_refuses_a_replacement_that_does_not_shrink_the_middle() {
        let server = GuardedMockServer::start();
        let bloat = "verbose restatement of everything that happened ".repeat(200);
        let body = format!(
            r#"{{"objective":"{bloat}","current_truth":{{"active_files":"{bloat}"}},"compaction_metadata":{{"schema_version":"0.1","generation":9,"source_message_count":4}}}}"#
        );
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let before = messages.clone();
        let cfg = CompactionConfig::never_compact_with_model();

        let result = structured_compact(&client, &mut messages, 9, &cfg, None, &mut Vec::new());

        let err = result.expect_err(
            "a replacement larger than the middle it replaces must be refused, never installed",
        );
        let msg = err.to_string();
        assert!(
            msg.contains("would not shrink the thread"),
            "the refusal must name what it refused, got: {msg}"
        );

        assert_eq!(
            messages.len(),
            before.len(),
            "a refused compaction must leave the conversation intact"
        );
        assert_eq!(
            messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            before.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            "a refused compaction must not alter any message content"
        );
    }

    fn messages_with_middle_cost(per_msg: usize) -> Vec<Message> {
        let filler = "m".repeat(per_msg);
        vec![
            Message::system("you are an agent"),
            Message::user("initial task framing"),
            Message::user(&filler),
            Message::user(&filler),
            Message::user(&filler),
            Message::user(&filler),
            Message::user("turn 5 stuff"),
            Message::user("turn 6 stuff"),
            Message::user("turn 7 stuff"),
            Message::user("turn 8 stuff"),
        ]
    }

    /// The replacement sits between the true cost and the inflated render: #2793.
    #[test]
    #[serial_test::serial]
    fn a_tool_bearing_middle_refuses_on_cost_where_the_render_rule_would_have_installed() {
        let call = |id: &str| crate::lmstudio::ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: crate::lmstudio::FunctionCall {
                name: "read".into(),
                arguments: "{\"path\":\"/workspace/x.txt\"}".into(),
            },
            extra_content: None,
        };
        let assistant_with_call = |id: &str| Message {
            role: "assistant".into(),
            content: Some("short".into()),
            tool_calls: Some(vec![call(id)]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let mut messages = vec![Message::system("sys"), Message::user("seed")];
        for i in 0..8 {
            let id = format!("c{i}");
            messages.push(assistant_with_call(&id));
            messages.push(Message::tool_result(id, "read", "result one"));
        }
        messages.push(Message::assistant("tail 1"));
        for i in 2..=4 {
            messages.push(Message::user(format!("tail {i}")));
        }
        let n = messages.len();
        let middle = &messages[2..n - 4];
        let cost = occupancy_cost_of(middle);
        let rendered = render_messages_as_excerpt(middle).len();

        // Measured for this fixture: cost 368, rendered 904.
        assert!(
            rendered > cost * 2,
            "the render must substantially overstate a tool-bearing middle for \
             this test to separate the rules: rendered={rendered} cost={cost}"
        );

        let server = GuardedMockServer::start();
        let body = format!(
            r#"{{"objective":"{}","current_truth":{{"active_files":"x.ts"}},"compaction_metadata":{{"schema_version":"0.1","generation":13,"source_message_count":2}}}}"#,
            "summarized ".repeat(40)
        );
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut msgs = messages.clone();
        let cfg = CompactionConfig::never_compact_with_model();

        let err = structured_compact(&client, &mut msgs, 13, &cfg, None, &mut Vec::new()).expect_err(
            "a replacement costing more than the middle must be REFUSED — the \
             round-2 rule compared against the inflated render and would have \
             installed this, growing the thread",
        );
        let reported: usize = err
            .to_string()
            .split("-> a ")
            .nth(1)
            .and_then(|t| t.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("size is reported");
        assert!(
            reported >= cost && reported < rendered,
            "the fixture must land between the rulers, else it cannot tell them \
             apart: cost={cost} reported={reported} rendered={rendered}"
        );
        assert_eq!(msgs.len(), messages.len(), "refusal must not mutate the thread");
    }

    /// Pins the "must stay identical" invariant in both directions: #2793.
    #[test]
    fn occupancy_cost_matches_the_runtime_ruler_field_for_field() {
        let msgs = vec![
            Message::system("sys prompt"),
            Message::user("plain user"),
            Message {
                role: "assistant".into(),
                content: Some("assistant text".into()),
                tool_calls: Some(vec![crate::lmstudio::ToolCall {
                    id: "call_1".into(),
                    kind: "function".into(),
                    function: crate::lmstudio::FunctionCall {
                        name: "read".into(),
                        arguments: "{\"path\":\"/workspace/x.txt\"}".into(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                name: None,
                // Counted by neither ruler; a drift that starts counting it is the realistic one.
                reasoning_content: Some("a long private reasoning trace".into()),
            },
            Message::tool_result("call_1", "read", "the file contents"),
            Message {
                role: "assistant".into(),
                content: None,
                tool_calls: None,
                tool_call_id: None,
                name: None,
                reasoning_content: None,
            },
        ];

        let (sys, prompt) = crate::loop_runner::measure_request_context(&msgs);
        assert_eq!(
            occupancy_cost_of(&msgs),
            sys + prompt,
            "the compaction guard must measure exactly what the runtime measures; \
             a divergence here means the guard is again judging against a ruler \
             nothing else uses"
        );
    }

    /// Red-prove by restoring `insufficient_reduction(middle_rendered.len(),
    /// markdown.len())`, not by deleting the guard: #2793.
    #[test]
    #[serial_test::serial]
    fn structured_compact_installs_a_shrink_in_the_band_the_old_ratio_bar_would_have_refused() {
        let server = GuardedMockServer::start();
        let body_text = "concise but not tiny restatement ".repeat(65);
        let body = format!(
            r#"{{"objective":"{body_text}","current_truth":{{"active_files":"a.ts"}},"compaction_metadata":{{"schema_version":"0.1","generation":11,"source_message_count":4}}}}"#
        );
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = messages_with_middle_cost(470);
        let n = messages.len();
        let middle_cost = occupancy_cost_of(&messages[2..n - 4]);
        let middle_rendered = render_messages_as_excerpt(&messages[2..n - 4]).len();
        let original_len = messages.len();
        let cfg = CompactionConfig::never_compact_with_model();
        let budget = BudgetSnapshot {
            turns_used: 7,
            max_turns: Some(40),
            cumulative_completion_tokens_used: 1_000,
            max_cumulative_completion_tokens: Some(50_000),
            max_tokens_per_call: 1_000,
        };

        let (_out, summary_chars) =
            structured_compact(&client, &mut messages, 11, &cfg, Some(budget), &mut Vec::new()).expect(
                "a replacement that costs less than the middle it replaces must be \
                 INSTALLED — the old ratio bar refused this exact case",
            );

        assert!(messages.len() < original_len, "the middle must have been replaced");

        assert!(
            summary_chars < middle_cost,
            "must shrink on the COST ruler: {summary_chars} vs {middle_cost}"
        );
        assert!(
            summary_chars as f32 > middle_rendered as f32 * (1.0 - MIN_REDUCTION_RATIO),
            "the fixture must land where the OLD ratio bar would have REFUSED \
             ({summary_chars} must exceed 80% of rendered {middle_rendered}), \
             otherwise both rules agree and this test cannot tell them apart"
        );
    }

    /// The production render, with a budget block: #2793.
    #[test]
    #[serial_test::serial]
    fn structured_compact_guard_holds_on_the_production_render_with_a_budget_block() {
        let server = GuardedMockServer::start();
        let bloat = "verbose restatement of everything that happened ".repeat(200);
        let body = format!(
            r#"{{"objective":"{bloat}","current_truth":{{"active_files":"{bloat}"}},"compaction_metadata":{{"schema_version":"0.1","generation":12,"source_message_count":4}}}}"#
        );
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let before = messages.clone();
        let cfg = CompactionConfig::never_compact_with_model();
        let budget = BudgetSnapshot {
            turns_used: 7,
            max_turns: Some(40),
            cumulative_completion_tokens_used: 1_000,
            max_cumulative_completion_tokens: Some(50_000),
            max_tokens_per_call: 1_000,
        };

        let err = structured_compact(&client, &mut messages, 12, &cfg, Some(budget), &mut Vec::new())
            .expect_err("a growing replacement must be refused on the production render too");
        let msg = err.to_string();
        assert!(msg.contains("would not shrink the thread"));
        assert_eq!(
            messages.len(),
            before.len(),
            "a refused compaction must leave the conversation intact"
        );

        // Pins the premise: the budget block rendered: #2793.
        let reported: usize = msg
            .split("-> a ")
            .nth(1)
            .and_then(|t| t.split(' ').next())
            .and_then(|n| n.parse().ok())
            .expect("the refusal message reports the replacement size");
        assert!(
            reported > 4_000,
            "the replacement must be the BUDGET-BEARING production render; a \
             no-budget render would be far smaller: got {reported}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn structured_compact_happy_path_splices_synthetic_system_message() {
        let server = GuardedMockServer::start();
        // Ties this path to `build_compactor_user_message`'s wording: #381.
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains(
                    "Summarize the following conversation excerpt into the structured-slot schema",
                );
            then.status(200).json_body(chat_response_with_json_content(
                r#"{"objective":"audit refresh-token","current_truth":{"active_files":"x.ts"},"compaction_metadata":{"schema_version":"0.1","generation":7,"source_message_count":4}}"#,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let original_len = messages.len();
        let cfg = CompactionConfig::never_compact_with_model();

        let (out, summary_chars) = structured_compact(&client, &mut messages, 7, &cfg, None, &mut Vec::new())
            .expect("happy path returns parsed output");

        mock.assert_hits(1);

        assert_eq!(out.objective, "audit refresh-token");
        assert_eq!(out.compaction_metadata.generation, 7);

        assert_eq!(messages.len(), original_len - (10 - 7));
        assert_eq!(messages[PRESERVE_HEAD].role, "system");
        let content = messages[PRESERVE_HEAD]
            .content
            .as_ref()
            .expect("content set");
        assert!(content.contains("Working memory state"));
        assert!(content.contains("audit refresh-token"));
        assert_eq!(summary_chars, content.len());
    }

    /// Why: #1158.
    #[test]
    #[serial_test::serial]
    fn compact_tail_boundary_orphans_tool_result() {
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(
                "Read the target file and confirmed the parser entry point. The middle \
                 turns opened the file, inspected the tokenizer, and located the boundary \
                 bug. Next step is to patch the slice to clamp to a char boundary and add \
                 a regression test for the multibyte case before running the suite.",
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let middle_filler = "inspected the tokenizer boundary handling ".repeat(15);

        // Index 4 is the result for index 3's call and would be orphaned unsnapped.
        let assistant_with_call = Message {
            role: "assistant".into(),
            content: Some("calling read".into()),
            tool_calls: Some(vec![crate::lmstudio::ToolCall {
                id: "call_A".into(),
                kind: "function".into(),
                function: crate::lmstudio::FunctionCall {
                    name: "read".into(),
                    arguments: "{}".into(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let tool_result = Message {
            role: "tool".into(),
            content: Some(format!("file contents: {middle_filler}")),
            tool_calls: None,
            tool_call_id: Some("call_A".into()),
            name: None,
            reasoning_content: None,
        };
        let mut messages = vec![
            Message::system("sys"),                          // 0 head
            Message::user("task"),                           // 1 head
            Message::user(format!("middle step {middle_filler}")), // 2 middle
            assistant_with_call,             // 3 middle — parent
            tool_result,                     // 4 raw tail[0] — must not orphan
            Message::assistant("more work"), // 5 tail
            Message::user("next"),           // 6 tail
            Message::assistant("done"),      // 7 tail
        ];

        compact(&client, &mut messages, 1, &CompactionConfig::never_compact_with_model(), &mut Vec::new())
            .expect("compaction succeeds");

        let orphans: Vec<usize> = messages
            .iter()
            .enumerate()
            .filter(|(i, m)| {
                m.role == "tool" && {
                    let tcid = m.tool_call_id.as_deref();
                    let parent_ok = *i > 0
                        && messages[i - 1].role == "assistant"
                        && messages[i - 1]
                            .tool_calls
                            .as_ref()
                            .is_some_and(|calls| calls.iter().any(|c| Some(c.id.as_str()) == tcid));
                    !parent_ok
                }
            })
            .map(|(i, _)| i)
            .collect();

        assert!(
            orphans.is_empty(),
            "compaction left orphaned tool-result message(s) at {:?}; roles = {:?}",
            orphans,
            messages.iter().map(|m| m.role.as_str()).collect::<Vec<_>>()
        );
    }

    fn tool_turn(turn: usize, calls: usize, body: &str) -> Vec<Message> {
        let ids: Vec<String> = (0..calls).map(|c| format!("t{turn}c{c}")).collect();
        let mut assistant = Message::assistant("");
        assistant.content = None;
        assistant.tool_calls = Some(
            ids.iter()
                .map(|id| crate::lmstudio::ToolCall {
                    id: id.clone(),
                    kind: "function".into(),
                    function: crate::lmstudio::FunctionCall { name: "read".into(), arguments: "{}".into() },
                    extra_content: None,
                })
                .collect(),
        );
        let mut turn = vec![assistant];
        turn.extend(ids.iter().map(|id| Message::tool_result(id.clone(), "read", format!("{id} {body}"))));
        turn
    }

    fn tool_thread(calls_per_turn: &[usize]) -> Vec<Message> {
        let body = "a line the tool returned ".repeat(40);
        let mut messages = vec![Message::system("sys"), Message::user("task")];
        for (turn, calls) in calls_per_turn.iter().enumerate() {
            messages.extend(tool_turn(turn, *calls, &body));
        }
        messages
    }

    fn compact_once(strategy: CompactionStrategy, server: &GuardedMockServer, messages: &mut Vec<Message>) -> Result<()> {
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let cfg = CompactionConfig::never_compact_with_model();
        match strategy {
            CompactionStrategy::Narrative => compact(&client, messages, 1, &cfg, &mut Vec::new()).map(|_| ()),
            CompactionStrategy::StructuredSlot => {
                structured_compact(&client, messages, 1, &cfg, None, &mut Vec::new()).map(|_| ())
            }
        }
    }

    fn compactor_text(strategy: CompactionStrategy) -> String {
        match strategy {
            CompactionStrategy::Narrative => "The earlier turns read the target file and found the boundary bug. ".repeat(4),
            CompactionStrategy::StructuredSlot => r#"{"objective":"fix the parser","current_truth":{},"compaction_metadata":{"schema_version":"0.1","generation":1,"source_message_count":4}}"#.to_string(),
        }
    }

    const BOTH_STRATEGIES: [CompactionStrategy; 2] =
        [CompactionStrategy::Narrative, CompactionStrategy::StructuredSlot];

    fn as_json(messages: &[Message]) -> Vec<serde_json::Value> {
        messages.iter().map(|m| serde_json::to_value(m).unwrap()).collect()
    }

    #[test]
    #[serial_test::serial]
    fn a_compaction_keeps_the_whole_turn_the_model_has_not_answered() {
        for strategy in BOTH_STRATEGIES {
            for calls in 1..=6 {
                let server = GuardedMockServer::start();
                let mock = server.mock(|when, then| {
                    when.method(POST).path("/v1/chat/completions");
                    then.status(200).json_body(chat_response_with_json_content(&compactor_text(strategy)));
                });
                let mut messages = tool_thread(&[4, 2, calls]);
                let unanswered = as_json(&messages[messages.len() - 1 - calls..]);
                compact_once(strategy, &server, &mut messages)
                    .unwrap_or_else(|e| panic!("{strategy:?}, {calls} calls: {e}"));
                assert_eq!(mock.hits(), 1, "{strategy:?}, {calls} calls");
                assert_eq!(
                    as_json(&messages[messages.len().saturating_sub(1 + calls)..]),
                    unanswered,
                    "{strategy:?}: a last turn of {calls} calls must survive whole"
                );
                assert!(
                    !messages.iter().any(|m| m.tool_call_id.as_deref() == Some("t0c0")),
                    "{strategy:?}, {calls} calls: the answered first turn is what goes"
                );
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_thread_with_nothing_before_the_unanswered_turn_never_reaches_the_compactor() {
        for strategy in BOTH_STRATEGIES {
            for calls in [4, 6] {
                let server = GuardedMockServer::start();
                let _never = server.mock_expect_zero("there is nothing to summarize", |when, then| {
                    when.method(POST).path("/v1/chat/completions");
                    then.status(200).json_body(chat_response_with_json_content(&compactor_text(strategy)));
                });
                let mut messages = tool_thread(&[calls]);
                let before = as_json(&messages);
                let err = compact_once(strategy, &server, &mut messages).expect_err("nothing to compact").to_string();
                assert!(err.contains("nothing to compact"), "{strategy:?}, {calls} calls: {err}");
                assert_eq!(as_json(&messages), before, "{strategy:?}, {calls} calls: the thread is untouched");
            }
        }
    }

    #[test]
    fn the_compactable_middle_ends_where_the_unanswered_turn_starts() {
        for (calls_per_turn, middle) in [
            (vec![2], None),
            (vec![4], None),
            (vec![4, 1], Some(2..7)),
            (vec![4, 4], Some(2..7)),
            (vec![4, 6], Some(2..7)),
            (vec![1, 1, 1], Some(2..4)),
            (vec![1, 1, 3], Some(2..6)),
            (vec![1, 1, 4], Some(2..6)),
        ] {
            assert_eq!(compactable_middle(&tool_thread(&calls_per_turn)), middle, "{calls_per_turn:?}");
        }
        for len in 0..4 {
            assert_eq!(compactable_middle(&tool_thread(&[4])[..len]), None, "{len} messages");
        }
        let no_task = [vec![Message::system("sys")], tool_turn(0, 6, "body")].concat();
        assert_eq!(compactable_middle(&no_task), None, "the turn starts inside the head");
        let mut answer_in_head = no_task.clone();
        answer_in_head[1].tool_calls = None;
        assert_eq!(compactable_middle(&answer_in_head), None, "the turn starts before the middle could");
    }

    #[test]
    fn a_middle_no_accepted_summary_could_shrink_is_not_compactable() {
        let cfg = CompactionConfig { threshold_tokens: 1, ..CompactionConfig::never_compact_with_model() };
        for (middle_bytes, due) in [(0, false), (MIN_SUMMARY_CHARS, false), (MIN_SUMMARY_CHARS * 2, true)] {
            let mut messages = tool_thread(&[4]);
            messages.insert(2, Message::user("m".repeat(middle_bytes)));
            assert!(needs_compaction(1, messages.len(), &cfg), "{middle_bytes}: over the trigger");
            assert_eq!(compaction_is_due(1, &messages, &cfg), due, "{middle_bytes}");
            assert!(!compaction_is_due(0, &messages, &cfg), "{middle_bytes}: under the trigger");
        }
    }

    /// Why: #885.
    #[test]
    #[serial_test::serial]
    fn compact_returns_inserted_summary_char_count() {
        let server = GuardedMockServer::start();
        let summary = "Decided to refactor the auth module into a dedicated crate. \
                       Ran cargo test and cargo clippy, both passed clean. Next: wire \
                       the new crate into the workspace manifest, update the two call \
                       sites in main, and re-run the full suite before opening the PR.";
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content(summary));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();

        let summary_chars = compact(&client, &mut messages, 3, &cfg, &mut Vec::new())
            .expect("narrative compaction returns the summary char count");
        mock.assert_hits(1);

        let inserted = messages[PRESERVE_HEAD]
            .content
            .as_ref()
            .expect("inserted summary has content");
        assert_eq!(summary_chars, inserted.len());
        assert!(inserted.starts_with("[compacted:3] "));
        assert!(summary_chars > summary.len());
    }

    #[test]
    #[serial_test::serial]
    fn structured_compact_retries_once_on_parse_fail() {
        let server = GuardedMockServer::start();
        // One mock that always fails, so the test proves the retry ran.
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(
                "{ totally not valid JSON for the schema }",
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();

        let result = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new());
        assert!(result.is_err(), "both attempts return malformed → bail");
        assert_eq!(mock.hits(), 2, "expected 1 initial + 1 retry attempt");
    }

    #[test]
    #[serial_test::serial]
    fn structured_compact_bails_when_both_attempts_malformed() {
        let server = GuardedMockServer::start();
        let _mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content("not even close to JSON"));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let original_len = messages.len();
        let cfg = CompactionConfig::never_compact_with_model();

        let result = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new());
        assert!(result.is_err());
        assert_eq!(
            messages.len(),
            original_len,
            "messages NOT mutated when both attempts fail (rollback on error)"
        );
    }


    fn test_caps() -> std::collections::BTreeMap<String, u32> {
        let mut m = std::collections::BTreeMap::new();
        m.insert("objective".to_string(), 10);
        m.insert("current_truth.active_files".to_string(), 15);
        m.insert("completed_decisions".to_string(), 20);
        m
    }

    fn output_for_cap_tests(
        objective: &str,
        active_files: Option<&str>,
        decisions: Option<&str>,
    ) -> StructuredCompactionOutput {
        StructuredCompactionOutput {
            objective: objective.to_string(),
            current_truth: CurrentTruth {
                active_files: active_files.map(str::to_string),
                test_outcomes: None,
                external_state: None,
            },
            compaction_metadata: CompactionMetadata {
                schema_version: "0.1".into(),
                generation: 1,
                source_message_count: 5,
                truncation_patched: None,
                lexically_repaired: None,
                turns_used: None,
                max_turns: None,
                cumulative_completion_tokens_used: None,
                max_cumulative_completion_tokens: None,
                max_tokens_per_call: None,
            },
            completed_decisions: decisions.map(str::to_string),
            errors_to_preserve: None,
            next_concrete_actions: None,
            verify_criteria: None,
            phase_id: None,
        }
    }

    #[test]
    fn apply_caps_truncates_objective_when_over() {
        let mut out = output_for_cap_tests(
            "This is a very long objective that exceeds the cap of ten characters",
            None,
            None,
        );
        apply_slot_caps(&mut out, &test_caps());
        assert_eq!(out.objective.len(), 10);
        assert_eq!(out.objective, "This is a ");
    }

    #[test]
    fn apply_caps_truncates_multibyte_objective_at_char_boundary_without_panic() {
        // Why: #873.
        let mut out = output_for_cap_tests("🎉🎉🎉 done", None, None);
        apply_slot_caps(&mut out, &test_caps());
        assert!(out.objective.len() <= 10, "must respect the byte cap");
        assert_eq!(out.objective, "🎉🎉", "cut at the largest char boundary <= 10");
    }

    #[test]
    fn apply_caps_leaves_under_cap_strings_alone() {
        let mut out = output_for_cap_tests("short", None, None);
        apply_slot_caps(&mut out, &test_caps());
        assert_eq!(
            out.objective, "short",
            "under-cap content must not be modified"
        );
    }

    #[test]
    fn apply_caps_handles_nested_current_truth_active_files() {
        let mut out = output_for_cap_tests(
            "ok",
            Some("a long active-files description exceeding fifteen chars"),
            None,
        );
        apply_slot_caps(&mut out, &test_caps());
        assert_eq!(
            out.current_truth.active_files.as_ref().unwrap().len(),
            15,
            "dot-notation slot cap (current_truth.active_files) applied to nested field"
        );
    }

    #[test]
    fn apply_caps_skips_unset_optional_fields() {
        let mut out = output_for_cap_tests("ok", None, None);
        apply_slot_caps(&mut out, &test_caps());
        assert!(out.completed_decisions.is_none(), "None stays None");
    }

    #[test]
    fn apply_caps_with_missing_cap_for_slot_leaves_field_untouched() {
        let mut caps = std::collections::BTreeMap::new();
        caps.insert("current_truth.active_files".to_string(), 5);
        let mut out = output_for_cap_tests(
            "long-objective-no-cap-defined",
            Some("a long active-files line"),
            None,
        );
        apply_slot_caps(&mut out, &caps);
        assert_eq!(
            out.objective, "long-objective-no-cap-defined",
            "no cap → no truncate"
        );
        assert_eq!(out.current_truth.active_files.as_ref().unwrap().len(), 5);
    }


    #[test]
    fn render_markdown_includes_compacted_header_with_message_count() {
        let out = output_for_cap_tests("test obj", None, None);
        let md = render_structured_output_as_markdown(&out, 12);
        assert!(
            md.contains("Working memory state (compacted from 12 earlier turns)"),
            "header must include the message count; got: {md}"
        );
    }

    #[test]
    fn render_markdown_emits_objective_section() {
        let out = output_for_cap_tests("fix the bug in foo.py", None, None);
        let md = render_structured_output_as_markdown(&out, 5);
        assert!(
            md.contains("**Objective:**"),
            "objective section header missing"
        );
        assert!(
            md.contains("fix the bug in foo.py"),
            "objective body missing"
        );
    }

    #[test]
    fn render_markdown_emits_current_truth_subsections_when_set() {
        let out = StructuredCompactionOutput {
            objective: "obj".into(),
            current_truth: CurrentTruth {
                active_files: Some("file.py:32".into()),
                test_outcomes: Some("3 of 5 failed".into()),
                external_state: None,
            },
            compaction_metadata: CompactionMetadata {
                schema_version: "0.1".into(),
                generation: 1,
                source_message_count: 5,
                truncation_patched: None,
                lexically_repaired: None,
                turns_used: None,
                max_turns: None,
                cumulative_completion_tokens_used: None,
                max_cumulative_completion_tokens: None,
                max_tokens_per_call: None,
            },
            completed_decisions: None,
            errors_to_preserve: None,
            next_concrete_actions: None,
            verify_criteria: None,
            phase_id: None,
        };
        let md = render_structured_output_as_markdown(&out, 5);
        assert!(
            md.contains("Current truth — active files"),
            "active_files subsection missing"
        );
        assert!(md.contains("file.py:32"), "active_files content missing");
        assert!(md.contains("Current truth — test outcomes"));
        assert!(md.contains("3 of 5 failed"));
        assert!(
            !md.contains("Current truth — external state"),
            "unset subsection must be omitted (no empty-section noise)"
        );
    }

    #[test]
    fn render_markdown_skips_unset_optional_top_level_sections() {
        let out = output_for_cap_tests("obj only", None, None);
        let md = render_structured_output_as_markdown(&out, 1);
        assert!(
            !md.contains("Completed decisions"),
            "unset section must be omitted"
        );
        assert!(!md.contains("Errors to preserve"));
        assert!(!md.contains("Next concrete actions"));
        assert!(!md.contains("Verify criteria"));
    }

    #[test]
    fn render_markdown_emits_all_optional_sections_when_set() {
        let out = StructuredCompactionOutput {
            objective: "obj".into(),
            current_truth: CurrentTruth::default(),
            compaction_metadata: CompactionMetadata {
                schema_version: "0.1".into(),
                generation: 1,
                source_message_count: 5,
                truncation_patched: None,
                lexically_repaired: None,
                turns_used: None,
                max_turns: None,
                cumulative_completion_tokens_used: None,
                max_cumulative_completion_tokens: None,
                max_tokens_per_call: None,
            },
            completed_decisions: Some("decided X".into()),
            errors_to_preserve: Some("don't retry Y".into()),
            next_concrete_actions: Some("do Z".into()),
            verify_criteria: Some("npm test exits 0".into()),
            phase_id: Some("phase-1".into()),
        };
        let md = render_structured_output_as_markdown(&out, 5);
        assert!(md.contains("**Completed decisions:**"));
        assert!(md.contains("decided X"));
        assert!(md.contains("**Errors to preserve:**"));
        assert!(md.contains("don't retry Y"));
        assert!(md.contains("**Next concrete actions:**"));
        assert!(md.contains("**Verify criteria:**"));
        assert!(md.contains("npm test exits 0"));
    }


    #[test]
    fn structured_output_parses_minimal_with_only_required_slots() {
        let json = r#"{
            "objective": "Fix the bug in bug.py",
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 5
            }
        }"#;
        let out: StructuredCompactionOutput = serde_json::from_str(json).unwrap();
        assert_eq!(out.objective, "Fix the bug in bug.py");
        assert_eq!(out.compaction_metadata.schema_version, "0.1");
        assert_eq!(out.compaction_metadata.generation, 1);
        assert_eq!(out.compaction_metadata.source_message_count, 5);
        assert!(out.completed_decisions.is_none());
        assert!(out.current_truth.active_files.is_none());
    }

    #[test]
    fn structured_output_parses_full_shape() {
        let json = r#"{
            "objective": "Audit refresh-token rotation tests",
            "current_truth": {
                "active_files": "tokenRotation.test.js — 5 failures",
                "test_outcomes": "npm test → 5 failed, 86 passed",
                "external_state": "config mock state shared across tests"
            },
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 2,
                "source_message_count": 30
            },
            "completed_decisions": "Decided to fix mock isolation",
            "errors_to_preserve": "mockImplementation persists across tests",
            "next_concrete_actions": "Switch to mockImplementationOnce",
            "verify_criteria": "npm test exits 0",
            "phase_id": "phase-42"
        }"#;
        let out: StructuredCompactionOutput = serde_json::from_str(json).unwrap();
        assert_eq!(out.objective, "Audit refresh-token rotation tests");
        assert_eq!(
            out.current_truth.active_files.as_deref(),
            Some("tokenRotation.test.js — 5 failures")
        );
        assert_eq!(
            out.completed_decisions.as_deref(),
            Some("Decided to fix mock isolation")
        );
        assert_eq!(out.phase_id.as_deref(), Some("phase-42"));
    }

    #[test]
    fn structured_output_errors_when_objective_missing() {
        let json = r#"{
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 5
            }
        }"#;
        let result: Result<StructuredCompactionOutput, _> = serde_json::from_str(json);
        assert!(result.is_err(), "missing required `objective` must error");
    }

    #[test]
    fn structured_output_errors_when_compaction_metadata_missing() {
        let json = r#"{
            "objective": "x",
            "current_truth": {}
        }"#;
        let result: Result<StructuredCompactionOutput, _> = serde_json::from_str(json);
        assert!(
            result.is_err(),
            "missing required `compaction_metadata` must error"
        );
    }

    #[test]
    fn structured_output_tolerates_unknown_extra_fields() {
        // Unknown slots are dropped, not refused: #354.
        let json = r#"{
            "objective": "x",
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.2",
                "generation": 1,
                "source_message_count": 5
            },
            "future_role_specific_slot": "some content from v0.2 compactor"
        }"#;
        let result: Result<StructuredCompactionOutput, _> = serde_json::from_str(json);
        assert!(
            result.is_ok(),
            "unknown extra fields tolerated for forward-compat"
        );
    }

    #[test]
    fn structured_output_round_trips_through_json() {
        let original = StructuredCompactionOutput {
            objective: "test objective".into(),
            current_truth: CurrentTruth {
                active_files: Some("file.py".into()),
                test_outcomes: None,
                external_state: None,
            },
            compaction_metadata: CompactionMetadata {
                schema_version: "0.1".into(),
                generation: 1,
                source_message_count: 10,
                truncation_patched: None,
                lexically_repaired: None,
                turns_used: None,
                max_turns: None,
                cumulative_completion_tokens_used: None,
                max_cumulative_completion_tokens: None,
                max_tokens_per_call: None,
            },
            completed_decisions: None,
            errors_to_preserve: None,
            next_concrete_actions: None,
            verify_criteria: None,
            phase_id: None,
        };
        let json = serde_json::to_string(&original).unwrap();
        let back: StructuredCompactionOutput = serde_json::from_str(&json).unwrap();
        assert_eq!(back.objective, original.objective);
        assert_eq!(
            back.current_truth.active_files,
            original.current_truth.active_files
        );
        assert_eq!(
            back.compaction_metadata.generation,
            original.compaction_metadata.generation
        );
    }


    /// Why: #2571.
    #[test]
    fn from_overrides_with_no_compactor_model_stays_unset() {
        let cfg = CompactionConfig::from_overrides(Some(30_000), None, None, None, None);
        assert_eq!(cfg.threshold_tokens, 30_000);
        assert_eq!(
            cfg.compactor_model, None,
            "no fallback to DEFAULT_COMPACTOR_MODEL — an absent binding must stay absent"
        );
        assert!(cfg.threshold_ratio.is_none());
        assert!(cfg.context_window.is_none());
    }


    #[test]
    fn compactor_disclosure_fires_when_unset_with_a_context_window() {
        let cfg = CompactionConfig::from_overrides(Some(30_000), None, None, Some(101_000), None);
        let msg = compactor_disclosure_message(&cfg)
            .expect("no compactor + a real context window must disclose");
        assert!(
            msg.contains("101000"),
            "disclosure must name the actual context window so an operator can act on it: {msg}"
        );
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "disclosure must say plainly that compaction is off: {msg}"
        );
    }

    #[test]
    fn compactor_disclosure_silent_when_a_compactor_is_bound() {
        let cfg = CompactionConfig::from_overrides(
            Some(30_000),
            Some("darkmux:qwen3-4b-instruct-2507".to_string()),
            None,
            Some(101_000),
            None,
        );
        assert_eq!(
            compactor_disclosure_message(&cfg),
            None,
            "a configured compactor must not trigger the unset-compactor disclosure"
        );
    }

    /// Threshold-only mode has a real trigger, so it discloses too: #2571.
    #[test]
    fn compactor_disclosure_fires_when_unset_with_only_a_threshold() {
        let cfg = CompactionConfig::from_overrides(Some(30_000), None, None, None, None);
        let msg = compactor_disclosure_message(&cfg)
            .expect("no compactor + an absolute threshold must disclose, even with no window");
        assert!(
            msg.contains("30000"),
            "disclosure must name the actual threshold so an operator can act on it: {msg}"
        );
        assert!(
            msg.to_ascii_lowercase().contains("compaction is off"),
            "disclosure must say plainly that compaction is off: {msg}"
        );
    }

    /// Why: #482.
    #[test]
    #[should_panic(expected = "no principled default")]
    fn from_overrides_panics_when_no_threshold_and_no_window() {
        let _ = CompactionConfig::from_overrides(
            None,
            Some("custom-compactor".to_string()),
            None,
            None,
            None,
        );
    }

    #[test]
    fn from_overrides_all_set() {
        let cfg = CompactionConfig::from_overrides(
            Some(45_000),
            Some("alt-compactor".to_string()),
            Some(0.35),
            Some(101_000),
            None,
        );
        assert_eq!(cfg.threshold_tokens, 45_000);
        assert_eq!(cfg.compactor_model.as_deref(), Some("alt-compactor"));
        assert_eq!(cfg.threshold_ratio, Some(0.35));
        assert_eq!(cfg.context_window, Some(101_000));
    }

    #[test]
    fn needs_compaction_requires_both_size_and_length() {
        // A compactor model is supplied, or the #2571 gate masks the boundary.
        let cfg = CompactionConfig::from_overrides(
            Some(60_000),
            Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            None,
            None,
            None,
        );
        assert!(!needs_compaction(1000, 100, &cfg));
        assert!(!needs_compaction(100_000, 5, &cfg));
        assert!(needs_compaction(100_000, 10, &cfg));
    }

    #[test]
    fn needs_compaction_boundary() {
        const TEST_THRESHOLD: u32 = 60_000;
        // A compactor model is supplied, or the #2571 gate masks the boundary.
        let cfg = CompactionConfig::from_overrides(
            Some(TEST_THRESHOLD),
            Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            None,
            None,
            None,
        );
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(TEST_THRESHOLD, min_len, &cfg));
        assert!(!needs_compaction(TEST_THRESHOLD - 1, min_len, &cfg));
        assert!(!needs_compaction(TEST_THRESHOLD, min_len - 1, &cfg));
    }

    #[test]
    fn needs_compaction_uses_per_cfg_threshold() {
        let cfg_low = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 5_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let cfg_high = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 100_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(10_000, min_len, &cfg_low));
        assert!(!needs_compaction(10_000, min_len, &cfg_high));
    }

    /// Why: #2571.
    #[test]
    fn needs_compaction_refuses_when_no_compactor_is_configured_even_past_every_threshold() {
        let cfg = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 1, // already crossed by any nonzero input
            compactor_model: None,
            threshold_ratio: Some(0.1), // and the formula trigger too
            context_window: Some(1_000),
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(
            !needs_compaction(1_000_000, min_len, &cfg),
            "no compactor configured must refuse compaction outright, not just skip the \
             absolute/formula math"
        );
    }

    /// Why: #2571.
    #[test]
    fn compact_and_structured_compact_refuse_with_no_compactor_configured() {
        let client = LmStudioClient::with_base_url("http://127.0.0.1:1/v1".to_string());
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact(); // compactor_model: None

        let err = compact(&client, &mut messages, 1, &cfg, &mut Vec::new())
            .expect_err("compact() must refuse rather than dial an unconfigured model");
        assert!(
            err.to_string().contains("no compactor configured"),
            "the error must name what's missing: {err}"
        );

        let err = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new())
            .expect_err("structured_compact() must refuse the same way");
        assert!(
            err.to_string().contains("no compactor configured"),
            "the error must name what's missing: {err}"
        );
    }


    #[test]
    fn formula_trigger_disabled_when_either_input_missing() {
        // An explicit threshold keeps the constructor from panicking on no window.
        let cfg = CompactionConfig::from_overrides(Some(60_000), None, Some(0.35), None, None);
        assert!(cfg.formula_trigger_tokens().is_none(), "missing window");

        let cfg = CompactionConfig::from_overrides(None, None, None, Some(101_000), None);
        assert!(cfg.formula_trigger_tokens().is_none(), "missing share");
    }

    #[test]
    fn formula_trigger_computes_correctly() {
        let cfg = CompactionConfig::from_overrides(None, None, Some(0.35), Some(101_000), None);
        assert_eq!(cfg.formula_trigger_tokens(), Some(35_350));
    }

    #[test]
    fn formula_trigger_fires_independently_of_absolute() {
        let cfg = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 60_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: Some(0.35),
            context_window: Some(100_000),
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(36_000, min_len, &cfg));
        assert!(!needs_compaction(34_000, min_len, &cfg));
    }


    /// Why: #482.
    #[test]
    fn threshold_defaults_to_ratio_of_context_when_only_window_supplied() {
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(32_000), None);
        assert_eq!(cfg.threshold_tokens, 16_000);
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(101_000), None);
        assert_eq!(cfg.threshold_tokens, 50_500);
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(262_144), None);
        assert_eq!(cfg.threshold_tokens, 131_072);
    }

    #[test]
    fn explicit_threshold_tokens_overrides_ratio_default() {
        let cfg = CompactionConfig::from_overrides(Some(45_000), None, None, Some(262_144), None);
        assert_eq!(cfg.threshold_tokens, 45_000);
    }

    #[test]
    fn explicit_ratio_resolves_absolute_to_match() {
        let cfg = CompactionConfig::from_overrides(None, None, Some(0.35), Some(100_000), None);
        assert_eq!(cfg.threshold_tokens, 35_000);
        assert_eq!(cfg.formula_trigger_tokens(), Some(35_000));
    }

    /// Why: #482.
    #[test]
    #[should_panic(expected = "no principled default")]
    fn no_window_no_overrides_panics() {
        let _ = CompactionConfig::from_overrides(None, None, None, None, None);
    }


    #[test]
    fn validate_rejects_when_both_inputs_missing() {
        let err = validate_compaction_cli_inputs(None, None, None).unwrap_err();
        assert!(
            err.contains("--context-window"),
            "msg names the flag: {err}"
        );
        assert!(
            err.contains("--compact-threshold-tokens"),
            "msg names the other flag: {err}"
        );
        assert!(err.contains("#482"), "msg references the issue: {err}");
    }

    #[test]
    fn validate_rejects_ratio_without_window() {
        let err = validate_compaction_cli_inputs(None, Some(0.35), None).unwrap_err();
        assert!(
            err.contains("--compact-threshold-ratio"),
            "msg names the offending flag: {err}"
        );
        assert!(
            err.contains("--context-window"),
            "msg names the missing flag: {err}"
        );
        assert!(
            err.contains("formula trigger"),
            "msg explains the contract: {err}"
        );
        assert!(err.contains("#482"), "msg references the issue: {err}");
    }

    #[test]
    fn validate_accepts_when_only_context_window_supplied() {
        assert!(validate_compaction_cli_inputs(None, None, Some(101_000)).is_ok());
    }

    #[test]
    fn validate_accepts_when_only_threshold_tokens_supplied() {
        assert!(validate_compaction_cli_inputs(Some(60_000), None, None).is_ok());
    }

    #[test]
    fn validate_accepts_when_both_inputs_supplied() {
        assert!(validate_compaction_cli_inputs(Some(60_000), None, Some(101_000)).is_ok());
    }

    #[test]
    fn validate_accepts_ratio_with_window() {
        assert!(validate_compaction_cli_inputs(None, Some(0.35), Some(101_000)).is_ok());
    }

    #[test]
    fn absolute_trigger_fires_independently_of_formula() {
        let cfg = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 40_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: Some(0.6),
            context_window: Some(100_000),
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(45_000, min_len, &cfg));
    }

    #[test]
    fn either_trigger_fires_whichever_is_first() {
        let cfg = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 50_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: Some(0.35),
            context_window: Some(100_000),
            strategy: CompactionStrategy::Narrative,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(36_000, min_len, &cfg));
    }

    #[test]
    fn render_excerpt_preserves_role_and_content() {
        let msgs = vec![Message::user("hello"), Message::system("system-text")];
        let out = render_messages_as_excerpt(&msgs);
        assert!(out.contains("[user]: hello"));
        assert!(out.contains("[system]: system-text"));
    }

    #[test]
    fn render_excerpt_includes_tool_calls() {
        let msg = Message {
            role: "assistant".into(),
            content: Some("thinking".into()),
            tool_calls: Some(vec![crate::lmstudio::ToolCall {
                id: "abc".into(),
                kind: "function".into(),
                function: crate::lmstudio::FunctionCall {
                    name: "read".into(),
                    arguments: r#"{"path":"foo"}"#.into(),
                },
                extra_content: None,
            }]),
            tool_call_id: None,
            name: None,
            reasoning_content: None,
        };
        let out = render_messages_as_excerpt(std::slice::from_ref(&msg));
        assert!(out.contains("[assistant]: thinking"));
        assert!(out.contains("tool_call: read({\"path\":\"foo\"})"));
    }

    fn msg_with(content: Option<&str>, reasoning: Option<&str>) -> Message {
        Message {
            role: "assistant".into(),
            content: content.map(str::to_string),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            reasoning_content: reasoning.map(str::to_string),
        }
    }

    #[test]
    fn extract_prefers_content_when_present() {
        let m = msg_with(Some(r#"{"objective":"x"}"#), Some(r#"{"objective":"y"}"#));
        let got = extract_compactor_content(m).unwrap();
        assert_eq!(got, r#"{"objective":"x"}"#);
    }

    #[test]
    fn extract_falls_back_to_reasoning_when_content_none() {
        let m = msg_with(None, Some(r#"{"objective":"y"}"#));
        let got = extract_compactor_content(m).unwrap();
        assert_eq!(got, r#"{"objective":"y"}"#);
    }

    #[test]
    fn extract_falls_back_to_reasoning_when_content_empty_string() {
        // Why: #376.
        let m = msg_with(Some(""), Some(r#"{"objective":"y"}"#));
        let got = extract_compactor_content(m).unwrap();
        assert_eq!(got, r#"{"objective":"y"}"#);
    }

    /// Why: #3295.
    #[test]
    fn extract_falls_back_to_mlx_reasoning_field() {
        let m: Message = serde_json::from_str(
            r#"{"role":"assistant","content":"","reasoning":"{\"objective\":\"y\"}"}"#,
        )
        .unwrap();
        let got = extract_compactor_content(m).unwrap();
        assert_eq!(got, r#"{"objective":"y"}"#);
    }

    #[test]
    fn extract_errors_when_both_absent() {
        let m = msg_with(None, None);
        let err = extract_compactor_content(m).unwrap_err();
        assert!(err.to_string().contains("no content or reasoning_content"));
    }

    #[test]
    fn extract_errors_when_both_empty_strings() {
        let m = msg_with(Some(""), Some(""));
        let err = extract_compactor_content(m).unwrap_err();
        assert!(err.to_string().contains("no content or reasoning_content"));
    }

    // Snapshots of the compactor wire shape (#381). Regenerate with
    // `cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored`.

    const FIXTURE_EXCERPT: &str =
        "[user]: please add tests for the rotation feature\n\n\
         [assistant]: \n  tool_call: read({\"path\":\"src/tokenRotation.js\",\"offset\":1,\"limit\":50})\n\n\
         [tool]: <file contents elided for fixture brevity>\n  (tool result for: read)\n\n";

    const FIXTURE_GENERATION: u32 = 7;
    const FIXTURE_MIDDLE_COUNT: usize = 13;

    const FIXTURE_CUSTOM_INSTRUCTIONS: &str =
        "In current_truth.active_files, list each file the agent has read or edited with one line per file naming what was learned about it.";

    /// Regenerates the fixtures; `#[ignore]`, run only on purpose.
    #[test]
    #[ignore = "fixture regeneration; run explicitly when wire shape intentionally changes"]
    fn dump_snapshot_fixtures() {
        let fixtures_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures");
        std::fs::create_dir_all(&fixtures_dir).expect("create fixtures dir");

        std::fs::write(
            fixtures_dir.join("compactor_system_v0.txt"),
            structured_compactor_system_prompt(),
        )
        .expect("write compactor_system_v0.txt");

        std::fs::write(
            fixtures_dir.join("compactor_user_message_v0.txt"),
            build_compactor_user_message(FIXTURE_GENERATION, FIXTURE_MIDDLE_COUNT, FIXTURE_EXCERPT),
        )
        .expect("write compactor_user_message_v0.txt");

        let response_format_json =
            serde_json::to_string_pretty(&structured_output_response_format_schema())
                .expect("serialize response_format");
        std::fs::write(
            fixtures_dir.join("compactor_response_format_v0.json"),
            response_format_json,
        )
        .expect("write compactor_response_format_v0.json");

        std::fs::write(
            fixtures_dir.join("compactor_system_with_custom_v0.txt"),
            structured_compactor_system_prompt_with_custom(Some(FIXTURE_CUSTOM_INSTRUCTIONS)),
        )
        .expect("write compactor_system_with_custom_v0.txt");
    }

    #[test]
    fn system_prompt_v0_matches_fixture() {
        let actual = structured_compactor_system_prompt();
        let expected = include_str!("../tests/fixtures/compactor_system_v0.txt");
        assert_eq!(
            actual, expected,
            "compactor system prompt changed — if intentional, regenerate fixture via \
             `cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored` \
             and include the diff in your PR (see DESIGN.md Schema Isolation)"
        );
    }

    #[test]
    fn user_message_template_v0_matches_fixture() {
        let actual =
            build_compactor_user_message(FIXTURE_GENERATION, FIXTURE_MIDDLE_COUNT, FIXTURE_EXCERPT);
        let expected = include_str!("../tests/fixtures/compactor_user_message_v0.txt");
        assert_eq!(
            actual, expected,
            "compactor user-message template changed — if intentional, regenerate fixture via \
             `cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored` \
             and include the diff in your PR"
        );
    }

    #[test]
    fn response_format_schema_v0_matches_fixture() {
        let actual = structured_output_response_format_schema();
        let expected_str = include_str!("../tests/fixtures/compactor_response_format_v0.json");
        let expected: serde_json::Value =
            serde_json::from_str(expected_str).expect("fixture parses as JSON");
        assert_eq!(
            actual, expected,
            "compactor response_format JSON schema changed — if intentional, regenerate via \
             `cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored` \
             and include the diff in your PR"
        );
    }

    /// Pins the sampling hyperparameters the baselines were measured with: #381.
    #[test]
    fn request_hyperparameters_v0_pinned() {
        let cfg = CompactionConfig {
            compactor_context_window: None,
            threshold_tokens: 60_000,
            compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            threshold_ratio: None,
            context_window: None,
            strategy: CompactionStrategy::StructuredSlot,
            bail_after_compactions: None,
            custom_instructions: None,
        };
        let req = build_structured_compaction_request(
            &cfg,
            DEFAULT_COMPACTOR_MODEL,
            FIXTURE_GENERATION,
            FIXTURE_MIDDLE_COUNT,
            FIXTURE_EXCERPT,
        );

        assert_eq!(req.model, DEFAULT_COMPACTOR_MODEL, "compactor model");
        assert_eq!(req.temperature, 0.1, "temperature");
        assert_eq!(req.max_tokens, Some(4096), "max_tokens");
        assert!(req.tools.is_empty(), "compactor must not advertise tools");
        assert!(
            req.tool_choice.is_none(),
            "compactor must not constrain tool_choice"
        );
        assert!(
            req.response_format.is_some(),
            "compactor must enforce json_schema response_format"
        );
        assert_eq!(
            req.messages.len(),
            2,
            "compactor request must be system + user only"
        );
        assert_eq!(
            req.messages[0].role, "system",
            "first message is system prompt"
        );
        assert_eq!(
            req.messages[1].role, "user",
            "second message is user (excerpt)"
        );
    }

    /// Why: #383.
    #[test]
    fn system_prompt_with_custom_none_equals_v0_baseline() {
        let with_none = structured_compactor_system_prompt_with_custom(None);
        let v0 = structured_compactor_system_prompt();
        assert_eq!(
            with_none, v0,
            "custom_instructions=None must produce the V0 baseline system prompt unchanged"
        );
    }

    /// Why: #383.
    #[test]
    fn system_prompt_with_custom_v0_matches_fixture() {
        let actual =
            structured_compactor_system_prompt_with_custom(Some(FIXTURE_CUSTOM_INSTRUCTIONS));
        let expected = include_str!("../tests/fixtures/compactor_system_with_custom_v0.txt");
        assert_eq!(
            actual, expected,
            "augmented compactor system prompt changed — if intentional, regenerate fixture via \
             `cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored` \
             and include the diff in your PR (see DESIGN.md Schema Isolation)"
        );
    }

    /// `body_contains` matches anywhere in the body; placement in the system
    /// prompt is pinned by the fixture tests above: #383.
    #[test]
    #[serial_test::serial]
    fn structured_compact_with_custom_instructions_appends_to_system_prompt() {
        let server = GuardedMockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST)
                .path("/v1/chat/completions")
                .body_contains("operator-test-guidance-string-7c4a");
            then.status(200).json_body(chat_response_with_json_content(
                r#"{"objective":"audit refresh-token","current_truth":{"active_files":"x.ts"},"compaction_metadata":{"schema_version":"0.1","generation":9,"source_message_count":4}}"#,
            ));
        });

        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig {
            compactor_context_window: None,
            custom_instructions: Some("operator-test-guidance-string-7c4a".to_string()),
            ..CompactionConfig::never_compact_with_model()
        };

        let _out = structured_compact(&client, &mut messages, 9, &cfg, None, &mut Vec::new())
            .expect("happy path with custom_instructions returns parsed output");

        mock.assert_hits(1);
    }


    #[test]
    fn patcher_passes_through_complete_payload_unchanged() {
        let complete = serde_json::json!({
            "objective": "do the thing",
            "current_truth": {"active_files": "/x.ts"},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            }
        });
        let (out, was_patched) = patch_missing_required_fields(complete.clone());
        assert!(
            !was_patched,
            "complete payload must not be flagged as patched"
        );
        assert_eq!(out, complete);
    }

    #[test]
    fn patcher_fills_missing_objective() {
        let truncated = serde_json::json!({
            "current_truth": {"active_files": "/x.ts"},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            }
        });
        let (out, was_patched) = patch_missing_required_fields(truncated);
        assert!(was_patched);
        let obj = out.as_object().unwrap();
        let objective = obj.get("objective").unwrap().as_str().unwrap();
        assert!(
            objective.contains("truncated"),
            "sentinel must name the truncation"
        );
        let meta = obj.get("compaction_metadata").unwrap();
        assert_eq!(meta["truncation_patched"], true);
    }

    #[test]
    fn patcher_fills_missing_current_truth_with_empty_object() {
        let very_truncated = serde_json::json!({
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            }
        });
        let (out, was_patched) = patch_missing_required_fields(very_truncated);
        assert!(was_patched);
        assert_eq!(out["current_truth"], serde_json::json!({}));
        assert_eq!(out["compaction_metadata"]["truncation_patched"], true);
    }

    #[test]
    fn patcher_fills_missing_compaction_metadata() {
        let no_meta = serde_json::json!({
            "objective": "x",
            "current_truth": {}
        });
        let (out, was_patched) = patch_missing_required_fields(no_meta);
        assert!(was_patched);
        let meta = out["compaction_metadata"].as_object().unwrap();
        assert_eq!(meta["schema_version"], "0.1");
        assert_eq!(meta["generation"], 0);
        assert_eq!(meta["source_message_count"], 0);
        assert_eq!(meta["truncation_patched"], true);
    }

    #[test]
    fn patcher_does_not_touch_optional_fields() {
        let minimal_complete = serde_json::json!({
            "objective": "x",
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            }
        });
        let (out, was_patched) = patch_missing_required_fields(minimal_complete);
        assert!(!was_patched, "no Option fields → no patching needed");
        let obj = out.as_object().unwrap();
        assert!(!obj.contains_key("completed_decisions"));
        assert!(!obj.contains_key("errors_to_preserve"));
        assert!(!obj.contains_key("next_concrete_actions"));
        assert!(
            obj.get("compaction_metadata")
                .and_then(|m| m.get("truncation_patched"))
                .is_none(),
            "unpatched compaction must not carry the truncation_patched flag"
        );
    }

    #[test]
    fn patcher_handles_non_object_value() {
        let arr = serde_json::json!([1, 2, 3]);
        let (out, was_patched) = patch_missing_required_fields(arr.clone());
        assert!(!was_patched);
        assert_eq!(out, arr);
    }

    /// Each single-slot row tests that slot alone: #3745.
    #[test]
    fn a_reply_carries_a_summary_only_when_a_working_memory_slot_has_model_text() {
        let carries: &[(&str, &str)] = &[
            ("objective", r#"{"objective":"finish the audit"}"#),
            ("active_files", r#"{"current_truth":{"active_files":"src/a.rs"}}"#),
            ("test_outcomes", r#"{"current_truth":{"test_outcomes":"3 failing"}}"#),
            ("external_state", r#"{"current_truth":{"external_state":"server up"}}"#),
            ("completed_decisions", r#"{"completed_decisions":"use the cache"}"#),
            ("errors_to_preserve", r#"{"errors_to_preserve":"E0308 in a.rs"}"#),
            ("next_concrete_actions", r#"{"next_concrete_actions":"edit a.rs"}"#),
            ("verify_criteria", r#"{"verify_criteria":"cargo test passes"}"#),
        ];
        let empty: &[(&str, &str)] = &[
            ("empty object", "{}"),
            ("unrelated key only", r#"{"summary":"ok"}"#),
            ("cut right after the first key", r#"{"objective":""#),
            ("blank slots", r#"{"objective":"  ","current_truth":{"active_files":"\n"},"verify_criteria":"\t"}"#),
            ("metadata only", r#"{"objective":"","current_truth":{},"compaction_metadata":{"schema_version":"0.1","generation":1,"source_message_count":3}}"#),
            ("a phase label only: rendered, not working memory", r#"{"phase_id":"p1"}"#),
        ];
        let rows = carries.iter().map(|(l, c)| (l, c, true)).chain(empty.iter().map(|(l, c)| (l, c, false)));
        for (label, content, expected) in rows {
            let out = parse_compactor_response_content(content)
                .unwrap_or_else(|e| panic!("{label}: parses: {e}"));
            assert_eq!(carries_summary_content(&out), expected, "{label}");
        }
        let sample = parse_compactor_response_content("{}").unwrap();
        let working_memory = rendered_slots(&sample).iter().filter(|s| s.working_memory).count();
        assert_eq!(
            working_memory,
            carries.len(),
            "every working-memory slot the renderer shows has a row proving it counts alone"
        );
    }

    /// Why: #3745.
    #[test]
    #[serial_test::serial]
    fn a_slot_capped_to_blank_does_not_count_as_a_summary() {
        let server = GuardedMockServer::start();
        let objective = format!("{}finish the audit", " ".repeat(2_000));
        let body = serde_json::json!({ "objective": objective }).to_string();
        let mock = server.mock(move |when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(&body));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();

        let err = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new())
            .expect_err("an objective capped to whitespace is no summary");

        assert_eq!(mock.hits(), 2, "one attempt plus the one retry");
        assert!(err.to_string().contains("no summary content"), "{err}");
    }

    /// Why: #3745.
    #[test]
    #[serial_test::serial]
    fn structured_compact_retries_then_refuses_a_reply_with_no_summary() {
        let server = GuardedMockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content("{}"));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let before = messages.clone();
        let cfg = CompactionConfig::never_compact_with_model();

        let err = structured_compact(&client, &mut messages, 1, &cfg, None, &mut Vec::new())
            .expect_err("a reply with no summary content is a failed compaction");

        assert_eq!(mock.hits(), 2, "one attempt plus the one retry");
        assert!(err.to_string().contains("no summary content"), "{err}");
        assert_eq!(
            messages.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            before.iter().map(|m| m.content.clone()).collect::<Vec<_>>(),
            "the thread is untouched"
        );
    }

    #[test]
    fn patched_payload_deserializes_into_structured_compaction_output() {
        let truncated = serde_json::json!({
            "current_truth": {"active_files": "/x.ts:\n\nrefresh-token rotation"},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 2,
                "source_message_count": 7
            }
        });
        let (patched, _) = patch_missing_required_fields(truncated);
        let out: StructuredCompactionOutput = serde_json::from_value(patched)
            .expect("patched payload must deserialize into StructuredCompactionOutput");
        assert!(out.objective.contains("truncated"));
        assert_eq!(
            out.current_truth.active_files.as_deref(),
            Some("/x.ts:\n\nrefresh-token rotation")
        );
        assert_eq!(out.compaction_metadata.generation, 2);
        assert_eq!(out.compaction_metadata.truncation_patched, Some(true));
    }

    #[test]
    fn parse_compactor_response_content_sets_lexically_repaired_on_lexical_repair_only() {
        let truncated = r#"{
            "objective": "complete migration",
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            },
            "completed_decisions": "decision 1: foo; decision 2: bar"#;
        let out = parse_compactor_response_content(truncated)
            .expect("lexical repair should salvage truncated trailing string");
        assert_eq!(out.objective, "complete migration");
        assert_eq!(
            out.completed_decisions.as_deref(),
            Some("decision 1: foo; decision 2: bar")
        );
        assert_eq!(
            out.compaction_metadata.lexically_repaired,
            Some(true),
            "lexically repaired compactor output must carry lexically_repaired: true (#3074)"
        );
        assert_eq!(
            out.compaction_metadata.truncation_patched, None,
            "layer 1 repair alone must not claim the layer-2 flag (#3074)"
        );
    }

    #[test]
    fn parse_compactor_response_content_clean_output_has_no_truncation_patched() {
        let clean = r#"{
            "objective": "complete migration",
            "current_truth": {},
            "compaction_metadata": {
                "schema_version": "0.1",
                "generation": 1,
                "source_message_count": 6
            }
        }"#;
        let out = parse_compactor_response_content(clean)
            .expect("clean output should parse successfully");
        assert_eq!(out.objective, "complete migration");
        assert_eq!(
            out.compaction_metadata.truncation_patched,
            None,
            "clean output must not have truncation_patched set"
        );
    }

    #[test]
    fn clean_compaction_metadata_has_no_truncation_patched_flag() {
        let meta = CompactionMetadata {
            schema_version: "0.1".to_string(),
            generation: 1,
            source_message_count: 6,
            truncation_patched: None,
            lexically_repaired: None,
            turns_used: None,
            max_turns: None,
            cumulative_completion_tokens_used: None,
            max_cumulative_completion_tokens: None,
            max_tokens_per_call: None,
        };
        let serialized = serde_json::to_value(&meta).unwrap();
        assert!(
            serialized.get("truncation_patched").is_none(),
            "clean metadata must not serialize the truncation_patched field"
        );
    }

    #[test]
    fn patched_compaction_metadata_serializes_the_flag() {
        let meta = CompactionMetadata {
            schema_version: "0.1".to_string(),
            generation: 1,
            source_message_count: 6,
            truncation_patched: Some(true),
            lexically_repaired: None,
            turns_used: None,
            max_turns: None,
            cumulative_completion_tokens_used: None,
            max_cumulative_completion_tokens: None,
            max_tokens_per_call: None,
        };
        let serialized = serde_json::to_value(&meta).unwrap();
        assert_eq!(serialized["truncation_patched"], true);
    }


    /// Replays the Beat 48 production trace: #436, #437.
    #[test]
    fn fixture_beat48_truncated_missing_objective_patches_and_deserializes() {
        let raw = include_str!(
            "../tests/fixtures/compactor-malformed/beat48-truncated-missing-objective.json"
        );
        let (value, _repaired) = crate::json_repair::parse_with_repair::<serde_json::Value>(raw)
            .expect("fixture must parse-with-repair into a Value");
        assert!(
            serde_json::from_value::<StructuredCompactionOutput>(value.clone()).is_err(),
            "fixture must reproduce the schema-deficient failure pre-patch"
        );
        let (patched, was_patched) = patch_missing_required_fields(value);
        assert!(was_patched, "fixture must trip the patcher");
        let out: StructuredCompactionOutput =
            serde_json::from_value(patched).expect("post-patch fixture must deserialize");
        assert!(out.objective.contains("truncated"));
        assert_eq!(out.compaction_metadata.truncation_patched, Some(true));
    }


    fn budget_snapshot_v1() -> BudgetSnapshot {
        BudgetSnapshot {
            turns_used: 35,
            max_turns: Some(100),
            cumulative_completion_tokens_used: 16830,
            max_cumulative_completion_tokens: Some(250000),
            max_tokens_per_call: 10000,
        }
    }

    fn make_metadata_with_budget(b: BudgetSnapshot) -> CompactionMetadata {
        CompactionMetadata {
            schema_version: "0.1".to_string(),
            generation: 1,
            source_message_count: 6,
            truncation_patched: None,
            lexically_repaired: None,
            turns_used: Some(b.turns_used),
            max_turns: b.max_turns,
            cumulative_completion_tokens_used: Some(b.cumulative_completion_tokens_used),
            max_cumulative_completion_tokens: b.max_cumulative_completion_tokens,
            max_tokens_per_call: Some(b.max_tokens_per_call),
        }
    }

    fn make_output_with_metadata(metadata: CompactionMetadata) -> StructuredCompactionOutput {
        StructuredCompactionOutput {
            objective: "test objective".to_string(),
            current_truth: CurrentTruth::default(),
            compaction_metadata: metadata,
            completed_decisions: None,
            errors_to_preserve: None,
            next_concrete_actions: None,
            verify_criteria: None,
            phase_id: None,
        }
    }

    #[test]
    fn markdown_render_includes_budget_section_when_metadata_carries_snapshot() {
        let out = make_output_with_metadata(make_metadata_with_budget(budget_snapshot_v1()));
        let md = render_structured_output_as_markdown(&out, 6);
        assert!(md.contains("**Dispatch budget**"), "budget header present");
        assert!(md.contains("Turns: 35 of 100 used (65 remaining)"));
        assert!(
            md.contains("Cumulative completion tokens: 16830 of 250000 used (233170 remaining)")
        );
        assert!(md.contains("Per-call token cap: 10000"));
        assert!(md.contains("BLOCKED:"), "escalation hint surfaced");
    }

    /// Why: #442.
    #[test]
    fn markdown_render_budget_block_uses_floor_not_ceiling_framing() {
        let out = make_output_with_metadata(make_metadata_with_budget(budget_snapshot_v1()));
        let md = render_structured_output_as_markdown(&out, 6);
        assert!(
            md.contains("*floor*, not a *ceiling*"),
            "framing must explicitly contrast floor vs ceiling (both italicized — must match the preamble's exact phrasing per #442 review)"
        );
        assert!(
            md.contains("fewer turns is better"),
            "efficiency-first guidance must be present"
        );
        assert!(
            md.contains("Reasoning tokens count"),
            "must remind that reasoning tokens count against the caps"
        );
    }

    #[test]
    fn markdown_render_omits_budget_section_when_metadata_has_no_snapshot() {
        let out = make_output_with_metadata(CompactionMetadata {
            schema_version: "0.1".to_string(),
            generation: 1,
            source_message_count: 6,
            truncation_patched: None,
            lexically_repaired: None,
            turns_used: None,
            max_turns: None,
            cumulative_completion_tokens_used: None,
            max_cumulative_completion_tokens: None,
            max_tokens_per_call: None,
        });
        let md = render_structured_output_as_markdown(&out, 6);
        assert!(
            !md.contains("**Dispatch budget**"),
            "no budget header when metadata is None"
        );
        assert!(
            md.contains("**Objective:** test objective"),
            "objective still renders"
        );
    }

    #[test]
    fn budget_metadata_serializes_fields_when_present() {
        let meta = make_metadata_with_budget(budget_snapshot_v1());
        let s = serde_json::to_value(&meta).unwrap();
        assert_eq!(s["turns_used"], 35);
        assert_eq!(s["max_turns"], 100);
        assert_eq!(s["cumulative_completion_tokens_used"], 16830);
        assert_eq!(s["max_cumulative_completion_tokens"], 250000);
        assert_eq!(s["max_tokens_per_call"], 10000);
    }

    #[test]
    fn budget_metadata_omits_fields_when_none() {
        let meta = CompactionMetadata {
            schema_version: "0.1".to_string(),
            generation: 1,
            source_message_count: 6,
            truncation_patched: None,
            lexically_repaired: None,
            turns_used: None,
            max_turns: None,
            cumulative_completion_tokens_used: None,
            max_cumulative_completion_tokens: None,
            max_tokens_per_call: None,
        };
        let s = serde_json::to_value(&meta).unwrap();
        for field in [
            "turns_used",
            "max_turns",
            "cumulative_completion_tokens_used",
            "max_cumulative_completion_tokens",
            "max_tokens_per_call",
        ] {
            assert!(
                s.get(field).is_none(),
                "field `{field}` must not serialize when None"
            );
        }
    }

    #[test]
    fn budget_metadata_remains_parseable_from_pre_439_json() {
        let json = r#"{"schema_version": "0.1", "generation": 1, "source_message_count": 6}"#;
        let parsed: CompactionMetadata = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.turns_used, None);
        assert_eq!(parsed.max_turns, None);
        assert_eq!(parsed.cumulative_completion_tokens_used, None);
    }

    #[test]
    fn render_uses_saturating_sub_for_remaining_calculations() {
        let over_budget = BudgetSnapshot {
            turns_used: 150,
            max_turns: Some(100),
            cumulative_completion_tokens_used: 300000,
            max_cumulative_completion_tokens: Some(250000),
            max_tokens_per_call: 10000,
        };
        let out = make_output_with_metadata(make_metadata_with_budget(over_budget));
        let md = render_structured_output_as_markdown(&out, 6);
        assert!(md.contains("(0 remaining)"), "saturating sub on turns");
        assert!(md.contains("Cumulative completion tokens: 300000 of 250000 used (0 remaining)"));
    }


    const ZWSP: char = '\u{200B}';

    #[test]
    fn sanitize_neutralizes_code_fence() {
        let s = "here is code:\n```rust\nfn x() {}\n```\ndone";
        let out = sanitize_compactor_summary(s);
        assert!(!out.contains("```"), "raw triple-backtick fence must not survive");
        assert!(out.contains('`') && out.contains(ZWSP));
        assert_eq!(out.replace(ZWSP, ""), s);
    }

    #[test]
    fn sanitize_neutralizes_compacted_marker() {
        let s = "the earlier turn wrote [compacted:2] into the log";
        let out = sanitize_compactor_summary(s);
        assert!(!out.contains("[compacted:"), "narrative marker must be broken");
        assert_eq!(out.replace(ZWSP, ""), s, "text is unchanged modulo the ZWSP");
    }

    #[test]
    fn sanitize_neutralizes_every_promoter_open_marker() {
        // Keep aligned with `plain_text_tool_calls.rs`'s open markers: #1389.
        let markers = [
            "<tool_call>",
            "<function=",
            "<|channel|>",
            "<|message|>",
            "<|call|>",
            "[END_TOOL_REQUEST]",
        ];
        for m in markers {
            let s = format!("model said {m} in its summary");
            let out = sanitize_compactor_summary(&s);
            assert!(
                !out.contains(m),
                "marker `{m}` must be neutralized but survived: {out:?}"
            );
            assert_eq!(out.replace(ZWSP, ""), s, "text unchanged modulo the ZWSP");
        }
    }

    #[test]
    fn sanitize_is_idempotent() {
        let s = "```\ncode\n``` and <tool_call> and [compacted:1]";
        let once = sanitize_compactor_summary(s);
        let twice = sanitize_compactor_summary(&once);
        assert_eq!(once, twice, "second pass must be a no-op");

        // Why loop the replacement: #1389.
        for run in ["````", "``````", "text ```` mid `````` end"] {
            let cleaned = sanitize_compactor_summary(run);
            assert!(
                !cleaned.contains("```"),
                "sanitized output of {run:?} must contain NO live ``` substring; got {cleaned:?}"
            );
            assert_eq!(
                sanitize_compactor_summary(&cleaned),
                cleaned,
                "re-sanitizing the output of {run:?} must be a no-op"
            );
            assert_eq!(cleaned.replace(ZWSP, ""), run);
        }
    }

    #[test]
    fn sanitize_preserves_delimiter_free_text() {
        let s = "A perfectly ordinary summary with no structural tokens at all.";
        assert_eq!(sanitize_compactor_summary(s), s);
    }

    #[test]
    fn sanitize_handles_multibyte_content_around_delimiters() {
        let s = "実装した 🎉 ```py``` を確認 <tool_call> 完了 🚀";
        let out = sanitize_compactor_summary(s);
        assert!(!out.contains("```"));
        assert!(!out.contains("<tool_call>"));
        assert_eq!(out.replace(ZWSP, ""), s, "multibyte text round-trips");
    }

    #[test]
    fn degenerate_summary_floor_rejects_short_and_empty() {
        assert!(is_degenerate_summary(""), "empty is degenerate");
        assert!(is_degenerate_summary("   \n  "), "whitespace-only is degenerate");
        assert!(is_degenerate_summary("OK."), "one-liner is degenerate");
        assert!(is_degenerate_summary(&"a".repeat(MIN_SUMMARY_CHARS - 1)));
        assert!(!is_degenerate_summary(&"a".repeat(MIN_SUMMARY_CHARS)));
    }

    #[test]
    fn degenerate_summary_floor_counts_chars_not_bytes() {
        let s = "あ".repeat(MIN_SUMMARY_CHARS);
        assert!(!is_degenerate_summary(&s), "char-count floor, not byte-count");
    }

    #[test]
    fn insufficient_reduction_flags_barely_and_grown_summaries() {
        assert!(!insufficient_reduction(1000, 100));
        // The exact 20% edge is not asserted: f32 rounding of 800/1000 straddles it.
        assert!(!insufficient_reduction(1000, 700));
        assert!(insufficient_reduction(1000, 900));
        assert!(insufficient_reduction(1000, 1200));
        assert!(insufficient_reduction(0, 0));
    }

    #[test]
    #[serial_test::serial]
    fn compact_retries_then_errors_on_degenerate_summary() {
        let server = GuardedMockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content("OK done."));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let original_len = messages.len();

        let result = compact(&client, &mut messages, 1, &CompactionConfig::never_compact_with_model(), &mut Vec::new());
        assert!(result.is_err(), "degenerate summary must not be installed");
        assert!(
            result.unwrap_err().to_string().contains("degenerate summary"),
            "error names the floor rejection"
        );
        assert_eq!(mock.hits(), 2, "one initial + one retry attempt");
        assert_eq!(
            messages.len(),
            original_len,
            "messages NOT mutated when the summary is rejected (rollback)"
        );
    }

    /// Compacts once against `replies` of `(finish reason, summary)`; past the last one the
    /// compactor answers 500. Returns the result, the thread and each user message sent.
    fn compact_against(replies: &[(&str, &str)]) -> (Result<usize>, Vec<Message>, Vec<String>) {
        let script = replies
            .iter()
            .map(|(finish, summary)| {
                let mut body = chat_response_with_json_content(summary);
                body["choices"][0]["finish_reason"] = serde_json::json!(finish);
                (std::time::Duration::ZERO, "application/json", body.to_string())
            })
            .collect();
        let (url, requests) = crate::test_support::json_server_sequenced(script);
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        let result = compact(&LmStudioClient::with_base_url(url), &mut messages, 1, &cfg, &mut calls);
        assert_eq!(calls.len(), replies.len(), "every replied call is reported");
        let requests = requests.lock().unwrap().clone();
        let user_message = |body: &String| {
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["messages"][0]["content"], NARRATIVE_COMPACTOR_SYSTEM_PROMPT);
            body["messages"][1]["content"].as_str().unwrap().to_string()
        };
        (result, messages, requests.iter().map(user_message).collect())
    }

    const CUT_REPLY: &str = "Decided to keep the parser. Read three files and edited the tokenizer, then ran \
         the whole test suite twice, which passed both times once the off-by-one was fixed. The changelog \
         entry is written. What is in progress now is the";
    const WHOLE_REPLY: &str = "Kept the parser and fixed the tokenizer's off-by-one. Three files were read, one \
         was edited, and the whole test suite passed twice. The changelog entry is written. In progress: the \
         integration target still has to run before the review.";

    /// Why: #1389.
    #[test]
    fn a_summary_cut_at_the_token_cap_is_asked_for_again_shorter() {
        let (result, messages, sent) = compact_against(&[("length", CUT_REPLY), ("stop", WHOLE_REPLY)]);
        result.expect("the whole summary installs");
        assert_eq!(messages[PRESERVE_HEAD].content.as_deref(), Some(format!("[compacted:1] {WHOLE_REPLY}").as_str()));
        assert_eq!(sent.len(), 2);
        assert!(!sent[0].contains("1500 words"), "the first request keeps its frozen text");
        assert!(sent[1].ends_with("---\n\nKeep the summary under 1500 words: a longer one is cut off.\n\nSummary:"), "{}", sent[1]);
        let excerpt_end = sent[0].rfind("Summary:").unwrap();
        assert_eq!(sent[0][..excerpt_end], sent[1][..excerpt_end], "the same excerpt is sent again");
    }

    /// Why: #1389.
    #[test]
    fn a_summary_still_cut_after_the_retry_is_installed_and_says_so() {
        let noted = format!("[compacted:1] {CUT_REPLY}\n\n[This summary was cut off at the length limit: its end is missing.]");
        let first = "z".repeat(MIN_SUMMARY_CHARS);
        let whole_thread = dummy_messages_long_enough_to_compact().len();
        for (case, replies) in [
            ("cut twice", vec![("length", first.as_str()), ("length", CUT_REPLY)]),
            ("cut twice, the first longer", vec![("length", CUT_REPLY), ("length", first.as_str())]),
            ("the retry fails", vec![("length", CUT_REPLY)]),
            ("the retry is degenerate", vec![("length", CUT_REPLY), ("stop", "ok")]),
            ("a degenerate first reply", vec![("stop", "ok"), ("length", CUT_REPLY)]),
        ] {
            let (result, messages, sent) = compact_against(&replies);
            let chars = result.unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(messages[PRESERVE_HEAD].content.as_deref(), Some(noted.as_str()), "{case}");
            assert_eq!(chars, noted.len(), "{case}");
            assert!(messages.len() < whole_thread, "{case}");
            assert_eq!(sent.len(), 2, "{case}: one retry, never more");
        }
    }

    /// Why: #1389.
    #[test]
    fn a_reply_cut_before_it_says_enough_is_refused_as_degenerate() {
        let (result, messages, sent) = compact_against(&[("length", "Decided"), ("length", "Decided")]);
        assert!(result.unwrap_err().to_string().contains("degenerate summary"));
        assert_eq!(messages.len(), dummy_messages_long_enough_to_compact().len(), "nothing is installed");
        assert_eq!(sent.len(), 2);
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn a_reply_with_null_content_still_reports_its_usage() {
        let server = GuardedMockServer::start();
        let mut body = chat_response_with_json_content("");
        body["choices"][0]["message"]["content"] = serde_json::Value::Null;
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(body);
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let mut calls = Vec::new();
        let refused = compact(&client, &mut messages, 1, &CompactionConfig::never_compact_with_model(), &mut calls);
        assert!(refused.unwrap_err().to_string().contains("returned no content"));
        let totals: Vec<_> = calls.iter().map(|c| c.usage.as_ref().and_then(|u| u.total)).collect();
        assert_eq!(totals, [Some(580)]);
    }

    /// Why: #2808.
    #[test]
    fn the_retry_of_a_cut_summary_still_fits_the_compactors_window() {
        let cfg = CompactionConfig { compactor_context_window: Some(8_000), ..CompactionConfig::never_compact_with_model() };
        let cut = |summary: &str| {
            let mut body = chat_response_with_json_content(summary);
            body["choices"][0]["finish_reason"] = serde_json::json!("length");
            (std::time::Duration::ZERO, "application/json", body.to_string())
        };
        let (url, requests) = crate::test_support::json_server_sequenced(vec![cut(CUT_REPLY), cut(CUT_REPLY)]);
        let mut messages = messages_with_a_heavy_tool_middle(20_000);
        compact(&LmStudioClient::with_base_url(url), &mut messages, 1, &cfg, &mut Vec::new()).expect("installs");
        let requests = requests.lock().unwrap();
        let retry: serde_json::Value = serde_json::from_str(&requests[1]).unwrap();
        let sent: usize = retry["messages"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap().len()).sum();
        assert!(sent <= excerpt_budget_chars(8_000, 0), "{sent} characters");
    }

    #[test]
    #[serial_test::serial]
    fn compact_errors_on_insufficient_reduction_without_looping() {
        let server = GuardedMockServer::start();
        let long_summary = "This summary is deliberately verbose and long enough to clear the \
                            degenerate-output floor, but the conversation middle it replaces is \
                            small, so installing it would barely reduce — or even grow — the \
                            transcript, which the min-reduction guard must reject outright."
            .to_string();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content(&long_summary));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = vec![
            Message::system("sys"),
            Message::user("task"),
            Message::user("a".repeat(75)),
            Message::user("b".repeat(75)),
            Message::user("c".repeat(75)),
            Message::user("d".repeat(75)),
            Message::user("e"),
            Message::user("f"),
            Message::user("g"),
            Message::user("h"),
        ];
        let original_len = messages.len();

        let result = compact(&client, &mut messages, 1, &CompactionConfig::never_compact_with_model(), &mut Vec::new());
        assert!(result.is_err(), "barely-reducing compaction must be discarded");
        assert!(
            result.unwrap_err().to_string().contains("less than"),
            "error names the min-reduction guard"
        );
        assert_eq!(mock.hits(), 1, "no re-summarize of identical input");
        assert_eq!(messages.len(), original_len, "messages NOT mutated on discard");
    }

    #[test]
    #[serial_test::serial]
    fn compact_installs_sanitized_summary_on_good_output() {
        let server = GuardedMockServer::start();
        let good = "Refactored the auth module and verified the change. ```rust\nfn ok(){}\n``` \
                    Ran the full test suite plus clippy, both clean. Remaining work is to \
                    update the workspace manifest and re-run before opening the PR for review."
            .to_string();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content(&good));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();

        let summary_chars = compact(&client, &mut messages, 4, &CompactionConfig::never_compact_with_model(), &mut Vec::new())
            .expect("good summary installs");
        assert_eq!(mock.hits(), 1, "one call, no retry on a good summary");
        let inserted = messages[PRESERVE_HEAD].content.as_ref().unwrap();
        assert!(inserted.starts_with("[compacted:4] "));
        assert!(!inserted.contains("```"), "installed summary is sanitized");
        assert_eq!(summary_chars, inserted.len());
    }


    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn narrative_compaction_reports_its_one_compactor_call() {
        let server = GuardedMockServer::start();
        let summary = "The agent read the parser, found the off-by-one in the tokenizer loop, \
                       fixed it, and ran the parser's tests, which now pass. Remaining: update \
                       the changelog entry and re-run the integration target before review.";
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(summary));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        compact(&client, &mut messages, 3, &cfg, &mut calls).expect("compaction installs");
        assert_eq!(calls.len(), 1, "one call, one record: {calls:?}");
        let c = &calls[0];
        assert_eq!(c.generation, 3);
        assert_eq!(c.requested_model, DEFAULT_COMPACTOR_MODEL);
        assert_eq!(c.reported_model.as_deref(), Some("test-compactor"));
        assert_eq!(c.usage.as_ref().and_then(|u| u.total), Some(580));
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn a_refused_narrative_compaction_still_reports_every_replied_call() {
        let server = GuardedMockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content("ok"));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        compact(&client, &mut messages, 1, &cfg, &mut calls)
            .expect_err("a degenerate summary is refused");
        mock.assert_hits(2);
        assert_eq!(calls.len(), 2, "{calls:?}");
    }

    /// Why: #2902.
    #[test]
    fn an_unreachable_compactor_reports_no_call() {
        let client = LmStudioClient::with_base_url("http://127.0.0.1:1/v1".to_string());
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        let _ = compact(&client, &mut messages, 1, &cfg, &mut calls);
        let _ = structured_compact(&client, &mut messages, 1, &cfg, None, &mut calls);
        assert!(calls.is_empty(), "{calls:?}");
    }

    #[test]
    #[serial_test::serial]
    fn structured_compaction_reports_its_one_compactor_call() {
        let server = GuardedMockServer::start();
        server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(
                r#"{"objective":"audit refresh-token","current_truth":{"active_files":"x.ts"},"compaction_metadata":{"schema_version":"0.1","generation":7,"source_message_count":4}}"#,
            ));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        structured_compact(&client, &mut messages, 7, &cfg, None, &mut calls)
            .expect("happy path");
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].generation, 7);
        assert_eq!(calls[0].requested_model, DEFAULT_COMPACTOR_MODEL);
        assert_eq!(calls[0].reported_model.as_deref(), Some("test-compactor"));
        assert_eq!(calls[0].usage.as_ref().and_then(|u| u.prompt), Some(500));
    }

    /// Why: #2902.
    #[test]
    #[serial_test::serial]
    fn a_failed_structured_compaction_still_reports_both_replied_calls() {
        let server = GuardedMockServer::start();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200).json_body(chat_response_with_json_content(""));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        let mut messages = dummy_messages_long_enough_to_compact();
        let cfg = CompactionConfig::never_compact_with_model();
        let mut calls = Vec::new();
        structured_compact(&client, &mut messages, 2, &cfg, None, &mut calls)
            .expect_err("no usable content twice fails the compaction");
        mock.assert_hits(2);
        assert_eq!(calls.len(), 2, "{calls:?}");
    }
}
