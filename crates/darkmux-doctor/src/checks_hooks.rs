//! One row per hook rule, so every problem names its rule, plus an overview row (`hooks`) with the worst
//! status and a row for outbox files no rule owns: #2093.

use crate::{Check, Status};
use darkmux_flow::hooks::{HookRuleSummary, StallReason};
use darkmux_flow::{FlowAction, FlowScope};
use darkmux_types::config::{HookMatch, HookRule};
use std::collections::HashSet;
use std::path::Path;

pub(crate) fn check_hooks() -> Vec<Check> {
    // Test builds empty the config tier only behind `config_access`: #811.
    let provenance = darkmux_types::config_access::hooks_enabled_provenance();
    let enabled = darkmux_types::config_access::hooks_enabled();
    let rules = darkmux_types::config_access::hooks_rules();
    let outbox_dir = darkmux_types::config_access::hooks_outbox_dir();
    build_hooks_check(enabled, provenance, &rules, &outbox_dir, &crate::resolved_config_path())
}

/// Split from [`check_hooks`] since test builds have no config tier to inject rules through: #811.
fn build_hooks_check(
    enabled: bool,
    provenance: &str,
    rules: &[HookRule],
    outbox_dir: &Path,
    config_path: &Path,
) -> Vec<Check> {
    if !enabled {
        return vec![Check {
            name: "hooks".into(),
            status: Status::Pass,
            message: format!("disabled ({provenance})"),
            hint: None,
        }];
    }
    if rules.is_empty() {
        return vec![no_rules_check(provenance, outbox_dir, config_path)];
    }
    let summaries = darkmux_flow::hooks::summarize_configured_rules(rules, outbox_dir);
    let rule_checks: Vec<Check> = summaries
        .iter()
        .zip(rules)
        .map(|(s, rule)| rule_check(s, &rule.r#match.clone().unwrap_or_default(), config_path))
        .collect();
    let mut out = vec![overview_check(provenance, outbox_dir, &summaries, &rule_checks)];
    out.extend(rule_checks);
    let current_keys: HashSet<&str> = summaries.iter().map(|s| s.key.as_str()).collect();
    out.extend(stray_check(stray_outbox_files(&current_keys, outbox_dir)));
    out
}

fn no_rules_check(provenance: &str, outbox_dir: &Path, config_path: &Path) -> Check {
    Check {
        name: "hooks".into(),
        status: Status::Warn,
        message: format!("enabled ({provenance}) but no rules configured: outbox_dir={}", outbox_dir.display()),
        hint: Some(format!(
            "Add a rule to {}'s `hooks.rules`, e.g. `darkmux config set hooks.rules \
             '[{{\"match\":{{\"action\":\"dispatch.tool\",\"payload.tool_name\":\"create_finding\",\
             \"payload.ok\":true}},\"http\":\"http://127.0.0.1:8790/events\"}}]'`.",
            config_path.display()
        )),
    }
}

fn overview_check(provenance: &str, outbox_dir: &Path, summaries: &[HookRuleSummary], rule_checks: &[Check]) -> Check {
    let worst = rule_checks.iter().map(|c| c.status).max().unwrap_or(Status::Pass);
    let lines: Vec<String> =
        summaries.iter().zip(rule_checks).map(|(s, c)| format!("  #{}: {}", s.index, c.message)).collect();
    Check {
        name: "hooks".into(),
        status: worst,
        message: format!(
            "enabled ({provenance}): {} rule(s), outbox_dir={}\n{}",
            summaries.len(),
            outbox_dir.display(),
            lines.join("\n")
        ),
        hint: (worst != Status::Pass).then(|| "See the individual `hooks.rule.*` checks below for which rule(s).".into()),
    }
}

struct RuleFlag {
    text: String,
    status: Status,
    cause: FlagCause,
}

/// Decides the hint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FlagCause {
    Config,
    /// Editing the config will not clear it.
    Delivery,
}

impl RuleFlag {
    fn warn(text: impl Into<String>) -> Self {
        Self { text: text.into(), status: Status::Warn, cause: FlagCause::Config }
    }
    fn fail(text: impl Into<String>) -> Self {
        Self { text: text.into(), status: Status::Fail, cause: FlagCause::Config }
    }
    fn delivery(self) -> Self {
        Self { cause: FlagCause::Delivery, ..self }
    }
}

const DELIVERY_HINT: &str = "`darkmux flow status` shows this rule's delivery history.";

fn rule_check(s: &HookRuleSummary, rule_match: &HookMatch, config_path: &Path) -> Check {
    let flags = rule_flags(s, rule_match);
    let status = flags.iter().map(|f| f.status).max().unwrap_or(Status::Pass);
    let flag_str = if flags.is_empty() {
        String::new()
    } else {
        format!(" [{}]", flags.iter().map(|f| f.text.as_str()).collect::<Vec<_>>().join("; "))
    };
    let message = format!(
        "{} -> {} [{}, {}]{} (undelivered: {}){flag_str}",
        s.match_desc,
        darkmux_flow::hooks::display_url(&s.url),
        target_kind(s),
        signing(s),
        transform_suffix(s),
        s.undelivered
    );
    Check {
        name: format!("hooks.rule.{}", s.index),
        status,
        message,
        hint: rule_hint(&receiver_reason_lines(s), &last_error_lines(s), &flags, config_path),
    }
}

/// In the order the row prints them.
fn rule_flags(s: &HookRuleSummary, rule_match: &HookMatch) -> Vec<RuleFlag> {
    [
        empty_match_flag(s),
        refusal_flag(s),
        tailnet_unsigned_flag(s),
        dropped_writes_flag(s),
        stalled_flag(s),
        giving_up_flag(s),
        quarantined_flag(s),
        receiver_rejected_flag(s),
        observer_flag(rule_match),
        cannot_match_flag(rule_match),
        transform_failed_flag(s),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn empty_match_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    s.is_empty_match.then(|| RuleFlag::warn("EMPTY MATCH: matches nothing"))
}

/// A valid tailnet rule is never refused: #2135.
fn refusal_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    if let Some(problem) = s.destination_problem {
        return Some(RuleFlag::fail(format!("DESTINATION REFUSED: {}; refused at load", problem.describe())));
    }
    s.is_refused.then(|| RuleFlag::fail("URL REFUSED: neither loopback nor a Tailscale address; refused at load"))
}

/// The tailnet authenticates the peer, but the receiver cannot tell who sent the record: #2135.
fn tailnet_unsigned_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    (s.is_tailnet && !s.signed).then(|| {
        RuleFlag::warn(
            "TAILNET TARGET, UNSIGNED: attribution is unsigned; fine inside the tailnet, required beyond it",
        )
    })
}

/// Not a Fail: every other pending line is still delivered: #2093.
fn dropped_writes_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    (s.dropped_appends > 0).then(|| {
        RuleFlag::warn(format!(
            "{} write(s) dropped so far (over the outbox cap, or an append failure)",
            s.dropped_appends
        ))
        .delivery()
    })
}

/// The rule has stopped attempting deliveries.
fn stalled_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    s.stall.map(|why| RuleFlag::warn(format!("STALLED: {}", why.describe(s.index, s.cursor_write_failures))).delivery())
}

/// Invalid JSON, never redelivered.
fn quarantined_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    (s.quarantined_lines > 0)
        .then(|| RuleFlag::warn(format!("{} line(s) quarantined (invalid JSON: never redelivered)", s.quarantined_lines)).delivery())
}

