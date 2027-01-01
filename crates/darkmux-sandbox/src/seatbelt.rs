//! The Seatbelt backend: a policy as a macOS `sandbox-exec` profile around a process on the host (#3553).
//! What it cannot hold that Docker does: #3643 #3559 #3640 #3565 #3864.

use crate::{Access, BackendKind, Having, Limits, Listed, Mount, Network, Query, SandboxBackend, SandboxHandle, SandboxPolicy};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub const SANDBOX_EXEC: &str = darkmux_platform::SANDBOX_EXEC;

const SH: &str = "/bin/sh";

pub(crate) const DEFAULT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Env override of [`state_root`], for tests.
pub const STATE_DIR_ENV: &str = "DARKMUX_SANDBOX_STATE_DIR";

/// Host paths every sandbox may read; never the user's home.
const SYSTEM_READ: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    // Of `/Library`, only what toolchains read (each entry measured or marked unmeasured): #3864.
    "/Library/Apple",
    "/Library/Developer/CommandLineTools",
    "/Library/Frameworks",
    "/Library/Java/JavaVirtualMachines",
    "/Library/Preferences/com.apple.dt.Xcode.plist",
    "/private/etc",
    "/private/var/db/timezone",
    // Which developer directory the `xcrun` shims use: #3913.
    "/private/var/db/xcode_select_link",
    "/private/var/select",
    "/dev",
    // Never Homebrew's `var` (databases' data) or the rest of its `etc`: #3553.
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

/// The only Mach services a sandbox may look up, each measured against the toolchains: #3864.
pub(crate) const ALLOWED_SERVICES: &[&str] = &[
    // User and group lookups (`getpwuid`): #3864.
    "com.apple.system.opendirectoryd.libinfo",
    // The user's trust agent: with the system's `com.apple.trustd` reachable, Go's TLS fails: #3864.
    "com.apple.trustd.agent",
];

/// Python `multiprocessing`'s names, the only measured user. They are the user's, not the sandbox's: #3864.
const IPC_SEMAPHORE_PREFIXES: &[&str] = &["/mp-"];
const IPC_SHARED_MEMORY_PREFIXES: &[&str] = &["/psm_"];

/// `$1` the directory, `$2` the profile, `$3` the labels; 125 (Docker's "could not make it") when the name is taken.
/// The profile first, so `remove` knows a directory whose prepare was killed: #3854.
pub(crate) const PREPARE: &str = r#"d=$1
why=$(LC_ALL=C mkdir -m 700 "$d" 2>&1) || { if [ -e "$d" ] || [ -L "$d" ]; then echo "seatbelt: sandbox $d exists"; else echo "seatbelt: could not make the sandbox's directory, $d: $why"; fi >&2; exit 125; }
printf '%s' "$2" > "$d/profile.sb" && mkdir -m 700 "$d/tmp" && printf '%s' "$3" > "$d/labels" || { rm -rf "$d"; exit 125; }
"#;

/// The attached launcher: records its pid, outlives the group's SIGTERM; its guard drains the group, then the session.
/// Why: #3563 (the guard), #3565 (the session sweep), #3643 (the shell's notice and the memory reason).
const LAUNCH: &str = r#"wd=$1; pids=$2; mem=$3; memtext=$4; shift 4
echo $$ > "$d/pid" && st=$(/usr/bin/env -i TZ=UTC0 /bin/ps -o lstart= -p $$) && [ -n "$st" ] && printf 'utc:%s\n' "$st" > "$d/started" || { {RM}; exit 125; }
{GUARD} "$$" </dev/null >/dev/null 2>&1 &
guard=$!
watch=
if [ -n "$mem" ]; then {WATCH} "$$" "$mem" "$guard" "$d" "$memtext" </dev/null >/dev/null 2>&1 & watch=$!; fi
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
[ -z "$watch" ] || { kill -s TERM "$watch"; wait "$watch"; } 2>/dev/null
[ ! -f "$d/limit" ] || /usr/bin/sed 's/^/seatbelt: /' "$d/limit" | /usr/bin/tail -n 20 >&2
if [ -f "$d/stopped" ]; then cat "$d/stopped" >&2; else
  [ ! -f "$d/limit" ] || echo "seatbelt: to give a sandbox more memory: darkmux config set sandbox.memory <size>, e.g. 16g" >&2
  cat "$d/notice" >&2 2>/dev/null
fi
g=$$
"#;

/// The memory watch: detection with a window, not a boundary (macOS has no settable ceiling): #3643. It stops the
/// largest processes, the program (the launcher's own child) only when nothing else can help: #3999.
/// `SIGTERM` ends it before the launcher cleans up, which it would kill: #3977. No single quote: it runs inside one.
const WATCH: &str = concat!(
    r#"/usr/bin/perl -e '$SIG{TERM} = sub { exit 0 }; my ($l, $cap, $g, $d, $limit) = @ARGV; my %keep = ($$ => 1, $l => 1, $g => 1); "#,
    r#"sub human { my $b = shift; my $t = $b >= 2 ** 30 ? sprintf("%.1f GiB", $b / 2 ** 30) : sprintf("%.1f MiB", $b / 2 ** 20); $t =~ s/\.0 / /; $t } "#,
    r#"sub mine { my %h; for (`/bin/ps -A -o pid=,ppid=,rss=,stat=,ucomm=`) { my ($p, $up, $r, $s, $n) = split(" ", $_, 5); "#,
    r#"next if $p < 2 || $keep{$p} || $up == $$ || $s =~ /^Z/ || syscall(310, $p + 0) != $l; $n =~ s/[^\w.+-]//g; $h{$p} = [$r * 1024, $up == $l, $n] } %h } "#,
    r#"sub note { my ($f, $t) = @_; open(my $h, ">>", "$d/$f") or return; print $h "$t\n"; close $h } "#,
    r#"sub over { my ($until, %gone) = (time + 3); while (1) { my %h = mine(); delete @h{keys %gone}; my $sum = 0; $sum += $_->[0] for values %h; return if $sum <= $cap; "#,
    r#"my $past = " of memory, over the $limit sandbox memory limit"; my $own = 0; $own += $_->[0] for grep { $_->[1] } values %h; "#,
    r#"my @others = sort { $h{$b}[0] <=> $h{$a}[0] } grep { !$h{$_}[1] } keys %h; "#,
    r#"if ($own > $cap || time >= $until + 2) { note("stopped", "seatbelt: the job was stopped: " . ($own > $cap ? "its own program used " . human($own) : "its processes used " . human($sum)) . "$past (sandbox.memory). To give it more: darkmux config set sandbox.memory <size>, e.g. 16g"); "#,
    r#"for (1 .. 200) { my %p = mine(); last unless %p; kill("KILL", keys %p); select(undef, undef, undef, 0.01) } exit 0 } "#,
    r#"my ($left, $all) = ($sum, time >= $until); while (($all || $left > $cap) && @others) { my $p = shift @others; $left -= $h{$p}[0]; $gone{$p} = 1; "#,
    r#"note("limit", "$h{$p}[2] was stopped while it held " . human($h{$p}[0]) . ": all processes together used " . human($sum) . $past); kill("KILL", $p) } select(undef, undef, undef, 0.02) } } "#,
    r#"while (getppid() == $l) { over(); select(undef, undef, undef, 1); }'"#
);

