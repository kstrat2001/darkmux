//! (#3834) A local server's Seatbelt sandbox: System V IPC, a Unix socket in its tmp, a short
//! TMPDIR, and freeing what its PostgreSQL leaves. Each real run has its inverse.

use super::*;
use crate::{socket_room_refusal, SEATBELT_SOCKET_PATH_MAX, SOCKET_ROOM};

/// Sets [`STATE_DIR_ENV`] to a temporary (long) folder for the test's life.
struct StateDir {
    _root: tempfile::TempDir,
    prev: Option<std::ffi::OsString>,
}

impl StateDir {
    fn new() -> Self {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        StateDir { _root: root, prev }
    }
}

impl Drop for StateDir {
    fn drop(&mut self) {
        unsafe {
            match self.prev.take() {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
    }
}

/// (#3834) A database server's moves in perl, on host-made objects (`HOST_SHM`, `HOST_SEM`):
/// bind and reach a socket under `TMPDIR`, `shmat` and `semctl(SETVAL)`.
const SERVER: &str = r#"use IO::Socket::UNIX; use IPC::SysV qw(SETVAL);
print "tmpdir=$ENV{TMPDIR}\n";
mkdir "$ENV{TMPDIR}/pg"; my $p = "$ENV{TMPDIR}/pg/.s.PGSQL.5432";
my $s = IO::Socket::UNIX->new(Type => SOCK_STREAM(), Local => $p, Listen => 1);
print $s ? "bound\n" : "bind refused: $!\n";
my $c = IO::Socket::UNIX->new(Type => SOCK_STREAM(), Peer => $p);
print $c ? "connected\n" : "connect refused: $!\n";
if (shmwrite($ENV{HOST_SHM}, "x", 0, 1)) { print "shm\n" } else { print "shm refused: $!\n" }
if (semctl($ENV{HOST_SEM}, 0, SETVAL, 1)) { print "sem\n" } else { print "sem refused: $!\n" }
"#;

/// This host's System V objects, each as `m<id>` (a shared memory segment)
/// or `s<id>` (a semaphore set), as `ipcs` lists them.
fn host_ipc() -> std::collections::BTreeSet<String> {
    let mut ids = std::collections::BTreeSet::new();
    for (flag, kind) in [("-m", "m"), ("-s", "s")] {
        let out = Command::new("/usr/bin/ipcs").arg(flag).output().unwrap();
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() > 1 && cols[0] == kind {
                ids.insert(format!("{kind}{}", cols[1]));
            }
        }
    }
    ids
}

/// A shared memory segment and a semaphore set made outside any sandbox,
/// removed when dropped (whatever the test did).
struct HostIpc {
    shm: String,
    sem: String,
}

impl HostIpc {
    fn new() -> Self {
        let made = Command::new("/usr/bin/perl")
            .args([
                "-e",
                "use IPC::SysV qw(IPC_PRIVATE IPC_CREAT); print shmget(IPC_PRIVATE, 56, IPC_CREAT | 0600), q( ), semget(IPC_PRIVATE, 1, IPC_CREAT | 0600)",
            ])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&made.stdout).into_owned();
        let (shm, sem) = text.split_once(' ').unwrap();
        HostIpc {
            shm: shm.to_string(),
            sem: sem.to_string(),
        }
    }

    fn handed(&self, mut policy: SandboxPolicy) -> SandboxPolicy {
        policy.env.push(("HOST_SHM".into(), self.shm.clone()));
        policy.env.push(("HOST_SEM".into(), self.sem.clone()));
        policy
    }
}

impl Drop for HostIpc {
    fn drop(&mut self) {
        let _ = Command::new("/usr/bin/perl")
            .args(["-e", "use IPC::SysV qw(IPC_RMID); shmctl($ARGV[0], IPC_RMID, 0); semctl($ARGV[1], 0, IPC_RMID, 0)", &self.shm, &self.sem])
            .status();
    }
}

fn server(name: &str, local_server: bool) -> SandboxPolicy {
    SandboxPolicy {
        name: name.into(),
        image: "unused".into(),
        network: Network::None,
        limits: Limits::default(),
        labels: Vec::new(),
        mounts: Vec::new(),
        ports: Vec::new(),
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        stdin: false,
        host_alias: None,
        user: None,
        env: Vec::new(),
        workdir: None,
        entrypoint: Some("/usr/bin/perl".into()),
        command: vec!["-e".into(), SERVER.into()],
        local_server,
    }
}

fn ran(policy: &SandboxPolicy) -> String {
    let (mut cmd, _) = SeatbeltBackend.run(policy);
    let out = cmd.output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn tmpdir_in(said: &str) -> String {
    said.lines()
        .find_map(|l| l.strip_prefix("tmpdir="))
        .unwrap_or_default()
        .to_string()
}

/// (#3834) The central claim: with the grant, socket, shm and sem work and the short TMPDIR
/// is gone after; without it each is refused.
fn a_local_server_sandbox_gets_its_socket_and_system_v_ipc_and_no_other_does() {
    let _state = StateDir::new();
    let host = HostIpc::new();
    let made = [format!("m{}", host.shm), format!("s{}", host.sem)];
    let said = ran(&host.handed(server(
        "darkmux-server-granted-with-a-long-enough-name-to-overflow-a-socket-path",
        true,
    )));
    let tmpdir = tmpdir_in(&said);
    for line in ["bound", "connected", "shm", "sem"] {
        assert!(
            said.lines().any(|l| l == line),
            "{line} was refused: {said}"
        );
    }
    assert!(
        tmpdir.len() + SOCKET_ROOM <= SEATBELT_SOCKET_PATH_MAX,
        "TMPDIR {tmpdir} leaves no room for a socket"
    );
    assert!(
        !tmpdir.is_empty() && !Path::new(&tmpdir).exists(),
        "the short TMPDIR {tmpdir} outlived its sandbox"
    );

    let said = ran(&host.handed(server("darkmux-server-not-granted", false)));
    for line in [
        "bind refused",
        "connect refused",
        "shm refused",
        "sem refused",
    ] {
        assert!(
            said.lines().any(|l| l.starts_with(line)),
            "{line} was expected: {said}"
        );
    }
    assert!(
        tmpdir_in(&said).ends_with("/darkmux-server-not-granted/tmp"),
        "{said}"
    );
    drop(host);
    let left = host_ipc();
    assert!(
        !made.iter().any(|id| left.contains(id)),
        "the test left its System V objects in the kernel"
    );
}

/// A created sandbox started later gets the same short `TMPDIR`, and a
/// removed one that never started leaves no link behind.
fn a_created_local_server_sandbox_gets_its_short_tmpdir_and_remove_clears_it() {
    let _state = StateDir::new();
    let host = HostIpc::new();
    let policy = host.handed(server("darkmux-server-created", true));
    let (mut create, handle) = SeatbeltBackend.create(&policy);
    assert!(create.status().unwrap().success());
    let said = String::from_utf8_lossy(&SeatbeltBackend.start(&handle).output().unwrap().stdout)
        .into_owned();
    assert!(
        said.lines().any(|l| l == "connected") && said.lines().any(|l| l == "sem"),
        "{said}"
    );
    assert!(!Path::new(&tmpdir_in(&said)).exists(), "{said}");

    let never = server("darkmux-server-never-started", true);
    let dir = dir_of(&never.name).unwrap();
    let link = SeatbeltBackend::short_tmp(&dir);
    let (mut create, handle) = SeatbeltBackend.create(&never);
    assert!(create.status().unwrap().success());
    assert!(
        Path::new(&link).is_symlink(),
        "create made no link at {link}"
    );
    assert!(SeatbeltBackend.remove(&handle).status().unwrap().success());
    assert!(
        !Path::new(&link).is_symlink() && !dir.exists(),
        "remove left {link} or {}",
        dir.display()
    );
}

/// (#3834) Something else at the short `TMPDIR` path refuses the sandbox.
#[test]
#[serial_test::serial]
fn a_squatted_short_tmpdir_refuses_the_sandbox() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let policy = server("darkmux-server-squatted", true);
    let link = SeatbeltBackend::short_tmp(&dir_of(&policy.name).unwrap());
    let elsewhere = tempfile::TempDir::new().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &link).unwrap();
    let (mut cmd, _) = SeatbeltBackend.run(&policy);
    let out = cmd.output().unwrap();
    let _ = std::fs::remove_file(&link);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("could not link"),
        "{out:?}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("bound"),
        "it ran: {out:?}"
    );
}

