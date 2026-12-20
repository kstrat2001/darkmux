//! Compaction strategy.
//!
//! When the conversation's prompt-token count approaches the model's
//! loaded context window, the loop pauses to compact the middle of the
//! conversation — summarizing it via a small companion model and
//! replacing the summarized turns with a single synthetic user message.
//!
//! ## Architectural choices
//!
//! - **Middle-replace, not sliding-window.** Article 2's empirical
//!   finding: keeping the system prompt stable across compactions is
//!   critical for KV cache reuse. Middle-replace preserves the system
//!   prompt; sliding-window would drop earliest messages and break
//!   the prefix.
//! - **Keep last 4 messages uncompacted.** Preserves the active
//!   tool-call/tool-result thread and the last assistant turn so the
//!   model has immediate context for what's happening next.
//! - **Companion compactor model.** Same approach openclaw uses — a
//!   small 4B model summarizes via a separate chat-completion call
//!   with no tools.
//! - **Token-count-aware trigger, not heuristic percentage.** The
//!   threshold compares the chat-completion API's reported
//!   `usage.prompt_tokens` against an absolute number — no guessing
//!   what the model's "believed" context window is, the way openclaw's
//!   heuristic-percentage approach did per Article 2 findings.
//! - **Config via host-passed CLI args, not env vars (#368).** All
//!   tunables (threshold, compactor model, optional
//!   threshold_ratio) arrive as explicit parameters from the host's
//!   `dispatch_via_internal`, which derives them from
//!   `profile.runtime.compaction.*` (the typed schema landed in #357).
//!   No `std::env::var()` reads in this module — operator's tuning
//!   surface is the profile JSON, not shell env. Env vars are a
//!   hurdle, brittle, and ergonomically wrong for per-profile state.
//!
//! ## Deliberately NOT done in this phase
//!
//! - No tool-call elision (a cheaper alternative that drops
//!   intermediate tool results but keeps tool calls + assistant
//!   reasoning). Could be added later if measurements show summarize
//!   is too expensive.

use anyhow::{anyhow, Result};

use crate::lmstudio::{ChatRequest, ChatResponse, LmStudioClient, Message};

/// Default ratio applied to a known `context_window` when the
/// operator hasn't set an explicit `threshold_tokens` or
/// `threshold_ratio`. Picks 50% so response headroom remains
/// substantial across the full range of windows the runtime sees in
/// practice (32K → 1M+). Replaces the pre-#482 behavior where the
/// absolute 60K fallback fired at a wildly different utilization
/// percentage depending on the window — broken at 32K, pathological
/// at 1M.
pub const DEFAULT_THRESHOLD_RATIO: f32 = 0.5;

/// The compactor model this repo's fixtures and tests default to when they
/// want a REAL configured compactor (the bake-off-hired utility agent,
/// Beat 21: "the dependable utility agent"). Set via `profile.runtime.
/// compaction` → the host resolves `internal.utility`, ensures it resident
/// under this same namespaced form, and passes it as `--compactor-model
/// <id>` (`crates/darkmux-crew/src/dispatch_internal.rs`,
/// `compactor_wire_model_id`).
///
/// **Not a runtime-side fallback (#2571).** Before #2571 this constant was
/// ALSO what `CompactionConfig::from_overrides_with_bail_and_custom`
/// silently substituted when the host passed no `--compactor-model` flag
/// at all — addressing a darkmux-namespaced identifier the host never
/// loaded. `CompactionConfig.compactor_model` is `Option<String>` now:
/// `None` means compaction is off for this dispatch, not "assume this
/// model." The host and the runtime always agree on what got loaded.
///
/// `#[cfg(test)]`-scoped rather than `#[allow(dead_code)]`: with the
/// fallback gone, nothing in production reads this constant any more —
/// every real `--compactor-model` id comes from the host's CLI flag. If a
/// future edit reintroduces a production reader, that's exactly the kind
/// of change this fix means to make visible, not something to suppress.
#[cfg(test)]
pub const DEFAULT_COMPACTOR_MODEL: &str = "darkmux:qwen3-4b-instruct-2507";

/// Number of trailing messages to preserve uncompacted. Keeps the
/// active tool-call / tool-result thread + the last assistant turn.
const PRESERVE_TAIL: usize = 4;

/// Number of leading messages to preserve uncompacted. Keeps the
/// system prompt + the initial user message (the task framing). Both
/// are load-bearing for the agent to know what it's doing.
const PRESERVE_HEAD: usize = 2;

// ─── #1389: compaction hardening (sanitize / floor / min-reduction) ──
//
// Three cheap, procedural, output-side guards for the compactor's
// returned summary. Design convergence with xai-org/grok-build
// (Apache-2.0), `crates/common/xai-grok-compaction`; independently
// implemented here, no code copied. All three target failure modes small
// local compactor models hit harder than frontier ones: echoing their own
// structural delimiters, returning near-empty degenerate output, and
// producing a "summary" that barely compresses.

/// (#1389 mechanism 1) Zero-width space (U+200B) inserted to neutralize a
/// structural delimiter echoed inside a summary body. Invisible to a human
/// reader; breaks the literal token so the artifact can't prime the NEXT
/// model turn into emitting a fake structural block.
const NEUTRALIZE_ZWSP: char = '\u{200B}';

/// (#1389 mechanism 1) Structural delimiter sequences that must not survive
/// verbatim inside an INSTALLED summary body. grok-build's analog is the
/// compactor echoing its own `</summary>` tag; ours is the summary echoing
/// a code fence, the narrative compaction marker, or one of the plain-text
/// tool-call open markers the promoter scans for — any of which, left
/// verbatim in the rebuilt context, can prime the next turn into emitting a
/// fake fence / compaction block / tool call.
///
/// KEEP IN SYNC with `plain_text_tool_calls.rs`'s recognized open markers
/// (the XML / Harmony / bracket-terminator sentinels). A promoter format
/// added there without a matching entry here would leave a smuggling path;
/// `sanitize_neutralizes_every_promoter_open_marker` is the guard test.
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

/// (#1389 mechanism 2) Minimum char count for a summary to be accepted as a
/// real compaction rather than degenerate output. A cleaned summary under
/// this floor is treated as a transient compactor failure (retried within
/// the path's budget, then escalated) instead of being installed and
/// poisoning the rebuilt context. Deliberately MORE conservative than the
/// grok-build prior art's 500 chars: darkmux only compacts a LARGE thread,
/// but a legitimately terse summary of one should not be rejected, so the
/// floor targets the clearly-degenerate near-empty case and leaves the
/// barely-compressed case to the min-reduction guard below.
pub const MIN_SUMMARY_CHARS: usize = 200;

/// (#1389 mechanism 3) Minimum fractional reduction a compaction must
/// achieve (summary vs. the middle it replaces) to be worth installing.
/// A summary that shrinks the middle by less than this is all risk (lossy
/// replacement) and almost no benefit (context barely freed), AND it leaves
/// the thread near its pre-compaction size so `needs_compaction` re-fires
/// immediately — a compaction loop. grok-build discards below a 20%
/// reduction; we match that.
pub const MIN_REDUCTION_RATIO: f32 = 0.20;

/// (#2902 step 1b) One compactor model call that got a reply: what the
/// runtime needs to write its `compaction.call` trajectory event, from which
/// the host writes the call's one `telemetry.tokens` record
/// (`call_kind: "compaction"`).
///
/// Captured the moment the reply returns, before any parsing that can fail,
/// so a compaction that is later refused (a degenerate summary, an
/// unparseable structured reply, an insufficient reduction) still accounts
/// for every call it spent. A call that never got a reply (transport error)
/// is not captured: there is no usage to account for and none is invented.
#[derive(Debug, Clone)]
pub struct CompactorCall {
    /// The compaction generation the call served.
    pub generation: u32,
    /// The model id sent on the wire (the host-resolved compactor id).
    pub requested_model: String,
    /// The reply's own `model`, when the server named one.
    pub reported_model: Option<String>,
    /// The reply's usage block, when it carried one.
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

/// (#1389 mechanism 1) Neutralize any structural delimiter the compactor
/// echoed into its summary, by inserting a zero-width space after the
/// delimiter's first byte. The text reads identically to a human; the
/// literal token no longer matches a fence / marker / tool-call scan.
///
/// Idempotent: sanitized output contains no live delimiter, so a second
/// pass is a no-op. UTF-8 safe: every delimiter starts with an ASCII byte,
/// so the `[..1]` split is always on a char boundary, and `str::replace`
/// preserves the (possibly multibyte) surrounding text. Handles unclosed /
/// malformed / out-of-order tags — each open marker is neutralized
/// independently, no balanced-tag assumption.
///
/// Each delimiter is replaced in a LOOP until no live occurrence remains.
/// A single non-overlapping `str::replace` is not enough for the
/// self-overlapping ``` case: in a 4-backtick run the first 3 are replaced,
/// and the leftover 4th backtick joins the neutralized text's trailing 2 to
/// reform a LIVE contiguous ``` — exactly the repeated-token degenerate
/// output class #1389 targets. The loop terminates: each pass inserts a
/// ZWSP into every remaining occurrence, strictly shortening the longest
/// live run; the non-self-overlapping markers clear in one pass and the
/// loop is harmless for them.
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

/// (#1389 mechanism 2) True when a cleaned summary is too short to be a
/// real compaction. Measured in CHARS (not bytes) so a dense multibyte
/// summary isn't falsely rejected. Whitespace-only counts as degenerate.
pub fn is_degenerate_summary(summary: &str) -> bool {
    summary.trim().chars().count() < MIN_SUMMARY_CHARS
}

/// (#1389 mechanism 3) True when a compaction did not shrink its input by
/// at least [`MIN_REDUCTION_RATIO`]. `original_len` is the byte length of
/// the rendered middle being replaced; `replacement_len` is the byte length
/// of the installed summary message. A replacement that GREW the content
/// (ratio negative) or an empty original both count as insufficient.
pub fn insufficient_reduction(original_len: usize, replacement_len: usize) -> bool {
    if original_len == 0 {
        return true;
    }
    let ratio = 1.0 - (replacement_len as f32 / original_len as f32);
    ratio < MIN_REDUCTION_RATIO
}

/// Operator-tunable compaction config. Constructed on the host from
/// `profile.runtime.compaction.*` and passed into the runtime as
/// explicit CLI args (#368) — replaces the pre-fix env-var read path
/// that silently dropped operator overrides inside the docker
/// container. Single source of truth for compaction parameters that
/// the loop runner consults at trigger-check time.
/// (#372 T2-C) Which compactor implementation runs when the trigger
/// fires. Runtime-crate-local enum (mirrors the main-crate
/// `types::CompactionStrategy`). Duplicated because runtime doesn't
/// depend on main; host translates main-crate enum → CLI flag → this
/// enum at parse time. Single source of truth for the values is the
/// kebab-case spelling used on the wire (`narrative` /
/// `structured-slot`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionStrategy {
    /// Today's default — narrative middle-replace via prose summary
    /// (the `compact()` function). Article-2-era shape.
    #[default]
    Narrative,
    /// Tier-2 (#352 Step 4) — structured-slot fact extraction via
    /// `structured_compact()` with JSON-mode + typed schema +
    /// SYSTEM-role markdown replacement message.
    StructuredSlot,
}

