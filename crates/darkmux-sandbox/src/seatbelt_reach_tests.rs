//! What a Seatbelt sandbox reaches beyond its files and network (#3864); each live case runs its probe outside
//! the sandbox first, so a probe that cannot succeed anywhere never passes as a refusal.

use super::*;
use std::process::Output;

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

/// No network needed: none of these rules depends on it.
fn policy(name: &str, program: &str, args: &[&str], mounts: &[&Path]) -> SandboxPolicy {
    SandboxPolicy {
        name: name.into(),
        image: "unused".into(),
        network: Network::None,
        limits: Default::default(),
        labels: Vec::new(),
        mounts: mounts.iter().map(|m| Mount { host: m.to_path_buf(), at: "/unused".into(), access: Access::ReadOnly }).collect(),
        ports: Vec::new(),
        host_services: Vec::new(),
        refused_ports: Vec::new(),
        stdin: false,
        host_alias: None,
        user: None,
        env: Vec::new(),
        workdir: None,
        entrypoint: Some(program.into()),
        command: args.iter().map(|a| a.to_string()).collect(),
        local_server: false,
    }
}

/// Its stdout piped, as every caller's is; working in a workspace of its own, as a dispatch does.
fn sandboxed(program: &str, args: &[&str], mounts: &[&Path]) -> Output {
    let _state = StateDir::new();
    let workspace = tempfile::TempDir::new().unwrap();
    let name = format!("darkmux-reach-{}", std::process::id());
    let mut p = policy(&name, program, args, mounts);
    p.mounts.push(Mount { host: workspace.path().to_path_buf(), at: "/workspace".into(), access: Access::ReadWrite });
    p.workdir = Some(SeatbeltBackend.place(p.mounts.last().unwrap()));
    let (mut cmd, _) = SeatbeltBackend.run(&p);
    cmd.output().unwrap()
}

fn control(program: &str, args: &[&str]) -> Output {
    Command::new(program).args(args).output().unwrap()
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

fn first_present(paths: &[&str]) -> Option<String> {
    paths.iter().find(|p| Path::new(p).is_file()).map(|p| p.to_string())
}

/// Otherwise the `xcrun` shims ask to install them, which opens a dialog.
fn developer_tools() -> bool {
    Command::new("/usr/bin/xcode-select").arg("-p").output().is_ok_and(|o| o.status.success())
}

fn a_python() -> Option<String> {
    first_present(&["/opt/homebrew/bin/python3", "/usr/local/bin/python3"]).or_else(|| developer_tools().then(|| "/usr/bin/python3".to_string()))
}

const LOOK_UP: &str = r#"import ctypes, sys
lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
port = ctypes.c_uint.in_dll(lib, "bootstrap_port")
look = lib.bootstrap_look_up
look.argtypes = [ctypes.c_uint, ctypes.c_char_p, ctypes.POINTER(ctypes.c_uint)]
for name in sys.argv[1:]:
    found = ctypes.c_uint(0)
    print(name, look(port.value, name.encode(), ctypes.byref(found)))
"#;

/// Why each: #3864.
const REFUSED_SERVICES: &[&str] = &[
    "com.apple.coreservices.launchservicesd",
    "com.apple.pasteboard.1",
    "com.apple.windowserver.active",
    "com.apple.tccd",
    "com.apple.coreservices.appleevents",
    "com.apple.SecurityServer",
    "com.apple.securityd.xpc",
    "com.apple.secd",
    "com.apple.cfprefsd.agent",
    "com.apple.bsd.dirhelper",
    "com.apple.system.notification_center",
    "com.apple.logd",
    "com.apple.trustd",
];

fn found(out: &Output) -> Vec<(String, bool)> {
    text(&out.stdout).lines().filter_map(|l| l.rsplit_once(' ')).map(|(name, kr)| (name.to_string(), kr == "0")).collect()
}

/// Spelled here, not read from [`ALLOWED_SERVICES`], so a new one fails until it is measured.
#[test]
fn mach_lookup_is_allowed_only_for_the_named_services() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let lookups: Vec<&str> = p.lines().filter(|l| l.contains("mach-lookup")).collect();
    assert_eq!(lookups, ["(allow mach-lookup (global-name \"com.apple.system.opendirectoryd.libinfo\") (global-name \"com.apple.trustd.agent\"))"], "{p}");
}

