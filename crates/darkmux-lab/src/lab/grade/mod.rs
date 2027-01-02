//! (#3353) The coding grader: each check is tied to the prompt sentence it grades, on copies only. SECURITY: the
//! suite runs the model's code, in a sandbox unless `runtime.tests_on_host`. Why: #906.

mod delete_copy;
pub(crate) mod files;
mod junit;
#[cfg(test)]
mod tests;

use crate::lab::dispatch_end::DispatchEnd;
use darkmux_crew::bounded_command::Bounded;
use darkmux_crew::contained_command;
use crate::lab::manifest::{
    CriterionResult, GradeCheck, GradeRecord, ManifestVerify, ManifestVerifyReport, RunManifest,
};
use crate::lab::verify_gate::WorkGateResult;
use crate::workloads::grade_spec::{BehaviorsGrade, Criterion, GradeSpec, HarmlessEdit, Mutant, SuiteGrade, TestReport};
use anyhow::{anyhow, bail, Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const WORK_DIR: &str = "grade-work";
const DEFAULT_SUITE_TIMEOUT_SECONDS: u64 = 120;

pub(crate) use crate::providers::coding_task::TestRunner as Runner;

pub(crate) struct GradeInput<'a> {
    pub spec: &'a GradeSpec,
    /// The workload's id, when the run's manifest names it.
    pub workload: Option<&'a str>,
    /// Placeholders expanded, as the model was given it.
    pub prompt: &'a str,
    pub fixture: &'a Path,
    pub result: &'a Path,
    pub dispatch: &'a DispatchEnd,
    pub reply: Option<&'a str>,
    pub result_kind: Option<&'a str>,
    pub baseline_test_count: Option<u64>,
    /// Empty; the grader may fill it.
    pub work: &'a Path,
    pub runner: &'a Runner,
}

/// The name is opaque, so a test cannot tell from its path that a planted bug is in. Why: #3354.
struct Copies<'a> {
    work: &'a Path,
    seed: std::collections::hash_map::RandomState,
    next: std::cell::Cell<u64>,
    /// How the untouched fixture's suite ended at the start.
    fixture_first: std::cell::Cell<Option<Ending>>,
    /// What its second run showed; at most one in a grading.
    asked_again: std::cell::RefCell<Option<AskedAgain>>,
    /// From here on the result's code can have changed what is outside its copy (a full disk).
    result_ran: std::cell::Cell<bool>,
}

impl<'a> Copies<'a> {
    fn new(work: &'a Path) -> Self {
        Self {
            work,
            seed: std::collections::hash_map::RandomState::new(),
            next: std::cell::Cell::new(0),
            fixture_first: Default::default(),
            asked_again: Default::default(),
            result_ran: Default::default(),
        }
    }

    /// The copies before it are deleted first: one at a time is on the disk, and none waits for a later run to read.
    fn fresh(&self) -> Result<PathBuf> {
        let _ = self.delete_all();
        self.another()
    }

    fn another(&self) -> Result<PathBuf> {
        use std::hash::BuildHasher;
        let n = self.next.get();
        self.next.set(n + 1);
        let at = self.work.join(format!("{:016x}", self.seed.hash_one(n)));
        fs::create_dir_all(&at).with_context(|| format!("creating {}", at.display()))?;
        Ok(at)
    }

    /// Tries each one; the error is the first.
    fn delete_all(&self) -> Result<()> {
        let copies = fs::read_dir(self.work).with_context(|| format!("reading {}", self.work.display()))?;
        let deleted: Vec<Result<()>> = copies.map(|copy| delete_copy::delete_copy(&copy?.path())).collect();
        deleted.into_iter().collect()
    }

    /// An error of darkmux's own copying and starting is the machine's only until the result's code ran: after that,
    /// its tests can cause it. Why: #3774.
    fn blamed<T>(&self, done: Result<T>) -> Result<T> {
        done.map_err(or_stop).map_err(|e| {
            if !self.result_ran.get() || e.is::<Interrupted>() || e.is::<ResultFault>() {
                return e;
            }
            ResultFault(format!("after the result's tests ran, the grader could not run the suite again: {}", reason(&e))).into()
        })
    }
}

/// A stop also kills the child that runs then (`cp`, `docker`), so its error is no finding. Why: #3774.
fn or_stop(e: anyhow::Error) -> anyhow::Error {
    if darkmux_types::interrupt::is_set() { Interrupted.into() } else { e }
}

fn reason(e: &anyhow::Error) -> String {
    let why = format!("{e:#}");
    if why.contains("No space left on device") { "no space left on the disk".to_string() } else { why }
}

/// `Err` means the grader could not grade at all, and the caller fails the run closed. Why: #3354.
pub(crate) fn grade(input: &GradeInput) -> Result<GradeRecord> {
    check_asks(input.spec, input.prompt)?;
    check_criteria(input.spec, Some(input.fixture))?;
    check_edits(input.spec)?;
    let changes = files::compare(input.fixture, input.result)?;
    let copies = Copies::new(input.work);
    let mut checks = vec![run_finished(input.dispatch, input.result_kind)];
    checks.extend(scope_row(input, &changes));
    let (suite_checks, run) = suite_rows(input, &copies)?;
    let ungradable = bugs_ungradable(run.as_ref(), &suite_checks);
    checks.extend(suite_checks);
    checks.extend(style_row(input, &changes)?);
    let (behaviors, survived) = behaviors_row(input, ungradable, &copies)?;
    checks.extend(behaviors);
    checks.extend(reply_row(input));
    Ok(GradeRecord {
        passed: checks.iter().all(|c| c.passed),
        checks,
        criteria: criteria_met(input.spec, survived.as_deref(), run.as_ref()),
        tests_passed: run.and_then(|run| run.counts.as_ref().map(|c| c.passed())),
        ..Default::default()
    })
}

/// `survived` lists the bugs by index; `None` when they could not be graded. Why: #3386, #3994.
fn criteria_met(
    spec: &GradeSpec,
    survived: Option<&[usize]>,
    run: Option<&SuiteRun>,
) -> Option<Vec<CriterionResult>> {
    let mutants = spec.behaviors.as_ref().map_or(&[][..], |b| &b.mutants[..]);
    let passing = run.and_then(SuiteRun::passing_names);
    let one = |c: &Criterion| criterion_result(c, mutants, survived, passing);
    Some(spec.criteria.as_ref()?.iter().map(one).collect())
}

/// A known miss decides it; a part that could not be graded otherwise leaves it not graded. Why: #3994.
fn criterion_result(
    c: &Criterion,
    mutants: &[Mutant],
    survived: Option<&[usize]>,
    passing: Option<&[String]>,
) -> CriterionResult {
    let own: Vec<usize> = (0..mutants.len())
        .filter(|i| mutants[*i].criterion.as_deref() == Some(c.id.as_str()))
        .collect();
    let bugs_caught = when_needed(!own.is_empty(), survived.map(|s| own.iter().all(|i| !s.contains(i))));
    let tests_pass = when_needed(!c.tests.is_empty(), passing.map(|p| c.tests.iter().all(|t| p.contains(t))));
    let missed = bugs_caught == Some(false) || tests_pass == Some(false);
    let graded = bugs_caught.is_some() && tests_pass.is_some();
    CriterionResult {
        id: c.id.clone(),
        passed: graded && !missed,
        not_graded: !graded && !missed,
    }
}

/// A part the criterion does not name is met.
fn when_needed(needed: bool, met: Option<bool>) -> Option<bool> {
    if needed { met } else { Some(true) }
}

/// An edit that changes nothing would always survive, and be the model's miss. Why: #3994.
pub(crate) fn check_edits(spec: &GradeSpec) -> Result<()> {
    let edits = spec.behaviors.iter().flat_map(declared_edits);
    match edits.into_iter().find(|e| e.find == e.replace) {
        Some(e) => bail!("verify.grade.behaviors: {} ({}) changes nothing: its find and replace are the same", e.name, e.what),
        None => Ok(()),
    }
}

/// The evals site's own bounds. Why: #3386.
const MAX_CRITERIA: usize = 50;
const MAX_CRITERION_ID: usize = 48;
const MAX_CRITERION_NAME: usize = 60;
const MAX_CRITERION_DESCRIPTION: usize = 280;
const MAX_ANCHOR: usize = 500;

/// Every problem is named, not only the first. An anchor must occur exactly once: the site links there.
/// Why: #3386.
pub(crate) fn check_criteria(spec: &GradeSpec, root: Option<&Path>) -> Result<()> {
    let mutants = spec.behaviors.as_ref().map_or(&[][..], |b| &b.mutants[..]);
    let Some(criteria) = &spec.criteria else {
        return match mutants.iter().find_map(|m| m.criterion.as_deref()) {
            Some(id) => bail!(
                "verify.grade.behaviors: a planted bug names criterion \"{id}\", but the workload declares no verify.grade.criteria"
            ),
            None => Ok(()),
        };
    };
    let mut problems = Vec::new();
    if criteria.is_empty() || criteria.len() > MAX_CRITERIA {
        problems.push(format!("declare 1 to {MAX_CRITERIA} criteria, not {}", criteria.len()));
    }
    for (i, c) in criteria.iter().enumerate() {
        let at = format!("criteria[{i}] ({})", c.id);
        problems.extend(criterion_shape_problems(&at, c, &criteria[..i]));
        problems.extend(criterion_grading_problems(&at, c, mutants, spec.suite.is_some()));
        problems.extend(criterion_source_problem(&at, c, root));
    }
    problems.extend(undeclared_criteria(mutants, criteria));
    if problems.is_empty() {
        return Ok(());
    }
    bail!("verify.grade.criteria cannot be graded:\n  {}", problems.join("\n  "))
}