impl CompactionStrategy {
    /// Parse from the kebab-case CLI flag value.
    /// `Err(s)` on unknown values so the runtime exits with a clear
    /// message instead of silently falling back.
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

/// (#2808) The two context windows compaction needs, as NAMED fields.
///
/// They are both `Option<u32>`, they sit next to each other, and they mean
/// very different things: one is the model producing the conversation, the
/// other is the small model asked to summarize it. Passing the primary's
/// where the compactor's belongs is exactly the defect #2808 is about, and
/// as two positional arguments nothing would have caught it.
///
/// NAMED FIELDS WERE NOT ENOUGH (round-2 merge gate). An earlier revision of
/// this doc claimed the mistake "has to be written out loud" — it was written
/// out loud, by swapping the two field values at the one production
/// construction site, and the whole suite plus clippy stayed green. Legibility
/// in review is not structure. The two windows are now DISTINCT TYPES, so the
/// swap is a compile error rather than a claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrimaryWindow(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactorWindow(pub u32);

#[derive(Debug, Clone, Copy, Default)]
pub struct CompactionWindows {
    /// The PRIMARY model's `n_ctx`. Consulted for the trigger only.
    pub primary: Option<PrimaryWindow>,
    /// The COMPACTOR's own `n_ctx`. Bounds what compaction may SEND.
    pub compactor: Option<CompactorWindow>,
}

#[derive(Debug, Clone)]
pub struct CompactionConfig {
    /// Absolute token threshold. When `latest_prompt_tokens` reaches
    /// this, compaction fires. Set to the typed
    /// `profile.runtime.compaction.threshold_tokens` or the default.
    pub threshold_tokens: u32,
    /// Compactor model id (e.g. `darkmux:qwen3-4b-instruct-2507`) — the
    /// identifier the HOST already ensured resident (`--compactor-model`).
    /// `None` when the host passed no flag at all, which means the host's
    /// `internal.utility` binding was unset and it therefore loaded and
    /// namespaced NOTHING for this dispatch (#2571). Pre-#2571 this field
    /// was a bare `String` that silently fell back to
    /// [`DEFAULT_COMPACTOR_MODEL`] in that case, so the runtime addressed a
    /// darkmux-namespaced identifier the host never loaded — a resident
    /// instance from an EARLIER dispatch would silently answer at whatever
    /// context IT was loaded at, or, absent one, LMStudio would return a
    /// flat "model not found" (an identifier can't be JIT-loaded, unlike a
    /// bare key). `needs_compaction` now treats `None` as "compaction is
    /// off for this dispatch."
    ///
    /// **This is NOT the same degraded mode a failed compactor LOAD
    /// produces.** `ensure_utility_resident`'s own doc (`dispatch_internal.
    /// rs`) is explicit that since #2536 a failed load no longer degrades
    /// gracefully: the wire carries the darkmux identifier regardless, so
    /// the dispatch DIES at its first compaction, hours in, with a warning
    /// that says exactly that. `compactor_model: None` is a DIFFERENT,
    /// genuinely new degraded mode chosen here — compaction never attempts
    /// at all, and the dispatch completes (or overflows) instead of dying
    /// mid-run. Disclosed to the operator via
    /// [`compactor_disclosure_message`] rather than argued as precedent
    /// this codebase already established.
    pub compactor_model: Option<String>,
    /// Which compactor implementation runs when the trigger fires.
    /// Operator opts into tier-2 by setting
    /// `profile.runtime.compaction.strategy: "structured-slot"` (host
    /// plumbs via `--compact-strategy` CLI flag). Default Narrative
    /// preserves pre-T2-C behavior.
    pub strategy: CompactionStrategy,
    /// Optional fraction-of-context-window trigger (0.1-0.9 per
    /// openclaw's range). When set AND `context_window` is also set,
    /// compaction fires when `latest_prompt_tokens >= context_window *
    /// threshold_ratio` — independent of `threshold_tokens`.
    /// Either trigger fires first wins.
    ///
    /// Mirrors openclaw's `agents.defaults.compaction.maxHistoryShare`
    /// (operator passthrough field in #357 `extras` map). The formula
    /// trigger is the load-bearing answer to operator's #368 critique:
    /// "absolute tokens is brittle — fractions adapt across loads."
    pub threshold_ratio: Option<f32>,
    /// Loaded model's context window in tokens (e.g. 101000 for the
    /// `balanced` profile's D primary). Needed to compute the
    /// `threshold_ratio` formula trigger. Host derives from the
    /// active profile's primary model `n_ctx`. `None` disables the
    /// formula trigger entirely (back-compat / absolute-only mode).
    pub context_window: Option<u32>,
    /// (#2808) The window the COMPACTOR loads at — its own declared `n_ctx`,
    /// or the primary's as a named fallback. Distinct from `context_window`
    /// above, which is the PRIMARY's and is consulted only for the trigger.
    ///
    /// This is the bound on what compaction may SEND. Without it the excerpt
    /// is bounded by nothing at all: `compact()` renders the whole middle and
    /// posts it, so a 32,000-token primary paired with a 16,000-token
    /// compactor — the small-dedicated-compactor pairing this project's own
    /// docs recommend — refuses every compaction with HTTP 400 once the
    /// thread outgrows the compactor. Measured: 69 consecutive refusals, zero
    /// successes, thread running away to 49,000 against a 32,000 window.
    ///
    /// `None` means the host did not resolve one; the excerpt is then
    /// unbounded exactly as before, rather than guessing a window.
    pub compactor_context_window: Option<u32>,
    /// (#377) Escalation bound: after this many compactions, the
    /// runtime bails with `TerminalReason::EscalationTriggered`
    /// (reason `CompactionLimitReached`) instead of continuing the
    /// agent loop. The KISS-doubled answer from Beat 44 closure:
    /// *bound the cost and escalate past the bound*. Past this
    /// threshold, frontier-tier picks up the salvageable work via the
    /// `darkmux-escalation-handler` skill — the operator-explicit
    /// hand-off point for "local-tier has done what it can; time for
    /// frontier." `None` disables (back-compat / no bound).
    pub bail_after_compactions: Option<u32>,
    /// (#383) Operator-tunable text appended to the compactor's
    /// system prompt at compaction time. When `Some`, the runtime
    /// appends it to the base structured-compactor system prompt so
    /// the compactor model receives operator guidance for slot
    /// population. When `None`, behavior is unchanged from pre-#383.
    ///
    /// Plumbed via `--compactor-custom-instructions` CLI flag from
    /// the host's `profile.runtime.compaction.custom_instructions`
    /// (typed field, schema-isolation doctrine: no extras fallback).
    pub custom_instructions: Option<String>,
}

impl CompactionConfig {
    /// Resolve a CompactionConfig from optional explicit overrides.
    /// `None` for any field uses the corresponding default (or
    /// disables the optional trigger). Production callers
    /// (`runtime/src/lib.rs`) construct via
    /// `from_overrides_with_bail_and_custom` directly so they can
    /// thread the (#377) bail bound and (#383) custom instructions;
    /// this shorter form is kept for test ergonomics where those
    /// extra fields aren't relevant.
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
            // (#2808) The compactor's window is resolved at dispatch time by
            // the host, not derivable from these overrides.
            CompactionWindows { primary: context_window.map(PrimaryWindow), compactor: None },
            strategy,
            None,
            None,
        )
    }

    /// Construct a config that disables compaction by configuration —
    /// `threshold_tokens: u32::MAX`, no formula trigger, no
    /// `context_window`, and (#2571) `compactor_model: None`, itself now
    /// sufficient on its own to keep `needs_compaction` always false. The
    /// threshold/window belt is kept alongside the identifier suspenders
    /// deliberately: this helper's whole job is "any config; compaction
    /// isn't the point of this test," so it stays disabled by every
    /// mechanism `needs_compaction` has, not just the newest one.
    /// Test-scoped today: replaces the pre-#482 `Default::default()`
    /// for tests that want "any config; compaction isn't the point of
    /// this test." Lift the `#[cfg(test)]` gate if a production
    /// caller ever needs to disable compaction by explicit
    /// declaration; until then, keeping it test-scoped avoids a
    /// public API for a "we picked u32::MAX" semantic.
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

    /// (#2571) `never_compact()`'s exact shape, except `compactor_model` is
    /// `Some(DEFAULT_COMPACTOR_MODEL)` instead of `None` — for tests that
    /// call [`compact`] / [`structured_compact`] DIRECTLY against a mock
    /// server, bypassing `needs_compaction()`'s own gate entirely. Those
    /// tests need a real wire model (the request has to go SOMEWHERE for
    /// the mock to answer); `never_compact()` itself now deliberately
    /// can't supply one, since `None` is exactly the state #2571 fixed
    /// `compact`/`structured_compact` to refuse. The disabled threshold/
    /// window fields are irrelevant once a caller bypasses
    /// `needs_compaction`, but kept for consistency with `never_compact()`.
    #[cfg(test)]
    pub fn never_compact_with_model() -> Self {
        Self { compactor_model: Some(DEFAULT_COMPACTOR_MODEL.to_string()), ..Self::never_compact() }
    }

    /// Full override constructor with custom_instructions. All fields
    /// accept `Option` — `None` uses defaults (or disables optional
    /// triggers), EXCEPT `compactor_model` (#2571): `None` there is not a
    /// default to fill in, it is the host's own report that it loaded
    /// nothing for this dispatch (`internal.utility` unset, so
    /// `apply_utility_model` never touched `compactor_model` and the
    /// residency block never ran — see `dispatch.rs`/`dispatch_internal.rs`).
    /// Silently substituting [`DEFAULT_COMPACTOR_MODEL`] here would address
    /// an identifier the host never ensured resident — the exact #1135
    /// shape #2240/#2536 closed for the other two dispatch-wire sites, one
    /// binding over. This is the host's choice point.
    pub fn from_overrides_with_bail_and_custom(
        threshold_tokens: Option<u32>,
        compactor_model: Option<String>,
        threshold_ratio: Option<f32>,
        windows: CompactionWindows,
        strategy: Option<CompactionStrategy>,
        bail_after_compactions: Option<u32>,
        custom_instructions: Option<String>,
    ) -> Self {
        // (#482) Resolve the absolute threshold. Precedence:
        //   1. Explicit `threshold_tokens` from the operator — sovereign.
        //   2. Explicit `threshold_ratio` + known `context_window` →
        //      formula value (keeps absolute in sync with formula so
        //      `needs_compaction`'s "either fires first" semantic
        //      is unchanged).
        //   3. Window known but neither explicit threshold set → apply
        //      `DEFAULT_THRESHOLD_RATIO` against the window — the
        //      standard host path post-#482; scales with the loaded
        //      model instead of hardcoding a value regardless of
        //      envelope.
        //   4. Nothing known → panic. There is no principled default
        //      for "compact at N tokens" when N is uncorrelated with
        //      the model's actual envelope. The CLI-level
        //      `validate_compaction_cli_inputs` is the public contract
        //      that rejects this combination at startup; the panic
        //      here is defense-in-depth for direct callers that
        //      bypass the validator.
        let context_window = windows.primary.map(|w| w.0);
        let compactor_context_window = windows.compactor.map(|w| w.0);
        let resolved_threshold_tokens = match (threshold_tokens, threshold_ratio, context_window) {
            (Some(t), _, _) => t,
            (None, Some(r), Some(w)) => ((w as f32) * r).floor() as u32,
            (None, None, Some(w)) => ((w as f32) * DEFAULT_THRESHOLD_RATIO).floor() as u32,
            // `context_window` is None AND no explicit absolute — covers both
            // (None, None, None) and (None, Some(_), None). The latter is also
            // a misuse: ratio with no window can't fire the formula trigger
            // either, so the runtime is left with no path to compact.
            (None, _, None) => panic!(
                "CompactionConfig::from_overrides_with_bail_and_custom: no principled default \
                 — context_window is None AND no explicit threshold_tokens was supplied. \
                 Call `validate_compaction_cli_inputs` first, or supply an explicit threshold \
                 or context_window (#482)."
            ),
        };
        Self {
            threshold_tokens: resolved_threshold_tokens,
            // (#2571) No fallback: `None` means the host loaded no
            // compactor for this dispatch, and `needs_compaction` (below)
            // now treats that as compaction being off, not as license to
            // invent a model id to address.
            compactor_model,
            compactor_context_window,
            threshold_ratio,
            context_window,
            strategy: strategy.unwrap_or_default(),
            bail_after_compactions,
            custom_instructions,
        }
    }

    /// Compute the formula-trigger threshold in tokens, if both
    /// `threshold_ratio` and `context_window` are configured.
    /// Returns `None` when the formula trigger is disabled (either
    /// input absent). The result is the prompt-token level at which
    /// the formula trigger would fire.
    /// (#2793) The occupancy at which `needs_compaction` will fire — the
    /// LOWER of the two independent triggers, since either one firing is
    /// enough.
    ///
    /// Exposed so the loop can answer a question neither trigger can answer
    /// alone: did the compaction that just ran get the thread BELOW the line
    /// that summoned it? When it did not, the next turn compacts again on
    /// the same thread, and the turn after that, with the compactor paid
    /// every time. That is a distinct, nameable state rather than a slow
    /// one, and the operator cannot see it from either number in isolation.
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

/// (MUST FIX 1, #2571 follow-up) The operator-facing disclosure a dispatch
/// owes at startup when it is about to run with NO compactor bound but a
/// real compaction trigger configured — either a context window (the
/// formula/window-derived trigger) or an absolute
/// `--compact-threshold-tokens` (which needs no window at all; the
/// original version of this function gated on `context_window` alone and
/// left exactly that threshold-only mode silent — a dispatch configured
/// that way is precisely the long dispatch that WOULD have compacted and
/// now silently doesn't). Before this, an unset `internal.utility` binding
/// produced no disclosure anywhere — no message, no trajectory event, no
/// flow record, no envelope field — so a zero compaction count read
/// identically to "never needed one." A long dispatch would run its
/// transcript up against the primary model's context with only the
/// last-resort pre-send bound (#2792) between it and overflow, silently: no
/// soft trim since #3202, and nothing else in the runtime to catch it.
///
/// Pure so `lib.rs`'s actual `eprintln!` is testable without capturing
/// stderr — call sites just print whatever this returns. `None` only when
/// compaction IS configured (`compactor_model` is `Some`, nothing to warn
/// about) — by the time production code reaches this function,
/// `CompactionConfig::from_overrides_with_bail_and_custom` has already
/// guaranteed a real trigger exists (either `context_window` or an
/// explicit `threshold_tokens`; the constructor panics otherwise), so
/// there is no "nothing was ever going to trigger" case left to stay
/// silent for.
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

/// (#482) CLI-input validation called from the runtime's `run`
/// entrypoint before constructing a `CompactionConfig`. The contract:
/// the runtime needs ONE of
///   - `--context-window N` (loaded model's `n_ctx`; the host derives
///     this from the active profile's primary model), or
///   - `--compact-threshold-tokens N` (operator's explicit absolute
///     trigger).
///
/// Without at least one, there's no principled basis for a default —
/// pre-#482 the runtime silently fell through to a hardcoded 60K,
/// which broke on small models (never fires under a 32K window) and
/// was pathological on large ones (fires at 6% of a 1M window).
/// Loud-fail here surfaces the misconfiguration at startup rather than
/// silently mistuning every compaction decision downstream.
///
/// On the standard host path (`darkmux dispatch`,
/// `darkmux lab run`) the host always supplies `--context-window` from
/// the primary model's `n_ctx`, so this check never fires. It catches
/// the runtime being invoked without the host (direct `docker run`,
/// non-darkmux harness) or against a profile that's missing a Primary
/// model.
///
/// Additionally rejects `--compact-threshold-ratio` without
/// `--context-window`: the formula trigger requires both, and the
/// operator-supplied ratio is meaningless on its own. Catching it
/// here gives a targeted operator-actionable message; the constructor
/// would otherwise panic on the same combination with a less helpful
/// stack-traced abort.
///
/// Returns `Err(msg)` with an operator-actionable message when the
/// contract is violated; `Ok(())` otherwise.
pub fn validate_compaction_cli_inputs(
    threshold_tokens: Option<u32>,
    threshold_ratio: Option<f32>,
    context_window: Option<u32>,
) -> std::result::Result<(), String> {
    // Ratio supplied without a window — the formula trigger needs both,
    // and there's no principled fallback for "ratio-of-unknown".
    // Checked first because the (None, Some(_), None) case would
    // otherwise also fail the broader check below with a less
    // targeted message.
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

/// Decide whether the conversation needs compaction before the next
/// chat() call. True when:
/// - A compactor is actually configured (#2571 — `cfg.compactor_model` is
///   `Some`; see that field's doc), AND
/// - `latest_prompt_tokens` crossed the configured threshold (the most
///   recent request's input was big), AND
/// - The conversation is long enough that middle-replace has
///   something meaningful to replace (head + 1 middle + tail).
///
/// (#2571) The `compactor_model` gate is UNCONDITIONAL — checked
/// regardless of either token trigger's own state — so a profile that
/// happens to set an explicit `threshold_ratio`/`context_window` (which
/// the host derives from the profile's default model regardless of
/// whether a compactor is bound) can never trip the formula trigger into
/// calling [`compact`] / [`structured_compact`] with nothing to address.
/// `compact`/`structured_compact` both trust this gate: a caller invoking
/// either directly without checking `needs_compaction` first gets a loud
/// `Err` from them, never a silent default. (The gate is written FIRST in
/// the function body below for readability, not because ordering is
/// load-bearing — every branch below it already returns `false` on its
/// own inputs and none of them returns `true` early, so nothing here is
/// pinned by a test that would catch the gate moving later; only its
/// unconditional presence is.)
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
    // Two independent triggers; either fires first wins.
    let absolute_tripped = latest_prompt_tokens >= cfg.threshold_tokens;
    let formula_tripped = cfg
        .formula_trigger_tokens()
        .is_some_and(|t| latest_prompt_tokens >= t);
    absolute_tripped || formula_tripped
}

/// Sanity-check: middle-replace needs `head + 1 middle + tail`
/// messages to have something meaningful to replace. The compact()
/// pre-flight uses this independently of any token threshold.
fn conversation_long_enough_to_compact(message_count: usize) -> bool {
    message_count >= MIN_MESSAGES_TO_COMPACT
}

/// (#2792) The shortest conversation compaction can act on at all: the
/// preserved head, at least one middle message to replace, and the preserved
/// tail. DERIVED from the two `PRESERVE_*` constants rather than restated, so
/// a change to either cannot leave this behind.
///
/// Private: the operator-facing consumer that justified making this public
/// was the over-window diagnostic, cut from this PR (see the #2792 follow-up).
/// Kept as a named derivation rather than inlined, because
/// `conversation_long_enough_to_compact` reads better against a name.
const MIN_MESSAGES_TO_COMPACT: usize = PRESERVE_HEAD + 1 + PRESERVE_TAIL;

