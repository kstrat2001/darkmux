//! How each host OS answers darkmux's questions about its machine: callers ask [`current`], never an OS name.
//! An OS-only call is gated at its leaf, so every strategy compiles and is tested on every OS.

mod fake;
mod linux;
mod macos;
mod other;

pub use fake::FakePlatform;
pub use linux::LinuxPlatform;
pub use macos::MacPlatform;
pub use other::OtherPlatform;

mod dates;

#[cfg(unix)]
mod delete_tree;
#[cfg(unix)]
pub use delete_tree::delete_tree;

#[cfg(not(unix))]
pub fn delete_tree(at: &std::path::Path) -> std::io::Result<()> {
    std::fs::remove_dir_all(at)
}

pub mod confine;

mod port_free;
pub use port_free::{bind_outcome, bind_probe, port_free_from, tcp_port_free, BindOutcome, PROBED};

/// One method per question. The answer is data, never an OS name, so a caller can't branch on the OS.
pub trait Platform: Send + Sync {
    fn id(&self) -> &'static str;

    /// Through the name `host.docker.internal`.
    fn container_host_access(&self) -> ContainerHostAccess;

    /// So it can read and write the host directories bind-mounted into it.
    fn container_user(&self) -> ContainerUser;

    /// Used only when `runtime.sandbox` is unset, so it needs nothing installed here: #3112.
    fn default_sandbox(&self) -> DefaultSandbox;

    /// This install's stable identity. `None` is an unknown identity: a caller never falls back to a name: #640.
    fn machine_uid(&self) -> Option<String>;

    /// The marketing name (`Apple M5 Max`). `None` is shown as "not reported", never a placeholder.
    fn cpu_brand(&self) -> Option<String>;

    /// As the machine is sold, for display only: never a planning budget.
    fn ram_installed_bytes(&self) -> Option<u64>;

    /// Fastest first, each naming its CPUs' positions in [`Self::cpu_ticks`]. Empty when unknown.
    fn cpu_clusters(&self) -> Vec<CpuClusterInfo>;

    /// Cumulative per logical CPU, in CPU-number order: a reader takes the delta between two reads.
    fn cpu_ticks(&self) -> Option<Vec<CpuTicks>>;

    /// As the machine lens observes it, not a planning figure.
    fn memory_snapshot(&self) -> Option<MemorySnapshot>;

    /// `None` on a machine with no battery, which is a reading, not a failure.
    fn battery(&self) -> Option<BatteryReading>;

    /// Aligned with [`Platform::cpu_clusters`]. Empty when the platform reports none.
    fn cpu_cluster_mhz(&self) -> Vec<Option<u32>>;

    /// Power and sensors in one answer, so a host sample reads the board once: #3621.
    fn board_readings(&self) -> BoardReadings;

    /// What a model could load into right now without swapping. `None` when unreadable, never a 0 that reads
    /// as full: #3281.
    fn reclaimable_memory_bytes(&self) -> Option<u64>;
    /// `None` where the platform reads no figure. Cheap enough to ask several times a second, as a start does
    /// while its memory is committed: #3541.
    fn memory_pressure(&self) -> Option<MemoryPressure>;
    /// Compare only for equality with a stamp of the same pid on this machine: equal means the pid was not
    /// reused. Never for order, since on macOS it is wall-clock time, which steps: #2917, #3200.
    fn process_start_stamp(&self, pid: u32) -> Option<u64>;
    /// In bytes. macOS's physical footprint counts a Metal model's GPU allocations, which RSS does not: #1821.
    /// Linux's leaves out what a GPU driver allocates outside the process's own pages: #3767.
    fn process_footprint(&self, pid: u32) -> Option<u64>;

    /// Processes whose answers differ cannot judge each other's pids. A caller treats `None` as foreign: #3200.
    fn pid_namespace(&self) -> Option<String>;

    /// What this host offers a [`confine`] sandbox; nothing where there is no such sandbox.
    fn confine_support(&self) -> confine::ConfineSupport;

    /// Named as a shared result names it (`macOS 15.1`, `Omarchy (Arch Linux)`).
    fn os_release(&self) -> Option<OsRelease>;

    /// `Metal` or `Vulkan`; `None` when darkmux cannot say.
    fn gpu_api(&self) -> Option<&'static str>;

    /// The platform part of the official Node.js archive's name (`darwin-arm64`, `linux-x64`).
    /// `None` where there is no build darkmux pins: #3561.
    fn node_release_platform(&self) -> Option<&'static str>;

