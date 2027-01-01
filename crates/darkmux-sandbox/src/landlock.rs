//! The Landlock backend: a policy as a process on this Linux host, confined by namespaces and Landlock (#3556).
//! What it cannot hold that Docker does: #3556, #3567 (binds and loopback ports), #3852 (memory refusal).

use crate::{Access, BackendKind, Listed, Mount, Network, Query, SandboxBackend, SandboxHandle, SandboxPolicy};
use darkmux_platform::confine::{Bind, Confinement};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use crate::seatbelt::{canonical, join, sh_quote, SETTLE};
use std::process::{Command, Stdio};

pub const HELPER_ARG: &str = "__darkmux-landlock";

const SH: &str = "/bin/sh";

pub(crate) const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// Never the user's home, `/var`, `/run` or `/tmp`; a link among them (`/bin` to `usr/bin`) stays a link.
const SYSTEM_READ: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32", "/opt"];

/// The rest of `/etc` is granted entry by entry: #3556.
const DENIED_ETC: &[&str] = &[
    "shadow",
    "shadow-",
    "gshadow",
    "gshadow-",
    "sudoers",
    "sudoers.d",
    "ssh",
    "NetworkManager",
    "wireguard",
    "machine-id",
    "credstore",
    "credstore.encrypted",
];

/// The host's `/proc`, `/sys` and `/dev` describe the host, not the sandbox.
const KERNEL_TREES: &[&str] = &["/proc", "/sys", "/dev"];

/// Not `/dev/tty`: the program has no controlling terminal.
const DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/full", "/dev/random", "/dev/urandom"];

/// The same variable Seatbelt's state directory reads.
pub use crate::seatbelt::STATE_DIR_ENV;

/// `$1` the directory, `$2` the rules, `$3` the labels; 125 (Docker's "could not make it") when the name is taken.
/// The rules first, so `remove` knows a directory whose prepare was killed: #3854.
pub(crate) const PREPARE: &str = r#"d=$1
why=$(LC_ALL=C mkdir -m 700 "$d" 2>&1) || { if [ -e "$d" ] || [ -L "$d" ]; then echo "landlock: sandbox $d exists"; else echo "landlock: could not make the sandbox's directory, $d: $why"; fi >&2; exit 125; }
printf '%s' "$2" > "$d/rules" && mkdir -m 700 "$d/tmp" "$d/root" && printf '%s' "$3" > "$d/labels" || { rm -rf "$d"; exit 125; }
"#;

/// The attached launcher; one that cannot record its start removes the sandbox's directory: #3848, #3854.
const LAUNCH: &str = r#"helper=$1; shift
echo $$ > "$d/pid" && sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20 > "$d/started" && [ -s "$d/started" ] || { rm -rf "$d"; exit 125; }
trap : TERM INT HUP
[ -n "$1" ] || { echo "landlock: no program to run (a policy needs an entrypoint)" >&2; rm -rf "$d"; exit 125; }
"$helper" __darkmux-landlock "$d" "$@"
rc=$?
rm -rf "$d"
exit $rc
"#;

const OURS: &str = r#"[ -f "$d/rules" ]"#;

/// Running: the launcher's pid lives and is still that launcher (start time in clock ticks since boot), leaving
/// `$pid` set.
const ALIVE: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && started=$(cat "$d/started" 2>/dev/null) && [ -n "$started" ] && [ "$(sed 's/.*) //' "/proc/$pid/stat" 2>/dev/null | cut -d' ' -f20)" = "$started" ]"#;

/// (#3853) A live pid with no start recorded, even after `SETTLE`: neither signaled nor removed, listed
/// `undecided`, as under Seatbelt.
const UNDECIDED: &str = r#"pid=$(cat "$d/pid" 2>/dev/null) && kill -0 "$pid" 2>/dev/null && [ ! -s "$d/started" ]"#;

