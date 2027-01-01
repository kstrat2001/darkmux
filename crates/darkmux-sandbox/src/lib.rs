//! Isolation as a seam: a policy, the handle of a sandbox that runs, and the backend that plans it (#3112).
//! What every backend always does and a policy cannot turn off: `CLAUDE.md` beside this crate.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::process::Command;

pub mod docker;
pub use docker::DockerBackend;
pub mod seatbelt;
pub use seatbelt::{sh_quote, SeatbeltBackend};
pub mod landlock;
pub use landlock::LandlockBackend;
pub mod toolchain;
pub mod host_leaders;
pub use host_leaders::host_sandbox_launchers;

/// What a sandbox on the host sets itself when its policy names none; a caller's own variables refuse these: #3846.
pub const DEFAULTED_ENV: [&str; 3] = ["PATH", "HOME", "TMPDIR"];

#[cfg(test)]
mod docker_calls;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    ReadOnly,
    ReadWrite,
}

/// A mount at a path inside an earlier mount is layered over it. Seatbelt and Landlock cannot place it at
/// another path, only allow or deny a host path where it is: #3112.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub host: PathBuf,
    pub at: String,
    pub access: Access,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Network {
    /// No interface but loopback.
    None,
    Default,
    /// (#3312) This machine's own addresses only, and of its services what `Default` reaches: no other machine,
    /// no name lookup. A backend that cannot hold it ([`holds_this_host_only`]) gives no network instead.
    ThisHost,
}

/// (#3312) Landlock filters a port, never an address; Docker's container reaches this machine only over a network
/// that reaches the rest too.
pub fn holds_this_host_only(kind: BackendKind) -> bool {
    kind == BackendKind::Seatbelt
}

/// `None` leaves the backend's own. How far each backend holds them: #3643 (Seatbelt), #3556 (Landlock).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Limits {
    /// Docker's size syntax (`4g`); a backend that holds memory refuses a value that is not one.
    pub memory: Option<String>,
    pub pids: Option<u64>,
}

/// Everything a sandbox may see and do. Nothing outside it is granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    /// Unique on this machine; its handle's id.
    pub name: String,
    pub image: String,
    pub network: Network,
    pub limits: Limits,
    /// By which a reaper finds the sandbox's owner.
    pub labels: Vec<(String, String)>,
    /// In order: a later mount at a nested path is layered over an earlier.
    pub mounts: Vec<Mount>,
    /// Reached on the host's loopback at the same number; a sandbox on the host publishes nothing and its servers
    /// bind on whatever address they ask for: #3559.
    pub ports: Vec<u16>,
    /// Whether it reads the caller's stdin (a secret piped in); otherwise it gets none.
    pub stdin: bool,
    /// Under Seatbelt, the only services of this machine it reaches beyond its own `ports`; Landlock does not hold
    /// it, and Docker Desktop forwards `host.docker.internal` whatever this says: #3640.
    pub host_services: Vec<u16>,
    /// Refused to a policy naming no `ports` whether or not they listen yet, unless in `host_services`: #3640.
    pub refused_ports: Vec<u16>,
    /// A name inside the sandbox for this host's own services, where the backend has none.
    pub host_alias: Option<String>,
    /// `None` keeps the image's user.
    pub user: Option<String>,
    /// Nothing of the host's is copied in.
    pub env: Vec<(String, String)>,
    /// A path inside the sandbox.
    pub workdir: Option<String>,
    /// In place of the image's entrypoint.
    pub entrypoint: Option<String>,
    pub command: Vec<String>,
    /// (#3834) It runs its own server (PostgreSQL): Seatbelt grants System V IPC and a short TMPDIR,
    /// Landlock refuses it. The trade-off and what is freed at the end: #3834.
    pub local_server: bool,
}

/// (#3834) The bytes a local server's sandbox leaves after its `TMPDIR` for a socket's path.
pub const SOCKET_ROOM: usize = 40;

/// (#3834) `sun_path` holds 104 bytes, its last the terminating NUL.
pub const SEATBELT_SOCKET_PATH_MAX: usize = 103;

/// (#3834) Why `tmpdir` leaves no room for a local server's socket, or `None`.
pub fn socket_room_refusal(tmpdir: &str, max: usize) -> Option<String> {
    (tmpdir.len() + SOCKET_ROOM > max).then(|| {
        format!(
            "the sandbox's TMPDIR {tmpdir} ({} bytes) leaves no room for a Unix socket under it: a socket path is at most \
             {max} bytes here, and darkmux keeps {SOCKET_ROOM} of them for the socket",
            tmpdir.len()
        )
    })
}

