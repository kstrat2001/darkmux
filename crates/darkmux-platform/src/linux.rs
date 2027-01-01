//! First target: Omarchy on Apple Silicon, under Asahi.

use crate::{ContainerHostAccess, ContainerUser, DefaultSandbox, Platform};

pub struct LinuxPlatform;

impl Platform for LinuxPlatform {
    fn id(&self) -> &'static str {
        "linux"
    }

    /// Docker Engine doesn't define `host.docker.internal`; Docker Desktop for Linux does and accepts the same
    /// mapping, so no engine detection is needed: #3276.
    fn container_host_access(&self) -> ContainerHostAccess {
        ContainerHostAccess::HostGateway
    }

    fn default_sandbox(&self) -> DefaultSandbox {
        default_sandbox_given(self.confine_support().refusal().is_none())
    }

    /// Bind mounts keep the host's ownership and darkmux's folders are 0700. Assumes rootful Docker Engine:
    /// under rootless Docker or Podman, `runtime.container_user` is set to `0:0`: #3276.
    fn container_user(&self) -> ContainerUser {
        host_ids()
            .map(|(uid, gid)| ContainerUser::Host {
                uid,
                gid: Some(gid),
            })
            .unwrap_or(ContainerUser::Image)
    }

    /// One install, one uid: a dual-boot Mac's macOS side has a different one: #3277.
    fn machine_uid(&self) -> Option<String> {
        machine_uid_from_disk()
    }

    /// With the serial number the device tree carries on Apple Silicon: #3346.
    fn identifying_strings(&self) -> Vec<String> {
        let read = ["/proc/sys/kernel/hostname", "/proc/device-tree/serial-number"].map(read_to_string);
        machine_uid_from_disk().into_iter().chain(read.into_iter().flatten().filter_map(|s| crate::trimmed(&s))).collect()
    }

    /// On Apple Silicon, the chip as macOS names it; else `/proc/cpuinfo`, where most ARM boards name none.
    fn cpu_brand(&self) -> Option<String> {
        read_to_string("/proc/device-tree/compatible")
            .and_then(|c| apple_chip_from_compatible(&c))
            .or_else(|| model_name_from_cpuinfo(&read_to_string("/proc/cpuinfo")?))
    }

    /// `MemTotal` leaves out firmware's and the kernel's share, so it is rounded up to a whole GiB. Lower than
    /// sold where firmware sets aside more than that. Display only: #3277.
    fn ram_installed_bytes(&self) -> Option<u64> {
        installed_ram_from_meminfo(&read_to_string("/proc/meminfo")?)
    }

    /// One `CPU` tier of every online CPU where there is no `cpufreq` (most VMs and containers).
    fn cpu_clusters(&self) -> Vec<crate::CpuClusterInfo> {
        tiers_from_policies(read_policies_with_freq(), &online_cpus()).into_iter().map(|(info, _)| info).collect()
    }

    fn cpu_ticks(&self) -> Option<Vec<crate::CpuTicks>> {
        cpu_ticks_from_stat(&read_to_string("/proc/stat")?)
    }

    fn memory_snapshot(&self) -> Option<crate::MemorySnapshot> {
        memory_from_meminfo(&read_to_string("/proc/meminfo")?)
    }

    fn battery(&self) -> Option<crate::BatteryReading> {
        read_battery()
    }

    fn cpu_cluster_mhz(&self) -> Vec<Option<u32>> {
        tiers_from_policies(read_policies_with_freq(), &online_cpus()).into_iter().map(|(_, mhz)| mhz).collect()
    }

    /// One hwmon read: #3621. Power is the SMC's `Heatpipe Power` sensor, which follows SoC load; no CPU, GPU
    /// or ANE split sits beside it: #3331.
    fn board_readings(&self) -> crate::BoardReadings {
        board_readings_from(read_hwmon)
    }

    /// In clock ticks since boot. World-readable unless `/proc` is mounted with `hidepid`.
    fn process_start_stamp(&self, pid: u32) -> Option<u64> {
        start_ticks_from_proc_stat(&read_to_string(&format!("/proc/{pid}/stat"))?)
    }

    fn process_footprint(&self, pid: u32) -> Option<u64> {
        let read = |file: &str| read_to_string(&format!("/proc/{pid}/{file}"));
        footprint_from(read("smaps_rollup").as_deref(), read("status").as_deref())
    }

    /// Two processes see each other's pids only when this matches.
    fn pid_namespace(&self) -> Option<String> {
        pid_namespace_from_link(&read_link("/proc/self/ns/pid")?)
    }

    fn confine_support(&self) -> crate::confine::ConfineSupport {
        crate::confine::support()
    }

    fn reclaimable_memory_bytes(&self) -> Option<u64> {
        reclaimable_from_meminfo(&read_to_string("/proc/meminfo")?)
    }

    /// Swap only: Linux gives no pressure level darkmux reads, and has no compressor limit.
    fn memory_pressure(&self) -> Option<crate::MemoryPressure> {
        pressure_from_meminfo(&read_to_string("/proc/meminfo")?)
    }

    /// Named Omarchy where Omarchy is installed. A rolling release says no install time, so none is claimed.
    fn os_release(&self) -> Option<crate::OsRelease> {
        let omarchy = std::env::var_os("HOME")
            .is_some_and(|h| std::path::Path::new(&h).join(".local/share/omarchy").is_dir());
        let name = os_name_from_release(&read_to_string("/etc/os-release")?, omarchy)?;
        Some(crate::OsRelease { name, installed_at_unix_ms: None })
    }

    /// Asahi's Apple GPU driver serves Vulkan.
    fn gpu_api(&self) -> Option<&'static str> {
        read_to_string("/proc/device-tree/compatible").and_then(|c| apple_chip_from_compatible(&c)).map(|_| "Vulkan")
    }

    fn node_release_platform(&self) -> Option<&'static str> {
        crate::linux_node_release_platform(std::env::consts::ARCH, self.c_library()?)
    }

    fn exec_env_limits(&self) -> crate::ExecEnvLimits {
        crate::ExecEnvLimits { per_string: crate::page_size().map(crate::linux_max_arg_strlen), total: crate::arg_max() }
    }

    fn c_library(&self) -> Option<crate::CLibrary> {
        Some(crate::c_library_of_program(&shell()))
    }

    /// Apple Silicon only, which has no SMT, so an online CPU is a core. The GPU core count and the Mac's model
    /// identifier have no source here yet.
    fn machine_config(&self) -> crate::MachineConfig {
        if self.gpu_api().is_none() {
            return crate::MachineConfig::default();
        }
        crate::MachineConfig {
            cpu_clusters: self.cpu_clusters().into_iter().map(|c| (c.name, c.logical_cpus as u32)).collect(),
            ..Default::default()
        }
    }

    /// A process this user cannot read is not listed, so a foreign listener never reads as darkmux's: #3453.
    fn tcp_listeners(&self, port: u16) -> Option<Vec<u32>> {
        let mut inodes = listening_inodes(&read_to_string("/proc/net/tcp")?, port);
        inodes.extend(listening_inodes(&read_to_string("/proc/net/tcp6").unwrap_or_default(), port));
        if inodes.is_empty() {
            return Some(Vec::new());
        }
        let mut pids: Vec<u32> = list_dir("/proc")
            .into_iter()
            .filter_map(|name| name.parse::<u32>().ok())
            .filter(|pid| {
                list_dir(&format!("/proc/{pid}/fd")).iter().any(|fd| {
                    read_link(&format!("/proc/{pid}/fd/{fd}")).and_then(|l| socket_inode(&l)).is_some_and(|i| inodes.contains(&i))
                })
            })
            .collect();
        pids.sort_unstable();
        Some(pids)
    }

    fn tcp_port_listeners(&self, port: u16) -> Option<Vec<crate::PortListener>> {
        let mut listening = listening_sockets(&read_to_string("/proc/net/tcp")?);
        listening.extend(listening_sockets(&read_to_string("/proc/net/tcp6").unwrap_or_default()));
        listening.retain(|(at, _)| at.port() == port);
        let owner = |inode: u64| {
            list_dir("/proc").into_iter().filter_map(|name| name.parse::<u32>().ok()).find(|pid| {
                list_dir(&format!("/proc/{pid}/fd"))
                    .iter()
                    .any(|fd| read_link(&format!("/proc/{pid}/fd/{fd}")).and_then(|l| socket_inode(&l)) == Some(inode))
            })
        };
        Some(
            listening
                .into_iter()
                .map(|(at, inode)| crate::PortListener { addr: Some(at.ip()), text: at.ip().to_string(), scope: None, pid: owner(inode) })
                .collect(),
        )
    }

    fn tcp_listening_ports(&self) -> Option<Vec<u16>> {
        let mut listening = listening_sockets(&read_to_string("/proc/net/tcp")?);
        listening.extend(listening_sockets(&read_to_string("/proc/net/tcp6").unwrap_or_default()));
        let mut ports: Vec<u16> = listening.iter().map(|(at, _)| at.port()).collect();
        ports.sort_unstable();
        ports.dedup();
        Some(ports)
    }

    fn tcp_ends_held_by(&self, pid: u32, local: std::net::SocketAddr) -> Option<Vec<std::net::SocketAddr>> {
        let mut table = read_to_string("/proc/net/tcp")?;
        table.push_str(&read_to_string("/proc/net/tcp6").unwrap_or_default());
        Some(ends_held(&ends_to(&table, local), &socket_inodes_held_by(pid)?))
    }

    fn tcp_peers_of(&self, local: std::net::SocketAddr) -> Option<Vec<(std::net::SocketAddr, u32)>> {
        let mut ends = connected_to(&read_to_string("/proc/net/tcp")?, local);
        ends.extend(connected_to(&read_to_string("/proc/net/tcp6").unwrap_or_default(), local));
        let mut peers = Vec::new();
        for pid in list_dir("/proc").into_iter().filter_map(|name| name.parse::<u32>().ok()) {
            for fd in list_dir(&format!("/proc/{pid}/fd")) {
                let inode = read_link(&format!("/proc/{pid}/fd/{fd}")).and_then(|l| socket_inode(&l));
                if let Some((peer, _)) = ends.iter().find(|(_, i)| Some(*i) == inode) {
                    peers.push((*peer, pid));
                }
            }
        }
        Some(peers)
    }

    /// `/proc/net/tcp` is this process's network namespace, which a sandbox on the default network shares: #3559.
    fn tcp_listeners_held_by(&self, leader: u32) -> Option<Vec<(u16, crate::PortListener)>> {
        let mut listening = listening_sockets(&read_to_string("/proc/net/tcp")?);
        listening.extend(listening_sockets(&read_to_string("/proc/net/tcp6").unwrap_or_default()));
        let mut held = Vec::new();
        for pid in crate::sandbox_members(leader, &proc_table()?) {
            for inode in socket_inodes_held_by(pid)? {
                held.extend(listening.iter().filter(|(_, i)| *i == inode).map(|(at, _)| {
                    (at.port(), crate::PortListener { addr: Some(at.ip()), text: at.ip().to_string(), scope: None, pid: Some(pid) })
                }));
            }
        }
        Some(held)
    }

    fn process_group(&self, pid: u32) -> Option<u32> {
        crate::unix_process_group(pid)
    }

    fn child_processes(&self, pid: u32) -> Option<Vec<u32>> {
        proc_table().map(|table| crate::children_in(pid, &table))
    }

    fn in_sandbox_of(&self, pid: u32, leaders: &[u32]) -> Option<bool> {
        proc_table().map(|table| crate::in_sandbox_of_table(pid, leaders, &table))
    }

    /// `comm` still reads for another user's process (a root `docker-proxy`).
    fn process_name(&self, pid: u32) -> Option<String> {
        let exe = read_link(&format!("/proc/{pid}/exe"));
        let comm = || read_to_string(&format!("/proc/{pid}/comm"));
        name_from_exe_or_comm(exe, comm)
    }

    fn xdg_data_home(&self) -> Option<std::path::PathBuf> {
        crate::xdg_data_home_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
    }

    fn secret_store(&self) -> crate::SecretStore {
        crate::SecretStore::PrivateFile
    }

    /// A package installs the tool on every `PATH`, a systemd unit's included: #3560.
    fn overlay_tool_locations(&self) -> Vec<String> {
        Vec::new()
    }

    /// `MemTotal` is under the size sold; every size sold of the Apple chips Asahi runs on is a multiple of 8 GB.
    fn ram_as_sold_gb(&self) -> Option<u64> {
        let gib = self.ram_installed_bytes()?.div_ceil(1 << 30);
        Some(if self.gpu_api().is_some() { sold_size_on_apple(gib) } else { gib })
    }

    /// Linux has no code signing.
    fn signed_app(&self, _pid: u32) -> Result<crate::SignedApp, String> {
        Err("this machine has no code signing to check".to_string())
    }

    /// In the graphical session this process was started in.
    fn ask_allow(&self, message: &str, _icon: Option<&std::path::Path>, timeout_secs: u64) -> crate::AllowAnswer {
        let Some(zenity) = graphical_tool("zenity") else {
            return crate::AllowAnswer::NoDialog("no graphical session with zenity".to_string());
        };
        let mut cmd = std::process::Command::new(zenity);
        cmd.args(zenity_allow_args(message, timeout_secs)).current_dir("/");
        let deadline = std::time::Duration::from_secs(timeout_secs.saturating_add(10));
        zenity_run_answer(crate::output_within(cmd, deadline))
    }

    /// Only root can set a file's immutable attribute.
    fn clear_locks(&self, _path: &std::path::Path) {}

    fn notify(&self, message: &str) {
        if let Some(tool) = graphical_tool("notify-send") {
            let mut cmd = std::process::Command::new(tool);
            cmd.args(["--app-name=darkmux", "--", "darkmux", message]).current_dir("/");
            crate::spawn_detached(cmd);
        }
    }
}

