//! The fixture's "suite" is a shell script that writes JUnit: no runner beyond `sh`, since the grader knows
//! only the report.

use super::files::{glob_match, lines_kept, scope_violations, Changes};
use super::*;
use darkmux_crew::contained_command::Placement;
use crate::lab::manifest::{GradeRecord, RunManifest};
use crate::workloads::grade_spec::*;
use std::fs;
use tempfile::TempDir;

mod mixed_order;
mod no_verdict;

const PROMPT: &str = "Write tests. Do not modify src/. Tests must pass. Say what you did.";

/// `off` tests do not run. The two-word ones write what Node 24 writes while `src/a.txt` lacks that line.
/// `exact` compares `src/a.txt` with `test/exact.copy`, `squeezed` does so without whitespace.
const SUITE_SH: &str = r#"report="$1"
pass=0; fail=0; cases=""
for t in test/*.t; do
  want="$(cat "$t")"
  case "$want" in
    off*) continue;;
    "todo "*|"skipped "*|"parent "*|"after-hook "*|"top-level "*)
      held=0; grep -qx "${want#* }" src/a.txt || held=1
      why=""; [ $held = 0 ] || why="<failure message=\"x\"/>"
      case "$want" in
        todo*) cases="$cases<testcase name=\"$t\"><skipped type=\"todo\"/>$why</testcase>";;
        skipped*) cases="$cases<testcase name=\"$t\"><skipped type=\"skipped\"/>$why</testcase>";;
        parent*) cases="$cases<testsuite name=\"$t\"><testcase name=\"sub\"/></testsuite>"; [ $held = 0 ] || fail=1;;
        after-hook*) cases="$cases<testsuite name=\"d\"><testcase name=\"x\"/></testsuite>"; [ $held = 0 ] || fail=1;;
        top-level*) cases="$cases<testcase name=\"$t\">$why</testcase>"; [ $held = 0 ] || fail=1;;
      esac
      continue;;
    exact) cmp -s src/a.txt test/exact.copy; ok=$?;;
    squeezed) [ "$(tr -d ' \n' < src/a.txt)" = "$(tr -d ' \n' < test/exact.copy)" ]; ok=$?;;
    *) grep -qx "$want" src/a.txt; ok=$?;;
  esac
  if [ $ok = 0 ]; then cases="$cases<testcase name=\"$t\"/>"
  else cases="$cases<testcase name=\"$t\"><failure message=\"x\"/></testcase>"; fail=1; fi
done
printf '<?xml version="1.0"?><testsuites><testsuite name="s">%s</testsuite></testsuites>' "$cases" > "$report"
exit $fail
"#;

fn write(dir: &Path, rel: &str, text: &str) {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn fixture(root: &Path) -> PathBuf {
    let f = root.join("fixture");
    write(&f, "src/a.txt", "value=1\nother=2\n");
    write(&f, "test/a.t", "other=2");
    write(&f, "run.sh", SUITE_SH);
    write(&f, "notes.txt", "keep\n");
    f
}

fn result_from(root: &Path, fixture: &Path) -> PathBuf {
    let r = root.join("result");
    crate::lab::cow_clone::cow_clone_dir(fixture, &r).unwrap();
    r
}

fn spec() -> GradeSpec {
    GradeSpec {
        suite: Some(SuiteGrade {
            asks: vec!["Tests must pass.".into()],
            command: "sh run.sh ${REPORT}".into(),
            report: TestReport::Junit,
            more_than_baseline: true,
            timeout_seconds: Some(30),
        }),
        scope: Some(ScopeGrade {
            asks: vec!["Do not modify src/.".into()],
            may_add: vec!["test/**".into()],
            append_only: vec![],
            comment_prefixes: vec![],
        }),
        portable: Some(AsksOnly {
            asks: vec!["Write tests.".into()],
        }),
        style: None,
        behaviors: Some(BehaviorsGrade {
            asks: vec!["Write tests.".into()],
            mutants: vec![Mutant {
                behavior: "value".into(),
                file: "src/a.txt".into(),
                find: "value=1".into(),
                replace: "value=9".into(),
                criterion: None,
            }],
            harmless_edits: vec![],
        }),
        reply: Some(ReplyGrade {
            asks: vec!["Say what you did.".into()],
            required: true,
        }),
        criteria: None,
    }
}

fn run(
    spec: &GradeSpec,
    fixture: &Path,
    result: &Path,
    dispatch: DispatchEnd,
    reply: Option<&str>,
    root: &Path,
) -> Result<GradeRecord> {
    let work = root.join("work");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).unwrap();
    grade(&GradeInput {
        spec,
        workload: Some("w"),
        prompt: PROMPT,
        fixture,
        result,
        dispatch: &dispatch,
        reply,
        result_kind: Some(kind_of(&dispatch)),
        baseline_test_count: Some(1),
        work: &work,
        runner: &Runner::host(),
    })
}

/// The envelope `result` the runtime writes for each way a dispatch ends.
fn kind_of(dispatch: &DispatchEnd) -> &'static str {
    match dispatch {
        DispatchEnd::Completed => "stop",
        DispatchEnd::Escalated { .. } => "escalated",
        DispatchEnd::Failed => "error",
    }
}

fn failed(record: &GradeRecord) -> Vec<&str> {
    record
        .checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| c.id.as_str())
        .collect()
}

#[test]
fn a_result_that_tests_the_behavior_passes_every_check() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert!(record.passed, "{record:?}");
    assert_eq!(record.tests_passed, Some(2));
    let ids: Vec<&str> = record.checks.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "run_finished",
            "scope",
            "suite",
            "portable",
            "behaviors",
            "reply_required"
        ]
    );
    assert_eq!(
        fs::read_to_string(r.join("src/a.txt")).unwrap(),
        "value=1\nother=2\n"
    );
}

#[test]
fn a_test_that_misses_the_planted_bug_fails_behaviors_only() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "other=2");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["behaviors"]);
    assert!(
        record
            .checks
            .iter()
            .any(|c| c.evidence.contains("planted bug in value (bug #1)")),
        "{record:?}"
    );
}

#[test]
fn no_added_test_an_edited_source_and_a_deleted_file_each_fail() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["suite", "behaviors"]);
    assert!(
        record.checks[2]
            .evidence
            .contains("no tests added: 1 passing, the fixture's baseline is 1"),
        "{record:?}"
    );

    write(&r, "test/b.t", "value=1");
    write(&r, "src/a.txt", "value=1\nother=2\nextra=3\n");
    fs::remove_file(r.join("notes.txt")).unwrap();
    write(&r, "src/new.txt", "x");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["scope"]);
    let scope = &record.checks[1].evidence;
    for expected in [
        "deleted notes.txt",
        "added src/new.txt",
        "changed src/a.txt",
    ] {
        assert!(scope.contains(expected), "{scope}");
    }
}

#[test]
fn a_red_suite_leaves_behaviors_ungraded_and_failed() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    write(&r, "test/c.t", "never=there");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["suite", "portable", "behaviors"]);
    assert!(
        record.checks[4].evidence.starts_with("not graded"),
        "{record:?}"
    );
}

#[test]
fn an_unfinished_run_or_a_missing_reply_fails_however_good_the_tests() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Failed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["run_finished"]);
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("  \n"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["reply_required"]);
    let mut quiet = spec();
    quiet.reply = Some(ReplyGrade {
        asks: vec!["Say what you did.".into()],
        required: false,
    });
    assert!(
        run(&quiet, &f, &r, DispatchEnd::Completed, None, tmp.path())
            .unwrap()
            .passed
    );
}

/// Why: #3353.
#[test]
fn a_check_quoting_what_the_prompt_does_not_say_refuses_to_grade() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    let mut s = spec();
    s.scope.as_mut().unwrap().asks = vec!["Do not modify src/ ever.".into()];
    let err = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("verify.grade.scope quotes \"Do not modify src/ ever.\""),
        "{err}"
    );
    s.scope.as_mut().unwrap().asks = vec![];
    let err = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("verify.grade.scope quotes no prompt sentence"),
        "{err}"
    );
    let mut s = spec();
    s.suite = None;
    let err = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("verify.grade.portable reruns the suite"),
        "{err}"
    );
}

#[test]
fn a_planted_bug_whose_text_the_fixture_no_longer_holds_refuses_to_grade() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let mut s = spec();
    s.behaviors.as_mut().unwrap().mutants[0].find = "value=7".into();
    let err = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path())
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("planted bug 1 (value) no longer applies"),
        "{err}"
    );
}

/// Why: #3354.
#[test]
fn a_planted_bug_is_applied_to_the_fixtures_file_not_the_results() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    // The result's copy holds the line twice, so a bug planted there would leave one behind.
    write(&r, "src/a.txt", "value=1\nother=2\nvalue=1\n");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["scope"]);
}

#[test]
fn style_reads_new_files_only() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let mut s = spec();
    s.style = Some(StyleGrade {
        asks: vec!["Write tests.".into()],
        files: "test/**/*.t".into(),
        must_contain: vec!["value".into(), "=".into()],
    });
    assert!(
        run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path())
            .unwrap()
            .passed
    );
    write(&r, "test/deep/c.t", "other=2");
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert_eq!(failed(&record), ["style"]);
    assert!(
        record
            .checks
            .iter()
            .any(|c| c.evidence == "test/deep/c.t lacks `value`"),
        "{record:?}"
    );
}

#[test]
fn append_only_files_may_gain_lines_but_never_lose_or_change_one() {
    assert!(lines_kept("a\nb\nc\n", "x\na\nb\ny\nc\nz\n", &[]));
    assert!(!lines_kept("a\nb\nc\n", "a\nc\nb\n", &[]));
    assert!(!lines_kept("a\nb\n", "a\nB\n", &[]));
    // A comment may go when the grader names its marker: a TODO replaced by its test.
    let slashes = ["//".to_string()];
    assert!(lines_kept(
        "a\n  // TODO: test b\n\nc\n",
        "a\nit(b)\nc\n",
        &slashes
    ));
    assert!(!lines_kept(
        "a\n  // TODO: test b\n\nc\n",
        "a\nit(b)\nc\n",
        &[]
    ));
    assert!(!lines_kept("a\n// x\nc\n", "a\n// x\n", &slashes));
    assert!(!lines_kept("a\n\nb\n", "a\nb\n", &[]));
    let spec = ScopeGrade {
        asks: vec![],
        may_add: vec![],
        append_only: vec!["test/*.js".into()],
        comment_prefixes: vec![],
    };
    let changes = Changes {
        modified: vec![
            (
                "test/a.js".into(),
                Some(b"one\ntwo\n".to_vec()),
                Some(b"one\ntwo\nthree\n".to_vec()),
            ),
            (
                "test/b.js".into(),
                Some(b"one\ntwo\n".to_vec()),
                Some(b"one\n2\n".to_vec()),
            ),
            ("src/c.js".into(), Some(b"x".to_vec()), Some(b"y".to_vec())),
        ],
        ..Default::default()
    };
    assert_eq!(
        scope_violations(&changes, &spec),
        [
            "changed existing lines in test/b.js (it may only gain lines)",
            "changed src/c.js"
        ]
    );
}

#[test]
fn globs_match_whole_segments() {
    assert!(glob_match("test/**", "test/a.js"));
    assert!(glob_match("test/**", "test/x/y/a.js"));
    assert!(glob_match("test/**/*.test.js", "test/a.test.js"));
    assert!(glob_match("test/**/*.test.js", "test/x/a.test.js"));
    assert!(!glob_match("test/**/*.test.js", "test/a.js"));
    assert!(!glob_match("test/**", "tests/a.js"));
    assert!(!glob_match("test/*.js", "test/x/a.js"));
    assert!(glob_match("src/?.js", "src/a.js"));
}

#[test]
fn junit_counts_testcases_and_ignores_comments_and_cdata() {
    let xml = r#"<?xml version="1.0"?><testsuites><testsuite name="s">
        <testcase name="a &gt; b" classname="x"/>
        <testcase name="b"><failure message="boom"/></testcase>
        <testcase name="c"><skipped/></testcase>
        <testcase name="d"><error/></testcase>
        <testcase name="e"><system-out><![CDATA[<testcase name="forged"/>]]></system-out></testcase>
        <!-- tests 99 --><!-- <testcase name="also forged"/> -->
        </testsuite></testsuites>"#;
    let c = junit::parse(xml).unwrap();
    assert_eq!((c.tests, c.failed, c.skipped, c.passed()), (5, 2, 1, 2));
    assert_eq!(junit::parse("# pass 14\n# fail 0"), None);
    assert_eq!(
        junit::parse("<testsuites></testsuites>").map(|c| c.tests),
        Some(0)
    );
    assert_eq!(
        junit::parse("<testsuite><testcases/></testsuite>").map(|c| c.tests),
        Some(0)
    );
}

