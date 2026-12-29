//! Reaps what a killed test process leaves: a watchdog on a pipe, then a sweep at the next startup. Why: #2716.
//! Any new child that never exits on its own must go through `place` and `register`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// EOF means the harness is gone, so reap; `stand-down` means exit quietly. Why: #2716.
/// TERM only: the next startup sweep escalates for a survivor.
const WATCHDOG_SCRIPT: &str = r#"
REGISTRY="$1"
TAB=$(printf '\t')
while IFS= read -r line; do
  if [ "$line" = "stand-down" ]; then
    exit 0
  fi
done
# EOF on stdin: the harness died, for any reason including SIGKILL.
#
# (#2751) Reap by REGISTRY, not by process group. This watchdog is in its
# OWN SESSION, so it cannot share a process group with the fixtures --
# `setpgid` is refused across a session boundary. `kill` is NOT: signalling
# a process GROUP from another session is permitted, and each fixture is
# its own group leader, so `kill -TERM -$pid` still reaches anything the
# fixture itself spawned. Verified before this was written: a process in a
# fresh session TERMs another session's group and the target reaches state
# Z.
#
# The `lstart` equality is the same defence the startup sweep uses. It is
# what makes signalling a recorded pid safe against pid reuse: a recycled
# pid necessarily started later than the record, so its `lstart` differs.
[ -n "$REGISTRY" ] && [ -f "$REGISTRY" ] || exit 0
while IFS="$TAB" read -r role pid started command; do
  [ "$role" = "child" ] || continue
  [ -n "$pid" ] || continue
  now=$(LC_ALL=C ps -o lstart= -p "$pid" 2>/dev/null | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')
  [ -n "$now" ] || continue
  [ "$now" = "$started" ] || continue
  kill -TERM -"$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null
done < "$REGISTRY"
exit 0
"#;

/// A pid alone is recycled; the start time pins it to one process. Why: #2726.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcId {
    pub pid: u32,
    pub started: String,
    /// Recorded for a human reader, never compared. Why: #2726.
    pub command: String,
}

/// A zombie counts as absent: `ps` lists it until its parent waits. Why: #2726.
pub fn identify(pid: u32) -> Option<ProcId> {
    let out = ps_query(pid).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let line = String::from_utf8_lossy(&out.stdout);
    parse_ps_line(&line).map(|(started, command)| ProcId {
        pid,
        started,
        command,
    })
}

/// The locale is pinned: only C and en_US render the 24-character date `split_lstart` slices at. Why: #2726.
fn ps_query(pid: u32) -> Command {
    let mut cmd = Command::new("ps");
    cmd.args(["-o", "state=,lstart=,command=", "-p", &pid.to_string()])
        .env("LC_ALL", "C");
    cmd
}

fn parse_ps_line(line: &str) -> Option<(String, String)> {
    let line = line.trim_start();
    let (state, rest) = line.split_once(char::is_whitespace)?;
    if state.starts_with('Z') {
        return None; // exited; waiting to be reaped. Not running.
    }
    let (started, command) = split_lstart(rest.trim_start())?;
    Some((started.to_string(), command.to_string()))
}

/// `lstart` is `asctime(3)`: always 24 characters, with the day space-padded.
fn split_lstart(line: &str) -> Option<(&str, &str)> {
    const LSTART_LEN: usize = 24;
    if line.len() <= LSTART_LEN || !line.is_char_boundary(LSTART_LEN) {
        return None;
    }
    let (started, rest) = line.split_at(LSTART_LEN);
    Some((started.trim(), rest.trim()))
}

impl ProcId {
    fn to_line(&self, role: &str) -> String {
        // Tab-separated: both fields contain spaces.
        format!("{role}\t{}\t{}\t{}\n", self.pid, self.started, self.command)
    }

    fn from_line(line: &str) -> Option<(String, ProcId)> {
        let mut parts = line.splitn(4, '\t');
        let role = parts.next()?.to_string();
        let pid: u32 = parts.next()?.parse().ok()?;
        let started = parts.next()?.to_string();
        let command = parts.next()?.to_string();
        Some((
            role,
            ProcId {
                pid,
                started,
                command,
            },
        ))
    }

    /// Compares the start time, not the command: `redis-server` rewrites its own title. Why: #2726.
    pub fn still_running(&self) -> bool {
        identify(self.pid).is_some_and(|live| live.started == self.started)
    }
}

/// Public so a test can check a real harness's fixtures against the sweep's own rule.
pub fn registry_entries(path: &Path) -> Vec<(String, ProcId)> {
    let Ok(body) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    body.lines().filter_map(ProcId::from_line).collect()
}