pub fn state_root() -> PathBuf {
    match std::env::var_os(STATE_DIR_ENV) {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".darkmux/landlock"),
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LandlockBackend;

impl LandlockBackend {
    /// The kernel is asked once per process (about a millisecond); every later call reads that answer.
    pub fn available() -> Result<(), String> {
        static REFUSAL: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
        match REFUSAL.get_or_init(|| darkmux_platform::current().confine_support().refusal()) {
            None => Ok(()),
            Some(why) => Err(why.clone()),
        }
    }

    /// One per line, in the order the root is built; mounts layered by depth (#3852). `None` when a path cannot be
    /// written as one line.
    pub fn rules(policy: &SandboxPolicy, dir: &Path) -> Option<String> {
        Self::rules_with(policy, dir, Path::new("/etc"))
    }

    fn rules_with(policy: &SandboxPolicy, dir: &Path, etc: &Path) -> Option<String> {
        let mut lines = Self::system_lines()?;
        lines.extend(Self::etc_lines(etc));
        lines.push(format!("rw {}", canonical(&dir.join("tmp")).display()));
        if let Some(program) = policy.entrypoint.as_deref().filter(|e| Path::new(e).is_absolute()) {
            lines.push(format!("ro {}", canonical(Path::new(program)).display()));
        }
        for (host, access) in crate::layered(policy) {
            let access = if access == Access::ReadWrite { "rw" } else { "ro" };
            lines.push(format!("{access} {}", host.display()));
        }
        lines.extend(DEVICES.iter().filter(|d| Path::new(d).exists()).map(|d| format!("dev {d}")));
        match policy.network {
            Network::None | Network::ThisHost => lines.push("net none".to_string()),
            Network::Default => {
                lines.push("net host".to_string());
                lines.extend(policy.ports.iter().map(|p| format!("port {p}")));
            }
        }
        if let Some(workdir) = &policy.workdir {
            lines.push(format!("workdir {workdir}"));
        }
        lines.iter().all(|l| !l.contains('\n')).then(|| lines.iter().map(|l| format!("{l}\n")).collect())
    }

    /// The sandbox's directory and rules, or the command that refuses the policy (#3852: a bad memory limit too).
    fn planned(policy: &SandboxPolicy) -> Result<(PathBuf, String), Box<Command>> {
        if let Some(why) = local_server_refused(policy) {
            return Err(Box::new(refused_because(&why)));
        }
        let dir = dir_of(&policy.name).ok_or_else(|| Box::new(refused(&policy.name)))?;
        if let Some(Err(why)) = policy.limits.memory.as_deref().map(crate::memory_bytes) {
            return Err(Box::new(crate::failing(&why)));
        }
        let rules = Self::rules(policy, &dir).ok_or_else(|| Box::new(refused_because("a path holds a newline")))?;
        Ok((dir, rules))
    }

    /// `None` when a link cannot be read.
    fn system_lines() -> Option<Vec<String>> {
        let mut lines = Vec::new();
        for system in SYSTEM_READ.iter().map(Path::new) {
            match std::fs::symlink_metadata(system) {
                Ok(m) if m.file_type().is_symlink() => {
                    let target = std::fs::read_link(system).ok()?;
                    lines.push(format!("link {}\t{}", system.display(), target.display()));
                }
                Ok(_) => lines.push(format!("ro {}", system.display())),
                Err(_) => {}
            }
        }
        Some(lines)
    }

    /// A link to nowhere grants nothing, and one into the kernel's trees (`/etc/mtab`) is not followed there.
    fn etc_lines(etc: &Path) -> Vec<String> {
        let Ok(entries) = std::fs::read_dir(etc) else { return Vec::new() };
        let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names.retain(|name| {
            let into_kernel = etc.join(name).canonicalize().is_ok_and(|real| KERNEL_TREES.iter().any(|k| real.starts_with(k)));
            !DENIED_ETC.contains(&name.as_str()) && etc.join(name).exists() && !into_kernel
        });
        names.iter().map(|name| format!("ro {}", Path::new("/etc").join(name).display())).collect()
    }

    /// Newlines in a value dropped, so one label stays one line.
    fn labels(policy: &SandboxPolicy) -> String {
        policy.labels.iter().map(|(k, v)| format!("{}={}\n", k.replace('\n', ""), v.replace('\n', ""))).collect()
    }

    /// The policy's environment, a `PATH`, and `HOME` and `TMPDIR` in its own `tmp` when it names none.
    fn environment(policy: &SandboxPolicy, dir: &Path) -> Vec<(String, String)> {
        let mut env = policy.env.clone();
        let tmp = canonical(&dir.join("tmp")).to_string_lossy().into_owned();
        for (key, value) in crate::DEFAULTED_ENV.into_iter().zip([DEFAULT_PATH.to_string(), tmp.clone(), tmp]) {
            if !env.iter().any(|(k, _)| k == key) {
                env.push((key.to_string(), value));
            }
        }
        env
    }

    fn program(policy: &SandboxPolicy) -> Vec<String> {
        let helper = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        std::iter::once(helper).chain(policy.entrypoint.iter().cloned()).chain(policy.command.iter().cloned()).collect()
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

    fn on_dir(handle: &SandboxHandle, script: &str, extra: &[String]) -> Command {
        match dir_of(&handle.id) {
            Some(dir) => {
                let args: Vec<String> = std::iter::once(dir.to_string_lossy().into_owned()).chain(extra.iter().cloned()).collect();
                Self::script(&format!("d=$1\n{script}"), &args, &[("PATH".into(), DEFAULT_PATH.into())])
            }
            None => refused(&handle.id),
        }
    }
}

fn confinement(dir: &Path, rules: &str) -> Result<Confinement, String> {
    let mut c = Confinement { root: dir.join("root"), host_network: true, ..Default::default() };
    for line in rules.lines().filter(|l| !l.is_empty()) {
        add_rule(&mut c, line)?;
    }
    Ok(c)
}

fn add_rule(c: &mut Confinement, line: &str) -> Result<(), String> {
    let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
    match kind {
        "ro" | "rw" => c.binds.push(Bind { path: PathBuf::from(rest), writable: kind == "rw" }),
        "link" => {
            let (path, target) = rest.split_once('\t').ok_or_else(|| format!("not a link: {line}"))?;
            c.links.push((PathBuf::from(path), PathBuf::from(target)));
        }
        "dev" => c.devices.push(PathBuf::from(rest)),
        "net" => c.host_network = rest == "host",
        "port" => c.bind_ports.push(rest.parse().map_err(|_| format!("not a port: {line}"))?),
        "workdir" => c.workdir = Some(PathBuf::from(rest)),
        _ => return Err(format!("not a rule: {line}")),
    }
    Ok(())
}

/// Confines this process as the directory's rules say and execs the program; returns only on failure (125).
/// Run it before any thread starts.
pub fn helper(args: &[OsString]) -> std::process::ExitCode {
    match helper_plan(args) {
        Ok((c, program, env)) => {
            if let Some(env) = env {
                replace_environment(&env);
            }
            let e = darkmux_platform::confine::enter(&c, program);
            eprintln!("landlock: could not start the sandbox: {e}");
        }
        Err(why) => eprintln!("landlock: {why}"),
    }
    std::process::ExitCode::from(125)
}

/// (#3848) A created sandbox's environment comes from its file ([`take_created_env`]).
type Plan<'a> = (Confinement, &'a [OsString], Option<Vec<(String, String)>>);
fn helper_plan(args: &[OsString]) -> Result<Plan<'_>, String> {
    let dir = args.first().map(PathBuf::from).ok_or_else(|| format!("{HELPER_ARG} needs the sandbox's directory"))?;
    let rules = dir.join("rules");
    let c = std::fs::read_to_string(&rules)
        .map_err(|e| e.to_string())
        .and_then(|r| confinement(&dir, &r))
        .map_err(|why| format!("{}: {why}", rules.display()))?;
    Ok((c, &args[1..], take_created_env(&dir)?))
}