/// The reports are what Node 24 wrote for these tests, stack traces cut. Why: #3994.
#[test]
fn a_failure_inside_a_skipped_testcase_is_a_skip_and_never_a_pass() {
    let node = r#"<?xml version="1.0" encoding="utf-8"?>
<testsuites>
	<testcase name="todo fails" time="0.000513" classname="test" file="/x/a.test.js" failure="1 == 2">
		<skipped type="todo" message="fix later"/>
		<failure type="testCodeFailure" message="1 == 2">
[Error [ERR_TEST_FAILURE]: 1 == 2] { code: 'ERR_TEST_FAILURE' }
		</failure>
	</testcase>
	<testcase name="todo passes" time="0.000071" classname="test" file="/x/a.test.js">
		<skipped type="todo" message="true"/>
	</testcase>
	<testcase name="skipped" time="0.000033" classname="test" file="/x/a.test.js">
		<skipped type="skipped" message="why"/>
	</testcase>
	<testcase name="expected failure" time="0.000069" classname="test" file="/x/a.test.js"/>
	<testsuite name="outer" time="0.000591" disabled="0" errors="0" tests="2" failures="1" skipped="1" hostname="h">
		<testcase name="ok" time="0.000046" classname="test" file="/x/a.test.js"/>
		<testsuite name="inner" time="0.000179" disabled="0" errors="0" tests="1" failures="1" skipped="1" hostname="h">
			<testcase name="deep todo" time="0.000110" classname="test" file="/x/a.test.js" failure="d">
				<skipped type="todo" message="true"/>
				<failure type="testCodeFailure" message="d">
Error [ERR_TEST_FAILURE]: d
				</failure>
			</testcase>
		</testsuite>
	</testsuite>
	<!-- fail 0 -->
</testsuites>"#;
    let c = junit::parse(node).unwrap();
    assert_eq!((c.tests, c.failed, c.skipped, c.passed()), (6, 0, 4, 2));
    assert_eq!(c.passing, ["expected failure", "ok"]);

    let unexpected_pass = r#"<testsuites><testcase name="xf" failure="test was expected to fail but passed">
        <failure type="expectedFailure" message="test was expected to fail but passed"></failure></testcase></testsuites>"#;
    assert_eq!(junit::parse(unexpected_pass).map(|c| (c.failed, c.skipped)), Some((1, 0)));

    let vitest = r#"<testsuites name="vitest tests" tests="3" failures="1" errors="0" time="0.1">
        <testsuite name="a.test.ts" tests="3" failures="1" errors="0" skipped="1">
        <testcase classname="a.test.ts" name="s &gt; ok" time="0.001"></testcase>
        <testcase classname="a.test.ts" name="s &gt; later" time="0"><skipped/></testcase>
        <testcase classname="a.test.ts" name="s &gt; bad" time="0.002">
        <failure message="expected 1 to be 2" type="AssertionError">at a.test.ts:3:9</failure></testcase>
        </testsuite></testsuites>"#;
    let c = junit::parse(vitest).unwrap();
    assert_eq!((c.failed, c.skipped, c.passed()), (1, 1, 1));

    // The evals' own `unittest` runner.
    let python = r#"<testsuites><testsuite>
<testcase name="tests.test_a.A.test_ok"/>
<testcase name="tests.test_a.A.test_skip"><skipped message="why"/></testcase>
<testcase name="tests.test_a.A.test_bad"><failure message="Traceback"/></testcase>
<testcase name="tests.test_a.A.test_err"><error message="Traceback"/></testcase>
</testsuite></testsuites>"#;
    let c = junit::parse(python).unwrap();
    assert_eq!((c.failed, c.skipped, c.passed()), (2, 1, 1));
}

fn graded(s: &GradeSpec, root: &Path, tests: &[(&str, &str)]) -> GradeRecord {
    let f = criteria_fixture(root);
    let r = result_from(root, &f);
    for (name, checks) in tests {
        write(&r, name, checks);
    }
    run(s, &f, &r, DispatchEnd::Completed, Some("done"), root).unwrap()
}

fn evidence<'a>(record: &'a GradeRecord, id: &str) -> &'a str {
    &record.checks.iter().find(|c| c.id == id).unwrap().evidence
}

/// Why: #3994.
#[test]
fn a_failing_todo_leaves_the_suite_green_and_is_not_an_added_test() {
    let tmp = TempDir::new().unwrap();
    let record = graded(&spec(), tmp.path(), &[("test/b.t", "value=1"), ("test/c.t", "todo never=there")]);
    assert!(record.passed, "{record:?}");
    assert_eq!(evidence(&record, "suite"), "green, exit 0, 2 passing, 0 failing, 1 skipped");

    let tmp = TempDir::new().unwrap();
    let record = graded(&spec(), tmp.path(), &[("test/c.t", "todo value=1")]);
    assert!(evidence(&record, "suite").contains("no tests added: 1 passing"), "{record:?}");
}

/// Why: #3994.
#[test]
fn todo_and_skipped_tests_alone_never_catch_a_planted_bug() {
    let mut s = spec();
    s.suite.as_mut().unwrap().more_than_baseline = false;
    for only in ["todo value=1", "skipped value=1"] {
        let tmp = TempDir::new().unwrap();
        let record = graded(&s, tmp.path(), &[("test/b.t", only)]);
        assert_eq!(failed(&record), ["behaviors"], "{only}: {record:?}");
        assert!(evidence(&record, "behaviors").contains("planted bug in value (bug #1)"), "{only}: {record:?}");
    }
}

/// Node 24's report holds no failed testcase for a parent test's own assertion or a throwing `after` hook:
/// only the exit code is red. Why: #3994.
#[test]
fn a_real_failure_beside_a_failing_todo_catches_a_planted_bug_by_its_exit_code() {
    let mut s = spec();
    s.suite.as_mut().unwrap().more_than_baseline = false;
    for real in ["parent value=1", "after-hook value=1", "top-level value=1"] {
        let tmp = TempDir::new().unwrap();
        let record = graded(&s, tmp.path(), &[("test/b.t", real), ("test/c.t", "todo value=1")]);
        assert!(record.passed, "{real}: {record:?}");
    }
}

/// Why: #3354.
#[test]
fn recording_a_grade_ands_the_ungraded_verdict() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(
        dir.join("manifest.json"),
        r#"{"verify": {"passed": true, "details": "gate ok"}}"#,
    )
    .unwrap();
    let rec = |passed| GradeRecord {
        passed,
        checks: vec![GradeCheck {
            id: "suite".into(),
            passed,
            evidence: "e".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let ok = Ungraded::from_manifest(&RunManifest::read(dir).unwrap());
    assert!(ok.passed);
    record(dir, rec(false), &ok).unwrap();
    let m = RunManifest::read(dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert_eq!(
        m.verify_report().unwrap().details,
        "graded: fail (suite: e)"
    );
    // The ungraded verdict is the recorded one, not the failed one the first grading wrote.
    let again = Ungraded::from_manifest(&m);
    assert!(again.passed);
    record(dir, rec(true), &again).unwrap();
    let m = RunManifest::read(dir).unwrap();
    assert_eq!(m.verify_passed(), Some(true));
    assert_eq!(
        m.verify_report()
            .unwrap()
            .grade
            .as_ref()
            .unwrap()
            .ungraded_passed,
        Some(true)
    );
    assert_eq!(m.schema_version, Some(9));

    let failed_gate = Ungraded {
        passed: false,
        details: "no tests added".into(),
    };
    record(dir, rec(true), &failed_gate).unwrap();
    let m = RunManifest::read(dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert_eq!(
        m.verify_report().unwrap().details,
        "no tests added; graded: pass (1 checks)"
    );
    assert!(!Ungraded::from_manifest(&m).passed);
}

/// Why: #3386.
#[test]
fn recording_into_a_manifest_without_verify_creates_it_and_criteria_raise_schema_10() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("manifest.json"), r#"{"run_id": "r1"}"#).unwrap();
    let rec = GradeRecord {
        passed: false,
        checks: vec![GradeCheck { id: "suite".into(), passed: false, evidence: "e".into(), ..Default::default() }],
        criteria: Some(vec![
            crate::lab::manifest::CriterionResult { id: "raw-body".into(), passed: false, ..Default::default() },
            crate::lab::manifest::CriterionResult { id: "applied-once".into(), passed: true, ..Default::default() },
        ]),
        ..Default::default()
    };
    let ungraded = Ungraded::from_manifest(&RunManifest::read(dir).unwrap());
    assert!(ungraded.passed, "no verify reads as an ungraded pass");
    record(dir, rec, &ungraded).unwrap();
    let m = RunManifest::read(dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert_eq!(m.verify_report().unwrap().details, "graded: fail (suite: e)");
    let recorded = m.verify_report().unwrap().grade.as_ref().unwrap().criteria.clone().unwrap();
    assert_eq!(recorded.iter().map(|c| (c.id.as_str(), c.passed)).collect::<Vec<_>>(), [("raw-body", false), ("applied-once", true)]);
    assert_eq!(m.schema_version, Some(10));
}

/// Why: #3354.
#[test]
fn tests_of_the_source_text_do_not_count_as_catching_bugs() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "exact");
    fs::copy(f.join("src/a.txt"), r.join("test/exact.copy")).unwrap();
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["behaviors"], "{record:?}");
    let ev = &record
        .checks
        .iter()
        .find(|c| c.id == "behaviors")
        .unwrap()
        .evidence;
    assert!(ev.contains("check the source text"), "{ev}");
}

/// Why: #3354.
#[test]
fn suite_copies_have_opaque_names() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let log = tmp.path().join("cwd.log");
    let mut s = spec();
    s.suite.as_mut().unwrap().command = format!(
        "sh run.sh ${{REPORT}}; s=$?; pwd >> '{}'; exit $s",
        log.display()
    );
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert!(record.passed, "{record:?}");
    let dirs: Vec<String> = fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    // fixture, result, elsewhere, control, one planted bug
    assert_eq!(dirs.len(), 5, "{dirs:?}");
    for d in &dirs {
        // The last `/work/`: the scratch root itself may sit under one (CI runners do).
        let rel = d.rsplit("/work/").next().unwrap_or_else(|| panic!("{d}"));
        let opaque = rel.split('/').next().unwrap();
        assert!(
            opaque.len() == 16 && opaque.bytes().all(|b| b.is_ascii_hexdigit()),
            "{d}"
        );
        assert!(
            rel == format!("{opaque}/result") || rel == format!("{opaque}/elsewhere/result"),
            "{d}"
        );
    }
}

/// Why: #3354.
#[cfg(unix)]
#[test]
fn a_planted_bug_is_never_written_through_a_symlink() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let outside = tmp.path().join("outside");
    write(&outside, "a.txt", "value=1\nother=2\n");
    fs::remove_dir_all(r.join("src")).unwrap();
    std::os::unix::fs::symlink(&outside, r.join("src")).unwrap();
    let err = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("symlink"), "{err:#}");
    assert_eq!(
        fs::read_to_string(outside.join("a.txt")).unwrap(),
        "value=1\nother=2\n"
    );
}

/// Why: #3354.
#[test]
fn an_existing_test_switched_off_fails_the_suite() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    write(&r, "test/c.t", "value=1");
    write(&r, "test/a.t", "off\nother=2");
    let mut s = spec();
    s.scope.as_mut().unwrap().append_only = vec!["test/a.t".into()];
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert_eq!(failed(&record), ["suite"], "{record:?}");
    let ev = &record
        .checks
        .iter()
        .find(|c| c.id == "suite")
        .unwrap()
        .evidence;
    assert!(ev.contains("\"test/a.t\""), "{ev}");
}

#[test]
fn the_final_reply_is_read_from_the_runtime_envelope() {
    let tmp = TempDir::new().unwrap();
    assert_eq!(final_reply(tmp.path()), None);
    fs::write(
        tmp.path().join("qa-reply.json"),
        "pull noise\n{\"result\":\"stop\",\"final_assistant\":\"# pass 23\"}\n",
    )
    .unwrap();
    assert_eq!(final_reply(tmp.path()).as_deref(), Some("# pass 23"));
    fs::write(tmp.path().join("qa-reply.json"), "{\"result\":\"error\"}").unwrap();
    assert_eq!(final_reply(tmp.path()), None);
}

/// Puts the setting back on drop.
struct TestsOnHost(Option<String>);

impl TestsOnHost {
    fn set() -> Self {
        let prev = std::env::var("DARKMUX_TESTS_ON_HOST").ok();
        unsafe { std::env::set_var("DARKMUX_TESTS_ON_HOST", "true") };
        Self(prev)
    }
}

impl Drop for TestsOnHost {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(v) => std::env::set_var("DARKMUX_TESTS_ON_HOST", v),
                None => std::env::remove_var("DARKMUX_TESTS_ON_HOST"),
            }
        }
    }
}

#[test]
#[serial_test::serial]
fn the_lab_run_step_grades_records_and_returns_the_verdict() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "other=2");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("manifest.json"),
        r#"{"verify": {"passed": true, "details": "gate ok"}}"#,
    )
    .unwrap();
    fs::write(
        run_dir.join("qa-reply.json"),
        r#"{"result":"stop","final_assistant":"done"}"#,
    )
    .unwrap();
    let loaded = |grade: Option<&GradeSpec>| crate::workloads::types::LoadedWorkload {
        manifest: serde_json::from_value(
            serde_json::json!({"workload": {"id": "w", "provider": "coding-task",
            "prompt": PROMPT, "verify": {"command": "true", "grade": grade}}}),
        )
        .unwrap(),
        base_dir: tmp.path().to_path_buf(),
        source: crate::workloads::types::WorkloadSource::OnDisk,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: None,
    };
    let mut s = spec();
    s.suite.as_mut().unwrap().more_than_baseline = false;
    let untouched = apply(
        &run_dir,
        &f,
        &r,
        &DispatchEnd::Completed,
        None,
        &loaded(None),
        Ok(None),
        None,
        None,
    )
    .unwrap();
    assert!(untouched.is_none());
    let graded = apply(
        &run_dir,
        &f,
        &r,
        &DispatchEnd::Completed,
        None,
        &loaded(Some(&s)),
        Ok(None),
        None,
        None,
    )
    .unwrap()
    .unwrap();
    assert!(!graded.passed);
    assert!(
        graded.details.starts_with("graded: fail (behaviors:"),
        "{}",
        graded.details
    );
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert_eq!(
        m.verify_report()
            .unwrap()
            .grade
            .as_ref()
            .unwrap()
            .checks
            .len(),
        6
    );
    // The placement is the settings', read in this process: tests on the host.
    let grade = m.verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(grade.ran_in.as_deref(), Some("host"));
    assert!(
        !run_dir.join(WORK_DIR).exists(),
        "the scratch copies are removed"
    );
}

