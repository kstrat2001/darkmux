//! (#3834) A Seatbelt sandbox that runs a server of its own (PostgreSQL,
//! [`SandboxPolicy::local_server`]): System V shared memory and semaphores,
//! a Unix socket in its own tmp, and a `TMPDIR` short enough to hold the
//! socket's path. Each real run has its inverse (the same program without
//! the grant is refused), so a profile that allowed everything, or nothing,
//! fails. Skipped where `sandbox-exec` is missing.

use super::*;
use crate::{socket_room_refusal, SEATBELT_SOCKET_PATH_MAX, SOCKET_ROOM};

/// Sets [`STATE_DIR_ENV`] for the test's life, then puts it back. The state
/// folder is a temporary one, under this process's own (long) `TMPDIR`, so
/// the sandbox's own `tmp` is too long for a socket.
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

/// What a database server and its client do, in the system's perl: print
/// `TMPDIR`, bind a Unix socket at `$TMPDIR/pg/.s.PGSQL.5432` (PostgreSQL's
/// name) and connect to it, then write to a System V shared memory segment
/// and set a System V semaphore (what PostgreSQL's `shmat` and
/// `semctl(SETVAL)` do at start), each line saying whether it was allowed.
/// The segment and the set are made outside the sandbox ([`HostIpc`]) and
/// handed in (`HOST_SHM`, `HOST_SEM`): measured, Seatbelt lets `shmget` and
/// `semget` through without the grant but not `IPC_RMID`, so objects a
/// refused sandbox made would stay in the kernel.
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

    /// `policy` with the objects handed in.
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

/// The sandbox's `TMPDIR` in what [`SERVER`] printed.
fn tmpdir_in(said: &str) -> String {
    said.lines()
        .find_map(|l| l.strip_prefix("tmpdir="))
        .unwrap_or_default()
        .to_string()
}

/// The central claim: a sandbox granted a local server binds and reaches
/// a Unix socket in its own tmp and takes System V shared memory and
/// semaphores, under no network, with a `TMPDIR` short enough for the
/// socket's path, which is gone when the sandbox ends. Without the grant
/// each is refused, and `TMPDIR` is the sandbox's own long `tmp`.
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

/// A path already at the short `TMPDIR` that is not this sandbox's link (a
/// directory or a link to somewhere else, which another user of `/tmp`
/// could have made) refuses the sandbox: its server's socket is never put
/// where someone else chose.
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