#[test]
fn of_library_only_the_toolchains_paths_are_read() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    assert!(!p.contains("(subpath \"/Library\")"), "the whole of /Library is readable: {p}");
    // Spelled here, so a new `/Library` entry fails until it is measured.
    let library: Vec<&str> = SYSTEM_READ.iter().copied().filter(|s| *s == "/Library" || s.starts_with("/Library/")).collect();
    assert_eq!(library, ["/Library/Apple", "/Library/Developer/CommandLineTools", "/Library/Frameworks", "/Library/Java/JavaVirtualMachines", "/Library/Preferences/com.apple.dt.Xcode.plist"]);
    for yes in ["/Library/Apple/System/Library/PrivateFrameworks", "/Library/Developer/CommandLineTools/usr/bin/git", "/Library/Frameworks/Python.framework", "/Library/Java/JavaVirtualMachines/jdk-21.jdk", "/Library/Preferences/com.apple.dt.Xcode.plist"] {
        assert!(SeatbeltBackend.host_reads(Path::new(yes)), "{yes}");
    }
    for no in ["/Library", "/Library/Keychains/System.keychain", "/Library/Preferences", "/Library/Preferences/com.apple.loginwindow.plist", "/Library/Application Support", "/Library/Logs", "/Library/LaunchDaemons", "/Library/Caches", "/Library/Java/Extensions", "/Library/Developer/CoreSimulator"] {
        assert!(!SeatbeltBackend.host_reads(Path::new(no)), "{no}");
    }
}

#[test]
fn posix_ipc_is_allowed_only_under_pythons_prefixes() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let ipc: Vec<&str> = p.lines().filter(|l| l.contains("ipc-posix")).collect();
    assert_eq!(ipc, ["(allow ipc-posix-sem (ipc-posix-name-prefix \"/mp-\"))", "(allow ipc-posix-shm (ipc-posix-name-prefix \"/psm_\"))"], "{p}");
}

