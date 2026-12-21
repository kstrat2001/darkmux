//! (#3112 step 2, spike) The Seatbelt backend: a policy as a macOS
//! `sandbox-exec` profile around a process on the host itself. No daemon,
//! no image, no virtual machine.
//!
//! What it cannot do, against Docker:
//! - **Place a mount elsewhere.** Seatbelt allows or denies a host path
//!   where it is, so a mount is seen at its own (canonical) host path and
//!   [`SandboxBackend::place`] says so. A caller builds every in-sandbox path
//!   from `place`, never from `Mount.at`.
//! - **Hide the host's toolchain or OS.** There is no image: the process
//!   runs this host's programs, read-only, and `policy.image` is unused. It
//!   needs an `entrypoint` (a host program), since there is no image to
//!   supply one.
//! - **Switch user.** `user` is unused; the process runs as the caller's
//!   user.
//! - **Hold processes and memory the way a container does (#3112).**
//!   `limits.pids` is the kernel's `RLIMIT_NPROC`, which macOS counts per
//!   USER, not per sandbox: a fork in the sandbox fails once the user's
//!   processes number what they did at launch plus `pids`. So the sandbox
//!   may start about `pids` processes (threads are not counted). The room is
//!   SHARED with every other process of the user's: another sandbox, a
//!   parallel build or an app that starts while it runs takes from it (one
//!   that ends gives back), and a fork that finds no room fails with a bare
//!   `EAGAIN` ("Resource temporarily unavailable") that says nothing of
//!   why. The limit is set on the sandboxed program alone, so nothing
//!   else of the user's is held by it, and a fork bomb stops at `pids` more
//!   rather than at the system's per-user cap, where nothing of the user's
//!   could start. `limits.memory` is a watch, not a boundary ([`WATCH`]):
//!   macOS gives a process no memory ceiling it can set on itself
//!   (`RLIMIT_AS` and `RLIMIT_DATA` are refused below the address space
//!   every process already maps, and `RLIMIT_RSS` is not enforced), so the
//!   resident memory of the sandbox's session is summed every second and
//!   the sandbox is stopped (exit 137) once the sum is over the limit, its
//!   reason the last line of its stderr (what a dispatch error's stderr
//!   tail shows), naming the limit, what it used and `sandbox.memory`. It can be over for up to a second; a process that
//!   started a session of its own is neither counted nor stopped. Docker
//!   holds both inside the container's cgroup: tasks (threads included) and
//!   the memory the kernel charges it, page cache included.
//! - **Publish one port, or hold a bind to the loopback (#3559).** The
//!   default network may bind any port on ANY local address: `0.0.0.0` and
//!   this host's LAN address included, so a server that binds every address
//!   is reachable from the LAN. SBPL's address filter (`local ip`) takes only
//!   `*` or `localhost`, and for a bind `localhost` matches every local
//!   address (measured on macOS 26.6), so the profile can allow binding or
//!   deny it, never tell loopback from the rest. It can hold a sandbox to
//!   PORTS: a policy naming `ports` binds and takes in traffic only on those
//!   numbers: a bind to another port, and a `listen` with no bind, are
//!   refused, and no socket on another port accepts connections or
//!   unsolicited datagrams; replies on connections it opened (TCP, connected
//!   UDP) arrive. An unconnected UDP socket's `recvfrom` is refused, even for
//!   a reply. A caller that needs loopback-only listeners watches the
//!   address itself: a dispatch has the TCP listeners its processes hold
//!   read every second and is stopped on one beyond the loopback
//!   (`darkmux-crew`'s `sandbox_listeners`), a client preview watches its
//!   two ports. Both are detection with a window, not a boundary.
//!   [`Network::None`] allows no network at all, the loopback included.
//! - **Tell a server the sandbox started from the host's.** The default
//!   network reaches the rest of the network as before, but of this
//!   machine's own services (at any of its addresses: SBPL's `remote ip4
//!   "localhost:<port>"` matches the loopback and every IPv4 address of this
//!   host) only its `host_services` and its own `ports`. No SBPL filter
//!   matches an IPv4-mapped IPv6 address (`::ffff:127.0.0.1`) as this
//!   machine's, so IPv6 is held by port at every address. A policy naming
//!   ports binds only those, so every other port of this machine is
//!   refused, and so is all of IPv6, the internet's included (an install
//!   goes over IPv4). One naming none (a dispatch's) may bind any port and
//!   must reach its own servers there (a test suite's HTTP server), which
//!   SBPL cannot tell from the host's, and SBPL takes no port range: the
//!   ports this host listens on when the sandbox is planned are refused
//!   instead (IPv4 to this machine, IPv6 to any address), and so are its
//!   `refused_ports` (darkmux's own services) whether or not they listen
//!   yet, the given ones excepted. Another service that first listens
//!   after that is reachable. When
//!   this host's listeners cannot be read, it is held as one naming ports.
//! - **Reach every descendant.** A sandbox is the session its launcher leads
//!   (#3559): its process group is killed over and over until it is empty (a
//!   process that keeps forking is caught), then every other process in the
//!   session is (one that moved to a group of its own, as a runtime's tool
//!   command or job control does). Nothing in it can move into another
//!   sandbox's group, or darkmux's, and it has no controlling terminal. A
//!   descendant that starts a session of its own (`setsid`) outlives every
//!   kill, still inside the sandbox: it keeps its file and network rules
//!   (binds and inbound only on the named ports) and nothing ends it:
//!   nothing marks it as the sandbox's, so nothing else is killed.
//! - **Keep a sandbox from launchd (#3845).** A sandbox may look up only the
//!   Mach services in [`ALLOWED_SERVICES`], so no user-session service
//!   (Launch Services, Apple events, the window server, the clipboard, the
//!   keychain, the user's preferences agent) answers it. launchd itself is
//!   not looked up: every process holds its bootstrap port, and no Mach
//!   rule sees what is asked over it. launchd asks the sandbox whether the
//!   caller may have process information before it answers a `print`,
//!   `blame` or `dumpstate`, so those are refused (`(deny process-info*)`):
//!   a sandbox cannot list the user's domain or launchd's state. Nor can it
//!   read another process's arguments and environment (an agent's, through
//!   `kern.procargs2`) or the process table: the `kern.proc` sysctls are
//!   denied (`sysctl-name-prefix`), its own excepted. But `launchctl
//!   kickstart gui/<uid>/<label>` starts any loaded agent of the user's that
//!   is not running, outside the sandbox and as the user, and no profile
//!   rule found stops it (each of the 118 operations Apple's own profiles
//!   name, denied alone, was tried); the agent runs what its own plist says,
//!   not what the sandbox asks. One already running is left as it is
//!   (`kickstart -k`, which would restart it, is refused), and so is a
//!   sandboxed `submit` (a new job of its choosing).
//! - **Own its POSIX names.** Python's named semaphores and shared memory
//!   open under their own prefixes only ([`IPC_SEMAPHORE_PREFIXES`]), but
//!   those names are the user's, not the sandbox's: one another of the
//!   user's Python processes holds opens too when its random part is found.
//!   A `/psm_` name's is 8 hex digits (about 4.3 billion), which a loop
//!   tries in under 2 hours (a review measured about 737,000 `shm_open`s a
//!   second); a `/mp-` name's is 8 characters of 37.
//!
//! Each sandbox has a directory under [`state_root`] while it exists: its
//! profile, its labels, its launcher's pid once started, its own `tmp`
//! (the only host path it may write outside its mounts, and its `HOME` and
//! `TMPDIR`), and, for one created but not started, its start script and
//! its environment file (#3848: only its owner reads it, and the start
//! script removes it as it loads it, so no value is on an argv). The
//! launcher removes the directory when the sandbox exits.

use crate::{Access, BackendKind, Having, Limits, Listed, Mount, Network, Query, SandboxBackend, SandboxHandle, SandboxPolicy};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// The program that applies a profile and runs a command under it.
pub const SANDBOX_EXEC: &str = darkmux_platform::SANDBOX_EXEC;

/// The shell every planned command runs: the launcher, and the lifecycle
/// scripts that read a sandbox's directory.
const SH: &str = "/bin/sh";

/// `PATH` inside a sandbox whose policy names none: Homebrew's programs,
/// then the system's (whose `python3` and `git` are `xcrun` shims).
pub(crate) const DEFAULT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Env override of [`state_root`], for tests.
pub const STATE_DIR_ENV: &str = "DARKMUX_SANDBOX_STATE_DIR";

/// Host paths every sandbox may read: the OS, its libraries and tools, and
/// Homebrew's. Never the user's home.
const SYSTEM_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    // (#3845) Of `/Library`, only what toolchains read (measured on macOS
    // 26.7, unless said): never its keychains, preferences, application
    // support, logs or launch daemons. `xcodebuild`, which the `xcrun` shims
    // (`/usr/bin/git`, `python3`, `cc`, `make`) run while their cache is
    // cold, loads frameworks from `/Library/Apple`.
    "/Library/Apple",
    // The shims when the developer directory is the Command Line Tools.
    "/Library/Developer/CommandLineTools",
    // Where an installer puts a runtime's code (Python.org's
    // `Python.framework`); not measured, as none is installed here.
    "/Library/Frameworks",
    // Installed JDKs, which `/usr/bin/java`'s shim looks for here; not
    // measured, as none is installed here.
    "/Library/Java/JavaVirtualMachines",
    // The shims' check that the Xcode license was accepted.
    "/Library/Preferences/com.apple.dt.Xcode.plist",
    "/private/etc",
    "/private/var/db/timezone",
    // Which developer directory `xcrun`'s shims (`/usr/bin/python3`, `git`) use.
    "/private/var/db/xcode_select_link",
    "/private/var/select",
    "/dev",
    // Homebrew's programs and libraries, never its `var` (databases' data)
    // or the rest of its `etc` (#3553 review).
    "/opt/homebrew/bin",
    "/opt/homebrew/sbin",
    "/opt/homebrew/lib",
    "/opt/homebrew/opt",
    "/opt/homebrew/Cellar",
    "/opt/homebrew/Frameworks",
    "/opt/homebrew/include",
    "/opt/homebrew/share",
    "/opt/homebrew/etc/openssl@3",
    // Its OpenSSL 4 config, which Homebrew's Node reads at start (#3845).
    "/opt/homebrew/etc/openssl@4",
    "/opt/homebrew/etc/ca-certificates",
    "/Applications/Xcode.app",
];

/// Paths under [`SYSTEM_READ`] that hold data, not programs: never readable.
const DENIED_READ: &[&str] = &["/usr/local/var", "/usr/local/etc"];

/// (#3845) The Mach services a sandbox may look up, and no other: a lookup
/// of any other name fails (`BOOTSTRAP_NOT_PRIVILEGED`) and the program goes
/// on without it. Measured on macOS 26.7 by running the toolchains (the
/// shell's programs, git, `cc` and `make` through the `xcrun` shims, Node,
/// Python with its pools and venvs, Go, the darkmux runtime) under a profile
/// that allows no lookup at all, then adding back only what one of them
/// failed without. Name resolution needs none (it goes over the
/// mDNSResponder socket the default network allows), nor TLS with its own
/// certificates (Node, Python, `curl`, git). Without the per-user directory
/// helper (`com.apple.bsd.dirhelper`), the shims keep their cache in the
/// sandbox's `TMPDIR`, so only their first run is slow, not every run.
pub(crate) const ALLOWED_SERVICES: &[&str] = &[
    // User and group lookups (`getpwuid`): `id -un`, git's default
    // identity, Python's `pwd`, Node's `os.userInfo()`.
    "com.apple.system.opendirectoryd.libinfo",
    // Certificate trust for a program that verifies TLS with the system's
    // Security framework (Go's `crypto/x509`). The user's trust agent, not
    // the system's `com.apple.trustd`: with that one reachable, trust
    // evaluation fails instead of falling back to the agent (measured).
    "com.apple.trustd.agent",
];

/// (#3845) The prefixes of the POSIX named semaphores and shared memory a
/// sandbox may open: Python's `multiprocessing` names (`/mp-` for the
/// semaphores of its locks, pools and queues, `/psm_` for `shared_memory`),
/// the only toolchain measured to use either. These names are the user's,
/// not the sandbox's: one under these prefixes that another of the user's
/// Python processes holds opens too, once its random part is found (for
/// `/psm_`, 8 hex digits: the whole space in under 2 hours of trying).
const IPC_SEMAPHORE_PREFIXES: &[&str] = &["/mp-"];
const IPC_SHARED_MEMORY_PREFIXES: &[&str] = &["/psm_"];

/// Writes the sandbox's directory: `$1` the directory, `$2` the profile,
/// `$3` the labels. Fails (125, Docker's own "could not make it") when the
/// name is taken.
const PREPARE: &str = r#"d=$1
mkdir -m 700 "$d" 2>/dev/null || { echo "seatbelt: sandbox $d exists" >&2; exit 125; }
mkdir -m 700 "$d/tmp" && printf '%s' "$2" > "$d/profile.sb" && printf '%s' "$3" > "$d/labels" || exit 125
"#;

/// Runs the sandbox attached: `$d` set, `$1` the working directory (empty
/// for none), then the program and its arguments. Records its own pid (the
/// group's), survives the group's SIGTERM long enough to see the sandbox
/// out, and removes the directory when it exits (with [`LAUNCHED`]:
/// [`launcher`]). Its guard, a helper in a group of its own started first,
/// is given the launcher's pid (never reads it from its own parent, which is
/// launchd already when the launcher ends first), waits for the launcher to
/// be gone (at once when it already is) (its program ended, or the launcher
/// itself killed outright, which no handler sees) and then kills the
/// launcher's whole group again and again until it is empty (#3112): one
/// kill of a group reaches every member at that instant, a fork-hopper's
/// newest pid included, where a list of pids is always a step behind.
/// Then (#3559) it ends every other process in the launcher's session
/// ([`sweep!`]), so one that moved to a group of its own (`setpgid`, as a
/// runtime's tool command does) ends too. Only one that started a session of
/// its own (`setsid`) is not reached: unlike a container's, this sandbox
/// does not end everything in it. What the shell itself says about how its
/// program ended ("Segmentation fault: 11", "Abort trap: 6", "Killed: 9")
/// is kept in `$d/notice` and passed on, except when the memory watch
/// stopped the program ([`WATCH`]): then its reason, written to `$d/limit`,
/// is the last line instead of the shell's "Killed: 9".
const LAUNCH: &str = r#"wd=$1; pids=$2; mem=$3; memtext=$4; shift 4
echo $$ > "$d/pid" && st=$(/usr/bin/env -i TZ=UTC0 /bin/ps -o lstart= -p $$) && [ -n "$st" ] && printf 'utc:%s\n' "$st" > "$d/started" || { {RM}; exit 125; }
{GUARD} "$$" </dev/null >/dev/null 2>&1 &
guard=$!
if [ -n "$mem" ]; then {WATCH} "$$" "$mem" "$guard" "$d/limit" "$memtext" </dev/null >/dev/null 2>&1 & fi
[ ! -f "$d/link" ] || /usr/bin/ipcs -m -s > "$d/ipc-before" 2>/dev/null || { {RM}; exit 125; }
trap : TERM INT HUP
[ -z "$wd" ] || cd "$wd" || { {RM}; exit 125; }
[ -n "$1" ] || { echo "seatbelt: no program to run (a policy needs an entrypoint)" >&2; {RM}; exit 125; }
nproc=
if [ -n "$pids" ]; then
  n=$(/bin/ps -A -o uid= | /usr/bin/awk -v u="$(/usr/bin/id -u)" '$1 == u { n++ } END { print n + 0 }')
  [ "$n" -gt 0 ] 2>/dev/null || { echo "seatbelt: could not count this user's processes" >&2; {RM}; exit 125; }
  nproc=$((n + pids)); h=$(ulimit -Hu)
  [ "$h" = unlimited ] || [ "$nproc" -le "$h" ] || nproc=$h