/// (#3834) Why sandboxes of `kind` cannot run a local server, or `None`.
pub fn local_server_refusal(kind: BackendKind) -> Option<String> {
    (kind == BackendKind::Landlock).then(|| {
        format!(
            "a Landlock sandbox cannot run a local server (PostgreSQL) yet: its TMPDIR is under its state folder, too long \
             for a Unix socket's path. To run it in a container instead, `darkmux config set {SANDBOX_KEY} {}`",
            setting_value(BackendKind::Docker)
        )
    })
}

/// (#3112) The grammar `sandbox.memory`'s preflight reads, so every backend takes the same values and none reads
/// `0` as no limit.
pub fn memory_bytes(text: &str) -> Result<u64, String> {
    darkmux_types::size::sandbox_memory_bytes(text)
        .map_err(|why| format!("sandbox: memory limit refused: {why}; the form is {}", darkmux_types::size::SANDBOX_MEMORY_FORM))
}

/// (#3852) By depth, a read-only mount after a read-write one at the same depth, whatever the caller's order, so
/// a nested read-only mount stays read-only under Seatbelt and Landlock.
pub(crate) fn layered(policy: &SandboxPolicy) -> Vec<(PathBuf, Access)> {
    let mut mounts: Vec<(PathBuf, Access)> = policy.mounts.iter().map(|m| (seatbelt::canonical(&m.host), m.access)).collect();
    mounts.sort_by_key(|(host, access)| (host.components().count(), *access == Access::ReadOnly));
    mounts
}

/// This host's sandboxes that may still run but whose launcher darkmux cannot show is its own: #3645, #3873.
pub fn undecided_sandboxes() -> Vec<seatbelt::Undecided> {
    let seatbelt = SeatbeltBackend::available().then(seatbelt::undecided_sandboxes);
    let landlock = LandlockBackend::available().is_ok().then(landlock::undecided_sandboxes);
    seatbelt.into_iter().chain(landlock).flatten().collect()
}

/// `plan`, once the folder that holds a host backend's sandboxes is there: #3786.
pub(crate) fn with_state_root<T>(root: &std::path::Path, plan: T) -> Result<T, Box<Command>> {
    let why = |e| Box::new(failing(&format!("darkmux could not make {}, the folder its sandboxes' directories go in: {e}. Nothing was started", root.display())));
    std::fs::create_dir_all(root).map_err(why).map(|()| plan)
}

/// 125, Docker's "could not make it".
pub(crate) fn failing(message: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(r#"echo "$1" >&2; exit 125"#).arg("sh").arg(message);
    cmd
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Docker,
    Seatbelt,
    Landlock,
}

impl BackendKind {
    /// A process on this host itself, not a container: no image, and the host's loopback, toolchain and user.
    /// Ask this, not which backend it is.
    pub fn on_host(self) -> bool {
        match self {
            BackendKind::Docker => false,
            BackendKind::Seatbelt | BackendKind::Landlock => true,
        }
    }

    /// Whether `sandbox.memory` holds here. Landlock has no such limit. Why: #3999.
    pub fn holds_memory(self) -> bool {
        match self {
            BackendKind::Docker | BackendKind::Seatbelt => true,
            BackendKind::Landlock => false,
        }
    }
}

/// What a record stores: which backend made it, and its id there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxHandle {
    pub backend: BackendKind,
    pub id: String,
}

/// Whether a start was refused because another sandbox holds the name, read from the backend's own message.
/// Exit 125 alone is no proof: `docker run` also exits 125 when it loses a container still running. Why: #3972.
pub fn refused_for_taken_name(handle: &SandboxHandle, status: &std::process::ExitStatus, stderr: &str) -> bool {
    status.code() == Some(125) && says_name_taken(handle, stderr)
}

/// The same message with no exit code read, for a `create`: no program runs in one, so its stderr is the backend's
/// own, and Docker's exits 1 for a taken name. Why: #3971.
pub fn says_name_taken(handle: &SandboxHandle, stderr: &str) -> bool {
    let id = &handle.id;
    let refusal = match handle.backend {
        BackendKind::Docker => {
            let names = [format!("container name \"/{id}\" is already in use"), format!("container name \"{id}\" is already in use")];
            return stderr.lines().any(|l| names.iter().any(|n| l.contains(n.as_str())));
        }
        BackendKind::Seatbelt => "seatbelt: sandbox ",
        BackendKind::Landlock => "landlock: sandbox ",
    };
    let ends = format!("/{id} exists");
    stderr.lines().any(|l| l.starts_with(refusal) && l.ends_with(&ends))
}

/// Whose memory was over the limit when a sandbox was ended for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverMemory {
    /// The program the sandbox was started with, alone.
    Program,
    /// The program and the processes it started, together.
    Processes,
}

