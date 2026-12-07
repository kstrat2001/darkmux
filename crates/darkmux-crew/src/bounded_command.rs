//! Bounded execution of ONE operator-supplied shell command a step runs
//! (#2310 / #2361, swarm finding S4-4 — proven live).
//!
//! **The failure this exists to close.** `mods.gate` and
//! `procedural.shell` each ran their command as a plain
//! `Command::output()`: no deadline, and no child pid registered with
//! `darkmux_types::child_registry`. Three consequences, all observed on a
//! live run: a `test_command` that never returns pins the mission `Active`
//! forever; a caught SIGTERM/SIGINT does nothing until the command returns
//! on its own, because the launcher's guard reaps only REGISTERED pids and
//! there was none; and a `SIGKILL` to darkmux leaves the `sh` (and
//! whatever it spawned) running with a mission stuck open behind it.
//!
//! **Mechanism**, deliberately the same shape as the other two bounded
//! child runners in this codebase — `darkmux_flow::run_security_bounded`
//! (the Keychain read) and `darkmux_profiles::gestalt_host::lms_host` (the
//! model load, `DARKMUX_MODEL_LOAD_TIMEOUT_SECONDS`): `spawn` +
//! `try_wait` polling (std only, no `wait-timeout` crate), pipes drained on
//! detached threads so a chatty command can never deadlock on a full pipe
//! buffer, and a hard kill at expiry.
//!
//! **Two things it does that neither sibling needed:**
//!
//! 1. **The child gets its OWN process group** (`setpgid(0, 0)` in
//!    `pre_exec`) and expiry kills the GROUP, not just the pid. An
//!    operator's `test_command` is arbitrary shell — `sh -c "make test"`
//!    routinely forks — and killing only the `sh` leaves the real work
//!    orphaned. Note this is the child's group, never darkmux's own:
//!    `child_registry`'s module doc records exactly why darkmux must not
//!    move ITSELF into a fresh group (Ctrl-C delivery breaks under a
//!    non-interactive wrapper), and none of that reasoning applies to a
//!    child we spawn and fully own.
//! 2. **The pid is registered with [`darkmux_types::child_registry`]**
//!    before the wait, so a launcher's `LaunchFinalizeGuard` reaps it on a
//!    caught signal — and the poll loop watches
//!    `darkmux_types::interrupt::is_set()` itself, so the command stops
//!    promptly instead of holding the step (and the mission's terminal
//!    record) open until the guard's own exit path runs.
//!
//! The bound comes from `runtime.step_command_timeout_seconds`
//! (`env(DARKMUX_STEP_COMMAND_TIMEOUT_SECONDS) > config.json > 600`), read
//! through `darkmux_types::config_access` like every other knob. `0` means
//! UNBOUNDED (#2310 fix-loop E2) — see [`configured_timeout`].
//!
//! 3. **A finished command's leftovers are killed too.** If the output
//!    drains have not reached EOF within [`DRAIN_GRACE`] after the command
//!    itself exited, something it spawned is holding the pipe; that
//!    process group is killed before the runner returns, so a
//!    `test_command` that starts a daemon leaks nothing.
//!
//! 4. **The output is bounded as well as the time.** Each stream keeps its
//!    first and last bytes, [`OUTPUT_CAP_BYTES`] in all, while the drains
//!    keep reading so the child never blocks on a full pipe. A stream that
//!    wrote more carries a note where its middle was, naming how many bytes
//!    were cut and the cap (see [`CappedStream`]). Without it a chatty
//!    command (`yes`) buffered everything it wrote for the whole 600 s
//!    default bound.

use std::process::Command;
use std::time::{Duration, Instant};

/// How often the deadline loop polls `try_wait`. Short enough that a
/// caught signal turns into a dead child within a human blink, long enough
/// that a multi-minute suite costs a negligible number of wakeups.
const POLL: Duration = Duration::from_millis(50);