/// (#3834) Only a local server's profile has the grant, last, naming only its own tmp.
#[test]
fn only_a_local_server_profile_grants_system_v_ipc_and_unix_sockets_in_its_tmp() {
    let dir = Path::new("/nonexistent-state/darkmux-server-profile");
    for network in [Network::None, Network::Default] {
        let mut p = server("darkmux-server-profile", true);
        p.network = network;
        let granted = SeatbeltBackend::profile_with(&p, dir, || Some(Vec::new()));
        let tmp = subpath(&canonical(&dir.join("tmp")));
        let shared = canonical(Path::new("/tmp")).to_string_lossy().into_owned();
        let link = format!(
            "{shared}/{}",
            SeatbeltBackend::short_tmp(dir).trim_start_matches("/tmp/")
        );
        let grant = format!(
            "(allow ipc-sysv-shm)\n(allow ipc-sysv-sem)\n(allow file-read-metadata (literal \"/tmp\") (literal \"{shared}\") (literal \"{link}\"))\n\
             (allow file-write-data (literal {}))\n\
             (allow network-bind (local unix-socket {tmp}))\n(allow network-outbound (remote unix-socket {tmp}))\n",
            quote(&canonical(&dir.join(OWN)).to_string_lossy())
        );
        // Why: #3865 (PostgreSQL runs with mmap dynamic shared memory instead).
        assert!(
            !granted.contains("\"/PostgreSQL.\""),
            "a local server got PostgreSQL's POSIX names"
        );
        assert!(granted.ends_with(&grant), "{granted}");
        p.local_server = false;
        let plain = SeatbeltBackend::profile_with(&p, dir, || Some(Vec::new()));
        assert!(
            !plain.contains("ipc-sysv") && !plain.contains("local unix-socket") && !plain.contains("file-write-data"),
            "{plain}"
        );
    }
}

/// Only a local server's sandbox has the short `TMPDIR` (a policy that
/// names its own keeps it); every short one leaves room for a socket.
#[test]
fn a_local_server_gets_a_short_tmpdir_unless_its_policy_names_one() {
    let dir = Path::new("/nonexistent-state/darkmux-server-env-with-a-name-long-enough-to-matter");
    let tmpdir = |p: &SandboxPolicy| {
        SeatbeltBackend::environment(p, dir)
            .into_iter()
            .find(|(k, _)| k == "TMPDIR")
            .map(|(_, v)| v)
    };
    let short = tmpdir(&server("x", true)).unwrap();
    assert_eq!(short, SeatbeltBackend::short_tmp(dir));
    assert!(
        short.starts_with("/tmp/dmx-") && short.len() + SOCKET_ROOM <= SEATBELT_SOCKET_PATH_MAX,
        "{short}"
    );
    assert_eq!(
        tmpdir(&server("x", false)).unwrap(),
        canonical(&dir.join("tmp")).to_string_lossy()
    );
    let mut named = server("x", true);
    named.env.push(("TMPDIR".into(), "/w/t".into()));
    assert_eq!(tmpdir(&named).as_deref(), Some("/w/t"));
    assert_ne!(
        SeatbeltBackend::short_tmp(dir),
        SeatbeltBackend::short_tmp(&dir.with_file_name("other")),
        "one link per sandbox"
    );
}

/// The room check: a `TMPDIR` too long to hold a socket's path is refused
/// by name, naming the limit; one that fits is not.
#[test]
fn a_tmpdir_too_long_for_a_socket_is_refused_by_name() {
    assert_eq!(
        socket_room_refusal("/tmp/dmx-0123456789ab", SEATBELT_SOCKET_PATH_MAX),
        None
    );
    let long = format!("/{}", "a".repeat(SEATBELT_SOCKET_PATH_MAX - SOCKET_ROOM));
    let why = socket_room_refusal(&long, SEATBELT_SOCKET_PATH_MAX).unwrap();
    assert!(
        why.contains(&long) && why.contains(&SEATBELT_SOCKET_PATH_MAX.to_string()),
        "{why}"
    );
    assert_eq!(
        socket_room_refusal(&long[..long.len() - 1], SEATBELT_SOCKET_PATH_MAX),
        None,
        "exactly at the limit fits"
    );
}

/// A daemon in a session of its own, as `pg_ctl start` leaves one: `<cwd> <deaf>`, its pid on stdout.
/// Asked to quit (`SIGQUIT`), it leaves `<its program>.asked`. `<deaf>` 2 stays in the foreground, ignores
/// `SIGTERM` and leaves `<its program>.ready`.
const DAEMON: &str = r#"#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <unistd.h>
static char asked[2048];
static void quit(int s) { creat(asked, 0600); _exit(0); }
int main(int c, char **v) {
  snprintf(asked, sizeof asked, "%s.asked", v[0]);
  if (chdir(v[1])) return 1;
  signal(SIGQUIT, v[2][0] == '1' ? SIG_IGN : quit);
  if (v[2][0] == '2') {
    char ready[2048]; snprintf(ready, sizeof ready, "%s.ready", v[0]);
    signal(SIGTERM, SIG_IGN); creat(ready, 0600); alarm(60);
    for (;;) pause();
  }
  pid_t p = fork();
  if (p) { printf("daemon %d\n", p); return 0; }
  setsid(); close(0); close(1); close(2); alarm(60);
  for (;;) pause();
}
"#;

/// [`DAEMON`] built as `<dir>/<name>`: what the kernel calls a process's program is its file.
fn daemon_named(dir: &Path, name: &str) -> PathBuf {
    let (source, program) = (dir.join("daemon.c"), dir.join(name));
    std::fs::write(&source, DAEMON).unwrap();
    let built = Command::new("/usr/bin/cc").arg(&source).arg("-o").arg(&program).status().unwrap();
    assert!(built.success(), "cc could not build the test's daemon");
    program
}

fn daemon_in(said: &str) -> Daemon {
    let pid = said.lines().find_map(|l| l.strip_prefix("daemon "));
    Daemon(pid.unwrap_or_else(|| panic!("no daemon started: {said}")).to_string())
}

/// A [`DAEMON`]'s pid, killed when dropped.
struct Daemon(String);