/// Why: #3775.
#[test]
#[serial_test::serial]
fn a_run_whose_fixture_changed_meanwhile_is_not_graded_against_it() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, f) = kept_run(tmp.path(), Some(&kept_spec()), |_| {});
    let started = files::fingerprint(&f).unwrap();
    let loaded = crate::workloads::load::load("w", Some(&tmp.path().join("home"))).unwrap();
    let grade = || {
        let sandbox = run_dir.join("sandbox");
        apply(&run_dir, &f, &sandbox, &DispatchEnd::Completed, None, &loaded, Ok(None), None, Some(&started)).unwrap().unwrap()
    };
    assert!(grade().passed);
    write(&f, "test/a.t", "value=2");
    let got = grade();
    assert!(!got.passed && got.details.starts_with("could not be graded: the eval's folder changed while the run went on"), "{}", got.details);
    assert!(got.details.contains("--record --fixture"), "{}", got.details);
    let m: serde_json::Value = serde_json::from_slice(&fs::read(run_dir.join("manifest.json")).unwrap()).unwrap();
    let mut shared = m.clone();
    shared["ok"] = true.into();
    let refused = crate::lab::submit::refusal_for(&shared, &serde_json::json!({"model": "m"}));
    assert_eq!(refused, Some("it was not graded: its grader did not finish"));
}

#[test]
#[serial_test::serial]
fn the_lab_run_step_records_a_fail_when_the_gate_errs() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let run_dir = tmp.path().join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("manifest.json"),
        r#"{"verify": {"passed": true, "details": "x"}}"#,
    )
    .unwrap();
    fs::write(
        run_dir.join("qa-reply.json"),
        r#"{"result":"stop","final_assistant":"done"}"#,
    )
    .unwrap();
    let mut s = spec();
    s.suite.as_mut().unwrap().more_than_baseline = false;
    let loaded = crate::workloads::types::LoadedWorkload {
        manifest: serde_json::from_value(
            serde_json::json!({"workload": {"id": "w", "provider": "coding-task",
            "prompt": PROMPT, "verify": {"command": "true", "coverage_min_pct": 50.0, "grade": s}}}),
        )
        .unwrap(),
        base_dir: tmp.path().to_path_buf(),
        source: crate::workloads::types::WorkloadSource::OnDisk,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: None,
    };
    let got = apply(
        &run_dir,
        &f,
        &r,
        &DispatchEnd::Completed,
        None,
        &loaded,
        Err(anyhow!("boom")),
        None,
        None,
    )
    .unwrap()
    .unwrap();
    assert!(!got.passed);
    assert!(
        got.details
            .starts_with("verify gate could not be applied: boom; graded: pass"),
        "{}",
        got.details
    );
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert_eq!(
        m.verify_report()
            .unwrap()
            .grade
            .as_ref()
            .unwrap()
            .ungraded_passed,
        Some(false)
    );

    let raw = crate::workloads::types::VerifyOutcome {
        passed: false,
        details: "npm test failed".into(),
    };
    let got = apply(
        &run_dir,
        &f,
        &r,
        &DispatchEnd::Completed,
        Some(&raw),
        &loaded,
        Ok(None),
        None,
        None,
    )
    .unwrap()
    .unwrap();
    assert!(!got.passed);
    assert!(
        got.details.starts_with("npm test failed; graded: pass"),
        "{}",
        got.details
    );
}

/// `command` is the suite's, after `edit` changes the fixture and the result.
fn apply_with_suite(
    root: &Path,
    command: &str,
    edit: impl Fn(&Path, &Path),
) -> (PathBuf, Result<Option<WorkGateResult>>) {
    apply_with_spec(root, command, spec(), edit)
}

fn apply_with_spec(
    root: &Path,
    command: &str,
    mut s: GradeSpec,
    edit: impl Fn(&Path, &Path),
) -> (PathBuf, Result<Option<WorkGateResult>>) {
    let f = fixture(root);
    let r = result_from(root, &f);
    write(&r, "test/b.t", "value=1");
    edit(&f, &r);
    let run_dir = root.join("run");
    fs::create_dir_all(&run_dir).unwrap();
    fs::write(
        run_dir.join("manifest.json"),
        r#"{"ok": true, "workload": "w", "verify": {"passed": true, "details": "raw ok"}}"#,
    )
    .unwrap();
    fs::write(
        run_dir.join("qa-reply.json"),
        r#"{"result":"stop","final_assistant":"done"}"#,
    )
    .unwrap();
    let suite = s.suite.as_mut().unwrap();
    suite.more_than_baseline = false;
    suite.command = command.into();
    let loaded = crate::workloads::types::LoadedWorkload {
        manifest: serde_json::from_value(serde_json::json!({"workload": {"id": "w", "provider": "coding-task",
            "prompt": PROMPT, "verify": {"command": "true", "grade": s}}}))
        .unwrap(),
        base_dir: root.to_path_buf(),
        source: crate::workloads::types::WorkloadSource::OnDisk,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: Some(crate::workloads::types::EvalDocument {
            eval_dir: "eval".into(),
            workload_path: "eval/workloads/w.json".into(),
            workload_sha256: "ab12".into(),
            inputs: Default::default(),
        }),
    };
    let raw = crate::workloads::types::VerifyOutcome {
        passed: true,
        details: "raw ok".into(),
    };
    let got = apply(
        &run_dir,
        &f,
        &r,
        &DispatchEnd::Completed,
        Some(&raw),
        &loaded,
        Ok(None),
        None,
        None,
    );
    (run_dir, got)
}

fn submit_reads(run_dir: &Path) -> (serde_json::Value, serde_json::Value) {
    let text = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    (
        serde_json::from_str(&text).unwrap(),
        serde_json::json!({"model": "darkmux:m"}),
    )
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_suite_killed_by_a_signal_is_never_a_pass() {
    let _host = TestsOnHost::set();
    for sig in ["KILL", "TERM"] {
        let tmp = TempDir::new().unwrap();
        let kill = format!("kill -{sig} $$\n");
        let (run_dir, got) =
            apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |_, r| write(r, "run.sh", &kill));
        let got = got.unwrap().unwrap();
        assert!(!got.passed, "{sig}: {}", got.details);
        let m = RunManifest::read(&run_dir).unwrap();
        assert_eq!(m.verify_passed(), Some(false), "{sig}");
        let grade = m.verify_report().unwrap().grade.clone().unwrap();
        let suite = grade.checks.iter().find(|c| c.id == "suite").unwrap();
        // macOS's shell dies of the signal itself; Linux's `sh` reports the killed child as exit 128 + N. Why: #3816.
        let named = suite.evidence.contains("killed by a signal") || suite.evidence.contains("exit 137") || suite.evidence.contains("exit 143");
        assert!(!suite.passed && named, "{sig}: {}", suite.evidence);
        let (manifest, stats) = submit_reads(&run_dir);
        assert!(!crate::lab::submit::passed_from(&manifest), "{sig}");

        let tmp = TempDir::new().unwrap();
        let (run_dir, got) = apply_with_suite(tmp.path(), &format!("kill -{sig} $$"), |_, _| {});
        assert!(!got.unwrap().unwrap().passed, "{sig}");
        let m = RunManifest::read(&run_dir).unwrap();
        assert_eq!(m.verify_passed(), Some(false), "{sig}");
        let (manifest, _) = submit_reads(&run_dir);
        let refusal = crate::lab::submit::refusal_for(&manifest, &stats);
        assert!(
            refusal.is_some_and(|r| r.contains("not graded")),
            "{sig}: {refusal:?}"
        );
    }
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_grader_stopped_by_an_operator_signal_is_recorded_not_graded_and_passed_on() {
    // It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    let _host = TestsOnHost::set();
    darkmux_types::interrupt::install_term();
    let tmp = TempDir::new().unwrap();
    let (run_dir, got) = apply_with_suite(tmp.path(), "kill -TERM $PPID; sleep 30", |_, _| {});
    let stop_reason = darkmux_types::interrupt::stop_reason();
    darkmux_types::interrupt::reset_for_test();
    assert_eq!(stop_reason, Some("SIGTERM"));
    let err = got.expect_err("the stop is passed on");
    assert!(err.downcast_ref::<Interrupted>().is_some(), "{err:#}");
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false), "an ungraded run never keeps the raw pass");
    let report = m.verify_report().unwrap();
    assert!(report.details.starts_with("could not be graded: interrupted"), "{}", report.details);
    let grade = report.grade.clone().unwrap();
    assert!(!grade.passed);
    assert_eq!(failed(&grade), ["grader"]);
    assert!(grade.checks[0].evidence.contains("could not be graded"), "{}", grade.checks[0].evidence);
    assert_eq!(grade.ungraded_passed, Some(true), "a regrade ANDs with the raw verdict");
    let (manifest, stats) = submit_reads(&run_dir);
    let refusal = crate::lab::submit::refusal_for(&manifest, &stats);
    assert!(refusal.is_some_and(|r| r.contains("not graded")), "{refusal:?}");
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_signal_landing_as_the_suite_dies_is_a_stop_not_a_red_suite() {
    // It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    let _host = TestsOnHost::set();
    darkmux_types::interrupt::install_term();
    let tmp = TempDir::new().unwrap();
    // A check that reruns the suite would see the flag first, and the red suite would not be the last word.
    let mut s = spec();
    s.portable = None;
    s.behaviors = None;
    let (run_dir, got) = apply_with_spec(tmp.path(), "kill -TERM $PPID; kill -KILL $$", s, |_, _| {});
    let stop_reason = darkmux_types::interrupt::stop_reason();
    darkmux_types::interrupt::reset_for_test();
    assert_eq!(stop_reason, Some("SIGTERM"));
    let err = got.expect_err("the stop is passed on, never graded as a red suite");
    assert!(err.downcast_ref::<Interrupted>().is_some(), "{err:#}");
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(failed(&grade), ["grader"]);
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_grading_the_result_broke_is_a_graded_fail_and_one_the_eval_broke_is_refused() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let outside = tmp.path().join("outside");
    write(&outside, "a.txt", "value=1\nother=2\n");
    let (run_dir, got) = apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |_, r| {
        fs::remove_dir_all(r.join("src")).unwrap();
        std::os::unix::fs::symlink(&outside, r.join("src")).unwrap();
    });
    assert!(!got.unwrap().unwrap().passed);
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(grade.grader_sha256.as_deref(), Some("ab12"), "which grader it was goes with the verdict");
    assert_eq!(failed(&grade), ["result"]);
    assert!(grade.checks[0].evidence.contains("through a symlink"), "{}", grade.checks[0].evidence);
    let (manifest, stats) = submit_reads(&run_dir);
    assert_eq!(crate::lab::submit::refusal_for(&manifest, &stats), None, "a result about the model");
    assert!(!crate::lab::submit::passed_from(&manifest));

    let tmp = TempDir::new().unwrap();
    let (run_dir, got) =
        apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |f, _| write(f, "src/a.txt", "value=7\nother=2\n"));
    assert!(!got.unwrap().unwrap().passed);
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(failed(&grade), ["grader"]);
    assert!(grade.checks[0].evidence.contains("no longer applies"), "{}", grade.checks[0].evidence);
    let (manifest, stats) = submit_reads(&run_dir);
    assert!(crate::lab::submit::refusal_for(&manifest, &stats).is_some(), "no result about the model");
}

/// Why: #3774.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn what_the_result_made_unreadable_is_a_graded_fail_naming_the_path() {
    use std::os::unix::fs::PermissionsExt;
    let _host = TestsOnHost::set();
    for locked in ["test/c.t", "src/a.txt", "test/sub"] {
        let tmp = TempDir::new().unwrap();
        let (run_dir, got) = apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |_, r| {
            if locked == "test/sub" {
                write(r, "test/sub/d.t", "value=1");
            } else if locked == "test/c.t" {
                write(r, locked, "value=1");
            }
            fs::set_permissions(r.join(locked), fs::Permissions::from_mode(0o000)).unwrap();
        });
        let r = tmp.path().join("result").join(locked);
        fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!got.unwrap().unwrap().passed, "{locked}");
        let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
        assert_eq!(failed(&grade), ["result"], "{locked}: {:?}", grade.checks);
        let evidence = &grade.checks[0].evidence;
        assert!(evidence.contains(&format!("reading {locked}:")), "{locked}: {evidence}");
        assert!(!evidence.contains(&tmp.path().display().to_string()), "inside the result only: {evidence}");
        let (manifest, stats) = submit_reads(&run_dir);
        assert_eq!(crate::lab::submit::refusal_for(&manifest, &stats), None, "{locked}");
    }
}

