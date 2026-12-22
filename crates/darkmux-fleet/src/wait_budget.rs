//! One budget for a waited-on job's connection, read by sender and receiver, so a connection never ends
//! while its sender is still owed the answer. Why: #3429.

use crate::job::{WorkJob, MAX_WORK_TIMEOUT_SECONDS};
use std::time::Duration;

/// Past the job's run: the receiver's bookkeeping and the answer's trip back.
pub const ANSWER_SLACK: Duration = Duration::from_secs(120);

/// The longer of the two, because the sender cannot see which sandbox the target runs: #3429.
pub const SANDBOX_FIRST_USE: Duration = longer(
    darkmux_crew::runtime_image::PULL_TIMEOUT,
    darkmux_crew::managed_toolchain::FIRST_USE_BOUND,
);

const fn longer(a: Duration, b: Duration) -> Duration {
    if a.as_nanos() >= b.as_nanos() {
        a
    } else {
        b
    }
}

/// The receiver bounds the whole body's arrival from it.
pub const SUBMISSION_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// The least time any waited-on job may wait for its seat, one at the timeout cap included.
pub const QUEUE_ROOM: Duration = Duration::from_secs(300);

pub const CONNECTION_LIFETIME: Duration = Duration::from_secs(MAX_WORK_TIMEOUT_SECONDS as u64)
    .saturating_add(SANDBOX_FIRST_USE)
    .saturating_add(ANSWER_SLACK)
    .saturating_add(QUEUE_ROOM);

/// A value, so tests can shorten every bound together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitBudget {
    pub first_use: Duration,
    pub answer_slack: Duration,
    pub connection_lifetime: Duration,
}

impl WaitBudget {
    pub const PRODUCTION: WaitBudget = WaitBudget {
        first_use: SANDBOX_FIRST_USE,
        answer_slack: ANSWER_SLACK,
        connection_lifetime: CONNECTION_LIFETIME,
    };

    /// A single-shot job starts no sandbox, so it has no first-use setup.
    pub fn run_needs(&self, job: &WorkJob) -> Duration {
        self.overhead(job) + Duration::from_secs(u64::from(job.timeout_seconds))
    }

    fn overhead(&self, job: &WorkJob) -> Duration {
        let first_use = if job.single_shot.is_some() {
            Duration::ZERO
        } else {
            self.first_use
        };
        first_use + self.answer_slack
    }

    pub fn queue_room(&self, job: &WorkJob) -> Duration {
        self.connection_lifetime.saturating_sub(self.run_needs(job))
    }

    /// `Err` names the bound and the longest timeout that fits.
    pub fn fits(&self, job: &WorkJob) -> Result<(), String> {
        let needs = self.run_needs(job);
        if needs <= self.connection_lifetime {
            return Ok(());
        }
        let longest = self
            .connection_lifetime
            .saturating_sub(self.overhead(job))
            .as_secs();
        Err(format!(
            "a waited-on job with a {}s timeout needs {needs:?} of one connection (its timeout, then \
             {:?} for the sandbox's first-use setup and {:?} for the answer), and a connection here \
             lives at most {:?}; send it with a timeout of at most {longest}s, or without waiting",
            job.timeout_seconds,
            needs - self.answer_slack - Duration::from_secs(u64::from(job.timeout_seconds)),
            self.answer_slack,
            self.connection_lifetime,
        ))
    }
}

/// A read deadline, so each `queued` line restarts it. An agentic job runs on the receiver's own inactivity
/// budget and can outlast it; the sender then reports the answer lost. Why: #3429.
pub fn reply_wait(job: &WorkJob, wait: bool) -> Duration {
    if !wait {
        return ACKNOWLEDGMENT_WAIT;
    }
    WaitBudget::PRODUCTION.run_needs(job)
}

const ACKNOWLEDGMENT_WAIT: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::*;

    fn job(timeout_seconds: u32, single_shot: bool) -> WorkJob {
        let mut j = crate::build_work_job(
            "studio".into(),
            "coder".into(),
            "hi".into(),
            crate::test_session("s"),
            None,
            None,
            None,
            timeout_seconds,
            None,
        );
        j.single_shot = single_shot.then_some(crate::SingleShotJob {
            humor: 0,
            surface: darkmux_flow::payload::RadioSurface::Cli,
            max_completion_tokens: 512,
        });
        j
    }

    /// Why: #3647.
    #[test]
    fn every_timeout_up_to_the_cap_fits_with_room_to_queue() {
        for single_shot in [false, true] {
            for t in [1, 60, 300, 600, 1800, MAX_WORK_TIMEOUT_SECONDS] {
                let j = job(t, single_shot);
                assert_eq!(WaitBudget::PRODUCTION.fits(&j), Ok(()), "--timeout {t}");
                assert!(
                    WaitBudget::PRODUCTION.queue_room(&j) >= QUEUE_ROOM,
                    "--timeout {t}, single-shot {single_shot}"
                );
            }
        }
    }

    #[test]
    fn the_queue_window_leaves_the_run_its_needs() {
        let j = job(300, false);
        let b = WaitBudget::PRODUCTION;
        assert_eq!(b.queue_room(&j) + b.run_needs(&j), CONNECTION_LIFETIME);
        assert_eq!(
            b.run_needs(&j),
            Duration::from_secs(300) + SANDBOX_FIRST_USE + ANSWER_SLACK
        );
        assert_eq!(
            reply_wait(&j, true),
            b.run_needs(&j),
            "the sender waits what the receiver leaves room for"
        );
    }

    #[test]
    fn a_job_that_cannot_fit_names_the_bound() {
        let b = WaitBudget {
            first_use: Duration::from_secs(10),
            answer_slack: Duration::from_secs(5),
            connection_lifetime: Duration::from_secs(60),
        };
        assert_eq!(
            b.fits(&job(45, false)),
            Ok(()),
            "45 + 10 + 5 is exactly the lifetime"
        );
        let why = b.fits(&job(46, false)).unwrap_err();
        assert!(why.contains("46s timeout needs 61s"), "{why}");
        assert!(
            why.contains("10s for the sandbox's first-use setup and 5s for the answer"),
            "{why}"
        );
        assert!(why.contains("lives at most 60s"), "{why}");
        assert!(why.contains("at most 45s"), "{why}");
        assert_eq!(
            b.fits(&job(55, true)),
            Ok(()),
            "a single-shot job sets up no sandbox"
        );
    }
}