/// How [`WATCH`]'s last words begin when it ended the whole sandbox, and whose memory was over the limit: the
/// program's alone, or only with the processes it started counted in. Why: #3999.
pub(crate) const STOPPED_FOR_MEMORY: [(&str, crate::OverMemory); 2] = [
    ("seatbelt: the job was stopped: its own program used ", crate::OverMemory::Program),
    ("seatbelt: the job was stopped: its processes used ", crate::OverMemory::Processes),
];

/// Where [`WATCH`] says what it stopped, one line each: in the sandbox's directory, which the sandbox cannot write,
/// so it can only be read there: #3999.
const NOTICE: &str = "limit";

/// Perl ending every process in session `$ARGV[0]` but itself (`getsid` is system call 310): #3565.
/// No single quote: it runs inside one.
macro_rules! sweep {
    () => {
        "my $s = $ARGV[0] + 0; my $last = \"\"; for (1 .. 200) { my @p = map { $_->[0] } grep { $_->[0] > 1 && $_->[0] != $$ && $_->[1] !~ /^Z/ && syscall(310, $_->[0] + 0) == $s } map { [split] } `/bin/ps -A -o pid=,stat=`; last unless @p; my $now = join(\",\", @p); last if $now eq $last; $last = $now; kill(\"KILL\", @p); select(undef, undef, undef, 0.01); }"
    };
}

/// A file only a local server's own sandbox may write: how [`END!`] knows its processes: #3979.
const OWN: &str = "own";

/// Perl deciding whether process `$p` runs under the profile in `$d`, as the kernel says (`sandbox_check` is
/// `__mac_syscall`, 381): it may write [`OWN`] and not the profile, exactly; any other answer is not ours: #3979.
macro_rules! HELD {
    () => {
        concat!(
            r#"sub may { my ($p, $f) = map { "$_" } @_; my ($r, $op, $n) = ("\0" x 40, "file-write-data\0", "Sandbox\0"); $f .= "\0"; "#,
            r#"my $a = pack("PQPQPQ14", $r, $p, $op, 1, $f, 1, (0) x 13); syscall(381, $n, 2, $a) == 0 ? unpack("q", $r) : -1 } "#,
            r#"sub held { my $p = shift; may($p, "$d/own") == 0 && may($p, "$d/profile.sb") == 1 } "#
        )
    };
}

/// Perl ending each `postgres` working under the sandbox's `tmp` or [`HELD!`] by its profile, as the kernel says
/// (`proc_info` is system call 336), never by a pid the sandbox wrote; with a second argument, only those running
/// now. At most 4 s, twice within the orphan reaper's 10. No single quote: it runs inside one. Why: #3977, #3979.
macro_rules! END {
    () => {
        concat!(
            r#"/usr/bin/perl -e 'use Time::HiRes qw(time); my ($d, $once) = @ARGV; "#,
            r#"sub ask { my ($p, $flavor, $size, $at) = @_; my $b = "\0" x $size; syscall(336, 2, $p + 0, $flavor, 0, $b, $size) < 0 ? "" : unpack("Z*", substr($b, $at)) } "#,
            HELD!(),
            r#"sub servers { my %s; for (`/bin/ps -A -o pid=,ppid=,uid=,stat=`) { my ($p, $parent, $u, $st) = split; next if $u != $< || $st =~ /^Z/; "#,
            r#"$s{$p} = $parent if ask($p, 11, 4096, 0) =~ m{/postgres$} && (index(ask($p, 9, 2352, 152) . "/", "$d/tmp/") == 0 || held($p)) } %s } "#,
            r#"my ($until, %asked) = (time + 3); my %first = servers(); while (my %s = servers()) { "#,
            r#"if ($once) { delete @s{grep { !exists $first{$_} } keys %s}; last unless %s } "#,
            r#"if (time < $until) { kill("QUIT", $_) for grep { !exists $s{$s{$_}} && !$asked{$_}++ } keys %s } else { kill("KILL", keys %s); last if time > $until + 1 } "#,
            r#"select(undef, undef, undef, 0.02) }'"#
        )
    };
}

/// Asks its own PostgreSQL to end while it still can (`END`), kills group `$g` until it is empty (a fork-hopper
/// is caught where a pid list is not), then sweeps its session. Why: #3563, #3565, #3977.
const DRAIN: &str = concat!(
    r#"[ ! -f "$d/ipc-before" ] || "#,
    END!(),
    r#" "$d" once
n=0
while [ "$n" -lt 1000 ] && kill -s 0 -- "-$g" 2>/dev/null; do
  kill -s KILL -- "-$g" 2>/dev/null
  n=$((n + 1))
done
/usr/bin/perl -e '"#,
    sweep!(),
    r#"' "$g"
"#
);

/// The launcher's end: the directory removed, the program's status its own.
const LAUNCHED: &str = r#"{RM}
exit $rc
"#;

/// (#3834) Removes `$d`: first its own PostgreSQL (`END`), then what that declares (`FREE`), then its short link.
const RM_DIR: &str = concat!(
    r#"{ [ ! -f "$d/ipc-before" ] || { "#,
    END!(),
    r#" "$d"; "#,
    FREE!(),
    r#" "$d"; }; l=$(cat "$d/link" 2>/dev/null) && [ "$(readlink "$l")" = "$d/tmp" ] && rm -f "$l"; rm -rf "$d"; }"#
);

/// (#3834) Perl freeing only what each `postmaster.pid` under the sandbox's `tmp` declares, by its
/// postmaster's pid, key walk, magic value, start time and the launch snapshot (rules: #3834).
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

fn launcher() -> String {
    let launch = LAUNCH.replacen("{GUARD}", GUARD, 1).replacen("{WATCH}", WATCH, 1).replacen("{CARRY}", CARRY, 1);
    format!("{launch}{LAUNCHED}").replace("{RM}", RM_DIR)
}

/// Carries a policy's environment through the launcher, so only the program gets it under its own names: #3645.
pub(crate) const CARRIED: &str = "DARKMUX_SANDBOX_ENV_";

/// Perl setting the program's environment to exactly the carried variables, in the order carried: #3645.
/// No single quote: it runs inside one.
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

/// Running: the launcher's pid lives and is still that launcher, leaving `$pid` set; an older start record that
/// does not compare is [`UNDECIDED`], never gone: #3645.
const ALIVE: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && started=$(cat "$d/started" 2>/dev/null) && [ -n "$started" ] && { [ "utc:$(/usr/bin/env -i TZ=UTC0 /bin/ps -o lstart= -p "$pid" 2>/dev/null)" = "$started" ] || { case $started in utc:*) false ;; *) [ "$(/bin/ps -o lstart= -p "$pid" 2>/dev/null)" = "$started" ] ;; esac; }; }"#;