/// `None` outside a graphical session.
fn graphical_tool(tool: &str) -> Option<std::path::PathBuf> {
    let var = std::env::var_os;
    graphical_tool_in(tool, [var("WAYLAND_DISPLAY"), var("DISPLAY")], var("PATH"))
}

pub(crate) fn graphical_tool_in(
    tool: &str,
    displays: [Option<std::ffi::OsString>; 2],
    path: Option<std::ffi::OsString>,
) -> Option<std::path::PathBuf> {
    displays.iter().flatten().any(|v| !v.is_empty()).then_some(())?;
    on_path(tool, &path?)
}

pub(crate) fn on_path(tool: &str, path: &std::ffi::OsStr) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::env::split_paths(path)
        .map(|dir| dir.join(tool))
        .find(|p| std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0))
}

/// Don't Allow is the default, so Return, Esc and closing the window all mean it, as on macOS. The message
/// is plain text in one argument: #3547.
pub(crate) fn zenity_allow_args(message: &str, timeout_secs: u64) -> Vec<String> {
    vec![
        "--question".to_string(),
        "--title=darkmux".to_string(),
        "--no-markup".to_string(),
        format!("--ok-label={}", crate::ALLOW_BUTTON),
        format!("--cancel-label={}", crate::DONT_ALLOW_BUTTON),
        "--default-cancel".to_string(),
        format!("--timeout={timeout_secs}"),
        format!("--text={message}"),
    ]
}