/// A service this host does not run is not counted.
#[test]
#[serial_test::serial]
fn a_sandbox_looks_up_only_the_mach_services_it_is_allowed() {
    let Some(python) = a_python().filter(|_| SeatbeltBackend::available()) else {
        return;
    };
    let names: Vec<&str> = ALLOWED_SERVICES.iter().chain(REFUSED_SERVICES).copied().collect();
    let args: Vec<&str> = ["-c", LOOK_UP].into_iter().chain(names.iter().copied()).collect();
    let outside = found(&control(&python, &args));
    assert!(outside.iter().any(|(name, yes)| *yes && REFUSED_SERVICES.contains(&name.as_str())), "the control found no refused service: {outside:?}");
    let out = sandboxed(&python, &args, &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let inside = found(&out);
    assert_eq!(inside.len(), names.len(), "{inside:?}");
    for ((name, yes), (_, there)) in inside.iter().zip(&outside) {
        let allowed = ALLOWED_SERVICES.contains(&name.as_str());
        assert_eq!(*yes, allowed && *there, "{name}: found in the sandbox {yes}, outside {there}");
    }
}

#[test]
#[serial_test::serial]
fn a_sandbox_cannot_read_librarys_data() {
    if !SeatbeltBackend::available() {
        return;
    }
    let script = r#"for p in /Library/Keychains/System.keychain /Library/Preferences "/Library/Application Support" /Library/LaunchDaemons; do
  if [ -d "$p" ]; then /bin/ls "$p" >/dev/null 2>&1; else /usr/bin/head -c 4 "$p" >/dev/null 2>&1; fi && echo "read $p"
done
/bin/ls /Library/Apple >/dev/null 2>&1 && echo "read /Library/Apple"
"#;
    let outside = text(&control(SH, &["-c", script]).stdout);
    assert!(outside.contains("read /Library/Keychains/System.keychain") && outside.contains("read /Library/Preferences"), "the control reads /Library: {outside}");
    let out = sandboxed(SH, &["-c", script], &[]);
    assert_eq!(text(&out.stdout), "read /Library/Apple\n", "{}", text(&out.stderr));
}

#[test]
#[serial_test::serial]
fn a_sandbox_opens_only_pythons_named_semaphores_and_shared_memory() {
    let Some(python) = a_python().filter(|_| SeatbeltBackend::available()) else {
        return;
    };
    let pid = std::process::id();
    let script = format!(
        r#"import _multiprocessing, os
from _posixshmem import shm_open, shm_unlink
def sem(name):
    try:
        _multiprocessing.SemLock(1, 1, 1, name, True)
        return "opened"
    except OSError:
        return "refused"
def shm(name):
    try:
        os.close(shm_open(name, os.O_CREAT | os.O_RDWR, 0o600))
        shm_unlink(name)
        return "opened"
    except OSError:
        return "refused"
print(sem("/mp-dm{pid}"), sem("/dm-sem-{pid}"), shm("/psm_dm{pid}"), shm("/dm-shm-{pid}"))
"#
    );
    assert_eq!(text(&control(&python, &["-c", &script]).stdout), "opened opened opened opened\n", "the control opens every name");
    let out = sandboxed(&python, &["-c", &script], &[]);
    assert_eq!(text(&out.stdout), "opened refused opened refused\n", "{}", text(&out.stderr));
}

fn runs_the_same(program: &str, args: &[&str], grant: Option<&Path>) {
    let outside = control(program, args);
    assert!(outside.status.success(), "{program} fails outside a sandbox: {}", text(&outside.stderr));
    let out = sandboxed(program, args, grant.as_slice());
    assert!(out.status.success(), "{program} {args:?}: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), text(&outside.stdout), "{program} {args:?}");
}

/// Why: #3561.
fn managed_node() -> Option<(PathBuf, String)> {
    let dir = PathBuf::from(std::env::var_os("HOME")?).join(".darkmux/toolchains");
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|root| root.join("bin/node").is_file()).map(|root| {
        let node = root.join("bin/node").display().to_string();
        (root, node)
    })
}

#[test]
#[serial_test::serial]
fn the_toolchains_still_run_in_a_sandbox() {
    if !SeatbeltBackend::available() {
        return;
    }
    runs_the_same(SH, &["-c", "echo a | /usr/bin/grep a | /usr/bin/sed s/a/b/ | /usr/bin/awk '{print $1}'; /usr/bin/id -un"], None);
    let node_script = "console.log(require('os').userInfo().username, require('child_process').execSync('echo child').toString().trim())";
    if let Some(node) = first_present(&["/opt/homebrew/bin/node", "/usr/local/bin/node"]) {
        runs_the_same(&node, &["--version"], None);
        runs_the_same(&node, &["-e", node_script], None);
    }
    if let Some((root, node)) = managed_node() {
        runs_the_same(&node, &["--version"], Some(&root));
        runs_the_same(&node, &["-e", node_script], Some(&root));
    }
    if let Some(python) = a_python() {
        runs_the_same(&python, &["-c", "1"], None);
        let pool = "import multiprocessing as m\nif __name__ == '__main__':\n    with m.Pool(2) as p: print(sum(p.map(abs, [-1, -2])))\n    import pwd, os; print(pwd.getpwuid(os.getuid()).pw_name)";
        runs_the_same(&python, &["-c", pool], None);
    }
    if developer_tools() {
        runs_the_same("/usr/bin/git", &["--version"], None);
    }
}

/// Go's `crypto/x509` verifies this way; offline.
#[test]
#[serial_test::serial]
fn a_sandbox_verifies_a_certificate_with_the_systems_trust() {
    if !SeatbeltBackend::available() || !Path::new("/usr/bin/security").is_file() || !Path::new("/etc/ssl/cert.pem").is_file() {
        return;
    }
    let script = "/usr/bin/awk '/BEGIN CERT/ { f = 1 } f { print } /END CERT/ { exit }' /etc/ssl/cert.pem > root.pem && /usr/bin/security verify-cert -c root.pem -L -l >/dev/null 2>&1 && echo trusted";
    let here = tempfile::TempDir::new().unwrap();
    let outside = Command::new(SH).args(["-c", script]).current_dir(here.path()).output().unwrap();
    assert_eq!(text(&outside.stdout), "trusted\n", "the control verifies it: {}", text(&outside.stderr));
    let out = sandboxed(SH, &["-c", script], &[]);
    assert_eq!(text(&out.stdout), "trusted\n", "{}", text(&out.stderr));
}

/// Why: #3864.
#[test]
fn process_information_is_denied_but_within_the_sandbox() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let info: Vec<&str> = p.lines().filter(|l| l.contains("process-info")).collect();
    assert_eq!(info, ["(deny process-info*)", "(allow process-info* (target same-sandbox))"], "{p}");
}