/// Waits, at most 2.5 s, between the launcher's pid and start records, so no stop decides on the pid alone: #3645.
/// A launcher that is gone writes no second one: #3873.
pub(crate) const SETTLE: &str = r#"i=0; while [ -f "$d/pid" ] && [ ! -s "$d/started" ] && [ "$i" -lt 50 ] && { pid=$(cat "$d/pid" 2>/dev/null); [ -z "$pid" ] || kill -0 "$pid" 2>/dev/null; }; do sleep 0.05; i=$((i + 1)); done"#;

/// May still run: its pid lives and no comparable record says it is another process. Never removed or stopped: #3645.
const UNDECIDED: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && case $(cat "$d/started" 2>/dev/null) in utc:*) false ;; *) true ;; esac"#;

/// `ps -o lstart=` with no environment but UTC, so `TZ` and the locale never change a start record: #3645.
pub(crate) const STARTED_PREFIX: &str = "utc:";

/// The command, then the pid, that reads a process's start as
/// [`STARTED_PREFIX`] records it.
pub(crate) const STARTED_READER: [&str; 6] = ["/usr/bin/env", "-i", "TZ=UTC0", "/bin/ps", "-o", "lstart="];

/// [`STATE_DIR_ENV`], else `~/.darkmux/seatbelt` (`~/.darkmux/sandboxes` holds the lab's workload trees).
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

    /// Denies everything, then allows programs, system reads, its own `tmp`, its mounts and its network.
    pub fn profile(policy: &SandboxPolicy, dir: &Path) -> String {
        Self::profile_with(policy, dir, || darkmux_platform::current().tcp_listening_ports())
    }

    /// [`Self::profile`], this host's listening ports read by `listening`
    /// (only for a policy that needs them).
    fn profile_with(policy: &SandboxPolicy, dir: &Path, listening: impl FnOnce() -> Option<Vec<u16>>) -> String {
        let mut p = String::from("(version 1)\n(deny default)\n");
        // Why: #3870.
        p.push_str("(allow process-fork)\n(allow process-exec)\n(deny process-exec (literal \"/bin/launchctl\"))\n");
        // Denied so launchd refuses `print`, `blame` and `dumpstate` (the default deny does not hold it): #3864.
        // First, so the same-sandbox allow wins.
        p.push_str("(allow signal (target same-sandbox))\n(deny process-info*)\n(allow process-info* (target same-sandbox))\n");
        // Every sysctl but `kern.proc*` (another process's arguments and environment, the process table): #3864.
        p.push_str("(allow sysctl-read)\n(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))\n(allow pseudo-tty)\n(allow file-ioctl)\n");
        p.push_str(&Self::ipc_and_mach_rules());
        // Why: #3867.
        p.push_str("(deny syscall-unix (syscall-number SYS_msgget SYS_msgsys))\n");
        if !policy.local_server {
            // Why: #3867.
            p.push_str("(deny syscall-unix (syscall-number SYS_shmget SYS_semget SYS_shmsys SYS_semsys))\n");
        }
        p.push_str(&format!("(allow file-read-metadata {})\n", join(Self::ancestors(policy, dir).iter().map(|a| format!("(literal {})", quote(&a.to_string_lossy()))))));
        let system = std::iter::once("(literal \"/\")".to_string()).chain(SYSTEM_READ.iter().map(|s| subpath(Path::new(s))));
        p.push_str(&format!("(allow file-read* {})\n", join(system)));
        p.push_str(&format!("(deny file-read* {})\n", join(DENIED_READ.iter().map(|s| subpath(Path::new(s))))));
        // Never another of the user's terminals, to read keystrokes from or forge output on: #3553.
        p.push_str("(deny file-read* file-write* (regex #\"^/dev/ttys\"))\n");
        p.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (regex #\"^/dev/fd/\"))\n");
        p.push_str(&format!("(allow file-read* file-write* {})\n", subpath(&canonical(&dir.join("tmp")))));
        p.push_str(&format!("(allow file-read* (literal {}))\n", quote(&canonical(&dir.join(NOTICE)).to_string_lossy())));
        p.push_str(&Self::mount_rules(policy));
        if let Some(program) = &policy.entrypoint {
            if Path::new(program).is_absolute() {
                p.push_str(&format!("(allow file-read* (literal {}))\n", quote(&canonical(Path::new(program)).to_string_lossy())));
            }
        }
        // After system reads, mounts and entrypoint so a sandbox cannot copy `/bin/launchctl` to a writable
        // path and exec the copy (macOS 15 runs a copied binary with its signature intact): #3870.
        p.push_str("(deny file-read-data (literal \"/bin/launchctl\"))\n");
        match policy.network {
            // `localhost` binds match every local address, so no bind is held to the loopback: #3559.
            // No unix socket but the resolver's, never the Docker daemon's: #3553.
            Network::Default | Network::ThisHost => p.push_str(&Self::network_rules(policy, listening)),
            // The host's loopback runs its databases and model servers: #3553.
            Network::None => {}
        }
        // (#3834) Last, so it wins over the network's denials.
        if policy.local_server {
            p.push_str(&Self::local_server_rules(dir));
        }
        p
    }

    fn network_rules(policy: &SandboxPolicy, listening: impl FnOnce() -> Option<Vec<u16>>) -> String {
        format!(
            "(allow network*)\n(deny network-bind)\n{}{}{}",
            Self::bind_rule(&policy.ports),
            Self::outbound_rule(policy.network),
            Self::host_services_rule(policy, listening),
        )
    }

    /// (#3312) The resolver's socket is the way off this machine by name, so only the default network has it.
    fn outbound_rule(network: Network) -> &'static str {
        if network == Network::ThisHost {
            return "(deny network-outbound)\n(allow network-outbound (remote ip4 \"localhost:*\") (remote ip6 \"localhost:*\"))\n";
        }
        concat!(
            "(deny network-outbound (remote unix-socket))\n",
            "(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))\n",
        )
    }

    /// Why: #3864.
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
            "(allow ipc-sysv-shm)\n(allow ipc-sysv-sem)\n(allow file-read-metadata {})\n(allow file-write-data (literal {}))\n\
             (allow network-bind (local unix-socket {tmp}))\n(allow network-outbound (remote unix-socket {tmp}))\n",
            way.join(" "),
            quote(&canonical(&dir.join(OWN)).to_string_lossy())
        )
    }

    /// With `ports` named, binds and inbound only on those (any local address); none named, any port: #3563, #3559.
    fn bind_rule(ports: &[u16]) -> String {
        if ports.is_empty() {
            return "(allow network-bind (local ip \"localhost:*\"))\n".to_string();
        }
        let named = join(ports.iter().map(|p| format!("(local ip \"localhost:{p}\")")));
        format!("(allow network-bind {named})\n(deny network-inbound)\n(allow network-inbound {named})\n")
    }

    /// This host's own services the default network reaches: `host_services` and its own `ports`. Never spelled
    /// `remote ip` (next to `ip6` it stops matching IPv4); IPv6 is held by port: #3640.
    fn host_services_rule(policy: &SandboxPolicy, listening: impl FnOnce() -> Option<Vec<u16>>) -> String {
        let given: Vec<u16> = policy.ports.iter().chain(&policy.host_services).copied().collect();
        let held = if policy.ports.is_empty() { listening() } else { None };
        match held {
            Some(held) => Self::refuse_ports(Self::refused_of(held, &policy.refused_ports, &given)),
            None => Self::refuse_all_ports_but(given),
        }
    }

    fn refused_of(held: Vec<u16>, always: &[u16], given: &[u16]) -> Vec<u16> {
        let mut refused: Vec<u16> = held.into_iter().chain(always.iter().copied()).filter(|p| !given.contains(p)).collect();
        refused.sort_unstable();
        refused.dedup();
        refused
    }

    fn refuse_ports(ports: Vec<u16>) -> String {
        if ports.is_empty() {
            return String::new();
        }
        let v4 = ports.iter().map(|p| format!("(remote ip4 \"localhost:{p}\")"));
        let v6 = ports.iter().map(|p| format!("(remote ip6 \"*:{p}\")"));
        format!("(deny network-outbound {})\n", join(v4.chain(v6)))
    }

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

    /// The directories above every reachable path and the root's links into `/private`: a path lookup stats each.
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

    /// Layered by depth so the deeper mount wins, then each nested mount's ancestors denied `file-write-unlink`
    /// (Seatbelt matches paths, not mounts): #3738, #3755.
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

    /// The links on the way to each mount: Seatbelt resolves a link only where it may read its metadata: #3863.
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

    /// Above each read-only mount, up to and including the read-write root it is in, and each read-write mount
    /// nested in a read-only one: #3738, #3755.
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

    /// Newlines in a value dropped, so one label stays one line.
    fn labels(policy: &SandboxPolicy) -> String {
        policy.labels.iter().map(|(k, v)| format!("{}={}\n", k.replace('\n', ""), v.replace('\n', ""))).collect()
    }

    /// The policy's environment, a `PATH`, and `HOME` and `TMPDIR` in its own `tmp` when it names none.
    /// A local server's `TMPDIR` is its short link: #3834.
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

    /// `PATH`, and the policy's environment carried for the program alone ([`CARRY`]): #3645.
    fn launcher_environment(policy: &SandboxPolicy, dir: &Path) -> Vec<(String, String)> {
        let valid = Self::environment(policy, dir).into_iter().filter(|(k, _)| !k.is_empty() && !k.contains('='));
        std::iter::once(("PATH".to_string(), DEFAULT_PATH.to_string()))
            .chain(last_of_each(valid).into_iter().enumerate().map(|(i, (k, v))| (format!("{CARRIED}{i}"), format!("{k}={v}"))))
            .collect()
    }

    /// What a caller that checks a planned sandbox's environment reads: the launcher's own holds only `PATH`
    /// and the carried variables.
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

    fn program(policy: &SandboxPolicy) -> Vec<String> {
        policy.entrypoint.iter().cloned().chain(policy.command.iter().cloned()).collect()
    }

    /// In its own process group, so a group signal reaches the whole sandbox and not its caller.
    fn script(script: &str, args: &[String], env: &[(String, String)]) -> Command {
        let mut cmd = Command::new(SH);
        cmd.arg("-c").arg(script).arg("sh").args(args);
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    }

    /// Leads a session of its own, so nothing in the sandbox moves into another's group: #3565.
    /// A caller must not also set a process group on it: the spawn would fail.
    fn launcher_script(script: &str, args: &[String], env: &[(String, String)]) -> Command {
        let mut cmd = Command::new(SH);
        cmd.arg("-c").arg(script).arg("sh").args(args);
        cmd.env_clear().envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        darkmux_platform::in_a_session_of_its_own(&mut cmd);
        cmd
    }

    fn on_dir(handle: &SandboxHandle, script: &str, extra: &[String]) -> Command {
        Self::on_dir_as(handle, script, extra, Self::script)
    }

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

