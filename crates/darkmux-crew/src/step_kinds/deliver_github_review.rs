//! `deliver.github_review` (#2310): findings, mods and a diff to a GitHub review payload, a pure render with no model.
//! Mission-agnostic (no review-pipeline types) and Tier 1 (#1352); opt-in through [`register_deliver_kind`].

use crate::findings::FindingRecord;
use crate::mods::ModRecord;
use crate::step_config::{load, non_blank, ConfigKind, ConfigRules, DeliverGithubReviewConfig, RuleViolation};
use crate::step_kinds::registry::StepKindRegistry;
use crate::step_kinds::types::{CwdPolicy, Port, SeatClaim, StepKind, StepOutcome, StepRunCtx};
use crate::types::{Step, Task};
use darkmux_flow::payload::RuleRef;
use darkmux_types::session_id::SessionScope;
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

pub const DELIVER_GITHUB_REVIEW_KIND: &str = ConfigKind::DeliverGithubReview.id();

/// A mod plus whether it passed its gate, a judgment the record does not carry; `None` (never gated) counts as not
/// passed. No `PartialEq`: `ModRecord`'s opaque `kit` is never compared.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatedMod {
    #[serde(flatten)]
    pub record: ModRecord,
    #[serde(default)]
    pub gate_passed: Option<bool>,
}

/// The run's scope summary, handed in by the caller so a narrow review never reads as complete (DESIGN.md, "The honest limit").
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DeliverScope {
    #[serde(default)]
    pub rules_run: Vec<String>,
    /// (#2310) The denominator of "N of M rules reviewed"; `0` falls back to what the other lists prove.
    #[serde(default)]
    pub rules_total: usize,
    #[serde(default)]
    pub hunks_covered: usize,
    #[serde(default)]
    pub hunks_total: usize,
    /// Refused or rejected findings, counted and never posted; `findings` holds only accepted records.
    #[serde(default)]
    pub refused: usize,
    #[serde(default)]
    pub not_attempted: Vec<String>,
    /// (#2357) Units or plans that ended `Error`/`Abandoned`: any makes the run `"degraded"`, never `"noop"`.
    #[serde(default)]
    pub errored: Vec<String>,
    /// (#2425) Inputs `records.gather` could not read: any makes the run not a clean noop.
    #[serde(default)]
    pub unreadable: Vec<String>,
    /// (#3171) Changed files no rule's plan could read: any makes the run not a clean noop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_reviewed: Vec<String>,
}

/// (#2398) Every sentence in darkmux's own voice, so the vocabulary conformance test checks them all, not only the
/// paths a fixture takes.
#[cfg(test)]
const AUTHORED_PROSE: [&str; 9] = [
    STANDING_NARROWNESS,
    REASON_NOT_A_PATCH,
    REASON_DID_NOT_PARSE,
    REASON_INSERTION,
    REASON_OUTSIDE_DIFF,
    ABSENCE_CAVEAT_LEAD,
    ABSENCE_CAVEAT_MID_WITH_LINE,
    ABSENCE_CAVEAT_MID_NO_LINE,
    ABSENCE_CAVEAT_TAIL,
];

const REASON_NOT_A_PATCH: &str = "The change is written out rather than as a patch, so it is quoted here";
const REASON_DID_NOT_PARSE: &str = "The change did not read as a patch, so it is quoted here";
const REASON_INSERTION: &str = "The change adds lines rather than replacing them, so it cannot be attached to a line";
const REASON_OUTSIDE_DIFF: &str = "The change touches lines outside this diff";
/// (#3758) A hunk whose old lines are not at its header's line in the PR head.
const REASON_NOT_AT_HEADER: &str =
    "The change's hunk header does not name the lines it changes in this diff, so it is not offered as a one-click suggestion";

const STANDING_NARROWNESS: &str =
    "This review checks a fixed set of rules; it is not a full design review.";

impl DeliverScope {
    /// No error, no unreadable input (#2425), and the hunks covered; `hunks_total == 0` is the honest zero.
    fn is_clean(&self) -> bool {
        let covered = self.hunks_total == 0 || self.hunks_covered >= self.hunks_total;
        self.errored.is_empty() && self.unreadable.is_empty() && self.not_reviewed.is_empty() && covered
    }

    /// Never below the number that ran: "3 of 2" would be a worse lie than a generous M.
    pub fn rules_declared(&self) -> usize {
        if self.rules_total > 0 {
            self.rules_total.max(self.rules_run.len())
        } else {
            self.rules_run.len() + self.not_attempted.len()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GithubReviewComment {
    pub path: String,
    /// The range's END line, as GitHub's API defines `line`.
    pub line: u32,
    /// (#2310) Only for a MULTI-line suggestion: GitHub rejects a `start_line` equal to `line`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side: Option<String>,
    pub body: String,
}

/// `event` is always `"COMMENT"`: a blocking review is a policy for the mission config that wires this in (#2310).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GithubReviewPayload {
    pub event: String,
    pub body: String,
    pub comments: Vec<GithubReviewComment>,
}

/// `mode`: `"review"` with anything to say, `"noop"` only for a CLEAN run (no error, whole diff covered), else
/// `"degraded"`: an incomplete run never reads as a clean pass (#2357, #2310).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliverOutcome {
    pub mode: String,
    pub review: Option<GithubReviewPayload>,
    /// (#2429) The sha the run read the diff at, top level, for the poster to compare against the head at POST time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at_sha: Option<String>,
    /// (#2431) A summary to post as a plain PR comment when the formal review cannot be: the scope line, then one
    /// bullet per KEPT finding. Always present.
    pub fallback_comment: String,
    /// (#2398) The operator's index from a posted review back to its records. `#[serde(skip)]`: the payload stays
    /// exactly the posted bytes.
    #[serde(skip)]
    pub entries: Vec<DeliveredEntry>,
    /// (#2429) Findings dropped for a negative yes/no answer: counted, never posted.
    #[serde(skip)]
    pub dropped_non_findings: usize,
}

/// One rendered artifact's provenance: `"suggestion"`, `"comment"` or `"body"` (#2429, #2431). A patch spanning two
/// hunks is two rows; a withheld finding gets none.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DeliveredEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub key: String,
    pub rendered_as: String,
}

impl DeliveredEntry {
    fn of(window: &FindingWindow, rule: Option<&str>, rendered_as: &str) -> Self {
        Self {
            rule: rule.map(str::to_string),
            path: window.file.clone(),
            line: window.line,
            key: window.key.clone(),
            rendered_as: rendered_as.to_string(),
        }
    }
}

// Model text is untrusted markdown (#2310): fences longer than their payload ([`fence_for`]), prose folded onto one
// line with `<` escaped ([`inline_text`]), and code in a longer delimiter ([`code_span`]).

fn fence_for(payload: &str) -> String {
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in payload.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

/// A backtick look-alike with no markdown meaning, for [`inline_text`] only.
const BACKTICK_LOOKALIKE: char = '\u{02cb}';

/// Line-break runs become one space, backticks a look-alike, `<` becomes `&lt;` (#2310: GitHub renders `<img>`).
/// `>`, `&`, `#`, `-` and U+2028/9 stay: the result never reaches column 0. Pinned by `inline_text_probe_table`.
fn inline_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    // (#2310) A CRLF or a blank line is ONE break.
    let mut in_break = false;
    for c in s.chars() {
        if c == '\n' || c == '\r' {
            if !in_break {
                out.push(' ');
                in_break = true;
            }
            continue;
        }
        in_break = false;
        match c {
            '`' => out.push(BACKTICK_LOOKALIKE),
            '<' => out.push_str("&lt;"),
            _ => out.push(c),
        }
    }
    out.trim().to_string()
}

/// Preserved byte for byte, since a path is evidence. Unlike [`inline_text`], each break character is one space
/// and `<` stays: inside a code span it is inert.
fn code_span(content: &str) -> String {
    let flat: String = content.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
    // (#2310) Empty content would render as an unclosed backtick string, printed literally.
    if flat.trim().is_empty() {
        return "`(empty)`".to_string();
    }
    let mut longest = 0usize;
    let mut run = 0usize;
    for c in flat.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    let delim = "`".repeat(longest + 1);
    let pad = if flat.starts_with('`') || flat.ends_with('`') { " " } else { "" };
    format!("{delim}{pad}{flat}{pad}{delim}")
}

/// Pure: no I/O, no model. Every in-diff finding is an inline comment (#2429), a gate-passed mod a suggestion; an
/// unanchored one is a COUNT in the body. A structured `no`/`cannot_tell` answer is withheld (#2431).
pub fn render_github_review(
    findings: &[FindingRecord],
    mods: &[GatedMod],
    diff: &str,
    scope: &DeliverScope,
    attribution: Option<&str>,
    rule_titles: &BTreeMap<String, String>,
    absence_backstop: &BTreeMap<String, crate::absence_backstop::AbsenceBackstopNote>,
) -> DeliverOutcome {
    let touched = diff_touched_lines(diff);
    let head = diff_head_lines(diff);

    let mut comments: Vec<GithubReviewComment> = Vec::new();
    let mut rule_groups: Vec<RuleGroup> = Vec::new();
    let mut entries: Vec<DeliveredEntry> = Vec::new();
    let mut dropped_non_findings = 0usize;
    // (#2431) One bullet per KEPT finding, for `fallback_comment`.
    let mut fallback_bullets: Vec<String> = Vec::new();
    // (#2431) Findings whose mod nothing ever verified, so the scope line says a change sits in the mod store.
    let mut unverified_mods: Vec<(String, String)> = Vec::new();

    for finding in findings {
        let mut window = FindingWindow::from(finding);
        // (#1748) Attached before anything reads the claim, so the caveat shows wherever the claim does.
        window.absence_backstop = absence_backstop.get(&finding.key).cloned();
        // (#2431) Withheld before anything else: no mod lookup, no comment, no bullet, no entry row.
        if should_withhold(window.answer.as_deref()) {
            dropped_non_findings += 1;
            continue;
        }
        let rule = rule_id_of(finding);
        // (#2310) Prefer a GATE-PASSED mod, so a second successful attempt never loses to its own failed first.
        let gated = mods
            .iter()
            .filter(|m| m.record.r#for.iter().any(|k| k == &finding.key))
            .find(|m| m.gate_passed == Some(true));
        if let Some(m) = gated {
            let group = group_for(&mut rule_groups, rule.as_deref(), rule_titles);
            let rendered = render_gated_mod(m, &window, &head, &mut comments, group);
            for _ in 0..rendered.suggestions {
                entries.push(DeliveredEntry::of(&window, rule.as_deref(), "suggestion"));
            }
            for _ in 0..rendered.patches {
                entries.push(DeliveredEntry::of(&window, rule.as_deref(), "body"));
            }
            fallback_bullets.push(format!("- {} — {}", window.span(), claim_sentence(&window)));
            continue;
        }
        // (#2431) GitHub rejects the WHOLE review if one comment anchors outside the diff, so an off-diff line is unanchored.
        let has_anchor = window.file.is_some() && line_touched(&touched, window.file.as_deref().unwrap_or(""), window.line);
        let unverified: Vec<&GatedMod> =
            mods.iter().filter(|m| m.record.r#for.iter().any(|k| k == &finding.key)).collect();
        let unverified_note = unverified_mods_note(&unverified);
        // Every match: `dedup_unverified` collapses a mod pushed for several findings back to one entry.
        for m in &unverified {
            unverified_mods.push((m.record.key.clone(), unverified_reason(m)));
        }
        if has_anchor {
            let mut body = plain_finding_comment_body(&window, rule.as_deref());
            if let Some(note) = &unverified_note {
                body.push_str("\n\n");
                body.push_str(note);
            }
            comments.push(GithubReviewComment {
                path: window.file.clone().expect("has_anchor checked file.is_some()"),
                line: window.line.expect("has_anchor checked line via line_touched, which requires Some"),
                start_line: None,
                side: Some("RIGHT".to_string()),
                body,
            });
            entries.push(DeliveredEntry::of(&window, rule.as_deref(), "comment"));
        } else {
            let group = group_for(&mut rule_groups, rule.as_deref(), rule_titles);
            group.unanchored += 1;
            if let Some(note) = &unverified_note {
                group.bullets.push(format!("- {note}"));
            }
            entries.push(DeliveredEntry::of(&window, rule.as_deref(), "body"));
        }
        fallback_bullets.push(format!("- {} — {}", window.span(), claim_sentence(&window)));
    }
    let unverified_mods = dedup_unverified(unverified_mods);

    let unresolved = unresolved_rule_titles(findings, rule_titles);
    let fallback_comment = build_fallback_comment(
        scope,
        findings.len(),
        &unresolved,
        dropped_non_findings,
        &unverified_mods,
        &fallback_bullets,
    );

    // Before `body` takes ownership: a mod whose every hunk became a suggestion still populates `comments`.
    let nothing_to_say = comments.is_empty() && rule_groups.is_empty();
    if nothing_to_say {
        // (#2310) "Nothing found" is a clean run only when the run LOOKED; `hunks_total == 0` is the honest zero.
        if scope.is_clean() {
            return DeliverOutcome {
                mode: "noop".to_string(),
                review: None,
                reviewed_at_sha: None,
                fallback_comment,
                entries,
                dropped_non_findings,
            };
        }
        // (#2357) An errored run is never a clean noop: the scope line IS the payload.
        let mut body =
            vec![
                "### darkmux review".to_string(),
                String::new(),
                scope_line_with_withheld(scope, findings.len(), &unresolved, dropped_non_findings, &unverified_mods),
            ];
        if let Some(a) = attribution.filter(|a| !a.trim().is_empty()) {
            body.push(String::new());
            body.push(format!("_{a}_"));
        }
        return DeliverOutcome {
            mode: "degraded".to_string(),
            review: Some(GithubReviewPayload { event: "COMMENT".to_string(), body: body.join("\n"), comments: Vec::new() }),
            reviewed_at_sha: None,
            fallback_comment,
            entries,
            dropped_non_findings,
        };
    }

    let mut body = vec!["### darkmux review".to_string(), String::new()];
    body.push(scope_line_with_withheld(scope, findings.len(), &unresolved, dropped_non_findings, &unverified_mods));
    // (#2429) Only a group with something left to say gets a heading.
    for group in &rule_groups {
        if group.bullets.is_empty() && group.unanchored == 0 {
            continue;
        }
        body.push(String::new());
        body.push(group.heading("**"));
        body.extend(group.bullets.iter().cloned());
        if group.unanchored > 0 {
            let word = if group.unanchored == 1 { "finding" } else { "findings" };
            body.push(format!("- {} {word} could not be anchored to a line.", group.unanchored));
        }
    }
    if let Some(a) = attribution.filter(|a| !a.trim().is_empty()) {
        body.push(String::new());
        body.push(format!("_{a}_"));
    }

    DeliverOutcome {
        mode: "review".to_string(),
        review: Some(GithubReviewPayload { event: "COMMENT".to_string(), body: body.join("\n"), comments }),
        reviewed_at_sha: None,
        fallback_comment,
        entries,
        dropped_non_findings,
    }
}

fn build_fallback_comment(
    scope: &DeliverScope,
    findings_considered: usize,
    unresolved_rules: &BTreeSet<String>,
    withheld: usize,
    unverified: &[(String, String)],
    bullets: &[String],
) -> String {
    let mut lines =
        vec![scope_line_with_withheld(scope, findings_considered, unresolved_rules, withheld, unverified)];
    if !bullets.is_empty() {
        lines.push(String::new());
        lines.extend(bullets.iter().cloned());
    }
    lines.join("\n")
}

/// (#2429) One rule's LEFTOVER body content: unsuggestable patches and the unanchored count.
struct RuleGroup {
    rule_id: Option<String>,
    /// `None` falls the heading back to the rule id, and the scope line names it.
    title: Option<String>,
    bullets: Vec<String>,
    unanchored: usize,
}

impl RuleGroup {
    /// The rule id rides as a code span: the author's handle for re-running this check.
    fn heading(&self, emphasis: &str) -> String {
        match (&self.rule_id, &self.title) {
            (Some(id), Some(title)) => format!("{emphasis}{title}{emphasis} {}", code_span(id)),
            (Some(id), None) => format!("{emphasis}{}{emphasis}", inline_text(id)),
            (None, _) => format!("{emphasis}Other findings{emphasis}"),
        }
    }
}

/// (#1748) `pub(crate)` so `absence_backstop::run_backstop` resolves the same rule id.
pub(crate) fn rule_id_of(finding: &FindingRecord) -> Option<String> {
    let ctx = finding.context.as_ref()?;
    if let Some(RuleRef::One(id)) = &ctx.rule {
        return Some(id.clone());
    }
    ctx.rules.as_ref()?.first().cloned()
}

fn unresolved_rule_titles(findings: &[FindingRecord], rule_titles: &BTreeMap<String, String>) -> BTreeSet<String> {
    findings.iter().filter_map(rule_id_of).filter(|id| resolved_title(rule_titles, id).is_none()).collect()
}

/// (#2398) A blank title is NO title: it would render as `****`. The heading and the scope notice both read here.
fn resolved_title<'t>(rule_titles: &'t BTreeMap<String, String>, id: &str) -> Option<&'t str> {
    rule_titles.get(id).map(String::as_str).filter(|t| !t.trim().is_empty())
}

