//! (#3845) What a Seatbelt sandbox reaches of this host beyond its files and
//! network: the Mach services it may look up, what of `/Library` it reads,
//! and the POSIX named semaphores and shared memory it may open. Each live
//! case runs the same probe outside the sandbox first (the control), so a
//! probe that cannot succeed anywhere never passes as a refusal. Skipped
//! where `sandbox-exec` is missing; a toolchain that is not installed is
//! not run.

use super::*;
use std::process::Output;

/// Sets [`STATE_DIR_ENV`] for the test's life, then puts it back.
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

/// A dispatch-shaped policy (no network needed: none of these rules depends
/// on it) running `program` with `args`, its `mounts` read-only.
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

/// `program` with `args` in a sandbox (its stdout piped, as every caller's
/// is), each of `mounts` read-only, working in a workspace of its own, as a
/// dispatch does.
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

/// The same program outside any sandbox: the control.
fn control(program: &str, args: &[&str]) -> Output {
    Command::new(program).args(args).output().unwrap()
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

/// The first of `paths` that exists.
fn first_present(paths: &[&str]) -> Option<String> {
    paths.iter().find(|p| Path::new(p).is_file()).map(|p| p.to_string())
}

/// Whether the system's developer tools are installed, so the `xcrun`
/// shims (`/usr/bin/git`, `/usr/bin/python3`) run rather than ask to
/// install them (which opens a dialog).
fn developer_tools() -> bool {
    Command::new("/usr/bin/xcode-select").arg("-p").output().is_ok_and(|o| o.status.success())
}

/// A Python 3 that runs in a sandbox with no grant: Homebrew's, else the
/// system's shim when the developer tools are there.
fn a_python() -> Option<String> {
    first_present(&["/opt/homebrew/bin/python3", "/usr/local/bin/python3"]).or_else(|| developer_tools().then(|| "/usr/bin/python3".to_string()))
}

/// Looks up each Mach service named in `argv` from the bootstrap port and
/// prints the name and `bootstrap_look_up`'s result (0 when found).
const LOOK_UP: &str = r#"import ctypes, sys
lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
port = ctypes.c_uint.in_dll(lib, "bootstrap_port")
look = lib.bootstrap_look_up
look.argtypes = [ctypes.c_uint, ctypes.c_char_p, ctypes.POINTER(ctypes.c_uint)]
for name in sys.argv[1:]:
    found = ctypes.c_uint(0)
    print(name, look(port.value, name.encode(), ctypes.byref(found)))
"#;

/// User-session and system services a sandbox must not reach: Launch
/// Services, the clipboard, the window server, privacy consent, Apple
/// events, the keychain, the user's preferences agent, the per-user
/// directory helper, notifications, the log daemon, and the system trust
/// daemon (when it can be looked up, the Security framework's trust
/// evaluation fails instead of falling back to the agent; measured).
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

/// Each service in `out`'s lines, with whether its lookup found it.
fn found(out: &Output) -> Vec<(String, bool)> {
    text(&out.stdout).lines().filter_map(|l| l.rsplit_once(' ')).map(|(name, kr)| (name.to_string(), kr == "0")).collect()
}

/// The profile allows a Mach lookup only by name, and only these two (the
/// names are spelled here, not read from [`ALLOWED_SERVICES`], so adding one
/// there fails this test until it is measured and written here too).
#[test]
fn mach_lookup_is_allowed_only_for_the_named_services() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let lookups: Vec<&str> = p.lines().filter(|l| l.contains("mach-lookup")).collect();
    assert_eq!(lookups, ["(allow mach-lookup (global-name \"com.apple.system.opendirectoryd.libinfo\") (global-name \"com.apple.trustd.agent\"))"], "{p}");
}

/// Of `/Library`, a sandbox reads only what toolchains read: never its
/// keychains, preferences, application support, logs or launch daemons.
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

/// POSIX named semaphores and shared memory open only under Python's own
/// prefixes: never every name the user holds.
#[test]
fn posix_ipc_is_allowed_only_under_pythons_prefixes() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let ipc: Vec<&str> = p.lines().filter(|l| l.contains("ipc-posix")).collect();
    assert_eq!(ipc, ["(allow ipc-posix-sem (ipc-posix-name-prefix \"/mp-\"))", "(allow ipc-posix-shm (ipc-posix-name-prefix \"/psm_\"))"], "{p}");
}