/// The last value of each name, in the place of its last naming, as `Command::env` keeps it: #3645.
fn last_of_each(env: impl IntoIterator<Item = (String, String)>) -> Vec<(String, String)> {
    let all: Vec<(String, String)> = env.into_iter().collect();
    let mut seen = std::collections::HashSet::new();
    let mut kept: Vec<(String, String)> = all.into_iter().rev().filter(|(k, _)| seen.insert(k.clone())).collect();
    kept.reverse();
    kept
}

/// Leaves alone a directory this backend did not write ([`OURS`]) and one that may still run ([`UNDECIDED`]).
fn remove_script() -> String {
    format!("{OURS} || exit 0\n{SETTLE}\nif {ALIVE}; then g=$pid\n{DRAIN}elif {UNDECIDED}; then exit 0\nfi\n{RM_DIR}; exit 0")
}

/// A sandbox that may still run but cannot be shown to is `undecided`: neither running nor exited (#3645).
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

/// A sandbox darkmux neither stops nor removes, since its live pid may not be its own: #3645.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undecided {
    pub backend: BackendKind,
    pub name: String,
    pub dir: PathBuf,
    pub pid: Option<u32>,
}

impl Undecided {
    /// darkmux never kills a pid it cannot show is its own.
    pub fn remedy(&self) -> String {
        let pid = self.pid.map_or_else(|| "its recorded pid".to_string(), |p| format!("pid {p}"));
        let look = self.pid.map_or_else(String::new, |p| format!(" (`ps -o pid,lstart,command -p {p}`)"));
        let (sandbox, why) = match self.backend {
            BackendKind::Landlock => ("Landlock", "may still run: its launcher recorded no start"),
            _ => ("Seatbelt", "may still run a program an older darkmux started: its start record cannot be compared"),
        };
        format!(
            "{sandbox} sandbox `{}` {why}, so darkmux cannot show {pid} is its launcher and will neither stop nor remove it. If no sandbox of it runs{look}, remove its record: rm -rf {}",
            self.name,
            sh_quote(&self.dir.to_string_lossy())
        )
    }
}

pub(crate) fn undecided_in(listing: &str) -> Vec<String> {
    listing
        .lines()
        .filter_map(|l| l.strip_prefix("N\t")?.split_once('\t'))
        .filter(|(_, state)| *state == "undecided")
        .map(|(name, _)| name.to_string())
        .collect()
}

pub(crate) fn undecided_sandboxes() -> Vec<Undecided> {
    let root = canonical(&state_root());
    let list = SeatbeltBackend::script(&list_script(), &[root.to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())]);
    undecided_from(BackendKind::Seatbelt, &root, list)
}