/// How long a finished command's output drains are given to reach EOF
/// before the runner takes what it has and moves on. Only reachable when
/// something the command spawned still holds the pipe open after the
/// command itself exited; a normal command's drains are already at EOF.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// Which pipe a drain thread is reading — the two have different types and
/// this keeps the one drain body shared between them.
enum DrainSource {
    Out(std::process::ChildStdout),
    Err(std::process::ChildStderr),
}

/// A stream's kept bytes and how many the cap cut, read under one lock so
/// the two always agree.
fn snapshot(buf: &std::sync::Mutex<CappedStream>, name: &str) -> (Vec<u8>, u64) {
    buf.lock().map(|b| (b.to_bytes(name), b.cut())).unwrap_or_default()
}

/// How many bytes the output cap cut from each stream of a finished
/// command; zero for a stream that fit, and for every other outcome.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OutputCut {
    pub stdout: u64,
    pub stderr: u64,
}

/// How every cut note begins, so a reader that fails on cut text (a JSON
/// parse) can say the text was cut rather than only that it is malformed.
pub const CUT_NOTE_PREFIX: &str = "[darkmux cut ";

/// Whether `text` carries a cut note: it is a bounded command's output that
/// lost its middle to [`OUTPUT_CAP_BYTES`].
pub fn carries_cut_note(text: &str) -> bool {
    text.contains(CUT_NOTE_PREFIX)
}

/// The most bytes of each stream (stdout, stderr) a bounded command keeps.
///
/// Sized for every reader of that output: `procedural.shell`'s step output
/// (what `{{from.output}}`, a `grow` and the viewer read; the shipped
/// commands print a few KiB), a lab verify command's `verify-output.txt`
/// (whose test summary and coverage table are at the end, inside the
/// kept tail), and the Docker, `curl` and `tar` calls darkmux makes itself
/// (an id, a short JSON document, an error line). The gate reads only the
/// exit code. At the dispatch-free concurrency default of 8, the whole
/// mission holds at most 16 MiB of command output at once.
pub const OUTPUT_CAP_BYTES: usize = 1024 * 1024;

/// One stream of a bounded command: its first bytes, its last bytes, and
/// how many it wrote in all. Three quarters of the cap go to the head
/// (where a command echoes what it is doing and a JSON document starts)
/// and one quarter to the tail (where a test run prints its verdict), the
/// same split `dispatch_internal`'s `cap_result_middle` uses for a tool
/// result. It never holds more than its cap, whatever the command writes.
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

    /// How many bytes the cap dropped from the middle.
    fn cut(&self) -> u64 {
        self.total - (self.head.len() + self.tail.len()) as u64
    }

    /// The kept bytes, with a note between head and tail when the cap cut
    /// any. The cut is by byte, so a multi-byte character at either edge
    /// reads as a replacement character once decoded.
    fn to_bytes(&self, name: &str) -> Vec<u8> {
        let mut out = self.head.clone();
        if self.cut() > 0 {
            out.extend_from_slice(cut_note(self.cut(), name, self.cap).as_bytes());
        }
        out.extend(self.tail.iter());
        out
    }
}

/// The in-band note standing where a stream's middle was cut.
fn cut_note(cut: u64, name: &str, cap: usize) -> String {
    format!(
        "\n{CUT_NOTE_PREFIX}{cut} bytes from the middle of {name}: a step command keeps the first and last \
         bytes of each stream, up to a {cap}-byte cap]\n"
    )
}