/// The sequence number matters: the clock is only microsecond-grained and tests run concurrently. Why: #2726.
fn registry_file_name(owner_pid: u32, nanos: u128) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{owner_pid}-{nanos}-{seq}.fixtures")
}

/// The manifest's own `target/`, so a lane run and an ordinary run sweep each other's leftovers. Why: #3953.
fn registry_dir() -> PathBuf {
    registry_dir_for(std::fs::read_link("/proc/self/ns/pid").ok().as_deref())
}

/// One per PID namespace: a live owner in another one reads as dead. Why: #3710.
fn registry_dir_for(pid_namespace: Option<&Path>) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/.e2e-fixtures");
    pid_namespace.map_or(dir.clone(), |ns| dir.join(ns))
}

/// Returns how many processes it signaled.
pub fn sweep_stale_registries() -> usize {
    static SWEPT: OnceLock<usize> = OnceLock::new();
    *SWEPT.get_or_init(|| sweep_stale_registries_in(&registry_dir()))
}

pub fn sweep_stale_registries_in(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0; // no registry dir yet: nothing has ever run here.
    };
    let mut reaped = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("fixtures") {
            continue;
        }
        let Ok(body) = std::fs::read_to_string(&path) else {
            continue;
        };
        let mut owner: Option<ProcId> = None;
        let mut children: Vec<ProcId> = Vec::new();
        for line in body.lines() {
            match ProcId::from_line(line) {
                Some((role, proc)) if role == "owner" => owner = Some(proc),
                Some((role, proc)) if role == "child" => children.push(proc),
                _ => {}
            }
        }
        // Fail closed: a live owner is a concurrent run, and an unreadable owner line means unknown, not dead.
        // Why: #2726.
        if owner.as_ref().is_none_or(ProcId::still_running) {
            continue;
        }
        let mut unconfirmed: Vec<ProcId> = Vec::new();
        for child in &children {
            if !child.still_running() {
                continue;
            }
            if reap_confirmed(child) {
                reaped += 1;
            } else {
                unconfirmed.push(child.clone());
            }
        }
        // Only now: the record is the sole handle on a fixture that ignored the signal. Why: #2726.
        rewrite_or_remove(&path, owner.as_ref(), &unconfirmed);
    }
    reaped
}

/// Costs wall clock only when a fixture is wedged.
const SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// `false` when it still runs after TERM and KILL: the caller must keep its record.
fn reap_confirmed(child: &ProcId) -> bool {
    signal_term(child.pid);
    if wait_until_gone(child, SIGNAL_GRACE) {
        return true;
    }
    signal_kill(child.pid);
    wait_until_gone(child, SIGNAL_GRACE)
}