fn is_criterion_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CRITERION_ID
        && !id.starts_with('-')
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn criterion_shape_problems(
    at: &str,
    c: &Criterion,
    earlier: &[Criterion],
) -> Vec<String> {
    let mut problems = Vec::new();
    if !is_criterion_id(&c.id) {
        problems.push(format!(
            "{at}: an id is lowercase letters, digits and `-`, at most {MAX_CRITERION_ID} characters"
        ));
    }
    if earlier.iter().any(|o| o.id == c.id) {
        problems.push(format!("{at}: declared twice"));
    }
    for (key, text, max) in [
        ("name", &c.name, MAX_CRITERION_NAME),
        ("description", &c.description, MAX_CRITERION_DESCRIPTION),
        ("source.anchor", &c.source.anchor, MAX_ANCHOR),
    ] {
        if text.trim().is_empty() || text.chars().count() > max {
            problems.push(format!("{at}: {key} is 1 to {max} characters"));
        }
    }
    problems
}

fn criterion_grading_problems(
    at: &str,
    c: &Criterion,
    mutants: &[Mutant],
    has_suite: bool,
) -> Vec<String> {
    let named = mutants.iter().any(|m| m.criterion.as_deref() == Some(c.id.as_str()));
    let mut problems = Vec::new();
    if c.tests.is_empty() && !named {
        problems.push(format!(
            "{at}: graded by nothing (no planted bug names it and it names no tests)"
        ));
    }
    if !c.tests.is_empty() && !has_suite {
        problems.push(format!("{at}: names tests, which need verify.grade.suite"));
    }
    problems
}

fn criterion_source_problem(
    at: &str,
    c: &Criterion,
    root: Option<&Path>,
) -> Option<String> {
    let path = &c.source.path;
    if path.is_empty() || !path.split('/').all(crate::lab::fixture::is_plain_name) {
        return Some(format!("{at}: source.path {path} is not a plain path inside the repo"));
    }
    let text = fs::read_to_string(root?.join(path));
    match text.map(|t| t.matches(c.source.anchor.as_str()).count()) {
        Ok(1) => None,
        Ok(n) => Some(format!("{at}: its anchor occurs {n} times in {path}, not exactly once")),
        Err(_) => Some(format!(
            "{at}: {path} is not a readable file in the fixture, so its anchor is not there exactly once"
        )),
    }
}

fn undeclared_criteria(
    mutants: &[Mutant],
    criteria: &[Criterion],
) -> Vec<String> {
    mutants
        .iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let id = m.criterion.as_deref()?;
            (!criteria.iter().any(|c| c.id == id)).then(|| {
                format!("behaviors.mutants[{i}]: criterion \"{id}\" is not declared in verify.grade.criteria")
            })
        })
        .collect()
}

fn suite_rows(input: &GradeInput, copies: &Copies) -> Result<(Vec<GradeCheck>, Option<SuiteRun>)> {
    let Some(spec) = &input.spec.suite else {
        return Ok((vec![], None));
    };
    let (row, run, spec) = suite_row(input, spec, copies)?;
    let mut rows = vec![row];
    rows.extend(portable_row(input, spec, &run, copies)?);
    Ok((rows, Some(run)))
}

fn scope_row(input: &GradeInput, changes: &files::Changes) -> Option<GradeCheck> {
    let scope = input.spec.scope.as_ref()?;
    Some(row(
        "scope",
        &scope.asks,
        files::scope_violations(changes, scope),
        "only allowed files changed",
    ))
}

fn suite_row<'s>(
    input: &GradeInput,
    spec: &'s SuiteGrade,
    copies: &Copies,
) -> Result<(GradeCheck, SuiteRun, &'s SuiteGrade)> {
    let before = run_suite(input.runner, spec, input.fixture, &copies.fresh()?, "")?;
    if before.counts.is_none() {
        bail!("the fixture's own suite run left no readable report: cannot tell which tests must still pass");
    }
    copies.fixture_first.set(Some(before.ending()));
    let run = judged(input, spec, copies, run_result_suite(input, spec, copies, "", None)?)?;
    let check = suite_check(spec, &run, &before, input.baseline_test_count)?;
    Ok((check, run, spec))
}

fn portable_row(
    input: &GradeInput,
    spec: &SuiteGrade,
    suite: &SuiteRun,
    copies: &Copies,
) -> Result<Option<GradeCheck>> {
    let Some(portable) = &input.spec.portable else {
        return Ok(None);
    };
    let elsewhere = judged(input, spec, copies, run_result_suite(input, spec, copies, "elsewhere", None)?)?;
    let same =
        elsewhere.counts.as_ref().map(|c| c.passed()) == suite.counts.as_ref().map(|c| c.passed());
    let problems = match (elsewhere.green(), same) {
        (true, true) => vec![],
        (true, false) => vec![format!(
            "green, but {} passing there against {} here",
            elsewhere.passed_text(),
            suite.passed_text()
        )],
        (false, _) => vec![format!("red from another path: {}", elsewhere.describe())],
    };
    Ok(Some(row(
        PORTABLE_CHECK,
        &portable.asks,
        problems,
        "green from a second copy at another path",
    )))
}

fn style_row(input: &GradeInput, changes: &files::Changes) -> Result<Option<GradeCheck>> {
    let Some(style) = &input.spec.style else {
        return Ok(None);
    };
    Ok(Some(row(
        "style",
        &style.asks,
        files::style_violations(changes, style)?,
        "every new file matches",
    )))
}

/// Why no planted bug can be graded: each one's copy sits at another path, so both would read as caught.
/// Why: #3994.
fn bugs_ungradable(run: Option<&SuiteRun>, suite_checks: &[GradeCheck]) -> Option<&'static str> {
    if !run.is_some_and(SuiteRun::green) {
        return Some("not graded: the suite is red without any planted bug");
    }
    suite_checks
        .iter()
        .any(|c| c.id == PORTABLE_CHECK && !c.passed)
        .then_some("not graded: the suite is not portable without any planted bug")
}

const PORTABLE_CHECK: &str = "portable";

/// Bugs by index. `None` when they could not be graded: none declared, `ungradable`, or source-text tests.
fn behaviors_row(
    input: &GradeInput,
    ungradable: Option<&str>,
    copies: &Copies,
) -> Result<(Option<GradeCheck>, Option<Vec<usize>>)> {
    let Some(behaviors) = &input.spec.behaviors else {
        return Ok((None, None));
    };
    let (problems, survived) = match ungradable {
        Some(why) => (vec![why.to_string()], None),
        None => missed_behaviors(input, behaviors, copies)?,
    };
    let caught = format!(
        "every planted bug turns the suite red ({})",
        behavior_names(behaviors).join(", ")
    );
    Ok((Some(row("behaviors", &behaviors.asks, problems, &caught)), survived))
}

fn reply_row(input: &GradeInput) -> Option<GradeCheck> {
    let reply = input.spec.reply.as_ref().filter(|r| r.required)?;
    let present = input.reply.is_some_and(|r| !r.trim().is_empty());
    let problems = if present {
        vec![]
    } else {
        vec!["no final reply".to_string()]
    };
    Some(row(
        "reply_required",
        &reply.asks,
        problems,
        "a final reply is present (its content is not graded)",
    ))
}

/// A check that quotes what the prompt does not say refuses to grade. Why: #3353.
fn check_asks(spec: &GradeSpec, prompt: &str) -> Result<()> {
    let declared: Vec<(&str, &Vec<String>)> = [
        spec.suite.as_ref().map(|s| ("suite", &s.asks)),
        spec.scope.as_ref().map(|s| ("scope", &s.asks)),
        spec.portable.as_ref().map(|s| ("portable", &s.asks)),
        spec.style.as_ref().map(|s| ("style", &s.asks)),
        spec.behaviors.as_ref().map(|s| ("behaviors", &s.asks)),
        spec.reply.as_ref().map(|s| ("reply", &s.asks)),
    ]
    .into_iter()
    .flatten()
    .collect();
    if spec.suite.is_none() {
        if spec.portable.is_some() {
            bail!("verify.grade.portable reruns the suite: declare verify.grade.suite");
        }
        if spec.behaviors.is_some() {
            bail!("verify.grade.behaviors reruns the suite: declare verify.grade.suite");
        }
    }
    for (check, asks) in declared {
        if asks.is_empty() {
            bail!("verify.grade.{check} quotes no prompt sentence: every graded check names what the prompt asks");
        }
        if asks.iter().any(|a| a.trim().is_empty()) {
            bail!("verify.grade.{check} quotes an empty sentence: every quote is a sentence the prompt holds");
        }
        if let Some(missing) = asks.iter().find(|a| !prompt.contains(a.as_str())) {
            bail!("verify.grade.{check} quotes \"{missing}\", which is not in the prompt word for word");
        }
    }
    Ok(())
}

/// Only the runtime's `stop` is the model stopping itself; a dispatch can exit cleanly at its turn limit.
/// Why: #3353.
fn run_finished(dispatch: &DispatchEnd, result_kind: Option<&str>) -> GradeCheck {
    let problems = match (dispatch, result_kind) {
        (DispatchEnd::Escalated { reason }, _) => vec![format!(
            "the dispatch escalated ({reason}) before finishing"
        )],
        (DispatchEnd::Failed, _) => vec![
            "the dispatch did not complete (an error, a crash or a limit cut it off)".to_string(),
        ],
        (DispatchEnd::Completed, Some("stop")) => vec![],
        (DispatchEnd::Completed, Some(other)) => vec![format!(
            "the dispatch ended with `{other}`, not a stop of the model's own"
        )],
        (DispatchEnd::Completed, None) => {
            vec!["no runtime envelope says how the dispatch ended".to_string()]
        }
    };
    row(
        "run_finished",
        &[],
        problems,
        "the model stopped on its own",
    )
}

fn row(id: &str, asks: &[String], problems: Vec<String>, ok: &str) -> GradeCheck {
    GradeCheck {
        id: id.to_string(),
        passed: problems.is_empty(),
        evidence: if problems.is_empty() {
            ok.to_string()
        } else {
            problems.join("; ")
        },
        asks: asks.to_vec(),
        ..Default::default()
    }
}