/// What a bounded run produced. Every arm is a fact a caller can record —
/// none of them is "we don't know".
#[derive(Debug)]
pub enum Bounded {
    /// The command ran to completion within the bound.
    Finished {
        success: bool,
        code: Option<i32>,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    /// The bound expired and the child's whole process group was killed.
    /// `seconds` is the bound that was applied, so a caller can name it.
    TimedOut { seconds: u64 },
    /// A signal reached darkmux while the command was running; the child's
    /// process group was killed so the launcher's finalize path can run.
    Interrupted,
    /// The command could not even be spawned (no `sh`, a workdir that
    /// vanished). Distinct from every other arm: nothing ran, so nothing
    /// about the command itself was measured.
    SpawnFailed(std::io::Error),
}

/// The shared buffer a drain thread fills, and the channel it signals EOF on.
type DrainBuf = std::sync::Arc<std::sync::Mutex<CappedStream>>;

/// Start one drain thread per pipe (see the comment at its call site for why
/// they signal rather than being joined). Each keeps reading to EOF however
/// much the cap drops, so the child never blocks on a full pipe.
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

/// (#2310 fix-loop E2) The value [`configured_timeout`] returns for a
/// configured `0`. Not a real instant: the deadline is only ever compared
/// against with `started.elapsed() >= timeout`, which `Duration::MAX` can
/// never satisfy, so the bound simply never fires. Never added to an
/// `Instant`, which is the one thing `Duration::MAX` cannot survive.
pub const UNBOUNDED: Duration = Duration::MAX;

/// The configured bound, as a `Duration`.
///
/// (#2310 fix-loop E2, from the loop-D review) **`0` means UNBOUNDED**, the
/// same reading every other darkmux zero-knob has (`redis.maxlen: 0` is
/// unbounded retention, an absent `runtime.max_turns` is uncapped). It used
/// to mean "kill instantly": `started.elapsed() >= Duration::ZERO` is true
/// on the first poll, so an operator who wrote `0` intending "no bound" got
/// every step command killed after about a millisecond, with a
/// `TimedOut{0}` naming a bound they thought they had disabled.
pub fn configured_timeout() -> Duration {
    match darkmux_types::config_access::step_command_timeout_seconds() {
        0 => UNBOUNDED,
        n => Duration::from_secs(n),
    }
}

/// Run `cmd` under `timeout`, in its own process group, registered with the
/// child registry. See the module doc for why each of those matters.
///
/// Takes an already-built `Command` (cwd, env and args are the caller's
/// business) for the same reason `run_security_bounded` does: the runner
/// owns the BOUND, not the command.
pub fn run_bounded(cmd: Command, timeout: Duration) -> Bounded {
    run_bounded_with_cuts(cmd, timeout).0
}

/// [`run_bounded`], also saying how many bytes the output cap cut from each
/// stream, for a caller that records an incomplete output as such.
pub fn run_bounded_with_cuts(cmd: Command, timeout: Duration) -> (Bounded, OutputCut) {
    // (#3074) A signal that landed before this spawn must stop the command
    // from ever starting; the poll in `spawn_and_poll` only notices it after
    // the child is already running.
    if darkmux_types::interrupt::is_set() {
        return (Bounded::Interrupted, OutputCut::default());
    }
    spawn_and_poll(cmd, timeout, OUTPUT_CAP_BYTES)
}

/// [`run_bounded_with_cuts`] keeping at most `cap` bytes of each stream in
/// place of [`OUTPUT_CAP_BYTES`], for a caller that must read a long but
/// bounded listing whole (#3740: a repository's index, to find its
/// submodules). The timeout, process group and registry are the same.
pub fn run_bounded_capped(cmd: Command, timeout: Duration, cap: usize) -> (Bounded, OutputCut) {
    if darkmux_types::interrupt::is_set() {
        return (Bounded::Interrupted, OutputCut::default());
    }
    spawn_and_poll(cmd, timeout, cap)
}

/// [`run_bounded`]'s spawn, drain and poll loop, keeping at most `cap`
/// bytes of each stream.
fn spawn_and_poll(mut cmd: Command, timeout: Duration, cap: usize) -> (Bounded, OutputCut) {
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: `setpgid` is async-signal-safe and touches only the
        // freshly-forked child, which is the one thing `pre_exec` is
        // allowed to do. It moves the CHILD into its own group; darkmux's
        // own group is never touched (see the module doc).
        unsafe {
            cmd.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (Bounded::SpawnFailed(e), OutputCut::default()),
    };
    let pid = child.id();
    darkmux_types::child_registry::register(pid);
    // The drains write into shared buffers and SIGNAL when they hit EOF,
    // rather than being `join`ed for their return value. A `join` here is
    // an unbounded wait in disguise: the pipe's write end is inherited by
    // every process the command forks, so a `test_command` that leaves
    // anything running (a `&`-backgrounded step, a daemon it starts) holds
    // stdout open AFTER the command itself has exited, and `read_to_end`
    // then never returns — reintroducing exactly the unbounded wait this
    // module exists to remove. Proven by this module's own tests: the
    // first cut joined, and the grandchild test hung the whole suite.
    let (out_buf, err_buf, eof_rx) = spawn_drains(&mut child, cap);
    // (#2479 audit) `Instant`, deliberately: `started` bounds THIS spawned
    // child (an operator's `test_command`), not wall-clock time. Same
    // reasoning as its sibling in `gestalt_host::lms_host` — if the host
    // sleeps mid-command, the child is suspended right along with it, so
    // no progress was possible and none should count against the budget.
    // See the audit at `dispatch_internal.rs`'s inactivity deadline for
    // the full two-bucket classification this follows.
    let started = Instant::now();
    let outcome = loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // Wait for BOTH drains to reach EOF, but only for a grace
                // period — see the drain comment above for why this is
                // never an unconditional join.
                let grace_until = Instant::now() + DRAIN_GRACE;
                let mut eofs = 0;
                for _ in 0..2 {
                    let left = grace_until.saturating_duration_since(Instant::now());
                    if eof_rx.recv_timeout(left).is_err() {
                        break;
                    }
                    eofs += 1;
                }
                if eofs < 2 {
                    // (#2310 fix-loop E2, from the loop-D review) The
                    // command exited but SOMETHING it spawned still holds
                    // the pipe. Walking away here leaked that process — one
                    // per gated mod for a `test_command` that starts a
                    // daemon — and paid the full grace every time. The
                    // group is ours (the child was `setpgid`-ed into its
                    // own), so killing it reaches exactly what the command
                    // left behind and nothing else. Output already drained
                    // is kept: the snapshot below reads what the buffers
                    // hold, which is everything written before the kill.
                    //
                    // (F2) Signaling `-pid` is still safe even though
                    // `try_wait` just REAPED that pid: a process-group id
                    // stays reserved for as long as any process remains in
                    // the group, so the kernel cannot recycle this pgid onto
                    // an unrelated process while the very holder that is
                    // keeping the pipe open sits in it. The reaped leader is
                    // what makes the group's id available to us; the live
                    // holder is what keeps it from meaning anything else. If
                    // the group had in fact emptied between the two, the
                    // signal fails with ESRCH and reaches nothing — so the
                    // window is a no-op, not a mis-target.
                    kill_group(pid);
                    sweep_group(pid);
                }
                let ((stdout, out_cut), (stderr, err_cut)) = (snapshot(&out_buf, "stdout"), snapshot(&err_buf, "stderr"));
                let finished = Bounded::Finished { success: status.success(), code: status.code(), stdout, stderr };
                break (finished, OutputCut { stdout: out_cut, stderr: err_cut });
            }
            Ok(None) => {}
            // The child is unwaitable (already reaped by something else) —
            // treat it as finished-unknown rather than spinning forever.
            Err(e) => {
                break (Bounded::SpawnFailed(e), OutputCut::default());
            }
        }
        if darkmux_types::interrupt::is_set() {
            kill_group(pid);
            let _ = child.wait();
            sweep_group(pid);
            break (Bounded::Interrupted, OutputCut::default());
        }
        if started.elapsed() >= timeout {
            kill_group(pid);
            let _ = child.wait();
            sweep_group(pid);
            break (Bounded::TimedOut { seconds: timeout.as_secs() }, OutputCut::default());
        }
        std::thread::sleep(POLL);
    };
    darkmux_types::child_registry::deregister(pid);
    outcome
}