impl Daemon {
    fn outside(program: &Path, cwd: &Path) -> Self {
        let out = Command::new(program).arg(cwd).arg("0").output().unwrap();
        daemon_in(&String::from_utf8_lossy(&out.stdout))
    }

    fn alive(&self) -> bool {
        Command::new("/bin/kill").args(["-0", &self.0]).stderr(Stdio::null()).status().unwrap().success()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = Command::new("/bin/kill").args(["-KILL", &self.0]).stderr(Stdio::null()).status();
    }
}

/// (#3977) A server in a session of its own ends with its sandbox: asked, made to when it is deaf,
/// and when the sandbox deleted its data folder.
#[test]
#[serial_test::serial]
fn a_postgres_in_a_session_of_its_own_ends_with_its_sandbox() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    let _state = StateDir::new();
    let built = tempfile::TempDir::new().unwrap();
    let program = daemon_named(built.path(), "postgres");
    for (case, deaf, after) in [("asked", "0", "true"), ("deaf", "1", "true"), ("deleted", "0", "rm -rf \"$TMPDIR/pg\"")] {
        let mut p = server(&format!("darkmux-server-own-session-{case}"), true);
        p.mounts.push(crate::Mount { host: built.path().into(), at: "/unused".into(), access: crate::Access::ReadOnly });
        p.entrypoint = Some("/bin/sh".into());
        let program = canonical(&program);
        p.command = vec!["-c".into(), format!("mkdir -p \"$TMPDIR/pg/data\"; '{}' \"$TMPDIR/pg/data\" {deaf}; {after}", program.display())];
        let daemon = daemon_in(&ran(&p));
        assert!(!daemon.alive(), "{case}: PostgreSQL outlived its sandbox");
    }
}

/// Why: #3979. In a mounted workspace the sandbox's own server is told from every other one there by the kernel:
/// one of the user's, and one of another sandbox's, run the same program in the same folder and live on.
#[test]
#[serial_test::serial]
fn a_postgres_in_the_workspace_ends_with_its_own_sandbox_only() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    let _state = StateDir::new();
    let workspace = tempfile::TempDir::new().unwrap();
    let data = canonical(workspace.path()).join("pgdata");
    std::fs::create_dir(&data).unwrap();
    let program = canonical(&daemon_named(workspace.path(), "postgres"));
    let in_sandbox = |name: &str, local_server: bool, deaf: &str| {
        let mut p = server(name, local_server);
        p.mounts.push(crate::Mount { host: workspace.path().into(), at: "/workspace".into(), access: crate::Access::ReadWrite });
        p.entrypoint = Some(program.to_string_lossy().into_owned());
        p.command = vec![data.to_string_lossy().into_owned(), deaf.into()];
        daemon_in(&ran(&p))
    };
    let the_users = Daemon::outside(&program, &data);
    let anothers = in_sandbox("darkmux-server-another", false, "0");
    assert!(anothers.alive(), "a sandbox with no local server of its own ends none");
    for (case, deaf) in [("asked", "0"), ("deaf", "1")] {
        let own = in_sandbox(&format!("darkmux-server-workspace-{case}"), true, deaf);
        assert!(!own.alive(), "{case}: PostgreSQL outlived its sandbox");
        assert!(the_users.alive(), "{case}: the user's own server was ended");
        assert!(anothers.alive(), "{case}: another sandbox's server was ended");
    }
}

/// Why: #3979. Each half of [`HELD!`] is needed: a process in no sandbox may write both files, one in another
/// sandbox neither. It only asks: nothing here sends a signal to a process it judges.
#[test]
#[serial_test::serial]
fn a_process_is_the_sandboxs_only_when_the_kernel_says_both_halves() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _state = StateDir::new();
    let sleeper = |name: &str| {
        let mut p = server(name, true);
        p.entrypoint = Some("/bin/sh".into());
        p.command = vec!["-c".into(), "echo \"daemon $$\"; exec /bin/sleep 20".into()];
        let (mut create, handle) = SeatbeltBackend.create(&p);
        assert!(create.status().unwrap().success());
        let mut run = SeatbeltBackend.start(&handle).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let mut said = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(run.stdout.take().unwrap()), &mut said).unwrap();
        (handle, run, said.trim().trim_start_matches("daemon ").to_string())
    };
    let (own, mut own_run, own_pid) = sleeper("darkmux-server-held-own");
    let (other, mut other_run, other_pid) = sleeper("darkmux-server-held-other");
    let asks = format!("my ($d, @p) = @ARGV; {} print join(q( ), may($_, qq($d/own)), may($_, qq($d/profile.sb)), held($_) ? 1 : 0), qq(\n) for @p;", HELD!());
    let dir = dir_of(&own.id).unwrap();
    let out = Command::new("/usr/bin/perl").args(["-e", &asks]).arg(&dir).args([&own_pid, &std::process::id().to_string(), &other_pid]).output().unwrap();
    for (handle, run) in [(&own, &mut own_run), (&other, &mut other_run)] {
        assert!(SeatbeltBackend.kill(handle).status().unwrap().success());
        let _ = run.wait();
    }
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0 1 1\n0 0 0\n1 1 0\n", "own, in no sandbox, in another: {out:?}");
    // With its directory gone the kernel has no answer, and no answer is never "ours".
    let gone = Command::new("/usr/bin/perl").args(["-e", &asks]).arg(&dir).arg(std::process::id().to_string()).output().unwrap();
    assert!(String::from_utf8_lossy(&gone.stdout).trim().ends_with(" 0"), "{gone:?}");
}

/// (#3977) darkmux ending a running sandbox asks a server in its own process group too, before killing the group.
#[test]
#[serial_test::serial]
fn ending_a_running_sandbox_asks_its_postgres_before_killing_it() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    type End = fn(&SandboxHandle) -> Command;
    let ends: [(&str, End); 3] = [
        ("stop", |h| SeatbeltBackend.stop(h, std::time::Duration::from_secs(1))),
        ("kill", |h| SeatbeltBackend.kill(h)),
        ("remove", |h| SeatbeltBackend.remove(h)),
    ];
    for (how, end) in ends {
        let _state = StateDir::new();
        let built = tempfile::TempDir::new().unwrap();
        let program = canonical(&daemon_named(built.path(), "postgres"));
        let mut p = server(&format!("darkmux-server-asked-by-{how}"), true);
        p.mounts.push(crate::Mount { host: built.path().into(), at: "/unused".into(), access: crate::Access::ReadWrite });
        p.entrypoint = Some("/bin/sh".into());
        p.command = vec!["-c".into(), format!("'{}' \"$TMPDIR\" 2; true", program.display())];
        let (mut create, handle) = SeatbeltBackend.create(&p);
        assert!(create.status().unwrap().success(), "{how}");
        let mut started = SeatbeltBackend.start(&handle).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !built.path().join("postgres.ready").exists() {
            assert!(std::time::Instant::now() < until, "{how}: the server never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(end(&handle).status().unwrap().success(), "{how} failed against a running sandbox");
        let _ = started.wait();
        assert!(built.path().join("postgres.asked").exists(), "{how} killed the server unasked");
        assert!(!dir_of(&p.name).unwrap().exists(), "{how} left its directory");
    }
}

/// (#3977) A program that starts its server again each time it ends does not hold the kill up: the orphan
/// reaper gives one 10 s (`DOCKER_CALL_BOUND`).
#[test]
#[serial_test::serial]
fn a_sandbox_that_restarts_its_postgres_is_killed_in_time() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    let _state = StateDir::new();
    let built = tempfile::TempDir::new().unwrap();
    let program = canonical(&daemon_named(built.path(), "postgres"));
    let mut p = server("darkmux-server-restarted", true);
    p.mounts.push(crate::Mount { host: built.path().into(), at: "/unused".into(), access: crate::Access::ReadWrite });
    p.entrypoint = Some("/bin/sh".into());
    p.command = vec!["-c".into(), format!("while :; do '{}' \"$TMPDIR\" 2; done", program.display())];
    let (mut create, handle) = SeatbeltBackend.create(&p);
    assert!(create.status().unwrap().success());
    let mut started = SeatbeltBackend.start(&handle).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    while !built.path().join("postgres.ready").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let asked = std::time::Instant::now();
    assert!(SeatbeltBackend.kill(&handle).status().unwrap().success());
    let took = asked.elapsed();
    let _ = started.wait();
    assert!(took < std::time::Duration::from_secs(8), "the kill took {took:?}");
    assert!(!dir_of(&p.name).unwrap().exists());
}