/// (#3848) `None` for a sandbox `run` attached, which gets its environment from the launcher.
fn take_created_env(dir: &Path) -> Result<Option<Vec<(String, String)>>, String> {
    let file = dir.join("env");
    match std::fs::read_to_string(&file) {
        Ok(body) => {
            std::fs::remove_file(&file).map_err(|e| format!("{}: {e}", file.display()))?;
            Ok(Some(parse_env_file(&body)))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

/// (#3848) The helper runs it before any thread starts, before it confines itself.
fn replace_environment(env: &[(String, String)]) {
    std::env::vars_os().for_each(|(key, _)| std::env::remove_var(key));
    env.iter().for_each(|(key, value)| std::env::set_var(key, value));
}

/// (#3848) Each `\` written `\\` and each newline `\n`, so a value is kept whole, a trailing `\r` included.
/// A name that is empty or holds `=` is dropped.
fn env_file(env: &[(String, String)]) -> String {
    let valid = env.iter().filter(|(k, _)| !k.is_empty() && !k.contains('='));
    valid.map(|(k, v)| format!("{}\n", format!("{k}={v}").replace('\\', "\\\\").replace('\n', "\\n"))).collect()
}

/// (#3848) Split on `\n` alone, never `str::lines`, which would also eat a value's last `\r`.
fn parse_env_file(body: &str) -> Vec<(String, String)> {
    body.split_terminator('\n').filter_map(|line| unescape_line(line).split_once('=').map(|(k, v)| (k.to_string(), v.to_string()))).collect()
}

fn unescape_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => out.push(if chars.next() == Some('n') { '\n' } else { '\\' }),
            (c, false) => out.push(c),
        }
    }
    out
}

/// For a binary without the multi-call entry (a test binary): it never returns when `args` ask for the helper.
pub fn helper_if_asked(args: Vec<OsString>) {
    if args.get(1).map(|a| a.as_os_str()) != Some(HELPER_ARG.as_ref()) {
        return;
    }
    let _ = helper(&args[2..]);
    std::process::exit(125);
}

/// Leaves alone a directory this backend did not write ([`OURS`]) and one that may still run (#3853).
fn remove_script() -> String {
    format!("{OURS} || exit 0\n{SETTLE}\nif {ALIVE}; then kill -s KILL -- \"-$pid\" 2>/dev/null\nelif {UNDECIDED}; then exit 0\nfi\nrm -rf \"$d\"; exit 0")
}

/// One that may still run but cannot be shown to is `undecided`: neither running nor exited (#3853).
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

pub(crate) fn undecided_sandboxes() -> Vec<crate::seatbelt::Undecided> {
    let root = canonical(&state_root());
    let list = LandlockBackend::script(&list_script(), &[root.to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())]);
    crate::seatbelt::undecided_from(BackendKind::Landlock, &root, list)
}

/// `None` when `name` could leave [`state_root`] (a name is `[A-Za-z0-9][A-Za-z0-9_.-]*`, as Docker's).
fn dir_of(name: &str) -> Option<PathBuf> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric());
    let rest_ok = name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    (first_ok && rest_ok).then(|| canonical(&state_root()).join(name))
}