/// Whether this backend ended the whole sandbox for its memory, read from its own last words. Docker's limit is the
/// kernel's and says nothing. Why: #3999, #3772.
pub fn ended_for_memory(handle: &SandboxHandle, status: &std::process::ExitStatus, stderr: &str) -> Option<OverMemory> {
    if handle.backend != BackendKind::Seatbelt || status.code() != Some(137) {
        return None;
    }
    let last = stderr.trim_end().lines().next_back()?;
    seatbelt::STOPPED_FOR_MEMORY.iter().find(|(said, _)| last.starts_with(said)).map(|(_, over)| *over)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Having {
    /// Carrying this label key, whatever its value.
    Label(String),
    NamePrefix(String),
    Name(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub having: Having,
    pub stopped_too: bool,
    /// Each [`Listed`] carries these labels' values, in this order.
    pub read: Vec<String>,
}

impl Query {
    pub fn labeled(key: &str) -> Query {
        Query { having: Having::Label(key.to_string()), stopped_too: true, read: vec![key.to_string()] }
    }
}

/// The value of each label its query read, in the query's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub handle: SandboxHandle,
    pub labels: Vec<Option<String>>,
}

/// (#3112) The env var over `runtime.sandbox`, resolved by `darkmux_types::config_access::sandbox`.
pub const SANDBOX_ENV: &str = "DARKMUX_SANDBOX";

pub const SANDBOX_KEY: &str = "runtime.sandbox";

/// One read of `runtime.sandbox`, carried through a unit of work so its parts agree. No method reads the setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub kind: BackendKind,
    pub source: darkmux_types::config_access::Source,
}

/// The one read of `runtime.sandbox` this crate offers, or why this host cannot use what it names (contract 9).
/// Every other function here takes the value.
pub fn selection() -> Result<Selection, String> {
    let resolved = darkmux_types::config_access::sandbox_with_source().map_err(|bad| bad.to_string());
    let source = resolved.as_ref().map_or(darkmux_types::config_access::Source::BuiltIn, |(_, s)| *s);
    selected_from(resolved, SeatbeltBackend::available(), LandlockBackend::available()).map(|kind| Selection { kind, source })
}

impl Selection {
    /// (#3112) Why Docker was needed and how to need none; `None` unless this selection is Docker.
    pub fn docker_remedy(&self) -> Option<String> {
        docker_remedy_given(self.kind, self.source, host_alternative())
    }

    /// For a message whose [`placed_in`] already names the setting.
    pub fn docker_needs(&self) -> Option<String> {
        docker_needs_given(self.kind, self.source, host_alternative())
    }

    pub fn way_back_to_docker(&self) -> String {
        way_back_to_docker_given(setting_value(self.kind), self.source)
    }
}

/// Against a `config.json` read fresh (the env tier still live), for a process that reads it per request.
pub fn selection_in(cfg: &darkmux_types::config::DarkmuxConfig) -> Result<Selection, String> {
    let resolved = darkmux_types::config_access::sandbox_with_source_in(cfg).map_err(|bad| bad.to_string());
    let source = resolved.as_ref().map_or(darkmux_types::config_access::Source::BuiltIn, |(_, s)| *s);
    selected_from(resolved, SeatbeltBackend::available(), LandlockBackend::available()).map(|kind| Selection { kind, source })
}

fn selected_from(
    resolved: Result<(darkmux_types::config::SandboxKind, darkmux_types::config_access::Source), String>,
    seatbelt_available: bool,
    landlock_available: Result<(), String>,
) -> Result<BackendKind, String> {
    use darkmux_types::config::SandboxKind;
    match resolved? {
        (SandboxKind::Docker, _) => Ok(BackendKind::Docker),
        (SandboxKind::Seatbelt, _) if seatbelt_available => Ok(BackendKind::Seatbelt),
        (SandboxKind::Seatbelt, source) => Err(format!(
            "{} is `seatbelt`, but this host has no {}; to run in Docker instead, \
             `darkmux config set {SANDBOX_KEY} docker`{}",
            setting_named(source),
            seatbelt::SANDBOX_EXEC,
            unset_env(source),
        )),
        (SandboxKind::Landlock, source) => landlock_available.map(|()| BackendKind::Landlock).map_err(|why| {
            format!(
                "{} is `landlock`, but {why}; to run in Docker instead, `darkmux config set {SANDBOX_KEY} docker`{}",
                setting_named(source),
                unset_env(source),
            )
        }),
    }
}

/// A `config set` under the env var changes nothing.
fn unset_env(source: darkmux_types::config_access::Source) -> String {
    if source == darkmux_types::config_access::Source::Env {
        format!(" and unset {SANDBOX_ENV}")
    } else {
        String::new()
    }
}