pub(crate) fn zenity_run_answer(out: Option<std::process::Output>) -> crate::AllowAnswer {
    match out {
        Some(out) => zenity_answer(out.status.code()),
        None => crate::AllowAnswer::NoDialog("zenity did not start or did not end".to_string()),
    }
}

/// 1 is also Esc or the window closed; 5 is its timeout. Any other exit showed nothing.
pub(crate) fn zenity_answer(code: Option<i32>) -> crate::AllowAnswer {
    match code {
        Some(0) => crate::AllowAnswer::Allow,
        Some(1) => crate::AllowAnswer::DontAllow,
        Some(5) => crate::AllowAnswer::NoAnswer,
        other => crate::AllowAnswer::NoDialog(format!("zenity exited with {other:?}")),
    }
}

pub(crate) fn default_sandbox_given(confinable: bool) -> DefaultSandbox {
    if confinable {
        DefaultSandbox::Landlock
    } else {
        DefaultSandbox::Docker
    }
}

pub(crate) fn sold_size_on_apple(gib: u64) -> u64 {
    gib.div_ceil(8) * 8
}

pub(crate) fn os_name_from_release(os_release: &str, omarchy: bool) -> Option<String> {
    let pretty = os_release.lines().find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim().trim_matches('"').to_string())
        .filter(|v| !v.is_empty());
    match (omarchy, pretty) {
        (true, p) => Some(format!("Omarchy ({})", p.as_deref().unwrap_or("Linux"))),
        (false, p) => p,
    }
}