/// From one `list` of `root` bounded at 10 s; none when the listing gives no answer.
pub(crate) fn undecided_from(backend: BackendKind, root: &Path, list: Command) -> Vec<Undecided> {
    let Some(out) = darkmux_platform::output_within(list, std::time::Duration::from_secs(10)) else { return Vec::new() };
    undecided_in(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .map(|name| {
            let dir = root.join(&name);
            let pid = std::fs::read_to_string(dir.join("pid")).ok().and_then(|p| p.trim().parse().ok());
            Undecided { backend, name, dir, pid }
        })
        .collect()
}

/// `None` when `name` could leave [`state_root`] (a name is `[A-Za-z0-9][A-Za-z0-9_.-]*`, as Docker's).
fn dir_of(name: &str) -> Option<PathBuf> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    (first_ok && rest_ok).then(|| canonical(&state_root()).join(name))
}

fn refused(name: &str) -> Command {
    let mut cmd = Command::new(SH);
    cmd.arg("-c").arg(r#"echo "seatbelt: not a sandbox name: $1" >&2; exit 125"#).arg("sh").arg(name);
    cmd
}

/// Seatbelt matches real paths, and `/tmp` and `/var` are links. A missing last part resolves its parent.
pub(crate) fn canonical(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) if parent != path => canonical(parent).join(name),
        _ => path.to_path_buf(),
    }
}

/// A loop of links ends here.
const LINK_HOPS: u8 = 8;

/// Why: #3863.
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

/// Where it is and where its links lead: Seatbelt reads a link only where the link itself is: #3847, #3863.
pub(crate) fn reads_as_given(path: &Path, readable: impl Fn(&Path) -> bool) -> bool {
    readable(&located(path)) && readable(&canonical(path))
}

fn located(path: &Path) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        _ => canonical(path),
    }
}

/// By component, so `/a/bc` is not within `/a/b`.
fn strictly_within(inner: &Path, outer: &Path) -> bool {
    inner.starts_with(outer) && inner != outer
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn subpath(path: &Path) -> String {
    format!("(subpath {})", quote(&path.to_string_lossy()))
}

pub(crate) fn join(parts: impl Iterator<Item = String>) -> String {
    parts.collect::<Vec<_>>().join(" ")
}

/// (#3834) A stable short name.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3))
}

/// Single-quoted, each `'` written `'\''`. Every host path put into a sandbox's script goes through it: #3846.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// The launcher's `$2` to `$4`: process room, memory in bytes and as a person reads it; `Err` for a bad memory.
fn limit_args(limits: &Limits) -> Result<[String; 3], String> {
    let pids = limits.pids.map(|n| n.to_string()).unwrap_or_default();
    let Some(text) = &limits.memory else { return Ok([pids, String::new(), String::new()]) };
    let bytes = crate::memory_bytes(text)?;
    Ok([pids, bytes.to_string(), darkmux_types::size::human_bytes(bytes)])
}

impl SeatbeltBackend {
    /// (#3834) A local server's short `TMPDIR` link, `/tmp/dmx-<hash of dir>`.
    pub(crate) fn short_tmp(dir: &Path) -> String {
        format!("/tmp/dmx-{:012x}", fnv1a(dir.to_string_lossy().as_bytes()) & 0xffff_ffff_ffff)
    }

    /// The sandbox's directory and the launcher's limit arguments, or the command that refuses the policy.
    fn planned(policy: &SandboxPolicy) -> Result<(PathBuf, [String; 3]), Box<Command>> {
        let dir = dir_of(&policy.name).ok_or_else(|| Box::new(refused(&policy.name)))?;
        let limits = limit_args(&policy.limits).map_err(|why| Box::new(crate::failing(&why)))?;
        if let Some(why) = Self::socket_refusal(policy, &dir) {
            return Err(Box::new(crate::failing(&format!("seatbelt: {why}"))));
        }
        Ok((dir, limits))
    }

    /// (#3834) Why a local server's `TMPDIR` cannot hold its socket, or `None`.
    fn socket_refusal(policy: &SandboxPolicy, dir: &Path) -> Option<String> {
        if !policy.local_server {
            return None;
        }
        let env = Self::environment(policy, dir);
        let tmpdir = env.iter().rev().find(|(k, _)| k == "TMPDIR").map(|(_, v)| v.as_str()).unwrap_or_default();
        crate::socket_room_refusal(tmpdir, crate::SEATBELT_SOCKET_PATH_MAX)
    }

    /// (#3834) Makes the short `TMPDIR` link where nothing is, or refuses the sandbox when what is
    /// there is not its own link; empty for any other sandbox.
    fn link_step(policy: &SandboxPolicy, dir: &Path) -> String {
        if !policy.local_server {
            return String::new();
        }
        format!(
            r#": > "$d/{OWN}" || {{ rm -rf "$d"; exit 125; }}
l={}; ln -sn "$d/tmp" "$l" 2>/dev/null
if [ -L "$l" ] && [ "$(/usr/bin/stat -f %u "$l")" = "$(/usr/bin/id -u)" ] && [ "$(readlink "$l")" = "$d/tmp" ]; then printf '%s' "$l" > "$d/link" || {{ rm -f "$l"; rm -rf "$d"; exit 125; }}
else rm -rf "$d"; echo "seatbelt: could not link $l to the sandbox's tmp, its local server's TMPDIR: something else is there" >&2; exit 125
fi
"#,
            sh_quote(&Self::short_tmp(dir))
        )
    }

    /// (#3848) The environment rides in the command's own environment ([`CREATED_ENV`]), never on its argv.
    fn create_command(policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: policy.name.clone() };
        let (dir, limits) = match Self::planned(policy).and_then(|plan| crate::with_state_root(&state_root(), plan)) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
        let start = Self::start_script(policy, &dir, limits);
        let args = vec![dir.to_string_lossy().into_owned(), Self::profile(policy, &dir), Self::labels(policy), start];
        let env = [("PATH".into(), DEFAULT_PATH.into()), (CREATED_ENV.into(), Self::env_file(policy, &dir))];
        let link = Self::link_step(policy, &dir);
        let cmd = Self::script(&format!("{PREPARE}{link}{}", write_created(RM_DIR)), &args, &env);
        (cmd, handle)
    }

    /// (#3848) One quoted `export` per variable, each `PATH` or a [`CARRIED`] name.
    fn env_file(policy: &SandboxPolicy, dir: &Path) -> String {
        Self::launcher_environment(policy, dir).iter().map(|(k, v)| format!("export {k}={}\n", sh_quote(v))).collect()
    }

    /// (#3848) Loads and removes its environment file, then runs the launcher; no value is on the launcher's argv.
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

/// (#3848) Carries a created sandbox's environment file off every argv; not a [`CARRIED`] name.
pub(crate) const CREATED_ENV: &str = "DARKMUX_SANDBOX_CREATED_ENV";

