//! A suite run that gives no verdict: whose fault it is, and what it costs to ask. Why: #3774.

use super::*;

/// Counts its runs, lets the result's own tests act inside the grader's shell, and ends with 75 when it has no
/// report. `state/` is outside every copy, as the rest of a machine is.
const GRADER: &str = "echo run >> $S/runs; R=${REPORT}; if [ -e $S/broken ]; then exit 75; fi; \
     [ ! -f test/evil ] || . ./test/evil; sh run.sh $R; code=$?; test -f $R || code=75; exit $code";

struct Bench {
    tmp: TempDir,
    fixture: PathBuf,
    result: PathBuf,
}

impl Bench {
    fn new(evil: &str) -> Self {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join("state")).unwrap();
        let fixture = fixture(tmp.path());
        let result = result_from(tmp.path(), &fixture);
        write(&result, "test/b.t", "value=1");
        write(&result, "test/evil", evil);
        Self { tmp, fixture, result }
    }

    fn command(&self, command: &str) -> String {
        format!("S='{}'; {command}", self.tmp.path().join("state").display())
    }

    fn spec(&self) -> GradeSpec {
        let mut s = spec();
        let suite = s.suite.as_mut().unwrap();
        suite.command = self.command(GRADER);
        suite.timeout_seconds = Some(2);
        s
    }

    fn grade(&self, s: &GradeSpec) -> Result<GradeRecord> {
        run(s, &self.fixture, &self.result, DispatchEnd::Completed, Some("done"), self.tmp.path())
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.tmp.path().join("state/runs")).unwrap().lines().count()
    }
}

const ONCE: &str = "[ -e $S/once ] || { touch $S/once; kill -KILL $$; }";

#[test]
fn what_a_results_tests_do_to_the_grader_is_a_fail_and_never_a_grader_fault() {
    let attacks = [
        ("no report", "chmod 500 \"$(dirname $R)\""),
        ("killed", "kill -KILL $$"),
        ("forged and killed", "echo '<testsuites><testcase name=\"test/a.t\"/><testcase name=\"b\"/></testsuites>' > $R; kill -KILL $$"),
        ("exit 75", "exit 75"),
        ("exit 0 with no report", "exit 0"),
    ];
    for (what, evil) in attacks {
        let b = Bench::new(evil);
        let record = b.grade(&b.spec()).unwrap_or_else(|e| panic!("{what}: a grader fault: {e:#}"));
        assert_eq!(failed(&record), ["suite", "portable", "behaviors"], "{what}: {record:?}");
        let why = evidence(&record, "suite");
        assert!(why.contains("the result's tests stop the grader"), "{what}: {why}");
        assert_eq!(b.runs(), 5, "{what}: the fixture, the result, each once more, and the portable copy");
    }
}

#[test]
fn a_hang_is_a_fail_at_its_time_limit_with_no_second_try() {
    let b = Bench::new("exec sleep 30");
    let record = b.grade(&b.spec()).unwrap();
    assert_eq!(failed(&record), ["suite", "portable", "behaviors"], "{record:?}");
    assert!(evidence(&record, "suite").contains("timed out after 2s"), "{record:?}");
    assert_eq!(b.runs(), 3, "the fixture, the result and the portable copy");
}

#[test]
fn a_grader_that_fails_on_the_untouched_fixture_too_gives_no_verdict_on_the_result() {
    for broken in ["kill -KILL $$", "exit 75", "exec sleep 30"] {
        let b = Bench::new("touch $S/broken; exit 75");
        let mut s = b.spec();
        s.suite.as_mut().unwrap().command = b.command(&GRADER.replace("then exit 75", &format!("then {broken}")));
        let e = b.grade(&s).expect_err("the machine's fault is no verdict");
        assert!(format!("{e:#}").contains("the untouched fixture"), "{broken}: {e:#}");
        assert_eq!(b.runs(), 3, "{broken}: nothing more is run once the grader is shown to fail");
    }
}

