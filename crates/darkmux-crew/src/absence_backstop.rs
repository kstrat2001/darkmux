//! (#1748) A zero-token text-search lint, not a parser: is a finding's claimed-absent token in the whole file? A
//! contradiction only annotates the finding and abstention leaves it untouched; the known misses are in #2625.

use crate::findings::FindingRecord;
use crate::step_kinds::rule_id_of;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// (#2724) Inclusive: a three-character token is searched; shorter ones match too much prose to mean anything.
pub const MIN_TOKEN_LEN: usize = 3;

/// Lowercase, matched against a lowercased claim; a flat idiom list, not a grammar (#2625).
const ABSENCE_PHRASES: &[&str] = &[
    "does not call",
    "does not invoke",
    "does not use",
    "does not handle",
    "does not assign",
    "does not set",
    "does not check",
    "doesn't call",
    "doesn't invoke",
    "doesn't handle",
    "doesn't assign",
    "never calls",
    "never invokes",
    "never assigns",
    "never sets",
    "never checks",
    "never handles",
    "is never called",
    "is never invoked",
    "is never assigned",
    "is never set",
    "not handled",
    "not called",
    "not invoked",
    "not assigned",
    "not present",
    "not implemented",
    "not defined",
    "not found",
    "isn't handled",
    "isn't called",
    "isn't invoked",
    "no call to",
    "no calls to",
    "no handling",
    "there is no",
    "there's no",
    "there is not",
    "missing a call to",
    "missing",
    "lacks",
    "is absent",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbsenceCheckOutcome {
    /// An abstention, not agreement: no absence phrasing, or no identifier-shaped token near it.
    Inconclusive,
    /// Checked against the whole file and agreed; distinct from never checked.
    Confirmed { token: String },
    /// The token appears in the whole file. `line` is always `Some` from this module (a token cannot hold `\n`);
    /// `Option` lets a hand-built value omit it.
    Contradicted { token: String, line: Option<u32> },
}

/// (#2625) Passive-voice phrases put the absent token before the phrase ("`X` is never called"); active voice puts it after.
const BEFORE_PHRASE_TOKEN: &[&str] =
    &["is never called", "is never invoked", "is never assigned", "is never set", "isn't handled", "isn't called", "isn't invoked"];

/// (#2625) The backtick span the phrase governs, in its grammar's direction. `None` rather than a wrong-direction span,
/// which would bind to the subject, present in the file by construction.
pub fn detect_absence_claim(claim: &str) -> Option<String> {
    let lower = claim.to_ascii_lowercase();
    let phrase = ABSENCE_PHRASES.iter().find(|p| lower.contains(**p))?;
    let phrase_start = lower.find(*phrase)?;
    let phrase_end = phrase_start + phrase.len();
    let expects_before = BEFORE_PHRASE_TOKEN.contains(phrase);
    let token = extract_directional_token(claim, phrase_start, phrase_end, expects_before)?;
    if token.chars().count() < MIN_TOKEN_LEN || !looks_like_identifier_span(&token) {
        return None;
    }
    Some(token)
}

/// Spans as `(open offset, offset past the close, trimmed content)`; an unterminated trailing backtick yields none.
fn backtick_spans(text: &str) -> Vec<(usize, usize, &str)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'`' {
            match text[idx + 1..].find('`') {
                Some(rel_end) => {
                    let content_start = idx + 1;
                    let content_end = content_start + rel_end;
                    spans.push((idx, content_end + 1, text[content_start..content_end].trim()));
                    idx = content_end + 1;
                }
                None => break,
            }
        } else {
            idx += 1;
        }
    }
    spans
}

/// The nearest span in the required direction: the last ending at or before `phrase_start`, or the first starting
/// at or after `phrase_end`.
fn extract_directional_token(claim: &str, phrase_start: usize, phrase_end: usize, expects_before: bool) -> Option<String> {
    let spans = backtick_spans(claim);
    let content = if expects_before {
        spans.into_iter().rfind(|(_, end, _)| *end <= phrase_start).map(|(_, _, c)| c)
    } else {
        spans.into_iter().find(|(start, _, _)| *start >= phrase_end).map(|(_, _, c)| c)
    }?;
    if content.is_empty() {
        None
    } else {
        Some(content.to_string())
    }
}

