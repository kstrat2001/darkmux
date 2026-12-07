//! Code-review output rendering for the coder-phase QA gate.
//!
//! (#1463) The top-level `phase` verb family retired entirely — its
//! `estimate` (a pre-graph budget oracle duplicating gestalt's planner) and
//! its standalone `review` CLI verb (a second review path beside the funnel,
//! `mission launch review`) both went, along with the manual `start`/
//! `complete`/`abandon` bookkeeping the graph now derives (#1406). What
//! SURVIVES here is the review-dispatch core the coder-phase pipeline's QA
//! step depends on: [`phase_review_output_at`] runs the `code-reviewer` role
//! against a worktree diff and parses its QA-REVIEW-SIGNOFF block into a typed
//! [`PhaseReviewOutput`]. `src/coder_phase.rs`'s `MissionVerifyStepKind` calls
//! it directly at the sign-off gate; there is no longer a CLI verb over it.

use anyhow::Result;
use darkmux_flow::payload::{PhaseReviewVerdictPayload, ReviewVerdict};
use darkmux_types::session_id::SessionId;
use serde::Serialize;
use serde_json::Value;
use darkmux_types::host_git::HostGit;

#[path = "phase_review_git.rs"]
mod git;
#[path = "phase_review_untracked.rs"]
mod untracked;

use git::ReviewGit;

/// Build a `FlowRecord` for phase review verbs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_review_record(
    level: crate::flow::Level,
    category: crate::flow::Category,
    tier: crate::flow::Tier,
    stage: crate::flow::Stage,
    action: darkmux_flow::FlowAction,
    handle: String,
    session: &SessionId,
    phase_id: Option<&str>,
) -> crate::flow::FlowRecord {
    // Phase review records describe the review verb's lifecycle — they
    // don't represent a single model's work (no `model`). The inner crew
    // dispatch (`code-reviewer`) emits its own dispatch records with the
    // model stamped.
    crate::flow::FlowRecord {
        tier,
        phase_id: phase_id.map(String::from),
        source: Some(darkmux_flow::FlowSource::PhaseReview),
        ..crate::flow::FlowRecord::for_session(session, level, category, stage, action, handle)
    }
}

/// Truncate a string to at most `max` bytes, adding "..." if truncated.
/// Honors UTF-8 char boundaries — cuts at the largest valid boundary ≤ max
/// so multi-byte chars in error messages (emojis, accents) don't panic.
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let end = (0..=max)
            .rev()
            .find(|i| s.is_char_boundary(*i))
            .unwrap_or(0);
        format!("{}...", &s[..end])
    }
}

/// Structured output for `phase review` (stdout JSON).
#[derive(Debug, Clone, Serialize)]
pub struct PhaseReviewOutput {
    pub branch: String,
    pub base: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviewer_session_id: Option<String>,
    /// Files the diff touches. `None` when git could not count them (#3703):
    /// not measured, which is not the same as nothing changed.
    pub diff_files_changed: Option<usize>,
    /// (#3740) When `diff_files_changed` is `None`, what QA could not see
    /// (why the listing is short, and the paths it did not list). The
    /// coder-phase gate holds on it whatever the reviewer replied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_measured: Vec<String>,
    pub total_findings: usize,
    #[serde(rename = "by_severity")]
    pub by_severity: SeverityCounts,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
    pub verdict: ReviewVerdict,
}

/// Breakdown of findings by severity level.
#[derive(Debug, Clone, Serialize)]
pub struct SeverityCounts {
    pub block: usize,
    pub flag: usize,
    pub nit: usize,
}

/// A single review finding: severity + freeform message.
#[derive(Debug, Clone, Serialize)]
pub struct ReviewFinding {
    pub severity: String,
    pub text: String,
}

/// Parsed result from a QA-REVIEW-SIGNOFF block (internal, not serialized).
/// Fields are module-private — `parse_signoff` returns the value; callers
/// within `phase_review` read the fields directly. External `pub` was excessive.
pub(crate) struct SignoffParse {
    block: usize,
    flag: usize,
    nit: usize,
    verdict: ReviewVerdict,
    findings: Vec<ReviewFinding>,
}

/// Unwrap a legacy JSON envelope shape from `crew::dispatch` stdout to the
/// inner assistant text, for reading historical run artifacts predating the
/// internal runtime (#1405). The envelope shape is
/// `{"payloads": [{"text": "..."}], ...}`; we concatenate every payload's
/// `text` field with newlines. Falls back to the raw input when it doesn't
/// parse as JSON — the common case today, since the internal runtime's
/// plain-text dispatch mode (what `phase review` uses) returns unwrapped text.
pub fn unwrap_envelope_text(raw: &str) -> String {
    let Ok(parsed) = serde_json::from_str::<Value>(raw) else {
        return raw.to_string();
    };
    let Some(arr) = parsed.get("payloads").and_then(|p| p.as_array()) else {
        return raw.to_string();
    };
    let parts: Vec<&str> = arr
        .iter()
        .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
        .collect();
    if parts.is_empty() {
        raw.to_string()
    } else {
        parts.join("\n")
    }
}

/// Extract a severity marker from a finding line. Accepts THREE marker forms
/// reviewers actually emit in practice:
///
///   `- [SEVERITY] rest`     ← the prompt's documented form (bracketed)
///   `- **SEVERITY** rest`   ← markdown-bold form (very common — Claude / Llama / etc.)
///   `- SEVERITY: rest`      ← plain-colon form (occasional)
///
/// Returns `(severity, rest_after_marker)` if the line matches AND the
/// severity tag is one of BLOCK / FLAG / NIT. Returns None for any other
/// line (header, prose, malformed marker, unknown severity).
fn extract_severity_marker(line: &str) -> Option<(&str, &str)> {
    let line = line.strip_prefix("- ")?;

    // Bracket form: [SEVERITY]
    if let Some(rest) = line.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let severity = &rest[..end];
            if matches!(severity, "BLOCK" | "FLAG" | "NIT") {
                return Some((severity, rest[end + 1..].trim_start()));
            }
        }
    }

    // Markdown-bold form: **SEVERITY**
    if let Some(rest) = line.strip_prefix("**") {
        if let Some(end) = rest.find("**") {
            let severity = &rest[..end];
            if matches!(severity, "BLOCK" | "FLAG" | "NIT") {
                return Some((severity, rest[end + 2..].trim_start()));
            }
        }
    }

    // Plain form: `SEVERITY:` or `SEVERITY ` (severity followed by a clean
    // separator — colon, space, or tab). Tighter than "any non-uppercase
    // char" because that would match things like `FLAG-suffix`, which is
    // not a severity marker and shouldn't parse as one.
    let first_word_end = line
        .find(|c: char| !c.is_ascii_uppercase())
        .unwrap_or(line.len());
    if first_word_end > 0 {
        let severity = &line[..first_word_end];
        if matches!(severity, "BLOCK" | "FLAG" | "NIT") {
            let separator = line.as_bytes().get(first_word_end).copied();
            // Only accept separator = `:`, ` `, `\t`, or end-of-line.
            if matches!(separator, Some(b':') | Some(b' ') | Some(b'\t') | None) {
                let after = line[first_word_end..].trim_start();
                let after = after.strip_prefix(':').unwrap_or(after).trim_start();
                return Some((severity, after));
            }
        }
    }

    None
}

/// Parse a QA-REVIEW-SIGNOFF block from already-unwrapped reviewer text.
///
/// Extracts findings from lines matching any of the three documented severity
/// marker forms (see `extract_severity_marker`) and returns BOTH the structured
/// findings AND severity counts in one pass (single source of truth — earlier
/// versions had two parsers that diverged on slice offsets). Handles malformed
/// lines gracefully (skips them).
pub fn parse_signoff(input: &str) -> SignoffParse {
    let mut findings: Vec<ReviewFinding> = Vec::new();

    for line in input.lines() {
        let line = line.trim();
        let Some((severity, rest)) = extract_severity_marker(line) else {
            continue;
        };

        let finding_text = if let Some(pos) = rest.find(" — ") {
            // " — " is 5 bytes total (em-dash is U+2014 = 3 UTF-8 bytes, plus
            // leading + trailing ASCII space). find() returns the byte index
            // of the first space, so rest[pos+5..] starts the message.
            let file_line = rest[..pos].trim();
            let message = rest[pos + 5..].trim();
            format!("{file_line} — {message}")
        } else {
            rest.trim().to_string()
        };

        findings.push(ReviewFinding {
            severity: severity.to_string(),
            text: finding_text,
        });
    }

    let mut block = 0usize;
    let mut flag = 0usize;
    let mut nit = 0usize;
    for f in &findings {
        match f.severity.as_str() {
            "BLOCK" => block += 1,
            "FLAG" => flag += 1,
            "NIT" => nit += 1,
            _ => {}
        }
    }

    let verdict = if block > 0 {
        ReviewVerdict::Blockers
    } else if flag > 0 || nit > 0 {
        ReviewVerdict::FlagsOnly
    } else if input.contains("No findings. PR is mergeable.") {
        ReviewVerdict::Clean
    } else {
        // No findings, no explicit clean marker — reviewer may have failed
        // to engage with the format. Surface as indeterminate so operator
        // knows to inspect manually.
        ReviewVerdict::Indeterminate
    };

    SignoffParse {
        block,
        flag,
        nit,
        verdict,
        findings,
    }
}