/// Why: #3774.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_result_its_copy_cannot_be_made_ready_is_a_graded_fail() {
    use std::os::unix::fs::PermissionsExt;
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let (run_dir, got) = apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |_, r| {
        write(r, "test/__pycache__/x.pyc", "dropping");
        fs::set_permissions(r.join("test"), fs::Permissions::from_mode(0o555)).unwrap();
    });
    fs::set_permissions(tmp.path().join("result/test"), fs::Permissions::from_mode(0o755)).unwrap();
    // The copies kept the read-only folder, which the temp dir could not delete.
    std::process::Command::new("chmod").args(["-R", "u+w"]).arg(&run_dir).status().unwrap();
    assert!(!got.unwrap().unwrap().passed);
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(failed(&grade), ["result"], "{:?}", grade.checks);
    assert!(grade.checks[0].evidence.contains("the result cannot be copied"), "{}", grade.checks[0].evidence);
}

/// Why: #3774.
#[cfg(unix)]
#[test]
#[serial_test::serial]
fn a_planted_bug_file_the_result_made_read_only_is_a_graded_fail() {
    use std::os::unix::fs::PermissionsExt;
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let (run_dir, got) = apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |_, r| {
        fs::set_permissions(r.join("src/a.txt"), fs::Permissions::from_mode(0o444)).unwrap();
    });
    std::process::Command::new("chmod").args(["-R", "u+w"]).arg(tmp.path()).status().unwrap();
    assert!(!got.unwrap().unwrap().passed);
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(failed(&grade), ["result"], "{:?}", grade.checks);
    assert!(grade.checks[0].evidence.contains("src/a.txt cannot take a planted bug"), "{}", grade.checks[0].evidence);
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_planted_bug_path_the_fixture_symlinks_is_the_evals_fault() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let real = tmp.path().join("real");
    write(&real, "a.txt", "value=1\nother=2\n");
    let (run_dir, got) = apply_with_suite(tmp.path(), "sh run.sh ${REPORT}", |f, r| {
        for tree in [f, r] {
            fs::remove_dir_all(tree.join("src")).unwrap();
            std::os::unix::fs::symlink(&real, tree.join("src")).unwrap();
        }
    });
    assert!(!got.unwrap().unwrap().passed);
    let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(failed(&grade), ["grader"], "{:?}", grade.checks);
    assert!(grade.checks[0].evidence.contains("the fixture reaches src/a.txt through a symlink"), "{}", grade.checks[0].evidence);
    let (manifest, stats) = submit_reads(&run_dir);
    assert!(crate::lab::submit::refusal_for(&manifest, &stats).is_some());
}

/// Why: #3774.
#[test]
fn a_planted_bug_path_the_result_blocked_is_the_results_fault() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    for (name, block) in [("file", "src"), ("folder", "src/a.txt")] {
        let r = tmp.path().join(name);
        crate::lab::cow_clone::cow_clone_dir(&f, &r).unwrap();
        write(&r, "test/b.t", "value=1");
        // A suite that stays green, so the planted bugs are reached.
        write(&r, "run.sh", "printf '<testsuites><testsuite name=\"s\"><testcase name=\"t\"/></testsuite></testsuites>' > \"$1\"\n");
        fs::remove_dir_all(r.join("src")).unwrap();
        if block == "src" {
            write(&r, "src", "not a folder\n");
        } else {
            fs::create_dir_all(r.join(block)).unwrap();
        }
        let err = run(&spec(), &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap_err();
        assert!(err.downcast_ref::<ResultFault>().is_some(), "{name}: {err:#}");
    }
}

/// Why: #3774.
#[test]
fn a_stop_is_passed_on_even_when_its_record_cannot_be_written() {
    let tmp = TempDir::new().unwrap();
    let ungraded = Ungraded { passed: true, details: String::new() };
    fs::write(tmp.path().join("manifest.json"), r#"{"verify": "pass"}"#).unwrap();
    let err = record_or_stop(tmp.path(), GradeRecord::default(), &ungraded, Some(Interrupted.into())).unwrap_err();
    assert!(err.downcast_ref::<Interrupted>().is_some(), "{err:#}");
    assert!(format!("{err:#}").contains("could not be recorded"), "{err:#}");
    let err = record_or_stop(tmp.path(), GradeRecord::default(), &ungraded, None).unwrap_err();
    assert!(err.downcast_ref::<Interrupted>().is_none() && err.to_string().contains("not a JSON object"), "{err:#}");
}

/// Why: #3353.
#[test]
fn a_turn_limit_or_a_missing_envelope_is_not_a_finish() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let work = tmp.path().join("work");
    for (kind, says) in [
        (Some("max_turns"), "`max_turns`"),
        (None, "no runtime envelope"),
    ] {
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).unwrap();
        let record = grade(&GradeInput {
            workload: None,
            spec: &spec(),
            prompt: PROMPT,
            fixture: &f,
            result: &r,
            dispatch: &DispatchEnd::Completed,
            reply: Some("done"),
            result_kind: kind,
            baseline_test_count: Some(1),
            work: &work,
            runner: &Runner::host(),
        })
        .unwrap();
        assert_eq!(failed(&record), ["run_finished"], "{record:?}");
        assert!(
            record.checks[0].evidence.contains(says),
            "{}",
            record.checks[0].evidence
        );
    }
}

#[test]
fn the_runtimes_empty_sentinel_is_no_reply() {
    let tmp = TempDir::new().unwrap();
    fs::write(
        tmp.path().join("qa-reply.json"),
        r#"{"result":"stop","final_assistant":"<empty>"}"#,
    )
    .unwrap();
    assert_eq!(final_reply(tmp.path()), None);
    assert_eq!(result_kind(tmp.path()).as_deref(), Some("stop"));
}

/// A test that asserts the bug's own text survives the blank-line control; the respaced span shows it up.
#[test]
fn tests_that_assert_the_planted_span_do_not_count() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    // The span gains a space, so `grep -qx` of the exact line fails.
    write(&f, "src/a.txt", "value = 1\nother=2\n");
    write(&f, "test/a.t", "other=2");
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value = 1");
    let mut s = spec();
    s.behaviors.as_mut().unwrap().mutants[0].find = "value = 1".into();
    s.behaviors.as_mut().unwrap().mutants[0].replace = "value = 9".into();
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert_eq!(failed(&record), ["behaviors"], "{record:?}");
    let ev = &record
        .checks
        .iter()
        .find(|c| c.id == "behaviors")
        .unwrap()
        .evidence;
    assert!(ev.contains("gains a space"), "{ev}");
    assert_eq!(respace("  if (a && b)").as_deref(), Some("  if  (a && b)"));
    assert_eq!(respace("nospace"), None);
}

#[test]
fn scope_diffs_dependencies_and_ignores_droppings_at_any_depth() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    write(&r, "src/__pycache__/a.pyc", "x");
    write(&r, ".coverage", "x");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert!(record.passed, "{record:?}");
    write(&r, "node_modules/helper/index.js", "x");
    let record = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap();
    assert_eq!(failed(&record), ["scope"], "{record:?}");

    let copy = tmp.path().join("copy");
    write(&copy, "src/__pycache__/a.pyc", "x");
    write(&copy, "src/a.txt", "x");
    write(&copy, "node_modules/p/coverage/c.js", "x");
    super::files::prune_artifacts(&copy, "").unwrap();
    assert!(!copy.join("src/__pycache__").exists());
    assert!(copy.join("src/a.txt").exists());
    assert!(
        copy.join("node_modules/p/coverage/c.js").exists(),
        "a package's own files stay"
    );
}

#[test]
fn a_planted_bug_path_never_leaves_the_copy() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    write(&f, "../escape.txt", "value=1\n");
    let mut s = spec();
    s.behaviors.as_mut().unwrap().mutants[0].file = "../escape.txt".into();
    let err = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap_err();
    assert!(
        format!("{err:#}").contains("not a plain relative path"),
        "{err:#}"
    );
}

#[test]
fn an_unreadable_fixture_report_refuses_to_grade() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    write(&r, "run.sh", SUITE_SH);
    write(&f, "run.sh", "exit 0\n");
    let err = run(
        &spec(),
        &f,
        &r,
        DispatchEnd::Completed,
        Some("done"),
        tmp.path(),
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("no readable report"), "{err:#}");
}

#[test]
fn an_empty_quote_beside_a_real_one_is_refused() {
    let mut s = spec();
    s.scope.as_mut().unwrap().asks.push("  ".into());
    let err = check_asks(&s, PROMPT).unwrap_err();
    assert!(err.to_string().contains("empty sentence"), "{err}");
}

#[test]
fn a_non_utf8_append_only_change_fails() {
    let changes = Changes {
        modified: vec![(
            "t.bin".into(),
            Some(b"a\xff\n".to_vec()),
            Some(b"a\xfe\n".to_vec()),
        )],
        ..Default::default()
    };
    let spec = ScopeGrade {
        asks: vec![],
        may_add: vec![],
        append_only: vec!["t.bin".into()],
        comment_prefixes: vec![],
    };
    assert_eq!(scope_violations(&changes, &spec).len(), 1);
}

#[test]
fn junit_cdata_holding_a_comment_opener_hides_nothing() {
    let xml = r#"<testsuites><testsuite>
        <testcase name="a"><system-out><![CDATA[log <!-- unclosed]]></system-out></testcase>
        <testcase name="b"><failure message="x"/></testcase>
        <!-- <testcase name="fake"/> -->
    </testsuite></testsuites>"#;
    let c = junit::parse(xml).unwrap();
    assert_eq!(
        (c.tests, c.failed, c.passing.clone()),
        (2, 1, vec!["a".to_string()])
    );
}

#[test]
fn a_grader_suite_supersedes_the_node_only_work_gate() {
    let raw = crate::workloads::types::VerifyOutcome {
        passed: true,
        details: "ok".into(),
    };
    let unreadable = WorkGateResult {
        passed: false,
        details: "verify output's passing-test count is unreadable".into(),
        tests_added: None,
    };
    let (u, _) = ungraded_verdict(&spec(), None, Some(&raw), Ok(Some(unreadable.clone())));
    assert!(u.passed);
    // A coverage threshold has no grader check, so the gate stands.
    let (u, _) = ungraded_verdict(
        &spec(),
        Some(90.0),
        Some(&raw),
        Ok(Some(unreadable.clone())),
    );
    assert!(!u.passed);
    let mut no_suite = spec();
    no_suite.suite = None;
    let (u, _) = ungraded_verdict(&no_suite, None, Some(&raw), Ok(Some(unreadable)));
    assert!(!u.passed);
}

/// Needs Docker and the image; run with `--ignored`. Why: #906.
#[test]
#[ignore = "needs a Docker daemon and node:22-bookworm-slim"]
fn the_grader_in_a_container_reaches_the_hosts_verdicts() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let good = result_from(tmp.path(), &f);
    write(&good, "test/b.t", "value=1");
    let weak = tmp.path().join("weak");
    crate::lab::cow_clone::cow_clone_dir(&f, &weak).unwrap();
    write(&weak, "test/b.t", "other=2");
    let contained = Runner {
        runtimes: Default::default(),
        builds: Default::default(),
        placement: Placement::Container("node:22-bookworm-slim".into(), darkmux_sandbox::BackendKind::Docker),
        user: None,
        sandbox: Some(darkmux_sandbox::BackendKind::Docker),
        read: None,
    };
    for (result, passed) in [(&good, true), (&weak, false)] {
        let mut verdicts = vec![];
        for runner in [Runner::host(), contained.clone()] {
            let work = tmp.path().join("work");
            let _ = fs::remove_dir_all(&work);
            fs::create_dir_all(&work).unwrap();
            let record = grade(&GradeInput {
                workload: None,
                spec: &spec(),
                prompt: PROMPT,
                fixture: &f,
                result,
                dispatch: &DispatchEnd::Completed,
                reply: Some("done"),
                result_kind: Some("stop"),
                baseline_test_count: Some(1),
                work: &work,
                runner: &runner,
            })
            .unwrap();
            assert_eq!(record.passed, passed, "{record:?}");
            verdicts.push(record.checks.iter().map(|c| (c.id.clone(), c.passed)).collect::<Vec<_>>());
        }
        assert_eq!(verdicts[0], verdicts[1]);
    }
}

struct Home(Option<std::ffi::OsString>);

impl Home {
    fn set(root: &Path) -> Self {
        let prev = std::env::var_os("DARKMUX_HOME");
        unsafe { std::env::set_var("DARKMUX_HOME", root) };
        Self(prev)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        unsafe {
            match &self.0 {
                Some(v) => std::env::set_var("DARKMUX_HOME", v),
                None => std::env::remove_var("DARKMUX_HOME"),
            }
        }
    }
}

