//! The radio routing core, surface-neutral: the CLI verb and the ACP channel both call into it, and it calls into
//! `acp_panel` for the catalog and the launch. Every failure is a refusal (wall 6). Why: #1698, #2914.

use anyhow::Result;
use darkmux_flow::payload::{RadioDecision, RadioRoutePayload};
use serde::Deserialize;

/// Compiled fresh per call: the registry can change between process start and the router call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogEntry {
    /// The registry-resolvable id, never the document body's own `id` field.
    pub id: String,
    /// The config's one-line summary, never its whole description: a fresh-context model cannot read its provenance. Why: #3923.
    pub description: String,
    pub hint: Option<String>,
    /// When `false`, the seat's `args` are dropped: it copies trailing words by default, so the declaration is
    /// enforced here, not only instructed. Why: #2050.
    pub accepts_args: bool,
}

const NO_ARGUMENTS_HINT: &str = "(no arguments)";

/// The same enumeration `/mission list` prints, in its order. `Err` is the launch refusal that empties the listing.
pub fn compile_catalog() -> Result<Vec<CatalogEntry>> {
    Ok(crate::acp_panel::list_launchable()?
        .into_iter()
        .map(|config| CatalogEntry {
            id: config.id,
            description: config.summary,
            hint: (!config.accepts_args).then(|| NO_ARGUMENTS_HINT.to_string()),
            accepts_args: config.accepts_args,
        })
        .collect())
}

/// Every failure collapses into `Refuse` (wall 6). Why: #1698.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    /// One of `catalog`'s own ids, copied from the catalog entry after a case-insensitive match.
    Route { command: String, args: String },
    /// Never blank.
    Refuse { reason: String },
    /// The routing call could not run. Distinct from `Refuse`: the answering seat would fail the same way, so
    /// consumers print the error once and exit non-zero. Why: #2042.
    Unavailable { error: String },
}

pub type ModelCall<'a> = dyn FnMut(&str) -> Result<String> + 'a;

/// Fails closed without calling `call` when `catalog` or `text` is empty.
pub fn route(text: &str, catalog: &[CatalogEntry], call: &mut ModelCall<'_>) -> RouteDecision {
    if catalog.is_empty() {
        return RouteDecision::Refuse {
            reason: "no commands are currently advertised — there is nothing to route to".to_string(),
        };
    }
    if text.trim().is_empty() {
        return RouteDecision::Refuse {
            reason: "no message text was given — there is nothing to route".to_string(),
        };
    }
    let message = build_router_message(text, catalog);
    match call(&message) {
        Ok(raw) => validate_router_output(&raw, catalog),
        Err(e) => RouteDecision::Unavailable { error: format!("{e:#}") },
    }
}

/// Wall 4's flow record names the surface a route came from. Why: #1698.
pub use darkmux_flow::payload::RadioSurface;

/// Mirrors `dispatch.tool`'s `args` cap; counted in chars, not bytes.
const SOURCE_TEXT_RECORD_CAP: usize = 512;

/// The one place both consumers go through, so wall 4's record is written once per invocation, after the decision.
/// The model call is a utility job with no dispatch bookends, so this is the only routing-level record. Why: #1698, #2914.
pub fn route_and_record(
    text: &str,
    catalog: &[CatalogEntry],
    surface: RadioSurface,
    call: &mut ModelCall<'_>,
) -> RouteDecision {
    let decision = route(text, catalog, call);
    emit_route_record(text, surface, &decision);
    decision
}

/// Where the wait stops being silent, not where it ends: above a cold utility-model load, under the shortest
/// measured queue behind a compaction. A constant, not a knob: it changes only when the operator is told. Why: #2917.
pub const ROUTER_SLOW_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);

