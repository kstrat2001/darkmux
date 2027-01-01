//! (#2361) Bounded execution of one operator-supplied shell command a step runs: its own process group killed at
//! expiry, its pid registered with `child_registry`, its leftovers killed, its output capped (#3651).

use std::process::Command;
use std::time::{Duration, Instant};

/// Short enough that a caught signal ends the child within a blink, long enough that a long suite wakes rarely.
const POLL: Duration = Duration::from_millis(50);

/// Only reachable when something the command spawned still holds the pipe open after the command exited.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The two pipes have different types; this keeps the one drain body shared between them.
enum DrainSource {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

/// Read under one lock so the two always agree.
fn snapshot(buf: &std::sync::Mutex<CappedStream>, name: &str) -> (Vec<u8>, u64) {
    buf.lock().map(|b| (b.to_bytes(name), b.cut())).unwrap_or_default()
}

/// Zero for a stream that fit, and for every other outcome.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutputCut {
    pub stdout: u64,
    pub stderr: u64,
}

/// So a reader that fails on cut text (a JSON parse) can say the text was cut, not only that it is malformed.
pub const CUT_NOTE_PREFIX: &str = "[darkmux cut ";

pub fn carries_cut_note(text: &str) -> bool {
    text.contains(CUT_NOTE_PREFIX)
}

/// (#3651) Sized for every reader of that output; at the dispatch-free concurrency default of 8 a mission holds at
/// most 16 MiB of it. Why: #3914.
pub const OUTPUT_CAP_BYTES: usize = 1024 * 1024;

/// (#3651) Three quarters of the cap to the head, one quarter to the tail, the split `cap_result_middle` uses.
/// Why: #3914.
struct CappedStream {
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total: u64,
    cap: usize,
}

impl CappedStream {
    fn new(cap: usize) -> Self {
        Self { head: Vec::new(), tail: std::collections::VecDeque::new(), total: 0, cap }
    }

    fn head_cap(&self) -> usize {
        self.cap / 4 * 3
    }

    fn tail_cap(&self) -> usize {
        self.cap - self.head_cap()
    }

    fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;
        let room = self.head_cap().saturating_sub(self.head.len());
        let (to_head, rest) = chunk.split_at(chunk.len().min(room));
        self.head.extend_from_slice(to_head);
        self.tail.extend(rest);
        let over = self.tail.len().saturating_sub(self.tail_cap());
        self.tail.drain(..over);
    }

    fn cut(&self) -> u64 {
        self.total - (self.head.len() + self.tail.len()) as u64
    }

    /// The cut is by byte, so a multi-byte character at either edge reads as a replacement character once decoded.
    fn to_bytes(&self, name: &str) -> Vec<u8> {
        let mut out = self.head.clone();
        if self.cut() > 0 {
            out.extend_from_slice(cut_note(self.cut(), name, self.cap).as_bytes());
        }
        out.extend(self.tail.iter());
        out
    }
}

fn cut_note(cut: u64, name: &str, cap: usize) -> String {
    format!(
        "\n{CUT_NOTE_PREFIX}{cut} bytes from the middle of {name}: a step command keeps the first and last \
         bytes of each stream, up to a {cap}-byte cap]\n"
    )
}

/// Every arm is a fact a caller can record.
#[derive(Debug)]
pub enum Bounded {
    Finished {
        success: bool,
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// `seconds` is the bound that was applied, so a caller can name it.
    TimedOut { seconds: u64 },
    /// The child's process group was killed so the launcher's finalize path can run.
    Interrupted,
    /// Nothing ran, so nothing about the command itself was measured.
    SpawnFailed(std::io::Error),
}

type DrainBuf = std::sync::Arc<std::sync::Mutex<CappedStream>>;

/// Each keeps reading to EOF however much the cap drops, so the child never blocks on a full pipe.
fn spawn_drains(child: &mut std::process::Child, cap: usize) -> (DrainBuf, DrainBuf, std::sync::mpsc::Receiver<()>) {
    let out_buf = DrainBuf::new(std::sync::Mutex::new(CappedStream::new(cap)));
    let err_buf = DrainBuf::new(std::sync::Mutex::new(CappedStream::new(cap)));
    let (eof_tx, eof_rx) = std::sync::mpsc::channel::<()>();
    for (pipe, buf) in [
        (child.stdout.take().map(DrainSource::Out), out_buf.clone()),
        (child.stderr.take().map(DrainSource::Err), err_buf.clone()),
    ] {
        let tx = eof_tx.clone();
        std::thread::spawn(move || {
            if let Some(src) = pipe {
                let mut reader: Box<dyn std::io::Read + Send> = match src {
                    DrainSource::Out(p) => Box::new(p),
                    DrainSource::Err(p) => Box::new(p),
                };
                let mut chunk = [0u8; 8192];
                while let Ok(n) = reader.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut b) = buf.lock() {
                        b.push(&chunk[..n]);
                    }
                }
            }
            let _ = tx.send(());
        });
    }
    (out_buf, err_buf, eof_rx)
}