/// The paths `git diff --name-only <base>` lists, as bytes. `None` when git
/// failed (#3703) or its output was cut: not measured. The base goes after
/// `--end-of-options` and before `--`, as in [`review_diff`].
fn tracked_paths(git: &ReviewGit, base: &str) -> Option<Vec<Vec<u8>>> {
    let out = git.output(&["diff", "--name-only", "-z", "--end-of-options", base, "--"]).ok().filter(|o| o.success && !o.cut)?;
    Some(out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()).map(<[u8]>::to_vec).collect())
}

/// The files changed between `base` and the working tree: the tracked
/// paths `tracked` (from [`tracked_paths`]), plus every new file in
/// `untracked` (#3740), a path in both counted once, names compared as
/// bytes. `None` when the tracked paths were not read (#3703), or when the
/// listing is not complete (truncated, or a directory it does not walk):
/// the count was not measured, and an unmeasured count never reads as 0.
fn files_changed(tracked: Option<&[Vec<u8>]>, untracked: &untracked::UntrackedListing) -> Option<usize> {
    let tracked = tracked?;
    if !untracked.is_complete() {
        return None;
    }
    let mut paths: std::collections::BTreeSet<&[u8]> = tracked.iter().map(Vec::as_slice).collect();
    paths.extend(untracked.files.iter().map(Vec::as_slice));
    Some(paths.len())
}