/// Never keyed on `last_receiver_rejected`: one clean delivery replaces it, erasing every rejection before.
/// These lines are consumed, not retried: #2273.
fn receiver_rejected_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    if s.receiver_rejected_total == 0 {
        return None;
    }
    let last_clause = match s.last_receiver_rejected {
        Some(n) if !s.last_receiver_rejected_reasons.is_empty() => {
            format!("; {n} on the last delivery: the receiver's reason(s) below")
        }
        Some(n) => format!("; {n} on the last delivery"),
        None => String::new(),
    };
    Some(
        RuleFlag::warn(format!(
            "{} record(s) reported rejected by the receiver so far (request accepted, content \
             rejected: consumed, not retried){last_clause}",
            s.receiver_rejected_total
        ))
        .delivery(),
    )
}

/// Receiver text never joins a row's `message`: wrapped or quoted by the banner, it reaches column 0, where
/// it could forge a doctor row. Hint lines are indented and bounded: #2196.
fn receiver_reason_lines(s: &HookRuleSummary) -> Vec<String> {
    if s.receiver_rejected_total == 0 || s.last_receiver_rejected.is_none() {
        return Vec::new();
    }
    if s.last_receiver_rejected_reasons.is_empty() {
        return Vec::new();
    }
    darkmux_flow::hooks::rejection_reason_display_lines(
        &s.last_receiver_rejected_reasons,
        darkmux_flow::hooks::REJECTION_REASON_HINT_INDENT,
    )
}

/// The current state: a successful delivery clears `last_error`. Its text stays out of the message, since a
/// refused redirect embeds the receiver's `Location`: see [`receiver_reason_lines`].
fn giving_up_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    // A stalled rule gives up on nothing: its records wait: #3986.
    s.last_error.as_ref().filter(|_| s.stall.is_none()).map(|_| RuleFlag::warn("deliveries are giving up: the last error is below").delivery())
}

/// Sanitized and width-bounded: #2694.
fn last_error_lines(s: &HookRuleSummary) -> Vec<String> {
    let Some(err) = &s.last_error else { return Vec::new() };
    let mut lines = vec!["the last delivery's error:".to_string()];
    lines.extend(darkmux_flow::hooks::untrusted_display_lines(err, darkmux_flow::hooks::REJECTION_REASON_HINT_INDENT));
    lines
}

fn observer_flag(rule_match: &HookMatch) -> Option<RuleFlag> {
    hooks_match_risks_observing_the_observer(rule_match)
        .then(|| RuleFlag::warn("matches telemetry / a bare `*` action: the observer must not join the observed"))
}

/// Decided from the vocabulary, as `HookSink::new` decides, never from what today's records carry.
fn cannot_match_flag(rule_match: &HookMatch) -> Option<RuleFlag> {
    let configured = rule_match.action.as_deref()?;
    if darkmux_flow::hooks::action_pattern_can_match(configured) {
        return None;
    }
    Some(RuleFlag::warn(format!(
        "CANNOT MATCH: action=\"{configured}\" matches no action darkmux writes \
         (actions are spelled `<scope>.<event>`)"
    )))
}

/// Refuses this rule only; the rest of the sink keeps running: #2183.
fn transform_failed_flag(s: &HookRuleSummary) -> Option<RuleFlag> {
    match (&s.transform_name, &s.transform_status) {
        (Some(name), Some(Err(reason))) => Some(RuleFlag::fail(format!("TRANSFORM `{name}` FAILED TO LOAD: {reason}"))),
        _ => None,
    }
}

/// `[FAILED]` stands in for the hash when the transform did not load.
fn transform_suffix(s: &HookRuleSummary) -> String {
    match (&s.transform_name, &s.transform_status) {
        (Some(name), Some(Ok(hash))) => format!(", transform: {name} (blake3:{hash})"),
        (Some(name), Some(Err(_))) => format!(", transform: {name} [FAILED]"),
        _ => String::new(),
    }
}

/// `file` is the no-network transport, with no URL policy: #2183.
fn target_kind(s: &HookRuleSummary) -> &'static str {
    if s.destination_problem.is_some() {
        "refused"
    } else if s.is_file {
        "file"
    } else if s.is_loopback {
        "loopback"
    } else if s.is_tailnet {
        "tailnet"
    } else {
        "refused"
    }
}

/// `n/a` where no request is ever signed.
fn signing(s: &HookRuleSummary) -> &'static str {
    if s.is_file || s.destination_problem.is_some() {
        "n/a"
    } else if s.signed && s.stall == Some(StallReason::SigningSecretUnreadable) {
        "signing secret unreadable"
    } else if s.signed && s.last_delivery_ts.is_none() {
        // No drainer has read the secret for a delivery yet, and doctor does not: #2135, #3986.
        "signing configured"
    } else if s.signed {
        "signed"
    } else if s.signature_left_out {
        "unsigned: `attribution_headers` is false, so its signing secret is not used"
    } else {
        "unsigned"
    }
}

/// The other side's words before advice, then the cure for each kind of flag on the row.
fn rule_hint(reason_lines: &[String], error_lines: &[String], flags: &[RuleFlag], config_path: &Path) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if !reason_lines.is_empty() {
        lines.push("the receiver's stated reason(s) for the last rejection:".into());
        lines.extend(reason_lines.iter().cloned());
    }
    lines.extend(error_lines.iter().cloned());
    if flags.iter().any(|f| f.cause == FlagCause::Config) {
        lines.push(format!("Fix this rule in {} (or `darkmux config set hooks.rules ...`).", config_path.display()));
    }
    if flags.iter().any(|f| f.cause == FlagCause::Delivery) {
        lines.push(DELIVERY_HINT.into());
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Read off [`FlowAction`], so a new instrument is covered without touching this check.
fn is_telemetry_sample(action: &FlowAction) -> bool {
    action.scope() == Some(FlowScope::Telemetry) || *action == FlowAction::MachineTelemetry
}

fn telemetry_actions() -> impl Iterator<Item = &'static str> {
    FlowAction::KNOWN_WIRE
        .iter()
        .copied()
        .filter(|wire| FlowAction::parse_known(wire).is_ok_and(|a| is_telemetry_sample(&a)))
}

/// The observer must not join the observed. Decided by the sink's own matcher, so a rule is flagged exactly
/// when it would send a telemetry record: #2093.
fn hooks_match_risks_observing_the_observer(m: &HookMatch) -> bool {
    // `warn` is the level detector firings are written at.
    telemetry_actions().flat_map(|action| ["info", "warn"].map(|level| (action, level))).any(|(action, level)| {
        // Through the one flow reader, like every other consumer: #3035.
        let line = serde_json::json!({
            "ts": "", "level": level, "category": "telemetry", "tier": "local",
            "stage": "dispatch", "action": action, "handle": ""
        })
        .to_string();
        let record = darkmux_flow::reader::parse_record(&line)
            .expect("a synthetic telemetry record is a valid FlowRecord");
        darkmux_flow::hooks::hook_match(m, &record)
    })
}

/// Named, rather than taking up disk forever: #2093.
fn stray_check(mut stray: Vec<StrayOutbox>) -> Option<Check> {
    if stray.is_empty() {
        return None;
    }
    // Name order, not `read_dir` order, so the row is stable run to run.
    stray.sort_by(|a, b| a.path.cmp(&b.path));
    let details: Vec<String> = stray
        .iter()
        .map(|s| {
            let name = s.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let siblings =
                if s.siblings.is_empty() { String::new() } else { format!("; siblings: {}", s.siblings.join(", ")) };
            format!("{name} ({} undelivered line(s){siblings})", s.undelivered)
        })
        .collect();
    Some(Check {
        name: "hooks.stray".into(),
        status: Status::Warn,
        message: format!("{} outbox file(s) belong to no currently-configured rule: {}", stray.len(), details.join(", ")),
        hint: Some(
            "A rule was removed or edited since these were written. `darkmux flow drain --file <path> \
             --to <loopback url>` delivers a stray file's undelivered lines before you delete it; once \
             undelivered is 0, it (and its sibling sidecars) are safe to remove."
                .into(),
        ),
    })
}