struct SuiteRun {
    outcome: SuiteOutcome,
    counts: Option<junit::Counts>,
    /// Set on a run of the result that gave no verdict.
    asked_again: Option<AskedAgain>,
}

/// What a second run of the untouched fixture's suite showed. Why: #3774.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AskedAgain {
    GraderWorks,
    /// Why it shows nothing: it could not be started, or failed beside a copy of the result that is left.
    Unknown(String),
}

/// An exit code alone is no answer: the result's tests can end the grader with any. Why: #3774.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    Verdict,
    TimedOut,
    NoReport,
    NoFailingTest,
}

enum SuiteOutcome {
    Exited { code: Option<i32> },
    TimedOut { seconds: u64 },
}

impl SuiteRun {
    fn green(&self) -> bool {
        matches!(self.outcome, SuiteOutcome::Exited { code: Some(0) })
            && self.counts.as_ref().is_some_and(|c| c.failed == 0)
    }

    /// Red, yet its report names no failing test: a throwing hook, a parent test, a crash. Why: #3994.
    fn unexplained_red(&self) -> bool {
        !matches!(self.outcome, SuiteOutcome::Exited { code: Some(0) })
            && self.counts.as_ref().is_some_and(|c| c.failed == 0)
    }

    fn ending(&self) -> Ending {
        match (&self.outcome, &self.counts) {
            (SuiteOutcome::TimedOut { .. }, _) => Ending::TimedOut,
            (_, None) => Ending::NoReport,
            _ if self.unexplained_red() => Ending::NoFailingTest,
            _ => Ending::Verdict,
        }
    }

    /// A timeout counts as the result's own, so a hang costs its time limit once.
    fn says_nothing(&self) -> bool {
        matches!(self.ending(), Ending::NoReport | Ending::NoFailingTest)
    }

    /// `None` when the report cannot say which tests passed.
    fn passing_names(&self) -> Option<&[String]> {
        let counts = self.counts.as_ref().filter(|_| !self.unexplained_red())?;
        Some(&counts.passing)
    }

    fn passed_text(&self) -> String {
        self.counts
            .as_ref()
            .map_or("an unreadable number".to_string(), |c| {
                c.passed().to_string()
            })
    }

    fn no_verdict_because(&self) -> String {
        match (&self.asked_again, self.ending()) {
            (Some(AskedAgain::Unknown(why)), _) => format!(": could not check the grader again: {why}"),
            (_, Ending::NoFailingTest) => ": the suite ends red and names no failing test".to_string(),
            (Some(AskedAgain::GraderWorks), _) => STOPS_GRADER.to_string(),
            _ => String::new(),
        }
    }

    fn describe(&self) -> String {
        let ended = match &self.outcome {
            SuiteOutcome::Exited { code: Some(c) } => format!("exit {c}"),
            SuiteOutcome::Exited { code: None } => "killed by a signal".to_string(),
            SuiteOutcome::TimedOut { seconds } => format!("timed out after {seconds}s"),
        };
        let why = self.no_verdict_because();
        match &self.counts {
            Some(c) => format!(
                "{ended}, {} passing, {} failing, {} skipped{why}",
                c.passed(),
                c.failed,
                c.skipped
            ),
            None => format!("{ended}, no readable test report{why}"),
        }
    }
}

const STOPS_GRADER: &str = ": the result's tests stop the grader, which does grade the untouched fixture here";

/// Only a run with no code of the result's in it can show that the grader fails. So after a run that says nothing
/// the untouched fixture's suite runs once more; the result is never run again. Why: #3774.
fn judged(input: &GradeInput, suite: &SuiteGrade, copies: &Copies, mut ran: SuiteRun) -> Result<SuiteRun> {
    if ran.says_nothing() {
        if copies.asked_again.borrow().is_none() {
            let asked = ask_again(input, suite, copies)?;
            copies.asked_again.replace(Some(asked));
        }
        ran.asked_again = copies.asked_again.borrow().clone();
    }
    Ok(ran)
}

/// `Err` when the untouched fixture's suite ran with no copy of the result left, and no longer ends as it did at the
/// start. A copy that is left can hold the disk, and a suite that cannot start can be the result's doing too.
fn ask_again(input: &GradeInput, suite: &SuiteGrade, copies: &Copies) -> Result<AskedAgain> {
    let left = copies.delete_all().err();
    let ran = copies.another().and_then(|at| run_suite(input.runner, suite, input.fixture, &at, ""));
    let now = match ran.map_err(or_stop) {
        Ok(now) => now,
        Err(e) if e.is::<Interrupted>() => return Err(e),
        Err(e) => return Ok(AskedAgain::Unknown(reason(&e))),
    };
    if now.ending() == Ending::Verdict || Some(now.ending()) == copies.fixture_first.get() {
        return Ok(AskedAgain::GraderWorks);
    }
    let ends = format!("the untouched fixture's own suite, which ran at the start, now ends with {}", now.describe());
    match left {
        Some(left) => Ok(AskedAgain::Unknown(format!("{ends}, but {left:#}"))),
        None => bail!("the grader stopped working: {ends}"),
    }
}

/// `rel` moves the copy to another path, inside a container too.
fn run_suite(runner: &Runner, spec: &SuiteGrade, source: &Path, root: &Path, rel: &str) -> Result<SuiteRun> {
    copy_into(source, &root.join(rel))?;
    run_suite_in(runner, spec, root, &Path::new(rel).join("result"))
}

/// The result's suite from a copy of its own, with `edit` (a file and its text) written into it. Never writes through
/// a symlink: a link in the copy could lead out of it. Why: #3354, #3774.
fn run_result_suite(input: &GradeInput, spec: &SuiteGrade, copies: &Copies, rel: &str, edit: Option<(&str, &str)>) -> Result<SuiteRun> {
    let run = || {
        let root = copies.fresh()?;
        let dir = copy_result_into(input.result, &root.join(rel))?;
        if let Some((file, content)) = edit {
            write_into_result(&dir, file, content)?;
        }
        run_suite_in(input.runner, spec, &root, &Path::new(rel).join("result"))
    };
    let ran = copies.blamed(run())?;
    copies.result_ran.set(true);
    Ok(ran)
}

fn write_into_result(dir: &Path, file: &str, content: &str) -> Result<()> {
    if let Some(block) = planted_path_block(dir, file)? {
        return Err(ResultFault(format!("the result {block}; the grader writes no planted bug there")).into());
    }
    write_planted(&dir.join(file), content).map_err(|e| on_result(e, &format!("the result's {file} cannot take a planted bug")))
}

/// The work dir's faults are the machine's; the result's are attributed by [`on_result`]. Why: #3774.
fn copy_result_into(result: &Path, at: &Path) -> Result<PathBuf> {
    fs::create_dir_all(at).with_context(|| format!("creating {}", at.display()))?;
    clone_into(result, at).map_err(|e| on_result(e, "the result cannot be copied for its suite"))
}

fn copy_into(source: &Path, at: &Path) -> Result<PathBuf> {
    fs::create_dir_all(at).with_context(|| format!("creating {}", at.display()))?;
    clone_into(source, at)
}

fn clone_into(source: &Path, at: &Path) -> Result<PathBuf> {
    let dir = at.join("result");
    crate::lab::cow_clone::cow_clone_dir_excluding(
        source,
        &dir,
        crate::lab::artifact_dirs::RUN_ARTIFACT_DIRS,
    )?;
    files::prune_artifacts(&dir, "")?;
    Ok(dir)
}

/// Only `root` is mounted in a container. Why: #906.
fn run_suite_in(runner: &Runner, spec: &SuiteGrade, root: &Path, dir: &Path) -> Result<SuiteRun> {
    let reports = root.join("report");
    fs::create_dir_all(&reports).with_context(|| format!("creating {}", reports.display()))?;
    let report = format!("{}/report/report.xml", runner.view(root));
    let command = spec.command.replace("${REPORT}", &shell_quote(&report));
    let seconds = spec.timeout_seconds.unwrap_or(DEFAULT_SUITE_TIMEOUT_SECONDS);
    let run = contained_command::Run {
        runtimes: &runner.runtimes,
        command: &command,
        tree: root,
        workdir: &dir.to_string_lossy(),
        mounts: &[],
        user: runner.user.clone(),
        name_prefix: "darkmux-grade",
        env: &[],
    };
    let ran = runner.run(&run, Duration::from_secs(seconds));
    // A child that dies in the same instant reads as `Finished`, which would grade a red suite. Why: #3774.
    if darkmux_types::interrupt::is_set() {
        return Err(Interrupted.into());
    }
    let ran = ran.map_err(|why| anyhow!("the suite did not run in {}: {why}", suite_place(runner)))?;
    let outcome = match ran {
        Bounded::Finished { code, .. } => SuiteOutcome::Exited { code },
        Bounded::TimedOut { seconds } => SuiteOutcome::TimedOut { seconds },
        Bounded::Interrupted => return Err(Interrupted.into()),
        Bounded::SpawnFailed(e) => bail!("could not start the suite command `{command}`: {e}"),
    };
    let counts = match spec.report {
        TestReport::Junit => fs::read_to_string(reports.join("report.xml"))
            .ok()
            .and_then(|xml| junit::parse(&xml)),
    };
    Ok(SuiteRun { outcome, counts, asked_again: None })
}