/// (#3848) Owner-only `$d/env`, and `$4` to `$d/start.sh`; `{RM}` on a failure (#3854).
const WRITE_CREATED: &str = r#"( umask 077 && printf '%s' "$DARKMUX_SANDBOX_CREATED_ENV" > "$d/env" ) && printf '%s' "$4" > "$d/start.sh" || { {RM}; exit 125; }
"#;

/// [`WRITE_CREATED`], with `rm` removing the backend's directory.
pub(crate) fn write_created(rm: &str) -> String {
    WRITE_CREATED.replace("{RM}", rm)
}

/// (#3848) Loads and removes `dir`'s environment file; a missing one is refused (125), since a failed `.` ends with 1.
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

    fn place(&self, mount: &Mount) -> String {
        canonical(&mount.host).to_string_lossy().into_owned()
    }

    /// Why: #3847.
    fn host_reads(&self, path: &Path) -> bool {
        reads_as_given(path, |p| SYSTEM_READ.iter().any(|s| p.starts_with(s)) && !DENIED_READ.iter().any(|s| p.starts_with(s)))
    }

    fn memory_notice(&self, name: &str) -> Option<PathBuf> {
        dir_of(name).map(|d| d.join(NOTICE))
    }

    fn host_dir(&self, name: &str) -> Option<PathBuf> {
        dir_of(name)
    }

    fn run(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: policy.name.clone() };
        let (dir, limits) = match Self::planned(policy).and_then(|plan| crate::with_state_root(&state_root(), plan)) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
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
  kill -s TERM -- "-$pid" 2>/dev/null
  i=0; while kill -0 "$pid" 2>/dev/null && [ "$i" -lt "$(($2 * 10))" ]; do sleep 0.1; i=$((i + 1)); done
  g=$pid
{DRAIN}elif {UNDECIDED}; then exit 0
fi
{RM_DIR}; exit 0"#
        );
        Self::on_dir(handle, &script, &[grace.as_secs().to_string()])
    }

    fn kill(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &format!("{OURS} || exit 1\n{SETTLE}\n{ALIVE} || exit 1\n[ -f \"$d/ipc-before\" ] || kill -s KILL -- \"-$pid\" || exit 1\ng=$pid\n{DRAIN}{RM_DIR}"), &[])
    }

    fn remove(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &remove_script(), &[])
    }

    /// `N<TAB>name<TAB>state` lines and `L<TAB>key=value` label lines; `parse_list` filters by the query.
    fn list(&self, _query: &Query) -> Command {
        Self::script(&list_script(), &[canonical(&state_root()).to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())])
    }

    fn parse_list(&self, query: &Query, listing: &str) -> Vec<Listed> {
        parse_listing(BackendKind::Seatbelt, query, listing)
    }
}