fn refused_because(why: &str) -> Command {
    let mut cmd = Command::new(SH);
    cmd.arg("-c").arg(r#"echo "landlock: $1" >&2; exit 125"#).arg("sh").arg(why);
    cmd
}

/// Why: #3834.
fn local_server_refused(policy: &SandboxPolicy) -> Option<String> {
    policy.local_server.then(|| crate::local_server_refusal(BackendKind::Landlock)).flatten()
}

fn refused(name: &str) -> Command {
    refused_because(&format!("not a sandbox name: {name}"))
}



impl SandboxBackend for LandlockBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Landlock
    }

    fn default_path(&self) -> Option<&'static str> {
        Some(DEFAULT_PATH)
    }

    fn place(&self, mount: &Mount) -> String {
        canonical(&mount.host).to_string_lossy().into_owned()
    }

    /// (#3847) A home's link into the system is in a home, which the sandbox does not have.
    fn host_reads(&self, path: &Path) -> bool {
        crate::seatbelt::reads_as_given(path, |p| SYSTEM_READ.iter().any(|s| p.starts_with(s)))
    }

    fn host_dir(&self, name: &str) -> Option<PathBuf> {
        dir_of(name)
    }

    fn run(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Landlock, id: policy.name.clone() };
        let (dir, rules) = match Self::planned(policy).and_then(|plan| crate::with_state_root(&state_root(), plan)) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
        let mut args = vec![dir.to_string_lossy().into_owned(), rules, Self::labels(policy)];
        args.extend(Self::program(policy));
        let mut cmd = Self::script(&format!("{PREPARE}shift 3\n{LAUNCH}"), &args, &Self::environment(policy, &dir));
        if !policy.stdin {
            cmd.stdin(Stdio::null());
        }
        (cmd, handle)
    }

    fn create(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle) {
        let handle = SandboxHandle { backend: BackendKind::Landlock, id: policy.name.clone() };
        let (dir, rules) = match Self::planned(policy).and_then(|plan| crate::with_state_root(&state_root(), plan)) {
            Ok(planned) => planned,
            Err(refusal) => return (*refusal, handle),
        };
        // (#3848) The environment rides in this command's own environment into the sandbox's file, never on an argv.
        let env = env_file(&Self::environment(policy, &dir));
        let launch_args: Vec<String> = std::iter::once(dir.to_string_lossy().into_owned()).chain(Self::program(policy)).collect();
        let start = format!("exec {SH} -c {} sh {}\n", sh_quote(&format!("d=$1; shift\n{LAUNCH}")), join(launch_args.iter().map(|a| sh_quote(a))));
        let args = vec![dir.to_string_lossy().into_owned(), rules, Self::labels(policy), start];
        let vars = [("PATH".into(), DEFAULT_PATH.into()), (crate::seatbelt::CREATED_ENV.into(), env)];
        let cmd = Self::script(&format!("{PREPARE}{}", crate::seatbelt::write_created(r#"rm -rf "$d""#)), &args, &vars);
        (cmd, handle)
    }

    fn start(&self, handle: &SandboxHandle) -> Command {
        let mut cmd = Self::on_dir(handle, r#"[ -f "$d/start.sh" ] || { echo "landlock: no created sandbox $d" >&2; exit 125; }
exec /bin/sh "$d/start.sh""#, &[]);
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
  kill -s KILL -- "-$pid" 2>/dev/null
elif {UNDECIDED}; then exit 0
fi
rm -rf "$d"; exit 0"#
        );
        Self::on_dir(handle, &script, &[grace.as_secs().to_string()])
    }

    fn kill(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &format!("{OURS} || exit 1\n{SETTLE}\n{ALIVE} || exit 1\nkill -s KILL -- \"-$pid\" && rm -rf \"$d\""), &[])
    }

    fn remove(&self, handle: &SandboxHandle) -> Command {
        Self::on_dir(handle, &remove_script(), &[])
    }

    /// `N<TAB>name<TAB>state` lines and `L<TAB>key=value` label lines; `parse_list` filters by the query.
    fn list(&self, _query: &Query) -> Command {
        Self::script(&list_script(), &[canonical(&state_root()).to_string_lossy().into_owned()], &[("PATH".into(), DEFAULT_PATH.into())])
    }

    fn parse_list(&self, query: &Query, listing: &str) -> Vec<Listed> {
        crate::seatbelt::parse_listing(BackendKind::Landlock, query, listing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(mounts: Vec<Mount>, network: Network) -> SandboxPolicy {
        SandboxPolicy {
            name: "darkmux-dispatch-1".into(),
            image: "unused".into(),
            network,
            limits: Default::default(),
            labels: vec![("darkmux.host.pid".into(), "7".into())],
            mounts,
            ports: vec![8080],
            stdin: false,
            host_services: Vec::new(),
            refused_ports: Vec::new(),
            host_alias: None,
            user: None,
            env: vec![("A".into(), "1".into())],
            workdir: Some("/nx/ws".into()),
            entrypoint: Some("/bin/echo".into()),
            command: vec!["hi".into()],
            local_server: false,
        }
    }

    fn mount(host: &str, access: Access) -> Mount {
        Mount { host: host.into(), at: "/workspace".into(), access }
    }

    #[test]
    fn the_rules_layer_mounts_in_order_and_skip_etcs_secrets() {
        let etc = tempfile::TempDir::new().unwrap();
        for name in ["hosts", "shadow", "machine-id", "ssh"] {
            std::fs::write(etc.path().join(name), "x").unwrap();
        }
        std::os::unix::fs::symlink("/proc/self/mounts", etc.path().join("mtab")).unwrap();
        let p = policy(vec![mount("/nx/ws", Access::ReadWrite), mount("/nx/ws/.git", Access::ReadOnly)], Network::Default);
        let rules = LandlockBackend::rules_with(&p, Path::new("/nx/state/s"), etc.path()).unwrap();
        let rw = rules.find("rw /nx/ws\n").expect(&rules);
        let ro = rules.find("ro /nx/ws/.git\n").expect(&rules);
        assert!(rw < ro, "the read-only mount comes after the read-write one: {rules}");
        assert!(rules.contains("ro /etc/hosts\n"), "{rules}");
        for secret in ["shadow", "machine-id", "ssh", "mtab"] {
            assert!(!rules.contains(&format!("/etc/{secret}\n")), "{secret} is granted: {rules}");
        }
        assert!(rules.contains("rw /nx/state/s/tmp\n"), "{rules}");
        assert!(rules.contains("net host\nport 8080\n"), "{rules}");
        assert!(rules.ends_with("workdir /nx/ws\n"), "{rules}");
        assert!(!rules.contains("/home"), "no home is granted: {rules}");
    }

    /// Why: #3852.
    #[test]
    fn mounts_are_layered_by_depth_whatever_the_callers_order() {
        let order = |mounts: Vec<Mount>| {
            let rules = LandlockBackend::rules(&policy(mounts, Network::None), Path::new("/nx/s")).unwrap();
            let binds = confinement(Path::new("/nx/s"), &rules).unwrap().binds;
            binds.into_iter().filter(|b| b.path.starts_with("/nx/ws")).map(|b| (b.path.display().to_string(), b.writable)).collect::<Vec<_>>()
        };
        let nested = order(vec![mount("/nx/ws/.git", Access::ReadOnly), mount("/nx/ws", Access::ReadWrite)]);
        assert_eq!(nested, [("/nx/ws".to_string(), true), ("/nx/ws/.git".to_string(), false)]);
        let same = order(vec![mount("/nx/ws", Access::ReadOnly), mount("/nx/ws", Access::ReadWrite)]);
        assert_eq!(same, [("/nx/ws".to_string(), true), ("/nx/ws".to_string(), false)]);
        let writable_inside = order(vec![mount("/nx/ws/out", Access::ReadWrite), mount("/nx/ws", Access::ReadOnly)]);
        assert_eq!(writable_inside, [("/nx/ws".to_string(), false), ("/nx/ws/out".to_string(), true)]);
    }

    /// Why: #3852.
    #[test]
    fn a_plan_refuses_a_bad_name_or_memory_limit() {
        let last_arg = |cmd: Box<Command>| cmd.get_args().last().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
        let mut p = policy(Vec::new(), Network::None);
        for good in [None, Some("4g")] {
            p.limits.memory = good.map(str::to_string);
            let (dir, rules) = LandlockBackend::planned(&p).unwrap_or_else(|_| panic!("{good:?} was refused"));
            assert!(dir.ends_with("darkmux-dispatch-1") && rules.contains("net none\n"), "{dir:?} {rules}");
        }
        for (bad, why) in [("0", "`0` is below the 6m"), ("lots", "`lots` is not a size")] {
            p.limits.memory = Some(bad.into());
            let refusal = LandlockBackend::planned(&p).expect_err(bad);
            assert!(last_arg(refusal).contains(why), "{bad}");
        }
        p.name = "../escape".into();
        assert!(last_arg(LandlockBackend::planned(&p).expect_err("an escaping name")).contains("../escape"));
    }

    /// Why: #3852.
    #[test]
    #[serial_test::serial]
    fn run_and_create_refuse_a_memory_limit_that_is_not_one() {
        let _state = StateDir::new();
        let mut p = policy(Vec::new(), Network::None);
        p.limits.memory = Some("lots".into());
        for (verb, (cmd, handle)) in [("run", LandlockBackend.run(&p)), ("create", LandlockBackend.create(&p))] {
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(args.last().is_some_and(|a| a.contains("`lots` is not a size")), "{verb}: {args:?}");
            assert_eq!(handle.id, "darkmux-dispatch-1", "{verb}");
        }
    }

    #[test]
    fn no_network_grants_no_port_and_a_newline_is_refused() {
        let rules = LandlockBackend::rules(&policy(Vec::new(), Network::None), Path::new("/nx/s")).unwrap();
        assert!(rules.contains("net none\n") && !rules.contains("port "), "{rules}");
        let bad = policy(vec![mount("/nx/a\nrw /", Access::ReadOnly)], Network::None);
        assert_eq!(LandlockBackend::rules(&bad, Path::new("/nx/s")), None);
    }

    #[test]
    fn the_helper_reads_the_rules_back() {
        let c = confinement(Path::new("/s"), "link /bin\tusr/bin\nro /usr\nrw /w\ndev /dev/null\nnet none\nworkdir /w\n").unwrap();
        assert_eq!(c.root, PathBuf::from("/s/root"));
        assert_eq!(c.links, [(PathBuf::from("/bin"), PathBuf::from("usr/bin"))]);
        assert_eq!(c.binds, [Bind { path: "/usr".into(), writable: false }, Bind { path: "/w".into(), writable: true }]);
        assert!(!c.host_network);
        assert_eq!(c.workdir, Some(PathBuf::from("/w")));
        assert!(confinement(Path::new("/s"), "mount /x\n").is_err());
    }

    #[test]
    fn a_rule_it_cannot_read_is_refused_naming_it() {
        let c = confinement(Path::new("/s"), "net host\nport 8080\n").unwrap();
        assert!(c.host_network);
        assert_eq!(c.bind_ports, [8080]);
        assert_eq!(confinement(Path::new("/s"), "port http\n").unwrap_err(), "not a port: port http");
        assert_eq!(confinement(Path::new("/s"), "link /bin\n").unwrap_err(), "not a link: link /bin");
    }

    #[test]
    fn the_environment_adds_path_home_and_tmpdir_only_where_unset() {
        let dir = tempfile::TempDir::new().unwrap();
        let tmp = canonical(&dir.path().join("tmp")).to_string_lossy().into_owned();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let mut p = policy(Vec::new(), Network::None);
        assert_eq!(
            LandlockBackend::environment(&p, dir.path()),
            [pair("A", "1"), pair("PATH", DEFAULT_PATH), pair("HOME", &tmp), pair("TMPDIR", &tmp)]
        );
        p.env = vec![pair("PATH", "/mine"), pair("HOME", "/h")];
        assert_eq!(LandlockBackend::environment(&p, dir.path()), [pair("PATH", "/mine"), pair("HOME", "/h"), pair("TMPDIR", &tmp)]);
    }

    /// Why: #3575 (an exit code alone could not tell these apart).
    #[test]
    fn the_helper_refuses_what_it_cannot_start() {
        let refused = |args: &[OsString]| format!("{:?}", helper(args)) == format!("{:?}", std::process::ExitCode::from(125));
        let why = |args: &[OsString]| helper_plan(args).err().unwrap_or_default();
        let dir = tempfile::TempDir::new().unwrap();
        let at = || dir.path().as_os_str().to_owned();
        assert!(refused(&[]));
        assert!(why(&[]).contains("needs the sandbox's directory"), "{}", why(&[]));
        assert!(refused(&[at()]), "no rules");
        assert!(why(&[at()]).contains("rules"), "{}", why(&[at()]));
        std::fs::write(dir.path().join("rules"), "mount /x\n").unwrap();
        assert!(refused(&[at()]), "not a rule");
        assert!(why(&[at()]).contains("mount /x"), "{}", why(&[at()]));
        std::fs::write(dir.path().join("rules"), "net none\n").unwrap();
        assert!(refused(&[at()]), "nothing to run");
        let args = [at(), OsString::from("sh"), OsString::from("-c")];
        let (_, program, _) = helper_plan(&args).expect("a rules file it can read");
        assert_eq!(program, &args[1..]);
    }

    /// Why: #3848.
    #[test]
    #[serial_test::serial]
    fn a_created_sandboxs_environment_is_on_no_argv() {
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let mut p = policy(Vec::new(), Network::None);
        p.env = vec![("API_KEY".into(), "sk-live-s3cr3t\\n 'q'\nline two".into()), ("odd.name-1".into(), "v".into())];
        let (create, handle) = LandlockBackend.create(&p);
        let start = LandlockBackend.start(&handle);
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        for (name, cmd) in [("create", &create), ("start", &start)] {
            let argv: Vec<String> = std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(argv.iter().all(|a| !a.contains("sk-live-s3cr3t")), "{name} puts the value on its argv: {argv:?}");
        }
        let file = create.get_envs().find(|(k, _)| *k == crate::seatbelt::CREATED_ENV).and_then(|(_, v)| v).expect("create carries the file");
        let dir = canonical(root.path()).join("darkmux-dispatch-1");
        assert_eq!(parse_env_file(&file.to_string_lossy()), LandlockBackend::environment(&p, &dir), "every variable, whole");
    }

    /// Why: #3848.
    #[test]
    fn the_helper_takes_a_created_sandboxs_environment_file() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::write(dir.path().join("rules"), "net none\n").unwrap();
        let args = [dir.path().as_os_str().to_owned(), OsString::from("env")];
        assert_eq!(helper_plan(&args).expect("rules").2, None, "no file: the environment it was started with");
        let env = vec![("K".to_string(), "a\\nb\nc".to_string()), ("CR".to_string(), "line\r".to_string()), ("PATH".to_string(), "/x".to_string())];
        std::fs::write(dir.path().join("env"), env_file(&env)).unwrap();
        assert_eq!(helper_plan(&args).expect("rules").2, Some(env));
        assert!(!dir.path().join("env").exists(), "the file outlived its reading");
    }

    /// Why: #3848. nextest runs each test in a process of its own; the environment is put back regardless.
    #[test]
    #[serial_test::serial]
    fn the_helpers_environment_becomes_exactly_the_sandboxs() {
        let before: Vec<(String, String)> = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
        assert!(before.iter().any(|(k, _)| k == "PATH"), "the probe needs a variable the process has");
        replace_environment(&[("K".to_string(), "a\nb".to_string())]);
        let after: Vec<(String, String)> = std::env::vars().collect();
        replace_environment(&before);
        assert_eq!(after, [("K".to_string(), "a\nb".to_string())]);
    }

    /// Why: #3848, #3854.
    #[test]
    fn a_created_sandbox_that_cannot_record_its_start_leaves_no_directory() {
        // "nothing": on a host with no `/proc` the start reads empty, which is no record either: #3873.
        let no_proc = (!Path::new("/proc/self/stat").exists()).then_some("nothing");
        for blocked in ["pid", "started"].into_iter().chain(no_proc) {
            let root = tempfile::TempDir::new().unwrap();
            let d = root.path().join("darkmux-created");
            std::fs::create_dir_all(d.join(blocked)).unwrap();
            std::fs::write(d.join("rules"), "net none\n").unwrap();
            std::fs::write(d.join("env"), "K=v\n").unwrap();
            let out = Command::new(SH).arg("-c").arg(format!("d=$1; shift\n{LAUNCH}")).args(["sh", &d.to_string_lossy(), "/nonexistent-helper", "/bin/echo"]).output().unwrap();
            assert_eq!(out.status.code(), Some(125), "{blocked}: {out:?}");
            assert!(!d.exists(), "{blocked} blocked: the directory outlived the launcher");
        }
    }

    #[test]
    fn other_arguments_do_not_start_the_helper() {
        helper_if_asked(vec!["darkmux".into(), "dispatch".into()]);
        helper_if_asked(Vec::new());
    }

    /// Why: #3853.
    #[test]
    #[serial_test::serial]
    fn kill_stop_and_remove_never_signal_a_process_that_reused_the_pid() {
        use std::os::unix::process::CommandExt;
        let root = tempfile::TempDir::new().unwrap();
        let prev = std::env::var_os(STATE_DIR_ENV);
        unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
        let backend = LandlockBackend;
        type Plan = fn(&LandlockBackend, &SandboxHandle) -> Command;
        let lifecycle: [(&str, Plan); 3] = [
            ("kill", |b, h| b.kill(h)),
            ("stop", |b, h| b.stop(h, std::time::Duration::ZERO)),
            ("remove", |b, h| b.remove(h)),
        ];
        let (mut signaled, mut kept) = (Vec::new(), Vec::new());
        for (verb, command) in lifecycle {
            let name = format!("darkmux-reused-{verb}");
            let d = root.path().join(&name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("rules"), "net none\n").unwrap();
            let mut other = Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
            std::fs::write(d.join("pid"), other.id().to_string()).unwrap();
            std::fs::write(d.join("started"), "1\n").unwrap();
            let handle = SandboxHandle { backend: BackendKind::Landlock, id: name };
            let _ = command(&backend, &handle).status().unwrap();
            if verb != "kill" && d.exists() {
                kept.push(verb);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            if other.try_wait().unwrap().is_some() {
                signaled.push(verb);
            }
            let _ = other.kill();
            let _ = other.wait();
        }
        unsafe {
            match prev {
                Some(v) => std::env::set_var(STATE_DIR_ENV, v),
                None => std::env::remove_var(STATE_DIR_ENV),
            }
        }
        assert!(signaled.is_empty(), "signaled a process that reused the pid: {signaled:?}");
        assert!(kept.is_empty(), "kept a gone sandbox's directory: {kept:?}");
    }

    struct StateDir {
        root: tempfile::TempDir,
        prev: Option<OsString>,
    }

    impl StateDir {
        fn new() -> Self {
            let root = tempfile::TempDir::new().unwrap();
            let prev = std::env::var_os(STATE_DIR_ENV);
            unsafe { std::env::set_var(STATE_DIR_ENV, root.path()) };
            StateDir { root, prev }
        }

        fn sandbox(&self, name: &str) -> (PathBuf, SandboxHandle) {
            let d = self.root.path().join(name);
            std::fs::create_dir(&d).unwrap();
            std::fs::write(d.join("rules"), "net none\n").unwrap();
            (d, SandboxHandle { backend: BackendKind::Landlock, id: name.to_string() })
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

    /// Why: #3853.
    #[test]
    #[serial_test::serial]
    fn a_live_pid_with_no_start_recorded_is_never_removed_unkilled() {
        use std::os::unix::process::CommandExt;
        let state = StateDir::new();
        type Plan = fn(&SandboxHandle) -> Command;
        let lifecycle: [(&str, Plan); 3] = [
            ("stop", |h| LandlockBackend.stop(h, std::time::Duration::ZERO)),
            ("kill", |h| LandlockBackend.kill(h)),
            ("remove", |h| LandlockBackend.remove(h)),
        ];
        let mut launcher = Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let mut deleted = Vec::new();
        for (verb, command) in lifecycle {
            let (d, handle) = state.sandbox(&format!("darkmux-early-{verb}"));
            std::fs::write(d.join("pid"), launcher.id().to_string()).unwrap();
            let _ = command(&handle).status().unwrap();
            if !d.exists() {
                deleted.push(verb);
            }
        }
        let listing = String::from_utf8_lossy(&LandlockBackend.list(&Query::labeled("x")).output().unwrap().stdout).into_owned();
        let survived = launcher.try_wait().unwrap().is_none();
        let _ = launcher.kill();
        let _ = launcher.wait();
        assert!(deleted.is_empty(), "deleted a live sandbox's directory: {deleted:?}");
        assert!(survived, "signaled a pid with no start recorded");
        assert!(listing.contains("N\tdarkmux-early-stop\tundecided\n"), "{listing}");
    }

    /// Why: #3873. Named, with a remedy that kills nothing; one whose launcher is gone is not.
    #[test]
    #[serial_test::serial]
    fn an_undecided_sandbox_is_named_with_its_pid() {
        let state = StateDir::new();
        let (d, _) = state.sandbox("darkmux-undecided");
        let (gone, _) = state.sandbox("darkmux-gone");
        std::fs::write(d.join("pid"), std::process::id().to_string()).unwrap();
        std::fs::write(gone.join("pid"), a_dead_pid()).unwrap();
        let found = undecided_sandboxes();
        assert_eq!(found.iter().map(|u| (u.backend, u.name.as_str(), u.pid)).collect::<Vec<_>>(), [(BackendKind::Landlock, "darkmux-undecided", Some(std::process::id()))]);
        let remedy = found[0].remedy();
        assert!(remedy.starts_with("Landlock sandbox `darkmux-undecided`") && remedy.contains("rm -rf ") && !remedy.contains("older darkmux"), "{remedy}");
    }

    fn a_dead_pid() -> String {
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        child.wait().unwrap();
        child.id().to_string()
    }

    /// Why: #3873. A launcher killed between its two records: nothing is left to write the second.
    #[test]
    #[serial_test::serial]
    fn a_dead_launcher_with_no_start_recorded_is_removed_at_once() {
        let state = StateDir::new();
        let (d, handle) = state.sandbox("darkmux-died-early");
        std::fs::write(d.join("pid"), a_dead_pid()).unwrap();
        let began = std::time::Instant::now();
        assert!(LandlockBackend.remove(&handle).status().unwrap().success());
        assert!(began.elapsed() < std::time::Duration::from_secs(1), "waited {:?} for a dead launcher", began.elapsed());
        assert!(!d.exists());
    }

    fn recorded(file: &Path) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !std::fs::read_to_string(file).is_ok_and(|s| !s.trim().is_empty()) {
            assert!(std::time::Instant::now() < until, "the launcher never wrote {}", file.display());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Why: #3853, #3946.
    #[test]
    #[serial_test::serial]
    fn an_early_stop_waits_for_the_start_then_stops_the_sandbox() {
        use std::os::unix::process::CommandExt;
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let state = StateDir::new();
        for (n, shell) in crate::shells::present().into_iter().enumerate() {
            let (d, handle) = state.sandbox(&format!("darkmux-early-start-{n}"));
            let launch = "d=$1; echo $$ > \"$d/pid\"; sleep 0.5; sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20 > \"$d/started\"; exec sleep 30";
            let mut launcher = crate::shells::Reaped::new(Command::new(SH).arg("-c").arg(launch).arg("sh").arg(&d).process_group(0).spawn().unwrap());
            recorded(&d.join("pid"));
            let _ = crate::shells::under(&shell, &LandlockBackend.stop(&handle, std::time::Duration::ZERO)).status().unwrap();
            assert!(launcher.ends_within(std::time::Duration::from_secs(5)), "the sandbox was left running under {}", shell.display());
            assert!(!d.exists(), "its directory outlived the stop under {}", shell.display());
        }
    }

    /// Why: #3946.
    #[test]
    #[serial_test::serial]
    fn every_ending_verb_ends_a_running_sandbox_under_every_shell() {
        use std::os::unix::process::CommandExt;
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let state = StateDir::new();
        type Plan = fn(&SandboxHandle) -> Command;
        let verbs: [(&str, Plan, &str); 4] = [
            ("graceful-stop", |h| LandlockBackend.stop(h, std::time::Duration::from_secs(8)), ""),
            ("stop", |h| LandlockBackend.stop(h, std::time::Duration::ZERO), "trap '' TERM; "),
            ("kill", |h| LandlockBackend.kill(h), "trap '' TERM; "),
            ("remove", |h| LandlockBackend.remove(h), "trap '' TERM; "),
        ];
        let mut left = Vec::new();
        for (n, shell) in crate::shells::present().into_iter().enumerate() {
            for (verb, plan, ignore) in verbs {
                let (d, handle) = state.sandbox(&format!("darkmux-ending-{verb}-{n}"));
                let launch = format!("d=$1; echo $$ > \"$d/pid\"; sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20 > \"$d/started\"; {ignore}exec sleep 30");
                let mut launcher = crate::shells::Reaped::new(Command::new(SH).arg("-c").arg(launch).arg("sh").arg(&d).process_group(0).spawn().unwrap());
                recorded(&d.join("started"));
                let began = std::time::Instant::now();
                let status = crate::shells::under(&shell, &plan(&handle)).status().unwrap();
                let prompt = began.elapsed() < std::time::Duration::from_secs(5);
                if !(prompt && launcher.ends_within(std::time::Duration::from_secs(5)) && status.success() && !d.exists()) {
                    left.push(format!("{verb} under {}", shell.display()));
                }
            }
        }
        assert!(left.is_empty(), "left a running sandbox: {left:?}");
    }

    /// The check above fails for a reused pid, not for every pid; a host without `/proc` has nothing to check.
    #[test]
    fn the_start_time_check_knows_a_live_launcher() {
        if !Path::new("/proc/self/stat").exists() {
            return;
        }
        let root = tempfile::TempDir::new().unwrap();
        let d = root.path().join("darkmux-pr-2");
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("rules"), "net none\n").unwrap();
        let script = format!("d=$1\necho $$ > \"$d/pid\" && sed 's/.*) //' /proc/$$/stat | cut -d' ' -f20 > \"$d/started\"\n{ALIVE} && echo alive");
        let out = Command::new(SH).arg("-c").arg(script).arg("sh").arg(&d).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "alive");
    }

    #[test]
    fn a_directory_it_did_not_write_is_never_listed_or_removed() {
        let root = tempfile::TempDir::new().unwrap();
        let (ours, theirs) = (root.path().join("darkmux-x"), root.path().join("quick-coding"));
        std::fs::create_dir_all(&ours).unwrap();
        std::fs::write(ours.join("rules"), "net none\n").unwrap();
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

    /// Why: #3854.
    #[test]
    #[serial_test::serial]
    fn a_sandbox_that_fails_before_its_program_starts_leaves_no_directory() {
        let _state = StateDir::new();
        let bin = tempfile::TempDir::new().unwrap();
        let mut wrong = Vec::new();
        for (verb, blocked) in [("run", "rules"), ("run", "tmp"), ("run", "labels"), ("run", "pid"), ("run", "started"), ("create", "rules"), ("create", "tmp"), ("create", "labels"), ("create", "env"), ("create", "start.sh")] {
            let p = policy(Vec::new(), Network::None);
            let (mut cmd, _) = if verb == "run" { LandlockBackend.run(&p) } else { LandlockBackend.create(&p) };
            cmd.env("PATH", crate::shells::path_with_mkdir(bin.path(), &format!("/bin/mkdir \"$3/{blocked}\""), ":"));
            let out = cmd.output().unwrap();
            let d = dir_of(&p.name).unwrap();
            if out.status.code() != Some(125) || d.exists() {
                wrong.push(format!("{verb} with {blocked} blocked: {:?}, directory left: {}", out.status.code(), d.exists()));
            }
            let _ = std::fs::remove_dir_all(&d);
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// Why: #3854. SIGKILL runs no cleanup, so the directory must already be one `remove` knows.
    #[test]
    #[serial_test::serial]
    fn a_prepare_that_is_killed_leaves_a_directory_remove_clears() {
        let _state = StateDir::new();
        let bin = tempfile::TempDir::new().unwrap();
        let p = policy(Vec::new(), Network::None);
        let d = dir_of(&p.name).unwrap();
        let (mut cmd, handle) = LandlockBackend.create(&p);
        let out = cmd.env("PATH", crate::shells::path_with_mkdir(bin.path(), ":", "kill -KILL $PPID; exit 1")).output().unwrap();
        assert!(out.status.code().is_none() && d.is_dir(), "the probe did not cut the prepare short: {out:?}");
        assert!(LandlockBackend.remove(&handle).status().unwrap().success());
        assert!(!d.exists(), "remove left the directory");
    }

    /// Why: #3854.
    #[test]
    #[serial_test::serial]
    fn a_taken_name_is_refused_with_its_directory_kept() {
        let _state = StateDir::new();
        let p = policy(Vec::new(), Network::None);
        let d = dir_of(&p.name).unwrap();
        std::fs::create_dir_all(d.join("tmp/work")).unwrap();
        for (mut cmd, _) in [LandlockBackend.run(&p), LandlockBackend.create(&p)] {
            let out = cmd.output().unwrap();
            assert_eq!(out.status.code(), Some(125), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("exists"), "{out:?}");
            assert!(d.join("tmp/work").is_dir(), "deleted another sandbox's directory");
        }
    }

    #[test]
    fn a_local_server_is_refused_before_anything_runs() {
        let mut p = policy(Vec::new(), Network::None);
        p.local_server = true;
        for (cmd, _) in [LandlockBackend.run(&p), LandlockBackend.create(&p)] {
            let script = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ");
            assert!(script.contains("cannot run a local server") && !script.contains("mkdir"), "{script}");
            assert!(script.contains("darkmux config set runtime.sandbox docker"), "{script}");
        }
        p.local_server = false;
        let (cmd, _) = LandlockBackend.run(&p);
        assert!(cmd.get_args().any(|a| a.to_string_lossy().contains("mkdir")), "a plain policy is planned");
    }

    #[test]
    fn a_name_that_leaves_the_state_dir_is_refused() {
        for bad in ["../x", "a/b", "", ".x", "-x"] {
            assert!(dir_of(bad).is_none(), "{bad}");
        }
        assert!(dir_of("darkmux-dispatch-a.b_c-1").is_some());
    }
}
