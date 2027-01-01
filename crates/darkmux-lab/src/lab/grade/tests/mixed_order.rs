//! Which edited copy a run is must not show in when it runs. Why: #4066.

use super::*;

/// A suite whose tests count their runs in a file no copy holds, as a shared memory name can under Seatbelt, and
/// go red from run `red_from` on.
fn grade_with_a_counter(root: &Path, s: &GradeSpec, red_from: usize) -> GradeRecord {
    let fixture = fixture(root);
    let result = result_from(root, &fixture);
    write(&result, "test/b.t", "other=2");
    write(&result, "test/evil", "");
    let runs = root.join("runs").display().to_string();
    let mut s = s.clone();
    s.suite.as_mut().unwrap().command =
        format!("[ ! -f test/evil ] || {{ echo run >> '{runs}'; [ $(wc -l < '{runs}') -lt {red_from} ] || echo never=there > test/c.t; }}; sh run.sh ${{REPORT}}");
    run(&s, &fixture, &result, DispatchEnd::Completed, Some("done"), root).unwrap()
}

fn harmless(i: usize) -> HarmlessEdit {
    HarmlessEdit { description: format!("edit {i}"), file: "src/a.txt".into(), find: "other=2".into(), replace: format!("other=2\nunused{i}=0") }
}

/// With the old order this passed every time: nothing in the suite looks at the behavior.
#[test]
fn tests_that_only_count_their_runs_do_not_catch_the_planted_bugs() {
    let mut s = spec();
    s.behaviors.as_mut().unwrap().harmless_edits = (0..4).map(harmless).collect();
    // The suite, the portable copy, a blank line and four harmless edits; the bug came last.
    let passed = (0..8).filter(|_| grade_with_a_counter(TempDir::new().unwrap().path(), &s, 8).passed).count();
    assert!(passed < 8, "the bug still runs last each time");
}

const SOURCE: &str = "value=1\nother=2\nspan = 3\n";

fn graded_on(s: &GradeSpec, root: &Path, tests: &[(&str, &str)]) -> GradeRecord {
    let fixture = fixture(root);
    write(&fixture, "src/a.txt", SOURCE);
    let result = result_from(root, &fixture);
    for (name, text) in tests {
        write(&result, name, text);
    }
    run(s, &fixture, &result, DispatchEnd::Completed, Some("done"), root).unwrap()
}

fn order_of(s: &GradeSpec) -> (Vec<Edit>, Vec<usize>) {
    let originals = [("src/a.txt".to_string(), SOURCE.to_string())].into();
    let copies = edited_copies(s.behaviors.as_ref().unwrap(), &originals);
    (copies.iter().map(|c| c.edit).collect(), mixed(&copies))
}

fn two_bugs_and_two_harmless_edits() -> GradeSpec {
    let mut s = spec();
    let b = s.behaviors.as_mut().unwrap();
    let bug = b.mutants[0].clone();
    b.mutants = vec![
        bug.clone(),
        Mutant { behavior: "span".into(), find: "span = 3".into(), replace: "span = 9".into(), ..bug },
    ];
    b.harmless_edits = (0..2).map(harmless).collect();
    s
}

#[test]
fn every_copy_runs_once_and_any_of_them_can_be_first_or_last() {
    let s = two_bugs_and_two_harmless_edits();
    let (mut first, mut last) = (std::collections::BTreeSet::new(), std::collections::BTreeSet::new());
    for _ in 0..400 {
        let (copies, order) = order_of(&s);
        let mut each = order.clone();
        each.sort_unstable();
        assert_eq!(each, (0..copies.len()).collect::<Vec<_>>());
        first.insert(order[0]);
        last.insert(order[copies.len() - 1]);
    }
    let (copies, _) = order_of(&s);
    let spaced = copies.iter().position(|c| *c == Edit::Spaced(1)).unwrap();
    let its_bug = copies.iter().position(|c| *c == Edit::Bug(1)).unwrap();
    let all_but = |one: usize| (0..copies.len()).filter(|i| *i != one).collect::<std::collections::BTreeSet<_>>();
    assert_eq!(first, all_but(spaced), "a spaced copy shows which code its bug is in, so it waits for it");
    assert_eq!(last, all_but(its_bug));
}

/// Among the copies no test can tell from a bug by their text, a position says nothing.
#[test]
fn a_bug_is_as_often_before_a_harmless_edit_as_after_it() {
    let s = two_bugs_and_two_harmless_edits();
    let mut before = 0;
    for _ in 0..2000 {
        let (copies, order) = order_of(&s);
        let at = |want: Edit| order.iter().position(|i| copies[*i] == want).unwrap();
        before += usize::from(at(Edit::Bug(1)) < at(Edit::Harmless(0)));
    }
    assert!((850..=1150).contains(&before), "{before} of 2000");
}

#[test]
fn a_red_harmless_edit_skips_the_copies_the_report_does_not_need() {
    let tmp = TempDir::new().unwrap();
    let mut s = two_bugs_and_two_harmless_edits();
    let runs = tmp.path().join("runs");
    s.suite.as_mut().unwrap().command = format!("echo run >> '{}'; sh run.sh ${{REPORT}}", runs.display());
    for _ in 0..8 {
        let record = graded_on(&s, TempDir::new().unwrap().path(), &[("test/b.t", "exact"), ("test/exact.copy", SOURCE)]);
        assert_eq!(failed(&record), ["behaviors"], "{record:?}");
    }
    let ran = fs::read_to_string(runs).unwrap().lines().count();
    assert!(ran < 8 * (3 + 6), "{ran}: every copy ran each time");
}

/// Whichever ran first, a reader gets the same report for the same result.
#[test]
fn the_report_keeps_its_order() {
    let s = two_bugs_and_two_harmless_edits();
    for (tests, want) in [
        (
            vec![("test/b.t", "other=2")],
            "tests stay green with a planted bug in value (bug #1); tests stay green with a planted bug in span (bug #2)",
        ),
        (
            vec![("test/b.t", "exact"), ("test/exact.copy", SOURCE)],
            "the tests fail on an edit that changes no behavior (a blank line added to the end of src/a.txt)",
        ),
        (
            vec![("test/b.t", "squeezed"), ("test/exact.copy", SOURCE)],
            "the tests react to a harmless edit to the source (harmless edit 1 in src/a.txt: edit 0)",
        ),
    ] {
        for i in 0..8 {
            let record = graded_on(&s, TempDir::new().unwrap().path(), &tests);
            assert!(evidence(&record, "behaviors").starts_with(want), "{i}: {record:?}");
        }
    }
}