/// Snap the middle-replace boundaries off any tool-call/tool-result group
/// they would otherwise split, growing the summarized middle outward on
/// either side as needed.
///
/// The default boundaries (`PRESERVE_HEAD` head, `PRESERVE_TAIL` tail) are
/// raw indices with no knowledge of tool-call grouping. Two ways they can
/// split a group and produce a sequence the chat API rejects with HTTP 400
/// on the next request:
///
/// - **Tail begins on a tool-result** whose parent assistant is in the
///   replaced middle: after the splice the preserved tail leads with a
///   `role:"tool"` message that has no preceding assistant `tool_calls`
///   (an orphaned tool-result). Absorb those leading tool-results into the
///   middle so they get summarized alongside their parent.
/// - **Head ends on an assistant carrying `tool_calls`** whose results are
///   in the replaced middle: the preserved head then ends with a dangling
///   tool-call and no following tool responses. Absorb that assistant into
///   the middle too.
///
/// Both adjustments only ever GROW the middle (start can decrease, end can
/// increase), so the middle stays non-empty given the length pre-flight.
/// In the edge case where the recent tail is entirely tool-results (an
/// assistant made >= PRESERVE_TAIL parallel calls sitting at the tail), the
/// tail loop can extend `end` to `n`, folding the whole tail into the summary:
/// graceful degradation (the summary preserves what tools returned) and the
/// only correct alternative to the 400.
/// A conversation with clean boundaries is unchanged (the loops are no-ops).
fn snap_boundaries_off_tool_groups(
    messages: &[Message],
    mut start: usize,
    mut end: usize,
) -> (usize, usize) {
    let n = messages.len();
    // Tail side: pull leading tool-results into the summarized middle.
    while end < n && messages[end].role == "tool" {
        end += 1;
    }
    // Head side: pull a trailing assistant-with-tool_calls into the middle.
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

/// Apply middle-replace compaction in-place on `messages`.
///
/// Sends `messages[PRESERVE_HEAD .. n - PRESERVE_TAIL]` to the
/// compactor model with a "summarize this excerpt" prompt, then
/// replaces that slice with a single synthetic user message
/// containing the summary tagged `[compacted:<generation>]`. Returns the
/// inserted summary message's char count (#885), so the caller reports the
/// true length rather than guessing it from a fixed `messages` index.
pub fn compact(
    client: &LmStudioClient,
    messages: &mut Vec<Message>,
    generation: u32,
    cfg: &CompactionConfig,
    calls: &mut Vec<CompactorCall>,
) -> Result<usize> {
    // (#2571) `needs_compaction` is the ONLY gate every production caller
    // checks before calling this, and it now refuses whenever
    // `cfg.compactor_model` is `None`. This is defense-in-depth for any
    // caller that skips that gate: a loud typed error, never a silent
    // fallback to an identifier the host never loaded.
    let compactor_model = cfg.compactor_model.clone().ok_or_else(|| {
        anyhow!(
            "compact() called with no compactor configured (CompactionConfig.compactor_model \
             is None) — the caller must check needs_compaction() first, which now returns \
             false in this case rather than letting compact() invent a model to address (#2571)"
        )
    })?;
    let n = messages.len();
    if !conversation_long_enough_to_compact(n) {
        return Err(anyhow!(
            "conversation too short to compact: {n} messages \
             (need >= {} for middle-replace)",
            PRESERVE_HEAD + 1 + PRESERVE_TAIL
        ));
    }

    // Snap the raw head/tail boundaries off any tool-call group they'd
    // split, so the preserved tail never leads with an orphaned tool-result
    // (which the next chat() request rejects with HTTP 400).
    let (middle_start, middle_end) =
        snap_boundaries_off_tool_groups(messages, PRESERVE_HEAD, n - PRESERVE_TAIL);
    let middle_count = middle_end - middle_start;

    let mut middle_messages: Vec<Message> = messages[middle_start..middle_end].to_vec();

    let compactor_system = Message::system(NARRATIVE_COMPACTOR_SYSTEM_PROMPT);
    // (#2808, round 2) MEASURE the framing rather than reserving a constant
    // for it: build the real user message with an EMPTY excerpt and add the
    // system prompt. This cannot drift from what is actually sent.
    let framing_chars = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_user_message("").len();

    // (#2808) Size the excerpt to the model that has to READ it, not to the
    // primary's window — and not, as before, to nothing at all.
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
    // (#2808 round-2 merge gate) THE REDUCTION GUARD MEASURES AGAINST THE
    // SPAN BEING REPLACED, not against the elided excerpt the compactor read.
    // `middle_rendered` is now post-elision, so using it as #1389's
    // denominator compares the summary to a fraction of what it replaces and
    // refuses a compaction that would have succeeded. Measured: one 45 KB
    // tool result, 16,000-token compactor — `None` installed 6,014 chars,
    // `Some(16000)` refused with "shrank by less than 20% (612 -> 6014)".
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
         (preserving {PRESERVE_HEAD} head + {PRESERVE_TAIL} tail)"
    );

    // (#1389 mechanism 2) Retry-within-budget on a degenerate summary. The
    // narrative path was single-shot pre-#1389: whatever the compactor
    // returned got installed. Now a summary that is empty / near-empty after
    // sanitizing is retried ONCE (transient sampling noise), then escalated
    // via Err rather than installed. This mirrors the structured path's
    // retry-then-fail contract; the Err propagates through `run_loop`'s `?`
    // to the dispatch's existing error envelope (no garbage summary is ever
    // spliced in).
    const MAX_NARRATIVE_ATTEMPTS: u32 = 2;
    let mut attempt: u32 = 0;
    let summary = loop {
        attempt += 1;
        let response = client.chat(&request)?;
        calls.push(CompactorCall::from_response(generation, &request, &response));
        let raw = response
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
            .ok_or_else(|| anyhow!("compactor model returned no content"))?;
        // (#1389 mechanism 1) Sanitize BEFORE the floor check so the floor
        // measures the exact text that would be installed, and so no code
        // path can splice unsanitized text into the rebuilt context. Note
        // the ordering is NOT a floor-strictness play: sanitizing ADDS ZWSP
        // chars (which `trim` keeps), marginally inflating the char count
        // TOWARD passing the floor — an accepted, negligible bias (a summary
        // within a few ZWSPs of the floor is degenerate either way).
        let cleaned = sanitize_compactor_summary(&raw);
        if is_degenerate_summary(&cleaned) {
            if attempt < MAX_NARRATIVE_ATTEMPTS {
                eprintln!(
                    "darkmux-runtime: compaction #{generation} attempt {attempt} produced a \
                     degenerate summary ({} chars < {MIN_SUMMARY_CHARS}-char floor) — retrying once (#1389)",
                    cleaned.trim().chars().count()
                );
                continue;
            }
            return Err(anyhow!(
                "compaction #{generation} produced a degenerate summary below the \
                 {MIN_SUMMARY_CHARS}-char floor after {attempt} attempt(s); not installing it \
                 as rebuilt context — escalating instead (#1389)"
            ));
        }
        break cleaned;
    };

    eprintln!(
        "darkmux-runtime: compaction #{generation} — summary {} chars",
        summary.len()
    );

    // (#885) Return the inserted summary message's char count directly so
    // the caller's observability event reports its true length instead of
    // guessing it from a fixed `messages` index (which silently misreports
    // if PRESERVE_HEAD ever changes).
    let replacement_content = format!("[compacted:{generation}] {summary}");

    // (#1389 mechanism 3) Min-reduction guard. If the summary barely shrank
    // the middle it replaces, discard it and escalate rather than looping
    // another pass on the same input (re-summarizing identical input yields a
    // same-size result — a wasted call). `messages` is untouched at this
    // point, so the Err leaves the conversation intact for the caller's
    // error path.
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
    messages.splice(middle_start..middle_end, std::iter::once(replacement));

    Ok(summary_chars)
}

/// (#372 T2-B) Tier-2 compaction: structured-slot fact extraction.
///
/// Same input contract as [`compact`] (the narrative shape today's
/// runtime uses by default) — `messages` is mutated in place, with
/// the middle slice REPLACED by a single synthetic SYSTEM-role
/// message carrying a labeled-markdown rendering of the parsed
/// structured output. Returns `(StructuredCompactionOutput, summary_chars)`:
/// the first is what T2-C persists to
/// `<sandbox>/.darkmux-runtime/compaction-<gen>.json`, the second is the
/// inserted summary's char count for the caller's observability event (#885).
///
/// Strategy:
/// 1. JSON-mode chat request to `cfg.compactor_model` with system
///    prompt describing the v0.1 schema.
/// 2. Parse `choices[0].message.content` as `StructuredCompactionOutput`.
/// 3. On parse failure: retry ONCE with the same request. Per #354 Q2
///    (typed-output is the SLM strength regime), a single retry
///    handles transient sampling noise; two failures means the
///    compactor model isn't capable of the schema and the operator
///    should know.
/// 4. On second failure: return Err with the parse error. T2-C may
///    later wrap this in a bail-and-reframe path (#352 Step 6); for
///    now the caller in loop_runner sees the error and the dispatch
///    fails — better than silent corruption.
/// 5. Apply per-slot soft caps (defaults from
///    `default_slot_caps_v0_1()`).
/// 6. Render to markdown via `render_structured_output_as_markdown`.
/// 7. Splice middle messages with the synthetic system message.
///
/// **Messages NOT mutated on error** — the splice happens AFTER the
/// successful parse + render so a failed compaction leaves the
/// conversation intact for the caller's error-handling path (e.g.,
/// retry with narrative, surface to operator).
pub fn structured_compact(
    client: &LmStudioClient,
    messages: &mut Vec<Message>,
    generation: u32,
    cfg: &CompactionConfig,
    budget: Option<BudgetSnapshot>,
    calls: &mut Vec<CompactorCall>,
) -> Result<(StructuredCompactionOutput, usize)> {
    // (#2571) Same defense-in-depth gate `compact` applies — see its own
    // comment. `needs_compaction` already refuses to call either compactor
    // path when `cfg.compactor_model` is `None`; this is what a caller that
    // skips that gate hits instead of a silent fallback.
    let compactor_model = cfg.compactor_model.clone().ok_or_else(|| {
        anyhow!(
            "structured_compact() called with no compactor configured \
             (CompactionConfig.compactor_model is None) — the caller must check \
             needs_compaction() first, which now returns false in this case rather than \
             letting structured_compact() invent a model to address (#2571)"
        )
    })?;
    let n = messages.len();
    if !conversation_long_enough_to_compact(n) {
        return Err(anyhow!(
            "conversation too short to compact: {n} messages \
             (need >= {} for middle-replace)",
            PRESERVE_HEAD + 1 + PRESERVE_TAIL
        ));
    }

    // Snap the raw head/tail boundaries off any tool-call group they'd
    // split, so the preserved tail never leads with an orphaned tool-result
    // (which the next chat() request rejects with HTTP 400).
    let (middle_start, middle_end) =
        snap_boundaries_off_tool_groups(messages, PRESERVE_HEAD, n - PRESERVE_TAIL);
    let middle_count = middle_end - middle_start;

    let mut middle_messages: Vec<Message> = messages[middle_start..middle_end].to_vec();
    // (#2808 round-2 merge gate) THE COST OF THE SPAN BEING REPLACED, taken
    // BEFORE any elision. The must-shrink guard below compares the installed
    // markdown against this. Reading it after the elision compares the
    // replacement to a fraction of what it replaces, which refuses
    // compactions that would have succeeded — the same denominator defect the
    // narrative path had, one guard over.
    let middle_span_cost = occupancy_cost_of(&middle_messages);
    // (#2808, round 2) MEASURE the framing rather than reserving a constant
    // for it. Built from the REAL request builder with an EMPTY excerpt, so
    // it accounts for the slot schema AND the operator's unbounded
    // `custom_instructions`, and cannot drift from what is sent.
    let framing_chars = {
        let probe =
            build_structured_compaction_request(cfg, &compactor_model, generation, middle_count, "");
        probe
            .messages
            .iter()
            .map(|m| m.content.as_deref().map(str::len).unwrap_or(0))
            .sum::<usize>()
    };
    // (#2808) Size the excerpt to the model that has to READ it, not to the
    // primary's window — and not, as before, to nothing at all.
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
         summarizing {middle_count} middle messages (preserving {PRESERVE_HEAD} head + {PRESERVE_TAIL} tail)"
    );

    // Attempt 1.
    //
    // (#401 layer 1+2 note) Each `call_and_parse` now bundles
    // lexical-repair + schema-patch internally. So the retry below
    // is empirically near-useless for the truncation-class failure —
    // attempt 2 typically produces an identically-truncated output
    // and the patcher inserts the same defaults. Kept for variance
    // against transient HTTP / no-content failures (which the
    // recovery layers can't catch) per the #354 Q2 commitment.
    let parse_result_1 = call_and_parse(client, &request, generation, calls);
    let parsed = match parse_result_1 {
        Ok(out) => out,
        Err(e1) => {
            eprintln!(
                "darkmux-runtime: tier-2 compaction #{generation} attempt 1 failed: {e1} — retrying once"
            );
            // Attempt 2 — same request. Per #354 Q2 commitment: one
            // retry handles transient sampling noise; two failures
            // means the model genuinely can't produce the schema.
            // (#905) Acknowledged refinement: this retries on ANY attempt-1
            // failure, so a deterministic truncation pays a doomed 2nd
            // 4096-token call. Gating the retry on a transient-vs-deterministic
            // error kind would need `call_and_parse` to return a typed error;
            // deferred (the layer-1+2 repair above already salvages most
            // truncations, so the wasted call is rare in practice).
            call_and_parse(client, &request, generation, calls).map_err(|e2| {
                anyhow!("tier-2 compaction failed twice (attempt 1: {e1}; attempt 2: {e2})")
            })?
        }
    };

    eprintln!(
        "darkmux-runtime: tier-2 compaction #{generation} — parsed structured output \
         (schema={} gen={})",
        parsed.compaction_metadata.schema_version, parsed.compaction_metadata.generation
    );

    // Per-slot caps (#354 v0.1 table) are already applied: `call_and_parse`
    // caps before its content check (#3745). T2-C will plumb
    // operator-overrides via profile config.
    let mut capped = parsed;

    // (#439) Inject the budget snapshot into compaction_metadata so
    // the markdown render surfaces it to the model.
    if let Some(b) = budget {
        capped.compaction_metadata.turns_used = Some(b.turns_used);
        // (#457) max_turns and max_cumulative_completion_tokens are
        // now `Option<u32>` on the BudgetSnapshot — pass through
        // directly so the renderer's `if let (Some, Some)` check
        // correctly skips lines when the operator hasn't set a cap.
        capped.compaction_metadata.max_turns = b.max_turns;
        capped.compaction_metadata.cumulative_completion_tokens_used =
            Some(b.cumulative_completion_tokens_used);
        capped.compaction_metadata.max_cumulative_completion_tokens =
            b.max_cumulative_completion_tokens;
        capped.compaction_metadata.max_tokens_per_call = Some(b.max_tokens_per_call);
    }

    // (#1389 mechanism 1) Neutralize any structural delimiter a slot value
    // echoed (a code fence, a tool-call open marker, the narrative marker),
    // so the installed SYSTEM message can't prime the next turn into emitting
    // a fake block. Applied to the fully-rendered markdown: our own template
    // headers (`###`, `**`) aren't in the delimiter set, so only slot content
    // is touched.
    //
    // (#2793) The FLOOR stays deliberately unapplied here, for the reason
    // this comment has always given: a fixed char minimum would fight the
    // #401 parse -> lexical-repair -> schema-patch -> retry chain's
    // intentional partial-salvage, and would false-positive on the fixed
    // markdown boilerplate this path always emits.
    //
    // The MIN-REDUCTION check is a different question and is now applied
    // below. It was exempted alongside the floor, but the rationale above
    // only ever argued the floor's case: a reduction check says nothing
    // about whether output is degenerate, it says the replacement must be
    // smaller than what it replaces. The #401 chain does not address that,
    // and a partial salvage that is genuinely shorter passes it untouched —
    // only a replacement that FAILS TO SHRINK is refused.
    //
    // Measured on a real run (profile strategy `structured-slot`, the one
    // the shipped `balanced` / `deep` profiles use): 2 of 8 compactions grew
    // the thread instead of shrinking it — 17,592 -> 18,570 and
    // 25,410 -> 28,452 tokens. Each cost a compactor call, replaced real
    // messages with a lossy summary, AND raised occupancy, which guarantees
    // the next turn compacts too. That is the compaction loop
    // `MIN_REDUCTION_RATIO`'s own doc warns about, reached by the one path
    // the guard was not watching.
    let markdown = sanitize_compactor_summary(&render_structured_output_as_markdown(
        &capped,
        middle_count,
    ));
    // Build the synthetic SYSTEM-role replacement message. Per #354
    // Q3: system-message attention bias keeps the compacted state
    // load-bearing across subsequent turns. The conversation holds it as
    // `system`; it sits after the leading system run, so on the wire both
    // dialects send it as a `user` message with the same text
    // (`lmstudio::late_system_notes_as_user`, `messages_dialect::conversation`):
    // Qwen3.5-family templates refuse a system message there.
    // (#885) Capture the rendered summary's char count before `markdown`
    // moves into the synthetic message, so the caller reports its true
    // length rather than reading a fixed `messages` index.
    // (#2793) Refuse a replacement that would GROW the thread.
    //
    // This deliberately does NOT reuse the narrative path's
    // `insufficient_reduction` / `MIN_REDUCTION_RATIO`, and an earlier
    // revision of this fix that did was wrong. The two paths' numerators are
    // not the same kind of string: the narrative replacement carries 14
    // chars of non-summary framing (`[compacted:N] `), while this path's
    // rendered markdown carries ~661 — of which ~585 is the #439 BUDGET
    // BLOCK, pacing text emitted for the model and not a summary of
    // anything. Charging the compactor for it turned a nominal 20% bar into
    // `20% + 661/M`: 53% at a 2,000-char middle, 42% at 3,000. Identical
    // summary content was accepted on the narrative path (31.2% reduction)
    // and refused here (9.3%) — so "the same threshold" was the opposite of
    // what the code did.
    //
    // Worse, the budget block renders only when `max_turns` is set, so an
    // unrelated operator knob silently moved the threshold: the same thread
    // and the same compactor could pass or fail on whether a turn cap was
    // configured. That fails "the operator never has to wonder where a
    // decision came from".
    //
    // The rule that survives all of it: the installed artifact must cost
    // LESS than what it replaces, measured on the SAME ruler the rest of the
    // runtime uses (`occupancy_cost_of`, which mirrors
    // `loop_runner::measure_request_context`). `markdown` IS the message
    // spliced in, so if its cost is not lower the thread grows — never worth
    // a compactor call, a lossy replacement, and higher occupancy.
    //
    // A second revision of this guard compared `markdown` against
    // `middle_rendered`, the excerpt built for the compactor's PROMPT. That
    // render carries role prefixes, tool-call lines and separators that never
    // enter the thread, so it overstates the middle by 16-31% on tool-bearing
    // threads — slack that let a replacement growing the thread by 669 chars
    // through. Comparing a cost against a render is the same mistake as
    // comparing two differently-framed strings, one revision on.
    //
    // WHAT THIS STILL DOES NOT DO, stated because the previous revision of
    // this comment claimed otherwise and was wrong: it is NOT immune to the
    // renderer. `render_structured_output_as_markdown` emits a fixed floor
    // even with empty slots — measured 76 chars without a budget block and
    // 656 with one — so a middle cheaper than that floor can never be
    // replaced, and `runtime.max_turns` moves the floor by 8.6x because the
    // #439 budget block renders only when a turn cap is set. That coupling is
    // narrowed, not removed: the affected band is now middles below ~712
    // chars rather than every middle. It is left in rather than papered over
    // because the budget block is REAL installed cost — refusing to grow the
    // thread for it is the correct call.
    //
    // and because a refusal here is a RECORDED SKIP rather than a dead
    // dispatch: both call sites in `loop_runner.rs` match on the result and
    // emit `compaction.skipped`, leaving the conversation untouched (#2792,
    // merged). So a turn cap makes small-middle compactions less likely to
    // HELP; it cannot make them fatal.
    //
    // That ordering was load-bearing and is recorded because an earlier
    // revision of this comment asserted the skip behavior while the tree
    // still propagated with `?` — before #2792 landed, this band was a
    // dispatch-killing band, and merging this first would have shipped
    // exactly that.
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
    messages.splice(middle_start..middle_end, std::iter::once(replacement));

    Ok((capped, summary_chars))
}

