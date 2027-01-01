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
        write(tmp.path(), "run/qa-reply.json", r#"{"result":"stop","final_assistant":"done"}"#);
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

    /// Graded as a run is, so a fault becomes the row a reader sees.
    fn graded(&self, s: &GradeSpec) -> GradeRecord {
        let run_dir = self.tmp.path().join("run");
        let mut s = s.clone();
        s.suite.as_mut().unwrap().more_than_baseline = false;
        grade_run(&run_dir, &s, PROMPT, &self.fixture, &self.result, &DispatchEnd::Completed, &Runner::host()).0
    }

    fn runs(&self) -> usize {
        fs::read_to_string(self.tmp.path().join("state/runs")).unwrap().lines().count()
    }
}

const ONCE: &str = "[ -e $S/once ] || { touch $S/once; kill -KILL $$; }";
const BROKEN_ON_A_BUG: &str = "grep -qx value=1 src/a.txt || ";

#[test]
fn what_a_results_tests_do_to_the_grader_is_a_fail_and_never_a_grader_fault() {
    let attacks = [
        ("no report", "chmod 500 \"$(dirname $R)\""),
        ("killed", "kill -KILL $$"),
        ("killed on the first run only", ONCE),
        ("forged and killed", "echo '<testsuites><testcase name=\"test/a.t\"/><testcase name=\"b\"/></testsuites>' > $R; kill -KILL $$"),
        ("exit 75", "exit 75"),
        ("exit 0 with no report", "exit 0"),
    ];
    for (what, evil) in attacks {
        let b = Bench::new(evil);
        let record = b.graded(&b.spec());
        assert!(!record.passed && failed(&record).starts_with(&["suite"]), "{what}: {record:?}");
        assert!(failed(&record).contains(&"behaviors"), "{what}: {record:?}");
        let why = evidence(&record, "suite");
        assert!(why.contains(if what.starts_with("forged") { "names no failing test" } else { "the result's tests stop the grader" }), "{what}: {why}");
        assert_eq!(b.runs(), 4, "{what}: the fixture, the result, the fixture once more and the portable copy");
    }
}