/// (#3977) The memory watch stops the program, never the launcher's own cleanup after it.
fn a_local_server_over_its_memory_limit_is_cleaned_up() {
    for round in 0..3 {
        let _state = StateDir::new();
        let mut p = server(&format!("darkmux-server-over-memory-{round}"), true);
        p.limits.memory = Some("60m".into());
        let hog = "else { my $x = q(x) x 300_000_000; sleep 30 }";
        p.command = vec!["-e".into(), FAKE_POSTGRES.replace("else { sleep 30 }", hog), "serve".into()];
        let (mut cmd, _) = SeatbeltBackend.run(&p);
        let out = cmd.output().unwrap();
        let fixture = fixture_in(&String::from_utf8_lossy(&out.stdout)).unwrap_or_else(|| panic!("{out:?}"));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(137), "{stderr}");
        assert!(stderr.lines().last().is_some_and(|l| l.contains("over the 60 MiB")), "not the last line: {stderr}");
        assert!(!dir_of(&p.name).unwrap().exists(), "its directory was left");
        assert!(freed(&[fixture]), "its System V objects were left");
    }
}

/// (#3977) Only a `postgres` working in the sandbox's own `tmp` is ended: never another program there,
/// nor a `postgres` elsewhere, whatever pid the sandbox wrote in a `postmaster.pid`.
#[test]
#[serial_test::serial]
fn a_sandbox_ends_no_process_but_its_own_postgres() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    let root = tempfile::TempDir::new().unwrap();
    let postgres = daemon_named(root.path(), "postgres");
    let other = daemon_named(root.path(), "postgres_exporter");
    let d = canonical(root.path()).join("box");
    let data = d.join("tmp/pg/data");
    let beside = d.join("tmp-of-another");
    for dir in [&data, &beside] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(d.join("ipc-before"), "").unwrap();
    let own = Daemon::outside(&postgres, &data);
    let elsewhere = Daemon::outside(&postgres, root.path());
    let beside = Daemon::outside(&postgres, &beside);
    let person = Daemon::outside(&other, &data);
    std::fs::write(data.join("postmaster.pid"), format!("{}\n", elsewhere.0)).unwrap();
    let rm = Command::new("/bin/sh")
        .args(["-c", &format!("d=$1\n{RM_DIR}"), "sh", &d.to_string_lossy()])
        .env("PATH", DEFAULT_PATH)
        .status()
        .unwrap();
    assert!(rm.success() && !d.exists());
    assert!(!own.alive(), "the sandbox's own postgres was left running");
    assert!(root.path().join("postgres.asked").exists(), "it was killed unasked: only a clean shutdown frees all it made");
    assert!(elsewhere.alive(), "a postgres named by a forged postmaster.pid was killed");
    assert!(beside.alive(), "a postgres beside the sandbox's tmp was killed");
    assert!(person.alive(), "another program in the sandbox's tmp was killed");
}

/// (#3834) A real PostgreSQL 16 (Homebrew) runs and is SIGKILLed in a local server's sandbox;
/// its objects are freed. Opt-in: `--run-ignored only`.
#[test]
#[ignore = "needs Homebrew postgresql@16 at /opt/homebrew/opt/postgresql@16"]
#[serial_test::serial]
fn a_real_postgres_runs_in_a_local_server_sandbox() {
    let bin = "/opt/homebrew/opt/postgresql@16/bin";
    assert!(
        Path::new(bin).join("postgres").exists(),
        "no {bin}/postgres"
    );
    let _one = SystemVLock::take();
    let _state = StateDir::new();
    let script = format!(
        "export PATH={bin}:/usr/bin:/bin LC_ALL=C; R=\"$TMPDIR/pg\"; mkdir -p \"$R/s\" && \
         initdb -D \"$R/data\" -U postgres --auth=trust --encoding=UTF8 --locale=C {DSM} >/dev/null && \
         pg_ctl -D \"$R/data\" -l \"$R/log\" -w -o \"-c listen_addresses='' -c unix_socket_directories='$R/s' -c fsync=off\" start >/dev/null && \
         psql -X -h \"$R/s\" -U postgres -d postgres -Atc 'select 40 + 2' -c 'show dynamic_shared_memory_type'; cat \"$R/log\" 2>/dev/null | tail -3; \
         pm=$(head -1 \"$R/data/postmaster.pid\"); echo server-pids $pm $(pgrep -P $pm); \
         echo fixture $(/usr/bin/stat -f %i \"$R/data\") $pm; kill -9 $pm; true"
    );
    let mut p = server(
        "darkmux-server-real-postgres-with-a-long-name-like-a-dispatch-has",
        true,
    );
    p.entrypoint = Some("/bin/sh".into());
    p.command = vec!["-c".into(), script];
    let before = shm_ids();
    let said = ran(&p);
    assert!(said.lines().any(|l| l == "42"), "{said}");
    assert!(
        fixture_in(&said).is_some_and(|f| freed(&[f])),
        "a SIGKILLed PostgreSQL's System V objects outlived its sandbox: {said}"
    );
    let pids: Vec<String> = said
        .lines()
        .find_map(|l| l.strip_prefix("server-pids "))
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let listed = Command::new("/usr/bin/ipcs")
        .args(["-m", "-p"])
        .output()
        .unwrap();
    let alive = |pid: &str| {
        Command::new("/bin/kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let leaked = leaked_segments(
        &String::from_utf8_lossy(&listed.stdout),
        &before,
        &pids,
        &alive,
    );
    for id in &leaked {
        let _ = Command::new("/usr/bin/perl")
            .args([
                "-e",
                "use IPC::SysV qw(IPC_RMID); shmctl($ARGV[0], IPC_RMID, 0)",
                id,
            ])
            .status();
    }
    assert!(
        leaked.is_empty(),
        "a SIGKILLed PostgreSQL left segments beyond its postmaster.pid's: {leaked:?}"
    );
    assert!(said.lines().any(|l| l == "mmap"), "{said}");
}

/// Why: #3979. A real one (Homebrew) left running with its data folder in the workspace: a throwaway cluster on no port.
#[test]
#[ignore = "needs Homebrew postgresql@16 at /opt/homebrew/opt/postgresql@16"]
#[serial_test::serial]
fn a_real_postgres_in_the_workspace_ends_with_its_sandbox_and_frees_what_it_made() {
    let bin = "/opt/homebrew/opt/postgresql@16/bin";
    assert!(Path::new(bin).join("postgres").exists(), "no {bin}/postgres");
    let _one = SystemVLock::take();
    let _state = StateDir::new();
    let workspace = tempfile::TempDir::new().unwrap();
    let data = canonical(workspace.path()).join("pgdata");
    let script = format!(
        "export PATH={bin}:/usr/bin:/bin LC_ALL=C D='{}'; initdb -D \"$D\" -U postgres --auth=trust --locale=C -c shared_memory_type=mmap {DSM} >/dev/null && \
         pg_ctl -D \"$D\" -l \"$TMPDIR/log\" -w -o \"-c listen_addresses='' -c unix_socket_directories='$TMPDIR'\" start >/dev/null && \
         psql -X -h \"$TMPDIR\" -U postgres -d postgres -Atc 'select 40 + 2'; pm=$(head -1 \"$D/postmaster.pid\"); \
         echo daemon $pm; echo fixture $(/usr/bin/stat -f %i \"$D\") $pm",
        data.display()
    );
    let mut p = server("darkmux-server-real-postgres-in-the-workspace", true);
    p.mounts.push(crate::Mount { host: workspace.path().into(), at: "/workspace".into(), access: crate::Access::ReadWrite });
    p.entrypoint = Some("/bin/sh".into());
    p.command = vec!["-c".into(), script];
    let said = ran(&p);
    let (postmaster, fixture) = (daemon_in(&said), fixture_in(&said));
    assert!(said.lines().any(|l| l == "42"), "{said}");
    assert!(!postmaster.alive(), "PostgreSQL outlived its sandbox: {said}");
    assert!(fixture.is_some_and(|f| freed(&[f])), "its System V objects were left: {said}");
}

/// (#3865) PostgreSQL's dynamic shared memory in files under its data folder, not System V.
const DSM: &str = "-c dynamic_shared_memory_type=mmap";

/// (#3865) This host's shared memory segment ids, as `ipcs -m` lists them.
fn shm_ids() -> std::collections::BTreeSet<String> {
    let out = Command::new("/usr/bin/ipcs").arg("-m").output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            (c.len() > 1 && c[0] == "m").then(|| c[1].to_string())
        })
        .collect()
}