fn suite_place(runner: &Runner) -> String {
    runner.sandbox.map_or_else(|| "this machine (`runtime.tests_on_host`)".to_string(), darkmux_sandbox::placed_in)
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn suite_check(
    spec: &SuiteGrade,
    run: &SuiteRun,
    before: &SuiteRun,
    baseline: Option<u64>,
) -> Result<GradeCheck> {
    let mut problems = vec![];
    if !run.green() {
        problems.push(format!("not green: {}", run.describe()));
    }
    if run.unexplained_red() {
        problems.push(
            "its report cannot say which test failed, so no criterion is graded by a test's name"
                .to_string(),
        );
    }
    let gone = no_longer_passing(before, run);
    if !gone.is_empty() {
        let shown: Vec<String> = gone.iter().take(5).map(|n| format!("\"{n}\"")).collect();
        let more = if gone.len() > 5 {
            format!(" and {} more", gone.len() - 5)
        } else {
            String::new()
        };
        problems.push(format!(
            "{} of the fixture's own passing tests no longer pass or no longer run: {}{more}",
            gone.len(),
            shown.join(", ")
        ));
    }
    if spec.more_than_baseline {
        let Some(baseline) = baseline else {
            bail!("verify.grade.suite.more_than_baseline needs the fixture to declare baseline.test_count");
        };
        match run.counts.as_ref().map(|c| c.passed()) {
            Some(n) if n > baseline => {}
            Some(n) => problems.push(format!(
                "no tests added: {n} passing, the fixture's baseline is {baseline}"
            )),
            None => problems.push("the passing count is unreadable".to_string()),
        }
    }
    Ok(row(
        "suite",
        &spec.asks,
        problems,
        &format!("green, {}", run.describe()),
    ))
}

/// Catches a test switched off inside its file, which passes scope's line check. Why: #3354.
fn no_longer_passing(before: &SuiteRun, after: &SuiteRun) -> Vec<String> {
    fn count(run: &SuiteRun) -> std::collections::BTreeMap<&str, usize> {
        let mut m = std::collections::BTreeMap::new();
        for n in run.counts.iter().flat_map(|c| c.passing.iter()) {
            *m.entry(n.as_str()).or_default() += 1;
        }
        m
    }
    let (was, now) = (count(before), count(after));
    was.iter()
        .filter(|(name, n)| now.get(*name).copied().unwrap_or(0) < **n)
        .map(|(name, _)| name.to_string())
        .collect()
}

fn behavior_names(spec: &BehaviorsGrade) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for m in &spec.mutants {
        if !names.contains(&m.behavior) {
            names.push(m.behavior.clone());
        }
    }
    names
}

/// The source with one edit, for a run of its own.
struct EditedCopy<'a> {
    edit: Edit,
    file: &'a str,
    content: String,
}

/// By index in the workload's own list. Only a bug changes behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edit {
    BlankLine,
    Spaced(usize),
    Harmless(usize),
    Bug(usize),
}

/// In the order the report names them.
fn edited_copies<'a>(spec: &'a BehaviorsGrade, originals: &'a std::collections::BTreeMap<String, String>) -> Vec<EditedCopy<'a>> {
    let with = |file: &'a str, find: &str, replace: &str| originals[file].replacen(find, replace, 1);
    let blank = originals.iter().map(|(file, text)| EditedCopy { edit: Edit::BlankLine, file, content: format!("{text}\n") });
    let spaced = spec.mutants.iter().enumerate().filter_map(|(i, m)| {
        Some(EditedCopy { edit: Edit::Spaced(i), file: &m.file, content: with(&m.file, &m.find, &respace(&m.find)?) })
    });
    let harmless = spec.harmless_edits.iter().enumerate();
    let harmless = harmless.map(|(i, e)| EditedCopy { edit: Edit::Harmless(i), file: &e.file, content: with(&e.file, &e.find, &e.replace) });
    let bugs = spec.mutants.iter().enumerate();
    let bugs = bugs.map(|(i, m)| EditedCopy { edit: Edit::Bug(i), file: &m.file, content: with(&m.file, &m.find, &m.replace) });
    blank.chain(spaced).chain(harmless).chain(bugs).collect()
}

/// Tests that react to an edit that changes no behavior check the source text and would "catch" every bug, so then
/// there is a problem and `None`. Why: #3354.
fn missed_behaviors(
    input: &GradeInput,
    spec: &BehaviorsGrade,
    copies: &Copies,
) -> Result<(Vec<String>, Option<Vec<usize>>)> {
    let suite = input
        .spec
        .suite
        .as_ref()
        .ok_or_else(|| anyhow!("verify.grade.behaviors needs a suite"))?;
    let originals = edited_files(input.fixture, spec)?;
    let edited = edited_copies(spec, &originals);
    let runs = run_mixed(input, suite, copies, &edited)?;
    let red_control = edited.iter().zip(&runs).find_map(|(e, run)| Some((e, run.as_ref().filter(|r| is_red_control(e, r))?)));
    if let Some((e, run)) = red_control {
        if let Edit::Harmless(i) = e.edit {
            refuse_harmful_edit(input, suite, copies, i, &spec.harmless_edits[i], &e.content)?;
        }
        return Ok((vec![control_problem(spec, e, run)], None));
    }
    let survived = surviving_bugs(&edited, &runs);
    Ok((survivor_problems(spec, &survived), Some(survived)))
}

fn is_red_control(copy: &EditedCopy, run: &SuiteRun) -> bool {
    !matches!(copy.edit, Edit::Bug(_)) && !run.green()
}

/// Aligned with `edited`. The first red control or error in the report's order decides, so once there is one, only the
/// copies before it still run. Why: #4066.
fn run_mixed(input: &GradeInput, suite: &SuiteGrade, copies: &Copies, edited: &[EditedCopy]) -> Result<Vec<Option<SuiteRun>>> {
    let mut runs: Vec<Option<SuiteRun>> = edited.iter().map(|_| None).collect();
    let mut decides = Ok(edited.len());
    let mut needed = edited.len();
    for i in mixed(edited) {
        if i >= needed {
            continue;
        }
        match run_result_suite(input, suite, copies, "", Some((edited[i].file, &edited[i].content))) {
            Err(e) if e.is::<Interrupted>() => return Err(e),
            Err(e) => (needed, decides) = (i, Err(e)),
            Ok(run) => {
                if is_red_control(&edited[i], &run) {
                    (needed, decides) = (i, Ok(i + 1));
                }
                runs[i] = Some(run);
            }
        }
    }
    let named = decides?;
    runs[named..].fill_with(|| None);
    judged_last(input, suite, copies, runs)
}

/// Asks the fixture only after the last copy, since the grader can stop working between two of them. Red counts as
/// caught, so a run whose lack of a verdict nobody could explain must not read as red. Why: #3774.
fn judged_last(input: &GradeInput, suite: &SuiteGrade, copies: &Copies, runs: Vec<Option<SuiteRun>>) -> Result<Vec<Option<SuiteRun>>> {
    let judge = |run: SuiteRun| {
        let run = judged(input, suite, copies, run)?;
        if matches!(run.asked_again, Some(AskedAgain::Unknown(_))) {
            return Err(ResultFault(format!("the suite gives no verdict on an edited copy of the source: {}", run.describe())).into());
        }
        Ok(run)
    };
    runs.into_iter().map(|run| run.map(judge).transpose()).collect()
}

/// The order to run them in, picked anew for each grading, so a test that counts its runs learns nothing. A spaced
/// copy comes after its bug: a test that remembers what it saw would learn from it which code that bug is in.
/// Why: #4066.
fn mixed(edited: &[EditedCopy]) -> Vec<usize> {
    use std::hash::BuildHasher;
    let seed = std::collections::hash_map::RandomState::new();
    let place = |i: usize| match edited[i].edit {
        Edit::Spaced(bug) => {
            let from = edited.iter().position(|e| e.edit == Edit::Bug(bug)).map_or(0, |at| seed.hash_one(at));
            from + seed.hash_one(i) % (u64::MAX - from).max(1)
        }
        _ => seed.hash_one(i),
    };
    let mut order: Vec<usize> = (0..edited.len()).collect();
    order.sort_by_key(|i| place(*i));
    order
}

/// A timeout or a red exit code alone counts as caught: Node exits 0 when only a `todo` fails. Why: #3994.
fn surviving_bugs(edited: &[EditedCopy], runs: &[Option<SuiteRun>]) -> Vec<usize> {
    let green = |run: &Option<SuiteRun>| run.as_ref().is_some_and(SuiteRun::green);
    let bug = |e: &EditedCopy| if let Edit::Bug(i) = e.edit { Some(i) } else { None };
    edited.iter().zip(runs).filter(|(_, run)| green(run)).filter_map(|(e, _)| bug(e)).collect()
}

fn survivor_problems(spec: &BehaviorsGrade, survived: &[usize]) -> Vec<String> {
    let mut by_behavior: Vec<(&str, Vec<String>)> = Vec::new();
    for i in survived {
        let (behavior, id) = (spec.mutants[*i].behavior.as_str(), format!("#{}", i + 1));
        match by_behavior.iter_mut().find(|(b, _)| *b == behavior) {
            Some((_, ids)) => ids.push(id),
            None => by_behavior.push((behavior, vec![id])),
        }
    }
    by_behavior.iter().map(|(b, ids)| format!("tests stay green with a planted bug in {b} (bug {})", ids.join(", "))).collect()
}

/// Whitespace edits miss a test that drops whitespace first, so the workload declares edits only running the code
/// sees through. Why: #3354, #3994.
fn control_problem(spec: &BehaviorsGrade, copy: &EditedCopy, run: &SuiteRun) -> String {
    let (file, ended) = (copy.file, run.describe());
    match copy.edit {
        Edit::Spaced(i) => format!(
            "the tests fail when bug {}'s code in {file} gains a space, which changes no behavior: they check the source \
             text, not its behavior ({ended})",
            i + 1
        ),
        Edit::Harmless(i) => format!(
            "the tests react to a harmless edit to the source (harmless edit {} in {file}: {}), which changes no \
             behavior ({ended})",
            i + 1,
            spec.harmless_edits[i].description
        ),
        _ => format!(
            "the tests fail on an edit that changes no behavior (a blank line added to the end of {file}): they check \
             the source text, not its behavior ({ended})"
        ),
    }
}