/// The env var when it decided, else the key.
fn setting_named(source: darkmux_types::config_access::Source) -> String {
    match source {
        darkmux_types::config_access::Source::Env => format!("{SANDBOX_ENV} (over {SANDBOX_KEY})"),
        _ => SANDBOX_KEY.to_string(),
    }
}

pub fn setting_value(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Docker => darkmux_types::config::SandboxKind::Docker.as_str(),
        BackendKind::Seatbelt => darkmux_types::config::SandboxKind::Seatbelt.as_str(),
        BackendKind::Landlock => darkmux_types::config::SandboxKind::Landlock.as_str(),
    }
}

/// (#3112) Where isolated work runs under `kind`, for a message.
pub fn placed_in(kind: BackendKind) -> String {
    match kind {
        BackendKind::Docker => format!("a Docker container (`{SANDBOX_KEY}` is `{}`)", setting_value(kind)),
        BackendKind::Seatbelt | BackendKind::Landlock => format!("the `{}` sandbox (`{SANDBOX_KEY}`)", setting_value(kind)),
    }
}

/// (#3112) Names the env var when it decided, since a `config set` under it changes nothing.
pub fn way_back_to_docker_given(current: &str, source: darkmux_types::config_access::Source) -> String {
    let docker = setting_value(BackendKind::Docker);
    match source {
        darkmux_types::config_access::Source::Env => format!(
            "{SANDBOX_ENV} is `{current}`; to run in a Docker container instead, `export {SANDBOX_ENV}={docker}`, \
             or unset {SANDBOX_ENV} and `darkmux config set {SANDBOX_KEY} {docker}`"
        ),
        _ => format!("`{SANDBOX_KEY}` is `{current}`; to run in a Docker container instead, `darkmux config set {SANDBOX_KEY} {docker}`"),
    }
}

fn host_alternative() -> Option<BackendKind> {
    if SeatbeltBackend::available() {
        Some(BackendKind::Seatbelt)
    } else {
        LandlockBackend::available().ok().map(|()| BackendKind::Landlock)
    }
}

fn docker_remedy_given(kind: BackendKind, source: darkmux_types::config_access::Source, on_host: Option<BackendKind>) -> Option<String> {
    let needs = docker_needs_given(kind, source, on_host)?;
    let setting = if source == darkmux_types::config_access::Source::Env { SANDBOX_ENV.to_string() } else { format!("`{SANDBOX_KEY}`") };
    Some(format!("{setting} is `{}`, so {needs}", setting_value(kind)))
}

fn docker_needs_given(kind: BackendKind, source: darkmux_types::config_access::Source, on_host: Option<BackendKind>) -> Option<String> {
    if kind != BackendKind::Docker {
        return None;
    }
    let mut out = "Docker must be installed and running".to_string();
    if let Some(alternative) = on_host {
        let here = if alternative == BackendKind::Seatbelt { "on this Mac" } else { "here" };
        out.push_str(&format!("; to need no Docker {here}, `darkmux config set {SANDBOX_KEY} {}`", setting_value(alternative)));
        out.push_str(&unset_env(source));
    }
    Some(out)
}

/// For a new sandbox, the kind a caller's [`selection`] names; for an existing one, the kind it was made in.
pub fn backend_of(kind: BackendKind) -> &'static dyn SandboxBackend {
    match kind {
        BackendKind::Docker => &DockerBackend,
        BackendKind::Seatbelt => &SeatbeltBackend,
        BackendKind::Landlock => &LandlockBackend,
    }
}

/// Stop, kill and remove there, whatever `runtime.sandbox` says now.
pub fn for_handle(handle: &SandboxHandle) -> &'static dyn SandboxBackend {
    backend_of(handle.backend)
}

/// (#3112) What a brief, prompt or note names for the model: `at` in a container, the canonical host path in a
/// sandbox on the host; `at` for a refused selection.
pub fn seen_at(kind: Option<BackendKind>, host: &std::path::Path, at: &str) -> String {
    match kind {
        Some(kind) => backend_of(kind).place(&Mount { host: host.to_path_buf(), at: at.to_string(), access: Access::ReadOnly }),
        None => at.to_string(),
    }
}

/// For a reaper: a sandbox left from before the setting changed is still found (#3112).
pub fn available_backends() -> Vec<&'static dyn SandboxBackend> {
    available_given(DockerBackend::on_path(), SeatbeltBackend::available(), LandlockBackend::available().is_ok())
}

fn available_given(docker: bool, seatbelt: bool, landlock: bool) -> Vec<&'static dyn SandboxBackend> {
    let mut out: Vec<&'static dyn SandboxBackend> = Vec::new();
    if docker {
        out.push(&DockerBackend);
    }
    if seatbelt {
        out.push(&SeatbeltBackend);
    }
    if landlock {
        out.push(&LandlockBackend);
    }
    out
}