/// A single identifier, call or member access, not an over-quoted clause, which as a literal substring is noise (#2625).
fn looks_like_identifier_span(token: &str) -> bool {
    !token.is_empty()
        && !token.contains(' ')
        && !token.contains('\n')
        && token.chars().all(|c| c.is_alphanumeric() || "._$()[]->:<>!#".contains(c))
}

/// Checks the token against `whole_file`, the full text, never a hunk excerpt.
pub fn check_absence_claim(claim_text: &str, whole_file: &str) -> AbsenceCheckOutcome {
    let Some(token) = detect_absence_claim(claim_text) else {
        return AbsenceCheckOutcome::Inconclusive;
    };
    check_token_against_whole_file(token, whole_file)
}

/// (#2625) `find_line` alone is the whole check: [`looks_like_identifier_span`] refuses `\n`, so a present token
/// always sits within one line.
fn check_token_against_whole_file(token: String, whole_file: &str) -> AbsenceCheckOutcome {
    match find_line(whole_file, &token) {
        Some(line) => AbsenceCheckOutcome::Contradicted { token, line: Some(line) },
        None => AbsenceCheckOutcome::Confirmed { token },
    }
}

fn find_line(whole_file: &str, token: &str) -> Option<u32> {
    whole_file.lines().enumerate().find(|(_, line)| line.contains(token)).map(|(idx, _)| idx as u32 + 1)
}

/// (#2625, #2743) `file` is model-authored, so the read is bounded (`/dev/zero` once wedged the host). Over the bound
/// abstains, never searching a prefix, which would confirm an absence it cannot see.
const MAX_FILE_READ_BYTES: u64 = 4 * 1024 * 1024;

/// (#2625) `file` is model-authored: an absolute or `..` path is refused before any join, and the canonical join must
/// stay under the tree, since a symlink can escape. `None` abstains.
fn resolve_within_tree(tree_root: &Path, file: &str) -> Option<PathBuf> {
    let rel = Path::new(file);
    if rel.is_absolute() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let canon_root = tree_root.canonicalize().ok()?;
    let canon_joined = tree_root.join(rel).canonicalize().ok()?;
    if canon_joined.starts_with(&canon_root) {
        Some(canon_joined)
    } else {
        None
    }
}

/// (#2743) Reads `cap + 1` bytes: an extra byte means more file, so it abstains. `None` on I/O failure, a cap
/// mid-codepoint, or oversize; the cap is a parameter so tests need no multi-megabyte fixture.
fn read_bounded_with_cap(path: &Path, cap: u64) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    file.take(cap + 1).read_to_string(&mut buf).ok()?;
    if buf.len() as u64 > cap {
        return None;
    }
    Some(buf)
}

/// (#2625) Detects before it reads, so a finding with no absence phrasing never touches disk. Every failure is
/// `Inconclusive`, never an error; this is the one place the module touches disk.
pub fn check_absence_claim_against_file(claim_text: &str, tree_root: &Path, file: &str) -> AbsenceCheckOutcome {
    check_absence_claim_against_file_with_cap(claim_text, tree_root, file, MAX_FILE_READ_BYTES)
}

/// Tests inject a small cap to prove the oversize boundary; production passes [`MAX_FILE_READ_BYTES`].
fn check_absence_claim_against_file_with_cap(
    claim_text: &str,
    tree_root: &Path,
    file: &str,
    read_cap: u64,
) -> AbsenceCheckOutcome {
    let Some(token) = detect_absence_claim(claim_text) else {
        return AbsenceCheckOutcome::Inconclusive;
    };
    let Some(path) = resolve_within_tree(tree_root, file) else {
        return AbsenceCheckOutcome::Inconclusive;
    };
    let Some(whole_file) = read_bounded_with_cap(&path, read_cap) else {
        return AbsenceCheckOutcome::Inconclusive;
    };
    check_token_against_whole_file(token, &whole_file)
}