    /// Linux only. The official Node.js builds link glibc, so none runs on musl (Alpine): #3561.
    fn c_library(&self) -> Option<CLibrary>;

    /// How many bytes of arguments and environment a spawned process may be handed: #3651.
    fn exec_env_limits(&self) -> ExecEnvLimits;

    /// The choices a buyer makes beyond chip and RAM. What the OS does not say is empty, never guessed: #3343.
    fn machine_config(&self) -> MachineConfig;

    fn secret_store(&self) -> SecretStore;

    /// Where the tool is when `PATH` does not reach it (a launchd job's is short), in the order tried: #3560.
    fn overlay_tool_locations(&self) -> Vec<String>;

    /// For a tool that keeps the XDG base-directory layout on any OS, as rec does on macOS: #3453.
    fn xdg_data_home(&self) -> Option<std::path::PathBuf>;

    /// On the loopback or every address; `None` when the platform cannot say. It tells a server darkmux started
    /// from another answering on the same port under the same model name: #3453.
    fn tcp_listeners(&self, port: u16) -> Option<Vec<u32>>;

    /// `(peer, pid)` for every loopback connection to this process's listener at once, so a flood costs one read.
    /// A process this user cannot see is left out; `None` when the platform cannot say: #3498.
    fn tcp_peers_of(&self, local: std::net::SocketAddr) -> Option<Vec<(std::net::SocketAddr, u32)>>;

    /// The own ends of `pid`'s connections to this process's listener at `local`. Reads that one process, not
    /// the machine as [`Self::tcp_peers_of`] does; `None` when its descriptors cannot be listed: #3660.
    fn tcp_ends_held_by(&self, pid: u32, local: std::net::SocketAddr) -> Option<Vec<std::net::SocketAddr>>;

    /// Read from the kernel's socket table: one process that keeps forking can race a walk over processes.
    /// `None` when the platform cannot say or its answer does not read, never "none": #3112.
    fn tcp_port_listeners(&self, port: u16) -> Option<Vec<PortListener>>;

    /// Any address and any user's process. `None` when the platform cannot say, never "none": it keeps a
    /// sandbox off the host services it was not given: #3640.
    fn tcp_listening_ports(&self) -> Option<Vec<u16>>;

    /// What `leader`'s sandbox holds, read from each member's own open files: the socket table can name an
    /// opener that has exited. `None` when any cannot be read, never "none": #3559.
    fn tcp_listeners_held_by(&self, leader: u32) -> Option<Vec<(u16, PortListener)>>;

    fn process_group(&self, pid: u32) -> Option<u32>;

    /// The processes `pid` itself started that still run. `None` when the process table cannot be read: #3312.
    fn child_processes(&self, pid: u32) -> Option<Vec<u32>>;

    /// Whether `pid` is sandboxed work led by one of `leaders`, or the operator's own, when both connect from
    /// the loopback. `None` when the process table cannot be read: #3645.
    fn in_sandbox_of(&self, pid: u32, leaders: &[u32]) -> Option<bool>;

    /// The executable's file name (`com.docker.backend`), or the command name where that cannot be read.
    fn process_name(&self, pid: u32) -> Option<String>;

    /// Named only by a signature valid now, from a team certificate under Apple's anchor, with the hardened
    /// runtime; `Err` says why not. The caller decides whether to trust it: #3544.
    fn signed_app(&self, pid: u32) -> Result<SignedApp, String>;

    /// Blocks for up to `timeout_secs`. `message` is shown as plain text, never read as script or markup.
    /// `icon` is given only for an app whose signature verified ([`SignedApp::icon`]): #3544.
    fn ask_allow(&self, message: &str, icon: Option<&std::path::Path>, timeout_secs: u64) -> AllowAnswer;

    /// Not waited for; nothing where there is no screen to show it on.
    fn notify(&self, message: &str);

    /// Clears what only this OS can put on a file against its deletion (macOS: flags, an access list). Best effort;
    /// a link's own, never its target's: #3774.
    fn clear_locks(&self, path: &std::path::Path);

    /// Hardware id, serial number and network names. darkmux never sends them, and checks what it shares
    /// against them: #3346.
    fn identifying_strings(&self) -> Vec<String> {
        Vec::new()
    }

    /// Replaces one already there; always errs where there is no keychain. The caller reads the item back to
    /// know it was kept: #3400.
    fn store_secret(&self, _item: &str, _account: &str, _secret: &str) -> Result<(), String> {
        Err("this machine keeps secrets in a file, not a keychain".to_string())
    }