/// The env hook is for tests only, not an operator knob; an unparseable value is ignored.
pub fn router_slow_notice_after() -> std::time::Duration {
    std::env::var("DARKMUX_TEST_RADIO_NOTICE_AFTER_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
        .unwrap_or(ROUTER_SLOW_NOTICE_AFTER)
}

/// The routing call's hard ceiling (curl `-m`).
pub const ROUTER_CALL_CEILING_SECONDS: u32 = 300;

/// Why: #2917.
pub enum RouteWait {
    Done(RouteDecision),
    Slow(std::sync::mpsc::Receiver<RouteDecision>),
}

/// The routing call on its own thread, so the caller can speak past the notice bound. A thread that ends
/// without a decision reads as `Unavailable`, never a hang. Why: #2917.
pub fn route_and_record_bounded(
    text: String,
    catalog: Vec<CatalogEntry>,
    surface: RadioSurface,
    call: impl Fn(&str) -> Result<String> + Send + 'static,
    notice_after: std::time::Duration,
) -> RouteWait {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let decision = route_and_record(&text, &catalog, surface, &mut |message: &str| call(message));
        let _ = tx.send(decision);
    });
    match rx.recv_timeout(notice_after) {
        Ok(decision) => RouteWait::Done(decision),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => RouteWait::Slow(rx),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => RouteWait::Done(routing_thread_ended_early()),
    }
}

pub fn routing_thread_ended_early() -> RouteDecision {
    RouteDecision::Unavailable { error: "the routing call ended without a decision".to_string() }
}

/// Best-effort: a flow-write failure never turns a route into a failure.
fn emit_route_record(text: &str, surface: RadioSurface, decision: &RouteDecision) {
    let truncated: String = text.chars().take(SOURCE_TEXT_RECORD_CAP).collect();
    let mut payload = RadioRoutePayload {
        surface,
        source_text: truncated,
        decision: RadioDecision::Route,
        command: None,
        args: None,
        reason: None,
        error: None,
        step_id: None,
    };
    match decision {
        RouteDecision::Route { command, args } => {
            payload.decision = RadioDecision::Route;
            payload.command = Some(command.clone());
            payload.args = Some(args.clone());
        }
        RouteDecision::Refuse { reason } => {
            payload.decision = RadioDecision::Refuse;
            payload.reason = Some(reason.clone());
        }
        RouteDecision::Unavailable { error } => {
            payload.decision = RadioDecision::Unavailable;
            payload.error = Some(error.clone());
        }
    }
    let record = crate::crew::dispatch::build_session_record(
        crate::flow::Level::Info,
        crate::crew::loader::RADIO_ROUTER_ROLE_ID,
        &radio_session(crate::crew::loader::RADIO_ROUTER_ROLE_ID),
        None,
        darkmux_flow::Payload::RadioRoute(payload),
    );
    let _ = crate::flow::record(record);
}

/// Radio has no mission instance, so its records carry no `mission_id`; each seat's nonce keeps it unique.
pub(crate) fn radio_session(role: &str) -> crate::types::session_id::SessionId {
    let run = crate::types::session_id::RunId::standalone("radio").expect("a literal run id is never empty");
    crate::types::session_id::SessionId::adhoc(run, role, crate::crew::dispatch::fresh_nonce())
}

/// The routing seat's user message; the system prompt is the frozen `radio-router.md`. Byte-locked (contract 6).
pub fn build_router_message(text: &str, catalog: &[CatalogEntry]) -> String {
    let mut msg = String::new();
    msg.push_str("Available commands:\n");
    for entry in catalog {
        msg.push_str("- ");
        msg.push_str(&entry.id);
        msg.push_str(": ");
        msg.push_str(&entry.description);
        if let Some(hint) = &entry.hint {
            msg.push_str(" (hint: ");
            msg.push_str(hint);
            msg.push(')');
        }
        msg.push('\n');
    }
    msg.push_str("\nThe user's message:\n---\n");
    msg.push_str(text.trim());
    msg.push_str("\n---\n\n");
    msg.push_str(
        "Decide whether this message maps onto exactly one of the commands above, and \
         respond with exactly one fenced ```json block per your instructions.\n",
    );
    msg
}

/// `deny_unknown_fields` on both variants is load-bearing: an object with both `command` and `refuse` would
/// otherwise match `Route` under `untagged` and execute (wall 6). Why: #1698.
#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RawRouterOutput {
    Route {
        command: String,
        #[serde(default)]
        args: String,
    },
    Refuse { refuse: String },
}