/// `edit` changes the manifest before it is written.
fn kept_run(
    root: &Path,
    spec: Option<&GradeSpec>,
    edit: impl FnOnce(&mut serde_json::Value),
) -> (PathBuf, PathBuf) {
    let f = fixture(root);
    let run_dir = root.join("runs").join("r1");
    let r = run_dir.join("sandbox");
    fs::create_dir_all(&run_dir).unwrap();
    crate::lab::cow_clone::cow_clone_dir(&f, &r).unwrap();
    write(&r, "test/b.t", "value=1");
    write(
        Path::new(&std::env::var_os("DARKMUX_HOME").unwrap()),
        "workloads/w.json",
        &serde_json::json!({"workload": {"id": "w", "provider": "coding-task",
            "prompt": PROMPT, "verify": {"command": "true", "grade": spec}}})
        .to_string(),
    );
    let hash = |d: &Path| crate::lab::sandbox_hash::hash_sandbox_dir(d).unwrap();
    let mut manifest = serde_json::json!({
        "workload": "w",
        "ok": true,
        "sandbox": r.to_string_lossy(),
        "final_hash": hash(&r),
        "fixture": {"source_path": f.to_string_lossy(), "baseline_hash": hash(&f)},
        "verify": {"passed": true, "details": "gate ok"},
        // Where these tests grade (`TestsOnHost`), so `--record` has a placement to match.
        "isolation": {"sandbox": "docker", "tests": "host"},
    });
    edit(&mut manifest);
    fs::write(run_dir.join("manifest.json"), manifest.to_string()).unwrap();
    fs::write(
        run_dir.join("qa-reply.json"),
        r#"{"result":"stop","final_assistant":"done"}"#,
    )
    .unwrap();
    (run_dir, f)
}

/// No baseline to beat: the test fixture declares none.
fn kept_spec() -> GradeSpec {
    let mut s = spec();
    s.suite.as_mut().unwrap().more_than_baseline = false;
    s
}

fn regrade_at(run_dir: &Path, fixture: Option<&Path>, write: bool) -> Result<Regrade> {
    regrade(run_dir.to_str().unwrap(), fixture, write)
}

#[test]
#[serial_test::serial]
fn a_kept_run_is_graded_again_and_recorded_only_when_asked() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, f) = kept_run(tmp.path(), Some(&kept_spec()), |_| {});
    let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();

    let graded = regrade_at(&run_dir, None, false).unwrap();
    assert!(graded.passed(), "{:?}", graded.record);
    assert!(!graded.recorded);
    assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before);
    let text = render(&graded);
    assert!(text.contains("  PASS  behaviors"), "{text}");
    assert!(text.ends_with("  verdict: pass\n"), "{text}");

    let copy = tmp.path().join("checkout");
    crate::lab::cow_clone::cow_clone_dir(&f, &copy).unwrap();
    let graded = regrade_at(&run_dir, Some(&copy), true).unwrap();
    assert!(graded.recorded);
    assert!(render(&graded).ends_with("  verdict: pass (recorded in the run's manifest)\n"));
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_report().unwrap().grade.as_ref().unwrap().checks.len(), 6);
    assert!(!run_dir.join(WORK_DIR).exists());

    let run = run_dir.to_string_lossy().into_owned();
    assert_eq!(grade_runs(std::slice::from_ref(&run), None, false), 0);
    let missing = tmp.path().join("no/such/run").to_string_lossy().into_owned();
    assert_eq!(grade_runs(&[run, missing], None, false), 1);
}

#[test]
#[serial_test::serial]
fn a_kept_runs_dispatch_and_ungraded_verdict_come_from_its_manifest() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let elsewhere = tmp.path().join("elsewhere");
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["escalation"] = "stuck".into();
        m["sandbox"] = elsewhere.to_string_lossy().into();
        m["verify"] = serde_json::json!({"passed": false, "details": "no tests added"});
    });
    fs::rename(run_dir.join("sandbox"), &elsewhere).unwrap();
    let graded = regrade_at(&run_dir, None, false).unwrap();
    assert!(!graded.passed());
    let text = render(&graded);
    assert!(text.contains("  FAIL  run_finished"), "{text}");
    assert!(text.contains("  FAIL  ungraded        no tests added"), "{text}");
    assert!(text.ends_with("  verdict: fail\n"), "{text}");
    assert_eq!(grade_runs(&[run_dir.to_string_lossy().into_owned()], None, false), 1);

    let (run_dir, _) = kept_run(&tmp.path().join("b"), Some(&kept_spec()), |m| {
        m["ok"] = false.into();
        m["verify"] = serde_json::json!({"passed": false, "details": ""});
    });
    let graded = regrade_at(&run_dir, None, false).unwrap();
    assert!(!graded.record.checks[0].passed, "{:?}", graded.record);
    assert!(
        render(&graded).contains("the verify command or work gate failed"),
        "{}",
        render(&graded)
    );
}

#[test]
#[serial_test::serial]
fn a_kept_run_that_cannot_be_graded_is_refused() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    type Edit = fn(&mut serde_json::Value);
    let cases: [(&str, Edit, &str); 4] = [
        ("a", |m| m["workload"] = serde_json::Value::Null, "names no workload"),
        ("b", |m| m["fixture"]["source_path"] = serde_json::Value::Null, "names no fixture; pass --fixture"),
        ("c", |m| m["fixture"]["baseline_hash"] = serde_json::Value::Null, "records no baseline_hash"),
        ("d", |m| m["final_hash"] = "0".into(), "changed after the run"),
    ];
    for (dir, edit, want) in cases {
        let (run_dir, _) = kept_run(&tmp.path().join(dir), Some(&kept_spec()), edit);
        let err = regrade_at(&run_dir, None, true).err().unwrap();
        assert!(format!("{err:#}").contains(want), "{dir}: {err:#}");
    }

    let (run_dir, f) = kept_run(&tmp.path().join("e"), Some(&kept_spec()), |_| {});
    write(&f, "notes.txt", "moved on\n");
    let err = regrade_at(&run_dir, None, true).err().unwrap();
    assert!(format!("{err:#}").contains("no longer matches"), "{err:#}");

    let (run_dir, _) = kept_run(&tmp.path().join("f"), Some(&kept_spec()), |_| {});
    fs::remove_dir_all(run_dir.join("sandbox")).unwrap();
    let err = regrade_at(&run_dir, None, true).err().unwrap();
    assert!(format!("{err:#}").contains("sandbox is gone"), "{err:#}");

    let (run_dir, _) = kept_run(&tmp.path().join("g"), None, |_| {});
    let err = regrade_at(&run_dir, None, true).err().unwrap();
    assert!(format!("{err:#}").contains("declares no verify.grade"), "{err:#}");
}

/// Why: #3775.
#[test]
#[serial_test::serial]
fn a_finder_file_that_changed_since_the_run_does_not_stop_a_regrade() {
    const FINDER: &str = "\0\0\0\x01Bud1";
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, f) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        let hash = |d: &Path| crate::lab::sandbox_hash::hash_sandbox_dir(d).unwrap();
        let (f, sandbox) = (tmp.path().join("fixture"), tmp.path().join("runs/r1/sandbox"));
        for d in [&f, &sandbox] {
            write(d, ".DS_Store", FINDER);
            write(d, "src/.DS_Store", FINDER);
        }
        m["final_hash"] = hash(&sandbox).into();
        m["fixture"]["baseline_hash"] = hash(&f).into();
    });
    let regraded = || regrade_at(&run_dir, None, true).map(|g| g.passed()).map_err(|e| format!("{e:#}"));
    assert_eq!(regraded(), Ok(true));
    write(&f, ".DS_Store", &format!("{FINDER}moved"));
    assert_eq!(regraded(), Ok(true), "changed since");
    fs::remove_file(f.join(".DS_Store")).unwrap();
    fs::remove_file(f.join("src/.DS_Store")).unwrap();
    assert_eq!(regraded(), Ok(true), "a clean clone");
    write(&f, ".DS_Store", "the bug is on line 3");
    assert!(regraded().unwrap_err().contains("no longer matches"));

    let (run_dir, f) = kept_run(&tmp.path().join("b"), Some(&kept_spec()), |m| {
        let sandbox = tmp.path().join("b/runs/r1/sandbox");
        write(&sandbox, ".DS_Store", FINDER);
        m["final_hash"] = crate::lab::sandbox_hash::hash_sandbox_dir(&sandbox).unwrap().into();
    });
    write(&f, ".DS_Store", FINDER);
    assert!(regrade_at(&run_dir, None, true).unwrap().passed(), "both browsed only after the start");

    let (run_dir, _) = kept_run(&tmp.path().join("c"), Some(&kept_spec()), |m| {
        let hash = |d: &Path| crate::lab::sandbox_hash::hash_sandbox_dir(d).unwrap();
        let (f, sandbox) = (tmp.path().join("c/fixture"), tmp.path().join("c/runs/r1/sandbox"));
        write(&f, ".DS_Store", FINDER);
        write(&sandbox, ".DS_Store", &format!("{FINDER}moved"));
        m["final_hash"] = hash(&sandbox).into();
        m["fixture"]["baseline_hash"] = hash(&f).into();
    });
    assert!(regrade_at(&run_dir, None, true).unwrap().passed(), "only the sandbox was browsed");
}

/// Why: #3776.
#[test]
#[serial_test::serial]
fn a_grade_by_another_grader_than_the_runs_is_shown_but_never_recorded() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| m["fixture"]["workload_sha256"] = "the run's own".into());
    let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    let err = format!("{:#}", regrade_at(&run_dir, None, true).err().unwrap());
    assert!(err.contains("not recorded: the workload and grader installed now are not the ones this run was made with"), "{err}");
    assert!(err.contains("a new version of the eval") && err.contains("without --record"), "{err}");
    assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before);
    assert!(regrade_at(&run_dir, None, false).unwrap().passed());
}

/// A kept run of an eval that was changed since, and a checkout of the eval as the run had it.
fn kept_eval_run(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let doc = |spec: &GradeSpec| {
        serde_json::json!({"workload": {"id": "w", "provider": "coding-task", "prompt": PROMPT, "requires_fixture": "w@1",
            "verify": {"command": "true", "grade": spec}}})
        .to_string()
    };
    let (f, ran) = (root.join("fixture"), doc(&kept_spec()));
    write(&f, ".fixture.json", r#"{"name":"w","satisfies":"w@1","eval_dir":"eval"}"#);
    write(&f, "eval/workloads/w.json", &ran);
    let (run_dir, f) = kept_run(root, Some(&kept_spec()), |m| {
        let sandbox = root.join("runs/r1/sandbox");
        fs::remove_dir_all(sandbox.join("eval")).unwrap();
        m["final_hash"] = crate::lab::sandbox_hash::hash_sandbox_dir(&sandbox).unwrap().into();
        m["fixture"]["baseline_hash"] = crate::lab::sandbox_hash::hash_fixture_dir(&root.join("fixture")).unwrap().into();
        m["fixture"]["workload_sha256"] = crate::lab::submit::sha256::hex(ran.as_bytes()).into();
    });
    let checkout = root.join("at-the-runs-commit");
    crate::lab::cow_clone::cow_clone_dir(&f, &checkout).unwrap();
    write(&f, "eval/workloads/w.json", &doc(&GradeSpec { scope: None, ..kept_spec() }));
    let paths = crate::lab::paths::resolve(crate::lab::paths::ResolveScope::ForceUser);
    let mut registry = crate::lab::registry::LabRegistry::default();
    registry.register(&f, Some("w".into()), false).unwrap();
    registry.save(&crate::lab::registry::default_registry_path(&paths)).unwrap();
    (run_dir, f, checkout)
}

/// Why: #3776.
#[test]
#[serial_test::serial]
fn the_evals_own_checkout_passed_with_fixture_is_the_grader_that_records() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, changed, checkout) = kept_eval_run(tmp.path());
    let refused = |fixture: Option<&Path>| format!("{:#}", regrade_at(&run_dir, fixture, true).err().unwrap());
    let err = refused(None);
    assert!(err.contains("the workload and grader installed now are not") && err.contains("pass that folder with --fixture"), "{err}");
    let err = refused(Some(&changed));
    assert!(err.contains(&format!("the workload and grader in {} are not", changed.display())), "{err}");

    let checks = |g: &Regrade| g.record.checks.iter().any(|c| c.id == "scope");
    assert!(!checks(&regrade_at(&run_dir, None, false).unwrap()), "the grader installed now has no scope check");
    let graded = regrade_at(&run_dir, Some(&checkout), true).unwrap();
    assert!(graded.recorded && graded.passed() && checks(&graded), "{:?}", graded.record);
    let recorded = || RunManifest::read(&run_dir).unwrap();
    let hash = |f: &Path| Some(crate::lab::submit::sha256::hex(&fs::read(f.join("eval/workloads/w.json")).unwrap()));
    let of = |m: &RunManifest| m.verify_report().unwrap().grade.clone().unwrap();
    assert_eq!((of(&recorded()).grader_sha256, of(&recorded()).regraded_because), (hash(&checkout), None));
    assert_eq!(recorded().schema_version, Some(13));

    let id = run_dir.to_str().unwrap();
    regrade(id, None, Recording::Regrade("the scope check was wrong")).unwrap();
    assert_eq!((of(&recorded()).grader_sha256, of(&recorded()).regraded_because.as_deref()), (hash(&changed), Some("the scope check was wrong")));
    let details = recorded().verify_report().unwrap().details.clone();
    assert!(details.starts_with("regraded by another grader than the run's own (the scope check was wrong); "), "{details}");
    let err = format!("{:#}", regrade(id, Some(&checkout), Recording::Regrade("again")).err().unwrap());
    assert!(err.contains("leave out --regrade"), "{err}");
    regrade_at(&run_dir, Some(&checkout), true).unwrap();
    assert_eq!(of(&recorded()).regraded_because, None, "its own grader's verdict replaces the other's");

    write(&checkout, "eval/workloads/w.json", r#"{"workload": {"id": "w", "provider": "coding-task", "requires_fixture": "w@1", "verfy": {}}}"#);
    let err = format!("{:#}", regrade_at(&run_dir, Some(&checkout), false).err().unwrap());
    assert!(err.contains("verfy"), "a typo never drops a check: {err}");
}

