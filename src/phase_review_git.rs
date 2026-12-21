//! Every git call one phase review makes, under one deadline: a run can turn a file git reads into a FIFO.
//! A review that could not read its change fails, never `clean`. Why: #3740, #3236.

use anyhow::Result;
use darkmux_crew::bounded_command::{run_bounded, run_bounded_capped, Bounded};
use darkmux_types::host_git::HostGit;
use std::process::Command;
use std::time::{Duration, Instant};

/// Why: #3236.
fn review_config() -> Vec<&'static str> {
    let mut config = darkmux_crew::workspace_changes::MEASURE_GIT_CONFIG.to_vec();
    config.push("core.untrackedCache=false");
    config
}

pub(crate) struct Finished {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub cut: bool,
}

pub(crate) struct ReviewGit {
    git: HostGit,
    deadline: Option<Instant>,
    seconds: u64,
}

impl ReviewGit {
    pub(crate) fn new(git: &HostGit, timeout: Duration) -> Self {
        ReviewGit { git: git.clone().with_config(&review_config()), deadline: Instant::now().checked_add(timeout), seconds: timeout.as_secs() }
    }

    pub(crate) fn dir(&self) -> &std::path::Path {
        self.git.dir()
    }

    fn timed_out(&self, sub: &str) -> anyhow::Error {
        anyhow::anyhow!("git {sub} did not finish within {} s, the review's time bound", self.seconds)
    }

    fn left(&self, sub: &str) -> Result<Duration> {
        let left = self.deadline.map_or(darkmux_crew::bounded_command::UNBOUNDED, |d| d.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            return Err(self.timed_out(sub));
        }
        Ok(left)
    }

    fn command(&self, sub: &str, args: &[&str]) -> Result<Command> {
        let drivers = self.drivers(sub)?;
        Ok(self.git.command_with_drivers(args, &drivers))
    }

    fn drivers(&self, sub: &str) -> Result<Vec<String>> {
        let read = run_bounded(self.git.filter_drivers_command(), self.left(sub)?);
        drivers_from(read).map_err(|how| self.failure(sub, how))
    }

    fn failure(&self, sub: &str, how: Bounded) -> anyhow::Error {
        if matches!(how, Bounded::TimedOut { .. }) {
            return self.timed_out(sub);
        }
        anyhow::anyhow!(unfinished_words(sub, how))
    }

    /// A non-zero exit is `Finished` with `success: false`; an error only when git could not start or finish.
    pub(crate) fn output(&self, args: &[&str]) -> Result<Finished> {
        self.output_capped(args, darkmux_crew::bounded_command::OUTPUT_CAP_BYTES)
    }

    pub(crate) fn output_capped(&self, args: &[&str], cap: usize) -> Result<Finished> {
        let sub = args.first().copied().unwrap_or("(none)");
        let ran = run_bounded_capped(self.command(sub, args)?, self.left(sub)?, cap);
        finished(ran).map_err(|how| self.failure(sub, how))
    }

    /// Stops at the first gitlink, so no index is too large to answer. Why: #3236.
    pub(crate) fn has_gitlinks(&self) -> Result<bool> {
        let cmd = self.command("ls-files", &["ls-files", "-z", "--stage"])?;
        darkmux_crew::workspace_changes::git_tree::has_gitlinks(cmd, self.left("ls-files")?)
            .map_err(|e| anyhow::anyhow!("checking the index for submodules: {e}"))
    }

    pub(crate) fn entries(&self, args: &[&str], max: usize) -> Result<Entries> {
        self.entries_capped(args, max, darkmux_crew::bounded_command::OUTPUT_CAP_BYTES)
    }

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

/// `git config` exits 1 when it finds none: no drivers, not a failure.
fn drivers_from(read: Bounded) -> std::result::Result<Vec<String>, Bounded> {
    let Bounded::Finished { success, stdout, .. } = read else { return Err(read) };
    Ok(driver_names(success, &stdout))
}

fn driver_names(success: bool, stdout: &[u8]) -> Vec<String> {
    if success { darkmux_types::host_git::filter_drivers_in(stdout) } else { Vec::new() }
}

fn finished((ran, cut): (Bounded, darkmux_crew::bounded_command::OutputCut)) -> std::result::Result<Finished, Bounded> {
    let Bounded::Finished { success, code, stdout, stderr } = ran else { return Err(ran) };
    Ok(Finished { success, code, stdout, stderr, cut: cut.stdout > 0 })
}

fn unfinished_words(sub: &str, how: Bounded) -> String {
    let Bounded::SpawnFailed(e) = how else { return exit_words(sub, how) };
    format!("running git {sub}: {e}")
}

fn exit_words(sub: &str, how: Bounded) -> String {
    if let Bounded::Finished { code, .. } = how {
        format!("git {sub} failed (exit {code:?})")
    } else {
        format!("git {sub} was stopped by a signal")
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Entries {
    pub kept: Vec<Vec<u8>>,
    pub truncated: bool,
}

/// Cut output is read only up to the runner's cut note, its partial last entry dropped.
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
