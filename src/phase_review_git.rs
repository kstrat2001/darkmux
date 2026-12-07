//! (#3740 review) Every git call one phase review makes, under one deadline.
//!
//! The review runs git in a work tree a run wrote. A run can turn a file git
//! reads into a FIFO (a `.gitignore`, or a file the repository's config
//! `include.path`s), and git then blocks on it forever, holding the QA gate
//! open. So, as `darkmux_crew::workspace_changes` does for the same listing
//! (#3236): the filter-driver read every call needs is bounded too, each
//! call gets what is left of the review's time, and a call past it is
//! killed and fails the review. Every call goes through
//! `darkmux_crew::bounded_command` (its own process group, registered,
//! killed whole, output capped), listings included: a listing the cap cut
//! is marked truncated. A review that could not read its change is a
//! failed review, never a `clean` one.

use anyhow::Result;
use darkmux_crew::bounded_command::{run_bounded, run_bounded_capped, Bounded};
use darkmux_types::host_git::HostGit;
use std::process::Command;
use std::time::{Duration, Instant};

/// #3236's settings for a measuring call (no auto gc or maintenance, no
/// split index), and no untracked cache written into the index.
fn review_config() -> Vec<&'static str> {
    let mut config = darkmux_crew::workspace_changes::MEASURE_GIT_CONFIG.to_vec();
    config.push("core.untrackedCache=false");
    config
}

/// A git call that ran to the end within the bound.
pub(crate) struct Finished {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// The output cap cut stdout: it is not whole.
    pub cut: bool,
}

/// `git` for one review, every call bounded by the review's deadline.
pub(crate) struct ReviewGit {
    git: HostGit,
    deadline: Option<Instant>,
    seconds: u64,
}

impl ReviewGit {
    pub(crate) fn new(git: &HostGit, timeout: Duration) -> Self {
        ReviewGit { git: git.clone().with_config(&review_config()), deadline: Instant::now().checked_add(timeout), seconds: timeout.as_secs() }
    }

    /// The directory git runs in: the work tree under review.
    pub(crate) fn dir(&self) -> &std::path::Path {
        self.git.dir()
    }

    fn timed_out(&self, sub: &str) -> anyhow::Error {
        anyhow::anyhow!("git {sub} did not finish within {} s, the review's time bound", self.seconds)
    }

    /// The time left for `sub`; an error once the deadline has passed.
    fn left(&self, sub: &str) -> Result<Duration> {
        let left = self.deadline.map_or(darkmux_crew::bounded_command::UNBOUNDED, |d| d.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return Err(self.timed_out(sub));
        }
        Ok(left)
    }

    /// `git <args>`, its filter drivers read now under the bound.
    fn command(&self, sub: &str, args: &[&str]) -> Result<Command> {
        let drivers = self.drivers(sub)?;
        Ok(self.git.command_with_drivers(args, &drivers))
    }

    /// The filter drivers the repository's config defines, read under the
    /// bound for `sub`.
    fn drivers(&self, sub: &str) -> Result<Vec<String>> {
        let read = run_bounded(self.git.filter_drivers_command(), self.left(sub)?);
        drivers_from(read).map_err(|how| self.failure(sub, how))
    }

    /// The error for a git call that did not finish well: past the
    /// deadline, or as [`unfinished_words`] says.
    fn failure(&self, sub: &str, how: Bounded) -> anyhow::Error {
        if matches!(how, Bounded::TimedOut { .. }) {
            return self.timed_out(sub);
        }
        anyhow::anyhow!(unfinished_words(sub, how))
    }

    /// Run `git <args>` to its end within the bound. An error when it could
    /// not start or did not finish; a git that exited non-zero is
    /// `Finished` with `success: false`, for the caller to word.
    pub(crate) fn output(&self, args: &[&str]) -> Result<Finished> {
        self.output_capped(args, darkmux_crew::bounded_command::OUTPUT_CAP_BYTES)
    }

    /// [`ReviewGit::output`] keeping at most `cap` bytes of stdout.
    pub(crate) fn output_capped(&self, args: &[&str], cap: usize) -> Result<Finished> {
        let sub = args.first().copied().unwrap_or("(none)");
        let ran = run_bounded_capped(self.command(sub, args)?, self.left(sub)?, cap);
        finished(ran).map_err(|how| self.failure(sub, how))
    }