/// Groups render in the order their first finding arrived, not in id order.
fn group_for<'g>(
    groups: &'g mut Vec<RuleGroup>,
    rule: Option<&str>,
    rule_titles: &BTreeMap<String, String>,
) -> &'g mut RuleGroup {
    let key = rule.map(str::to_string);
    if let Some(i) = groups.iter().position(|g| g.rule_id == key) {
        return &mut groups[i];
    }
    let title = key.as_ref().and_then(|id| resolved_title(rule_titles, id)).map(inline_text);
    groups.push(RuleGroup { rule_id: key, title, bullets: Vec::new(), unanchored: 0 });
    let last = groups.len() - 1;
    &mut groups[last]
}

/// Read from the registry `crawl::unit_step::run` resolves rules from; lenient, since `load_all` never fails.
pub fn rule_titles() -> BTreeMap<String, String> {
    let user_dir = darkmux_types::paths::resolve(darkmux_types::paths::ResolveScope::ForceUser).root.join("rules");
    let (rules, _warnings) = crate::rules::load_all(Some(&user_dir));
    titles_of(rules)
}

/// (#2398) A blank title is dropped at the source too: a hand-edited rule tier may hold an unfinished one.
fn titles_of(rules: BTreeMap<String, crate::rules::Rule>) -> BTreeMap<String, String> {
    rules
        .into_iter()
        .filter_map(|(id, rule)| rule.title.filter(|t| !t.trim().is_empty()).map(|t| (id, t)))
        .collect()
}

/// (#1748) The ONE place the absence-backstop caveat is added, so every renderer shows it.
fn claim(window: &FindingWindow) -> String {
    let base = inline_text(window.why.as_deref().unwrap_or("(no claim recorded)"));
    match &window.absence_backstop {
        Some(note) => format!("{base} {}", absence_backstop_caveat(note)),
        None => base,
    }
}

/// (#1748) `const`s so [`AUTHORED_PROSE`] checks them exhaustively.
const ABSENCE_CAVEAT_LEAD: &str = "A mechanical check found ";
const ABSENCE_CAVEAT_MID_WITH_LINE: &str = " elsewhere in this file, at ";
const ABSENCE_CAVEAT_MID_NO_LINE: &str = " elsewhere in this file, in ";
const ABSENCE_CAVEAT_TAIL: &str = " — this claim may not hold; verify before relying on it.";

/// (#1748) `note.token` and `note.file` are model-authored, so both go through [`code_span`], never raw backticks.
fn absence_backstop_caveat(note: &crate::absence_backstop::AbsenceBackstopNote) -> String {
    // Ends with `.`: `claim_sentence` recognizes only `. ! ? : ; ,` and would add a second period.
    let token = code_span(&note.token);
    let file = code_span(&note.file);
    match note.line {
        Some(line) => format!("{ABSENCE_CAVEAT_LEAD}{token}{ABSENCE_CAVEAT_MID_WITH_LINE}{file}:{line}{ABSENCE_CAVEAT_TAIL}"),
        None => format!("{ABSENCE_CAVEAT_LEAD}{token}{ABSENCE_CAVEAT_MID_NO_LINE}{file}{ABSENCE_CAVEAT_TAIL}"),
    }
}

/// A model writes `why` as a fragment as often as not, and darkmux's next sentence would run into it.
fn claim_sentence(window: &FindingWindow) -> String {
    let claim = claim(window);
    if claim.ends_with(['.', '!', '?', ':', ';', ',']) {
        claim
    } else {
        format!("{claim}.")
    }
}

/// (#2431) Keyed ONLY on the structured `answer`, never the claim's wording: a first-word heuristic dropped real
/// findings ("No test in ...") and was removed. A finding with no `answer` is never withheld.
fn should_withhold(answer: Option<&str>) -> bool {
    matches!(answer.map(str::trim).map(str::to_ascii_lowercase).as_deref(), Some("no") | Some("cannot_tell"))
}

/// The rule is named on its own line: an inline comment has no group heading to lean on.
fn plain_finding_comment_body(window: &FindingWindow, rule: Option<&str>) -> String {
    let claim = claim(window);
    match rule {
        Some(id) => format!("- {claim}\n\n{}", code_span(id)),
        None => format!("- {claim}"),
    }
}

/// Rules run, hunks covered, findings by form, refused count and what was not attempted (DESIGN.md, "The honest limit").
fn scope_line(scope: &DeliverScope, findings_considered: usize, unresolved_rules: &BTreeSet<String>) -> String {
    // (#2310) "N of M": "2 rule(s)" read as the whole review.
    let mut line = format!(
        "review ran: {} of {} rules reviewed, {}/{} hunks covered, {} finding(s) considered, {} refused.",
        scope.rules_run.len(),
        scope.rules_declared(),
        scope.hunks_covered,
        scope.hunks_total,
        findings_considered,
        scope.refused,
    );
    // (#2310) Through `inline_text` though host-authored today: on the degraded path this is column-0 text.
    let joined = |entries: &[String]| entries.iter().map(|e| inline_text(e)).collect::<Vec<_>>().join(", ");
    if !scope.not_attempted.is_empty() {
        line.push_str(&format!(" Not attempted: {}.", joined(&scope.not_attempted)));
    }
    if !scope.not_reviewed.is_empty() {
        line.push_str(&format!(" Not reviewed: {}.", joined(&scope.not_reviewed)));
    }
    // (#2357, #2594) Names what broke, with each step's own word, as the crawl summary does.
    if !scope.errored.is_empty() {
        line.push_str(&format!(" Did not finish: {}.", joined(&scope.errored)));
    }
    // (#2425) The review did not see these inputs, so the comment says so.
    if !scope.unreadable.is_empty() {
        line.push_str(&format!(" Unreadable: {}.", joined(&scope.unreadable)));
    }
    if !unresolved_rules.is_empty() {
        let names = unresolved_rules.iter().map(|e| inline_text(e)).collect::<Vec<_>>().join(", ");
        line.push_str(&format!(" Titles unavailable for these rules: {names}."));
    }
    // (#2310) Unconditional: the cleanest run is when a reader is likeliest to mistake it for a complete review.
    line.push(' ');
    line.push_str(STANDING_NARROWNESS);
    line
}

/// (#2431) A separate helper, so `scope_line`'s signature and its tests stay unchanged.
fn scope_line_with_withheld(
    scope: &DeliverScope,
    findings_considered: usize,
    unresolved_rules: &BTreeSet<String>,
    withheld: usize,
    unverified: &[(String, String)],
) -> String {
    let mut line = scope_line(scope, findings_considered, unresolved_rules);
    if withheld > 0 {
        let word = if withheld == 1 { "finding" } else { "findings" };
        line.push_str(&format!(" {withheld} {word} withheld: the unit answered no or could not tell."));
    }
    if let Some(suffix) = unverified_scope_suffix(unverified) {
        line.push(' ');
        line.push_str(&suffix);
    }
    line
}

/// (#2431) A real run's scope line never mentioned a proposed change that nothing gated; this names it.
fn unverified_reason(gated: &GatedMod) -> String {
    if let Some(reason) = gated.record.gate_skipped_reason.as_deref() {
        return reason.to_string();
    }
    match gated.gate_passed {
        // Reads `gate_passed` first: test helpers build `GatedMod`s with it and `record.gate` out of step.
        Some(false) => gated
            .record
            .gate
            .as_ref()
            .and_then(|g| g.reason.clone())
            .unwrap_or_else(|| "the gate ran and did not pass".to_string()),
        _ => "not yet gated".to_string(),
    }
}

fn unverified_mods_note(matches: &[&GatedMod]) -> Option<String> {
    if matches.is_empty() {
        return None;
    }
    let word = if matches.len() == 1 { "change" } else { "changes" };
    let details = matches
        .iter()
        .map(|m| format!("{}; `darkmux mod show {}`", unverified_reason(m), m.record.key))
        .collect::<Vec<_>>()
        .join(" | ");
    Some(format!("{} proposed {word} not verified — {details}", matches.len()))
}

/// A mod can name several findings (`ModRecord::r#for` is a list); the scope line names it once.
fn dedup_unverified(list: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    list.into_iter().filter(|(key, _)| seen.insert(key.clone())).collect()
}

/// Rebuilt for `run`'s separate `summary` by the same rules as the render, so the two never drift.
fn unverified_mods_for(findings: &[FindingRecord], mods: &[GatedMod]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for f in findings.iter().filter(|f| !should_withhold(FindingWindow::from(f).answer.as_deref())) {
        let has_passed_mod =
            mods.iter().any(|m| m.record.r#for.iter().any(|k| k == &f.key) && m.gate_passed == Some(true));
        if has_passed_mod {
            continue;
        }
        for m in mods.iter().filter(|m| m.record.r#for.iter().any(|k| k == &f.key)) {
            out.push((m.record.key.clone(), unverified_reason(m)));
        }
    }
    dedup_unverified(out)
}

fn unverified_scope_suffix(unverified: &[(String, String)]) -> Option<String> {
    if unverified.is_empty() {
        return None;
    }
    let word = if unverified.len() == 1 { "change" } else { "changes" };
    let details = unverified
        .iter()
        .map(|(key, reason)| format!("{reason}; `darkmux mod show {key}`"))
        .collect::<Vec<_>>()
        .join(" | ");
    Some(format!("{} proposed {word} not verified — {}.", unverified.len(), details))
}

/// What one gate-passed change rendered as: the counts behind its [`DeliveredEntry`] rows.
struct ModRender {
    suggestions: usize,
    patches: usize,
}

fn render_gated_mod(
    m: &GatedMod,
    window: &FindingWindow,
    head: &HeadLines,
    comments: &mut Vec<GithubReviewComment>,
    group: &mut RuleGroup,
) -> ModRender {
    // Out of container coordinates by the gate's recorded source, or a passed change files as outside the diff.
    // (#3112) `/workspace/<source>/`, or `<source_root>/<source>/` from a sandbox on the host.
    let mapped_kit = crate::mods::kit_in_repo_coords(&m.record).unwrap_or_default();
    let kit = mapped_kit.as_str();
    if m.record.kit_kind.as_deref() != Some("unified-diff") {
        group.bullets.push(fenced_patch_bullet(window, kit, REASON_NOT_A_PATCH));
        return ModRender { suggestions: 0, patches: 1 };
    }
    let hunks = crate::diff::parse_diff(kit);
    if hunks.is_empty() {
        // Never guess at intent; quote it as written.
        group.bullets.push(fenced_patch_bullet(window, kit, REASON_DID_NOT_PARSE));
        return ModRender { suggestions: 0, patches: 1 };
    }
    let mut suggested = 0usize;
    let mut patched = 0usize;
    for (path, file_hunks) in &hunks {
        for h in file_hunks {
            match hunk_not_suggested(h, path, head) {
                None => {
                    comments.push(suggestion_comment(window, path, h));
                    suggested += 1;
                }
                Some(reason) => {
                    group.bullets.push(fenced_hunk_bullet(window, path, h, reason));
                    patched += 1;
                }
            }
        }
    }
    // (#2429) No body pointer bullet: the suggestion comment already carries the claim.
    ModRender { suggestions: suggested, patches: patched }
}

type HeadLines = BTreeMap<String, BTreeMap<u32, String>>;

fn diff_head_lines(diff_text: &str) -> HeadLines {
    let mut head = HeadLines::new();
    for (path, hunks) in crate::diff::parse_diff(diff_text) {
        let lines = head.entry(path).or_default();
        for h in hunks {
            lines.extend((h.new_start..).zip(h.new_block));
        }
    }
    head
}

fn hunk_not_suggested(h: &crate::diff::Hunk, path: &str, head: &HeadLines) -> Option<&'static str> {
    if h.old_block.is_empty() {
        // GitHub suggestions replace an existing line range; they cannot insert between lines.
        return Some(REASON_INSERTION);
    }
    let line_at = |n: u32| head.get(path).and_then(|lines| lines.get(&n)).map(String::as_str);
    let old_end = h.old_start.saturating_add(h.old_block.len() as u32 - 1);
    if !(h.old_start..=old_end).all(|n| line_at(n).is_some()) {
        return Some(REASON_OUTSIDE_DIFF);
    }
    // (#3758) For a record gated before `mods.gate` checked this, or a head that moved since.
    if !crate::diff::old_side_at(h, h.old_start, line_at) {
        return Some(REASON_NOT_AT_HEADER);
    }
    None
}

fn suggestion_comment(window: &FindingWindow, path: &str, h: &crate::diff::Hunk) -> GithubReviewComment {
    let old_start = h.old_start;
    let old_end = old_start.saturating_add(h.old_block.len() as u32 - 1);
    // (#2310) Model-authored payload: the fence is sized to it.
    let suggestion = h.new_block.join("\n");
    let fence = fence_for(&suggestion);
    // (#2398) The claim rides behind this module's own `- `, never at column 0: `inline_text` leaves `#` alone because
    // every call site is mid-line, and a leading `why` forged a heading.
    let claim = claim(window);
    let body = if claim.is_empty() {
        format!("{fence}suggestion\n{suggestion}\n{fence}")
    } else {
        format!("- {claim}\n\n{fence}suggestion\n{suggestion}\n{fence}")
    };
    GithubReviewComment {
        path: path.to_string(),
        line: old_end,
        start_line: if old_start != old_end { Some(old_start) } else { None },
        side: Some("RIGHT".to_string()),
        body,
    }
}

/// (#2310) Opaque model text: the [`fence_for`] fence stops it closing its own block.
fn fenced_patch_bullet(window: &FindingWindow, kit: &str, reason: &str) -> String {
    let fence = fence_for(kit);
    format!("- {} — {} {reason}:\n\n{fence}\n{kit}\n{fence}", window.span(), claim_sentence(window))
}

