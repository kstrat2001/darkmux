//! A workload's grader, as data. Each check names the prompt sentences it grades, and one that is not in
//! the prompt word for word is refused. Why: #3353.

use serde::{Deserialize, Serialize};

/// `run_finished` always runs; the rest run only when declared. `portable` and `behaviors` need a `suite`.
/// Why: #3353.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct GradeSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite: Option<SuiteGrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeGrade>,
    /// The suite must also pass from a second copy at another path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portable: Option<AsksOnly>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<StyleGrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behaviors: Option<BehaviorsGrade>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<ReplyGrade>,
    /// Each criterion is recorded with the run as met or missed. Why: #3386.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criteria: Option<Vec<Criterion>>,
}

/// Met when every mutant that names it turns the suite red and every test in `tests` passes. Why: #3386.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct Criterion {
    /// A slug: lowercase letters, digits and `-`, at most 48 characters.
    pub id: String,
    /// At most 60 characters.
    pub name: String,
    /// What a run must do to meet it, at most 280 characters.
    pub description: String,
    pub source: CriterionSource,
    /// Test names, as the suite's report names them, that must all pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tests: Vec<String>,
}

/// `anchor` occurs exactly once in the file: the evals site links to the lines it spans. Why: #3386.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct CriterionSource {
    /// Relative to the repo root, plain names joined by `/`.
    pub path: String,
    /// At most 500 characters.
    pub anchor: String,
}

/// Written by the suite command to `${REPORT}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(crate) enum TestReport {
    /// JUnit XML: one `<testcase>` per test, `<failure>`/`<error>`/`<skipped>` inside.
    Junit,
}

/// Runs on a copy of the result. Green means exit 0, a readable report and no failing test. Why: #3353.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct SuiteGrade {
    pub asks: Vec<String>,
    /// A shell command run in the copy. `${REPORT}` is replaced with the path
    /// the report must be written to, outside the copy.
    pub command: String,
    pub report: TestReport,
    /// Also require more passing tests than the fixture's
    /// `baseline.test_count` (the prompt asks for tests to be added).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub more_than_baseline: bool,
    /// The bound on one run of the command. Default 120.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

/// A new file must match `may_add`, an `append_only` file may only gain lines, and any other change or
/// deletion fails. Why: #3353.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct ScopeGrade {
    pub asks: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub may_add: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub append_only: Vec<String>,
    /// An original line that is blank or starts with one of these may go from an `append_only` file: a comment
    /// is not a test. Why: #3353.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub comment_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct AsksOnly {
    pub asks: Vec<String>,
}

/// Every NEW file matching `files` must contain each of `must_contain`.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct StyleGrade {
    pub asks: Vec<String>,
    pub files: String,
    pub must_contain: Vec<String>,
}

/// Each mutant is applied to a copy, where the suite must go red. One pass or fail for the whole set.
/// Why: #3353.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct BehaviorsGrade {
    pub asks: Vec<String>,
    pub mutants: Vec<Mutant>,
    /// Edits that keep behavior: a suite that goes red on one reads the source text, and the check fails.
    /// Why: #3994.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harmless_edits: Vec<HarmlessEdit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct HarmlessEdit {
    /// What the edit does, such as "renames a local".
    pub description: String,
    /// Path relative to the fixture root.
    pub file: String,
    /// Text that occurs exactly once in the fixture's file.
    pub find: String,
    pub replace: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct Mutant {
    pub behavior: String,
    /// Path relative to the fixture root.
    pub file: String,
    /// Text that occurs exactly once in the fixture's file.
    pub find: String,
    pub replace: String,
    /// The `criteria` id this bug tests. Why: #3386.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub criterion: Option<String>,
}

/// `required`: the run must end with a final reply, whose content is not graded here. Why: #3353.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct ReplyGrade {
    pub asks: Vec<String>,
    pub required: bool,
}