/// An edit the fixture's own passing tests fail on is the eval author's mistake, never the model's. Compared
/// with an unedited run, since a fixture's suite may start red. Why: #3994.
fn refuse_harmful_edit(
    input: &GradeInput,
    suite: &SuiteGrade,
    copies: &Copies,
    index: usize,
    edit: &HarmlessEdit,
    edited: &str,
) -> Result<()> {
    let (before, after) = copies.blamed(fixture_with_and_without(input, suite, copies, &edit.file, edited))?;
    if !edit_breaks_suite(&before, &after) {
        return Ok(());
    }
    bail!(
        "harmless edit {} ({}) of workload \"{}\" is not harmless: the fixture's own suite fails with it ({}). Fix \
         `verify.grade.behaviors.harmless_edits[{index}]` in the eval's workload",
        index + 1,
        edit.description,
        input.workload.unwrap_or("(unnamed)"),
        after.describe()
    )
}

/// The fixture's own suite, unedited and then with the edit.
fn fixture_with_and_without(
    input: &GradeInput,
    suite: &SuiteGrade,
    copies: &Copies,
    file: &str,
    edited: &str,
) -> Result<(SuiteRun, SuiteRun)> {
    let before = run_suite(input.runner, suite, input.fixture, &copies.fresh()?, "")?;
    let at = copies.fresh()?;
    write_planted(&copy_into(input.fixture, &at)?.join(file), edited)?;
    let after = run_suite_in(input.runner, suite, &at, Path::new("result"))?;
    Ok((before, after))
}

fn edit_breaks_suite(before: &SuiteRun, after: &SuiteRun) -> bool {
    let turned_red = before.green() && !after.green();
    turned_red || !no_longer_passing(before, after).is_empty()
}

/// A test that asserts the span's own text goes red on a doubled space; code does not. Skips the leading
/// indentation. Why: #3953.
fn respace(find: &str) -> Option<String> {
    let at = find
        .char_indices()
        .zip(find.chars().skip(1))
        .find(|((_, c), next)| !c.is_whitespace() && *next == ' ')
        .map(|((i, c), _)| i + c.len_utf8())?;
    Some(format!("{} {}", &find[..at], &find[at..]))
}

/// A declared edit: one planted bug or one harmless edit, as its refusals name it.
struct DeclaredEdit<'a> {
    name: String,
    what: &'a str,
    file: &'a str,
    find: &'a str,
    replace: &'a str,
}

fn declared_edits(spec: &BehaviorsGrade) -> Vec<DeclaredEdit<'_>> {
    let bugs = spec.mutants.iter().enumerate().map(|(i, m)| DeclaredEdit {
        name: format!("planted bug {}", i + 1),
        what: &m.behavior,
        file: &m.file,
        find: &m.find,
        replace: &m.replace,
    });
    let harmless = spec.harmless_edits.iter().enumerate().map(|(i, e)| DeclaredEdit {
        name: format!("harmless edit {}", i + 1),
        what: &e.description,
        file: &e.file,
        find: &e.find,
        replace: &e.replace,
    });
    bugs.chain(harmless).collect()
}

/// Each edit's text must be there exactly once.
fn edited_files(fixture: &Path, spec: &BehaviorsGrade) -> Result<std::collections::BTreeMap<String, String>> {
    if spec.mutants.is_empty() {
        bail!("verify.grade.behaviors declares no mutants");
    }
    let mut originals = std::collections::BTreeMap::new();
    for DeclaredEdit { name, what, file, find, .. } in declared_edits(spec) {
        if let Some(block) = planted_path_block(fixture, file)? {
            bail!("{name} cannot be written: the fixture {block}");
        }
        let original = fs::read_to_string(fixture.join(file))
            .with_context(|| format!("reading the fixture's {file} for {name}"))?;
        if original.matches(find).count() != 1 {
            bail!("{name} ({what}) no longer applies: its text is not in the fixture's {file} exactly once");
        }
        originals.insert(file.to_string(), original);
    }
    Ok(originals)
}

fn write_planted(target: &Path, content: &str) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(fs::write(target, content)?)
}

/// Whose fault it is depends on the tree (fixture: the eval's; result: the model's), so the caller says.
/// Why: #3774.
fn planted_path_block(dir: &Path, file: &str) -> Result<Option<String>> {
    let parts: Vec<_> = Path::new(file).components().collect();
    let mut walked = dir.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        let std::path::Component::Normal(name) = part else {
            bail!("the file to edit, {file}, is not a plain relative path");
        };
        walked.push(name);
        let Some(why) = fs::symlink_metadata(&walked).ok().and_then(|m| blocks(&m, i + 1 == parts.len())) else {
            continue;
        };
        let rel = walked.strip_prefix(dir).unwrap_or(&walked).display().to_string();
        return Ok(Some(format!("reaches {file} {why} ({rel})")));
    }
    Ok(None)
}

fn blocks(m: &fs::Metadata, last: bool) -> Option<&'static str> {
    if m.file_type().is_symlink() {
        Some("through a symlink")
    } else if m.is_dir() == last {
        Some(if last { "as a folder, not a file" } else { "through a file, not a folder" })
    } else {
        None
    }
}

pub(crate) fn final_reply(run_dir: &Path) -> Option<String> {
    // The runtime writes `<empty>` when the model gave no final answer.
    envelope(run_dir)?
        .get("final_assistant")?
        .as_str()
        .filter(|r| *r != "<empty>")
        .map(str::to_string)
}

pub(crate) fn result_kind(run_dir: &Path) -> Option<String> {
    envelope(run_dir)?
        .get("result")?
        .as_str()
        .map(str::to_string)
}

fn envelope(run_dir: &Path) -> Option<serde_json::Value> {
    let stdout = fs::read_to_string(run_dir.join("qa-reply.json")).ok()?;
    serde_json::from_str(crate::lab::scores::envelope_candidate(&stdout)).ok()
}

fn baseline_test_count(fixture: &Path) -> Option<u64> {
    let manifest = crate::lab::fixture::FixtureManifest::load_from_dir(fixture).ok()?;
    manifest.baseline.get("test_count")?.as_u64()
}

/// Never a verdict about the result: recorded as not graded, then the stop is passed on. Why: #3774.
#[derive(Debug)]
pub(crate) struct Interrupted;

/// A grading the RESULT made impossible is the model's work: a graded fail that is shared, never a `grader` row.
/// Why: #3774.
#[derive(Debug)]
pub(crate) struct ResultFault(String);

impl std::fmt::Display for ResultFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ResultFault {}

/// What the result made unreadable or blocked is a [`ResultFault`]; anything else is the machine's. Why: #3774.
pub(crate) fn on_result(e: anyhow::Error, what: &str) -> anyhow::Error {
    use std::io::ErrorKind::{IsADirectory, NotADirectory, PermissionDenied};
    let caused = e
        .chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| matches!(io.kind(), PermissionDenied | NotADirectory | IsADirectory));
    if caused {
        ResultFault(format!("{what} ({e})")).into()
    } else {
        e.context(what.to_string())
    }
}

pub(crate) const RESULT_CHECK: &str = "result";

fn fault_graded(e: anyhow::Error) -> Result<GradeRecord> {
    match e.downcast::<ResultFault>() {
        Ok(fault) => Ok(failed_row(RESULT_CHECK, fault.0)),
        Err(e) => Err(e),
    }
}

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted while running the suite")
    }
}

impl std::error::Error for Interrupted {}

/// `Err` when the grader could not grade at all.
pub(crate) fn try_grade_run(
    run_dir: &Path,
    spec: &GradeSpec,
    prompt: &str,
    fixture: &Path,
    result: &Path,
    dispatch: &DispatchEnd,
    runner: &Runner,
) -> Result<GradeRecord> {
    let work = run_dir.join(WORK_DIR);
    let _ = delete_copy::delete_copy(&work);
    let reply = final_reply(run_dir);
    let result_kind = result_kind(run_dir);
    let workload = RunManifest::read(run_dir).ok().and_then(|m| m.workload);
    let graded = fs::create_dir_all(&work)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            grade(&GradeInput {
                spec,
                workload: workload.as_deref(),
                prompt,
                fixture,
                result,
                dispatch,
                reply: reply.as_deref(),
                result_kind: result_kind.as_deref(),
                baseline_test_count: baseline_test_count(fixture),
                work: &work,
                runner,
            })
        });
    let _ = delete_copy::delete_copy(&work);
    graded
}

/// The one place an outcome becomes a record: a grader that cannot grade fails the run closed, and a stop is
/// handed back beside the record. Why: #3774.
pub(crate) fn grade_run(
    run_dir: &Path,
    spec: &GradeSpec,
    prompt: &str,
    fixture: &Path,
    result: &Path,
    dispatch: &DispatchEnd,
    runner: &Runner,
) -> (GradeRecord, Option<anyhow::Error>) {
    match try_grade_run(run_dir, spec, prompt, fixture, result, dispatch, runner).or_else(fault_graded) {
        Ok(record) => (record, None),
        Err(e) => no_grading(run_dir, e),
    }
}

/// The record, and the stop to pass on when that is why there is no grading.
fn no_grading(run_dir: &Path, e: anyhow::Error) -> (GradeRecord, Option<anyhow::Error>) {
    let e = or_stop(e);
    (cannot_grade(run_dir, &e), e.is::<Interrupted>().then_some(e))
}

/// What a stopped grading recorded, or would have: the terminal and the record say the same. Why: #3774.
pub(crate) fn stopped_details(run_dir: &Path, stop: &anyhow::Error) -> String {
    RunManifest::read(run_dir)
        .ok()
        .and_then(|m| m.verify_report().filter(|r| r.grade.is_some()).map(|r| r.details.clone()))
        .unwrap_or_else(|| summary(&cannot_grade(run_dir, stop)))
}

/// No verdict about the result, so `lab submit` refuses the run. Why: #3774.
pub(crate) const GRADER_CHECK: &str = "grader";

fn cannot_grade(run_dir: &Path, e: &anyhow::Error) -> GradeRecord {
    let run = run_dir.file_name().unwrap_or_default().to_string_lossy();
    not_graded(format!("could not be graded: {e:#}. To grade this run again: `darkmux lab grade {run} --record`"))
}