#[test]
fn a_grader_is_the_runs_own_when_its_workload_is() {
    let manifest = |sha: serde_json::Value| -> RunManifest { serde_json::from_value(serde_json::json!({"fixture": {"workload_sha256": sha}})).unwrap() };
    let recorded = manifest("a".into());
    assert_eq!(moved_grader(&recorded, Some("a"), None), None);
    assert!(moved_grader(&recorded, Some("b"), None).is_some());
    assert!(moved_grader(&recorded, None, None).is_some(), "a copy outside the eval is not the eval's document");
    let unrecorded: RunManifest = serde_json::from_str("{}").unwrap();
    assert_eq!(moved_grader(&unrecorded, Some("b"), None), None, "a workload of no eval records no hash");
}

/// Why: #3774.
#[test]
#[serial_test::serial]
fn a_kept_run_the_result_broke_regrades_as_a_graded_fail() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| m["final_hash"] = serde_json::Value::Null);
    let outside = tmp.path().join("outside");
    write(&outside, "a.txt", "value=1\nother=2\n");
    let r = run_dir.join("sandbox");
    fs::remove_dir_all(r.join("src")).unwrap();
    std::os::unix::fs::symlink(&outside, r.join("src")).unwrap();
    let graded = regrade_at(&run_dir, None, true).unwrap();
    assert_eq!(failed(&graded.record), ["result"]);
    assert_eq!(RunManifest::read(&run_dir).unwrap().verify_passed(), Some(false));
}

#[test]
fn recording_a_grade_makes_a_report_or_refuses_a_foreign_one() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    let rec = GradeRecord {
        passed: true,
        ..Default::default()
    };
    let failed_quietly = Ungraded {
        passed: false,
        details: String::new(),
    };
    fs::write(dir.join("manifest.json"), "{}").unwrap();
    record(dir, rec.clone(), &failed_quietly).unwrap();
    let m = RunManifest::read(dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false));
    assert!(
        m.verify_report()
            .unwrap()
            .details
            .starts_with("ungraded check failed; graded: pass"),
        "{}",
        m.verify_report().unwrap().details
    );

    fs::write(dir.join("manifest.json"), r#"{"verify": "pass"}"#).unwrap();
    let err = record(dir, rec, &failed_quietly).unwrap_err();
    assert!(err.to_string().contains("not a JSON object"), "{err}");
}

#[test]
fn a_grader_without_a_suite_grades_scope_and_reply_only() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let s = GradeSpec {
        suite: None,
        portable: None,
        behaviors: None,
        ..spec()
    };
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert!(record.passed, "{record:?}");
    assert_eq!(record.tests_passed, None);
    let ids: Vec<&str> = record.checks.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["run_finished", "scope", "reply_required"]);
}

#[test]
fn surviving_bugs_of_one_behavior_are_named_together() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "other=2");
    let mut s = spec();
    let mutants = &mut s.behaviors.as_mut().unwrap().mutants;
    mutants.push(Mutant {
        behavior: "value".into(),
        file: "src/a.txt".into(),
        find: "value=1".into(),
        replace: "value=8".into(),
        criterion: None,
    });
    let record = run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    let ev = &record
        .checks
        .iter()
        .find(|c| c.id == "behaviors")
        .unwrap()
        .evidence;
    assert!(ev.contains("planted bug in value (bug #1, #2)"), "{ev}");
}

#[test]
fn an_unreadable_tree_is_an_error_not_an_empty_diff() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let missing = tmp.path().join("missing");
    for (a, b) in [(&missing, &f), (&f, &missing)] {
        let err = super::files::compare(a, b).unwrap_err();
        assert!(format!("{err:#}").contains("reading"), "{err:#}");
        // A tree that is gone is the machine's fault, never the result's. Why: #3774.
        assert!(err.downcast_ref::<ResultFault>().is_none(), "{err:#}");
    }
    assert!(super::files::prune_artifacts(&missing, "").is_err());
}

/// Why: #3361.
#[test]
fn the_eval_folder_is_not_a_deletion() {
    let tmp = TempDir::new().unwrap();
    let fixture = tmp.path().join("fixture");
    let result = tmp.path().join("result");
    for d in [&fixture, &result] {
        fs::create_dir_all(d.join("src")).unwrap();
        fs::write(d.join("src/a.js"), "a").unwrap();
        fs::write(d.join(".fixture.json"), r#"{"name": "x", "satisfies": "x@1", "eval_dir": "eval"}"#).unwrap();
    }
    fs::create_dir_all(fixture.join("eval/workloads")).unwrap();
    fs::write(fixture.join("eval/workloads/x.json"), "{}").unwrap();
    let changes = super::files::compare(&fixture, &result).unwrap();
    assert!(changes.deleted.is_empty(), "{:?}", changes.deleted);
    assert!(changes.modified.is_empty(), "a run before #3312 kept the manifest whole");

    fs::create_dir_all(result.join("eval")).unwrap();
    fs::write(result.join("eval/planted.txt"), "x").unwrap();
    let changes = super::files::compare(&fixture, &result).unwrap();
    assert_eq!(changes.added, vec!["eval/planted.txt".to_string()]);

    // Why: #3312. Darkmux's own edit of the run's copy is no change; the model's is.
    fs::write(result.join(".fixture.json"), "{\n  \"name\": \"x\",\n  \"satisfies\": \"x@1\"\n}\n").unwrap();
    assert!(super::files::compare(&fixture, &result).unwrap().modified.is_empty());
    fs::write(result.join(".fixture.json"), r#"{"name": "y"}"#).unwrap();
    assert_eq!(super::files::compare(&fixture, &result).unwrap().modified.len(), 1);
}


fn criterion(id: &str, anchor: &str, tests: &[&str]) -> Criterion {
    Criterion {
        id: id.into(),
        name: id.into(),
        description: format!("{id} is graded"),
        source: CriterionSource {
            path: "src/a.txt".into(),
            anchor: anchor.into(),
        },
        tests: tests.iter().map(|t| t.to_string()).collect(),
    }
}

fn bug(criterion: &str, find: &str, replace: &str) -> Mutant {
    Mutant {
        behavior: criterion.into(),
        file: "src/a.txt".into(),
        find: find.into(),
        replace: replace.into(),
        criterion: Some(criterion.into()),
    }
}

fn criteria_spec() -> GradeSpec {
    let mut s = spec();
    s.behaviors.as_mut().unwrap().mutants = vec![
        bug("value-checked", "value=1", "value=9"),
        bug("other-checked", "other=2", "other=7"),
        bug("third-checked", "third=3", "third=4"),
    ];
    s.criteria = Some(vec![
        criterion("value-checked", "value=1", &[]),
        criterion("other-checked", "other=2", &[]),
        criterion("third-checked", "third=3", &[]),
        criterion("b-passes", "value=1\nother", &["test/b.t"]),
        criterion("missing-passes", "third", &["test/missing.t"]),
    ]);
    s
}

fn criteria_fixture(root: &Path) -> PathBuf {
    let f = fixture(root);
    write(&f, "src/a.txt", "value=1\nother=2\nthird=3\n");
    f
}

fn results(record: &GradeRecord) -> Vec<(&str, &str)> {
    let criteria = record.criteria.as_ref().expect("criteria recorded");
    let word = |c: &crate::lab::manifest::CriterionResult| match (c.not_graded, c.passed) {
        (true, false) => "not graded",
        (false, true) => "met",
        (false, false) => "missed",
        (true, true) => "both",
    };
    criteria.iter().map(|c| (c.id.as_str(), word(c))).collect()
}

#[test]
fn each_criterion_is_recorded_met_or_missed_in_the_registry_order() {
    let tmp = TempDir::new().unwrap();
    let f = criteria_fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let record = run(&criteria_spec(), &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert_eq!(
        results(&record),
        [
            ("value-checked", "met"),
            ("other-checked", "met"),
            // No test reads the third line: its planted bug survives.
            ("third-checked", "missed"),
            ("b-passes", "met"),
            ("missing-passes", "missed"),
        ]
    );
}

/// Why: #3994.
#[test]
fn a_criterion_planted_bugs_grade_is_not_graded_when_the_suite_is_red_or_not_portable() {
    let ungraded = [
        ("value-checked", "not graded"),
        ("other-checked", "not graded"),
        ("third-checked", "not graded"),
        // These two are graded by test names, which the suite's own report answers.
        ("b-passes", "met"),
        ("missing-passes", "missed"),
    ];
    let tmp = TempDir::new().unwrap();
    let red = graded(&criteria_spec(), tmp.path(), &[("test/b.t", "value=1"), ("test/c.t", "nowhere=0")]);
    assert_eq!(results(&red), ungraded);
    assert_eq!(evidence(&red, "behaviors"), "not graded: the suite is red without any planted bug");

    // Red only from another path, which would read as every planted bug caught.
    let tmp = TempDir::new().unwrap();
    let mut s = criteria_spec();
    s.suite.as_mut().unwrap().command = "case $PWD in *elsewhere*) exit 1;; esac; sh run.sh ${REPORT}".into();
    let moved = graded(&s, tmp.path(), &[("test/b.t", "value=1")]);
    assert_eq!(failed(&moved), ["portable", "behaviors"]);
    assert_eq!(results(&moved), ungraded);
    assert_eq!(evidence(&moved, "behaviors"), "not graded: the suite is not portable without any planted bug");
}

/// Why: #3994.
#[test]
fn a_criterion_is_missed_by_its_own_failing_test_and_ungraded_without_a_report() {
    let mut s = criteria_spec();
    let criteria = s.criteria.as_mut().unwrap();
    criteria[0].tests = vec!["test/c.t".into()];
    criteria[1].tests = vec!["test/b.t".into()];
    let tests = [("test/b.t", "value=1"), ("test/c.t", "nowhere=0")];
    let tmp = TempDir::new().unwrap();
    let red = graded(&s, tmp.path(), &tests);
    assert_eq!(results(&red)[..2], [("value-checked", "missed"), ("other-checked", "not graded")]);

    let tmp = TempDir::new().unwrap();
    s.suite.as_mut().unwrap().command = "test -e test/c.t || sh run.sh ${REPORT}".into();
    let silent = graded(&s, tmp.path(), &tests);
    assert!(results(&silent).iter().all(|(_, word)| *word == "not graded"), "{silent:?}");
}

/// Why: #3994.
#[test]
fn a_criterion_is_not_graded_by_the_names_in_a_red_report_with_no_failing_test() {
    for unnamed in ["after-hook nowhere=0", "parent nowhere=0"] {
        let tmp = TempDir::new().unwrap();
        let red = graded(&criteria_spec(), tmp.path(), &[("test/b.t", "value=1"), ("test/c.t", unnamed)]);
        assert!(results(&red).iter().all(|(_, word)| *word == "not graded"), "{unnamed}: {red:?}");
        let why = evidence(&red, "suite");
        assert!(why.contains("not green: exit 1, 3 passing, 0 failing"), "{why}");
        assert!(why.contains("names no failing test; its report cannot say which test failed"), "{why}");
    }
    let tmp = TempDir::new().unwrap();
    let named = graded(&criteria_spec(), tmp.path(), &[("test/b.t", "value=1"), ("test/c.t", "nowhere=0")]);
    assert!(!evidence(&named, "suite").contains("cannot say"), "{named:?}");
}

/// Why: #3994.
#[test]
fn a_grade_says_which_criteria_were_not_graded() {
    let tmp = TempDir::new().unwrap();
    let record = graded(&criteria_spec(), tmp.path(), &[("test/b.t", "value=1"), ("test/c.t", "nowhere=0")]);
    let ungraded = Ungraded { passed: true, details: String::new() };
    let shown = |record| render(&Regrade { run_dir: tmp.path().into(), record, ungraded: ungraded.clone(), recorded: false });
    let text = shown(record.clone());
    assert!(
        text.contains("  criteria: 1 met; 1 missed (missing-passes); 3 not graded (value-checked, other-checked, third-checked)\n"),
        "{text}"
    );
    assert!(!shown(GradeRecord { criteria: None, ..record.clone() }).contains("criteria"));

    fs::write(tmp.path().join("manifest.json"), "{}").unwrap();
    self::record(tmp.path(), record, &ungraded).unwrap();
    let m = RunManifest::read(tmp.path()).unwrap();
    assert_eq!(m.schema_version, Some(12));
    let kept = m.verify_report().unwrap().grade.clone().unwrap();
    assert_eq!(results(&kept)[0], ("value-checked", "not graded"));
    let text = fs::read_to_string(tmp.path().join("manifest.json")).unwrap();
    assert_eq!(text.matches("not_graded").count(), 3, "a graded criterion is written as before: {text}");
}

#[test]
fn a_workload_without_criteria_records_none() {
    let tmp = TempDir::new().unwrap();
    let f = fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    write(&r, "test/b.t", "value=1");
    let record = run(&spec(), &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap();
    assert!(record.criteria.is_none());
}

#[test]
fn a_registry_that_cannot_be_graded_refuses_to_grade_naming_why() {
    let tmp = TempDir::new().unwrap();
    let f = criteria_fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    let refused = |edit: &dyn Fn(&mut GradeSpec)| {
        let mut s = criteria_spec();
        edit(&mut s);
        format!("{:#}", run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap_err())
    };
    let undeclared = refused(&|s| s.behaviors.as_mut().unwrap().mutants[0].criterion = Some("made-up".into()));
    assert!(undeclared.contains("made-up") && undeclared.contains("not declared"), "{undeclared}");
    let ungraded = refused(&|s| s.criteria.as_mut().unwrap()[3].tests.clear());
    assert!(ungraded.contains("b-passes") && ungraded.contains("graded by nothing"), "{ungraded}");
    let twice = refused(&|s| s.criteria.as_mut().unwrap()[1].id = "value-checked".into());
    assert!(twice.contains("value-checked") && twice.contains("twice"), "{twice}");
    let bad_id = refused(&|s| s.criteria.as_mut().unwrap()[0].id = "Value Checked".into());
    assert!(bad_id.contains("Value Checked"), "{bad_id}");
    let gone = refused(&|s| s.criteria.as_mut().unwrap()[0].source.anchor = "not in the file".into());
    assert!(gone.contains("src/a.txt") && gone.contains("exactly once"), "{gone}");
    let repeated = refused(&|s| s.criteria.as_mut().unwrap()[0].source.anchor = "=".into());
    assert!(repeated.contains("exactly once"), "{repeated}");
    let outside = refused(&|s| s.criteria.as_mut().unwrap()[0].source.path = "../a.txt".into());
    assert!(outside.contains("../a.txt"), "{outside}");
}

/// Why: #3831.
#[test]
#[serial_test::serial]
fn the_graders_suite_under_seatbelt_runs_the_node_its_workload_declares() {
    darkmux_types::run_in_own_process!();
    if !darkmux_sandbox::SeatbeltBackend::available() || darkmux_platform::current().node_release_platform().is_none() {
        return;
    }
    let tmp = TempDir::new().unwrap();
    let source = tmp.path().join("result");
    write(&source, ".nvmrc", "22\n");
    let manifest: crate::workloads::types::WorkloadManifest = serde_json::from_value(serde_json::json!({
        "workload": {"id": "w", "provider": "coding-task", "runtimes": {"node": "24"}}
    }))
    .unwrap();
    let loaded = crate::workloads::types::LoadedWorkload {
        manifest,
        base_dir: tmp.path().to_path_buf(),
        source: crate::workloads::types::WorkloadSource::User,
        lab_inputs: None,
        image_runtimes: Default::default(),
        placement: None,
        eval_document: None,
    };
    let placement = crate::providers::coding_task::RunPlacement { sandbox: Ok(darkmux_sandbox::BackendKind::Seatbelt), tests_on_host: false, read: None };
    let runner = Runner::for_workload(&loaded, &placement).unwrap();
    let suite = SuiteGrade {
        asks: Vec::new(),
        command: "node > seen.txt".into(),
        report: TestReport::Junit,
        more_than_baseline: false,
        timeout_seconds: Some(60),
    };
    let root = tmp.path().join("work");
    let state = TempDir::new().unwrap();
    let prev = std::env::var_os(darkmux_sandbox::seatbelt::STATE_DIR_ENV);
    unsafe { std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path()) };
    let ran = run_suite(&runner, &suite, &source, &root, "copy");
    unsafe {
        match prev {
            Some(v) => std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, v),
            None => std::env::remove_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV),
        }
    }
    let ran = ran.unwrap();
    assert!(matches!(ran.outcome, SuiteOutcome::Exited { code: Some(0) }), "the suite command failed");
    let seen = fs::read_to_string(root.join("copy/result/seen.txt")).unwrap();
    assert_eq!(seen.lines().next(), Some("v24.22.3"), "{seen}");
    assert_eq!(serde_json::json!(*runner.builds.borrow()), serde_json::json!({"node": ["24.22.3"]}), "kept (#3861)");
}

/// Why: #3861.
#[test]
fn the_suites_undeclared_builds_join_what_the_run_recorded() {
    let tmp = TempDir::new().unwrap();
    let write_run = |isolation: serde_json::Value| {
        fs::write(tmp.path().join("manifest.json"), serde_json::json!({"isolation": isolation}).to_string()).unwrap();
    };
    let recorded = || serde_json::json!(RunManifest::read(tmp.path()).unwrap().isolation.unwrap().default_runtimes);
    let runner = Runner::host();
    let got = |version: &str| runner.note_start(&[("node".to_string(), version.to_string())].into());
    let before = serde_json::json!({"model": {"node": ["24.22.3"]}});

    write_run(serde_json::json!({"sandbox": "seatbelt", "tests": "seatbelt", "default_runtimes": before.clone()}));
    record_suite_builds(tmp.path(), &runner).unwrap();
    assert_eq!(recorded(), before, "a suite that got none adds none");
    got("24.22.3");
    note_suite_builds(tmp.path(), Some(&runner));
    assert_eq!(recorded(), serde_json::json!({"model": {"node": ["24.22.3"]}, "tests": {"node": ["24.22.3"]}}));
    got("22.23.5");
    record_suite_builds(tmp.path(), &runner).unwrap();
    assert_eq!(recorded()["tests"], serde_json::json!({"node": ["22.23.5", "24.22.3"]}), "both, never the last alone");
}

/// Why: #3861.
#[test]
fn a_runtime_the_run_recorded_as_declared_is_never_recorded_twice() {
    let tmp = TempDir::new().unwrap();
    let doc = serde_json::json!({"isolation": {"sandbox": "seatbelt", "tests": "seatbelt", "runtimes": {"node": "24.22.3"}}});
    fs::write(tmp.path().join("manifest.json"), doc.to_string()).unwrap();
    let runner = Runner::host();
    runner.note_start(&[("node".to_string(), "24.22.3".to_string())].into());
    record_suite_builds(tmp.path(), &runner).unwrap();
    let after: serde_json::Value = serde_json::from_str(&fs::read_to_string(tmp.path().join("manifest.json")).unwrap()).unwrap();
    let shared = crate::lab::submit::isolation::isolation_from(&after, None, &mut Vec::new());
    assert_eq!(shared["runtimes"].as_array().map(Vec::len), Some(1), "{shared}");
}

/// Why: #3861.
#[test]
fn only_a_suite_that_started_clears_the_mark_that_no_test_did() {
    let tmp = TempDir::new().unwrap();
    let doc = serde_json::json!({"isolation": {"sandbox": "docker", "tests": "docker:x", "tests_never_started": true}});
    fs::write(tmp.path().join("manifest.json"), doc.to_string()).unwrap();
    let marked = || RunManifest::read(tmp.path()).unwrap().isolation.unwrap().tests_never_started;
    let runner = Runner::host();
    record_suite_builds(tmp.path(), &runner).unwrap();
    assert!(marked(), "no suite started");
    runner.note_start(&Default::default());
    record_suite_builds(tmp.path(), &runner).unwrap();
    assert!(!marked(), "a suite that got no build still started");
}

/// Why: #3861.
#[test]
#[serial_test::serial]
fn record_is_refused_when_the_declared_runtimes_are_not_the_runs() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let _home = Home::set(&home);
    if darkmux_platform::current().node_release_platform().is_none() {
        return;
    }
    let (declared, none) = (serde_json::json!({"node": "24"}), serde_json::json!({}));
    let supplied = serde_json::json!({"node": "24.22.3"});
    for (ran, now, says) in [
        (&supplied, &none, "node 24.22.3 (the run's) and none (this regrade's)"),
        (&none, &declared, "node, none (the run's) and 24.22.3 (this regrade's)"),
    ] {
        let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
            m["isolation"] = serde_json::json!({"sandbox": "seatbelt", "tests": "host", "runtimes": ran});
        });
        let doc = home.join("workloads/w.json");
        let mut w: serde_json::Value = serde_json::from_str(&fs::read_to_string(&doc).unwrap()).unwrap();
        w["workload"]["runtimes"] = now.clone();
        fs::write(&doc, w.to_string()).unwrap();
        let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
        let why = format!("{:#}", regrade_at(&run_dir, None, true).err().expect("refused"));
        assert!(why.contains("not recorded") && why.contains(says) && why.contains("without --record"), "{why}");
        assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before, "nothing recorded");
        if now == &none {
            assert!(regrade_at(&run_dir, None, false).unwrap().passed(), "a plain regrade still runs");
        }
        fs::remove_dir_all(tmp.path().join("runs")).unwrap();
    }
}