/// Seatbelt's and Landlock's listing format, as `kind`'s handles.
pub(crate) fn parse_listing(kind: BackendKind, query: &Query, listing: &str) -> Vec<Listed> {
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

    /// Why: #3559 (the real bind is the conformance suite's).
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

    /// Why: #3563, #3559.
    #[test]
    fn named_ports_are_the_only_ones_the_profile_lets_bind() {
        let mut p = policy(Vec::new(), Network::Default);
        p.ports = vec![4100, 4200];
        let named = SeatbeltBackend::profile(&p, Path::new("/s"));
        assert!(named.contains("(deny network-bind)\n(allow network-bind (local ip \"localhost:4100\") (local ip \"localhost:4200\"))\n"), "{named}");
        // Why: #3563.
        assert!(named.contains("(deny network-inbound)\n(allow network-inbound (local ip \"localhost:4100\") (local ip \"localhost:4200\"))\n"), "{named}");
        assert!(!named.contains("(local ip \"localhost:*\")"), "{named}");
        let any = SeatbeltBackend::profile(&policy(Vec::new(), Network::Default), Path::new("/s"));
        assert!(any.contains("(allow network-bind (local ip \"localhost:*\"))"), "{any}");
        assert!(!any.contains("network-inbound"), "no ports named, inbound as it was: {any}");
    }

    /// Why: #3640.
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

    #[test]
    fn no_network_allows_nothing_and_the_default_no_unix_socket() {
        let none = SeatbeltBackend::profile(&policy(Vec::new(), Network::None), Path::new("/s"));
        assert!(!none.contains("network"), "{none}");
        let default = SeatbeltBackend::profile(&policy(Vec::new(), Network::Default), Path::new("/s"));
        assert!(default.contains("(deny network-outbound (remote unix-socket))\n(allow network-outbound (remote unix-socket (path-literal \"/private/var/run/mDNSResponder\")))"), "{default}");
    }

    /// Why: #3738.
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

    /// Why: #3738.
    #[test]
    fn a_read_write_mount_inside_a_read_only_one_is_pinned() {
        let p = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/a", Access::ReadOnly), mount("/nx/ws/a/b", Access::ReadWrite)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&p), [PathBuf::from("/nx/ws"), PathBuf::from("/nx/ws/a/b")]);
        let alone = policy(vec![mount("/nx/ro", Access::ReadOnly), mount("/nx/ro/rw", Access::ReadWrite)], Network::None);
        assert_eq!(SeatbeltBackend::pinned_ancestors(&alone), [PathBuf::from("/nx/ro/rw")]);
    }

    /// Why: #3738, #3852.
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

    /// Why: #3755.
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

    #[test]
    fn a_kill_never_signals_a_process_that_reused_the_pid() {
        let root = tempfile::TempDir::new().unwrap();
        let d = root.path().join("darkmux-pr-1");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("profile.sb"), "(version 1)").unwrap();
        let mut other = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        std::fs::write(d.join("pid"), other.id().to_string()).unwrap();
        std::fs::write(d.join("started"), "Thu Jan  1 00:00:00 1970\n").unwrap();
        let kill = Command::new(SH).arg("-c").arg(format!("d=$1\n{OURS} && {ALIVE} || exit 1\nkill -s KILL -- \"$pid\"")).arg("sh").arg(&d).status().unwrap();
        let survived = other.try_wait().unwrap().is_none();
        let _ = other.kill();
        let _ = other.wait();
        assert!(!kill.success(), "a kill claimed a process it did not start");
        assert!(survived, "a kill signaled a process that reused the pid");
    }

    /// Why: #3553, #3847.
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
        assert!(!SeatbeltBackend.host_reads(&link), "a home's link into the system is in the home");
        assert!(SeatbeltBackend.host_reads(&canonical(&link)), "where it leads is read");
        assert!(!crate::DockerBackend.host_reads(Path::new("/usr/bin")), "a container reads only its image and mounts");
    }

    #[test]
    fn a_start_is_recorded_and_read_by_the_one_reader() {
        let reader = STARTED_READER.join(" ");
        assert!(LAUNCH.contains(&format!("st=$({reader} -p $$)")) && LAUNCH.contains(&format!("'{STARTED_PREFIX}%s\\n'")), "{LAUNCH}");
        assert!(ALIVE.contains(&format!("\"{STARTED_PREFIX}$({reader} -p \"$pid\" 2>/dev/null)\"")), "{ALIVE}");
    }

    /// Its launcher, directory and state root, once the launcher has recorded its start.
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

    /// How a launcher before the `utc:` form recorded a start.
    fn lstart_under(pid: u32, env: &[(&str, &str)]) -> String {
        let out = Command::new("/bin/ps").args(["-o", "lstart=", "-p", &pid.to_string()]).env_clear().envs(env.iter().copied()).output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim_end_matches('\n').to_string()
    }

    /// Why: #3645.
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

    /// A preview's recipe names `PATH` after the toolchain's.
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

    #[test]
    fn an_undecided_sandbox_is_named_with_a_remedy_that_kills_nothing() {
        let listing = "N\tdarkmux-a\trunning\nL\tk=v\nN\tdarkmux-b\tundecided\nN\tdarkmux-c\texited\nN\tdarkmux-d\tundecided\n";
        assert_eq!(undecided_in(listing), ["darkmux-b", "darkmux-d"]);
        let u = Undecided { backend: BackendKind::Seatbelt, name: "darkmux-b".into(), dir: PathBuf::from("/s/darkmux b"), pid: Some(4242) };
        let remedy = u.remedy();
        assert!(remedy.contains("`darkmux-b`") && remedy.contains("ps -o pid,lstart,command -p 4242"), "{remedy}");
        assert!(remedy.ends_with("rm -rf '/s/darkmux b'"), "{remedy}");
        assert!(!remedy.contains("kill"), "{remedy}");
        let unread = Undecided { pid: None, ..u };
        assert!(unread.remedy().contains("its recorded pid") && !unread.remedy().contains("ps -o"), "{}", unread.remedy());
    }

    /// By number, so the tenth comes after the ninth.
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

    /// Why: #3645.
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

    /// Why: #3563, #3946.
    #[test]
    #[serial_test::serial]
    fn the_drain_empties_a_group_of_several_under_every_shell() {
        if !SeatbeltBackend::available() {
            return;
        }
        let mut left = Vec::new();
        for shell in crate::shells::present() {
            let mut group = Command::new(SH);
            group.args(["-c", "/bin/sleep 30 & /bin/sleep 30 & wait"]);
            std::os::unix::process::CommandExt::process_group(&mut group, 0);
            let mut leader = crate::shells::Reaped::new(group.spawn().unwrap());
            let g = leader.pid.to_string();
            let members = || String::from_utf8_lossy(&Command::new("/bin/ps").args(["-A", "-o", "pgid="]).output().unwrap().stdout).lines().filter(|l| l.trim() == g).count();
            let until = std::time::Instant::now() + Duration::from_secs(10);
            while members() < 3 {
                assert!(std::time::Instant::now() < until, "the group never had its three members");
                std::thread::sleep(Duration::from_millis(10));
            }
            let drain = Command::new(&shell).arg("-c").arg(format!("g=$1\n{DRAIN}")).arg("sh").arg(&g).status().unwrap();
            let ended = leader.ends_within(Duration::from_secs(5));
            let until = std::time::Instant::now() + Duration::from_secs(5);
            while members() > 0 && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            if !(drain.success() && ended && members() == 0) {
                left.push(shell.display().to_string());
            }
            if members() > 0 {
                let _ = Command::new("/bin/kill").args(["-KILL", "--", &format!("-{g}")]).status();
            }
        }
        assert!(left.is_empty(), "the drain left the group running under {left:?}");
    }

    /// Why: #3946.
    #[test]
    #[serial_test::serial]
    fn every_ending_verb_ends_a_running_sandbox_under_every_shell() {
        if !SeatbeltBackend::available() {
            return;
        }
        let root = StateRoot::new();
        type Plan = fn(&SandboxHandle) -> Command;
        let verbs: [(&str, Plan, &str); 4] = [
            ("graceful-stop", |h| SeatbeltBackend.stop(h, Duration::from_secs(8)), ""),
            ("stop", |h| SeatbeltBackend.stop(h, Duration::ZERO), "trap '' TERM; "),
            ("kill", |h| SeatbeltBackend.kill(h), "trap '' TERM; "),
            ("remove", |h| SeatbeltBackend.remove(h), "trap '' TERM; "),
        ];
        let mut left = Vec::new();
        for (n, shell) in crate::shells::present().into_iter().enumerate() {
            for (verb, plan, ignore) in verbs {
                let name = format!("darkmux-ending-{verb}-{n}");
                let d = canonical(root.0.path()).join(&name);
                std::fs::create_dir_all(&d).unwrap();
                std::fs::write(d.join("profile.sb"), "(version 1)").unwrap();
                let mut launcher = Command::new(SH);
                launcher.arg("-c").arg(format!("{ignore}exec /bin/sleep 30"));
                std::os::unix::process::CommandExt::process_group(&mut launcher, 0);
                let mut launcher = crate::shells::Reaped::new(launcher.spawn().unwrap());
                let pid = launcher.pid.to_string();
                std::fs::write(d.join("pid"), format!("{pid}\n")).unwrap();
                let record = Command::new(STARTED_READER[0]).args(&STARTED_READER[1..]).args(["-p", &pid]).output().unwrap();
                std::fs::write(d.join("started"), format!("{STARTED_PREFIX}{}\n", String::from_utf8_lossy(&record.stdout).trim_end_matches('\n'))).unwrap();
                let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: name };
                let began = std::time::Instant::now();
                let status = crate::shells::under(&shell, &plan(&handle)).status().unwrap();
                let prompt = began.elapsed() < Duration::from_secs(5);
                if !(prompt && launcher.ends_within(Duration::from_secs(5)) && status.success() && !d.exists()) {
                    left.push(format!("{verb} under {}", shell.display()));
                }
            }
        }
        assert!(left.is_empty(), "left a running sandbox: {left:?}");
    }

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

    /// Why: #3563.
    #[test]
    #[serial_test::serial]
    fn a_launcher_that_ends_at_once_leaves_no_guard() {
        if !SeatbeltBackend::available() {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        // Only this test's guards count; a guard's last argument is its launcher's pid.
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
        // A guard must not mistake launchd, its new parent, for its launcher.
        for _ in 0..5 {
            let child = Command::new(SH).arg("-c").arg(format!("{GUARD} \"$$\" </dev/null >/dev/null 2>&1 & exit 0")).spawn().unwrap();
            launchers.insert(child.id().to_string());
            child.wait_with_output().unwrap();
        }
        std::thread::sleep(Duration::from_millis(500));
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

    /// Why: #3565.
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
                for pid in [format!("-{}", self.leader.id()), self.child.clone()] {
                    let _ = Command::new("/bin/kill").args(["-KILL", "--", &pid]).status();
                }
                let _ = self.leader.wait();
            }
        }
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
        // A record in today's form that differs says the pid was reused; an older one cannot.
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

    #[test]
    fn a_path_cannot_break_out_of_its_string() {
        assert_eq!(quote(r#"/a"b\c"#), r#""/a\"b\\c""#);
    }

    #[test]
    fn a_name_that_leaves_the_state_dir_is_refused() {
        for bad in ["../x", "a/b", "", ".x", "-x"] {
            assert!(dir_of(bad).is_none(), "{bad}");
        }
        assert!(dir_of("darkmux-dispatch-a.b_c-1").is_some());
    }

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

    /// The lab's workload trees once shared the default root's name.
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

    #[test]
    fn sh_quoting_keeps_an_argument_whole() {
        let out = Command::new(SH).arg("-c").arg(format!("printf '%s|' {}", sh_quote("a 'b' $HOME"))).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "a 'b' $HOME|");
    }

    /// Lines the probe script printed per probe that connected, in the sandbox and in the control outside it.
    fn reached(network: Network, ports: Vec<u16>, host_services: Vec<u16>, own: u16, probes: &[Probe]) -> (Vec<String>, Vec<String>) {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let mut script = format!("/usr/bin/nc -lk 127.0.0.1 {own} >/dev/null 2>&1 &\ni=0; until /usr/bin/nc -z -G 1 127.0.0.1 {own} 2>/dev/null || [ $i -ge 50 ]; do sleep 0.1; i=$((i + 1)); done\n");
        script.push_str(&format!("/usr/bin/nc -z -G 2 127.0.0.1 {own} 2>/dev/null && echo own\n"));
        for (said, at, port) in probes {
            script.push_str(&format!("/usr/bin/nc -z -G 1 '{at}' {port} 2>/dev/null && echo '{said}'\n"));
        }
        script.push_str("kill %1 2>/dev/null; true\n");
        let mut p = policy(Vec::new(), network);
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

    fn a_free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    type Probe = (String, String, u16);

    /// Each IPv6 one with its scope.
    fn this_hosts_addresses() -> (Vec<String>, Vec<String>) {
        let out = Command::new("/sbin/ifconfig").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let of = |family: &str| -> Vec<String> {
            text.lines().filter_map(|l| l.split_whitespace().collect::<Vec<_>>().get(..2).filter(|f| f[0] == family).map(|f| f[1].to_string())).filter(|a| a != "127.0.0.1" && a != "::1" && a != "fe80::1%lo0").collect()
        };
        (of("inet"), of("inet6"))
    }

    /// Every address form that reaches each listener, and the one given; the listeners held open.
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

    /// The control reaching each form shows the probes can connect at all.
    fn assert_only_own_and_given(sandboxed: &[String], control: &[String]) {
        for must in ["own", "given", "given6", "v4", "mapped", "mapped-hex", "v6", "zero4", "zero6", "lo0-link-local", "hostname"] {
            assert!(control.iter().any(|l| l == must), "the control never reached {must}: {control:?}");
        }
        assert!(control.iter().any(|l| l.starts_with("mapped-own4 ")), "no other IPv4 address of this host was probed: {control:?}");
        assert_eq!(sandboxed, ["own", "given", "given6"], "control reached {control:?}");
    }

    /// Why: #3640.
    #[test]
    #[serial_test::serial]
    fn a_dispatch_reaches_only_the_host_services_it_is_given_and_its_own() {
        if !SeatbeltBackend::available() {
            return;
        }
        let (_held, given, probes) = host_listeners();
        for network in [Network::Default, Network::ThisHost] {
            let (sandboxed, control) = reached(network, Vec::new(), vec![given], a_free_port(), &probes);
            assert_only_own_and_given(&sandboxed, &control);
        }
    }

    /// TEST-NET-1 and the documentation prefix answer nobody, so a refusal is the sandbox's own. Why: #3312.
    #[test]
    #[serial_test::serial]
    fn this_host_only_reaches_no_other_machine_and_looks_up_no_name() {
        if !SeatbeltBackend::available() {
            return;
        }
        let script = "/usr/bin/perl -MSocket=:all -MErrno -MIO::Handle -e '\
            for ([tcp4 => PF_INET, SOCK_STREAM, pack_sockaddr_in(443, inet_pton(PF_INET, \"192.0.2.1\"))], \
                 [udp4 => PF_INET, SOCK_DGRAM, pack_sockaddr_in(53, inet_pton(PF_INET, \"192.0.2.1\"))], \
                 [tcp6 => PF_INET6, SOCK_STREAM, pack_sockaddr_in6(443, inet_pton(PF_INET6, \"2001:db8::1\"))], \
                 [mapped => PF_INET6, SOCK_STREAM, pack_sockaddr_in6(443, inet_pton(PF_INET6, \"::ffff:192.0.2.1\"))]) { \
                my ($said, $family, $kind, $to) = @$_; socket(my $s, $family, $kind, 0) or die; $s->blocking(0); \
                print \"$said refused\\n\" if !connect($s, $to) && $!{EPERM}; \
            } \
            my ($err, @at) = getaddrinfo(\"localhost\", 80, {socktype => SOCK_STREAM}); print \"localhost \", scalar(@at), \"\\n\"; \
            socket(my $r, PF_UNIX, SOCK_STREAM, 0) or die; print \"resolver\\n\" if connect($r, pack_sockaddr_un(\"/private/var/run/mDNSResponder\"));'";
        let said = |network| {
            let root = tempfile::TempDir::new().unwrap();
            let prev = std::env::var_os(STATE_DIR_ENV);
            unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
            let mut p = policy(Vec::new(), network);
            p.name = format!("darkmux-this-host-test-{}", std::process::id());
            p.entrypoint = Some(SH.into());
            p.command = vec!["-c".into(), script.into()];
            let out = SeatbeltBackend.run(&p).0.output().unwrap();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                    None => std::env::remove_var(STATE_DIR_ENV),
                }
            }
            String::from_utf8_lossy(&out.stdout).lines().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(said(Network::ThisHost), ["tcp4 refused", "udp4 refused", "tcp6 refused", "mapped refused", "localhost 2"]);
        assert!(said(Network::Default).contains(&"resolver".to_string()), "the probe cannot see the resolver's socket");
        assert!(!said(Network::Default).iter().any(|l| l.ends_with("refused")), "the probe calls everything refused");
    }

    /// Why: #3640.
    #[test]
    #[serial_test::serial]
    fn a_preview_reaches_only_its_ports_and_the_host_services_it_is_given() {
        if !SeatbeltBackend::available() {
            return;
        }
        let (_held, given, probes) = host_listeners();
        let own = a_free_port();
        let (sandboxed, control) = reached(Network::Default, vec![own], vec![given], own, &probes);
        assert_only_own_and_given(&sandboxed, &control);
    }

    /// Why: #3640.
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