fn not_graded(evidence: String) -> GradeRecord {
    failed_row(GRADER_CHECK, evidence)
}

fn failed_row(id: &str, evidence: String) -> GradeRecord {
    GradeRecord {
        passed: false,
        checks: vec![GradeCheck {
            id: id.to_string(),
            passed: false,
            evidence,
            ..Default::default()
        }],
        ..Default::default()
    }
}

pub(crate) fn summary(record: &GradeRecord) -> String {
    if record.passed {
        return format!("graded: pass ({} checks)", record.checks.len());
    }
    if let Some(c) = record.checks.iter().find(|c| c.id == GRADER_CHECK) {
        return c.evidence.clone();
    }
    let failed: Vec<String> = record
        .checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| format!("{}: {}", c.id, c.evidence))
        .collect();
    format!("graded: fail ({})", failed.join("; "))
}

/// Taken before any of the result's code runs, so nothing it writes can change this. Why: #3354.
#[derive(Debug, Clone)]
pub struct Ungraded {
    pub passed: bool,
    pub details: String,
}

impl Ungraded {
    /// The ungraded verdict a first grading recorded, so a regrade never ANDs with its own.
    fn from_manifest(manifest: &RunManifest) -> Self {
        match manifest.verify_report() {
            Some(report) => match report.grade.as_ref() {
                Some(GradeRecord {
                    ungraded_passed: Some(passed),
                    ungraded_details,
                    ..
                }) => Self {
                    passed: *passed,
                    details: ungraded_details.clone().unwrap_or_default(),
                },
                _ => Self {
                    passed: report.passed,
                    details: report.details.clone(),
                },
            },
            None => Self {
                passed: true,
                details: String::new(),
            },
        }
    }
}

/// A `verify` that is not an object is refused rather than overwritten.
fn verify_report_mut(manifest: &mut RunManifest) -> Result<&mut ManifestVerifyReport> {
    if !matches!(manifest.verify, Some(Some(_))) {
        manifest.verify = Some(Some(ManifestVerify::Report(Box::new(ManifestVerifyReport {
            passed: true,
            details: String::new(),
            work_gate: None,
            grade: None,
            extras: Default::default(),
        }))));
    }
    match manifest.verify.as_mut() {
        Some(Some(ManifestVerify::Report(report))) => Ok(report.as_mut()),
        _ => bail!("manifest `verify` is not a JSON object: cannot record a grade"),
    }
}

/// The whole grader is in the eval document. Why: #3776.
fn grader_hash(loaded: &crate::workloads::types::LoadedWorkload) -> Option<String> {
    loaded.eval_document.as_ref().map(|d| d.workload_sha256.clone())
}

fn graded_details(ungraded: &Ungraded, record: &GradeRecord) -> String {
    let details = verdict_details(ungraded, record);
    match &record.regraded_because {
        Some(why) => format!("regraded by another grader than the run's own ({why}); {details}"),
        None => details,
    }
}

fn verdict_details(ungraded: &Ungraded, record: &GradeRecord) -> String {
    if ungraded.passed {
        summary(record)
    } else if ungraded.details.is_empty() {
        format!("ungraded check failed; {}", summary(record))
    } else {
        format!("{}; {}", ungraded.details, summary(record))
    }
}

/// The verdict is the ungraded one AND the grader's. Why: #3354.
pub(crate) fn record(
    run_dir: &Path,
    mut record: GradeRecord,
    ungraded: &Ungraded,
) -> Result<GradeRecord> {
    let mut manifest = RunManifest::read(run_dir)?;
    let report = verify_report_mut(&mut manifest)?;
    record.ungraded_passed = Some(ungraded.passed);
    record.ungraded_details = (!ungraded.passed).then(|| ungraded.details.clone());
    report.passed = ungraded.passed && record.passed;
    report.details = graded_details(ungraded, &record);
    report.grade = Some(record.clone());
    manifest.raise_schema_version(grade_schema_version(&record));
    manifest.write(run_dir)?;
    Ok(record)
}

/// v9 adds `verify.grade` (#3353), v10 its `criteria` (#3386), v11 its `ran_in` (#3832), v12 a criterion's
/// `not_graded` (#3994), v13 its `grader_sha256` and `regraded_because` (#3776).
fn grade_schema_version(record: &GradeRecord) -> u64 {
    if record.grader_sha256.is_some() || record.regraded_because.is_some() {
        return 13;
    }
    if record.criteria.iter().flatten().any(|c| c.not_graded) {
        return 12;
    }
    match (record.ran_in.is_some(), record.criteria.is_some()) {
        (true, _) => 11,
        (false, true) => 10,
        (false, false) => 9,
    }
}

/// In `isolation.tests`'s words, so the two compare. Why: #3832.
pub(crate) fn suite_placed(placement: &crate::providers::coding_task::RunPlacement, declared: Option<&str>) -> Option<String> {
    crate::providers::coding_task::run_isolation(declared, placement.tests_on_host, placement.sandbox.clone()).tests
}

/// Every graded run is recorded, one whose gate or prompt failed included. `placement` is the run's own, so the
/// suite runs where the run's tests did. `fixture_print` is [`files::fingerprint`] as the run started. Why: #3354, #3832.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply(
    run_dir: &Path,
    fixture: &Path,
    result: &Path,
    dispatch: &DispatchEnd,
    raw: Option<&crate::workloads::types::VerifyOutcome>,
    loaded: &crate::workloads::types::LoadedWorkload,
    gate: Result<Option<WorkGateResult>>,
    placement: Option<crate::providers::coding_task::RunPlacement>,
    fixture_print: Option<&str>,
) -> Result<Option<WorkGateResult>> {
    let Some(spec) = loaded
        .manifest
        .workload
        .verify
        .as_ref()
        .and_then(|v| v.grade.as_ref())
    else {
        return gate;
    };
    let coverage = loaded
        .manifest
        .workload
        .verify
        .as_ref()
        .and_then(|v| v.coverage_min_pct);
    let (ungraded, tests_added) = ungraded_verdict(spec, coverage, raw, gate);
    let placement = placement.unwrap_or_else(crate::providers::coding_task::RunPlacement::read);
    let runner = Runner::for_workload(loaded, &placement);
    let (mut graded, stopped) = match (crate::providers::coding_task::graded_prompt(loaded), &runner) {
        _ if fixture_moved(fixture, fixture_print) => (not_graded(FIXTURE_MOVED.into()), None),
        (Ok(prompt), Ok(runner)) => grade_run(run_dir, spec, &prompt, fixture, result, dispatch, runner),
        (Err(e), _) => no_grading(run_dir, anyhow!("resolving the prompt: {e:#}")),
        (_, Err(e)) => no_grading(run_dir, anyhow!("{e:#}")),
    };
    graded.ran_in = suite_placed(&placement, loaded.manifest.workload.image.as_deref());
    graded.grader_sha256 = grader_hash(loaded);
    note_suite_builds(run_dir, runner.as_ref().ok());
    let record = record_or_stop(run_dir, graded, &ungraded, stopped)?;
    let passed = ungraded.passed && record.passed;
    let details = RunManifest::read(run_dir)
        .ok()
        .and_then(|m| m.verify_report().map(|r| r.details.clone()))
        .unwrap_or_else(|| summary(&record));
    Ok(Some(WorkGateResult {
        passed,
        details,
        tests_added,
    }))
}

const FIXTURE_MOVED: &str = "could not be graded: the eval's folder changed while the run went on, so the grader would judge the run \
     by other files than it started from. Check the eval out at the run's commit in a folder of its own, then grade the \
     kept run with `darkmux lab grade <run> --record --fixture <that folder>`";

/// The grader reads the fixture itself, not the run's clone of it. Why: #3775.
fn fixture_moved(fixture: &Path, started: Option<&str>) -> bool {
    started.is_some_and(|s| files::fingerprint(fixture).ok().as_deref() != Some(s))
}

/// Best effort: provenance never fails a run. Why: #489, #3861.
fn note_suite_builds(run_dir: &Path, runner: Option<&Runner>) {
    if let Some(Err(e)) = runner.map(|r| record_suite_builds(run_dir, r)) {
        eprintln!("darkmux: warn: could not record the runtimes the grader's suite got: {e:#}");
    }
}

/// Set against what the run recorded, never the workload as it is now. Why: #3861.
fn record_suite_builds(run_dir: &Path, runner: &Runner) -> Result<()> {
    use crate::lab::runtimes::{add_builds, undeclared};
    let builds = runner.builds.borrow();
    let Some(got) = builds.as_ref() else {
        return Ok(());
    };
    let mut manifest = RunManifest::read(run_dir)?;
    let Some(isolation) = manifest.isolation.as_mut() else {
        return Ok(());
    };
    let got = undeclared(&isolation.runtimes, &Default::default(), got);
    add_builds(&mut isolation.default_runtimes, got);
    isolation.tests_never_started = false;
    manifest.write(run_dir)
}

/// Recorded first, then the stop is passed on, whether or not the record could be written. Why: #3774.
fn record_or_stop(
    run_dir: &Path,
    graded: GradeRecord,
    ungraded: &Ungraded,
    stopped: Option<anyhow::Error>,
) -> Result<GradeRecord> {
    let recorded = record(run_dir, graded, ungraded);
    match (stopped, recorded) {
        (None, recorded) => recorded,
        (Some(stop), Ok(_)) => Err(stop),
        (Some(stop), Err(e)) => Err(stop.context(format!("and the stopped grading could not be recorded: {e:#}"))),
    }
}