/// SIGKILL the child's whole process group, then the pid itself as a
/// backstop (a child that failed its own `setpgid` is still in darkmux's
/// group, where the negative-pid kill must NOT be sent — killing
/// `-getpgrp()` would take darkmux down with it, so the group kill is only
/// ever addressed to the child's own pid-as-pgid).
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

/// How many times [`sweep_group`] looks for a member left in the group.
const SWEEP_ROUNDS: u32 = 50;

/// (#2823) After [`kill_group`] and the reap of its leader: SIGKILL the
/// group again for as long as a member is left in it. A child the command
/// was forking at the moment of the first kill is not yet a member that
/// kill reaches, and lives on in the dead group (measured on macOS: 7 of
/// 10 single kills against a shell forking in a loop left one). The group
/// id stays reserved while any member is left (see `kill_group`'s F2 note
/// in `run_bounded`), and each kill follows a look that found a member, so
/// it never reaches another group. Bounded: a command that keeps forking
/// faster than it is killed is left after [`SWEEP_ROUNDS`] looks.
///
/// On Linux a group kill does reach a child forked during it, so the sweep
/// finds nothing left to kill there. Linux does count a group whose only
/// members are zombies (exited, not yet reaped by init) as having members,
/// so the sweep can look again for up to [`SWEEP_ROUNDS`] x 10 ms (about
/// 0.5 s) while they are reaped: a bounded delay, never a leak.
#[cfg(unix)]
fn sweep_group(pid: u32) {
    sweep_group_with(|| group_has_members(pid), || kill_group(pid), Duration::from_millis(10));
}