/// With what an operator deciding "safe to delete?" needs.
struct StrayOutbox {
    path: std::path::PathBuf,
    undelivered: usize,
    siblings: Vec<String>,
}

/// A new per-rule sidecar in `darkmux_flow::hooks` belongs here too: an operator deciding what is safe to
/// delete reads this list.
const HOOK_SIDECAR_SUFFIXES: &[&str] =
    &[".cursor", ".last", ".dropped", ".rejected", ".heartbeat", ".drain.lock", ".outbox.jsonl.quarantine"];

/// `current_keys` come from `HookRuleSummary::key`, never recomputed here: a `file` rule has no `http`, so
/// keying on that would call its real outbox stray: #2183.
fn stray_outbox_files(
    current_keys: &HashSet<&str>,
    outbox_dir: &Path,
) -> Vec<StrayOutbox> {
    let Ok(entries) = std::fs::read_dir(outbox_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter_map(|path| {
            let name = path.file_name().and_then(|n| n.to_str())?;
            let key = name.strip_suffix(".outbox.jsonl")?;
            if current_keys.contains(key) {
                return None;
            }
            // Without its `.cursor` sidecar the count starts at 0, which only overcounts.
            let cursor = std::fs::read_to_string(outbox_dir.join(format!("{key}.cursor")))
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(0);
            let undelivered = darkmux_flow::hooks::undelivered_line_count(&path, cursor);
            let siblings: Vec<String> = HOOK_SIDECAR_SUFFIXES
                .iter()
                .map(|suffix| format!("{key}{suffix}"))
                .filter(|sibling_name| outbox_dir.join(sibling_name).exists())
                .collect();
            Some(StrayOutbox { path, undelivered, siblings })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_check_block;
    use crate::tests::strip_ansi;


    #[serial_test::serial]
    #[test]
    fn check_hooks_disabled_by_default_is_pass() {
        let prev = std::env::var("DARKMUX_HOOKS_ENABLED").ok();
        unsafe { std::env::remove_var("DARKMUX_HOOKS_ENABLED"); }
        let checks = check_hooks();
        assert_eq!(checks.len(), 1, "disabled → the one overview check, no per-rule checks");
        let check = &checks[0];
        assert_eq!(check.status, Status::Pass, "{}", check.message);
        assert!(check.message.contains("disabled"), "{}", check.message);
        // No env and no config tier in test builds: #811.
        assert!(check.message.contains("default"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_ENABLED", v),
                None => std::env::remove_var("DARKMUX_HOOKS_ENABLED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_hooks_enabled_with_no_rules_warns() {
        let prev = std::env::var("DARKMUX_HOOKS_ENABLED").ok();
        unsafe { std::env::set_var("DARKMUX_HOOKS_ENABLED", "true"); }
        let checks = check_hooks();
        assert_eq!(checks.len(), 1);
        let check = &checks[0];
        assert_eq!(check.status, Status::Warn, "{}", check.message);
        assert!(check.message.contains("no rules"), "{}", check.message);
        assert!(check.hint.is_some());
        assert!(check.message.contains("env"), "{}", check.message);
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_ENABLED", v),
                None => std::env::remove_var("DARKMUX_HOOKS_ENABLED"),
            }
        }
    }

    #[serial_test::serial]
    #[test]
    fn check_hooks_names_the_config_file_under_darkmux_home() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let prev = std::env::var("DARKMUX_HOOKS_ENABLED").ok();
        unsafe { std::env::set_var("DARKMUX_HOOKS_ENABLED", "true") };
        let hint = check_hooks().remove(0).hint;
        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_HOOKS_ENABLED", v),
                None => std::env::remove_var("DARKMUX_HOOKS_ENABLED"),
            }
        }
        let want = state.path().join("config.json");
        let hint = hint.unwrap();
        assert!(hint.starts_with(&format!("Add a rule to {}'s `hooks.rules`", want.display())), "{hint}");
    }

    /// Why: #2093.
    #[test]
    fn hooks_check_rollup_flags_attach_to_the_right_rule() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![
            HookRule {
                r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
                http: Some("http://127.0.0.1:8790/events".to_string()),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
            HookRule {
                r#match: None,
                http: Some("http://127.0.0.1:9000/x".to_string()),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
            HookRule {
                r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
                http: Some("http://10.0.0.5:8790/x".to_string()),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
        ];
        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        assert_eq!(checks.len(), 4, "1 overview + 3 per-rule checks");

        let overview = checks.iter().find(|c| c.name == "hooks").unwrap();
        assert_eq!(overview.status, Status::Fail, "worst of the three rules: a non-loopback rule is a hard block");

        let healthy = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(healthy.status, Status::Pass, "{}", healthy.message);
        assert!(healthy.message.contains(&live_action()), "{}", healthy.message);
        assert!(healthy.message.contains("undelivered"), "{}", healthy.message);

        let empty_match = checks.iter().find(|c| c.name == "hooks.rule.1").unwrap();
        assert_eq!(empty_match.status, Status::Warn, "{}", empty_match.message);
        assert!(empty_match.message.contains("EMPTY MATCH"), "{}", empty_match.message);
        assert!(!empty_match.message.contains("REFUSED"), "rule 1's own flags only: {}", empty_match.message);

        // 10.0.0.5 is neither loopback nor a Tailscale address (100.64.0.0/10, `.ts.net`).
        let refused = checks.iter().find(|c| c.name == "hooks.rule.2").unwrap();
        assert_eq!(refused.status, Status::Fail, "{}", refused.message);
        assert!(refused.message.contains("URL REFUSED"), "{}", refused.message);
        assert!(!refused.message.contains("EMPTY MATCH"), "rule 2's own flags only: {}", refused.message);
    }

    /// Why: #3726.
    #[test]
    fn no_hook_row_prints_a_credential_from_a_rule() {
        let tmp = tempfile::TempDir::new().unwrap();
        let literal = darkmux_types::config::HeaderValue::Literal("Bearer s3cret".to_string());
        let rules: Vec<HookRule> = ["http://127.0.0.1:8790/e?token=s3cret", "http://kain:s3cret@127.0.0.1:8790/e", "http://10.0.0.5/e?key=s3cret"]
            .into_iter()
            .map(|url| HookRule {
                r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
                http: Some(url.to_string()),
                headers: Some([("Authorization".to_string(), literal.clone())].into()),
                ..Default::default()
            })
            .collect();
        let rows = format!("{:?}", build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH)));
        assert!(!rows.contains("s3cret") && rows.contains("redacted-by-darkmux"), "{rows}");
    }

    /// Why: #2135.
    #[test]
    fn hooks_check_accepts_tailnet_target_and_warns_when_unsigned() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
            http: Some("http://100.64.1.2:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.status, Status::Warn, "{}", rule.message);
        assert!(!rule.message.contains("URL REFUSED"), "a valid tailnet target is not refused: {}", rule.message);
        assert!(rule.message.contains("[tailnet, unsigned]"), "{}", rule.message);
        assert!(rule.message.contains("TAILNET TARGET, UNSIGNED"), "{}", rule.message);
    }

    /// Why: #2135.
    #[test]
    fn hooks_check_tailnet_target_signed_is_pass() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
            http: Some("http://100.64.1.2:8790/events".to_string()),
            signing_secret_keychain_item: Some("darkmux-hook-0".to_string()),
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.status, Status::Pass, "{}", rule.message);
        assert!(rule.message.contains("[tailnet, signing configured]"), "{}", rule.message);
    }

    /// Why: #2093.
    #[test]
    fn hooks_check_warns_on_telemetry_or_bare_star_match() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![
            HookRule {
                r#match: Some(HookMatch { action: Some("telemetry.tokens".to_string()), ..Default::default() }),
                http: Some("http://127.0.0.1:8790/a".to_string()),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
            HookRule {
                r#match: Some(HookMatch { action: Some("*".to_string()), ..Default::default() }),
                http: Some("http://127.0.0.1:8790/b".to_string()),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
        ];
        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let telemetry = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(telemetry.status, Status::Warn, "{}", telemetry.message);
        assert!(telemetry.message.contains("observer must not join the observed"), "{}", telemetry.message);

        let bare_star = checks.iter().find(|c| c.name == "hooks.rule.1").unwrap();
        assert_eq!(bare_star.status, Status::Warn, "{}", bare_star.message);
        assert!(bare_star.message.contains("observer must not join the observed"), "{}", bare_star.message);
    }

    fn one_rule_matching(action: &str) -> Vec<darkmux_types::config::HookRule> {
        vec![hook_rule(Some(action), Some("http://127.0.0.1:8790/events"))]
    }

    fn rule_row(action: &str) -> Check {
        let tmp = tempfile::TempDir::new().unwrap();
        let checks = build_hooks_check(true, "config.json", &one_rule_matching(action), tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        named(&checks, "hooks.rule.0").clone()
    }

    /// Why: #3036.
    #[test]
    fn hooks_check_warns_on_a_rule_written_against_a_retired_spelling() {
        // flow-action-guard:allow-start — an old spelling is this test's input
        for old in ["dispatch complete", "dispatch *", "sprint *"] {
            // flow-action-guard:allow-end
            let rule = rule_row(old);
            assert_eq!(rule.status, Status::Warn, "{old}: {}", rule.message);
            assert!(rule.message.contains("CANNOT MATCH"), "{old}: {}", rule.message);
        }
    }

    /// No writer emits any `crawl.*` action any more.
    #[test]
    fn hooks_check_warns_on_a_glob_that_matches_no_action() {
        // flow-action-guard:allow — a retired action is this test's input
        for pattern in ["dispatchh.*", "crawl.finding", "crawl.*"] {
            let rule = rule_row(pattern);
            assert_eq!(rule.status, Status::Warn, "{pattern}: {}", rule.message);
            assert!(rule.message.contains("CANNOT MATCH"), "{pattern}: {}", rule.message);
        }
    }

    /// A bare `*` warns for the observer check, never for CANNOT MATCH.
    #[test]
    fn hooks_check_passes_a_rule_that_can_match() {
        let action = live_action();
        let glob = format!("{}.*", action.split('.').next().unwrap());
        for pattern in [action.as_str(), glob.as_str()] {
            let rule = rule_row(pattern);
            assert_eq!(rule.status, Status::Pass, "{pattern}: {}", rule.message);
        }
        let rule = rule_row("*");
        assert!(!rule.message.contains("CANNOT MATCH"), "{}", rule.message);
    }

    /// Every row `print_report` and what it calls print at column 0: the header, the verdict banner and the
    /// summary. A forged one could say a broken machine is fine: #2196.
    const DOCTOR_FLUSH_LEFT_ROWS: &[&str] =
        &["darkmux doctor —", "● ok", "● needs attention —", "● broken —", "all ", " pass, "];

    /// [`DOCTOR_FLUSH_LEFT_ROWS`]' vocabulary, each as long as a plausible whole row.
    const DOCTOR_FORGERY_PAYLOADS: &[&str] = &[
        "33 pass, 2 warn: workable but worth a look",
        "● needs attention: everything looks fine here",
        "● ok: every check passed",
        "darkmux doctor: 35 checks",
        "all 35 checks passed",
    ];

    /// Only a wrapped continuation can put receiver text at column 0.
    fn doctor_wrapped_continuations(lines: &[String], width: usize) -> Vec<String> {
        let mut out = Vec::new();
        for line in lines {
            let visible = strip_ansi(line);
            let chars: Vec<char> = visible.chars().collect();
            let mut start = width;
            while start < chars.len() {
                out.push(chars[start..].iter().take(width).collect::<String>());
                start += width;
            }
        }
        out
    }

    /// Its block is rendered at 100 columns, doctor's default: shells do not export `COLUMNS`, so a narrower
    /// terminal wraps doctor's lines: #2196.
    fn doctor_rejection_check(reason: &str) -> Check {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            serde_json::json!({
                "ts": "2026-01-01T00:00:00Z",
                "ok": true,
                "last_receiver_rejected": 1,
                "last_receiver_rejected_reasons": [reason],
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        checks.into_iter().find(|c| c.name == "hooks.rule.0").unwrap()
    }

    fn doctor_rejection_block(reason: &str) -> Vec<String> {
        render_check_block(&doctor_rejection_check(reason), 100)
    }

    /// Puts the quoted reason back in the live row's `message`. Built from the live row, so the precondition
    /// never tunes against a line the renderer does not print.
    fn doctor_inline_block(reason: &str) -> Vec<String> {
        let live = doctor_rejection_check(reason);
        let quoted =
            darkmux_flow::hooks::format_rejection_reasons_for_display(std::slice::from_ref(&reason.to_string()));
        render_check_block(
            &Check { message: format!("{} ({quoted})", live.message), ..live },
            100,
        )
    }

    /// First finds where each payload really lands at column 0 in the inline form, since a guessed fixture could
    /// pass while proving nothing. Why: #2196.
    #[test]
    fn doctor_reason_cannot_forge_a_flush_left_row() {
        let widths = [60usize, 72, 80, 100, 120];
        let mut proven: Vec<(String, usize, usize)> = Vec::new();

        for payload in DOCTOR_FORGERY_PAYLOADS {
            for width in widths {
                // A longer filler would push part of the payload past the sanitizer's bound.
                let max_filler =
                    darkmux_flow::hooks::MAX_REJECTION_REASON_DISPLAY_WIDTH.saturating_sub(payload.chars().count() + 3);
                for filler in 0..=max_filler {
                    let reason = format!("{} {payload}", "z".repeat(filler));
                    if doctor_wrapped_continuations(&doctor_inline_block(&reason), width)
                        .iter()
                        .any(|c| c.starts_with(payload))
                    {
                        proven.push(((*payload).to_string(), width, filler));
                        break;
                    }
                }
            }
        }

        assert!(
            !proven.is_empty(),
            "the precondition found no forgeable (payload, width, filler) at all: this test would prove nothing"
        );
        println!("doctor inline forgeries proven (payload, terminal width, filler): {proven:#?}");

        // No continuation may begin with any flush-left row, not only its own payload.
        for (payload, _width, filler) in &proven {
            let reason = format!("{} {payload}", "z".repeat(*filler));
            let block = doctor_rejection_block(&reason);
            for w in widths {
                for continuation in doctor_wrapped_continuations(&block, w) {
                    for row in DOCTOR_FLUSH_LEFT_ROWS {
                        assert!(
                            !continuation.starts_with(row),
                            "width {w}: a wrapped continuation forges doctor's flush-left row {row:?} \
                             (payload {payload:?}, filler {filler}): {continuation:?}"
                        );
                    }
                }
            }
        }
    }

    /// Holds for any row a later change adds, not only for known text. Why: #2196.
    #[test]
    fn every_doctor_reason_line_is_indented_and_narrower_than_the_supported_width() {
        // An unbroken run, 2-column characters, and a realistic reason.
        let reasons =
            ["q".repeat(400), "漢".repeat(200), "payload field \"file\" must be a non-empty string".to_string()];
        let min_width = darkmux_flow::hooks::MIN_SUPPORTED_TERMINAL_WIDTH;

        for reason in reasons {
            let block = doctor_rejection_block(&reason);
            let mut reason_lines = 0usize;
            for line in &block {
                let visible = strip_ansi(line);
                // Only a reason line carries a quote.
                if !visible.contains('"') {
                    continue;
                }
                reason_lines += 1;
                assert!(
                    visible.starts_with("        "),
                    "doctor reason line is not indented: {visible:?}"
                );
                let w = darkmux_flow::hooks::display_columns(&visible);
                assert!(w < min_width, "doctor reason line is {w} columns, must stay under {min_width}: {visible:?}");
            }
            assert!(reason_lines > 0, "the fixture must actually produce reason lines: {block:?}");
        }
    }

    /// With its `rule_key`, which names its sidecar files.
    fn rejection_fixture_rule() -> (darkmux_types::config::HookRule, String) {
        use darkmux_types::config::{HookMatch, HookRule};
        let m = HookMatch { action: Some(live_action()), ..Default::default() };
        let url = "http://127.0.0.1:8790/events".to_string();
        let key = darkmux_flow::hooks::rule_key(&m, &url);
        (
            HookRule {
                r#match: Some(m),
                http: Some(url),
                signing_secret_keychain_item: None,
                file: None,
                transform: None,
                headers: None,
                attribution_headers: None,
                extras: Default::default(),
            },
            key,
        )
    }

    /// The `hook.fired` record is a point-in-time event a later doctor run cannot see. Why: #2273.
    #[test]
    fn hooks_check_warns_on_receiver_rejected_last_delivery() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected":3}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "3").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.status, Status::Warn, "{}", rule.message);
        assert!(rule.message.contains("3 record(s) reported rejected by the receiver"), "{}", rule.message);
        assert!(rule.message.contains("3 on the last delivery"), "{}", rule.message);
    }

    /// Why: #2196.
    #[test]
    fn hooks_check_names_the_receivers_last_rejection_reason_when_present() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected":1,"last_receiver_rejected_reasons":["payload field \"file\" must be a non-empty string"]}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.status, Status::Warn, "{}", rule.message);
        // The sidecar is written past the producer's own bound, so this proves the text is sanitized again when read.
        // The count rides the message, the receiver's words only the hint: #2196.
        assert!(
            rule.message.contains("1 on the last delivery"),
            "the count must still ride the message: {}",
            rule.message
        );
        assert!(
            !rule.message.contains("payload field"),
            "receiver text must NOT ride the message any more: {}",
            rule.message
        );
        let hint = rule.hint.as_deref().unwrap_or_default();
        // Rejoined, since the hint wraps the reason across lines.
        let rejoined = hint.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            rejoined.contains("\"payload field \\\"file\\\" must be a non-empty string\""),
            "the receiver's own reason must still be named, quoted and escaped: {hint}"
        );
    }

    /// Why: #2196.
    #[test]
    fn hooks_check_omits_the_reason_clause_when_none_was_recorded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected":3}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "3").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.message.matches("3 on the last delivery").count(), 1, "{}", rule.message);
        assert!(!rule.message.contains("()"), "no empty parens when there's no reason: {}", rule.message);
    }

    /// One clean delivery replaces the `.last` sidecar whole. Why: #2273.
    #[test]
    fn hooks_check_still_warns_after_a_later_clean_delivery_erased_the_last_value() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        // What one clean delivery leaves behind after 400 rejected ones.
        std::fs::write(tmp.path().join(format!("{key}.last")), r#"{"ts":"2026-01-01T00:00:00Z","ok":true}"#).unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "400").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(
            rule.status,
            Status::Warn,
            "400 rejections must not be erased by the one clean delivery that followed them: {}",
            rule.message
        );
        assert!(rule.message.contains("400 record(s) reported rejected by the receiver"), "{}", rule.message);
        assert!(
            !rule.message.contains("on the last delivery"),
            "the last delivery was clean: the message must not claim otherwise: {}",
            rule.message
        );
    }

    /// Why: #2273.
    #[test]
    fn hooks_check_stays_quiet_when_last_delivery_was_cleanly_accepted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (rule_cfg, key) = rejection_fixture_rule();
        let rules = vec![rule_cfg];
        std::fs::write(tmp.path().join(format!("{key}.last")), r#"{"ts":"2026-01-01T00:00:00Z","ok":true}"#).unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let rule = checks.iter().find(|c| c.name == "hooks.rule.0").unwrap();
        assert_eq!(rule.status, Status::Pass, "{}", rule.message);
        assert!(!rule.message.contains("rejected"), "{}", rule.message);
    }

    /// Why: #2093.
    #[test]
    fn hooks_check_warns_on_stray_outbox_file() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        // Its key matches no current rule's `rule_key`.
        std::fs::write(tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.outbox.jsonl"), "").unwrap();

        // A sidecar missing from `HOOK_SIDECAR_SUFFIXES` is left behind by whoever acts on this listing: #2273.
        std::fs::write(tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.rejected"), "5").unwrap();
        std::fs::write(tmp.path().join("127.0.0.1-9999-deadbeefdeadbeef.heartbeat"), "").unwrap();

        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        let stray = checks.iter().find(|c| c.name == "hooks.stray").expect("a stray-file check must be present");
        assert_eq!(stray.status, Status::Warn, "{}", stray.message);
        assert!(stray.message.contains("127.0.0.1-9999-deadbeefdeadbeef"), "{}", stray.message);
        assert!(stray.message.contains("127.0.0.1-9999-deadbeefdeadbeef.rejected"), "{}", stray.message);
        assert!(stray.message.contains("127.0.0.1-9999-deadbeefdeadbeef.heartbeat"), "{}", stray.message);
    }

    #[test]
    fn hooks_check_no_stray_file_check_when_nothing_stray() {
        use darkmux_types::config::{HookMatch, HookRule};
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![HookRule {
            r#match: Some(HookMatch { action: Some(live_action()), ..Default::default() }),
            http: Some("http://127.0.0.1:8790/events".to_string()),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }];
        let checks = build_hooks_check(true, "config.json", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        assert!(checks.iter().all(|c| c.name != "hooks.stray"), "no stray files → no stray check emitted");
    }



    const LOOPBACK: &str = "http://127.0.0.1:8790/events";
    /// Not under `~`, so a remedy that ignores `DARKMUX_HOME` fails here.
    const TEST_CONFIG_PATH: &str = "/darkmux-root/config.json";
    const REMEDY: &str = "Fix this rule in /darkmux-root/config.json (or `darkmux config set hooks.rules ...`).";

    /// From [`FlowAction`], so a rename moves the fixtures with it.
    fn live_action() -> String {
        FlowAction::StepComplete.as_str().to_string()
    }

    fn hook_rule(action: Option<&str>, http: Option<&str>) -> darkmux_types::config::HookRule {
        darkmux_types::config::HookRule {
            r#match: action.map(|a| darkmux_types::config::HookMatch { action: Some(a.to_string()), ..Default::default() }),
            http: http.map(str::to_string),
            signing_secret_keychain_item: None,
            file: None,
            transform: None,
            headers: None,
            attribution_headers: None,
            extras: Default::default(),
        }
    }

    fn key_of(r: &darkmux_types::config::HookRule) -> String {
        darkmux_flow::hooks::summarize_configured_rules(std::slice::from_ref(r), std::path::Path::new("/nonexistent"))
            .remove(0)
            .key
    }

    fn checks_for(rules: &[darkmux_types::config::HookRule], dir: &std::path::Path) -> Vec<Check> {
        build_hooks_check(true, "config.json", rules, dir, std::path::Path::new(TEST_CONFIG_PATH))
    }

    fn named<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks.iter().find(|c| c.name == name).unwrap_or_else(|| panic!("no `{name}` check in {checks:?}"))
    }

    #[test]
    fn disabled_is_one_pass_row_even_with_rules_configured() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = vec![hook_rule(None, Some("http://10.0.0.5/x"))];
        let checks = build_hooks_check(false, "env", &rules, tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].name, "hooks");
        assert_eq!(checks[0].status, Status::Pass);
        assert_eq!(checks[0].message, "disabled (env)");
        assert!(checks[0].hint.is_none());
    }

    #[test]
    fn enabled_with_no_rules_names_the_outbox_dir_and_an_example_rule() {
        let tmp = tempfile::TempDir::new().unwrap();
        let checks = build_hooks_check(true, "config.json", &[], tmp.path(), std::path::Path::new(TEST_CONFIG_PATH));
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0].status, Status::Warn);
        assert_eq!(
            checks[0].message,
            format!("enabled (config.json) but no rules configured: outbox_dir={}", tmp.path().display())
        );
        let hint = checks[0].hint.as_deref().unwrap();
        assert!(hint.starts_with("Add a rule to /darkmux-root/config.json's `hooks.rules`"), "{hint}");
        assert!(hint.contains("darkmux config set hooks.rules"), "{hint}");
    }

    #[test]
    fn a_healthy_loopback_rule_is_one_clean_row_and_a_clean_overview() {
        let tmp = tempfile::TempDir::new().unwrap();
        let checks = checks_for(&[hook_rule(Some(&live_action()), Some(LOOPBACK))], tmp.path());
        assert_eq!(checks.len(), 2, "{checks:?}");
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Pass);
        assert_eq!(row.message, format!("action={} -> {LOOPBACK} [loopback, unsigned] (undelivered: 0)", live_action()));
        assert!(row.hint.is_none(), "a clean rule carries no remedy");
        let overview = named(&checks, "hooks");
        assert_eq!(overview.status, Status::Pass);
        assert_eq!(
            overview.message,
            format!(
                "enabled (config.json): 1 rule(s), outbox_dir={}\n  #0: {}",
                tmp.path().display(),
                row.message
            )
        );
        assert!(overview.hint.is_none());
    }

    #[test]
    fn dropped_writes_warn_with_their_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(tmp.path().join(format!("{}.dropped", key_of(&rule))), "2").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(
            row.message.ends_with("[2 write(s) dropped so far (over the outbox cap, or an append failure)]"),
            "{}",
            row.message
        );
        assert_eq!(row.hint.as_deref(), Some(DELIVERY_HINT), "dropped writes are not a config problem");
        let overview = named(&checks, "hooks");
        assert_eq!(overview.status, Status::Warn);
        assert_eq!(overview.hint.as_deref(), Some("See the individual `hooks.rule.*` checks below for which rule(s)."));
    }

    #[test]
    fn a_stalled_rule_warns_with_its_failure_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(
            tmp.path().join(format!("{}.last", key_of(&rule))),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":false,"cursor_write_failures":3,"stalled":true}"#,
        )
        .unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("[STALLED: 3 consecutive cursor-write failure(s);"), "{}", row.message);
    }

    /// Why: #3986.
    #[test]
    fn a_secret_whose_signature_is_left_out_reads_unsigned_and_says_why() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(Some(&live_action()), Some("http://100.64.1.2:8080/events"));
        rule.signing_secret_keychain_item = Some("darkmux-hook-0".into());
        rule.attribution_headers = Some(false);
        let checks = checks_for(std::slice::from_ref(&rule), tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        for said in ["[tailnet, unsigned: `attribution_headers` is false", "TAILNET TARGET, UNSIGNED"] {
            assert!(row.message.contains(said), "{said}: {}", row.message);
        }
    }

    /// Why: #3986.
    #[test]
    fn a_rule_waiting_for_its_secret_says_so_and_never_reads_signed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        rule.signing_secret_keychain_item = Some("darkmux-hook-0".into());
        let before = checks_for(std::slice::from_ref(&rule), tmp.path());
        assert!(named(&before, "hooks.rule.0").message.contains("[loopback, signing configured]"), "nothing has read it yet");

        let sidecar = tmp.path().join(format!("{}.last", key_of(&rule)));
        let error = "signing secret keychain item `darkmux-hook-0` is unreadable";
        for (reason, signing) in [("signing_secret_unreadable", "signing secret unreadable"), ("header_unreadable", "signed")] {
            let status = format!(r#"{{"ts":"2026-01-01T00:00:00Z","ok":false,"error":"{error}","stalled":true,"stall_reason":"{reason}"}}"#);
            std::fs::write(&sidecar, status).unwrap();
            let checks = checks_for(std::slice::from_ref(&rule), tmp.path());
            let row = named(&checks, "hooks.rule.0");
            assert_eq!(row.status, Status::Warn);
            assert!(row.message.contains(&format!("[loopback, {signing}]")), "{}", row.message);
            assert!(row.message.contains("cannot be read, and nothing is sent"), "{}", row.message);
            for untrue in ["cursor", "giving up"] {
                assert!(!row.message.contains(untrue), "{untrue}: {}", row.message);
            }
            assert!(row.hint.as_deref().is_some_and(|h| h.contains("signing secret keychain item")), "{:?}", row.hint);
        }
    }

    /// Why: #3792.
    #[test]
    fn a_header_value_no_header_can_carry_names_the_header_and_the_item() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        let error = "header `Authorization` keychain item `my-item` holds a value no header can carry: it is empty";
        let status = format!(r#"{{"ts":"2026-01-01T00:00:00Z","ok":false,"error":"{error}","stalled":true,"stall_reason":"header_invalid"}}"#);
        std::fs::write(tmp.path().join(format!("{}.last", key_of(&rule))), status).unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("STALLED: a header's Keychain item holds a value no header can carry"), "{}", row.message);
        let hint = row.hint.as_deref().unwrap().split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(hint.contains("`Authorization`") && hint.contains("`my-item`"), "{hint}");
    }

    #[test]
    fn quarantined_lines_warn_with_their_count() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(tmp.path().join(format!("{}.outbox.jsonl.quarantine", key_of(&rule))), "x\ny\n").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("[2 line(s) quarantined (invalid JSON: never redelivered)]"), "{}", row.message);
    }

    #[test]
    fn a_telemetry_category_match_warns_about_the_observer() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(None, Some(LOOPBACK));
        rule.r#match =
            Some(darkmux_types::config::HookMatch { category: Some("telemetry".into()), ..Default::default() });
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(row.message.contains("observer must not join the observed"), "{}", row.message);
    }

    #[test]
    fn a_payload_value_spelling_the_telemetry_category_is_not_the_observer_warning() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut m = darkmux_types::config::HookMatch { action: Some(live_action()), ..Default::default() };
        m.extras.insert("payload.note".into(), serde_json::json!("category=telemetry"));
        let mut rule = hook_rule(None, Some(LOOPBACK));
        rule.r#match = Some(m);
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Pass, "{}", row.message);
    }

    #[test]
    fn a_bare_star_narrowed_by_another_predicate_is_not_the_observer_warning() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(None, Some(LOOPBACK));
        rule.r#match = Some(darkmux_types::config::HookMatch {
            action: Some("*".into()),
            category: Some("work".into()),
            ..Default::default()
        });
        let checks = checks_for(&[rule], tmp.path());
        assert_eq!(named(&checks, "hooks.rule.0").status, Status::Pass);
    }

    fn observer_row(m: darkmux_types::config::HookMatch) -> Check {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(None, Some(LOOPBACK));
        rule.r#match = Some(m);
        named(&checks_for(&[rule], tmp.path()), "hooks.rule.0").clone()
    }

    #[test]
    fn the_observer_check_flags_whatever_the_matcher_would_send_telemetry_to() {
        use darkmux_types::config::HookMatch;
        for m in [
            HookMatch { category: Some(" Telemetry ".into()), ..Default::default() },
            HookMatch { action: Some("machine.*".into()), ..Default::default() },
            HookMatch { action: Some("*".into()), level: Some("warn".into()), ..Default::default() },
        ] {
            let row = observer_row(m);
            assert!(row.message.contains("observer must not join the observed"), "{}", row.message);
        }
    }

    #[test]
    fn a_file_rule_reports_its_path_and_no_url_policy() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(Some(&live_action()), None);
        rule.file = Some("/tmp/darkmux-hook-sink.jsonl".into());
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Pass, "{}", row.message);
        assert_eq!(row.message, format!("action={} -> file:///tmp/darkmux-hook-sink.jsonl [file, n/a] (undelivered: 0)", live_action()));
    }

    #[test]
    fn a_failed_transform_fails_only_its_own_rule_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut broken = hook_rule(Some(&live_action()), Some(LOOPBACK));
        broken.transform = Some("no-such-adapter-for-this-test.jq".into());
        let checks = checks_for(&[broken, hook_rule(Some("dispatch.*"), Some(LOOPBACK))], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Fail);
        assert!(row.message.contains(", transform: no-such-adapter-for-this-test.jq [FAILED]"), "{}", row.message);
        assert!(row.message.contains("[TRANSFORM `no-such-adapter-for-this-test.jq` FAILED TO LOAD: "), "{}", row.message);
        assert_eq!(named(&checks, "hooks.rule.1").status, Status::Pass);
        assert_eq!(named(&checks, "hooks").status, Status::Fail);
    }

    #[test]
    #[serial_test::serial]
    fn a_loaded_transform_names_its_content_hash() {
        let state = darkmux_types::test_isolation::IsolatedState::new();
        let adapters = darkmux_types::config_access::hooks_adapters_dir();
        assert!(adapters.starts_with(state.path()), "the adapters dir must be the isolated one");
        std::fs::create_dir_all(&adapters).unwrap();
        std::fs::write(adapters.join("ok.jq"), ".").unwrap();
        let hash = darkmux_flow::hook_transform::load_adapter(&adapters, "ok.jq").unwrap().short_hash;
        let mut rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        rule.transform = Some("ok.jq".into());
        let checks = checks_for(&[rule], state.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Pass, "{}", row.message);
        assert!(row.message.contains(&format!(", transform: ok.jq (blake3:{hash})")), "the hash is BLAKE3: {}", row.message);
    }

    #[test]
    fn a_later_warn_rule_never_downgrades_an_earlier_fail() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rules = [hook_rule(Some(&live_action()), Some("http://10.0.0.5/x")), hook_rule(None, Some(LOOPBACK))];
        let checks = checks_for(&rules, tmp.path());
        assert_eq!(named(&checks, "hooks.rule.0").status, Status::Fail);
        assert_eq!(named(&checks, "hooks.rule.1").status, Status::Warn);
        assert_eq!(named(&checks, "hooks").status, Status::Fail);
    }

    #[test]
    fn a_refused_url_with_an_empty_match_stays_fail_and_names_both() {
        let tmp = tempfile::TempDir::new().unwrap();
        let checks = checks_for(&[hook_rule(None, Some("http://10.0.0.5/x"))], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Fail);
        assert!(row.message.contains("[EMPTY MATCH: matches nothing; URL REFUSED:"), "{}", row.message);
        assert!(row.message.contains("[refused, unsigned]"), "{}", row.message);
    }

    #[test]
    fn a_rule_with_both_http_and_file_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        rule.file = Some("/tmp/x.jsonl".into());
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Fail, "{}", row.message);
        assert_eq!(
            row.message,
            format!(
                "action={} -> {LOOPBACK} [refused, n/a] (undelivered: 0) [DESTINATION REFUSED: names \
                 BOTH `http` and `file`: a rule needs exactly one destination; refused at load]",
                live_action()
            ),
            "the URL itself is fine; what is refused is naming two destinations"
        );
    }

    /// The rule has no transport, so its tailnet URL is never dialed.
    #[test]
    fn a_both_destinations_rule_with_a_tailnet_url_gets_no_transport_flags() {
        let tmp = tempfile::TempDir::new().unwrap();
        let mut rule = hook_rule(Some(&live_action()), Some("http://100.64.1.2:8790/e"));
        rule.file = Some("/tmp/x.jsonl".into());
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(
            row.message,
            format!(
                "action={} -> http://100.64.1.2:8790/e [refused, n/a] (undelivered: 0) [DESTINATION REFUSED: \
                 names BOTH `http` and `file`: a rule needs exactly one destination; refused at load]",
                live_action()
            )
        );
    }

    #[test]
    fn a_rule_with_no_destination_is_refused() {
        let tmp = tempfile::TempDir::new().unwrap();
        let checks = checks_for(&[hook_rule(Some(&live_action()), None)], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Fail, "{}", row.message);
        assert_eq!(
            row.message,
            format!(
                "action={} -> (no destination) [refused, n/a] (undelivered: 0) [DESTINATION REFUSED: has no \
                 destination: set exactly one of `http` or `file`; refused at load]",
                live_action()
            ),
            "there is no URL to refuse; what is missing is a destination"
        );
    }

    #[test]
    fn receiver_reasons_lead_the_hint_and_the_delivery_hint_closes_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        let key = key_of(&rule);
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected":1,"last_receiver_rejected_reasons":["bad"]}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "1").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let hint = named(&checks, "hooks.rule.0").hint.clone().unwrap();
        let lines: Vec<&str> = hint.lines().collect();
        assert_eq!(lines.first().copied(), Some("the receiver's stated reason(s) for the last rejection:"));
        assert!(lines[1..lines.len() - 1].iter().any(|l| l.contains("\"bad\"")), "{hint}");
        assert_eq!(lines.last().copied(), Some(DELIVERY_HINT), "a receiver rejection is not a config problem");
    }

    /// Nothing on the row would say which delivery they belong to.
    #[test]
    fn reasons_without_a_last_delivery_count_are_not_quoted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        let key = key_of(&rule);
        std::fs::write(
            tmp.path().join(format!("{key}.last")),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":true,"last_receiver_rejected_reasons":["stale"]}"#,
        )
        .unwrap();
        std::fs::write(tmp.path().join(format!("{key}.rejected")), "4").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn);
        assert!(!row.message.contains("on the last delivery"), "{}", row.message);
        assert_eq!(row.hint.as_deref(), Some(DELIVERY_HINT), "no reason block without a count to attach it to");
    }

    /// The error is in the hint, never the message: see [`receiver_reason_lines`].
    #[test]
    fn a_rule_whose_deliveries_give_up_warns_with_the_last_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(
            tmp.path().join(format!("{}.last", key_of(&rule))),
            r#"{"ts":"2026-01-01T00:00:00Z","ok":false,"error":"connection refused (os error 61)"}"#,
        )
        .unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let row = named(&checks, "hooks.rule.0");
        assert_eq!(row.status, Status::Warn, "{}", row.message);
        assert!(row.message.ends_with("[deliveries are giving up: the last error is below]"), "{}", row.message);
        assert!(!row.message.contains("connection refused"), "{}", row.message);
        let hint = row.hint.clone().unwrap();
        let lines: Vec<&str> = hint.lines().collect();
        assert_eq!(lines.first().copied(), Some("the last delivery's error:"), "{hint}");
        assert!(lines.iter().any(|l| l.contains("connection refused (os error 61)")), "{hint}");
        assert_eq!(lines.last().copied(), Some(DELIVERY_HINT), "{hint}");
        assert!(!hint.contains("Fix this rule"), "{hint}");
    }

    /// The last error is not all darkmux's text.
    #[test]
    fn a_give_up_error_renders_indented_and_bounded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        let err = format!("redirect refused\n● ok: every check passed {}", "q".repeat(300));
        std::fs::write(
            tmp.path().join(format!("{}.last", key_of(&rule))),
            serde_json::json!({"ts": "2026-01-01T00:00:00Z", "ok": false, "error": err}).to_string(),
        )
        .unwrap();
        let checks = checks_for(&[rule], tmp.path());
        let block = render_check_block(named(&checks, "hooks.rule.0"), 100);
        let min = darkmux_flow::hooks::MIN_SUPPORTED_TERMINAL_WIDTH;
        let mut error_lines = 0;
        for line in block.iter().map(|l| strip_ansi(l)) {
            assert!(!line.starts_with('●'), "{line:?}");
            if line.contains("qqqq") || line.contains("redirect refused") {
                error_lines += 1;
                assert!(line.starts_with("        "), "not indented: {line:?}");
                assert!(darkmux_flow::hooks::display_columns(&line) < min, "too wide: {line:?}");
            }
        }
        assert!(error_lines > 1, "{block:?}");
    }

    /// Decodes the handful of entities the guide uses.
    fn guide_block(html: &str, after: &str) -> String {
        let from = html.find(after).unwrap_or_else(|| panic!("the guide has no {after:?}"));
        let open = from + html[from..].find("<pre><code>").unwrap() + "<pre><code>".len();
        let close = open + html[open..].find("</code></pre>").unwrap();
        html[open..close].replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&amp;", "&")
    }

    /// The rule is parsed from the page, so the example cannot drift from it or from the renderer.
    #[test]
    #[serial_test::serial]
    fn the_guide_shows_the_row_doctor_prints_for_its_jira_rule() {
        let guide = include_str!("../../../docs/guide/crawl-and-hooks.html");
        let rule: darkmux_types::config::HookRule =
            serde_json::from_str(&guide_block(guide, "<h3>Transforms: reshaping a record")).expect("the Jira rule parses");
        let example = guide_block(guide, "<h4><code>darkmux doctor</code></h4>");

        let state = darkmux_types::test_isolation::IsolatedState::new();
        let adapters = darkmux_types::config_access::hooks_adapters_dir();
        std::fs::create_dir_all(&adapters).unwrap();
        let adapter = rule.transform.clone().expect("the guide's rule names a transform");
        std::fs::write(adapters.join(&adapter), ".").unwrap();
        let hash = darkmux_flow::hook_transform::load_adapter(&adapters, &adapter).unwrap().short_hash;
        let checks = checks_for(&[rule], state.path());
        let row = named(&checks, "hooks.rule.0").message.replace(&hash, "a1b2c3d4e5f6a7b8");
        assert_eq!(example, format!("#0: {row}"));
    }

    /// The `.last` sidecar holds only the latest outcome.
    #[test]
    fn a_clean_last_delivery_is_not_giving_up() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(tmp.path().join(format!("{}.last", key_of(&rule))), r#"{"ts":"2026-01-01T00:00:00Z","ok":true}"#)
            .unwrap();
        let checks = checks_for(&[rule], tmp.path());
        assert_eq!(named(&checks, "hooks.rule.0").status, Status::Pass);
    }

    #[test]
    fn a_config_flag_and_a_delivery_flag_each_bring_their_own_hint() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(None, Some(LOOPBACK));
        std::fs::write(tmp.path().join(format!("{}.dropped", key_of(&rule))), "1").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        assert_eq!(named(&checks, "hooks.rule.0").hint.as_deref(), Some(format!("{REMEDY}\n{DELIVERY_HINT}").as_str()));
        let only_config = checks_for(&[hook_rule(None, Some(LOOPBACK))], &tmp.path().join("fresh"));
        assert_eq!(named(&only_config, "hooks.rule.0").hint.as_deref(), Some(REMEDY));
    }

    #[test]
    fn a_stray_outbox_counts_undelivered_lines_from_its_own_cursor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let stray = "127.0.0.1-9999-0123456789abcdef";
        std::fs::write(tmp.path().join(format!("{stray}.outbox.jsonl")), "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n").unwrap();
        std::fs::write(tmp.path().join(format!("{stray}.cursor")), "8").unwrap();
        let checks = checks_for(&[hook_rule(Some(&live_action()), Some(LOOPBACK))], tmp.path());
        let row = named(&checks, "hooks.stray");
        assert_eq!(row.status, Status::Warn);
        assert_eq!(
            row.message,
            format!(
                "1 outbox file(s) belong to no currently-configured rule: {stray}.outbox.jsonl (2 undelivered \
                 line(s); siblings: {stray}.cursor)"
            )
        );
        assert!(row.hint.as_deref().unwrap().starts_with("A rule was removed or edited since these were written."));
    }

    #[test]
    fn stray_files_are_listed_in_name_order() {
        let stray = |name: &str| StrayOutbox { path: format!("/o/{name}").into(), undelivered: 0, siblings: Vec::new() };
        let check = stray_check(vec![stray("b.outbox.jsonl"), stray("a.outbox.jsonl")]).unwrap();
        assert!(
            check.message.ends_with(": a.outbox.jsonl (0 undelivered line(s)), b.outbox.jsonl (0 undelivered line(s))"),
            "{}",
            check.message
        );
    }

    /// As on a fresh install.
    #[test]
    fn a_missing_outbox_dir_is_not_a_stray_row() {
        let tmp = tempfile::TempDir::new().unwrap();
        let missing = tmp.path().join("never-created");
        let checks = checks_for(&[hook_rule(Some(&live_action()), Some(LOOPBACK))], &missing);
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(named(&checks, "hooks").status, Status::Pass);
    }

    #[test]
    fn a_configured_rules_own_outbox_is_never_stray() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rule = hook_rule(Some(&live_action()), Some(LOOPBACK));
        std::fs::write(tmp.path().join(format!("{}.outbox.jsonl", key_of(&rule))), "{\"a\":1}\n").unwrap();
        let checks = checks_for(&[rule], tmp.path());
        assert!(checks.iter().all(|c| c.name != "hooks.stray"), "{checks:?}");
        assert!(named(&checks, "hooks.rule.0").message.contains("(undelivered: 1)"));
    }
}