fi
{ ( exec 2>&3 3>&-
  [ -z "$nproc" ] || ulimit -u "$nproc" || { echo "seatbelt: could not limit the sandbox to $nproc processes" >&2; exit 125; }
  exec /usr/bin/perl -e '{CARRY}' /usr/bin/sandbox-exec -f "$d/profile.sb" "$@" ); } 3>&2 2>"$d/notice"
rc=$?
if [ -f "$d/limit" ]; then cat "$d/limit" >&2; else cat "$d/notice" >&2 2>/dev/null; fi
g=$$
"#;

/// (#3112) The memory ceiling's watch, beside the guard ([`LAUNCH`]): its
/// arguments the launcher's pid, the limit in bytes, the guard's pid, the
/// file it writes its reason to and the limit as a person reads it. Every second, while the launcher is
/// its parent, it sums the resident memory of every live process in the
/// launcher's session (the sandbox, the launcher, the guard and itself; a
/// process that started a session of its own is not counted, nor reached),
/// and once the sum is over the limit, writes why and kills every one of
/// them but the launcher, the guard and itself, listing them again until
/// none is left (at most 200 times). The launcher then sees its program
/// end, says why, and ends as it always does. macOS has no memory ceiling a
/// process can set on itself and its children: `RLIMIT_AS` and
/// `RLIMIT_DATA` are refused below the address space every process already
/// maps (about 400 GiB), and `RLIMIT_RSS` is not enforced. So this is
/// detection with a window, not a boundary: a program can hold more than
/// the limit for up to a second, as much more as it can allocate in that
/// time. Each look lists every process on the host (measured: 0.24 CPU
/// seconds over 10 s with 1,000 running), about 2.5% of one core per
/// running sandbox. No single quote: it runs inside one.
const WATCH: &str = concat!(
    r#"/usr/bin/perl -e 'my ($l, $cap, $g, $f, $limit) = @ARGV; my %keep = ($$ => 1, $l => 1, $g => 1); "#,
    r#"sub human { my $b = shift; my $t = $b >= 2 ** 30 ? sprintf("%.1f GiB", $b / 2 ** 30) : sprintf("%.1f MiB", $b / 2 ** 20); $t =~ s/\.0 / /; $t } "#,
    r#"sub mine { map { $_->[0] } grep { $_->[0] > 1 && $_->[2] !~ /^Z/ && syscall(310, $_->[0] + 0) == $l } map { [split] } `/bin/ps -A -o pid=,rss=,stat=` } "#,
    r#"sub held { my $sum = 0; for (`/bin/ps -A -o pid=,rss=,stat=`) { my ($p, $r, $s) = split; $sum += $r * 1024 if $p > 1 && $s !~ /^Z/ && syscall(310, $p + 0) == $l; } $sum } "#,
    r#"while (getppid() == $l) { my $sum = held(); if ($sum > $cap) { open(F, ">", $f); printf F "seatbelt: the job was stopped: its processes used %s of memory, over the %s sandbox memory limit (sandbox.memory). To give it more: darkmux config set sandbox.memory <size>, e.g. 16g\n", human($sum), $limit; close(F); "#,
    r#"for (1 .. 200) { my @p = grep { !$keep{$_} } mine(); last unless @p; kill("KILL", @p); select(undef, undef, undef, 0.01); } exit 0; } select(undef, undef, undef, 1); }'"#
);

/// (#3559) Perl that kills every process in session `$ARGV[0]` but itself,
/// zombies and pids 0 and 1, listing them again until none is left (at most
/// 200 times), or until a listing finds exactly the processes the last kill
/// was sent to (one it cannot kill, a setuid program's, would otherwise keep
/// it going for all 200: several seconds). Pid 0 is skipped because `ps`
/// lists it under root and `getsid(0)` is the caller's own session.
/// A Seatbelt launcher leads a session of its own, so its session is the
/// whole sandbox but what started a session of its own (`setsid`). macOS's
/// `ps` does not print a session id, so each listed pid's is asked of the
/// kernel: `getsid` is system call 310 (`<sys/syscall.h>`), which perl
/// reaches without headers; a pid gone since it was listed answers -1 and is
/// skipped. No single quote: it runs inside one.
macro_rules! sweep {
    () => {
        "my $s = $ARGV[0] + 0; my $last = \"\"; for (1 .. 200) { my @p = map { $_->[0] } grep { $_->[0] > 1 && $_->[0] != $$ && $_->[1] !~ /^Z/ && syscall(310, $_->[0] + 0) == $s } map { [split] } `/bin/ps -A -o pid=,stat=`; last unless @p; my $now = join(\",\", @p); last if $now eq $last; $last = $now; kill(\"KILL\", @p); select(undef, undef, undef, 0.01); }"
    };
}

/// Ends every process in group `$g` from outside it (stop, remove and kill
/// run in a group of their own): the whole group is killed at once, again
/// and again until no process is left in it, at most 1000 times. One kill
/// of a group reaches every member at that instant, so a process that keeps
/// forking a new pid (a fork-hopper) is caught where a list of pids, always
/// a step behind, is not. Then (#3559) every process left in the session
/// `$g` leads ([`sweep!`]): one that moved to a group of its own in it.
const DRAIN: &str = concat!(
    r#"n=0
while [ "$n" -lt 1000 ] && kill -0 -- "-$g" 2>/dev/null; do
  kill -KILL -- "-$g" 2>/dev/null
  n=$((n + 1))
done
/usr/bin/perl -e '"#,
    sweep!(),
    r#"' "$g"
"#
);

/// The launcher's end: the directory removed, the program's status its
/// own. What the program left running in the group is ended by the
/// launcher's guard ([`LAUNCH`]), once the launcher is gone.
const LAUNCHED: &str = r#"{RM}
exit $rc
"#;

/// (#3834) Removes `$d`, and first the short `TMPDIR` link it recorded
/// ([`SeatbeltBackend::short_tmp`]) when that is still its own link.
/// (#3834 review) Before that, a local server's sandbox frees the System V
/// objects its own PostgreSQL declares ([`FREE`]).
const RM_DIR: &str = concat!(
    r#"{ [ ! -f "$d/ipc-before" ] || "#,
    FREE!(),
    r#" "$d"; l=$(cat "$d/link" 2>/dev/null) && [ "$(readlink "$l")" = "$d/tmp" ] && rm -f "$l"; rm -rf "$d"; }"#
);

/// (#3834 review) Perl that frees, given the sandbox's directory, what each
/// PostgreSQL whose data folder is under the sandbox's `tmp` declares, and
/// nothing else. Each `postmaster.pid` names the postmaster (line 1) and its
/// segment (line 7, `"%9lu %9lu"`: key and id, `sysv_shmem.c`, PG 16 and
/// 17). The segment is freed by that id when it still has that key and the
/// postmaster created it (its cpid). The semaphore sets are found as
/// `sysv_sema.c` makes them: `nextSemaKey` starts at the data folder's inode
/// and each set takes the next free key after it, skipping keys in use. So
/// the keys after the inode are walked while one is in use (any owner's; the
/// first free key ends the walk, since this postmaster never left one
/// behind it), and a set there is freed only when PostgreSQL's magic value
/// (537) is in its last semaphore and that semaphore's last `semop` was this
/// postmaster's: `IpcSemaphoreCreate` sets it and unlocks it itself, and no
/// other code uses that semaphore. Every object must also be made or changed
/// no earlier than the sandbox started, and none that existed then (the
/// launcher's snapshot, `ipc-before`) is ever freed. Nothing at all is freed
/// for a `postmaster.pid` whose pid runs now as a process that started after
/// the file was last written: the postmaster died and another process,
/// perhaps an outside server with a neighboring data folder, has its pid. A
/// pid reused within the same second as the file's write is not told apart. Never attributed by
/// process alone: a pid is reused within minutes on a busy Mac (#3834
/// review). Anything else a sandbox leaves (a program's own objects, a
/// server whose data folder is elsewhere) stays in the kernel (#3867). It
/// runs outside the sandbox, as its user. No single quote: it runs inside
/// one.
macro_rules! FREE {
    () => {
        concat!(
            r#"/usr/bin/perl -e 'use IPC::SysV qw(IPC_RMID GETVAL GETPID); use IPC::Semaphore; use IPC::SharedMem; use Time::Local; my ($d) = @ARGV; "#,
            r#"my %mon; @mon{qw(Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec)} = (0 .. 11); "#,
            r#"sub at { my @w = split(" ", $_[0] // ""); @w == 5 ? timegm(reverse(split(/:/, $w[3])), $w[2], $mon{$w[1]} // 0, $w[4]) : 0 } "#,
            r#"open(my $sf, "<", "$d/started") or exit 0; my $since = at(substr(<$sf> // "", 4)) or exit 0; "#,
            r#"my %old; open(my $b, "<", "$d/ipc-before") or exit 0; for (<$b>) { my @c = split; $old{"$c[0]$c[1]"} = 1 if @c > 1 } "#,
            r#"my %now = map { my ($p, @t) = split; ($p, join(" ", @t)) } `/usr/bin/env -i TZ=UTC0 /bin/ps -A -o pid=,lstart=`; "#,
            r#"my (%ipc, %keyed); for (`/usr/bin/ipcs -m -s`) { my @c = split; next unless @c > 2 && $c[0] =~ /^[ms]$/ && $c[2] =~ /^0x/; "#,
            r#"$keyed{$c[0]}{hex($c[2])} = 1; $ipc{$c[0]}{hex($c[2])} = $c[1] unless $old{"$c[0]$c[1]"} } "#,
            r#"for my $pm (`/usr/bin/find "$d/tmp" -maxdepth 6 -name postmaster.pid -type f 2>/dev/null`) { chomp $pm; open(my $h, "<", $pm) or next; my @l = <$h>; close $h; "#,
            r#"(my $data = $pm) =~ s{/postmaster\.pid$}{}; my @st = stat $data or next; my $base = $st[1] & 0xffffffff; "#,
            r#"my ($pid) = split(" ", $l[0] // ""); my ($key, $shm) = split(" ", $l[6] // ""); next unless ($pid // "") =~ /^\d+$/; "#,
            r#"next if exists $now{$pid} && at($now{$pid}) > (stat $pm)[9]; "#,
            r#"if (defined $shm && ($ipc{m}{$key} // "") eq $shm) { my $m = (bless { _id => $shm }, "IPC::SharedMem")->stat; "#,
            r#"shmctl($shm, IPC_RMID, 0) if $m && $m->ctime >= $since && $m->cpid == $pid } "#,
            r#"for (my $k = $base + 1; $keyed{s}{$k}; $k++) { my $id = $ipc{s}{$k} // next; my $sid = $id; my $s = (bless \$sid, "IPC::Semaphore")->stat or next; my $last = $s->nsems - 1; "#,
            r#"next if $s->ctime < $since || (semctl($id, $last, GETVAL, 0) // -1) != 537 || (semctl($id, $last, GETPID, 0) // -1) != $pid; "#,
            r#"semctl($id, 0, IPC_RMID, 0) } }'"#
        )
    };
}
use FREE;

/// The whole launcher script.
fn launcher() -> String {
    let launch = LAUNCH.replacen("{GUARD}", GUARD, 1).replacen("{WATCH}", WATCH, 1).replacen("{CARRY}", CARRY, 1);
    format!("{launch}{LAUNCHED}").replace("{RM}", RM_DIR)
}

/// The prefix of the variables that carry a policy's environment through
/// the launcher ([`SeatbeltBackend::launcher_environment`]): each holds one
/// `key=value`. The launcher's shell, its guard and its bookkeeping run with
/// nothing else, so no policy variable reaches them under its own name
/// (`BASH_FUNC_*`, `SHELLOPTS` and `PS4`, `PERL5OPT`, `IFS` ...); only the
/// program gets them ([`CARRY`]).
pub(crate) const CARRIED: &str = "DARKMUX_SANDBOX_ENV_";

/// Perl that sets the program's environment to exactly the carried
/// variables ([`CARRIED`]), each under its own name, in the order carried
/// (so were a name carried twice, the later would win, as it does in
/// [`SeatbeltBackend::launcher_environment`], which carries each once), plus the launcher's
/// `PWD` when the policy names none, then runs its arguments as the
/// program (`sandbox-exec` and what it runs), never through a shell. It
/// starts with the launcher's own environment, so no policy variable
/// reaches perl itself. No single quote: it runs inside one.
const CARRY: &str = "my %e; for my $k (sort { substr($a, 20) <=> substr($b, 20) } grep { /^DARKMUX_SANDBOX_ENV_[0-9]+$/ } keys %ENV) { my ($n, $v) = split(/=/, $ENV{$k}, 2); $e{$n} = $v if defined $v && length $n; } $e{PWD} = $ENV{PWD} if defined $ENV{PWD} && !exists $e{PWD}; %ENV = %e; exec { $ARGV[0] } @ARGV; exit 127;";

/// The launcher's guard ([`LAUNCH`]), its launcher's pid its argument: the
/// group drained, then the session swept ([`sweep!`]).
const GUARD: &str = concat!(
    r#"/usr/bin/perl -e 'setpgrp(0, 0); my $l = $ARGV[0]; select(undef, undef, undef, 0.05) while getppid() == $l; for (1 .. 1000) { last unless kill(0, -$l); kill("KILL", -$l); } "#,
    sweep!(),
    "'"
);

/// Whether `$d` is a sandbox's directory at all: only a directory holding
/// the profile this backend wrote is ever listed, stopped or deleted.
const OURS: &str = r#"[ -f "$d/profile.sb" ]"#;

/// Whether `$d`'s sandbox is running: its launcher's pid is alive and is
/// still that launcher, started when the launcher recorded (a reused pid,
/// or another sandbox's launcher, is not), leaving `$pid` set. A start is
/// recorded and read as [`STARTED_PREFIX`] and `ps -o lstart=` run by
/// [`STARTED_READER`], never in the sandbox's own environment: `lstart`'s
/// text follows `TZ` and the locale, which a policy may set.
///
/// A record without the prefix was written by a launcher from before it,
/// in its policy's environment: it is compared the way that launcher's own
/// check compared it (`ps -o lstart=` with only `PATH` set), and when that
/// does not match while the pid lives, the sandbox is [`UNDECIDED`], never
/// gone.
const ALIVE: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && started=$(cat "$d/started" 2>/dev/null) && [ -n "$started" ] && { [ "utc:$(/usr/bin/env -i TZ=UTC0 /bin/ps -o lstart= -p "$pid" 2>/dev/null)" = "$started" ] || { case $started in utc:*) false ;; *) [ "$(/bin/ps -o lstart= -p "$pid" 2>/dev/null)" = "$started" ] ;; esac; }; }"#;