/// (#3865) The segments in an `ipcs -m -p` table a test's server leaked: new since `before`, not
/// the host PostgreSQL's keys, and made by a server pid or a process now gone (never by lpid).
fn leaked_segments(
    table: &str,
    before: &std::collections::BTreeSet<String>,
    server: &[String],
    alive: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let host = |key: &str| key == "0x0044c93f" || key.starts_with("0x0044c94");
    table
        .lines()
        .filter_map(|l| {
            let c: Vec<&str> = l.split_whitespace().collect();
            let ours = c.len() >= 8 && c[0] == "m" && !before.contains(c[1]) && !host(c[2]);
            (ours && (server.iter().any(|p| p == c[6]) || !alive(c[6]))).then(|| c[1].to_string())
        })
        .collect()
}

/// (#3865) A host segment whose lpid is a server pid is never taken for a leak, nor is one from
/// before the run; a new one made by a server pid or a gone process is.
#[test]
fn only_a_test_servers_new_segments_are_taken_for_leaks() {
    let table = "Shared Memory:
m 131072 0x0044c93f --rw------- kain staff 89244 4242
m 200 0x00000000 --rw------- kain staff 4242 4242
m 201 0x1f000001 --rw------- kain staff 777 4242
m 202 0x1f000002 --rw------- kain staff 888 888
m 203 0x1f000003 --rw------- kain staff 4242 4242
m 204 0x0044c941 --rw------- kain staff 4242 4242
";
    let before: std::collections::BTreeSet<String> = ["203".to_string()].into();
    let alive = |pid: &str| pid != "888";
    let got = leaked_segments(table, &before, &["4242".to_string()], &alive);
    assert_eq!(got, ["200", "202"]);
}

/// (#3834) A policy `TMPDIR` too long for a socket is refused; only Landlock refuses outright.
#[test]
fn a_local_server_with_a_tmpdir_too_long_for_its_socket_is_refused() {
    let _state = StateDir::new();
    let mut p = server("darkmux-server-long-tmpdir", true);
    let long = format!("/{}", "t".repeat(80));
    p.env.push(("TMPDIR".into(), long.clone()));
    let (mut cmd, _) = SeatbeltBackend.run(&p);
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{out:?}");
    assert!(
        stderr.contains(&long) && stderr.contains("no room for a Unix socket"),
        "{stderr}"
    );
    assert!(!dir_of(&p.name).unwrap().exists(), "nothing is written");
    assert_eq!(crate::local_server_refusal(BackendKind::Seatbelt), None);
    assert_eq!(crate::local_server_refusal(BackendKind::Docker), None);
    assert!(crate::local_server_refusal(BackendKind::Landlock).is_some());
}

/// A PostgreSQL's footprint by the data folder's inode key and its
/// postmaster's pid, as the free step attributes objects.
type Fixture = (u64, u32);

static FIXTURES: std::sync::Mutex<Vec<Fixture>> = std::sync::Mutex::new(Vec::new());