/// (#2310) Only ever compared with `started.elapsed() >= timeout`, never added to an `Instant`.
pub const UNBOUNDED: Duration = Duration::MAX;

/// (#2310) `0` means unbounded, as every other darkmux zero-knob does.
pub fn configured_timeout() -> Duration {
    match darkmux_types::config_access::step_command_timeout_seconds() {
        0 => UNBOUNDED,
        n => Duration::from_secs(n),
    }
}

/// The runner owns the bound, not the command: cwd, env and args are the caller's.
pub fn run_bounded(cmd: Command, timeout: Duration) -> Bounded {
    run_bounded_with_cuts(cmd, timeout).0
}

pub fn run_bounded_with_cuts(cmd: Command, timeout: Duration) -> (Bounded, OutputCut) {
    // (#3074) A signal that landed before this spawn must stop the command from ever starting.
    if crate::step_stop::is_stopped() {
        return (Bounded::Interrupted, OutputCut::default());
    }
    spawn_and_poll(cmd, timeout, OUTPUT_CAP_BYTES)
}

/// (#3740) For a caller that must read a long but bounded listing whole.
pub fn run_bounded_capped(cmd: Command, timeout: Duration, cap: usize) -> (Bounded, OutputCut) {
    if crate::step_stop::is_stopped() {
        return (Bounded::Interrupted, OutputCut::default());
    }
    spawn_and_poll(cmd, timeout, cap)
}

/// Also whether the command began: it was spawned and its stdout opens with `opening`. Why: #3861.
pub fn run_bounded_opening(cmd: Command, timeout: Duration, opening: &str) -> (Bounded, bool) {
    if crate::step_stop::is_stopped() {
        return (Bounded::Interrupted, false);
    }
    let ((ran, _), drains) = spawn_and_watch(cmd, timeout, OUTPUT_CAP_BYTES);
    (ran, drains.is_some_and(|d| d.opened_with(opening.as_bytes())))
}

fn spawn_and_poll(cmd: Command, timeout: Duration, cap: usize) -> (Bounded, OutputCut) {
    spawn_and_watch(cmd, timeout, cap).0
}

/// No drains when nothing was spawned.
fn spawn_and_watch(mut cmd: Command, timeout: Duration, cap: usize) -> ((Bounded, OutputCut), Option<Drains>) {
    pipe_into_own_group(&mut cmd);
    let mut child = match in_its_own_repository(&mut cmd).and_then(|()| cmd.spawn()) {
        Ok(c) => c,
        Err(e) => return ((Bounded::SpawnFailed(e), OutputCut::default()), None),
    };
    let pid = child.id();
    darkmux_types::child_registry::register(pid);
    // Signaled, never joined: a process the command forks inherits the pipe's write end, so a join can wait forever.
    // Why: #3914.
    let (out, err, eof) = spawn_drains(&mut child, cap);
    let drains = Drains { out, err, eof };
    let outcome = poll_child(&mut child, pid, timeout, &drains);
    darkmux_types::child_registry::deregister(pid);
    (outcome, Some(drains))
}

/// A command without a directory runs where darkmux was started, in the repository a git hook or alias named.
/// Why: #3457.
fn in_its_own_repository(cmd: &mut Command) -> std::io::Result<()> {
    match cmd.get_current_dir().map(std::path::Path::to_owned) {
        Some(dir) => darkmux_types::host_git::work_in(cmd, &dir),
        None => Ok(()),
    }
}