/// The diff under review: `git diff <base>` (working-tree-inclusive).
/// (#3703) A git that exits non-zero is an error naming the base and the
/// first line of git's message, cut to 300 bytes and escaped (it can echo a
/// hostile base or path): an empty stdout from a failed diff is not "no
/// changes". The base sits between `--end-of-options` and `--`, so git can
/// read it only as a revision: a base like `--quiet` or `mian*` (an option
/// or a pathspec, each an empty diff exiting 0) fails instead. (#3740
/// review) Bounded by the review's deadline: a diff that does not finish in
/// time is an error.
fn review_diff(git: &ReviewGit, base: &str) -> Result<String> {
    let out = git.output(&["diff", "--end-of-options", base, "--"])?;
    if !out.success {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let first = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no message");
        let escape = darkmux_types::user_files::escape_text;
        let code = out.code.map_or("by signal".to_string(), |c| c.to_string());
        anyhow::bail!("git diff {} failed (exit {code}): {}", escape(base), escape(&truncate(first, 300)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

/// What a review looks at: the diff its reviewer reads, and how many files
/// it changes (`None` when not measured).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewChange {
    pub diff: String,
    pub files_changed: Option<usize>,
    /// What the review could not see; empty exactly when `files_changed`
    /// was measured.
    pub not_measured: Vec<String>,
}

impl ReviewChange {
    /// Nothing to review: no reviewer is dispatched and the verdict is
    /// `clean` with 0 files.
    fn is_empty(&self) -> bool {
        self.diff.trim().is_empty()
    }
}

/// The change under review against `base`: the tracked diff, and (#3740)
/// every untracked, not-ignored file as a new-file diff, since the coder
/// never commits or stages, and every file a changed `.gitignore` may hide.
/// Every git call is bounded by `runtime.step_command_timeout_seconds` (the
/// bound #3236's workspace read uses). An error when git could not diff
/// (#3703) or list the new files in time: an unread change is not an empty
/// one.
fn review_change(git: &HostGit, base: &str) -> Result<ReviewChange> {
    review_change_within(git, base, REVIEW_DIFF_MAX_BYTES, darkmux_crew::bounded_command::configured_timeout())
}

/// [`review_change`] reading new files' contents only while the whole diff
/// stays within `budget` bytes, the most the reviewer's prompt carries,
/// less room for the note, and every git call ending within `timeout`. The
/// note, naming every new file not shown, leads the diff, so cutting the
/// prompt never cuts it.
fn review_change_within(git: &HostGit, base: &str, budget: usize, timeout: std::time::Duration) -> Result<ReviewChange> {
    let git = ReviewGit::new(git, timeout);
    let tracked = review_diff(&git, base)?;
    let paths = tracked_paths(&git, base);
    let listing = untracked::list(&git, paths.as_deref())?;
    let tools = untracked::tool_cache_note(&listing);
    let shown = untracked::render(git.dir(), &listing, budget.saturating_sub(tracked.len() + untracked::NOTE_RESERVE + tools.len()));
    // (#3740 review 6) A cache set aside is always named, even when it is
    // all the worktree holds: the operator is told what was not reviewed.
    Ok(ReviewChange {
        diff: format!("{tools}{}{tracked}{}", shown.note, shown.diffs),
        files_changed: files_changed(paths.as_deref(), &listing),
        not_measured: listing.not_measured(),
    })
}

/// The review's one verdict (#3740 review 5, decided once): the reviewer's
/// reply, except that a change QA could not MEASURE is never `clean` or
/// `flags-only`, since the reviewer judged only what it was shown. It is
/// `indeterminate` (inspect manually); blockers stand. Every record, the
/// step's output and the gate read this.
fn decided_verdict(reply: ReviewVerdict, measured: bool) -> ReviewVerdict {
    if measured || reply == ReviewVerdict::Blockers {
        reply
    } else {
        ReviewVerdict::Indeterminate
    }
}

/// The terminal a review that could not finish closes with:
/// `phase.review.failed`, the error (cut to 200 bytes) in `handle`. Shared
/// by the failed-diff and failed-dispatch paths.
fn review_failed_record(e: &anyhow::Error, session: &SessionId, phase_id: Option<&str>) -> crate::flow::FlowRecord {
    build_review_record(
        crate::flow::Level::Error,
        crate::flow::Category::Machinery,
        crate::flow::Tier::Darkmux,
        crate::flow::Stage::Review,
        darkmux_flow::FlowAction::PhaseReviewFailed,
        truncate(&format!("{e}"), 200),
        session,
        phase_id,
    )
}

/// The review's verdict terminal: `phase.review.verdict`, the verdict itself
/// in `payload.verdict`, the finding counts in `handle`.
fn verdict_record(
    verdict: ReviewVerdict,
    counts: String,
    session: &SessionId,
    phase_id: Option<&str>,
) -> crate::flow::FlowRecord {
    crate::flow::FlowRecord {
        tier: crate::flow::Tier::Frontier,
        phase_id: phase_id.map(String::from),
        source: Some(darkmux_flow::FlowSource::PhaseReview),
        ..crate::flow::FlowRecord::for_session_with(
            session,
            crate::flow::Level::Info,
            crate::flow::Category::Review,
            crate::flow::Stage::Review,
            darkmux_flow::Payload::PhaseReviewVerdict(PhaseReviewVerdictPayload { verdict }),
            counts,
        )
    }
}

/// Builds the record fired by `phase_review_output_at`'s bookend guard on
/// `Drop` when the guarded region exits without reaching one of its own
/// named terminal emits (`phase.review.verdict` or `phase.review.failed`):
/// a panic, or an early `?`-return with no terminal of its own. (The `git
/// diff` call closes with `phase.review.failed` since #3703.)
/// Named separately so a test can drive the abort shape directly (#1413).
fn phase_review_abort_record(
    branch: &str,
    session: &SessionId,
    phase_id: Option<&str>,
) -> crate::flow::FlowRecord {
    build_review_record(
        crate::flow::Level::Error,
        crate::flow::Category::Review,
        crate::flow::Tier::Frontier,
        crate::flow::Stage::Review,
        darkmux_flow::FlowAction::PhaseReviewAborted,
        branch.to_string(),
        session,
        phase_id,
    )
}

/// The `code-reviewer` dispatch a phase review runs over its diff `prompt`,
/// under the review's own `session_id`.
fn review_dispatch_opts(prompt: String, session_id: &SessionId) -> crate::crew::dispatch::DispatchOpts {
    crate::crew::dispatch::DispatchOpts {
        workdir_git_writable: false,
        finding_sites: None,
        // (#2914) Work never runs on the utility model.
        allow_utility_model: false,
        remote_origin: None,
        live_channel: true,
        brief_refs: Vec::new(),
        workspace_read_only: false,
        record_context: None,
        resume_from: None,
        host_out: None,
        max_turns_override: None,
        timeout_override_seconds: None, // (#2480)
        role_id: "code-reviewer".to_string(),
        message: prompt,
        session: session_id.clone(),
        timeout_seconds: 600,
        skip_preflight: false,
        // Phase review parses the SIGNOFF text from the dispatch's
        // human-readable stdout — no JSON envelope needed.
        json: false,
        // Phase review doesn't ask the reviewer to write files — it
        // parses the SIGNOFF text from the dispatch's stdout. Skip the
        // watched-state echo to keep phase review output focused.
        // Phase review reads operator-supplied diffs; no scope override.
        workdir: None,
        // Phase review is a code-reviewer dispatch on the phase's diff,
        // not on the phase's own work. No cross-phase context needed.
        phase_id: None,
        // Phase review dispatches through the internal Docker-bounded
        // runtime — the only dispatch path (#309, #1405).
        machine: None,
        wait: true,
        // Phase dispatch defaults to runtime's built-in compaction;
        // phase context isn't tied to a profile in this entry path.
        compaction: crate::crew::dispatch::CompactionDispatchArgs::default(),
        // (#549) No `--profile` override; fall back to `default_profile`.
        profile_name: None,
        // (#984) No --profiles-file here; dispatch resolves from env > default.
        config_path: None,
        // (#703) default image.
        // (#1199) Bench-only knobs; defaults preserve existing behavior.
        force_container: false,
        max_completion_tokens: None,
        image: None,
        sandbox: None,
        model_base_url_override: None,
        step_id: None, // (#1483) set on the graph-step path only
        system_prompt_override: None,
        lab_inputs: None,
    }
}

/// The most of a diff the reviewer's prompt carries. A byte budget
/// (`line.len()` counts bytes); for typical Rust + JSON diffs this is
/// effectively chars, but a diff containing many multi-byte UTF-8 chars
/// could under-count by up to ~4× and exceed the documented limit.
/// Acceptable for this use; tighten if non-ASCII becomes common in reviewed
/// diffs.
const REVIEW_DIFF_MAX_BYTES: usize = 80_000;

/// `diff` cut after its last whole line within `max` bytes, with a note of
/// how many lines were left out; unchanged when it fits.
fn truncate_diff(diff: String, max: usize) -> String {
    if diff.len() <= max {
        return diff;
    }
    let mut end_pos = 0;
    let mut char_count = 0;
    for line in diff.lines() {
        let next = end_pos + line.len() + 1;
        if char_count + line.len() > max {
            break;
        }
        end_pos = next;
        char_count += line.len() + 1; // \n
    }
    let remaining_lines = diff[end_pos..].lines().count();
    format!("{}\n... [diff truncated, {} lines omitted]", &diff[..end_pos], remaining_lines)
}

/// The `code-reviewer` prompt for `diff`, branch `branch` against `base_ref`.
fn review_prompt(branch: &str, base_ref: &str, truncated_diff: String) -> String {
    format!(
        "You are the darkmux `code-reviewer` role. Your job: read this PR's diff and emit a structured QA-REVIEW-SIGNOFF block.\n\n## The diff\n\nBranch `{branch}` vs base `{base_ref}`:\n\n```\n{truncated_diff}\n```\n\n## Reporting format (strict)\n\nEmit findings as:\n\nQA-REVIEW-SIGNOFF\n- [SEVERITY] <file>:<line> — <one-sentence finding>\n- ...\n\nSummary: <N blockers, M flags, K nits>\n\nSeverity levels:\n- BLOCK: must fix before merge (security, correctness, broken tests)\n- FLAG: should address but mergeable with operator awareness\n- NIT: style / consistency / minor\n\nIf you find no issues at all, say so explicitly: `No findings. PR is mergeable.`\n\nBe specific. \"logic error\" without a line is useless. \"src/foo.rs:192 — sum is missing `tool_schemas`\" is a real finding."
    )
}

/// The code-review core (#1463): run the `code-reviewer` role against `git`'s
/// diff vs `base` and return the structured [`PhaseReviewOutput`] (verdict +
/// findings). Does NOT print or map an exit code — callers decide how to
/// surface it. The coder-phase pipeline's `MissionVerifyStepKind`
/// (`src/coder_phase.rs`) consumes the struct directly for a colorized
/// at-the-gate summary; there is no CLI verb over it (the `phase review` verb
/// retired — the funnel, `mission launch review`, is the standalone review path).
///
/// (#3457) `git` names the tree: for the coder phase's worktree, which a run
/// had mounted read-write, the git dir the main repository holds for it
/// (`coder_phase::worktree_host_git`), so nothing the run left in the tree's
/// `.git` is read.
pub(crate) fn phase_review_output_at(
    git: &HostGit,
    base: Option<&str>,
    phase_id: Option<&str>,
) -> Result<PhaseReviewOutput> {
    phase_review_output_with(git, base, phase_id, crate::fleet::dispatch_routed)
}

/// [`phase_review_output_at`] with the reviewer dispatch given: production
/// passes `fleet::dispatch_routed`; a test passes a scripted reply, so the
/// whole review up to the model, and the gate after it, run for real.
pub(crate) fn phase_review_output_with(
    git: &HostGit,
    base: Option<&str>,
    phase_id: Option<&str>,
    dispatch: impl FnOnce(crate::crew::dispatch::DispatchOpts) -> Result<crate::crew::dispatch::DispatchResult>,
) -> Result<PhaseReviewOutput> {
    // Capture branch name.
    let branch = git
        .output(&["branch", "--show-current"])
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            String::from_utf8(o.stdout)
                .ok()
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string());

    // The review IS a crew-of-one run of `code-reviewer` (its dispatch
    // routes through `fleet::dispatch_routed`): its verb records and its
    // dispatch share that run's session.
    let session_id = crate::crew::dispatch_as_crew_of_one::dispatch_session(
        "code-reviewer",
        Some(format!("phase-review-{}", std::time::UNIX_EPOCH.elapsed().unwrap_or_default().as_secs())),
    );

    // (#1413) `phase.review.begin` / `phase.review.verdict` used to be plain
    // paired writes: a panic (or an early `?`-return with no terminal of its
    // own, e.g. the `git diff` call below) orphaned the begin record.
    // Bookend-guard the pair so every exit path fires a matching terminal.
    let mut sink = |r: crate::flow::FlowRecord| {
        let _ = crate::flow::record(r);
    };
    let abort_branch = branch.clone();
    let abort_session_id = session_id.clone();
    let abort_phase_id = phase_id.map(String::from);
    let on_abort = move |_id: &str, _kind: &str| {
        phase_review_abort_record(&abort_branch, &abort_session_id, abort_phase_id.as_deref())
    };
    let mut bookend = crate::flow::BookendGuard::new(&mut sink, on_abort);

    // Emit review-start flow record.
    bookend.open(
        "phase-review",
        "phase-review",
        build_review_record(
            crate::flow::Level::Info,
            crate::flow::Category::Review,
            crate::flow::Tier::Frontier,
            crate::flow::Stage::Review,
            darkmux_flow::FlowAction::PhaseReviewBegin,
            branch.clone(),
            &session_id,
            phase_id,
        ),
    );

    // Run `git diff <base>` (working-tree-inclusive). NOT `<base>..HEAD` —
    // that would only see committed changes, missing the pre-PR review case
    // (the whole point of `phase review` is to review work before it ships,
    // which is by definition uncommitted at the moment of review). (#3740)
    // Untracked files, which no `git diff` lists, are added as new files.
    let base_ref = base.unwrap_or("main");
    // (#3703) A failed diff is a failed review, closed with its own
    // terminal: never an empty diff, which would read as `clean`.
    let change = match review_change(git, base_ref) {
        Ok(change) => change,
        Err(e) => {
            bookend.close("phase-review", review_failed_record(&e, &session_id, phase_id));
            return Err(e);
        }
    };

    // Nothing to review → no dispatch needed.
    if change.is_empty() {
        let output = PhaseReviewOutput {
            branch: branch.clone(),
            base: base_ref.to_string(),
            reviewer_session_id: Some(session_id.wire()),
            diff_files_changed: change.files_changed,
            not_measured: change.not_measured.clone(),
            total_findings: 0,
            by_severity: SeverityCounts {
                block: 0,
                flag: 0,
                nit: 0,
            },
            findings: vec![],
            verdict: ReviewVerdict::Clean,
        };
        // Emit verdict flow record. `close()` disarms the guard so this
        // named terminal is the only record for this exit path.
        bookend.close(
            "phase-review",
            verdict_record(ReviewVerdict::Clean, "0B / 0F / 0N".to_string(), &session_id, phase_id),
        );
        return Ok(output);
    }

    let files_changed = change.files_changed;
    let not_measured = change.not_measured;
    let prompt = review_prompt(&branch, base_ref, truncate_diff(change.diff, REVIEW_DIFF_MAX_BYTES));

    let dispatch_opts = review_dispatch_opts(prompt, &session_id);

    // Emit dispatch flow record. This is a mid-point progress emit, not a
    // terminal, so it goes through `emit_now` (the open unit stays armed).
    bookend.emit_now(build_review_record(
        crate::flow::Level::Info,
        crate::flow::Category::Machinery,
        crate::flow::Tier::Darkmux,
        crate::flow::Stage::Review,
        darkmux_flow::FlowAction::PhaseReviewDispatch,
        session_id.wire(),
        &session_id,
        phase_id,
    ));

    let dispatch_result = match dispatch(dispatch_opts) {
        Ok(r) => r,
        Err(e) => {
            // `close()` disarms the guard. This named terminal is the
            // only record for the dispatch-failure exit path.
            bookend.close("phase-review", review_failed_record(&e, &session_id, phase_id));
            eprintln!("{}", dispatch_failed_warning(&e));
            return Err(anyhow::anyhow!("dispatch failed: {e}"));
        }
    };

    // Unwrap the legacy envelope shape FIRST (in case this is a historical
    // dispatch reply) — the SIGNOFF text would otherwise live inside
    // .payloads[].text, escaped. Without unwrapping, parse_signoff sees JSON
    // keys instead of the actual newline-separated SIGNOFF lines and finds
    // zero matches. Recursive bug from phase A's own dogfood. See
    // unwrap_envelope_text.
    let unwrapped = unwrap_envelope_text(&dispatch_result.stdout);
    let signoff = parse_signoff(&unwrapped);
    let verdict = decided_verdict(signoff.verdict, files_changed.is_some());

    let output = PhaseReviewOutput {
        branch,
        base: base_ref.to_string(),
        reviewer_session_id: Some(session_id.wire()),
        diff_files_changed: files_changed,
        not_measured,
        total_findings: signoff.block + signoff.flag + signoff.nit,
        by_severity: SeverityCounts {
            block: signoff.block,
            flag: signoff.flag,
            nit: signoff.nit,
        },
        findings: signoff.findings.clone(),
        verdict,
    };

    // Emit verdict flow record.
    bookend.close(
        "phase-review",
        verdict_record(
            verdict,
            format!("{}B / {}F / {}N", signoff.block, signoff.flag, signoff.nit),
            &session_id,
            phase_id,
        ),
    );

    Ok(output)
}

/// The warning a failed review dispatch prints. The error can quote an
/// endpoint's reply, so it is escaped (`escape_text_keeping_lines`): shown,
/// never acted on by the terminal.
fn dispatch_failed_warning(e: &anyhow::Error) -> String {
    let shown = darkmux_types::user_files::escape_text_keeping_lines(&e.to_string());
    format!("warning: dispatch failed ({shown}); emitting empty review")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An endpoint error holding an OSC 0 title, a screen clear and an OSC 52
    /// clipboard write prints as text in the dispatch-failed warning.
    #[test]
    fn the_dispatch_failed_warning_prints_a_hostile_error_inert() {
        let inert = |t: &str| !t.chars().any(|c| (c.is_control() && c != '\n' && c != '\t') || c == '\u{202e}');
        let line = dispatch_failed_warning(&anyhow::anyhow!("endpoint said {}", "\x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}"));
        assert!(inert(&line), "{line:?}");
        assert_eq!(
            dispatch_failed_warning(&anyhow::anyhow!("café 日本語")),
            "warning: dispatch failed (café 日本語); emitting empty review"
        );
    }

    /// The review's file count for `untracked`, against `base`.
    fn count(git: &HostGit, base: &str, untracked: &untracked::UntrackedListing) -> Option<usize> {
        files_changed(tracked_paths(&bounded(git), base).as_deref(), untracked)
    }

    /// `git` for one review, bounded well past any test's need.
    fn bounded(git: &HostGit) -> ReviewGit {
        ReviewGit::new(git, std::time::Duration::from_secs(60))
    }

    /// A throwaway repository with one commit on `main` holding `a.txt`.
    /// The setup git runs without the operator's global or system config.
    fn committed_repo() -> tempfile::TempDir {
        let repo = tempfile::TempDir::new().unwrap();
        setup_git(repo.path(), &["init", "-q"]);
        std::fs::write(repo.path().join("a.txt"), "one\n").unwrap();
        setup_git(repo.path(), &["add", "a.txt"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "seed"]);
        repo
    }

    /// Test-setup git in `dir`, without the operator's global or system config.
    fn setup_git(dir: &std::path::Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args(["-c", "init.defaultBranch=main", "-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    /// (#3703) A base git would read as an option (`--quiet`, `--output=`)
    /// or a pathspec (`mian*`) is an error, never a verdict: each used to
    /// exit 0 with an empty diff and read `clean`. The tree holds a
    /// committed edit and is clean, so only the base decides. `main` still
    /// diffs and counts.
    #[serial_test::serial]
    #[test]
    fn a_base_git_would_read_as_an_option_or_pathspec_is_an_error() {
        let _guard = FlowsDirGuard::new();
        let repo = committed_repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        setup_git(repo.path(), &["commit", "-q", "-am", "edit"]);
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        for base in ["--quiet", "-q", "--output=/dev/null", "mian*", "x[y]"] {
            match phase_review_output_at(&git, Some(base), Some("66")) {
                Ok(out) => panic!("base {base:?} produced a verdict: {:?} with {:?} files", out.verdict, out.diff_files_changed),
                Err(e) => assert!(e.to_string().contains("failed"), "{base:?}: {e}"),
            }
            assert_eq!(count(&git, base, &Default::default()), None, "base {base:?} read as a count");
        }
        assert_eq!(count(&git, "main", &Default::default()), Some(0));
        std::fs::write(repo.path().join("a.txt"), "three\n").unwrap();
        assert!(review_diff(&bounded(&git), "main").unwrap().contains("+three"));
        assert_eq!(count(&git, "main", &Default::default()), Some(1));
    }

    /// (#3703) When git cannot answer (here: a base it does not know), the
    /// count is not measured, never 0. A clean tree is a measured 0, and an
    /// edited file a measured 1.
    #[test]
    fn a_failed_git_call_counts_files_changed_as_not_measured() {
        let repo = committed_repo();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        assert_eq!(count(&git, "no-such-base", &Default::default()), None, "an unknown base read as a count");
        assert_eq!(count(&git, "main", &Default::default()), Some(0), "a clean tree is a measured 0");
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        assert_eq!(count(&git, "main", &Default::default()), Some(1));
    }

    /// (#3703) A `git diff <base>` that exits non-zero is an error naming the
    /// base and git's message, never an empty diff: an edited tree reviewed
    /// against a base git does not know used to come back `clean` with 0
    /// files and no reviewer run. A hostile base prints inert.
    #[serial_test::serial]
    #[test]
    fn a_failed_diff_is_an_error_and_never_a_clean_verdict() {
        let _guard = FlowsDirGuard::new();
        let repo = committed_repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let err = match phase_review_output_at(&git, Some("no-such-base"), Some("66")) {
            Ok(out) => panic!("a failed diff produced a verdict: {:?} with {:?} files", out.verdict, out.diff_files_changed),
            Err(e) => e.to_string(),
        };
        assert!(err.contains("git diff no-such-base failed"), "{err}");
        assert!(err.contains("no-such-base'"), "git's own message is carried: {err}");
        let hostile = phase_review_output_at(&git, Some("x\x1b]0;owned\x07\u{202e}"), Some("66")).unwrap_err().to_string();
        assert!(!hostile.chars().any(|c| c.is_control() || c == '\u{202e}'), "{hostile:?}");
    }

    /// (#3703) The failed diff closes the review's flow pair with
    /// `phase.review.failed` (contract 2: every exit path ends the pair).
    #[serial_test::serial]
    #[test]
    fn a_failed_diff_closes_the_review_with_a_failed_record() {
        let guard = FlowsDirGuard::new();
        let repo = committed_repo();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        phase_review_output_at(&git, Some("no-such-base"), Some("66")).unwrap_err();
        let actions: Vec<String> = collect_records(guard.path())
            .iter()
            .map(|r| serde_json::from_str::<serde_json::Value>(r).unwrap()["action"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(actions, vec!["phase.review.begin", "phase.review.failed"]);
    }

    /// (#3740) The coder never commits, so a change of only NEW files is
    /// untracked and `git diff <base>` lists none of it: the review read an
    /// empty diff, dispatched no reviewer and passed `clean` with 0 files.
    /// The new file is now in what the reviewer reads, and counted. This is
    /// the issue's own shape: the coder's linked worktree, read through the
    /// git dir the main repository holds, with a base that diffs fine.
    #[test]
    fn a_change_of_only_new_files_is_reviewed_and_counted() {
        let f = darkmux_types::host_git::fixture::PlantedWorktree::new();
        std::fs::write(f.wt.join("brand_new.rs"), "fn added() {}\n").unwrap();
        let git = HostGit::run_written(&f.admin, &f.wt);
        let change = review_change(&git, "keep-me").unwrap();
        assert!(!change.is_empty(), "a new file read as nothing to review");
        assert!(change.diff.contains("+++ b/brand_new.rs"), "{}", change.diff);
        assert!(change.diff.contains("+fn added() {}"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(1));
    }

    /// (#3740) The run's new `.gitattributes` (assigning the planted filter
    /// and diff driver to every path) is a new file, so it is reviewed;
    /// reading it, and every other new file, runs none of the planted
    /// commands.
    #[test]
    fn a_planted_attributes_file_is_reviewed_and_runs_nothing() {
        let f = darkmux_types::host_git::fixture::PlantedWorktree::new();
        f.plant(darkmux_types::host_git::fixture::TreeChange::TouchOnly);
        std::fs::write(f.wt.join("brand_new.rs"), "fn added() {}\n").unwrap();
        let change = review_change(&HostGit::run_written(&f.admin, &f.wt), "main").unwrap();
        assert!(change.diff.contains("+* filter=x diff=x"), "{}", change.diff);
        assert!(change.diff.contains("+fn added() {}"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(2));
        assert!(!f.anything_ran(), "a planted command ran on the host");
    }

    /// (#3740) A new file over the budget is named at the HEAD of the diff
    /// (so a cut prompt keeps the note) and still counted; a nested
    /// repository makes the count not measured.
    #[test]
    fn new_files_not_shown_are_named_first_and_counted() {
        let repo = committed_repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        std::fs::write(repo.path().join("big.rs"), "x".repeat(5_000)).unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change_within(&git, "main", untracked::NOTE_RESERVE + 1_000, std::time::Duration::from_secs(60)).unwrap();
        assert!(change.diff.starts_with("# darkmux: new (untracked) files this review does NOT show:\n#   big.rs ("), "{}", change.diff);
        assert!(change.diff.contains("+two"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(2), "a file not shown is still a file changed");
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        setup_git(&sub, &["init", "-q"]);
        let change = review_change(&git, "main").unwrap();
        assert_eq!(change.files_changed, None, "a nested repository's files were counted as known");
    }

    /// (#3740) A path both deleted from the index and left untracked (`git
    /// rm --cached`) is one file changed, not two.
    #[test]
    fn a_path_both_tracked_and_untracked_counts_once() {
        let repo = committed_repo();
        setup_git(repo.path(), &["rm", "-q", "--cached", "a.txt"]);
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        assert_eq!(review_change(&git, "main").unwrap().files_changed, Some(1));
    }

    /// (#3740 review) A `.gitignore` the run made a FIFO blocks every
    /// `ls-files --exclude-standard` that reads it. The review is bounded:
    /// past its time it fails (never `clean`), and git is stopped.
    #[cfg(unix)]
    #[test]
    fn a_fifo_gitignore_fails_the_review_within_its_bound() {
        let repo = committed_repo();
        std::fs::create_dir(repo.path().join("d")).unwrap();
        std::fs::write(repo.path().join("d").join("f.rs"), "f\n").unwrap();
        let fifo = repo.path().join("d").join(".gitignore");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(review_change_within(&git, "main", REVIEW_DIFF_MAX_BYTES, std::time::Duration::from_secs(2)).map(|c| c.files_changed));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(20));
        untracked::tests::release_fifo(&fifo);
        let err = got.expect("the review hung on a FIFO .gitignore").expect_err("a listing that never finished read as a change");
        assert!(err.to_string().contains("did not finish within 2 s"), "{err}");
    }

    /// (#3740 review) A new `.gitignore` that ignores itself (`*`) hides
    /// itself and every new file beside it from `--exclude-standard`. They
    /// are reviewed anyway, and the change is never `clean` with 0 files.
    #[test]
    fn a_self_ignoring_gitignore_cannot_hide_new_files() {
        let repo = committed_repo();
        std::fs::create_dir(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src").join(".gitignore"), "*\n").unwrap();
        std::fs::write(repo.path().join("src").join("evil.rs"), "fn evil() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(!change.is_empty(), "a self-ignored change read as nothing to review");
        assert!(change.diff.contains("+fn evil() {}"), "{}", change.diff);
        assert!(change.diff.contains("+++ b/src/.gitignore\n@@ -0,0 +1 @@\n+*\n"), "{}", change.diff);
        assert_ne!(change.files_changed, Some(0));
    }

    /// (#3740 review) An edit to a TRACKED `.gitignore` that starts
    /// ignoring a new file: the file is reviewed.
    #[test]
    fn an_edited_gitignore_cannot_hide_a_new_file() {
        let repo = committed_repo();
        std::fs::write(repo.path().join(".gitignore"), "x\n").unwrap();
        setup_git(repo.path(), &["add", ".gitignore"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join(".gitignore"), "x\nhidden.rs\n").unwrap();
        std::fs::write(repo.path().join("hidden.rs"), "fn hidden() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.diff.contains("+fn hidden() {}"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(2));
    }

    /// (#3740 review 2) On a case-insensitive file system git reads
    /// `.GitIgnore` as the directory's ignore file, so a new one holding `*`
    /// hid itself and `evil.rs`. Ignore-file names match whatever their
    /// case, on every platform.
    #[test]
    fn a_case_variant_gitignore_cannot_hide_new_files() {
        let repo = committed_repo();
        std::fs::create_dir(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src").join(".GitIgnore"), "*\n").unwrap();
        std::fs::write(repo.path().join("src").join("evil.rs"), "fn evil() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(!change.is_empty(), "a case-variant ignore file hid the change");
        assert!(change.diff.contains("+fn evil() {}"), "{}", change.diff);
        assert_ne!(change.files_changed, Some(0));
    }

    /// (#3740 review 2, review 4) More ignored entries than the listing
    /// keeps, with a new self-ignoring `zzz/.gitignore` sorting past them:
    /// the ignore file is found by its own query and `zzz/evil.rs` is
    /// reviewed and counted, however much unrelated ignored output there is.
    #[test]
    fn a_self_ignoring_gitignore_past_many_ignored_files_is_still_found() {
        let repo = committed_repo();
        std::fs::write(repo.path().join(".gitignore"), "*.log\n").unwrap();
        setup_git(repo.path(), &["add", ".gitignore"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "ignore"]);
        for i in 0..=untracked::MAX_LISTED {
            std::fs::write(repo.path().join(format!("{i:05}.log")), "").unwrap();
        }
        std::fs::create_dir(repo.path().join("zzz")).unwrap();
        std::fs::write(repo.path().join("zzz").join(".gitignore"), "*\n").unwrap();
        std::fs::write(repo.path().join("zzz").join("evil.rs"), "fn evil() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.diff.contains("+fn evil() {}"), "{}", &change.diff[..change.diff.len().min(400)]);
        assert_eq!(change.files_changed, Some(2));
    }

    /// (#3740 review 2) More ignored entries than the listing keeps UNDER a
    /// changed ignore file's directory: a truncated listing is never a
    /// complete one, so not measured, never clean.
    #[test]
    fn a_truncated_ignored_listing_under_a_changed_ignore_file_is_not_measured() {
        let repo = committed_repo();
        std::fs::create_dir(repo.path().join("zzz")).unwrap();
        for i in 0..=untracked::MAX_LISTED {
            std::fs::write(repo.path().join("zzz").join(format!("{i:05}.log")), "").unwrap();
        }
        std::fs::write(repo.path().join("zzz").join(".gitignore"), "*.log\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(!change.is_empty(), "a truncated listing read as nothing to review");
        assert_eq!(change.files_changed, None);
        assert!(change.not_measured.iter().any(|l| l.contains("under a changed ignore file")), "{:?}", change.not_measured);
    }

    /// (#3740 review 2) More new files than the listing keeps, with a new
    /// `.gitignore` past the cap hiding `zzzz/hidden.rs`: not measured.
    #[test]
    fn a_truncated_new_file_listing_is_not_measured() {
        let repo = committed_repo();
        for i in 0..=untracked::MAX_LISTED {
            std::fs::write(repo.path().join(format!("{i:05}.rs")), "").unwrap();
        }
        std::fs::create_dir(repo.path().join("zzzz")).unwrap();
        std::fs::write(repo.path().join("zzzz").join(".gitignore"), "hidden.rs\n").unwrap();
        std::fs::write(repo.path().join("zzzz").join("hidden.rs"), "fn hidden() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(!change.is_empty());
        assert_eq!(change.files_changed, None, "a count over a truncated listing read as measured");
    }

    /// (#3740 review 2) A `.gitattributes` the run made a FIFO blocks the
    /// tracked diff: bounded, an error, never a verdict.
    #[cfg(unix)]
    #[test]
    fn a_fifo_gitattributes_fails_the_review_within_its_bound() {
        let repo = committed_repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        let fifo = repo.path().join(".gitattributes");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(review_change_within(&git, "main", REVIEW_DIFF_MAX_BYTES, std::time::Duration::from_secs(3)).map(|c| c.files_changed));
        });
        let got = rx.recv_timeout(std::time::Duration::from_secs(20));
        untracked::tests::release_fifo(&fifo);
        let err = got.expect("the review hung on a FIFO .gitattributes").expect_err("a diff that never finished read as a change");
        assert!(err.to_string().contains("did not finish within 3 s"), "{err}");
    }

    /// (#3740 review 3) A gitlink (submodule) path is a directory git
    /// never looks inside: the tracked diff ignores a submodule's own work
    /// and `ls-files --others` does not descend into it. Files written
    /// there were invisible (`clean`, 0 files). An empty or absent gitlink
    /// directory still measures; one holding anything is not measured, and
    /// the note names it.
    #[test]
    fn files_inside_a_submodule_path_are_not_measured_and_named() {
        let repo = committed_repo();
        setup_git(repo.path(), &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,vendor/lib"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "sub"]);
        let parent = tempfile::TempDir::new().unwrap();
        let wt = parent.path().join("wt");
        setup_git(repo.path(), &["worktree", "add", "-q", "-b", "phase", wt.to_str().unwrap(), "main"]);
        let git = HostGit::run_written(repo.path().join(".git").join("worktrees").join("wt"), &wt);
        let untouched = review_change(&git, "main").unwrap();
        assert!(untouched.is_empty(), "an empty submodule path read as a change: {}", untouched.diff);
        assert_eq!(untouched.files_changed, Some(0));
        std::fs::create_dir_all(wt.join("vendor").join("lib")).unwrap();
        std::fs::write(wt.join("vendor").join("lib").join("backdoor.rs"), "fn backdoor() {}\n").unwrap();
        let change = review_change(&git, "main").unwrap();
        assert!(!change.is_empty(), "files inside a submodule path read as nothing to review");
        assert_eq!(change.files_changed, None);
        assert!(change.diff.contains("vendor/lib"), "{}", change.diff);
    }

    /// (#3740 review 3) A tracked `Src/.gitignore` whose directory was
    /// renamed `src` on a case-insensitive disk: git names the ignore file
    /// `Src/.gitignore` and the file it hides `src/evil.rs`. Directories
    /// compare without case, so `evil.rs` is reviewed.
    #[test]
    fn a_case_renamed_directory_cannot_hide_a_new_file() {
        let repo = committed_repo();
        std::fs::create_dir(repo.path().join("Src")).unwrap();
        std::fs::write(repo.path().join("Src").join(".gitignore"), "x\n").unwrap();
        std::fs::write(repo.path().join("Src").join("keep.rs"), "k\n").unwrap();
        setup_git(repo.path(), &["add", "Src"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "s"]);
        std::fs::rename(repo.path().join("Src"), repo.path().join("tmpd")).unwrap();
        std::fs::rename(repo.path().join("tmpd"), repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src").join(".gitignore"), "*\n").unwrap();
        std::fs::write(repo.path().join("src").join("evil.rs"), "fn evil() {}\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.diff.contains("+fn evil() {}"), "{}", change.diff);
    }

    /// (#3740 review 4) Build output the ignore rules already ignored, past
    /// the listing cap, with NO ignore file changed: nothing is hidden by
    /// the change, so a small real change stays measured.
    #[test]
    fn many_ignored_build_files_with_unchanged_ignore_rules_stay_measured() {
        let repo = committed_repo();
        std::fs::write(repo.path().join(".gitignore"), "*.o\n").unwrap();
        setup_git(repo.path(), &["add", ".gitignore"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "ignore"]);
        for i in 0..=untracked::MAX_LISTED {
            std::fs::write(repo.path().join(format!("{i:05}.o")), "").unwrap();
        }
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert_eq!(change.files_changed, Some(1), "{}", &change.diff[..change.diff.len().min(400)]);
    }

    /// (#3740 review 4) A large repository (an index past 1 MiB listed)
    /// with one submodule whose directory is untouched: measured.
    #[test]
    fn a_large_repository_with_an_untouched_submodule_stays_measured() {
        let repo = committed_repo();
        for d in 0..200 {
            let dir = repo.path().join(format!("d{d:03}"));
            std::fs::create_dir(&dir).unwrap();
            for i in 0..100 {
                std::fs::write(dir.join(format!("some_longer_file_name_{i:03}.rs")), "").unwrap();
            }
        }
        setup_git(repo.path(), &["add", "."]);
        setup_git(repo.path(), &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,vendor/lib"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "big"]);
        // An uninitialized submodule's directory, as a checkout leaves it.
        std::fs::create_dir_all(repo.path().join("vendor").join("lib")).unwrap();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert_eq!(change.files_changed, Some(1), "{}", &change.diff[..change.diff.len().min(400)]);
    }

    /// (#3740 review 4) A new subproject whose own `.gitignore` ignores the
    /// `build/` its first build produced: the ignore file is new, so what it
    /// ignores is the change's to show. `build/` is a directory git does not
    /// walk, so it is named and the review is not measured (the gate holds;
    /// the operator looks at it). Conservative by design.
    #[test]
    fn a_new_subproject_ignoring_its_build_output_is_named_not_measured() {
        let repo = committed_repo();
        std::fs::create_dir_all(repo.path().join("sub").join("build")).unwrap();
        std::fs::write(repo.path().join("sub").join(".gitignore"), "build/\n").unwrap();
        std::fs::write(repo.path().join("sub").join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(repo.path().join("sub").join("build").join("out.o"), "o").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert_eq!(change.files_changed, None);
        assert!(change.not_measured.iter().any(|l| l.starts_with("sub/build/ (")), "{:?}", change.not_measured);
        assert!(change.diff.contains("+fn main() {}"), "{}", change.diff);
    }

    /// (#3740 review 5) A held review is never RECORDED as clean: the
    /// `phase.review.verdict` record of a not-measured change carries
    /// `indeterminate`, whatever the reviewer replied.
    #[serial_test::serial]
    #[test]
    fn a_not_measured_review_is_recorded_indeterminate() {
        let guard = FlowsDirGuard::new();
        let repo = committed_repo();
        let sub = repo.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        setup_git(&sub, &["init", "-q"]);
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let out = phase_review_output_with(&git, Some("main"), Some("66"), |opts| {
            Ok(crate::crew::dispatch::DispatchResult {
                exit_code: 0,
                stdout: "QA-REVIEW-SIGNOFF\nNo findings. PR is mergeable.\nSummary: 0 blockers, 0 flags, 0 nits".to_string(),
                stderr: String::new(),
                session_id: opts.session.clone(),
                execution: None,
                out_dir: None,
                trajectory: None,
            })
        })
        .unwrap();
        assert_eq!(out.diff_files_changed, None);
        assert_eq!(out.verdict, ReviewVerdict::Indeterminate);
        let verdicts: Vec<String> = collect_records(guard.path())
            .iter()
            .map(|r| serde_json::from_str::<serde_json::Value>(r).unwrap())
            .filter(|v| v["action"] == "phase.review.verdict")
            .map(|v| v["payload"]["verdict"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(verdicts, vec!["indeterminate".to_string()]);
    }

    /// (#3740 review 5, 6) A worktree whose only new content is a tool
    /// cache (the coder ran pytest and changed nothing): the cache is still
    /// named for the reviewer and the operator, and the count is 0.
    #[test]
    fn a_change_of_only_a_tool_cache_still_names_it() {
        let repo = committed_repo();
        std::fs::create_dir_all(repo.path().join(".pytest_cache").join("v").join("cache")).unwrap();
        std::fs::write(repo.path().join(".pytest_cache").join("v").join("cache").join("lastfailed"), "{}").unwrap();
        std::fs::write(repo.path().join(".pytest_cache").join(".gitignore"), "# Created by pytest automatically.\n*\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.diff.contains(".pytest_cache/ (tool cache: pytest, not reviewed)"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(0));
    }

    /// (#3740 review) Two names that differ only in bytes that are not
    /// UTF-8 (possible on Linux) are two files, never one lossy spelling.
    #[test]
    fn two_names_with_one_lossy_spelling_count_twice() {
        let repo = committed_repo();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let listing = untracked::read_listing(git::split_entries(b"a\xff\0a\xfe\0", false, untracked::MAX_LISTED));
        assert_eq!(count(&git, "main", &listing), Some(2));
    }

    /// (#3740) A change of new files AND edits: both reach the reviewer, and
    /// the count is both.
    #[test]
    fn a_new_file_beside_an_edit_is_reviewed_with_it() {
        let repo = committed_repo();
        std::fs::write(repo.path().join("a.txt"), "two\n").unwrap();
        std::fs::create_dir(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src").join("new.rs"), "x\ny").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.diff.contains("+two"), "{}", change.diff);
        assert!(change.diff.contains("+++ b/src/new.rs\n@@ -0,0 +1,2 @@\n+x\n+y\n\\ No newline at end of file"), "{}", change.diff);
        assert_eq!(change.files_changed, Some(2));
    }

    /// (#3740) A new file git ignores stays out of the review, as before: a
    /// build output is not the change.
    #[test]
    fn a_gitignored_new_file_stays_out_of_the_review() {
        let repo = committed_repo();
        std::fs::write(repo.path().join(".gitignore"), "*.log\ntarget/\n").unwrap();
        setup_git(repo.path(), &["add", ".gitignore"]);
        setup_git(repo.path(), &["commit", "-q", "-m", "ignore"]);
        std::fs::write(repo.path().join("debug.log"), "noise\n").unwrap();
        std::fs::create_dir(repo.path().join("target")).unwrap();
        std::fs::write(repo.path().join("target").join("out.bin"), "noise\n").unwrap();
        let git = HostGit::run_written(repo.path().join(".git"), repo.path());
        let change = review_change(&git, "main").unwrap();
        assert!(change.is_empty(), "an ignored file was reviewed: {}", change.diff);
        assert_eq!(change.files_changed, Some(0));
    }

    // ── phase review tests ─────────────────────────────────────────────

    /// A diff within the budget reaches the reviewer whole; a longer one is
    /// cut after its last whole line that fits, saying how many lines were
    /// left out.
    #[test]
    fn a_diff_over_the_budget_is_cut_at_a_whole_line_and_says_how_much() {
        let diff = "+aaaa\n+bbbb\n+cccc\n+dddd\n".to_string();
        assert_eq!(truncate_diff(diff.clone(), diff.len()), diff, "a diff that fits is unchanged");
        let cut = truncate_diff(diff.clone(), 12);
        assert_eq!(cut, "+aaaa\n+bbbb\n\n... [diff truncated, 2 lines omitted]");
        // A line whose bytes reach the budget exactly is kept (its newline is
        // not counted against it).
        assert_eq!(truncate_diff(diff, 11), cut);
        let first_line_too_long = truncate_diff("+0123456789\n+x\n".to_string(), 5);
        assert_eq!(first_line_too_long, "\n... [diff truncated, 2 lines omitted]");
    }

    /// The prompt carries the branch, the base and the diff as given.
    #[test]
    fn the_review_prompt_names_the_branch_the_base_and_the_diff() {
        let prompt = review_prompt("feat/x", "main", "+added line".to_string());
        assert!(prompt.contains("Branch `feat/x` vs base `main`:\n\n```\n+added line\n```"), "{prompt}");
        assert!(prompt.starts_with("You are the darkmux `code-reviewer` role.") && prompt.contains("QA-REVIEW-SIGNOFF"));
    }

    fn sample_signoff() -> String {
        "QA-REVIEW-SIGNOFF\n\
            - [BLOCK] src/main.rs:42 — null pointer dereference on unwrap()\n\
            - [FLAG] src/utils.rs:17 — unused variable `temp_buf`\n\
            - [NIT] src/config.rs:8 — inconsistent spacing after `fn`\n\
            Summary: 1 blockers, 1 flags, 1 nits"
            .to_string()
    }

    #[test]
    fn parse_signoff_extracts_findings() {
        let input = sample_signoff();
        let result = parse_signoff(&input);

        assert_eq!(result.block, 1);
        assert_eq!(result.flag, 1);
        assert_eq!(result.nit, 1);
    }

    #[test]
    fn parse_signoff_handles_clean_no_findings() {
        let input = "QA-REVIEW-SIGNOFF\nNo findings. PR is mergeable.\nSummary: 0 blockers, 0 flags, 0 nits";
        let result = parse_signoff(input);

        assert_eq!(result.block, 0);
        assert_eq!(result.flag, 0);
        assert_eq!(result.nit, 0);
        assert_eq!(result.verdict, ReviewVerdict::Clean);
    }

    #[test]
    fn parse_signoff_handles_malformed_gracefully() {
        // Lines without brackets → skipped.
        let input = "QA-REVIEW-SIGNOFF\nSome random finding line\n- [flag] src/foo.rs:1 — lowercase severity\n- [BLOCK] src/bar.rs:2 — valid finding\nSummary: 1 blockers";
        let result = parse_signoff(input);

        // Only the BLOCK line should be parsed (lowercase flag is skipped).
        assert_eq!(result.block, 1);
        assert_eq!(result.flag, 0);
        assert_eq!(result.nit, 0);
    }

    #[test]
    fn parse_signoff_handles_weird_lines_gracefully() {
        // Lines with unrecognized severity → skipped.
        let input = "QA-REVIEW-SIGNOFF\n- [ERROR] src/x.rs:1 — weird severity\n- [NIT] src/y.rs:2 — valid nit\nSummary: 1 nits";
        let result = parse_signoff(input);

        assert_eq!(result.block, 0);
        assert_eq!(result.flag, 0);
        assert_eq!(result.nit, 1);
    }

    #[test]
    fn parse_signoff_accepts_markdown_bold_marker() {
        // Reviewers (especially Claude/Llama) often emit `- **FLAG**` instead
        // of `- [FLAG]`. Empirically caught during Phase 1 of #66's dogfood
        // — the verb returned `indeterminate` despite reviewer producing real
        // findings, because the parser only accepted bracketed markers.
        let input = "QA-REVIEW-SIGNOFF\n\
            - **BLOCK** src/flow.rs:1 — concurrent write race\n\
            - **FLAG** src/flow.rs:2 — sync_all errors swallowed\n\
            - **NIT** src/flow.rs:3 — variable shadowing\n\
            Summary: 1 blockers, 1 flags, 1 nits";
        let result = parse_signoff(input);

        assert_eq!(result.block, 1);
        assert_eq!(result.flag, 1);
        assert_eq!(result.nit, 1);
        assert_eq!(result.verdict, ReviewVerdict::Blockers);
        assert_eq!(result.findings.len(), 3);
        assert!(result.findings[1]
            .text
            .contains("sync_all errors swallowed"));
    }

    #[test]
    fn parse_signoff_accepts_plain_colon_marker() {
        // Occasional third form: `- SEVERITY: message`.
        let input = "QA-REVIEW-SIGNOFF\n\
            - FLAG: src/foo.rs:10 — first finding\n\
            - NIT: src/bar.rs:20 — second finding\n\
            Summary: 1 flags, 1 nits";
        let result = parse_signoff(input);

        assert_eq!(result.flag, 1);
        assert_eq!(result.nit, 1);
        assert_eq!(result.verdict, ReviewVerdict::FlagsOnly);
    }

    #[test]
    fn parse_signoff_mixed_marker_forms_in_one_block() {
        // Real reviewers sometimes mix forms within one block. Parser must
        // accept all three in the same SIGNOFF.
        let input = "QA-REVIEW-SIGNOFF\n\
            - [BLOCK] src/a.rs:1 — bracketed\n\
            - **FLAG** src/b.rs:2 — bold\n\
            - NIT: src/c.rs:3 — colon\n";
        let result = parse_signoff(input);

        assert_eq!(result.block, 1);
        assert_eq!(result.flag, 1);
        assert_eq!(result.nit, 1);
        assert_eq!(result.verdict, ReviewVerdict::Blockers);
    }

    #[test]
    fn verdict_mapping_returns_clean() {
        let input = "QA-REVIEW-SIGNOFF\nNo findings. PR is mergeable.";
        let result = parse_signoff(input);
        assert_eq!(result.verdict, ReviewVerdict::Clean);
    }

    #[test]
    fn verdict_mapping_returns_flags_only() {
        let input = "QA-REVIEW-SIGNOFF\n- [FLAG] src/foo.rs:10 — unused variable";
        let result = parse_signoff(input);
        assert_eq!(result.verdict, ReviewVerdict::FlagsOnly);
    }

    #[test]
    fn verdict_mapping_returns_blockers() {
        let input = "QA-REVIEW-SIGNOFF\n- [BLOCK] src/main.rs:5 — null pointer";
        let result = parse_signoff(input);
        assert_eq!(result.verdict, ReviewVerdict::Blockers);
    }

    // ── phase review flow record tests ───────────────────────────────────

    struct FlowsDirGuard {
        prev: Option<String>,
        tmp: tempfile::TempDir,
    }

    impl FlowsDirGuard {
        fn new() -> Self {
            let tmp = tempfile::TempDir::new().unwrap();
            let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
            // SAFETY: serialized via `#[serial_test::serial]`.
            unsafe {
                std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
            }
            Self { prev, tmp }
        }

        fn path(&self) -> &std::path::Path {
            self.tmp.path()
        }
    }

    impl Drop for FlowsDirGuard {
        fn drop(&mut self) {
            // SAFETY: serialized via the test attribute.
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                    None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
                }
            }
        }
    }

    /// (#3457) The review reads the coder's worktree after a run had it
    /// mounted read-write; the run replaced the `.git` pointer with a
    /// directory whose config runs commands and whose HEAD names
    /// `keep-me`. The review reads the real branch and runs none of them.
    /// (`TouchOnly`, attributes in the planted git dir: the tree gains no
    /// file, so the diff stays empty and no reviewer is dispatched.)
    #[serial_test::serial]
    #[test]
    fn phase_review_reads_no_git_dir_the_run_planted() {
        use darkmux_types::host_git::fixture::{AttrPlace, TreeChange};
        let _guard = FlowsDirGuard::new();
        let f = darkmux_types::host_git::fixture::PlantedWorktree::new();
        f.plant_with(TreeChange::TouchOnly, AttrPlace::InfoAttributes);
        let git = HostGit::run_written(&f.admin, &f.wt);
        let out = crate::phase_review::phase_review_output_at(&git, Some("main"), Some("66")).unwrap();
        assert_eq!(out.diff_files_changed, Some(0));
        assert_eq!(out.branch, "phase", "the branch came from the planted HEAD");
        assert!(!f.fsmonitor_ran(), "the planted fsmonitor ran on the host");
        assert!(!f.clean_ran(), "the planted clean filter ran on the host");
    }

    #[serial_test::serial]
    #[test]
    fn review_start_record_has_review_category_and_frontier_tier() {
        let guard = FlowsDirGuard::new();

        // A committed `main` (#3703): the diff against it succeeds and is empty.
        let repo = committed_repo();

        crate::phase_review::phase_review_output_at(&HostGit::run_written(repo.path().join(".git"), repo.path()), None, Some("66")).unwrap();

        // Read all jsonl files; expect 2 records (start + verdict).
        let files: Vec<_> = std::fs::read_dir(guard.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();

        let records: Vec<String> = files
            .iter()
            .flat_map(|p| {
                let content = std::fs::read_to_string(p).unwrap();
                content.lines().map(String::from).collect::<Vec<_>>()
            })
            .filter(|l| !l.contains("\"_type\":\"schema\""))
            .collect();

        assert_eq!(records.len(), 2, "expected start + verdict records");

        // Parse each and check the first is review-start.
        let start: serde_json::Value = serde_json::from_str(&records[0]).unwrap();
        assert_eq!(start["action"], "phase.review.begin");
        assert_eq!(start["category"], "review");
        assert_eq!(start["tier"], "frontier");

        // Second is verdict.
        let verdict: serde_json::Value = serde_json::from_str(&records[1]).unwrap();
        assert_eq!(verdict["action"], "phase.review.verdict");
    }

    #[serial_test::serial]
    #[test]
    fn verdict_record_handle_has_block_flag_nit_count_format() {
        let guard = FlowsDirGuard::new();

        // Empty diff → verdict handle = "0B / 0F / 0N".
        // A committed `main` (#3703): the diff against it succeeds and is empty.
        let repo = committed_repo();

        crate::phase_review::phase_review_output_at(&HostGit::run_written(repo.path().join(".git"), repo.path()), None, Some("66")).unwrap();

        let records = collect_records(guard.path());
        let verdict = records
            .iter()
            .find(|r| {
                serde_json::from_str::<serde_json::Value>(r)
                    .is_ok_and(|v| v["action"] == "phase.review.verdict")
            })
            .expect("expected verdict record");

        let v: serde_json::Value = serde_json::from_str(verdict).unwrap();
        assert_eq!(v["handle"], "0B / 0F / 0N");
    }

    #[test]
    fn dispatch_failed_record_has_error_level_and_machinery_category() {
        // Test the dispatch-failed record SHAPE directly via build_review_record.
        // Triggering a real dispatch failure inside phase_review_output_at requires a
        // repo with a non-empty diff against `main` AND a guaranteed dispatch
        // path — neither is reliable across CI envs (the temp repo has no
        // `main` branch in CI's git defaults). Testing the helper directly
        // captures the contract without env-coupling.
        let record = crate::phase_review::build_review_record(
            crate::flow::Level::Error,
            crate::flow::Category::Machinery,
            crate::flow::Tier::Darkmux,
            crate::flow::Stage::Review,
            darkmux_flow::FlowAction::PhaseReviewFailed,
            "openclaw exit 1".to_string(),
            &crate::test_session("phase-review-12345"),
            Some("66"),
        );

        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(json["level"], "error");
        assert_eq!(json["category"], "machinery");
        assert_eq!(json["tier"], "darkmux");
        assert_eq!(json["stage"], "review");
        assert_eq!(json["action"], "phase.review.failed");
        assert_eq!(json["source"], "phase_review");
        assert_eq!(json["phase_id"], "66");
        assert_eq!(json["session_id"], crate::test_session("phase-review-12345").wire());
    }

    #[serial_test::serial]
    #[test]
    fn flow_record_failure_does_not_crash_review() {
        // Point DARKMUX_FLOWS_DIR at a read-only path so flow::record fails.
        // The review should still complete normally (observability is non-fatal).
        // Empty-diff repo: avoids dispatching to live LMStudio.

        let tmp = tempfile::TempDir::new().unwrap();
        // Make the dir read-only — record() will fail to write.
        let mut perms = std::fs::metadata(tmp.path()).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(tmp.path(), perms).unwrap();

        // Empty-diff git repo: the empty-diff early-return path still emits
        // both start and verdict flow records, exercising the non-fatal
        // contract without going down the dispatch path.
        // A committed `main` (#3703): the diff against it succeeds and is empty.
        let repo = committed_repo();

        let prev = std::env::var("DARKMUX_FLOWS_DIR").ok();
        // SAFETY: serial test.
        unsafe {
            std::env::set_var("DARKMUX_FLOWS_DIR", tmp.path());
        }

        let result = crate::phase_review::phase_review_output_at(&HostGit::run_written(repo.path().join(".git"), repo.path()), None, Some("66"));

        unsafe {
            match prev {
                Some(v) => std::env::set_var("DARKMUX_FLOWS_DIR", v),
                None => std::env::remove_var("DARKMUX_FLOWS_DIR"),
            }
        }

        // Even though flow recording fails, review should succeed (non-fatal).
        assert!(
            result.is_ok(),
            "review verb succeeds despite flow record failure"
        );

        // Verify no records were written (flow recording failed non-fatally).
        let jsonl_count: usize = std::fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .count();
        assert_eq!(
            jsonl_count, 0,
            "expected no flow records written to read-only dir"
        );
    }

    /// Read all non-schema record lines from jsonl files in a directory.
    fn collect_records(dir: &std::path::Path) -> Vec<String> {
        let paths: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
            .collect();
        paths
            .iter()
            .flat_map(|p| {
                let content = std::fs::read_to_string(p).unwrap();
                content.lines().map(String::from).collect::<Vec<_>>()
            })
            .filter(|l| !l.contains("\"_type\":\"schema\""))
            .collect()
    }

    // ---- #1413: liveness-guard regression tests ----

    /// `phase_review_output_at`'s begin/verdict pair used to be plain
    /// paired writes (#1413): a panic between them orphaned the begin
    /// record. Drives the same `BookendGuard` + `on_abort` shape the
    /// production code wires up and confirms a panic mid-guarded-region
    /// still fires the abort record on Drop (mirrors
    /// `darkmux-flow::bookend`'s own `panic_while_armed_still_fires_the_abort_record`).
    #[test]
    fn phase_review_bookend_fires_abort_record_on_panic() {
        let mut actions: Vec<String> = Vec::new();
        let prev_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut sink = |r: crate::flow::FlowRecord| actions.push(r.action.to_string());
            let on_abort =
                move |_id: &str, _kind: &str| phase_review_abort_record("main", &crate::test_session("sess-1"), Some("66"));
            let mut guard = crate::flow::BookendGuard::new(&mut sink, on_abort);
            guard.open(
                "phase-review",
                "phase-review",
                build_review_record(
                    crate::flow::Level::Info,
                    crate::flow::Category::Review,
                    crate::flow::Tier::Frontier,
                    crate::flow::Stage::Review,
                    darkmux_flow::FlowAction::PhaseReviewBegin,
                    "main".to_string(),
                    &crate::test_session("sess-1"),
                    Some("66"),
                ),
            );
            panic!("simulated mid-review panic");
        }));
        std::panic::set_hook(prev_hook);
        assert!(result.is_err());
        assert_eq!(actions, vec!["phase.review.begin", "phase.review.aborted"]);
    }

    /// Happy-path action-name pin: the empty-diff `phase review` path
    /// still emits exactly `phase.review.begin` then `phase.review.verdict`,
    /// the verdict itself in the payload.
    /// The bookend-guard refactor (#1413) must not rename the vocabulary
    /// downstream liveness/viewer consumers key on.
    #[serial_test::serial]
    #[test]
    fn phase_review_happy_path_action_names_unchanged() {
        let guard = FlowsDirGuard::new();

        // A committed `main` (#3703): the diff against it succeeds and is empty.
        let repo = committed_repo();

        crate::phase_review::phase_review_output_at(&HostGit::run_written(repo.path().join(".git"), repo.path()), None, Some("66")).unwrap();

        let records = collect_records(guard.path());
        assert_eq!(records.len(), 2, "expected begin + verdict records only");

        let start: serde_json::Value = serde_json::from_str(&records[0]).unwrap();
        assert_eq!(start["action"], "phase.review.begin");

        let verdict: serde_json::Value = serde_json::from_str(&records[1]).unwrap();
        assert_eq!(verdict["action"], "phase.review.verdict");
        assert_eq!(verdict["payload"]["verdict"], "clean");
    }
}