/// A read, nothing started or changed.
fn a_loaded_label(domain: &str) -> Option<String> {
    let listing = text(&control("/bin/launchctl", &["print", domain]).stdout);
    let services = listing.split("\tservices = {").nth(1)?;
    services.lines().skip(1).take_while(|l| !l.trim_start().starts_with('}')).filter_map(|l| l.split_whitespace().nth(2)).next().map(str::to_string)
}

/// Why: #3864. Nothing an agent holds is printed here: only exit codes.
#[test]
#[serial_test::serial]
fn a_sandbox_cannot_read_launchds_domains_or_an_agents_environment() {
    if !SeatbeltBackend::available() {
        return;
    }
    let uid = text(&control("/usr/bin/id", &["-u"]).stdout).trim().to_string();
    let domain = format!("gui/{uid}");
    let Some(label) = a_loaded_label(&domain) else {
        return;
    };
    let script = format!(
        "for t in {domain} {domain}/{label} user/{uid} system pid/1; do /bin/launchctl print \"$t\" >/dev/null 2>&1 && echo \"printed $t\"; done; /bin/launchctl blame {domain}/{label} >/dev/null 2>&1 && echo blamed; /bin/launchctl dumpstate >/dev/null 2>&1 && echo dumped; /bin/launchctl print-cache >/dev/null 2>&1 && echo cache; /bin/launchctl print-disabled {domain} >/dev/null 2>&1 && echo disabled; true"
    );
    let outside = text(&control(SH, &["-c", &script]).stdout);
    for printed in [format!("printed {domain}/{label}\n"), "printed system\n".into(), "dumped\n".into(), "cache\n".into(), "disabled\n".into()] {
        assert!(outside.contains(&printed), "the control prints {printed}: {outside}");
    }
    let out = sandboxed(SH, &["-c", &script], &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "", "a sandbox read launchd");
}

#[test]
fn the_process_table_is_not_readable_by_sysctl() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let sysctl: Vec<&str> = p.lines().filter(|l| l.contains("sysctl")).collect();
    assert_eq!(sysctl, ["(allow sysctl-read)", "(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))"], "{p}");
}

/// Prints only whether each was read: never what it holds.
const PROCESS_TABLE: &str = r#"import ctypes, os, sys
libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
def read(*mib):
    names = (ctypes.c_int * len(mib))(*mib)
    size = ctypes.c_size_t(0)
    if libc.sysctl(names, len(mib), None, ctypes.byref(size), None, 0) != 0:
        return "refused"
    buf = ctypes.create_string_buffer(size.value)
    return "read" if libc.sysctl(names, len(mib), buf, ctypes.byref(size), None, 0) == 0 else "refused"