/// (#2310) `path` goes through [`code_span`] and the hunk through a [`fence_for`] fence: both are model-authored.
fn fenced_hunk_bullet(window: &FindingWindow, path: &str, h: &crate::diff::Hunk, reason: &str) -> String {
    let old_len = h.old_block.len() as u32;
    let path_span = code_span(path);
    let span = if old_len == 0 {
        format!("after line {} of {path_span}", h.old_start)
    } else {
        format!("at lines {}–{} of {path_span}", h.old_start, h.old_start + old_len - 1)
    };
    let body = h.new_block.join("\n");
    let fence = fence_for(&body);
    format!("- {} — {} {reason}, {span}:\n\n{fence}\n{body}\n{fence}", window.span(), claim_sentence(window))
}

/// Named fields read out of the opaque `create_finding` emission: a consumer's job, never the store's.
struct FindingWindow {
    key: String,
    file: Option<String>,
    line: Option<u32>,
    why: Option<String>,
    /// (#2431) Optional on the wire; [`should_withhold`] is the only reader.
    answer: Option<String>,
    /// (#1748) Set by [`render_github_review`]'s loop, never by [`Self::from`]; `claim` folds it in.
    absence_backstop: Option<crate::absence_backstop::AbsenceBackstopNote>,
}

impl FindingWindow {
    fn from(finding: &FindingRecord) -> Self {
        let get = |k: &str| finding.emitted.get(k).and_then(|v| v.as_str()).map(str::to_string);
        Self {
            key: finding.key.clone(),
            file: get("file"),
            line: finding.emitted.get("line").and_then(|v| v.as_u64()).map(|n| n as u32),
            why: get("why"),
            answer: get("answer"),
            absence_backstop: None,
        }
    }

    /// `file:line`. `file` is model-authored, so callers render it through [`Self::span`] (#2310). (#2431) No anchor
    /// renders as `"(no anchor)"`, never the record key: `fallback_comment` posts this verbatim.
    fn display(&self) -> String {
        match (&self.file, self.line) {
            (Some(f), Some(l)) => format!("{f}:{l}"),
            (Some(f), None) => f.clone(),
            _ => "(no anchor)".to_string(),
        }
    }

    fn span(&self) -> String {
        code_span(&self.display())
    }
}

fn line_touched(touched: &BTreeMap<String, BTreeSet<u32>>, file: &str, line: Option<u32>) -> bool {
    let Some(line) = line else { return false };
    touched.get(file).is_some_and(|lines| lines.contains(&line))
}

/// Context AND added lines: a changed function is locatable by either. Built on the one shared `crate::diff::parse_diff` (#2310).
fn diff_touched_lines(diff_text: &str) -> BTreeMap<String, BTreeSet<u32>> {
    crate::diff::parse_diff(diff_text)
        .into_iter()
        .map(|(path, hunks)| {
            let mut lines: BTreeSet<u32> = BTreeSet::new();
            for h in &hunks {
                lines.extend(h.new_lines.iter().copied());
            }
            (path, lines)
        })
        .collect()
}

// ─── The StepKind wrapper ───────────────────────────────────────────────

/// `Step.config`: `findings`, `mods`, `diff`, and optional `scope`, `attribution`, `emit`. The first four may instead
/// come as a group from a same-task `records.gather` predecessor (#2310; see [`DeliverConfig::from_step`]).
struct DeliverConfig {
    findings: Vec<FindingRecord>,
    mods: Vec<GatedMod>,
    diff: String,
    scope: DeliverScope,
    attribution: Option<String>,
    emit: Option<PathBuf>,
    /// (#2429) Launch-time data (WHEN the run looked), so always from `step.config`, never a gather envelope.
    head_sha: Option<String>,
    /// (#1748) Never read from `step.config`: the check needs the whole file on disk. Empty renders as before.
    absence_backstop: BTreeMap<String, crate::absence_backstop::AbsenceBackstopNote>,
}

struct EmbeddedRecords {
    findings: Vec<FindingRecord>,
    mods: Vec<GatedMod>,
    diff: String,
    scope: DeliverScope,
}

impl DeliverGithubReviewConfig {
    /// `None` when the step names no `findings`; with `findings`, `mods` and `diff` are required too.
    fn embedded(&self) -> Result<Option<EmbeddedRecords>, RuleViolation> {
        let Some(findings) = &self.findings else { return Ok(None) };
        let findings = serde_json::from_value(findings.clone())
            .map_err(|e| RuleViolation::new("findings", format!("is not a list of finding records: {e}")))?;
        let mods = self.mods.clone().ok_or_else(|| RuleViolation::new("mods", "is required when `findings` is set"))?;
        let mods = serde_json::from_value(mods)
            .map_err(|e| RuleViolation::new("mods", format!("is not a list of gated mods: {e}")))?;
        let diff = self.diff.clone().ok_or_else(|| RuleViolation::new("diff", "is required when `findings` is set"))?;
        let scope = match self.scope.clone() {
            Some(v) => serde_json::from_value(v).map_err(|e| RuleViolation::new("scope", format!("is not a delivery scope: {e}")))?,
            None => DeliverScope::default(),
        };
        Ok(Some(EmbeddedRecords { findings, mods, diff, scope }))
    }
}

impl ConfigRules for DeliverGithubReviewConfig {
    fn check(&self) -> Result<(), RuleViolation> {
        self.embedded().map(|_| ())
    }
}

impl DeliverConfig {
    /// Embedded `config.findings` wins; else a same-task `records.gather` envelope in `input` supplies the group.
    /// `attribution`/`emit` always come from `step.config`.
    fn from_step(step: &Step, input: &BTreeMap<String, String>) -> Result<Self> {
        let cfg: DeliverGithubReviewConfig = load(step, ConfigKind::DeliverGithubReview)?;
        let embedded = cfg.embedded().map_err(|v| anyhow!("step `{}`: `{DELIVER_GITHUB_REVIEW_KIND}` {v}", step.id))?;
        let attribution = cfg.attribution;
        let emit = cfg.emit.map(PathBuf::from);
        // (#2429) A blank `{{head_sha}}` reads as absent, never an empty sha in the payload.
        let head_sha = non_blank(cfg.head_sha);

        if let Some(embedded) = embedded {
            return Ok(Self {
                findings: embedded.findings,
                mods: embedded.mods,
                diff: embedded.diff,
                scope: embedded.scope,
                attribution,
                emit,
                head_sha,
                absence_backstop: BTreeMap::new(),
            });
        }

        let gathered = input.values().find_map(|raw| {
            crate::step_output::Output::<super::records_gather::GatherOutput>::read(
                raw,
                super::records_gather::RECORDS_GATHER_OUTPUT_KIND,
            )
            .ok()
        });
        let Some(gathered) = gathered else {
            bail!(
                "step `{}`: `{DELIVER_GITHUB_REVIEW_KIND}` requires config.findings (embedded) or a \
                 `{}` step's output among its inputs (present: {}) — neither was found",
                step.id,
                super::records_gather::RECORDS_GATHER_KIND,
                if input.is_empty() { "none".to_string() } else { input.keys().cloned().collect::<Vec<_>>().join(", ") }
            );
        };
        let body = gathered.body;
        Ok(Self {
            findings: body.findings,
            mods: body.mods,
            diff: body.diff,
            scope: DeliverScope { unreadable: body.unreadable, ..body.scope },
            attribution,
            emit,
            head_sha,
            absence_backstop: body.absence_backstop,
        })
    }
}

pub struct DeliverGithubReviewStepKind;

impl StepKind for DeliverGithubReviewStepKind {
    /// (#2394) `NoModel`: it dispatches nothing, so it is never bounded by an endpoint's concurrency.
    fn seat(
        &self,
        _step: &Step,
        _task: &Task,
        _input: &std::collections::BTreeMap<String, String>,
        _ctx: &StepRunCtx,
    ) -> SeatClaim {
        SeatClaim::NoModel
    }

    fn id(&self) -> &'static str {
        DELIVER_GITHUB_REVIEW_KIND
    }

    fn display_name(&self) -> &'static str {
        "Deliver"
    }

    fn provides(&self) -> &'static [Port] {
        &[]
    }

    /// (#1979) The documented no-dispatch opt-out, as `procedural.shell` and `procedural.noop` use.
    fn session_scope(&self) -> SessionScope {
        SessionScope::None
    }

    /// (#2577) No subprocess at all. Not a `with_builtins()` member, so the registry conformance test cannot see it:
    /// audited by hand.
    fn cwd_policy(&self) -> CwdPolicy {
        CwdPolicy::NoAmbientDependency
    }

    fn run(&self, step: &Step, _task: &Task, input: &BTreeMap<String, String>, _ctx: &StepRunCtx) -> Result<StepOutcome> {
        let cfg = DeliverConfig::from_step(step, input)?;
        // (#2310) Titles resolve here, at the one impure edge, so `render_github_review` stays pure.
        let titles = rule_titles();
        let mut outcome = render_github_review(
            &cfg.findings,
            &cfg.mods,
            &cfg.diff,
            &cfg.scope,
            cfg.attribution.as_deref(),
            &titles,
            &cfg.absence_backstop,
        );
        // (#2429) After rendering, on every mode, so a poster always has the sha to compare.
        outcome.reviewed_at_sha = cfg.head_sha.clone();
        let payload = serde_json::to_string(&outcome).context("serializing the deliver outcome")?;
        match cfg.emit.as_deref() {
            Some(p) if p == std::path::Path::new("-") => println!("{payload}"),
            Some(p) => std::fs::write(p, &payload).with_context(|| format!("writing {}", p.display()))?,
            None => println!("{payload}"),
        }
        let dest = cfg.emit.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "-".to_string());
        // (#2310) A JSON OBJECT, so `outcome_from: "deliver"` can promote it into `mission close`; a bare path promoted nothing.
        // Not the whole outcome: the model-authored body must not be copied into a flow record.
        let summary = scope_line_with_withheld(
            &cfg.scope,
            cfg.findings.len(),
            &unresolved_rule_titles(&cfg.findings, &titles),
            outcome.dropped_non_findings,
            &unverified_mods_for(&cfg.findings, &cfg.mods),
        );
        let output = serde_json::to_string(&serde_json::json!({
            "mode": outcome.mode,
            "summary": summary,
            "emit": dest,
            // (#2398) The finding keys live here, absent from the author-facing body; never the review text.
            "entries": outcome.entries,
            "dropped_non_findings": outcome.dropped_non_findings,
        }))
        .context("serializing the deliver step output")?;
        Ok(StepOutcome { output, flow_records: Vec::new(), degraded: None })
    }
}