/// Rounded up to a whole GiB.
pub(crate) fn installed_ram_from_meminfo(meminfo: &str) -> Option<u64> {
    const GIB: u64 = 1024 * 1024 * 1024;
    let kib: u64 = meminfo
        .lines()
        .find_map(|l| l.strip_prefix("MemTotal:"))?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some((kib * 1024).div_ceil(GIB) * GIB)
}

/// Field 22. `comm` (field 2) may hold spaces and parentheses, so fields are counted after the last `)`.
pub(crate) fn start_ticks_from_proc_stat(stat: &str) -> Option<u64> {
    let rest = &stat[stat.rfind(')')? + 1..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// From `pid:[4026531836]`.
pub(crate) fn pid_namespace_from_link(link: &str) -> Option<String> {
    let inode = link.trim().strip_prefix("pid:[")?.strip_suffix(']')?;
    (!inode.is_empty() && inode.bytes().all(|b| b.is_ascii_digit())).then(|| format!("pid:{inode}"))
}

/// `(pid, ppid, pgid, sid)`. The name may hold parentheses, so fields are read after its last `)`.
pub(crate) fn stat_ids(stat: &str) -> Option<(u32, u32, u32, u32)> {
    let pid = stat.split_whitespace().next()?.parse().ok()?;
    let mut after = stat.get(stat.rfind(')')? + 1..)?.split_whitespace().skip(1);
    let mut next = || after.next()?.parse().ok();
    Some((pid, next()?, next()?, next()?))
}

/// A zombie (`Z`) or dead (`X`) process holds no open files: #3559.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn stat_says_exited(stat: &str) -> bool {
    stat.rfind(')').and_then(|end| stat.get(end + 1..)).and_then(|rest| rest.split_whitespace().next()).is_some_and(|state| matches!(state, "Z" | "X"))
}

/// `None` when `/proc` lists none. A process that exited since the listing is left out: #3559.
fn proc_table() -> Option<Vec<(u32, u32, u32, u32)>> {
    let pids: Vec<u32> = list_dir("/proc").into_iter().filter_map(|name| name.parse().ok()).collect();
    if pids.is_empty() {
        return None;
    }
    Some(pids.into_iter().filter_map(|pid| stat_ids(&read_to_string(&format!("/proc/{pid}/stat"))?)).collect())
}

/// Empty when `pid` has exited, or is a zombie, whose `fd` directory the kernel gives to root. `None` on any
/// other refusal, never "none": #3559.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn socket_inodes_in(links: Result<Vec<String>, std::io::ErrorKind>, stat: impl FnOnce() -> Option<String>) -> Option<Vec<u64>> {
    match links {
        Ok(links) => Some(links.iter().filter_map(|l| socket_inode(l)).collect()),
        Err(std::io::ErrorKind::NotFound) => Some(Vec::new()),
        Err(_) => stat().is_none_or(|stat| stat_says_exited(&stat)).then(Vec::new),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn socket_inodes_held_by(pid: u32) -> Option<Vec<u64>> {
    let links = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .map(|dir| dir.flatten().filter_map(|fd| std::fs::read_link(fd.path()).ok()).map(|l| l.to_string_lossy().into_owned()).collect())
        .map_err(|e| e.kind());
    socket_inodes_in(links, || read_to_string(&format!("/proc/{pid}/stat")))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn socket_inodes_held_by(_pid: u32) -> Option<Vec<u64>> {
    None
}

/// `(own end, inode)`. A dual-stack listener's `[::ffff:127.0.0.1]` matches `127.0.0.1`: #3660.
pub(crate) fn ends_to(table: &str, local: std::net::SocketAddr) -> Vec<(std::net::SocketAddr, u64)> {
    let canonical = |a: std::net::SocketAddr| std::net::SocketAddr::new(a.ip().to_canonical(), a.port());
    table
        .lines()
        .filter_map(established)
        .filter(|(_, other, _)| canonical(*other) == canonical(local))
        .map(|(own, _, inode)| (canonical(own), inode))
        .collect()
}

pub(crate) fn ends_held(ends: &[(std::net::SocketAddr, u64)], held: &[u64]) -> Vec<std::net::SocketAddr> {
    ends.iter().filter(|(_, inode)| held.contains(inode)).map(|(own, _)| *own).collect()
}

/// State `0A` is LISTEN. Whatever address they bound.
pub(crate) fn listening_inodes(table: &str, port: u16) -> Vec<u64> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let local_port = f.get(1)?.rsplit_once(':').and_then(|(_, p)| u16::from_str_radix(p, 16).ok())?;
            (local_port == port && *f.get(3)? == "0A").then(|| f.get(9)?.parse().ok())?
        })
        .collect()
}