    /// Whether the index holds a gitlink (submodule), from `ls-files
    /// --stage` scanned as it streams with #3236's
    /// `workspace_changes::git_tree::has_gitlinks` (stops at the first, so
    /// no index is too large to answer), bounded by the deadline.
    pub(crate) fn has_gitlinks(&self) -> Result<bool> {
        let cmd = self.command("ls-files", &["ls-files", "-z", "--stage"])?;
        darkmux_crew::workspace_changes::git_tree::has_gitlinks(cmd, self.left("ls-files")?)
            .map_err(|e| anyhow::anyhow!("checking the index for submodules: {e}"))
    }

    /// The NUL-separated entries `git <args>` lists, at most `max` of them,
    /// through the same bounded runner as [`ReviewGit::output`] (its own
    /// process group, killed whole past the deadline, its output capped).
    /// An error when git failed or did not finish.
    pub(crate) fn entries(&self, args: &[&str], max: usize) -> Result<Entries> {
        self.entries_capped(args, max, darkmux_crew::bounded_command::OUTPUT_CAP_BYTES)
    }

    /// [`ReviewGit::entries`] keeping at most `cap` bytes of output.
    pub(crate) fn entries_capped(&self, args: &[&str], max: usize, cap: usize) -> Result<Entries> {
        let sub = args.first().copied().unwrap_or("(none)");
        let out = self.output_capped(args, cap)?;
        if !out.success {
            let code = out.code.map_or("by signal".to_string(), |c| c.to_string());
            anyhow::bail!("git {sub} failed (exit {code})");
        }
        Ok(split_entries(&out.stdout, out.cut, max))
    }
}

/// The driver names a finished `git config` read printed (none when it
/// found none, its exit 1); a read that did not finish, back as it was.
fn drivers_from(read: Bounded) -> std::result::Result<Vec<String>, Bounded> {
    let Bounded::Finished { success, stdout, .. } = read else { return Err(read) };
    Ok(driver_names(success, &stdout))
}

/// The driver names a `git config` read printed; none when it failed.
fn driver_names(success: bool, stdout: &[u8]) -> Vec<String> {
    if success { darkmux_types::host_git::filter_drivers_in(stdout) } else { Vec::new() }
}

/// A bounded run that finished, as [`Finished`]; one that did not, back as
/// it was.
fn finished((ran, cut): (Bounded, darkmux_crew::bounded_command::OutputCut)) -> std::result::Result<Finished, Bounded> {
    let Bounded::Finished { success, code, stdout, stderr } = ran else { return Err(ran) };
    Ok(Finished { success, code, stdout, stderr, cut: cut.stdout > 0 })
}

/// What happened to a git call that did not finish within the bound's
/// terms, other than the deadline: it could not start, or [`exit_words`].
fn unfinished_words(sub: &str, how: Bounded) -> String {
    let Bounded::SpawnFailed(e) = how else { return exit_words(sub, how) };
    format!("running git {sub}: {e}")
}

/// A git call that exited (with its code), or one a signal stopped.
fn exit_words(sub: &str, how: Bounded) -> String {
    if let Bounded::Finished { code, .. } = how {
        format!("git {sub} failed (exit {code:?})")
    } else {
        format!("git {sub} was stopped by a signal")
    }
}

/// A listing's entries, and whether any were left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Entries {
    pub kept: Vec<Vec<u8>>,
    /// Entries were left out: by the output cap, or past the most kept.
    /// The listing is then not a complete one.
    pub truncated: bool,
}

/// Split `-z` output into entries, at most `max`. Output the cap `cut` is
/// read only up to the runner's cut note, and its last, partial entry is
/// dropped: what remains is whole, and marked truncated.
pub(crate) fn split_entries(stdout: &[u8], cut: bool, max: usize) -> Entries {
    let mut whole = stdout;
    if cut {
        let note = format!("\n{}", darkmux_crew::bounded_command::CUT_NOTE_PREFIX);
        let head = whole.windows(note.len()).position(|w| w == note.as_bytes()).unwrap_or(whole.len());
        whole = &whole[..head];
        whole = &whole[..whole.iter().rposition(|b| *b == 0).map_or(0, |i| i + 1)];
    }
    let mut entries = whole.split(|b| *b == 0).filter(|e| !e.is_empty());
    let kept: Vec<Vec<u8>> = entries.by_ref().take(max).map(<[u8]>::to_vec).collect();
    Entries { truncated: cut || entries.next().is_some(), kept }
}

#[cfg(test)]
#[path = "phase_review_git_tests.rs"]
mod tests;