/// A sandbox finds the services it is allowed and none of the others the
/// control finds (a service this host does not run is not counted).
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

/// A sandbox cannot read `/Library`'s data (the system keychain, the
/// host's preferences, application support, launch daemons), which the
/// control can; it still reads what toolchains need there.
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

/// Named semaphores and shared memory open under Python's prefixes and
/// under no other name, which the control opens.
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

/// What `program` with `args` prints in a sandbox and outside one, `grant`
/// read-only (as a toolchain's folder is): the same.
fn runs_the_same(program: &str, args: &[&str], grant: Option<&Path>) {
    let outside = control(program, args);
    assert!(outside.status.success(), "{program} fails outside a sandbox: {}", text(&outside.stderr));
    let out = sandboxed(program, args, grant.as_slice());
    assert!(out.status.success(), "{program} {args:?}: {}", text(&out.stderr));
    assert_eq!(text(&out.stdout), text(&outside.stdout), "{program} {args:?}");
}

/// darkmux's own Node (#3561) when one is installed: its release folder and
/// its `node`.
fn managed_node() -> Option<(PathBuf, String)> {
    let dir = PathBuf::from(std::env::var_os("HOME")?).join(".darkmux/toolchains");
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find(|root| root.join("bin/node").is_file()).map(|root| {
        let node = root.join("bin/node").display().to_string();
        (root, node)
    })
}

/// The toolchains still run: the shell's own programs and the user's name,
/// Node, Python (its locks and pools too, which need the semaphores) and
/// git, each that is installed.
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

/// A program that verifies TLS with the system's Security framework (Go's
/// `crypto/x509` does) still can: a root of the system's bundle verifies
/// against the system's trust settings, offline. It needs the user's trust
/// agent ([`ALLOWED_SERVICES`]); without it, verification fails.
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

/// The profile denies information about any process outside the sandbox,
/// by an explicit rule (launchd reads it, where the default deny does not
/// hold it back), and allows it within: the deny first, so the allow wins.
#[test]
fn process_information_is_denied_but_within_the_sandbox() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let info: Vec<&str> = p.lines().filter(|l| l.contains("process-info")).collect();
    assert_eq!(info, ["(deny process-info*)", "(allow process-info* (target same-sandbox))"], "{p}");
}

/// A label loaded in the user's launchd domain, read from the domain's
/// listing outside the sandbox (a read, nothing started or changed).
fn a_loaded_label(domain: &str) -> Option<String> {
    let listing = text(&control("/bin/launchctl", &["print", domain]).stdout);
    let services = listing.split("\tservices = {").nth(1)?;
    services.lines().skip(1).take_while(|l| !l.trim_start().starts_with('}')).filter_map(|l| l.split_whitespace().nth(2)).next().map(str::to_string)
}

/// (#3845) launchd answers what is asked over the bootstrap port every
/// process holds, which no Mach lookup rule sees, but it asks the sandbox
/// whether the caller may have process information: so a sandbox cannot
/// list the user's launchd domain, the system's, or one agent (whose
/// `print` shows its environment variables, values included), nor dump
/// launchd's state, its cache or its disabled services, which the control
/// can. Nothing an agent holds is printed here: only exit codes.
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

/// The profile reads every sysctl but the process table (`kern.proc*`,
/// `kern.procargs2` among them), written after the allow.
#[test]
fn the_process_table_is_not_readable_by_sysctl() {
    let p = SeatbeltBackend::profile(&policy("darkmux-dispatch-1", "/bin/echo", &[], &[]), Path::new("/nonexistent-state/s"));
    let sysctl: Vec<&str> = p.lines().filter(|l| l.contains("sysctl")).collect();
    assert_eq!(sysctl, ["(allow sysctl-read)", "(deny sysctl-read (sysctl-name-prefix \"kern.proc\"))"], "{p}");
}

/// Reads, by `sysctl`, the arguments and environment (`KERN_PROCARGS2`) and
/// the process entry (`KERN_PROC_PID`) of itself and of the process named
/// in `argv[1]`, and the whole process table (`KERN_PROC_ALL`), printing
/// only whether each was read: never what it holds.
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

/// (#3845) A sandbox cannot read another process's arguments and
/// environment (an agent's API tokens, a shell's), its process entry, or the
/// process table, which the control can; it still reads its own.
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