/// `(address, inode)` of each LISTEN (`0A`) row.
pub(crate) fn listening_sockets(table: &str) -> Vec<(std::net::SocketAddr, u64)> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            (*f.get(3)? == "0A").then(|| Some((proc_net_addr(f.get(1)?)?, f.get(9)?.parse().ok()?)))?
        })
        .collect()
}

/// `(own end, inode)` of each ESTABLISHED row whose other end is `to`.
pub(crate) fn connected_to(table: &str, to: std::net::SocketAddr) -> Vec<(std::net::SocketAddr, u64)> {
    table
        .lines()
        .skip(1)
        .filter_map(established)
        .filter(|(_, other, _)| *other == to)
        .map(|(own, _, inode)| (own, inode))
        .collect()
}

/// `(own end, other end, inode)`; `None` unless ESTABLISHED (`01`) and whole.
pub(crate) fn established(line: &str) -> Option<(std::net::SocketAddr, std::net::SocketAddr, u64)> {
    let f: Vec<&str> = line.split_whitespace().collect();
    if f.get(3) != Some(&"01") {
        return None;
    }
    Some((proc_net_addr(f.get(1)?)?, proc_net_addr(f.get(2)?)?, f.get(9)?.parse().ok()?))
}

/// `0100007F:1F90`, or 32 hex digits in `tcp6`: the address in native 32-bit words, then the port.
pub(crate) fn proc_net_addr(s: &str) -> Option<std::net::SocketAddr> {
    let (ip, port) = s.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    Some(std::net::SocketAddr::from((ip_of(proc_net_bytes(ip)?)?, port)))
}

/// 4 or 16 bytes. A v4-mapped IPv6 address reads as its IPv4 one.
fn ip_of(bytes: Vec<u8>) -> Option<std::net::IpAddr> {
    if let Ok(v4) = <[u8; 4]>::try_from(bytes.as_slice()) {
        return Some(std::net::Ipv4Addr::from(v4).into());
    }
    let v6 = std::net::Ipv6Addr::from(<[u8; 16]>::try_from(bytes.as_slice()).ok()?);
    Some(v6.to_ipv4_mapped().map_or(v6.into(), Into::into))
}

/// Printed as native 32-bit words.
fn proc_net_bytes(hex: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(16);
    for i in (0..hex.len()).step_by(8) {
        let word = u32::from_str_radix(hex.get(i..i + 8)?, 16).ok()?;
        bytes.extend_from_slice(&word.to_ne_bytes());
    }
    Some(bytes)
}

/// From `socket:[41231]`.
pub(crate) fn socket_inode(link: &str) -> Option<u64> {
    link.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok()
}

#[cfg(target_os = "linux")]
fn list_dir(path: &str) -> Vec<String> {
    std::fs::read_dir(path).map(|rd| rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()).unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn list_dir(_path: &str) -> Vec<String> {
    Vec::new()
}

/// Drops the ` (deleted)` mark of a binary replaced while it runs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn name_from_exe_or_comm(exe: Option<String>, comm: impl FnOnce() -> Option<String>) -> Option<String> {
    let from_exe = exe.as_deref().map(|l| l.trim_end_matches(" (deleted)")).and_then(|l| l.rsplit('/').next()).filter(|n| !n.is_empty());
    match from_exe {
        Some(name) => Some(name.to_string()),
        None => comm().map(|c| c.trim().to_string()).filter(|c| !c.is_empty()),
    }
}

#[cfg(target_os = "linux")]
fn read_link(path: &str) -> Option<String> {
    std::fs::read_link(path).ok().map(|p| p.to_string_lossy().into_owned())
}

#[cfg(not(target_os = "linux"))]
fn read_link(_path: &str) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
fn read_to_string(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

#[cfg(not(target_os = "linux"))]
fn read_to_string(_path: &str) -> Option<String> {
    None
}

/// The device tree's `apple,tNNNN`, named as macOS's `machdep.cpu.brand_string` names them.
const APPLE_CHIPS: &[(&str, &str)] = &[
    ("apple,t8103", "Apple M1"),
    ("apple,t6000", "Apple M1 Pro"),
    ("apple,t6001", "Apple M1 Max"),
    ("apple,t6002", "Apple M1 Ultra"),
    ("apple,t8112", "Apple M2"),
    ("apple,t6020", "Apple M2 Pro"),
    ("apple,t6021", "Apple M2 Max"),
    ("apple,t6022", "Apple M2 Ultra"),
];

/// NUL-separated. An Apple SoC not in the table is `None`, never a guess.
pub(crate) fn apple_chip_from_compatible(compatible: &str) -> Option<String> {
    compatible.split('\0').find_map(|c| {
        APPLE_CHIPS
            .iter()
            .find(|(id, _)| *id == c)
            .map(|(_, name)| name.to_string())
    })
}

pub(crate) fn model_name_from_cpuinfo(cpuinfo: &str) -> Option<String> {
    cpuinfo.lines().find_map(|l| {
        let (key, value) = l.split_once(':')?;
        (key.trim() == "model name" && !value.trim().is_empty()).then(|| value.trim().to_string())
    })
}

/// Stable across reboots and hostname changes, new on a reinstall. Readable by any user.
pub(crate) fn machine_uid_from_disk() -> Option<String> {
    read_machine_id()
}

#[cfg(target_os = "linux")]
fn read_machine_id() -> Option<String> {
    first_machine_id(&MACHINE_ID_PATHS)
}

/// D-Bus's copy is for distributions without systemd (machine-id(5)).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const MACHINE_ID_PATHS: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn first_machine_id<P: AsRef<std::path::Path>>(paths: &[P]) -> Option<String> {
    paths.iter().find_map(|p| parse_machine_id(&std::fs::read_to_string(p).ok()?))
}

