//! (#3740 review) Every git call one phase review makes, under one deadline.
//!
//! The review runs git in a work tree a run wrote. A run can turn a file git
//! reads into a FIFO (a `.gitignore`, or a file the repository's config
//! `include.path`s), and git then blocks on it forever, holding the QA gate
//! open. So, as `darkmux_crew::workspace_changes` does for the same listing
//! (#3236): the filter-driver read every call needs is bounded too, each
//! call gets what is left of the review's time, and a call past it is
//! killed and fails the review. A review that could not read its change is
//! a failed review, never a `clean` one.

use anyhow::Result;
use darkmux_crew::bounded_command::{run_bounded, run_bounded_with_cuts, Bounded};
use darkmux_types::host_git::HostGit;
use std::io::Read;
use std::process::{ChildStdout, Command, Stdio};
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
        let drivers = match run_bounded(self.git.filter_drivers_command(), self.left(sub)?) {
            Bounded::Finished { success: true, stdout, .. } => darkmux_types::host_git::filter_drivers_in(&stdout),
            Bounded::Finished { .. } => Vec::new(),
            other => return Err(self.failure(sub, other)),
        };
        Ok(self.git.command_with_drivers(args, &drivers))
    }

    fn failure(&self, sub: &str, how: Bounded) -> anyhow::Error {
        match how {
            Bounded::TimedOut { .. } => self.timed_out(sub),
            Bounded::Interrupted => anyhow::anyhow!("git {sub} was stopped by a signal"),
            Bounded::SpawnFailed(e) => anyhow::anyhow!("running git {sub}: {e}"),
            Bounded::Finished { code, .. } => anyhow::anyhow!("git {sub} failed (exit {code:?})"),
        }
    }

    /// Run `git <args>` to its end within the bound. An error when it could
    /// not start or did not finish; a git that exited non-zero is
    /// `Finished` with `success: false`, for the caller to word.
    pub(crate) fn output(&self, args: &[&str]) -> Result<Finished> {
        let sub = args.first().copied().unwrap_or("(none)");
        match run_bounded_with_cuts(self.command(sub, args)?, self.left(sub)?) {
            (Bounded::Finished { success, code, stdout, stderr }, cut) => Ok(Finished { success, code, stdout, stderr, cut: cut.stdout > 0 }),
            (other, _) => Err(self.failure(sub, other)),
        }
    }

    /// Run `git <args>` and fold its stdout with `fold` as it streams (so a
    /// long listing is never held whole), within the bound: past it git is
    /// killed and this is an error. A git that fails is an error too.
    pub(crate) fn stream<T: Send + 'static>(
        &self,
        args: &[&str],
        fold: impl FnOnce(ChildStdout) -> std::io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let sub = args.first().copied().unwrap_or("(none)");
        let mut cmd = self.command(sub, args)?;
        let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| anyhow::anyhow!("running git {sub}: {e}"))?;
        let stdout = child.stdout.take().expect("piped above");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(fold(stdout));
        });
        let folded = match self.await_fold(sub, &rx) {
            Ok(folded) => folded,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let status = child.wait().map_err(|e| anyhow::anyhow!("waiting on git {sub}: {e}"))?;
        anyhow::ensure!(status.success(), "git {sub} failed ({status})");
        folded.map_err(|e| anyhow::anyhow!("reading git {sub}: {e}"))
    }

    /// The fold's result, or an error once the deadline passed or darkmux
    /// was interrupted.
    fn await_fold<T>(&self, sub: &str, rx: &std::sync::mpsc::Receiver<std::io::Result<T>>) -> Result<std::io::Result<T>> {
        use std::sync::mpsc::RecvTimeoutError;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(folded) => return Ok(folded),
                Err(RecvTimeoutError::Disconnected) => anyhow::bail!("reading git {sub}: the reader stopped"),
                Err(RecvTimeoutError::Timeout) if darkmux_types::interrupt::is_set() => anyhow::bail!("git {sub} was stopped by a signal"),
                Err(RecvTimeoutError::Timeout) => {
                    self.left(sub)?;
                }
            }
        }
    }
}

/// Read `out` to its end, split at NULs, keeping at most `max` entries and
/// counting them all. Reads to the end, so git never blocks on a full pipe.
pub(crate) fn split_z(out: impl Read, max: usize) -> std::io::Result<(Vec<Vec<u8>>, usize)> {
    use std::io::BufRead;
    let mut kept = Vec::new();
    let mut total = 0;
    for entry in std::io::BufReader::new(out).split(0) {
        let entry = entry?;
        if entry.is_empty() {
            continue;
        }
        total += 1;
        if kept.len() < max {
            kept.push(entry);
        }
    }
    Ok((kept, total))
}