#[test]
fn a_hang_is_a_fail_at_its_time_limit_with_no_extra_run() {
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

/// A throwing hook leaves a complete report that fails no test. Nothing stopped the grader.
#[test]
fn a_complete_report_that_is_red_and_names_no_failing_test_is_called_that() {
    let b = Bench::new("sh run.sh $R; exit 1");
    let record = b.grade(&b.spec()).unwrap();
    assert_eq!(failed(&record), ["suite", "portable", "behaviors"], "{record:?}");
    for id in ["suite", "portable"] {
        let why = evidence(&record, id);
        assert!(why.contains("2 passing, 0 failing, 0 skipped: the suite ends red and names no failing test"), "{why}");
        assert!(!why.contains("stop the grader"), "{why}");
    }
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
    assert_eq!(b.runs(), 4);
}

#[test]
fn a_planted_bug_with_no_verdict_counts_as_caught_only_while_the_grader_works() {
    let b = Bench::new(&format!("{BROKEN_ON_A_BUG} exit 75"));
    write(&b.result, "test/b.t", "other=2");
    assert!(b.graded(&b.spec()).passed, "a bug that stops the tests is caught");
    assert_eq!(b.runs(), 6, "three suites, a control edit, a bug, and the fixture once more");

    let b = Bench::new(&format!("{BROKEN_ON_A_BUG} {{ touch $S/broken; exit 75; }}"));
    write(&b.result, "test/b.t", "other=2");
    assert_eq!(failed(&b.graded(&b.spec())), ["grader"], "no verdict when the grader fails on the fixture too");
}

#[test]
fn a_grading_makes_at_most_one_extra_suite_run() {
    let b = Bench::new("grep -qx value=1 src/a.txt && grep -qx other=2 src/a.txt || exit 75");
    let mut s = b.spec();
    let bugs = &mut s.behaviors.as_mut().unwrap().mutants;
    let other = Mutant { behavior: "other".into(), find: "other=2".into(), replace: "other=9".into(), ..bugs[0].clone() };
    bugs.push(other);
    let record = b.grade(&s).unwrap();
    assert!(record.passed, "a bug that stops the tests each time is caught: {record:?}");
    assert_eq!(b.runs(), 7, "three suites, a control edit, two bugs, and one more in all");
}

/// Makes the folder of copies refuse another one, as a full disk does.
fn no_more_copies(b: &Bench) -> String {
    format!("chmod 500 '{}'", b.tmp.path().join("run/grade-work").display())
}

/// Each test here changes what is outside its copy, as the result's tests can by filling the disk.
#[test]
fn a_copy_that_cannot_be_made_after_the_results_code_ran_is_a_fail() {
    let b = Bench::new("");
    write(&b.result, "test/evil", &format!("{}; exit 75", no_more_copies(&b)));
    let record = b.graded(&GradeSpec { portable: None, ..b.spec() });
    assert_eq!(failed(&record), ["suite", "behaviors"], "the control: {record:?}");
    assert!(evidence(&record, "suite").contains("no readable test report: could not check the grader again: "), "{record:?}");

    let b = Bench::new("");
    write(&b.result, "test/evil", &no_more_copies(&b));
    let record = b.graded(&b.spec());
    assert_eq!(failed(&record), ["result"], "the portable copy: {record:?}");
    assert!(evidence(&record, "result").contains("after the result's tests ran, "), "{record:?}");

    for end in ["", "; exit 75"] {
        let b = Bench::new("");
        write(&b.result, "test/b.t", "other=2");
        write(&b.result, "test/evil", &format!("[ $(wc -l < $S/runs) -lt 4 ] || {{ {}{end}; }}", no_more_copies(&b)));
        let record = b.graded(&b.spec());
        assert_eq!(failed(&record), ["result"], "a planted copy{end}: {record:?}");
    }
}

/// Run 5 is the bug or the harmless edit, whichever comes last. No later copy is there to fail for it.
#[test]
fn a_last_planted_run_whose_control_cannot_start_is_never_a_caught_bug() {
    for _ in 0..8 {
        let b = Bench::new("");
        write(&b.result, "test/b.t", "other=2");
        write(&b.result, "test/evil", &format!("[ $(wc -l < $S/runs) -lt 5 ] || {{ {}; exit 75; }}", no_more_copies(&b)));
        let record = b.graded(&b.spec());
        assert_eq!(failed(&record), ["result"], "{record:?}");
        assert!(evidence(&record, "result").contains("could not check the grader again: "), "{record:?}");
    }
}

/// A stop while the fixture is asked again, and one in the portable run: after the result's code ran.
#[test]
#[serial_test::serial]
fn a_stop_after_the_results_code_ran_is_passed_on_and_is_not_the_results_fault() {
    // It raises the process-wide interrupt flag.
    darkmux_types::run_in_own_process!();
    let _host = TestsOnHost::set();
    darkmux_types::interrupt::install_term();
    for (result_ends, portable) in [("exit 75", None), ("true", spec().portable)] {
        let tmp = TempDir::new().unwrap();
        let command = format!(
            "echo run >> '{0}'; [ $(wc -l < '{0}') -lt 3 ] || {{ kill -TERM $PPID; sleep 30; }}; [ ! -f test/evil ] || {result_ends}; sh run.sh ${{REPORT}}",
            tmp.path().join("runs").display()
        );
        let s = GradeSpec { portable, behaviors: None, ..spec() };
        let (run_dir, got) = apply_with_spec(tmp.path(), &command, s, |_, r| write(r, "test/evil", ""));
        let stop_reason = darkmux_types::interrupt::stop_reason();
        darkmux_types::interrupt::reset_for_test();
        assert_eq!(stop_reason, Some("SIGTERM"));
        let err = got.expect_err("the stop is passed on");
        assert!(err.is::<Interrupted>(), "{result_ends}: {err:#}");
        let grade = RunManifest::read(&run_dir).unwrap().verify_report().unwrap().grade.clone().unwrap();
        assert_eq!(failed(&grade), ["grader"], "{result_ends}");
    }
}

#[test]
fn a_copy_that_cannot_be_made_before_any_of_the_results_code_ran_is_the_graders_fault() {
    for at_run in ["fixture", "result"] {
        let b = Bench::new("");
        let stop = no_more_copies(&b);
        if at_run == "result" {
            write(&b.fixture, "test/evil", &stop);
        } else {
            fs::set_permissions(b.tmp.path().join("run"), std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        }
        assert_eq!(failed(&b.graded(&b.spec())), ["grader"], "{at_run}");
    }
}

#[test]
fn each_copy_is_deleted_before_the_next_and_at_the_end() {
    let b = Bench::new("");
    let seen = "ls $S/../run/grade-work | wc -l >> $S/copies; ";
    write(&b.result, "test/evil", "mkdir -p big/er; echo x > big/er/f; exit 75");
    let mut s = b.spec();
    s.suite.as_mut().unwrap().command = b.command(&format!("{seen}{GRADER}"));
    let record = b.graded(&s);
    assert!(evidence(&record, "suite").contains("stop the grader"), "{record:?}");
    let copies = fs::read_to_string(b.tmp.path().join("state/copies")).unwrap();
    assert!(copies.lines().all(|n| n.trim() == "1"), "only its own copy is there in each run: {copies}");
    assert_eq!(fs::read_dir(b.tmp.path().join("run")).unwrap().count(), 1, "nothing but the reply is left");
}

/// Left copies can hold the disk, so the fixture's suite shows nothing while one of them stays. Here it would fail.
#[test]
fn a_copy_that_cannot_be_deleted_leaves_the_result_a_fail() {
    let b = Bench::new("");
    write(&b.result, "test/evil", "mkdir locked; echo x > locked/f; chmod 500 locked; pwd > $S/at; touch $S/broken; exit 75");
    let record = b.graded(&GradeSpec { portable: None, ..b.spec() });
    let locked = Path::new(fs::read_to_string(b.tmp.path().join("state/at")).unwrap().trim()).join("locked");
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    assert_eq!(failed(&record), ["suite", "behaviors"], "{record:?}");
    let why = evidence(&record, "suite");
    assert!(why.contains("could not check the grader again: ") && why.contains("/run/grade-work/") && why.contains("cannot be deleted"), "{why}");
    assert_eq!(b.runs(), 2, "the fixture and the result: the fixture's suite does not run again");
}

#[test]
fn a_green_result_whose_tests_lock_a_folder_still_passes() {
    let b = Bench::new("");
    write(&b.result, "test/evil", "mkdir locked; echo x > locked/f; chmod 500 locked");
    let record = b.graded(&b.spec());
    let work = b.tmp.path().join("run/grade-work");
    assert!(work.exists(), "what a test locked stays");
    assert!(std::process::Command::new("chmod").args(["-R", "u+w"]).arg(&work).status().unwrap().success());
    assert!(record.passed, "{record:?}");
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