#[cfg(not(target_os = "linux"))]
fn read_machine_id() -> Option<String> {
    None
}

/// 32 lowercase hex characters. Anything else (`uninitialized` during first boot) is no identity.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_machine_id(contents: &str) -> Option<String> {
    let id = contents.trim();
    let valid = id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    valid.then(|| id.to_string())
}

#[cfg(target_os = "linux")]
fn host_ids() -> Option<(u32, u32)> {
    ids_from_status(&std::fs::read_to_string("/proc/self/status").ok()?)
}

#[cfg(not(target_os = "linux"))]
fn host_ids() -> Option<(u32, u32)> {
    None
}

/// `Uid:` and `Gid:` list real, effective, saved and filesystem ids; the second is taken.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn ids_from_status(status: &str) -> Option<(u32, u32)> {
    let effective = |key: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(key))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    };
    Some((effective("Uid:")?, effective("Gid:")?))
}

/// `system` folds in irq and softirq, and `idle` folds in iowait, so busy counts as mach counts it.
pub(crate) fn cpu_ticks_from_stat(stat: &str) -> Option<Vec<crate::CpuTicks>> {
    let ticks: Vec<crate::CpuTicks> = stat
        .lines()
        .filter(|l| l.starts_with("cpu") && l.as_bytes().get(3).is_some_and(u8::is_ascii_digit))
        .filter_map(|l| {
            let f: Vec<u64> = l
                .split_whitespace()
                .skip(1)
                .filter_map(|v| v.parse().ok())
                .collect();
            let at = |i: usize| f.get(i).copied().unwrap_or(0);
            (f.len() >= 4).then(|| crate::CpuTicks {
                user: at(0),
                nice: at(1),
                system: at(2) + at(5) + at(6),
                idle: at(3) + at(4),
            })
        })
        .collect();
    (!ticks.is_empty()).then_some(ticks)
}

/// Each policy's CPUs and their `cpu_capacity`.
#[cfg(target_os = "linux")]
fn read_policies() -> Vec<(Vec<usize>, Option<u64>)> {
    let Ok(dir) = std::fs::read_dir("/sys/devices/system/cpu/cpufreq") else {
        return Vec::new();
    };
    let mut policies: Vec<(Vec<usize>, Option<u64>)> = dir
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("policy"))
        .filter_map(|e| {
            // `affected_cpus` lists only online CPUs, as `/proc/stat` does.
            let cpus: Vec<usize> = std::fs::read_to_string(e.path().join("affected_cpus"))
                .ok()?
                .split_whitespace()
                .filter_map(|c| c.parse().ok())
                .collect();
            let first = *cpus.first()?;
            let capacity =
                std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{first}/cpu_capacity"))
                    .ok()
                    .and_then(|c| c.trim().parse().ok());
            Some((cpus, capacity))
        })
        .collect();
    policies.sort_by_key(|(cpus, _)| cpus.first().copied());
    policies
}