    fn forget_secret(&self, _item: &str, _account: &str) {}

    /// For naming a machine class: [`Platform::ram_installed_bytes`] where that is exact.
    fn ram_as_sold_gb(&self) -> Option<u64> {
        self.ram_installed_bytes().map(|b| b.div_ceil(1 << 30))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SignedApp {
    /// Ten characters (`5LDXYW8B6T`).
    pub team: String,
    /// The signature's identifier: the bundle id for an app.
    pub bundle: String,
    /// The certificate's name (`Apple Development: Name (ID)`), control characters replaced by spaces.
    pub signer: String,
    /// Read only after the signature verified, so it is never one an impostor chose: #3544.
    pub icon: Option<std::path::PathBuf>,
}

impl std::fmt::Display for SignedApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.team, self.bundle)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowAnswer {
    Allow,
    DontAllow,
    /// Closed, ignored until it gave up, or dismissed without a choice.
    NoAnswer,
    /// No graphical session or no dialog tool, and why.
    NoDialog(String),
}

/// Container engines, whose connections are a container's, so never named as an app, trusted or remembered.
/// Each id was read from the vendor's own published app; which engines are not listed, and why: #3547.
pub const CONTAINER_ENGINE_TEAMS: &[(&str, &str)] = &[
    ("9BNSXJN65R", "Docker Desktop"),
    ("HUAQ24HBR6", "OrbStack"),
    ("2Q6FHJR3H3", "Rancher Desktop"),
    ("HYSCB8KRL2", "Podman"),
];

/// Executables that carry a container's connection to this machine's loopback. Only `com.docker.backend` was
/// seen doing it; the rest are the engines' documented ones. A name here only makes a caller look remote: #3645.
pub const CONTAINER_FORWARDERS: &[&str] =
    &["com.docker.backend", "com.docker.vpnkit", "vpnkit", "vpnkit-bridge", "docker-proxy", "gvproxy", "limactl"];

pub fn is_container_forwarder(name: &str) -> bool {
    CONTAINER_FORWARDERS.contains(&name)
}

pub(crate) fn children_in(parent: u32, table: &[(u32, u32, u32, u32)]) -> Vec<u32> {
    table.iter().filter(|(_, ppid, ..)| *ppid == parent).map(|(pid, ..)| *pid).collect()
}

pub(crate) fn in_sandbox_of_table(pid: u32, leaders: &[u32], table: &[(u32, u32, u32, u32)]) -> bool {
    leaders.iter().any(|&leader| sandbox_members(leader, table).contains(&pid))
}

pub fn container_engine_of_team(team: &str) -> Option<&'static str> {
    CONTAINER_ENGINE_TEAMS.iter().find(|(t, _)| *t == team).map(|(_, engine)| *engine)
}

/// So a person deciding whether to trust an app reads all of it, in the order written: #3547.
pub fn display_safe(s: &str) -> String {
    s.chars().filter(|c| !is_hiding_format_char(*c)).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

pub(crate) fn is_hiding_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

pub const ALLOW_BUTTON: &str = "Allow";
pub const DONT_ALLOW_BUTTON: &str = "Don't Allow";

pub(crate) fn answer_from_button(label: &str) -> AllowAnswer {
    match label.trim() {
        ALLOW_BUTTON => AllowAnswer::Allow,
        DONT_ALLOW_BUTTON => AllowAnswer::DontAllow,
        _ => AllowAnswer::NoAnswer,
    }
}

/// `None` when it could not start or was killed at `deadline`. Output is read while it runs, so a full pipe
/// never blocks it; a process it leaves holding its output open is waited for too: #3112.
pub fn output_within(mut cmd: std::process::Command, deadline: std::time::Duration) -> Option<std::process::Output> {
    use std::process::Stdio;
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let status = exit_within(&mut child, deadline)?;
    Some(std::process::Output { status, stdout: stdout.join().ok()?, stderr: stderr.join().ok()? })
}

pub(crate) fn drain(pipe: Option<impl std::io::Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        bytes
    })
}