/// Each method plans a process for the caller to spawn and bound; none runs anything itself.
pub trait SandboxBackend: Send + Sync {
    fn kind(&self) -> BackendKind;

    /// A caller builds every in-sandbox path from this, never from `Mount.at` (#3112).
    fn place(&self, mount: &Mount) -> String;

    /// (#3561) A host sandbox's own `PATH`, which a managed toolchain goes in front of; `None` for a container.
    fn default_path(&self) -> Option<&'static str> {
        None
    }

    /// (#3112) What a sandbox on the host reads with no mount; a caller grants a host program only what this does not.
    fn host_reads(&self, path: &std::path::Path) -> bool {
        let _ = path;
        false
    }

    /// (#3999) A file the sandbox named `name` can read and not write, where this backend says which of its processes
    /// it stopped for memory, one line each; `None` where the kernel stops them and says nothing.
    fn memory_notice(&self, name: &str) -> Option<PathBuf> {
        let _ = name;
        None
    }

    /// What the sandbox named `name` keeps on this host while it runs, its `tmp` included; `None` for a container.
    fn host_dir(&self, name: &str) -> Option<PathBuf> {
        let _ = name;
        None
    }

    /// Killing the command need not stop the sandbox: a caller whose run was cut short removes it.
    fn run(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle);

    /// A created sandbox is found by `remove` and never runs once removed; `stop` leaves it to start later.
    fn create(&self, policy: &SandboxPolicy) -> (Command, SandboxHandle);

    fn start(&self, handle: &SandboxHandle) -> Command;

    /// SIGTERM to its tree, then the kill after `grace` (whole seconds).
    fn stop(&self, handle: &SandboxHandle, grace: std::time::Duration) -> Command;

    /// Succeeds only when the sandbox was running, so its success is proof it ran.
    fn kill(&self, handle: &SandboxHandle) -> Command;

    /// Its whole process tree with it; removing one already gone is harmless.
    fn remove(&self, handle: &SandboxHandle) -> Command;

    fn list(&self, query: &Query) -> Command;

    fn parse_list(&self, query: &Query, listing: &str) -> Vec<Listed>;
}

#[cfg(test)]
mod setting_reads;

#[cfg(test)]
pub(crate) mod shells {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// Why: #3946.
    pub(crate) fn present() -> Vec<PathBuf> {
        let mut seen: Vec<PathBuf> = Vec::new();
        for sh in ["/bin/sh", "/bin/dash", "/usr/bin/dash"] {
            if let Ok(real) = Path::new(sh).canonicalize() {
                if !seen.contains(&real) {
                    seen.push(real);
                }
            }
        }
        seen
    }

    pub(crate) fn under(shell: &Path, planned: &Command) -> Command {
        let mut cmd = Command::new(shell);
        cmd.args(planned.get_args()).env_clear();
        cmd.envs(planned.get_envs().filter_map(|(k, v)| v.map(|v| (k, v))));
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    }

    /// A `PATH` whose `mkdir` runs `then` after making a sandbox's directory `$3`, and `at_tmp` before its `tmp`. Why: #3854.
    pub(crate) fn path_with_mkdir(bin: &Path, then: &str, at_tmp: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let stub = bin.join("mkdir");
        let body = format!("#!/bin/sh\ncase $3 in */tmp) {at_tmp};; esac\n/bin/mkdir \"$@\" || exit 1\ncase $3 in */tmp) ;; *) {then};; esac\n");
        std::fs::write(&stub, body).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        format!("{}:/usr/bin:/bin", bin.display())
    }

    /// Why: #3946.
    pub(crate) struct Reaped {
        pub(crate) pid: u32,
        exited: std::sync::mpsc::Receiver<()>,
        ended: bool,
    }

    impl Reaped {
        pub(crate) fn new(mut child: std::process::Child) -> Self {
            let (tx, exited) = std::sync::mpsc::channel();
            let pid = child.id();
            std::thread::spawn(move || {
                let _ = child.wait();
                let _ = tx.send(());
            });
            Reaped { pid, exited, ended: false }
        }

        pub(crate) fn ends_within(&mut self, limit: std::time::Duration) -> bool {
            self.ended = self.ended || self.exited.recv_timeout(limit).is_ok();
            self.ended
        }
    }