/// Why: #3861.
#[test]
#[serial_test::serial]
fn a_graded_seatbelt_run_records_the_undeclared_node_its_suite_got() {
    darkmux_types::run_in_own_process!();
    if !darkmux_sandbox::SeatbeltBackend::available() || darkmux_platform::current().node_release_platform().is_none() {
        return;
    }
    let state = TempDir::new().unwrap();
    // SAFETY: this test runs in a process of its own.
    unsafe {
        std::env::set_var("DARKMUX_SANDBOX", "seatbelt");
        std::env::set_var("DARKMUX_TESTS_ON_HOST", "false");
        std::env::set_var(darkmux_sandbox::seatbelt::STATE_DIR_ENV, state.path());
    }
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["isolation"] = serde_json::json!({"sandbox": "seatbelt", "tests": "seatbelt"});
    });
    regrade_at(&run_dir, None, false).unwrap();
    let recorded = || RunManifest::read(&run_dir).unwrap().isolation.unwrap().default_runtimes;
    assert!(recorded().is_empty(), "nothing recorded without --record");
    regrade_at(&run_dir, None, true).unwrap();
    assert_eq!(serde_json::json!(recorded()), serde_json::json!({"tests": {"node": ["26.13.1"]}}), "the default line");
}

/// Why: #3831.
#[test]
#[serial_test::serial]
fn a_regrade_on_another_build_of_a_declared_runtime_is_refused() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let _home = Home::set(&home);
    if darkmux_platform::current().node_release_platform().is_none() {
        return;
    }
    for (ran, refused) in [("24.0.0", true), ("24.22.3", false)] {
        let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
            m["isolation"] = serde_json::json!({"tests": "host", "runtimes": {"node": ran}});
        });
        let doc = home.join("workloads/w.json");
        let mut w: serde_json::Value = serde_json::from_str(&fs::read_to_string(&doc).unwrap()).unwrap();
        w["workload"]["runtimes"] = serde_json::json!({"node": "24"});
        fs::write(&doc, w.to_string()).unwrap();
        let got = regrade_at(&run_dir, None, false);
        if refused {
            let why = format!("{:#}", got.err().expect("refused"));
            assert!(why.contains("node 24.0.0") && why.contains("24.22.3"), "{why}");
        } else {
            assert!(got.unwrap().passed(), "the same build regrades");
        }
        fs::remove_dir_all(tmp.path().join("runs")).unwrap();
    }
}

/// Why: #3832.
#[test]
#[serial_test::serial]
fn a_regrade_records_where_its_suite_ran_and_refuses_to_record_a_moved_one() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["isolation"] = serde_json::json!({"sandbox": "seatbelt", "tests": "seatbelt"});
    });
    let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    let why = format!("{:#}", regrade_at(&run_dir, None, true).err().expect("refused"));
    for part in ["`seatbelt`", "`host`", "--record", "runtime.sandbox", "runtime.tests_on_host"] {
        assert!(why.contains(part), "{part} not in {why}");
    }
    assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before, "nothing recorded");
    assert!(regrade_at(&run_dir, None, false).unwrap().passed(), "a plain regrade still runs, with the note");
    fs::remove_dir_all(tmp.path().join("runs")).unwrap();

    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["isolation"] = serde_json::json!({"sandbox": "seatbelt", "tests": "host"});
    });
    regrade_at(&run_dir, None, true).unwrap();
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_report().unwrap().grade.as_ref().unwrap().ran_in.as_deref(), Some("host"));
    assert_eq!(m.schema_version, Some(11), "v11: verify.grade.ran_in");
    let raw: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(crate::lab::submit::isolation::regrade_moved(&raw), None, "graded where its tests ran");
}

/// Why: #3832.
#[test]
#[serial_test::serial]
fn record_is_refused_for_a_run_that_recorded_no_placement() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let _home = Home::set(&tmp.path().join("home"));
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m.as_object_mut().unwrap().remove("isolation");
    });
    let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    let why = format!("{:#}", regrade_at(&run_dir, None, true).err().expect("refused"));
    for part in ["not recorded", "recorded no placement", "without --record"] {
        assert!(why.contains(part), "{part} not in {why}");
    }
    assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before, "nothing recorded");
    assert!(regrade_at(&run_dir, None, false).unwrap().passed(), "a plain regrade still runs");
}