/// Present only for a contradicted finding, so [`run_backstop`]'s map holds exactly the findings that need a caveat.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AbsenceBackstopNote {
    pub token: String,
    /// Repo-relative, the same `file` the finding named.
    pub file: String,
    /// 1-indexed line the token was found on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// The source tree `plan.sites`/`crawl.plan` wrote, read as loose JSON from `plan/<rule>.json` because `darkmux-crew`
/// cannot depend on `darkmux-lab`. `None` on any failure, which abstains.
pub fn resolve_source_tree(mission_id: &str, rule_id: &str, source_id: &str) -> Option<PathBuf> {
    let path = crate::loader::missions_dir().join(mission_id).join("plan").join(format!("{rule_id}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let sources = value.pointer("/body/sources")?.as_array()?;
    sources
        .iter()
        .find(|s| s.get("id").and_then(|v| v.as_str()) == Some(source_id))
        .and_then(|s| s.get("tree").and_then(|v| v.as_str()))
        .map(PathBuf::from)
}

/// (#2625) Never mutates or drops a finding: it only adds notes for contradicted claims, and the render step only
/// annotates.
pub fn run_backstop(mission_id: &str, findings: &[FindingRecord]) -> BTreeMap<String, AbsenceBackstopNote> {
    let mut notes = BTreeMap::new();
    for finding in findings {
        let Some(claim) = finding.emitted.get("why").and_then(|v| v.as_str()) else { continue };
        // Detect first, so a finding with no absence claim never pays for a plan read; the later re-detect is a cheap scan.
        if detect_absence_claim(claim).is_none() {
            continue;
        }
        let Some(rule) = rule_id_of(finding) else { continue };
        let Some(source_id) = finding.source.as_deref() else { continue };
        let Some(file) = finding.emitted.get("file").and_then(|v| v.as_str()) else { continue };
        let Some(tree) = resolve_source_tree(mission_id, &rule, source_id) else { continue };
        if let AbsenceCheckOutcome::Contradicted { token, line } =
            check_absence_claim_against_file(claim, &tree, file)
        {
            notes.insert(finding.key.clone(), AbsenceBackstopNote { token, file: file.to_string(), line });
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx;


    #[test]
    fn detects_a_backtick_token_after_an_absence_phrase() {
        let claim = "This function does not call `foo()` anywhere in this file.";
        assert_eq!(detect_absence_claim(claim), Some("foo()".to_string()));
    }

    #[test]
    fn detects_a_backtick_token_before_an_absence_phrase() {
        let claim = "`process.exitCode` is never assigned on this path.";
        assert_eq!(detect_absence_claim(claim), Some("process.exitCode".to_string()));
    }

    #[test]
    fn abstains_when_no_absence_phrase_is_present() {
        assert_eq!(detect_absence_claim("This calls `foo()` twice."), None);
    }

    #[test]
    fn abstains_when_an_absence_phrase_has_no_quoted_token() {
        assert_eq!(detect_absence_claim("The error path is never handled."), None);
    }

    #[test]
    fn abstains_when_the_quoted_span_is_a_whole_sentence_not_a_token() {
        let claim = "There is no `handling of the retry budget once it runs out` in this file.";
        assert_eq!(detect_absence_claim(claim), None);
    }

    #[test]
    fn abstains_when_the_quoted_token_is_too_short() {
        assert_eq!(detect_absence_claim("There is no `.` in this file."), None);
    }

    #[test]
    fn three_characters_is_the_shortest_token_the_backstop_will_search_for() {
        // (#2724) Straddles `MIN_TOKEN_LEN`: two characters abstains, three is searched.
        assert_eq!(
            detect_absence_claim("This handler does not call `fs` anywhere."),
            None,
            "a two-character token is below the search floor",
        );
        assert_eq!(
            detect_absence_claim("This handler does not call `run` anywhere."),
            Some("run".to_string()),
            "a three-character token is exactly at the floor and is searched",
        );
    }

    #[test]
    fn a_span_carrying_a_newline_is_not_an_identifier_span() {
        // (#2724) The only test of the newline clause: the whole-sentence test is refused for its spaces.
        let claim = "This router does not call `handleRequest\nhandleResponse` at all.";
        assert_eq!(detect_absence_claim(claim), None);
    }

    #[test]
    fn a_span_that_is_not_identifier_shaped_is_refused_even_with_no_whitespace() {
        // (#2724) A path is long and space-free but has `/`, which the identifier set refuses.
        assert_eq!(
            detect_absence_claim("There is no `src/main.rs` in this crate."),
            None,
        );
        assert_eq!(
            detect_absence_claim("There is no `src.main.rs` in this crate."),
            Some("src.main.rs".to_string()),
        );
    }

    #[test]
    fn backtick_spans_reports_raw_offsets_and_never_reopens_on_a_closing_backtick() {
        // (#2724) Pins the end offset, and that the cursor resumes past the close, or "`a` and `b`" grows a phantom `and` span.
        assert_eq!(backtick_spans("`a` and `b`"), vec![(0, 3, "a"), (8, 11, "b")]);
        assert_eq!(backtick_spans("` spaced `"), vec![(0, 10, "spaced")]);
        assert_eq!(backtick_spans("`a` and `b"), vec![(0, 3, "a")]);
        assert!(backtick_spans("plain prose with no spans").is_empty());
    }

    // (#2625) Binds to the phrase's object, never its subject.

    #[test]
    fn binds_to_the_span_after_an_active_voice_phrase_not_the_subject_before_it() {
        let claim = "`handleRequest` does not call `cleanup()` before returning.";
        assert_eq!(detect_absence_claim(claim), Some("cleanup()".to_string()));
    }

    #[test]
    fn abstains_when_the_only_backtick_span_is_the_subject_not_the_object() {
        let claim = "The `fetchUser` helper does not handle the 404 case.";
        assert_eq!(detect_absence_claim(claim), None);
    }

    #[test]
    fn a_genuine_active_voice_absence_claim_still_contradicts_end_to_end() {
        let claim = "`handleRequest` does not call `cleanup()` before returning.";
        let whole_file = "function handleRequest() {}\nfunction cleanup() { teardown(); }\n";
        let outcome = check_absence_claim(claim, whole_file);
        assert_eq!(outcome, AbsenceCheckOutcome::Contradicted { token: "cleanup()".to_string(), line: Some(2) });
    }


    #[test]
    fn contradicts_a_false_absence_claim_found_elsewhere_in_the_file() {
        let claim = "This script does not assign `process.exitCode` anywhere, so a failure exits 0.";
        let whole_file = "function main() {\n  doWork();\n}\n\nmain().catch((e) => {\n  process.exitCode = 1;\n});\n";
        let outcome = check_absence_claim(claim, whole_file);
        assert_eq!(outcome, AbsenceCheckOutcome::Contradicted { token: "process.exitCode".to_string(), line: Some(6) });
    }

    #[test]
    fn contradicts_a_second_false_absence_claim_in_the_same_shape_the_issue_reported() {
        let claim = "There is no `.catch` on the promise chain, so a rejection is unhandled.";
        let whole_file = "main()\n  .then(() => process.exit(0))\n  .catch((e) => {\n    console.error(e);\n  });\n";
        let outcome = check_absence_claim(claim, whole_file);
        assert_eq!(outcome, AbsenceCheckOutcome::Contradicted { token: ".catch".to_string(), line: Some(3) });
    }


    #[test]
    fn confirms_a_true_absence_claim_and_does_not_flag_it() {
        let claim = "This script does not call `bar()` anywhere in this file.";
        let whole_file = "function main() {\n  doWork();\n}\n\nmain().catch((e) => {\n  process.exitCode = 1;\n});\n";
        let outcome = check_absence_claim(claim, whole_file);
        assert_eq!(outcome, AbsenceCheckOutcome::Confirmed { token: "bar()".to_string() });
    }

    #[test]
    fn a_token_split_across_a_string_concatenation_is_genuinely_absent_and_confirms() {
        let claim = "There is no `longToken` anywhere in this file.";
        let whole_file = "const x = \"long\" +\n  \"Token\";\n";
        assert_eq!(check_absence_claim(claim, whole_file), AbsenceCheckOutcome::Confirmed { token: "longToken".to_string() });
    }

    #[test]
    fn a_token_repeated_on_one_line_contradicts_and_cites_that_line() {
        let claim = "There is no `shared_helper` anywhere in this file.";
        let whole_file = "one line with shared_helper embedded, repeated on the same line: shared_helper";
        let outcome = check_absence_claim(claim, whole_file);
        assert_eq!(outcome, AbsenceCheckOutcome::Contradicted { token: "shared_helper".to_string(), line: Some(1) });
    }


    #[test]
    fn inconclusive_when_no_token_is_extractable_even_over_a_matching_file() {
        let claim = "The retry logic is never handled correctly in this module.";
        let whole_file = "function retry() { return handled(); }\n";
        assert_eq!(check_absence_claim(claim, whole_file), AbsenceCheckOutcome::Inconclusive);
    }

    #[test]
    fn check_absence_claim_against_file_is_inconclusive_on_an_unreadable_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let outcome = check_absence_claim_against_file(
            "This does not call `foo()` anywhere.",
            tmp.path(),
            "does/not/exist.ts",
        );
        assert_eq!(outcome, AbsenceCheckOutcome::Inconclusive);
    }

    #[test]
    fn check_absence_claim_against_file_reads_the_real_file_and_contradicts() {
        let tmp = tempfile::TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.ts"), "export function foo() { return 1; }\n").unwrap();
        let outcome =
            check_absence_claim_against_file("This does not call `foo()` anywhere.", tmp.path(), "a.ts");
        assert_eq!(outcome, AbsenceCheckOutcome::Contradicted { token: "foo()".to_string(), line: Some(1) });
    }

    // (#2743) The boundary is proven against a tiny injected cap rather than a 4 MiB fixture.

    #[test]
    fn max_file_read_bytes_default_is_unchanged_at_4_mib() {
        assert_eq!(MAX_FILE_READ_BYTES, 4 * 1024 * 1024);
    }

    #[test]
    fn a_file_exactly_at_the_cap_is_read_and_searched_not_abstained_on() {
        // The token is the file's last 3 bytes, so a read one byte short would miss it.
        let tmp = tempfile::TempDir::new().unwrap();
        let cap: u64 = 32;
        let content = format!("{}xyz", "a".repeat(cap as usize - 3));
        assert_eq!(content.len() as u64, cap);
        std::fs::write(tmp.path().join("a.ts"), &content).unwrap();

        let outcome = check_absence_claim_against_file_with_cap(
            "This does not call `xyz` anywhere.",
            tmp.path(),
            "a.ts",
            cap,
        );
        assert_eq!(
            outcome,
            AbsenceCheckOutcome::Contradicted { token: "xyz".to_string(), line: Some(1) },
            "a file of exactly the cap must be read whole, not abstained on"
        );
    }

    #[test]
    fn a_file_past_the_cap_abstains_instead_of_searching_a_prefix() {
        // (#2743) The token sits entirely past the cap, so a prefix search would wrongly confirm.
        let tmp = tempfile::TempDir::new().unwrap();
        let cap: u64 = 32;
        let content = format!("{}xyz", "a".repeat(cap as usize));
        assert!(content.len() as u64 > cap);
        std::fs::write(tmp.path().join("a.ts"), &content).unwrap();

        let outcome = check_absence_claim_against_file_with_cap(
            "This does not call `xyz` anywhere.",
            tmp.path(),
            "a.ts",
            cap,
        );
        assert_eq!(
            outcome,
            AbsenceCheckOutcome::Inconclusive,
            "a file past the cap must abstain, not be searched as a truncated prefix"
        );
    }

    #[test]
    fn read_bounded_with_cap_returns_some_at_the_cap_and_none_past_it() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cap: u64 = 16;
        let at_cap = tmp.path().join("at_cap.txt");
        let past_cap = tmp.path().join("past_cap.txt");
        std::fs::write(&at_cap, "a".repeat(cap as usize)).unwrap();
        std::fs::write(&past_cap, "a".repeat((cap + 1) as usize)).unwrap();

        assert_eq!(read_bounded_with_cap(&at_cap, cap), Some("a".repeat(cap as usize)));
        assert_eq!(
            read_bounded_with_cap(&past_cap, cap),
            None,
            "one byte past the cap must abstain, not return a truncated Some"
        );
    }

    // (#2625) `file` is model-authored; an escaping path must abstain, never read outside the tree.

    #[test]
    fn an_absolute_file_cannot_escape_the_tree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tree = tmp.path().join("checkout");
        std::fs::create_dir_all(&tree).unwrap();
        let outside = tmp.path().join("outside.env");
        std::fs::write(&outside, "export function foo() { return 1; }\n").unwrap();

        let outcome = check_absence_claim_against_file(
            "This does not call `foo()` anywhere.",
            &tree,
            outside.to_str().unwrap(),
        );
        assert_eq!(
            outcome,
            AbsenceCheckOutcome::Inconclusive,
            "an absolute `file` must be rejected before any read, never joined-and-escaped"
        );
    }

    #[test]
    fn a_parent_dir_relative_file_cannot_escape_the_tree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let tree = tmp.path().join("checkout").join("app");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tmp.path().join("outside.env"), "export function foo() { return 1; }\n").unwrap();

        let outcome =
            check_absence_claim_against_file("This does not call `foo()` anywhere.", &tree, "../../outside.env");
        assert_eq!(
            outcome,
            AbsenceCheckOutcome::Inconclusive,
            "a `..`-bearing `file` must be rejected before any read, never joined-and-escaped"
        );
    }

    #[test]
    fn a_parent_dir_file_is_refused_even_when_it_resolves_back_inside_the_tree() {
        // (#2724) `../app/a.ts` canonicalizes back inside the tree, so only the early `..` clause refuses it.
        let tmp = tempfile::TempDir::new().unwrap();
        let tree = tmp.path().join("checkout").join("app");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.ts"), "export function foo() { return 1; }\n").unwrap();

        let outcome = check_absence_claim_against_file(
            "This does not call `foo()` anywhere.",
            &tree,
            "../app/a.ts",
        );
        assert_eq!(
            outcome,
            AbsenceCheckOutcome::Inconclusive,
            "a `..` component is refused outright, not merely because of where it happens to land"
        );
    }

    #[test]
    fn reading_a_device_file_is_bounded_not_blocking() {
        // Bounds itself with a thread and a finite wait, so a regression fails fast instead of wedging the suite.
        if !std::path::Path::new("/dev/zero").exists() {
            return; // POSIX device node; nothing to prove on a platform without it.
        }
        let handle = std::thread::spawn(|| {
            check_absence_claim_against_file("This does not call `foo()` anywhere.", Path::new("/dev"), "zero")
        });
        for _ in 0..50 {
            if handle.is_finished() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(
            handle.is_finished(),
            "reading a device file must be bounded by MAX_FILE_READ_BYTES, not block indefinitely"
        );
        let _ = handle.join().unwrap();
    }


    /// Tests holding it write plan fixtures through `loader::missions_dir()` and stay `#[serial_test::serial]`.
    type IsolatedState = darkmux_types::test_isolation::IsolatedState;

    fn write_plan_with_source(mission_id: &str, rule_id: &str, source_id: &str, tree: &std::path::Path) {
        let plan_dir = crate::loader::missions_dir().join(mission_id).join("plan");
        std::fs::create_dir_all(&plan_dir).unwrap();
        let body = serde_json::json!({
            "kind": "plan.sites",
            "schema_version": "1",
            "body": {
                "schema_version": "1.1",
                "workspace": "ws",
                "planned_at": "2026-09-10T00:00:00Z",
                "sources": [{"id": source_id, "sha": "abc123", "ref": "main", "tree": tree.to_string_lossy(), "files_walked": 1}],
                "units": [],
                "totals": {"units": 0, "est_tokens": 0, "by_rule": {}, "skipped": [], "edges": []},
                "rules": [rule_id],
            }
        });
        std::fs::write(plan_dir.join(format!("{rule_id}.json")), serde_json::to_string(&body).unwrap()).unwrap();
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn resolve_source_tree_finds_the_matching_source() {
        let tmp = IsolatedState::new();
        let tree = tmp.path().join("checkout").join("app");
        std::fs::create_dir_all(&tree).unwrap();
        write_plan_with_source("m-1", "swallowed-error", "app", &tree);

        let resolved = resolve_source_tree("m-1", "swallowed-error", "app");
        assert_eq!(resolved, Some(tree));
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn resolve_source_tree_is_none_when_nothing_was_ever_planned() {
        let _tmp = IsolatedState::new();
        assert_eq!(resolve_source_tree("no-such-mission", "swallowed-error", "app"), None);
    }

    fn a_finding(key: &str, mission: &str, rule: &str, source: &str, file: &str, why: &str) -> FindingRecord {
        crate::findings::build_record(
            key.split('/').next().unwrap(),
            key.split('/').nth(1).unwrap().parse().unwrap(),
            "2026-09-10T00:00:00Z".to_string(),
            "create_finding",
            crate::findings::Proposer { handle: "reviewer".into(), model: "test".into(), machine_id: None },
            crate::findings::Scope { mission_id: Some(mission.to_string()), phase_id: None, step_id: None },
            Some(ctx(serde_json::json!({"rule": rule, "source": source}))),
            serde_json::json!({"file": file, "line": 2, "pattern": rule, "evidence": "e", "why": why}),
        )
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn run_backstop_flags_only_the_contradicted_finding_in_a_mixed_batch() {
        let tmp = IsolatedState::new();
        let tree = tmp.path().join("checkout").join("app");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join("a.ts"), "export function foo() { return 1; }\n").unwrap();
        write_plan_with_source("m-2", "existing-solution", "app", &tree);

        let contradicted = a_finding(
            "sess-a/1",
            "m-2",
            "existing-solution",
            "app",
            "a.ts",
            "This module does not call `foo()` anywhere.",
        );
        let genuinely_absent = a_finding(
            "sess-a/2",
            "m-2",
            "existing-solution",
            "app",
            "a.ts",
            "This module does not call `bar()` anywhere.",
        );
        let not_an_absence_claim = a_finding(
            "sess-a/3",
            "m-2",
            "existing-solution",
            "app",
            "a.ts",
            "This re-implements a retry helper that already exists.",
        );

        let notes = run_backstop("m-2", &[contradicted, genuinely_absent, not_an_absence_claim]);

        assert_eq!(notes.len(), 1, "{notes:?}");
        let note = notes.get("sess-a/1").expect("the contradicted finding is flagged");
        assert_eq!(note.token, "foo()");
        assert_eq!(note.file, "a.ts");
        assert_eq!(note.line, Some(1));
        assert!(!notes.contains_key("sess-a/2"), "a genuinely absent claim must not be flagged: {notes:?}");
        assert!(!notes.contains_key("sess-a/3"), "a non-absence claim must not be flagged: {notes:?}");
    }

    #[test]
    #[serial_test::serial] // IsolatedState mutates process-global env
    fn run_backstop_abstains_and_returns_nothing_when_the_tree_cannot_be_resolved() {
        let _tmp = IsolatedState::new();
        let finding =
            a_finding("sess-b/1", "m-3", "existing-solution", "app", "a.ts", "This does not call `foo()`.");
        let notes = run_backstop("m-3", &[finding]);
        assert!(notes.is_empty(), "{notes:?}");
    }
}