/// Killed and reaped once `deadline` has passed.
fn exit_within(child: &mut std::process::Child, deadline: std::time::Duration) -> Option<std::process::ExitStatus> {
    let until = std::time::Instant::now() + deadline;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if std::time::Instant::now() < until => std::thread::sleep(std::time::Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// For a notice nobody waits on; reaped on a thread.
pub(crate) fn spawn_detached(mut cmd: std::process::Command) {
    use std::process::Stdio;
    if let Ok(mut child) = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
        std::thread::spawn(move || child.wait());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OsRelease {
    pub name: String,
    /// `None` when the OS does not say, so a reader cannot claim it held at an earlier time.
    pub installed_at_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineConfig {
    /// Physical cores by the OS's own cluster name (`Super`, `Performance`), fastest first. Empty when not read.
    pub cpu_clusters: Vec<(String, u32)>,
    pub gpu_cores: Option<u32>,
    /// As the Mac reports it (`Mac16,5`).
    pub model_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretStore {
    Keychain,
    /// Mode 0600, under `~/.darkmux`.
    PrivateFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryReading {
    pub charge_pct: u8,
    /// Not the negation of `charging`: a full pack on AC is not charging.
    pub on_ac: bool,
    pub charging: bool,
    /// `None` when the OS doesn't say.
    pub fully_charged: Option<bool>,
    /// Negative while discharging.
    pub current_ma: Option<i64>,
    /// The OS's own estimate.
    pub minutes_to_empty: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BoardReadings {
    /// The SoC's total, with no per-rail split. `None` on macOS, whose rails darkmux-crew's probe reads.
    pub package_power_mw: Option<f64>,
    /// Temperatures are not a thermal pressure level: a reader must not map them onto one.
    pub sensors: Option<BoardSensors>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BoardSensors {
    /// By the sensor's own label (`NAND Flash Temperature`).
    pub temps_c: std::collections::BTreeMap<String, f64>,
    /// The fastest fan; `None` on a fanless machine.
    pub fan_rpm: Option<u32>,
}

/// Named `Performance`, `Efficiency`, or `CPU` when there is only one kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuClusterInfo {
    pub name: String,
    pub logical_cpus: usize,
    /// Positions in [`Platform::cpu_ticks`]'s list, not CPU numbers. A tier need not be one contiguous block:
    /// an M1 Ultra numbers die 0's E and P cores, then die 1's.
    pub tick_positions: Vec<usize>,
}

/// One logical CPU's, cumulative.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CpuTicks {
    pub user: u64,
    pub nice: u64,
    pub system: u64,
    pub idle: u64,
}

/// A figure the platform cannot read is `None`, never a stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// What the OS can use (Linux `MemTotal`), not the installed figure.
    pub capacity_bytes: u64,
    pub free_bytes: Option<u64>,
    /// Without swapping, reclaimable cache included.
    pub available_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
}

/// The kernel's own verdict, mildest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PressureLevel {
    Normal,
    Warning,
    Critical,
}

/// A figure the platform cannot read is `None`, never a stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemoryPressure {
    pub level: Option<PressureLevel>,
    pub swap_used_bytes: Option<u64>,
    /// Not headroom on macOS, which adds swap files as it needs them.
    pub swap_free_bytes: Option<u64>,
    /// The fuller of its segments and its compressed pages, each against the kernel's limit.
    pub compressor_pct: Option<u8>,
    /// What a kernel panic report prints as "% of segments limit".
    pub compressor_segments_pct: Option<u8>,
}

impl MemorySnapshot {
    pub fn used_pct(&self) -> Option<u64> {
        let available = self.available_bytes?;
        if self.capacity_bytes == 0 {
            return None;
        }
        let used = self.capacity_bytes.saturating_sub(available);
        Some((used * 100 + self.capacity_bytes / 2) / self.capacity_bytes)
    }
}

/// A Mac that has it runs Seatbelt by default: #3112.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// In the order tried. Why: #3560.
pub(crate) const MAC_OVERLAY_TOOL_LOCATIONS: &[&str] = &[
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultSandbox {
    Docker,
    Seatbelt,
    Landlock,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerUser {
    /// The runtime image's `USER`: right where the engine maps ownership across the mounts (Docker Desktop on
    /// macOS).
    Image,
    /// The host user, where bind mounts keep the host's ownership (Docker Engine on Linux).
    Host { uid: u32, gid: Option<u32> },
}

impl ContainerUser {
    /// `image`, `<uid>` or `<uid>:<gid>`.
    pub fn parse(value: &str) -> Result<Self, String> {
        let value = value.trim();
        if value == "image" {
            return Ok(Self::Image);
        }
        let id = |s: &str| s.parse::<u32>().map_err(|_| s.to_string());
        let parsed = match value.split_once(':') {
            None => id(value).map(|uid| Self::Host { uid, gid: None }),
            Some((uid, gid)) => id(uid).and_then(|uid| {
                Ok(Self::Host {
                    uid,
                    gid: Some(id(gid)?),
                })
            }),
        };
        parsed.map_err(|_| {
            format!("`{value}` is not a container user: write `image`, `<uid>` or `<uid>:<gid>` (numbers)")
        })
    }

    /// For `docker run --user`; `None` leaves the image's user.
    pub fn docker_user(&self) -> Option<String> {
        match self {
            Self::Image => None,
            Self::Host {
                uid,
                gid: Some(gid),
            } => Some(format!("{uid}:{gid}")),
            Self::Host { uid, gid: None } => Some(uid.to_string()),
        }
    }
}

/// As `host.docker.internal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerHostAccess {
    /// The engine defines the name itself (Docker Desktop).
    Builtin,
    /// The name has to be mapped to the engine's host gateway (Docker Engine on Linux).
    HostGateway,
}

/// `None` where the platform cannot say: a caller reads it as no known limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecEnvLimits {
    /// One argument or `NAME=value` string, where the kernel limits a string on its own.
    pub per_string: Option<usize>,
    /// All arguments and environment strings together (`ARG_MAX`).
    pub total: Option<usize>,
}

pub(crate) fn arg_max() -> Option<usize> {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf` only reads a system constant.
        let n = unsafe { libc::sysconf(libc::_SC_ARG_MAX) };
        usize::try_from(n).ok().filter(|n| *n > 0)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// 32 pages for one string, whatever `ARG_MAX` allows in all.
pub(crate) fn linux_max_arg_strlen(page_size: usize) -> usize {
    32 * page_size
}

pub(crate) fn page_size() -> Option<usize> {
    #[cfg(unix)]
    {
        // SAFETY: `sysconf` only reads a system constant.
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(n).ok().filter(|n| *n > 0)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CLibrary {
    Glibc,
    Musl,
}

/// `/lib/ld-musl-<arch>.so.1` is musl (Alpine). Any other, or none, reads as glibc, as nearly every
/// distribution is: #3561.
pub(crate) fn c_library_of_interpreter(interp: Option<&str>) -> CLibrary {
    let name = interp.map(|p| p.rsplit('/').next().unwrap_or(p));
    if name.is_some_and(|n| n.starts_with("ld-musl")) {
        CLibrary::Musl
    } else {
        CLibrary::Glibc
    }
}

/// The most read of each part, whatever the header claims. A path cut at its bound is harmless: the kernel
/// refuses an interpreter longer than `PATH_MAX`: #3561.
const ELF_HEADER_BOUND: usize = 64;
const PROGRAM_HEADERS_BOUND: usize = 64 * 1024;
const INTERPRETER_BOUND: usize = 4096;

/// Read where the header says, not from a fixed prefix: Fedora's bash has its interpreter about 968 KiB in.
/// A file that cannot be read whole reads as glibc: #3561.
pub(crate) fn c_library_of_program(path: &std::path::Path) -> CLibrary {
    use std::io::{Read, Seek, SeekFrom};
    // A FIFO with no writer would hang a plain open; it cannot seek, so it then names no interpreter: #3568.
    let mut open = std::fs::OpenOptions::new();
    open.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut open, libc::O_NONBLOCK);
    let Ok(mut file) = open.open(path) else { return CLibrary::Glibc };
    let mut read_at = |at: u64, len: usize| -> Option<Vec<u8>> {
        file.seek(SeekFrom::Start(at)).ok()?;
        let mut out = Vec::with_capacity(len);
        (&mut file).take(len as u64).read_to_end(&mut out).ok()?;
        Some(out)
    };
    c_library_of_interpreter(elf_interpreter_at(&mut read_at).as_deref())
}

#[cfg(test)]
pub(crate) fn elf_interpreter(bytes: &[u8]) -> Option<String> {
    elf_interpreter_at(&mut |at, len| {
        let at = usize::try_from(at).ok()?;
        Some(bytes.get(at..).unwrap_or_default().iter().take(len).copied().collect())
    })
}

/// `None` when static, cut short or not ELF. The offsets come from the file, so every read is bounded and
/// all arithmetic is checked.
fn elf_interpreter_at(read_at: &mut ReadAt) -> Option<String> {
    let found = program_header_table(read_at)?;
    let table = Elf { bytes: &found.bytes, is64: found.is64, big: found.big };
    let ph = (0..found.count).map(|n| n * found.entry).find(|ph| table.field(*ph, 4) == Some(PT_INTERP))?;
    let (offset, size) = table.interpreter_fields(ph)?;
    let raw = read_whole(read_at, offset, usize::try_from(size).ok()?.min(INTERPRETER_BOUND))?;
    let path = raw.split(|b| *b == 0).next()?;
    (!path.is_empty()).then(|| String::from_utf8_lossy(path).into_owned())
}

/// `None` when not ELF, cut short, past its bound, or with entries smaller than its class's.
fn program_header_table(read_at: &mut ReadAt) -> Option<Table> {
    let header = read_at(0, ELF_HEADER_BOUND)?;
    let head = Elf::read(&header)?;
    let (phoff, phentsize, phnum) = head.table_fields()?;
    let table_len = phentsize.checked_mul(phnum)?;
    if phentsize < head.entry_min() || table_len > PROGRAM_HEADERS_BOUND {
        return None;
    }
    Some(Table { bytes: read_whole(read_at, phoff, table_len)?, is64: head.is64, big: head.big, entry: phentsize, count: phnum })
}

struct Table {
    bytes: Vec<u8>,
    is64: bool,
    big: bool,
    entry: usize,
    count: usize,
}

/// `(offset, len)`: at most `len` bytes, fewer at the file's end.
type ReadAt<'r> = dyn FnMut(u64, usize) -> Option<Vec<u8>> + 'r;

/// `None` when the file has fewer there.
fn read_whole(read_at: &mut ReadAt, at: u64, len: usize) -> Option<Vec<u8>> {
    read_at(at, len).filter(|b| b.len() == len)
}

#[derive(Clone, Copy)]
struct Elf<'a> {
    bytes: &'a [u8],
    is64: bool,
    big: bool,
}

const PT_INTERP: u64 = 3;

impl<'a> Elf<'a> {
    fn read(bytes: &'a [u8]) -> Option<Self> {
        if bytes.get(..4)? != b"\x7fELF" {
            return None;
        }
        let is64 = Self::one_of(*bytes.get(4)?)?;
        let big = Self::one_of(*bytes.get(5)?)?;
        Some(Elf { bytes, is64, big })
    }

    /// 1 is 32-bit or little-endian, 2 is 64-bit or big-endian.
    fn one_of(b: u8) -> Option<bool> {
        match b {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }

    fn entry_min(&self) -> usize {
        if self.is64 {
            56
        } else {
            32
        }
    }

    /// In the file's byte order.
    fn field(&self, at: usize, width: usize) -> Option<u64> {
        let raw = self.bytes.get(at..at.checked_add(width)?)?;
        Some(raw.iter().enumerate().fold(0u64, |acc, (i, b)| {
            let shift = if self.big { 8 * (width - 1 - i) } else { 8 * i };
            acc | (u64::from(*b) << shift)
        }))
    }

    /// File offset, entry size, count.
    fn table_fields(&self) -> Option<(u64, usize, usize)> {
        let ((off, off_w), size_at, num_at) = if self.is64 { ((0x20, 8), 0x36, 0x38) } else { ((0x1C, 4), 0x2A, 0x2C) };
        Some((self.field(off, off_w)?, self.field(size_at, 2)? as usize, self.field(num_at, 2)? as usize))
    }

    /// `p_offset` and `p_filesz`; `None` when the entry is cut short.
    fn interpreter_fields(&self, ph: usize) -> Option<(u64, u64)> {
        let (offset_at, size_at, width) = if self.is64 { (8, 32, 8) } else { (4, 16, 4) };
        Some((self.field(ph.checked_add(offset_at)?, width)?, self.field(ph.checked_add(size_at)?, width)?))
    }
}

/// None on musl: the official builds link glibc: #3561.
pub(crate) fn linux_node_release_platform(arch: &str, libc: CLibrary) -> Option<&'static str> {
    match libc {
        CLibrary::Musl => None,
        CLibrary::Glibc => node_release_platform_for(NodeOs::Linux, arch),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeOs {
    Darwin,
    Linux,
}

/// `arch` is Rust's spelling (`aarch64`), which Node's archive names do not use.
pub(crate) fn node_release_platform_for(os: NodeOs, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        (NodeOs::Darwin, "aarch64") => Some("darwin-arm64"),
        (NodeOs::Darwin, "x86_64") => Some("darwin-x64"),
        (NodeOs::Linux, "aarch64") => Some("linux-arm64"),
        (NodeOs::Linux, "x86_64") => Some("linux-x64"),
        _ => None,
    }
}

pub fn current() -> &'static dyn Platform {
    #[cfg(target_os = "macos")]
    {
        &MacPlatform
    }
    #[cfg(target_os = "linux")]
    {
        &LinuxPlatform
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        &OtherPlatform
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod os_gates;

/// A relative or empty `XDG_DATA_HOME` is ignored, as the base-directory spec says.
pub fn xdg_data_home_from(
    xdg_data_home: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    let xdg = xdg_data_home.map(std::path::PathBuf::from).filter(|p| p.is_absolute());
    xdg.or_else(|| home.filter(|h| !h.is_empty()).map(|h| std::path::PathBuf::from(h).join(".local").join("share")))
}

/// `addr` is `None` when the platform's `text` of it may be cut short. `pid` can be the last process to use
/// the socket, which may have exited: #3112.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortListener {
    pub addr: Option<std::net::IpAddr>,
    pub text: String,
    pub scope: Option<String>,
    pub pid: Option<u32>,
}

impl PortListener {
    /// An address the platform could not read whole is never the loopback: #3559.
    pub fn on_loopback(&self) -> bool {
        let Some(addr) = self.addr else { return false };
        let scoped = self.scope.as_deref().is_some_and(|s| s == "lo0" || s == "lo");
        scoped
            || match addr {
                std::net::IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
                v4 => v4.is_loopback(),
            }
    }

    pub fn named_at(&self, port: u16) -> String {
        match self.addr {
            Some(addr) => std::net::SocketAddr::new(addr, port).to_string(),
            None => format!("[{}…]:{port} (an IPv6 address netstat cut short; not a loopback one)", self.text),
        }
    }
}

/// `table` rows are `(pid, ppid, pgid, sid)`. `None` when one member's listeners cannot be read, never a
/// partial answer: #3559.
pub(crate) fn listeners_held_by_members(
    leader: u32,
    table: Option<Vec<(u32, u32, u32, u32)>>,
    mut held_by: impl FnMut(u32) -> Option<Vec<(u16, PortListener)>>,
) -> Option<Vec<(u16, PortListener)>> {
    let mut held = Vec::new();
    for pid in sandbox_members(leader, &table?) {
        held.extend(held_by(pid)?);
    }
    Some(held)
}

/// `leader`, its group and session, and every descendant, from `(pid, ppid, pgid, sid)` rows. One that left
/// the session and whose parents back to it have all exited is not found: #3559.
pub(crate) fn sandbox_members(leader: u32, table: &[(u32, u32, u32, u32)]) -> Vec<u32> {
    if leader <= 1 {
        return Vec::new();
    }
    let mut members: std::collections::BTreeSet<u32> =
        table.iter().filter(|(_, _, group, session)| *group == leader || *session == leader).map(|(pid, ..)| *pid).collect();
    members.insert(leader);
    loop {
        let before = members.len();
        let children: Vec<u32> = table.iter().filter(|(_, parent, ..)| members.contains(parent)).map(|(pid, ..)| *pid).collect();
        members.extend(children);
        if members.len() == before {
            return members.into_iter().collect();
        }
    }
}

/// Parses `netstat -anv -p tcp`. `None`, never "nothing listens", when the header is not netstat's or a
/// LISTEN row's local address does not read: #3112.
pub(crate) fn port_listeners_from_netstat(out: &str, port: u16) -> Option<Vec<PortListener>> {
    let mut lines = out.lines();
    lines.find(|l| l.starts_with("Proto") && l.contains("Local Address") && l.contains("process:pid"))?;
    let mut found = Vec::new();
    for line in lines {
        if let Some(listener) = netstat_listener(line, port)? {
            found.push(listener);
        }
    }
    Some(found)
}

/// Parses `netstat -anv -p tcp`. `None`, never "nothing listens", when the header is not netstat's or a
/// LISTEN row's port does not read.
pub(crate) fn listening_ports_from_netstat(out: &str) -> Option<Vec<u16>> {
    let mut lines = out.lines();
    lines.find(|l| l.starts_with("Proto") && l.contains("Local Address") && l.contains("process:pid"))?;
    let mut ports = Vec::new();
    for f in lines.map(|l| l.split_whitespace().collect::<Vec<_>>()) {
        if f.first().is_some_and(|p| p.starts_with("tcp")) && f.get(5) == Some(&"LISTEN") {
            ports.push(f.get(3)?.rsplit_once('.')?.1.parse::<u16>().ok()?);
        }
    }
    ports.sort_unstable();
    ports.dedup();
    Some(ports)
}

/// `Some(None)` is another row; `None` an IPv4 LISTEN row that does not read. An IPv6 address netstat may
/// have cut keeps its text and no address, never read as one: #3112.
fn netstat_listener(line: &str, port: u16) -> Option<Option<PortListener>> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if !f.first().is_some_and(|p| p.starts_with("tcp")) || f.get(5) != Some(&"LISTEN") {
        return Some(None);
    }
    let (host, at) = f.get(3)?.rsplit_once('.')?;
    if at.parse::<u16>().ok()? != port {
        return Some(None);
    }
    let pid = f.len().checked_sub(9).and_then(|i| f.get(i)).and_then(|w| w.rsplit_once(':')).and_then(|(_, p)| p.parse().ok());
    if netstat_may_cut(f[0], host) {
        return Some(Some(PortListener { addr: None, text: host.to_string(), scope: None, pid }));
    }
    let (addr, scope) = netstat_address(f[0], host)?;
    Some(Some(PortListener { addr: Some(addr), text: host.to_string(), scope, pid }))
}

fn netstat_may_cut(proto: &str, host: &str) -> bool {
    proto != "tcp4" && host != "*" && host.len() >= NETSTAT_V6_WIDTH
}

/// Measured: `netstat -anv` prints at most this many characters of an IPv6 address (`fe80::1823:f45e:`).
const NETSTAT_V6_WIDTH: usize = 16;

/// `*` is every address of `proto`'s family; a `%` names its scope.
fn netstat_address(proto: &str, host: &str) -> Option<(std::net::IpAddr, Option<String>)> {
    let (host, scope) = match host.split_once('%') {
        Some((h, s)) => (h, Some(s.to_string())),
        None => (host, None),
    };
    let addr = match host {
        "*" if proto == "tcp4" => std::net::IpAddr::from(std::net::Ipv4Addr::UNSPECIFIED),
        "*" => std::net::IpAddr::from(std::net::Ipv6Addr::UNSPECIFIED),
        h => h.parse().ok()?,
    };
    Some((addr, scope))
}

/// One `p<pid>` line per process; other field lines are skipped.
pub(crate) fn pids_from_lsof_fp(out: &str) -> Vec<u32> {
    out.lines().filter_map(|l| l.strip_prefix('p')).filter_map(|p| p.trim().parse().ok()).collect()
}

/// The listener's own ends (`n<local>-><peer>`) are not peers.
pub(crate) fn peers_from_lsof_fpn(out: &str, local: std::net::SocketAddr) -> Vec<(std::net::SocketAddr, u32)> {
    let to = format!("->{local}");
    let mut pid = None;
    let mut peers = Vec::new();
    for line in out.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.trim().parse().ok();
        } else if let Some(peer) = line.strip_prefix('n').and_then(|n| n.strip_suffix(to.as_str())) {
            if let (Ok(peer), Some(pid)) = (peer.parse(), pid) {
                peers.push((peer, pid));
            }
        }
    }
    peers
}

/// Nothing it starts can join a process group outside that session. Never also set `process_group`: a group
/// leader cannot start a session, so the spawn fails: #3559.
pub fn in_a_session_of_its_own(cmd: &mut std::process::Command) {
    #[cfg(unix)]
    // SAFETY: the hook runs in the forked child before exec and calls only
    // `setsid`, which is async-signal-safe.
    unsafe {
        std::os::unix::process::CommandExt::pre_exec(cmd, || match libc::setsid() {
            -1 => Err(std::io::Error::last_os_error()),
            _ => Ok(()),
        });
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

#[cfg(unix)]
pub(crate) fn unix_process_group(pid: u32) -> Option<u32> {
    let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
    let group = unsafe { libc::getpgid(pid) };
    (group > 0).then_some(group as u32)
}

#[cfg(not(unix))]
pub(crate) fn unix_process_group(_pid: u32) -> Option<u32> {
    None
}

/// Also drops the device tree's trailing NUL. Empty is `None`.
pub(crate) fn trimmed(value: &str) -> Option<String> {
    let s = value.trim_matches(|c: char| c.is_whitespace() || c == '\0');
    (!s.is_empty()).then(|| s.to_string())
}