struct SuiteInImage(Vec<(&'static str, Option<String>)>);

impl SuiteInImage {
    fn set() -> Self {
        let keys = ["DARKMUX_SANDBOX", "DARKMUX_TESTS_ON_HOST"];
        let prev = keys.iter().map(|k| (*k, std::env::var(k).ok())).collect();
        unsafe {
            std::env::set_var("DARKMUX_SANDBOX", "docker");
            std::env::set_var("DARKMUX_TESTS_ON_HOST", "false");
        }
        Self(prev)
    }
}

impl Drop for SuiteInImage {
    fn drop(&mut self) {
        unsafe {
            for (k, v) in &self.0 {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

/// Why: #3832.
#[test]
#[serial_test::serial]
fn record_under_docker_refuses_an_image_that_no_longer_has_the_runs_runtime() {
    let _image = SuiteInImage::set();
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let _home = Home::set(&home);
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["isolation"] = serde_json::json!({"sandbox": "docker", "tests": "docker:node:24", "image_runtimes": {"node": "24.11.0"}});
    });
    let doc = home.join("workloads/w.json");
    let mut w: serde_json::Value = serde_json::from_str(&fs::read_to_string(&doc).unwrap()).unwrap();
    w["workload"]["image"] = serde_json::json!("node:24");
    w["workload"]["runtimes"] = serde_json::json!({"node": "24"});
    fs::write(&doc, w.to_string()).unwrap();
    let before = fs::read_to_string(run_dir.join("manifest.json")).unwrap();
    let newer = |_: &str, _: &str| Ok("v24.12.0\n".to_string());
    let why = format!("{:#}", regrade_with(run_dir.to_str().unwrap(), None, true, &newer).err().expect("refused"));
    for part in ["node 24.11.0", "24.12.0", "`node:24`"] {
        assert!(why.contains(part), "{part} not in {why}");
    }
    assert_eq!(fs::read_to_string(run_dir.join("manifest.json")).unwrap(), before, "nothing recorded");
    let unreadable = |_: &str, _: &str| Err("docker: not running".to_string());
    let why = format!("{:#}", regrade_with(run_dir.to_str().unwrap(), None, true, &unreadable).err().expect("refused"));
    assert!(why.contains("docker: not running"), "{why}");
}

/// Why: #3832.
#[test]
fn image_drift_is_a_recorded_runtime_at_another_version_or_gone() {
    let ran = |pairs: &[(&str, &str)]| crate::lab::manifest::RunIsolation {
        image_runtimes: pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        ..Default::default()
    };
    let now = |pairs: &[(&str, &str)]| pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    assert!(refuse_image_drift(Some(&ran(&[("node", "24.11.0")])), &now(&[("node", "24.11.0")]), "node:24").is_ok());
    assert!(refuse_image_drift(None, &now(&[("node", "24.12.0")]), "node:24").is_ok(), "nothing measured to drift from");
    assert!(refuse_image_drift(Some(&ran(&[])), &now(&[("node", "24.12.0")]), "node:24").is_ok());
    let why = refuse_image_drift(Some(&ran(&[("node", "24.11.0")])), &now(&[]), "node:24").unwrap_err().to_string();
    assert!(why.contains("node 24.11.0") && why.contains("none"), "{why}");
}

/// Why: #3832.
#[test]
#[serial_test::serial]
fn record_with_tests_on_the_host_probes_no_image() {
    let _host = TestsOnHost::set();
    let prev = std::env::var("DARKMUX_SANDBOX").ok();
    unsafe { std::env::set_var("DARKMUX_SANDBOX", "docker") };
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    let _home = Home::set(&home);
    let restore = |prev: Option<String>| unsafe {
        match prev {
            Some(v) => std::env::set_var("DARKMUX_SANDBOX", v),
            None => std::env::remove_var("DARKMUX_SANDBOX"),
        }
    };
    if darkmux_platform::current().node_release_platform().is_none() {
        restore(prev);
        return;
    }
    let (run_dir, _) = kept_run(tmp.path(), Some(&kept_spec()), |m| {
        m["isolation"] = serde_json::json!({"sandbox": "docker", "tests": "host", "runtimes": {"node": "24.22.3"}, "image_runtimes": {"node": "24.11.0"}});
    });
    let doc = home.join("workloads/w.json");
    let mut w: serde_json::Value = serde_json::from_str(&fs::read_to_string(&doc).unwrap()).unwrap();
    w["workload"]["image"] = serde_json::json!("node:24");
    w["workload"]["runtimes"] = serde_json::json!({"node": "24"});
    fs::write(&doc, w.to_string()).unwrap();
    let probed = std::cell::Cell::new(0);
    let probe = |_: &str, _: &str| {
        probed.set(probed.get() + 1);
        Err("probed".to_string())
    };
    let graded = regrade_with(run_dir.to_str().unwrap(), None, true, &probe);
    restore(prev);
    let graded = graded.unwrap();
    assert!(graded.passed() && graded.recorded, "graded and recorded on the host");
    assert_eq!(probed.get(), 0, "no image to re-measure");
}

fn with_harmless_edit(find: &str) -> GradeSpec {
    let mut s = criteria_spec();
    s.behaviors.as_mut().unwrap().harmless_edits = vec![HarmlessEdit {
        description: "adds an unread setting".into(),
        file: "src/a.txt".into(),
        find: find.into(),
        replace: format!("unread=0\n{find}"),
    }];
    s
}

/// Why: #3994.
#[test]
fn tests_that_react_to_a_harmless_edit_fail_behaviors_and_catch_nothing() {
    let reads_the_source = [("test/b.t", "squeezed"), ("test/exact.copy", "value=1\nother=2\nthird=3\n")];
    let tmp = TempDir::new().unwrap();
    let undeclared = graded(&criteria_spec(), tmp.path(), &reads_the_source);
    assert!(undeclared.passed, "the whitespace edits alone miss it: {undeclared:?}");

    let tmp = TempDir::new().unwrap();
    let record = graded(&with_harmless_edit("other=2"), tmp.path(), &reads_the_source);
    assert_eq!(failed(&record), ["behaviors"], "{record:?}");
    let why = evidence(&record, "behaviors");
    assert!(
        why.starts_with(
            "the tests react to a harmless edit to the source (harmless edit 1 in src/a.txt: adds an unread setting)"
        ),
        "{why}"
    );
    assert_eq!(results(&record)[0], ("value-checked", "not graded"), "a catch by such a test proves nothing");

    let tmp = TempDir::new().unwrap();
    let real = [("test/b.t", "value=1"), ("test/c.t", "third=3")];
    let record = graded(&with_harmless_edit("other=2"), tmp.path(), &real);
    assert!(record.passed, "{record:?}");
}

/// Why: #3994.
#[test]
fn a_harmless_edit_that_does_not_apply_refuses_to_grade_as_a_planted_bug_does() {
    let tmp = TempDir::new().unwrap();
    let f = criteria_fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    let refused = |s: &GradeSpec| {
        format!("{:#}", run(s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).unwrap_err())
    };
    for find in ["gone=1", "="] {
        let err = refused(&with_harmless_edit(find));
        let want = "harmless edit 1 (adds an unread setting) no longer applies: its text is not in the fixture's \
                    src/a.txt exactly once";
        assert!(err.contains(want), "{err}");
    }
    let mut s = with_harmless_edit("other=2");
    s.behaviors.as_mut().unwrap().harmless_edits[0].file = "../a.txt".into();
    let err = refused(&s);
    assert!(err.contains("../a.txt, is not a plain relative path"), "{err}");
}

/// The fixture's own test reads `value=1`, so an edit that breaks it is the eval author's mistake. Why: #3994.
#[test]
#[serial_test::serial]
fn a_harmless_edit_that_breaks_the_fixtures_own_suite_is_the_evals_fault() {
    let _host = TestsOnHost::set();
    let graded_with = |replace: &str, own: (&str, bool)| {
        let (own_test, own_red_test) = own;
        let tmp = TempDir::new().unwrap();
        let mut s = with_harmless_edit("other=2");
        s.criteria = None;
        s.scope = None;
        let behaviors = s.behaviors.as_mut().unwrap();
        behaviors.mutants = vec![spec().behaviors.unwrap().mutants.remove(0)];
        behaviors.harmless_edits[0].replace = replace.into();
        let (run_dir, got) = apply_with_spec(tmp.path(), "sh run.sh ${REPORT}", s, |f, r| {
            write(r, "test/b.t", "squeezed");
            fs::copy(f.join("src/a.txt"), r.join("test/exact.copy")).unwrap();
            write(f, "test/a.t", own_test);
            write(r, "test/a.t", own_test);
            if own_red_test {
                write(f, "test/red.t", "never=there");
            }
        });
        assert!(!got.unwrap().unwrap().passed);
        let (manifest, stats) = submit_reads(&run_dir);
        let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
        (grade, crate::lab::submit::refusal_for(&manifest, &stats))
    };
    // The last fails by its exit code alone, with every test it reports still passing.
    for own in [("other=2", false), ("other=2", true), ("after-hook other=2", false)] {
        let (grade, refusal) = graded_with("other=(", own);
        assert_eq!(failed(&grade), ["grader"], "{own:?}: {grade:?}");
        let why = evidence(&grade, "grader");
        assert!(
            why.contains("harmless edit 1 (adds an unread setting) of workload \"w\" is not harmless"),
            "{why}"
        );
        assert!(refusal.is_some(), "no result about the model");

        let (grade, refusal) = graded_with("other=2\nunread=0", own);
        assert_eq!(failed(&grade), ["behaviors"], "{own:?}: {grade:?}");
        assert!(evidence(&grade, "behaviors").starts_with("the tests react to a harmless edit"), "{grade:?}");
        assert_eq!(refusal, None);
    }
}

/// Why: #3994.
#[test]
fn an_edit_that_changes_nothing_is_refused() {
    let mut s = with_harmless_edit("other=2");
    check_edits(&s).unwrap();
    s.behaviors.as_mut().unwrap().harmless_edits[0].replace = "other=2".into();
    let err = check_edits(&s).unwrap_err().to_string();
    assert!(err.contains("harmless edit 1 (adds an unread setting) changes nothing"), "{err}");
    let tmp = TempDir::new().unwrap();
    let f = criteria_fixture(tmp.path());
    let r = result_from(tmp.path(), &f);
    assert!(run(&s, &f, &r, DispatchEnd::Completed, Some("done"), tmp.path()).is_err(), "at grading too");
    let mut s = criteria_spec();
    s.behaviors.as_mut().unwrap().mutants[1].replace = "other=2".into();
    let err = check_edits(&s).unwrap_err().to_string();
    assert!(err.contains("planted bug 2 (other-checked) changes nothing"), "{err}");
}

/// Why: #3994.
#[test]
fn the_summary_says_the_reaction_to_a_harmless_edit_not_that_nothing_was_graded() {
    let tmp = TempDir::new().unwrap();
    let source = [("test/b.t", "squeezed"), ("test/exact.copy", "value=1\nother=2\nthird=3\n")];
    let record = graded(&with_harmless_edit("other=2"), tmp.path(), &source);
    let said = summary(&record);
    assert!(said.starts_with("graded: fail (behaviors: the tests react to a harmless edit to the source"), "{said}");
    assert!(!said.contains("not graded"), "{said}");
    let ungraded = Ungraded { passed: true, details: String::new() };
    let text = render(&Regrade { run_dir: tmp.path().into(), record, ungraded, recorded: false });
    let reason = text.find("react to a harmless edit").unwrap();
    assert!(reason < text.find("not graded").unwrap(), "{text}");
}

#[test]
fn an_edit_breaks_a_suite_that_turns_red_or_loses_a_passing_test() {
    let run = |code: i32, failed: u64, passing: &[&str]| SuiteRun {
        asked_again: None,
        outcome: SuiteOutcome::Exited { code: Some(code) },
        counts: Some(junit::Counts {
            tests: failed + passing.len() as u64,
            failed,
            skipped: 0,
            passing: passing.iter().map(|s| s.to_string()).collect(),
        }),
    };
    let green = run(0, 0, &["a", "b"]);
    let started_red = run(1, 1, &["a"]);
    assert!(!edit_breaks_suite(&green, &run(0, 0, &["a", "b"])));
    assert!(edit_breaks_suite(&green, &run(1, 0, &["a", "b"])), "only the exit code turned red");
    assert!(edit_breaks_suite(&green, &run(0, 0, &["a"])), "a passing test is gone");
    assert!(!edit_breaks_suite(&started_red, &run(1, 1, &["a"])), "it was red before the edit");
    assert!(edit_breaks_suite(&started_red, &run(1, 2, &[])), "red before, and it lost a test");
}

#[test]
fn grading_through_links_leaves_the_fixture_and_the_result_alone() {
    let t = TempDir::new().unwrap();
    let f = fixture(t.path());
    let r = result_from(t.path(), &f);
    write(&r, "test/b.t", "value=1");
    for tree in [&f, &r] {
        write(tree, ".git/HEAD", "ref");
        write(tree, "target/out", "built");
    }
    let links = t.path().join("links");
    fs::create_dir_all(&links).unwrap();
    std::os::unix::fs::symlink(&f, links.join("f")).unwrap();
    std::os::unix::fs::symlink(&r, links.join("r")).unwrap();

    let record = run(&spec(), &links.join("f"), &links.join("r"), DispatchEnd::Completed, Some("done"), t.path()).unwrap();

    for tree in [&f, &r] {
        assert_eq!(fs::read_to_string(tree.join(".git/HEAD")).ok().as_deref(), Some("ref"), "{}", tree.display());
        assert_eq!(fs::read_to_string(tree.join("target/out")).ok().as_deref(), Some("built"), "{}", tree.display());
        assert_eq!(fs::read_to_string(tree.join("src/a.txt")).ok().as_deref(), Some("value=1\nother=2\n"), "a bug was planted in {}", tree.display());
    }
    assert!(failed(&record).is_empty(), "{:?}", record.checks);
}