me, other = os.getpid(), int(sys.argv[1])
print(read(1, 49, me), read(1, 49, other), read(1, 14, 1, me), read(1, 14, 1, other), read(1, 14, 0, 0))
"#;

/// Why: #3864.
#[test]
#[serial_test::serial]
fn a_sandbox_cannot_read_another_processs_arguments_and_environment() {
    let Some(python) = a_python().filter(|_| SeatbeltBackend::available()) else {
        return;
    };
    let test = std::process::id().to_string();
    let args = ["-c", PROCESS_TABLE, &test];
    assert_eq!(text(&control(&python, &args).stdout), "read read read read read\n", "the control reads them");
    let out = sandboxed(&python, &args, &[]);
    assert_eq!(text(&out.stdout), "read refused read refused refused\n", "{}", text(&out.stderr));
}

/// Why: #3870.
#[test]
fn launchctl_is_denied_exec_in_the_profile() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/launchctl", &[], &[]), Path::new("/nonexistent-state/s"));
    assert!(p.contains("(deny process-exec (literal \"/bin/launchctl\"))"), "{p}");
    let read_deny = "(deny file-read-data (literal \"/bin/launchctl\"))";
    let deny_pos = p.find(read_deny).unwrap_or_else(|| panic!("missing {read_deny}:\n{p}"));
    let last_allow_read = p.rfind("(allow file-read*").unwrap();
    assert!(deny_pos > last_allow_read, "launchctl file-read-data deny must come after all file-read* allows:\n{p}");
}

/// Why: #3870.
#[test]
#[serial_test::serial]
fn a_sandbox_cannot_exec_launchctl() {
    if !SeatbeltBackend::available() {
        return;
    }
    let outside = control("/bin/launchctl", &["help"]);
    assert!(outside.status.success(), "the control runs launchctl: {}", text(&outside.stderr));
    let script = r#"cp /bin/echo "$TMPDIR/echo-copy" || { echo control-cp-failed; exit 1; }
/bin/launchctl help >/dev/null 2>&1 && echo direct
/BIN/LAUNCHCTL help >/dev/null 2>&1 && echo case-direct
ln -s /bin/launchctl "$TMPDIR/lc" || { echo symlink-setup-failed; exit 1; }
"$TMPDIR/lc" help >/dev/null 2>&1 && echo symlink
cp /bin/launchctl "$TMPDIR/lc-copy" >/dev/null 2>&1 && echo copy-read
cp /BIN/LAUNCHCTL "$TMPDIR/lc-case" >/dev/null 2>&1 && echo case-copy-read
if [ -f "$TMPDIR/lc-copy" ]; then chmod 755 "$TMPDIR/lc-copy" && "$TMPDIR/lc-copy" help >/dev/null 2>&1 && echo copy-exec; fi
true"#;
    let out = sandboxed(SH, &["-c", script], &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "", "a sandbox read or executed launchctl: {}", text(&out.stderr));
}

/// Why: #3864, #3870 (keeps live coverage of `process-info*` now that `launchctl` cannot exec).
#[test]
#[serial_test::serial]
fn a_sandbox_cannot_query_another_process_via_proc_pidinfo() {
    let Some(python) = a_python().filter(|_| SeatbeltBackend::available()) else {
        return;
    };
    let probe = r#"import ctypes, os, sys
lib = ctypes.CDLL("/usr/lib/libproc.dylib")
buf = ctypes.create_string_buffer(256)
def query(pid):
    return "ok" if lib.proc_pidinfo(int(pid), 3, 0, buf, 256) > 0 else "refused"
print(query(os.getpid()), query(sys.argv[1]))
"#;
    let other = std::process::id().to_string();
    assert_eq!(text(&control(&python, &["-c", probe, &other]).stdout), "ok ok\n", "the control reads both");
    let out = sandboxed(&python, &["-c", probe, &other], &[]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout), "ok refused\n", "{}", text(&out.stderr));
}