/// [`sweep_group`]'s loop: `kill` only after `has_members` said yes, and
/// `nap` between rounds.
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

/// Whether process group `pid` has a member this process may signal.
/// macOS answers `EPERM` for a group whose only members are zombies, which
/// reads as empty here: there is nothing left to kill.
#[cfg(unix)]
fn group_has_members(pid: u32) -> bool {
    unsafe { libc::kill(-(pid as libc::pid_t), 0) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// (#3074) A signal observed BEFORE the spawn means nothing is spawned.
    /// A program that cannot exist makes that observable without a race: a
    /// real spawn attempt reports `SpawnFailed`, the guard reports
    /// `Interrupted`.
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

    fn sh(command: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }

    /// A sleep duration no other process on this machine is using — the
    /// test binary's own pid as a fractional part, so a leftover from an
    /// EARLIER run (or another worktree's suite) can never satisfy the
    /// `pgrep` these tests do. BSD/GNU `sleep` both take a decimal.
    fn marker(tag: u32) -> String {
        format!("861{tag}.{}", std::process::id())
    }

    /// `pgrep -f "sleep <marker>"`, retried for up to ~3s — a group kill is
    /// delivered synchronously but the kernel reaps asynchronously, and a
    /// loaded machine can lag. Returns the surviving pids (empty = nothing
    /// left).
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

    /// One `pgrep -f "sleep <marker>"`, no retry: the pids running now.
    fn survivors_now(m: &str) -> String {
        let found = Command::new("pgrep")
            .args(["-f", &format!("sleep {m}")])
            .output()
            .expect("pgrep must be available");
        String::from_utf8_lossy(&found.stdout).trim().to_string()
    }

    /// (regression, found by this module's own suite) A command that
    /// leaves something running and exits must not hang the runner. The
    /// forked process inherits the stdout pipe's write end, so `read_to_end`
    /// on that pipe never returns — the first cut of this module `join`ed
    /// the drain threads and deadlocked the whole test binary that way.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_that_leaves_a_process_holding_stdout_still_returns() {
        let m = marker(5);
        let started = Instant::now();
        let out = run_bounded(sh(&format!("sleep {m} & printf ok")), Duration::from_secs(600));
        let elapsed = started.elapsed();
        // (#2310 fix-loop E2) The runner now kills the pipe-holding
        // group itself, so this is belt-and-braces rather than the
        // cleanup it used to be — see
        // `a_finished_command_that_leaves_a_process_holding_stdout_has_its_group_killed`.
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

    /// (#2361, S4-4) The bound is real: a 300-second sleep under a 2-second
    /// deadline returns in about the deadline, not in five minutes.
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

    /// The kill reaches the whole GROUP, not just the `sh`: a command that
    /// forks leaves nothing behind. The marker is a unique sleep duration
    /// so `pgrep` can only match this test's own child.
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

    /// (#2823) A command that forks in a loop, at most four live children at
    /// a time (it kills each batch itself), so a run holds the burst small
    /// on any machine. It writes `started` first. On macOS one group kill
    /// against it left a child forked mid-kill alive in 6 of 20 tries.
    fn forking_loop(m: &str, started: &std::path::Path) -> String {
        format!(
            ": > '{}'; while :; do sleep {m} & a=$!; sleep {m} & b=$!; sleep {m} & c=$!; sleep {m} & d=$!; \
             kill $a $b $c $d 2>/dev/null; done",
            started.display()
        )
    }

    /// How many runs each kill-path test makes at once: one run's kill lands
    /// mid-fork about a third of the time, so with the sweep removed these
    /// leave a survivor all but certainly.
    const FORK_TRIALS: usize = 16;

    /// `run(i, started_i)` for each trial on threads of its own, each with
    /// its own `started` file under `dir`; their outcomes.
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

    /// Nothing named `sleep <m>` is left running half a second on.
    fn assert_none_left(m: &str, path: &str) {
        std::thread::sleep(Duration::from_millis(500));
        let left = survivors_now(m);
        let _ = Command::new("pkill").args(["-f", &format!("sleep {m}")]).status();
        assert!(left.is_empty(), "children of a command killed on the {path} path were left running: {left}");
    }

    /// (#2823) Each `run_bounded` kill path sweeps the group: a command
    /// forking when it is killed leaves nothing running. With that path's
    /// sweep removed these fail on macOS. Linux's group kill reaches a child
    /// forked during it, so there they hold either way.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_command_forking_when_its_bound_runs_out_leaves_nothing_running() {
        let (m, dir) = (marker(9), tempfile::tempdir().unwrap());
        let outs = run_trials(dir.path(), |started| run_bounded(sh(&forking_loop(&m, started)), Duration::from_millis(100)));
        assert!(outs.iter().all(|o| matches!(o, Bounded::TimedOut { .. })), "{outs:?}");
        assert_none_left(&m, "timeout");
    }

    /// (#2823) The interrupt path, as above.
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
        let outs = run_trials(dir.path(), |started| run_bounded(sh(&forking_loop(&m, started)), Duration::from_secs(60)));
        let raised = raiser.join();
        darkmux_types::interrupt::reset_for_test();
        raised.expect("the raiser must see every command running, then raise the flag");
        assert!(outs.iter().all(|o| matches!(o, Bounded::Interrupted)), "{outs:?}");
        assert_none_left(&m, "interrupt");
    }

    /// (#2823) The finished path, as above: the command exits at once and
    /// leaves the forking loop holding its output, which `run_bounded` kills
    /// once the drain grace is out.
    #[test]
    #[serial_test::serial]
    #[cfg(unix)]
    fn a_finished_command_whose_leftover_is_forking_leaves_nothing_running() {
        let (m, dir) = (marker(11), tempfile::tempdir().unwrap());
        let outs = run_trials(dir.path(), |started| {
            run_bounded(sh(&format!("( {} ) & :", forking_loop(&m, started))), Duration::from_secs(60))
        });
        assert!(outs.iter().all(|o| matches!(o, Bounded::Finished { success: true, .. })), "{outs:?}");
        assert_none_left(&m, "finished");
    }

    /// (#2823) The sweep kills only after a look found a member, and stops
    /// at the first look that finds none, so it never signals a group that
    /// has emptied (whose id could be reused).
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

    /// (#2823) A live group has members; once its only member is killed and
    /// reaped it has none.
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

    /// (#2823) A member left in the group after its leader is killed and
    /// reaped is killed too. This is the state a group kill leaves when the
    /// command was forking at that moment: the new child was not yet a
    /// member the kill reached (measured on macOS: one `kill(-pgid)` against
    /// a shell forking in a loop left a survivor in 7 of 10 tries, a second
    /// kill after the reap in 0 of 10), and it lives on in the dead group.
    /// Built here without the race: only the leader is killed.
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

    /// (#2361, S4-4) A caught SIGTERM/SIGINT reaches the command: the run
    /// stops promptly, the child's whole group is killed (nothing
    /// orphaned), and the caller gets a fact it can record — which is what
    /// lets the launcher's `LaunchFinalizeGuard` write the mission's
    /// terminal record instead of the mission sitting Active until a
    /// `test_command` that may never return does.
    ///
    /// The signal lands WHILE the command runs, which is the case this
    /// test exists for. It used to be raised before `run_bounded`, and since
    /// #3074 that returns at the pre-spawn guard: nothing spawned, the
    /// survivors check had nothing to find, and the poll loop's own
    /// interrupt branch ran only when some other test's timing happened to
    /// reach it (a CRAP wobble on `spawn_and_poll`, 12.1 to 12.3). The
    /// raiser waits until the command has written a file, which can only
    /// happen after `spawn`, so the pre-spawn guard is already behind it and
    /// the poll loop is the one that sees the flag. A file, not `pgrep`:
    /// a process listing that stalls on a busy host left the flag unraised
    /// and the test waiting out its bound. That bound is 60 s, so a raiser
    /// that never raises fails the test rather than hanging it.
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

    /// The pid is REGISTERED while the command runs, which is the whole
    /// mechanism by which a launcher's `LaunchFinalizeGuard` reaps it on a
    /// caught signal. Proven from the outside, the way the guard does it:
    /// `child_registry::kill_all` — which knows only registered pids —
    /// must end a command that would otherwise run for minutes.
    #[test]
    #[serial_test::serial] // the child registry is process-wide
    fn the_running_child_is_registered_so_the_guards_kill_all_can_reap_it() {
        darkmux_types::child_registry::reset_for_test();
        let handle = std::thread::spawn(|| run_bounded(sh("sleep 240"), Duration::from_secs(600)));
        // Give the spawn + registration a beat, then reap the way the
        // launch guard does.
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

    /// (#2310 fix-loop E2, from the loop-D review) A command that FINISHES
    /// but leaves something holding its stdout pipe has its process group
    /// killed before the runner returns.
    ///
    /// The drain grace exists so a held-open pipe cannot hang the runner —
    /// but expiring it and walking away leaks whatever is holding the pipe.
    /// A `test_command` that starts a daemon then leaked one process PER
    /// GATED MOD, and paid a flat 2s for the privilege. The requirement is
    /// the kill; the time saving is a consequence.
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
        // A bonus, not the requirement: with the group killed the drains
        // hit EOF instead of burning the whole grace.
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
    }

    /// (#2310 fix-loop E2, from the loop-D review) A configured `0` means
    /// UNBOUNDED, the way every other darkmux zero-knob does — not "kill
    /// instantly", which is what it meant before: `started.elapsed() >= 0`
    /// is true on the first poll, so a `0` in config.json turned every step
    /// command into a `TimedOut{0}` after about a millisecond.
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
        // And a real command under it still runs to completion rather than
        // being killed on the first poll.
        match run_bounded(sh("printf hi"), timeout) {
            Bounded::Finished { success, stdout, .. } => {
                assert!(success);
                assert_eq!(String::from_utf8_lossy(&stdout), "hi");
            }
            other => panic!("a zero bound must not kill anything, got {other:?}"),
        }
    }

    /// A non-zero configured value is still a real bound — without this,
    /// making `configured_timeout` return `UNBOUNDED` unconditionally would
    /// leave the test above green.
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

    /// A command that writes 1 MiB to each stream under a 64 KiB cap keeps
    /// the head and the tail of each, with a note in between naming how many
    /// bytes were cut and the cap. The first and last bytes are distinct
    /// markers, so a head-only or tail-only cut fails here.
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

    /// The cut each stream took is reported alongside the output, and
    /// agrees with its note; a stream that fit reports none.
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

    /// The stream never holds more than its cap while a command writes
    /// past it, which is what bounds memory: checked after every chunk, not
    /// only at the end.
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

    /// Output that fits the cap comes back byte for byte, with no note; one
    /// byte over is cut and says so.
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
}