/// Every failure (empty, no JSON, neither shape, a command outside the catalog) becomes `Refuse` (wall 6).
/// A well-formed `{"refuse": ...}` is the model's own refusal, relayed.
fn validate_router_output(raw: &str, catalog: &[CatalogEntry]) -> RouteDecision {
    if raw.trim().is_empty() {
        return RouteDecision::Refuse {
            reason: "the routing seat returned no output".to_string(),
        };
    }
    let Some(value) = extract_json(raw) else {
        return RouteDecision::Refuse {
            reason: "the routing seat's response wasn't valid JSON".to_string(),
        };
    };
    let parsed: RawRouterOutput = match serde_json::from_value(value) {
        Ok(p) => p,
        Err(_) => {
            return RouteDecision::Refuse {
                reason: "the routing seat's response didn't match the route-or-refuse contract".to_string(),
            };
        }
    };
    match parsed {
        RawRouterOutput::Refuse { refuse } => {
            let reason = if refuse.trim().is_empty() {
                "the routing seat declined to route this message".to_string()
            } else {
                refuse
            };
            RouteDecision::Refuse { reason }
        }
        RawRouterOutput::Route { command, args } => {
            // Wall 2: the resolved command is the catalog entry's own id, never the model's raw text.
            match catalog.iter().find(|c| c.id.eq_ignore_ascii_case(&command)) {
                // Dropped silently, unlike `/mission launch <id> text`: these args are the seat's extraction, not text the
                // operator typed, and the caller already echoed the route. Why: #2050.
                Some(entry) if !entry.accepts_args => RouteDecision::Route {
                    command: entry.id.clone(),
                    args: String::new(),
                },
                Some(entry) => RouteDecision::Route {
                    command: entry.id.clone(),
                    args,
                },
                None => RouteDecision::Refuse {
                    reason: format!("the routing seat named `{command}`, which isn't an advertised command"),
                },
            }
        }
    }
}

/// A fenced `json` block, else the whole response as bare JSON. `None` fails closed (wall 6).
fn extract_json(raw: &str) -> Option<serde_json::Value> {
    if let Some(block) = extract_fenced_json_block(raw) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&block) {
            return Some(v);
        }
    }
    serde_json::from_str::<serde_json::Value>(raw.trim()).ok()
}

/// Found by byte position, so a fence on one physical line still extracts. More than one fence anywhere returns
/// `None`: the router's prompt asks for exactly one block, and picking one is a guess (wall 6). Why: #1698.
fn extract_fenced_json_block(raw: &str) -> Option<String> {
    if raw.matches("```").count() > 2 {
        return None;
    }
    let (open_idx, tag_len) = if let Some(i) = raw.find("```json") {
        (i, "```json".len())
    } else if let Some(i) = raw.find("```JSON") {
        (i, "```JSON".len())
    } else {
        let i = raw.find("```")?;
        (i, "```".len())
    };
    let after_open = &raw[open_idx + tag_len..];
    let close_rel = after_open.find("```")?;
    Some(after_open[..close_rel].to_string())
}