fn wait_until_gone(child: &ProcId, within: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + within;
    loop {
        if !child.still_running() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Split out because no test can make a process that ignores KILL.
fn rewrite_or_remove(path: &Path, owner: Option<&ProcId>, unconfirmed: &[ProcId]) {
    if unconfirmed.is_empty() {
        let _ = std::fs::remove_file(path);
        return;
    }
    let mut body = String::new();
    if let Some(owner) = owner {
        body.push_str(&owner.to_line("owner"));
    }
    for child in unconfirmed {
        body.push_str(&child.to_line("child"));
    }
    let _ = write_atomic(path, &body);
}

/// Renamed into place, so a sweeping sibling never sees a half-written file. Why: #2726.
fn write_atomic(path: &Path, body: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("fixtures.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

fn signal_term(pid: u32) {
    signal(pid, "TERM");
}

fn signal_kill(pid: u32) {
    signal(pid, "KILL");
}

fn signal(pid: u32, name: &str) {
    let _ = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("kill -{name} {pid} 2>/dev/null"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub struct FixtureGroup {
    /// `None` on a platform without process groups, where only the registry half works.
    watchdog: Option<Child>,
    pgid: Option<u32>,
    registry: PathBuf,
    stood_down: bool,
}

#[cfg(unix)]
extern "C" {
    fn setsid() -> i32;
    fn getsid(pid: i32) -> i32;
}

impl FixtureGroup {
    /// Never fails the harness: a watchdog that cannot spawn is reported on stderr and the registry half remains.
    pub fn arm() -> Self {
        sweep_stale_registries();

        let dir = registry_dir();
        let _ = std::fs::create_dir_all(&dir);
        let owner_pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let registry = dir.join(registry_file_name(owner_pid, nanos));
        if let Some(owner) = identify(owner_pid) {
            // Atomic: a sibling must never see the file without its owner line. Why: #2726.
            if let Err(e) = write_atomic(&registry, &owner.to_line("owner")) {
                eprintln!(
                    "[fixture-reaper] could not write the fixture registry at {}: {e}. \
                     This run's fixtures will not be reapable by a later run's startup \
                     sweep; the die-with-parent watchdog is still armed (#2716)",
                    registry.display()
                );
            }
        }

        let (watchdog, pgid) = Self::spawn_watchdog(&registry);
        if watchdog.is_none() {
            eprintln!(
                "[fixture-reaper] could not spawn the watchdog, so `place` is a no-op and \
                 nothing will reap this run's fixtures if it is killed. The startup-sweep \
                 half still applies on the NEXT run (#2716)"
            );
        }
        Self {
            watchdog,
            pgid,
            registry,
            stood_down: false,
        }
    }

    /// On a live run, an exited watchdog means the die-with-parent guard is gone. Why: #2726.
    pub fn watchdog_lost(&mut self) -> bool {
        match self.watchdog.as_mut() {
            // `stood_down` means we asked it to exit; that is not a loss.
            Some(_) if self.stood_down => false,
            Some(watchdog) => matches!(watchdog.try_wait(), Ok(Some(_))),
            None => true,
        }
    }

    #[cfg(unix)]
    fn spawn_watchdog(registry: &Path) -> (Option<Child>, Option<u32>) {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(WATCHDOG_SCRIPT)
            // `$0` for the shell, then `$1` = the registry this watchdog
            // reaps from on EOF.
            .arg("darkmux-fixture-watchdog")
            .arg(registry)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: `setsid` is async-signal-safe and touches only the forked child. It starts a new process group too,
        // so never add `.process_group(0)`: `setsid` fails with EPERM for a group leader. Why: #2751.
        unsafe {
            cmd.pre_exec(|| {
                // Not fatal: the watchdog still reaps, only inside the caller's session.
                setsid();
                Ok(())
            });
        }
        let spawned = cmd.spawn();
        match spawned {
            Ok(child) => {
                let pgid = child.id();
                (Some(child), Some(pgid))
            }
            Err(_) => (None, None),
        }
    }

    #[cfg(not(unix))]
    fn spawn_watchdog(_registry: &Path) -> (Option<Child>, Option<u32>) {
        (None, None)
    }

    /// Call on every fixture command, before `.spawn()`.
    pub fn place(&self, cmd: &mut Command) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Leads its own group: `setpgid` cannot join the watchdog's session, but a group kill can reach across.
            // Why: #2751.
            let _ = self.pgid;
            cmd.process_group(0);
        }
        #[cfg(not(unix))]
        {
            let _ = cmd;
        }
    }

    pub fn registry_path(&self) -> &Path {
        &self.registry
    }

    /// Returns the error so boot fails: an unregistered fixture is a silent hole in the guard. Why: #2726.
    pub fn register(&mut self, child: &Child) -> Result<(), String> {
        if self.watchdog_lost() {
            eprintln!(
                "[fixture-reaper] the watchdog is gone; this run's fixtures will not die \
                 with it. The registry half still applies (#2716)"
            );
        }
        let pid = child.id();
        let proc = identify(pid).ok_or_else(|| {
            format!("fixture pid {pid} was already gone when it was registered")
        })?;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&self.registry)
            .map_err(|e| {
                format!(
                    "opening the fixture registry {} to record pid {pid}: {e}",
                    self.registry.display()
                )
            })?;
        f.write_all(proc.to_line("child").as_bytes()).map_err(|e| {
            format!(
                "recording pid {pid} in the fixture registry {}: {e}",
                self.registry.display()
            )
        })
    }

    /// For a fixture that exited at startup and is being replaced on a fresh port. Why: #2898.
    pub fn forget(&mut self, pid: u32) -> Result<(), String> {
        let body = std::fs::read_to_string(&self.registry)
            .map_err(|e| format!("reading the fixture registry {}: {e}", self.registry.display()))?;
        let kept: String = body
            .split_inclusive('\n')
            .filter(|line| {
                !matches!(ProcId::from_line(line.trim_end_matches('\n')),
                    Some((ref role, ref proc)) if role == "child" && proc.pid == pid)
            })
            .collect();
        let tmp = PathBuf::from(format!("{}.forget", self.registry.display()));
        std::fs::write(&tmp, kept)
            .and_then(|()| std::fs::rename(&tmp, &self.registry))
            .map_err(|e| format!("rewriting the fixture registry {}: {e}", self.registry.display()))
    }

    /// Call only once the children are killed: this disarms both halves of the guard. Why: #2726.
    pub fn stand_down(&mut self) {
        if self.stood_down {
            return;
        }
        self.stood_down = true;
        if let Some(watchdog) = self.watchdog.as_mut() {
            if let Some(stdin) = watchdog.stdin.as_mut() {
                let _ = stdin.write_all(b"stand-down\n");
                let _ = stdin.flush();
            }
            // If the write above failed, this EOF makes the watchdog reap, which is harmless here.
            drop(watchdog.stdin.take());
            let _ = watchdog.wait();
        }
        let _ = std::fs::remove_file(&self.registry);
    }
}

// No `Drop` for `FixtureGroup`, on purpose: it would disarm both guards on boot's error paths and orphan
// Redis. Why: #2726.

#[cfg(test)]
mod tests {
    /// `getsid(2)`, not `ps -o sess=`: macOS prints 0 there for every process. Why: #2751.
    #[cfg(unix)]
    #[test]
    fn the_watchdog_leaves_the_harness_session() {
        let mut group = FixtureGroup::arm();
        let watchdog_pid = match group.pgid {
            Some(p) => p,
            // Spawn failed; there is no watchdog to make a claim about.
            None => return,
        };

        // SAFETY: `getsid` only reads kernel state for a pid.
        let ours = unsafe { getsid(0) };
        let theirs = unsafe { getsid(watchdog_pid as i32) };
        group.stand_down();

        assert!(ours > 0, "getsid(0) failed for this process");
        assert!(
            theirs > 0,
            "getsid failed for the watchdog (pid {watchdog_pid}); it must be alive here"
        );
        assert_ne!(
            theirs, ours,
            "the watchdog is still in this process's session ({ours}), so a session-wide or \
             tree-walking kill reaches it and takes the die-with-parent guard down together \
             with the harness — leaving every fixture orphaned until some later run's \
             startup sweep happens along (#2751)"
        );
    }

    use super::*;

    /// Stands for a server the harness did not start.
    fn spawn_stranger() -> Child {
        Command::new("sleep")
            .arg("30")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning a stand-in stranger process")
    }

    fn write_registry(dir: &Path, name: &str, lines: &str) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join(format!("{name}.fixtures"));
        std::fs::write(&path, lines).unwrap();
        path
    }

    fn alive(pid: u32) -> bool {
        identify(pid).is_some()
    }

    /// Why: #2726.
    #[cfg(unix)]
    #[test]
    fn boot_s_error_path_reaps_its_fixture_rather_than_disarming_both_guards() {
        let mut cmd = Command::new("sleep");
        cmd.arg("60").stdout(Stdio::null()).stderr(Stdio::null());

        let (pid, registry) = {
            let mut group = FixtureGroup::arm();
            group.place(&mut cmd);
            let child = cmd.spawn().expect("spawning the stand-in fixture");
            let pid = child.id();
            group.register(&child).expect("registering the fixture");
            let registry = group.registry_path().to_path_buf();
            // `Child` has no killing `Drop`, so this is what boot's `?` does to it.
            std::mem::forget(child);
            (pid, registry)
            // `group` drops here: the early return.
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while identify(pid).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let survived = identify(pid).is_some();
        if survived {
            // Never leave the probe's own orphan behind.
            signal_kill(pid);
        }
        assert!(
            !survived,
            "the fixture outlived a harness that errored out after spawning it. `boot` has \
             four fallible steps after `spawn_redis`, two of them timeouts on a contended \
             machine, and `redis: Child` has no killing `Drop` — so if the group also \
             stands the watchdog down on the way out, nothing reaps it and the registry \
             entry that would have let a later sweep find it is deleted too (#2716)"
        );
        assert!(
            registry.exists(),
            "a run that ended badly must LEAVE its registry file behind — that record is \
             the only thing a later startup sweep can act on (#2716)"
        );
        let _ = std::fs::remove_file(&registry);
    }

    /// Why: #2726.
    #[test]
    fn an_ownerless_registry_authorizes_nothing_and_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stranger = spawn_stranger();
        let pid = stranger.id();
        let child = identify(pid).expect("child must be identifiable");
        // A real identity, so only the owner gate protects this process.
        let path = write_registry(
            tmp.path(),
            "torn-owner-write",
            &format!("owner\tnot-a-pid\ttruncated\n{}", child.to_line("child")),
        );

        let reaped = sweep_stale_registries_in(tmp.path());

        assert_eq!(reaped, 0, "an unidentifiable owner must authorize no kills");
        assert!(
            alive(pid),
            "the sweep killed a process named in a registry file whose owner it could not \
             identify. `None` there means 'we cannot tell whose run this is', and the only \
             safe reading of that is to touch nothing (#2716)"
        );
        assert!(
            path.exists(),
            "a file the sweep could not act on must be left in place, not deleted — \
             removing evidence we declined to act on is how the next reader loses the \
             ability to act on it either (#2716)"
        );
        let _ = stranger.kill();
        let _ = stranger.wait();
    }

    /// Why: #2726.
    #[cfg(unix)]
    #[test]
    fn sweep_escalates_to_kill_when_a_fixture_ignores_term() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stubborn = Command::new("/bin/sh")
            .arg("-c")
            .arg("trap '' TERM; while :; do sleep 1; done")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawning a TERM-immune fixture");
        let pid = stubborn.id();
        let child = identify(pid).expect("child must be identifiable");
        write_registry(
            tmp.path(),
            "stubborn",
            &format!(
                "owner\t0\tThu Jan  1 00:00:00 1970\t/nonexistent/owner\n{}",
                child.to_line("child")
            ),
        );

        let reaped = sweep_stale_registries_in(tmp.path());
        let gone = !alive(pid);
        // Clean up before asserting: `stubborn` ignores TERM, so a bare `wait()` could block forever.
        if !gone {
            signal_kill(pid);
        }
        let _ = stubborn.wait();

        assert_eq!(
            reaped, 1,
            "a fixture that ignores TERM must still be reaped — the watchdog sends TERM only, \
             and its own justification for that is that the startup sweep catches survivors \
             (#2716)"
        );
        assert!(gone, "the TERM-immune fixture survived the sweep");
    }

    /// Asserted on the disposal step alone: no process ignores KILL. Why: #2726.
    #[test]
    fn an_unconfirmed_fixture_keeps_its_record_instead_of_losing_it() {
        let tmp = tempfile::tempdir().unwrap();
        let owner = ProcId {
            pid: 4242,
            started: "Thu Jan  1 00:00:00 1970".to_string(),
            command: "/nonexistent/owner".to_string(),
        };
        let survivor = ProcId {
            pid: 4243,
            started: "Thu Jan  1 00:00:01 1970".to_string(),
            command: "redis-server --port 1".to_string(),
        };
        let path = tmp.path().join("kept.fixtures");

        rewrite_or_remove(&path, Some(&owner), std::slice::from_ref(&survivor));
        let kept = registry_entries(&path);
        assert_eq!(
            kept,
            vec![
                ("owner".to_string(), owner.clone()),
                ("child".to_string(), survivor),
            ],
            "a fixture that survived both signals must stay in the registry, with its owner \
             line intact so a later sweep still reads the file as orphaned (#2716)"
        );

        rewrite_or_remove(&path, Some(&owner), &[]);
        assert!(
            !path.exists(),
            "with every fixture confirmed gone the record is disposable and should go"
        );
    }

    /// A handle opened earlier still reads the old bytes after a rename, but not after a truncate. Why: #2726.
    #[test]
    fn the_registry_is_replaced_not_truncated_in_place() {
        use std::io::Read;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("atomic.fixtures");
        let before = "owner\t1\tstale\told\n";
        std::fs::write(&path, before).unwrap();
        let mut held_open = std::fs::File::open(&path).expect("holding the pre-write inode");

        write_atomic(&path, "owner\t2\tfresh\tnew-and-rather-longer\n").expect("write");

        let mut seen_through_the_old_handle = String::new();
        held_open
            .read_to_string(&mut seen_through_the_old_handle)
            .expect("reading through the pre-write handle");
        assert_eq!(
            seen_through_the_old_handle, before,
            "the registry was mutated in place rather than replaced, so a reader that opened \
             it a moment earlier had the bytes changed underneath it — which is the same \
             window in which a sibling run sees an owner-less, child-less file (#2716)"
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "owner\t2\tfresh\tnew-and-rather-longer\n",
            "a fresh reader must see the complete new content"
        );
        assert!(
            !tmp.path().join("atomic.fixtures.tmp").exists(),
            "the temp file must be renamed away, not left beside the registry"
        );
    }

    /// Why: #2726.
    #[test]
    fn two_registry_names_at_the_same_instant_still_differ() {
        assert_ne!(
            registry_file_name(4242, 1_789_477_487_883_790_000),
            registry_file_name(4242, 1_789_477_487_883_790_000),
            "two FixtureGroups armed in the same microsecond of the same process got the same \
             registry path, so each can delete the other's live record (#2716)"
        );
    }

    #[test]
    fn a_sweep_never_judges_a_record_from_another_pid_namespace() {
        let (one, two) = (Path::new("pid:[4026531836]"), Path::new("pid:[4026532201]"));
        assert_ne!(registry_dir_for(Some(one)), registry_dir_for(Some(two)));
        assert!(registry_dir_for(Some(one)).starts_with(registry_dir_for(None)));
    }

    #[test]
    fn forget_removes_only_the_named_child_entry() {
        let mut group = FixtureGroup::arm();
        let mut kept = spawn_stranger();
        let mut gone = spawn_stranger();
        group.register(&kept).expect("registering the kept fixture");
        group.register(&gone).expect("registering the forgotten fixture");
        let before = std::fs::read_to_string(group.registry_path()).expect("registry");

        group.forget(gone.id()).expect("forgetting a registered fixture");

        let after = std::fs::read_to_string(group.registry_path()).expect("registry");
        let pids: Vec<u32> = registry_entries(group.registry_path())
            .into_iter()
            .filter(|(role, _)| role == "child")
            .map(|(_, p)| p.pid)
            .collect();
        assert_eq!(pids, vec![kept.id()], "only the forgotten pid's entry may go");
        assert!(after.starts_with("owner\t"), "the owner line must survive: {after:?}");
        assert_eq!(
            before.lines().filter(|l| !l.contains(&format!("\t{}\t", gone.id()))).collect::<Vec<_>>(),
            after.lines().collect::<Vec<_>>(),
            "every other line must be kept as it was"
        );

        for child in [&mut kept, &mut gone] {
            let _ = child.kill();
            let _ = child.wait();
        }
        group.stand_down();
    }

    #[test]
    fn register_reports_a_failure_instead_of_swallowing_it() {
        let mut group = FixtureGroup::arm();
        std::fs::remove_file(group.registry_path()).expect("removing the registry");
        let mut child = spawn_stranger();

        let err = group
            .register(&child)
            .expect_err("registering into a missing registry file must fail");
        assert!(
            err.contains("fixture registry"),
            "the error must name what could not be recorded; got {err:?}"
        );

        let _ = child.kill();
        let _ = child.wait();
        group.stand_down();
    }

    /// Why: #2726.
    #[cfg(unix)]
    #[test]
    fn a_dead_watchdog_is_detected_rather_than_assumed_alive() {
        let mut group = FixtureGroup::arm();
        assert!(
            !group.watchdog_lost(),
            "a freshly armed group has a live watchdog"
        );

        let pgid = group.pgid.expect("watchdog must have spawned");
        // A positive pid signals the watchdog ALONE, not its group.
        signal_kill(pgid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !group.watchdog_lost() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        assert!(
            group.watchdog_lost(),
            "the watchdog exited and the group still reports it alive, so a run would carry \
             on with the guard silently absent (#2716)"
        );
        group.stand_down();
    }

    /// Why: #2726.
    #[test]
    fn the_ps_query_pins_the_locale() {
        let cmd = ps_query(std::process::id());
        let lc_all = cmd
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new("LC_ALL"))
            .and_then(|(_, v)| v);
        assert_eq!(
            lc_all,
            Some(std::ffi::OsStr::new("C")),
            "`ps -o lstart=` is locale-formatted — de_DE renders 25 characters, fr_FR 27, \
             ja_JP multibyte. Unpinned, a locale change between the run that writes a record \
             and the run that reads it makes every record unmatchable and disables the sweep \
             with no signal (#2716)"
        );
    }

    #[test]
    fn a_zombie_reads_as_gone_not_as_running() {
        assert_eq!(
            parse_ps_line("Z    Tue Sep 15 20:20:42 2026     <defunct>"),
            None,
            "a zombie is an exited process; treating it as running makes every 'it is gone \
             now' assertion in this module vacuous (#2716)"
        );
        assert_eq!(
            parse_ps_line("S    Tue Sep 15 20:20:42 2026     sleep 20"),
            Some(("Tue Sep 15 20:20:42 2026".to_string(), "sleep 20".to_string())),
            "a running process must still parse into its start time and command"
        );
        assert_eq!(parse_ps_line(""), None, "an empty ps result is not a process");
    }

    /// A real child, so a change in `ps` output cannot leave the parser test passing alone. Why: #2726.
    #[test]
    fn identify_reports_a_killed_but_unreaped_child_as_gone() {
        let mut child = spawn_stranger();
        let pid = child.id();
        assert!(identify(pid).is_some(), "the child must be visible while running");
        let _ = child.kill();
        // Not `child.wait()`: the test needs the exited process still unreaped.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while identify(pid).is_some() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        assert!(
            identify(pid).is_none(),
            "a killed child whose parent has not reaped it must read as gone (#2716)"
        );
        let _ = child.wait();
    }

    #[test]
    fn identify_round_trips_a_live_process_through_the_registry_line() {
        let mut child = spawn_stranger();
        let proc = identify(child.id()).expect("a just-spawned child must be identifiable");
        assert_eq!(proc.pid, child.id());
        assert!(
            proc.command.contains("sleep"),
            "command field should carry the argv, got {:?}",
            proc.command
        );
        let line = proc.to_line("child");
        let (role, parsed) = ProcId::from_line(line.trim_end()).expect("line must parse back");
        assert_eq!(role, "child");
        assert_eq!(parsed, proc, "a registry line must round-trip exactly");
        let _ = child.kill();
        let _ = child.wait();
    }

    /// Why: #2726.
    #[test]
    fn sweep_leaves_a_process_whose_recorded_start_time_does_not_match() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stranger = spawn_stranger();
        let pid = stranger.id();
        // Pid 0 never exists, so the file reads as orphaned and is swept.
        write_registry(
            tmp.path(),
            "mismatched",
            &format!(
                "owner\t0\tThu Jan  1 00:00:00 1970\t/nonexistent/owner\n\
                 child\t{pid}\tThu Jan  1 00:00:00 1970\tredis-server --port 12345\n"
            ),
            // The command is wrong too, but it is not compared.
        );

        sweep_stale_registries_in(tmp.path());

        assert!(
            alive(pid),
            "the sweep killed pid {pid}, whose recorded start time is not the running \
             process's. That is the pid-reuse path, and on a developer machine the process \
             wearing a recycled pid is as likely to be their own Homebrew redis-server as \
             anything else (#2716)."
        );
        let _ = stranger.kill();
        let _ = stranger.wait();
    }

    /// `asctime(3)` is fixed-shape: the seconds are bytes 17..19, and the minute must not change.
    fn one_second_off(started: &str) -> String {
        let secs: u32 = started[17..19]
            .parse()
            .unwrap_or_else(|e| panic!("seconds field of {started:?}: {e}"));
        let shifted = if secs == 59 { 58 } else { secs + 1 };
        format!("{}{shifted:02}{}", &started[..17], &started[19..])
    }

    /// One second off, on the same day: a date-only comparison must fail here. Why: #2726.
    #[test]
    fn sweep_leaves_a_process_recorded_one_second_off_on_the_same_day() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stranger = spawn_stranger();
        let pid = stranger.id();
        let live = identify(pid).expect("the stranger must be identifiable");
        let recorded = ProcId {
            started: one_second_off(&live.started),
            ..live.clone()
        };

        // Control: the two timestamps differ only in the seconds.
        assert_ne!(
            recorded.started, live.started,
            "the probe must actually differ from the live start time"
        );
        assert_eq!(
            recorded.started[..17],
            live.started[..17],
            "the probe must keep the same day, hour and minute — otherwise it is not \
             testing second resolution"
        );
        assert_eq!(
            recorded.started[19..],
            live.started[19..],
            "the probe must keep the same year"
        );

        write_registry(
            tmp.path(),
            "one-second-off",
            &format!(
                "owner\t0\tThu Jan  1 00:00:00 1970\t/nonexistent/owner\n{}",
                recorded.to_line("child")
            ),
        );

        let reaped = sweep_stale_registries_in(tmp.path());
        let survived = alive(pid);
        // Clean up before asserting, so a failure leaves no process behind.
        let _ = stranger.kill();
        let _ = stranger.wait();

        assert_eq!(
            reaped, 0,
            "the sweep acted on a record whose start time is one second off the live \
             process. Gate 3 is second-resolution: it is what makes a recycled pid \
             unmatchable, since the process wearing the number started strictly later \
             than the record. A coarser comparison is a real widening of the only rule \
             standing between the sweep and a stranger (#2716)"
        );
        assert!(
            survived,
            "the sweep KILLED a live process recorded one second off, on the same day, in \
             the same minute (#2716)"
        );
    }

    #[test]
    fn sweep_cannot_reach_a_process_no_registry_names() {
        let tmp = tempfile::tempdir().unwrap();
        let mut stranger = spawn_stranger();
        let pid = stranger.id();
        write_registry(
            tmp.path(),
            "someone-else",
            "owner\t0\tThu Jan  1 00:00:00 1970\t/nonexistent/owner\n",
        );

        sweep_stale_registries_in(tmp.path());

        assert!(
            alive(pid),
            "a process no registry file names must be unreachable by the sweep (#2716)"
        );
        let _ = stranger.kill();
        let _ = stranger.wait();
    }

    /// The e2e binaries can run in parallel, so a live owner is a sibling run. Why: #2716.
    #[test]
    fn sweep_skips_a_registry_whose_owner_is_still_running() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fixture = spawn_stranger();
        let pid = fixture.id();
        // THIS test process stands in for the live owner.
        let owner = identify(std::process::id()).expect("self must be identifiable");
        let child = identify(pid).expect("child must be identifiable");
        let path = write_registry(
            tmp.path(),
            "live-owner",
            &format!("{}{}", owner.to_line("owner"), child.to_line("child")),
        );

        sweep_stale_registries_in(tmp.path());

        assert!(
            alive(pid),
            "the sweep killed a fixture whose owning test binary is still running — that is a \
             concurrently-executing sibling e2e binary, not an orphan (#2716)"
        );
        assert!(
            path.exists(),
            "a live owner's registry file must be left in place for that run to remove on its \
             own way out (#2716)"
        );
        let _ = fixture.kill();
        let _ = fixture.wait();
    }

    #[test]
    fn sweep_reaps_a_fixture_whose_owner_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fixture = spawn_stranger();
        let pid = fixture.id();
        let child = identify(pid).expect("child must be identifiable");
        write_registry(
            tmp.path(),
            "dead-owner",
            &format!(
                "owner\t0\tThu Jan  1 00:00:00 1970\t/nonexistent/owner\n{}",
                child.to_line("child")
            ),
        );

        let reaped = sweep_stale_registries_in(tmp.path());
        assert_eq!(reaped, 1, "the orphaned fixture should have been signaled");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while alive(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = fixture.wait();
        assert!(
            !alive(pid),
            "an orphaned fixture whose owner is gone and whose identity still matches must be \
             reaped by the startup sweep (#2716)"
        );
        assert!(
            std::fs::read_dir(tmp.path()).unwrap().count() == 0,
            "a swept registry file must be removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn place_makes_a_fixture_its_own_group_leader() {
        let mut group = FixtureGroup::arm();
        let watchdog_pgid = group.pgid.expect("watchdog must have spawned");

        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdout(Stdio::null()).stderr(Stdio::null());
        group.place(&mut cmd);
        let mut child = cmd.spawn().expect("spawning a placed child");

        let pgid_of = |pid: u32| -> u32 {
            let out = Command::new("ps")
                .args(["-o", "pgid=", "-p", &pid.to_string()])
                .output()
                .expect("ps");
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("ps should report a numeric pgid")
        };

        let observed = pgid_of(child.id());

        // `setpgid` is refused across the watchdog's session boundary. Why: #2751.
        assert_eq!(
            observed,
            child.id(),
            "a fixture spawned through FixtureGroup must lead its own process group — the \
             watchdog reaps by `kill -TERM -<pid>` per registry entry, which only reaches \
             what the fixture spawned if the fixture is that group's leader (#2751)"
        );
        assert_ne!(
            observed, watchdog_pgid,
            "a fixture must NOT be in the watchdog's group: the watchdog is in its own \
             session, and a cross-session `setpgid` is EPERM — if this ever passes again, \
             the watchdog has silently rejoined the harness's session and lost its \
             immunity to a session-wide kill (#2751)"
        );

        let _ = child.kill();
        let _ = child.wait();
        // Explicit: with no `Drop`, the registry file would be left for a later run to sweep.
        group.stand_down();
    }

    /// Why: #2716.
    #[cfg(unix)]
    #[test]
    fn stand_down_exits_the_watchdog_without_signaling_the_group() {
        let mut group = FixtureGroup::arm();
        let pgid = group.pgid.expect("watchdog must have spawned");

        let mut cmd = Command::new("sleep");
        cmd.arg("30").stdout(Stdio::null()).stderr(Stdio::null());
        group.place(&mut cmd);
        let mut child = cmd.spawn().expect("spawning a placed child");

        group.stand_down();

        assert!(
            !alive(pgid),
            "the watchdog must exit when told to stand down (#2716)"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            alive(child.id()),
            "stand-down means the harness is handling its own children; the watchdog must not \
             have signaled the group on its way out (#2716)"
        );

        let _ = child.kill();
        let _ = child.wait();
    }
}