/// Why: #3867.
#[test]
fn ungranted_profile_denies_system_v_ipc_creation() {
    let mut p = policy("darkmux-dispatch-1", "/bin/echo", &[], &[]);
    let plain = SeatbeltBackend::profile(&p, Path::new("/nonexistent-state/s"));
    assert!(plain.contains("(deny syscall-unix (syscall-number SYS_msgget SYS_msgsys))"), "{plain}");
    assert!(
        plain.contains("(deny syscall-unix (syscall-number SYS_shmget SYS_semget SYS_shmsys SYS_semsys))"),
        "{plain}"
    );
    p.local_server = true;
    let granted = SeatbeltBackend::profile(&p, Path::new("/nonexistent-state/s"));
    assert!(granted.contains("(deny syscall-unix (syscall-number SYS_msgget SYS_msgsys))"), "{granted}");
    assert!(!granted.contains("SYS_shmget"), "a local server needs System V shm/sem: {granted}");
}

/// Why: #3867.
#[test]
#[serial_test::serial]
fn an_ungranted_sandbox_cannot_create_system_v_ipc() {
    if !SeatbeltBackend::available() {
        return;
    }
    let _ipc_lock = super::server_tests::SystemVLock::take();
    let probe = r#"use IPC::SysV qw(IPC_PRIVATE IPC_CREAT IPC_RMID);
my $m = shmget(IPC_PRIVATE, 56, IPC_CREAT | 0600);
my $s = semget(IPC_PRIVATE, 1, IPC_CREAT | 0600);
my $q = msgget(IPC_PRIVATE, IPC_CREAT | 0600);
print "shm=", (defined $m ? $m : -1), " sem=", (defined $s ? $s : -1), " msg=", (defined $q ? $q : -1), "\n";
if ($ENV{CLEANUP}) {
  shmctl($m, IPC_RMID, 0) if defined $m;
  semctl($s, 0, IPC_RMID, 0) if defined $s;
  msgctl($q, IPC_RMID, 0) if defined $q;
}
"#;
    let outside = Command::new("/usr/bin/perl")
        .args(["-e", probe])
        .env("CLEANUP", "1")
        .output()
        .unwrap();
    let out_str = text(&outside.stdout);
    assert!(outside.status.success(), "the control failed: {}", text(&outside.stderr));
    assert!(
        out_str.contains("shm=")
            && out_str.contains("sem=")
            && out_str.contains("msg=")
            && !out_str.contains("shm=-1")
            && !out_str.contains("sem=-1")
            && !out_str.contains("msg=-1"),
        "the control created System V IPC: {out_str}"
    );
    let inside = sandboxed("/usr/bin/perl", &["-e", probe], &[]);
    let in_str = text(&inside.stdout);
    // Why: #3867.
    for tok in in_str.split_whitespace() {
        if let Some(id) = tok.strip_prefix("shm=").filter(|v| *v != "-1") {
            let _ = Command::new("/usr/bin/perl")
                .args(["-e", "use IPC::SysV qw(IPC_RMID); shmctl($ARGV[0], IPC_RMID, 0)", id])
                .status();
        }
        if let Some(id) = tok.strip_prefix("sem=").filter(|v| *v != "-1") {
            let _ = Command::new("/usr/bin/perl")
                .args(["-e", "use IPC::SysV qw(IPC_RMID); semctl($ARGV[0], 0, IPC_RMID, 0)", id])
                .status();
        }
        if let Some(id) = tok.strip_prefix("msg=").filter(|v| *v != "-1") {
            let _ = Command::new("/usr/bin/perl")
                .args(["-e", "use IPC::SysV qw(IPC_RMID); msgctl($ARGV[0], IPC_RMID, 0)", id])
                .status();
        }
    }
    assert!(inside.status.success(), "{}", text(&inside.stderr));
    assert_eq!(in_str.trim(), "shm=-1 sem=-1 msg=-1", "ungranted sandbox created System V IPC");
}