/// One utility call on the machine's utility model: it leaves its usage record and nothing else, no session
/// and no dispatch bookends. A busy utility instance makes it wait. Why: #2914, #2917.
pub fn dispatch_router_call(message: &str) -> Result<String> {
    let reply = crate::crew::utility::run_utility_single_shot(&crate::crew::utility::UtilityJob {
        role_id: crate::crew::loader::RADIO_ROUTER_ROLE_ID,
        message,
        timeout_seconds: ROUTER_CALL_CEILING_SECONDS,
        // One small fenced JSON object; the work single-shot default of 4096 was never needed. Why: #2914.
        max_tokens: 1024,
        config_path: None,
        base_url_override: None,
    })?;
    Ok(reply.content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, description: &str, hint: Option<&str>) -> CatalogEntry {
        CatalogEntry {
            id: id.to_string(),
            description: description.to_string(),
            hint: hint.map(str::to_string),
            // What every config authored before `accepts_args` existed compiles to. Why: #2050.
            accepts_args: true,
        }
    }

    fn entry_taking_no_args(id: &str, description: &str, hint: Option<&str>) -> CatalogEntry {
        CatalogEntry { accepts_args: false, ..entry(id, description, hint) }
    }

    fn fixture_catalog() -> Vec<CatalogEntry> {
        vec![
            entry("pr-list", "List open pull requests against the current repository.", None),
            entry("review", "Run the review pipeline against the current branch's diff.", Some("optional PR number")),
        ]
    }


    #[test]
    fn build_router_message_matches_frozen_golden() {
        let msg = build_router_message("review this when you get a sec", &fixture_catalog());
        let expected = "Available commands:\n\
             - pr-list: List open pull requests against the current repository.\n\
             - review: Run the review pipeline against the current branch's diff. (hint: optional PR number)\n\
             \n\
             The user's message:\n\
             ---\n\
             review this when you get a sec\n\
             ---\n\
             \n\
             Decide whether this message maps onto exactly one of the commands above, and \
             respond with exactly one fenced ```json block per your instructions.\n";
        assert_eq!(msg, expected, "byte-locked assembly drifted — see contract 6 in this module's doc");
    }

    #[test]
    fn build_router_message_trims_the_users_text() {
        let msg = build_router_message("  spaced out  \n", &fixture_catalog());
        assert!(msg.contains("---\nspaced out\n---"), "{msg}");
    }


    #[test]
    fn radio_router_role_prompt_matches_frozen_golden() {
        // A literal duplicate of the shipped template, compared against `include_str!` of the shipped path, never
        // `role_prompt`: an operator persona override would fail it. Why: #1701.
        const SHIPPED_TEMPLATE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/templates/builtin/roles/radio-router.md"
        ));
        let expected = "# Radio Router\n\
            \n\
            You take one short message from the user and decide which of a fixed list of commands it maps onto, if any.\n\
            \n\
            ## Your job\n\
            \n\
            Every call gives you:\n\
            1. A list of available commands, each with an id and a description of what it does.\n\
            2. The user's message.\n\
            \n\
            Decide whether the message clearly asks for ONE of the listed commands. If it does, name that command's id and pull out any trailing text the command should receive as its argument. If it does not clearly match any listed command — the message is ambiguous, open-ended, matches more than one command about equally well, or matches none of them — refuse instead of guessing.\n\
            \n\
            ## Output: exactly one JSON object, nothing else\n\
            \n\
            Emit exactly one fenced `json` block and no prose outside it.\n\
            \n\
            To route the message to a command:\n\
            \n\
            ```json\n\
            {\"command\": \"<the exact command id from the list>\", \"args\": \"<any trailing text the command should receive, or an empty string>\"}\n\
            ```\n\
            \n\
            To refuse:\n\
            \n\
            ```json\n\
            {\"refuse\": \"<a short, one-sentence reason>\"}\n\
            ```\n\
            \n\
            ## Rules\n\
            \n\
            - `command` MUST be copied EXACTLY from the list of available command ids you were given — never invent one, never guess at a close spelling, never combine two.\n\
            - Match on MEANING, not wording. A description states what a command does in one phrasing; the user asks in their own. A message asking for what a description describes — in ordinary synonyms, a paraphrase, or a shorter or longer form of the same request — names that command, and should be routed to it.\n\
            - A message that names a listed command by its id or its title (for example \"launch the review mission on my branch\") asks for that command. Extra words around the name, such as a branch, a file, or a place, are not a reason to refuse.\n\
            - When in doubt, refuse. A wrong refusal costs the user one extra step; a wrong route runs the wrong command. Refusing is always the safer answer. \"In doubt\" means you cannot tell which command is being asked for, or whether any is — it does not mean the user's words differ from the description's.\n\
            - `args` is free text — copy the user's own words that follow the command's intent, don't paraphrase or summarize them. Use an empty string when there is nothing left to carry over.\n\
            - Choose at most ONE command. Never chain commands, never describe a sequence of steps, never answer the message yourself — you are only choosing one existing command or declining, nothing else.\n";
        assert_eq!(
            SHIPPED_TEMPLATE, expected,
            "templates/builtin/roles/radio-router.md drifted from the frozen model-facing \
             text (contract 6) — a deliberate edit updates both this golden and the file \
             together. (Compared against the SHIPPED template directly, not through \
             `crate::crew::loader::role_prompt`, which would resolve an operator's own \
             persona override at `~/.darkmux/roles/radio-router.md` instead — see this \
             test's own doc.)"
        );
    }


    #[test]
    fn validate_router_output_valid_route() {
        let raw = "```json\n{\"command\": \"review\", \"args\": \"123\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert_eq!(
            decision,
            RouteDecision::Route { command: "review".to_string(), args: "123".to_string() }
        );
    }


    #[test]
    fn validate_router_output_drops_args_for_a_command_that_takes_none() {
        let catalog = vec![entry_taking_no_args("review", "Code review of the current changes.", Some("(no arguments)"))];
        let raw = "```json\n{\"command\": \"review\", \"args\": \"my working tree diff\"}\n```";
        assert_eq!(
            validate_router_output(raw, &catalog),
            RouteDecision::Route { command: "review".to_string(), args: String::new() },
            "a command declaring it takes no arguments must receive none"
        );
    }

    #[test]
    fn validate_router_output_keeps_args_for_a_command_that_takes_them() {
        // The inverted case: clearing `args` unconditionally would pass the test above.
        let catalog = vec![entry("pr-view", "Show one pull request.", Some("a PR number"))];
        let raw = "```json\n{\"command\": \"pr-view\", \"args\": \"482\"}\n```";
        assert_eq!(
            validate_router_output(raw, &catalog),
            RouteDecision::Route { command: "pr-view".to_string(), args: "482".to_string() },
            "an `accepts_args` still forwards the seat's argument verbatim"
        );
    }

    #[test]
    fn validate_router_output_valid_route_case_insensitive_resolves_to_catalog_case() {
        let catalog = vec![entry("Pr-View", "View a PR.", None)];
        let raw = "```json\n{\"command\": \"pr-view\", \"args\": \"\"}\n```";
        let decision = validate_router_output(raw, &catalog);
        assert_eq!(decision, RouteDecision::Route { command: "Pr-View".to_string(), args: String::new() });
    }

    #[test]
    fn validate_router_output_out_of_catalog_command_refuses() {
        let raw = "```json\n{\"command\": \"not-advertised\", \"args\": \"\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("not-advertised"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn validate_router_output_malformed_json_refuses() {
        let raw = "```json\n{not even json\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("valid JSON"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn validate_router_output_no_fenced_block_and_not_bare_json_refuses() {
        let raw = "sure, I'll route this for you: /review";
        let decision = validate_router_output(raw, &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("valid JSON"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    #[test]
    fn validate_router_output_explicit_refusal_token_relays_the_reason() {
        let raw = "```json\n{\"refuse\": \"this reads as a question about the codebase in general, not a command\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert_eq!(
            decision,
            RouteDecision::Refuse {
                reason: "this reads as a question about the codebase in general, not a command".to_string()
            }
        );
    }

    /// Why: #1698.
    #[test]
    fn validate_router_output_object_with_both_command_and_refuse_keys_refuses() {
        let raw = "```json\n{\"command\": \"review\", \"refuse\": \"too ambiguous to route\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert!(
            matches!(decision, RouteDecision::Refuse { .. }),
            "a confused response naming both `command` and `refuse` must refuse, not route: {decision:?}"
        );
    }

    #[test]
    fn validate_router_output_empty_refuses() {
        let decision = validate_router_output("", &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("no output"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
        let decision = validate_router_output("   \n  ", &fixture_catalog());
        assert!(matches!(decision, RouteDecision::Refuse { .. }));
    }

    #[test]
    fn validate_router_output_bare_json_without_fence_still_parses() {
        // Some models skip the fence.
        let raw = "{\"command\": \"pr-list\", \"args\": \"\"}";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert_eq!(decision, RouteDecision::Route { command: "pr-list".to_string(), args: String::new() });
    }

    #[test]
    fn validate_router_output_single_line_fenced_block_still_parses() {
        let raw = "```json {\"command\": \"pr-list\", \"args\": \"\"} ```";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert_eq!(decision, RouteDecision::Route { command: "pr-list".to_string(), args: String::new() });
    }

    /// Why: #1698.
    #[test]
    fn validate_router_output_multiple_fenced_json_blocks_refuses() {
        let raw = "```json\n{\"command\": \"pr-list\", \"args\": \"\"}\n```\n\
                   On second thought:\n\
                   ```json\n{\"command\": \"review\", \"args\": \"\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("valid JSON"), "{reason}"),
            other => panic!(
                "a response carrying more than one fenced json block must refuse, never guess \
                 which is authoritative: {other:?}"
            ),
        }
    }

    /// Why: #1702.
    #[test]
    fn validate_router_output_bare_fence_before_the_json_block_refuses() {
        let raw = "```\nscratch thoughts here\n```\n```json\n{\"command\": \"pr-list\", \"args\": \"\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert!(matches!(decision, RouteDecision::Refuse { .. }), "{decision:?}");
    }

    /// The inverted case: trailing prose after a single block still routes.
    #[test]
    fn validate_router_output_single_fenced_json_block_with_trailing_prose_still_routes() {
        let raw = "```json\n{\"command\": \"pr-list\", \"args\": \"\"}\n```\nHope that helps!";
        let decision = validate_router_output(raw, &fixture_catalog());
        assert_eq!(decision, RouteDecision::Route { command: "pr-list".to_string(), args: String::new() });
    }

    #[test]
    fn validate_router_output_object_matching_neither_shape_refuses() {
        let raw = "```json\n{\"foo\": \"bar\"}\n```";
        let decision = validate_router_output(raw, &fixture_catalog());
        match decision {
            RouteDecision::Refuse { reason } => assert!(reason.contains("route-or-refuse contract"), "{reason}"),
            other => panic!("expected a refusal, got {other:?}"),
        }
    }


    #[test]
    fn route_with_empty_catalog_refuses_without_invoking_call() {
        let mut called = false;
        let mut call = |_msg: &str| -> Result<String> {
            called = true;
            Ok("{\"refuse\": \"should never be reached\"}".to_string())
        };
        let decision = route("do something", &[], &mut call);
        assert!(matches!(decision, RouteDecision::Refuse { .. }));
        assert!(!called, "an empty catalog must never dispatch a model call");
    }

    #[test]
    fn route_with_empty_text_refuses_without_invoking_call() {
        let mut called = false;
        let mut call = |_msg: &str| -> Result<String> {
            called = true;
            Ok("{\"refuse\": \"should never be reached\"}".to_string())
        };
        let decision = route("   \n  ", &fixture_catalog(), &mut call);
        assert!(matches!(decision, RouteDecision::Refuse { .. }));
        assert!(!called, "empty/whitespace-only text must never dispatch a model call");
    }

    #[test]
    fn route_relays_a_valid_canned_route_through_the_call_seam() {
        let mut call = |_msg: &str| -> Result<String> { Ok("```json\n{\"command\": \"review\", \"args\": \"\"}\n```".to_string()) };
        let decision = route("please review this", &fixture_catalog(), &mut call);
        assert_eq!(decision, RouteDecision::Route { command: "review".to_string(), args: String::new() });
    }

    /// Why: #2042.
    #[test]
    fn route_turns_a_call_error_into_unavailable_not_a_refusal() {
        let mut call = |_msg: &str| -> Result<String> { Err(anyhow::anyhow!("dispatch failed: no model loaded")) };
        let decision = route("please review this", &fixture_catalog(), &mut call);
        match decision {
            // flow-action-guard:allow — error prose, not an action
            RouteDecision::Unavailable { error } => assert!(error.contains("dispatch failed"), "{error}"),
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }


    /// Why: #2917. Wall-clock (`recv_timeout`), so the call holds for 20x the bound.
    #[test]
    #[serial_test::serial]
    fn route_and_record_bounded_hands_back_the_receiver_when_the_call_outlives_the_bound() {
        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        let catalog = fixture_catalog();
        let slow = |_msg: &str| -> Result<String> {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Ok("```json\n{\"command\": \"review\", \"args\": \"\"}\n```".to_string())
        };
        let wait = route_and_record_bounded(
            "review this".to_string(),
            catalog,
            RadioSurface::Cli,
            slow,
            std::time::Duration::from_millis(20),
        );
        let RouteWait::Slow(rx) = wait else {
            panic!("a call still running past the bound must hand back the receiver, not a decision");
        };
        assert_eq!(
            rx.recv().expect("the decision still arrives"),
            RouteDecision::Route { command: "review".to_string(), args: String::new() }
        );

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    /// Why: #2917.
    #[test]
    #[serial_test::serial]
    fn route_and_record_bounded_hands_back_the_decision_when_the_call_is_prompt() {
        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        let prompt = |_msg: &str| -> Result<String> { Ok("```json\n{\"refuse\": \"no\"}\n```".to_string()) };
        let wait = route_and_record_bounded(
            "hello".to_string(),
            fixture_catalog(),
            RadioSurface::Cli,
            prompt,
            std::time::Duration::from_secs(5),
        );
        let RouteWait::Done(decision) = wait else {
            panic!("a prompt call must hand back its decision, not a receiver");
        };
        assert_eq!(decision, RouteDecision::Refuse { reason: "no".to_string() });

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    /// Why: #2917.
    #[test]
    #[serial_test::serial]
    fn route_and_record_bounded_reads_a_dead_routing_thread_as_unavailable() {
        let flows = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_FLOWS_DIR", flows.path()) };

        let dies = |_msg: &str| -> Result<String> { panic!("the routing call blew up") };
        let wait = route_and_record_bounded(
            "hello".to_string(),
            fixture_catalog(),
            RadioSurface::Cli,
            dies,
            std::time::Duration::from_secs(5),
        );
        let RouteWait::Done(decision) = wait else {
            panic!("a dead routing thread must resolve, not hand back a receiver nobody will send on");
        };
        assert!(matches!(decision, RouteDecision::Unavailable { .. }), "{decision:?}");

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn compile_catalog_lists_every_launchable_config_sorted_with_its_summary_sentence() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        let dir = tmp.path().join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("zzz-last.json"),
            serde_json::to_string(&serde_json::json!({
                "id": "zzz-last",
                "name": "ZZZ Last",
                "description": "Does the last thing. Then a long provenance paragraph the router must never read.",
                "phases": [{"id": "p", "tasks": [
                    {"id": "t", "reads": ["__panel_args__"], "steps": [{"id": "s", "kind": "procedural.noop"}]}
                ]}]
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("aaa-first.json"),
            serde_json::to_string(&serde_json::json!({
                "id": "aaa-first",
                "name": "AAA First",
                "description": "Does the first thing. More provenance.",
                "phases": []
            }))
            .unwrap(),
        )
        .unwrap();

        let catalog = compile_catalog().expect("no stale user files in this fixture");
        let ids: Vec<&str> = catalog.iter().map(|c| c.id.as_str()).collect();
        assert!(ids.is_sorted(), "catalog must be id-sorted: {ids:?}");
        for builtin in ["review", "machine-status"] {
            assert!(ids.contains(&builtin), "the built-in `{builtin}` must be launchable: {ids:?}");
        }
        let aaa = catalog.iter().find(|c| c.id == "aaa-first").expect("aaa-first must be listed");
        assert_eq!(aaa.description, "Does the first thing.");
        assert_eq!(aaa.hint.as_deref(), Some("(no arguments)"));
        assert!(!aaa.accepts_args);
        let zzz = catalog.iter().find(|c| c.id == "zzz-last").expect("zzz-last must be listed");
        assert_eq!(zzz.description, "Does the last thing.");
        assert_eq!(zzz.hint, None, "a config that reads `__panel_args__` takes text");
        assert!(zzz.accepts_args);

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    /// Why: #2918.
    #[test]
    #[serial_test::serial]
    fn compile_catalog_advertises_the_built_in_machine_status_command() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        let catalog = compile_catalog().expect("no stale user files in this fixture");
        let entry = catalog
            .iter()
            .find(|c| c.id == "machine-status")
            .unwrap_or_else(|| panic!("the built-in machine-status command must be advertised (#2918): {catalog:?}"));
        assert!(
            entry.description.to_ascii_lowercase().contains("loaded"),
            "the router reads the config summary, which must name the question it answers: {}",
            entry.description
        );
        assert!(!entry.accepts_args, "`machine status` takes no arguments");

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn the_router_message_names_each_builtin_mission_by_id_and_in_plain_words() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };
        let catalog = compile_catalog().expect("no stale user files in this fixture");
        let message = build_router_message("launch the review mission on my branch", &catalog);
        let line = |id: &str| {
            let prefix = format!("- {id}: ");
            message.lines().find(|l| l.starts_with(&prefix)).unwrap_or_else(|| panic!("no `{id}` line: {message}")).to_ascii_lowercase()
        };
        assert!(line("review").contains("review"), "{}", line("review"));
        let coder = line("coder-phase");
        assert!(coder.contains("failing test") && coder.contains("code"), "a fix-the-test request must find coder-phase: {coder}");
        assert!(!coder.contains("3-task") && !coder.contains('\u{2026}'), "no graph internals, not clipped: {coder}");
        assert!(!coder.contains("(no arguments)"), "coder-phase accepts a task via radio args: {coder}");
        let coder_entry = catalog.iter().find(|c| c.id == "coder-phase").expect("coder-phase in catalog");
        assert!(coder_entry.accepts_args, "coder-phase must accept args so radio forwards the task");
        let routed = route("fix the failing test in src/lib.rs", &catalog, &mut |_| {
            Ok(r#"```json
{"command": "coder-phase", "args": "fix the failing test in src/lib.rs"}
```"#
            .to_string())
        });
        assert_eq!(
            routed,
            RouteDecision::Route {
                command: "coder-phase".to_string(),
                args: "fix the failing test in src/lib.rs".to_string(),
            }
        );
        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn compile_catalog_falls_back_to_the_configs_name_when_it_has_no_description() {
        let tmp = tempfile::TempDir::new().unwrap();
        let prev = std::env::var("DARKMUX_HOME").ok();
        // SAFETY: this test is #[serial_test::serial].
        unsafe { std::env::set_var("DARKMUX_HOME", tmp.path()) };

        let dir = tmp.path().join("mission-configs");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("no-desc.json"),
            serde_json::to_string(&serde_json::json!({"id": "no-desc", "name": "No Desc", "phases": []})).unwrap(),
        )
        .unwrap();

        let catalog = compile_catalog().expect("no stale user files in this fixture");
        let found = catalog.iter().find(|c| c.id == "no-desc").expect("no-desc must be listed");
        assert_eq!(found.description, "No Desc");

        // SAFETY: this test is #[serial_test::serial].
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }

    /// Why: #3207.
    #[test]
    #[serial_test::serial]
    fn a_routing_call_on_an_unmanaged_utility_endpoint_goes_there_and_runs_no_lms() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            let mut buf = [0u8; 8192];
            loop {
                let n = conn.read(&mut buf).unwrap();
                req.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&req).to_string();
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let len = text[..head_end]
                        .lines()
                        .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap()))
                        .unwrap_or(0);
                    if req.len() >= head_end + 4 + len {
                        break;
                    }
                }
                if n == 0 {
                    break;
                }
            }
            let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"routed"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#;
            write!(conn, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
            String::from_utf8_lossy(&req).to_string()
        });

        let home = tempfile::TempDir::new().unwrap();
        let profiles = home.path().join("profiles.json");
        std::fs::write(
            &profiles,
            format!(
                r#"{{"profiles":{{"work":{{"models":[{{"id":"stub-worker","n_ctx":8000}}]}}}},"default_profile":"work",
                    "endpoints":{{"mlx-local":{{"url":"http://127.0.0.1:{port}/v1","dialect":"chat-completions-max-tokens"}}}},
                    "internal":{{"utility":{{"id":"mlx-util","n_ctx":8000,"endpoint":"mlx-local"}}}}}}"#
            ),
        )
        .unwrap();
        let lms_log = home.path().join("lms.log");
        let fake_lms = home.path().join("lms");
        std::fs::write(&fake_lms, format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 1\n", lms_log.display())).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_lms, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let set = |k: &str, v: &str| unsafe { std::env::set_var(k, v) };
        let prev: Vec<(&str, Option<String>)> =
            ["DARKMUX_PROFILES", "DARKMUX_LMS_BIN", "DARKMUX_LMSTUDIO_URL"].into_iter().map(|k| (k, std::env::var(k).ok())).collect();
        set("DARKMUX_PROFILES", profiles.to_str().unwrap());
        set("DARKMUX_LMS_BIN", fake_lms.to_str().unwrap());
        set("DARKMUX_LMSTUDIO_URL", "http://127.0.0.1:9");
        let reply = dispatch_router_call("review this when you get a sec");
        for (k, v) in prev {
            match v {
                Some(v) => set(k, &v),
                None => unsafe { std::env::remove_var(k) },
            }
        }
        assert_eq!(reply.expect("the routing call reaches the endpoint"), "routed");
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/chat/completions"), "{request}");
        assert!(request.contains(r#""model":"mlx-util""#), "the bare id: {request}");
        assert!(request.contains(r#""max_tokens":1024"#), "the endpoint's dialect: {request}");
        assert!(!lms_log.exists(), "`lms` ran: {:?}", std::fs::read_to_string(&lms_log));
    }
}