#[test]
fn a_second_try_that_works_gives_the_verdict() {
    let b = Bench::new(ONCE);
    let record = b.grade(&b.spec()).unwrap();
    assert!(record.passed, "{record:?}");
    assert_eq!(b.runs(), 7, "the fixture, the result, each once more, portable, a control edit and a planted bug");

    let b = Bench::new(ONCE);
    write(&b.result, "test/c.t", "never=there");
    let record = b.grade(&b.spec()).unwrap();
    assert!(evidence(&record, "suite").contains("exit 1, 2 passing, 1 failing"), "{record:?}");
    assert!(!evidence(&record, "suite").contains("stop the grader"), "{record:?}");
}

/// The fixture starts with a suite that ends red and names no failing test.
#[test]
fn a_fixture_that_always_ended_that_way_shows_no_grader_fault() {
    let b = Bench::new("");
    let mut s = b.spec();
    s.suite.as_mut().unwrap().command = b.command("echo run >> $S/runs; sh run.sh ${REPORT}; exit 3");
    let record = b.grade(&s).unwrap();
    assert!(evidence(&record, "suite").contains("exit 3, 2 passing, 0 failing"), "{record:?}");
    assert!(!evidence(&record, "suite").contains("stop the grader"), "the fixture's suite ends so by itself: {record:?}");
    assert_eq!(b.runs(), 5);
}

#[test]
fn a_machines_fault_on_a_planted_bug_does_not_catch_it() {
    let b = Bench::new("grep -qx value=1 src/a.txt || { [ -e $S/once ] || { touch $S/once; exit 75; }; }");
    write(&b.result, "test/b.t", "other=2");
    let record = b.grade(&b.spec()).unwrap();
    assert_eq!(failed(&record), ["behaviors"], "{record:?}");
    assert!(evidence(&record, "behaviors").contains("stay green with a planted bug in value"), "{record:?}");

    let b = Bench::new("grep -qx value=1 src/a.txt || { touch $S/broken; exit 75; }");
    write(&b.result, "test/b.t", "other=2");
    assert!(b.grade(&b.spec()).is_err(), "no verdict when the grader fails on the fixture too");
}

#[test]
fn a_grading_makes_at_most_two_extra_suite_runs() {
    let b = Bench::new("grep -qx value=1 src/a.txt && grep -qx other=2 src/a.txt || exit 75");
    let mut s = b.spec();
    let bugs = &mut s.behaviors.as_mut().unwrap().mutants;
    let other = Mutant { behavior: "other".into(), find: "other=2".into(), replace: "other=9".into(), ..bugs[0].clone() };
    bugs.push(other);
    let record = b.grade(&s).unwrap();
    assert!(record.passed, "a bug that stops the tests each time is caught: {record:?}");
    assert_eq!(b.runs(), 8, "three suites, a control edit, two bugs, and two more in all");
}

/// What a user reads, from the run's own record to the command that grades it again.
#[test]
#[serial_test::serial]
fn a_run_that_could_not_be_graded_says_so_and_how_to_grade_it_again() {
    let _host = TestsOnHost::set();
    let tmp = TempDir::new().unwrap();
    let broken = tmp.path().join("broken");
    let command = format!("[ ! -e '{0}' ] || exit 75; [ ! -f test/evil ] || {{ touch '{0}'; exit 75; }}; sh run.sh ${{REPORT}}", broken.display());
    let (run_dir, got) = apply_with_suite(tmp.path(), &command, |_, r| write(r, "test/evil", ""));
    let got = got.unwrap().unwrap();
    assert!(!got.passed);
    assert!(got.details.starts_with("could not be graded: "), "{}", got.details);
    assert!(got.details.contains("`darkmux lab grade run --record`"), "{}", got.details);
    let m = RunManifest::read(&run_dir).unwrap();
    assert_eq!(m.verify_passed(), Some(false), "an older darkmux never reads a pass");
    assert_eq!(failed(m.verify_report().unwrap().grade.as_ref().unwrap()), ["grader"]);
    let (manifest, stats) = submit_reads(&run_dir);
    let refusal = crate::lab::submit::refusal_for(&manifest, &stats);
    assert!(refusal.is_some_and(|r| r.contains("not graded")), "{refusal:?}");
}