/// Waits, at most 2.5 s, while `$d`'s launcher has recorded its pid but not
/// yet its start (it writes them one after the other), so a stop, kill or
/// remove landing between the two decides on both, never on the pid alone
/// ([`UNDECIDED`], which would leave the sandbox to start and run).
pub(crate) const SETTLE: &str = r#"i=0; while [ -f "$d/pid" ] && [ ! -s "$d/started" ] && [ "$i" -lt 50 ]; do sleep 0.05; i=$((i + 1)); done"#;

/// Whether `$d`'s sandbox, which [`ALIVE`] did not find running, may still
/// run: its pid lives and no record in the [`STARTED_PREFIX`] form says it
/// is another process (the record is from an older launcher, or not written
/// yet). Such a sandbox is never removed, stopped or listed as exited:
/// what decides it is gone is a dead pid or a comparable record that
/// differs.
const UNDECIDED: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && case $(cat "$d/started" 2>/dev/null) in utc:*) false ;; *) true ;; esac"#;

/// How a launcher's start is recorded in `$d/started` and read back ([`LAUNCH`],
/// [`ALIVE`], and `host_leaders`): this prefix, then `ps -o lstart=` with no
/// environment but UTC, so its text is the same whatever `TZ`, locale or
/// system time zone the recorder and the reader have. A record without the
/// prefix was written some other way and cannot be compared.
pub(crate) const STARTED_PREFIX: &str = "utc:";

/// The command, then the pid, that reads a process's start as
/// [`STARTED_PREFIX`] records it.
pub(crate) const STARTED_READER: [&str; 6] = ["/usr/bin/env", "-i", "TZ=UTC0", "/bin/ps", "-o", "lstart="];

/// The directory sandboxes live under: [`STATE_DIR_ENV`], else
/// `~/.darkmux/seatbelt` (not `~/.darkmux/sandboxes`, which holds the lab's
/// workload trees).
pub fn state_root() -> PathBuf {
    match std::env::var_os(STATE_DIR_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".darkmux/seatbelt"),
    }
}

/// How a planned shell command is built: `script` with its arguments and
/// environment ([`SeatbeltBackend::script`] or its launcher twin).
type BuildScript = fn(&str, &[String], &[(String, String)]) -> Command;

/// Sandboxes as `sandbox-exec` processes on this host.
#[derive(Debug, Clone, Copy, Default)]
pub struct SeatbeltBackend;

impl SeatbeltBackend {
    /// Whether this host can run one: `sandbox-exec` is installed.
    pub fn available() -> bool {
        Path::new(SANDBOX_EXEC).is_file()
    }

    /// The profile for `policy`, whose sandbox directory is `dir`. Denies
    /// everything, then allows: running programs, the system's read-only
    /// paths, its own `tmp`, its mounts (layered by depth, so a read-only
    /// mount nested in a read-write one denies writes beneath it whatever
    /// order the policy lists them in; Seatbelt's later rule wins), and its
    /// network.
    pub fn profile(policy: &SandboxPolicy, dir: &Path) -> String {
        Self::profile_with(policy, dir, || darkmux_platform::current().tcp_listening_ports())
    }

    /// [`Self::profile`], this host's listening ports read by `listening`
    /// (only for a policy that needs them).
    fn profile_with(policy: &SandboxPolicy, dir: &Path, listening: impl FnOnce() -> Option<Vec<u16>>) -> String {
        let mut p = String::from("(version 1)\n(deny default)\n");
        p.push_str("(allow process-fork)\n(allow process-exec)\n");
        // (#3845) No information about a process outside the sandbox. The
        // explicit deny is what launchd asks before it answers a `launchctl
        // print`, `blame` or `dumpstate` (an agent's environment, values
        // included); the default deny does not hold it. First, so the allow
        // within the sandbox wins.
        p.push_str("(allow signal (target same-sandbox))\n(deny process-info*)\n(allow process-info* (target same-sandbox))\n");
        // (#3845) Every sysctl but the process table: `kern.procargs2` hands
        // over another process's arguments and environment (an agent's API
        // tokens), `kern.proc.*` its entry or the whole table. A process
        // still reads its own. (The deny holds written before the allow too,
        // measured: the narrower rule wins.)
        p.push_str("(allow sysctl-read)\n(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))\n(allow pseudo-tty)\n(allow file-ioctl)\n");
        p.push_str(&Self::ipc_and_mach_rules());
        p.push_str(&format!("(allow file-read-metadata {})\n", join(Self::ancestors(policy, dir).iter().map(|a| format!("(literal {})", quote(&a.to_string_lossy()))))));
        let system = std::iter::once("(literal \"/\")".to_string()).chain(SYSTEM_READ.iter().map(|s| subpath(Path::new(s))));
        p.push_str(&format!("(allow file-read* {})\n", join(system)));
        p.push_str(&format!("(deny file-read* {})\n", join(DENIED_READ.iter().map(|s| subpath(Path::new(s))))));
        // Its own controlling terminal only: never another of the user's
        // terminals, to read keystrokes from or forge output on.
        p.push_str("(deny file-read* file-write* (regex #\"^/dev/ttys\"))\n");
        p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n");
        p.push_str(&format!("(allow file-read* file-write* {})\n", subpath(&canonical(&dir.join("tmp")))));
        p.push_str(&Self::mount_rules(policy));
        if let Some(program) = &policy.entrypoint {
            if Path::new(program).is_absolute() {
                p.push_str(&format!("(allow file-read* (literal {}))\n", quote(&canonical(Path::new(program)).to_string_lossy())));
            }
        }
        match policy.network {
            // Any address. The bind rule names `localhost`, but Seatbelt
            // matches it against every local address, so `0.0.0.0` and the
            // LAN address bind too (#3559): it holds no bind to the
            // loopback. No unix socket but the resolver's, so never the
            // Docker daemon's or another service's (#3553 review).
            Network::Default => {
                p.push_str("(allow network*)\n(deny network-bind)\n");
                p.push_str(&Self::bind_rule(&policy.ports));
                p.push_str(concat!(
                    "(deny network-outbound (remote unix-socket))\n",
                    "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
                ));
                p.push_str(&Self::host_services_rule(policy, listening));
            }
            // Nothing: a sandbox has no loopback of its own, and the host's
            // runs its databases and model servers (#3553 review).
            Network::None => {}
        }
        // (#3834) Last, so it wins over the network's denials.
        if policy.local_server {
            p.push_str(&Self::local_server_rules(dir));
        }
        p
    }

    /// (#3845) The named POSIX semaphores and shared memory it may open
    /// ([`IPC_SEMAPHORE_PREFIXES`], [`IPC_SHARED_MEMORY_PREFIXES`]) and the
    /// Mach services it may look up ([`ALLOWED_SERVICES`]): nothing else.
    fn ipc_and_mach_rules() -> String {
        let named = |op: &str, prefixes: &[&str]| format!("(allow {op} {})\n", join(prefixes.iter().map(|p| format!("(ipc-posix-name-prefix {})", quote(p)))));
        let services = join(ALLOWED_SERVICES.iter().map(|s| format!("(global-name {})", quote(s))));
        format!("{}{}(allow mach-lookup {services})\n", named("ipc-posix-sem", IPC_SEMAPHORE_PREFIXES), named("ipc-posix-shm", IPC_SHARED_MEMORY_PREFIXES))
    }

    /// (#3834) A local server's grants: System V IPC, Unix sockets in its own
    /// `tmp`, and metadata on the way there from its short `TMPDIR`.
    fn local_server_rules(dir: &Path) -> String {
        let tmp = subpath(&canonical(&dir.join("tmp")));
        let shared = canonical(Path::new("/tmp"));
        let short = Self::short_tmp(dir);
        let link = shared.join(Path::new(&short).file_name().unwrap_or_default());
        let way = ["/tmp".into(), shared, link].map(|p: PathBuf| format!("(literal {})", quote(&p.to_string_lossy())));
        format!(
            "(allow ipc-sysv-shm)\n(allow ipc-sysv-sem)\n(allow file-read-metadata {})\n\
             (allow network-bind (local unix-socket {tmp}))\n(allow network-outbound (remote unix-socket {tmp}))\n",
            way.join(" ")
        )
    }

    /// What the default network may bind and take in: with `ports` named,
    /// only those port numbers (on any local address: SBPL's `localhost`
    /// matches every one, #3559). Every other bind is refused, and so is
    /// inbound traffic to any other local port: a `listen` with no bind (an
    /// ephemeral port the bind rule never sees) is refused, and no socket on
    /// another port accepts connections or unsolicited datagrams. Replies on
    /// connections the sandbox opened (TCP, connected UDP) arrive; an
    /// unconnected UDP socket's `recvfrom` is refused, even for a reply.
    /// With none named, any port, as before.
    fn bind_rule(ports: &[u16]) -> String {
        if ports.is_empty() {
            return "(allow network-bind (local ip \"localhost:*\"))\n".to_string();
        }
        let named = join(ports.iter().map(|p| format!("(local ip \"localhost:{p}\")")));
        format!("(allow network-bind {named})\n(deny network-inbound)\n(allow network-inbound {named})\n")
    }

    /// Which of this host's own services the default network reaches: its
    /// `host_services` and its own `ports`, no other. SBPL's `remote ip4
    /// "localhost:<port>"` matches every IPv4 address of this machine (the
    /// loopback, its LAN and tailnet addresses; measured on macOS 26.6) and
    /// nothing beyond it. No `localhost` filter matches an IPv4-mapped IPv6
    /// address (`::ffff:127.0.0.1` reaches a server on 127.0.0.1), so IPv6 is
    /// refused by port (`remote ip6 "*:<port>"`), whatever the address. A
    /// rule spelled `remote ip` is never used: next to an `ip6` one it stops
    /// matching IPv4 (measured).
    ///
    /// With ports named (a preview's shape) the sandbox binds only those, so
    /// every other port on this machine is another's: IPv4 to this machine
    /// is refused, and all of IPv6 (the internet's too: an IPv4-mapped
    /// address cannot be told from any other), but the named and given
    /// ports, on this machine. With none named (a dispatch's shape) it may
    /// bind any port and must reach its own servers there, which SBPL cannot
    /// tell from the host's: the ports something on this host listens on as
    /// the sandbox starts (`listening`) are refused instead, IPv4 to this
    /// machine and IPv6 to any address, and so are its `refused_ports`
    /// whether or not they listen yet (darkmux's own services), the given
    /// ones excepted. Another service that first listens after the sandbox
    /// started is not refused. When
    /// this host's listeners cannot be read, it is held as one naming ports.
    fn host_services_rule(policy: &SandboxPolicy, listening: impl FnOnce() -> Option<Vec<u16>>) -> String {
        let given: Vec<u16> = policy.ports.iter().chain(&policy.host_services).copied().collect();
        let held = if policy.ports.is_empty() { listening() } else { None };
        match held {
            Some(held) => Self::refuse_ports(Self::refused_of(held, &policy.refused_ports, &given)),
            None => Self::refuse_all_ports_but(given),
        }
    }

    /// The ports a policy naming none is refused: those `held` (listening
    /// as it is planned) and those it is told to refuse whether or not they
    /// listen yet, each once, sorted, but never a `given` one.
    fn refused_of(held: Vec<u16>, always: &[u16], given: &[u16]) -> Vec<u16> {
        let mut refused: Vec<u16> = held.into_iter().chain(always.iter().copied()).filter(|p| !given.contains(p)).collect();
        refused.sort_unstable();
        refused.dedup();
        refused
    }

    /// Outbound to these ports refused: on this machine over IPv4, at any
    /// address over IPv6. None, no rule.
    fn refuse_ports(ports: Vec<u16>) -> String {
        if ports.is_empty() {
            return String::new();
        }
        let v4 = ports.iter().map(|p| format!("(remote ip4 \"localhost:{p}\")"));
        let v6 = ports.iter().map(|p| format!("(remote ip6 \"*:{p}\")"));
        format!("(deny network-outbound {})\n", join(v4.chain(v6)))
    }

    /// Outbound to this machine over IPv4, and all of IPv6, refused but
    /// `allowed` on this machine.
    fn refuse_all_ports_but(mut allowed: Vec<u16>) -> String {
        allowed.sort_unstable();
        allowed.dedup();
        let mut rule = "(deny network-outbound (remote ip4 \"localhost:*\") (remote ip6 \"*:*\"))\n".to_string();
        if !allowed.is_empty() {
            let at = allowed.iter().flat_map(|p| [format!("(remote ip4 \"localhost:{p}\")"), format!("(remote ip6 \"localhost:{p}\")")]);
            rule.push_str(&format!("(allow network-outbound {})\n", join(at)));
        }
        rule
    }

    /// The directories above every path the sandbox may reach, and the
    /// root's links into `/private`: a program resolving a path stats each
    /// directory on the way down. Nothing else outside those paths can even
    /// be seen to exist.
    fn ancestors(policy: &SandboxPolicy, dir: &Path) -> Vec<PathBuf> {
        let reachable = policy
            .mounts
            .iter()
            .map(|m| canonical(&m.host))
            .chain(std::iter::once(canonical(&dir.join("tmp"))))
            .chain(policy.entrypoint.iter().filter(|e| Path::new(e).is_absolute()).map(|e| canonical(Path::new(e))))
            .chain(SYSTEM_READ.iter().map(PathBuf::from));
        let mut all: Vec<PathBuf> = ["/tmp", "/var", "/etc"].iter().map(PathBuf::from).collect();
        for path in reachable {
            all.extend(path.ancestors().skip(1).map(Path::to_path_buf));
        }
        all.sort();
        all.dedup();
        all
    }

    /// The mounts' rules, then the pins that hold them in place.
    ///
    /// Layered by depth, shallowest first, a read-only mount after a
    /// read-write one at the same path: Seatbelt's later rule wins, so the
    /// deeper mount wins as a nested mount does, whatever order the policy
    /// lists them in.
    ///
    /// Seatbelt matches paths, not mounts: a read-only mount nested in a
    /// read-write one could be moved out from under its rule by renaming a
    /// directory above it, or the read-write mount itself to another place
    /// the sandbox may write (its `tmp`, another mount; #3738), and a
    /// read-write mount nested in a read-only one could be moved out of it.
    /// Each such directory is denied `file-write-unlink`, which a rename, a
    /// swap (`RENAME_SWAP`) or a rename onto it needs, and nothing else: its
    /// contents, times, mode and extended attributes stay as writable as its
    /// mount makes them (a `cp -a` or an unpack onto the workspace sets
    /// them).
    fn mount_rules(policy: &SandboxPolicy) -> String {
        let mut rules = String::new();
        for (host, access) in crate::layered(policy) {
            let at = subpath(&host);
            match access {
                Access::ReadWrite => rules.push_str(&format!("(allow file-read* file-write* {at})\n")),
                Access::ReadOnly => rules.push_str(&format!("(allow file-read* {at})\n(deny file-write* {at})\n")),
            }
        }
        for pinned in Self::pinned_ancestors(policy) {
            rules.push_str(&format!("(deny file-write-unlink (literal {}))\n", quote(&pinned.to_string_lossy())));
        }
        rules.push_str(&Self::link_rule(policy));
        rules
    }