fn pipe_into_own_group(cmd: &mut Command) {
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setpgid` is async-signal-safe and touches only the freshly forked child, moving it into its
        // own group; darkmux's own group is never touched.
        unsafe {
            cmd.pre_exec(|| {
                // Unchecked, and never `CommandExt::process_group`: `EPERM` when the command leads its own session.
                // Why: #3849.
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
}

struct Drains {
    out: DrainBuf,
    err: DrainBuf,
    eof: std::sync::mpsc::Receiver<()>,
}

impl Drains {
    /// A stopped command's last output may still be in the pipe, so a miss is read again at EOF.
    fn opened_with(&self, opening: &[u8]) -> bool {
        let opens = || self.out.lock().is_ok_and(|b| b.head.starts_with(opening));
        opens() || {
            drains_reached_eof(&self.eof, DRAIN_GRACE);
            opens()
        }
    }
}

fn poll_child(child: &mut std::process::Child, pid: u32, timeout: Duration, drains: &Drains) -> (Bounded, OutputCut) {
    // (#2479) `Instant`, deliberately: a host asleep suspends the child too, so no progress counts against the budget.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            // The launcher's own reaper can kill the child before this loop reads the stop. Why: #3744.
            Ok(Some(status)) if status.code().is_none() && crate::step_stop::is_stopped() => {
                sweep_group(pid);
                return (Bounded::Interrupted, OutputCut::default());
            }
            Ok(Some(status)) => return finish(status, pid, drains),
            Ok(None) => {}
            // Unwaitable (already reaped by something else): treat it as finished rather than spinning forever.
            Err(e) => return (Bounded::SpawnFailed(e), OutputCut::default()),
        }
        if let Some(stopped) = stop_reason(crate::step_stop::is_stopped_lately(), started.elapsed(), timeout) {
            kill_group(pid);
            let _ = child.wait();
            sweep_group(pid);
            return (stopped, OutputCut::default());
        }
        std::thread::sleep(POLL);
    }
}

/// A caught signal is read before the bound.
fn stop_reason(interrupted: bool, elapsed: Duration, timeout: Duration) -> Option<Bounded> {
    if interrupted {
        Some(Bounded::Interrupted)
    } else if elapsed >= timeout {
        Some(Bounded::TimedOut { seconds: timeout.as_secs() })
    } else {
        None
    }
}

fn finish(status: std::process::ExitStatus, pid: u32, drains: &Drains) -> (Bounded, OutputCut) {
    if !drains_reached_eof(&drains.eof, DRAIN_GRACE) {
        // (#2310) The command exited but something it spawned holds the pipe: kill the group. Signaling the reaped
        // leader's `-pid` is safe while a member keeps the pgid reserved; empty, it is ESRCH. Why: #3914.
        kill_group(pid);
        sweep_group(pid);
    }
    let ((stdout, out_cut), (stderr, err_cut)) = (snapshot(&drains.out, "stdout"), snapshot(&drains.err, "stderr"));
    let finished = Bounded::Finished { success: status.success(), code: status.code(), stdout, stderr };
    (finished, OutputCut { stdout: out_cut, stderr: err_cut })
}

fn drains_reached_eof(eof: &std::sync::mpsc::Receiver<()>, grace: Duration) -> bool {
    let grace_until = Instant::now() + grace;
    (0..2).all(|_| eof.recv_timeout(grace_until.saturating_duration_since(Instant::now())).is_ok())
}

/// The pid kill is a backstop for a child that failed its own `setpgid`: the group kill must never reach darkmux's.
#[cfg(unix)]
fn kill_group(pid: u32) {
    let pid = pid as libc::pid_t;
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
        libc::kill(pid, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_group(_pid: u32) {}

const SWEEP_ROUNDS: u32 = 50;

/// (#2823) A child forked during the first kill outlives it in the dead group on macOS; each kill follows a look that
/// found a member, so it never reaches another group. Bounded by [`SWEEP_ROUNDS`].
#[cfg(unix)]
fn sweep_group(pid: u32) {
    sweep_group_with(|| group_has_members(pid), || kill_group(pid), Duration::from_millis(10));
}

/// `kill` only after `has_members` said yes.
#[cfg(unix)]
fn sweep_group_with(mut has_members: impl FnMut() -> bool, mut kill: impl FnMut(), nap: Duration) {
    for _ in 0..SWEEP_ROUNDS {
        if !has_members() {
            return;
        }
        kill();
        std::thread::sleep(nap);
    }
}

#[cfg(not(unix))]
fn sweep_group(_pid: u32) {}

/// macOS answers `EPERM` for a group whose only members are zombies, which reads as empty here.
#[cfg(unix)]
fn group_has_members(pid: u32) -> bool {
    unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that cannot exist makes it observable without a race: a real spawn would report `SpawnFailed`.
    #[test]
    #[serial_test::serial]
    fn run_bounded_does_not_spawn_once_a_signal_was_observed() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::raise_for_test();
        let out = run_bounded(Command::new("/nonexistent/darkmux-3074"), Duration::from_secs(5));
        darkmux_types::interrupt::reset_for_test();
        assert!(matches!(out, Bounded::Interrupted), "got {out:?}");
    }

    /// Why: #3744.
    #[test]
    fn a_command_killed_while_the_run_stops_was_interrupted_and_one_that_exits_did_finish() {
        darkmux_types::run_in_own_process!();
        let ended = |command: &str| {
            let mut cmd = sh(command);
            pipe_into_own_group(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            let (out, err, eof) = spawn_drains(&mut child, OUTPUT_CAP_BYTES);
            child.wait().unwrap();
            let pid = child.id();
            poll_child(&mut child, pid, Duration::from_secs(60), &Drains { out, err, eof }).0
        };
        assert!(matches!(ended("kill -9 $$"), Bounded::Finished { code: None, .. }), "its own doing");
        darkmux_types::interrupt::raise_for_test();
        assert!(matches!(ended("kill -9 $$"), Bounded::Interrupted));
        assert!(matches!(ended("exit 3"), Bounded::Finished { code: Some(3), .. }));
    }

    /// Why: #3763.
    #[test]
    #[serial_test::serial]
    fn an_abort_of_its_phase_stops_a_running_command_and_starts_no_other() {
        let _state = darkmux_types::test_isolation::IsolatedState::new();
        let run_id = crate::test_run();
        std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(200));
            crate::step_stop::tests::abort_phase(&crate::test_run(), "p1");
        });
        crate::step_stop::within(&run_id, "p1", || {
            let running = run_bounded(sh("sleep 30"), Duration::from_secs(20));
            assert!(matches!(running, Bounded::Interrupted), "got {running:?}");
            let (absent, wait) = (|| Command::new("/nonexistent/darkmux-3763"), Duration::from_secs(5));
            let next = [
                run_bounded(absent(), wait),
                run_bounded_capped(absent(), wait, 1024).0,
                run_bounded_opening(absent(), wait, "x").0,
            ];
            assert!(next.iter().all(|ran| matches!(ran, Bounded::Interrupted)), "got {next:?}");
        });
    }

    fn sh(command: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }

    /// The test binary's pid as a fractional sleep, so another run's leftover never satisfies `pgrep`.
    fn marker(tag: u32) -> String {
        format!("861{tag}.{}", std::process::id())
    }

    /// Retried for up to ~3 s: the kernel reaps asynchronously, and a loaded machine can lag.
    fn survivors(m: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let out = survivors_now(m);
            if out.is_empty() || Instant::now() >= deadline {
                return out;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn survivors_now(m: &str) -> String {
        let found = Command::new("pgrep")
            .args(["-f", &format!("sleep {m}")])
            .output()
            .expect("pgrep must be available");
        String::from_utf8_lossy(&found.stdout).trim().to_string()
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_that_leaves_a_process_holding_stdout_still_returns() {
        let m = marker(5);
        let started = Instant::now();
        let out = run_bounded(sh(&format!("sleep {m} & printf ok")), Duration::from_secs(600));
        let elapsed = started.elapsed();
        // Belt-and-braces: the runner kills the pipe-holding group itself.
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        match out {
            Bounded::Finished { success, stdout, .. } => {
                assert!(success);
                assert_eq!(String::from_utf8_lossy(&stdout), "ok");
            }
            other => panic!("expected Finished, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(10),
            "a held-open pipe must not block the runner, took {elapsed:?}"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_quick_command_finishes_with_its_output_and_code() {
        match run_bounded(sh("printf hi; exit 3"), Duration::from_secs(20)) {
            Bounded::Finished { success, code, stdout, .. } => {
                assert!(!success);
                assert_eq!(code, Some(3));
                assert_eq!(String::from_utf8_lossy(&stdout), "hi");
            }
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    /// Why: #3849.
    #[test]
    #[serial_test::serial]
    fn a_command_that_leads_its_own_session_still_runs() {
        let mut cmd = sh("printf ok");
        darkmux_platform::in_a_session_of_its_own(&mut cmd);
        match run_bounded(cmd, Duration::from_secs(20)) {
            Bounded::Finished { success, stdout, .. } => assert!(success && stdout == b"ok"),
            other => panic!("expected Finished, got {other:?}"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_command_past_the_deadline_is_killed_and_named() {
        let started = Instant::now();
        let out = run_bounded(sh("sleep 300"), Duration::from_secs(2));
        let elapsed = started.elapsed();
        assert!(
            matches!(out, Bounded::TimedOut { seconds: 2 }),
            "expected TimedOut{{2}}, got {out:?}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "the deadline must return promptly, took {elapsed:?}"
        );
    }

    /// A killed child no one waits for is a zombie until darkmux ends. Why: #3951.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_past_its_bound_is_reaped() {
        let mut cmd = sh("sleep 30");
        pipe_into_own_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let (out, err, eof) = spawn_drains(&mut child, OUTPUT_CAP_BYTES);
        let pid = child.id();
        let ended = poll_child(&mut child, pid, Duration::ZERO, &Drains { out, err, eof }).0;
        assert!(matches!(ended, Bounded::TimedOut { .. }), "got {ended:?}");
        // SAFETY: asks about this test's own child, without waiting.
        let left = unsafe { libc::waitpid(pid as libc::pid_t, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(left, -1, "nothing is left to reap");
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn the_kill_reaches_a_forked_grandchild() {
        let m = marker(3);
        let out = run_bounded(sh(&format!("sleep {m} & wait")), Duration::from_secs(2));
        assert!(matches!(out, Bounded::TimedOut { .. }), "got {out:?}");
        let left = survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        assert!(left.is_empty(), "a forked grandchild survived the group kill: {left}");
    }

    /// At most four live children at a time, so a run holds the burst small on any machine.
    fn forking_loop(m: &str, started: &std::path::Path, seconds: u32) -> String {
        format!(
            ": > '{}'; end=$(($(date +%s) + {seconds})); n=0; \
             while :; do sleep {m} & a=$!; sleep {m} & b=$!; sleep {m} & c=$!; sleep {m} & d=$!; \
             kill $a $b $c $d 2>/dev/null; n=$((n + 1)); \
             [ $((n % 50)) -eq 0 ] && [ $(date +%s) -ge $end ] && exit 0; done",
            started.display()
        )
    }

    /// Why: #3710. A mutant that never kills it must not leave it forking for the rest of a shard.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_forking_loop_nothing_kills_ends_by_itself() {
        let (m, dir) = (marker(12), tempfile::tempdir().unwrap());
        let out = run_bounded(sh(&forking_loop(&m, &dir.path().join("started"), 1)), Duration::from_secs(20));
        end_all(&m);
        assert!(matches!(out, Bounded::Finished { success: true, .. }), "{out:?}");
    }

    /// One run's kill lands mid-fork about a third of the time, so with the sweep removed these all but surely fail.
    const FORK_TRIALS: usize = 16;

    /// Past every bound the tests set, so the loop never ends before its kill.
    const FORK_SECONDS: u32 = 90;

    fn run_trials(dir: &std::path::Path, run: impl Fn(&std::path::Path) -> Bounded + Sync) -> Vec<Bounded> {
        std::thread::scope(|scope| {
            let runs: Vec<_> = (0..FORK_TRIALS)
                .map(|i| {
                    let (run, started) = (&run, dir.join(format!("started-{i}")));
                    scope.spawn(move || run(&started))
                })
                .collect();
            runs.into_iter().map(|r| r.join().unwrap()).collect()
        })
    }

    fn assert_none_left(m: &str, path: &str) {
        std::thread::sleep(Duration::from_millis(500));
        let left = survivors_now(m);
        end_all(m);
        assert!(left.is_empty(), "children of a command killed on the {path} path were left running: {left}");
    }

    /// Kills again until none is left: a loop forks past one kill. Why: #3951.
    fn end_all(m: &str) {
        for _ in 0..50 {
            let _ = Command::new("pkill").args(["-KILL", "-f", &format!("sleep {m}")]).status();
            if survivors_now(m).is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Linux's group kill reaches a child forked during it, so there these hold either way.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_forking_when_its_bound_runs_out_leaves_nothing_running() {
        let (m, dir) = (marker(9), tempfile::tempdir().unwrap());
        let outs = run_trials(dir.path(), |started| run_bounded(sh(&forking_loop(&m, started, FORK_SECONDS)), Duration::from_millis(100)));
        assert!(outs.iter().all(|o| matches!(o, Bounded::TimedOut { .. })), "{outs:?}");
        assert_none_left(&m, "timeout");
    }

    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    #[cfg(unix)]
    fn a_command_forking_when_a_signal_is_caught_leaves_nothing_running() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let (m, dir) = (marker(10), tempfile::tempdir().unwrap());
        darkmux_types::interrupt::reset_for_test();
        let raiser = {
            let dir = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(20);
                while (0..FORK_TRIALS).any(|i| !dir.join(format!("started-{i}")).exists()) {
                    assert!(Instant::now() < deadline, "the commands never all started");
                    std::thread::sleep(Duration::from_millis(10));
                }
                std::thread::sleep(Duration::from_millis(50));
                darkmux_types::interrupt::simulate_sigterm_for_test();
            })
        };
        let outs = run_trials(dir.path(), |started| run_bounded(sh(&forking_loop(&m, started, FORK_SECONDS)), Duration::from_secs(60)));
        let raised = raiser.join();
        darkmux_types::interrupt::reset_for_test();
        raised.expect("the raiser must see every command running, then raise the flag");
        assert!(outs.iter().all(|o| matches!(o, Bounded::Interrupted)), "{outs:?}");
        assert_none_left(&m, "interrupt");
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_finished_command_whose_leftover_is_forking_leaves_nothing_running() {
        let (m, dir) = (marker(11), tempfile::tempdir().unwrap());
        let outs = run_trials(dir.path(), |started| {
            run_bounded(sh(&format!("( {} ) & :", forking_loop(&m, started, FORK_SECONDS))), Duration::from_secs(60))
        });
        assert!(outs.iter().all(|o| matches!(o, Bounded::Finished { success: true, .. })), "{outs:?}");
        assert_none_left(&m, "finished");
    }

    #[test]
    #[cfg(unix)]
    fn the_sweep_kills_only_after_a_look_finds_a_member() {
        for (members, kills) in [(vec![false], 0), (vec![true, true, false], 2), (vec![true; 60], SWEEP_ROUNDS as usize)] {
            let looks = std::cell::RefCell::new(members.clone().into_iter());
            let log = std::cell::RefCell::new(Vec::new());
            sweep_group_with(
                || {
                    log.borrow_mut().push("look");
                    looks.borrow_mut().next().unwrap_or(false)
                },
                || log.borrow_mut().push("kill"),
                Duration::ZERO,
            );
            let log = log.into_inner();
            assert_eq!(log.iter().filter(|e| **e == "kill").count(), kills, "{members:?}: {log:?}");
            assert!(log.windows(2).all(|w| w != ["kill", "kill"]) && log.first() != Some(&"kill"), "a kill with no look before it: {log:?}");
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_group_has_members_until_its_last_one_is_reaped() {
        use std::os::unix::process::CommandExt as _;
        let mut cmd = Command::new("sleep");
        cmd.arg("30").process_group(0);
        let mut child = cmd.spawn().unwrap();
        assert!(group_has_members(child.id()), "a running group leader is a member");
        let _ = child.kill();
        let _ = child.wait();
        assert!(!group_has_members(child.id()), "a reaped group with no one left has no members");
    }

    /// Built without the race: only the leader is killed.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_member_left_after_the_leader_is_reaped_is_swept() {
        use std::os::unix::process::CommandExt as _;
        let m = marker(8);
        let mut cmd = sh(&format!("sleep {m} & wait"));
        // SAFETY: as in `run_bounded`: only the forked child's own group.
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        let mut leader = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let member_running = || {
            let found = Command::new("pgrep").args(["-f", &format!("^sleep {m}")]).output().unwrap();
            !found.stdout.is_empty()
        };
        while !member_running() {
            assert!(Instant::now() < deadline, "the member `sleep {m}` never started");
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe { libc::kill(leader.id() as libc::pid_t, libc::SIGKILL) };
        let _ = leader.wait();
        sweep_group(leader.id());
        let left = survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        assert!(left.is_empty(), "a member left in the group outlived the sweep: {left}");
    }

    /// The raiser waits for a file the command writes after `spawn`, so the poll loop, not the pre-spawn guard (#3074),
    /// sees the flag. The 60 s bound fails a raiser that never raises rather than hanging.
    #[test]
    #[serial_test::serial] // the interrupt flag is process-wide
    #[cfg(unix)]
    fn a_caught_signal_kills_the_child_group_and_returns_interrupted() {
        // (#3100) It raises the process-wide interrupt flag.
        darkmux_types::run_in_own_process!();
        let m = marker(4);
        let dir = tempfile::tempdir().unwrap();
        let started_file = dir.path().join("started");
        darkmux_types::interrupt::reset_for_test();
        let raiser = {
            let started_file = started_file.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !started_file.exists() {
                    assert!(Instant::now() < deadline, "the command never started");
                    std::thread::sleep(Duration::from_millis(20));
                }
                darkmux_types::interrupt::simulate_sigterm_for_test();
            })
        };
        let started = Instant::now();
        let command = format!(": > '{}'; sleep {m} & wait", started_file.display());
        let out = run_bounded(sh(&command), Duration::from_secs(60));
        let elapsed = started.elapsed();
        let raised = raiser.join();
        darkmux_types::interrupt::reset_for_test();
        raised.expect("the raiser must see the command running, then raise the flag");
        assert!(matches!(out, Bounded::Interrupted), "got {out:?}");
        assert!(elapsed < Duration::from_secs(5), "a signal must not wait out the bound, took {elapsed:?}");
        let left = survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        assert!(left.is_empty(), "a child survived the signal path: {left}");
    }

    /// Proven from outside, the way the guard does it: `child_registry::kill_all` knows only registered pids.
    #[test]
    #[serial_test::serial] // the child registry is process-wide
    fn the_running_child_is_registered_so_the_guards_kill_all_can_reap_it() {
        darkmux_types::child_registry::reset_for_test();
        let handle = std::thread::spawn(|| run_bounded(sh("sleep 240"), Duration::from_secs(600)));
        // Give the spawn and registration a beat, then reap the way the launch guard does.
        std::thread::sleep(Duration::from_millis(400));
        let started = Instant::now();
        darkmux_types::child_registry::kill_all(darkmux_types::child_registry::SIGKILL);
        let out = handle.join().expect("the bounded run must not panic");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "kill_all must reach the registered child, took {:?}",
            started.elapsed()
        );
        assert!(matches!(out, Bounded::Finished { success: false, .. }), "got {out:?}");
        darkmux_types::child_registry::reset_for_test();
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_finished_command_that_leaves_a_process_holding_stdout_has_its_group_killed() {
        let m = marker(7);
        let started = Instant::now();
        let out = run_bounded(sh(&format!("sleep {m} & printf hi")), Duration::from_secs(600));
        let elapsed = started.elapsed();
        match out {
            Bounded::Finished { success, ref stdout, .. } => {
                assert!(success, "the command itself succeeded: {out:?}");
                assert_eq!(String::from_utf8_lossy(stdout), "hi", "its output is still captured in full");
            }
            ref other => panic!("expected Finished, got {other:?}"),
        }
        let left = survivors(&m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        assert!(left.is_empty(), "the pipe-holding grandchild was leaked: {left}");
        // A bonus, not the requirement: with the group killed the drains hit EOF instead of burning the grace.
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }

    #[test]
    #[serial_test::serial] // scopes DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS, a process-global
    fn a_configured_zero_is_unbounded_not_instant() {
        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prior = std::env::var(k).ok();
        std::env::set_var(k, "0");
        let timeout = configured_timeout();
        match &prior {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
        assert_eq!(timeout, UNBOUNDED, "zero disables the bound");
        match run_bounded(sh("printf hi"), timeout) {
            Bounded::Finished { success, stdout, .. } => {
                assert!(success);
                assert_eq!(String::from_utf8_lossy(&stdout), "hi");
            }
            other => panic!("a zero bound must not kill anything, got {other:?}"),
        }
    }

    /// Without this, `configured_timeout` returning `UNBOUNDED` unconditionally would leave the test above green.
    #[test]
    #[serial_test::serial] // scopes DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS, a process-global
    fn a_configured_non_zero_is_still_a_real_bound() {
        let k = "DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS";
        let prior = std::env::var(k).ok();
        std::env::set_var(k, "7");
        let timeout = configured_timeout();
        match &prior {
            Some(v) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
        assert_eq!(timeout, Duration::from_secs(7));
    }

    /// The first and last bytes are distinct markers, so a head-only or tail-only cut fails here.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_writing_past_the_output_cap_keeps_its_head_and_tail_and_names_the_cut() {
        const CAP: usize = 64 * 1024;
        const BODY: usize = 1024 * 1024;
        let script = format!(
            "printf OUT-HEAD; head -c {BODY} /dev/zero | tr '\\0' x; printf OUT-TAIL; \
             printf ERR-HEAD >&2; head -c {BODY} /dev/zero | tr '\\0' y >&2; printf ERR-TAIL >&2"
        );
        let Bounded::Finished { success: true, stdout, stderr, .. } = spawn_and_poll(sh(&script), Duration::from_secs(60), CAP).0 else {
            panic!("expected a successful Finished");
        };
        for (bytes, name, head, tail) in [(&stdout, "stdout", "OUT-HEAD", "OUT-TAIL"), (&stderr, "stderr", "ERR-HEAD", "ERR-TAIL")] {
            let text = String::from_utf8_lossy(bytes);
            let cut = BODY + head.len() + tail.len() - CAP;
            assert!(bytes.len() <= CAP + 512, "{name} kept {} bytes under a {CAP}-byte cap", bytes.len());
            assert!(text.starts_with(head), "{name} lost its head");
            assert!(text.ends_with(tail), "{name} lost its tail");
            assert!(text.contains(&format!("cut {cut} bytes from the middle of {name}")), "{name} has no cut note: {}", &text[..200.min(text.len())]);
            assert!(text.contains(&format!("{CAP}-byte cap")), "{name}'s note does not name the cap");
        }
    }

    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn the_cut_is_reported_per_stream() {
        let (out, cut) = spawn_and_poll(sh("head -c 100 /dev/zero; printf small >&2"), Duration::from_secs(30), 64);
        assert!(matches!(out, Bounded::Finished { success: true, .. }), "{out:?}");
        assert_eq!(cut, OutputCut { stdout: 36, stderr: 0 });
        let Bounded::Finished { stdout, .. } = out else { unreachable!() };
        assert!(carries_cut_note(&String::from_utf8_lossy(&stdout)));
        assert!(!carries_cut_note("plain output"));
    }

    /// Checked after every chunk, not only at the end.
    #[test]
    fn a_capped_stream_never_holds_more_than_its_cap() {
        const CAP: usize = 64 * 1024;
        let mut stream = CappedStream::new(CAP);
        let chunk = [b'x'; 8192];
        for _ in 0..128 {
            stream.push(&chunk);
            assert!(stream.head.len() + stream.tail.len() <= CAP, "held {} bytes", stream.head.len() + stream.tail.len());
        }
        assert_eq!(stream.total, 128 * 8192);
        assert_eq!(stream.cut(), 128 * 8192 - CAP as u64);
        assert_eq!((stream.head.len(), stream.tail.len()), (CAP / 4 * 3, CAP / 4), "three quarters head, one quarter tail");
    }

    #[test]
    fn output_within_the_cap_is_untouched_and_one_byte_over_is_marked() {
        let mut fits = CappedStream::new(16);
        fits.push(b"0123456789abcdef");
        assert_eq!(fits.to_bytes("stdout"), b"0123456789abcdef");
        let mut over = CappedStream::new(16);
        over.push(b"0123456789abcdefg");
        let text = String::from_utf8(over.to_bytes("stdout")).unwrap();
        assert!(text.starts_with("0123456789ab\n[") && text.ends_with("]\ndefg"), "{text}");
        assert!(text.contains("cut 1 bytes from the middle of stdout") && text.contains("16-byte cap"), "{text}");
    }

    #[test]
    #[serial_test::serial]
    fn a_command_that_cannot_be_spawned_says_so() {
        let out = run_bounded(
            Command::new("darkmux-no-such-binary-2361"),
            Duration::from_secs(5),
        );
        assert!(matches!(out, Bounded::SpawnFailed(_)), "got {out:?}");
    }

    /// Why: #3861.
    #[test]
    #[serial_test::serial]
    fn a_command_began_only_when_it_was_spawned_and_printed_its_opening() {
        darkmux_types::run_in_own_process!();
        let began = |command: &str, opening: &str| run_bounded_opening(sh(command), Duration::from_secs(1), opening);
        assert!(matches!(began("echo up; sleep 30", "up\n"), (Bounded::TimedOut { .. }, true)));
        assert!(matches!(began("sleep 30", "up\n"), (Bounded::TimedOut { .. }, false)), "stopped before its opening");
        assert!(matches!(began("echo up; exit 3", "up\n"), (Bounded::Finished { code: Some(3), .. }, true)));
        assert!(matches!(began("exit 125", "up\n"), (Bounded::Finished { code: Some(125), .. }, false)));
        assert!(matches!(began("true", ""), (Bounded::Finished { success: true, .. }, true)), "no opening to wait for");
        let gone = run_bounded_opening(Command::new("darkmux-no-such-binary-3861"), Duration::from_secs(5), "");
        assert!(matches!(gone, (Bounded::SpawnFailed(_), false)), "{gone:?}");
        darkmux_types::interrupt::reset_for_test();
        darkmux_types::interrupt::raise_for_test();
        let stopped = began("true", "");
        darkmux_types::interrupt::reset_for_test();
        assert!(matches!(stopped, (Bounded::Interrupted, false)), "{stopped:?}");
    }

    #[test]
    fn a_caught_signal_stops_the_command_before_its_bound_is_read() {
        let stop = stop_reason(true, Duration::from_secs(9), Duration::from_secs(5));
        assert!(matches!(stop, Some(Bounded::Interrupted)), "got {stop:?}");
        let stop = stop_reason(true, Duration::ZERO, UNBOUNDED);
        assert!(matches!(stop, Some(Bounded::Interrupted)), "got {stop:?}");
    }

    #[test]
    fn the_bound_stops_the_command_once_it_is_reached_and_names_itself() {
        let stop = stop_reason(false, Duration::from_secs(5), Duration::from_secs(5));
        assert!(matches!(stop, Some(Bounded::TimedOut { seconds: 5 })), "got {stop:?}");
        assert!(stop_reason(false, Duration::from_millis(4999), Duration::from_secs(5)).is_none());
        assert!(stop_reason(false, Duration::from_secs(u32::MAX as u64), UNBOUNDED).is_none());
    }

    #[test]
    fn the_drains_reached_eof_only_when_both_signal_within_the_grace() {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        assert!(drains_reached_eof(&rx, Duration::from_millis(50)));
        tx.send(()).unwrap();
        assert!(!drains_reached_eof(&rx, Duration::from_millis(50)), "one EOF of two is not both");
        assert!(!drains_reached_eof(&rx, Duration::from_millis(50)), "no EOF at all");
        drop(tx);
        assert!(!drains_reached_eof(&rx, Duration::from_millis(50)), "a closed channel is no EOF");
    }
}