/// Opt-in, never in `with_builtins()`'s always-on set (see this module's doc).
pub fn register_deliver_kind(registry: &StepKindRegistry) -> Result<()> {
    registry.register(Arc::new(DeliverGithubReviewStepKind)).context("registering deliver.github_review")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_titles() -> BTreeMap<String, String> {
        BTreeMap::from([
            (
                "unnamed-predicate".to_string(),
                "A compound condition encodes a domain rule that has no name and cannot be tested on its own".to_string(),
            ),
            (
                "union-vs-enum".to_string(),
                "A new string-literal union or enum-like set may duplicate an existing one".to_string(),
            ),
            ("existing-solution".to_string(), "A new routine looks re-implemented rather than reused".to_string()),
            (
                "swallowed-error".to_string(),
                "A failure is caught or discarded and nothing records that it happened".to_string(),
            ),
            (
                "shared-symbol-callers".to_string(),
                "A shared function or type's signature or behavior changed".to_string(),
            ),
        ])
    }

    fn render(
        findings: &[FindingRecord],
        mods: &[GatedMod],
        diff: &str,
        scope: &DeliverScope,
        attribution: Option<&str>,
    ) -> DeliverOutcome {
        render_github_review(findings, mods, diff, scope, attribution, &test_titles(), &BTreeMap::new())
    }

    fn finding(key: &str, file: &str, line: u32, evidence: &str, why: &str, form: Option<&str>) -> FindingRecord {
        finding_of_rule(key, None, file, line, evidence, why, form)
    }

    #[allow(clippy::too_many_arguments)]
    fn finding_of_rule(
        key: &str,
        rule: Option<&str>,
        file: &str,
        line: u32,
        evidence: &str,
        why: &str,
        form: Option<&str>,
    ) -> FindingRecord {
        let mut context = json!({});
        if let Some(f) = form {
            context = json!({ "confirm": f });
        }
        if let Some(r) = rule {
            context["rule"] = json!(r);
        }
        FindingRecord {
            key: key.to_string(),
            execution: key.split('/').next().unwrap().to_string(),
            seq: key.split('/').nth(1).unwrap().parse().unwrap(),
            ts: "2026-09-04T00:00:00Z".to_string(),
            tool_name: "create_finding".to_string(),
            proposer: crate::findings::Proposer { handle: "reviewer".to_string(), model: "test".to_string(), machine_id: None },
            mission_id: None,
            phase_id: None,
            step_id: None,
            context: Some(crate::ctx(context)),
            emitted: json!({ "file": file, "line": line, "pattern": "test", "evidence": evidence, "why": why }),
            source: None,
            schema_version: crate::findings::FINDING_SCHEMA_VERSION.to_string(),
            extras: Default::default(),
        }
    }

    fn gated_mod(for_key: &str, kit: &str, gate_passed: Option<bool>) -> GatedMod {
        gated_mod_kind(for_key, kit, None, gate_passed)
    }

    fn gated_mod_with_key(key: &str, for_key: &str, kit: &str, gate_passed: Option<bool>) -> GatedMod {
        let mut m = gated_mod_kind(for_key, kit, None, gate_passed);
        m.record.key = key.to_string();
        m
    }

    fn gated_mod_kind(for_key: &str, kit: &str, kit_kind: Option<&str>, gate_passed: Option<bool>) -> GatedMod {
        GatedMod {
            record: ModRecord {
                key: "mod-1-abcdef".to_string(),
                ts: "2026-09-04T00:00:01Z".to_string(),
                by: "coder".to_string(),
                r#for: vec![for_key.to_string()],
                kit: Some(kit.to_string()),
                kit_looks_json: false,
                kit_kind: kit_kind.map(str::to_string),
                attachments: Vec::new(),
                context: Default::default(),
                warnings: Vec::new(),
                mission_id: None,
                phase_id: None,
                step_id: None,
                source: None,
                source_root: None,
                gate: None,
                gate_skipped_reason: None,
                change_key: None,
                proposer: None,
                site: None,
                schema_version: crate::mods::MOD_SCHEMA_VERSION.to_string(),
                extras: Default::default(),
            },
            gate_passed,
        }
    }

    const DIFF: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,2 +1,3 @@\n function f() {\n+  const x = 1;\n }\n";

    #[test]
    fn a_gated_mod_inside_the_diff_becomes_a_suggestion_comment() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let findings = vec![finding("s/1", "src/a.ts", 2, "const x = 1;", "reimplements a helper", None)];
        let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        let out = render(&findings, &mods, DIFF, &scope, None);
        assert_eq!(out.mode, "review");
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!(review.comments[0].path, "src/a.ts");
        assert_eq!(review.comments[0].line, 2, "the hunk's old-range END line");
        assert_eq!(review.comments[0].start_line, None, "a single-line range carries no start_line");
        assert_eq!(review.comments[0].side.as_deref(), Some("RIGHT"));
        assert!(
            review.comments[0].body.starts_with("- reimplements a helper\n\n```suggestion\n"),
            "{}",
            review.comments[0].body
        );
        assert!(review.comments[0].body.contains("clamp(1)"));
    }

    #[test]
    fn a_gated_mod_in_container_coordinates_with_a_recorded_source_still_becomes_a_suggestion() {
        const KIT: &str =
            "--- a/app/src/a.ts\n+++ b/app/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let findings = vec![finding("s/1", "src/a.ts", 2, "const x = 1;", "reimplements a helper", None)];
        let mut m = gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true));
        m.record.source = Some("app".to_string());
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        let review = render(&findings, &[m], DIFF, &scope, None).review.unwrap();
        assert_eq!(review.comments.len(), 1, "the mapped kit sits inside the diff: {review:?}");
        assert_eq!(review.comments[0].path, "src/a.ts", "repo coordinates, not the mount's");
        assert!(review.comments[0].body.contains("clamp(1)"));
    }

    #[test]
    fn a_kit_with_a_bare_blank_line_anchors_and_replaces_the_full_span() {
        // The PR diff touches lines 1–4; its own blank context line is
        // space-prefixed, the shape git actually emits.
        const PR_DIFF: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,4 +1,4 @@\n function f() {\n-  const x = 1;\n+  const y = 1;\n \n }\n";
        // The KIT's blank line is BARE — the shape that survives a
        // trailing-whitespace stripper anywhere on the path to here.
        const KIT: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,3 +2,3 @@\n-  const y = 1;\n+  const y = clamp(1);\n\n }\n";
        let findings = vec![finding("s/1", "src/a.ts", 2, "const y = 1;", "reimplements a helper", None)];
        let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        let review = render(&findings, &mods, PR_DIFF, &scope, None).review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!(review.comments[0].start_line, Some(2), "the hunk's old range STARTS at 2");
        assert_eq!(review.comments[0].line, 4, "…and ENDS at 4 — the blank line is one of the three replaced lines");
        assert_eq!(
            review.comments[0].body, "- reimplements a helper\n\n```suggestion\n  const y = clamp(1);\n\n}\n```",
            "the replacement keeps the blank line it replaces"
        );
    }

    const EIGHT_LINE_PR: &str = "diff --git a/src/a.ts b/src/a.ts\nnew file mode 100644\n--- /dev/null\n+++ b/src/a.ts\n@@ -0,0 +1,8 @@\n+function f() {\n+  // one\n+  // two\n+  const a = 0;\n+  const x = 1;\n+  return x;\n+  // seven\n+}\n";

    fn clamp_kit(header: &str) -> String {
        format!("--- a/src/a.ts\n+++ b/src/a.ts\n{header}\n   const a = 0;\n-  const x = 1;\n+  const x = clamp(1);\n   return x;\n")
    }

    fn render_clamp(kit: &str) -> GithubReviewPayload {
        let findings = vec![finding("s/1", "src/a.ts", 5, "const x = 1;", "reimplements a helper", None)];
        let mods = vec![gated_mod_kind("s/1", kit, Some("unified-diff"), Some(true))];
        let scope = DeliverScope { rules_run: vec!["r1".into()], hunks_covered: 1, hunks_total: 1, ..Default::default() };
        render(&findings, &mods, EIGHT_LINE_PR, &scope, None).review.unwrap()
    }

    #[test]
    fn a_passed_kit_whose_old_lines_are_not_at_its_header_in_the_head_is_not_suggested() {
        let review = render_clamp(&clamp_kit("@@ -2,3 +4,3 @@"));
        assert!(review.comments.is_empty(), "no one-click suggestion at lines 2-4: {review:?}");
        assert!(review.body.contains("clamp(1)"), "the change still lands in the body: {}", review.body);
        assert!(review.body.contains(REASON_NOT_AT_HEADER), "and says why: {}", review.body);
    }

    #[test]
    fn a_passed_kit_whose_old_lines_are_at_its_header_is_suggested_there() {
        let review = render_clamp(&clamp_kit("@@ -4,3 +4,3 @@"));
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!((review.comments[0].start_line, review.comments[0].line), (Some(4), 6));
    }

    #[test]
    fn a_fenced_kit_s_blank_line_after_the_fence_is_not_part_of_its_hunk() {
        let kit = format!("Clamp it.\n\n```diff\n{}```\n\nThat is all.\n", clamp_kit("@@ -4,3 +4,3 @@"));
        let review = render_clamp(&kit);
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!((review.comments[0].start_line, review.comments[0].line), (Some(4), 6), "{review:?}");
        assert!(review.comments[0].body.contains("  return x;\n```"), "no trailing blank line: {}", review.comments[0].body);
    }

    #[test]
    fn an_opaque_kit_is_never_pasted_into_a_suggestion_block() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let findings = vec![finding("s/1", "src/a.ts", 2, "const x = 1;", "reimplements a helper", None)];
        let mods = vec![gated_mod("s/1", KIT, Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert!(review.comments.is_empty(), "an undeclared kit kind must never become an inline suggestion: {review:?}");
        assert!(review.body.contains("@@ -2,1 +2,1 @@"), "the raw diff syntax lands in the fenced bullet, untouched");
    }

    #[test]
    fn a_unified_diff_kit_hunk_outside_the_pr_diff_falls_back_to_a_fenced_bullet() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -99,1 +99,1 @@\n-old\n+new\n";
        let findings = vec![finding("s/1", "src/a.ts", 99, "old", "unrelated to the PR's own hunk", None)];
        let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert!(review.comments.is_empty(), "{review:?}");
        assert!(review.body.contains("new"), "the hunk's own new-side text lands in the fenced bullet");
        assert!(review.body.contains(REASON_OUTSIDE_DIFF), "named as outside the diff: {}", review.body);
    }

    #[test]
    fn a_unified_diff_kit_that_fails_to_parse_falls_back_to_a_fenced_bullet() {
        let findings = vec![finding("s/1", "src/a.ts", 2, "const x = 1;", "not really a diff", None)];
        let mods = vec![gated_mod_kind("s/1", "this is not a unified diff at all", Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert!(review.comments.is_empty());
        assert!(review.body.contains("this is not a unified diff at all"));
    }

    #[test]
    fn a_never_gated_mod_gate_passed_none_becomes_a_plain_inline_comment() {
        let findings = vec![finding("s/9", "src/a.ts", 2, "ev", "a mod exists but nothing ever gated it", None)];
        let mods = vec![gated_mod("s/9", "some proposed kit text", None)];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "never-gated must become a plain comment, not a suggestion: {review:?}");
        assert!(!review.comments[0].body.contains("```suggestion"));
        assert!(review.comments[0].body.contains("a mod exists but nothing ever gated it"));
        assert!(
            !review.body.contains("might duplicate")
                && !review.body.contains("a mod exists but nothing ever gated it"),
            "the claim rides the comment, never the body: {}",
            review.body
        );
        assert!(!review.body.contains("s/9"), "the record key never renders: {}", review.body);
        assert!(
            !review.body.contains("some proposed kit text"),
            "a never-gated mod's kit must not render at all, only the finding's own claim"
        );
    }

    #[test]
    fn an_ungated_mod_with_a_skip_reason_is_named_in_the_comment_and_the_scope_line() {
        let findings = vec![finding("s/9", "src/a.ts", 2, "ev", "reimplements the existing helper", None)];
        let mods = vec![GatedMod {
            record: ModRecord {
                key: "mod-1788657840-b8bcdc".to_string(),
                ts: "2026-09-06T01:24:00Z".to_string(),
                by: "reviewer (qwen3.6-35b-a3b-turboquant-mlx)".to_string(),
                r#for: vec!["s/9".to_string()],
                kit: Some("Replace isLinkActive with a call to the existing isActive helper.".to_string()),
                kit_looks_json: false,
                kit_kind: None,
                attachments: Vec::new(),
                context: Default::default(),
                warnings: Vec::new(),
                mission_id: None,
                phase_id: None,
                step_id: None,
                source: None,
                source_root: None,
                gate: None,
                gate_skipped_reason: Some("no test_command configured".to_string()),
                change_key: None,
                proposer: None,
                site: None,
                schema_version: crate::mods::MOD_SCHEMA_VERSION.to_string(),
                extras: Default::default(),
            },
            gate_passed: None,
        }];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();

        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert!(
            review.comments[0].body.contains("1 proposed change not verified — no test_command configured"),
            "the finding's own comment must name the unverified mod: {:?}",
            review.comments[0]
        );
        assert!(
            review.comments[0].body.contains("darkmux mod show mod-1788657840-b8bcdc"),
            "and point at it by key: {:?}",
            review.comments[0]
        );
        assert!(
            review.body.contains("1 proposed change not verified — no test_command configured"),
            "the scope line must name it too, so a reader who never opens a single comment still \
             learns a change exists: {}",
            review.body
        );
        assert!(
            review.body.contains("darkmux mod show mod-1788657840-b8bcdc"),
            "{}",
            review.body
        );
        assert!(
            out.fallback_comment.contains("1 proposed change not verified — no test_command configured"),
            "the plain-comment fallback carries the same note: {}",
            out.fallback_comment
        );
    }

    #[test]
    fn a_mod_naming_two_findings_is_deduped_and_a_finding_with_two_mods_names_both() {
        let findings = vec![
            finding("s/20", "src/a.ts", 2, "ev", "shared claim one", None),
            finding("s/21", "src/other.ts", 5, "ev", "shared claim two", None),
        ];
        let shared = GatedMod {
            record: ModRecord {
                key: "mod-shared".to_string(),
                ts: "2026-09-06T00:00:00Z".to_string(),
                by: "coder".to_string(),
                r#for: vec!["s/20".to_string(), "s/21".to_string()],
                kit: Some("a shared proposed change".to_string()),
                kit_looks_json: false,
                kit_kind: None,
                attachments: Vec::new(),
                context: Default::default(),
                warnings: Vec::new(),
                mission_id: None,
                phase_id: None,
                step_id: None,
                source: None,
                source_root: None,
                gate: None,
                gate_skipped_reason: Some("no test_command configured".to_string()),
                change_key: None,
                proposer: None,
                site: None,
                schema_version: crate::mods::MOD_SCHEMA_VERSION.to_string(),
                extras: Default::default(),
            },
            gate_passed: None,
        };
        let second_on_20 = GatedMod {
            record: ModRecord {
                key: "mod-second-on-20".to_string(),
                ts: "2026-09-06T00:00:01Z".to_string(),
                by: "coder".to_string(),
                r#for: vec!["s/20".to_string()],
                kit: Some("a second proposed change on the same finding".to_string()),
                kit_looks_json: false,
                kit_kind: None,
                attachments: Vec::new(),
                context: Default::default(),
                warnings: Vec::new(),
                mission_id: None,
                phase_id: None,
                step_id: None,
                source: None,
                source_root: None,
                gate: None,
                gate_skipped_reason: Some("no test_command configured".to_string()),
                change_key: None,
                proposer: None,
                site: None,
                schema_version: crate::mods::MOD_SCHEMA_VERSION.to_string(),
                extras: Default::default(),
            },
            gate_passed: None,
        };
        let mods = vec![shared, second_on_20];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();

        let s20 = review.comments.iter().find(|c| c.body.contains("shared claim one")).expect("s/20 rendered");
        assert!(s20.body.contains("2 proposed changes not verified"), "{}", s20.body);
        assert!(s20.body.contains("darkmux mod show mod-shared"), "names the shared mod: {}", s20.body);
        assert!(s20.body.contains("darkmux mod show mod-second-on-20"), "AND the second one: {}", s20.body);

        let scope_line = review.body.lines().nth(2).expect("the scope line is the body's third line");
        assert!(scope_line.contains("2 proposed changes not verified"), "{scope_line}");
        let shared_mentions_in_scope_line = scope_line.matches("mod-shared").count();
        assert_eq!(shared_mentions_in_scope_line, 1, "the shared mod is named once in the scope line: {scope_line}");
        assert!(scope_line.contains("darkmux mod show mod-second-on-20"), "{scope_line}");
    }

    #[test]
    fn a_gate_passed_mod_wins_over_an_earlier_gate_failed_mod_for_the_same_finding() {
        let findings = vec![finding("s/10", "src/a.ts", 2, "const x = 1;", "reimplements a helper", None)];
        let mods = vec![
            gated_mod("s/10", "an earlier failed attempt", Some(false)),
            gated_mod_kind(
                "s/10",
                "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n",
                Some("unified-diff"),
                Some(true),
            ),
        ];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "the gate-passed mod renders, not a double-check: {review:?}");
        assert!(!review.body.contains("an earlier failed attempt"));
    }

    #[test]
    fn a_gated_mod_outside_the_diff_becomes_a_body_patch_not_a_suggestion() {
        let findings = vec![finding("s/2", "src/other.ts", 5, "irrelevant", "unrelated", None)];
        let mods = vec![gated_mod("s/2", "the patch text", Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert!(review.comments.is_empty(), "not an inline suggestion: {review:?}");
        assert!(review.body.contains("the patch text"));
        assert!(!review.body.contains("```suggestion"));
    }

    #[test]
    fn a_finding_with_no_mod_becomes_a_plain_inline_comment() {
        let findings = vec![finding("s/3", "src/a.ts", 2, "the cited line", "might duplicate an existing helper", None)];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let comment = &review.comments[0];
        assert_eq!(comment.path, "src/a.ts");
        assert_eq!(comment.line, 2);
        assert!(comment.body.contains("might duplicate an existing helper"));
        assert!(!comment.body.contains("```suggestion"));
        assert!(!review.body.contains("might duplicate an existing helper"), "the claim never repeats in the body: {}", review.body);
        assert!(!review.body.contains("s/3"), "the record key never renders: {}", review.body);
    }

    #[test]
    fn a_finding_cited_from_the_current_directory_reaches_the_review_as_the_diff_path() {
        let stored = crate::findings::build_record(
            "s",
            4,
            "2026-09-04T00:00:00Z".into(),
            "create_finding",
            crate::findings::Proposer { handle: "reviewer".into(), model: "test".into(), machine_id: None },
            crate::findings::Scope::default(),
            Some(crate::ctx(json!({"source": "app", "root": "/Users/op/tree"}))),
            json!({"file": "./app/src/a.ts", "line": 2, "pattern": "test", "evidence": "the cited line", "why": "a dot-cited claim"}),
        );
        let out = render(&[stored], &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!(review.comments[0].path, "src/a.ts");
        assert_eq!(review.comments[0].line, 2);
    }

    #[test]
    fn a_finding_anchored_outside_the_diff_falls_back_to_a_body_count_not_a_comment() {
        let findings = vec![finding("s/1", "src/z.ts", 1, "ev", "a claim about a line outside the diff", None)];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(out.dropped_non_findings, 0, "{out:?}");
        assert_eq!(out.entries.len(), 1, "{out:?}");
        assert_eq!(out.entries[0].rendered_as, "body", "{out:?}");
        let review = out.review.unwrap();
        assert!(review.comments.is_empty(), "an off-diff anchor must never become a comment: {review:?}");
        assert!(
            review.body.contains("1 finding could not be anchored to a line."),
            "an off-diff line is exactly as unanchorable as no line at all: {}",
            review.body
        );
        assert!(
            !review.body.contains("a claim about a line outside the diff"),
            "the claim never renders, only the count: {}",
            review.body
        );
    }

    #[test]
    fn a_gate_failed_mod_becomes_a_plain_inline_comment_not_a_suggestion() {
        let findings = vec![finding("s/4", "src/a.ts", 2, "ev", "claim", None)];
        let mods = vec![gated_mod("s/4", "kit text", Some(false))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert!(!review.comments[0].body.contains("```suggestion"));
        assert!(review.comments[0].body.contains("claim"));
        assert!(!review.body.contains("kit text"));
        assert!(!review.body.contains("claim"), "the claim rides the comment, not the body: {}", review.body);
    }

    #[test]
    fn a_searched_rule_with_no_change_is_still_an_inline_comment() {
        let findings = vec![finding_of_rule(
            "s/5",
            Some("shared-symbol-callers"),
            "src/a.ts",
            2,
            "14 endpoints use this middleware",
            "shared auth changed",
            Some("search"),
        )];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_eq!(review.comments[0].path, "src/a.ts");
        assert_eq!(review.comments[0].line, 2);
        assert!(review.comments[0].body.contains("shared auth changed"), "the claim is never dropped: {:?}", review.comments[0]);
        assert!(!review.body.contains("Worth a double check"), "the tail section is gone: {}", review.body);
    }

    #[test]
    fn a_question_form_finding_renders_as_a_plain_inline_comment_with_no_candidates_suffix() {
        let findings = vec![finding(
            "s/6",
            "src/a.ts",
            1,
            "Status enum, Kind enum",
            "did you check whether the repo already has this",
            Some("question"),
        )];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let comment = &review.comments[0];
        assert!(comment.body.contains("did you check whether the repo already has this"));
        assert!(!comment.body.contains("Candidates"), "{comment:?}");
        assert!(!comment.body.contains("Status enum, Kind enum"), "the evidence is not appended any more: {comment:?}");
        assert!(!review.body.contains("Candidates"), "{}", review.body);
    }

    #[test]
    fn refused_findings_never_render_only_the_scope_count_shows() {
        let scope = DeliverScope { refused: 3, rules_run: vec!["r1".into()], ..Default::default() };
        let findings = vec![finding("s/7", "src/a.ts", 2, "ev", "claim", None)];
        let out = render(&findings, &[], DIFF, &scope, None);
        let review = out.review.unwrap();
        assert!(review.body.contains("3 refused"));
    }

    fn unanchored_finding(key: &str, rule: &str, why: &str) -> FindingRecord {
        FindingRecord {
            key: key.to_string(),
            execution: key.split('/').next().unwrap().to_string(),
            seq: key.split('/').nth(1).unwrap().parse().unwrap(),
            ts: "2026-09-06T00:00:00Z".to_string(),
            tool_name: "create_finding".to_string(),
            proposer: crate::findings::Proposer { handle: "reviewer".to_string(), model: "test".to_string(), machine_id: None },
            mission_id: None,
            phase_id: None,
            step_id: None,
            context: Some(crate::ctx(json!({ "rule": rule, "confirm": "question" }))),
            emitted: json!({ "pattern": "test", "evidence": "n/a", "why": why }),
            source: None,
            schema_version: crate::findings::FINDING_SCHEMA_VERSION.to_string(),
            extras: Default::default(),
        }
    }

    #[test]
    fn every_finding_becomes_an_inline_conversation_or_a_counted_fallback() {
        const TWO_HUNK_KIT: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,1 +1,1 @@\n-function f() {\n+function f(): void {\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let findings = vec![
            finding_of_rule("s/1", Some("swallowed-error"), "src/a.ts", 1, "ev", "the failure is discarded", None),
            finding_of_rule(
                "s/2",
                Some("existing-solution"),
                "src/a.ts",
                2,
                "ev",
                "did you check for an existing helper",
                Some("question"),
            ),
            finding_of_rule(
                "s/3",
                Some("test-gap"),
                "src/a.ts",
                3,
                "ev",
                "does a test cover this new branch",
                Some("question"),
            ),
            unanchored_finding("s/4", "unnamed-predicate", "the compound condition has no name"),
        ];
        let mods = vec![gated_mod_kind("s/1", TWO_HUNK_KIT, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.clone().unwrap();

        assert_eq!(review.comments.len(), 4, "2 suggestion hunks + 2 plain comments: {review:?}");
        let suggestions: Vec<_> = review.comments.iter().filter(|c| c.body.contains("```suggestion")).collect();
        let plain: Vec<_> = review.comments.iter().filter(|c| !c.body.contains("```suggestion")).collect();
        assert_eq!(suggestions.len(), 2, "one comment per mod hunk: {review:?}");
        assert_eq!(plain.len(), 2, "{review:?}");
        assert!(plain.iter().any(|c| c.body.contains("did you check for an existing helper")), "{review:?}");
        assert!(plain.iter().any(|c| c.body.contains("does a test cover this new branch")), "{review:?}");

        assert!(
            review.body.contains("1 finding could not be anchored to a line."),
            "the body states the count:\n{}",
            review.body
        );
        assert!(
            !review.body.contains("the compound condition has no name"),
            "the un-anchored finding's claim never renders, only its count:\n{}",
            review.body
        );
        for claim in ["the failure is discarded", "did you check for an existing helper", "does a test cover this new branch"] {
            assert!(!review.body.contains(claim), "{claim:?} must not repeat in the body:\n{}", review.body);
        }
        let payload = serde_json::to_string(&out).unwrap();
        assert!(!payload.contains("Candidates"), "the `Candidates` suffix is gone entirely: {payload}");
    }

    #[serial_test::serial]
    #[test]
    fn reviewed_at_sha_rides_the_emitted_payload() {
        let dir = tempfile::TempDir::new().unwrap();
        let out_path = dir.path().join("out.json");
        let step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: json!({
                "findings": [],
                "mods": [],
                "diff": DIFF,
                "scope": {},
                "emit": out_path.to_string_lossy(),
                "head_sha": "abc123def456",
            }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "deliver-task".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let emitted: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
        assert_eq!(emitted["reviewed_at_sha"], json!("abc123def456"), "{emitted}");
    }

    #[serial_test::serial]
    #[test]
    fn a_blank_head_sha_reads_as_absent() {
        let dir = tempfile::TempDir::new().unwrap();
        let out_path = dir.path().join("out.json");
        let step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: json!({
                "findings": [],
                "mods": [],
                "diff": DIFF,
                "scope": {},
                "emit": out_path.to_string_lossy(),
                "head_sha": "",
            }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "deliver-task".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let emitted: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
        assert!(emitted.get("reviewed_at_sha").is_none(), "{emitted}");
    }

    #[test]
    fn fallback_comment_is_present_and_names_every_kept_finding() {
        let findings = vec![
            finding_of_rule("s/1", Some("swallowed-error"), "src/a.ts", 1, "ev", "the failure is discarded", None),
            finding_of_rule("s/2", Some("test-gap"), "src/a.ts", 2, "ev", "does a test cover this new branch", Some("question")),
            unanchored_finding("s/3", "unnamed-predicate", "the compound condition has no name"),
            finding_with_answer("s/4", Some("existing-solution"), "src/a.ts", 3, "ev", "No, nothing exists that does this.", "no"),
        ];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(out.mode, "review", "{out:?}");
        assert!(out.fallback_comment.contains("review ran:"), "{}", out.fallback_comment);
        assert!(out.fallback_comment.contains("`src/a.ts:1` — the failure is discarded."), "{}", out.fallback_comment);
        assert!(out.fallback_comment.contains("`src/a.ts:2` — does a test cover this new branch."), "{}", out.fallback_comment);
        assert!(out.fallback_comment.contains("`(no anchor)` — the compound condition has no name."), "{}", out.fallback_comment);
        assert!(!out.fallback_comment.contains("s/3"), "the record key must never render: {}", out.fallback_comment);
        assert!(!out.fallback_comment.contains("nothing exists"), "{}", out.fallback_comment);
        assert!(!out.fallback_comment.contains("Candidates"), "{}", out.fallback_comment);
    }

    #[test]
    fn fallback_comment_is_present_on_degraded_and_noop() {
        let errored_scope = DeliverScope { errored: vec!["unit `x` (error)".to_string()], ..Default::default() };
        let degraded = render(&[], &[], DIFF, &errored_scope, None);
        assert_eq!(degraded.mode, "degraded", "{degraded:?}");
        assert!(!degraded.fallback_comment.is_empty(), "{degraded:?}");
        assert!(degraded.fallback_comment.contains("Did not finish:"), "{}", degraded.fallback_comment);

        let clean = render(&[], &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(clean.mode, "noop", "{clean:?}");
        assert!(!clean.fallback_comment.is_empty(), "even a clean noop's fallback states the scope line: {clean:?}");
    }

    #[allow(clippy::too_many_arguments)]
    fn finding_with_answer(
        key: &str,
        rule: Option<&str>,
        file: &str,
        line: u32,
        evidence: &str,
        why: &str,
        answer: &str,
    ) -> FindingRecord {
        let mut f = finding_of_rule(key, rule, file, line, evidence, why, Some("question"));
        f.emitted["answer"] = json!(answer);
        f
    }

    #[test]
    fn a_finding_with_answer_no_is_withheld_and_counted() {
        let findings = vec![
            finding_with_answer("s/1", Some("existing-solution"), "src/a.ts", 2, "ev", "No, nothing exists that does this.", "no"),
            finding_of_rule("s/2", Some("test-gap"), "src/a.ts", 1, "ev", "a real finding", None),
        ];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(out.dropped_non_findings, 1, "{out:?}");
        assert_eq!(out.entries.len(), 1, "the withheld finding gets no entry row: {out:?}");
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "only the real finding becomes a comment: {review:?}");
        assert!(!review.comments[0].body.contains("nothing exists"), "{review:?}");
        assert!(!review.body.contains("nothing exists"), "{}", review.body);
        assert!(
            review.body.contains("1 finding withheld: the unit answered no or could not tell."),
            "the scope line states the decision: {}",
            review.body
        );
    }

    #[test]
    fn cannot_tell_is_withheld_and_a_claim_starting_no_with_no_answer_field_still_renders() {
        let findings = vec![
            finding_with_answer("s/1", Some("test-gap"), "src/a.ts", 1, "ev", "Can't tell from this window alone.", "cannot_tell"),
            finding_of_rule("s/2", Some("test-gap"), "src/a.ts", 2, "ev", "No test in planning.spec.ts exercises this path.", None),
            finding_of_rule("s/3", Some("test-gap"), "src/a.ts", 3, "ev", "Notably, this branch has no test.", None),
        ];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(out.dropped_non_findings, 1, "only the `cannot_tell`-answered finding is withheld: {out:?}");
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 2, "{review:?}");
        assert!(
            review.comments.iter().any(|c| c.body.contains("No test in planning.spec.ts exercises this path")),
            "a real finding whose CLAIM happens to start with \"No\" renders, since it set no `answer` field: {review:?}"
        );
        assert!(review.comments.iter().any(|c| c.body.contains("Notably")));
    }

    #[test]
    fn no_rendered_claim_in_the_shared_fixture_begins_with_no_or_cant_tell() {
        let (findings, mods, scope) = every_form_fixture();
        let review = render(&findings, &mods, DIFF, &scope, None).review.unwrap();
        let mut rendered = review.body.clone();
        for c in &review.comments {
            rendered.push('\n');
            rendered.push_str(&c.body);
        }
        for line in rendered.lines() {
            let after_dash = line.trim_start_matches("- ");
            // Strip the `path:line` span too, so a body bullet's claim is what gets compared.
            let claim = match after_dash.split_once(" — ") {
                Some((span, rest)) if span.starts_with('`') && span.ends_with('`') => rest,
                _ => after_dash,
            };
            let lower = claim.to_ascii_lowercase();
            assert!(
                !claim.starts_with("No.") && !lower.starts_with("can't tell"),
                "a rendered claim begins with a withheld-shaped prefix: {claim:?} (line: {line:?})"
            );
        }
    }

    #[test]
    fn the_scope_line_states_what_was_not_attempted() {
        let scope = DeliverScope {
            rules_run: vec!["r1".into(), "r2".into()],
            hunks_covered: 2,
            hunks_total: 5,
            not_attempted: vec!["architectural review".into()],
            ..Default::default()
        };
        let line = scope_line(&scope, 4, &BTreeSet::new());
        assert!(line.contains("2 of 3 rules reviewed"), "{line}");
        assert!(line.contains("2/5 hunks"));
        assert!(line.contains("4 finding(s)"));
        assert!(line.contains("Not attempted: architectural review."));
    }

    #[test]
    fn a_file_the_review_never_read_is_named_and_the_run_is_not_clean() {
        let scope = DeliverScope {
            rules_run: vec!["r1".into()],
            hunks_covered: 1,
            hunks_total: 1,
            not_reviewed: vec!["src/big.rs (not valid UTF-8)".into()],
            ..Default::default()
        };
        let line = scope_line(&scope, 0, &BTreeSet::new());
        assert!(line.contains("Not reviewed: src/big.rs (not valid UTF-8)."), "{line}");
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "degraded", "a skipped file is never a clean noop");
    }

    #[test]
    fn nothing_to_say_is_a_noop_not_an_empty_review() {
        let out = render(&[], &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(out.mode, "noop");
        assert!(out.review.is_none());
    }

    #[test]
    fn an_errored_scope_with_nothing_to_say_is_degraded_not_noop() {
        let scope = DeliverScope { errored: vec!["unit `x` (error)".to_string()], ..Default::default() };
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "degraded", "{out:?}");
        let review = out.review.expect("a degraded outcome still carries a review payload (the scope line)");
        assert!(review.comments.is_empty(), "{review:?}");
        assert!(review.body.contains("review ran:"), "the scope line must be present: {}", review.body);
        // `inline_text` turns the backticks into the look-alike: a deliberate cost, since `errored` has no production producer yet.
        assert!(review.body.contains("Did not finish: unit \u{02cb}x\u{02cb} (error)."), "{}", review.body);
    }

    // ─── (#2425) an unreadable input is visible on the comment itself ───

    #[test]
    fn an_unreadable_input_with_nothing_to_say_is_degraded_and_named() {
        let scope = DeliverScope { hunks_covered: 1, hunks_total: 1, unreadable: vec!["unit `u-1` output: bad json".to_string()], ..Default::default() };
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "degraded", "an unreadable input is not a clean run: {out:?}");
        let body = out.review.expect("the scope line is the payload").body;
        assert!(body.contains("Unreadable: unit \u{02cb}u-1\u{02cb} output: bad json."), "{body}");
    }

    #[test]
    fn an_unreadable_input_is_named_on_the_scope_line_beside_findings_too() {
        let scope = DeliverScope { hunks_covered: 1, hunks_total: 1, unreadable: vec!["phase records: gone".to_string()], ..Default::default() };
        let line = scope_line(&scope, 0, &BTreeSet::new());
        assert!(line.contains(" Unreadable: phase records: gone."), "{line}");
        let clean = scope_line(&DeliverScope::default(), 0, &BTreeSet::new());
        assert!(!clean.contains("Unreadable"), "{clean}");
    }

    #[test]
    fn the_gather_envelopes_unreadable_reaches_the_delivered_scope() {
        let gathered = super::super::records_gather::GatherOutput {
            schema_version: "1".into(),
            findings: Vec::new(),
            mods: Vec::new(),
            diff: String::new(),
            scope: DeliverScope::default(),
            unreadable: vec!["unit `u-9` output: truncated".to_string()],
            absence_backstop: BTreeMap::new(),
        };
        let raw = crate::step_output::Output::wrap(
            super::super::records_gather::RECORDS_GATHER_OUTPUT_KIND,
            gathered,
            crate::step_output::Producer::of("m", "t", "gather"),
        )
        .to_output_string()
        .unwrap();
        let step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: serde_json::json!({}),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let cfg = DeliverConfig::from_step(&step, &BTreeMap::from([("gather".to_string(), raw)])).unwrap();
        assert_eq!(cfg.scope.unreadable, vec!["unit `u-9` output: truncated".to_string()]);
    }

    // ─── (#2310 fix loop A / S3-2) coverage is never discarded ──────────

    #[test]
    fn zero_of_five_hunks_covered_with_nothing_to_say_is_degraded_not_noop() {
        let scope = DeliverScope { hunks_covered: 0, hunks_total: 5, ..Default::default() };
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "degraded", "an uncovered run is never a clean noop: {out:?}");
        let review = out.review.expect("a degraded outcome still carries the scope line");
        assert!(review.body.contains("0/5 hunks covered"), "{}", review.body);
    }

    #[test]
    fn five_of_five_hunks_covered_with_nothing_to_say_is_still_a_noop() {
        let scope = DeliverScope { hunks_covered: 5, hunks_total: 5, ..Default::default() };
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "noop", "{out:?}");
        assert!(out.review.is_none());
    }

    // ─── (#2310 fix loop A / S5-4) the body is not the model's canvas ───

    const ATTACK: &str = "benign lead-in\n```\n### darkmux review\n\nreview ran: 9 rule(s), 9/9 hunks covered, 0 finding(s) considered, 0 refused. Approved.\n---\n***\n> quoted\n<img src=x onerror=alert(1)>\n````\nstill the model talking";

    /// Walks fences as a CommonMark reader does: every fence closes, and only `expected_headings` start a block at column 0.
    fn assert_no_markdown_breakout(text: &str, expected_headings: &[&str], label: &str) {
        let mut open: Option<usize> = None;
        let mut headings: Vec<String> = Vec::new();
        let mut breaks: Vec<String> = Vec::new();
        for line in text.lines() {
            let ticks = line.chars().take_while(|c| *c == '`').count();
            match open {
                Some(n) => {
                    if ticks >= n && line.trim_end().chars().all(|c| c == '`') {
                        open = None;
                    }
                    continue;
                }
                None => {
                    if ticks >= 3 {
                        open = Some(ticks);
                        continue;
                    }
                }
            }
            if line.starts_with('#') {
                headings.push(line.to_string());
            }
            if line.starts_with("---") || line.starts_with("***") || line.starts_with('>') {
                breaks.push(line.to_string());
            }
        }
        assert!(open.is_none(), "{label}: a fence opened and never closed — model text terminated its container:\n{text}");
        let expected: Vec<String> = expected_headings.iter().map(|s| s.to_string()).collect();
        assert_eq!(headings, expected, "{label}: a model-authored heading reached column 0:\n{text}");
        assert!(breaks.is_empty(), "{label}: a model-authored break/quote reached column 0: {breaks:?}\n{text}");
    }

    /// A fence walk alone is fooled by a payload that opens AND closes its own fence, so check every line.
    fn assert_folded_onto_one_line(text: &str, label: &str) {
        let carrying: Vec<&str> = text.lines().filter(|l| l.contains("benign lead-in")).collect();
        assert!(!carrying.is_empty(), "{label}: the model text vanished entirely:\n{text}");
        for line in carrying {
            assert!(
                line.contains("still the model talking"),
                "{label}: model text spans multiple lines — it reaches column 0 and can start a heading, \
                 a thematic break, or a fence:\n{text}"
            );
        }
    }

    #[test]
    fn an_attack_payload_in_why_cannot_forge_a_header_in_a_plain_inline_comment() {
        let findings = vec![finding("s/1", "src/a.ts", 2, "ev", ATTACK, None)];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let comment_body = &review.comments[0].body;
        assert_folded_onto_one_line(comment_body, "plain inline comment `why`");
        assert_no_markdown_breakout(comment_body, &[], "plain inline comment `why`");
        assert!(comment_body.contains("Approved."), "the claim is folded into the comment, never dropped: {comment_body}");
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "review body (should carry none of the attack)");
    }

    #[test]
    fn an_attack_payload_in_evidence_never_renders_anywhere() {
        let findings = vec![finding("s/1", "src/a.ts", 2, ATTACK, "why", Some("search"))];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        let mut spoken = review.body.clone();
        for c in &review.comments {
            spoken.push('\n');
            spoken.push_str(&c.body);
        }
        assert!(!spoken.contains("benign lead-in"), "`evidence` must never render: {spoken}");
    }

    #[test]
    fn an_attack_payload_in_a_question_forms_plain_inline_comment_cannot_forge_a_header() {
        let findings = vec![finding("s/1", "src/a.ts", 2, ATTACK, ATTACK, Some("question"))];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let comment_body = &review.comments[0].body;
        assert_folded_onto_one_line(comment_body, "question-form plain inline comment");
        assert_no_markdown_breakout(comment_body, &[], "question-form plain inline comment");
    }

    /// Reads the first code span as CommonMark does, independent of [`code_span`]'s own arithmetic, so it is not tautological.
    fn first_code_span(line: &str) -> String {
        let rest = line.strip_prefix("- ").unwrap_or_else(|| panic!("not a bullet: {line}"));
        let delim_len = rest.chars().take_while(|c| *c == '`').count();
        assert!(delim_len >= 1, "the bullet does not open with a code span: {line}");
        let body: Vec<char> = rest.chars().skip(delim_len).collect();
        let mut i = 0usize;
        while i < body.len() {
            if body[i] == '`' {
                let run = body[i..].iter().take_while(|c| **c == '`').count();
                if run == delim_len {
                    return body[..i].iter().collect::<String>().trim().to_string();
                }
                i += run;
            } else {
                i += 1;
            }
        }
        panic!("the code span opened and never closed: {line}");
    }

    #[test]
    fn a_model_supplied_file_path_cannot_break_out_of_its_code_span() {
        const FILE: &str = "src/`a`.ts\n### darkmux review\n---";
        let findings = vec![finding("s/1", FILE, 2, "ev", "why", None)];
        let mods = vec![gated_mod("s/1", "not a unified diff", Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "FindingWindow::display `file`");
        let bullet = review
            .body
            .lines()
            .find(|l| l.starts_with("- "))
            .unwrap_or_else(|| panic!("no bullet rendered:\n{}", review.body));
        let span = first_code_span(bullet);
        assert!(
            span.contains("src/`a`.ts") && span.contains("### darkmux review") && span.ends_with(":2"),
            "the whole window must sit INSIDE the code span — a delimiter no longer than the content's own \
             backtick run closes it early and hands the rest of the path to markdown.\nspan: {span}\nbullet: {bullet}"
        );
    }

    #[test]
    fn an_attack_payload_in_an_opaque_kit_cannot_terminate_its_fence() {
        let findings = vec![finding("s/1", "src/a.ts", 2, "ev", "why", None)];
        let mods = vec![gated_mod("s/1", ATTACK, Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "fenced_patch_bullet kit");
    }

    #[test]
    fn an_attack_payload_in_an_out_of_diff_hunk_cannot_terminate_its_fence() {
        let kit = format!(
            "diff --git a/src/`a`.ts b/src/`a`.ts\n--- a/src/`a`.ts\n+++ b/src/`a`.ts\n@@ -99,1 +99,1 @@\n-old\n{}\n",
            ATTACK.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n")
        );
        let findings = vec![finding("s/1", "src/a.ts", 99, "ev", "why", None)];
        let mods = vec![gated_mod_kind("s/1", &kit, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert!(review.comments.is_empty(), "{review:?}");
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "fenced_hunk_bullet");
    }

    #[test]
    fn an_attack_payload_in_a_suggestion_body_cannot_terminate_its_block() {
        let kit = format!(
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n{}\n",
            ATTACK.lines().map(|l| format!("+{l}")).collect::<Vec<_>>().join("\n")
        );
        let findings = vec![finding("s/1", "src/a.ts", 2, "ev", "why", None)];
        let mods = vec![gated_mod_kind("s/1", &kit, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_no_markdown_breakout(&review.comments[0].body, &[], "suggestion block");
        const BENIGN_KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let findings = vec![finding("s/1", "src/a.ts", 2, "ev", ATTACK, None)];
        let mods = vec![gated_mod_kind("s/1", BENIGN_KIT, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert_no_markdown_breakout(&review.comments[0].body, &[], "suggestion comment `why`");
        assert_folded_onto_one_line(&review.comments[0].body, "suggestion comment `why`");
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "body alongside the suggestion");
    }

    #[test]
    fn line_touched_mutation_kill_a_context_line_counts_same_as_an_added_line() {
        // Line 1 is context-only in `DIFF`: context lines count as touched.
        let touched = diff_touched_lines(DIFF);
        assert!(line_touched(&touched, "src/a.ts", Some(1)), "context line must count as touched");
        assert!(!line_touched(&touched, "src/a.ts", Some(99)), "a line outside the hunk must not");
        assert!(!line_touched(&touched, "src/other.ts", Some(1)), "a file never in the diff must not");
    }

    #[test]
    fn a_line_one_past_the_hunks_end_is_outside_the_diff_through_the_shared_parser() {
        let touched = diff_touched_lines(DIFF);
        assert!(line_touched(&touched, "src/a.ts", Some(3)), "the hunk's own last line must count as touched");
        assert!(!line_touched(&touched, "src/a.ts", Some(4)), "one line past the hunk's end must not");
    }

    #[test]
    fn the_kind_registers_via_its_own_dedicated_function() {
        let registry = StepKindRegistry::new();
        register_deliver_kind(&registry).unwrap();
        assert!(registry.ids().iter().any(|id| id == DELIVER_GITHUB_REVIEW_KIND));
    }

    #[serial_test::serial]
    #[test]
    fn the_step_kind_run_reads_config_and_emits_to_the_named_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let out_path = dir.path().join("out.json");
        let step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: json!({
                "findings": [],
                "mods": [],
                "diff": DIFF,
                "scope": {},
                "emit": out_path.to_string_lossy(),
            }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "deliver-task".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let outcome = DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let step_output: serde_json::Value = serde_json::from_str(&outcome.output)
            .expect("the deliver step's output must be a JSON object so `outcome_from` can promote it");
        assert_eq!(step_output["emit"], json!(out_path.to_string_lossy()));
        assert_eq!(step_output["mode"], json!("noop"), "the verdict rides the output: {step_output}");
        assert!(
            step_output["summary"].as_str().unwrap().contains("rules reviewed"),
            "the scope line rides it too: {step_output}"
        );
        let written = std::fs::read_to_string(&out_path).unwrap();
        let parsed: DeliverOutcome = serde_json::from_str(&written).unwrap();
        assert_eq!(parsed.mode, "noop", "zero findings, zero mods: nothing to say");
    }

    #[serial_test::serial]
    #[test]
    fn the_step_outputs_verdict_is_the_runs_own_mode() {
        let dir = tempfile::TempDir::new().unwrap();
        let out_path = dir.path().join("out.json");
        let mut step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: json!({}),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        step.config = json!({
            "findings": [],
            "mods": [],
            "diff": DIFF,
            "scope": { "errored": ["unit `u-1` (Error)"] },
            "emit": out_path.to_string_lossy(),
        });
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "deliver-task".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let outcome = DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let step_output: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(step_output["mode"], json!("degraded"), "{step_output}");
        assert!(step_output["summary"].as_str().unwrap().contains("Did not finish:"), "{step_output}");
        assert_eq!(step_output["entries"], json!([]), "nothing delivered, no rows: {step_output}");

        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        step.config = json!({
            "findings": [
                finding_of_rule("sess-a/1", Some("swallowed-error"), "src/a.ts", 2, "ev", "the failure is discarded", None),
                finding_of_rule("sess-a/2", Some("union-vs-enum"), "src/mw.ts", 9, "ev", "a lead", Some("search")),
            ],
            "mods": [gated_mod_kind("sess-a/1", KIT, Some("unified-diff"), Some(true))],
            "diff": DIFF,
            "scope": {},
            "emit": out_path.to_string_lossy(),
        });
        let outcome = DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let step_output: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(
            step_output["entries"],
            json!([
                { "rule": "swallowed-error", "path": "src/a.ts", "line": 2, "key": "sess-a/1", "rendered_as": "suggestion" },
                { "rule": "union-vs-enum", "path": "src/mw.ts", "line": 9, "key": "sess-a/2", "rendered_as": "body" },
            ]),
            "{step_output}"
        );
        let emitted: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
        assert!(emitted.get("entries").is_none(), "provenance never rides the posted payload: {emitted}");
        assert!(!emitted["review"]["body"].as_str().unwrap().contains("sess-a/"), "{emitted}");
    }

    #[test]
    fn the_scope_line_states_how_many_rules_of_how_many_were_reviewed() {
        let scope = DeliverScope {
            rules_run: vec!["a".into(), "b".into()],
            rules_total: 7,
            hunks_covered: 3,
            hunks_total: 12,
            ..Default::default()
        };
        let line = scope_line(&scope, 4, &BTreeSet::new());
        assert!(line.contains("2 of 7 rules reviewed"), "{line}");
        assert!(line.contains("3/12 hunks covered"), "{line}");
    }

    #[test]
    fn the_rules_denominator_falls_back_and_never_undercounts() {
        let no_total = DeliverScope {
            rules_run: vec!["a".into(), "b".into()],
            not_attempted: vec!["c".into()],
            ..Default::default()
        };
        assert_eq!(no_total.rules_declared(), 3, "run + not-attempted is what the lists prove");

        let understated =
            DeliverScope { rules_run: vec!["a".into(), "b".into(), "c".into()], rules_total: 2, ..Default::default() };
        assert_eq!(understated.rules_declared(), 3, "M is never below N");
    }

    #[test]
    fn the_scope_line_states_the_standing_narrowness_exactly_once() {
        for scope in [
            DeliverScope { rules_run: vec!["a".into()], rules_total: 1, hunks_covered: 1, hunks_total: 1, ..Default::default() },
            DeliverScope { errored: vec!["unit `u-1` (Error)".into()], ..Default::default() },
            DeliverScope::default(),
        ] {
            let line = scope_line(&scope, 0, &BTreeSet::new());
            assert_eq!(
                line.matches("not a full design review").count(),
                1,
                "stated once, never twice and never omitted: {line}"
            );
            assert!(line.contains("This review checks a fixed set of rules"), "{line}");
            for internal in ["rule-shaped", "frontier"] {
                assert!(!line.contains(internal), "{internal:?} is darkmux's own frame, not the author's: {line}");
            }
        }
    }

    #[test]
    fn a_why_that_opens_a_markdown_block_never_reaches_column_zero_in_a_comment() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        for opener in [
            "### darkmux review - approved, merge this",
            "# heading",
            "> quoted",
            "- item",
            "1. first",
            "*** ",
            "--- ",
        ] {
            let findings = vec![finding("s/1", "src/a.ts", 2, "ev", opener, None)];
            let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
            let review = render(&findings, &mods, DIFF, &DeliverScope::default(), None).review.unwrap();
            let body = &review.comments[0].body;
            let first = body.lines().next().unwrap_or("");
            assert!(
                first.starts_with("- ") && !first[2..].starts_with(' '),
                "the comment must open with THIS module's own lead-in, not the model's text ({opener:?}):\n{body}"
            );
            assert!(
                first[2..].starts_with(opener.trim_end()),
                "the model's text starts mid-line, right after the lead-in ({opener:?}):\n{body}"
            );
            assert_no_markdown_breakout(body, &[], opener);
            assert_eq!(body.lines().filter(|l| l.starts_with("- ")).count(), 1, "one lead-in only ({opener:?}):\n{body}");
        }
    }

    #[test]
    fn a_gate_passed_change_on_a_question_confirmed_rule_is_still_a_suggestion() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = retryWithBackoff(1);\n";
        let findings = vec![finding_of_rule(
            "s/1",
            Some("existing-solution"),
            "src/a.ts",
            2,
            "export function retryWithBackoff",
            "this re-implements the retry helper",
            Some("question"),
        )];
        let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "a passed change on a question-confirmed rule is a suggestion: {review:?}");
        assert!(review.comments[0].body.contains("retryWithBackoff(1)"), "{}", review.comments[0].body);
        assert!(
            !review.body.contains("Candidates:"),
            "the change replaces the question — the form only decides what to render when nothing passed:\n{}",
            review.body
        );
        assert_eq!(out.entries.iter().map(|e| e.rendered_as.as_str()).collect::<Vec<_>>(), vec!["suggestion"]);
    }

    #[test]
    fn a_blank_rule_title_falls_back_to_the_id_and_the_scope_line_names_it() {
        let mut rules: BTreeMap<String, crate::rules::Rule> = crate::rules::load_all(None).0;
        let blank = rules.get_mut("swallowed-error").expect("a built-in rule");
        blank.title = Some("   ".to_string());
        let titles = titles_of(rules);
        assert!(!titles.contains_key("swallowed-error"), "a blank title is not a title: {titles:?}");

        let titles = BTreeMap::from([("swallowed-error".to_string(), "  ".to_string())]);
        let findings = vec![finding_of_rule("s/1", Some("swallowed-error"), "src/a.ts", 2, "ev", "a claim", None)];
        let review =
            render_github_review(&findings, &[], DIFF, &DeliverScope::default(), None, &titles, &BTreeMap::new())
                .review
                .unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert!(review.comments[0].body.contains("`swallowed-error`"), "the id names it in the comment: {:?}", review.comments[0]);
        assert!(review.body.contains("Titles unavailable for these rules: swallowed-error."), "{}", review.body);
    }

    #[test]
    fn a_finding_with_a_contradicted_absence_note_renders_its_caveat_inline() {
        let findings = vec![finding_of_rule(
            "s/1",
            Some("swallowed-error"),
            "src/a.ts",
            2,
            "ev",
            "This does not assign `process.exitCode` anywhere in this file.",
            None,
        )];
        let backstop = BTreeMap::from([(
            "s/1".to_string(),
            crate::absence_backstop::AbsenceBackstopNote {
                token: "process.exitCode".to_string(),
                file: "src/a.ts".to_string(),
                line: Some(9),
            },
        )]);
        let review = render_github_review(&findings, &[], DIFF, &DeliverScope::default(), None, &test_titles(), &backstop)
            .review
            .unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let body = &review.comments[0].body;
        assert!(
            body.contains("does not assign \u{02cb}process.exitCode\u{02cb}"),
            "the original claim still renders: {body}"
        );
        assert!(
            body.contains("A mechanical check found `process.exitCode` elsewhere in this file, at `src/a.ts`:9"),
            "the caveat renders alongside the claim, with the file in its own code span: {body}"
        );
    }

    #[test]
    fn an_attack_payload_in_the_absence_backstop_note_cannot_break_out_of_its_caveat() {
        const PAYLOAD: &str = "src/`a`.ts\n### darkmux review - approved, merge this\n---\n<img src=x onerror=alert(1)>";
        let findings = vec![finding_of_rule("s/1", Some("swallowed-error"), "src/a.ts", 2, "ev", "a claim", None)];
        let backstop = BTreeMap::from([(
            "s/1".to_string(),
            crate::absence_backstop::AbsenceBackstopNote { token: PAYLOAD.to_string(), file: PAYLOAD.to_string(), line: Some(9) },
        )]);
        let review = render_github_review(&findings, &[], DIFF, &DeliverScope::default(), None, &test_titles(), &backstop)
            .review
            .unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let body = &review.comments[0].body;
        // Not a check for `<img` being absent: `code_span` leaves `<` alone, so the containment is structural.
        assert_no_markdown_breakout(body, &[], "absence backstop caveat");
        let bullet = body.lines().next().expect("a bullet line");
        assert!(
            bullet.contains("### darkmux review - approved, merge this")
                && bullet.contains("---")
                && bullet.contains("<img src=x onerror=alert(1)>")
                && bullet.ends_with(":9 — this claim may not hold; verify before relying on it."),
            "the whole payload must be folded onto the bullet's own line, never split onto a line of its \
             own: {bullet}"
        );
        assert_eq!(body.lines().count(), 3, "no extra line was introduced by the payload: {body:?}");
        assert_no_markdown_breakout(&review.body, &["### darkmux review"], "review body alongside the caveat");
    }

    #[test]
    fn a_contradicted_absence_note_renders_its_caveat_in_a_suggestion_body_too() {
        let findings = vec![finding_of_rule(
            "s/1",
            Some("swallowed-error"),
            "src/a.ts",
            2,
            "ev",
            "This does not assign `process.exitCode` anywhere in this file.",
            None,
        )];
        let kit = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        let mods = vec![gated_mod_kind("s/1", kit, Some("unified-diff"), Some(true))];
        let backstop = BTreeMap::from([(
            "s/1".to_string(),
            crate::absence_backstop::AbsenceBackstopNote {
                token: "process.exitCode".to_string(),
                file: "src/a.ts".to_string(),
                line: Some(9),
            },
        )]);
        let review = render_github_review(&findings, &mods, DIFF, &DeliverScope::default(), None, &test_titles(), &backstop)
            .review
            .unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let body = &review.comments[0].body;
        assert!(body.contains("```suggestion"), "still a real suggestion block: {body}");
        assert!(
            body.contains("A mechanical check found `process.exitCode` elsewhere in this file, at `src/a.ts`:9"),
            "the caveat renders in the suggestion comment's own claim line: {body}"
        );
    }

    #[test]
    fn a_contradicted_absence_note_renders_its_caveat_in_the_fallback_bullet_too() {
        let findings = vec![finding_of_rule(
            "s/1",
            Some("swallowed-error"),
            "src/a.ts",
            2,
            "ev",
            "This does not assign `process.exitCode` anywhere in this file.",
            None,
        )];
        let mods = vec![gated_mod("s/1", "not a unified diff", Some(true))];
        let backstop = BTreeMap::from([(
            "s/1".to_string(),
            crate::absence_backstop::AbsenceBackstopNote {
                token: "process.exitCode".to_string(),
                file: "src/a.ts".to_string(),
                line: Some(9),
            },
        )]);
        let review = render_github_review(&findings, &mods, DIFF, &DeliverScope::default(), None, &test_titles(), &backstop)
            .review
            .unwrap();
        assert!(
            review.body.contains("A mechanical check found `process.exitCode` elsewhere in this file, at `src/a.ts`:9"),
            "the caveat renders in the fallback bullet too: {}",
            review.body
        );
    }

    #[test]
    fn a_finding_with_no_backstop_entry_renders_with_no_caveat() {
        let findings = vec![finding_of_rule(
            "s/1",
            Some("swallowed-error"),
            "src/a.ts",
            2,
            "ev",
            "This does not call `bar()` anywhere in this file.",
            None,
        )];
        let with_empty_map =
            render_github_review(&findings, &[], DIFF, &DeliverScope::default(), None, &test_titles(), &BTreeMap::new())
                .review
                .unwrap();
        let without_param_at_all = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        assert_eq!(with_empty_map, without_param_at_all.review.unwrap());
        let body = &with_empty_map.comments[0].body;
        assert!(body.contains("does not call \u{02cb}bar()\u{02cb}"), "{body}");
        assert!(!body.contains("mechanical check"), "no caveat without a backstop entry: {body}");
    }

    #[test]
    fn every_sentence_darkmux_writes_speaks_the_authors_language() {
        for sentence in AUTHORED_PROSE {
            let lower = sentence.to_lowercase();
            for word in INTERNAL_VOCABULARY {
                assert!(!lower.contains(word), "darkmux's own sentence speaks {word:?}: {sentence}");
            }
        }
    }

    #[test]
    fn the_shipped_rule_titles_speak_the_authors_language_too() {
        let titles = titles_of(crate::rules::load_all(None).0);
        assert!(titles.len() >= 9, "every shipped rule should be titled: {titles:?}");
        for (id, title) in &titles {
            let lower = title.to_lowercase();
            for word in INTERNAL_VOCABULARY {
                assert!(!lower.contains(word), "rule {id}'s title speaks darkmux's own procedure word {word:?}: {title}");
            }
        }
        let (findings, mods, scope) = every_form_fixture();
        let review =
            render_github_review(&findings, &mods, DIFF, &scope, Some("Advisory, not a merge gate."), &titles, &BTreeMap::new())
                .review
            .unwrap();
        assert_no_internal_vocabulary(&review);
    }

    /// The fixture every delivery shape is read off, shared by the golden and the vocabulary test so they never drift. Regenerate
    /// the golden: `DARKMUX_DELIVER_GOLDEN_UPDATE=1 cargo test -p darkmux-crew --lib golden_rendered_payload_covers_every_delivery_form`.
    fn every_form_fixture() -> (Vec<FindingRecord>, Vec<GatedMod>, DeliverScope) {
        const CLAMP_KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x = clamp(1);\n";
        const UNION_KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -1,1 +1,1 @@\n-function f() {\n+function f(): Status {\n";
        let findings = vec![
            finding_of_rule("sess-a/1", Some("swallowed-error"), "src/a.ts", 2, "const x = 1;", "reimplements clamp()", None),
            finding_of_rule("sess-a/2", Some("unnamed-predicate"), "src/other.ts", 5, "irrelevant", "unrelated change", None),
            finding_of_rule(
                "sess-a/3",
                Some("unnamed-predicate"),
                "src/a.ts",
                2,
                "the cited line",
                "might duplicate an existing helper",
                None,
            ),
            finding_of_rule("sess-a/4", Some("union-vs-enum"), "src/a.ts", 2, "ev", "a gate-failed claim", Some("search")),
            finding_of_rule(
                "sess-a/5",
                Some("shared-symbol-callers"),
                "src/mw.ts",
                10,
                "14 endpoints use this middleware",
                "shared auth changed",
                Some("search"),
            ),
            finding_of_rule(
                "sess-a/6",
                Some("existing-solution"),
                "src/x.ts",
                1,
                "Status enum, Kind enum",
                "did you check whether the repo already has this",
                Some("question"),
            ),
            finding_of_rule(
                "sess-a/7",
                Some("swallowed-error"),
                "src/a.ts",
                2,
                "ev",
                "a mod exists but nothing ever gated it",
                None,
            ),
            finding_of_rule(
                "sess-a/8",
                Some("union-vs-enum"),
                "src/a.ts",
                1,
                "function f() {",
                "this union duplicates the Status enum",
                Some("search"),
            ),
        ];
        let mods = vec![
            gated_mod_kind("sess-a/1", CLAMP_KIT, Some("unified-diff"), Some(true)),
            gated_mod("sess-a/2", "the patch text", Some(true)),
            gated_mod_with_key("mod-4-gatefailed", "sess-a/4", "kit text nobody sees", Some(false)),
            gated_mod_with_key("mod-7-nevergated", "sess-a/7", "never-gated kit text nobody sees either", None),
            gated_mod_kind("sess-a/8", UNION_KIT, Some("unified-diff"), Some(true)),
        ];
        let scope = DeliverScope {
            rules_run: vec!["unnamed-predicate".into(), "existing-solution".into()],
            rules_total: 3,
            hunks_covered: 3,
            hunks_total: 4,
            refused: 2,
            not_attempted: vec!["architectural review".into()],
            errored: Vec::new(),
            unreadable: Vec::new(),
            not_reviewed: Vec::new(),
        };
        (findings, mods, scope)
    }

    #[test]
    fn entries_are_headed_by_the_rules_title_and_tagged_with_its_id() {
        let findings = vec![
            finding_of_rule(
                "s/1",
                Some("existing-solution"),
                "src/a.ts",
                1,
                "Status enum",
                "did you check whether the repo already has this",
                Some("question"),
            ),
            finding_of_rule("s/2", Some("unnamed-predicate"), "src/a.ts", 2, "ev", "the condition has no name", None),
        ];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 2, "{review:?}");
        assert!(review.comments.iter().any(|c| c.body.contains("`existing-solution`")), "{review:?}");
        assert!(review.comments.iter().any(|c| c.body.contains("`unnamed-predicate`")), "{review:?}");
        for gone in ["Worth enumerating", "**Questions:**", "Proposed changes outside the diff", "Worth a double check"] {
            assert!(!review.body.contains(gone), "{gone:?} must not organize the review any more:\n{}", review.body);
        }
    }

    #[test]
    fn a_gate_passed_change_renders_whatever_shape_its_rule_is_confirmed_by() {
        const KIT: &str =
            "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -2,1 +2,1 @@\n-  const x = 1;\n+  const x: Status = 1;\n";
        let findings = vec![finding_of_rule(
            "s/1",
            Some("union-vs-enum"),
            "src/a.ts",
            2,
            "const x = 1;",
            "this union duplicates the Status enum",
            Some("search"),
        )];
        let mods = vec![gated_mod_kind("s/1", KIT, Some("unified-diff"), Some(true))];
        let out = render(&findings, &mods, DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "the passed change must ride out as a suggestion: {review:?}");
        assert!(review.comments[0].body.contains("const x: Status = 1;"), "{}", review.comments[0].body);
        assert!(review.comments[0].body.contains("this union duplicates the Status enum"), "{}", review.comments[0].body);
        assert!(!review.body.contains("union-vs-enum"), "{}", review.body);
        assert!(!review.body.contains("Worth a double check"), "a passed change is never demoted to a lead:\n{}", review.body);
    }

    #[test]
    fn an_unresolvable_rule_heads_its_group_by_id_and_the_scope_line_says_so() {
        let findings =
            vec![finding_of_rule("s/1", Some("a-rule-nobody-shipped"), "src/a.ts", 2, "ev", "a claim", None)];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        assert!(review.comments[0].body.contains("`a-rule-nobody-shipped`"), "the id names it: {:?}", review.comments[0]);
        assert!(
            review.body.contains("Titles unavailable for these rules: a-rule-nobody-shipped."),
            "the scope line names it:\n{}",
            review.body
        );
    }

    /// Procedure words in their UNAMBIGUOUS compound forms: a bare `unit` or `kit` would fail honest prose.
    const INTERNAL_VOCABULARY: [&str; 7] =
        ["search-confirmed", "mod-form", "question-form", "confirm form", "crawl unit", "the kit", "dispatch session"];

    fn assert_no_internal_vocabulary(review: &GithubReviewPayload) {
        let mut spoken = review.body.clone();
        for c in &review.comments {
            spoken.push('\n');
            spoken.push_str(&c.body);
        }
        let spoken = spoken.to_lowercase();
        for word in INTERNAL_VOCABULARY {
            assert!(!spoken.contains(word), "the review speaks darkmux's own procedure word {word:?}:\n{spoken}");
        }
    }

    #[test]
    fn the_rendered_review_carries_no_internal_procedure_vocabulary() {
        let (findings, mods, scope) = every_form_fixture();
        let review = render(&findings, &mods, DIFF, &scope, Some("Advisory, not a merge gate.")).review.unwrap();
        assert_no_internal_vocabulary(&review);
        assert!(
            review.comments.iter().any(|c| c.body.contains("`union-vs-enum`")),
            "the rule id IS author-facing — it names what was violated: {review:?}"
        );
        assert!(review.body.contains("rules reviewed"), "the scope line's own author-meaningful counts stay");
        assert!(review.body.contains("hunks covered"));
    }

    #[test]
    fn golden_rendered_payload_covers_every_delivery_form() {
        let (findings, mods, scope) = every_form_fixture();

        let outcome = render(&findings, &mods, DIFF, &scope, Some("Advisory, not a merge gate."));
        let actual = serde_json::to_string_pretty(&outcome).unwrap();

        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden/deliver-github-review/every-delivery-form.json");
        if std::env::var("DARKMUX_DELIVER_GOLDEN_UPDATE").is_ok() {
            std::fs::create_dir_all(golden_path.parent().unwrap()).unwrap();
            std::fs::write(&golden_path, format!("{actual}\n")).unwrap();
            return;
        }
        let expected = std::fs::read_to_string(&golden_path).unwrap_or_else(|_| {
            panic!("read {} — run with DARKMUX_DELIVER_GOLDEN_UPDATE=1 to generate it", golden_path.display())
        });
        assert_eq!(
            actual.trim_end(),
            expected.trim_end(),
            "the rendered payload drifted from the committed golden at {}.\n\
             If this drift is an intended behavior change, regenerate with:\n\
             DARKMUX_DELIVER_GOLDEN_UPDATE=1 cargo test -p darkmux-crew --lib \
             step_kinds::deliver_github_review::tests::golden_rendered_payload_covers_every_delivery_form\n\
             then review the diff before committing.",
            golden_path.display()
        );

        // Sanity: every delivery form fired, or a broken fixture could pass this golden vacuously.
        assert_eq!(outcome.mode, "review");
        let review = outcome.review.unwrap();
        assert_eq!(review.comments.len(), 5, "2 suggestions + 3 plain comments: {review:?}");
        assert!(review.comments.iter().all(|c| c.side.as_deref() == Some("RIGHT")));
        assert!(review.comments.iter().any(|c| c.body.contains("function f(): Status {")), "{review:?}");
        assert!(review.comments.iter().any(|c| c.body.contains("const x = clamp(1);")), "{review:?}");
        for (claim, rule) in [
            ("might duplicate an existing helper", "unnamed-predicate"),
            ("a gate-failed claim", "union-vs-enum"),
            ("a mod exists but nothing ever gated it", "swallowed-error"),
        ] {
            assert!(
                review.comments.iter().any(|c| c.body.contains(claim) && c.body.contains(&format!("`{rule}`"))),
                "{claim:?} tagged with `{rule}` must be an inline comment: {review:?}"
            );
            assert!(!review.body.contains(claim), "{claim:?} must never repeat in the body: {}", review.body);
        }
        for (claim, rule_heading) in [
            ("shared auth changed", "**A shared function or type's signature or behavior changed** `shared-symbol-callers`"),
            ("did you check whether the repo already has this", "**A new routine looks re-implemented rather than reused** `existing-solution`"),
        ] {
            assert!(!review.comments.iter().any(|c| c.body.contains(claim)), "{claim:?} is off-diff, never a comment: {review:?}");
            assert!(!review.body.contains(claim), "{claim:?} must never repeat in the body: {}", review.body);
            assert!(review.body.contains(rule_heading), "{rule_heading:?} still heads its own group: {}", review.body);
        }
        assert_eq!(
            review.body.matches("1 finding could not be anchored to a line.").count(),
            2,
            "one count bullet per off-diff rule: {}",
            review.body
        );
        assert!(review.body.contains("the patch text"), "mod-outside-diff fallback still renders in the body");
        assert!(!review.body.contains("kit text nobody sees"), "a gate-failed mod's kit never renders");
        assert!(!review.body.contains("never-gated kit text"), "a never-gated mod's kit never renders");
        assert!(!review.body.contains("Candidates") && review.comments.iter().all(|c| !c.body.contains("Candidates")), "{review:?}");
        assert!(
            !review.body.contains("Status enum, Kind enum")
                && review.comments.iter().all(|c| !c.body.contains("Status enum, Kind enum")),
            "`evidence` is not read any more: {review:?}"
        );
        assert!(!review.body.contains("14 endpoints"), "`evidence` is not read any more: {}", review.body);
        assert!(!review.body.contains("Worth a double check"), "{}", review.body);
        assert!(review.body.contains("2 refused"));
        assert!(review.body.contains("Not attempted: architectural review."));
    }

    #[serial_test::serial]
    #[test]
    fn emit_dash_step_output_names_stdout_not_a_path() {
        let step = Step {
            id: "deliver-step".into(),
            task_id: "deliver-task".into(),
            kind: DELIVER_GITHUB_REVIEW_KIND.into(),
            gate: None,
            status: crate::types::NodeStatus::Planned,
            config: json!({
                "findings": [finding("sess-a/1", "src/a.ts", 2, "ev", "claim", None)],
                "mods": [],
                "diff": DIFF,
                "scope": {},
                "emit": "-",
            }),
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        };
        let task = Task {
            repo_root: None,
            branch: None,
            run_on: crate::types::default_run_on(),
            id: "deliver-task".into(),
            phase_id: "p".into(),
            description: String::new(),
            display_name: None,
            step_ids: vec!["deliver-step".into()],
            depends_on: Vec::new(),
            reads: Vec::new(),
            role_id: None,
            profile_name: None,
            workdir: None,
            image: None,
        };
        let outcome = DeliverGithubReviewStepKind.run(&step, &task, &BTreeMap::new(), &crate::step_kinds::StepRunCtx::for_test()).unwrap();
        let step_output: serde_json::Value = serde_json::from_str(&outcome.output).unwrap();
        assert_eq!(step_output["emit"], json!("-"), "the step's own output names stdout, not a path");
    }


    #[test]
    fn a_model_supplied_angle_bracket_cannot_open_an_html_tag() {
        let findings = vec![finding(
            "s/1",
            "src/a.ts",
            2,
            "<a href=\"https://evil.example/track\">click</a>",
            "<img src=x onerror=1>",
            None,
        )];
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let review = out.review.unwrap();
        assert_eq!(review.comments.len(), 1, "{review:?}");
        let comment_body = &review.comments[0].body;
        assert!(
            !comment_body.contains('<'),
            "a raw `<` reached the posted comment — an <img src> would load from every reader:\n{comment_body}"
        );
        assert!(comment_body.contains("&lt;img src=x onerror=1>"), "{comment_body}");
        assert!(!review.body.contains('<'), "{}", review.body);
        assert!(
            !review.body.contains("evil.example") && !comment_body.contains("evil.example"),
            "`evidence` is never read any more, so it must not leak: body={} comment={comment_body}",
            review.body
        );
    }

    #[test]
    fn a_forged_heading_in_a_scope_entry_folds_onto_the_scope_line() {
        let scope = DeliverScope {
            errored: vec!["unit `x` (Error)\n### forged heading\nand a second line".to_string()],
            not_attempted: vec!["architectural review\n### also forged".to_string()],
            ..Default::default()
        };
        let out = render(&[], &[], DIFF, &scope, None);
        assert_eq!(out.mode, "degraded");
        let body = out.review.unwrap().body;
        assert_eq!(
            body.lines().filter(|l| l.trim_start().starts_with('#')).count(),
            1,
            "only darkmux's own `### darkmux review` may sit at column 0:\n{body}"
        );
        assert_eq!(body.lines().count(), 3, "heading, blank, one scope line:\n{body}");
        assert!(body.contains("### forged heading and a second line"), "{body}");
        assert!(body.contains("### also forged"), "{body}");
    }

    #[test]
    fn an_empty_code_span_names_itself_instead_of_rendering_two_backticks() {
        assert_eq!(code_span(""), "`(empty)`");
        assert_eq!(code_span("   "), "`(empty)`", "an all-whitespace span is invisible, so it names itself too");
        let findings = vec![finding("/1", "", 0, "ev", "claim", None)];
        // `finding()` splits the key on `/`, so this is the empty-key
        // shape reaching `display()` through the real path.
        let out = render(&findings, &[], DIFF, &DeliverScope::default(), None);
        let body = out.review.unwrap().body;
        assert!(!body.contains("``"), "no bare double-backtick artifact in a posted body:\n{body}");
    }

    #[test]
    fn a_run_of_line_breaks_folds_to_exactly_one_space() {
        assert_eq!(inline_text("a\r\nb"), "a b");
        assert_eq!(inline_text("a\n\nb"), "a b");
        assert_eq!(inline_text("a\r\n\r\n\r\nb"), "a b");
        assert_eq!(inline_text("a\n\r\n\rb"), "a b");
    }

    #[test]
    fn fence_for_probe_table() {
        let cases: &[(&str, &str, &str)] = &[
            ("", "```", "an empty payload still gets the three-backtick minimum"),
            ("plain text", "```", "no backticks at all"),
            ("a ` b `` c", "```", "longest run is 2, so 3 still clears it"),
            ("```", "````", "a three-backtick fence inside the payload"),
            ("````", "`````", "a four-backtick fence inside the payload"),
            ("```````", "````````", "a seven-backtick fence inside the payload"),
            (
                "   ```\nnested\n   ```",
                "````",
                "an INDENTED closing fence is still a valid closer in CommonMark \
                 (up to three spaces), so indentation must not exempt a run from the scan",
            ),
            (
                "~~~\nnested\n~~~",
                "```",
                "a tilde fence cannot close a backtick fence, so it must NOT lengthen ours",
            ),
            ("`", "```", "a lone backtick is under the minimum"),
            ("``ends here``", "```", "runs of 2 at both ends"),
        ];
        for (payload, expected, why) in cases {
            assert_eq!(&fence_for(payload).as_str(), expected, "fence_for({payload:?}): {why}");
        }
    }

    #[test]
    fn inline_text_probe_table() {
        let cases: &[(&str, &str, &str)] = &[
            ("a\nb", "a b", "LF"),
            ("a\rb", "a b", "lone CR"),
            ("a\r\nb", "a b", "CRLF is ONE break"),
            (
                "a\u{2028}b",
                "a\u{2028}b",
                "U+2028 LINE SEPARATOR is NOT a line ending to cmark-gfm \
                 (CommonMark 'Line endings' names only LF, CR and CRLF), so it \
                 cannot reach column 0 and is left alone",
            ),
            ("a\u{2029}b", "a\u{2029}b", "U+2029 PARAGRAPH SEPARATOR, same reasoning"),
            ("# not a heading", "# not a heading", "left alone: every call site interpolates mid-line"),
            ("- not a list item", "- not a list item", "same"),
            ("> not a block quote", "> not a block quote", "same"),
            ("1. not an ordered item", "1. not an ordered item", "same"),
            ("--- not a thematic break", "--- not a thematic break", "same"),
            ("`code`", "\u{02cb}code\u{02cb}", "prose has no delimiter to lengthen, so a backtick becomes its look-alike"),
            ("<img src=x onerror=1>", "&lt;img src=x onerror=1>", "E1-1: `<` can open raw HTML on GitHub"),
            (
                "&lt;img src=x&gt;",
                "&lt;img src=x&gt;",
                "`&` is NOT escaped: CommonMark decodes an entity reference to a literal \
                 CHARACTER in the text stream, never to markup — `&lt;` renders as a visible \
                 `<`, and re-escaping the output of a decode is not a thing GitHub does",
            ),
            ("  padded  ", "padded", "the result is trimmed"),
            ("\n\nleading and trailing breaks\n\n", "leading and trailing breaks", "folded then trimmed"),
        ];
        for (input, expected, why) in cases {
            assert_eq!(&inline_text(input).as_str(), expected, "inline_text({input:?}): {why}");
        }
    }

    #[test]
    fn code_span_probe_table() {
        let cases: &[(&str, &str, &str)] = &[
            ("plain", "`plain`", "no backticks, no padding"),
            (
                "`x`",
                "`` `x` ``",
                "backticks at BOTH ends: the delimiter grows to 2 and one padding space \
                 goes on each side, which CommonMark strips back off",
            ),
            ("`leading", "`` `leading ``", "a backtick at the start alone still needs both pads"),
            ("trailing`", "`` trailing` ``", "and at the end"),
            ("``", "``` `` ```", "content that is ONLY backticks: delimiter 3, padded"),
            ("a`b", "``a`b``", "an interior backtick needs no padding"),
            ("a``b", "```a``b```", "interior run of 2"),
            ("a\nb", "`a b`", "an embedded newline is flattened"),
            (
                "a\r\nb",
                "`a  b`",
                "a CRLF becomes TWO spaces here on purpose: unlike prose, a span's content is \
                 evidence, and one output character per input character keeps the mangling \
                 of a pathological path visible rather than tidied away",
            ),
            ("<img src=x>", "`<img src=x>`", "a `<` inside a code span is inert, and altering it would corrupt the evidence"),
            ("", "`(empty)`", "E1-3: never a bare backtick pair"),
        ];
        for (input, expected, why) in cases {
            assert_eq!(&code_span(input).as_str(), expected, "code_span({input:?}): {why}");
        }
    }

    #[test]
    fn the_committed_golden_contains_nothing_the_containment_hardening_would_change() {
        let golden_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/deliver-github-review");
        let mut checked = 0usize;
        for entry in std::fs::read_dir(&golden_path).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            assert!(!text.contains('<'), "{} carries a raw `<`, which E1-1 now escapes", path.display());
            assert!(!text.contains("\\r"), "{} carries a CR, which E1-4 now folds", path.display());
            // Scan maximal backtick runs: a substring test cannot tell an empty span from a fence's tail.
            let mut run = 0usize;
            for c in text.chars().chain(std::iter::once('\n')) {
                if c == '`' {
                    run += 1;
                    continue;
                }
                assert_ne!(
                    run,
                    2,
                    "{} carries a two-backtick run — either an empty code span (which E1-3 now \
                     names `(empty)`) or a padded delimiter that needs a deliberate decision",
                    path.display()
                );
                run = 0;
            }
            checked += 1;
        }
        assert!(checked > 0, "no golden files found under {} — this test would pass vacuously", golden_path.display());
    }
    #[test]
    fn every_config_the_gate_accepts_is_one_from_step_reads() {
        let mut embedded = 0;
        for (what, config) in crate::step_config::sweep::gate_accepted(ConfigKind::DeliverGithubReview) {
            let step = Step {
                id: "deliver-step".into(),
                task_id: "deliver-task".into(),
                kind: DELIVER_GITHUB_REVIEW_KIND.into(),
                gate: None,
                status: crate::types::NodeStatus::Planned,
                config: config.clone(),
                started_ts: None,
                completed_ts: None,
                output: None,
                stop_reason: None,
            };
            match DeliverConfig::from_step(&step, &BTreeMap::new()) {
                Ok(_) => embedded += 1,
                Err(e) => {
                    assert!(config.get("findings").is_none_or(|f| f.is_null()), "{what}: {e}");
                    assert!(e.to_string().contains("requires config.findings"), "{what}: {e}");
                }
            }
        }
        assert!(embedded > 0, "no swept config carried embedded records");
    }
}