    /// (#3847 review) The links on the way to each mount as the policy
    /// spells it (`~/.local/bin -> ~/dotfiles/bin`), each where it is: a
    /// mount is granted where it resolves, and Seatbelt resolves a link
    /// only when it may read the link's own metadata (measured with
    /// `sandbox-exec`: `file-read-metadata` on the link alone suffices, and
    /// lists nothing beside it). None, no rule.
    fn link_rule(policy: &SandboxPolicy) -> String {
        let mut links = Vec::new();
        for mount in &policy.mounts {
            links_on_the_way(&mount.host, LINK_HOPS, &mut links);
        }
        links.sort();
        links.dedup();
        if links.is_empty() {
            return String::new();
        }
        format!("(allow file-read-metadata {})\n", join(links.iter().map(|l| format!("(literal {})", quote(&l.to_string_lossy())))))
    }

    /// The directories a sandbox must not move: above each read-only mount,
    /// up to and including the root of each read-write mount it is nested
    /// in (#3738: the root too, or the whole read-write mount moves), and
    /// each read-write mount nested in a read-only one.
    fn pinned_ancestors(policy: &SandboxPolicy) -> Vec<PathBuf> {
        let mounts = crate::layered(policy);
        let of = |wanted: Access| mounts.iter().filter(move |(_, access)| *access == wanted).map(|(host, _)| host);
        let mut pinned = Vec::new();
        for ro in of(Access::ReadOnly) {
            for outer in of(Access::ReadWrite).filter(|outer| strictly_within(ro, outer)) {
                pinned.extend(ro.ancestors().skip(1).take_while(|a| a.starts_with(outer)).map(Path::to_path_buf));
            }
            pinned.extend(of(Access::ReadWrite).filter(|inner| strictly_within(inner, ro)).cloned());
        }
        pinned.sort();
        pinned.dedup();
        pinned
    }

    /// `key=value`, one per line, newlines in a value dropped so one label
    /// stays one line.
    fn labels(policy: &SandboxPolicy) -> String {
        policy.labels.iter().map(|(k, v)| format!("{}={}\n", k.replace('\n', ""), v.replace('\n', ""))).collect()
    }

    /// The environment a sandbox sees: the policy's, a `PATH` when it names
    /// none, and `HOME` and `TMPDIR` in its own `tmp` when it names none
    /// (#3834: a local server's `TMPDIR` is its short link to that `tmp`,
    /// [`Self::short_tmp`]).
    fn environment(policy: &SandboxPolicy, dir: &Path) -> Vec<(String, String)> {
        let mut env = policy.env.clone();
        let tmp = canonical(&dir.join("tmp")).to_string_lossy().into_owned();
        let tmpdir = if policy.local_server { Self::short_tmp(dir) } else { tmp.clone() };
        for (key, value) in crate::DEFAULTED_ENV.into_iter().zip([DEFAULT_PATH.to_string(), tmp, tmpdir]) {
            if !env.iter().any(|(k, _)| k == key) {
                env.push((key.to_string(), value));
            }
        }
        env
    }

    /// The environment a launcher runs in: `PATH`, and the policy's
    /// environment ([`Self::environment`]) carried under [`CARRIED`] names
    /// for the program alone ([`CARRY`]). A variable whose name is empty or
    /// holds `=` is not one a program could be given, and is dropped.
    fn launcher_environment(policy: &SandboxPolicy, dir: &Path) -> Vec<(String, String)> {
        let valid = Self::environment(policy, dir).into_iter().filter(|(k, _)| !k.is_empty() && !k.contains('='));
        std::iter::once(("PATH".to_string(), DEFAULT_PATH.to_string()))
            .chain(last_of_each(valid).into_iter().enumerate().map(|(i, (k, v))| (format!("{CARRIED}{i}"), format!("{k}={v}"))))
            .collect()
    }

    /// The environment the program `cmd` plans is given ([`CARRY`]): each
    /// variable [`Self::launcher_environment`] carried, under its own name,
    /// in the order carried. What a caller that checks a planned sandbox's
    /// environment reads, since the launcher's own holds only `PATH` and
    /// the carried variables.
    pub fn program_environment(cmd: &Command) -> Vec<(String, String)> {
        let mut carried: Vec<(usize, String, String)> = cmd
            .get_envs()
            .filter_map(|(k, v)| {
                let n = k.to_str()?.strip_prefix(CARRIED)?.parse().ok()?;
                let (key, value) = v?.to_str()?.split_once('=')?;
                Some((n, key.to_string(), value.to_string()))
            })
            .collect();
        carried.sort_by_key(|(n, ..)| *n);
        carried.into_iter().map(|(_, k, v)| (k, v)).collect()
    }

    /// The program and its arguments: the entrypoint, then the command.
    fn program(policy: &SandboxPolicy) -> Vec<String> {
        policy.entrypoint.iter().cloned().chain(policy.command.iter().cloned()).collect()
    }

    /// A shell command running `script` with `args` as `$1…`, in its own
    /// process group (so a group signal reaches the whole sandbox and not
    /// its caller), with no environment but `env`.
    fn script(script: &str, args: &[String], env: &[(String, String)]) -> Command {
        let mut cmd = Command::new(SH);
        cmd.arg("-c").arg(script).arg("sh").args(args);
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    }

    /// (#3559) [`Self::script`] for a command that becomes a sandbox's
    /// launcher: it leads a session of its own rather than only a group, so
    /// nothing in the sandbox can move into another sandbox's process group
    /// (or darkmux's: `setpgid` across sessions is refused), and it has no
    /// controlling terminal. Its group is still its own pid, which every
    /// stop, kill and its guard signal. A caller must not set a process
    /// group on it as well: the spawn would fail.
    fn launcher_script(script: &str, args: &[String], env: &[(String, String)]) -> Command {
        let mut cmd = Command::new(SH);
        cmd.arg("-c").arg(script).arg("sh").args(args);
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        darkmux_platform::in_a_session_of_its_own(&mut cmd);
        cmd
    }

    /// A lifecycle command for `handle`'s directory, or one that fails
    /// naming why when its id is no sandbox name.
    fn on_dir(handle: &SandboxHandle, script: &str, extra: &[String]) -> Command {
        Self::on_dir_as(handle, script, extra, Self::script)
    }

    /// [`Self::on_dir`], its command built by `build` ([`Self::script`], or
    /// [`Self::launcher_script`] for `start`, whose command becomes the
    /// launcher).
    fn on_dir_as(handle: &SandboxHandle, script: &str, extra: &[String], build: BuildScript) -> Command {
        match dir_of(&handle.id) {
            Some(dir) => {
                let args: Vec<String> = std::iter::once(dir.to_string_lossy().into_owned()).chain(extra.iter().cloned()).collect();
                build(&format!("d=$1\n{script}"), &args, &[("PATH".into(), DEFAULT_PATH.into())])
            }
            None => refused(&handle.id),
        }
    }
}

/// `env` with each name once: its last value, in the place of its last
/// naming, as a process given the same name twice (`Command::env`, a
/// shell's `export`) keeps the later one.
fn last_of_each(env: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let all: Vec<(String, String)> = env.into_iter().collect();
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<(String, String)> = all.into_iter().rev().filter(|(k, _)| seen.insert(k.clone())).collect();
    kept.reverse();
    kept
}

/// Removes `$d`'s sandbox, killing it first if it runs; leaves alone a
/// directory this backend did not write ([`OURS`]), and one whose sandbox
/// may still run ([`UNDECIDED`]).
fn remove_script() -> String {
    format!("{OURS} || exit 0\n{SETTLE}\nif {ALIVE}; then kill -KILL -- \"-$pid\" 2>/dev/null; g=$pid\n{DRAIN}elif {UNDECIDED}; then exit 0\nfi\n{RM_DIR}; exit 0")
}

/// Lists the sandboxes under `$1`, skipping any directory this backend did
/// not write ([`OURS`]). A sandbox that may still run but cannot be shown
/// to ([`UNDECIDED`]) is `undecided`: neither running (nothing may stop or
/// kill it) nor exited ([`undecided_sandboxes`] names it with its remedy).
fn list_script() -> String {
    format!(
        r#"r=$1; [ -d "$r" ] || exit 0
for d in "$r"/*; do
  {OURS} || continue
  if {ALIVE}; then s=running; elif {UNDECIDED}; then s=undecided; elif [ -f "$d/pid" ]; then s=exited; else s=created; fi
  printf 'N\t%s\t%s\n' "${{d##*/}}" "$s"
  sed 's/^/L	/' "$d/labels" 2>/dev/null
done
exit 0"#
    )
}

/// A sandbox that may still run but whose launcher cannot be shown to be
/// the one it recorded ([`UNDECIDED`]: a live pid beside a start record from
/// an older darkmux): darkmux neither stops nor removes it, since the pid
/// may not be its own. Its remedy is the operator's ([`Undecided::remedy`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undecided {
    pub name: String,
    pub dir: PathBuf,
    /// The pid it recorded, when it reads.
    pub pid: Option<u32>,
}

impl Undecided {
    /// What the operator can do: look at the recorded pid, and when no
    /// sandbox of it runs, remove the record darkmux keeps for it. darkmux
    /// never kills a pid it cannot show is its own.
    pub fn remedy(&self) -> String {
        let pid = self.pid.map_or_else(|| "its recorded pid".to_string(), |p| format!("pid {p}"));
        let look = self.pid.map_or_else(String::new, |p| format!(" (`ps -o pid,lstart,command -p {p}`)"));
        format!(
            "Seatbelt sandbox `{}` may still run a program an older darkmux started: its start record cannot be compared, so darkmux cannot show {pid} is its launcher and will neither stop nor remove it. If no sandbox of it runs{look}, remove its record: rm -rf {}",
            self.name,
            sh_quote(&self.dir.to_string_lossy())
        )
    }
}

/// The names the listing ([`list_script`]) marks `undecided`.
pub(crate) fn undecided_in(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|l| l.strip_prefix("N\t")?.split_once('\t'))
        .filter(|(_, state)| *state == "undecided")
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Every Seatbelt sandbox on this host that is [`Undecided`], from one
/// listing bounded at 10 s; none when the listing gives no answer.
pub fn undecided_sandboxes() -> Vec<Undecided> {
    let root = canonical(&state_root());
    let list = SeatbeltBackend::script(&list_script(), &[root.to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())]);
    let Some(out) = darkmux_platform::output_within(list, std::time::Duration::from_secs(10)) else { return Vec::new() };
    undecided_in(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .map(|name| {
            let dir = root.join(&name);
            let pid = std::fs::read_to_string(dir.join("pid")).ok().and_then(|p| p.trim().parse().ok());
            Undecided { name, dir, pid }
        })
        .collect()
}

/// `name`'s directory, or `None` when `name` could leave [`state_root`] (a
/// sandbox name is `[A-Za-z0-9][A-Za-z0-9_.-]*`, as Docker's are).
fn dir_of(name: &str) -> Option<PathBuf> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    (first_ok && rest_ok).then(|| canonical(&state_root()).join(name))
}

/// A command that fails, naming the refused sandbox name.
fn refused(name: &str) -> Command {
    let mut cmd = Command::new(SH);
    cmd.arg("-c").arg(r#"echo "seatbelt: not a sandbox name: $1" >&2; exit 125"#).arg("sh").arg(name);
    cmd
}

/// `path` with its symlinks resolved (Seatbelt matches real paths, and
/// `/tmp` and `/var` are links); as given when it cannot be resolved. A
/// path whose own last part does not exist yet resolves its parent.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent != path => canonical(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// How many links in a row [`links_on_the_way`] follows (a loop ends here).
const LINK_HOPS: u8 = 8;

/// (#3847 review) Every link resolving `path` meets, each where it is
/// ([`located`]): one at any of its ancestors or itself, then those where
/// each leads, `hops` links deep.
fn links_on_the_way(path: &Path, hops: u8, out: &mut Vec<PathBuf>) {
    for at in path.ancestors() {
        let Ok(target) = std::fs::read_link(at) else { continue };
        let link = located(at);
        let next = link.parent().map_or_else(|| target.clone(), |dir| dir.join(&target));
        out.push(link);
        if hops > 0 {
            links_on_the_way(&next, hops - 1, out);
        }
    }
}

/// (#3847) Whether a sandbox that reads what `readable` says reads `path`
/// as given: where it is ([`located`]: Seatbelt reads a link only where the
/// link itself is, so `~/.local/bin/tool -> /usr/bin/env` is not read
/// though its target is) and where its links lead ([`canonical`]).
pub(crate) fn reads_as_given(path: &Path, readable: impl Fn(&Path) -> bool) -> bool {
    readable(&located(path)) && readable(&canonical(path))
}

/// `path` with its parent's links resolved and its own last part kept,
/// a link or not.
fn located(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        _ => canonical(path),
    }
}

/// Whether `inner` is a path below `outer` (never `outer` itself; by
/// component, so `/a/bc` is not within `/a/b`).
fn strictly_within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer) && inner != outer
}

/// A string as an SBPL string literal.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn subpath(path: &Path) -> String {
    format!("(subpath {})", quote(&path.to_string_lossy()))
}

pub(crate) fn join(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(" ")
}

/// (#3834) The 64-bit FNV-1a hash of `bytes`: a stable short name.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// `s` as one POSIX `sh` word: single-quoted, each `'` written `'\''`, so
/// nothing in it (a space, `$(...)`, a backtick) is shell syntax. Every
/// host path put into a script a sandbox runs goes through it (#3846).
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The launcher's `$2` to `$4`: the processes the sandbox may add to its
/// user's, and its memory limit in bytes and as a person reads it, each
/// empty for none. `Err` names a memory limit that is not one
/// ([`darkmux_types::size::sandbox_memory_bytes`]).
fn limit_args(limits: &Limits) -> Result<[String; 3], String> {
    let pids = limits.pids.map(|n| n.to_string()).unwrap_or_default();
    let Some(text) = &limits.memory else { return Ok([pids, String::new(), String::new()]) };
    let bytes = crate::memory_bytes(text)?;
    Ok([pids, bytes.to_string(), darkmux_types::size::human_bytes(bytes)])
}

impl SeatbeltBackend {
    /// (#3834) The short link to the `tmp` of the sandbox at `dir` that a
    /// local server's sandbox has as its `TMPDIR` ([`SandboxPolicy::local_server`]):
    /// `/tmp/dmx-<12 hex>`, from a hash of `dir`, so one sandbox has one link
    /// and its directory's length never reaches the socket's path. `/tmp` is
    /// shared by every user of the Mac: the launcher makes the link only
    /// where nothing is ([`link_step`]), and refuses the sandbox when what
    /// is there is not its own link.
    pub(crate) fn short_tmp(dir: &Path) -> String {
        format!("/tmp/dmx-{:012x}", fnv1a(dir.to_string_lossy().as_bytes()) & 0xffff_ffff_ffff)
    }

    /// What `run` and `create` need before they plan anything: the
    /// sandbox's directory and the launcher's limit arguments, or the
    /// command that refuses the policy (a name that could leave the state
    /// root, a memory limit that is not one).
    fn planned(policy: &SandboxPolicy) -> Result<(PathBuf, [String; 3]), Box<Command>> {
        let dir = dir_of(&policy.name).ok_or_else(|| Box::new(refused(&policy.name)))?;
        let limits = limit_args(&policy.limits).map_err(|why| Box::new(crate::failing(&why)))?;
        if let Some(why) = Self::socket_refusal(policy, &dir) {
            return Err(Box::new(crate::failing(&format!("seatbelt: {why}"))));
        }
        Ok((dir, limits))
    }