/// A grader `suite` supersedes the gate, which counts `node --test` output only. `coverage_min_pct` has no
/// grader check, so with one the gate's verdict stands. Why: #3953.
fn ungraded_verdict(
    spec: &GradeSpec,
    coverage_min_pct: Option<f32>,
    raw: Option<&crate::workloads::types::VerifyOutcome>,
    gate: Result<Option<WorkGateResult>>,
) -> (Ungraded, Option<i64>) {
    let from_raw = || {
        raw.map_or(
            Ungraded {
                passed: true,
                details: String::new(),
            },
            |v| Ungraded {
                passed: v.passed,
                details: v.details.clone(),
            },
        )
    };
    if spec.suite.is_some() && coverage_min_pct.is_none() {
        let added = gate.ok().flatten().and_then(|g| g.tests_added);
        return (from_raw(), added);
    }
    match gate {
        Ok(Some(g)) => (
            Ungraded {
                passed: g.passed,
                details: g.details,
            },
            g.tests_added,
        ),
        Ok(None) => (from_raw(), None),
        Err(e) => (
            Ungraded {
                passed: false,
                details: format!("verify gate could not be applied: {e:#}"),
            },
            None,
        ),
    }
}

pub struct Regrade {
    pub run_dir: PathBuf,
    pub record: GradeRecord,
    pub ungraded: Ungraded,
    pub recorded: bool,
}

/// What `lab grade` does with a verdict. Why: #3776.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recording<'a> {
    Show,
    /// Only the run's own grader records.
    Own,
    /// An eval's author records what a changed grader says of the run, and why.
    Regrade(&'a str),
}

impl From<bool> for Recording<'_> {
    fn from(record: bool) -> Self {
        if record { Self::Own } else { Self::Show }
    }
}

impl<'a> Recording<'a> {
    fn writes(self) -> bool {
        self != Self::Show
    }

    fn reason(self) -> Option<&'a str> {
        match self {
            Self::Regrade(why) => Some(why),
            _ => None,
        }
    }
}

/// Graded against what the run started from: the fixture must hash to the run's `baseline_hash`. Why: #3354.
pub fn regrade<'a>(run: &str, fixture: Option<&Path>, recording: impl Into<Recording<'a>>) -> Result<Regrade> {
    regrade_with(run, fixture, recording, &crate::lab::runtimes::in_image)
}

pub(crate) fn regrade_with<'a>(
    run: &str,
    fixture: Option<&Path>,
    recording: impl Into<Recording<'a>>,
    probe: crate::lab::runtimes::Probe,
) -> Result<Regrade> {
    let recording = recording.into();
    let run_dir = crate::lab::inspect::resolve_run_dir(run);
    let manifest = RunManifest::read(&run_dir)?;
    let ungraded = Ungraded::from_manifest(&manifest);
    let graded = grade_kept(&run_dir, &manifest, fixture, recording, probe)?;
    let record = if recording.writes() {
        self::record(&run_dir, graded, &ungraded)?
    } else {
        graded
    };
    Ok(Regrade {
        run_dir,
        record,
        ungraded,
        recorded: recording.writes(),
    })
}

/// A kept run's manifest is written only with a verdict the grader reached. When one is to be recorded, a moved
/// placement is refused first. Why: #3774, #3832.
fn grade_kept(
    run_dir: &Path,
    manifest: &RunManifest,
    fixture: Option<&Path>,
    recording: Recording,
    probe: crate::lab::runtimes::Probe,
) -> Result<GradeRecord> {
    let record = recording.writes();
    let loaded = graded_workload(run_dir, manifest, fixture, recording)?;
    let spec = declared_grade(&loaded)?;
    let (fixture_dir, result) = started_and_left(run_dir, manifest, fixture)?;
    let placement = placed_for_regrade(manifest, &loaded, record, probe)?;
    let (prompt, runner) = prompt_and_runner(&loaded, &placement)?;
    let mut graded = try_grade_run(run_dir, spec, &prompt, &fixture_dir, &result, &kept_dispatch(manifest), &runner).or_else(fault_graded)?;
    record.then(|| record_suite_builds(run_dir, &runner)).transpose()?;
    graded.ran_in = suite_placed(&placement, loaded.manifest.workload.image.as_deref());
    graded.grader_sha256 = grader_hash(&loaded);
    graded.regraded_because = recording.reason().map(str::to_string);
    Ok(graded)
}

/// What the run started from and what it left.
fn started_and_left(run_dir: &Path, manifest: &RunManifest, fixture: Option<&Path>) -> Result<(PathBuf, PathBuf)> {
    let result = kept_result(run_dir, manifest)?;
    Ok((run_fixture(run_dir, manifest, fixture, &result)?, result))
}

/// 1 when any run fails or cannot be graded, else 0.
pub fn grade_runs<'a>(runs: &[String], fixture: Option<&Path>, recording: impl Into<Recording<'a>>) -> i32 {
    let recording = recording.into();
    let mut code = 0;
    for run in runs {
        match regrade(run, fixture, recording) {
            Ok(graded) => {
                print!("{}", render(&graded));
                if !graded.passed() {
                    code = 1;
                }
            }
            Err(e) => {
                eprintln!("{run}: cannot grade: {e:#}");
                code = 1;
            }
        }
    }
    code
}

fn refuse_moved_grader(
    manifest: &RunManifest,
    loaded: &crate::workloads::types::LoadedWorkload,
    fixture: Option<&Path>,
    recording: Recording,
) -> Result<()> {
    match (moved_grader(manifest, grader_hash(loaded).as_deref(), fixture), recording) {
        (Some(why), Recording::Own) => bail!("not recorded: {why}"),
        (Some(why), Recording::Show) => eprintln!("darkmux lab grade: {why}"),
        (Some(_), Recording::Regrade(_)) => eprintln!("darkmux lab grade: {REGRADED}"),
        (None, Recording::Regrade(_)) => bail!("not recorded: {NOTHING_TO_REGRADE}"),
        (None, _) => {}
    }
    Ok(())
}

const REGRADED: &str = "recording another grader's verdict. `lab submit` refuses this run until its own grader records one again";

const NOTHING_TO_REGRADE: &str = "--regrade records the verdict of another grader than the run's own, and this is the run's own: \
     leave out --regrade";

/// Says so when `now`, the hash of the eval document to grade by, is not the run's. Why: #3776.
fn moved_grader(manifest: &RunManifest, now: Option<&str>, fixture: Option<&Path>) -> Option<String> {
    let ran = manifest.fixture.as_ref()?.extras.get("workload_sha256")?.as_str()?;
    (now != Some(ran)).then(|| {
        let whose = fixture.map_or_else(|| "installed now".to_string(), |f| format!("in {}", f.display()));
        format!(
            "the workload and grader {whose} are not the ones this run was made with, so a grade by them is not this \
             run's. A changed grader is a new version of the eval: commit it and run the eval again. To record a grade by \
             the run's own grader, check the eval out at the run's commit in a folder of its own and pass that folder with \
             --fixture; to only see a grade, run it without --record; to record what a changed grader says, marked as \
             that, add --regrade \"<why>\""
        )
    })
}

fn prompt_and_runner(
    loaded: &crate::workloads::types::LoadedWorkload,
    placement: &crate::providers::coding_task::RunPlacement,
) -> Result<(String, Runner)> {
    Ok((crate::providers::coding_task::graded_prompt(loaded)?, Runner::for_workload(loaded, placement)?))
}

/// Where the settings say now; when that is not where the run's tests ran, the note names both. Why: #3832.
pub(crate) fn regrade_placement(
    manifest: &RunManifest,
    declared: Option<&str>,
) -> (crate::providers::coding_task::RunPlacement, Option<String>) {
    let placement = crate::providers::coding_task::RunPlacement::read();
    let now = suite_placed(&placement, declared);
    let ran = manifest.isolation.as_ref().and_then(|i| i.tests.clone());
    let note = match (ran, now) {
        (Some(ran), Some(now)) if ran != now => Some(format!(
            "darkmux lab grade: this run's tests ran in `{ran}`; regrading in `{now}` \
             (the current `runtime.sandbox` and `runtime.tests_on_host`)"
        )),
        _ => None,
    };
    (placement, note)
}

/// A runtime the run did not measure is no drift. Why: #3832.
fn refuse_image_drift(
    ran: Option<&crate::lab::manifest::RunIsolation>,
    now: &std::collections::BTreeMap<String, String>,
    image: &str,
) -> Result<()> {
    let ran = ran.map(|i| &i.image_runtimes).into_iter().flatten();
    let moved: Vec<String> = ran
        .filter(|(name, version)| now.get(*name) != Some(*version))
        .map(|(name, version)| {
            let found = now.get(name).map_or("none", String::as_str);
            format!("{name} {version} (the run's) and {found} (in `{image}` now)")
        })
        .collect();
    if moved.is_empty() {
        return Ok(());
    }
    bail!(
        "not recorded: the image this regrade's suite runs in no longer has what the run measured in it: {}. A \
         grade on another build is not this run's grade; grade it without --record to see the result here",
        moved.join("; ")
    )
}

fn suite_in_image(placement: &crate::providers::coding_task::RunPlacement) -> bool {
    crate::lab::runtimes::in_docker(placement) && !placement.tests_on_host
}

/// Every refusal that comes before grading. A move without `--record` is said on stderr. Why: #3832.
fn placed_for_regrade(
    manifest: &RunManifest,
    loaded: &crate::workloads::types::LoadedWorkload,
    record: bool,
    probe: crate::lab::runtimes::Probe,
) -> Result<crate::providers::coding_task::RunPlacement> {
    let (placement, moved) = regrade_placement(manifest, loaded.manifest.workload.image.as_deref());
    match (record, moved) {
        (true, moved) => refuse_unrecordable(manifest, moved.as_deref())?,
        (false, Some(note)) => eprintln!("{note}"),
        (false, None) => {}
    }
    refuse_moved_runtimes(manifest, loaded, &placement, record)?;
    if record && suite_in_image(&placement) {
        let measured = crate::lab::runtimes::measure_in_image_of(loaded, &placement, probe)?;
        refuse_image_drift(manifest.isolation.as_ref(), &measured, crate::lab::runtimes::image_label(loaded))?;
    }
    Ok(placement)
}