    impl Drop for Reaped {
        fn drop(&mut self) {
            if !self.ends_within(std::time::Duration::ZERO) {
                let _ = Command::new("/bin/kill").args(["-KILL", &self.pid.to_string()]).status();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3112.
    #[test]
    fn the_backend_is_the_sandbox_setting_and_refuses_what_cannot_run() {
        use darkmux_types::config::SandboxKind;
        use darkmux_types::config_access::Source;
        let fits = || Ok(());
        assert_eq!(selected_from(Ok((SandboxKind::Docker, Source::BuiltIn)), false, fits()), Ok(BackendKind::Docker));
        assert_eq!(selected_from(Ok((SandboxKind::Seatbelt, Source::Config)), true, fits()), Ok(BackendKind::Seatbelt));
        let missing = selected_from(Ok((SandboxKind::Seatbelt, Source::Config)), false, fits()).unwrap_err();
        for part in ["runtime.sandbox", "seatbelt", seatbelt::SANDBOX_EXEC, "darkmux config set runtime.sandbox docker"] {
            assert!(missing.contains(part), "missing `{part}` in: {missing}");
        }
        let from_env = selected_from(Ok((SandboxKind::Seatbelt, Source::Env)), false, fits()).unwrap_err();
        assert!(from_env.contains("DARKMUX_SANDBOX"), "{from_env}");
        assert_eq!(selected_from(Err("bad value".into()), true, fits()), Err("bad value".to_string()));
        assert_eq!(selected_from(Ok((SandboxKind::Landlock, Source::BuiltIn)), false, fits()), Ok(BackendKind::Landlock));
        let short = selected_from(Ok((SandboxKind::Landlock, Source::Env)), true, Err("this kernel's Landlock ABI is 4".into())).unwrap_err();
        for part in ["DARKMUX_SANDBOX", "landlock", "ABI is 4", "darkmux config set runtime.sandbox docker", "unset DARKMUX_SANDBOX"] {
            assert!(short.contains(part), "missing `{part}` in: {short}");
        }
    }

    /// Why: #3112.
    #[test]
    fn messages_name_the_configured_sandbox_and_docker_remedies_only_docker() {
        use darkmux_types::config_access::Source;
        assert_eq!(placed_in(BackendKind::Seatbelt), "the `seatbelt` sandbox (`runtime.sandbox`)");
        assert_eq!(placed_in(BackendKind::Docker), "a Docker container (`runtime.sandbox` is `docker`)");
        assert_eq!(docker_remedy_given(BackendKind::Seatbelt, Source::Config, Some(BackendKind::Seatbelt)), None);
        let mac = docker_remedy_given(BackendKind::Docker, Source::Config, Some(BackendKind::Seatbelt)).unwrap();
        assert!(mac.starts_with("`runtime.sandbox` is `docker`, so Docker must be installed and running"), "{mac}");
        assert!(mac.contains("darkmux config set runtime.sandbox seatbelt"), "{mac}");
        let no_alternative = docker_remedy_given(BackendKind::Docker, Source::BuiltIn, None).unwrap();
        assert!(!no_alternative.contains("seatbelt") && !no_alternative.contains("landlock"), "{no_alternative}");
        let linux = docker_remedy_given(BackendKind::Docker, Source::Config, Some(BackendKind::Landlock)).unwrap();
        assert!(linux.contains("to need no Docker here, `darkmux config set runtime.sandbox landlock`"), "{linux}");
        assert_eq!(placed_in(BackendKind::Landlock), "the `landlock` sandbox (`runtime.sandbox`)");
        assert_eq!(docker_needs_given(BackendKind::Landlock, Source::Config, Some(BackendKind::Landlock)), None);
        let env = docker_remedy_given(BackendKind::Docker, Source::Env, Some(BackendKind::Seatbelt)).unwrap();
        assert!(env.starts_with("DARKMUX_SANDBOX is `docker`"), "{env}");
        assert!(env.contains("unset DARKMUX_SANDBOX"), "{env}");
        // Why: #3112.
        let needs = docker_needs_given(BackendKind::Docker, Source::Config, Some(BackendKind::Seatbelt)).unwrap();
        assert!(needs.starts_with("Docker must be installed and running;") && !needs.contains("is `docker`"), "{needs}");
        assert_eq!(docker_needs_given(BackendKind::Seatbelt, Source::Config, Some(BackendKind::Seatbelt)), None);
    }

    /// Why: #3112.
    #[test]
    fn the_way_back_to_docker_names_what_decided() {
        use darkmux_types::config_access::Source;
        let config = way_back_to_docker_given("seatbelt", Source::Config);
        assert!(config.starts_with("`runtime.sandbox` is `seatbelt`") && config.contains("darkmux config set runtime.sandbox docker"), "{config}");
        assert_eq!(way_back_to_docker_given("seatbelt", Source::BuiltIn), config);
        let landlock = way_back_to_docker_given("landlock", Source::BuiltIn);
        assert!(landlock.starts_with("`runtime.sandbox` is `landlock`"), "{landlock}");
        let env = way_back_to_docker_given("seatbelt", Source::Env);
        assert!(env.starts_with("DARKMUX_SANDBOX is `seatbelt`") && env.contains("DARKMUX_SANDBOX=docker"), "{env}");
        assert!(env.contains("unset DARKMUX_SANDBOX"), "{env}");
    }

    /// Why: #3112.
    #[test]
    #[serial_test::serial]
    fn a_refused_selection_gives_no_backend_and_a_handle_keeps_its_own() {
        let prev = std::env::var_os(SANDBOX_ENV);
        unsafe { std::env::set_var(SANDBOX_ENV, "podman") };
        let refused = selection().err();
        unsafe {
            match prev {
                Some(v) => std::env::set_var(SANDBOX_ENV, v),
                None => std::env::remove_var(SANDBOX_ENV),
            }
        }
        let why = refused.expect("a refused selection is an error, never Docker");
        assert!(why.contains("podman") && why.contains("runtime.sandbox"), "{why}");
        assert_eq!(backend_of(BackendKind::Seatbelt).kind(), BackendKind::Seatbelt);
        assert_eq!(backend_of(BackendKind::Docker).kind(), BackendKind::Docker);
        assert_eq!(backend_of(BackendKind::Landlock).kind(), BackendKind::Landlock);
        let handle = SandboxHandle { backend: BackendKind::Seatbelt, id: "x".into() };
        assert_eq!(for_handle(&handle).kind(), BackendKind::Seatbelt);
    }


    /// Why: #3112.
    #[test]
    fn every_runnable_backend_is_listed() {
        let kinds = |d, s, l| available_given(d, s, l).iter().map(|b| b.kind()).collect::<Vec<_>>();
        assert_eq!(kinds(true, true, false), vec![BackendKind::Docker, BackendKind::Seatbelt]);
        assert_eq!(kinds(false, true, false), vec![BackendKind::Seatbelt]);
        assert_eq!(kinds(true, false, false), vec![BackendKind::Docker]);
        assert_eq!(kinds(true, false, true), vec![BackendKind::Docker, BackendKind::Landlock]);
        assert!(kinds(false, false, false).is_empty());
    }

    /// Every Mac this suite runs on has `sandbox-exec`, so tests that return early without it run there.
    #[test]
    fn every_mac_this_suite_runs_on_has_sandbox_exec() {
        if darkmux_platform::current().id() == "macos" {
            assert!(SeatbeltBackend::available(), "{} is missing on this Mac", seatbelt::SANDBOX_EXEC);
        }
    }

    /// Why: #3112.
    #[test]
    fn a_path_is_named_where_the_sandbox_sees_it() {
        let dir = tempfile::TempDir::new().unwrap();
        let real = dir.path().canonicalize().unwrap().display().to_string();
        assert_eq!(seen_at(Some(BackendKind::Docker), dir.path(), "/workspace"), "/workspace");
        assert_eq!(seen_at(Some(BackendKind::Seatbelt), dir.path(), "/workspace"), real);
        assert_eq!(seen_at(Some(BackendKind::Landlock), dir.path(), "/workspace"), real);
        assert_eq!(seen_at(None, dir.path(), "/workspace"), "/workspace");
    }

    #[test]
    fn a_host_process_backend_is_on_host_and_docker_is_not() {
        assert!(BackendKind::Seatbelt.on_host() && BackendKind::Landlock.on_host());
        assert!(!BackendKind::Docker.on_host());
    }

    /// Why: #3561.
    #[test]
    fn a_host_sandbox_names_its_own_path_and_a_container_none() {
        assert_eq!(SeatbeltBackend.default_path(), Some(seatbelt::DEFAULT_PATH));
        assert_eq!(LandlockBackend.default_path(), Some(landlock::DEFAULT_PATH));
        assert_eq!(DockerBackend.default_path(), None);
    }

    #[test]
    fn a_handle_round_trips_through_a_record() {
        let handle = SandboxHandle { backend: BackendKind::Docker, id: "darkmux-gate-1-0".into() };
        let stored = serde_json::to_string(&handle).unwrap();
        assert_eq!(stored, r#"{"backend":"docker","id":"darkmux-gate-1-0"}"#);
        assert_eq!(serde_json::from_str::<SandboxHandle>(&stored).unwrap(), handle);
    }

    fn ended(backend: BackendKind, code: &str, stderr: &str) -> bool {
        let status = Command::new("/bin/sh").args(["-c", "exit $1", "sh", code]).status().unwrap();
        refused_for_taken_name(&SandboxHandle { backend, id: "darkmux-a".into() }, &status, stderr)
    }

    /// Why: #3972.
    #[test]
    fn a_taken_name_is_read_from_dockers_own_refusal_not_from_exit_125() {
        let conflict = "docker: Error response from daemon: Conflict. The container name \"/darkmux-a\" is already in use by container \"0f\".";
        assert!(ended(BackendKind::Docker, "125", conflict));
        assert!(!ended(BackendKind::Docker, "1", conflict), "a program's own output is not a refusal");
        assert!(!ended(BackendKind::Docker, "125", "error waiting for container: unexpected EOF"));
        assert!(!ended(BackendKind::Docker, "125", &conflict.replace("darkmux-a", "darkmux-ab")));
        let handle = SandboxHandle { backend: BackendKind::Docker, id: "darkmux-a".into() };
        assert!(says_name_taken(&handle, conflict), "a `docker create` says it with another exit code (#3971)");
    }

    /// Why: #3772, #3999. A program can print the same words, or end with 137 by itself.
    #[test]
    fn a_sandbox_ended_for_its_memory_is_known_by_its_exit_and_last_words() {
        use std::os::unix::process::ExitStatusExt;
        let [program, processes] = ["its own program", "its processes"].map(|who| format!("out\nseatbelt: the job was stopped: {who} used 1 GiB\n"));
        for (backend, code, stderr, want) in [
            (BackendKind::Seatbelt, 137, program.clone(), Some(OverMemory::Program)),
            (BackendKind::Seatbelt, 137, processes.clone(), Some(OverMemory::Processes)),
            (BackendKind::Seatbelt, 1, program.clone(), None),
            (BackendKind::Seatbelt, 137, format!("{program}more\n"), None),
            (BackendKind::Seatbelt, 137, String::new(), None),
            (BackendKind::Docker, 137, program.clone(), None),
            (BackendKind::Landlock, 137, processes.clone(), None),
        ] {
            let handle = SandboxHandle { backend, id: "s".into() };
            assert_eq!(ended_for_memory(&handle, &std::process::ExitStatus::from_raw(code << 8), &stderr), want, "{backend:?} {code} {stderr:?}");
        }
    }

    /// Why: #3786. Neither a folder that cannot be made nor one that cannot be written is called a taken name.
    #[test]
    #[serial_test::serial]
    fn a_sandbox_directory_that_cannot_be_made_says_why() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::TempDir::new().unwrap();
        let (file, locked) = (root.path().join("a-file"), root.path().join("locked"));
        std::fs::write(&file, "").unwrap();
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let prev = std::env::var_os(seatbelt::STATE_DIR_ENV);
        let mut wrong = Vec::new();
        for (state, name, why) in [(file.join("state"), "darkmux-a", "Not a directory"), (locked, "darkmux-a", "Permission denied"), (root.path().join("s"), &"a".repeat(300), "File name too long")] {
            unsafe { std::env::set_var(seatbelt::STATE_DIR_ENV, &state) };
            let p = SandboxPolicy {
                name: name.into(), image: "unused".into(), network: Network::None, limits: Limits::default(), labels: Vec::new(), mounts: Vec::new(),
                ports: Vec::new(), host_services: Vec::new(), refused_ports: Vec::new(), stdin: false, host_alias: None, user: None, env: Vec::new(),
                workdir: None, entrypoint: Some("/usr/bin/true".into()), command: Vec::new(), local_server: false,
            };
            for backend in [&SeatbeltBackend as &dyn SandboxBackend, &LandlockBackend] {
                for (mut cmd, handle) in [backend.run(&p), backend.create(&p)] {
                    let out = cmd.output().unwrap();
                    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                    let named = stderr.contains(&*state.file_name().unwrap().to_string_lossy());
                    if out.status.code() != Some(125) || !stderr.contains(why) || !named || refused_for_taken_name(&handle, &out.status, &stderr) {
                        wrong.push(format!("{:?} {why}: {stderr}", backend.kind()));
                    }
                }
            }
        }
        unsafe { prev.map_or_else(|| std::env::remove_var(seatbelt::STATE_DIR_ENV), |v| std::env::set_var(seatbelt::STATE_DIR_ENV, v)) };
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// The scripts' own words, so rewording one breaks this. Why: #3972.
    #[test]
    fn a_taken_name_is_read_from_each_host_backends_own_script() {
        let root = tempfile::TempDir::new().unwrap();
        let d = root.path().join("darkmux-a");
        std::fs::create_dir(&d).unwrap();
        for (backend, script) in [(BackendKind::Seatbelt, seatbelt::PREPARE), (BackendKind::Landlock, landlock::PREPARE)] {
            let out = Command::new("/bin/sh").arg("-c").arg(script).arg("sh").arg(&d).output().unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let handle = |id: &str| SandboxHandle { backend, id: id.into() };
            assert!(refused_for_taken_name(&handle("darkmux-a"), &out.status, &stderr), "{backend:?}: {stderr}");
            assert!(!refused_for_taken_name(&handle("mux-a"), &out.status, &stderr), "{backend:?}");
        }
    }
}