    /// (#3834) Why a local server's sandbox at `dir` cannot hold its socket
    /// under the `TMPDIR` it gets (one its policy names that is too long),
    /// or `None`: a sandbox that runs no local server, or whose `TMPDIR` fits.
    fn socket_refusal(policy: &SandboxPolicy, dir: &Path) -> Option<String> {
        if !policy.local_server {
            return None;
        }
        let env = Self::environment(policy, dir);
        let tmpdir = env.iter().rev().find(|(k, _)| k == "TMPDIR").map(|(_, v)| v.as_str()).unwrap_or_default();
        crate::socket_room_refusal(tmpdir, crate::SEATBELT_SOCKET_PATH_MAX)
    }

    /// (#3834) The step after [`PREPARE`] that makes a local server's short
    /// `TMPDIR` ([`Self::short_tmp`]), a link to the sandbox's `tmp`, and
    /// records it in `$d/link` for [`RM_DIR`]; empty for any other sandbox.
    /// `ln` makes it only where nothing is; whatever is there after (an
    /// earlier sandbox's link of the same name, which is the same link, or
    /// something another user of `/tmp` put there) is used only when it is
    /// that link and the current user owns it, else the sandbox is refused.
    fn link_step(policy: &SandboxPolicy, dir: &Path) -> String {
        if !policy.local_server {
            return String::new();
        }
        format!(
            r#"l={}; ln -sn "$d/tmp" "$l" 2>/dev/null
if [ -L "$l" ] && [ "$(/usr/bin/stat -f %u "$l")" = "$(/usr/bin/id -u)" ] && [ "$(readlink "$l")" = "$d/tmp" ]; then printf '%s' "$l" > "$d/link" || {{ rm -f "$l"; rm -rf "$d"; exit 125; }}
else rm -rf "$d"; echo "seatbelt: could not link $l to the sandbox's tmp, its local server's TMPDIR: something else is there" >&2; exit 125
fi
"#,
            sh_quote(&Self::short_tmp(dir))
        )
    }

    /// `create`'s command, built and never run: the one that writes the
    /// sandbox's directory, its environment file and its start script, or
    /// the refusal ([`Self::planned`]). (#3848) The environment rides in the
    /// command's own environment ([`CREATED_ENV`]), as `run`'s does, never
    /// on its argv.
    fn create_command(policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: policy.name.clone() };
        let (dir, limits) = match Self::planned(policy) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
        let start = Self::start_script(policy, &dir, limits);
        let args = vec![dir.to_string_lossy().into_owned(), Self::profile(policy, &dir), Self::labels(policy), start];
        let env = [("PATH".into(), DEFAULT_PATH.into()), (CREATED_ENV.into(), Self::env_file(policy, &dir))];
        let link = Self::link_step(policy, &dir);
        let cmd = Self::script(&format!("{PREPARE}{link}{WRITE_CREATED}"), &args, &env);
        (cmd, handle)
    }

    /// (#3848) The environment file a created sandbox's start script loads:
    /// the launcher's environment ([`Self::launcher_environment`]), one
    /// quoted `export` per variable. Every name is `PATH` or a [`CARRIED`]
    /// one, so the shell that loads it can set each.
    fn env_file(policy: &SandboxPolicy, dir: &Path) -> String {
        Self::launcher_environment(policy, dir).iter().map(|(k, v)| format!("export {k}={}\n", sh_quote(v))).collect()
    }

    /// The start script a created sandbox runs: its environment file loaded
    /// and removed, then the launcher, with nothing of the starting
    /// process's environment but `PATH` and the sandbox's own, its
    /// directory, working directory, limits and program, each quoted.
    /// (#3848) No variable's value is on the launcher's argv.
    fn start_script(policy: &SandboxPolicy, dir: &Path, limits: [String; 3]) -> String {
        let launch_args: Vec<String> = [dir.to_string_lossy().into_owned(), policy.workdir.clone().unwrap_or_default()]
            .into_iter()
            .chain(limits)
            .chain(Self::program(policy))
            .collect();
        format!(
            "{}exec {SH} -c {} sh {}\n",
            load_created(dir),
            sh_quote(&format!("d=$1; shift\n{}", launcher())),
            join(launch_args.iter().map(|a| sh_quote(a))),
        )
    }
}

/// (#3848) The variable `create`'s command carries a created sandbox's
/// environment file in ([`WRITE_CREATED`]), off every argv. Not a
/// [`CARRIED`] name, so nothing but that command reads it.
pub(crate) const CREATED_ENV: &str = "DARKMUX_SANDBOX_CREATED_ENV";

/// (#3848) Writes [`CREATED_ENV`] to `$d/env`, readable by its owner only,
/// and `$4` (the start script) to `$d/start.sh`; on a failure, no
/// environment file is left behind.
pub(crate) const WRITE_CREATED: &str = r#"( umask 077 && printf '%s' "$DARKMUX_SANDBOX_CREATED_ENV" > "$d/env" ) && printf '%s' "$4" > "$d/start.sh" || { rm -f "$d/env"; exit 125; }
"#;

/// (#3848) The start script's first lines: `dir`'s environment file loaded
/// into the shell, then removed, before anything runs; none there is
/// refused (125, naming it), since a failed `.` alone ends `sh` with 1.
fn load_created(dir: &Path) -> String {
    let file = sh_quote(&dir.join("env").to_string_lossy());
    format!("[ -f {file} ] || {{ echo \"seatbelt: no environment file \"{file} >&2; exit 125; }}\n. {file} && rm -f {file} || exit 125\n")
}

impl SandboxBackend for SeatbeltBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Seatbelt
    }

    fn default_path(&self) -> Option<&'static str> {
        Some(DEFAULT_PATH)
    }

    /// A mount is seen where it is on the host.
    fn place(&self, mount: &Mount) -> String {
        canonical(&mount.host).to_string_lossy().into_owned()
    }

    /// Under [`SYSTEM_READ`] and outside [`DENIED_READ`], both where it is
    /// and where its links lead ([`reads_as_given`], #3847).
    fn host_reads(&self, path: &Path) -> bool {
        reads_as_given(path, |p| SYSTEM_READ.iter().any(|s| p.starts_with(s)) && !DENIED_READ.iter().any(|s| p.starts_with(s)))
    }

    fn run(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: policy.name.clone() };
        let (dir, limits) = match Self::planned(policy) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
        let _ = std::fs::create_dir_all(state_root());
        let mut args = vec![
            dir.to_string_lossy().into_owned(),
            Self::profile(policy, &dir),
            Self::labels(policy),
            policy.workdir.clone().unwrap_or_default(),
        ];
        args.extend(limits);
        args.extend(Self::program(policy));
        let link = Self::link_step(policy, &dir);
        let mut cmd = Self::launcher_script(&format!("{PREPARE}{link}shift 3\n{}", launcher()), &args, &Self::launcher_environment(policy, &dir));
        if !policy.stdin {
            cmd.stdin(Stdio::null());
        }
        (cmd, handle)
    }

    fn create(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let _ = std::fs::create_dir_all(state_root());
        Self::create_command(policy)
    }

    fn start(&self, handle: &SandboxHandle) -> Command {
        let mut cmd = Self::on_dir_as(handle, r#"[ -f "$d/start.sh" ] || { echo "seatbelt: no created sandbox $d" >&2; exit 125; }
exec /bin/sh "$d/start.sh""#, &[], Self::launcher_script);
        cmd.stdin(Stdio::null());
        cmd
    }

    fn stop(&self, handle: &SandboxHandle, grace: std::time::Duration) -> Command {
        let script = format!(
            r#"{OURS} && [ -f "$d/pid" ] || exit 0
{SETTLE}
if {ALIVE}; then
  kill -TERM -- "-$pid" 2>/dev/null
  i=0; while kill -0 "$pid" 2>/dev/null && [ "$i" -lt "$(($2 * 10))" ]; do sleep 0.1; i=$((i + 1)); done
  kill -KILL -- "-$pid" 2>/dev/null
  g=$pid
{DRAIN}elif {UNDECIDED}; then exit 0
fi
{RM_DIR}; exit 0"#
        );
        Self::on_dir(handle, &script, &[grace.as_secs().to_string()])
    }

    fn kill(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &format!("{OURS} || exit 1\n{SETTLE}\n{ALIVE} || exit 1\nkill -KILL -- \"-$pid\" || exit 1\ng=$pid\n{DRAIN}{RM_DIR}"), &[])
    }

    fn remove(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &remove_script(), &[])
    }

    /// Every sandbox under [`state_root`], each as an `N<TAB>name<TAB>state`
    /// line (`running`, `exited` or `created`) and its labels as
    /// `L<TAB>key=value` lines; [`parse_list`](SandboxBackend::parse_list)
    /// filters by the query.
    fn list(&self, _query: &Query) -> Command {
        Self::script(&list_script(), &[canonical(&state_root()).to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())])
    }

    fn parse_list(&self, query: &Query, listing: &str) -> Vec<Listed> {
        parse_listing(BackendKind::Seatbelt, query, listing)
    }
}

/// The sandboxes in a listing of `N<TAB>name<TAB>state` and `L<TAB>key=value`
/// lines (what a host-process backend's `list` prints) that `query` asks
/// for, as `kind`'s handles. Seatbelt's and Landlock's share it.
pub(crate) fn parse_listing(kind: BackendKind, query: &Query, listing: &str) -> Vec<Listed> {
    // Each sandbox: its name, whether it runs, and its labels.
    type Found = (String, bool, Vec<(String, String)>);
    let mut found: Vec<Found> = Vec::new();
    for line in listing.lines() {
        if let Some(rest) = line.strip_prefix("N\t") {
            let (name, state) = rest.split_once('\t').unwrap_or((rest, ""));
            found.push((name.to_string(), state == "running", Vec::new()));
        } else if let (Some(kv), Some(last)) = (line.strip_prefix("L\t"), found.last_mut()) {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            last.2.push((k.to_string(), v.to_string()));
        }
    }
    found
        .into_iter()
        .filter(|(_, running, _)| *running || query.stopped_too)
        .filter(|(name, _, labels)| match &query.having {
            Having::Label(key) => labels.iter().any(|(k, _)| k == key),
            Having::NamePrefix(prefix) => name.starts_with(prefix.as_str()),
            Having::Name(exact) => name == exact,
        })
        .map(|(name, _, labels)| Listed {
            handle: SandboxHandle { backend: kind, id: name },
            labels: query.read.iter().map(|key| labels.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())).collect(),
        })
        .collect()
}

#[cfg(test)]
#[path = "seatbelt_limits_tests.rs"]
mod limits_tests;

#[cfg(test)]
#[path = "seatbelt_reach_tests.rs"]
mod reach_tests;