/// A policy's profile has the grant only when it asks for it, after the
/// network rules (a later rule wins, and the default network denies every
/// bind and every Unix socket but the resolver's), and the socket rules
/// name only the sandbox's own tmp.
#[test]
fn only_a_local_server_profile_grants_system_v_ipc_and_unix_sockets_in_its_tmp() {
    let dir = Path::new("/nonexistent-state/darkmux-server-profile");
    for network in [Network::None, Network::Default] {
        let mut p = server("darkmux-server-profile", true);
        p.network = network;
        let granted = SeatbeltBackend::profile_with(&p, dir, || Some(Vec::new()));
        let tmp = subpath(&canonical(&dir.join("tmp")));
        let link = format!(
            "/private/tmp/{}",
            SeatbeltBackend::short_tmp(dir).trim_start_matches("/tmp/")
        );
        let grant = format!(
            "(allow ipc-sysv-shm)\n(allow ipc-sysv-sem)\n(allow file-read-metadata (literal \"/tmp\") (literal \"/private/tmp\") (literal \"{link}\"))\n\
             (allow network-bind (local unix-socket {tmp}))\n(allow network-outbound (remote unix-socket {tmp}))\n"
        );
        assert!(granted.ends_with(&grant), "{granted}");
        p.local_server = false;
        let plain = SeatbeltBackend::profile_with(&p, dir, || Some(Vec::new()));
        assert!(
            !plain.contains("ipc-sysv") && !plain.contains("local unix-socket"),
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

/// A real PostgreSQL (the host's Homebrew `postgresql@16`, the only one on a
/// dev Mac without a download) runs in a local server's sandbox with no
/// network: initdb, a server on a Unix socket under `TMPDIR`, and psql
/// reaching it. The C locale is set: with none at all, postgres stops at
/// start on a Mac ("postmaster became multithreaded during startup"). Then
/// its postmaster (which `pg_ctl` starts in a session of its own) is killed
/// with SIGKILL, and the System V objects it made are freed with the
/// sandbox all the same.
/// Opt-in, since it needs that install:
/// `cargo nextest run -p darkmux-sandbox a_real_postgres --run-ignored only`.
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
         initdb -D \"$R/data\" -U postgres --auth=trust --encoding=UTF8 --locale=C >/dev/null && \
         pg_ctl -D \"$R/data\" -l \"$R/log\" -w -o \"-c listen_addresses='' -c unix_socket_directories='$R/s' -c fsync=off\" start >/dev/null && \
         psql -X -h \"$R/s\" -U postgres -d postgres -Atc 'select 40 + 2'; cat \"$R/log\" 2>/dev/null | tail -3; \
         echo fixture $(/usr/bin/stat -f %i \"$R/data\") $(head -1 \"$R/data/postmaster.pid\"); kill -9 $(head -1 \"$R/data/postmaster.pid\"); true"
    );
    let mut p = server(
        "darkmux-server-real-postgres-with-a-long-name-like-a-dispatch-has",
        true,
    );
    p.entrypoint = Some("/bin/sh".into());
    p.command = vec!["-c".into(), script];
    let said = ran(&p);
    assert!(said.lines().any(|l| l == "42"), "{said}");
    assert!(
        fixture_in(&said).is_some_and(|f| freed(&[f])),
        "a SIGKILLed PostgreSQL's System V objects outlived its sandbox: {said}"
    );
}

/// A local server whose policy names a `TMPDIR` too long for its socket is
/// refused before anything is written, naming the path and the limit; only
/// Landlock refuses a local server outright.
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

/// Every fixture the cases made, for [`LeakGuard`].
static FIXTURES: std::sync::Mutex<Vec<Fixture>> = std::sync::Mutex::new(Vec::new());

/// Perl that prints, one `m<id>` or `s<id>` per line, the objects a
/// fixture's server (data folder inode key `$ARGV[0]`, postmaster pid
/// `$ARGV[1]`) made: its segment at the key, created by the pid, and each
/// set within 1000 keys after it whose last semaphore the pid used last. A
/// fixed window, not the free step's walk: once a set is freed its key is
/// free and a walk would stop there and see nothing. Frees them when
/// `$ARGV[2]` is `free`. Nothing another process made is ever touched.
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

/// Whether nothing `fixtures` made is left in the kernel within 5 s (a
/// segment marked for removal stays listed while a dying process has it
/// attached). Only these fixtures' objects are looked at: another process
/// may make and free its own meanwhile.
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

/// What a PostgreSQL makes, made as `sysv_shmem.c` and `sysv_sema.c` make
/// it, in the system's perl: a data folder under `TMPDIR`; a segment keyed
/// by the folder's inode; `$ARGV[1]` (default 2) semaphore sets of 17, each
/// at the next free key after the inode, its last semaphore set to 536 and
/// then raised by a `semop` (so the magic 537 is last used by this
/// process); and a `postmaster.pid` naming its pid and the segment. With
/// `$ARGV[2]` `gap`, one more set two keys past the last, leaving a free key
/// between. Then `$ARGV[0]`: `crash` (killed with SIGKILL, freeing nothing)
/// or `serve` (it waits to be ended).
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

/// A PostgreSQL-shaped footprint made outside any sandbox, as [`FAKE_POSTGRES`]
/// makes one but by this test's own perl: a segment at `base` (when asked)
/// and sets at each key in `keys`, the last semaphore of each raised by a
/// `semop` of that perl (to the magic value 537, or without `magic` to 1),
/// all removed when dropped.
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

    /// Whether every object it made is still in the kernel.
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

/// (#3834 review) A PostgreSQL killed with SIGKILL leaves its System V
/// objects in the kernel, where nothing would ever free them (PostgreSQL
/// reclaims them only from the same data folder, gone with the sandbox, and
/// the machine has 32 segments): a local server's sandbox frees what its
/// own PostgreSQL's `postmaster.pid` declares, every set however many there
/// are (70 here: `max_connections` 1200 makes 77).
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

/// (#3834 review) The walk after the inode ends at the first free key, as
/// PostgreSQL never leaves one behind its sets: a set past a free key is not
/// its, even with its pid's magic value.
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

/// (#3834 review) A running local server's sandbox ended by stop (its server
/// ignoring TERM, so stop kills it), by kill or by remove frees its
/// PostgreSQL's objects and removes its short `TMPDIR` link and its
/// directory.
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

/// A created and started local server's sandbox running [`FAKE_POSTGRES`]
/// (ignoring TERM, with `extra` before it in its program), once its
/// `postmaster.pid` is written: its handle, its directory, its fixture and
/// its start command's child.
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

/// The fixture of the [`FAKE_POSTGRES`] running in the sandbox at `dir`,
/// once its `postmaster.pid` is written (read from outside), registered for
/// [`LeakGuard`].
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

/// (#3834 review) The reaper's case: a sandbox whose launcher was killed
/// outright (a crash, a reboot of darkmux) leaves its directory behind with
/// its server's objects in the kernel; removing that stale directory frees
/// them, its link and the directory.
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

/// (#3834 review, the reviewers' probes) Nothing outside the sandbox is
/// freed, though each is PostgreSQL-shaped (the magic value last):
/// - a set an outside server made after the sandbox started, at the keys
///   just after the sandbox's own sets (two data folders made back to back
///   have neighboring inodes, so another server skips past the sandbox's
///   keys into its walk);
/// - a set in its PostgreSQL's key range that existed when it started (and
///   the walk goes on through it to the sandbox's own set after it);
/// - a set made in the same second it started that its program only used.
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

/// (#3834 review) A program in the sandbox may write any `postmaster.pid`:
/// one naming an outside server's pid and objects, made in the same second
/// the sandbox started (so their times do not tell them apart), frees none
/// of them, because they were in the launcher's snapshot.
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

/// (#3834 review) The free step on a sandbox directory made by hand, its
/// `postmaster.pid` naming a pid and a segment, each case keeping or
/// freeing what that pid made at the data folder's keys.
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

/// (#3834 review) Every way the launcher and the link step give up after
/// the link is made removes it with the directory: none ends on a bare
/// `exit 125`. And the link step uses only a link the current user owns.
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

/// Every case above that makes or counts System V objects, one after
/// another in one test (nextest runs each test in its own process) and
/// under [`SystemVLock`]. Each case checks only the objects it made, and a
/// [`LeakGuard`] frees what a failing case's servers left, by the same
/// attribution.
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
}

/// Frees, when dropped, what the cases' own servers left ([`FIXTURES`],
/// by [`ATTRIBUTE`]'s rules): never another process's objects. Objects the
/// cases made themselves are freed by their own guards ([`HostIpc`],
/// [`Outside`]).
struct LeakGuard;

impl Drop for LeakGuard {
    fn drop(&mut self) {
        for fixture in FIXTURES.lock().unwrap_or_else(|p| p.into_inner()).drain(..) {
            attributable(fixture, true);
        }
    }
}

/// Held by each test that makes or counts System V objects, so no two run at
/// once in separate processes (as nextest runs tests): a directory made with
/// `mkdir`, which only one process can make; one older than 5 minutes is a
/// killed test's and is taken over.
struct SystemVLock(std::path::PathBuf);

impl SystemVLock {
    fn take() -> Self {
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