/// (#381 Independence S1) Build the user message sent to the compactor
/// model. Extracted from `structured_compact()` so snapshot tests can
/// pin the template independently of the live LMStudio call path.
/// Behavior unchanged from the prior inline construction.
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

/// (#381 Independence S1) Build the full `ChatRequest` sent to the
/// compactor model. Extracted so snapshot tests can pin the wire shape
/// (model id, hyperparameters, response_format) independently of the
/// live LMStudio call path. Behavior unchanged from the prior inline
/// construction.
///
/// (#2571) `compactor_model` is now a separate, already-resolved `&str`
/// parameter rather than read from `cfg.compactor_model` (which is
/// `Option<String>`) — the caller (`structured_compact`) is the one place
/// that already unwrapped it, loudly, after checking it against `None`.
/// Everything else this function needs still comes from `cfg`.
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
        // (#375) Schema-enforced JSON via LMStudio's `json_schema`
        // response-format. LMStudio's API rejects `"type": "json_object"`
        // (OpenAI's generic-JSON mode) with `'response_format.type'
        // must be 'json_schema' or 'text'` — caught by Beat-40 tier-2
        // smoke. Switching to `json_schema` is strictly BETTER: server
        // enforces shape, not just validity. #354 Q4 v0.1 was based on
        // an incorrect assumption about LMStudio's compat; this is the
        // correct surface.
        response_format: Some(structured_output_response_format_schema()),
    }
}

/// (#375) Build the `response_format` value for LMStudio's
/// `json_schema` constraint. Mirrors `StructuredCompactionOutput`'s
/// shape so the server enforces the schema at decode time — stricter
/// than OpenAI's generic `json_object` mode. Top-level
/// `additionalProperties: true` preserves the forward-compat
/// tolerance for unknown fields (#354 Q5 — per-role extensions
/// deferred to v0.2 may emit fields the schema doesn't yet name).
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

/// (#372) System prompt the compactor sees in JSON-mode mode.
/// Names the v0.1 schema slots + the dot-notation cap table so the
/// model knows what shape + scale to produce.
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

/// (#383) Build the system prompt with operator-tunable custom
/// instructions appended. When `custom_instructions` is `Some`,
/// appends the operator's text after a section header. When `None`,
/// returns the base prompt unchanged (V0 baseline).
pub fn structured_compactor_system_prompt_with_custom(custom_instructions: Option<&str>) -> String {
    let mut prompt = structured_compactor_system_prompt().to_string();
    if let Some(custom) = custom_instructions {
        prompt.push_str("\n\nOperator guidance for slot population:\n");
        prompt.push_str(custom);
    }
    prompt
}