#[cfg(test)]
#[path = "seatbelt_server_tests.rs"]
mod server_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn policy(mounts: Vec<Mount>, network: Network) -> SandboxPolicy {
        SandboxPolicy {
            name: "darkmux-dispatch-1".into(),
            image: "unused".into(),
            network,
            limits: Default::default(),
            labels: vec![("darkmux.host.pid".into(), "7".into())],
            mounts,
            ports: Vec::new(),
            stdin: false,
            host_services: Vec::new(),
            refused_ports: Vec::new(),
            host_alias: None,
            user: None,
            env: vec![("A".into(), "1".into())],
            workdir: None,
            entrypoint: Some("/bin/echo".into()),
            command: vec!["hi".into()],
            local_server: false,
        }
    }

    fn mount(host: &str, access: Access) -> Mount {
        Mount { host: host.into(), at: "/workspace".into(), access }
    }

    /// A read-only mount after a read-write one denies writes beneath it,
    /// in order, and the default network's bind rule is the one written
    /// (which, #3559, Seatbelt applies to every local address: the
    /// conformance suite's `a_server_on_every_address_reaches_only_what_the_backend_allows`
    /// records what it really allows).
    #[test]
    fn the_profile_layers_mounts_in_order_and_writes_the_bind_rule() {
        let p = SeatbeltBackend::profile(
            &policy(vec![mount("/nonexistent-ws", Access::ReadWrite), mount("/nonexistent-ws/.git", Access::ReadOnly)], Network::Default),
            Path::new("/nonexistent-state/s"),
        );
        let rw = p.find("(allow file-read* file-write* (subpath \"/nonexistent-ws\"))").expect(&p);
        let ro = p.find("(deny file-write* (subpath \"/nonexistent-ws/.git\"))").expect(&p);
        assert!(rw < ro, "the read-only mount comes after the read-write one: {p}");
        assert!(p.starts_with("(version 1)\n(deny default)\n"), "{p}");
        assert!(p.contains("(deny network-bind)\n(allow network-bind (local ip \"localhost:*\"))"), "{p}");
        assert!(!p.contains("(allow mach-lookup)") && !p.contains("com.apple.pasteboard.1"), "the clipboard and the keychain are out of reach (#3845): {p}");
        assert!(p.contains("(deny file-read* file-write* (regex #\"^/dev/ttys\"))"), "no other terminal: {p}");
        assert!(!p.contains("(subpath \"/opt/homebrew\")"), "not all of Homebrew, its var included: {p}");
        assert!(!p.contains("/Users"), "no home is readable: {p}");
    }

    /// (#3112, #3559) A policy naming ports may bind only those numbers;
    /// one naming none, any. The address cannot be held either way.
    #[test]
    fn named_ports_are_the_only_ones_the_profile_lets_bind() {
        let mut p = policy(Vec::new(), Network::Default);
        p.ports = vec![4100, 4200];
        let named = SeatbeltBackend::profile(&p, Path::new("/s"));
        assert!(named.contains("(deny network-bind)\n(allow network-bind (local ip \"localhost:4100\") (local ip \"localhost:4200\"))\n"), "{named}");
        // (#3112 review) A listen with no bind gets an ephemeral port the
        // bind rule never sees: inbound is held to the named ports too.
        assert!(named.contains("(deny network-inbound)\n(allow network-inbound (local ip \"localhost:4100\") (local ip \"localhost:4200\"))\n"), "{named}");
        assert!(!named.contains("(local ip \"localhost:*\")"), "{named}");
        let any = SeatbeltBackend::profile(&policy(Vec::new(), Network::Default), Path::new("/s"));
        assert!(any.contains("(allow network-bind (local ip \"localhost:*\"))"), "{any}");
        assert!(!any.contains("network-inbound"), "no ports named, inbound as it was: {any}");
    }

    /// Which of this host's services the default network reaches: with
    /// ports named, IPv4 to this machine and all of IPv6 are refused but
    /// those and the given ones; with none named, the ports this host
    /// listens on are (IPv4 to this machine, IPv6 to any address), but the
    /// given ones, and when its listeners cannot be read, it is held as one
    /// naming ports. No rule says `remote ip` (it stops matching IPv4 next
    /// to an `ip6` one). No network has no such rule (it has no network).
    #[test]
    fn the_default_network_refuses_this_hosts_services_it_was_not_given() {
        let deny_all = "(deny network-outbound (remote ip4 \"localhost:*\") (remote ip6 \"*:*\"))\n";
        let mut preview = policy(Vec::new(), Network::Default);
        (preview.ports, preview.host_services) = (vec![4200, 4100], vec![1234]);
        let read = std::cell::Cell::new(false);
        let named = SeatbeltBackend::profile_with(&preview, Path::new("/s"), || {
            read.set(true);
            Some(vec![8799])
        });
        assert!(!read.get(), "a policy naming ports needs no listing");
        let allow = "(allow network-outbound (remote ip4 \"localhost:1234\") (remote ip6 \"localhost:1234\") (remote ip4 \"localhost:4100\") (remote ip6 \"localhost:4100\") (remote ip4 \"localhost:4200\") (remote ip6 \"localhost:4200\"))\n";
        assert!(named.ends_with(&format!("{deny_all}{allow}")), "{named}");
        let mut dispatch = policy(Vec::new(), Network::Default);
        dispatch.host_services = vec![1234];
        let held = SeatbeltBackend::profile_with(&dispatch, Path::new("/s"), || Some(vec![1234, 6379, 8799]));
        let refused = "(deny network-outbound (remote ip4 \"localhost:6379\") (remote ip4 \"localhost:8799\") (remote ip6 \"*:6379\") (remote ip6 \"*:8799\"))\n";
        assert!(held.ends_with(refused), "{held}");
        assert!(!held.contains("localhost:*\") (remote ip6"), "its own servers on any other port stay reachable: {held}");
        dispatch.refused_ports = vec![8765, 1234, 6379];
        let always = SeatbeltBackend::profile_with(&dispatch, Path::new("/s"), || Some(vec![6379]));
        assert!(always.ends_with("(deny network-outbound (remote ip4 \"localhost:6379\") (remote ip4 \"localhost:8765\") (remote ip6 \"*:6379\") (remote ip6 \"*:8765\"))\n"), "refused before it listens, never a given one: {always}");
        dispatch.refused_ports.clear();
        let only_given = SeatbeltBackend::profile_with(&dispatch, Path::new("/s"), || Some(vec![1234]));
        assert!(!only_given.contains("(remote ip"), "{only_given}");
        let unread = SeatbeltBackend::profile_with(&dispatch, Path::new("/s"), || None);
        assert!(unread.ends_with(&format!("{deny_all}(allow network-outbound (remote ip4 \"localhost:1234\") (remote ip6 \"localhost:1234\"))\n")), "{unread}");
        dispatch.host_services.clear();
        let nothing_given = SeatbeltBackend::profile_with(&dispatch, Path::new("/s"), || None);
        assert!(nothing_given.ends_with(deny_all), "{nothing_given}");
        for p in [&named, &held, &unread] {
            assert!(!p.contains("(remote ip \""), "`remote ip` stops matching IPv4 next to `ip6`: {p}");
        }
        let none = SeatbeltBackend::profile_with(&policy(Vec::new(), Network::None), Path::new("/s"), || Some(vec![8799]));
        assert!(!none.contains("network"), "{none}");
    }

    /// No network allows no network rule at all, the host's loopback
    /// included; the default network reaches no unix socket but the
    /// resolver's.
    #[test]
    fn no_network_allows_nothing_and_the_default_no_unix_socket() {
        let none = SeatbeltBackend::profile(&policy(Vec::new(), Network::None), Path::new("/s"));
        assert!(!none.contains("network"), "{none}");
        let default = SeatbeltBackend::profile(&policy(Vec::new(), Network::Default), Path::new("/s"));
        assert!(default.contains("(deny network-outbound (remote unix-socket))\n(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))"), "{default}");
    }

    /// (#3738) The read-write mount's root and the directories between it
    /// and a read-only mount nested in it are fixed in place, as is a
    /// read-write mount nested in a read-only one; none above the
    /// read-write one, and none without a read-only mount in it.
    #[test]
    fn a_read_only_mount_pins_the_read_write_mount_it_is_in_and_the_directories_between() {
        let p = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/a/b/.git", Access::ReadOnly)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&p), [PathBuf::from("/nx/ws"), PathBuf::from("/nx/ws/a"), PathBuf::from("/nx/ws/a/b")]);
        let shallow = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/.git", Access::ReadOnly)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&shallow), [PathBuf::from("/nx/ws")]);
        let nested = policy(vec![mount("/nx", Access::ReadWrite), mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/.git", Access::ReadOnly)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&nested), [PathBuf::from("/nx"), PathBuf::from("/nx/ws")]);
        let apart = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/wsx/.git", Access::ReadOnly), mount("/nx/ws", Access::ReadOnly)], Network::None);
        assert!(SeatbeltBackend::pinned_ancestors(&apart).is_empty(), "a sibling sharing a prefix, or the mount itself, pins nothing");
        let none = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/out", Access::ReadWrite)], Network::None);
        assert!(SeatbeltBackend::pinned_ancestors(&none).is_empty());
    }

    /// (#3738 review) A read-write mount nested in a read-only one is fixed
    /// in place, or moving it out takes an entry from the read-only mount.
    #[test]
    fn a_read_write_mount_inside_a_read_only_one_is_pinned() {
        let p = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/a", Access::ReadOnly), mount("/nx/ws/a/b", Access::ReadWrite)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&p), [PathBuf::from("/nx/ws"), PathBuf::from("/nx/ws/a/b")]);
        let alone = policy(vec![mount("/nx/ro", Access::ReadOnly), mount("/nx/ro/rw", Access::ReadWrite)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&alone), [PathBuf::from("/nx/ro/rw")]);
    }

    /// (#3738 review) The profile does not depend on the order the policy
    /// lists its mounts in: a deeper mount's rule comes after a shallower
    /// one's (so it wins, as a nested mount does), and at the same path the
    /// read-only one wins.
    #[test]
    fn the_profile_layers_mounts_by_depth_whatever_their_order() {
        let render = |mounts: Vec<Mount>| SeatbeltBackend::profile(&policy(mounts, Network::None), Path::new("/nonexistent-state/s"));
        let (ws, git) = (mount("/nonexistent-ws", Access::ReadWrite), mount("/nonexistent-ws/.git", Access::ReadOnly));
        let listed = render(vec![ws.clone(), git.clone()]);
        assert_eq!(render(vec![git, ws]), listed, "a read-only mount listed first is still read only");
        let rw = listed.find("(allow file-read* file-write* (subpath \"/nonexistent-ws\"))").expect(&listed);
        let ro = listed.find("(deny file-write* (subpath \"/nonexistent-ws/.git\"))").expect(&listed);
        assert!(rw < ro, "{listed}");
        let three = vec![mount("/nonexistent-ws", Access::ReadWrite), mount("/nonexistent-ws/a", Access::ReadOnly), mount("/nonexistent-ws/a/b", Access::ReadWrite)];
        let forward = render(three.clone());
        assert_eq!(render(three.into_iter().rev().collect()), forward);
        let ro = forward.find("(deny file-write* (subpath \"/nonexistent-ws/a\"))").expect(&forward);
        let inner = forward.find("(allow file-read* file-write* (subpath \"/nonexistent-ws/a/b\"))").expect(&forward);
        assert!(ro < inner, "the read-write mount inside the read-only one stays writable: {forward}");
        let tie = |first: Access, second: Access| render(vec![mount("/nonexistent-ws", first), mount("/nonexistent-ws", second)]);
        let (a, b) = (tie(Access::ReadWrite, Access::ReadOnly), tie(Access::ReadOnly, Access::ReadWrite));
        assert_eq!(a, b);
        assert!(a.find("(allow file-read* file-write* (subpath \"/nonexistent-ws\"))") < a.find("(deny file-write* (subpath \"/nonexistent-ws\"))"), "{a}");
    }

    /// (#3738) The profile pins the read-write root as a literal against
    /// being unlinked or renamed only (never a subpath, which would freeze
    /// its contents, nor every write, which refuses its own times, mode and
    /// extended attributes), after its allow.
    #[test]
    fn the_profile_pins_the_read_write_root_against_moving_only() {
        let p = SeatbeltBackend::profile(
            &policy(vec![mount("/nonexistent-ws", Access::ReadWrite), mount("/nonexistent-ws/.git", Access::ReadOnly)], Network::None),
            Path::new("/nonexistent-state/s"),
        );
        let rw = p.find("(allow file-read* file-write* (subpath \"/nonexistent-ws\"))").expect(&p);
        let pin = p.find("(deny file-write-unlink (literal \"/nonexistent-ws\"))").expect(&p);
        assert!(rw < pin, "the pin comes after the read-write allow: {p}");
        assert!(!p.contains("(deny file-write* (literal \"/nonexistent-ws\"))"), "{p}");
        assert!(!p.contains("(deny file-write* (subpath \"/nonexistent-ws\"))"), "{p}");
    }

    /// A kill finds a sandbox only by its launcher's own pid and start
    /// time: a recorded pid now held by another process (reused, or another
    /// sandbox's launcher) is not killed.
    #[test]
    fn a_kill_never_signals_a_process_that_reused_the_pid() {
        let root = tempfile::TempDir::new().unwrap();
        let d = root.path().join("darkmux-pr-1");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("profile.sb"), "(version 1)").unwrap();
        let mut other = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        std::fs::write(d.join("pid"), other.id().to_string()).unwrap();
        std::fs::write(d.join("started"), "Thu Jan  1 00:00:00 1970\n").unwrap();
        let kill = Command::new(SH).arg("-c").arg(format!("d=$1\n{OURS} && {ALIVE} || exit 1\nkill -KILL -- \"$pid\"")).arg("sh").arg(&d).status().unwrap();
        let survived = other.try_wait().unwrap().is_none();
        let _ = other.kill();
        let _ = other.wait();
        assert!(!kill.success(), "a kill claimed a process it did not start");
        assert!(survived, "a kill signaled a process that reused the pid");
    }

    /// (#3112) What a sandbox reads with no mount: the OS and the system
    /// toolchain (Homebrew's programs), never a home, never Homebrew's or
    /// `/usr/local`'s data; a path is judged where it is and where its links
    /// lead.
    #[test]
    fn it_reads_the_system_and_never_a_home() {
        for yes in ["/usr/bin/env", "/bin/sh", "/opt/homebrew/bin", "/opt/homebrew/Cellar/node", "/usr/local/bin"] {
            assert!(SeatbeltBackend.host_reads(Path::new(yes)), "{yes}");
        }
        for no in ["/Users/someone/.nvm/versions/node/v24/bin", "/opt/homebrew/var", "/opt/homebrew", "/usr/local/var/db", "/usr/local/etc", "/opt/local/bin", "/"] {
            assert!(!SeatbeltBackend.host_reads(Path::new(no)), "{no}");
        }
        let home = tempfile::TempDir::new().unwrap();
        let link = home.path().join("to-usr");
        std::os::unix::fs::symlink("/usr/bin", &link).unwrap();
        // (#3847) A sandbox reads a link only where the link itself is.
        assert!(!SeatbeltBackend.host_reads(&link), "a home's link into the system is in the home");
        assert!(SeatbeltBackend.host_reads(&canonical(&link)), "where it leads is read");
        assert!(!crate::DockerBackend.host_reads(Path::new("/usr/bin")), "a container reads only its image and mounts");
    }

    /// The launcher records a start, and `ALIVE` reads one, with the same
    /// reader and prefix `host_leaders` compares against.
    #[test]
    fn a_start_is_recorded_and_read_by_the_one_reader() {
        let reader = STARTED_READER.join(" ");
        assert!(LAUNCH.contains(&format!("st=$({reader} -p $$)")) && LAUNCH.contains(&format!("'{STARTED_PREFIX}%s\\n'")), "{LAUNCH}");
        assert!(ALIVE.contains(&format!("\"{STARTED_PREFIX}$({reader} -p \"$pid\" 2>/dev/null)\"")), "{ALIVE}");
    }

    /// Runs `p` under a state root of its own until its launcher has
    /// recorded its start; the launcher, its directory and the root (kept
    /// alive by the caller), with [`STATE_DIR_ENV`] pointing at it until
    /// [`StateRoot`] drops.
    fn running(mut p: SandboxPolicy, name: &str) -> (std::process::Child, PathBuf, StateRoot) {
        let root = StateRoot::new();
        p.name = name.into();
        let (mut cmd, _) = SeatbeltBackend.run(&p);
        let child = cmd.spawn().unwrap();
        let d = canonical(root.0.path()).join(name);
        for _ in 0..300 {
            if std::fs::read_to_string(d.join("started")).is_ok_and(|s| !s.trim().is_empty()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        (child, d, root)
    }

    /// A temporary [`STATE_DIR_ENV`], restored on drop.
    struct StateRoot(tempfile::TempDir, Option<std::ffi::OsString>);

    impl StateRoot {
        fn new() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let prev = std::env::var_os(STATE_DIR_ENV);
            unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
            StateRoot(root, prev)
        }
    }

    impl Drop for StateRoot {
        fn drop(&mut self) {
            unsafe {
                match self.1.take() {
                    Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                    None => std::env::remove_var(STATE_DIR_ENV),
                }
            }
        }
    }

    /// A process's start as `ps -o lstart=` prints it under `env`, the way
    /// a launcher before the `utc:` form recorded it in its policy's
    /// environment.
    fn lstart_under(pid: u32, env: &[(&str, &str)]) -> String {
        let out = Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).env_clear().envs(env.iter().copied()).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string()
    }

    /// A sandbox left running by a launcher that recorded its start the
    /// older way (no `utc:` prefix, in its policy's time zone) is never
    /// taken for gone: when its record cannot be compared, remove and stop
    /// leave its directory and its processes alone, and the listing says
    /// running. When its record does compare (written with no time zone),
    /// remove ends it as before.
    #[test]
    #[serial_test::serial]
    fn a_sandbox_with_an_older_start_record_is_never_taken_for_gone() {
        if !SeatbeltBackend::available() {
            return;
        }
        let mut p = policy(Vec::new(), Network::None);
        p.entrypoint = Some("/bin/sleep".into());
        p.command = vec!["20".into()];
        let (mut child, d, root) = running(p.clone(), "darkmux-older-record");
        let pid: u32 = std::fs::read_to_string(d.join("pid")).unwrap().trim().parse().unwrap();
        std::fs::write(d.join("started"), format!("{}\n", lstart_under(pid, &[("TZ", "Pacific/Kiritimati"), ("PATH", DEFAULT_PATH)]))).unwrap();
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: "darkmux-older-record".into() };
        let removed = SeatbeltBackend.remove(&handle).status().unwrap();
        let stopped = SeatbeltBackend.stop(&handle, Duration::from_secs(1)).status().unwrap();
        let listing = String::from_utf8_lossy(&SeatbeltBackend.list(&Query::labeled("darkmux.host.pid")).output().unwrap().stdout).into_owned();
        let launchers = crate::host_leaders::host_sandbox_launchers();
        let undecided = undecided_sandboxes();
        let (kept, alive) = (d.is_dir(), child.try_wait().unwrap().is_none());
        let _ = std::fs::write(d.join("started"), format!("{}\n", lstart_under(pid, &[("PATH", DEFAULT_PATH)])));
        let ended = SeatbeltBackend.remove(&handle).status().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let gone = child.try_wait().unwrap().is_some();
        let _ = Command::new("/bin/kill").args(["-KILL", &format!("-{pid}")]).status();
        let _ = child.wait();
        drop(root);
        assert!(removed.success() && stopped.success());
        assert!(kept && alive, "remove or stop took a live sandbox for gone (dir kept {kept}, alive {alive})");
        assert!(listing.contains("N\tdarkmux-older-record\tundecided"), "{listing}");
        assert_eq!(undecided.iter().map(|u| (u.name.as_str(), u.pid)).collect::<Vec<_>>(), [("darkmux-older-record", Some(pid))]);
        assert!(!parse_listing(BackendKind::Seatbelt, &Query { stopped_too: false, ..Query::labeled("darkmux.host.pid") }, &listing).iter().any(|l| l.handle.id == "darkmux-older-record"), "never listed as running: nothing tries to kill it");
        assert_eq!(launchers, Some(vec![pid]));
        assert!(ended.success() && gone && !d.exists(), "a record that compares is still ended by remove");
    }

    /// A planned sandbox's launcher runs with only `PATH` and the carried
    /// variables, and [`SeatbeltBackend::program_environment`] reads back
    /// exactly the policy's environment the program is given, in order.
    #[test]
    fn the_program_environment_is_the_policys_carried_through_the_launcher() {
        let mut p = policy(Vec::new(), Network::None);
        p.env = vec![("A".into(), "1=2".into()), ("PATH".into(), "/p".into()), ("BASH_FUNC_x%%".into(), "() { :; }".into()), ("".into(), "dropped".into())];
        let (cmd, _) = SeatbeltBackend.run(&p);
        let launcher: Vec<String> = cmd.get_envs().map(|(k, _)| k.to_string_lossy().into_owned()).collect();
        assert!(launcher.iter().all(|k| k == "PATH" || k.starts_with(CARRIED)), "{launcher:?}");
        let tmp = canonical(&state_root().join("darkmux-dispatch-1/tmp")).to_string_lossy().into_owned();
        assert_eq!(
            SeatbeltBackend::program_environment(&cmd),
            [("A", "1=2"), ("PATH", "/p"), ("BASH_FUNC_x%%", "() { :; }"), ("HOME", tmp.as_str()), ("TMPDIR", tmp.as_str())]
                .map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    /// A variable the policy names twice is carried once, its last value
    /// (a preview's recipe naming `PATH` after the toolchain's), in the
    /// place of its last naming.
    #[test]
    fn a_variable_named_twice_is_carried_once_with_its_last_value() {
        let mut p = policy(Vec::new(), Network::None);
        p.env = vec![("PATH".into(), "/toolchain".into()), ("A".into(), "1".into()), ("PATH".into(), "/recipe".into())];
        let (cmd, _) = SeatbeltBackend.run(&p);
        let tmp = canonical(&state_root().join("darkmux-dispatch-1/tmp")).to_string_lossy().into_owned();
        assert_eq!(
            SeatbeltBackend::program_environment(&cmd),
            [("A", "1"), ("PATH", "/recipe"), ("HOME", tmp.as_str()), ("TMPDIR", tmp.as_str())].map(|(k, v)| (k.to_string(), v.to_string()))
        );
    }

    /// Run after run, the program gets the last value of a variable the
    /// policy names twice, never one picked by chance.
    #[test]
    #[serial_test::serial]
    fn a_program_always_gets_the_last_value_of_a_variable_named_twice() {
        if !SeatbeltBackend::available() {
            return;
        }
        let mut seen = Vec::new();
        for n in 0..8 {
            let mut p = policy(Vec::new(), Network::None);
            p.env = vec![("PATH".into(), "/toolchain/bin:/usr/bin:/bin".into()), ("PATH".into(), "/recipe/bin:/usr/bin:/bin".into())];
            p.entrypoint = Some("/bin/sh".into());
            p.command = vec!["-c".into(), "printf %s \"$PATH\" > \"$TMPDIR/path\"; exec /bin/sleep 3".into()];
            let (mut child, d, root) = running(p, &format!("darkmux-twice-{n}"));
            let mut path = String::new();
            for _ in 0..200 {
                path = std::fs::read_to_string(d.join("tmp/path")).unwrap_or_default();
                if !path.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = SeatbeltBackend.remove(&SandboxHandle { backend: BackendKind::Seatbelt, id: format!("darkmux-twice-{n}") }).status();
            let _ = child.wait();
            drop(root);
            seen.push(path);
        }
        assert!(seen.iter().all(|p| p == "/recipe/bin:/usr/bin:/bin"), "{seen:?}");
    }

    /// A listing's `undecided` rows are named, and nothing else; the remedy
    /// names the sandbox, the pid to look at and the one command that
    /// removes its record, never a kill.
    #[test]
    fn an_undecided_sandbox_is_named_with_a_remedy_that_kills_nothing() {
        let listing = "N\tdarkmux-a\trunning\nL\tk=v\nN\tdarkmux-b\tundecided\nN\tdarkmux-c\texited\nN\tdarkmux-d\tundecided\n";
        assert_eq!(undecided_in(listing), ["darkmux-b", "darkmux-d"]);
        let u = Undecided { name: "darkmux-b".into(), dir: PathBuf::from("/s/darkmux b"), pid: Some(4242) };
        let remedy = u.remedy();
        assert!(remedy.contains("`darkmux-b`") && remedy.contains("ps -o pid,lstart,command -p 4242"), "{remedy}");
        assert!(remedy.ends_with("rm -rf '/s/darkmux b'"), "{remedy}");
        assert!(!remedy.contains("kill"), "{remedy}");
        let unread = Undecided { pid: None, ..u };
        assert!(unread.remedy().contains("its recorded pid") && !unread.remedy().contains("ps -o"), "{}", unread.remedy());
    }

    /// The carry sets the carried variables in the order carried, by
    /// number (the tenth after the ninth), so a later one always wins.
    #[cfg(unix)]
    #[test]
    fn the_carry_sets_variables_in_the_order_carried() {
        let mut cmd = Command::new("/usr/bin/perl");
        cmd.args(["-e", CARRY, "/usr/bin/env"]).env_clear();
        for n in 0..12 {
            cmd.env(format!("{CARRIED}{n}"), format!("P={n}"));
        }
        let out = String::from_utf8_lossy(&cmd.output().unwrap().stdout).into_owned();
        assert_eq!(out.lines().collect::<Vec<_>>(), ["P=11"], "{out}");
    }

    /// A stop that lands while a launcher has recorded its pid but not yet
    /// its start waits for the start and stops it, never leaving it to run.
    #[test]
    #[serial_test::serial]
    fn a_stop_between_the_pid_and_the_start_record_still_stops_the_sandbox() {
        if !SeatbeltBackend::available() {
            return;
        }
        let root = StateRoot::new();
        let d = canonical(root.0.path()).join("darkmux-starting");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("profile.sb"), "(version 1)").unwrap();
        let mut launcher = Command::new("/bin/sleep");
        launcher.arg("30");
        std::os::unix::process::CommandExt::process_group(&mut launcher, 0);
        let mut launcher = launcher.spawn().unwrap();
        let pid = launcher.id().to_string();
        std::fs::write(d.join("pid"), format!("{pid}\n")).unwrap();
        let record = Command::new(STARTED_READER[0]).args(&STARTED_READER[1..]).args(["-p", &pid]).output().unwrap();
        let record = format!("{STARTED_PREFIX}{}\n", String::from_utf8_lossy(&record.stdout).trim_end_matches('\n'));
        let late = d.join("started");
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(late, record).unwrap();
        });
        let stopped = SeatbeltBackend.stop(&SandboxHandle { backend: BackendKind::Seatbelt, id: "darkmux-starting".into() }, Duration::from_secs(1)).status().unwrap();
        writer.join().unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let ended = launcher.try_wait().unwrap().is_some();
        let _ = launcher.kill();
        let _ = launcher.wait();
        assert!(stopped.success());
        assert!(ended && !d.exists(), "the stop left the starting sandbox to run (ended {ended}, dir left {})", d.exists());
    }

    /// A policy's environment reaches the program and nothing the launcher
    /// does: functions exported to the shell (`BASH_FUNC_*`) cannot forge
    /// its pid or its start record.
    #[test]
    #[serial_test::serial]
    fn a_policys_environment_cannot_forge_the_launchers_record() {
        if !SeatbeltBackend::available() {
            return;
        }
        let mut p = policy(Vec::new(), Network::None);
        p.env = vec![
            ("A".into(), "seen".into()),
            ("BASH_FUNC_echo%%".into(), "() { builtin echo 4242; }".into()),
            ("BASH_FUNC_printf%%".into(), "() { builtin printf 'utc:forged\\n'; }".into()),
            ("SHELLOPTS".into(), "xtrace".into()),
            ("PS4".into(), "$(builtin echo 4242 > \"$d/pid\")".into()),
        ];
        p.entrypoint = Some("/bin/sh".into());
        p.command = vec!["-c".into(), "/usr/bin/printenv A > \"$TMPDIR/a\"; exec /bin/sleep 3".into()];
        let (mut child, d, root) = running(p, "darkmux-env-forge");
        std::thread::sleep(Duration::from_millis(300));
        let pid = std::fs::read_to_string(d.join("pid")).unwrap_or_default();
        let started = std::fs::read_to_string(d.join("started")).unwrap_or_default();
        let seen = std::fs::read_to_string(d.join("tmp/a")).unwrap_or_default();
        let real = Command::new(STARTED_READER[0]).args(&STARTED_READER[1..]).args(["-p", &child.id().to_string()]).output().unwrap();
        let _ = child.kill();
        let _ = child.wait();
        drop(root);
        assert_eq!(pid.trim(), child.id().to_string(), "the launcher's own pid");
        assert_eq!(started.trim(), format!("{STARTED_PREFIX}{}", String::from_utf8_lossy(&real.stdout).trim()), "the launcher's own start");
        assert_eq!(seen.trim(), "seen", "the program still gets the policy's environment");
    }

    /// A running sandbox whose policy sets `TZ` and a locale is still the
    /// running sandbox its directory records: its listing says running, and
    /// its launcher is among the host's sandbox launchers. Its start is
    /// recorded and read in one fixed environment, whatever the policy's.
    #[test]
    #[serial_test::serial]
    fn a_policys_time_zone_and_locale_never_make_a_running_sandbox_look_gone() {
        if !SeatbeltBackend::available() {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let mut p = policy(Vec::new(), Network::None);
        p.name = "darkmux-tz-test".into();
        p.env = vec![("TZ".into(), "Pacific/Kiritimati".into()), ("LANG".into(), "fr_FR.UTF-8".into()), ("LC_ALL".into(), "fr_FR.UTF-8".into())];
        p.entrypoint = Some("/bin/sleep".into());
        p.command = vec!["5".into()];
        let (mut cmd, _) = SeatbeltBackend.run(&p);
        let mut child = cmd.spawn().unwrap();
        let d = canonical(root.path()).join("darkmux-tz-test");
        for _ in 0..200 {
            if std::fs::read_to_string(d.join("started")).is_ok_and(|s| !s.trim().is_empty()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let listing = SeatbeltBackend.list(&Query::labeled("darkmux.host.pid")).output().unwrap();
        let launchers = crate::host_leaders::host_sandbox_launchers();
        let pid: Option<u32> = std::fs::read_to_string(d.join("pid")).ok().and_then(|s| s.trim().parse().ok());
        let _ = SeatbeltBackend.remove(&SandboxHandle { backend: BackendKind::Seatbelt, id: "darkmux-tz-test".into() }).status();
        let _ = child.kill();
        let _ = child.wait();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
        assert!(listing.contains("N\tdarkmux-tz-test\trunning"), "{listing}");
        assert_eq!(launchers, Some(vec![pid.expect("the launcher recorded its pid")]));
    }

    /// (#3112 review, MAJOR D) A launcher that ends at once (its working
    /// folder missing) leaves no guard behind: twenty such launches, then no
    /// process naming their sandboxes is left.
    #[test]
    #[serial_test::serial]
    fn a_launcher_that_ends_at_once_leaves_no_guard() {
        if !SeatbeltBackend::available() {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        // Only this test's own guards count: another test's sandbox may be
        // ending at the same moment, its guard still draining it. A guard's
        // last argument is its launcher's pid.
        let mut launchers = std::collections::HashSet::new();
        for n in 0..20 {
            let mut p = policy(Vec::new(), Network::None);
            p.name = format!("darkmux-guard-test-{n}");
            p.workdir = Some("/nonexistent-darkmux-workdir".into());
            let (mut cmd, _) = SeatbeltBackend.run(&p);
            let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
            launchers.insert(child.id().to_string());
            let out = child.wait_with_output().unwrap();
            assert_eq!(out.status.code(), Some(125), "{}", String::from_utf8_lossy(&out.stderr));
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        // And the guard alone, under a parent that is gone before it starts:
        // it must not mistake launchd (its new parent) for its launcher.
        for _ in 0..5 {
            let child = Command::new(SH).arg("-c").arg(format!("{GUARD} \"$$\" </dev/null >/dev/null 2>&1 & exit 0")).spawn().unwrap();
            launchers.insert(child.id().to_string());
            child.wait_with_output().unwrap();
        }
        std::thread::sleep(Duration::from_millis(500));
        // A guard is a perl that moved itself to a group of its own; once its
        // launcher is gone, launchd (pid 1) is its parent.
        let ps = Command::new("/bin/ps").args(["-A", "-o", "pid=,ppid=,command="]).output().unwrap();
        let pids: Vec<String> = String::from_utf8_lossy(&ps.stdout)
            .lines()
            .filter(|l| l.contains("/usr/bin/perl -e setpgrp(0, 0); my $l = "))
            .filter(|l| l.split_whitespace().last().is_some_and(|pid| launchers.contains(pid)))
            .filter_map(|l| {
                let mut f = l.split_whitespace();
                let (pid, ppid) = (f.next()?, f.next()?);
                (ppid == "1").then(|| pid.to_string())
            })
            .collect();
        for pid in &pids {
            let _ = Command::new("/bin/kill").args(["-KILL", pid]).status();
        }
        assert!(pids.is_empty(), "guards left behind: {pids:?}");
    }

    /// (#3559 re-review) Remove, stop and kill sweep a whole session, so
    /// each is gated on the sandbox being alive and its launcher still the
    /// pid it recorded. A stale sandbox directory whose `pid` now names an
    /// unrelated session's leader (with a child in a process group of its
    /// own), and whose start time is not that process's, is removed by each
    /// without touching that session.
    #[test]
    #[serial_test::serial]
    fn a_stale_sandbox_never_ends_an_unrelated_session() {
        use std::io::BufRead;
        if !SeatbeltBackend::available() {
            return;
        }
        struct Session {
            leader: std::process::Child,
            child: String,
        }
        impl Drop for Session {
            fn drop(&mut self) {
                // The leader's group (its `sleep`), then the child that left it.
                for pid in [format!("-{}", self.leader.id()), self.child.clone()] {
                    let _ = Command::new("/bin/kill").args(["-KILL", "--", &pid]).status();
                }
                let _ = self.leader.wait();
            }
        }
        // An unrelated session: a leader, and a child in a group of its own.
        let session = || {
            let mut leader = Command::new(SH);
            leader.args(["-c", "/usr/bin/perl -e 'setpgrp(0, 0); sleep 60' & echo $!; sleep 60"]).stdout(Stdio::piped());
            darkmux_platform::in_a_session_of_its_own(&mut leader);
            let mut leader = leader.spawn().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(leader.stdout.take().unwrap()).read_line(&mut line).unwrap();
            Session { leader, child: line.trim().to_string() }
        };
        let alive = |pid: &str| Command::new("/bin/kill").args(["-0", pid]).status().is_ok_and(|s| s.success());
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: "darkmux-stale-b3559".into() };
        let d = canonical(root.path()).join(&handle.id);
        let stale = |lead: u32, record: &str| {
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("profile.sb"), "(version 1)").unwrap();
            std::fs::write(d.join("pid"), lead.to_string()).unwrap();
            std::fs::write(d.join("started"), format!("{record}\n")).unwrap();
        };
        let lifecycle: [(&str, &dyn Fn() -> Command); 3] = [
            ("remove", &|| SeatbeltBackend.remove(&handle)),
            ("stop", &|| SeatbeltBackend.stop(&handle, Duration::from_secs(1))),
            ("kill", &|| SeatbeltBackend.kill(&handle)),
        ];
        let (mut ended, mut kept) = (Vec::new(), Vec::new());
        // A record in today's form that is not the leader's start says the
        // pid was reused: remove and stop clear the directory. An older
        // launcher's record cannot say so, and leaves it.
        for record in ["utc:Thu Jan  1 00:00:00 1970", "Thu Jan  1 00:00:00 1970"] {
            for (what, command) in &lifecycle {
                let s = session();
                stale(s.leader.id(), record);
                let _ = command().output().unwrap();
                if !alive(&s.leader.id().to_string()) || !alive(&s.child) {
                    ended.push(*what);
                }
                if d.exists() && *what != "kill" && record.starts_with("utc:") {
                    kept.push(*what);
                }
                let _ = std::fs::remove_dir_all(&d);
            }
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        assert_eq!(ended, Vec::<&str>::new(), "an unrelated session was ended");
        assert_eq!(kept, Vec::<&str>::new(), "a reused pid's stale directory was kept");
    }

    /// A lifecycle command runs its script with `$d` the sandbox's
    /// directory under the state root and its extra arguments after it, on
    /// the backend's own PATH and nothing else of the caller's environment.
    /// A name that could leave the state root runs none of the script: it
    /// fails, naming the name. Plain `sh`, so it holds on every OS.
    #[test]
    #[serial_test::serial]
    fn a_lifecycle_command_runs_on_its_sandboxs_directory_or_refuses_the_name() {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let on = |id: &str, extra: &[String]| {
            let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: id.into() };
            SeatbeltBackend::on_dir(&handle, r#"printf '%s|%s|%s|%s' "$d" "$2" "$PATH" "${HOME-unset}""#, extra).output().unwrap()
        };
        let ran = on("darkmux-x.1", &["7".into()]);
        let refused = on("../escape", &[]);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        let dir = canonical(root.path()).join("darkmux-x.1");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), format!("{}|7|{DEFAULT_PATH}|unset", dir.display()));
        assert!(ran.status.success());
        assert_eq!(refused.status.code(), Some(125));
        assert!(refused.stdout.is_empty(), "the script ran for a refused name");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("not a sandbox name: ../escape"), "{refused:?}");
    }

    /// A quote or backslash in a path cannot end the SBPL string.
    #[test]
    fn a_path_cannot_break_out_of_its_string() {
        assert_eq!(quote(r#"/a"b\c"#), r#""/a\"b\\c""#);
    }

    /// A name that could leave the state directory is refused.
    #[test]
    fn a_name_that_leaves_the_state_dir_is_refused() {
        for bad in ["../x", "a/b", "", ".x", "-x"] {
            assert!(dir_of(bad).is_none(), "{bad}");
        }
        assert!(dir_of("darkmux-dispatch-a.b_c-1").is_some());
    }

    /// A listing keeps what the query asks for: running only unless stopped
    /// ones too, by label, literal prefix or exact name, with the labels it
    /// reads in order.
    #[test]
    fn a_listing_filters_by_the_query() {
        let listing = "N\tdarkmux-a.b\trunning\nL\tk=1\nL\tj=2\nN\tdarkmux-aXb\texited\nL\tk=3\nN\tother\tcreated\n";
        let q = |having, stopped_too| Query { having, stopped_too, read: vec!["j".into(), "k".into()] };
        let ids = |q: Query| SeatbeltBackend.parse_list(&q, listing).into_iter().map(|l| l.handle.id).collect::<Vec<_>>();
        assert_eq!(ids(q(Having::Label("k".into()), false)), ["darkmux-a.b"]);
        assert_eq!(ids(q(Having::Label("k".into()), true)), ["darkmux-a.b", "darkmux-aXb"]);
        assert_eq!(ids(q(Having::NamePrefix("darkmux-a.".into()), true)), ["darkmux-a.b"]);
        assert_eq!(ids(q(Having::Name("other".into()), true)), ["other"]);
        let first = &SeatbeltBackend.parse_list(&q(Having::Label("k".into()), false), listing)[0];
        assert_eq!(first.labels, [Some("2".to_string()), Some("1".to_string())]);
    }

    /// A directory under the state root that this backend did not write
    /// (the lab's workload trees once shared the default root's name) is
    /// never listed and never deleted by a remove.
    #[test]
    fn a_directory_it_did_not_write_is_never_listed_or_removed() {
        let root = tempfile::TempDir::new().unwrap();
        let (ours, theirs) = (root.path().join("darkmux-x"), root.path().join("quick-coding"));
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::write(ours.join("profile.sb"), "(version 1)").unwrap();
        std::fs::write(ours.join("labels"), "k=v\n").unwrap();
        std::fs::create_dir_all(theirs.join("src")).unwrap();
        let sh = |script: String, arg: &Path| Command::new(SH).arg("-c").arg(script).arg("sh").arg(arg).output().unwrap();
        let listed = String::from_utf8_lossy(&sh(list_script(), root.path()).stdout).into_owned();
        assert_eq!(listed, "N\tdarkmux-x\tcreated\nL\tk=v\n");
        sh(format!("d=$1\n{}", remove_script()), &theirs);
        assert!(theirs.join("src").is_dir(), "a remove deleted a directory it did not write");
        sh(format!("d=$1\n{}", remove_script()), &ours);
        assert!(!ours.exists(), "a remove left its own sandbox");
    }

    /// A start script quotes every argument, so a value holding a quote,
    /// a space or `$` reaches the program as itself.
    #[test]
    fn sh_quoting_keeps_an_argument_whole() {
        let out = Command::new(SH).arg("-c").arg(format!("printf '%s|' {}", sh_quote("a 'b' $HOME"))).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a 'b' $HOME|");
    }

    /// What a sandbox on the host under the default network reaches of this
    /// host's own services: `host_services` and its own servers, never
    /// another listener on this machine. Lines the probe script printed, one
    /// per probe that connected, run in the sandbox and (the control, which
    /// shows each probe can connect at all) outside it.
    fn reached(ports: Vec<u16>, host_services: Vec<u16>, own: u16, probes: &[Probe]) -> (Vec<String>, Vec<String>) {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        // Its own server on `own`, up before any probe runs, then each probe.
        let mut script = format!("/usr/bin/nc -lk 127.0.0.1 {own} >/dev/null 2>&1 &\ni=0; until /usr/bin/nc -z -G 1 127.0.0.1 {own} 2>/dev/null || [ $i -ge 50 ]; do sleep 0.1; i=$((i + 1)); done\n");
        script.push_str(&format!("/usr/bin/nc -z -G 2 127.0.0.1 {own} 2>/dev/null && echo own\n"));
        for (said, at, port) in probes {
            script.push_str(&format!("/usr/bin/nc -z -G 1 '{at}' {port} 2>/dev/null && echo '{said}'\n"));
        }
        script.push_str("kill %1 2>/dev/null; true\n");
        let mut p = policy(Vec::new(), Network::Default);
        p.name = format!("darkmux-loopback-test-{}-{own}", std::process::id());
        p.ports = ports;
        p.host_services = host_services;
        p.entrypoint = Some(SH.into());
        p.command = vec!["-c".into(), script.clone()];
        let (mut cmd, _) = SeatbeltBackend.run(&p);
        let out = cmd.output().unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let control = Command::new(SH).arg("-c").arg(&script).output().unwrap();
        let lines = |o: &[u8]| String::from_utf8_lossy(o).lines().map(str::to_string).collect();
        (lines(&out.stdout), lines(&control.stdout))
    }

    /// A port nothing on this host holds yet.
    fn a_free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    /// A probe: what the script prints when it connects, and where.
    type Probe = (String, String, u16);

    /// This host's own addresses beyond the loopback (its LAN and tailnet
    /// ones, each IPv6 one with its scope), from `ifconfig`.
    fn this_hosts_addresses() -> (Vec<String>, Vec<String>) {
        let out = Command::new("/sbin/ifconfig").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let of = |family: &str| -> Vec<String> {
            text.lines().filter_map(|l| l.split_whitespace().collect::<Vec<_>>().get(..2).filter(|f| f[0] == family).map(|f| f[1].to_string())).filter(|a| a != "127.0.0.1" && a != "::1" && a != "fe80::1%lo0").collect()
        };
        (of("inet"), of("inet6"))
    }

    /// This host's listeners the sandbox must not reach, at every address
    /// form that reaches each (127.0.0.1, `::1`, the IPv4-mapped forms of the
    /// loopback and of every IPv4 address of this host, `0.0.0.0`, `::`,
    /// `fe80::1%lo0`, every other address of this host and its name), and
    /// the one it is given: probes, with the listeners held open.
    fn host_listeners() -> (Vec<std::net::TcpListener>, u16, Vec<Probe>) {
        let bind = |at: &str| std::net::TcpListener::bind(at).unwrap();
        let port = |l: &std::net::TcpListener| l.local_addr().unwrap().port();
        let (given, v4, v6, any4) = (bind("127.0.0.1:0"), bind("127.0.0.1:0"), bind("[::1]:0"), bind("0.0.0.0:0"));
        let (given6, any6) = (bind(&format!("[::1]:{}", port(&given))), bind("[::]:0"));
        let probe = |said: &str, at: &str, l: &std::net::TcpListener| (said.to_string(), at.to_string(), port(l));
        let mut probes = vec![
            probe("given", "127.0.0.1", &given),
            probe("given6", "::1", &given6),
            probe("v4", "127.0.0.1", &v4),
            probe("mapped", "::ffff:127.0.0.1", &v4),
            probe("mapped-hex", "::ffff:7f00:1", &v4),
            probe("v6", "::1", &v6),
            probe("zero4", "0.0.0.0", &any4),
            probe("zero6", "::", &any6),
            probe("lo0-link-local", "fe80::1%lo0", &any6),
        ];
        let hostname = String::from_utf8_lossy(&Command::new("/bin/hostname").output().unwrap().stdout).trim().to_string();
        probes.push(probe("hostname", &hostname, &any4));
        let (inet, inet6) = this_hosts_addresses();
        for a in &inet {
            probes.push(probe(&format!("own4 {a}"), a, &any4));
            probes.push(probe(&format!("mapped-own4 {a}"), &format!("::ffff:{a}"), &any4));
        }
        probes.extend(inet6.iter().map(|a| probe(&format!("own6 {a}"), a, &any6)));
        let given_port = port(&given);
        (vec![given, given6, v4, v6, any4, any6], given_port, probes)
    }

    /// The probes the control reached that the sandbox must not: every one
    /// but `own` and `given` (on 127.0.0.1 and `::1`). The control reaching each fixed form (and at
    /// least one other IPv4 address of this host) shows the probes can
    /// connect at all.
    fn assert_only_own_and_given(sandboxed: &[String], control: &[String]) {
        for must in ["own", "given", "given6", "v4", "mapped", "mapped-hex", "v6", "zero4", "zero6", "lo0-link-local", "hostname"] {
            assert!(control.iter().any(|l| l == must), "the control never reached {must}: {control:?}");
        }
        assert!(control.iter().any(|l| l.starts_with("mapped-own4 ")), "no other IPv4 address of this host was probed: {control:?}");
        assert_eq!(sandboxed, ["own", "given", "given6"], "control reached {control:?}");
    }

    /// A dispatch's shape (no ports named, any bind): it reaches the host
    /// service it is given and its own server on a port it picked, never
    /// another service listening on this host's loopback.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_reaches_only_the_host_services_it_is_given_and_its_own() {
        if !SeatbeltBackend::available() {
            return;
        }
        let (_held, given, probes) = host_listeners();
        let (sandboxed, control) = reached(Vec::new(), vec![given], a_free_port(), &probes);
        assert_only_own_and_given(&sandboxed, &control);
    }

    /// A preview's shape (its ports named): it reaches its own ports and the
    /// host service it is given, never another service on this host.
    #[test]
    #[serial_test::serial]
    fn a_preview_reaches_only_its_ports_and_the_host_services_it_is_given() {
        if !SeatbeltBackend::available() {
            return;
        }
        let (_held, given, probes) = host_listeners();
        let own = a_free_port();
        let (sandboxed, control) = reached(vec![own], vec![given], own, &probes);
        assert_only_own_and_given(&sandboxed, &control);
    }

    /// A dispatch's shape: a port it is told to refuse is refused even when
    /// nothing listens on it as the sandbox is planned (a darkmux daemon
    /// started after the dispatch), at 127.0.0.1, `::1` and the IPv4-mapped
    /// loopback, unless it is given; a listener that also starts late on a
    /// port it is not told to refuse is reached (the probes ran after both
    /// were up).
    #[test]
    #[serial_test::serial]
    fn a_dispatch_never_reaches_a_refused_port_that_starts_listening_after_it_is_planned() {
        if !SeatbeltBackend::available() {
            return;
        }
        let (refused, given, late) = (a_free_port(), a_free_port(), a_free_port());
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let mut script = String::from("sleep 2\n");
        for (said, at, port) in [("refused", "127.0.0.1", refused), ("refused6", "::1", refused), ("refused-mapped", "::ffff:127.0.0.1", refused), ("given", "127.0.0.1", given), ("late", "127.0.0.1", late)] {
            script.push_str(&format!("/usr/bin/nc -z -G 1 '{at}' {port} 2>/dev/null && echo '{said}'\n"));
        }
        let mut p = policy(Vec::new(), Network::Default);
        p.name = format!("darkmux-late-listener-test-{}", std::process::id());
        (p.host_services, p.refused_ports) = (vec![given], vec![refused, given]);
        p.entrypoint = Some(SH.into());
        p.command = vec!["-c".into(), script.clone()];
        let (mut cmd, _) = SeatbeltBackend.run(&p);
        let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        // Every listener starts after the profile was built (at `run`).
        let bind = |at: String| std::net::TcpListener::bind(at).unwrap();
        let _up = [bind(format!("127.0.0.1:{refused}")), bind(format!("[::1]:{refused}")), bind(format!("127.0.0.1:{given}")), bind(format!("127.0.0.1:{late}"))];
        let out = child.wait_with_output().unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let control = Command::new(SH).arg("-c").arg(&script).output().unwrap();
        let lines = |o: &[u8]| String::from_utf8_lossy(o).lines().map(str::to_string).collect::<Vec<_>>();
        assert_eq!(lines(&control.stdout), ["refused", "refused6", "refused-mapped", "given", "late"], "the control reaches every listener");
        assert_eq!(lines(&out.stdout), ["given", "late"]);
    }
}