/// Policies of equal capacity are one tier, as in macOS's `hw.perflevelN`. Each tier names its CPUs'
/// positions in `online`, since they need not be one block (an M1 Ultra's two dies): #3279.
pub(crate) fn tiers_from_policies(
    policies: Vec<(Vec<usize>, Option<u64>, Option<u64>)>,
    online: &[usize],
) -> Vec<(crate::CpuClusterInfo, Option<u32>)> {
    let info = |name: &str, tick_positions: Vec<usize>| crate::CpuClusterInfo {
        name: name.to_string(),
        logical_cpus: tick_positions.len(),
        tick_positions,
    };
    if policies.is_empty() {
        return if online.is_empty() { Vec::new() } else { vec![(info("CPU", (0..online.len()).collect()), None)] };
    }
    // capacity -> (cpus, kHz readings)
    let mut tiers: Vec<(Option<u64>, Vec<usize>, Vec<u64>)> = Vec::new();
    for (cpus, capacity, khz) in policies {
        let i = tiers.iter().position(|t| t.0 == capacity).unwrap_or_else(|| {
            tiers.push((capacity, Vec::new(), Vec::new()));
            tiers.len() - 1
        });
        tiers[i].1.extend(cpus);
        tiers[i].2.extend(khz);
    }
    tiers.retain(|t| !t.1.is_empty());
    tiers.sort_by_key(|t| std::cmp::Reverse(t.0));
    let top = tiers.first().and_then(|t| t.0);
    let mixed = tiers.len() > 1;
    tiers
        .into_iter()
        .map(|(capacity, mut cpus, khz)| {
            let name = match (mixed, capacity.is_some() && capacity == top) {
                (false, _) => "CPU",
                (true, true) => "Performance",
                (true, false) => "Efficiency",
            };
            cpus.sort_unstable();
            let positions = cpus.iter().filter_map(|c| online.iter().position(|o| o == c)).collect();
            let mhz = (!khz.is_empty()).then(|| (khz.iter().sum::<u64>() / khz.len() as u64 / 1000) as u32);
            (info(name, positions), mhz)
        })
        // Drops a tier whose CPUs all went offline between the two reads.
        .filter(|(i, _)| i.logical_cpus > 0)
        .collect()
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn online_cpus_from_stat(stat: &str) -> Vec<usize> {
    stat.lines()
        .filter_map(|l| {
            // The aggregate `cpu` line has no number.
            let rest = l.strip_prefix("cpu").filter(|r| r.as_bytes().first().is_some_and(u8::is_ascii_digit))?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn online_cpus() -> Vec<usize> {
    read_to_string("/proc/stat").map_or_else(Vec::new, |s| online_cpus_from_stat(&s))
}

#[cfg(not(target_os = "linux"))]
fn online_cpus() -> Vec<usize> {
    Vec::new()
}


/// `None` without `MemTotal`.
pub(crate) fn memory_from_meminfo(meminfo: &str) -> Option<crate::MemorySnapshot> {
    let kib = |key: &str| -> Option<u64> {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()
            .map(|k| k * 1024)
    };
    Some(crate::MemorySnapshot {
        capacity_bytes: kib("MemTotal:")?,
        free_bytes: kib("MemFree:"),
        available_bytes: kib("MemAvailable:"),
        swap_used_bytes: kib("SwapTotal:")
            .zip(kib("SwapFree:"))
            .map(|(t, f)| t.saturating_sub(f)),
    })
}

#[cfg(target_os = "linux")]
fn read_battery() -> Option<crate::BatteryReading> {
    let supplies: Vec<Vec<(String, String)>> = std::fs::read_dir("/sys/class/power_supply")
        .ok()?
        .flatten()
        .map(|e| {
            ["type", "present", "online", "capacity", "status", "current_now", "time_to_empty_now"]
                .iter()
                .filter_map(|k| {
                    let v = std::fs::read_to_string(e.path().join(k)).ok()?;
                    Some((k.to_string(), v.trim().to_string()))
                })
                .collect()
        })
        .collect();
    let field = |s: &Vec<(String, String)>, k: &str| s.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
    let on_ac = supplies
        .iter()
        .any(|s| field(s, "type").as_deref() == Some("Mains") && field(s, "online").as_deref() == Some("1"));
    supplies.iter().find_map(|s| {
        let pairs: Vec<(&str, &str)> = s.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        battery_from_supply(&pairs, on_ac)
    })
}

#[cfg(not(target_os = "linux"))]
fn read_battery() -> Option<crate::BatteryReading> {
    None
}

/// `Not charging` is on AC, held below full. `current_now` is in microamps; `time_to_empty_now` is in
/// seconds, 0 meaning no estimate.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn battery_from_supply(fields: &[(&str, &str)], on_ac: bool) -> Option<crate::BatteryReading> {
    let get = |k: &str| fields.iter().find(|(key, _)| *key == k).map(|(_, v)| *v);
    if get("type") != Some("Battery") || get("present") == Some("0") {
        return None;
    }
    let charge_pct = get("capacity")?.parse::<u8>().ok()?.min(100);
    let status = get("status");
    Some(crate::BatteryReading {
        charge_pct,
        on_ac,
        charging: status == Some("Charging"),
        fully_charged: status.map(|s| s == "Full"),
        current_ma: get("current_now").and_then(|v| v.parse::<i64>().ok()).map(|ua| ua / 1000),
        minutes_to_empty: get("time_to_empty_now")
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|s| *s > 0)
            .map(|s| s / 60),
    })
}

/// [`read_policies`] with each policy's current kHz.
#[cfg(target_os = "linux")]
fn read_policies_with_freq() -> Vec<(Vec<usize>, Option<u64>, Option<u64>)> {
    read_policies()
        .into_iter()
        .map(|(cpus, capacity)| {
            let khz = cpus.first().and_then(|c| {
                let path = format!("/sys/devices/system/cpu/cpu{c}/cpufreq/scaling_cur_freq");
                std::fs::read_to_string(path).ok()?.trim().parse().ok()
            });
            (cpus, capacity, khz)
        })
        .collect()
}

#[cfg(not(target_os = "linux"))]
fn read_policies_with_freq() -> Vec<(Vec<usize>, Option<u64>, Option<u64>)> {
    Vec::new()
}


pub(crate) fn pressure_from_meminfo(meminfo: &str) -> Option<crate::MemoryPressure> {
    let kb = |key: &str| {
        meminfo.lines().find_map(|l| l.strip_prefix(key)).and_then(|v| v.split_whitespace().next()).and_then(|n| n.parse::<u64>().ok())
    };
    let (total, free) = (kb("SwapTotal:")?, kb("SwapFree:")?);
    Some(crate::MemoryPressure {
        level: None,
        swap_used_bytes: Some(total.saturating_sub(free) * 1024),
        swap_free_bytes: Some(free * 1024),
        compressor_pct: None,
        compressor_segments_pct: None,
    })
}

/// Anonymous and shared memory: what ending the process adds to `MemAvailable`, which counts its file pages (a
/// mapped model) already. `smaps_rollup` divides a page by the processes that share it; `status` does not: #3767.
pub(crate) fn footprint_from(smaps_rollup: Option<&str>, status: Option<&str>) -> Option<u64> {
    let kb = |text: &str, key: &str| text.lines().find_map(|l| l.strip_prefix(key))?.split_whitespace().next()?.parse::<u64>().ok();
    let held = |text: Option<&str>, anon: &str, shared: &str| Some((kb(text?, anon)? + kb(text?, shared)?) * 1024);
    held(smaps_rollup, "Pss_Anon:", "Pss_Shmem:").or_else(|| held(status, "RssAnon:", "RssShmem:"))
}

/// `None` on a kernel that does not report it: `MemFree` would understate it.
pub(crate) fn reclaimable_from_meminfo(meminfo: &str) -> Option<u64> {
    memory_from_meminfo(meminfo)?.available_bytes
}

/// `value` is in hwmon's units: microwatts, millidegrees Celsius, rpm.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HwmonInput {
    pub chip: String,
    pub sensor: String,
    pub label: Option<String>,
    pub value: i64,
}

/// What Apple's SMC calls the sensor that follows SoC power. Matched by label, never by index, which is the
/// device tree's ordering: #3331.
const PACKAGE_POWER_LABEL: &str = "Heatpipe Power";

/// In milliwatts. A negative reading is not a draw, so it is no reading.
pub(crate) fn package_mw_from_hwmon(inputs: &[HwmonInput]) -> Option<f64> {
    inputs
        .iter()
        .find(|i| i.sensor.starts_with("power") && i.label.as_deref() == Some(PACKAGE_POWER_LABEL))
        .filter(|i| i.value >= 0)
        .map(|i| i.value as f64 / 1000.0)
}

/// A label that only names the kind (`temp`) says nothing about where the sensor sits, so it is skipped. A
/// label two chips share is keyed `chip label`.
pub(crate) fn board_sensors_from_hwmon(inputs: &[HwmonInput]) -> Option<crate::BoardSensors> {
    let temps: Vec<(&HwmonInput, &str)> = inputs
        .iter()
        .filter(|i| i.sensor.starts_with("temp"))
        .filter_map(|i| Some((i, i.label.as_deref().map(str::trim).filter(|l| !l.is_empty() && *l != "temp")?)))
        .collect();
    let mut temps_c = std::collections::BTreeMap::new();
    for (i, label) in &temps {
        let shared = temps.iter().filter(|(_, l)| l == label).count() > 1;
        let key = if shared { format!("{} {label}", i.chip) } else { label.to_string() };
        temps_c.insert(key, (i.value as f64 / 100.0).round() / 10.0);
    }
    let fan_rpm = inputs
        .iter()
        .filter(|i| i.sensor.starts_with("fan") && i.value >= 0)
        .filter_map(|i| u32::try_from(i.value).ok())
        .max();
    (!temps_c.is_empty() || fan_rpm.is_some()).then_some(crate::BoardSensors { temps_c, fan_rpm })
}

/// `read` runs once, for power and sensors both: #3621.
pub(crate) fn board_readings_from(read: impl FnOnce() -> Vec<HwmonInput>) -> crate::BoardReadings {
    let inputs = read();
    crate::BoardReadings { package_power_mw: package_mw_from_hwmon(&inputs), sensors: board_sensors_from_hwmon(&inputs) }
}

/// A sensor read can be a device round trip (an NVMe drive's temperature is a SMART log query), so only the
/// kinds an answer uses are read: #3621.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn hwmon_kind_is_read(sensor: &str) -> bool {
    ["power", "temp", "fan"].iter().any(|kind| sensor.starts_with(kind))
}