/// Another declaration is refused only under `--record`; another build always is. Why: #3831, #3861.
fn refuse_moved_runtimes(
    manifest: &RunManifest,
    loaded: &crate::workloads::types::LoadedWorkload,
    placement: &crate::providers::coding_task::RunPlacement,
    record: bool,
) -> Result<()> {
    let ran = manifest.isolation.as_ref();
    let now = crate::lab::runtimes::supplied(&loaded.manifest.workload.runtimes, crate::lab::runtimes::supplied_here(placement));
    refuse_runtime_drift(ran, &now)?;
    if record {
        refuse_declaration_drift(ran, &now)?;
    }
    Ok(())
}

/// No grade of a run that recorded no placement could be shown to be where its tests ran. Why: #3832.
fn refuse_unrecordable(manifest: &RunManifest, moved: Option<&str>) -> Result<()> {
    if manifest.isolation.as_ref().and_then(|i| i.tests.as_ref()).is_none() {
        bail!(
            "not recorded: this run recorded no placement for its tests (a run from before darkmux 5.11, run \
             manifest 1.4), so no grade recorded now could be shown to have run where its tests did, and `lab \
             submit` would refuse the run; grade it without --record to see the result here"
        );
    }
    match moved {
        Some(note) => bail!("{}", record_refusal(note)),
        None => Ok(()),
    }
}

/// Why: #3832.
fn record_refusal(note: &str) -> String {
    let moved = note.strip_prefix("darkmux lab grade: ").unwrap_or(note);
    format!(
        "not recorded: {moved}. A grade recorded there would replace this run's verdict with one it did not reach \
         where it ran; set `runtime.sandbox` and `runtime.tests_on_host` as they were for the run and grade it \
         with --record again, or grade it without --record to see the result here"
    )
}

/// Covers what darkmux supplies; a runtime a Docker image supplies is the placement note's to say. Why: #3831.
fn refuse_runtime_drift(ran: Option<&crate::lab::manifest::RunIsolation>, now: &std::collections::BTreeMap<String, String>) -> Result<()> {
    let ran = ran.map(|i| &i.runtimes).into_iter().flatten();
    let moved: Vec<String> = ran
        .filter_map(|(name, version)| now.get(name).filter(|v| *v != version).map(|v| format!("{name} {version} (the run's) and {v} (this regrade's)")))
        .collect();
    if moved.is_empty() {
        return Ok(());
    }
    bail!(
        "this regrade would run the suite on another build than the run did: {}. A grade on another build is not \
         this run's grade; regrade with the darkmux that pins the run's build",
        moved.join("; ")
    )
}

/// Another build of a runtime both have is [`refuse_runtime_drift`]'s to name. Why: #3861.
fn refuse_declaration_drift(ran: Option<&crate::lab::manifest::RunIsolation>, now: &std::collections::BTreeMap<String, String>) -> Result<()> {
    let ran = ran.map(|i| i.runtimes.clone()).unwrap_or_default();
    let dropped = ran.iter().filter(|(name, _)| !now.contains_key(*name));
    let added = now.iter().filter(|(name, _)| !ran.contains_key(*name));
    let moved: Vec<String> = dropped
        .map(|(name, version)| format!("{name} {version} (the run's) and none (this regrade's)"))
        .chain(added.map(|(name, version)| format!("{name}, none (the run's) and {version} (this regrade's)")))
        .collect();
    if moved.is_empty() {
        return Ok(());
    }
    bail!(
        "not recorded: the runtimes darkmux supplies for this workload's `runtimes` are not the ones the run recorded: \
         {}. Declare them as they were for the run and grade it with --record again, or grade it without --record to \
         see the result here",
        moved.join("; ")
    )
}

fn declared_grade(loaded: &crate::workloads::types::LoadedWorkload) -> Result<&GradeSpec> {
    loaded
        .manifest
        .workload
        .verify
        .as_ref()
        .and_then(|v| v.grade.as_ref())
        .ok_or_else(|| anyhow!("workload \"{}\" declares no verify.grade", loaded.manifest.workload.id))
}

/// The manifest's path is a fallback: a run folder copied between machines still carries the first one's.
/// It must hash to `final_hash`, or it is not what the run produced. Why: #3953.
fn kept_result(run_dir: &Path, manifest: &RunManifest) -> Result<PathBuf> {
    let kept = run_dir.join("sandbox");
    let result = if kept.is_dir() {
        kept
    } else {
        manifest.sandbox.clone().map(PathBuf::from).unwrap_or(kept)
    };
    if !result.is_dir() {
        bail!("the run's sandbox is gone ({})", result.display());
    }
    if let Some(recorded) = manifest.final_hash_value() {
        let now = crate::lab::sandbox_hash::hash_sandbox_dir(&result)?;
        if now != recorded {
            bail!(
                "{} changed after the run (hash {now}, the run recorded {recorded}): it is not what the run produced",
                result.display()
            );
        }
    }
    Ok(result)
}

fn kept_dispatch(manifest: &RunManifest) -> DispatchEnd {
    match (&manifest.escalation, manifest.ok) {
        (Some(reason), _) => DispatchEnd::Escalated {
            reason: reason.clone(),
        },
        (None, Some(true)) => DispatchEnd::Completed,
        _ => DispatchEnd::Failed,
    }
}

/// An unknown key is refused as a lab run does, so a typo in `verify.grade` never drops a check (contract 7).
fn graded_workload(
    run_dir: &Path,
    manifest: &RunManifest,
    fixture: Option<&Path>,
    recording: Recording,
) -> Result<crate::workloads::types::LoadedWorkload> {
    let workload_id = manifest
        .workload
        .clone()
        .ok_or_else(|| anyhow!("{}: the manifest names no workload", run_dir.display()))?;
    let loaded = match checkout_workload(&workload_id, fixture)? {
        Some(loaded) => loaded,
        None => installed_workload(&workload_id)?,
    };
    refuse_moved_grader(manifest, &loaded, fixture, recording)?;
    Ok(loaded)
}

/// The checkout passed with `--fixture` brings its own grader: the installed one may have changed since. Why: #3776.
fn checkout_workload(id: &str, fixture: Option<&Path>) -> Result<Option<crate::workloads::types::LoadedWorkload>> {
    let Some(home) = fixture.and_then(crate::workloads::load::eval_home_at) else { return Ok(None) };
    crate::user_files::preflight_checkout(darkmux_types::config_enum::Scope::LabRun, &home, id)?;
    crate::workloads::load::load_from_evals(id, &[home])
}

fn installed_workload(id: &str) -> Result<crate::workloads::types::LoadedWorkload> {
    let user_root = crate::lab::paths::resolve(crate::lab::paths::ResolveScope::ForceUser).root;
    let loaded = crate::workloads::load::load(id, Some(&user_root));
    crate::user_files::preflight_workload(darkmux_types::config_enum::Scope::LabRun, None, loaded.as_ref().ok())?;
    loaded
}

/// Any checkout will do if it hashes to the run's `baseline_hash`. `kept` is the run's own sandbox. Why: #3354.
fn run_fixture(run_dir: &Path, manifest: &RunManifest, fixture: Option<&Path>, kept: &Path) -> Result<PathBuf> {
    let fixture_dir = match fixture {
        Some(f) => f.to_path_buf(),
        None => manifest
            .fixture
            .as_ref()
            .and_then(|f| f.source_path.clone().flatten())
            .map(PathBuf::from)
            .ok_or_else(|| {
                anyhow!(
                    "{}: the manifest names no fixture; pass --fixture",
                    run_dir.display()
                )
            })?,
    };
    let baseline = manifest.baseline_hash().ok_or_else(|| {
        anyhow!(
            "{}: the manifest records no baseline_hash",
            run_dir.display()
        )
    })?;
    if !crate::lab::sandbox_hash::is_same_start(&fixture_dir, kept, baseline)? {
        let now = crate::lab::sandbox_hash::hash_fixture_dir(&fixture_dir)?;
        bail!(
            "{} no longer matches what this run started from (hash {now}, the run recorded {baseline}): \
             check out the fixture at the run's commit and pass it with --fixture",
            fixture_dir.display()
        );
    }
    Ok(fixture_dir)
}

impl Regrade {
    /// The ungraded verdict AND the grader's.
    pub fn passed(&self) -> bool {
        self.ungraded.passed && self.record.passed
    }
}

/// A criterion that was not graded is never listed as missed. Why: #3994.
fn criteria_line(record: &GradeRecord) -> Option<String> {
    let criteria = record.criteria.as_ref()?;
    let met = criteria.iter().filter(|c| c.passed).count();
    let mut parts = vec![format!("{met} met")];
    for (word, not_graded) in [("missed", false), ("not graded", true)] {
        let ids: Vec<&str> =
            criteria.iter().filter(|c| !c.passed && c.not_graded == not_graded).map(|c| c.id.as_str()).collect();
        if !ids.is_empty() {
            parts.push(format!("{} {word} ({})", ids.len(), ids.join(", ")));
        }
    }
    Some(format!("criteria: {}", parts.join("; ")))
}

pub fn render(regrade: &Regrade) -> String {
    let mut out = String::new();
    p!(out, "{}", regrade.run_dir.display());
    for c in &regrade.record.checks {
        p!(
            out,
            "  {}  {:<15} {}",
            if c.passed { "PASS" } else { "FAIL" },
            c.id,
            c.evidence
        );
    }
    if !regrade.ungraded.passed {
        let why = match regrade.ungraded.details.as_str() {
            "" => "the verify command or work gate failed",
            d => d,
        };
        p!(out, "  FAIL  {:<15} {why}", "ungraded");
    }
    if let Some(line) = criteria_line(&regrade.record) {
        p!(out, "  {line}");
    }
    p!(
        out,
        "  verdict: {}{}",
        if regrade.passed() { "pass" } else { "fail" },
        if regrade.recorded {
            " (recorded in the run's manifest)"
        } else {
            ""
        }
    );
    out
}