/// (#3834) Perl listing (and with `free`, freeing) a fixture's objects: its segment and sets
/// within 1000 keys last used by its pid.
const ATTRIBUTE: &str = r#"use IPC::SysV qw(IPC_RMID GETVAL GETPID); use IPC::SharedMem; my ($base, $pid, $free) = @ARGV; my %k;
for (`/usr/bin/ipcs -m -s`) { my @c = split; $k{$c[0]}{hex($c[2])} = $c[1] if @c > 2 && $c[0] =~ /^[ms]$/ && $c[2] =~ /^0x/ }
if (defined(my $m = $k{m}{$base})) { my $st = (bless { _id => $m }, "IPC::SharedMem")->stat; if ($st && $st->cpid == $pid) { print "m$m\n"; shmctl($m, IPC_RMID, 0) if $free } }
for my $n ($base + 1 .. $base + 1000) { my $e = $k{s}{$n} // next; my $last = 0; $last++ while defined semctl($e, $last + 1, GETVAL, 0);
  next unless (semctl($e, $last, GETPID, 0) // -1) == $pid; print "s$e\n"; semctl($e, 0, IPC_RMID, 0) if $free }
"#;

/// The objects `fixture` made that are still in the kernel ([`ATTRIBUTE`]).
fn attributable(fixture: Fixture, free: bool) -> Vec<String> {
    let (base, pid) = fixture;
    let out = Command::new("/usr/bin/perl")
        .args([
            "-e",
            ATTRIBUTE,
            &base.to_string(),
            &pid.to_string(),
            if free { "free" } else { "" },
        ])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

/// (#3834) Whether nothing `fixtures` made is left within 5 s; other processes' objects ignored.
fn freed(fixtures: &[Fixture]) -> bool {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while fixtures.iter().any(|f| !attributable(*f, false).is_empty()) {
        if std::time::Instant::now() > until {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    true
}

/// The `fixture <inode> <pid>` line a fake or real server printed,
/// registered for [`LeakGuard`].
fn fixture_in(said: &str) -> Option<Fixture> {
    let line = said.lines().find_map(|l| l.strip_prefix("fixture "))?;
    let mut words = line.split_whitespace();
    let fixture = (
        words.next()?.parse::<u64>().ok()? & 0xffff_ffff,
        words.next()?.parse().ok()?,
    );
    FIXTURES.lock().unwrap().push(fixture);
    Some(fixture)
}

/// (#3834) A PostgreSQL's footprint as `sysv_shmem.c` and `sysv_sema.c` make it, then
/// `crash` (SIGKILL) or `serve`; `gap` adds a set past a free key.
const FAKE_POSTGRES: &str = r#"use IPC::SysV qw(IPC_CREAT IPC_EXCL SETVAL); $| = 1;
my ($how, $sets, $gap) = (@ARGV, 2, "")[0 .. 2];
my $data = "$ENV{TMPDIR}/pg/data"; system("/bin/mkdir", "-p", $data); my $ino = (stat $data)[1] & 0xffffffff;
my $m = shmget($ino, 56, IPC_CREAT | IPC_EXCL | 0600); defined $m or die "shm: $!";
my $key = $ino; my $set = sub { my $e = semget($_[0], 17, IPC_CREAT | IPC_EXCL | 0600); defined $e or return 0; semctl($e, 16, SETVAL, 536); semop($e, pack("s!3", 16, 1, 0)); 1 };
for (1 .. $sets) { $key++ until $set->($key + 1) && ++$key }
$set->($key + 2) if $gap eq "gap";
open(my $o, ">", "$data/postmaster.pid"); printf $o "%d\n%s\n%d\n5432\n/tmp\n\n%9lu %9lu\nready   \n", $$, $data, time, $ino, $m; close $o;
print "fixture $ino $$\n";
if ($how eq "crash") { kill 9, $$ } else { sleep 30 }
"#;

/// (#3834) A PostgreSQL-shaped footprint made by this test's own perl, removed when dropped.
struct Outside {
    pid: u32,
    shm: Option<String>,
    sets: Vec<String>,
}

impl Outside {
    fn make(shm_key: Option<u64>, keys: &[u64], magic: bool) -> Self {
        let script = r#"use IPC::SysV qw(IPC_CREAT IPC_EXCL SETVAL); my ($shm, $magic, @keys) = @ARGV; print "$$\n";
print $shm eq "-" ? "-\n" : shmget($shm, 56, IPC_CREAT | IPC_EXCL | 0600) . "\n";
for (@keys) { my $e = semget($_, 17, IPC_CREAT | IPC_EXCL | 0600); semctl($e, 16, SETVAL, $magic ? 536 : 0); semop($e, pack("s!3", 16, 1, 0)); print "$e\n" }"#;
        let mut args = vec![
            "-e".to_string(),
            script.to_string(),
            shm_key.map_or("-".into(), |k| k.to_string()),
            u8::from(magic).to_string(),
        ];
        args.extend(keys.iter().map(u64::to_string));
        let out = Command::new("/usr/bin/perl").args(&args).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut lines = text.lines();
        let pid = lines.next().unwrap().parse().unwrap();
        let shm = lines.next().filter(|l| *l != "-").map(str::to_string);
        Outside {
            pid,
            shm,
            sets: lines.map(str::to_string).collect(),
        }
    }

    fn all_left(&self) -> bool {
        let left = host_ipc();
        self.shm.iter().all(|m| left.contains(&format!("m{m}")))
            && self.sets.iter().all(|e| left.contains(&format!("s{e}")))
    }
}

/// [`Outside`] whose maker keeps running (a live server), killed and its
/// objects removed when dropped.
struct LiveOutside {
    made: Outside,
    maker: std::process::Child,
}

impl LiveOutside {
    fn make(shm_key: u64, keys: &[u64]) -> Self {
        let script = r#"use IPC::SysV qw(IPC_CREAT IPC_EXCL SETVAL); $| = 1; my ($shm, @keys) = @ARGV; print "$$\n", shmget($shm, 56, IPC_CREAT | IPC_EXCL | 0600), "\n";
for (@keys) { my $e = semget($_, 17, IPC_CREAT | IPC_EXCL | 0600); semctl($e, 16, SETVAL, 536); semop($e, pack("s!3", 16, 1, 0)); print "$e\n" } print "ready\n"; sleep 60"#;
        let mut args = vec!["-e".to_string(), script.to_string(), shm_key.to_string()];
        args.extend(keys.iter().map(u64::to_string));
        let mut maker = Command::new("/usr/bin/perl")
            .args(&args)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines: Vec<String> =
            std::io::BufRead::lines(std::io::BufReader::new(maker.stdout.take().unwrap()))
                .map(|l| l.unwrap())
                .take_while(|l| l != "ready")
                .collect();
        let made = Outside {
            pid: lines[0].parse().unwrap(),
            shm: Some(lines[1].clone()),
            sets: lines[2..].to_vec(),
        };
        LiveOutside { made, maker }
    }
}

impl Drop for LiveOutside {
    fn drop(&mut self) {
        let _ = self.maker.kill();
        let _ = self.maker.wait();
    }
}

impl Drop for Outside {
    fn drop(&mut self) {
        let free = "use IPC::SysV qw(IPC_RMID); my ($m, @s) = @ARGV; shmctl($m, IPC_RMID, 0) if $m ne q(-); semctl($_, 0, IPC_RMID, 0) for @s";
        let mut args = vec![
            "-e".to_string(),
            free.to_string(),
            self.shm.clone().unwrap_or_else(|| "-".into()),
        ];
        args.extend(self.sets.iter().cloned());
        let _ = Command::new("/usr/bin/perl").args(&args).status();
    }
}

/// The inode key of a folder, as PostgreSQL keys its objects.
fn inode_key(dir: &Path) -> u64 {
    std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(dir).unwrap()) & 0xffff_ffff
}

/// (#3834) A SIGKILLed PostgreSQL's objects are freed, 70 sets as well as 2.
fn a_killed_postgres_is_freed_by_what_its_pid_file_declares() {
    for sets in ["2", "70"] {
        let _state = StateDir::new();
        let mut p = server("darkmux-server-crashed", true);
        p.command = vec![
            "-e".into(),
            FAKE_POSTGRES.into(),
            "crash".into(),
            sets.into(),
        ];
        let said = ran(&p);
        let fixture = fixture_in(&said).unwrap_or_else(|| panic!("{said}"));
        assert!(
            freed(&[fixture]),
            "{sets} sets: a killed PostgreSQL's objects outlived its sandbox: {said}"
        );
    }
}

/// (#3834) The key walk ends at the first free key.
fn the_walk_ends_at_the_first_free_key() {
    let _state = StateDir::new();
    let mut p = server("darkmux-server-gap", true);
    p.command = vec![
        "-e".into(),
        FAKE_POSTGRES.into(),
        "crash".into(),
        "2".into(),
        "gap".into(),
    ];
    let said = ran(&p);
    let fixture = fixture_in(&said).unwrap_or_else(|| panic!("{said}"));
    let listed = Command::new("/usr/bin/ipcs").arg("-s").output().unwrap();
    let past_key = format!("0x{:08x}", fixture.0 + 4);
    let past = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .find(|l| l.split_whitespace().nth(2) == Some(past_key.as_str()))
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|id| format!("s{id}"));
    assert!(
        past.is_some(),
        "the set past the free key was freed: {said}"
    );
    assert_eq!(
        attributable(fixture, false),
        past.into_iter().collect::<Vec<_>>(),
        "the sets before the free key were not all freed, or more was left: {said}"
    );
    attributable(fixture, true);
}

/// (#3834) Stop, kill and remove each free the server's objects, the link and the folder.
fn ending_a_running_local_server_frees_its_objects_and_its_link() {
    type End = fn(&SandboxHandle) -> Command;
    let ends: [(&str, End); 3] = [
        ("stop", |h| {
            SeatbeltBackend.stop(h, std::time::Duration::from_secs(1))
        }),
        ("kill", |h| SeatbeltBackend.kill(h)),
        ("remove", |h| SeatbeltBackend.remove(h)),
    ];
    for (how, end) in ends {
        let _state = StateDir::new();
        let (handle, dir, fixture, mut started) =
            serving(&format!("darkmux-server-ended-by-{how}"), &[]);
        let link = SeatbeltBackend::short_tmp(&dir);
        assert!(end(&handle).status().unwrap().success(), "{how}");
        let _ = started.wait();
        assert!(
            freed(&[fixture]),
            "{how}: the server's System V objects outlived its sandbox"
        );
        assert!(
            !Path::new(&link).is_symlink() && !dir.exists(),
            "{how} left {link} or {}",
            dir.display()
        );
    }
}

/// (#3834) A started local server sandbox running [`FAKE_POSTGRES`], once its pid file is written.
fn serving(name: &str, extra: &[&str]) -> (SandboxHandle, PathBuf, Fixture, std::process::Child) {
    let (handle, dir) = created(name, extra);
    let started = SeatbeltBackend
        .start(&handle)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (handle, dir.clone(), running(&dir, name), started)
}

/// A created, not yet started, local server's sandbox that will run
/// [`FAKE_POSTGRES`] (ignoring TERM, `extra` first): its handle and directory.
fn created(name: &str, extra: &[&str]) -> (SandboxHandle, PathBuf) {
    let mut p = server(name, true);
    let serve = format!(
        "$SIG{{TERM}} = q(IGNORE); {} {FAKE_POSTGRES}",
        extra.join(" ")
    );
    p.command = vec!["-e".into(), serve, "serve".into()];
    let dir = dir_of(&p.name).unwrap();
    let (mut create, handle) = SeatbeltBackend.create(&p);
    assert!(create.status().unwrap().success(), "{name}");
    (handle, dir)
}

/// (#3834) The running fake's fixture, read from its `postmaster.pid`.
fn running(dir: &Path, name: &str) -> Fixture {
    let data = canonical(&dir.join("tmp/pg/data"));
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let pid = std::fs::read_to_string(data.join("postmaster.pid"))
            .ok()
            .and_then(|t| t.lines().next()?.parse::<u32>().ok());
        if let Some(pid) = pid {
            let fixture = (inode_key(&data), pid);
            FIXTURES.lock().unwrap().push(fixture);
            return fixture;
        }
        assert!(
            std::time::Instant::now() < until,
            "{name}: the server wrote no postmaster.pid"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// (#3834) The reaper's case: removing a stale directory frees its server's objects.
fn removing_a_stale_local_server_frees_its_objects() {
    let _state = StateDir::new();
    let (handle, dir, fixture, mut started) = serving("darkmux-server-stale", &[]);
    let pid = std::fs::read_to_string(dir.join("pid"))
        .unwrap()
        .trim()
        .to_string();
    assert!(Command::new("/bin/kill")
        .args(["-KILL", &format!("-{pid}")])
        .status()
        .unwrap()
        .success());
    let _ = started.wait();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        dir.exists() && !attributable(fixture, false).is_empty(),
        "the launcher's death removed nothing yet"
    );
    let link = SeatbeltBackend::short_tmp(&dir);
    assert!(SeatbeltBackend.remove(&handle).status().unwrap().success());
    assert!(
        freed(&[fixture]),
        "a stale sandbox's server's objects outlived its removal"
    );
    assert!(!Path::new(&link).is_symlink() && !dir.exists());
}

/// (#3834) The reviewers' probes: an outside server's sets in the walk, a set from before the
/// start (the walk goes through it), and a set only used inside each stay.
fn nothing_made_outside_the_sandbox_is_freed() {
    let _state = StateDir::new();
    let used = Outside::make(
        None,
        &[0x5eed_0000 + u64::from(std::process::id() % 0xffff)],
        true,
    );
    let semop = format!(
        "semop({}, pack(q(s!3), 0, 1, 0)) or die qq(semop: $!);",
        used.sets[0]
    );
    let (handle, dir) = created("darkmux-server-outside", &[&semop]);
    let data = canonical(&dir.join("tmp/pg/data"));
    std::fs::create_dir_all(&data).unwrap();
    let base = inode_key(&data);
    // Between the fake's two sets: it skips it as PostgreSQL would, and the
    // walk must go on through it to the fake's second set.
    let before_start = Outside::make(None, &[base + 2], true);
    let mut started = SeatbeltBackend
        .start(&handle)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let fixture = running(&dir, "darkmux-server-outside");
    // The fake's sets are at + 1 and + 3; another server's go just after.
    let after_start = Outside::make(None, &[base + 4, base + 5], true);
    assert!(SeatbeltBackend
        .stop(&handle, std::time::Duration::from_secs(1))
        .status()
        .unwrap()
        .success());
    let _ = started.wait();
    for (what, outside) in [
        ("made after the start, in its walk", &after_start),
        ("in its range before the start", &before_start),
        ("only used", &used),
    ] {
        assert!(
            outside.all_left(),
            "the sandbox freed a set it did not make ({what})"
        );
    }
    assert!(
        freed(&[fixture]),
        "the sandbox's own objects were not freed"
    );
    assert_ne!(after_start.pid, fixture.1);
}

/// (#3834) A forged `postmaster.pid` frees nothing that existed when the sandbox started.
fn a_forged_pid_file_frees_nothing_that_existed_when_the_sandbox_started() {
    let _state = StateDir::new();
    let mut p = server("darkmux-server-forged", true);
    let forge = r#"my $d = "$ENV{TMPDIR}/pg/data"; open(my $o, ">", "$d/postmaster.pid") or die "pid file: $!"; printf $o "%d\n%s\n0\n5432\n/tmp\n\n%9lu %9lu\nready\n", $ENV{FPID}, $d, $ENV{FKEY}, $ENV{FSHM}; close $o"#;
    p.command = vec!["-e".into(), forge.into()];
    let dir = dir_of(&p.name).unwrap();
    let data = canonical(&dir.join("tmp/pg/data"));
    // Its folder is made when the sandbox is created, before the start.
    let (mut create, handle) = SeatbeltBackend.create(&p);
    assert!(create.status().unwrap().success());
    std::fs::create_dir_all(&data).unwrap();
    let base = inode_key(&data);
    let second =
        |t: std::time::SystemTime| t.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    while std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_millis()
        > 100
    {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let made_at = second(std::time::SystemTime::now());
    let outside = Outside::make(Some(base), &[base + 1, base + 2], true);
    // The forgery's names go in through the start script's environment.
    let start = std::fs::read_to_string(dir.join("start.sh")).unwrap();
    let start = start.replacen("exec /usr/bin/env -i ", &format!("exec /usr/bin/env -i 'DARKMUX_SANDBOX_ENV_90=FPID={}' 'DARKMUX_SANDBOX_ENV_91=FKEY={base}' 'DARKMUX_SANDBOX_ENV_92=FSHM={}' ", outside.pid, outside.shm.clone().unwrap()), 1);
    std::fs::write(dir.join("start.sh"), start).unwrap();
    let out = SeatbeltBackend.start(&handle).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        second(std::time::SystemTime::now()),
        made_at,
        "not the same second: the case proves nothing; run it again"
    );
    assert!(
        outside.all_left(),
        "a forged pid file freed objects that existed when the sandbox started"
    );
}

/// (#3834) The free step on hand-made directories, one case per rule.
fn the_free_step_goes_by_pid_start_time_and_snapshot() {
    let root = tempfile::TempDir::new().unwrap();
    for (case, started_at) in [
        ("freed", -3600i64),
        ("later start", 3600),
        ("in the snapshot", -3600),
        ("another key's segment", -3600),
        ("another pid", -3600),
        ("no magic", -3600),
        ("a live process the file predates", -3600),
        ("a live process the file names", -3600),
    ] {
        let d = canonical(root.path()).join(case.replace([' ', '\''], "-"));
        let data = d.join("tmp/pg/data");
        std::fs::create_dir_all(&data).unwrap();
        let base = inode_key(&data);
        let shm_key = if case == "another key's segment" {
            base + 100
        } else {
            base
        };
        // A live maker: the file was written before it started (its pid
        // reused by another server since), or after (the file's own).
        let live = case.starts_with("a live process");
        let predates = case == "a live process the file predates";
        if predates {
            std::fs::write(data.join("postmaster.pid"), "").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
        let alive = live.then(|| LiveOutside::make(shm_key, &[base + 1, base + 2]));
        let made_here = (!live)
            .then(|| Outside::make(Some(shm_key), &[base + 1, base + 2], case != "no magic"));
        let made = alive
            .as_ref()
            .map(|a| &a.made)
            .or(made_here.as_ref())
            .unwrap();
        let pid = if case == "another pid" {
            made.pid + 1
        } else {
            made.pid
        };
        let shm = made.shm.clone().unwrap();
        let text = format!(
            "{pid}\n{}\n0\n5432\n/tmp\n\n{base:9} {shm:>9}\nready\n",
            data.display()
        );
        let file = data.join("postmaster.pid");
        let old = std::fs::metadata(&file).and_then(|m| m.modified()).ok();
        std::fs::write(&file, text).unwrap();
        if predates {
            // Its contents change, its time does not: written before the maker started.
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_modified(old.unwrap())
                .unwrap();
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let utc = Command::new("/bin/date")
            .args([
                "-u",
                "-r",
                &(now + started_at).to_string(),
                "+%a %b %e %H:%M:%S %Y",
            ])
            .output()
            .unwrap();
        std::fs::write(
            d.join("started"),
            format!("utc:{}", String::from_utf8_lossy(&utc.stdout)),
        )
        .unwrap();
        let listed = if case == "in the snapshot" {
            Command::new("/usr/bin/ipcs")
                .args(["-m", "-s"])
                .output()
                .unwrap()
                .stdout
        } else {
            Vec::new()
        };
        std::fs::write(d.join("ipc-before"), listed).unwrap();
        let rm = Command::new("/bin/sh")
            .args(["-c", &format!("d=$1\n{RM_DIR}"), "sh", &d.to_string_lossy()])
            .env("PATH", DEFAULT_PATH)
            .status()
            .unwrap();
        assert!(rm.success() && !d.exists(), "{case}");
        let left = host_ipc();
        let shm_left = left.contains(&format!("m{shm}"));
        let sets_left = made
            .sets
            .iter()
            .filter(|e| left.contains(&format!("s{e}")))
            .count();
        match case {
            "freed" => assert!(!shm_left && sets_left == 0, "{case}: {left:?}"),
            "another key's segment" => assert!(
                shm_left && sets_left == 0,
                "{case}: a segment named by an id now another key's was freed"
            ),
            "no magic" => assert!(
                !shm_left && sets_left == 2,
                "{case}: a set without PostgreSQL's magic value was freed"
            ),
            "a live process the file names" => assert!(
                !shm_left && sets_left == 0,
                "{case}: a live postmaster's own objects were kept: {left:?}"
            ),
            _ => assert!(shm_left && sets_left == 2, "{case}: {left:?}"),
        }
    }
}

/// (#3834) No launcher or link-step exit leaves the link; the link must be the user's own.
#[test]
fn no_launcher_exit_leaves_the_short_tmpdir_link() {
    let launch = launcher();
    let step = SeatbeltBackend::link_step(&server("x", true), Path::new("/nx/s/x"));
    for (name, script) in [("launcher", launch.as_str()), ("link step", step.as_str())] {
        for (i, line) in script.lines().enumerate() {
            assert!(
                !line.trim_end().ends_with("|| exit 125"),
                "{name} line {i} exits without removing the link: {line}"
            );
        }
    }
    assert!(
        step.contains(r#"[ "$(/usr/bin/stat -f %u "$l")" = "$(/usr/bin/id -u)" ]"#),
        "{step}"
    );
}

/// (#3834) Every System V case, one after another in one test (nextest runs tests in parallel
/// processes); each checks only its own objects.
#[test]
#[serial_test::serial]
fn the_system_v_cases_one_at_a_time() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _one = SystemVLock::take();
    let _guard = LeakGuard;
    a_local_server_sandbox_gets_its_socket_and_system_v_ipc_and_no_other_does();
    a_created_local_server_sandbox_gets_its_short_tmpdir_and_remove_clears_it();
    a_killed_postgres_is_freed_by_what_its_pid_file_declares();
    the_walk_ends_at_the_first_free_key();
    ending_a_running_local_server_frees_its_objects_and_its_link();
    removing_a_stale_local_server_frees_its_objects();
    nothing_made_outside_the_sandbox_is_freed();
    a_forged_pid_file_frees_nothing_that_existed_when_the_sandbox_started();
    the_free_step_goes_by_pid_start_time_and_snapshot();
    a_local_server_over_its_memory_limit_is_cleaned_up();
}

/// (#3834) Frees what the cases' own fixtures left, never another process's.
struct LeakGuard;

impl Drop for LeakGuard {
    fn drop(&mut self) {
        for fixture in FIXTURES.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            attributable(fixture, true);
        }
    }
}

/// (#3834) One System V test at a time across processes: a `mkdir` lock, stale after 5 minutes.
pub(super) struct SystemVLock(std::path::PathBuf);

impl SystemVLock {
    pub(super) fn take() -> Self {
        let dir = std::env::temp_dir().join("darkmux-sandbox-system-v-tests.lock");
        loop {
            if std::fs::create_dir(&dir).is_ok() {
                return SystemVLock(dir);
            }
            let stale = std::fs::metadata(&dir)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if stale.is_some_and(|age| age > std::time::Duration::from_secs(300)) {
                let _ = std::fs::remove_dir(&dir);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
}

impl Drop for SystemVLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}