/// An input that can't be read or parsed is left out, as an absent sensor is.
#[cfg(target_os = "linux")]
fn read_hwmon() -> Vec<HwmonInput> {
    let Ok(chips) = std::fs::read_dir("/sys/class/hwmon") else { return Vec::new() };
    let mut out = Vec::new();
    for chip in chips.flatten() {
        let dir = chip.path();
        let Some(name) = std::fs::read_to_string(dir.join("name")).ok().map(|n| n.trim().to_string()) else { continue };
        let Ok(files) = std::fs::read_dir(&dir) else { continue };
        for f in files.flatten() {
            let file = f.file_name().to_string_lossy().into_owned();
            let Some(sensor) = file.strip_suffix("_input").filter(|s| hwmon_kind_is_read(s)) else { continue };
            let Some(value) = std::fs::read_to_string(f.path()).ok().and_then(|v| v.trim().parse().ok()) else { continue };
            let label = std::fs::read_to_string(dir.join(format!("{sensor}_label"))).ok().map(|l| l.trim().to_string());
            out.push(HwmonInput { chip: name.clone(), sensor: sensor.to_string(), label, value });
        }
    }
    out
}

#[cfg(not(target_os = "linux"))]
fn read_hwmon() -> Vec<HwmonInput> {
    Vec::new()
}

const SHELL: &str = "/bin/sh";

#[cfg(test)]
thread_local! {
    static SHELL_FOR_TEST: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn shell() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(path) = SHELL_FOR_TEST.with(|p| p.borrow().clone()) {
        return path;
    }
    std::path::PathBuf::from(SHELL)
}

#[cfg(test)]
pub(crate) fn with_shell<T>(path: std::path::PathBuf, f: impl FnOnce() -> T) -> T {
    SHELL_FOR_TEST.with(|p| *p.borrow_mut() = Some(path));
    let out = f();
    SHELL_FOR_TEST.with(|p| *p.borrow_mut() = None);
    out
}
