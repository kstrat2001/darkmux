use super::*;
use darkmux_crew::bounded_command::OutputCut;

fn finished(success: bool, code: Option<i32>, stdout: &[u8]) -> Bounded {
    Bounded::Finished { success, code, stdout: stdout.to_vec(), stderr: Vec::new() }
}

/// (#3740 CRAP follow-up) Every way a git call can end without finishing
/// well, past the deadline, has its own words: it could not start, a
/// signal stopped it, or it exited with a code.
#[test]
fn every_unfinished_git_call_has_its_own_words() {
    let spawn = Bounded::SpawnFailed(std::io::Error::other("no git here"));
    assert_eq!(unfinished_words("ls-files", spawn), "running git ls-files: no git here");
    assert_eq!(unfinished_words("ls-files", Bounded::Interrupted), "git ls-files was stopped by a signal");
    assert_eq!(unfinished_words("ls-files", finished(false, Some(128), b"")), "git ls-files failed (exit Some(128))");
}

/// A call past the deadline names the review's whole bound; any other
/// outcome is worded by `unfinished_words`.
#[test]
fn a_failure_past_the_deadline_names_the_bound() {
    let dir = tempfile::TempDir::new().unwrap();
    let git = ReviewGit::new(&HostGit::trusted(dir.path()), Duration::from_secs(7));
    let late = git.failure("diff", Bounded::TimedOut { seconds: 3 }).to_string();
    assert_eq!(late, "git diff did not finish within 7 s, the review's time bound");
    assert_eq!(git.failure("diff", Bounded::Interrupted).to_string(), "git diff was stopped by a signal");
}

/// A `git config` read that finished gives its driver names (none when it
/// found none and exited 1); one that did not finish comes back as it was.
#[test]
fn driver_names_come_only_from_a_finished_read() {
    let listed = b"local\0filter.lfs.clean\ngit-lfs clean -- %f\0";
    assert_eq!(drivers_from(finished(true, Some(0), listed)).unwrap(), vec!["lfs".to_string()]);
    assert_eq!(drivers_from(finished(false, Some(1), listed)).unwrap(), Vec::<String>::new());
    assert!(matches!(drivers_from(Bounded::Interrupted), Err(Bounded::Interrupted)));
}

/// A run that finished is kept with whether the cap cut its stdout; one
/// that did not comes back as it was.
#[test]
fn only_a_finished_run_is_a_finished_output() {
    let cut = OutputCut { stdout: 5, stderr: 0 };
    let out = super::finished((finished(true, Some(0), b"x"), cut)).unwrap();
    assert!(out.success && out.cut && out.stdout == b"x");
    assert!(!super::finished((finished(true, Some(0), b"x"), OutputCut::default())).unwrap().cut);
    assert!(matches!(super::finished((Bounded::TimedOut { seconds: 1 }, cut)), Err(Bounded::TimedOut { .. })));
}