/// Helper: make the chat call, parse the assistant content as
/// StructuredCompactionOutput. Returns Err on HTTP failure, missing
/// content, JSON parse failure, or (#3745) a reply that parsed but carries
/// no summary content ([`carries_summary_content`]). Each is retried once by
/// `structured_compact` and then refused, which the loop records as
/// `compaction.skipped` with the thread untouched.
///
/// (#401) Two-layer recovery:
///
/// 1. **Lexical**: [`crate::json_repair::parse_with_repair`] terminates
///    unterminated strings + balances containers when the compactor
///    truncated mid-string with runaway `\n` escapes. Lossy at the
///    truncation point but produces a parseable Value.
///
/// 2. **Schema**: when the post-repair Value parses as JSON but is
///    missing required schema fields (typically `objective` — the
///    compactor empirically truncates mid-`active_files` before
///    emitting `objective`), [`patch_missing_required_fields`]
///    inserts safe defaults and re-deserializes. `truncation_patched`
///    is set on the metadata so downstream consumers can flag these
///    compactions for separate analysis.
///
/// Both layers preserve the structured-slot data shape — no narrative
/// fallback, no per-call data-shape branching. Operator's call: keeps
/// the persistence file (`compaction-N.json`), the replay surface,
/// and the methodology-research aggregations uniform.
fn call_and_parse(
    client: &LmStudioClient,
    request: &ChatRequest,
    generation: u32,
    calls: &mut Vec<CompactorCall>,
) -> Result<StructuredCompactionOutput> {
    let response = client.chat(request)?;
    calls.push(CompactorCall::from_response(generation, request, &response));
    let message = response
        .choices
        .into_iter()
        .next()
        .map(|c| c.message)
        .ok_or_else(|| anyhow!("compactor returned no choice"))?;
    let content = extract_compactor_content(message)?;
    let mut parsed = parse_compactor_response_content(&content)?;
    // Per-slot caps (#354 v0.1 table) are applied HERE, before the content
    // check, so the check reads each slot exactly as it will be installed: a
    // slot whose text starts past its byte cap is blank once capped (#3745).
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

/// (#3745) True when a parsed structured reply says something about the
/// conversation: at least one slot that [`rendered_slots`] marks as working
/// memory holds non-blank text the MODEL wrote. A reply that fails this is a
/// failed compaction, not a small one.
///
/// The slots come from the same enumeration the renderer walks, so a slot
/// added to the installed message is counted here unless it is declared not
/// to be working memory. Not counted: `phase_id` (rendered, but a label, not
/// a summary), `compaction_metadata` (provenance copied from the request, and
/// not a rendered slot), unknown extra keys (serde drops them), and an
/// `objective` equal to [`PATCHED_OBJECTIVE_SENTINEL`], which the #401 layer-2
/// patcher wrote, not the model. So `{}`, `{"summary":"ok"}` and a reply cut
/// right after `{"objective":"` all fail, while any partly filled reply (one
/// real slot, even with the rest patched in) passes: the #401 partial salvage
/// is kept, and no length floor is applied, for the reason `structured_compact`
/// gives for leaving the floor off this path.
fn carries_summary_content(out: &StructuredCompactionOutput) -> bool {
    rendered_slots(out)
        .into_iter()
        .filter(|slot| slot.working_memory)
        .filter_map(|slot| slot.text)
        .any(|text| text != PATCHED_OBJECTIVE_SENTINEL && !text.trim().is_empty())
}

pub(crate) fn parse_compactor_response_content(content: &str) -> Result<StructuredCompactionOutput> {
    // Layer 1: lexical repair via the generic json_repair module.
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

    // Layer 2: schema-level patch — fill in safe defaults for missing
    // required top-level fields. Empirically, when the compactor
    // truncates mid-`active_files`, only `objective` is missing; the
    // patcher is general enough to cover other required fields too.
    let (patched_value, was_patched) = patch_missing_required_fields(value);
    if was_patched {
        eprintln!(
            "darkmux-runtime: ⚙ compactor output patched — required schema fields were missing \
             after lexical repair (model truncated before emitting them); inserted defaults so \
             the partial compaction still lands. truncation_patched=true on metadata. (#401 layer 2)"
        );
    }

    // (#3112) Sorted first: which invalid field the error names follows the
    // object's order, which is the standalone build's in every build.
    let patched_value = crate::key_order::sorted(patched_value);
    let mut out = serde_json::from_value::<StructuredCompactionOutput>(patched_value).map_err(|e| {
        anyhow!(
            "parsing compactor JSON failed (even after repair + schema patch): {e} \
             — content: {content}"
        )
    })?;
    // (#3074) Two distinct flags, one per repair layer: `lexically_repaired`
    // (layer 1, a cut-off reply was balanced) and `truncation_patched`
    // (layer 2, missing required fields got defaults). A summary with a
    // defaulted `objective` and one with a cut optional slot are different
    // losses, so they must not read the same.
    if repaired {
        out.compaction_metadata.lexically_repaired = Some(true);
    }
    if was_patched {
        out.compaction_metadata.truncation_patched = Some(true);
    }
    Ok(out)
}

/// (#401 layer 2) The `objective` the patcher inserts when the model emitted
/// none. Model-facing: it is rendered into the installed summary, so its bytes
/// are unchanged from the literal it replaced.
const PATCHED_OBJECTIVE_SENTINEL: &str =
    "(compaction output truncated; objective slot not emitted by model)";

/// (#401 layer 2) Procedural patch for missing required schema fields
/// on a JSON Value that parses successfully but doesn't match
/// [`StructuredCompactionOutput`]'s typed shape.
///
/// Returns `(patched_value, was_patched)`. `was_patched=true` when at
/// least one field was inserted; the caller propagates this to the
/// metadata + stderr observability.
///
/// **Defaults inserted:**
/// - `objective` → sentinel string naming the truncation
/// - `current_truth` → empty object (sub-fields are all `Option`)
/// - `compaction_metadata` → minimal default (rarely missing —
///   compactor emits it first — but defensive)
/// - Sets `compaction_metadata.truncation_patched = true` when any
///   patching fired
///
/// Optional fields (`completed_decisions`, `errors_to_preserve`, etc.)
/// are not patched — absence is valid for those.
///
/// **Generation in defensive-metadata branch is 0**: when the
/// compactor's output omitted `compaction_metadata` ENTIRELY (rare —
/// model emits this slot first), the patcher inserts a default with
/// `generation: 0`. The runtime knows the real generation at the call
/// site but threading it through to the patcher would couple this
/// generic helper to request-side context. The `truncation_patched`
/// flag is the load-bearing signal for downstream consumers anyway;
/// the spurious `generation: 0` on the rare path is acceptable noise.
fn patch_missing_required_fields(mut value: serde_json::Value) -> (serde_json::Value, bool) {
    let mut was_patched = false;

    let Some(obj) = value.as_object_mut() else {
        // Top-level isn't an object — we can't patch; let the caller's
        // serde_json::from_value bubble the error.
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

    // Flag the metadata so downstream consumers see the marker.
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

/// (#376) Pull the structured-output JSON string out of a chat-
/// completion message, with a fallback to `reasoning_content` for
/// thinking-mode models. Qwen 3.x line, deepseek-r1, and other
/// thinking-mode utility candidates route their `<think>...</think>`
/// output into `reasoning_content` rather than `content`. When asked
/// for JSON-mode output via `response_format: json_schema`, those
/// models put the JSON THERE, leaving `content` empty (or `None`).
/// The narrative-compaction path doesn't hit this because it doesn't
/// enable response_format; tier-2 does.
fn extract_compactor_content(message: Message) -> Result<String> {
    let content = message.content.filter(|s| !s.is_empty());
    let reasoning = message.reasoning_content.filter(|s| !s.is_empty());
    content
        .or(reasoning)
        .ok_or_else(|| anyhow!("compactor returned no content or reasoning_content"))
}

/// (#372 T2-B) v0.1 per-slot character caps. T2-C plumbs
/// operator-overrides via CLI flag; until then this is the only
/// source the runtime consults. Single source of truth for the v0.1
/// commitments per #354.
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

/// (#372 T2-B) Apply per-slot soft character caps to a parsed
/// `StructuredCompactionOutput`. Caps are keyed by dot-notation slot
/// path (`objective`, `current_truth.active_files`, etc.); the
/// default set is provided by `default_slot_caps_v0_1`.
///
/// Truncation is a byte-prefix soft cap (full char-aware cap semantics are
/// tracked in #354). The cap is measured in bytes, but truncation is clamped
/// DOWN to the nearest char boundary: `String::truncate` PANICS if the cut
/// index splits a multibyte codepoint (#873), and slot content is the
/// compactor model's output — routinely multibyte (CJK / emoji / accents). So
/// the effective cut is `<= max` bytes, never mid-codepoint.
///
/// Slots without a defined cap are left untouched — operators who
/// haven't tuned them get the compactor's full output.
pub fn apply_slot_caps(
    out: &mut StructuredCompactionOutput,
    caps: &std::collections::BTreeMap<String, u32>,
) {
    fn cap(value: &mut String, max: usize) {
        if value.len() > max {
            // (#873) Clamp the byte cap down to a char boundary — truncating
            // mid-codepoint panics, and slot content can be multibyte.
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

/// (#372 T2-B) Render a `StructuredCompactionOutput` as the
/// labeled-markdown synthetic system message that REPLACES the
/// compacted middle messages in the agent's conversation. Per #354
/// Q3: system-message rendering plays to instruction-tuned models'
/// attention bias — they treat system messages as load-bearing
/// context, not as new user input requiring response.
///
/// Empty optional sections are SKIPPED entirely (no `(none)` noise);
/// `objective` always renders since it's a required slot. The header
/// names the count of compacted messages so the agent sees how much
/// conversation was condensed.
pub fn render_structured_output_as_markdown(
    out: &StructuredCompactionOutput,
    compacted_message_count: usize,
) -> String {
    let mut md = String::new();
    md.push_str(&format!(
        "### Working memory state (compacted from {compacted_message_count} earlier turns)\n\n"
    ));

    // (#439) Dispatch budget — surfaced only when the metadata
    // carries the snapshot. Pre-#439 metadata + budget-less callers
    // omit this block entirely (graceful). Phrasing is intentionally
    // neutral status ("X of N used") rather than urgency-laden to
    // avoid inducing premature wrap-up.
    //
    // (#442) Trailing reminder mirrors the budget-prompt section in
    // AUTONOMOUS_DISPATCH_PREAMBLE.md — the system-prompt explains
    // *what* the numbers mean and *how* to reason with them; the
    // in-compaction block is a compressed reminder so the framing is
    // reinforced at every compaction.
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

/// (#3745) One slot of a structured summary as the installed message shows it.
struct RenderedSlot<'a> {
    /// The bold label the slot renders under.
    heading: &'static str,
    /// The text follows the label on the same line (`**Label:** text`) rather
    /// than on the next one.
    inline: bool,
    /// Whether the slot carries working memory the model wrote. Only these
    /// count toward [`carries_summary_content`].
    working_memory: bool,
    /// `None` for an optional slot the reply left out; such a slot is not
    /// rendered.
    text: Option<&'a str>,
}

/// (#3745) Every slot the installed summary renders, in render order. The ONE
/// list both [`render_structured_output_as_markdown`] and
/// [`carries_summary_content`] read, so the guard cannot drift from what the
/// model is shown. A new slot goes here, and states whether it is working
/// memory.
fn rendered_slots(out: &StructuredCompactionOutput) -> [RenderedSlot<'_>; 9] {
    let truth = &out.current_truth;
    let slot = |heading, inline, working_memory, text| RenderedSlot { heading, inline, working_memory, text };
    [
        // Required: always rendered, even when empty.
        slot("Objective", true, true, Some(out.objective.as_str())),
        slot("Current truth — active files", false, true, truth.active_files.as_deref()),
        slot("Current truth — test outcomes", false, true, truth.test_outcomes.as_deref()),
        slot("Current truth — external state", false, true, truth.external_state.as_deref()),
        slot("Completed decisions", false, true, out.completed_decisions.as_deref()),
        slot("Errors to preserve", false, true, out.errors_to_preserve.as_deref()),
        slot("Next concrete actions", false, true, out.next_concrete_actions.as_deref()),
        slot("Verify criteria", true, true, out.verify_criteria.as_deref()),
        // A label naming the phase, not a summary of what happened in it.
        slot("Phase", true, false, out.phase_id.as_deref()),
    ]
}

/// Render a slice of messages as a plaintext excerpt the compactor
/// can read. Each message gets a `[role]:` prefix and tool_calls are
/// serialized in a human-readable form. Tool results are tagged with
/// the tool name.
/// (#2793 merge-gate) The occupancy cost of a set of messages, measured the
/// way the runtime measures it everywhere else.
///
/// This MUST stay identical to `loop_runner::measure_request_context`'s
/// accounting — `content` plus each tool call's `name` + `arguments`, and
/// nothing else. That function is the instrument behind `needs_compaction`'s
/// estimate and behind `trajectory.append_compaction`'s `tokens_before` /
/// `tokens_after`, so it is the ruler that produced the negative-reclaim rows
/// this fix exists to eliminate.
///
/// The first revision of the guard compared against
/// `render_messages_as_excerpt` instead. That render is built for the
/// COMPACTOR'S PROMPT: it adds `[role]: ` prefixes, `tool_call:` lines,
/// `(tool result for: ...)` markers and blank-line separators, none of which
/// ever enter the thread. It is therefore strictly larger than the cost, and
/// the difference was slack the guard silently allowed — measured at 16.7% on
/// a 20-message tool-bearing middle and 31.0% on a 40-message one, enough to
/// ACCEPT a replacement that grew the thread by 669 chars under
/// `measure_request_context`. Comparing a cost against a render is the same
/// class of mistake as comparing two differently-framed strings, which is
/// what the 20% ratio bar got wrong one revision earlier.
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

// ─── (#2808) Bounding the excerpt by the COMPACTOR's own window ──────────
//
// `compact()` renders the middle of the thread and posts it to the compactor.
// Nothing sized that against what the compactor can read, so the
// small-dedicated-compactor pairing this project's docs recommend — a 4B
// utility model beside a much larger primary — refused EVERY compaction with
// HTTP 400 once the thread outgrew it. Measured on the dogfood profile
// (32,000 primary / 16,000 compactor): 69 consecutive refusals, zero
// successes, and with compaction dead the thread ran away to 49,000.
//
// The failure was silent by construction: each refusal is a
// `compaction.skipped` record (non-fatal since #2797), so the dispatch keeps
// running and degrades instead of stopping.

/// The summary the compactor is asked to GENERATE. Its window has to hold
/// this alongside the excerpt.
///
/// Both compactor requests take their `max_tokens` FROM this constant rather
/// than repeating the literal. A comment saying "these must move together"
/// is not a mechanism; one definition is.
const COMPACTOR_OUTPUT_RESERVE_TOKENS: u32 = 4096;

// (Round-2 merge gate) A FLAT 512-token framing reserve used to live here,
// doc'd as "rounded generously upward". Measured: the structured path's system
// prompt plus wrapper is 1,321 characters with NO custom instructions — 480
// tokens on the ruler below, 94% of the reserve consumed before the operator
// writes a character. And `custom_instructions` is unbounded free text
// appended straight onto that system prompt, capped nowhere in the chain. A
// short paragraph of slot guidance put the assembled request over a
// 16,000-token window while this code reported `fits() == true` right up to
// the send: the exact HTTP 400 this fix exists to eliminate, re-introduced by
// the fix.
//
// So the framing is no longer estimated. Each call site builds its REAL
// request with an EMPTY excerpt and measures it, which cannot drift from what
// is actually sent, because it is the same builder.

/// Chars-per-token ruler for the excerpt.
///
/// Deliberately below chars/4, and for the same measured reason as the
/// pre-send bound's ruler: an agent transcript is tool results, tool-call
/// arguments and JSON, which tokenize near 2.9 characters per token, not the
/// ~3.9 of prose. Erring low here trims a little more than strictly needed;
/// erring high sends a request the compactor refuses outright.
const EXCERPT_CHARS_PER_TOKEN: f64 = 2.75;

/// Floor an individual tool-result body is elided to when the excerpt has to
/// shrink. Matches the pre-send bound's floor.
const EXCERPT_MIN_BODY_BYTES: usize = 512;

/// How many characters of rendered excerpt the compactor can actually read.
fn excerpt_budget_chars(compactor_window: u32, framing_chars: usize) -> usize {
    let usable_tokens = compactor_window.saturating_sub(COMPACTOR_OUTPUT_RESERVE_TOKENS);
    let usable_chars = (usable_tokens as f64 * EXCERPT_CHARS_PER_TOKEN) as usize;
    usable_chars.saturating_sub(framing_chars)
}

/// Content bytes of a message slice, on the basis `hard_trim_to_fit` counts.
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

/// What bounding the excerpt did, for the caller's message and records.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExcerptFit {
    pub(crate) window: u32,
    pub(crate) budget_chars: usize,
    /// The middle as it stood BEFORE any elision. This is the span the summary
    /// replaces in the thread, so it is the denominator the #1389
    /// min-reduction guard must use — not the elided excerpt the compactor
    /// happened to read. Measuring against the elided one turned a compaction
    /// that succeeded before this fix into a refusal (round-2 merge gate).
    pub(crate) before_chars: usize,
    pub(crate) after_chars: usize,
    pub(crate) results_trimmed: usize,
    /// Tool-CALL arguments elided, counted separately: calling one a "tool
    /// result" in the operator's message is simply wrong, and the combined
    /// count did exactly that.
    pub(crate) arguments_trimmed: usize,
    /// Tool-result bodies still above the floor after the elision. When this
    /// is non-zero the weight IS in tool results, whatever else the message
    /// might have been tempted to say.
    pub(crate) bodies_still_large: usize,
    /// The MEASURED size of everything wrapped around the excerpt.
    pub(crate) framing_chars: usize,
}

impl ExcerptFit {
    fn fits(&self) -> bool {
        self.after_chars <= self.budget_chars
    }
}

/// Shrink `middle` in place until the excerpt rendered from it fits the
/// compactor's own window. `None` when the host resolved no compactor window,
/// which leaves the excerpt unbounded exactly as before rather than guessing.
///
/// Only tool-result BODIES are elided — every message in the span stays, so
/// the summary still covers the whole middle it is about to replace. Dropping
/// messages instead would lose them outright: compaction replaces this span,
/// so anything not summarized is simply gone.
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
    // `hard_trim_to_fit` counts raw content bytes; the excerpt adds per-message
    // framing on top. Subtract the framing so the target it is given is a
    // target on the thing actually being measured. The framing is invariant
    // under body trimming — same messages, same roles, same tool names — so
    // one measurement is enough.
    let framing = before_chars.saturating_sub(raw_message_bytes(middle));
    let raw_target = budget_chars.saturating_sub(framing);
    // Largest first: the excerpt is a one-off text no later request extends.
    let stats = crate::tool_result_prune::hard_trim_to_fit(
        middle,
        raw_target,
        EXCERPT_MIN_BODY_BYTES,
        crate::tool_result_prune::TrimOrder::LargestFirst,
    );

    // THE WEIGHT IS NOT ONLY IN TOOL RESULTS (measured on the live dogfood
    // run). `hard_trim_to_fit` elides `role == "tool"` bodies and nothing
    // else, so a coder thread whose middle carries a `write` or `edit` call
    // with a 40 KB file body in its ARGUMENTS stayed far over budget after
    // eliding everything it could: "excerpt is 48,962 characters after
    // eliding 5 oversized tool result(s)" against a ~31,000 budget, and
    // compaction refused every time. Honest refusal is better than an HTTP
    // 400, but the thread still runs away, which is the outcome #2808 exists
    // to prevent.
    //
    // Tool-call arguments are elided HERE and nowhere else. This is a copy of
    // the middle that is only ever rendered into a prose excerpt for the
    // compactor to read — it is never sent as structured `tool_calls`, and
    // the splice back into the thread uses the ORIGINAL messages — so
    // truncating an argument here cannot produce malformed JSON on any wire.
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

/// The error a compaction that still cannot fit returns, phrased so the
/// operator can act on it.
///
/// Before this, the excerpt was posted anyway and the operator saw the
/// endpoint's own words — "the number of tokens to keep from the initial
/// prompt is greater than the context length" — naming neither the compactor
/// nor its window, on a request they never knew was being built. Operator
/// sovereignty (#44): darkmux knows which model it addressed and how large it
/// is, so it says so.
fn excerpt_too_large_error(fit: &ExcerptFit, compactor_model: &str) -> anyhow::Error {
    // SAY WHICH FACT IS TRUE (round-2 merge gate). When the reserves alone
    // consume the window there is no excerpt budget at all, and telling the
    // operator "the weight is not in tool-result bodies" is false — the weight
    // is irrelevant; the compactor is simply too small to summarize anything.
    // `budget_chars` is 0 for every window at or below roughly 4,600.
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
    // SAY WHICH FACT IS TRUE. This used to end "The weight is not in
    // tool-result bodies, so eliding them further will not help" on every
    // refusal — false whenever a body over the floor was simply declined,
    // which the review measured with 20 results at the floor against an
    // 8,000-token window. It also reported elided tool-CALL ARGUMENTS as
    // "tool result(s)", which they are not.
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

/// The narrative compactor's system prompt, hoisted so its size can be
/// measured against the compactor's window before the excerpt is built.
const NARRATIVE_COMPACTOR_SYSTEM_PROMPT: &str =
    "You are a conversation compactor. Read the conversation excerpt below \
     and produce a concise summary that preserves: (1) what's been decided, \
     (2) what tools have been called and what they returned, (3) what state \
     changes have been made (files written, commands run, edits applied), \
     (4) what's currently in progress. Be specific and dense — this summary \
     REPLACES the excerpt in the agent's working memory. Do not editorialize. \
     Do not add framing language. Just the summary.";

/// The narrative compactor's user message. A function so the FRAMING alone
/// can be measured by passing an empty excerpt.
fn narrative_user_message(excerpt: &str) -> String {
    format!("Summarize the following conversation excerpt:\n\n---\n{excerpt}\n---\n\nSummary:")
}

/// The largest tool-call argument string in the span that is not already
/// elided, as `(message index, call index, length)`.
fn largest_tool_call_argument(messages: &[Message]) -> Option<(usize, usize, usize)> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (mi, m) in messages.iter().enumerate() {
        let Some(calls) = m.tool_calls.as_ref() else {
            continue;
        };
        for (ci, c) in calls.iter().enumerate() {
            let len = c.function.arguments.len();
            // NO SENTINEL SKIP. An earlier revision skipped any argument
            // containing the marker, which made an argument that merely
            // MENTIONS it — a model writing back a file it read, or editing
            // `tool_result_prune.rs` itself — permanently un-elidable.
            //
            // Termination does not depend on the skip: `trim_body_to` returns
            // `Some` only when the result is strictly shorter, and the
            // `len <= EXCERPT_MIN_BODY_BYTES` break below bounds the descent,
            // so each iteration strictly reduces one argument toward a floor.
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

// ─── #372 T2-A: structured-slot output schema (#354 v0.1) ──────────

/// Tier-2 compactor output shape. The compactor model returns JSON
/// matching this struct (via LMStudio `response_format: {type:
/// "json_object"}`); the runtime parses it, renders to labeled
/// markdown for the synthetic system message, AND persists the raw
/// JSON to `<sandbox>/.darkmux-runtime/compaction-<gen>.json` (#352
/// Step 5 persistence — falls out for free).
///
/// Required slots per #354 v0.1 commitments: `objective`,
/// `current_truth`, `compaction_metadata`. Other slots are optional —
/// the compactor populates them when the conversation actually has
/// content for that slot.
///
/// Unknown fields are tolerated for forward-compat (#354 Q5: per-role
/// schema extensions deferred to v0.2; compactor may emit fields the
/// schema doesn't yet name, runtime ignores them rather than fails).
///
/// T2-A ships the SHAPE only; T2-B implements `structured_compact()`
/// which actually parses these from the compactor's JSON-mode response.
/// Until then no production code path constructs these — only tests.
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

/// Nested under `StructuredCompactionOutput.current_truth`. Sub-slots
/// for the dimensions of "what's the agent's working-memory state
/// right now." All optional — small workloads only have a subset.
#[derive(Debug, Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct CurrentTruth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_files: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_outcomes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_state: Option<String>,
}

/// Provenance metadata the compactor MUST emit so the runtime + any
/// downstream replayer can reason about which compaction produced
/// which artifact. `generation` matches the runtime's compaction
/// counter; `source_message_count` is how many messages the
/// compactor was asked to summarize (the middle slice size).
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
pub struct CompactionMetadata {
    pub schema_version: String,
    pub generation: u32,
    pub source_message_count: u32,
    /// (#401 layer 2) `Some(true)` when the runtime had to
    /// procedurally patch missing required fields in the compactor
    /// output (typically because the compactor truncated mid-string
    /// after emitting `current_truth` but before `objective`).
    /// Absent / `None` on clean compactions. Downstream replayers
    /// and methodology research consumers can flag patched
    /// compactions for separate analysis without changing the
    /// data shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncation_patched: Option<bool>,
    /// (#3074) `Some(true)` when the compactor's reply was cut off and the
    /// lexical repair (#401 layer 1) balanced it before it parsed. Distinct
    /// from `truncation_patched`, which is layer 2 only. Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexically_repaired: Option<bool>,
    /// (#439) Dispatch-budget snapshot at compaction time. Surfaced
    /// to the model via the synthesized SYSTEM message's markdown
    /// render so it can pace within bounds + escalate explicitly
    /// before cap exhaustion. Skip-serialize when None so backwards-
    /// compatible with pre-#439 compactor outputs in replay /
    /// methodology archives.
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

/// (#439) Dispatch-budget snapshot passed from the agent loop into
/// `structured_compact` so the model sees its remaining budget on
/// the synthesized SYSTEM compaction message. Wall-clock budget is
/// deliberately NOT included — empirically models have poor
/// intuition for seconds-elapsed; token + turn budgets map to units
/// the model operates in natively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetSnapshot {
    pub turns_used: u32,
    /// Operator-set turn cap; `None` = unlimited (no MAX_TURNS bound
    /// applied). Renderer skips the "turns used / max" line when
    /// `None` rather than displaying a misleading "0 / 0". (#457)
    pub max_turns: Option<u32>,
    pub cumulative_completion_tokens_used: u32,
    /// Operator-set cumulative-tokens cap; `None` = unlimited.
    /// Renderer skips the corresponding line when `None`. (#457)
    pub max_cumulative_completion_tokens: Option<u32>,
    pub max_tokens_per_call: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::GuardedMockServer;

    // ─── #372 T2-B: structured_compact() end-to-end (mocked LMStudio) ─

    use httpmock::prelude::*;

    fn chat_response_with_json_content(json_content: &str) -> serde_json::Value {
        // LMStudio's chat-completion response wraps the assistant's
        // content (which IS our JSON-mode output) in the standard
        // OpenAI shape. We're not faking any tool_calls here — the
        // compactor doesn't use tools.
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

    /// (#2808) Captures the compactor request body. httpmock's matcher is a
    /// plain `fn` pointer and cannot close over local state.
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

    /// A middle with tool results paired to their calls, so
    /// `snap_boundaries_off_tool_groups` leaves the span where we put it.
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

    /// (#2808) The excerpt must be sized to the model that has to READ it.
    ///
    /// `compact()` rendered the whole middle and posted it, bounded by
    /// nothing. On the dogfood profile — 32,000 primary beside a 16,000
    /// compactor, which is the small-dedicated-compactor pairing this
    /// project's docs recommend — that meant a ~30,000-token excerpt into a
    /// 16,000-token window: HTTP 400, every time, 69 times in a row, zero
    /// successful compactions. With compaction dead the thread ran away to
    /// 49,000 against its own 32,000 window.
    ///
    /// Asserted on THE WIRE, not on a log line: an implementation that
    /// measures a copy and posts the original passes any record-only check.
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
            // Small enough that the 40,000-character middle cannot fit.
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

    /// (#2808) When the weight is NOT in tool-result bodies there is nothing
    /// to elide, and the operator must be told which model refused and how
    /// large it is — not handed the endpoint's own words about a request they
    /// never knew was being built.
    #[test]
    #[serial_test::serial]
    fn an_excerpt_that_cannot_shrink_names_the_compactor_and_its_window() {
        let server = GuardedMockServer::start();
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        // Weight in ASSISTANT content: `hard_trim_to_fit` only elides tool
        // results, so this span cannot be shrunk.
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

    /// Middle = one dominant tool result. Returns (messages, original render
    /// length of the middle span).
    fn one_dominant_result_thread(body_len: usize) -> (Vec<Message>, usize) {
        let huge = "x".repeat(body_len);
        let mut v = vec![Message::system("you are an agent"), Message::user("do the thing")];
        v.push(Message::assistant("calling read"));
        v.push(Message::tool_result("c1", "read", &huge));
        for n in 0..4 {
            v.push(Message::user(format!("tail {n}")));
        }
        let original = render_messages_as_excerpt(&v[2..4]).len();
        (v, original)
    }

    /// (#2808 round-2 merge gate, half 1 of 2) THE ELISION MUST SPEND THE
    /// BUDGET IT WAS GIVEN.
    ///
    /// `hard_trim_to_fit` cuts largest-body-first and checks the target only
    /// BETWEEN bodies, so a middle whose weight is ONE large tool result
    /// overshot catastrophically: measured 45,121 characters against a
    /// 31,328-character budget reduced to 612 — **2% of the budget used**,
    /// 98% of the middle discarded where ~30% would have done. The compactor
    /// was then asked to summarize a middle it had seen a fiftieth of.
    ///
    /// A single large tool result is not a corner: it is one `read` of a
    /// 45 KB file, or one captured test run.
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

    /// (#2808 round-2 merge gate, half 2 of 2) THE REDUCTION GUARD MUST
    /// MEASURE THE SPAN BEING REPLACED, NOT THE ELIDED EXCERPT.
    ///
    /// Compaction splices the summary in place of the ORIGINAL middle, so
    /// that is what #1389's min-reduction guard must compare against. Once
    /// the excerpt is elided for the compactor's benefit, reading
    /// `middle_rendered` as the denominator compares the summary to a
    /// fraction of what it replaces and refuses a compaction that would have
    /// succeeded. Measured on one identical thread and mock response: no
    /// compactor window installed 6,014 chars; a 16,000-token window refused
    /// with "shrank the middle by less than 20% (612 -> 6014)".
    ///
    /// The refusal is non-fatal (#2797) and does NOT increment
    /// `consecutive_unproductive_compactions` — that counts only INSTALLED
    /// compactions — so #2805's escalation never fires on it either. Repeated
    /// refusals, zero successful compactions, thread runs away: #2808's own
    /// pathology, reached through its fix, with no HTTP 400 required.
    ///
    /// The summary is deliberately sized into the band where the two
    /// denominators DISAGREE — a big enough reduction against the real span,
    /// too small against the elided excerpt — so reverting either fix alone
    /// reds this.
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

    /// (#2808 round-3) The STRUCTURED path's must-shrink denominator, which
    /// was vacuous: swapping `middle_span_cost` (captured before elision) for
    /// `occupancy_cost_of(&middle_messages)` (after it) left all 725 tests
    /// green. That is the exact defect the round-2 review measured on the
    /// NARRATIVE side, surviving one guard over because every structured test
    /// set no compactor window, so the two denominators never diverged.
    ///
    /// The replacement is spliced in place of the ORIGINAL middle, so that is
    /// what it must be cheaper than. Measured against the elided excerpt, a
    /// real reduction reads as growth and is refused — repeatedly, without
    /// incrementing the unproductive counter, so #2805 never escalates.
    ///
    /// The slot payload is sized into the band where the two denominators
    /// DISAGREE: comfortably under the real middle, over the elided one.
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
            // MEASURED, not guessed. The renderer caps the installed markdown
            // near 5,200 characters whatever the slots hold, so the fixture
            // cannot make the replacement large — it has to make the ELIDED
            // excerpt small. At this window the measured numbers are: real
            // middle 60,012, elided excerpt ~3,900, replacement ~5,234. The
            // replacement is a genuine reduction against the span it replaces
            // and reads as growth against the excerpt, which is exactly the
            // disagreement this pins. Two earlier windows (16,000 then 8,000)
            // left the two denominators on the same side of the replacement,
            // and the mutation survived both.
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

    /// (#2808 round-3) THE FRAMING PASSED AT THE CALL SITES MUST BE REAL.
    ///
    /// `the_excerpt_budget_shrinks_by_the_framing_it_is_actually_wrapped_in`
    /// pins the ARITHMETIC — that the helper subtracts what it is handed. It
    /// says nothing about what the call sites hand it, and setting
    /// `framing_chars = 0` at EITHER site left all 104 compaction tests
    /// green. Zero framing means the budget is oversized by the whole system
    /// prompt, so the assembled request goes over the compactor's window
    /// while `fits()` reports true — the HTTP 400 this fix exists to remove.
    ///
    /// This pins both sites against their own builders.
    /// The call-site pin: what actually goes ON THE WIRE must fit the
    /// compactor's window INCLUDING its framing. A call site passing zero
    /// framing budgets an excerpt that is too big by exactly the system
    /// prompt, and only a wire assertion can see that.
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

        // Everything the compactor must read, against everything its window
        // leaves once its own summary is reserved.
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
        // Narrative: system prompt + the user wrapper around an empty excerpt.
        let narrative = NARRATIVE_COMPACTOR_SYSTEM_PROMPT.len() + narrative_user_message("").len();
        assert!(
            narrative > 500,
            "the narrative framing is a real system prompt, not zero: {narrative}"
        );
        assert!(
            narrative_user_message("").len() < narrative_user_message("xxxx").len(),
            "the wrapper must be measurable independently of the excerpt"
        );

        // Structured: the REAL request builder with an empty excerpt, which is
        // what makes the slot schema and the operator's custom instructions
        // part of the measurement.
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

        // And the operator's unbounded custom instructions are INSIDE it —
        // the specific thing a flat reserve could not account for.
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

    /// (#2808 round-3) The argument loop's FLOOR is a real behavior guard.
    ///
    /// Without it, `allowed = len - overshoot` underflows to 0 when one
    /// argument cannot absorb the whole overshoot, `trim_body_to` declines a
    /// floor under 200, the loop breaks, and a middle the floor would have
    /// fit is refused instead. The existing argument test uses a single 40 KB
    /// argument where `len - overshoot` sits far above the floor, so it
    /// cannot see this.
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

    /// (#2808 round-3) An argument that merely MENTIONS the elision marker
    /// must still be elidable. A model writing back a file it read — or
    /// editing `tool_result_prune.rs` itself — puts that string in a
    /// tool-call argument, and skipping such arguments made them permanently
    /// untouchable.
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

    /// (#2808 round-3) THE BOUND MUST WORK ON A MIDDLE WHOSE RESULTS WERE
    /// ALREADY ELIDED ONCE.
    ///
    /// The soft trim (#1391, removed in #3202) stamped the elision sentinel on
    /// every result over 4,000 bytes; the pre-send bound (#2792) still stamps
    /// it on what it elides. `trim_body_to` once refused any sentinel-bearing
    /// body outright, so by the time compaction ran, the entire middle was
    /// untouchable to the hard bound.
    ///
    /// The result was the bound reporting "the weight is not in tool-result
    /// bodies" about a middle that was ~100% tool-result bodies, and refusing
    /// — non-fatally, without incrementing the unproductive counter, so #2805
    /// never escalates and the thread runs away. That is #2808's own outcome,
    /// reached through its fix, on the modal long-agentic shape.
    ///
    /// EVERY fixture in this arc built its middle fresh, so none of them ever
    /// handed the bound a sentinel-bearing body. This one elides each result
    /// once first.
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

    /// (#2808 round-3) The STRUCTURED path's refusal guard, which was
    /// vacuous: deleting `if !fit.fits() { return Err(...) }` from
    /// `structured_compact` left all 104 compaction tests green. The one
    /// structured test in the arc drove a SHRINKABLE middle and discarded the
    /// result. With the guard gone an unshrinkable excerpt is posted and the
    /// compactor answers HTTP 400 — the original #2808 symptom, on the
    /// strategy the shipped `balanced` and `deep` profiles select.
    #[test]
    #[serial_test::serial]
    fn the_structured_path_refuses_an_excerpt_it_cannot_shrink() {
        let server = GuardedMockServer::start();
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));

        // Weight in ASSISTANT content: nothing the elision can touch.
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

    /// (#2808, found by the live run) THE WEIGHT IS NOT ONLY IN TOOL RESULTS.
    ///
    /// `hard_trim_to_fit` elides `role == "tool"` bodies and nothing else. A
    /// coder thread whose middle carries a `write` or `edit` call with a large
    /// file body in its ARGUMENTS stayed far over budget after eliding
    /// everything it could — measured on the dogfood run: "excerpt is 48,962
    /// characters after eliding 5 oversized tool result(s)" against a ~31,000
    /// budget, refused every time. An honest refusal beats an HTTP 400, but
    /// the thread still runs away, which is the outcome #2808 exists to stop.
    ///
    /// Every unit test here used tool RESULTS, so all of them passed while
    /// this shape was broken. It took a real dispatch to surface.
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

    /// (#2808 round-2 merge gate) The framing reserve must be MEASURED.
    ///
    /// A flat 512-token reserve was doc'd as "rounded generously upward".
    /// Measured, the structured path's system prompt plus wrapper is 1,321
    /// characters — 480 tokens on this ruler — with NO custom instructions.
    /// And `custom_instructions` is unbounded operator free text appended to
    /// that system prompt. With a short paragraph of slot guidance the
    /// assembled request went OVER a 16,000-token window while
    /// `fit_excerpt_to_compactor` reported `fits() == true` right up to the
    /// send: the HTTP 400 this fix exists to eliminate, re-introduced by it.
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

        // And the whole window can be consumed by the reserves alone, which
        // must not be reported as a tool-result problem.
        assert_eq!(
            excerpt_budget_chars(4_096, 0),
            0,
            "a compactor at or below its own max_tokens has no excerpt budget"
        );
    }

    /// (#2808 round-2 merge gate) THE STRUCTURED PATH'S COPY OF THE BOUND WAS
    /// UNPINNED. Deleting it wholesale left all 714 tests green — every test
    /// exercised `compact()`, none touched `structured_compact()`. It is also
    /// the path whose framing is largest, so it is the half that most needed
    /// a test.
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

    /// (#2808) No resolved compactor window ⇒ unbounded, exactly as before.
    /// The bound is not allowed to invent a window and start refusing
    /// compactions on hosts that never told the runtime one.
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
        // PRESERVE_HEAD=2 + 1 middle + PRESERVE_TAIL=4 = 7 minimum.
        // Use 10 to make middle = 4 messages (so we can confirm splice).
        //
        // (#1389) The middle-region messages carry LONG content so the
        // narrative path's min-reduction guard (a real summary must shrink
        // the middle by >= MIN_REDUCTION_RATIO) is satisfiable with a
        // realistic summary. Content size is irrelevant to the structured
        // tests' splice-count / rollback assertions, so enlarging it is safe
        // across every consumer of this helper.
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

    /// (#2793) A structured compaction whose rendered replacement is NOT
    /// smaller than the middle it replaces must be refused, not installed.
    ///
    /// Measured on a real run using the `structured-slot` strategy — the one
    /// the shipped `balanced` and `deep` profiles select — 2 of 8 compactions
    /// GREW the thread (17,592 -> 18,570 and 25,410 -> 28,452 tokens). Each
    /// paid a compactor call, replaced real messages with a lossy summary,
    /// and raised occupancy, which guarantees the next turn compacts too.
    /// The narrative path had guarded this since #1389; the structured path
    /// was exempted alongside the (correctly exempted) length FLOOR.
    #[test]
    #[serial_test::serial]
    fn structured_compact_refuses_a_replacement_that_does_not_shrink_the_middle() {
        let server = GuardedMockServer::start();
        // Slot values far larger than the middle they would replace — the
        // shape that produced a negative reduction on the real run.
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

        // The function's own contract: messages are NOT mutated on error.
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

    /// A thread whose compactable middle costs `per_msg * 4` chars. Sized
    /// deliberately: see `..._in_the_band_the_old_ratio_bar_would_have_refused`.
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

    /// (#2793 round-3) Distinguish the COST rule from the ROUND-2 RENDER
    /// rule, which nothing else did — swapping `occupancy_cost_of(..)` back
    /// to `middle_rendered.len()` left the whole suite green, caught only by
    /// a dead-code lint that any revert keeping the function referenced
    /// would evade.
    ///
    /// A tool-bearing middle is what separates them: `render_messages_as_excerpt`
    /// adds `[role]: ` prefixes, a `tool_call:` line and a
    /// `(tool result for: ...)` marker per message, none of which enter the
    /// thread, so the render overstates the cost by 16-31% on this shape.
    /// Sized so the replacement sits BETWEEN the two — above the true cost
    /// (must refuse) and below the inflated render (the round-2 rule would
    /// have installed it, growing the thread).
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
        let messages = vec![
            Message::system("sys"),
            Message::user("seed"),
            assistant_with_call("c1"),
            Message::tool_result("c1", "read", "result one"),
            assistant_with_call("c2"),
            Message::tool_result("c2", "read", "result two"),
            Message::user("tail 1"),
            Message::user("tail 2"),
            Message::user("tail 3"),
            Message::user("tail 4"),
        ];
        let n = messages.len();
        let middle = &messages[2..n - 4];
        let cost = occupancy_cost_of(middle);
        let rendered = render_messages_as_excerpt(middle).len();

        // The premise: the two rulers genuinely disagree on this shape.
        // Measured for this fixture: cost 92, rendered 226 — the render is
        // 2.5x the cost because tool-call framing dominates when message
        // content is short.
        assert!(
            rendered > cost * 2,
            "the render must substantially overstate a tool-bearing middle for \
             this test to separate the rules: rendered={rendered} cost={cost}"
        );

        // A compactor output that lands BETWEEN the two rulers.
        let server = GuardedMockServer::start();
        let body = format!(
            r#"{{"objective":"{}","current_truth":{{"active_files":"x.ts"}},"compaction_metadata":{{"schema_version":"0.1","generation":13,"source_message_count":2}}}}"#,
            "summarized ".repeat(6)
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

    /// (#2793 round-3) The "MUST stay identical" invariant between
    /// `occupancy_cost_of` and `loop_runner::measure_request_context` is a
    /// claim in a doc comment and nothing enforced it. Both directions of
    /// drift were shown to leave the whole suite green: dropping the
    /// tool-call term here, and adding `reasoning_content` to the twin —
    /// the likelier drift, given thinking models. `loop_runner.rs` is not in
    /// this PR's diff, so the in-diff mutation job would not have caught it
    /// either.
    ///
    /// The corpus exercises every field either function could disagree on.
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
                // Set deliberately: neither ruler counts it, and a drift that
                // starts counting it is the realistic one.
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

    /// (#2793 merge-gate) The test that tells the NEW rule apart from the OLD
    /// one. Without a fixture inside the band where the two disagree, the
    /// whole change reverts with the suite green — which is exactly what the
    /// first attempt at this test did (it sat at 56.5% reduction, accepted by
    /// both rules).
    ///
    /// Sized so the two verdicts diverge, with the production render (budget
    /// block present, ~656 chars of framing):
    ///
    /// ```text
    ///   middle cost      = 1880   (what the thread actually pays)
    ///   middle rendered  = 1920   (the compactor-prompt excerpt)
    ///   markdown         = 1722   (slot caps bound it here)
    ///
    ///   OLD (ratio vs rendered): refuse when md > 0.8 * 1920 = 1536  -> REFUSES
    ///   NEW (cost vs cost):      accept when md < 1880               -> ACCEPTS
    /// ```
    ///
    /// The compaction genuinely shrinks the thread by 158 chars and the old
    /// bar threw it away, because it charged the compactor for render framing
    /// the thread never pays. Red-prove by restoring
    /// `insufficient_reduction(middle_rendered.len(), markdown.len())` — NOT
    /// by deleting the guard, which can never redden an accept-test.
    #[test]
    #[serial_test::serial]
    fn structured_compact_installs_a_shrink_in_the_band_the_old_ratio_bar_would_have_refused() {
        let server = GuardedMockServer::start();
        // Enough slot content to hit the cap, so `markdown` lands at its
        // ceiling rather than varying with wording.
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

        // The fixture must actually sit in the disputed band, else this test
        // pins nothing. Asserted rather than trusted to a comment.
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

    /// (#2793 merge-gate) The production render path — with a budget block —
    /// is the one that actually ships, and every existing structured test
    /// passes `budget: None`, which renders ~76 chars of framing instead of
    /// the ~661 production emits whenever `max_turns` is set. Exercise the
    /// real shape so the guard is pinned against what operators run.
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

        // (#2793 merge-gate) Pin the PREMISE, not just the verdict. This test
        // exists to exercise the production render — the one with the #439
        // budget block, ~656 chars of framing rather than the ~76 that
        // `budget: None` produces. Without this assertion the fixture could
        // silently degrade to the no-budget shape (the block renders only
        // when BOTH `turns_used` and `max_turns` are Some) and the test would
        // stay green while testing the thing it was written to avoid.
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
        // (#381 Independence S1) `body_contains` ties this integration
        // path to the extracted `build_compactor_user_message` helper.
        // Without it, a future refactor could leave the helper +
        // snapshot tests intact while `structured_compact()` builds
        // its request inline with different wording, and CI stays
        // green. The match string is the helper's literal opening
        // phrase — distinct enough that any drift fails this mock.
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

        // Confirms the mock actually matched — proving the wire body
        // carried the helper's signature phrase.
        mock.assert_hits(1);

        // Assert parsed output is what we expected.
        assert_eq!(out.objective, "audit refresh-token");
        assert_eq!(out.compaction_metadata.generation, 7);

        // Assert messages were spliced: head + 1 synthetic system + tail
        // = 2 + 1 + 4 = 7 messages (down from original 10).
        assert_eq!(messages.len(), original_len - (10 - 7));
        // The synthetic message is at PRESERVE_HEAD position and is
        // SYSTEM-role (per #354 Q3 attention-bias rationale).
        assert_eq!(messages[PRESERVE_HEAD].role, "system");
        let content = messages[PRESERVE_HEAD]
            .content
            .as_ref()
            .expect("content set");
        assert!(content.contains("Working memory state"));
        assert!(content.contains("audit refresh-token"));
        // (#885) The returned summary_chars is the inserted summary's
        // ACTUAL length, not a guess at a fixed index — it must equal the
        // spliced message's content length.
        assert_eq!(summary_chars, content.len());
    }

    /// Compaction must not orphan a tool-result at the preserved-tail
    /// boundary. The head/tail slices are FIXED counts (PRESERVE_HEAD /
    /// PRESERVE_TAIL); without boundary-snapping, a tail that begins on a
    /// `role:"tool"` result whose parent assistant is in the replaced middle
    /// leaves an orphaned tool message, and the next chat() request 400s.
    /// `snap_boundaries_off_tool_groups` absorbs such leading tool-results
    /// (and a trailing assistant-with-tool_calls on the head side) into the
    /// summarized middle. This regression test drives the exact orphaning
    /// layout and asserts the no-orphan invariant holds after compaction.
    #[test]
    #[serial_test::serial]
    fn compact_tail_boundary_orphans_tool_result() {
        let server = GuardedMockServer::start();
        // (#1389) A realistic summary that clears the degenerate floor; the
        // middle messages below carry long content so the min-reduction guard
        // is satisfied (this test's subject is the orphan invariant, not the
        // guards, so the fixtures are sized to pass them).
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

        // n = 8. Raw middle = [2..4]; raw tail = [4,5,6,7].
        // index 3: assistant WITH tool_calls id="call_A" (raw middle).
        // index 4: tool-result for "call_A" (raw tail[0]) -> would be orphaned
        // if the boundary weren't snapped outward to absorb it.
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

        // Invariant: every tool-result is immediately preceded by an
        // assistant whose tool_calls include its tool_call_id.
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

    /// (#885) The narrative `compact` path is the DEFAULT strategy, so its
    /// summary_chars contract gets its own regression guard: the returned
    /// count must equal the inserted `[compacted:N] …` message's actual
    /// length (prefix included), not a guess at a fixed index.
    #[test]
    #[serial_test::serial]
    fn compact_returns_inserted_summary_char_count() {
        let server = GuardedMockServer::start();
        // (#1389) >= MIN_SUMMARY_CHARS and no structural delimiters, so it
        // clears the degenerate-summary floor and passes through the
        // sanitizer unchanged; the enlarged middle (see the helper) clears
        // the min-reduction guard.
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

        // The returned count is the inserted message's ACTUAL length, not a
        // fixed-index guess — it must equal the spliced message's content.
        let inserted = messages[PRESERVE_HEAD]
            .content
            .as_ref()
            .expect("inserted summary has content");
        assert_eq!(summary_chars, inserted.len());
        // And it includes the `[compacted:N] ` prefix (the full synthetic
        // message, not the bare model summary).
        assert!(inserted.starts_with("[compacted:3] "));
        assert!(summary_chars > summary.len());
    }

    #[test]
    #[serial_test::serial]
    fn structured_compact_retries_once_on_parse_fail() {
        let server = GuardedMockServer::start();
        // Use two mocks: first call returns malformed JSON, second
        // returns valid. httpmock plays them in declaration order
        // when paths match (assuming hits accumulate); to make
        // ordering explicit we use a counter via body-contains or
        // a single mock that returns different things by call count.
        // Easier: simulate with a stateful mock would be complex;
        // use two distinct mocks differentiated by body content
        // matching for now.
        //
        // For T2-B simplicity: we test "compactor returned malformed
        // JSON on first call, valid on retry, structured_compact
        // succeeds" via a Mutex<u32> counter pattern would need more
        // infra. For now, test the RETRY HAPPENS by mocking just
        // ONE mock that returns malformed and asserting the function
        // makes >1 calls (retry attempt). End-to-end success-with-
        // retry is covered by the bail test (which proves both
        // attempts ran when both failed).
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
        // Confirm the retry happened — 2 calls to the mock, not 1.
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

    // ─── #372 T2-B: per-slot cap enforcement ──────────────────────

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
        // (#873) A 10-byte cap landing mid-codepoint must clamp DOWN to a char
        // boundary, never panic. "🎉" is 4 bytes; "🎉🎉🎉" = 12 bytes, so a cap
        // of 10 lands inside the 3rd emoji — pre-#873 `String::truncate(10)`
        // panicked. Post-fix it floors to byte 8 (after the 2nd emoji).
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
        // No cap defined for `objective` — leave the value as-is.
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

    // ─── #372 T2-B: markdown rendering for synthetic system message ─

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

    // ─── #372 T2-A: StructuredCompactionOutput parse/round-trip ─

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
        // Forward-compat for #354 Q5 (per-role schema extensions
        // deferred to v0.2): compactor may emit slots the runtime
        // doesn't yet name. Don't fail — quietly drop unknown fields.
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

    // ─── #482: explicit-param CompactionConfig (post-#482 contract) ─

    /// (#2571) Renamed from `from_overrides_threshold_only_uses_default_
    /// model` — that name and its assertion described the exact bug this
    /// issue closed. Pre-#2571 a `None` compactor_model silently became
    /// `DEFAULT_COMPACTOR_MODEL`; post-#2571 `None` stays `None`, so
    /// `needs_compaction` (which gates on this field first) correctly
    /// treats "no binding" as "compaction is off," not "assume this model."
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

    // ─── MUST FIX 1 (#2571 follow-up): the compactor-unset disclosure ────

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

    /// (MUST FIX 1, second review round) Renamed from
    /// `compactor_disclosure_silent_when_no_context_window` — that name and
    /// assertion described the exact gap the second review found: a
    /// dispatch configured threshold-only (an explicit
    /// `--compact-threshold-tokens`, no `--context-window`) has a real,
    /// reachable compaction trigger — the absolute threshold needs no
    /// window at all — so silence here was hiding exactly the dispatch
    /// that would have compacted and now doesn't.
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

    /// (#482) Replaces the pre-#482 silent-fallback test. With no
    /// threshold and no window the constructor panics — there is no
    /// principled default. `validate_compaction_cli_inputs` rejects
    /// the same combination at CLI parse time; this guards the
    /// constructor itself for any caller that bypasses the validator.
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
        // Test threshold picked to make the boundary intent obvious;
        // not a system default. (#2571) A compactor model IS supplied —
        // `needs_compaction`'s brand-new compactor_model gate would
        // otherwise mask everything this test exists to pin.
        let cfg = CompactionConfig::from_overrides(
            Some(60_000),
            Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            None,
            None,
            None,
        );
        // Tokens below threshold → no compaction even with many messages
        assert!(!needs_compaction(1000, 100, &cfg));
        // Tokens above threshold but conversation too short
        assert!(!needs_compaction(100_000, 5, &cfg));
        // Both conditions met
        assert!(needs_compaction(100_000, 10, &cfg));
    }

    #[test]
    fn needs_compaction_boundary() {
        const TEST_THRESHOLD: u32 = 60_000;
        // (#2571) Same reason as the sibling test above — a real
        // compactor_model, or the gate this fix added masks the boundary
        // logic this test is actually about.
        let cfg = CompactionConfig::from_overrides(
            Some(TEST_THRESHOLD),
            Some(DEFAULT_COMPACTOR_MODEL.to_string()),
            None,
            None,
            None,
        );
        // Exactly at threshold + minimum length
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(TEST_THRESHOLD, min_len, &cfg));
        // One below threshold
        assert!(!needs_compaction(TEST_THRESHOLD - 1, min_len, &cfg));
        // Length-1 below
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
        // 10K crosses low (5K) but not high (100K) — assert per-cfg.
        let min_len = PRESERVE_HEAD + 1 + PRESERVE_TAIL;
        assert!(needs_compaction(10_000, min_len, &cfg_low));
        assert!(!needs_compaction(10_000, min_len, &cfg_high));
    }

    /// (#2571) The core of the fix: a host that sends NO `--compactor-model`
    /// flag (`internal.utility` unset) leaves `compactor_model: None`, and
    /// `needs_compaction` must refuse regardless of how loudly the OTHER
    /// triggers are crossed — both the absolute threshold (already at its
    /// own boundary) AND the formula trigger (ratio * context_window, which
    /// the host derives from the profile's default model independent of
    /// whether a compactor is bound, so it can be `Some` even when
    /// `compactor_model` is `None`). Pre-#2571 there was no such gate: this
    /// config would have compacted against the runtime's silently-defaulted
    /// `DEFAULT_COMPACTOR_MODEL` — an identifier the host never ensured
    /// resident.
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

    /// (#2571) Defense-in-depth: a caller that invokes [`compact`] /
    /// [`structured_compact`] directly, skipping `needs_compaction`'s own
    /// gate, must get a loud typed error naming the missing binding — never
    /// a silent substitution of [`DEFAULT_COMPACTOR_MODEL`], which is
    /// exactly the pre-#2571 bug (an identifier the host never loaded).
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

    // ─── #368: formula trigger (threshold_ratio * context_window) ─

    #[test]
    fn formula_trigger_disabled_when_either_input_missing() {
        // Supply an explicit threshold_tokens so the constructor
        // doesn't trip the no-window panic; the test's intent is to
        // verify formula_trigger_tokens()'s gating, independent of
        // the absolute trigger.
        let cfg = CompactionConfig::from_overrides(Some(60_000), None, Some(0.35), None, None);
        assert!(cfg.formula_trigger_tokens().is_none(), "missing window");

        let cfg = CompactionConfig::from_overrides(None, None, None, Some(101_000), None);
        assert!(cfg.formula_trigger_tokens().is_none(), "missing share");
    }

    #[test]
    fn formula_trigger_computes_correctly() {
        let cfg = CompactionConfig::from_overrides(None, None, Some(0.35), Some(101_000), None);
        // 101000 * 0.35 = 35350
        assert_eq!(cfg.formula_trigger_tokens(), Some(35_350));
    }

    #[test]
    fn formula_trigger_fires_independently_of_absolute() {
        // Absolute threshold deliberately high (won't trip); formula
        // (0.35 of 100K = 35K) trips at 36K prompt tokens.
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
        // 36K > 35K formula trigger but < 60K absolute → still fires.
        assert!(needs_compaction(36_000, min_len, &cfg));
        // 34K below formula trigger AND below absolute → does NOT fire.
        assert!(!needs_compaction(34_000, min_len, &cfg));
    }

    // ─── #482: ratio-of-context default when only the window is known ─

    /// When the host passes only `context_window` (the common case —
    /// darkmux always derives `n_ctx` from the profile's primary
    /// model) and the operator hasn't set an explicit
    /// `threshold_tokens` or `threshold_ratio`, the runtime should pick
    /// a default in proportion to the loaded window — not the
    /// pre-#482 hardcoded 60K. 50% leaves comparable response
    /// headroom across 32K / 64K / 101K / 262K / 1M windows.
    #[test]
    fn threshold_defaults_to_ratio_of_context_when_only_window_supplied() {
        // 32K window → 50% = 16K (60K would never fire — broken).
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(32_000), None);
        assert_eq!(cfg.threshold_tokens, 16_000);
        // 101K window (current bake-off hire) → 50% = 50_500.
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(101_000), None);
        assert_eq!(cfg.threshold_tokens, 50_500);
        // 262144 window (deep profile primary) → 50% = 131_072.
        let cfg = CompactionConfig::from_overrides(None, None, None, Some(262_144), None);
        assert_eq!(cfg.threshold_tokens, 131_072);
    }

    /// Explicit `threshold_tokens` still wins — operator's absolute
    /// override is sovereign and shouldn't be ratio-substituted just
    /// because the window happens to be known.
    #[test]
    fn explicit_threshold_tokens_overrides_ratio_default() {
        let cfg = CompactionConfig::from_overrides(Some(45_000), None, None, Some(262_144), None);
        assert_eq!(cfg.threshold_tokens, 45_000);
    }

    /// When `threshold_ratio` IS supplied (with window), the resolved
    /// absolute matches the formula — they never disagree by default.
    /// The "either trigger fires first" semantic is preserved because
    /// both triggers compute to the same value.
    #[test]
    fn explicit_ratio_resolves_absolute_to_match() {
        let cfg = CompactionConfig::from_overrides(None, None, Some(0.35), Some(100_000), None);
        // 100_000 * 0.35 = 35_000 — same value used by formula_trigger_tokens().
        assert_eq!(cfg.threshold_tokens, 35_000);
        assert_eq!(cfg.formula_trigger_tokens(), Some(35_000));
    }

    /// (#482) The all-None construction path panics — there's no
    /// principled default for "compact at N tokens" when N is
    /// uncorrelated with any loaded model. CLI-level
    /// `validate_compaction_cli_inputs` rejects this combination
    /// before construction; the panic catches direct callers that
    /// bypass the validator. Replaces the pre-#482 silent fallback.
    #[test]
    #[should_panic(expected = "no principled default")]
    fn no_window_no_overrides_panics() {
        let _ = CompactionConfig::from_overrides(None, None, None, None, None);
    }

    // ─── #482: CLI-input validation (loud-fail when no window known) ─

    #[test]
    fn validate_rejects_when_both_inputs_missing() {
        let err = validate_compaction_cli_inputs(None, None, None).unwrap_err();
        // Operator-actionable: names both flags + suggests the host fix.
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
        // Operator passed --compact-threshold-ratio but forgot
        // --context-window — the formula trigger needs both. The
        // validator catches it CLI-side with a targeted message
        // rather than letting it slide to the constructor panic
        // (which would produce a less helpful stack-traced abort).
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
        // Standard host path: profile's primary n_ctx becomes
        // --context-window N; the runtime derives the threshold via
        // the ratio default. This is the post-#482 production path.
        assert!(validate_compaction_cli_inputs(None, None, Some(101_000)).is_ok());
    }

    #[test]
    fn validate_accepts_when_only_threshold_tokens_supplied() {
        // Operator-explicit absolute: window is irrelevant — the
        // explicit absolute is sovereign.
        assert!(validate_compaction_cli_inputs(Some(60_000), None, None).is_ok());
    }

    #[test]
    fn validate_accepts_when_both_inputs_supplied() {
        // Either alone is enough; both together is also fine.
        assert!(validate_compaction_cli_inputs(Some(60_000), None, Some(101_000)).is_ok());
    }

    #[test]
    fn validate_accepts_ratio_with_window() {
        // The valid formula-trigger configuration: ratio + window both
        // supplied. The constructor will derive the absolute threshold
        // from ratio*window.
        assert!(validate_compaction_cli_inputs(None, Some(0.35), Some(101_000)).is_ok());
    }

    #[test]
    fn absolute_trigger_fires_independently_of_formula() {
        // Formula trigger high (60K of 100K = 60K, requires 60K
        // prompt). Absolute lower at 40K — trips first.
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
        // 45K > 40K absolute (formula trigger is 60K, untouched).
        assert!(needs_compaction(45_000, min_len, &cfg));
    }

    #[test]
    fn either_trigger_fires_whichever_is_first() {
        // Both triggers configured; whichever has the LOWER threshold
        // fires first. With absolute=50K and formula=35K (0.35*100K),
        // the formula's lower trigger should fire at 36K.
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
        // (#376) Thinking-mode models commonly return `content: ""`
        // (Some, but empty) with the JSON in `reasoning_content`.
        let m = msg_with(Some(""), Some(r#"{"objective":"y"}"#));
        let got = extract_compactor_content(m).unwrap();
        assert_eq!(got, r#"{"objective":"y"}"#);
    }

    /// (#3295) An unstreamed mlx reply carries its reasoning in
    /// `message.reasoning`; a thinking utility model returning empty content
    /// must not fail compaction with "no content or reasoning_content".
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

    // ─── #381 Independence S1: snapshot tests pin compactor wire shape ──
    //
    // These tests catch silent mutations to what we send TO the
    // compactor — system prompt body, user-message template,
    // response_format JSON shape, request hyperparameters. The existing
    // tests pin every downstream consequence (parsing, slot caps,
    // markdown render, retry logic) but nothing pinned the wire input
    // until now, leaving the surfaces about to be mutated by S2+ open
    // to invisible regressions. See DESIGN.md "Schema isolation:
    // darkmux owns its own config".
    //
    // When an intentional change to the wire shape lands (e.g. S2
    // appending operator-tunable customInstructions to the system
    // prompt), regenerate the affected fixture via:
    //     cargo test -p darkmux-runtime --release dump_snapshot_fixtures -- --ignored
    // and include the fixture diff in the same PR as the code change.

    /// Deterministic excerpt body used in the user-message template
    /// snapshot. Kept short + structured so the fixture stays
    /// human-readable and review-friendly. The actual production
    /// excerpts are much longer (rendered from real middle messages),
    /// but the template's substitution shape is independent of length.
    const FIXTURE_EXCERPT: &str =
        "[user]: please add tests for the rotation feature\n\n\
         [assistant]: \n  tool_call: read({\"path\":\"src/tokenRotation.js\",\"offset\":1,\"limit\":50})\n\n\
         [tool]: <file contents elided for fixture brevity>\n  (tool result for: read)\n\n";

    const FIXTURE_GENERATION: u32 = 7;
    const FIXTURE_MIDDLE_COUNT: usize = 13;

    /// (#383) Deterministic operator-tunable text used in the
    /// augmented-system-prompt snapshot. Kept terse + concrete to
    /// match the shape an operator would actually provide.
    const FIXTURE_CUSTOM_INSTRUCTIONS: &str =
        "In current_truth.active_files, list each file the agent has read or edited with one line per file naming what was learned about it.";

    /// Manual regeneration entrypoint. Writes the three fixtures to
    /// `runtime/tests/fixtures/` from the current production output of
    /// the helpers below. Marked `#[ignore]` so it only runs on
    /// explicit invocation, never on a normal `cargo test`. Idempotent:
    /// running it without source changes produces byte-identical
    /// fixtures.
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

        // (#383) The augmented system prompt — V0 baseline plus
        // operator-tunable custom instructions appended. The V0
        // baseline (no augmentation) is pinned by the
        // `compactor_system_v0.txt` fixture above; this fixture
        // pins what the compactor sees when an operator sets
        // `profile.runtime.compaction.custom_instructions`.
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

    /// Hyperparameter snapshot. Kept as a separate test (rather than
    /// part of the response_format fixture) because hyperparameters are
    /// per-call concerns the compactor model sees, whereas
    /// response_format is the structural contract on its output. A
    /// silent regression like `temperature: 0.7` would break the
    /// determinism Beat 41 baselines were measured against — pinned
    /// here.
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

    /// (#383) When `custom_instructions` is None, the augmented
    /// helper returns the V0 baseline byte-for-byte. This is the
    /// back-compat invariant — operators who haven't set the field
    /// see no behavior change.
    #[test]
    fn system_prompt_with_custom_none_equals_v0_baseline() {
        let with_none = structured_compactor_system_prompt_with_custom(None);
        let v0 = structured_compactor_system_prompt();
        assert_eq!(
            with_none, v0,
            "custom_instructions=None must produce the V0 baseline system prompt unchanged"
        );
    }

    /// (#383) When `custom_instructions` is set, the system prompt
    /// matches the augmented fixture. This is the operator-tunable
    /// behavior this PR ships. Regeneration via the same
    /// `dump_snapshot_fixtures` helper as the V0 baseline.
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

    /// (#383) Integration test: when `CompactionConfig.custom_instructions`
    /// is Some, the wire body sent to LMStudio contains the operator's
    /// text. Mirror of `structured_compact_happy_path_splices_synthetic_system_message`
    /// but with custom_instructions set. `body_contains` proves the
    /// operator's string actually reaches the wire.
    ///
    /// Note: `body_contains` matches anywhere in the request body, not
    /// specifically the system message. Structural placement (custom
    /// instructions land in the system prompt, NOT smuggled into the
    /// user message or response_format schema) is pinned by the unit
    /// tests `system_prompt_with_custom_v0_matches_fixture` and
    /// `system_prompt_with_custom_none_equals_v0_baseline` above; this
    /// integration test confirms the helper-level structure flows
    /// end-to-end through `structured_compact` to the wire.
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

    // ─── #401 layer 2: procedural patch for missing required fields ─────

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
        // The empirical failure shape: model truncated mid-active_files
        // before emitting `objective`. Patcher fills it with the sentinel.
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
        // Patched flag landed on metadata
        let meta = obj.get("compaction_metadata").unwrap();
        assert_eq!(meta["truncation_patched"], true);
    }

    #[test]
    fn patcher_fills_missing_current_truth_with_empty_object() {
        // Hypothetical: model truncated EVEN earlier — only emitted
        // compaction_metadata. Defensive: fill current_truth with {}
        // so the deserialization into CurrentTruth (whose fields are
        // all Option) succeeds.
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
        // Edge case: model omitted compaction_metadata entirely.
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
        // Optional fields absent → patcher does nothing for them
        // (their absence is valid per the Option<> in the struct).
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
        // Defensive: if the JSON parses as something other than an
        // object (array, string, etc.), the patcher leaves it alone
        // and the downstream serde_json::from_value bubbles the
        // schema-shape error.
        let arr = serde_json::json!([1, 2, 3]);
        let (out, was_patched) = patch_missing_required_fields(arr.clone());
        assert!(!was_patched);
        assert_eq!(out, arr);
    }

    /// (#3745) Which parsed replies carry a summary. Each row is a compactor
    /// reply as `parse_compactor_response_content` would see it. A slot left
    /// out of a reply is patched (`objective`) or `None` (the rest), so each
    /// single-slot row tests that slot alone.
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

    /// (#3745) The guard reads the slots as they will be installed, after
    /// `apply_slot_caps`: a slot whose text starts past its byte cap (a run of
    /// whitespace longer than the cap, the #401 runaway-newline shape) is blank
    /// once capped, and must not count as a summary.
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

    /// (#3745) The guard sits inside `call_and_parse`, so an empty reply takes
    /// the same retry-once-then-fail path as a malformed one, and the thread is
    /// left as it was.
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
        // End-to-end: a truncated payload, patched, then deserialized
        // into the typed struct. Verifies the contract holds.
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
        // The flag's Option<> + skip_serializing_if = "is_none" means
        // a clean compaction emits no `truncation_patched` field at
        // all in its JSON serialization — downstream consumers don't
        // see the flag unless it's true.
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

    // ─── Real-world fixture replays (#437 / E13) ─────────────────────────

    /// (Fixture: Beat 48 — post-#435 pre-#436 production trace)
    ///
    /// The empirical case that motivated #436: lexical repair succeeded
    /// (the JSON parses as a Value) but schema validation failed with
    /// `missing field 'objective'` because the 4B compactor truncated
    /// mid-`active_files` before emitting the required `objective`
    /// slot.
    ///
    /// Post-#436: `patch_missing_required_fields` must insert the
    /// sentinel `objective` + flag `truncation_patched: true`, then
    /// `from_value::<StructuredCompactionOutput>` must succeed.
    /// Regression guard against a future change dropping the
    /// missing-field patcher.
    #[test]
    fn fixture_beat48_truncated_missing_objective_patches_and_deserializes() {
        let raw = include_str!(
            "../tests/fixtures/compactor-malformed/beat48-truncated-missing-objective.json"
        );
        // Layer 1: lexical repair (succeeds — JSON is balanceable).
        let (value, _repaired) = crate::json_repair::parse_with_repair::<serde_json::Value>(raw)
            .expect("fixture must parse-with-repair into a Value");
        // Raw value lacks `objective` — direct deserialize FAILS.
        assert!(
            serde_json::from_value::<StructuredCompactionOutput>(value.clone()).is_err(),
            "fixture must reproduce the schema-deficient failure pre-patch"
        );
        // Layer 2: schema patch (inserts sentinel objective + flag).
        let (patched, was_patched) = patch_missing_required_fields(value);
        assert!(was_patched, "fixture must trip the patcher");
        let out: StructuredCompactionOutput =
            serde_json::from_value(patched).expect("post-patch fixture must deserialize");
        assert!(out.objective.contains("truncated"));
        assert_eq!(out.compaction_metadata.truncation_patched, Some(true));
    }

    // ─── #439: budget-awareness in compaction metadata ──────────────────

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

    /// (#442) The budget block's trailing prompt-engineering text
    /// frames the numbers as a *floor* (efficiency-first), not a
    /// *ceiling* (which risks Parkinson's-law expansion). This test
    /// pins the framing so a future edit doesn't silently revert it.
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

    // ─── #1389: compaction hardening (sanitize / floor / min-reduction) ─

    const ZWSP: char = '\u{200B}';

    #[test]
    fn sanitize_neutralizes_code_fence() {
        let s = "here is code:\n```rust\nfn x() {}\n```\ndone";
        let out = sanitize_compactor_summary(s);
        assert!(!out.contains("```"), "raw triple-backtick fence must not survive");
        // The backtick run is broken by a ZWSP, not deleted.
        assert!(out.contains('`') && out.contains(ZWSP));
        // Human-readable text (fence stripped of the ZWSP) is unchanged.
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
        // Guard: every plain-text tool-call open marker the promoter scans for
        // must be neutralized so a summary echoing one can't prime a fake tool
        // call on the next turn. Keep this list aligned with
        // plain_text_tool_calls.rs.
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

        // Self-overlapping runs of 4+ backticks: a single non-overlapping
        // replace leaves a LIVE contiguous ``` reassembled from the leftover
        // backtick plus the neutralized text's trailing pair (gate-proven on
        // the 4-run). The replacement loop must fully neutralize any run
        // length AND stay idempotent.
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
            // Nothing is deleted — stripping the ZWSPs recovers the input.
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
        // Delimiters embedded in CJK / emoji text — the ZWSP insertion is at
        // the ASCII delimiter boundary, and the multibyte surroundings must
        // round-trip intact (no mid-codepoint corruption).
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
        // Just under the floor.
        assert!(is_degenerate_summary(&"a".repeat(MIN_SUMMARY_CHARS - 1)));
        // At the floor is accepted.
        assert!(!is_degenerate_summary(&"a".repeat(MIN_SUMMARY_CHARS)));
    }

    #[test]
    fn degenerate_summary_floor_counts_chars_not_bytes() {
        // MIN_SUMMARY_CHARS multibyte chars = many bytes but exactly the floor
        // count — must be accepted (the floor measures content, not encoding).
        let s = "あ".repeat(MIN_SUMMARY_CHARS);
        assert!(!is_degenerate_summary(&s), "char-count floor, not byte-count");
    }

    #[test]
    fn insufficient_reduction_flags_barely_and_grown_summaries() {
        // 90% reduction — plenty, accepted.
        assert!(!insufficient_reduction(1000, 100));
        // 30% reduction — comfortably above the floor, accepted. (The exact
        // 20% boundary is intentionally not asserted: f32 rounding of 800/1000
        // straddles it, and no real decision hinges on the exact edge.)
        assert!(!insufficient_reduction(1000, 700));
        // 10% reduction — below floor, rejected.
        assert!(insufficient_reduction(1000, 900));
        // grew — rejected.
        assert!(insufficient_reduction(1000, 1200));
        // empty original — rejected (nothing to compact / div-by-zero guard).
        assert!(insufficient_reduction(0, 0));
    }

    #[test]
    #[serial_test::serial]
    fn compact_retries_then_errors_on_degenerate_summary() {
        // Compactor returns a below-floor summary on BOTH attempts → the
        // narrative path retries once, then escalates via Err WITHOUT
        // installing the garbage. messages stay intact for the caller's
        // error path.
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

    #[test]
    #[serial_test::serial]
    fn compact_errors_on_insufficient_reduction_without_looping() {
        // A summary that clears the floor (>= MIN_SUMMARY_CHARS) but barely
        // shrinks the middle → escalate via Err rather than looping another
        // pass. Here the "summary" is LONGER than the small middle, so the
        // reduction is negative. Exactly ONE compactor call (no re-summarize
        // of identical input).
        let server = GuardedMockServer::start();
        let long_summary = "This summary is deliberately verbose and long enough to clear the \
                            degenerate-output floor, but the conversation middle it replaces is \
                            tiny, so installing it would barely reduce — or even grow — the \
                            transcript, which the min-reduction guard must reject outright."
            .to_string();
        let mock = server.mock(|when, then| {
            when.method(POST).path("/v1/chat/completions");
            then.status(200)
                .json_body(chat_response_with_json_content(&long_summary));
        });
        let client = LmStudioClient::with_base_url(format!("{}/v1", server.base_url()));
        // SMALL middle: default short messages so the middle renders tiny.
        let mut messages = vec![
            Message::system("sys"),
            Message::user("task"),
            Message::user("a"),
            Message::user("b"),
            Message::user("c"),
            Message::user("d"),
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
        // A good summary (clears floor + reduction) that ALSO echoes a code
        // fence gets installed with the fence neutralized (the happy path
        // still applies the sanitizer).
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

    // ─── (#2902 step 1b) every compactor call is accounted for ────────

    /// A successful narrative compaction makes one compactor call and reports
    /// exactly one `CompactorCall`: the model it SENT, the model the server
    /// says answered, and the reply's own usage.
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

    /// A compaction that is REFUSED after its calls returned still spent
    /// them: the degenerate-summary path retries once and then errs, and both
    /// replied calls are reported. Nothing is installed; the calls happened.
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

    /// A call that never got a reply (the endpoint is unreachable) is not a
    /// call with usage to account for: nothing is reported, nothing invented.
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

    /// The structured path reports its call the same way.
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

    /// The structured path's retry: attempt 1 replies with nothing usable,
    /// attempt 2 likewise; the compaction fails, and BOTH replies are
    /// reported, because both were calls the compactor answered.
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
